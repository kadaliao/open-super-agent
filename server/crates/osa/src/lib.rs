//! Open Super Agent 的服务端。各模块做什么见 docs/architecture.md 的“代码目录”，规则和约定写在各模块开头。
//! 语言包、应用清单、技能、模板、配方这些数据在仓库的 osa/ 下面，编译时编进来。

pub mod config;
pub mod db;
pub mod py;
pub mod runtime;
pub mod util;
#[macro_use]
pub mod i18n;
pub mod assets;
pub mod web;

pub mod applets;
pub mod artifacts;
pub mod approvals;
pub mod apps;
pub mod auth;
pub mod avatars;
pub mod backup;
pub mod board;
pub mod botadmin;
pub mod bots;
pub mod brief;
pub mod builtin;
pub mod catalog;
pub mod channels;
pub mod chatsearch;
pub mod computer;
pub mod consolidate;
pub mod dm;
pub mod docs;
pub mod doctext;
pub mod dsml;
pub mod events;
pub mod fallback;
pub mod generation;
pub mod groups;
pub mod images;
pub mod library;
pub mod localmodels;
pub mod mcp_client;
pub mod mcp_extras;
pub mod mcp_hub;
pub mod mcp_oauth;
pub mod mcpapps;
pub mod media;
pub mod memories;
pub mod memory;
pub mod netproxy;
pub mod observe;
pub mod outhooks;
pub mod outputs;
pub mod prices;
pub mod providers;
pub mod push;
pub mod quote;
pub mod registry;
pub mod relay;
pub mod reminders;
pub mod replydraft;
pub mod router;
pub mod routes;
pub mod routines;
pub mod sandbox;
pub mod search;
pub mod secrets;
pub mod security;
pub mod server;
pub mod settings;
pub mod skills;
pub mod sources;
pub mod stopreply;
pub mod task;
pub mod tasklog;
pub mod taskstore;
pub mod teach;
pub mod templates;
pub mod tools;
pub mod unfurl;
pub mod vault;
pub mod videos;
pub mod watchdog;
pub mod websearch;
pub mod worker;

/// 各模块自己的表
pub fn modules_migrate() {
    computer::migrate();
    events::migrate();
    routines::migrate();
    avatars::migrate();
    library::migrate();
    docs::migrate();
    search::migrate();
    unfurl::migrate();
    mcp_hub::migrate();
    skills::migrate();
    templates::migrate();
    channels::migrate();
    push::migrate();
    media::migrate();
    doctext::migrate();
    chatsearch::migrate();
    consolidate::migrate();
    board::migrate();
    taskstore::migrate();
    outhooks::migrate();
}

/// 后台循环（清理、刷新价格……）
pub fn background() {
    tokio::spawn(computer::idle_pauser());
    tokio::spawn(media::gc_loop());
    tokio::spawn(prices::price_loop());
    tokio::spawn(search::startup());
    tokio::spawn(chatsearch::startup()); // 老消息第一次在后台建索引，不卡启动
    tokio::spawn(consolidate::schedule_loop());
    videos::resume();
    tokio::spawn(board::watcher());
    tokio::spawn(reminders::run()); // 卡片到点提醒：起来先补发错过的
    brief::startup();
    tokio::spawn(taskstore::resume()); // 重启前在做的任务接着做
    outhooks::start();
}
