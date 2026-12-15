//! 备用模型和每个 Bot 自己的模型：这一轮对话、这个任务实际用哪个模型。
//!
//! - 一个角色（router / worker / reviewer / filter）的候选是一串：首选（Bot 自己选的，没选就是设置里的）在前，
//!   `roles.<角色>.fallbacks: [{provider, model}]` 跟在后面。服务被删了的跳过。没有备用时只有一个候选，行为和以前一样。
//! - 还没出字时出错，按 `decide` 判断换不换：额度或余额用完、限流（自己先快速再试一次；后面没有备用了才照 HTTP 客户端原来的次数重试）、5xx、连不上、超时、
//!   密钥无效、模型不存在就换；请求本身有问题的 400 不换。换下来的冷却一阵（对方说了时间就到那时，额度 1 小时，限流 1 分钟，
//!   其他按连续失败次数 30 秒、2 分钟、10 分钟、30 分钟），冷却记在内存里，重启就清了。
//! - 一轮对话、一个任务里换了就不换回来（`Run` 只往后找）；下一轮、下一个任务从首选开始挑第一个没在冷却的。
//!   都在冷却时仍用首选，出错照实报。
//! - 换过去以前把消息改成新模型能收的（`adapt`）：去掉上一个模型的 reasoning_content；新模型不能看图就去掉图片。
//!   角色的 thinking / reasoning_effort 只发给设置里那个模型本身，别的模型不一定认，发了会 400。
//!
//! 判断“换不换、冷却到几点”的是纯函数（`classify`、`decide`），单元测试在文件末尾。
//! 额度用完各家说法不同：402、429 insufficient_quota、403 余额不足、400 Arrearage、中文“余额不足 / 欠费”，参考了 crewbase（MIT）的分类。

use crate::providers::{self, ApiError, Client};
use crate::{config, db, media, py};
use parking_lot::Mutex;
use regex::Regex;
use rusqlite::params;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::LazyLock;

/// 出错的种类
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 额度或余额用完
    Quota,
    /// 限流
    Rate,
    /// 5xx、连不上、超时
    Down,
    /// 密钥无效、没有权限
    Auth,
    /// 没有这个模型
    Missing,
    /// 请求本身有问题：不换
    Bad,
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Kind::Quota => "quota",
            Kind::Rate => "rate",
            Kind::Down => "down",
            Kind::Auth => "auth",
            Kind::Missing => "missing",
            Kind::Bad => "bad",
        }
    }

    /// 给人看的原因（界面、任务过程里用）
    pub fn text(self) -> String {
        match self {
            Kind::Quota => t!("额度或余额用完了"),
            Kind::Rate => t!("请求太多，被限流了"),
            Kind::Down => t!("服务出故障或连不上"),
            Kind::Auth => t!("密钥无效或没有权限"),
            Kind::Missing => t!("没有这个模型"),
            Kind::Bad => t!("请求有问题"),
        }
    }
}

const QUOTA_WORDS: [&str; 22] = [
    "insufficient_quota",
    "quota",
    "billing",
    "credit balance",
    "insufficient balance",
    "insufficient_balance",
    "insufficient account balance",
    "balance is insufficient",
    "balance is not enough",
    "not enough balance",
    "insufficient credits",
    "out of credits",
    "exceeded your current",
    "payment required",
    "arrearage",
    "overdue",
    "spending limit",
    "usage limit",
    "regain access",
    "余额",
    "欠费",
    "额度",
];
const RATE_WORDS: [&str; 13] = [
    "rate limit",
    "rate_limit",
    "ratelimit",
    "too many requests",
    "per minute",
    "requests per",
    "tokens per",
    "rpm",
    "tpm",
    "concurrency",
    "频繁",
    "并发",
    "限流",
];
const MISSING_WORDS: [&str; 9] = [
    "model_not_found",
    "model not found",
    "no such model",
    "unknown model",
    "does not exist",
    "not exist",
    "invalid model",
    "模型不存在",
    "不存在该模型",
];
const AUTH_WORDS: [&str; 6] = ["invalid api key", "invalid_api_key", "incorrect api key", "api key not valid", "api_key_invalid", "authentication"];

fn has(low: &str, words: &[&str]) -> bool {
    words.iter().any(|w| low.contains(w))
}

/// 一次出错是哪种（纯函数）。status 是 None：连不上、超时
pub fn classify(status: Option<u16>, message: &str, code: &str) -> Kind {
    let low = format!("{message} {code}").to_lowercase();
    let quota = has(&low, &QUOTA_WORDS);
    match status {
        None => Kind::Down,
        Some(402) => Kind::Quota,
        Some(429) => {
            if low.contains("insufficient_quota") || low.contains("exceeded your current") {
                Kind::Quota
            } else if has(&low, &RATE_WORDS) {
                Kind::Rate
            } else if quota {
                Kind::Quota
            } else {
                Kind::Rate
            }
        }
        Some(401 | 403) => {
            if quota {
                Kind::Quota
            } else {
                Kind::Auth
            }
        }
        Some(404) => Kind::Missing,
        Some(s) if s >= 500 || s == 408 || s == 409 => {
            if quota && !has(&low, &RATE_WORDS) {
                Kind::Quota
            } else {
                Kind::Down
            }
        }
        Some(_) => {
            if quota && !has(&low, &RATE_WORDS) {
                Kind::Quota
            } else if has(&low, &MISSING_WORDS) {
                Kind::Missing
            } else if has(&low, &AUTH_WORDS) {
                Kind::Auth
            } else {
                Kind::Bad
            }
        }
    }
}

pub fn kind_of(e: &ApiError) -> Kind {
    classify(e.status, &e.message, &e.code)
}

/// 换下来的模型冷却到几点
#[derive(Clone, Debug, PartialEq)]
pub struct Cool {
    pub until: f64,
    pub kind: Kind,
    /// 没说恢复时间的连续失败次数（30 秒、2 分钟、10 分钟、30 分钟）
    pub strikes: u32,
}

const STEPS: [f64; 4] = [30.0, 120.0, 600.0, 1800.0];
/// 上次冷却结束后这么久没再出错，失败次数从头算
const FORGET_S: f64 = 1800.0;

/// 消息里写的恢复时间：“try again in 20s”“regain access on 2026-12-01 at 00:00 UTC”。返回 Unix 秒
pub fn reset_in(message: &str, now: f64) -> Option<f64> {
    static AGAIN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:try again|retry|wait)\s+(?:in|after)\s+(\d+(?:\.\d+)?)\s*(ms|milliseconds?|s|sec|secs|seconds?|m|min|mins|minutes?|h|hours?)\b").unwrap()
    });
    static DATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:regain access|resets?|reset at|available again)\s+(?:on|at)?\s*(\d{4}-\d{2}-\d{2})(?:\s+at\s+|T|\s+)?(\d{1,2}:\d{2})?").unwrap()
    });
    if let Some(c) = AGAIN.captures(message) {
        let n: f64 = c[1].parse().ok()?;
        let unit = c[2].to_lowercase();
        let secs = if unit.starts_with("ms") || unit.starts_with("milli") {
            n / 1000.0
        } else if unit.starts_with('h') {
            n * 3600.0
        } else if unit.starts_with('m') {
            n * 60.0
        } else {
            n
        };
        return Some(now + secs);
    }
    let c = DATE.captures(message)?;
    let at = c.get(2).map(|m| m.as_str()).unwrap_or("00:00");
    let t = chrono::NaiveDateTime::parse_from_str(&format!("{} {at}", &c[1]), "%Y-%m-%d %H:%M").ok()?;
    let ts = t.and_utc().timestamp() as f64;
    (ts > now).then_some(ts)
}

/// 出了这个错要不要换模型，换的话冷却到几点（纯函数）。prev 是这个模型上一次的冷却（可能已经过了）
pub fn decide(kind: Kind, retry_after: Option<f64>, reset_at: Option<f64>, now: f64, prev: Option<&Cool>) -> Option<Cool> {
    if kind == Kind::Bad {
        return None;
    }
    // 对方说了恢复时间：最多信一天
    let told = reset_at.or_else(|| retry_after.filter(|s| *s > 0.0).map(|s| now + s)).map(|t| t.min(now + 86400.0));
    let mut c = match (kind, told) {
        (_, Some(t)) => Cool { until: t, kind, strikes: 0 },
        (Kind::Quota, None) => Cool { until: now + 3600.0, kind, strikes: 0 },
        (Kind::Rate, None) => Cool { until: now + 60.0, kind, strikes: 0 },
        _ => {
            let n = match prev {
                Some(p) if p.strikes > 0 && now - p.until < FORGET_S => p.strikes + 1,
                _ => 1,
            };
            Cool { until: now + STEPS[(n as usize).min(STEPS.len()) - 1], kind, strikes: n }
        }
    };
    // 还在冷却的不缩短
    if let Some(p) = prev
        && p.until > c.until
    {
        c.until = p.until;
    }
    Some(c)
}

/// 一个 ApiError 的判断：decide 加上从报错里取恢复时间
pub fn decide_for(e: &ApiError, now: f64, prev: Option<&Cool>) -> Option<Cool> {
    decide(kind_of(e), e.retry_after, reset_in(&e.message, now), now, prev)
}

// ---------- 冷却（内存里） ----------
struct Cooling {
    cool: Cool,
    error: String,
}

static COOLING: LazyLock<Mutex<HashMap<(String, String), Cooling>>> = LazyLock::new(Default::default);

fn cooling(p: &str, m: &str) -> Option<Cool> {
    let c = COOLING.lock();
    c.get(&(p.to_string(), m.to_string())).map(|x| x.cool.clone()).filter(|x| x.until > py::now())
}

/// 设置里显示的：哪些在冷却、为什么、到几点
pub fn public() -> Vec<Value> {
    let now = py::now();
    let mut out: Vec<Value> = COOLING
        .lock()
        .iter()
        .filter(|(_, x)| x.cool.until > now)
        .map(|((p, m), x)| {
            json!({"provider": p, "model": m, "why": x.cool.kind.code(), "reason": x.cool.kind.text(), "until": x.cool.until.round(),
                   "error": x.error})
        })
        .collect();
    out.sort_by(|a, b| py::str_of(&a["provider"]).cmp(&py::str_of(&b["provider"])).then(py::str_of(&a["model"]).cmp(&py::str_of(&b["model"]))));
    out
}

/// “现在重试”：清掉一个模型的冷却
pub fn reset(p: &str, m: &str) {
    COOLING.lock().remove(&(p.to_string(), m.to_string()));
}

// ---------- 候选 ----------
/// 一个候选模型：哪个服务、哪个模型、调用时带的额外参数
#[derive(Clone, Debug)]
pub struct Cand {
    pub provider: String,
    pub model: String,
    pub kwargs: Map<String, Value>,
    /// 后面还有备用：额度用完不让 HTTP 客户端自己重试
    pub fast: bool,
    /// 后面还有能换的：自己最多再试一次，对方让等好几秒的也不等，马上换（不然一个连不上的服务要先等十几秒）
    pub more: bool,
}

impl Cand {
    pub fn client(&self) -> anyhow::Result<Client> {
        let mut c = Client::for_provider(&self.provider)?;
        c.quota_fast = self.fast;
        if self.more {
            c.retries = 1;
            c.max_wait = 3.0;
        }
        Ok(c)
    }
}

/// 每个 Bot 能自己选模型的角色
pub const BOT_ROLES: [&str; 2] = ["router", "worker"];

/// 字符串，别的（null、数字）当空
fn st(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

fn parse_models(raw: &Value) -> Value {
    let v: Value = raw.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or(json!({}));
    if v.is_object() { v } else { json!({}) }
}

/// Bot 存着的模型（bots.models 列）：{"router": {provider, model}, "worker": …}
pub fn bot_models(bot_id: i64) -> Value {
    parse_models(&db::scalar("select models from bots where id=?", params![bot_id]))
}

/// Bot 自己选的、服务还在的模型
pub fn bot_model(bot_id: i64, role: &str) -> Option<(String, String)> {
    if !BOT_ROLES.contains(&role) {
        return None;
    }
    let v = bot_models(bot_id);
    let (p, m) = (st(&v[role]["provider"]), st(&v[role]["model"]));
    (!p.is_empty() && !m.is_empty() && providers::exists(&p)).then_some((p, m))
}

/// 给 Bot 的接口（bots.models 列原样传进来）：每个角色选的是什么，选的服务被删了的标出来（退回跟随设置）
pub fn models_public(raw: &Value) -> Value {
    let v = parse_models(raw);
    let mut out = json!({});
    for r in BOT_ROLES {
        let (p, m) = (st(&v[r]["provider"]), st(&v[r]["model"]));
        if !p.is_empty() && !m.is_empty() {
            out[r] = json!({"provider": p, "model": m, "gone": !providers::exists(&p)});
        }
    }
    out
}

/// get_bot 里的一行：这个 Bot 对话、后台任务各用哪个模型（给模型看，中文）
pub fn bot_text(bot_id: i64) -> String {
    let v = bot_models(bot_id);
    let part = |r: &str, name: &str| {
        let (rp, rm) = config::role(r);
        let (p, m) = (st(&v[r]["provider"]), st(&v[r]["model"]));
        if p.is_empty() {
            format!("{name}跟随设置（{rp}/{rm}）")
        } else if !providers::exists(&p) {
            format!("{name}选的服务 {p} 已经删了，现在跟随设置（{rp}/{rm}）")
        } else {
            format!("{name}用 {p}/{m}（这个 Bot 自己选的）")
        }
    };
    format!("模型：{}；{}", part("router", "对话"), part("worker", "后台任务"))
}

/// 改 Bot 的模型：{"router": {provider, model} 或 null（跟随设置）, …}，没给的角色不动
pub fn set_bot_models(bot_id: i64, patch: &Value) -> Result<(), String> {
    let Some(o) = patch.as_object() else { return Err(t!("模型的格式不对")) };
    let mut cur = bot_models(bot_id);
    for (r, v) in o {
        if !BOT_ROLES.contains(&r.as_str()) {
            continue;
        }
        let (p, m) = (st(&v["provider"]).trim().to_string(), py::head(st(&v["model"]).trim(), 200));
        if v.is_null() || p.is_empty() {
            cur.as_object_mut().unwrap().remove(r);
            continue;
        }
        if !providers::exists(&p) {
            return Err(t!("没有这个模型服务：{name}", name = p));
        }
        if m.is_empty() {
            return Err(t!("模型名字不能为空"));
        }
        cur[r] = json!({"provider": p, "model": m});
    }
    let s = if cur.as_object().is_some_and(|o| o.is_empty()) { None } else { Some(py::dumps(&cur, true)) };
    db::exec("update bots set models=? where id=?", params![s, bot_id]);
    Ok(())
}

/// 设置里排的备用模型（服务被删了的、和前面重复的不算）
pub fn fallbacks(role: &str) -> Vec<(String, String)> {
    config::get(&format!("roles.{role}.fallbacks"))
        .as_array()
        .map(|a| a.iter().map(|f| (st(&f["provider"]), st(&f["model"]))).filter(|(p, m)| !p.is_empty() && !m.is_empty()).collect())
        .unwrap_or_default()
}

/// 一个角色（和 Bot）的候选，按顺序
pub fn chain(role: &str, bot: Option<i64>) -> Vec<Cand> {
    let (rp, rm) = config::role(role);
    let first = bot.and_then(|b| bot_model(b, role)).unwrap_or_else(|| (rp.clone(), rm.clone()));
    let mut list = vec![first];
    for (p, m) in fallbacks(role) {
        if providers::exists(&p) && !list.contains(&(p.clone(), m.clone())) {
            list.push((p, m));
        }
    }
    let n = list.len();
    list.into_iter()
        .enumerate()
        .map(|(i, (p, m))| {
            let kwargs = if p == rp && m == rm { config::call_kwargs(role) } else { Map::new() };
            Cand { provider: p, model: m, kwargs, fast: n > 1, more: i + 1 < n }
        })
        .collect()
}

/// 一轮对话或一个任务用哪个模型：开始时挑第一个没在冷却的，出错时往后换
pub struct Run {
    chain: Vec<Cand>,
    cur: usize,
    /// 首选为什么没用上（换了才有）
    why: Option<Kind>,
}

impl Run {
    pub fn new(role: &str, bot: Option<i64>) -> Run {
        let chain = chain(role, bot);
        let cur = chain.iter().position(|c| cooling(&c.provider, &c.model).is_none()).unwrap_or(0);
        let why = (cur > 0).then(|| cooling(&chain[0].provider, &chain[0].model).map(|c| c.kind)).flatten();
        Run { chain, cur, why }
    }

    pub fn cur(&self) -> &Cand {
        &self.chain[self.cur]
    }

    /// 出错了：要换就把当前的记进冷却、换到后面第一个没在冷却的，返回 true。没有备用、不该换、后面没有可换的都是 false
    pub fn switch(&mut self, e: &ApiError) -> bool {
        if self.chain.len() < 2 {
            return false;
        }
        let now = py::now();
        let key = (self.cur().provider.clone(), self.cur().model.clone());
        let prev = COOLING.lock().get(&key).map(|x| x.cool.clone());
        let Some(cool) = decide_for(e, now, prev.as_ref()) else { return false };
        let kind = cool.kind;
        COOLING.lock().insert(key, Cooling { cool, error: providers::explain(e, &e.origin) });
        match (self.cur + 1..self.chain.len()).find(|&i| cooling(&self.chain[i].provider, &self.chain[i].model).is_none()) {
            Some(i) => {
                self.cur = i;
                self.why = Some(kind);
                true
            }
            None => false,
        }
    }

    /// 同上，错误是 anyhow 的（不是调模型出的错就不换）
    pub fn switch_any(&mut self, e: &anyhow::Error) -> bool {
        e.downcast_ref::<ApiError>().is_some_and(|a| self.switch(a))
    }

    /// 等了一会儿再试（任务里的临时出错重试）：当前的还在冷却就往后找，后面都在冷却就回到首选
    pub fn after_wait(&mut self) {
        if self.chain.len() < 2 || cooling(&self.cur().provider, &self.cur().model).is_none() {
            return;
        }
        self.cur = (self.cur..self.chain.len()).find(|&i| cooling(&self.chain[i].provider, &self.chain[i].model).is_none()).unwrap_or(0);
        if self.cur == 0 {
            self.why = None;
        }
    }

    /// 调用成功：它能用了，清掉冷却和失败次数（都在冷却时用了首选、它又好了的也算）
    pub fn ok(&self) {
        if self.chain.len() > 1 {
            COOLING.lock().remove(&(self.cur().provider.clone(), self.cur().model.clone()));
        }
    }

    /// 换过模型的话：回复、任务结果下面那句小字（meta.switched）
    pub fn note(&self) -> Option<Value> {
        if self.cur == 0 {
            return None;
        }
        let c = self.cur();
        let title = providers::describe(&c.provider)["title"].clone();
        Some(json!({"provider": c.provider, "model": c.model, "title": title, "from": self.chain[0].model,
                    "why": self.why.map(|k| k.code()).unwrap_or("down")}))
    }

    /// 换到当前模型以前，把消息改成它能收的：去掉上一个模型的思考过程；不能看图就去掉图片
    pub fn adapt(&self, msgs: &mut [Value]) {
        for m in msgs.iter_mut() {
            if let Some(o) = m.as_object_mut() {
                o.remove("reasoning_content");
            }
        }
        let c = self.cur();
        if !media::can_see(&c.provider, &c.model) {
            media::strip_images(msgs);
        }
    }

    /// 这次换模型写进任务过程的一句
    pub fn switched_text(&self) -> String {
        let c = self.cur();
        t!("{from} {why}，换成 {to} 接着做", from = self.chain[0].model, why = self.why.unwrap_or(Kind::Down).text(), to = c.model)
    }
}

// ---------- 任务换过模型：结果下面那句小字 ----------
static TASK_NOTES: LazyLock<Mutex<HashMap<i64, Value>>> = LazyLock::new(Default::default);

pub fn note_task(task_id: i64, note: Option<Value>) {
    if let Some(n) = note {
        TASK_NOTES.lock().insert(task_id, n);
    }
}

pub fn take_task_note(task_id: i64) -> Option<Value> {
    TASK_NOTES.lock().remove(&task_id)
}

// ---------- 接口 ----------
pub fn routes() -> axum::Router {
    use axum::routing::{get, post};
    axum::Router::new().route("/api/models/cooling", get(api_cooling)).route("/api/models/cooling/reset", post(api_reset))
}

async fn api_cooling() -> crate::web::Res {
    crate::web::ok(json!({"cooling": public()}))
}

async fn api_reset(crate::web::Body(d): crate::web::Body) -> crate::web::Res {
    reset(&st(&d["provider"]), &st(&d["model"]));
    crate::web::ok(json!({"cooling": public()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(classify(Some(402), "Insufficient Balance", ""), Kind::Quota);
        assert_eq!(classify(Some(429), "You exceeded your current quota, please check your plan and billing details.", "insufficient_quota"), Kind::Quota);
        assert_eq!(classify(Some(429), "Rate limit reached for requests", "rate_limit_exceeded"), Kind::Rate);
        assert_eq!(classify(Some(429), "Requests rate limit exceeded", "Throttling.RateQuota"), Kind::Rate);
        assert_eq!(classify(Some(429), "", ""), Kind::Rate);
        assert_eq!(classify(Some(429), "您的账户已欠费，请充值后重试", "1113"), Kind::Quota);
        assert_eq!(classify(Some(429), "您当前使用该API的并发数过高", "1302"), Kind::Rate);
        assert_eq!(classify(Some(403), "Sorry, your account balance is insufficient", ""), Kind::Quota);
        assert_eq!(classify(Some(403), "余额不足", ""), Kind::Quota);
        assert_eq!(classify(Some(403), "You don't have permission", ""), Kind::Auth);
        assert_eq!(classify(Some(401), "Incorrect API key provided", "invalid_api_key"), Kind::Auth);
        assert_eq!(classify(Some(400), "Access denied, please make sure your account is in good standing.", "Arrearage"), Kind::Quota);
        assert_eq!(classify(Some(400), "Model Not Exist", ""), Kind::Missing);
        assert_eq!(classify(Some(400), "API key not valid. Please pass a valid API key.", ""), Kind::Auth);
        assert_eq!(classify(Some(400), "This model's maximum context length is 65536 tokens", ""), Kind::Bad);
        assert_eq!(classify(Some(400), "Invalid 'messages[1].content'", "invalid_request_error"), Kind::Bad);
        assert_eq!(classify(Some(422), "extra_forbidden", ""), Kind::Bad);
        assert_eq!(classify(Some(404), "The model `gpt-9` does not exist", "model_not_found"), Kind::Missing);
        assert_eq!(classify(Some(503), "Service Unavailable", "server_error"), Kind::Down);
        assert_eq!(classify(Some(500), "quota exceeded for this key", ""), Kind::Quota);
        assert_eq!(classify(None, "error sending request", ""), Kind::Down);
        assert_eq!(classify(Some(408), "", ""), Kind::Down);
    }

    #[test]
    fn cooldowns() {
        let now = 1000.0;
        assert_eq!(decide(Kind::Bad, None, None, now, None), None);
        assert_eq!(decide(Kind::Quota, None, None, now, None).unwrap().until, now + 3600.0);
        assert_eq!(decide(Kind::Rate, None, None, now, None).unwrap().until, now + 60.0);
        // 对方说了时间就到那时（最多一天）
        assert_eq!(decide(Kind::Rate, Some(7.0), None, now, None).unwrap().until, now + 7.0);
        assert_eq!(decide(Kind::Quota, None, Some(now + 50.0), now, None).unwrap().until, now + 50.0);
        assert_eq!(decide(Kind::Quota, Some(9e9), None, now, None).unwrap().until, now + 86400.0);
        // 其他按连续失败次数：30 秒、2 分钟、10 分钟、30 分钟，再多也是 30 分钟
        let mut prev: Option<Cool> = None;
        let mut t = now;
        for want in [30.0, 120.0, 600.0, 1800.0, 1800.0] {
            let c = decide(Kind::Down, None, None, t, prev.as_ref()).unwrap();
            assert_eq!(c.until - t, want);
            t = c.until + 1.0;
            prev = Some(c);
        }
        // 很久没出错：从头算
        let c = decide(Kind::Auth, None, None, t + FORGET_S + 10.0, prev.as_ref()).unwrap();
        assert_eq!(c.strikes, 1);
        // 还在冷却的不缩短
        let long = Cool { until: now + 3000.0, kind: Kind::Quota, strikes: 0 };
        assert_eq!(decide(Kind::Rate, None, None, now, Some(&long)).unwrap().until, now + 3000.0);
    }

    #[test]
    fn reset_times() {
        let now = 1_700_000_000.0;
        assert_eq!(reset_in("Please try again in 20s.", now), Some(now + 20.0));
        assert_eq!(reset_in("Rate limit reached. Please try again in 1.5 minutes", now), Some(now + 90.0));
        assert_eq!(reset_in("retry after 500ms", now), Some(now + 0.5));
        assert_eq!(reset_in("You will regain access on 2030-01-01 at 00:00 UTC.", now), Some(1_893_456_000.0));
        assert_eq!(reset_in("nothing here", now), None);
        let e = ApiError { retry_after: Some(5.0), ..ApiError::new(Some(429), "slow down".into(), false, String::new()) };
        assert_eq!(decide_for(&e, now, None).unwrap().until, now + 5.0);
    }
}
