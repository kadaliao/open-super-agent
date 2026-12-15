//! Instabox 后端：所有 Bot 共用一台 Firecracker 微虚拟机（agent-browser 模板）。
//!
//! 它是应用市场里的一个应用（instabox，type: builtin）：加上并启用了，设置 → 电脑 里才有“云电脑”可选；没加时 auto 不会选它。
//! 以前在电脑设置里填 Key、或者有环境变量就自动用的，升级以后换回默认的电脑，不自动加上这个应用（2026-12-04 用户的决定）。
//! API key：应用里填的（保险库 INSTABOX_API_KEY）优先，没填用环境变量 INSTABOX_API_KEY。INSTABOX_API_URL 可以换地址（测试用假服务）。
//! 需要的权限至少 machines:write。接口依据 https://api.instabox.sh/v1/openapi.json 和 Instabox 文档编写。

use super::base::{Backend, Computer, ComputerError, ExecResult, R, Vnc, check_enabled, err};
use crate::db::{self, RowExt};
use crate::{py, vault};
use async_trait::async_trait;
use rusqlite::params;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::Duration;

/// 保险库和环境变量里 API key 的名字（应用市场的字段 api_key 存进保险库也是这个名字）
pub const KEY: &str = "INSTABOX_API_KEY";
/// 应用市场里的名字
pub const APP: &str = "instabox";

pub fn api() -> String {
    std::env::var("INSTABOX_API_URL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "https://api.instabox.sh".into())
}

fn state_of(s: &str) -> &'static str {
    match s {
        "running" => "running",
        "suspended" | "suspending" => "paused",
        "stopped" | "stopping" => "stopped",
        "creating" | "starting" | "resuming" => "starting",
        "deleted" => "none",
        _ => "error",
    }
}

/// 应用市场里的云电脑加上了、也启用着
pub fn app_on() -> bool {
    crate::mcp_hub::all_apps_map().values().any(|a| a["catalog"] == APP && a["enabled"] == true)
}

/// 这个应用是不是云电脑（按清单认，不按名字）
pub fn is_app(name: &str) -> bool {
    crate::mcp_hub::get(name).is_some_and(|a| a["catalog"] == APP)
}

/// API key 从哪来：saved（应用里填的）/ env（环境变量）/ 空（没有）
pub fn key_source() -> &'static str {
    if vault::get(KEY).is_some_and(|v| !v.is_empty()) {
        "saved"
    } else if std::env::var(KEY).is_ok_and(|v| !v.is_empty()) {
        "env"
    } else {
        ""
    }
}

fn key() -> R<String> {
    vault::get(KEY).filter(|v| !v.is_empty()).or_else(|| std::env::var(KEY).ok().filter(|v| !v.is_empty())).ok_or_else(|| ComputerError(t!("还没填 Instabox 的 API Key")))
}

static HTTP: LazyLock<crate::netproxy::Shared> = LazyLock::new(|| {
    crate::netproxy::Shared::new(|| crate::netproxy::client(|b| b.connect_timeout(Duration::from_secs(60)).timeout(Duration::from_secs(660))))
});

/// 应用连上时（mcp_hub 调）：先试一下 key 能不能列出机器，不能用就报错（添加时不会加上）。
/// 记下的机器在这个账号里已经没有了（比如换了 key）就忘掉；没有记下的、账号里有以前给这里建的机器，就接着用那台
pub async fn start_app() -> Result<(), String> {
    let key = key().map_err(|e| e.0)?;
    let mut all: Vec<Value> = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let mut rb = HTTP.get().get(format!("{}/v1/machines", api())).header("X-API-Key", &key).timeout(Duration::from_secs(15));
        if let Some(c) = &cursor {
            rb = rb.query(&[("cursor", c)]);
        }
        let r = rb.send().await.map_err(|e| t!("连不上 Instabox：{error}", error = e.to_string()))?;
        let code = r.status().as_u16();
        if code == 401 || code == 403 {
            return Err(t!("Instabox 不认这个 API Key（{code}），权限里要有 machines:write", code = code));
        }
        let text = r.text().await.unwrap_or_default();
        if code >= 400 {
            return Err(format!("Instabox {code} {}", py::head(&text, 200)));
        }
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        all.extend(v["machines"].as_array().cloned().unwrap_or_default());
        cursor = v["nextCursor"].as_str().filter(|s| !s.is_empty()).map(String::from);
        if cursor.is_none() {
            break;
        }
    }
    let alive: Vec<&Value> = all.iter().filter(|m| !["deleting", "deleted"].contains(&m["state"].as_str().unwrap_or(""))).collect();
    let saved = db::row("select ref from computers where bot_id=0 and backend='instabox'", []).map(|r| r.s(0));
    if saved.as_ref().is_some_and(|mid| !alive.iter().any(|m| m["id"].as_str() == Some(mid.as_str()))) {
        db::exec("delete from computers where backend='instabox'", []);
    }
    if db::row("select ref from computers where bot_id=0 and backend='instabox'", []).is_none()
        && let Some(o) = alive.iter().find(|m| m["metadata"]["app"] == "open-super-agent").and_then(|m| m["id"].as_str())
    {
        db::exec("insert or replace into computers(bot_id, backend, ref) values(0, 'instabox', ?)", params![o]);
    }
    Ok(())
}

/// 云电脑正在被任务用着：返回谁在用（停用、删掉应用前看一眼）
pub fn busy() -> Option<String> {
    let c = super::existing().filter(|c| c.kind() == "instabox")?;
    let idle = {
        let s = c.st.lock();
        s.users.is_empty() && s.exclusive.is_empty()
    };
    if idle { None } else { Some(c.busy()) }
}

/// 应用加上、停用、删掉以后：设置里能选的电脑变了，告诉前端
pub async fn app_changed() {
    crate::server::broadcast(json!({"type": "settings_changed"}));
    crate::server::broadcast(json!({"type": "computer", "computer": super::public_state(0).await}));
}

/// 删掉这个应用之前：云电脑开着就先暂停（删掉以后保险库里的 key 也没了，就停不了了）。云端的机器不删
pub async fn before_remove() {
    if let Some(c) = super::existing().filter(|c| c.kind() == "instabox") {
        let _ = tokio::time::timeout(Duration::from_secs(30), c.pause()).await;
    }
}

/// 设置里记着“用云电脑”的话，换回自动（删掉应用时用：再加回来不会自己换过去）
pub fn forget_choice() {
    if crate::settings::saved_computer_backend().as_deref() == Some("instabox") {
        crate::settings::set_computer_backend("auto");
    }
}

pub struct Instabox {
    pub bot_id: i64,
    pub fixed: Option<String>,
    pub template: String,
    pub idle_seconds: i64,
    starting: tokio::sync::Mutex<()>,
}

impl Instabox {
    pub fn new(bot_id: i64, template: &str, idle_seconds: i64, fixed: Option<String>) -> Instabox {
        Instabox { bot_id, fixed, template: template.into(), idle_seconds, starting: tokio::sync::Mutex::new(()) }
    }

    pub fn machine_id(&self) -> Option<String> {
        if let Some(f) = &self.fixed {
            return Some(f.clone());
        }
        db::row("select ref from computers where bot_id=? and backend='instabox'", params![self.bot_id]).map(|r| r.s(0))
    }

    fn save_id(&self, mid: &str) {
        db::exec("insert or replace into computers(bot_id, backend, ref) values(?, 'instabox', ?)", params![self.bot_id, mid]);
    }

    async fn req(&self, method: reqwest::Method, path: &str, body: Option<Value>, idem: bool, timeout: Option<f64>) -> R<Value> {
        let mut rb = HTTP.get().request(method, format!("{}{path}", api())).header("X-API-Key", key()?);
        if idem {
            rb = rb.header("Idempotency-Key", uuid4());
        }
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        if let Some(t) = timeout {
            rb = rb.timeout(Duration::from_secs_f64(t));
        }
        let r = rb.send().await.map_err(|e| ComputerError(e.to_string()))?;
        let code = r.status().as_u16();
        let text = r.text().await.unwrap_or_default();
        if code >= 400 {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .map(|v| {
                    let e = &v["error"];
                    format!("{}: {}", py::str_of(&e["code"]), py::str_of(&e["message"]))
                })
                .unwrap_or_else(|| py::head(&text, 300));
            return err(format!("Instabox {code} {msg}"));
        }
        Ok(if text.is_empty() { json!({}) } else { serde_json::from_str(&text).unwrap_or(json!({})) })
    }

    async fn wait_op(&self, mut op: Value) -> R<Value> {
        while !["succeeded", "failed"].contains(&op["state"].as_str().unwrap_or("")) {
            op = self.req(reqwest::Method::GET, &format!("/v1/operations/{}?wait=25s", py::str_of(&op["id"])), None, false, Some(40.0)).await?;
        }
        if op["state"] == "failed" {
            return err(t!("Instabox 操作失败：{error}", error = op["error"].clone()));
        }
        Ok(op)
    }

    async fn desktop(&self, mid: &str, body: Value, timeout: Option<f64>) -> R<Value> {
        self.req(reqwest::Method::POST, &format!("/v1/machines/{mid}/desktop"), Some(body), false, timeout).await
    }
}

pub fn uuid4() -> String {
    let b: [u8; 16] = rand::random();
    let mut b = b;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[async_trait]
impl Backend for Instabox {
    fn kind(&self) -> &'static str {
        "instabox"
    }

    fn fixed_machine(&self) -> bool {
        self.fixed.is_some()
    }

    async fn status(&self, _c: &Computer) -> Value {
        let Some(mid) = self.machine_id() else {
            return json!({"state": "none", "detail": t!("还没有创建")});
        };
        match self.req(reqwest::Method::GET, &format!("/v1/machines/{mid}"), None, false, None).await {
            Err(e) => json!({"state": "error", "detail": e.0}),
            Ok(m) => {
                let s = m["state"].as_str().unwrap_or("");
                json!({"state": state_of(s), "detail": s, "machine_id": mid})
            }
        }
    }

    async fn start(&self, c: &Computer) -> R<()> {
        check_enabled()?;
        let _l = self.starting.lock().await;
        let st = self.status(c).await;
        let mut mid = self.machine_id();
        if st["state"] == "none" || mid.is_none() {
            let op = match self
                .req(
                    reqwest::Method::POST,
                    "/v1/machines",
                    Some(json!({"name": "osa-computer", "templateId": self.template, "autoSuspendAfterSeconds": self.idle_seconds,
                                "metadata": {"app": "open-super-agent", "role": "shared"}})),
                    true,
                    None,
                )
                .await
            {
                Ok(op) => op,
                Err(e) if e.0.contains(" 429 ") => {
                    return err(t!("Instabox 账号的机器数量到上限了（免费版只能有一台）。可以在电脑面板里选“用已有的电脑”，或者去 Instabox 删掉一台。"));
                }
                Err(e) => return Err(e),
            };
            let op = self.wait_op(op).await?;
            let m = py::str_of(&op["machineId"]);
            self.save_id(&m);
            mid = Some(m);
        } else if st["detail"] == "suspended" {
            let m = mid.clone().unwrap_or_default();
            let op = self.req(reqwest::Method::POST, &format!("/v1/machines/{m}/resume"), None, true, None).await?;
            self.wait_op(op).await?;
        } else if st["detail"] == "stopped" {
            let m = mid.clone().unwrap_or_default();
            let op = self.req(reqwest::Method::POST, &format!("/v1/machines/{m}/start"), None, true, None).await?;
            self.wait_op(op).await?;
        } else if st["state"] == "running" {
            let m = mid.clone().unwrap_or_default();
            self.req(reqwest::Method::POST, &format!("/v1/machines/{m}/wake"), Some(json!({})), false, None).await?;
        }
        let mid = mid.unwrap_or_default();
        let (w, h) = {
            let s = c.st.lock();
            (s.width, s.height)
        };
        let mut d = self.desktop(&mid, json!({"action": "start", "width": w, "height": h}), Some(100.0)).await?;
        if !py::truthy(&d["installed"]) {
            if !py::truthy(&d["installing"]) {
                self.desktop(&mid, json!({"action": "install"}), None).await?;
            }
            for _ in 0..120 {
                tokio::time::sleep(Duration::from_secs(3)).await;
                d = self.desktop(&mid, json!({"action": "status"}), None).await?;
                if py::truthy(&d["failed"]) {
                    return err(t!("桌面安装失败：{error}", error = py::head(&py::str_of(&d.get("log").cloned().unwrap_or(json!(""))), 300)));
                }
                if py::truthy(&d["installed"]) {
                    break;
                }
            }
            self.desktop(&mid, json!({"action": "start", "width": w, "height": h}), Some(100.0)).await?;
        }
        let r = self.exec(c, "mkdir -p /data/workspace; DISPLAY=:1 xdpyinfo 2>/dev/null | awk '/dimensions:/{print $2}'", 20, None).await?;
        if let Some((a, b)) = r.stdout.trim().split_once('x') {
            if let (Ok(a), Ok(b)) = (a.parse::<i64>(), b.parse::<i64>()) {
                let mut s = c.st.lock();
                s.width = a;
                s.height = b;
            }
        }
        Ok(())
    }

    async fn pause(&self, c: &Computer) -> R<()> {
        if let Some(mid) = self.machine_id() {
            if self.status(c).await["state"] == "running" {
                let op = self.req(reqwest::Method::POST, &format!("/v1/machines/{mid}/suspend"), None, true, None).await?;
                self.wait_op(op).await?;
            }
        }
        Ok(())
    }

    async fn exec(&self, _c: &Computer, cmd: &str, timeout: i64, stdin: Option<&str>) -> R<ExecResult> {
        let Some(mid) = self.machine_id() else {
            return err(t!("电脑还没创建"));
        };
        let mut body = json!({"cmd": cmd, "timeoutSeconds": timeout.clamp(1, 600), "cwd": "/data/workspace"});
        if let Some(s) = stdin {
            body["stdin"] = json!(s);
        }
        let r = self.req(reqwest::Method::POST, &format!("/v1/machines/{mid}/exec"), Some(body), false, Some((timeout + 30) as f64)).await?;
        Ok(ExecResult::new(
            py::to_int(&r["exitCode"]).unwrap_or(-1),
            r["stdout"].as_str().unwrap_or(""),
            r["stderr"].as_str().unwrap_or(""),
            py::truthy(&r["timedOut"]),
        ))
    }

    async fn read_bytes(&self, c: &Computer, path: &str, limit: usize) -> R<Vec<u8>> {
        let mid = self.machine_id().unwrap_or_default();
        let r = HTTP
            .get()
            .get(format!("{}/v1/machines/{mid}/files/content", api()))
            .query(&[("path", path)])
            .header("X-API-Key", key()?)
            .send()
            .await
            .map_err(|e| ComputerError(e.to_string()))?;
        let code = r.status().as_u16();
        if code == 404 {
            return err(t!("文件不存在：{path}", path = path));
        }
        if code >= 400 {
            return c.read_bytes_sh(path, limit).await;
        }
        let b = r.bytes().await.map_err(|e| ComputerError(e.to_string()))?;
        if b.len() > limit {
            return err(t!("文件太大"));
        }
        Ok(b.to_vec())
    }

    fn on_takeover(&self, _c: &Computer) {
        self.tell_desktop("takeover");
    }

    fn on_handback(&self, _c: &Computer) {
        self.tell_desktop("handback");
    }

    async fn open_vnc(&self, _c: &Computer) -> R<Vnc> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mid = self.machine_id().unwrap_or_default();
        let url = format!("{}/v1/machines/{mid}/vnc", api().replace("https://", "wss://").replace("http://", "ws://"));
        let mut req = url.into_client_request().map_err(|e| ComputerError(e.to_string()))?;
        req.headers_mut().insert("X-API-Key", key()?.parse().map_err(|_| ComputerError("bad key".into()))?);
        let (ws, _) = crate::netproxy::ws_connect(req, None).await.map_err(|e| ComputerError(e.to_string()))?;
        Ok(Vnc::Ws(Box::new(ws)))
    }

    async fn list_machines(&self, _c: &Computer) -> Option<R<Vec<Value>>> {
        Some(async {
            let mut out: Vec<Value> = vec![];
            let mut cursor: Option<String> = None;
            for _ in 0..10 {
                let path = match &cursor {
                    Some(c) => format!("/v1/machines?cursor={c}"),
                    None => "/v1/machines".into(),
                };
                let d = self.req(reqwest::Method::GET, &path, None, false, None).await?;
                out.extend(d["machines"].as_array().cloned().unwrap_or_default());
                cursor = d["nextCursor"].as_str().filter(|s| !s.is_empty()).map(String::from);
                if cursor.is_none() {
                    break;
                }
            }
            let cur = self.machine_id();
            Ok(out
                .into_iter()
                .filter(|m| !["deleting", "deleted"].contains(&m["state"].as_str().unwrap_or("")))
                .map(|m| {
                    json!({"id": m["id"], "name": m["name"].as_str().unwrap_or(""), "state": state_of(m["state"].as_str().unwrap_or("")),
                           "template": m["template"].as_str().unwrap_or(""), "created": m.get("createdAt").cloned().unwrap_or(Value::Null),
                           "ours": m["metadata"]["app"] == "open-super-agent", "current": m["id"].as_str() == cur.as_deref()})
                })
                .collect())
        }
        .await)
    }

    fn use_machine(&self, _c: &Computer, mid: &str) -> Option<R<()>> {
        if self.fixed.is_some() {
            return Some(err(t!("config.yaml 的 computer.instabox_machine 已经指定了机器，要换请先清空那一项")));
        }
        self.save_id(mid);
        Some(Ok(()))
    }
}

impl Instabox {
    fn tell_desktop(&self, action: &str) {
        let Some(mid) = self.machine_id() else { return };
        let Ok(k) = key() else { return };
        let action = action.to_string();
        tokio::spawn(async move {
            let _ = HTTP.get().post(format!("{}/v1/machines/{mid}/desktop", api())).header("X-API-Key", k).json(&json!({"action": action})).send().await;
        });
    }
}
