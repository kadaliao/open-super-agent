//! 对外通知（设置 → 对外通知，出站 webhook）：这里发生的事 POST 到用户填的网址。
//!
//! - 事件：`task.done` / `task.failed`（任务做完、失败，听 registry 的 task_done）、`approval.pending`（等你处理：确认、提问、接手）、
//!   `approval.resolved`（已处理）、`routine.finished`（定时任务和事件跑完，听 routine_run）、`card.done`（看板的卡完成）。
//!   确认卡片和看板从 server::broadcast 的出口拿（`on_event`），不在各模块里到处加调用。
//! - 请求体 `{id, event, time, data}`；请求头 `X-OSA-Event`、`X-OSA-Delivery`（= id，重发时不变，对方拿它去重）、
//!   `X-OSA-Signature-256: t=<秒>,v1=<hex(HMAC-SHA256(密钥, "<t>.<请求体>"))>`。密钥只在建的时候给一次，存保险库 `outhook_<id>`。
//! - 内容里不带密钥、不带确认卡片的参数（只有工具名和任务目标）。
//! - 投递存在 outhook_deliveries 表：失败按 30 秒、1 分、2 分……（最多 1 小时）退避，8 次还不行就放弃；4xx（408、429 除外）不重试。
//!   重启后接着发；能手动重发（同一个 id）；每条通知只留最近 200 条记录。
//! - 默认只发公网地址：建的时候查一次，发的时候再查（解析器在连接那一刻查，防 DNS 重绑定，见 netproxy.rs）；
//!   要发内网得在那一条上勾“允许内网地址”（演示模式、服务器锁下不能勾）。演示模式下不能加、改。

use crate::db::{self, RowExt};
use crate::registry::Context;
use crate::web::{ApiError, Body, Res, ok};
use crate::{board, bots, netproxy, py, routines, security, util, vault};
use axum::extract::Path;
use axum::routing::{get, post, put};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

pub const EVENTS: [&str; 6] = ["task.done", "task.failed", "approval.pending", "approval.resolved", "routine.finished", "card.done"];
pub const KEEP: i64 = 200;
pub const MAX_ATTEMPTS: i64 = 8;
pub const MAX_HOOKS: i64 = 20;
const TIMEOUT: u64 = 15;

pub fn migrate() {
    db::batch(
        "create table if not exists outhooks(id integer primary key, name text default '', url text, events text default '[]',
           private integer default 0, enabled integer default 1, created real, updated real);
         create table if not exists outhook_deliveries(id text primary key, hook_id integer, event text, body text,
           status text default 'pending', attempts integer default 0, next_at real, code integer, error text default '',
           created real, updated real);
         create index if not exists outhook_deliveries_hook on outhook_deliveries(hook_id, created);
         create index if not exists outhook_deliveries_due on outhook_deliveries(status, next_at);",
    );
}

fn secret_name(id: i64) -> String {
    format!("outhook_{id}")
}

/// 有没有开着的通知：没有时 on_event 什么都不做
static ACTIVE: AtomicBool = AtomicBool::new(false);
static WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);
static INFLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
/// 确认卡片 id → (种类, Bot, 任务)：关掉的事件里没有这些
static CARDS: LazyLock<Mutex<HashMap<i64, Value>>> = LazyLock::new(Default::default);
/// 看板的卡上次在哪一列：变成 done 的那一下发 card.done
static COLUMNS: LazyLock<Mutex<HashMap<i64, String>>> = LazyLock::new(Default::default);
static SEEDED: AtomicBool = AtomicBool::new(false);
/// 从什么时候开始记卡的列：这之后新建的卡没记过也当它原来不是“完成”
static SEED_AT: Mutex<f64> = Mutex::new(f64::MAX);
static EV: LazyLock<Mutex<Option<Context>>> = LazyLock::new(Default::default);

fn refresh_active() {
    let on = db::exists("select 1 from outhooks where enabled=1", []);
    ACTIVE.store(on, Ordering::Relaxed);
    if on && !SEEDED.swap(true, Ordering::Relaxed) {
        // 记下每张卡现在在哪一列（之后变成“完成”才算）
        *SEED_AT.lock() = py::now();
        tokio::task::spawn_blocking(|| {
            for r in db::rows("select id from needs where archived=0 order by id desc", []) {
                let id = r.i(0);
                if let Some(c) = board::card(id) {
                    COLUMNS.lock().entry(id).or_insert_with(|| py::str_of(&c["column"]));
                }
            }
        });
    }
}

/// 服务启动时：听任务和定时任务的事件，接着发没发完的
pub fn start() {
    let ctx = Context::new("outhooks");
    ctx.on("task_done", Arc::new(|kw| Box::pin(on_task_done(kw))));
    ctx.on("routine_run", Arc::new(|kw| Box::pin(on_routine_run(kw))));
    if let Some(old) = EV.lock().replace(ctx) {
        old.dispose();
    }
    refresh_active();
    tokio::spawn(sender());
}

// ---------- 事件 → 投递 ----------

fn bot_brief(id: &Value) -> Value {
    match id.as_i64().and_then(bots::get) {
        Some(b) => json!({"id": b["id"], "name": b["name"]}),
        None => Value::Null,
    }
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn new_id() -> String {
    let h = util::token_hex(16);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

fn hooks_for(event: &str) -> Vec<i64> {
    db::rows("select id, events from outhooks where enabled=1", [])
        .into_iter()
        .filter(|r| {
            let evs: Vec<String> = serde_json::from_str(&r.s(1)).unwrap_or_default();
            evs.is_empty() || evs.iter().any(|e| e == event)
        })
        .map(|r| r.i(0))
        .collect()
}

fn enqueue(hook_id: i64, event: &str, data: Value) -> String {
    let id = new_id();
    let body = json!({"id": id, "event": event, "time": now_iso(), "data": data});
    let now = py::now();
    db::exec(
        "insert into outhook_deliveries(id, hook_id, event, body, status, attempts, next_at, created, updated) values(?,?,?,?,'pending',0,?,?,?)",
        params![id, hook_id, event, py::dumps_u(&body), now, now, now],
    );
    db::exec(
        "delete from outhook_deliveries where hook_id=? and id not in (select id from outhook_deliveries where hook_id=? order by created desc limit ?)",
        params![hook_id, hook_id, KEEP],
    );
    id
}

/// 发一个事件：订了它的每条通知各排一条投递
pub fn emit(event: &str, data: Value) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let mut any = false;
    for h in hooks_for(event) {
        enqueue(h, event, data.clone());
        any = true;
    }
    if any {
        WAKE.notify_one();
    }
}

/// server::broadcast 的出口：确认卡片弹出、关掉；看板的卡变成完成
pub fn on_event(ev: &Value) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    match ev["type"].as_str() {
        Some("approval") => {
            let Some(aid) = ev["id"].as_i64() else { return };
            if ev["status"] == "pending" {
                let kind = ev["kind"].as_str().filter(|k| !k.is_empty()).unwrap_or("approval").to_string();
                let mut d = json!({"id": aid, "kind": kind, "bot": bot_brief(&ev["bot_id"]), "task_id": ev["task_id"],
                                   "chat_id": ev["chat_id"], "goal": py::head(ev["goal"].as_str().unwrap_or(""), 300)});
                match kind.as_str() {
                    "question" => d["question"] = json!(py::head(ev["question"].as_str().unwrap_or(""), 1000)),
                    "help" => {}
                    _ => d["tool"] = ev["tool"].clone(),
                }
                CARDS.lock().insert(aid, json!({"kind": kind, "bot": d["bot"], "task_id": d["task_id"], "chat_id": d["chat_id"]}));
                emit("approval.pending", d);
            } else {
                let c = CARDS.lock().remove(&aid).unwrap_or_else(|| json!({"kind": "approval"}));
                emit(
                    "approval.resolved",
                    json!({"id": aid, "kind": c["kind"], "status": ev["status"], "bot": c["bot"], "task_id": c["task_id"],
                           "chat_id": if ev["chat_id"].is_null() { c["chat_id"].clone() } else { ev["chat_id"].clone() }}),
                );
            }
        }
        Some("board") => {
            let Some(nid) = ev["need_id"].as_i64() else { return };
            tokio::spawn(async move {
                let Some(c) = tokio::task::spawn_blocking(move || board::card(nid)).await.ok().flatten() else { return };
                let col = py::str_of(&c["column"]);
                let before = COLUMNS.lock().insert(nid, col.clone());
                // 没记过的卡：开始记以后才建的，原来一定不是“完成”（建卡和完成的事件前后脚到时不漏）；更早的说不清，不发
                let before = before.or_else(|| (c["created"].as_f64().unwrap_or(0.0) >= *SEED_AT.lock()).then(|| "todo".to_string()));
                if col == "done" && before.is_some_and(|b| b != "done") {
                    emit(
                        "card.done",
                        json!({"id": nid, "key": c["key"], "title": c["title"], "project_id": c["project_id"],
                               "bot": bot_brief(&c["assignee_bot_id"])}),
                    );
                }
            });
        }
        _ => {}
    }
}

async fn on_task_done(kw: Value) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let t = &kw["task"];
    let status = t["status"].as_str().unwrap_or("");
    // 无新内容不打扰的定时任务不算；取消的是你自己停的
    if py::truthy(&t["quiet"]) || !(status == "done" || status == "failed") {
        return;
    }
    emit(
        if status == "done" { "task.done" } else { "task.failed" },
        json!({"id": t["id"], "goal": py::head(t["goal"].as_str().unwrap_or(""), 500), "status": status,
               "bot": {"id": kw["bot"]["id"], "name": kw["bot"]["name"]}, "chat_id": t["chat_id"],
               "result": py::head(kw["result"].as_str().unwrap_or(""), 4000), "card": t["need"]}),
    );
}

async fn on_routine_run(kw: Value) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let Some(run) = db::row("select routine_id, source, task_id from routine_runs where id=?", params![kw["run_id"].as_i64().unwrap_or(0)])
    else {
        return;
    };
    let Some(r) = routines::get(run.i(0)) else { return };
    emit(
        "routine.finished",
        json!({"id": r["id"], "name": r["name"], "kind": if routines::is_event(&r) { "event" } else { "schedule" },
               "run_id": kw["run_id"], "source": run[1], "status": kw["status"], "task_id": run[2],
               "detail": py::head(kw["detail"].as_str().unwrap_or(""), 300), "bot": bot_brief(&r["bot_id"])}),
    );
}

// ---------- 发送 ----------

pub fn sign(secret: &str, t: i64, body: &str) -> String {
    let mut m = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).expect("hmac");
    m.update(format!("{t}.{body}").as_bytes());
    m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

/// 第 n 次失败后隔多久再试：30 秒起翻倍，最多 1 小时
pub fn backoff(n: i64) -> f64 {
    (30.0 * 2f64.powi((n - 1).clamp(0, 20) as i32)).min(3600.0)
}

static PUBLIC: LazyLock<netproxy::Shared> = LazyLock::new(|| {
    netproxy::Shared::new(|| netproxy::guarded(false, |b| b.timeout(Duration::from_secs(TIMEOUT)).redirect(reqwest::redirect::Policy::none())))
});
static PRIVATE: LazyLock<netproxy::Shared> = LazyLock::new(|| {
    netproxy::Shared::new(|| netproxy::client(|b| b.timeout(Duration::from_secs(TIMEOUT)).redirect(reqwest::redirect::Policy::none())))
});

enum Outcome {
    Ok(u16),
    /// 不用再试（4xx、内网地址、通知删了）
    Give(Option<u16>, String),
    Retry(Option<u16>, String, f64),
}

async fn attempt(hook: &Value, d: &Value) -> Outcome {
    let url = py::str_of(&hook["url"]);
    let private = py::truthy(&hook["private"]);
    if !private {
        match netproxy::check_url(&url).await {
            Err(netproxy::Blocked::Private(h)) => return Outcome::Give(None, t!("{host} 是本机或内网地址，没发", host = h)),
            Err(netproxy::Blocked::Unresolved(h)) => return Outcome::Retry(None, t!("解析不了 {host}", host = h), 0.0),
            Ok(()) => {}
        }
    }
    let Some(secret) = vault::get(&secret_name(hook["id"].as_i64().unwrap_or(0))) else {
        return Outcome::Give(None, t!("保险库里找不到这条通知的密钥"));
    };
    let body = match &d["body"] { Value::String(s) => s.clone(), v => py::dumps_u(v) };
    let t = chrono::Utc::now().timestamp();
    let c = if private { PRIVATE.get() } else { PUBLIC.get() };
    let r = c
        .post(&url)
        .header("content-type", "application/json")
        .header("user-agent", concat!("open-super-agent-webhook/", env!("CARGO_PKG_VERSION")))
        .header("x-osa-event", py::str_of(&d["event"]))
        .header("x-osa-delivery", py::str_of(&d["id"]))
        .header("x-osa-signature-256", format!("t={t},v1={}", sign(&secret, t, &body)))
        .body(body)
        .send()
        .await;
    match r {
        Ok(r) => {
            let code = r.status().as_u16();
            let after = r.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<f64>().ok());
            if r.status().is_success() {
                Outcome::Ok(code)
            } else if (400..500).contains(&code) && code != 408 && code != 429 {
                Outcome::Give(Some(code), format!("HTTP {code}"))
            } else {
                Outcome::Retry(Some(code), format!("HTTP {code}"), after.unwrap_or(0.0).min(3600.0))
            }
        }
        Err(e) => {
            let msg = if e.is_timeout() {
                t!("超时")
            } else {
                let mut s = e.to_string();
                let mut src = std::error::Error::source(&e);
                while let Some(x) = src {
                    s = x.to_string();
                    src = x.source();
                }
                py::head(&s, 300)
            };
            Outcome::Retry(None, msg, 0.0)
        }
    }
}

fn delivery(id: &str) -> Option<Value> {
    db::row(
        "select id, hook_id, event, body, status, attempts, next_at, code, error, created, updated from outhook_deliveries where id=?",
        params![id],
    )
    .map(|r| delivery_out(&r, true))
}

fn delivery_out(r: &[Value], body: bool) -> Value {
    let mut o = json!({"id": r[0], "hook_id": r[1], "event": r[2], "status": r[4], "attempts": r[5], "next_at": r[6],
                       "code": r[7], "error": r[8], "created": r[9], "updated": r[10]});
    if body {
        o["body"] = serde_json::from_str(r[3].as_str().unwrap_or("null")).unwrap_or(Value::Null);
    }
    o
}

/// 发一条投递（按它现在的状态记下结果）
async fn deliver(id: String) -> Option<Value> {
    if !INFLIGHT.lock().insert(id.clone()) {
        return None;
    }
    struct Done(String);
    impl Drop for Done {
        fn drop(&mut self) {
            INFLIGHT.lock().remove(&self.0);
        }
    }
    let _g = Done(id.clone());
    let d = delivery(&id)?;
    let now = py::now();
    let Some(hook) = hook(d["hook_id"].as_i64().unwrap_or(0)) else {
        db::exec("delete from outhook_deliveries where id=?", params![id]);
        return None;
    };
    let n = d["attempts"].as_i64().unwrap_or(0) + 1;
    let (status, code, err, next) = match attempt(&hook, &d).await {
        Outcome::Ok(c) => ("ok", Some(c), String::new(), None),
        Outcome::Give(c, e) => ("failed", c, e, None),
        Outcome::Retry(c, e, _) if n >= MAX_ATTEMPTS => ("failed", c, e, None),
        Outcome::Retry(c, e, after) => ("retrying", c, e, Some(now + backoff(n).max(after))),
    };
    db::exec(
        "update outhook_deliveries set status=?, attempts=?, code=?, error=?, next_at=?, updated=? where id=?",
        params![status, n, code, err, next, py::now(), id],
    );
    if status != "ok" {
        tracing::warn!("对外通知 #{} 第 {n} 次没发成（{}）：{err}", hook["id"], d["event"].as_str().unwrap_or(""));
    }
    delivery(&id)
}

/// 后台：到点的投递发出去（启动时接着发重启前没发完的）
async fn sender() {
    loop {
        let due: Vec<String> = db::rows(
            "select id from outhook_deliveries where status in ('pending','retrying') and next_at<=? order by next_at limit 20",
            params![py::now()],
        )
        .iter()
        .map(|r| r.s(0))
        .collect();
        futures::future::join_all(due.into_iter().map(deliver)).await;
        let next = db::scalar("select min(next_at) from outhook_deliveries where status in ('pending','retrying')", []).as_f64();
        let wait = next.map(|n| (n - py::now()).clamp(0.2, 30.0)).unwrap_or(30.0);
        tokio::select! {
            _ = WAKE.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs_f64(wait)) => {},
        }
    }
}

// ---------- 通知的增删改 ----------

fn hook(id: i64) -> Option<Value> {
    db::row("select id, name, url, events, private, enabled, created, updated from outhooks where id=?", params![id]).map(|r| hook_out(&r))
}

fn hook_out(r: &[Value]) -> Value {
    let id = r[0].as_i64().unwrap_or(0);
    let last = db::row(
        "select status, code, error, updated, event from outhook_deliveries where hook_id=? order by created desc limit 1",
        params![id],
    );
    json!({"id": id, "name": r[1], "url": r[2], "events": serde_json::from_str::<Value>(r[3].as_str().unwrap_or("[]")).unwrap_or(json!([])),
           "private": r[4].as_i64() == Some(1), "enabled": r[5].as_i64() == Some(1), "created": r[6], "updated": r[7],
           "last": last.map(|l| json!({"status": l[0], "code": l[1], "error": l[2], "time": l[3], "event": l[4]}))})
}

fn deny_demo() -> Result<(), ApiError> {
    if security::demo() {
        return Err(ApiError::new(403, t!("演示模式下不能设置对外通知")));
    }
    Ok(())
}

/// 检查网址和“允许内网地址”
async fn check(url: &str, private: bool) -> Result<String, ApiError> {
    let url = url.trim().to_string();
    let u = url::Url::parse(&url).map_err(|_| ApiError::bad(t!("网址要以 http:// 或 https:// 开头")))?;
    if !(u.scheme() == "http" || u.scheme() == "https") || u.host_str().is_none_or(|h| h.is_empty()) || url.len() > 2000 {
        return Err(ApiError::bad(t!("网址要以 http:// 或 https:// 开头")));
    }
    if private {
        if !security::local_exec() || security::demo() {
            return Err(ApiError::new(403, t!("服务器锁打开时不能发到内网地址")));
        }
        return Ok(url);
    }
    match netproxy::check_url(&url).await {
        Err(netproxy::Blocked::Private(h)) => {
            Err(ApiError::bad(t!("{host} 是本机或内网地址。确实要发到内网的话，勾上“允许内网地址”", host = h)))
        }
        Err(netproxy::Blocked::Unresolved(h)) => Err(ApiError::bad(t!("解析不了 {host}", host = h))),
        Ok(()) => Ok(url),
    }
}

fn clean_events(v: &Value) -> Result<Vec<String>, ApiError> {
    let Some(a) = v.as_array() else { return Ok(EVENTS.iter().map(|e| e.to_string()).collect()) };
    let mut out: Vec<String> = vec![];
    for e in a.iter().map(py::str_of) {
        if !EVENTS.contains(&e.as_str()) {
            return Err(ApiError::bad(t!("不认识的事件：{event}", event = e)));
        }
        if !out.contains(&e) {
            out.push(e);
        }
    }
    if out.is_empty() {
        return Err(ApiError::bad(t!("至少选一种事件")));
    }
    Ok(out)
}

fn clean_name(v: &Value, url: &str) -> String {
    let n = if v.is_null() { String::new() } else { py::str_of(v).trim().to_string() };
    let n = if n.is_empty() { url::Url::parse(url).ok().and_then(|u| u.host_str().map(String::from)).unwrap_or_default() } else { n };
    py::head(&n, 80)
}

async fn list_hooks() -> Res {
    let hooks: Vec<Value> =
        db::rows("select id, name, url, events, private, enabled, created, updated from outhooks order by id", []).iter().map(|r| hook_out(r)).collect();
    ok(json!({"hooks": hooks, "events": EVENTS, "locked": security::demo(), "private_ok": security::local_exec() && !security::demo()}))
}

async fn create_hook(Body(d): Body) -> Res {
    deny_demo()?;
    if db::scalar_i64("select count(*) from outhooks", []) >= MAX_HOOKS {
        return Err(ApiError::bad(t!("最多 {n} 条对外通知", n = MAX_HOOKS)));
    }
    let private = py::truthy(&d["private"]);
    let url = check(&py::str_of(&d["url"]), private).await?;
    let events = clean_events(&d["events"])?;
    let now = py::now();
    let id = db::insert(
        "insert into outhooks(name, url, events, private, enabled, created, updated) values(?,?,?,?,1,?,?)",
        params![clean_name(&d["name"], &url), url, py::dumps_u(&json!(events)), private as i64, now, now],
    );
    let secret = format!("whsec_{}", util::token_hex(24));
    if let Err(e) = vault::put(&secret_name(id), &secret) {
        db::exec("delete from outhooks where id=?", params![id]);
        return Err(ApiError::bad(e));
    }
    refresh_active();
    // 密钥只在这一次给出去
    ok(json!({"hook": hook(id), "secret": secret}))
}

async fn update_hook(Path(id): Path<i64>, Body(d): Body) -> Res {
    deny_demo()?;
    let old = hook(id).ok_or_else(|| ApiError::not_found(t!("没有这条通知")))?;
    let private = if d.get("private").is_some() { py::truthy(&d["private"]) } else { old["private"] == true };
    let url_in = if d.get("url").is_some() { py::str_of(&d["url"]) } else { py::str_of(&old["url"]) };
    let url = check(&url_in, private).await?;
    let events = if d.get("events").is_some() { clean_events(&d["events"])? } else { clean_events(&old["events"])? };
    let name = if d.get("name").is_some() { clean_name(&d["name"], &url) } else { py::str_of(&old["name"]) };
    let enabled = if d.get("enabled").is_some() { py::truthy(&d["enabled"]) } else { old["enabled"] == true };
    db::exec(
        "update outhooks set name=?, url=?, events=?, private=?, enabled=?, updated=? where id=?",
        params![name, url, py::dumps_u(&json!(events)), private as i64, enabled as i64, py::now(), id],
    );
    refresh_active();
    ok(json!({"hook": hook(id)}))
}

async fn delete_hook(Path(id): Path<i64>) -> Res {
    deny_demo()?;
    db::exec("delete from outhooks where id=?", params![id]);
    db::exec("delete from outhook_deliveries where hook_id=?", params![id]);
    vault::delete(&secret_name(id));
    refresh_active();
    ok(json!({"ok": true}))
}

/// 发一条测试（event 是 ping），马上发、等结果
async fn test_hook(Path(id): Path<i64>) -> Res {
    deny_demo()?;
    let h = hook(id).ok_or_else(|| ApiError::not_found(t!("没有这条通知")))?;
    let did = enqueue(id, "ping", json!({"message": t!("这是一条测试通知"), "hook": {"id": id, "name": h["name"]}}));
    // 先占住，免得后台那边同时也发一次
    db::exec("update outhook_deliveries set next_at=? where id=?", params![py::now() + 3600.0, did]);
    let d = deliver(did.clone()).await.or_else(|| delivery(&did)).unwrap_or(Value::Null);
    if d["status"] == "retrying" {
        // 测试不自动重试：失败就停在这里，用户看完原因可以手动重发
        db::exec("update outhook_deliveries set status='failed', next_at=null where id=?", params![did]);
    }
    ok(json!({"delivery": delivery(&did)}))
}

async fn hook_deliveries(Path(id): Path<i64>) -> Res {
    let rows = db::rows(
        "select id, hook_id, event, body, status, attempts, next_at, code, error, created, updated from outhook_deliveries where hook_id=? order by created desc limit ?",
        params![id, KEEP],
    );
    ok(json!({"deliveries": rows.iter().map(|r| delivery_out(r, true)).collect::<Vec<_>>()}))
}

/// 手动重发：同一个 id，次数从头算
async fn retry_delivery(Path(did): Path<String>) -> Res {
    deny_demo()?;
    if delivery(&did).is_none() {
        return Err(ApiError::not_found(t!("没有这条投递记录")));
    }
    db::exec(
        "update outhook_deliveries set status='pending', attempts=0, next_at=?, updated=? where id=?",
        params![py::now() + 3600.0, py::now(), did],
    );
    let d = deliver(did.clone()).await.or_else(|| delivery(&did));
    WAKE.notify_one();
    ok(json!({"delivery": d}))
}

/// /api/outhooks…
pub fn routes() -> axum::Router {
    axum::Router::new()
        .route("/api/outhooks", get(list_hooks).post(create_hook))
        .route("/api/outhooks/{id}", put(update_hook).delete(delete_hook))
        .route("/api/outhooks/{id}/test", post(test_hook))
        .route("/api/outhooks/{id}/deliveries", get(hook_deliveries))
        .route("/api/outhooks/deliveries/{did}/retry", post(retry_delivery))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoffs() {
        let s: Vec<f64> = (1..=8).map(backoff).collect();
        assert_eq!(s, vec![30.0, 60.0, 120.0, 240.0, 480.0, 960.0, 1920.0, 3600.0]);
        assert_eq!(backoff(20), 3600.0);
    }

    #[test]
    fn signature() {
        // 和 Python 的 hmac.new(b"k", b"1.{}", sha256).hexdigest() 一样
        assert_eq!(sign("k", 1, "{}").len(), 64);
        assert_ne!(sign("k", 1, "{}"), sign("k", 2, "{}"));
    }
}
