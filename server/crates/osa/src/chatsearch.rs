//! 搜索所有对话（⌘K）：消息（含讨论串、群聊、私信）和对话里发过的文件的内容，只按关键词，不算向量（要花钱）。
//!
//! - 分词和 search.rs 一样：中文相邻两个字一组，英文、数字按词。索引是一张不存原文的 FTS5 表（chat_fts，rowid 就是消息 id），
//!   原文还在 messages 里，查的时候 join 回去：删掉的消息自然查不到。
//! - 增量：记一个“建到哪了”（settings 的 chat_fts_upto），每次只看它后面的新消息。
//!   改了内容、删掉的消息由数据库触发器记进 chat_fts_dirty（不在各处写入的地方埋钩子：备份恢复、删 Bot、删对话都不会漏），
//!   下次同步时重建或去掉。消息 id 不是 autoincrement：删掉最新的一批消息后，新消息会重用这些 id，
//!   落在“建到哪了”之前，所以插入时也有触发器把它记进 chat_fts_dirty。消息表可能有几十万条，不整表扫。
//! - 老数据：第一次启动时后台从头建，每批几百条、批之间让出数据库，不卡启动；还没建完时接口返回 pending，界面上说一句。
//! - 只收文字类的消息：你说的、Bot 说的、任务的派发和结果、私信、交接。附件里取过文字的文件（doctext.rs）把文字也收进去。
//! - 备份里不带索引（`strip`），恢复后重建。

use crate::db::{self, J, RowExt};
use crate::search::{snippet, tokens};
use crate::web::{Q, Res, ok, qi, qs};
use crate::{doctext, memory, py};
use axum::routing::get;
use parking_lot::Mutex;
use rusqlite::{params, params_from_iter};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

/// 每批建多少条
const BATCH: i64 = 300;
/// 一条消息里附件的文字最多收多少字
const DOC_MAX: usize = 200_000;
/// 消息的这几种任务记录也收（别的是卡片、提示，没有要找的内容）
const TASK_KINDS: [&str; 8] = ["dispatch", "result", "dm", "dm_reply", "followup", "handoff", "image", "video"];
const UPTO: &str = "chat_fts_upto";

static BUSY: Mutex<()> = Mutex::new(());
static WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

pub fn migrate() {
    db::batch(
        "create virtual table if not exists chat_fts using fts5(tokens, content='', contentless_delete=1);
         create table if not exists chat_fts_dirty(id integer primary key);
         create trigger if not exists chat_fts_upd after update of content, meta on messages
           begin insert or ignore into chat_fts_dirty(id) values(new.id); end;
         create trigger if not exists chat_fts_del after delete on messages
           begin insert or ignore into chat_fts_dirty(id) values(old.id); end;
         create trigger if not exists chat_fts_ins after insert on messages
           when new.id <= coalesce((select cast(value as integer) from settings where key='chat_fts_upto'), 0)
           begin insert or ignore into chat_fts_dirty(id) values(new.id); end;",
    );
}

/// 备份的快照里去掉索引（能重建，又占地方）。触发器一起去掉：恢复到这台以后启动时 migrate 再建
pub fn strip(db: &rusqlite::Connection) {
    let _ = db.execute_batch(
        "drop trigger if exists chat_fts_upd; drop trigger if exists chat_fts_del; drop trigger if exists chat_fts_ins;
         drop table if exists chat_fts; drop table if exists chat_fts_dirty;
         delete from settings where key='chat_fts_upto';",
    );
}

fn upto() -> i64 {
    memory::setting(UPTO).and_then(|v| v.as_i64()).unwrap_or(0)
}

/// 这条消息要收进索引的文字（不收的返回 None）
fn doc_text(role: &str, content: &str, meta: &Value) -> Option<String> {
    let kind = meta["kind"].as_str().unwrap_or("");
    let take = match role {
        "user" | "assistant" => !py::truthy(&meta["quiet"]),
        "task" => TASK_KINDS.contains(&kind),
        _ => false,
    };
    if !take {
        return None;
    }
    let mut s = shown(content);
    for a in meta["attachments"].as_array().into_iter().flatten() {
        s.push('\n');
        s.push_str(a["name"].as_str().unwrap_or(""));
        if let Some(d) = a["doc"].as_str() {
            s.push('\n');
            s.push_str(&doctext::full_text(d, DOC_MAX));
        }
    }
    Some(s)
}

/// 消息里给人看的文字：去掉“[附件] 路径”那几行和任务的标记
fn shown(content: &str) -> String {
    let c = content.strip_prefix("[任务已派发] ").unwrap_or(content);
    c.lines().filter(|l| !l.starts_with("[附件] ")).collect::<Vec<_>>().join("\n")
}

/// 建一批。返回处理了多少条（0：已经跟上了）
fn step(max: i64) -> usize {
    let Some(_g) = BUSY.try_lock() else { return 0 };
    let up = upto();
    let dirty: Vec<i64> = db::rows("select id from chat_fts_dirty order by id limit ?", params![max]).iter().map(|r| r.i(0)).collect();
    let fresh = db::rows("select id, role, content, meta from messages where id > ? order by id limit ?", params![up, max]);
    if dirty.is_empty() && fresh.is_empty() {
        return 0;
    }
    // 改过、删掉的：已经建过的（id 不超过 up）按现在的样子重建；还没建到的等下面按顺序建
    let redo: Vec<Vec<Value>> = if dirty.is_empty() {
        vec![]
    } else {
        db::rows(
            &format!("select id, role, content, meta from messages where id in ({}) and id <= ?", vec!["?"; dirty.len()].join(",")),
            params_from_iter(dirty.iter().map(|i| json!(i)).chain([json!(up)]).collect::<Vec<_>>().iter().map(J)),
        )
    };
    let tok = |r: &Vec<Value>| -> Option<(i64, String)> {
        let meta: Value = serde_json::from_str(&r.s(3)).unwrap_or(json!({}));
        let text = doc_text(&r.s(1), &r.s(2), &meta)?;
        let t = tokens(&text).join(" ");
        (!t.is_empty()).then(|| (r.i(0), t))
    };
    let redo: Vec<(i64, String)> = redo.iter().filter_map(tok).collect();
    let add: Vec<(i64, String)> = fresh.iter().filter_map(tok).collect();
    let last = fresh.last().map(|r| r.i(0));
    let c = db::conn();
    let r = (|| -> rusqlite::Result<()> {
        let tx = c.unchecked_transaction()?;
        for id in &dirty {
            if *id <= up {
                tx.execute("delete from chat_fts where rowid=?", params![id])?;
            }
            tx.execute("delete from chat_fts_dirty where id=?", params![id])?;
        }
        for (id, t) in redo.iter().chain(add.iter()) {
            tx.execute("insert into chat_fts(rowid, tokens) values(?, ?)", params![id, t])?;
        }
        if let Some(l) = last {
            tx.execute("insert or replace into settings(key, value) values(?, ?)", params![UPTO, l.to_string()])?;
        }
        tx.commit()
    })();
    if let Err(e) = r {
        tracing::error!("对话索引出错：{e}");
        return 0;
    }
    dirty.len() + fresh.len()
}

/// 还有多少条没进索引
pub fn pending() -> i64 {
    db::scalar_i64("select count(*) from messages where id > ?", params![upto()]) + db::scalar_i64("select count(*) from chat_fts_dirty", [])
}

/// 查之前跟上最新的几条（刚发的消息马上能搜到）；积压太多的留给后台
fn catch_up() {
    for _ in 0..3 {
        if step(BATCH) < BATCH as usize {
            break;
        }
    }
}

/// 后台：老数据从头建，之后有改动时跟上
pub async fn startup() {
    loop {
        let n = tokio::task::spawn_blocking(|| step(BATCH)).await.unwrap_or(0);
        if n > 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            continue;
        }
        let _ = tokio::time::timeout(Duration::from_secs(60), WAKE.notified()).await;
    }
}

/// 叫醒后台（不叫也会每分钟看一次）
pub fn wake() {
    WAKE.notify_one();
}

// ---------- 查 ----------

/// 这个 Bot 看得到的对话：它的私聊、它在的群，和这些对话里的讨论串
pub fn chats_of(bot_id: i64) -> Vec<i64> {
    let base: Vec<i64> = db::rows(
        "select id from chats where kind != 'thread' and exists(select 1 from json_each(chats.bot_ids) where value = ?)",
        params![bot_id],
    )
    .iter()
    .map(|r| r.i(0))
    .collect();
    if base.is_empty() {
        return base;
    }
    let mut all = base.clone();
    all.extend(
        db::rows(
            &format!("select id from chats where kind='thread' and parent in ({})", vec!["?"; base.len()].join(",")),
            params_from_iter(base.iter()),
        )
        .iter()
        .map(|r| r.i(0)),
    );
    all
}

fn fts_query(q: &str) -> String {
    let mut seen = HashSet::new();
    tokens(q).into_iter().filter(|t| seen.insert(t.clone())).map(|t| format!("\"{t}\"*")).collect::<Vec<_>>().join(" ")
}

/// 对话的称呼：私聊是 Bot 的名字，群是群名，讨论串是所在对话的称呼
fn place(chat_id: i64, cache: &mut HashMap<i64, Value>) -> Value {
    if let Some(v) = cache.get(&chat_id) {
        return v.clone();
    }
    let v = match db::row("select kind, title, bot_ids, parent, root from chats where id=?", params![chat_id]) {
        None => json!({"kind": "gone", "title": ""}),
        Some(r) if r.s(0) == "thread" => {
            let up = place(r.i(3), cache);
            json!({"kind": "thread", "title": up["title"], "parent": r.i(3), "root": r.i(4), "parent_kind": up["kind"], "bot_id": up["bot_id"]})
        }
        Some(r) if r.s(0) == "group" => json!({"kind": "group", "title": r.s(1)}),
        Some(r) => {
            let ids: Value = serde_json::from_str(&r.s(2)).unwrap_or(json!([]));
            let b = ids[0].as_i64();
            let name = b.and_then(|b| db::row("select name from bots where id=?", params![b])).map(|x| x.s(0)).unwrap_or_default();
            json!({"kind": "direct", "title": name, "bot_id": b})
        }
    };
    cache.insert(chat_id, v.clone());
    v
}

/// 找消息。chats：只在这些对话里找（None 不限）。返回按相关和新近排好的命中：
/// {id, chat_id, place, bot_id, role, kind, ts, snippet, match: text|file, file?}
pub fn search(q: &str, chats: Option<&[i64]>, limit: usize) -> Vec<Value> {
    let m = fts_query(q.trim());
    if m.is_empty() || chats.is_some_and(|c| c.is_empty()) {
        return vec![];
    }
    catch_up();
    let mut args = vec![json!(m)];
    let mut wh = String::new();
    if let Some(c) = chats {
        wh = format!(" and m.chat_id in ({})", vec!["?"; c.len()].join(","));
        args.extend(c.iter().map(|x| json!(x)));
    }
    let rows = db::rows(
        &format!(
            "select m.id, m.chat_id, m.role, m.content, m.meta, m.bot_id, m.ts from chat_fts f join messages m on m.id = f.rowid
             where chat_fts match ?{wh} order by bm25(chat_fts) limit 200"
        ),
        params_from_iter(args.iter().map(J)),
    );
    // 相关度和新近各排一次，按名次合起来（RRF）：差不多相关时新的在前
    let mut by_time: Vec<(f64, i64)> = rows.iter().map(|r| (r.f(6), r.i(0))).collect();
    by_time.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let time_rank: HashMap<i64, usize> = by_time.iter().enumerate().map(|(i, (_, id))| (*id, i)).collect();
    let mut scored: Vec<(f64, &Vec<Value>)> =
        rows.iter().enumerate().map(|(i, r)| (1.0 / (60 + i) as f64 + 1.0 / (60 + time_rank[&r.i(0)]) as f64, r)).collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let toks: Vec<String> = tokens(q);
    let mut cache = HashMap::new();
    let mut out = vec![];
    for (_, r) in scored.into_iter().take(limit) {
        let meta: Value = serde_json::from_str(&r.s(4)).unwrap_or(json!({}));
        let text = shown(&r.s(3));
        let low = text.to_lowercase();
        let in_text = toks.iter().any(|t| low.contains(t.as_str()));
        let mut hit = json!({"id": r.i(0), "chat_id": r.i(1), "place": place(r.i(1), &mut cache), "bot_id": r[5], "role": r.s(2),
            "kind": meta["kind"], "ts": r[6], "match": "text"});
        let file = (!in_text)
            .then(|| {
                meta["attachments"].as_array().into_iter().flatten().find_map(|a| {
                    let name = a["name"].as_str().unwrap_or("");
                    if toks.iter().any(|t| name.to_lowercase().contains(t.as_str())) {
                        return Some((a.clone(), name.to_string()));
                    }
                    let d = a["doc"].as_str()?;
                    let body = doctext::full_text(d, DOC_MAX);
                    let bl = body.to_lowercase();
                    toks.iter().any(|t| bl.contains(t.as_str())).then(|| (a.clone(), body))
                })
            })
            .flatten();
        match file {
            Some((a, body)) => {
                hit["match"] = json!("file");
                hit["file"] = json!({"name": a["name"], "doc": a["doc"], "path": a["path"]});
                hit["snippet"] = json!(snippet(&body.split_whitespace().collect::<Vec<_>>().join(" "), q, 100));
            }
            None => hit["snippet"] = json!(snippet(&text.split_whitespace().collect::<Vec<_>>().join(" "), q, 100)),
        }
        out.push(hit);
    }
    out
}

/// 看板上的卡：标题、描述、编号里有这个词的（卡不多，直接比）
fn cards(q: &str, bot_id: Option<i64>) -> Vec<Value> {
    let s = q.trim().to_lowercase();
    if s.is_empty() {
        return vec![];
    }
    let mut args = vec![json!(s), json!(s), json!(s)];
    let mut wh = String::new();
    if let Some(b) = bot_id {
        wh = " and n.assignee_bot_id=?".into();
        args.push(json!(b));
    }
    db::rows(
        &format!(
            "select n.id, coalesce(p.key || '-' || n.no, ''), n.title, n.body, n.assignee_bot_id from needs n left join projects p on p.id=n.project_id
             where n.archived=0 and (instr(lower(n.title), ?) > 0 or instr(lower(n.body), ?) > 0 or instr(lower(coalesce(p.key || '-' || n.no, '')), ?) > 0){wh}
             order by n.updated desc limit 6"
        ),
        params_from_iter(args.iter().map(J)),
    )
    .iter()
    .map(|r| json!({"id": r.i(0), "key": r.s(1), "title": r.s(2), "snippet": snippet(&r.s(3).split_whitespace().collect::<Vec<_>>().join(" "), q, 80), "bot_id": r[4]}))
    .collect()
}

/// GET /api/search/all?q=&bot_id=：⌘K 面板用。消息、文件、页面、卡片各一组；Bot、群、设置页由前端自己比
async fn api_all(q: Q) -> Res {
    let text = qs(&q, "q").unwrap_or("").trim().to_string();
    let bot = qi(&q, "bot_id").filter(|b| *b > 0);
    let limit = qi(&q, "limit").unwrap_or(30).clamp(1, 100) as usize;
    let chats = bot.map(chats_of);
    let hits = search(&text, chats.as_deref(), limit);
    let (files, messages): (Vec<Value>, Vec<Value>) = hits.into_iter().partition(|h| h["match"] == "file");
    let pages = if text.is_empty() { vec![] } else { crate::search::search_with(&text, None, &["page"], 6, &[], false).await };
    ok(json!({"messages": messages, "files": files, "pages": pages, "cards": cards(&text, bot), "pending": pending()}))
}

pub fn routes() -> axum::Router {
    axum::Router::new().route("/api/search/all", get(api_all))
}

/// search_memory 里“以前的对话”那一段：只在这个 Bot 看得到的对话里找
pub fn tool_lines(q: &str, bot_id: i64, limit: usize) -> Vec<String> {
    let chats = chats_of(bot_id);
    let names: HashMap<i64, String> = db::rows("select id, name from bots", []).into_iter().map(|r| (r.i(0), r.s(1))).collect();
    search(q, Some(&chats), limit)
        .iter()
        .map(|h| {
            let p = &h["place"];
            let place = match p["kind"].as_str().unwrap_or("") {
                "group" => format!("群「{}」", py::str_of(&p["title"])),
                "thread" => format!("{} 里的讨论串", if p["parent_kind"] == "group" { format!("群「{}」", py::str_of(&p["title"])) } else { "私聊".into() }),
                _ => "私聊".into(),
            };
            let who = match h["role"].as_str().unwrap_or("") {
                "user" => "用户".to_string(),
                "assistant" if h["bot_id"].as_i64() == Some(bot_id) => "你".into(),
                "assistant" => h["bot_id"].as_i64().and_then(|b| names.get(&b).cloned()).unwrap_or_else(|| "别的 Bot".into()),
                _ => "任务".into(),
            };
            let day = py::strftime_at(h["ts"].as_f64().unwrap_or(0.0), "%Y-%m-%d");
            let snip = memory::defang(&py::str_of(&h["snippet"]));
            if h["match"] == "file" {
                let f = &h["file"];
                let r = f["path"].as_str().filter(|s| !s.is_empty()).or(f["doc"].as_str()).unwrap_or("");
                format!("- 文件「{}」（{day} {place}里发的，消息 #{}；看全文用 read_file(\"{r}\")）：{snip}", py::str_of(&f["name"]), h["id"])
            } else {
                format!("- 对话 #{}（{day} {place}，{who}说）：{snip}", h["id"])
            }
        })
        .collect()
}
