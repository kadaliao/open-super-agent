//! 看板卡片的到期和提醒（卡片本身见 board.rs）。
//!
//! - `needs` 表的 `due`（到期）、`remind`（提醒时间）是时间戳。到点叫你的是提醒时间，没设提醒的叫在到期时间：
//!   一张卡同时有两个时，提醒时间就是“什么时候叫你”，到期只显示在看板上、简报里，不再另叫一次。
//! - 到点在负责的 Bot（没写或已删除的是主 Bot）的私聊里发一条提醒（role=task，meta.kind=reminder）：网页上是带按钮的卡片
//!   （完成、开始做、过会儿提醒），手机推送、聊天软件里是一段文字。同一轮里到点的几张合成一条。
//! - 发之前先把 `alarmed` 记成这次叫的时间：同一次提醒只发一次，重启也不重发；改了时间、过会儿提醒以后对不上，就会再叫。
//! - 服务停着时错过的，起来以后补发一次（多张合成一条）。归档、完成、取消的不叫，也记上 `alarmed`，拿回来时不补叫。
//! - 时间：Bot 和接口收的字符串是这台机器时区的本地时间 `YYYY-MM-DD HH:MM`（和定时任务一样）；网页传的是时间戳。
//!   夏令时开始时跳过的那一小时（不存在的时刻）挪到跳过之后，结束时重复的那一小时取前一次。
//! - 只是到点叫一声、没有事要跟进的，照旧用定时任务（once）；要记成一件事的用这里（工具 `add_need`）。

use crate::db::{self, RowExt};
use crate::registry::{Call, Out};
use crate::web::ApiError;
use crate::{board, bots, py, router, server};
use chrono::{Datelike, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeZone};
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::LazyLock;

/// “明天”“下周”过会儿提醒在几点
pub const SNOOZE_HOUR: u32 = 9;
/// 写成“现在”的时间（几十秒前）也收
const GRACE: f64 = 60.0;
/// 晚了这么多才发的（服务停着时错过的），提醒里写明本该几点
const LATE: f64 = 120.0;
const WEEK_ZH: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];

static WAKE: LazyLock<tokio::sync::Notify> = LazyLock::new(tokio::sync::Notify::new);

/// 卡片的时间改了：提醒的循环马上重新算下一次
pub fn wake() {
    WAKE.notify_one();
}

// ---------- 时间 ----------

/// 某个时区的墙上时间 → 时间戳。跳过的那一小时按跳过之前的时差算（02:30 → 03:30），重复的那一小时取前一次
pub fn local_ts<T: TimeZone>(tz: &T, n: NaiveDateTime) -> f64 {
    match tz.from_local_datetime(&n) {
        LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => {
            // 有的实现（系统时区的 chrono::Local）在重复的那一小时只给后一次：早一小时还是同一个墙上时间，就取早的
            let ts = t.timestamp();
            match tz.timestamp_opt(ts - 3600, 0).earliest() {
                Some(e) if e.naive_local() == n => (ts - 3600) as f64,
                _ => ts as f64,
            }
        }
        LocalResult::None => match tz.from_local_datetime(&(n - Duration::hours(3))).earliest() {
            Some(b) => (n - Duration::seconds(b.offset().fix().local_minus_utc() as i64)).and_utc().timestamp() as f64,
            None => n.and_utc().timestamp() as f64,
        },
    }
}

/// “2026-12-16 10:00”（也认 T 分隔、带秒）→ 时间戳
pub fn parse_local<T: TimeZone>(tz: &T, s: &str) -> Option<f64> {
    let s = s.trim().replace('T', " ");
    ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"].iter().find_map(|f| NaiveDateTime::parse_from_str(&s, f).ok()).map(|n| local_ts(tz, n))
}

fn naive<T: TimeZone>(tz: &T, ts: f64) -> NaiveDateTime {
    tz.timestamp_opt(ts.floor() as i64, 0).earliest().map(|t| t.naive_local()).unwrap_or_default()
}

#[derive(Debug, PartialEq)]
pub enum TimeErr {
    Format,
    Past(f64),
}

/// 时间参数：null、空、none 是去掉（Ok(None)）；数字是时间戳；字符串是本地时间。过去的时间不收
pub fn parse_time(v: &Value, now: f64) -> Result<Option<f64>, TimeErr> {
    let ts = match v {
        Value::Null => return Ok(None),
        Value::Number(n) => n.as_f64().filter(|x| *x > 0.0 && *x < 1e11).ok_or(TimeErr::Format)?,
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() || ["none", "null", "无", "不要"].contains(&t.to_lowercase().as_str()) {
                return Ok(None);
            }
            parse_local(&Local, t).ok_or(TimeErr::Format)?
        }
        _ => return Err(TimeErr::Format),
    };
    if ts < now - GRACE {
        return Err(TimeErr::Past(ts));
    }
    Ok(Some(ts))
}

/// 接口收的时间（报错按界面语言）。old：卡上原来的值，原样传回来的不算“过去的时间”
pub fn api_time(v: &Value, old: Option<f64>) -> Result<Option<f64>, ApiError> {
    match parse_time(v, py::now()) {
        Ok(x) => Ok(x),
        Err(TimeErr::Past(ts)) if old.is_some_and(|o| (o - ts).abs() < 1.0) => Ok(old),
        Err(TimeErr::Past(ts)) => Err(ApiError::bad(t!("{at} 已经过了，要选以后的时间", at = py::strftime_at(ts, "%Y-%m-%d %H:%M")))),
        Err(TimeErr::Format) => Err(ApiError::bad(t!("时间要写成 YYYY-MM-DD HH:MM，比如 2026-12-16 10:00"))),
    }
}

/// 给模型看的时间：2026-12-16 周三 10:00
pub fn when_zh(ts: f64) -> String {
    let n = naive(&Local, ts);
    format!("{} {} {}", n.format("%Y-%m-%d"), WEEK_ZH[n.weekday().num_days_from_monday() as usize], n.format("%H:%M"))
}

/// Bot 的工具收的时间（报错写给模型看：说清楚格式、现在几点）
pub fn tool_time(v: &Value, now: f64) -> Result<Option<f64>, String> {
    match parse_time(v, now) {
        Ok(x) => Ok(x),
        Err(TimeErr::Past(ts)) => Err(format!("{} 已经过了（现在是 {}），要写以后的时间", when_zh(ts), when_zh(now))),
        Err(TimeErr::Format) => {
            let eg = naive(&Local, now + 86400.0).date().format("%Y-%m-%d 10:00");
            Err(format!("格式不对：要写成本地时间 YYYY-MM-DD HH:MM（24 小时制），比如 {eg}；现在是 {}。去掉写 none", when_zh(now)))
        }
    }
}

/// 给模型看的一句：到期 …，提醒 …
pub fn times_line(due: Option<f64>, remind: Option<f64>) -> String {
    let mut parts = vec![];
    if let Some(d) = due {
        parts.push(format!("到期 {}", when_zh(d)));
    }
    if let Some(r) = remind {
        parts.push(format!("提醒 {}", when_zh(r)));
    }
    if parts.is_empty() { "没有到期和提醒时间".into() } else { parts.join("，") }
}

/// 给人看的时间：今天 10:00、明天 10:00、12-16 10:00（按界面语言）
pub fn when_text(ts: f64, now: f64) -> String {
    let (a, b) = (naive(&Local, ts), naive(&Local, now));
    let hm = a.format("%H:%M").to_string();
    let days = (a.date() - b.date()).num_days();
    match days {
        0 => t!("今天 {hm}", hm = hm),
        1 => t!("明天 {hm}", hm = hm),
        -1 => t!("昨天 {hm}", hm = hm),
        _ => format!("{} {hm}", a.format("%m-%d")),
    }
}

/// 某个时区里，now 所在那天的 0 点和第二天 0 点
pub fn day_of<T: TimeZone>(tz: &T, now: f64) -> (f64, f64) {
    let d = naive(tz, now).date();
    (local_ts(tz, d.and_time(NaiveTime::MIN)), local_ts(tz, (d + Duration::days(1)).and_time(NaiveTime::MIN)))
}

/// 这台机器时区里今天的 0 点和明天 0 点
pub fn today(now: f64) -> (f64, f64) {
    day_of(&Local, now)
}

/// 过会儿再提醒：1h 一小时后；tomorrow 明天 9 点；week 下周一 9 点
pub fn snooze_in<T: TimeZone>(tz: &T, kind: &str, now: f64) -> Option<f64> {
    let d: NaiveDate = naive(tz, now).date();
    let at = |d: NaiveDate| local_ts(tz, d.and_hms_opt(SNOOZE_HOUR, 0, 0).unwrap_or_default());
    match kind {
        "1h" => Some(now + 3600.0),
        "tomorrow" => Some(at(d + Duration::days(1))),
        "week" => Some(at(d + Duration::days(7 - d.weekday().num_days_from_monday() as i64))),
        _ => None,
    }
}

pub fn snooze_at(kind: &str, now: f64) -> Option<f64> {
    snooze_in(&Local, kind, now)
}

// ---------- 到点 ----------

/// 该叫的时间：有提醒时间用提醒时间，没有用到期时间
pub const ALARM: &str = "coalesce(remind, due)";

/// 提醒发到哪：负责的 Bot（还在、有私聊）的私聊，不然是主 Bot 的
fn target(assignee: Option<i64>) -> Option<(i64, i64)> {
    let chat = |b: &Value| b["chat_id"].as_i64().filter(|c| *c != 0).map(|c| (b["id"].as_i64().unwrap_or(0), c));
    assignee.and_then(bots::get).as_ref().and_then(chat).or_else(|| bots::primary().as_ref().and_then(chat))
}

/// 提醒里的一张卡：编号（没有的不写）+ 标题，有到期的带上
fn line(c: &Value, now: f64) -> String {
    let mut s = match c["key"].as_str() {
        Some(k) => format!("{k} {}", py::str_of(&c["title"])),
        None => py::str_of(&c["title"]),
    };
    if let Some(d) = c["due"].as_f64() {
        s += &if d < now { t!("（{when} 已到期）", when = when_text(d, now)) } else { t!("（{when} 到期）", when = when_text(d, now)) };
    }
    s
}

/// 看一遍到点的卡，该叫的发出去。返回发了几条提醒
pub fn check(now: f64) -> usize {
    let rows = db::rows(
        &format!(
            "select id, {ALARM} from needs where {ALARM} is not null and {ALARM} <= ? and (alarmed is null or alarmed != {ALARM}) order by {ALARM}, id"
        ),
        params![now],
    );
    // 对话 → (Bot, [(卡, 叫的时间)])
    let mut groups: BTreeMap<i64, (i64, Vec<(Value, f64)>)> = BTreeMap::new();
    for r in &rows {
        let (id, alarm) = (r.i(0), r.f(1));
        let Some(c) = board::card(id) else { continue };
        let ended = py::truthy(&c["archived"]) || c["column"] == "done" || c["column"] == "cancelled";
        if ended {
            mark(id, alarm);
            continue;
        }
        // 没有主 Bot（不该发生）：先不记，等有了再叫
        let Some((bot, chat)) = target(c["assignee_bot_id"].as_i64()) else { continue };
        groups.entry(chat).or_insert((bot, vec![])).1.push((c, alarm));
    }
    let mut sent = 0;
    for (chat, (bot, cards)) in groups {
        // 先记下，再发：发到一半服务停了，宁可少叫一次也不重复叫
        for (c, alarm) in &cards {
            mark(c["id"].as_i64().unwrap_or(0), *alarm);
        }
        let late = cards.iter().map(|x| x.1).fold(f64::MAX, f64::min);
        let mut text = if cards.len() == 1 {
            t!("⏰ 提醒：{card}", card = line(&cards[0].0, now))
        } else {
            let lines: Vec<String> = cards.iter().map(|(c, _)| format!("- {}", line(c, now))).collect();
            format!("{}\n{}", t!("⏰ 到点的卡（{n} 张）：", n = cards.len()), lines.join("\n"))
        };
        if now - late > LATE {
            text += &format!("\n{}", t!("（本该 {when} 提醒，那时服务没开着）", when = when_text(late, now)));
        }
        let items: Vec<Value> = cards
            .iter()
            .map(|(c, alarm)| json!({"id": c["id"], "key": c["key"], "title": c["title"], "due": c["due"], "remind": c["remind"], "alarm": alarm}))
            .collect();
        router::runtime(bot).add("task", &text, Some(chat), json!({"kind": "reminder", "needs": items}));
        sent += 1;
    }
    sent
}

fn mark(id: i64, alarm: f64) {
    db::exec("update needs set alarmed=? where id=?", params![alarm, id]);
    server::broadcast(json!({"type": "board", "need_id": id}));
}

/// 下一次要叫的时间（还没到的里面最早的）
fn next_alarm(now: f64) -> Option<f64> {
    db::scalar(
        &format!(
            "select min({ALARM}) from needs where archived=0 and status not in ('done', 'cancelled') and {ALARM} > ?
             and (alarmed is null or alarmed != {ALARM})"
        ),
        params![now],
    )
    .as_f64()
}

/// 后台循环：起来先补发错过的，之后睡到下一次该叫的时候（最多一分钟），卡片的时间改了马上醒
pub async fn run() {
    loop {
        let now = py::now();
        let n = check(now);
        if n > 0 {
            tracing::info!("卡片提醒：发了 {n} 条");
        }
        let wait = next_alarm(now).map(|t| (t - py::now()).clamp(0.2, 60.0)).unwrap_or(60.0);
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {}
            _ = WAKE.notified() => {}
        }
    }
}

// ---------- 工具 ----------

/// add_need(title, body?, due?, remind?, project?)：记一张待办卡，不派任务。到点提醒用户
pub async fn tool_add_need(c: Call) -> Out {
    let now = py::now();
    let a = &c.args;
    let due = match a.get("due").filter(|v| !v.is_null()).map(|v| tool_time(v, now)).transpose() {
        Ok(v) => v.flatten(),
        Err(e) => return format!("没记：due {e}").into(),
    };
    let remind = match a.get("remind").filter(|v| !v.is_null()).map(|v| tool_time(v, now)).transpose() {
        Ok(v) => v.flatten(),
        Err(e) => return format!("没记：remind {e}").into(),
    };
    let chat = if c.chat_id != 0 { c.chat_id } else { c.private_chat_id };
    match board::add_todo(c.bot_id(), chat, &c.arg_str("title"), &c.arg_str("body"), &c.arg_str("project"), due, remind) {
        Ok(card) => {
            let label = match card["key"].as_str() {
                Some(k) => format!("{k}「{}」", py::str_of(&card["title"])),
                None => format!("#{}「{}」", py::str_of(&card["id"]), py::str_of(&card["title"])),
            };
            let when = if due.is_none() && remind.is_none() {
                "没有设时间，不会提醒".to_string()
            } else {
                format!("{}，到点会在对话里提醒用户", times_line(due, remind))
            };
            format!("已记下待办卡片 {label}（没有派任务）：{when}。要改时间用 update_need 的 schedule").into()
        }
        Err(e) => format!("没记：{e}").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York;
    use chrono_tz::Asia::Shanghai;

    fn ny(s: &str) -> f64 {
        parse_local(&New_York, s).unwrap()
    }

    fn utc(ts: f64) -> String {
        chrono::DateTime::from_timestamp(ts as i64, 0).unwrap().format("%Y-%m-%d %H:%M").to_string()
    }

    #[test]
    fn remind_parse_formats() {
        assert_eq!(utc(parse_local(&Shanghai, "2026-12-16 10:00").unwrap()), "2026-12-16 02:00");
        assert_eq!(parse_local(&Shanghai, "2026-12-16T10:00"), parse_local(&Shanghai, "2026-12-16 10:00:00"));
        for bad in ["明天十点", "2026-12-16", "10:00", "2026/12/16 10:00", "2026-13-01 10:00", ""] {
            assert!(parse_local(&Shanghai, bad).is_none(), "{bad}");
        }
        let now = 1_800_000_000.0;
        assert_eq!(parse_time(&json!(null), now), Ok(None));
        assert_eq!(parse_time(&json!("none"), now), Ok(None));
        assert_eq!(parse_time(&json!(""), now), Ok(None));
        assert_eq!(parse_time(&json!(now + 10.0), now), Ok(Some(now + 10.0)));
        assert_eq!(parse_time(&json!(now - 30.0), now), Ok(Some(now - 30.0))); // 几十秒前算“现在”
        assert_eq!(parse_time(&json!(now - 3600.0), now), Err(TimeErr::Past(now - 3600.0)));
        assert_eq!(parse_time(&json!("下午三点"), now), Err(TimeErr::Format));
        assert_eq!(parse_time(&json!(true), now), Err(TimeErr::Format));
        assert_eq!(parse_time(&json!(-5), now), Err(TimeErr::Format));
        let e = tool_time(&json!("明天十点"), now).unwrap_err();
        assert!(e.contains("YYYY-MM-DD HH:MM") && e.contains("现在是"), "{e}");
        let e = tool_time(&json!(now - 86400.0), now).unwrap_err();
        assert!(e.contains("已经过了") && e.contains("现在是"), "{e}");
    }

    #[test]
    fn remind_dst() {
        // 纽约 2027-03-14 02:00 跳到 03:00：02:30 不存在，挪到 03:30（EDT，UTC-4）
        assert_eq!(utc(ny("2027-03-14 02:30")), "2027-03-14 07:30");
        assert_eq!(utc(ny("2027-03-14 03:30")), "2027-03-14 07:30");
        // 2027-11-07 01:00–02:00 重复：取前一次（EDT）
        assert_eq!(utc(ny("2027-11-07 01:30")), "2027-11-07 05:30");
        // 跨过夏令时，“明天 9 点”还是墙上的 9 点
        let before = ny("2027-03-13 22:00");
        assert_eq!(naive(&New_York, snooze_in(&New_York, "tomorrow", before).unwrap()).to_string(), "2027-03-14 09:00:00");
        assert_eq!(snooze_in(&New_York, "tomorrow", before).unwrap() - before, 10.0 * 3600.0); // 少了一小时
        let fall = ny("2027-11-06 22:00");
        assert_eq!(snooze_in(&New_York, "tomorrow", fall).unwrap() - fall, 12.0 * 3600.0); // 多了一小时
        // 一天的起止跟着时区走：那天只有 23 小时
        let (a, b) = day_of(&New_York, ny("2027-03-14 12:00"));
        assert_eq!(b - a, 23.0 * 3600.0);
    }

    #[test]
    fn remind_snooze() {
        let now = parse_local(&Shanghai, "2026-12-16 10:05").unwrap(); // 周三
        assert_eq!(snooze_in(&Shanghai, "1h", now), Some(now + 3600.0));
        assert_eq!(naive(&Shanghai, snooze_in(&Shanghai, "tomorrow", now).unwrap()).to_string(), "2026-12-17 09:00:00");
        assert_eq!(naive(&Shanghai, snooze_in(&Shanghai, "week", now).unwrap()).to_string(), "2026-12-21 09:00:00");
        let mon = parse_local(&Shanghai, "2026-12-21 08:00").unwrap();
        assert_eq!(naive(&Shanghai, snooze_in(&Shanghai, "week", mon).unwrap()).to_string(), "2026-12-28 09:00:00");
        assert_eq!(snooze_in(&Shanghai, "later", now), None);
    }
}
