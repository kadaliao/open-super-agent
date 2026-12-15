//! 引用：用户在网页上选中消息里的一段文字点“引用”（手机上从消息的菜单里引用整条），发出去的消息带 meta.quote {message_id, name, text}。
//!
//! - 只认这个对话里的消息（讨论串里也认上级对话的消息，被回复的那条就在那儿），别的对话的编号不认，免得把别处的话带进来。
//! - name 由这边按那条消息算：Bot 说的是 Bot 的名字，你说的是空（界面上显示“你”，给模型看是“用户自己”）。
//! - 引用的文字以网页选中的为准（选中的是显示出来的样子，和存的 Markdown 原文不完全一样），只截短，不和原文比对。
//! - 给模型看的那一句在 memory.rs 的 quote_line。

use crate::db::{self, RowExt};
use crate::{bots, py};
use rusqlite::params;
use serde_json::{Value, json};

pub const MAX_CHARS: usize = 1000;

/// 网页发来的 quote（{message_id, text}）→ 存进消息的 meta.quote；不认的返回 None
pub fn resolve(chat_id: i64, q: &Value) -> Option<Value> {
    let mid = py::to_int(&q["message_id"])?;
    let text = q["text"].as_str().map(str::trim).filter(|t| !t.is_empty())?;
    let chat = bots::chat(chat_id)?;
    let r = db::row("select chat_id, role, bot_id from messages where id=?", params![mid])?;
    let home = r.i(0);
    if home != chat_id && chat["parent"].as_i64() != Some(home) {
        return None;
    }
    let name = match (r.s(1).as_str(), r.oi(2)) {
        ("user", _) => String::new(),
        (_, Some(b)) => bots::get(b).map(|b| py::str_of(&b["name"])).unwrap_or_else(|| t!("已删除的 Bot")),
        // 私聊里没记 bot_id 的：就是这个私聊的 Bot
        _ => bots::ids_of(&chat).first().and_then(|b| bots::get(*b)).map(|b| py::str_of(&b["name"])).unwrap_or_default(),
    };
    Some(json!({"message_id": mid, "name": name, "text": py::head(text, MAX_CHARS)}))
}
