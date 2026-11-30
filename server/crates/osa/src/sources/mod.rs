//! 内置的事件来源（registry::Source）。
//!
//! 写死的信息（标题、说明、参数、场景、示例）在 assets/sources.json（直接改），
//! 这里只写逻辑：check / parse / match / summary / validate。
//!
//! 每个模块用 sources() 返回自己的来源，register() 里的顺序就是目录里显示的顺序。
//! 写一个新来源：
//! - 文字（title、description、字段的 label / help / placeholder、场景）写中文，英文写进 osa/locales/en.json；
//!   场景里的 prompt 是给 Bot 的要求，也要翻（英文界面装的是英文的）。
//! - 联网用 util.rs 的 get()：只抓公网地址（和 fetch_url 一样挡内网）、限大小、自己跟跳转。
//! - poll 的 check 第一次（还没有 state）通常只记下现状；state 要能存成 JSON、别太大（几十 KB 以内）。
//! - 事件的 text 是给 Bot 看的，写清楚发生了什么、有链接给链接；太长的截断。

pub mod calendar;
pub mod earthquake;
pub mod epic_free;
pub mod files;
pub mod mail;
pub mod market;
pub mod feeds;
pub mod github_repo;
pub mod ip_change;
pub mod system;
pub mod util;
pub mod web;
pub mod weather;
pub mod webhook;

use crate::registry::{Context, Source};
use serde_json::Value;
use std::sync::LazyLock;

static META: LazyLock<Vec<Value>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../assets/sources.json")).expect("sources.json"));

/// 一个来源的骨架：写死的信息填好，逻辑留空
pub fn base(id: &str) -> Source {
    let meta = META.iter().find(|m| m["id"] == id).cloned().unwrap_or_else(|| panic!("assets/sources.json 里没有 {id}"));
    let mode = match meta["mode"].as_str() {
        Some("push") => crate::registry::PUSH,
        Some("poll") => crate::registry::POLL,
        _ => crate::registry::INTERNAL,
    };
    Source {
        id: id.into(),
        mode,
        meta,
        check: None,
        parse: None,
        matcher: None,
        validate: None,
        summary: None,
        available: None,
        owner: String::new(),
    }
}

pub fn register(ctx: &Context) {
    // 顺序就是目录里显示的顺序
    let mut all: Vec<Source> = vec![];
    all.extend(webhook::sources());
    all.extend(feeds::sources());
    all.extend(web::sources());
    all.extend(github_repo::sources());
    all.extend(mail::sources());
    all.extend(calendar::sources());
    all.extend(weather::sources());
    all.extend(earthquake::sources());
    all.extend(epic_free::sources());
    all.extend(market::sources());
    all.extend(files::sources());
    all.extend(ip_change::sources());
    all.extend(system::sources());
    for s in all {
        if let Err(e) = ctx.source(s) {
            tracing::error!("{e}");
        }
    }
}
