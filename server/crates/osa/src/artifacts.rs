//! Open Artifact（github.com/JimLiu/open-artifact）：Bot 做幻灯片、设计稿、白板、表格、文档这类“作品”，人在页面上看、改、评论。
//! 设计和来由见 docs/plans/open-artifact.md。
//!
//! 它是应用市场里的一个应用（清单 osa/catalog/apps/open-artifact.yaml，连接方式 builtin），由 mcp_hub 起停，
//! 工具照应用的规矩叫 <应用名>__Artifact / __ArtifactData / __ArtifactComments。
//! - 连接：起 `open-artifact harness --stdio --harness osa`（Harness API 的 stdio 桥，一行一条 JSON-RPC）。
//!   桥找不到 daemon 会自己起一个；daemon 重启了桥自己重连、重新挂上会话；桥退出（停用应用）daemon 留着给别人用。
//!   程序：OSA_ARTIFACT_BIN，PATH 上的 open-artifact（Docker 镜像装好的），都没有就 npx 固定版本（桌面 App，要 Node 22.18 以上）。
//! - 目录：桌面 App 用 Open Artifact 默认的 ~/.agents/open-artifact，和用户自己的 Claude Code、Codex 共用一个 daemon；
//!   别的（服务器）没设 OPEN_ARTIFACT_HOME 时放在数据目录下：open-artifact/ 是它的设置和密钥，作品在旁边的 artifacts/。
//! - 会话：每个 Bot 一个（session = bot-<id>，workspace = 工作文件夹），谁建的作品归谁，页面上的评论只叫醒它。
//! - 写文件：Bot 自己的文件工具写在它的电脑上（服务器上是云电脑），写不到作品的文件夹，所以一律用 Artifact {action: "publish", url, files}。
//! - 叫醒：daemon 调 wake.deliver，马上回 delivered，排进这个 Bot 的队列，在它的私聊里叫醒（kind = artifact）。
//!   这一轮没在评论串里回复的，把回复发进去；派了任务的，任务做完把结果发进去（和以前的文档评论一样）。
//! - 结果太长（建作品时带的类型说明有几万字）：Worker 每个工具结果只留 8000 字，这里分段存着，Bot 用 action: "more" 往下读。

use crate::dm::{Turn, Woke};
use crate::registry::{self, Call, Context, Out, ROUTER, Tool, WORKER};
use crate::{bots, config, db, memory, py, security, server};
use parking_lot::Mutex;
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

/// npx 时装的版本（Docker 镜像里装的版本写在 Dockerfile.rust，两处一起改）
pub const VERSION: &str = "0.21.0";
const TOOLS: [&str; 3] = ["Artifact", "ArtifactData", "ArtifactComments"];
/// 对话里也给的工具：被评论叫醒的那一轮要能读评论、回复
const ROUTER_TOOLS: [&str; 1] = ["ArtifactComments"];
/// 分段时每段多少字（Worker 每个工具结果只留 8000 字）
const PAGE: usize = 7000;
const RULES: &str = "在 Open Super Agent 里用 Open Artifact 的规矩（优先于下面的说明）：\n\
- 你没有能写作品文件夹的文件工具（computer_* 写在另一台电脑上）。下面的说明让你“用自己的文件工具写进 root”的地方，一律改用 {Artifact} {action: \"publish\", url, files: {\"相对路径\": \"内容\"}}，一次可以写多个文件；要改的文件先用 read 读出来再整份写回去。类型说明要你用 call 的动作写（比如文档）或者用 {ArtifactData} 写的，照它说的做。\n\
- 写完跑一次检查（{Artifact} {action: \"call\", url, name: \"check\"}），按它说的改好。\n\
- 你没有内置浏览器，不用 open：把作品的地址（view_url）给用户，用户自己点开。\n\
- 结果太长时会分段，结果末尾写着怎么用 action: \"more\" 读下一段；类型说明一定要读完再动手。";

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value, String>>>>>;

/// 一条到 stdio 桥的连接
pub struct Bridge {
    next: AtomicI64,
    pending: Pending,
    out: mpsc::UnboundedSender<Value>,
    closed: watch::Receiver<bool>,
    child: Mutex<Option<tokio::process::Child>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// 桥的标准错误最后一段：没连上时报给用户
    stderr: Arc<Mutex<String>>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        for t in self.tasks.lock().drain(..) {
            t.abort();
        }
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.start_kill();
        }
    }
}

impl Bridge {
    async fn spawn(program: &str, args: &[String]) -> Result<Arc<Bridge>, String> {
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(args)
            .args(["harness", "--stdio", "--harness", "osa"])
            .env_remove("OSA_PASSWORD")
            .envs(home_env())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().map_err(|e| t!("启动 {program} 失败：{e}", program = program, e = e.to_string()))?;
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let mut err = child.stderr.take().ok_or("no stderr")?;
        let pending: Pending = Default::default();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
        let (closed_tx, closed_rx) = watch::channel(false);
        let stderr: Arc<Mutex<String>> = Default::default();
        let mut tasks = vec![];
        tasks.push(tokio::spawn(async move {
            while let Some(m) = out_rx.recv().await {
                let mut line = serde_json::to_string(&m).unwrap_or_default();
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        }));
        let tail = stderr.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let s = String::from_utf8_lossy(&buf[..n]).to_string();
                tracing::debug!("open-artifact: {}", s.trim_end());
                let mut t = tail.lock();
                t.push_str(&s);
                *t = py::tail(&t, 2000);
            }
        }));
        let p = pending.clone();
        let back = out_tx.clone();
        tasks.push(tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    incoming(v, &p, &back);
                }
            }
            let _ = closed_tx.send(true);
            for (_, tx) in p.lock().drain() {
                let _ = tx.send(Err(t!("和 Open Artifact 的连接断了")));
            }
        }));
        Ok(Arc::new(Bridge {
            next: AtomicI64::new(1),
            pending,
            out: out_tx,
            closed: closed_rx,
            child: Mutex::new(Some(child)),
            tasks: Mutex::new(tasks),
            stderr,
        }))
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().insert(id, tx);
        if self.is_closed() || self.out.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).is_err() {
            self.pending.lock().remove(&id);
            return Err(t!("和 Open Artifact 的连接断了"));
        }
        rx.await.unwrap_or_else(|_| Err(t!("和 Open Artifact 的连接断了")))
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    fn stderr_tail(&self) -> String {
        let t = self.stderr.lock().trim().to_string();
        py::tail(&t, 300)
    }

    async fn shutdown(&self) {
        let child = self.child.lock().take();
        if let Some(mut c) = child {
            // 关掉 stdin 桥就退出（daemon 留着）；不退再杀
            if let Some(t) = self.tasks.lock().first() {
                t.abort();
            }
            if tokio::time::timeout(Duration::from_secs(3), c.wait()).await.is_err() {
                let _ = c.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(2), c.wait()).await;
            }
        }
        for t in self.tasks.lock().drain(..) {
            t.abort();
        }
    }
}

fn incoming(m: Value, pending: &Pending, out: &mpsc::UnboundedSender<Value>) {
    let method = m["method"].as_str().unwrap_or("").to_string();
    let id = m.get("id").cloned().filter(|i| !i.is_null());
    if method.is_empty() {
        let Some(id) = id.and_then(|i| i.as_i64()) else { return };
        if let Some(tx) = pending.lock().remove(&id) {
            let r = match m.get("error").filter(|e| !e.is_null()) {
                Some(e) => Err(e["message"].as_str().map(String::from).unwrap_or_else(|| e.to_string())),
                None => Ok(m.get("result").cloned().unwrap_or(json!({}))),
            };
            let _ = tx.send(r);
        }
        return;
    }
    let p = &m["params"];
    match (method.as_str(), id) {
        ("wake.deliver", Some(id)) => {
            let status = if deliver(p) { "delivered" } else { "failed" };
            let _ = out.send(json!({"jsonrpc": "2.0", "id": id, "result": {"status": status}}));
        }
        (_, Some(id)) => {
            let _ = out.send(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("{method} not supported")}}));
        }
        ("bridge.reattached", None) => {
            for msg in p["inbox"].as_array().cloned().unwrap_or_default() {
                deliver_inbox(&p["params"]["session"], msg);
            }
        }
        ("bridge.state", None) => tracing::info!("Open Artifact：{}", p["state"].as_str().unwrap_or("")),
        _ => {}
    }
}

// ---------- 启动 ----------
fn desktop() -> bool {
    std::env::var("OSA_DESKTOP").is_ok_and(|v| !v.is_empty())
}

/// 不是桌面 App、也没设 OPEN_ARTIFACT_HOME 时，目录放在数据目录下（版本跟着 OSA 走，不自己更新）
fn home_env() -> Vec<(&'static str, String)> {
    if desktop() || std::env::var_os("OPEN_ARTIFACT_HOME").is_some() {
        return vec![];
    }
    let home = config::DATA.join("open-artifact");
    let _ = std::fs::create_dir_all(&home);
    vec![
        ("OPEN_ARTIFACT_HOME", home.display().to_string()),
        // 作品不能放在 OPEN_ARTIFACT_HOME 里面（那里有它的设置和密钥）
        ("OPEN_ARTIFACT_HOME_WORKSPACE", config::DATA.join("artifacts").display().to_string()),
        ("OPEN_ARTIFACT_RUNTIME_UPDATE", "off".into()),
    ]
}

fn which(cmd: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| p.is_file()).map(|p| p.display().to_string())
}

/// 用什么程序起桥：(程序, 前面的参数)
fn program() -> Option<(String, Vec<String>)> {
    if let Some(b) = std::env::var("OSA_ARTIFACT_BIN").ok().filter(|v| !v.trim().is_empty()) {
        return Some(if b.ends_with(".mjs") || b.ends_with(".js") { ("node".into(), vec![b]) } else { (b, vec![]) });
    }
    if let Some(b) = which("open-artifact") {
        return Some((b, vec![]));
    }
    which("npx").map(|n| (n, vec!["-y".into(), format!("@open-artifact/cli@{VERSION}")]))
}

static BRIDGE: LazyLock<Mutex<Option<Arc<Bridge>>>> = LazyLock::new(Default::default);
/// 应用名（市场里加的那个，一般是 open-artifact）
static APP: LazyLock<Mutex<String>> = LazyLock::new(Default::default);
/// 给 Worker 的说明（skill.get 的 prompt，前面加上 OSA 的规矩）
static PROMPT: LazyLock<Mutex<String>> = LazyLock::new(Default::default);

fn bridge() -> Option<Arc<Bridge>> {
    BRIDGE.lock().clone().filter(|b| !b.is_closed())
}

pub fn connected() -> bool {
    bridge().is_some()
}

fn full(app: &str, tool: &str) -> String {
    format!("{app}__{tool}")
}

/// 提示词里写的工具全名
pub fn tool_name(tool: &str) -> String {
    let app = APP.lock().clone();
    full(if app.is_empty() { "open-artifact" } else { &app }, tool)
}

/// 连上 daemon，把工具登记到 ctx（mcp_hub 起应用时调）。返回登记了几个工具
pub async fn start(app: &str, ctx: &Context, wait: Duration) -> Result<usize, String> {
    stop().await;
    let Some((prog, args)) = program() else {
        return Err(t!("没找到 open-artifact，也没有 npx：要先装 Node.js 22.18 以上"));
    };
    let b = Bridge::spawn(&prog, &args).await?;
    let hello = tokio::time::timeout(
        wait,
        b.request(
            "hello",
            json!({"harness": "osa", "caps": {"agentName": "Bot", "tools": "native", "wake": {}}, "profile": {"title": "Open Super Agent"}}),
        ),
    )
    .await;
    let hello = match hello {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            let why = b.stderr_tail();
            b.shutdown().await;
            return Err(if why.is_empty() { e } else { format!("{e}：{why}") });
        }
        Err(_) => {
            let why = b.stderr_tail();
            b.shutdown().await;
            return Err(if why.is_empty() { t!("连接超时") } else { t!("连接超时：{why}", why = why) });
        }
    };
    tracing::info!("Open Artifact：连上 daemon {}", hello["daemon"].as_str().unwrap_or("?"));
    let list = b.request("tools.list", json!({})).await?;
    let names: serde_json::Map<String, Value> = TOOLS.iter().map(|t| (t.to_string(), json!(full(app, t)))).collect();
    let skill = b
        .request(
            "skill.get",
            json!({"form": "entry", "agentName": "Bot", "tools": "native", "toolNames": names, "opens": "link", "locale": crate::i18n::lang()}),
        )
        .await
        .unwrap_or(Value::Null);
    let mut rules = RULES.to_string();
    for t in TOOLS {
        rules = rules.replace(&format!("{{{t}}}"), &full(app, t));
    }
    *PROMPT.lock() = format!("{rules}\n\n{}", skill["prompt"].as_str().unwrap_or(""));
    let mut n = 0;
    for tl in list["tools"].as_array().cloned().unwrap_or_default() {
        let name = tl["name"].as_str().unwrap_or("").to_string();
        if !TOOLS.contains(&name.as_str()) {
            continue;
        }
        if ctx.tool(tool_of(app, &name, &tl)).is_ok() {
            n += 1;
        }
    }
    *APP.lock() = app.to_string();
    *BRIDGE.lock() = Some(b.clone());
    tokio::spawn(watch(b.clone(), app.to_string()));
    for bot in bots::list_bots() {
        if let Some(id) = bot["id"].as_i64() {
            attach(&b, id, &py::str_of(&bot["name"])).await;
        }
    }
    let ev = Context::new(&format!("{app}-events"));
    ev.on("task_done", Arc::new(|kw| Box::pin(on_task_done(kw))));
    if let Some(old) = EVENTS.lock().replace(ev) {
        old.dispose();
    }
    Ok(n)
}

static EVENTS: LazyLock<Mutex<Option<Context>>> = LazyLock::new(Default::default);
/// 桥接连自己退出的次数（起来不到一分钟就退的才算），用来拉长重连的间隔
static CRASHES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn current(b: &Arc<Bridge>) -> bool {
    BRIDGE.lock().as_ref().is_some_and(|x| Arc::ptr_eq(x, b))
}

/// 桥自己退出了（不是停用）：过一会儿重连，攒在 daemon 收件箱里的消息挂上会话时会交过来
async fn watch(b: Arc<Bridge>, app: String) {
    let t0 = std::time::Instant::now();
    let mut closed = b.closed.clone();
    let _ = closed.wait_for(|v| *v).await;
    if !current(&b) {
        return;
    }
    let n = if t0.elapsed() < Duration::from_secs(60) {
        CRASHES.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        CRASHES.store(1, Ordering::Relaxed);
        1
    };
    // 5、10、20……最多 5 分钟
    let wait = (5u64 << (n - 1).min(6)).min(300);
    tracing::warn!("Open Artifact：桥退出了（{}），{wait} 秒后重连", b.stderr_tail());
    tokio::time::sleep(Duration::from_secs(wait)).await;
    if current(&b) {
        let _ = crate::mcp_hub::connect(&app, 150.0).await;
    }
}

pub async fn stop() {
    let b = BRIDGE.lock().take();
    if let Some(e) = EVENTS.lock().take() {
        e.dispose();
    }
    PROMPT.lock().clear();
    if let Some(b) = b {
        b.shutdown().await;
    }
}

/// Worker 的系统提示里加的一段（没连上时是空的）
pub fn worker_hint() -> String {
    if !connected() {
        return String::new();
    }
    PROMPT.lock().clone()
}

// ---------- 会话（每个 Bot 一个） ----------
fn session_of(bot_id: i64) -> String {
    format!("bot-{bot_id}")
}

fn bot_of(session: &Value) -> Option<i64> {
    session.as_str()?.strip_prefix("bot-")?.parse().ok()
}

fn caller(bot_id: i64) -> Value {
    json!({"session": session_of(bot_id), "workspace": security::workspace().display().to_string()})
}

async fn attach(b: &Bridge, bot_id: i64, name: &str) {
    let mut p = caller(bot_id);
    p["title"] = json!(name);
    p["status"] = json!("idle");
    match b.request("session.attach", p).await {
        Ok(r) => {
            for msg in r["inbox"].as_array().cloned().unwrap_or_default() {
                deliver_inbox(&json!(session_of(bot_id)), msg);
            }
        }
        Err(e) => tracing::warn!("Open Artifact：挂上 Bot {bot_id} 的会话失败：{e}"),
    }
}

fn later(f: impl std::future::Future<Output = ()> + Send + 'static) {
    if connected()
        && let Ok(h) = tokio::runtime::Handle::try_current()
    {
        h.spawn(f);
    }
}

/// 建了 Bot、改了名字：挂上（改名）会话
pub fn on_bot(bot_id: i64, name: &str) {
    let name = name.to_string();
    later(async move {
        if let Some(b) = bridge() {
            attach(&b, bot_id, &name).await;
        }
    });
}

/// 删了 Bot：摘掉会话（它的作品留着，人还能打开、交给别的 Bot）
pub fn on_bot_deleted(bot_id: i64) {
    later(async move {
        if let Some(b) = bridge() {
            let _ = b.request("session.detach", caller(bot_id)).await;
        }
    });
}

// ---------- 工具 ----------
/// 把 daemon 给的工具改成 OSA 的：去掉 wait（会把任务卡住十分钟），加上分段读的 more
fn tool_of(app: &str, name: &str, tl: &Value) -> Tool {
    let fname = full(app, name);
    let mut params = tl.get("inputSchema").filter(|v| v.is_object()).cloned().unwrap_or(json!({"type": "object", "properties": {}}));
    if let Some(e) = params["properties"]["action"]["enum"].as_array_mut() {
        e.retain(|a| a != "wait");
        e.push(json!("more"));
    }
    params["properties"]["part"] = json!({"type": "integer", "description": "more：上一个结果太长时分了段，读第几段（从 2 开始）"});
    let mut desc = tl["description"].as_str().unwrap_or("").to_string();
    desc = desc.lines().filter(|l| !l.trim_start().starts_with("- wait")).collect::<Vec<_>>().join("\n");
    desc += "\n- more {part}: 上一个结果太长时分了段，读下一段。";
    for t in TOOLS {
        desc = desc.replace(&format!("{t} {{"), &format!("{} {{", full(app, t)));
    }
    let mut tool = Tool::new(
        &fname,
        json!({"type": "function", "function": {"name": fname, "description": desc, "parameters": params}}),
        run_of(name),
    );
    tool.where_ = if ROUTER_TOOLS.contains(&name) { vec![ROUTER, WORKER] } else { vec![WORKER] };
    tool.group = app.to_string();
    tool.meta = json!({"mcp": {"tool": name, "description": tl["description"], "inputSchema": tl["inputSchema"]}});
    let shown = name.to_string();
    tool.progress = Some(Arc::new(move |a: &Value| progress(&shown, a)));
    tool
}

fn progress(tool: &str, a: &Value) -> String {
    let s = |k: &str| py::head(&py::str_of(&a[k]), 40);
    let action = a["action"].as_str().unwrap_or(if tool == "Artifact" { "publish" } else { "" });
    match (tool, action) {
        ("Artifact", "publish") if a["url"].is_null() => t!("新建作品：{title}", title = s("title")),
        ("Artifact", "publish") => t!("写作品文件"),
        ("Artifact", "call") => t!("作品：{name}", name = s("name")),
        ("Artifact", "quickstart" | "list" | "read") | ("ArtifactData", "get" | "list" | "query") => t!("看作品"),
        ("ArtifactData", _) => t!("改作品数据"),
        ("ArtifactComments", "reply") => t!("回复作品评论"),
        ("ArtifactComments", _) => t!("看作品评论"),
        (_, "more") => t!("接着读"),
        _ => t!("作品：{action}", action = action),
    }
}

fn run_of(name: &str) -> registry::RunFn {
    let name = name.to_string();
    Arc::new(move |c: Call| {
        let name = name.clone();
        Box::pin(async move { Out::Text(call(&name, &c).await) })
    })
}

async fn call(name: &str, c: &Call) -> String {
    let bot_id = c.bot_id();
    let key = (bot_id, c.task.as_ref().map(|t| t.id).unwrap_or(0), name.to_string());
    if c.args["action"] == "more" {
        return more(&key, c.args["part"].as_i64().unwrap_or(2));
    }
    if c.args["action"] == "wait" {
        return t!("这里不能用 wait：评论来了会自动叫醒你");
    }
    let mut args = c.args.clone();
    if let Some(o) = args.as_object_mut() {
        o.remove("part");
    }
    let mut tried = false;
    let r = loop {
        let b = match bridge() {
            Some(b) => b,
            None if !tried => {
                // 桥退出了（daemon 升级、被杀）：重连一次
                tried = true;
                let app = APP.lock().clone();
                let _ = crate::mcp_hub::connect(&app, 150.0).await;
                continue;
            }
            None => return t!("工具出错：Open Artifact 没连上，请用户到应用市场看一下"),
        };
        break b.request("tools.call", json!({"name": name, "arguments": args, "caller": caller(bot_id)})).await;
    };
    let r = match r {
        Ok(r) => r,
        Err(e) => return t!("工具出错：{e}", e = e),
    };
    if name == "ArtifactComments" && c.args["action"] == "reply" {
        replied(bot_id, &c.args);
    }
    let text = if r["error"].is_object() {
        let e = &r["error"];
        let mut s = t!("工具报错：{msg}", msg = py::str_of(&e["message"]));
        if let Some(f) = e["fix"].as_str() {
            s += &format!("\n{f}");
        }
        s
    } else {
        serde_json::to_string(&r).unwrap_or_default()
    };
    paged(key, text)
}

// ---------- 分段 ----------
type Key = (i64, i64, String);
/// (bot, 任务, 工具) → 上一个太长的结果分好的段，和存的时间
static PAGES: LazyLock<Mutex<HashMap<Key, (Vec<String>, f64)>>> = LazyLock::new(Default::default);

fn split(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(PAGE).map(|c| c.iter().collect()).collect()
}

fn paged(key: Key, text: String) -> String {
    let parts = split(&text);
    let mut pages = PAGES.lock();
    let now = py::now();
    pages.retain(|_, (_, at)| now - *at < 3600.0);
    if parts.len() <= 1 {
        pages.remove(&key);
        return text;
    }
    let n = parts.len();
    let first = parts[0].clone();
    let tool = key.2.clone();
    pages.insert(key, (parts, now));
    format!("{first}\n…（结果太长，分成了 {n} 段，这是第 1 段。接着读：{tool} {{action: \"more\", part: 2}}）")
}

fn more(key: &Key, part: i64) -> String {
    let pages = PAGES.lock();
    let Some((parts, _)) = pages.get(key) else {
        return t!("没有还没读完的结果");
    };
    let n = parts.len() as i64;
    if part < 1 || part > n {
        return t!("一共只有 {n} 段", n = n);
    }
    let body = &parts[(part - 1) as usize];
    if part < n {
        format!("{body}\n…（第 {part} 段，共 {n} 段。接着读：{} {{action: \"more\", part: {}}}）", key.2, part + 1)
    } else {
        format!("{body}\n（第 {part} 段，共 {n} 段，读完了）")
    }
}

// ---------- 评论叫醒 Bot ----------
/// 这一轮里 Bot 自己回过的评论串：(bot_id, thread_id)
static REPLIED: LazyLock<Mutex<Vec<(i64, String)>>> = LazyLock::new(Default::default);
/// 叫醒的那一轮里派出去的任务：task_id → (bot_id, 作品, 评论串)，任务做完把结果发到评论串里
static PENDING: LazyLock<Mutex<HashMap<i64, (i64, String, Vec<String>)>>> = LazyLock::new(Default::default);

fn replied(bot_id: i64, args: &Value) {
    if let Some(t) = args["thread_id"].as_str() {
        REPLIED.lock().push((bot_id, t.to_string()));
    }
}

fn take_replied(bot_id: i64, thread: &str) -> bool {
    let mut r = REPLIED.lock();
    // thread_id 可以只写前几位
    let had = r.iter().any(|(b, t)| *b == bot_id && (thread.starts_with(t.as_str()) || t.starts_with(thread)));
    r.retain(|(b, t)| !(*b == bot_id && (thread.starts_with(t.as_str()) || t.starts_with(thread))));
    had
}

/// 用 Bot 的身份回复评论串
async fn post_reply(bot_id: i64, artifact: &str, thread: &str, text: &str) {
    let text = text.trim();
    let Some(b) = bridge().filter(|_| !text.is_empty()) else { return };
    let args = json!({"action": "reply", "url": artifact, "thread_id": thread, "text": py::head(text, 3000)});
    match b.request("tools.call", json!({"name": "ArtifactComments", "arguments": args, "caller": caller(bot_id)})).await {
        Ok(r) if r["error"].is_object() => tracing::warn!("Open Artifact：Bot {bot_id} 回复评论失败：{}", r["error"]["message"]),
        Err(e) => tracing::warn!("Open Artifact：Bot {bot_id} 回复评论失败：{e}"),
        _ => {}
    }
}

struct Wake {
    bot_id: i64,
    artifact: String,
    title: String,
    text: String,
    summary: String,
    threads: Vec<String>,
    view: String,
}

fn wake_of(bot_id: i64, p: &Value) -> Wake {
    let src = &p["source"];
    Wake {
        bot_id,
        artifact: py::str_of(&p["artifact"]),
        title: py::str_of(&src["title"]),
        text: py::str_of(&p["text"]),
        summary: py::str_of(&src["summary"]),
        threads: src["threads"]
            .as_array()
            .map(|a| a.iter().filter_map(|t| t["id"].as_str().map(String::from)).collect())
            .unwrap_or_default(),
        view: py::str_of(&src["viewUrl"]),
    }
}

/// daemon 送来的叫醒：认得这个 Bot 就排进它的队列（回 delivered），不认得回 failed（留在 daemon 的收件箱里）
fn deliver(p: &Value) -> bool {
    let Some(bot_id) = bot_of(&p["session"]).filter(|b| bots::get(*b).is_some()) else { return false };
    enqueue(wake_of(bot_id, p));
    true
}

/// 会话挂上时交出来的、攒在收件箱里的消息
fn deliver_inbox(session: &Value, msg: Value) {
    let Some(bot_id) = bot_of(session).filter(|b| bots::get(*b).is_some()) else { return };
    if msg["text"].as_str().is_none_or(|t| t.trim().is_empty()) {
        return;
    }
    enqueue(wake_of(bot_id, &msg));
}

type WakeTx = mpsc::UnboundedSender<Wake>;
static QUEUES: LazyLock<Mutex<HashMap<i64, WakeTx>>> = LazyLock::new(Default::default);

/// 每个 Bot 一个队列，按顺序叫醒（同一个 Bot 同时只叫醒一轮，dm::wake 会把排着的同类叫醒合并掉）
fn enqueue(w: Wake) {
    let mut q = QUEUES.lock();
    let tx = q.entry(w.bot_id).or_insert_with(|| {
        let (tx, mut rx) = mpsc::unbounded_channel::<Wake>();
        tokio::spawn(async move {
            while let Some(w) = rx.recv().await {
                handle(w).await;
            }
        });
        tx
    });
    let _ = tx.send(w);
}

async fn handle(w: Wake) {
    let Some(b) = bots::get(w.bot_id) else { return };
    let Some(chat_id) = b["chat_id"].as_i64() else { return };
    let bot_id = w.bot_id;
    let what = if w.summary.is_empty() { py::head(&w.text, 300) } else { w.summary.clone() };
    let shown = t!("[作品消息]《{title}》{what}", title = w.title.clone(), what = what);
    let meta = json!({"kind": "artifact", "artifact": w.artifact, "url": w.view, "threads": w.threads});
    let mid = memory::add("task", &shown, chat_id, Some(bot_id), &meta);
    server::broadcast(json!({"type": "message", "chat_id": chat_id, "bot_id": bot_id, "message": {
        "id": mid, "ts": py::now(), "role": "task", "content": shown, "meta": meta, "bot_id": bot_id}}));
    let since = py::now();
    REPLIED.lock().retain(|(b, _)| *b != bot_id); // 以前留下的记号不算
    let turn = Turn { woke: Some(Woke { kind: "artifact".into(), from: 0, text: w.text.clone(), edited: vec![] }), ..Turn::with_depth(0) };
    crate::dm::wake(bot_id, chat_id, turn).await;
    if w.threads.is_empty() {
        return;
    }
    // 这一轮派出去的任务：做完后结果发到评论串
    let started: Vec<i64> = crate::router::TASKS
        .lock()
        .values()
        .filter(|t| t.bot_id == bot_id && t.chat_id == chat_id && t.fake_id.is_none() && t.st.lock().started >= since)
        .map(|t| t.id)
        .collect();
    for id in started {
        PENDING.lock().insert(id, (bot_id, w.artifact.clone(), w.threads.clone()));
    }
    let last = db::scalar(
        "select content from messages where chat_id=? and bot_id=? and role='assistant' and ts>=? order by id desc limit 1",
        params![chat_id, bot_id, since],
    );
    for th in &w.threads {
        if !take_replied(bot_id, th) {
            post_reply(bot_id, &w.artifact, th, last.as_str().unwrap_or("")).await;
        }
    }
}

async fn on_task_done(kw: Value) {
    let Some(id) = kw["task"]["id"].as_i64() else { return };
    let Some((bot_id, artifact, threads)) = PENDING.lock().remove(&id) else { return };
    let status = kw["task"]["status"].as_str().unwrap_or("");
    let result = py::str_of(&kw["result"]);
    let text = if status == "done" {
        result
    } else {
        t!("（任务没做完：{result}）", result = if result.is_empty() { status.to_string() } else { result })
    };
    for th in threads {
        if !take_replied(bot_id, &th) {
            post_reply(bot_id, &artifact, &th, &text).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_results_are_split_and_read_in_parts() {
        let key: Key = (1, 0, "Artifact".into());
        let text: String = "字".repeat(PAGE * 2 + 10);
        let first = paged(key.clone(), text);
        assert!(first.starts_with(&"字".repeat(PAGE)));
        assert!(first.contains("分成了 3 段"));
        assert!(more(&key, 2).contains("part: 3"));
        assert!(more(&key, 3).contains("读完了"));
        // 短的不分，也清掉上一个
        assert_eq!(paged(key.clone(), "ok".into()), "ok");
        assert!(!PAGES.lock().contains_key(&key));
    }

    #[test]
    fn sessions_map_to_bots() {
        assert_eq!(bot_of(&json!("bot-12")), Some(12));
        assert_eq!(bot_of(&json!("claude-1")), None);
        assert_eq!(bot_of(&Value::Null), None);
    }

    #[test]
    fn replied_accepts_thread_prefix() {
        replied(7, &json!({"thread_id": "abc"}));
        assert!(take_replied(7, "abcdef12"));
        assert!(!take_replied(7, "abcdef12"));
    }
}
