//! 密钥：Bot 在对话里要密钥（request_secret）、命令里用密钥（computer_shell / run_code 的 secrets）、脱敏、认出粘贴进来的密钥。
//!
//! 一个密钥的值只该出现在两处：存进保险库（vault.rs，加密），和注入那一条命令的环境变量。别的地方一律只有名字：
//! - 用户填：密钥卡片（approvals 的 kind: secret）只带名字和用途，卡片会广播给所有网页、发到聊天软件、进 bootstrap；
//!   值走单独的接口 POST /api/approvals/{id}/answer，直接 vault::put，不经过 approve 的 note / edits（那些会进记录、广播），
//!   接口不回显、不写日志。聊天软件里的卡片不收密钥（resolve 里拦着：这两种卡片没经过 answer 接口就不能“同意”），只给去网页填的提示。
//! - 用在命令里：名字写在工具参数里（卡片上、任务过程里看得到名字），值在用户同意之后才从保险库取，经标准输入送进电脑，
//!   由一小段 bash 读进环境变量再执行命令（wrap）：不进命令行参数（ps、docker exec -e 看得见），也不写进磁盘上的脚本。
//!   本机电脑、Docker（直接跑的 docker exec -i 和 Compose 的 computerd socket）、派到的 Mac（link.rs 的 exec 本来就带 stdin）都这么送；
//!   Instabox 的 stdin 是放在发给它的 HTTP 请求里、由对方转交，我们看不到它怎么存，直接拒绝。run_code 在本机沙箱里跑时直接设子进程的环境变量。
//!   电脑那头的程序收没收到 stdin 由结尾的标记确认，没收到（比如老版本的 Mac App）就不执行命令、照实报错，不会悄悄不带密钥地跑。
//! - 每次都弹确认卡片，写明哪几个密钥、哪条命令。“总是允许”只生成绑定密钥名和命令前缀的规则（secret:名字:computer_shell:前缀 *，
//!   见 approvals.rs），按 approvals 现有的严格规则比（带 ; & | $ ( ) 这类连接符的不算命中）；已有的 computer_shell:git * 这类规则管不到带密钥的命令；
//!   “本次任务内允许”“N 分钟内”都不给。后台任务（定时、webhook 触发的）不认“总是允许”，每次照样弹卡片，超时按拒绝。
//! - 应用和系统自己的密钥（模型服务 LLM_KEY_*、OAuth 令牌 OAUTH_*、搜索 WEB_*、聊天软件 channel_*、事件 event_*、Instabox、
//!   应用市场装应用时存的）不给这样用，也不能被 request_secret 覆盖。
//! - 脱敏：保险库里 8 个字以上的值，原样、JSON 转义、URL 编码、base64（三种对齐、标准和 URL 两种字母表）都换成 [保险库:名字]。
//!   用在：Worker 和 Router 的工具结果（给模型、存任务过程、task_runs 之前）、任务过程里流式写的文字（跨块的也换，见 Stream）、
//!   确认卡片的参数、服务的日志。挡不住的：命令故意改写输出（倒过来、拆开、换别的编码）——值本来就交给了那条命令。
//! - 演示服务器上（security.demo）两样都不给用：密码是公开的，谁都能让 Bot 把别人存的密钥用在命令里带出去。

use crate::registry::{Call, Out};
use crate::task::{NewTask, Task};
use crate::web::{ApiError, Body, Res, ok};
use crate::{approvals, py, security, vault};
use aho_corasick::{AhoCorasick, MatchKind};
use axum::extract::Path;
use axum::routing::post;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

/// 短于这么多字的值不换：太短的容易误伤正常文字
pub const MIN_LEN: usize = 8;
/// 卡片上填的值最长这么多字节
pub const MAX_VALUE: usize = 16 << 10;
/// 带密钥的命令最多同时带几个
pub const MAX_NAMES: usize = 10;
/// 命令前面那段读密钥的 bash 没收到值时的退出码
pub const NO_STDIN: i64 = 96;
pub const TOOL: &str = "request_secret";
const END: &str = "osa-env-end";

// ---------- 名字 ----------
static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,63}$").unwrap());
/// 系统自己用的名字前缀（比较时不分大小写）
const SYSTEM_PREFIX: [&str; 5] = ["LLM_KEY_", "OAUTH_", "WEB_", "CHANNEL_", "EVENT_"];
const SYSTEM_NAMES: [&str; 1] = [crate::computer::instabox::KEY];

/// 应用或系统自己的密钥：不给命令用，也不让 request_secret 覆盖
pub fn reserved(name: &str) -> bool {
    let up = name.to_uppercase();
    if SYSTEM_PREFIX.iter().any(|p| up.starts_with(p)) || SYSTEM_NAMES.iter().any(|n| up == *n) {
        return true;
    }
    // 应用市场装应用、应用设置里填的密钥：记在应用配置的 owned 里
    crate::mcp_hub::all_apps_map().values().any(|a| a["owned"].as_array().is_some_and(|o| o.iter().any(|x| x.as_str() == Some(name))))
}

pub fn check_name(name: &str) -> Result<(), String> {
    if !NAME.is_match(name) {
        return Err(format!("名字 {name} 不行：只能用字母、数字和下划线，不能以数字开头，比如 GITHUB_TOKEN"));
    }
    if reserved(name) {
        return Err(format!("{name} 是应用或系统自己的密钥，不能这样用"));
    }
    Ok(())
}

pub fn mark(name: &str) -> String {
    format!("[保险库:{name}]")
}

// ---------- 脱敏 ----------
struct Matcher {
    ac: AhoCorasick,
    names: Vec<String>,
    pats: Vec<String>,
}

impl Matcher {
    /// 末尾从哪里开始可能是某个值的开头（后面的还没来）。没有就是整段的长度
    fn tail(&self, s: &str) -> usize {
        let longest = self.pats.iter().map(|p| p.len()).max().unwrap_or(0);
        let from = s.len().saturating_sub(longest.saturating_sub(1));
        s.char_indices().map(|(i, _)| i).filter(|i| *i >= from).find(|i| self.pats.iter().any(|p| p.len() > s.len() - i && p.starts_with(&s[*i..]))).unwrap_or(s.len())
    }

    /// 从 held 里取出现在就能放出去的（换好了的），可能是半个值的那一截留下
    fn drain(&self, held: &mut String) -> String {
        let cut = self.tail(held);
        let mut out = String::new();
        let mut last = 0;
        for x in self.ac.find_iter(held.as_str()) {
            if x.start() >= cut {
                break;
            }
            out.push_str(&held[last..x.start()]);
            out.push_str(&mark(&self.names[x.pattern().as_usize()]));
            last = x.end();
        }
        let end = cut.max(last);
        out.push_str(&held[last..end]);
        held.drain(..end);
        out
    }
}

static CACHE: Mutex<Option<Arc<Matcher>>> = Mutex::new(None);
static BUILD: Mutex<()> = Mutex::new(());
static WARM: AtomicBool = AtomicBool::new(false);

/// 保险库变了（vault.rs 的 put / delete 调）：马上重建。日志也要用，所以不在用的时候才建（建的时候读数据库，日志可能正拿着数据库的锁）
pub fn changed() {
    let _g = BUILD.lock();
    let m = build().map(Arc::new);
    *CACHE.lock() = m;
    WARM.store(true, Ordering::Release);
}

fn current() -> Option<Arc<Matcher>> {
    if !WARM.load(Ordering::Acquire) {
        changed();
    }
    CACHE.lock().clone()
}

/// 只用已经建好的（日志用：不读数据库）
fn cached() -> Option<Arc<Matcher>> {
    CACHE.lock().clone()
}

/// JSON 里哪些字段是密钥（access_token、client_secret、private_key……）；token_type、token_endpoint、private_key_id 这类说明不算
fn secret_key(k: &str) -> bool {
    static YES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(token|secret|password|passwd|private_?key|api_?key|credential)s?$").unwrap());
    YES.is_match(k)
}

/// JSON 里一层层找密钥字段的值
fn leaves(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(o) => {
            for (k, x) in o {
                match x {
                    Value::String(s) if secret_key(k) => out.push(s.clone()),
                    _ => leaves(x, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| leaves(x, out)),
        _ => {}
    }
}

/// 一条保险库记录里要遮住的值。是一段 JSON 的（OAuth 的令牌和客户端、云服务的密钥文件）只取里面的密钥字段：
/// 同一段里的网址、scope、client_id 不是密钥，遮了会把正常输出弄坏。整段 JSON 原样出现时，里面的密钥字段照样会被换掉
fn values_in(raw: &str) -> Vec<String> {
    if raw.trim_start().starts_with('{')
        && let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(raw)
    {
        let mut out = vec![];
        leaves(&v, &mut out);
        if !out.is_empty() || v.get("tokens").is_some() || v.get("client").is_some() {
            return out;
        }
    }
    vec![raw.to_string()]
}

fn values() -> Vec<(String, String)> {
    vault::all().into_iter().flat_map(|(name, v)| values_in(&v).into_iter().map(move |x| (name.clone(), x))).collect()
}

fn pct(v: &str, lower: bool, plus: bool) -> String {
    let mut s = String::with_capacity(v.len() * 3);
    for b in v.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            s.push(b as char);
        } else if plus && b == b' ' {
            s.push('+');
        } else if lower {
            s.push_str(&format!("%{b:02x}"));
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

/// 一个值可能以哪些样子出现在文字里
fn variants(v: &str) -> Vec<String> {
    use base64::Engine;
    let mut out = vec![v.to_string()];
    let j = serde_json::to_string(v).unwrap_or_default();
    if j.len() >= 2 {
        out.push(j[1..j.len() - 1].to_string());
    }
    out.push(pct(v, false, false));
    out.push(pct(v, true, false));
    out.push(pct(v, false, true));
    // base64：值在一大段编码里的位置不定，按三种对齐各取只由它自己的字节决定的那一段
    let bytes = v.as_bytes();
    for off in 0..3usize {
        let mut buf = vec![0u8; off];
        buf.extend_from_slice(bytes);
        let first = off.div_ceil(3);
        let last = (off + bytes.len()) / 3;
        if last <= first {
            continue;
        }
        for eng in [&base64::engine::general_purpose::STANDARD, &base64::engine::general_purpose::URL_SAFE] {
            let enc = eng.encode(&buf);
            if let Some(mid) = enc.get(first * 4..last * 4) {
                out.push(mid.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out.retain(|x| x.chars().count() >= MIN_LEN);
    out
}

fn build() -> Option<Matcher> {
    let mut pats: Vec<String> = vec![];
    let mut names: Vec<String> = vec![];
    for (name, v) in values() {
        if v.chars().count() < MIN_LEN {
            continue;
        }
        for x in variants(&v) {
            pats.push(x);
            names.push(name.clone());
        }
    }
    if pats.is_empty() {
        return None;
    }
    let ac = AhoCorasick::builder().match_kind(MatchKind::LeftmostLongest).build(&pats).ok()?;
    Some(Matcher { ac, names, pats })
}

fn redact_with(m: &Matcher, s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for x in m.ac.find_iter(s) {
        out.push_str(&s[last..x.start()]);
        out.push_str(&mark(&m.names[x.pattern().as_usize()]));
        last = x.end();
    }
    out.push_str(&s[last..]);
    out
}

/// 把文字里保险库的值换成 [保险库:名字]
pub fn redact(s: &str) -> String {
    if s.len() < MIN_LEN {
        return s.to_string();
    }
    match current() {
        Some(m) => redact_with(&m, s),
        None => s.to_string(),
    }
}

/// 流式的文字：一块一块进来，值可能被切在两块中间。末尾正好像某个值开头的那一截先留着，等下一块或者 finish；
/// 别的马上放出去（不按最长的值固定留一大截，不然存了一把私钥，任务过程就总是慢几千字）
#[derive(Clone, Debug, Default)]
pub struct Stream {
    held: String,
}

impl Stream {
    /// 收一块，返回现在已经能放出去的（换好了的）
    pub fn push(&mut self, s: &str) -> String {
        self.held.push_str(s);
        let Some(m) = current() else { return std::mem::take(&mut self.held) };
        m.drain(&mut self.held)
    }

    /// 结束：剩下的全放出去
    pub fn finish(&mut self) -> String {
        redact(&std::mem::take(&mut self.held))
    }
}

/// 服务的日志也换掉：tracing 每条日志整条写一次
pub struct LogWriter;

pub struct Redacting;

impl std::io::Write for Redacting {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        let out = match cached() {
            Some(m) => redact_with(&m, &String::from_utf8_lossy(b)).into_bytes(),
            None => b.to_vec(),
        };
        std::io::stdout().write_all(&out)?;
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = Redacting;
    fn make_writer(&'a self) -> Redacting {
        Redacting
    }
}

// ---------- 认出粘贴进来的密钥 ----------
/// 一眼就能认出的密钥。宁可漏，不误报：只认带固定前缀、长度对得上的，前后不能挨着字母数字。
/// 网页输入框里的同一张表在 web/src/secretDetect.ts（改的话两边一起改）
static KINDS: LazyLock<Vec<(Regex, &'static str, &'static str)>> = LazyLock::new(|| {
    let r = |p: &str| Regex::new(p).unwrap();
    vec![
        (r(r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |ENCRYPTED |PGP )?PRIVATE KEY(?: BLOCK)?-----"), "私钥", "PRIVATE_KEY"),
        (r(r"sk-ant-[A-Za-z0-9_-]{32,}"), "Anthropic API Key", "ANTHROPIC_API_KEY"),
        (r(r"sk-or-v1-[a-f0-9]{48,}"), "OpenRouter API Key", "OPENROUTER_API_KEY"),
        (r(r"sk-proj-[A-Za-z0-9_-]{32,}"), "OpenAI API Key", "OPENAI_API_KEY"),
        (r(r"sk-[A-Za-z0-9]{32,}"), "API Key", "API_KEY"),
        (r(r"github_pat_[A-Za-z0-9_]{50,}"), "GitHub Token", "GITHUB_TOKEN"),
        (r(r"gh[pousr]_[A-Za-z0-9]{36,}"), "GitHub Token", "GITHUB_TOKEN"),
        (r(r"glpat-[A-Za-z0-9_-]{20,}"), "GitLab Token", "GITLAB_TOKEN"),
        (r(r"xox[abposr]-[A-Za-z0-9-]{20,}"), "Slack Token", "SLACK_TOKEN"),
        (r(r"AKIA[0-9A-Z]{16}"), "AWS Access Key", "AWS_ACCESS_KEY_ID"),
        (r(r"AIza[0-9A-Za-z_-]{35}"), "Google API Key", "GOOGLE_API_KEY"),
        (r(r"[rs]k_live_[0-9A-Za-z]{24,}"), "Stripe Key", "STRIPE_SECRET_KEY"),
        (r(r"hf_[A-Za-z0-9]{34,}"), "Hugging Face Token", "HF_TOKEN"),
        (r(r"gsk_[A-Za-z0-9]{48,}"), "Groq API Key", "GROQ_API_KEY"),
        (r(r"xai-[A-Za-z0-9]{60,}"), "xAI API Key", "XAI_API_KEY"),
        (r(r"npm_[A-Za-z0-9]{36}"), "npm Token", "NPM_TOKEN"),
        (r(r"(?:ntn|secret)_[A-Za-z0-9]{43,}"), "Notion Token", "NOTION_TOKEN"),
        (r(r"lin_api_[A-Za-z0-9]{40}"), "Linear API Key", "LINEAR_API_KEY"),
        (r(r"SG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}"), "SendGrid API Key", "SENDGRID_API_KEY"),
        (r(r"LTAI[A-Za-z0-9]{12,20}"), "阿里云 AccessKey", "ALIYUN_ACCESS_KEY_ID"),
        (r(r"AKID[A-Za-z0-9]{32}"), "腾讯云 SecretId", "TENCENT_SECRET_ID"),
        (r(r"[0-9]{8,10}:AA[A-Za-z0-9_-]{33}"), "Telegram Bot Token", "TELEGRAM_BOT_TOKEN"),
    ]
});

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// 是哪一种（给人看的）
    pub kind: &'static str,
    /// 存进保险库时建议的名字
    pub name: &'static str,
    pub start: usize,
    pub end: usize,
}

fn word(c: Option<char>) -> bool {
    c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 像示例、占位的（sk-xxxx…、your_token、全是同几个字符）不算
fn placeholder(s: &str) -> bool {
    let l = s.to_lowercase();
    if ["xxxx", "****", "....", "your", "example", "placeholder", "dummy", "0000000", "1234567", "abcdefg"].iter().any(|w| l.contains(w)) {
        return true;
    }
    let distinct: std::collections::HashSet<char> = s.chars().collect();
    distinct.len() < 10
}

/// 文字里第一个一眼能认出的密钥
pub fn detect(text: &str) -> Option<Hit> {
    let mut best: Option<Hit> = None;
    static END_KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-----END [A-Z ]*PRIVATE KEY(?: BLOCK)?-----").unwrap());
    for (re, kind, name) in &*KINDS {
        for m in re.find_iter(text) {
            let before = text[..m.start()].chars().next_back();
            let after = text[m.end()..].chars().next();
            if word(before) || word(after) || after == Some('-') {
                continue;
            }
            let (start, mut end) = (m.start(), m.end());
            if *name == "PRIVATE_KEY" {
                // 整块私钥：到 END 那一行（没有就到末尾）
                end = match END_KEY.find(&text[end..]) {
                    Some(e) => end + e.end(),
                    None => text.len(),
                };
            } else if placeholder(m.as_str()) {
                continue;
            }
            if best.as_ref().is_none_or(|b| start < b.start) {
                best = Some(Hit { kind, name, start, end });
            }
            break;
        }
    }
    best
}

// ---------- request_secret：Bot 在对话里要一个密钥 ----------
/// Router 要的密钥有了结果、被叫醒的这一轮
pub const TURN: &str = "这一轮不是用户说的话：你请用户填的密钥有结果了（{result}）。填好了的，接着做刚才要用它做的事（要在命令里用就派任务，任务里 computer_shell / run_code 的 secrets 写它的名字）；没给的，简短说一声，不要再让用户把密钥发在对话里。";

fn shown(name: &str, why: &str) -> Value {
    json!({"名字": name, "用途": why})
}

/// 弹密钥卡片并等用户填。返回 (填好了没有, 没填时的原因)
async fn ask(task: &Arc<Task>, name: &str, why: &str) -> (bool, String) {
    let exists = vault::get(name).is_some();
    let extra = json!({"secret": {"name": name, "why": why, "exists": exists}});
    let (ok, note, _, answer) =
        approvals::request_full(task, TOOL, &shown(name, why), approvals::Req { kind: "secret", once: true, ..Default::default() }, &extra).await;
    if ok && answer.is_some() { (true, String::new()) } else { (false, if ok { String::new() } else { note }) }
}

fn given_text(name: &str) -> String {
    format!(
        "用户已把密钥 {name} 存进保险库（值你看不到，也不要问用户要）。要在命令里用：computer_shell 或 run_code 的 secrets 写 [\"{name}\"]，命令里读环境变量 ${name}；不要把它打印出来、写进文件或发给别人。"
    )
}

fn refused_text(name: &str, note: &str) -> String {
    format!("用户没有给密钥 {name}。{note}").trim().to_string()
}

pub async fn tool_request(c: Call) -> Out {
    let name = c.arg_str("name").trim().to_string();
    let why = py::head(c.arg_str("why").trim(), 300);
    if security::demo() {
        return Out::Text("没弹卡片：演示服务器上不能存密钥".into());
    }
    if let Err(e) = check_name(&name) {
        return Out::Text(format!("没弹卡片：{e}"));
    }
    if why.is_empty() {
        return Out::Text("没弹卡片：why 要写明拿来做什么".into());
    }
    if let Some(task) = c.task.clone().filter(|t| t.fake_id.is_none()) {
        let (got, note) = ask(&task, &name, &why).await;
        return Out::Text(if got { given_text(&name) } else { refused_text(&name, &note) });
    }
    // Router：不能等，卡片在后台等；有了结果在对话里记一笔，再叫醒 Bot 接着说
    let Some(post) = c.post.clone() else { return Out::Text("没弹卡片：这里不能要密钥".into()) };
    let bot_id = c.bot_id();
    let chat_id = c.chat_id;
    let fake = Task::new(NewTask {
        fake_id: Some(format!("对话·{}", py::str_of(&c.bot["name"]))),
        goal: t!("在对话里要一个密钥"),
        bot_id,
        chat_id,
        approval_chat_id: c.private_chat_id,
        ..Default::default()
    });
    let (n2, w2) = (name.clone(), why.clone());
    tokio::spawn(async move {
        let (got, note) = ask(&fake, &n2, &w2).await;
        let shown = if got { t!("🔒 已存进保险库：{name}", name = n2.clone()) } else { t!("没有给密钥 {name}", name = n2.clone()) };
        post("task".into(), shown, chat_id, json!({"kind": "note"})).await;
        let result = if got { given_text(&n2) } else { refused_text(&n2, &note) };
        let turn = crate::dm::Turn {
            woke: Some(crate::dm::Woke { kind: "secret".into(), from: bot_id, text: TURN.replace("{result}", &result), edited: vec![] }),
            ..Default::default()
        };
        crate::dm::wake(bot_id, chat_id, turn).await;
    });
    Out::Text(format!(
        "已在对话里弹出密钥卡片（{name}），用户在卡片的密码框里填，值直接进保险库，你看不到。填好或拒绝后你会接着说一轮。现在简短请用户在卡片里填，不要让用户把密钥发在对话里。"
    ))
}

// ---------- 命令里用密钥 ----------
pub const PARAM_DESC: &str = "可选：要用的保险库密钥的名字，比如 [\"GITHUB_TOKEN\"]。会作为同名环境变量给这条命令（命令里写 $GITHUB_TOKEN），值你看不到，输出里出现也会被换成 [保险库:名字]。每次都要用户确认。保险库里没有的先用 request_secret 请用户填，不要让用户把密钥发在对话里";

/// computer_shell / run_code 的 secrets 参数
pub fn param_schema() -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": PARAM_DESC})
}

/// 工具参数里的 secrets：["名字", …]（也认一个字符串）
pub fn names_of(v: &Value) -> Result<Vec<String>, String> {
    let raw: Vec<String> = match v {
        Value::Null => vec![],
        Value::String(s) if s.trim().is_empty() => vec![],
        Value::String(s) => vec![s.trim().to_string()],
        Value::Array(a) => a.iter().map(|x| py::str_of(x).trim().to_string()).filter(|x| !x.is_empty()).collect(),
        _ => return Err("secrets 要写成名字的列表，比如 [\"GITHUB_TOKEN\"]".into()),
    };
    let mut out: Vec<String> = vec![];
    for n in raw {
        let n = n.trim_start_matches('$').to_string();
        if !NAME.is_match(&n) {
            return Err(format!("secrets 里的 {n} 不是保险库里的名字（只能用字母、数字和下划线）"));
        }
        if !out.contains(&n) {
            out.push(n);
        }
    }
    if out.len() > MAX_NAMES {
        return Err(format!("一条命令最多带 {MAX_NAMES} 个密钥"));
    }
    Ok(out)
}

/// 带密钥执行之前：查名字、弹卡片（总是允许的规则命中、又不是后台任务时不弹），同意后从保险库取出值。
/// cmd：终端命令（按它比规则、给“总是允许”的前缀）；run_code 没有
pub async fn approve(task: &Arc<Task>, tool: &str, names: &[String], shown: &Value, cmd: Option<&str>) -> Result<Vec<(String, String)>, String> {
    if names.is_empty() {
        return Ok(vec![]);
    }
    if security::demo() {
        return Err("演示服务器上不能在命令里用保险库的密钥".into());
    }
    for n in names {
        if reserved(n) {
            return Err(format!("{n} 是应用或系统自己的密钥，不能在命令里用"));
        }
        if vault::get(n).is_none() {
            return Err(format!("保险库里没有 {n}。要用户的密钥先用 request_secret 请用户在卡片里填（不要让用户发在对话里）"));
        }
    }
    let (ask, _) = approvals::decide_secret(tool, names, cmd, task.background);
    if ask {
        let mut s = shown.clone();
        s["要用的密钥"] = json!(names.join("、"));
        let (ok, note, _) = approvals::request_with(task, tool, &s, approvals::Req::default(), &json!({"secrets": names})).await;
        if !ok {
            return Err(format!("用户拒绝了这个操作，没有执行。{note}").trim().to_string());
        }
    }
    let mut env = vec![];
    for n in names {
        let v = vault::get(n).ok_or_else(|| format!("保险库里没有 {n}"))?;
        if v.contains('\0') {
            return Err(format!("{n} 的值里有空字符，不能放进环境变量"));
        }
        env.push((n.clone(), v));
    }
    Ok(env)
}

/// 读密钥的 bash 开头：从标准输入按 \0 分隔读出每个值，最后一段是结束标记；没读全就不往下执行
pub fn reader(names: &[&str]) -> String {
    let reads: Vec<String> = names.iter().map(|n| format!("IFS= read -r -d '' {n}")).collect();
    format!(
        "[ -n \"$BASH_VERSION\" ] || {{ echo 'osa: 带密钥执行要用 bash' >&2; exit {NO_STDIN}; }}\n{} && IFS= read -r -d '' __osa_end && [ \"$__osa_end\" = {END} ] || {{ echo 'osa: 没收到密钥' >&2; exit {NO_STDIN}; }}\nunset __osa_end\nexport {}\n",
        reads.join(" && "),
        names.join(" ")
    )
}

/// 送进标准输入的值
pub fn feed(env: &[(String, String)]) -> String {
    let mut s = String::new();
    for (_, v) in env {
        s.push_str(v);
        s.push('\0');
    }
    s.push_str(END);
    s.push('\0');
    s
}

/// 一条终端命令带上密钥：(要执行的脚本, 标准输入)。脚本里只有名字
pub fn wrap(env: &[(String, String)], cmd: &str) -> (String, String) {
    let names: Vec<&str> = env.iter().map(|(n, _)| n.as_str()).collect();
    (format!("{}exec </dev/null\n{cmd}", reader(&names)), feed(env))
}

/// 执行结果是不是“那头没收到密钥”
pub fn missed(code: i64, stderr: &str) -> bool {
    code == NO_STDIN && stderr.contains("osa: ")
}

// ---------- 接口 ----------
pub fn routes() -> axum::Router {
    axum::Router::new().route("/api/approvals/{aid}/answer", post(answer))
}

/// 密钥卡片、应用提问的卡片在网页上填好：值不进 approve 的 note，也不回显
async fn answer(Path(aid): Path<i64>, Body(d): Body) -> Res {
    let item = approvals::PENDING.lock().get(&aid).filter(|p| p.tx.is_some()).map(|p| p.item.clone());
    let Some(item) = item else { return Err(ApiError::not_found(t!("没有待处理的请求 #{id}", id = aid))) };
    let got = match item["kind"].as_str() {
        Some("secret") => {
            let name = py::str_of(&item["secret"]["name"]);
            let v = d["value"].as_str().unwrap_or("");
            if v.trim().is_empty() {
                return Err(ApiError::bad(t!("值不能为空")));
            }
            if v.len() > MAX_VALUE || v.contains('\0') {
                return Err(ApiError::bad(t!("这个值太长了，或者里面有不能用的字符")));
            }
            if security::demo() {
                return Err(ApiError::new(403, t!("演示服务器上不能存密钥")));
            }
            check_name(&name).map_err(ApiError::bad)?;
            vault::put(&name, v)?;
            json!(true)
        }
        Some("elicit") => crate::mcp_extras::answer_of(&item, &d).map_err(ApiError::bad)?,
        _ => return Err(ApiError::bad(t!("这张卡片不用在这里填"))),
    };
    approvals::set_answer(aid, got);
    approvals::resolve(aid, true, "", false, &Value::Null, None, None);
    ok(json!({"ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(vals: &[(&str, &str)]) -> Matcher {
        let mut pats = vec![];
        let mut names = vec![];
        for (n, v) in vals {
            for x in variants(v) {
                pats.push(x);
                names.push(n.to_string());
            }
        }
        Matcher { ac: AhoCorasick::builder().match_kind(MatchKind::LeftmostLongest).build(&pats).unwrap(), names, pats }
    }

    #[test]
    fn redacts_common_shapes() {
        use base64::Engine;
        let v = "s3cr3t/Value+with spaces\"q";
        let mm = m(&[("TOK", v)]);
        let red = |s: &str| redact_with(&mm, s);
        assert_eq!(red(&format!("x {v} y")), "x [保险库:TOK] y");
        let j = serde_json::to_string(&json!({"t": v})).unwrap();
        assert!(!red(&j).contains("s3cr3t"), "{}", red(&j));
        assert!(!red(&format!("?k={}", pct(v, false, false))).contains("s3cr3t"));
        assert!(!red(&format!("?k={}", pct(v, false, true))).contains("s3cr3t"));
        for pre in ["", "a", "ab", "abc:"] {
            let b = base64::engine::general_purpose::STANDARD.encode(format!("{pre}{v}tail"));
            assert!(red(&b).contains("[保险库:TOK]"), "{pre}: {b}");
        }
    }

    #[test]
    fn stream_redacts_across_chunks() {
        let v = "abcdefghij-secret-123";
        let mm = m(&[("K", v)]);
        // 按各种大小切块送进来，拼起来要和整段换的一样
        let text = format!("前面 abcdef {v} 中间 {v}{v} 后面 abcdefghij-secret-12");
        let chars: Vec<char> = text.chars().collect();
        for size in [1, 2, 3, 7, 20, 200] {
            let mut held = String::new();
            let mut out = String::new();
            for c in chars.chunks(size) {
                held.extend(c);
                out.push_str(&mm.drain(&mut held));
            }
            out.push_str(&redact_with(&mm, &held));
            assert_eq!(out, redact_with(&mm, &text), "{size}");
            assert!(!out.contains("secret-123"));
        }
    }

    #[test]
    fn stream_holds_only_possible_prefix() {
        let long = format!("-----BEGIN KEY-----{}", "aB3d".repeat(800));
        let mm = m(&[("PEM", &long)]);
        let mut held = "普通的文字，和密钥没关系。".to_string();
        assert_eq!(mm.drain(&mut held), "普通的文字，和密钥没关系。");
        assert!(held.is_empty());
        held.push_str("看这个 -----BEG");
        assert_eq!(mm.drain(&mut held), "看这个 ");
        assert_eq!(held, "-----BEG");
        held.push_str("IN 别的");
        assert_eq!(mm.drain(&mut held), "-----BEGIN 别的");
    }

    #[test]
    fn json_records_only_secret_fields() {
        let oauth = json!({"tokens": {"access_token": "at-1234567890", "refresh_token": "rt-1234567890", "token_type": "Bearer-long", "scope": "read:user write:repo"},
            "client": {"client_id": "client-1234567", "client_secret": "cs-1234567890", "token_endpoint_auth_method": "client_secret_post",
                "redirect_uris": ["https://osa.example.com/oauth/callback"]}, "expires_at": 1})
        .to_string();
        let mut got = values_in(&oauth);
        got.sort();
        assert_eq!(got, ["at-1234567890", "cs-1234567890", "rt-1234567890"]);
        // 还没有令牌的 OAuth 记录：没有要遮的
        assert!(values_in(&json!({"client": {"client_id": "client-1234567"}}).to_string()).is_empty());
        // 密钥文件：私钥要遮，项目名、网址不遮
        let sa = json!({"type": "service_account", "project_id": "my-project-1", "private_key_id": "abcdef123456", "private_key": "-----BEGIN-----\nxyz", "token_uri": "https://oauth2.example.com/token"}).to_string();
        assert_eq!(values_in(&sa), ["-----BEGIN-----\nxyz"]);
        assert_eq!(values_in("plain-value-1"), ["plain-value-1"]);
        assert_eq!(values_in("{not json"), ["{not json"]);
    }

    #[test]
    fn short_values_are_not_patterns() {
        assert!(variants("short").is_empty());
    }

    #[test]
    fn detects_known_prefixes_only() {
        let gh = format!("ghp_{}", "aB3dE5gH7jK9mN1pQ3sT5vW7yZ9bC1dE3fG5");
        let h = detect(&format!("我的 token 是 {gh} 谢谢")).unwrap();
        assert_eq!(h.name, "GITHUB_TOKEN");
        assert_eq!(&format!("我的 token 是 {gh} 谢谢")[h.start..h.end], gh);
        assert!(detect("sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx").is_none());
        assert!(detect("task-1234 和 risk-assessment 不是密钥").is_none());
        assert!(detect("看看 https://github.com/ghp_ 这个链接").is_none());
        let pem = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----\n后面";
        let h = detect(pem).unwrap();
        assert_eq!(&pem[h.start..h.end], "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----");
        assert!(detect(&format!("x{gh}")).is_none());
    }

    #[test]
    fn wrap_keeps_values_out_of_the_script() {
        let env = vec![("A_TOKEN".to_string(), "va lue\nwith'quote".to_string())];
        let (script, stdin) = wrap(&env, "echo hi");
        assert!(!script.contains("va lue"));
        assert!(stdin.starts_with("va lue\nwith'quote\0"));
        assert!(script.ends_with("exec </dev/null\necho hi"));
    }

    #[test]
    fn wrap_runs_in_bash() {
        let env = vec![("A_TOKEN".to_string(), "line1\nline2 'q' \"d\" $HOME".to_string()), ("B".to_string(), "two".to_string())];
        let (script, stdin) = wrap(&env, "printf '%s|%s' \"$A_TOKEN\" \"$B\"; cat");
        let mut p = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        use std::io::Write;
        p.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        let o = p.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&o.stdout), "line1\nline2 'q' \"d\" $HOME|two");
        // 没收到（标准输入是空的）：不执行命令
        let o = std::process::Command::new("bash").arg("-c").arg(&script).stdin(std::process::Stdio::null()).output().unwrap();
        assert_eq!(o.status.code(), Some(NO_STDIN as i32));
        assert!(o.stdout.is_empty());
    }
}
