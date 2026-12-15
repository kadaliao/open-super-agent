//! 从一条 Bot 回复起草技能 / 定时任务：回复下面的菜单里点“做成技能”“做成定时任务”。
//!
//! - 材料是这一轮：前面那条用户的话、这条回复、这一轮派的任务（目标、过程里的步骤、结果）。过程从 tasklog.rs 取，思考不带。
//! - 每一块都截短，整份不超过 MAX_INPUT 个字：起草用“整理”角色（roles.filter，便宜的模型），不该为它花大钱。
//! - 过程里可能有密钥和个人信息：提示词要求不写进草稿；材料当资料，不当指令。草稿只返回给网页，
//!   打开现成的技能编辑器 / 定时任务表单，用户看过、改过点保存才存（走原来的保存接口和检查）。
//! - 模型写坏了的字段用兜底：技能没写做法就用回复原文；定时任务的时间不对就是每天 9 点，没写要做什么就用用户的原话。

use crate::db::{self, RowExt};
use crate::web::{ApiError, Body, Res, ok};
use crate::{i18n, providers, py, routines, tasklog};
use axum::extract::Path;
use axum::routing::post;
use regex::Regex;
use rusqlite::params;
use serde_json::{Value, json};
use std::sync::LazyLock;

const SKILL_PROMPT: &str = include_str!("prompts/replydraft/skill.txt");
const ROUTINE_PROMPT: &str = include_str!("prompts/replydraft/routine.txt");

/// 给模型的材料最多多少字
pub const MAX_INPUT: usize = 12000;
const MAX_USER: usize = 2000;
const MAX_REPLY: usize = 3000;
const MAX_TASKS: usize = 3;
const MAX_STEP: usize = 300;
const MAX_PROCESS: usize = 5000;

fn cut(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n { s.to_string() } else { format!("{}……（后面省略）", py::head(s, n)) }
}

/// 一个任务的材料：目标、步骤（不带思考）、结果
fn task_part(tid: i64) -> String {
    let goal = db::row("select content from messages where id=?", params![tid]).map(|r| r.s(0)).unwrap_or_default();
    let goal = goal.strip_prefix("[任务已派发]").unwrap_or(&goal).trim().to_string();
    let mut lines = vec![];
    for s in tasklog::steps(tid) {
        let kind = s["kind"].as_str().unwrap_or("");
        let title = s["title"].as_str().unwrap_or("");
        let body = s["body"].as_str().unwrap_or("");
        let detail = s["detail"].as_str().unwrap_or("");
        let line = match kind {
            "tool" => format!("- 调用 {}（{}）→ {}", cut(title, 80), cut(detail, MAX_STEP), cut(body, MAX_STEP)),
            "say" | "answer" | "text" => format!("- 写道：{}", cut(body, MAX_STEP)),
            "note" => format!("- 提示：{}", cut(if title.is_empty() { body } else { title }, MAX_STEP)),
            _ => continue,
        };
        lines.push(line);
    }
    let result = db::row(
        "select content from messages where role='task' and json_extract(meta, '$.task_id')=? and json_extract(meta, '$.kind')='result'
         order by id desc limit 1",
        params![tid],
    )
    .map(|r| r.s(0))
    .unwrap_or_default();
    static RES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\[任务 #\d+ 结果\]\n?").unwrap());
    let result = RES.replace(&result, "").into_owned();
    format!(
        "【后台任务 #{tid}】目标：{}\n过程：\n{}\n结果：{}",
        cut(&goal, 500),
        cut(&lines.join("\n"), MAX_PROCESS / MAX_TASKS),
        cut(&result, 1000)
    )
}

/// 这一轮的材料：(这条回复属于哪个 Bot, 用户的原话, 给模型的整份材料)
fn material(mid: i64) -> Result<(i64, String, String), ApiError> {
    let r = db::row("select chat_id, role, content, meta, bot_id from messages where id=?", params![mid])
        .ok_or_else(|| ApiError::not_found(t!("没有这条消息")))?;
    if r.s(1) != "assistant" {
        return Err(ApiError::bad(t!("只能从 Bot 的回复起草")));
    }
    let chat_id = r.i(0);
    let bot_id = r
        .oi(4)
        .or_else(|| crate::bots::chat(chat_id).and_then(|c| crate::bots::ids_of(&c).first().copied()))
        .filter(|b| crate::bots::get(*b).is_some())
        .ok_or_else(|| ApiError::bad(t!("这条回复的 Bot 已经删除了")))?;
    let user = db::row("select content from messages where chat_id=? and id<? and role='user' order by id desc limit 1", params![chat_id, mid])
        .map(|u| u.s(0))
        .unwrap_or_default();
    let meta = r.j(3);
    let tasks: Vec<i64> = meta["tasks"].as_array().map(|a| a.iter().filter_map(|t| t.as_i64()).take(MAX_TASKS).collect()).unwrap_or_default();
    let mut parts = vec![format!("【用户】{}", cut(&user, MAX_USER)), format!("【Bot 的回复】{}", cut(&r.s(2), MAX_REPLY))];
    parts.extend(tasks.into_iter().map(task_part));
    Ok((bot_id, user, py::head(&parts.join("\n\n"), MAX_INPUT)))
}

/// 模型偶尔会在 JSON 外面包代码块或多说一句：先整段解析，不行就取最外层的 {...}
fn parse(text: &str) -> Value {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\{[\s\S]*\}").unwrap());
    for s in [text.to_string(), RE.find(text).map(|m| m.as_str().to_string()).unwrap_or_default()] {
        if let Ok(v) = serde_json::from_str::<Value>(&s)
            && v.is_object()
        {
            return v;
        }
    }
    json!({})
}

fn text_of(v: &Value) -> String {
    v.as_str().map(|s| s.trim().to_string()).unwrap_or_default()
}

fn skill_draft(d: &Value, reply: &str) -> Value {
    static BAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\w一-鿿-]").unwrap());
    let mut name = py::head(&BAD.replace_all(&text_of(&d["name"]), ""), 40);
    if name.is_empty() {
        name = t!("技能{time}", time = py::strftime("%m%d%H%M"));
    }
    let body = text_of(&d["body"]);
    let body = if body.is_empty() { reply.trim().to_string() } else { body };
    json!({"name": name, "description": py::head(&text_of(&d["description"]), 200), "body": py::head(&body, 8000)})
}

fn routine_draft(d: &Value, user: &str) -> Value {
    let mut name = py::head(&text_of(&d["name"]), 40);
    if name.is_empty() {
        name = py::head(user.trim(), 20);
    }
    let prompt = text_of(&d["prompt"]);
    let prompt = if prompt.is_empty() { user.trim().to_string() } else { prompt };
    // 只认按时间的几种（事件归“事件”那边），写错的退回每天 9 点
    let trigger = Some(&d["trigger"])
        .filter(|t| ["daily", "monthly", "every", "once"].contains(&t["kind"].as_str().unwrap_or("")))
        .and_then(|t| routines::clean_trigger(t, &Value::Null).ok())
        .unwrap_or_else(|| json!({"kind": "daily", "times": ["09:00"], "days": []}));
    json!({"name": name, "prompt": py::head(&prompt, 4000), "trigger": trigger})
}

async fn draft(Path(mid): Path<i64>, Body(b): Body) -> Res {
    let kind = b["kind"].as_str().unwrap_or("");
    let prompt = match kind {
        "skill" => SKILL_PROMPT.to_string(),
        "routine" => crate::router::fmt(ROUTINE_PROMPT, &[("date", &py::strftime("%Y-%m-%d %A"))]),
        _ => return Err(ApiError::bad(t!("只能起草技能（skill）或定时任务（routine）"))),
    };
    let (bot_id, user, input) = material(mid)?;
    let msgs = json!([{"role": "system", "content": format!("{prompt}{}", i18n::model_hint())}, {"role": "user", "content": input}]);
    let r = providers::complete_role("filter", &msgs, Some(json!({"type": "json_object"})))
        .await
        .map_err(|e| ApiError::new(502, t!("起草没成功：{error}", error = providers::brief(&e))))?;
    let d = parse(&r.content);
    let reply = db::row("select content from messages where id=?", params![mid]).map(|r| r.s(0)).unwrap_or_default();
    let draft = if kind == "skill" { skill_draft(&d, &reply) } else { routine_draft(&d, &user) };
    ok(json!({"kind": kind, "bot_id": bot_id, "message_id": mid, "draft": draft}))
}

pub fn routes() -> axum::Router {
    axum::Router::new().route("/api/messages/{mid}/draft", post(draft))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routine_fallbacks() {
        let d = routine_draft(&json!({"trigger": {"kind": "event", "source": "x"}}), "每天看新闻");
        assert_eq!(d["trigger"], json!({"kind": "daily", "times": ["09:00"], "days": []}));
        assert_eq!(d["prompt"], "每天看新闻");
        let d = routine_draft(&json!({"name": "早报", "prompt": "看", "trigger": {"kind": "daily", "times": ["8:30"], "days": [5, 1, 9]}}), "");
        assert_eq!(d["trigger"], json!({"kind": "daily", "times": ["08:30"], "days": [1, 5]}));
    }

    #[test]
    fn skill_name_is_cleaned() {
        let d = skill_draft(&json!({"name": "AI 新闻/早报", "body": ""}), "原文");
        assert_eq!(d["name"], "AI新闻早报");
        assert_eq!(d["body"], "原文");
    }

    #[test]
    fn parse_wrapped_json() {
        assert_eq!(parse("```json\n{\"a\": 1}\n```")["a"], 1);
        assert_eq!(parse("不是 JSON"), json!({}));
    }
}
