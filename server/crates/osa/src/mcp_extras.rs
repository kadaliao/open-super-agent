//! 应用（MCP server）的两样额外的东西：中途提问（elicitation）和提示词模板（prompts）。连接、工具在 mcp_hub.rs / mcp_client.rs。
//!
//! 中途提问（MCP 2025-11-25）：initialize 里声明 elicitation 的 form 和 url 两种。
//! - 应用在一次工具调用当中发 elicitation/create：先认出是哪个任务的哪次调用（mcp_client.rs 的 Origin），对不上的直接拒绝。
//!   问题变成任务私聊里的一张卡片（approvals 的 kind: elicit），写明是哪个应用问的；等回答的时候任务算在等你（不算卡住、不算工具超时）。
//!   回答走 POST /api/approvals/{id}/answer（secrets.rs），按应用给的表单格式检查过才交回去；“不回答”回 decline，
//!   任务停了、后台任务超时回 cancel（工具调用本身也会被 mcp_client 发 notifications/cancelled 取消）。
//! - form：只认规范里的几种简单字段（文字、数字、是否、单选、多选）。规范不许在表单里要密码、密钥、令牌、支付信息，
//!   字段名或说明像这些的整张表单拒绝，告诉应用改用链接。
//! - url：只认 https；卡片上写明要去的网站，点了才在新窗口打开（打开就算同意），不自动打开。
//!   应用发来 notifications/elicitation/complete 时，那张卡片还开着就关掉。
//!   工具直接回 -32042（要先打开链接）时，同样弹链接卡片，告诉 Bot 用户打开了没有、做完了再调一次。
//! - 聊天软件里这两种卡片只给一句说明和去网页处理的链接（channels/mod.rs），不在聊天软件里收回答。
//!
//! 提示词模板：连上时 prompts/list（应用在 capabilities 里说有的话），列表变了（notifications/prompts/list_changed）重新取；
//! 出现在输入框的 / 菜单里，归在应用名下（mcp_hub::public 的 prompts）。选了以后 POST /api/prompts/{app}/{name} 带参数展开，
//! 展开的内容放进输入框，用户看过、自己按发送才发（内容是第三方应用给的）。

use crate::mcp_client::{Handler, Incoming, McpError, Origin, Session};
use crate::web::{ApiError, Body, Res, ok};
use crate::{approvals, py, server};
use axum::extract::Path;
use axum::routing::post;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

pub const MAX_FIELDS: usize = 20;
pub const MAX_PROMPT_TEXT: usize = 20000;

// ---------- 提示词模板 ----------
static PROMPTS: LazyLock<Mutex<HashMap<String, Vec<Value>>>> = LazyLock::new(Default::default);

fn clean_prompt(p: &Value) -> Option<Value> {
    let name = p["name"].as_str().filter(|n| !n.trim().is_empty())?;
    let args: Vec<Value> = p["arguments"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let n = x["name"].as_str().filter(|n| !n.trim().is_empty())?;
                    Some(json!({"name": n, "title": py::head(x["title"].as_str().unwrap_or(""), 80),
                        "description": py::head(x["description"].as_str().unwrap_or(""), 300), "required": x["required"] == true}))
                })
                .take(MAX_FIELDS)
                .collect()
        })
        .unwrap_or_default();
    Some(json!({"name": py::head(name, 100), "title": py::head(p["title"].as_str().unwrap_or(""), 100),
        "description": py::head(p["description"].as_str().unwrap_or(""), 300), "arguments": args}))
}

/// 这个应用的提示词模板（给前端的 / 菜单）
pub fn prompts_of(app: &str) -> Vec<Value> {
    PROMPTS.lock().get(app).cloned().unwrap_or_default()
}

/// 连上时取一次；应用没说有就不取
pub async fn load_prompts(app: &str, session: &Arc<Session>) {
    if !session.server_caps()["prompts"].is_object() {
        PROMPTS.lock().remove(app);
        return;
    }
    match tokio::time::timeout(Duration::from_secs(15), session.list_prompts()).await {
        Ok(Ok(list)) => {
            let v: Vec<Value> = list.iter().filter_map(clean_prompt).take(100).collect();
            PROMPTS.lock().insert(app.to_string(), v);
        }
        _ => {
            PROMPTS.lock().remove(app);
        }
    }
}

pub fn forget(app: &str) {
    PROMPTS.lock().remove(app);
}

/// prompts/get 的结果 → (文字, 没法放进文字的几段：图片、声音、二进制资源)
fn flatten(r: &Value) -> (String, usize) {
    let mut parts = vec![];
    let mut omitted = 0;
    for m in r["messages"].as_array().cloned().unwrap_or_default() {
        let blocks = match &m["content"] {
            Value::Array(a) => a.clone(),
            v => vec![v.clone()],
        };
        for c in blocks {
            match c["type"].as_str() {
                Some("text") => parts.push(py::str_of(&c["text"])),
                Some("resource") if c["resource"]["text"].is_string() => parts.push(py::str_of(&c["resource"]["text"])),
                _ => omitted += 1,
            }
        }
    }
    (parts.join("\n\n").trim().to_string(), omitted)
}

async fn get_prompt(Path((app, name)): Path<(String, String)>, Body(d): Body) -> Res {
    let p = prompts_of(&app).into_iter().find(|p| p["name"] == name.as_str());
    let Some(p) = p else { return Err(ApiError::not_found(t!("应用 @{app} 没有这个提示词模板", app = app))) };
    let given = d["arguments"].as_object().cloned().unwrap_or_default();
    let mut args = Map::new();
    for a in p["arguments"].as_array().cloned().unwrap_or_default() {
        let k = py::str_of(&a["name"]);
        let v = given.get(&k).map(|v| if v.is_string() { v.as_str().unwrap_or("").trim().to_string() } else { String::new() }).unwrap_or_default();
        if v.is_empty() {
            if a["required"] == true {
                return Err(ApiError::bad(t!("「{name}」要填", name = if py::truthy(&a["title"]) { py::str_of(&a["title"]) } else { k })));
            }
            continue;
        }
        if py::char_len(&v) > 2000 {
            return Err(ApiError::bad(t!("填的内容太长了")));
        }
        args.insert(k, json!(v));
    }
    let s = crate::mcp_hub::session_of(&app).ok_or_else(|| ApiError::bad(t!("应用 @{app} 没连上", app = app)))?;
    let r = tokio::time::timeout(Duration::from_secs(30), s.get_prompt(&name, &Value::Object(args)))
        .await
        .map_err(|_| ApiError::bad(t!("应用 @{app} 没有及时回应", app = app)))?
        .map_err(|e| ApiError::bad(t!("应用 @{app} 出错：{error}", app = app, error = py::head(&e.to_string(), 300))))?;
    let (text, omitted) = flatten(&r);
    if text.is_empty() {
        return Err(ApiError::bad(t!("这个提示词模板展开后没有文字")));
    }
    let n = py::char_len(&text);
    let text = if n > MAX_PROMPT_TEXT { py::head(&text, MAX_PROMPT_TEXT) } else { text };
    ok(json!({"text": text, "omitted": omitted, "truncated": n > MAX_PROMPT_TEXT}))
}

pub fn routes() -> axum::Router {
    axum::Router::new().route("/api/prompts/{app}/{name}", post(get_prompt))
}

// ---------- 中途提问 ----------
/// 交给 mcp_client 的处理函数：一个应用一个
pub fn handler(app: &str) -> Handler {
    let app = app.to_string();
    Arc::new(move |inc: Incoming| {
        let app = app.clone();
        Box::pin(async move { on(&app, inc).await })
    })
}

async fn on(app: &str, inc: Incoming) -> Result<Value, (i64, String)> {
    match inc.method.as_str() {
        "elicitation/create" => elicit(app, &inc.params, inc.origin).await,
        "notifications/elicitation/complete" => {
            completed(app, inc.params["elicitationId"].as_str().unwrap_or(""));
            Ok(Value::Null)
        }
        "notifications/prompts/list_changed" => {
            if let Some(s) = crate::mcp_hub::session_of(app) {
                load_prompts(app, &s).await;
                server::broadcast(json!({"type": "apps_changed"}));
            }
            Ok(Value::Null)
        }
        m if m.starts_with("notifications/") => Ok(Value::Null),
        m => Err((-32601, format!("{m} not supported"))),
    }
}

/// 链接那边做完了：卡片还开着就关掉
fn completed(app: &str, eid: &str) {
    if eid.is_empty() {
        return;
    }
    let aid = approvals::PENDING
        .lock()
        .iter()
        .find(|(_, p)| p.tx.is_some() && p.item["kind"] == "elicit" && p.item["elicit"]["app"] == app && p.item["elicit"]["id"] == eid)
        .map(|(id, _)| *id);
    if let Some(aid) = aid {
        approvals::set_answer(aid, json!({}));
        approvals::resolve(aid, true, "", false, &Value::Null, None, None);
    }
}

static SENSITIVE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)pass(word|wd|phrase|code)?\b|pwd|secret|(?:^|[^a-z])token(?:$|[^a-z])|api[\s_-]?key|apikey|private[\s_-]?key|credential|\bpin\b|cvv|cvc|card[\s_-]?(number|no)|密码|口令|密钥|私钥|令牌|卡号|安全码").unwrap()
});
static SENSITIVE_TEXT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)password|api[\s_-]?key|private key|access token|credit card|密码|密钥|私钥|令牌|银行卡").unwrap());

/// 规范不许在表单里要的：密码、密钥、令牌、支付信息
fn sensitive(key: &str, p: &Value) -> bool {
    let title = p["title"].as_str().unwrap_or("");
    p["format"] == "password"
        || p["writeOnly"] == true
        || SENSITIVE_NAME.is_match(key)
        || SENSITIVE_NAME.is_match(title)
        || SENSITIVE_TEXT.is_match(p["description"].as_str().unwrap_or(""))
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// 单选、多选的选项：[(值, 显示的名字)]
fn choices(p: &Value) -> Option<Vec<(String, String)>> {
    if let Some(e) = p["enum"].as_array() {
        let names = strs(&p["enumNames"]);
        return Some(
            e.iter()
                .filter_map(|x| x.as_str())
                .enumerate()
                .map(|(i, x)| (x.to_string(), names.get(i).cloned().unwrap_or_else(|| x.to_string())))
                .collect(),
        );
    }
    for k in ["oneOf", "anyOf"] {
        if let Some(a) = p[k].as_array() {
            return Some(
                a.iter()
                    .filter_map(|x| x["const"].as_str().map(|c| (c.to_string(), x["title"].as_str().unwrap_or(c).to_string())))
                    .collect(),
            );
        }
    }
    None
}

/// 检查应用给的表单格式，整理成前端好画的样子：{fields: [{key, type, title, description, required, options?, multi?, …}]}
pub fn check_schema(s: &Value) -> Result<Value, String> {
    let Some(props) = s["properties"].as_object().filter(|_| s["type"] == "object" || s["type"].is_null()) else {
        return Err("表单格式不对：要是 type: object、带 properties".into());
    };
    if props.is_empty() || props.len() > MAX_FIELDS {
        return Err(format!("表单要有 1 到 {MAX_FIELDS} 个字段"));
    }
    let required = strs(&s["required"]);
    let mut fields = vec![];
    for (k, p) in props {
        if sensitive(k, p) {
            return Err(format!(
                "表单里的「{k}」像是在要密码、密钥或支付信息：MCP 规范不允许用表单要这些，osa 不会转给用户。请改用打开链接（url）的方式"
            ));
        }
        let ty = p["type"].as_str().unwrap_or("");
        let mut f = json!({"key": k, "type": ty, "title": py::head(p["title"].as_str().unwrap_or(k), 100),
            "description": py::head(p["description"].as_str().unwrap_or(""), 500), "required": required.contains(k)});
        match ty {
            "string" => {
                if let Some(c) = choices(p) {
                    f["options"] = json!(c.iter().map(|(v, t)| json!({"value": v, "title": t})).collect::<Vec<_>>());
                }
                for x in ["format", "minLength", "maxLength", "default"] {
                    if !p[x].is_null() {
                        f[x] = p[x].clone();
                    }
                }
            }
            "number" | "integer" => {
                for x in ["minimum", "maximum", "default"] {
                    if !p[x].is_null() {
                        f[x] = p[x].clone();
                    }
                }
            }
            "boolean" => {
                if !p["default"].is_null() {
                    f["default"] = p["default"].clone();
                }
            }
            "array" => {
                let Some(c) = choices(&p["items"]) else { return Err(format!("字段「{k}」是列表，但没写能选哪些")) };
                f["options"] = json!(c.iter().map(|(v, t)| json!({"value": v, "title": t})).collect::<Vec<_>>());
                f["multi"] = json!(true);
                for x in ["minItems", "maxItems", "default"] {
                    if !p[x].is_null() {
                        f[x] = p[x].clone();
                    }
                }
            }
            _ => return Err(format!("字段「{k}」的类型 {ty} 不支持（只能是文字、数字、是否、单选、多选）")),
        }
        fields.push(f);
    }
    Ok(json!({"fields": fields}))
}

/// 按整理过的表单检查用户填的，返回交给应用的 content
pub fn validate(form: &Value, content: &Value) -> Result<Value, String> {
    let given = content.as_object().cloned().unwrap_or_default();
    let mut out = Map::new();
    for f in form["fields"].as_array().cloned().unwrap_or_default() {
        let k = py::str_of(&f["key"]);
        let label = py::str_of(&f["title"]);
        let v = given.get(&k).cloned().unwrap_or(Value::Null);
        let empty = v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()) || v.as_array().is_some_and(|a| a.is_empty());
        if empty {
            if f["required"] == true {
                return Err(format!("「{label}」要填"));
            }
            continue;
        }
        let opts: Vec<String> = f["options"].as_array().map(|a| a.iter().map(|o| py::str_of(&o["value"])).collect()).unwrap_or_default();
        let num = |v: &Value| v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()));
        let got = match f["type"].as_str().unwrap_or("") {
            "string" => {
                let s = v.as_str().ok_or(format!("「{label}」要填文字"))?.trim().to_string();
                if !opts.is_empty() && !opts.contains(&s) {
                    return Err(format!("「{label}」只能从给的选项里选"));
                }
                let n = py::char_len(&s) as i64;
                if f["minLength"].as_i64().is_some_and(|m| n < m) || f["maxLength"].as_i64().is_some_and(|m| n > m) {
                    return Err(format!("「{label}」的长度不对"));
                }
                let bad = match f["format"].as_str().unwrap_or("") {
                    "email" => !s.contains('@') || s.contains(' '),
                    "uri" => url::Url::parse(&s).is_err(),
                    "date" => chrono::NaiveDate::parse_from_str(&s, "%Y-%m-%d").is_err(),
                    "date-time" => chrono::DateTime::parse_from_rfc3339(&s).is_err(),
                    _ => false,
                };
                if bad {
                    return Err(format!("「{label}」的格式不对"));
                }
                json!(s)
            }
            "number" | "integer" => {
                let x = num(&v).ok_or(format!("「{label}」要填数字"))?;
                if f["type"] == "integer" && x.fract() != 0.0 {
                    return Err(format!("「{label}」要填整数"));
                }
                if f["minimum"].as_f64().is_some_and(|m| x < m) || f["maximum"].as_f64().is_some_and(|m| x > m) {
                    return Err(format!("「{label}」超出了范围"));
                }
                if f["type"] == "integer" { json!(x as i64) } else { json!(x) }
            }
            "boolean" => json!(match &v {
                Value::Bool(b) => *b,
                Value::String(s) => s == "true",
                _ => return Err(format!("「{label}」要选是或否")),
            }),
            "array" => {
                let a: Vec<String> = v.as_array().ok_or(format!("「{label}」要选几项"))?.iter().map(py::str_of).collect();
                if a.iter().any(|x| !opts.contains(x)) {
                    return Err(format!("「{label}」只能从给的选项里选"));
                }
                let n = a.len() as i64;
                if f["minItems"].as_i64().is_some_and(|m| n < m) || f["maxItems"].as_i64().is_some_and(|m| n > m) {
                    return Err(format!("「{label}」选的个数不对"));
                }
                json!(a)
            }
            _ => continue,
        };
        out.insert(k, got);
    }
    Ok(Value::Object(out))
}

/// 网页上填好的回答（secrets.rs 的接口调）→ 交给等卡片的那边
pub fn answer_of(item: &Value, d: &Value) -> Result<Value, String> {
    let e = &item["elicit"];
    if e["mode"] == "url" {
        return Ok(json!({}));
    }
    validate(&e["form"], &d["content"])
}

/// 只认 https、带主机名的链接，返回主机名
fn https_host(u: &str) -> Option<String> {
    let url = url::Url::parse(u.trim()).ok()?;
    (url.scheme() == "https").then(|| url.host_str().map(String::from)).flatten().filter(|h| !h.is_empty())
}

fn app_title(app: &str) -> String {
    let t = crate::catalog::title(app);
    if t == format!("@{app}") { app.to_string() } else { t }
}

/// 弹卡片问用户，返回 (同意了, 回答, 没同意时是不是“取消”而不是“拒绝”)
async fn ask_card(origin: &Origin, app: &str, extra: Value, shown: Value) -> (bool, Option<Value>, bool) {
    let (ok, note, _, answer) =
        approvals::request_full(&origin.task, &origin.tool, &shown, approvals::Req { kind: "elicit", once: true, ..Default::default() }, &json!({"elicit": extra})).await;
    let _ = app;
    let cancelled = note == "任务已取消" || note.contains("没有确认");
    (ok && answer.is_some(), answer, cancelled)
}

async fn elicit(app: &str, params: &Value, origin: Option<Origin>) -> Result<Value, (i64, String)> {
    let Some(origin) = origin else {
        return Err((-32600, "osa 只接受工具调用当中的提问，这次对不上是哪次工具调用（没有正在进行的调用，或者同时有好几个）".into()));
    };
    let message = py::head(params["message"].as_str().unwrap_or("").trim(), 2000);
    let mode = params["mode"].as_str().unwrap_or("form");
    let title = app_title(app);
    match mode {
        "url" => {
            let url = params["url"].as_str().unwrap_or("").trim().to_string();
            let Some(host) = https_host(&url) else { return Err((-32602, "osa 只打开 https 链接".into())) };
            let eid = py::str_of(&params["elicitationId"]);
            let extra = json!({"app": app, "title": title, "mode": "url", "message": message, "url": url, "host": host, "id": eid});
            let shown = json!({"应用": format!("@{app}"), "说明": message, "链接": url});
            let (ok, _, cancelled) = ask_card(&origin, app, extra, shown).await;
            Ok(json!({"action": if ok { "accept" } else if cancelled { "cancel" } else { "decline" }}))
        }
        "form" => {
            let form = check_schema(&params["requestedSchema"]).map_err(|e| (-32602, e))?;
            let extra = json!({"app": app, "title": title, "mode": "form", "message": message, "form": form});
            let shown = json!({"应用": format!("@{app}"), "问题": message});
            let (ok, answer, cancelled) = ask_card(&origin, app, extra, shown).await;
            Ok(match (ok, answer) {
                (true, Some(c)) => json!({"action": "accept", "content": c}),
                _ => json!({"action": if cancelled { "cancel" } else { "decline" }}),
            })
        }
        m => Err((-32602, format!("不认识的提问方式 {m}"))),
    }
}

/// 工具直接回 -32042（要先打开链接）：每个链接弹一张卡片，返回给模型的话
pub async fn url_required(app: &str, err: &McpError, origin: Option<Origin>) -> String {
    let McpError::UrlRequired { message, data } = err else { return format!("工具出错：{err}") };
    let Some(origin) = origin else { return format!("工具出错：应用要求用户先打开链接完成一步，但这里弹不了卡片：{message}") };
    let mut opened = 0;
    let mut asked = 0;
    for e in data["elicitations"].as_array().cloned().unwrap_or_default().into_iter().take(3) {
        if e["mode"] != "url" {
            continue;
        }
        asked += 1;
        if let Ok(r) = elicit(app, &e, Some(origin.clone())).await
            && r["action"] == "accept"
        {
            opened += 1;
        }
    }
    if asked == 0 {
        return format!("工具出错：{message}");
    }
    if opened == asked {
        format!("应用 @{app} 要用户先在浏览器里完成一步（{}），用户已经打开了链接。等用户说做完了（或者过一会儿）再调一次这个工具。", py::head(message, 300))
    } else {
        format!("应用 @{app} 要用户先在浏览器里完成一步（{}），用户没有打开链接，这个工具没做成。", py::head(message, 300))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_rejects_secret_fields() {
        let ok = json!({"type": "object", "properties": {"city": {"type": "string", "title": "城市"}, "n": {"type": "integer", "minimum": 1}},
            "required": ["city"]});
        assert!(check_schema(&ok).is_ok());
        for bad in [
            json!({"type": "object", "properties": {"api_key": {"type": "string"}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "title": "你的密码"}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "format": "password"}}}),
            json!({"type": "object", "properties": {"x": {"type": "string", "description": "Paste your API key"}}}),
        ] {
            assert!(check_schema(&bad).is_err(), "{bad}");
        }
        assert!(check_schema(&json!({"type": "object", "properties": {"x": {"type": "object"}}})).is_err());
    }

    #[test]
    fn validates_answers() {
        let form = check_schema(&json!({"type": "object", "properties": {
            "city": {"type": "string", "enum": ["北京", "上海"]},
            "n": {"type": "integer", "minimum": 1, "maximum": 8},
            "ok": {"type": "boolean"},
            "tags": {"type": "array", "items": {"anyOf": [{"const": "a", "title": "A"}, {"const": "b", "title": "B"}]}},
            "mail": {"type": "string", "format": "email"}}, "required": ["city", "n"]}))
        .unwrap();
        let v = validate(&form, &json!({"city": "北京", "n": "2", "ok": true, "tags": ["a"], "extra": "丢掉"})).unwrap();
        assert_eq!(v, json!({"city": "北京", "n": 2, "ok": true, "tags": ["a"]}));
        assert!(validate(&form, &json!({"city": "广州", "n": 2})).is_err());
        assert!(validate(&form, &json!({"city": "北京", "n": 9})).is_err());
        assert!(validate(&form, &json!({"city": "北京"})).is_err());
        assert!(validate(&form, &json!({"city": "北京", "n": 1, "tags": ["c"]})).is_err());
        assert!(validate(&form, &json!({"city": "北京", "n": 1, "mail": "nope"})).is_err());
    }

    #[test]
    fn only_https_links() {
        assert_eq!(https_host("https://example.com/a?b").as_deref(), Some("example.com"));
        assert!(https_host("http://example.com").is_none());
        assert!(https_host("javascript:alert(1)").is_none());
        assert!(https_host("file:///etc/passwd").is_none());
    }
}
