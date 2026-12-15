//! 网络代理（设置 → 网络代理）：往外发的请求从这里拿 HTTP 客户端，WebSocket 从这里拨号，应用的子进程从这里拿代理环境变量。
//!
//! - 三种：`system`（默认，和以前一样跟随环境变量 HTTPS_PROXY / HTTP_PROXY / ALL_PROXY / NO_PROXY；都没有时认 macOS 的
//!   系统代理，`scutil --proxy`）、`manual`（设置里填的）、`off`（一律直连）。存在 settings 表的 `proxy`，密码进保险库 `net_proxy_password`，
//!   接口和日志里都不出现密码。
//! - 本机、局域网（不是公网的 IP）、不带点的主机名（Docker Compose 的服务名）、`.local`、`host.docker.internal` 始终直连，不管怎么设。
//! - 改了马上生效：每个请求按当时的设置选代理（reqwest 的 `Proxy::custom`）；设置变了 GEN 加 1，`Shared` 缓存的客户端下次取时重建，
//!   丢掉连着旧代理的连接池。已经连着的长连接（聊天软件的 WebSocket、远程 MCP）断了重连时才换。
//! - 推送中转（osa-relay）、连本机的（CDP、Docker）用 `direct()`，不走代理；文档服务用 `client()`，在本机时自动直连。
//! - 不抓内网的检查：走代理时域名由代理解析，`check_url` 先在本机解析、是内网就拦；本机解析不了又要走代理的也拦（说不清它是什么）。
//!   直连时 `guarded()` 的解析器在连接的那一刻再查一遍（防 DNS 重绑定）；SOCKS5（不带 h）由本机解析，同样经过这个解析器；
//!   HTTP 代理和 socks5h 由代理解析，只有事先那一次检查。
//! - WebSocket 不走 reqwest：`ws_connect` 自己拨 HTTP CONNECT / SOCKS5 隧道，再在上面握手。

use crate::web::{ApiError, Body, Res, ok};
use crate::{config, memory, py, security, server, tools, util, vault};
use axum::routing::{get, post};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

pub const PASSWORD: &str = "net_proxy_password";
const MODES: [&str; 3] = ["system", "manual", "off"];
const SCHEMES: [&str; 4] = ["http", "https", "socks5", "socks5h"];
const VARS: [&str; 8] = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"];
/// 子进程的 NO_PROXY 里总带上的（本机和局域网始终直连）
const ALWAYS_DIRECT: &str =
    "localhost,127.0.0.0/8,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16,169.254.0.0/16,100.64.0.0/10,fc00::/7,fe80::/10,.local,host.docker.internal";
/// 自动发现时看的本机端口：Clash / mihomo、Clash Verge、v2rayN、V2rayU、Surge、v2rayA、sing-box、Privoxy、Shadowsocks
const PROBE_PORTS: [u16; 14] = [7890, 7897, 7891, 1080, 1087, 10808, 10809, 6152, 6153, 20171, 20170, 2080, 8118, 1086];

// ---------- 设置和当前的路线 ----------

/// 设置里存的（不含密码）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Saved {
    pub mode: String,
    pub url: String,
    pub username: String,
    pub bypass: Vec<String>,
}

impl Saved {
    fn load() -> Saved {
        let v = memory::setting("proxy").unwrap_or(Value::Null);
        let mode = v["mode"].as_str().filter(|m| MODES.contains(m)).unwrap_or("system").to_string();
        Saved {
            mode,
            url: v["url"].as_str().unwrap_or("").to_string(),
            username: v["username"].as_str().unwrap_or("").to_string(),
            bypass: list(&v["bypass"]),
        }
    }
}

/// 现在怎么走：http / https 各用哪个代理（完整地址，可能带用户名密码），哪些不走代理，从哪来的
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Route {
    pub http: Option<url::Url>,
    pub https: Option<url::Url>,
    pub bypass: Vec<String>,
    /// manual / env / macos / off，没有代理是空
    pub source: String,
}

impl Route {
    /// 这个地址走哪个代理（None 是直连）
    pub fn pick(&self, u: &url::Url) -> Option<url::Url> {
        let host = u.host_str()?.trim_matches(['[', ']']).to_lowercase();
        if always_direct(&host) || bypassed(&host, &self.bypass) {
            return None;
        }
        match u.scheme() {
            "https" | "wss" => self.https.clone(),
            "http" | "ws" => self.http.clone(),
            _ => None,
        }
    }
    fn any(&self) -> bool {
        self.http.is_some() || self.https.is_some()
    }
}

static ROUTE: LazyLock<RwLock<Arc<Route>>> = LazyLock::new(|| RwLock::new(Arc::new(system_route())));
static GEN: AtomicU64 = AtomicU64::new(1);
static WATCHING: std::sync::Once = std::sync::Once::new();

pub fn current() -> Arc<Route> {
    ROUTE.read().clone()
}

fn set_route(r: Route) {
    let mut cur = ROUTE.write();
    if **cur != r {
        *cur = Arc::new(r);
        GEN.fetch_add(1, Ordering::Relaxed);
    }
}

/// 服务启动时：读设置；跟随系统时每 15 秒看一次 macOS 的系统代理变没变
pub fn init() {
    set_route(route_of(&Saved::load(), vault::get(PASSWORD).as_deref()));
    WATCHING.call_once(|| {
        if cfg!(target_os = "macos") {
            tokio::spawn(async {
                loop {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    let s = Saved::load();
                    if s.mode == "system" {
                        let r = tokio::task::spawn_blocking(system_route).await.unwrap_or_default();
                        set_route(r);
                    }
                }
            });
        }
    });
}

fn route_of(s: &Saved, password: Option<&str>) -> Route {
    match s.mode.as_str() {
        "off" => Route { source: "off".into(), ..Default::default() },
        "manual" => match with_auth(&s.url, &s.username, password.unwrap_or("")) {
            Some(u) => Route { http: Some(u.clone()), https: Some(u), bypass: s.bypass.clone(), source: "manual".into() },
            None => Route::default(),
        },
        _ => system_route(),
    }
}

fn with_auth(url: &str, user: &str, pass: &str) -> Option<url::Url> {
    let mut u = url::Url::parse(url).ok()?;
    if !user.is_empty() {
        u.set_username(user).ok()?;
        if !pass.is_empty() {
            u.set_password(Some(pass)).ok()?;
        }
    }
    Some(u)
}

fn env_var(names: &[&str]) -> Option<(String, String)> {
    names.iter().find_map(|k| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).map(|v| (k.to_string(), v)))
}

/// 环境变量里写的代理：没写协议的当 http
fn env_url(v: &str) -> Option<url::Url> {
    let v = if v.contains("://") { v.to_string() } else { format!("http://{v}") };
    url::Url::parse(&v).ok().filter(|u| u.host_str().is_some() && SCHEMES.contains(&norm_scheme(u.scheme())))
}

fn norm_scheme(s: &str) -> &str {
    match s {
        "socks" | "socks5" => "socks5",
        other => other,
    }
}

/// 跟随系统：先看环境变量，没有再看 macOS 的系统代理
fn system_route() -> Route {
    let all = env_var(&["ALL_PROXY", "all_proxy"]).and_then(|(_, v)| env_url(&v));
    let https = env_var(&["HTTPS_PROXY", "https_proxy"]).and_then(|(_, v)| env_url(&v)).or(all.clone());
    let http = env_var(&["HTTP_PROXY", "http_proxy"]).and_then(|(_, v)| env_url(&v)).or(all);
    let bypass = env_var(&["NO_PROXY", "no_proxy"]).map(|(_, v)| list(&json!(v))).unwrap_or_default();
    if http.is_some() || https.is_some() {
        return Route { http, https, bypass, source: "env".into() };
    }
    if let Some(mut r) = macos() {
        r.bypass.extend(bypass);
        return r;
    }
    Route { bypass, ..Default::default() }
}

/// `scutil --proxy` 的输出 → 键值（ExceptionsList 是列表）
fn parse_scutil(out: &str) -> (HashMap<String, String>, Vec<String>) {
    let mut kv = HashMap::new();
    let mut ex = vec![];
    let mut in_ex = false;
    for line in out.lines() {
        let l = line.trim();
        if l.starts_with("ExceptionsList") {
            in_ex = true;
            continue;
        }
        if in_ex {
            if l.starts_with('}') {
                in_ex = false;
            } else if let Some((_, v)) = l.split_once(" : ") {
                ex.push(v.trim().to_string());
            }
            continue;
        }
        if let Some((k, v)) = l.split_once(" : ") {
            kv.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    (kv, ex)
}

fn scutil_route(out: &str) -> Option<Route> {
    let (kv, ex) = parse_scutil(out);
    let one = |p: &str, scheme: &str| -> Option<url::Url> {
        if kv.get(&format!("{p}Enable")).map(|s| s.as_str()) != Some("1") {
            return None;
        }
        let host = kv.get(&format!("{p}Proxy")).filter(|h| !h.is_empty())?;
        let port = kv.get(&format!("{p}Port")).and_then(|p| p.parse::<u16>().ok())?;
        url::Url::parse(&format!("{scheme}://{}:{port}", bracket(host))).ok()
    };
    let socks = one("SOCKS", "socks5h");
    let https = one("HTTPS", "http").or_else(|| socks.clone());
    let http = one("HTTP", "http").or_else(|| socks.clone());
    if http.is_none() && https.is_none() {
        return None;
    }
    let mut bypass: Vec<String> = ex.into_iter().map(|e| e.replace("*.", ".")).collect();
    bypass.retain(|e| !e.is_empty());
    Some(Route { http, https, bypass, source: "macos".into() })
}

fn macos() -> Option<Route> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let o = std::process::Command::new("scutil").arg("--proxy").output().ok()?;
    scutil_route(&String::from_utf8_lossy(&o.stdout))
}

fn bracket(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host.to_string() }
}

fn list(v: &Value) -> Vec<String> {
    let items: Vec<String> = match v {
        Value::Array(a) => a.iter().map(py::str_of).collect(),
        Value::String(s) => s.split([',', '\n', ' ', ';']).map(String::from).collect(),
        _ => vec![],
    };
    let mut out: Vec<String> = vec![];
    for x in items.into_iter().map(|x| x.trim().to_lowercase()).filter(|x| !x.is_empty()) {
        if !out.contains(&x) && out.len() < 200 {
            out.push(x);
        }
    }
    out
}

/// 本机、局域网、不带点的主机名：始终直连
pub fn always_direct(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']).trim_end_matches('.').to_lowercase();
    if let Ok(ip) = h.split('%').next().unwrap_or("").parse::<IpAddr>() {
        return !tools::is_global(ip);
    }
    h.is_empty()
        || !h.contains('.')
        || h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h == "host.docker.internal"
        || h == "host.containers.internal"
}

fn cidr(ip: IpAddr, net: &str) -> bool {
    let Some((base, bits)) = net.split_once('/') else { return false };
    let (Ok(base), Ok(bits)) = (base.parse::<IpAddr>(), bits.parse::<u32>()) else { return false };
    match (ip, base) {
        (IpAddr::V4(a), IpAddr::V4(b)) if bits <= 32 => {
            let m = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
            u32::from(a) & m == u32::from(b) & m
        }
        (IpAddr::V6(a), IpAddr::V6(b)) if bits <= 128 => {
            let m = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
            u128::from(a) & m == u128::from(b) & m
        }
        _ => false,
    }
}

/// 在不走代理的列表里：`*` 全部；IP、CIDR；域名连子域名（`example.com`、`.example.com`、`*.example.com` 一样）
pub fn bypassed(host: &str, list: &[String]) -> bool {
    let ip = host.parse::<IpAddr>().ok();
    list.iter().any(|p| {
        let p = p.trim().to_lowercase();
        if p == "*" {
            return true;
        }
        if let Some(ip) = ip {
            return if p.contains('/') { cidr(ip, &p) } else { p.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|x| x == ip) };
        }
        // 去掉端口（只对域名）
        let p = match p.rsplit_once(':') {
            Some((h, port)) if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => h.to_string(),
            _ => p,
        };
        let d = p.trim_start_matches("*.").trim_start_matches('.');
        !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
    })
}

/// 这个地址现在会不会走代理
pub fn proxied(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| current().pick(&u).is_some())
}

/// 给界面看的地址：去掉密码
pub fn masked(u: &url::Url) -> String {
    let mut u = u.clone();
    let _ = u.set_password(None);
    u.to_string().trim_end_matches('/').to_string()
}

// ---------- HTTP 客户端 ----------

fn builder_for(route: Option<Arc<Route>>) -> reqwest::ClientBuilder {
    reqwest::Client::builder().proxy(reqwest::Proxy::custom(move |u| match &route {
        Some(r) => r.pick(u),
        None => current().pick(u),
    }))
}

/// 走代理（按当时的设置）的客户端
pub fn client(f: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> reqwest::Client {
    f(builder_for(None)).build().unwrap_or_default()
}

/// 不走代理：连本机的服务、推送中转
pub fn direct(f: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> reqwest::Client {
    f(reqwest::Client::builder().no_proxy()).build().unwrap_or_default()
}

/// 走代理、连接的那一刻再查一遍是不是内网（抓网页、链接卡片、事件来源、对外通知）。
/// fetch_private：config 的 tools.fetch_private 打开时放行（对外通知不认这个开关）
pub fn guarded(fetch_private: bool, f: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> reqwest::Client {
    f(builder_for(None).dns_resolver(Arc::new(Guard { fetch_private }))).build().unwrap_or_default()
}

/// 缓存的客户端：设置变了下次取时重建
pub struct Shared {
    make: Box<dyn Fn() -> reqwest::Client + Send + Sync>,
    cell: Mutex<(u64, Option<reqwest::Client>)>,
}

impl Shared {
    pub fn new(make: impl Fn() -> reqwest::Client + Send + Sync + 'static) -> Shared {
        Shared { make: Box::new(make), cell: Mutex::new((0, None)) }
    }
    pub fn get(&self) -> reqwest::Client {
        let g = GEN.load(Ordering::Relaxed);
        let mut c = self.cell.lock();
        if c.0 != g || c.1.is_none() {
            *c = (g, Some((self.make)()));
        }
        c.1.clone().unwrap_or_default()
    }
}

/// 解析出内网地址就不连（防 DNS 重绑定）。代理自己的主机名放行
struct Guard {
    fetch_private: bool,
}

fn proxy_host(name: &str) -> bool {
    let r = current();
    [&r.http, &r.https].into_iter().flatten().any(|u| u.host_str().is_some_and(|h| h.eq_ignore_ascii_case(name)))
}

impl reqwest::dns::Resolve for Guard {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let open = (self.fetch_private && config::get_bool("tools.fetch_private", false)) || proxy_host(&host);
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            if !open && addrs.iter().any(|a| tools::private_ip(&a.ip().to_string())) {
                return Err(format!("{host} 解析到了本机或内网地址，不连").into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// 不抓内网的检查没过：Private 是内网地址，Unresolved 是本机解析不了、又要走代理
pub enum Blocked {
    Private(String),
    Unresolved(String),
}

/// 这个地址是不是本机或内网（先解析域名）。走代理时本机解析不了的也拦
pub async fn check_url(url: &str) -> Result<(), Blocked> {
    let Ok(u) = url::Url::parse(url) else { return Ok(()) };
    let host = u.host_str().unwrap_or("").trim_matches(['[', ']']).to_string();
    if host.is_empty() {
        return Ok(());
    }
    if host.split('%').next().unwrap_or("").parse::<IpAddr>().is_ok() {
        return if tools::private_ip(&host) { Err(Blocked::Private(host)) } else { Ok(()) };
    }
    let port = u.port_or_known_default().unwrap_or(80);
    match tokio::net::lookup_host((host.as_str(), port)).await {
        Ok(a) => {
            let ips: Vec<String> = a.map(|x| x.ip().to_string()).collect();
            if ips.iter().any(|ip| tools::private_ip(ip)) {
                Err(Blocked::Private(host.clone()))
            } else if ips.is_empty() && current().pick(&u).is_some() {
                Err(Blocked::Unresolved(host.clone()))
            } else {
                Ok(())
            }
        }
        Err(_) if current().pick(&u).is_some() => Err(Blocked::Unresolved(host.clone())),
        Err(_) => Ok(()),
    }
}

// ---------- 拨号（WebSocket、测试） ----------

/// 拨出去的连接：直连或经 HTTP 代理是 TCP；经 HTTPS 代理是套了一层 TLS 的 TCP
pub enum Io {
    Tcp(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for Io {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_flush(cx),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Io::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Io::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// 拨号出错在哪一步（测试代理时按它说原因）
#[derive(Debug)]
pub enum DialErr {
    /// 连不上代理本身
    Proxy(String),
    /// 代理要用户名密码，或者不对
    Auth,
    /// 代理那头说的不是这种协议
    Kind,
    /// 代理连不上目标
    Target(String),
    Timeout,
}

impl DialErr {
    pub fn text(&self) -> String {
        match self {
            DialErr::Proxy(e) => t!("连不上代理：{error}", error = e),
            DialErr::Auth => t!("代理要用户名和密码，或者填的不对"),
            DialErr::Kind => t!("代理类型不对：这个端口说的不是选的那种协议（HTTP 还是 SOCKS5）"),
            DialErr::Target(e) => t!("代理连不上这个网站：{error}", error = e),
            DialErr::Timeout => t!("超时"),
        }
    }
}

impl From<DialErr> for std::io::Error {
    fn from(e: DialErr) -> Self {
        std::io::Error::other(e.text())
    }
}

fn tls_config() -> Result<rustls::ClientConfig, String> {
    if let Some(f) = std::env::var_os("SSL_CERT_FILE") {
        let pem = std::fs::read(&f).map_err(|e| e.to_string())?;
        let mut roots = rustls::RootCertStore::empty();
        for c in rustls::pki_types::pem::PemObject::pem_slice_iter(&pem).flatten() {
            let _ = roots.add(c);
        }
        return Ok(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());
    }
    use rustls_platform_verifier::ConfigVerifierExt;
    rustls::ClientConfig::with_platform_verifier().map_err(|e| e.to_string())
}

fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("x"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn creds(p: &url::Url) -> Option<(String, String)> {
    (!p.username().is_empty()).then(|| (unescape(p.username()), unescape(p.password().unwrap_or(""))))
}

/// 连到 host:port：proxy 是 None 就直连，否则经它打一条隧道
pub async fn dial(host: &str, port: u16, proxy: Option<&url::Url>) -> Result<Io, DialErr> {
    let host = host.trim_matches(['[', ']']);
    let Some(p) = proxy else {
        return TcpStream::connect((host, port)).await.map(Io::Tcp).map_err(|e| DialErr::Target(e.to_string()));
    };
    let ph = p.host_str().unwrap_or("").trim_matches(['[', ']']).to_string();
    let pp = p.port_or_known_default().unwrap_or(if p.scheme().starts_with("socks") { 1080 } else { 80 });
    let tcp = TcpStream::connect((ph.as_str(), pp)).await.map_err(|e| DialErr::Proxy(format!("{ph}:{pp}（{e}）")))?;
    let _ = tcp.set_nodelay(true);
    match norm_scheme(p.scheme()) {
        "socks5" | "socks5h" => socks5(tcp, host, port, p).await.map(Io::Tcp),
        scheme => {
            let mut io = if scheme == "https" {
                let cfg = tls_config().map_err(DialErr::Proxy)?;
                let name = rustls::pki_types::ServerName::try_from(ph.clone()).map_err(|e| DialErr::Proxy(e.to_string()))?;
                let s = tokio_rustls::TlsConnector::from(Arc::new(cfg))
                    .connect(name, tcp)
                    .await
                    .map_err(|e| DialErr::Proxy(format!("TLS：{e}")))?;
                Io::Tls(Box::new(s))
            } else {
                Io::Tcp(tcp)
            };
            connect_tunnel(&mut io, host, port, p).await?;
            Ok(io)
        }
    }
}

async fn connect_tunnel(io: &mut Io, host: &str, port: u16, p: &url::Url) -> Result<(), DialErr> {
    let target = format!("{}:{port}", bracket(host));
    let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some((u, pw)) = creds(p) {
        req += &format!("Proxy-Authorization: Basic {}\r\n", util::b64(format!("{u}:{pw}").as_bytes()));
    }
    req += "\r\n";
    io.write_all(req.as_bytes()).await.map_err(|e| DialErr::Proxy(e.to_string()))?;
    let mut buf = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    // 一个字节一个字节读到空行：后面的字节属于隧道里的连接，不能多读
    while !buf.ends_with(b"\r\n\r\n") {
        match io.read(&mut b).await {
            Ok(0) => break,
            Ok(_) => buf.push(b[0]),
            Err(_) if buf.is_empty() => break,
            Err(e) => return Err(DialErr::Proxy(e.to_string())),
        }
        if buf.len() > 16 * 1024 || !b"HTTP/".starts_with(&buf[..buf.len().min(5)]) {
            return Err(DialErr::Kind);
        }
    }
    if !buf.starts_with(b"HTTP/") {
        return Err(if buf.is_empty() { DialErr::Proxy(t!("代理一句话没回就断开了，多半是类型不对（这个端口也许是 SOCKS5）")) } else { DialErr::Kind });
    }
    let head = String::from_utf8_lossy(&buf);
    let status: u16 = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    match status {
        200..=299 => Ok(()),
        407 => Err(DialErr::Auth),
        _ => Err(DialErr::Target(head.lines().next().unwrap_or("").trim().to_string())),
    }
}

async fn socks5(mut s: TcpStream, host: &str, port: u16, p: &url::Url) -> Result<TcpStream, DialErr> {
    let io = |e: std::io::Error| DialErr::Proxy(e.to_string());
    let auth = creds(p);
    let hello: &[u8] = if auth.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    s.write_all(hello).await.map_err(io)?;
    let mut r = [0u8; 2];
    s.read_exact(&mut r).await.map_err(|_| DialErr::Kind)?;
    if r[0] != 5 {
        return Err(DialErr::Kind);
    }
    match r[1] {
        0 => {}
        2 => {
            let (u, pw) = auth.ok_or(DialErr::Auth)?;
            let (u, pw) = (u.as_bytes(), pw.as_bytes());
            if u.len() > 255 || pw.len() > 255 {
                return Err(DialErr::Auth);
            }
            let mut m = vec![1, u.len() as u8];
            m.extend_from_slice(u);
            m.push(pw.len() as u8);
            m.extend_from_slice(pw);
            s.write_all(&m).await.map_err(io)?;
            let mut a = [0u8; 2];
            s.read_exact(&mut a).await.map_err(io)?;
            if a[1] != 0 {
                return Err(DialErr::Auth);
            }
        }
        _ => return Err(DialErr::Auth),
    }
    // socks5h：域名交给代理解析；socks5：本机解析（和 reqwest 一样）
    let mut m = vec![5, 1, 0];
    let ip = match host.parse::<IpAddr>() {
        Ok(ip) => Some(ip),
        Err(_) if p.scheme() == "socks5h" => None,
        Err(_) => Some(
            {
                let why = || DialErr::Target(t!("本机解析不了 {host}。socks5:// 是在本机解析域名，改成 socks5h:// 就交给代理解析", host = host));
                tokio::net::lookup_host((host, port)).await.map_err(|_| why())?.next().ok_or_else(why)?.ip()
            },
        ),
    };
    match ip {
        Some(IpAddr::V4(v)) => {
            m.push(1);
            m.extend_from_slice(&v.octets());
        }
        Some(IpAddr::V6(v)) => {
            m.push(4);
            m.extend_from_slice(&v.octets());
        }
        None => {
            let h = host.as_bytes();
            m.push(3);
            m.push(h.len().min(255) as u8);
            m.extend_from_slice(&h[..h.len().min(255)]);
        }
    }
    m.extend_from_slice(&port.to_be_bytes());
    s.write_all(&m).await.map_err(io)?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head).await.map_err(io)?;
    if head[1] != 0 {
        let why = match head[1] {
            2 => "not allowed",
            3 => "network unreachable",
            4 => "host unreachable",
            5 => "connection refused",
            6 => "TTL expired",
            _ => "general failure",
        };
        return Err(DialErr::Target(format!("SOCKS5 {why}")));
    }
    let skip = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut n = [0u8; 1];
            s.read_exact(&mut n).await.map_err(io)?;
            n[0] as usize
        }
        _ => return Err(DialErr::Kind),
    };
    let mut rest = vec![0u8; skip + 2];
    s.read_exact(&mut rest).await.map_err(io)?;
    Ok(s)
}

pub type WsStream = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<Io>>;

/// 连 WebSocket（ws / wss），按当时的设置走代理
pub async fn ws_connect<R>(
    req: R,
    cfg: Option<tokio_tungstenite::tungstenite::protocol::WebSocketConfig>,
) -> Result<(WsStream, tokio_tungstenite::tungstenite::handshake::client::Response), tokio_tungstenite::tungstenite::Error>
where
    R: tokio_tungstenite::tungstenite::client::IntoClientRequest + Unpin,
{
    use tokio_tungstenite::tungstenite::Error as WsErr;
    let req = req.into_client_request()?;
    let uri = req.uri().clone();
    let tls = uri.scheme_str() == Some("wss");
    let host = uri.host().unwrap_or("").to_string();
    let port = uri.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let u = url::Url::parse(&format!("{}://{}:{port}/", if tls { "wss" } else { "ws" }, bracket(host.trim_matches(['[', ']']))))
        .map_err(|e| WsErr::Io(std::io::Error::other(e.to_string())))?;
    let proxy = current().pick(&u);
    let io = tokio::time::timeout(Duration::from_secs(30), dial(&host, port, proxy.as_ref()))
        .await
        .map_err(|_| WsErr::Io(std::io::Error::other(DialErr::Timeout.text())))?
        .map_err(|e| WsErr::Io(e.into()))?;
    tokio_tungstenite::client_async_tls_with_config(req, io, cfg, None).await
}

// ---------- 子进程 ----------

/// 应用子进程的环境变量：照设置加上（或去掉）代理变量。应用自己填的由调用方在后面覆盖
pub fn child_env(env: &mut HashMap<String, String>) {
    let r = current();
    let manual = r.source == "manual";
    let from_macos = r.source == "macos";
    if r.source == "off" {
        for k in VARS {
            env.remove(k);
        }
        return;
    }
    if !(manual || from_macos) || !r.any() {
        return; // 跟随环境变量：子进程本来就继承了
    }
    if manual {
        for k in VARS {
            env.remove(k);
        }
    }
    let set = |env: &mut HashMap<String, String>, k: &str, u: &Option<url::Url>| {
        if let Some(u) = u {
            let v = u.to_string().trim_end_matches('/').to_string();
            env.insert(k.to_uppercase(), v.clone());
            env.insert(k.to_lowercase(), v);
        }
    };
    set(env, "HTTP_PROXY", &r.http);
    set(env, "HTTPS_PROXY", &r.https);
    set(env, "ALL_PROXY", &r.https.clone().or(r.http.clone()));
    let mut no: Vec<String> = ALWAYS_DIRECT.split(',').map(String::from).collect();
    no.extend(r.bypass.iter().cloned());
    let no = no.join(",");
    env.insert("NO_PROXY".into(), no.clone());
    env.insert("no_proxy".into(), no);
}

/// 给一条命令带上代理变量（它继承服务的环境时用）
pub fn apply_cmd(cmd: &mut tokio::process::Command) {
    let mut env: HashMap<String, String> = std::env::vars().filter(|(k, _)| VARS.contains(&k.as_str())).collect();
    let before = env.clone();
    child_env(&mut env);
    for k in VARS {
        match env.get(k) {
            Some(v) => {
                cmd.env(k, v);
            }
            None if before.contains_key(k) => {
                cmd.env_remove(k);
            }
            None => {}
        }
    }
}

// ---------- 自动发现 ----------

/// 本机这个端口上是什么代理：先看是不是 SOCKS5，再看 HTTP（HTTP 优先给，子进程认得的多）
async fn probe(port: u16) -> Option<&'static str> {
    let t = Duration::from_millis(600);
    let socks = async {
        let mut s = tokio::time::timeout(t, TcpStream::connect(("127.0.0.1", port))).await.ok()?.ok()?;
        // 说可以不验、也可以用户名密码：要密码的代理回 2（或者回 0xff 说都不行），不要的回 0
        s.write_all(&[5, 2, 0, 2]).await.ok()?;
        let mut r = [0u8; 2];
        tokio::time::timeout(t, s.read_exact(&mut r)).await.ok()?.ok()?;
        (r[0] == 5 && matches!(r[1], 0 | 2 | 0xff)).then_some(())
    };
    let http = async {
        let mut s = tokio::time::timeout(t, TcpStream::connect(("127.0.0.1", port))).await.ok()?.ok()?;
        // 连一个不存在的端口：代理会回 502 / 503 之类，普通网站回 400
        s.write_all(b"CONNECT 127.0.0.1:9 HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n").await.ok()?;
        let mut buf = vec![0u8; 1024];
        let n = tokio::time::timeout(t, s.read(&mut buf)).await.ok()?.ok()?;
        let head = String::from_utf8_lossy(&buf[..n]).to_lowercase();
        let status: u16 = head.strip_prefix("http/")?.split_whitespace().nth(1)?.parse().ok()?;
        ([200, 407, 502, 503, 504].contains(&status) || head.contains("\nproxy-")).then_some(())
    };
    let (s, h) = tokio::join!(socks, http);
    if h.is_some() {
        Some("http")
    } else if s.is_some() {
        Some("socks5")
    } else {
        None
    }
}

async fn detect() -> Vec<Value> {
    let mut out: Vec<Value> = vec![];
    let push = |source: String, u: &url::Url, out: &mut Vec<Value>| {
        let m = masked(u);
        if !out.iter().any(|x| x["url"] == m.as_str()) {
            out.push(json!({"source": source, "url": m, "auth": !u.username().is_empty()}));
        }
    };
    for k in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY", "https_proxy", "http_proxy", "all_proxy"] {
        if let Some(u) = std::env::var(k).ok().and_then(|v| env_url(v.trim())) {
            push(t!("环境变量 {name}", name = k), &u, &mut out);
        }
    }
    if let Some(r) = tokio::task::spawn_blocking(macos).await.ok().flatten() {
        for u in [&r.https, &r.http].into_iter().flatten() {
            push(t!("macOS 系统代理"), u, &mut out);
        }
    }
    let ports: Vec<u16> = match config::get("proxy.probe_ports") {
        Value::Array(a) => a.iter().filter_map(|p| p.as_u64().map(|p| p as u16)).collect(),
        _ => PROBE_PORTS.to_vec(),
    };
    let found = futures::future::join_all(ports.iter().map(|p| probe(*p))).await;
    for (p, kind) in ports.iter().zip(found) {
        if let Some(k) = kind
            && let Ok(u) = url::Url::parse(&format!("{k}://127.0.0.1:{p}"))
        {
            push(t!("本机 {port} 端口", port = p), &u, &mut out);
        }
    }
    out
}

// ---------- 测试 ----------

fn test_targets() -> Vec<(String, String)> {
    if let Value::Array(a) = config::get("proxy.test_urls") {
        let v: Vec<(String, String)> = a.iter().map(|x| (py::str_of(&x["name"]), py::str_of(&x["url"]))).collect();
        if !v.is_empty() {
            return v;
        }
    }
    vec![(t!("国内网站"), "https://www.qq.com/".into()), (t!("国外网站"), "https://www.google.com/generate_204".into())]
}

async fn try_one(route: Arc<Route>, name: String, url: String) -> Value {
    let t0 = std::time::Instant::now();
    let Ok(u) = url::Url::parse(&url) else { return json!({"name": name, "url": url, "ok": false, "error": t!("网址不对")}) };
    let proxy = route.pick(&u);
    let fail = |e: String| json!({"name": name, "url": url, "ok": false, "proxy": proxy.is_some(), "error": e});
    // 先自己打一条隧道，说得清是哪一步不行
    if let Some(p) = &proxy {
        let host = u.host_str().unwrap_or("").to_string();
        let port = u.port_or_known_default().unwrap_or(443);
        match tokio::time::timeout(Duration::from_secs(10), dial(&host, port, Some(p))).await {
            Err(_) => return fail(DialErr::Timeout.text()),
            Ok(Err(e)) => return fail(e.text()),
            Ok(Ok(_)) => {}
        }
    }
    let c = builder_for(Some(route.clone()))
        .timeout(Duration::from_secs(12))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default();
    match c.get(&url).header("user-agent", "Mozilla/5.0 (compatible; open-super-agent proxy test)").send().await {
        Ok(r) => json!({"name": name, "url": url, "ok": true, "proxy": proxy.is_some(), "status": r.status().as_u16(),
                        "ms": t0.elapsed().as_millis() as u64}),
        Err(e) if e.is_timeout() => fail(DialErr::Timeout.text()),
        Err(e) => {
            let mut s = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(x) = src {
                s = x.to_string();
                src = x.source();
            }
            fail(py::head(&s, 200))
        }
    }
}

// ---------- 接口 ----------

fn public() -> Value {
    let s = Saved::load();
    let r = current();
    let has_pw = vault::get(PASSWORD).is_some_and(|p| !p.is_empty());
    json!({
        "mode": s.mode, "url": s.url, "username": s.username, "has_password": has_pw, "bypass": s.bypass,
        "current": {"source": r.source, "http": r.http.as_ref().map(masked), "https": r.https.as_ref().map(masked), "bypass": r.bypass},
        "locked": security::demo(),
    })
}

/// 界面上填的 → Saved（粘贴的整条地址里的用户名密码拆出来）。返回 (设置, 密码)：密码是 None 表示没改
fn parse_body(d: &Value, old: &Saved) -> Result<(Saved, Option<String>), String> {
    let mode = d["mode"].as_str().unwrap_or(&old.mode).to_string();
    if !MODES.contains(&mode.as_str()) {
        return Err(t!("代理方式只能是 system、manual、off"));
    }
    let mut username = d.get("username").map(|v| if v.is_null() { String::new() } else { py::str_of(v).trim().to_string() }).unwrap_or(old.username.clone());
    let mut password = d.get("password").filter(|v| v.is_string()).map(py::str_of).filter(|p| !p.is_empty());
    let raw = d.get("url").map(|v| if v.is_null() { String::new() } else { py::str_of(v).trim().to_string() }).unwrap_or(old.url.clone());
    let mut url = String::new();
    if !raw.is_empty() {
        let with = if raw.contains("://") { raw.clone() } else { format!("http://{raw}") };
        let mut u = url::Url::parse(&with).map_err(|_| t!("代理地址看不懂：要像 http://127.0.0.1:7890 或 socks5://127.0.0.1:1080"))?;
        let scheme = norm_scheme(u.scheme()).to_string();
        if !SCHEMES.contains(&scheme.as_str()) || u.host_str().is_none_or(|h| h.is_empty()) {
            return Err(t!("代理地址看不懂：要像 http://127.0.0.1:7890 或 socks5://127.0.0.1:1080"));
        }
        if !u.username().is_empty() {
            username = unescape(u.username());
            if let Some(p) = u.password().filter(|p| !p.is_empty()) {
                password = Some(unescape(p));
            }
        }
        let _ = u.set_username("");
        let _ = u.set_password(None);
        let port = u.port_or_known_default().unwrap_or(if scheme.starts_with("socks") { 1080 } else { 80 });
        url = format!("{scheme}://{}:{port}", bracket(u.host_str().unwrap_or("")));
    }
    if mode == "manual" && url.is_empty() {
        return Err(t!("选了手动设置，要填代理地址"));
    }
    let bypass = if d.get("bypass").is_some() { list(&d["bypass"]) } else { old.bypass.clone() };
    Ok((Saved { mode, url, username, bypass }, password))
}

fn deny_demo() -> Result<(), ApiError> {
    if security::demo() {
        return Err(ApiError::new(403, t!("演示模式下不能改网络代理")));
    }
    Ok(())
}

async fn get_proxy() -> Res {
    ok(public())
}

async fn put_proxy(Body(d): Body) -> Res {
    deny_demo()?;
    let old = Saved::load();
    let (s, pw) = parse_body(&d, &old)?;
    memory::set_setting("proxy", &json!({"mode": s.mode, "url": s.url, "username": s.username, "bypass": s.bypass}));
    if s.username.is_empty() || py::truthy(&d["clear_password"]) {
        vault::delete(PASSWORD);
    } else if let Some(p) = pw {
        vault::put(PASSWORD, &p)?;
    }
    let s2 = s.clone();
    let route = tokio::task::spawn_blocking(move || route_of(&s2, vault::get(PASSWORD).as_deref())).await.unwrap_or_default();
    set_route(route);
    server::broadcast(json!({"type": "settings_changed"}));
    ok(public())
}

/// 用界面上还没保存的设置试两个网址（没填密码就用存着的）
async fn test_proxy(Body(d): Body) -> Res {
    deny_demo()?;
    let old = Saved::load();
    let (s, pw) = parse_body(&d, &old)?;
    let pw = pw.or_else(|| if s.username.is_empty() { None } else { vault::get(PASSWORD) });
    let route = Arc::new(tokio::task::spawn_blocking(move || route_of(&s, pw.as_deref())).await.unwrap_or_default());
    let results = futures::future::join_all(test_targets().into_iter().map(|(n, u)| try_one(route.clone(), n, u))).await;
    ok(json!({"results": results, "proxy": route.any()}))
}

async fn detect_proxy() -> Res {
    deny_demo()?;
    ok(json!({"found": detect().await}))
}

/// /api/proxy、/api/proxy/test、/api/proxy/detect
pub fn routes() -> axum::Router {
    axum::Router::new()
        .route("/api/proxy", get(get_proxy).put(put_proxy))
        .route("/api/proxy/test", post(test_proxy))
        .route("/api/proxy/detect", get(detect_proxy))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(url: &str, bypass: &[&str]) -> Route {
        let u = url::Url::parse(url).unwrap();
        Route { http: Some(u.clone()), https: Some(u), bypass: bypass.iter().map(|s| s.to_string()).collect(), source: "manual".into() }
    }

    #[test]
    fn picks() {
        let route = r("http://127.0.0.1:7890", &["example.com", "10.9.0.0/16", ".corp"]);
        let p = |s: &str| route.pick(&url::Url::parse(s).unwrap()).is_some();
        assert!(p("https://api.openai.com/v1"));
        assert!(p("wss://gateway.discord.gg"));
        assert!(!p("http://127.0.0.1:11434/v1"));
        assert!(!p("http://192.168.1.5/"));
        assert!(!p("http://[::1]:8080/"));
        assert!(!p("http://localhost:3000/"));
        assert!(!p("http://computer:9222/"));
        assert!(!p("http://host.docker.internal:11434/"));
        assert!(!p("https://a.example.com/"));
        assert!(!p("https://example.com/"));
        assert!(p("https://notexample.com/"));
        assert!(!p("https://x.corp/"));
        assert!(!p("http://printer.local/"));
        assert!(!r("http://p:1", &["*"]).pick(&url::Url::parse("https://a.com").unwrap()).is_some());
    }

    #[test]
    fn scutil() {
        let out = "<dictionary> {\n  ExceptionsList : <array> {\n    0 : 127.0.0.1\n    1 : *.lan\n  }\n  HTTPEnable : 1\n  HTTPPort : 7890\n  HTTPProxy : 127.0.0.1\n  HTTPSEnable : 1\n  HTTPSPort : 7890\n  HTTPSProxy : 127.0.0.1\n  SOCKSEnable : 0\n}\n";
        let r = scutil_route(out).unwrap();
        assert_eq!(r.https.unwrap().as_str(), "http://127.0.0.1:7890/");
        assert_eq!(r.bypass, vec!["127.0.0.1".to_string(), ".lan".to_string()]);
        assert!(scutil_route("<dictionary> {\n  HTTPEnable : 0\n}").is_none());
        let s = scutil_route("<dictionary> {\n  SOCKSEnable : 1\n  SOCKSPort : 1080\n  SOCKSProxy : 127.0.0.1\n}").unwrap();
        assert_eq!(s.http.unwrap().scheme(), "socks5h");
    }

    #[test]
    fn body() {
        let old = Saved { mode: "system".into(), ..Default::default() };
        let (s, pw) = parse_body(&json!({"mode": "manual", "url": "socks5://al%40ice:p%3Ass@10.0.0.2:1080"}), &old).unwrap();
        assert_eq!(s.url, "socks5://10.0.0.2:1080");
        assert_eq!(s.username, "al@ice");
        assert_eq!(pw.as_deref(), Some("p:ss"));
        let (s, _) = parse_body(&json!({"mode": "manual", "url": "127.0.0.1:7890"}), &old).unwrap();
        assert_eq!(s.url, "http://127.0.0.1:7890");
        // 出错的说法要读配置里的语言，在接口测试（contract/test_net.py）里测
        let u = with_auth("http://h:1", "a b", "c@d").unwrap();
        assert_eq!(creds(&u), Some(("a b".to_string(), "c@d".to_string())));
    }

    /// 假的目标：收到什么回什么
    async fn echo() -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut b = [0u8; 64];
                    while let Ok(n) = c.read(&mut b).await {
                        if n == 0 || c.write_all(&b[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        port
    }

    /// 假的代理：http（CONNECT，要 alice:pw）或 socks5（要 alice:pw），记下要连的目标；*.test 都连到 127.0.0.1
    async fn fake_proxy(kind: &'static str, seen: Arc<Mutex<Vec<String>>>) -> u16 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let seen = seen.clone();
                tokio::spawn(async move {
                    let target = if kind == "http" {
                        let mut head = vec![];
                        let mut b = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") && c.read(&mut b).await.unwrap_or(0) == 1 {
                            head.push(b[0]);
                        }
                        let h = String::from_utf8_lossy(&head).to_string();
                        if !h.contains(&format!("Proxy-Authorization: Basic {}", util::b64(b"alice:pw"))) {
                            let _ = c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await;
                            return;
                        }
                        let t = h.split_whitespace().nth(1).unwrap_or("").to_string();
                        let _ = c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
                        t
                    } else {
                        let mut g = [0u8; 2];
                        c.read_exact(&mut g).await.unwrap();
                        let mut m = vec![0u8; g[1] as usize];
                        c.read_exact(&mut m).await.unwrap();
                        c.write_all(&[5, 2]).await.unwrap();
                        let mut a = [0u8; 2];
                        c.read_exact(&mut a).await.unwrap();
                        let mut u = vec![0u8; a[1] as usize];
                        c.read_exact(&mut u).await.unwrap();
                        let mut pl = [0u8; 1];
                        c.read_exact(&mut pl).await.unwrap();
                        let mut pw = vec![0u8; pl[0] as usize];
                        c.read_exact(&mut pw).await.unwrap();
                        if u != b"alice" || pw != b"pw" {
                            let _ = c.write_all(&[1, 1]).await;
                            return;
                        }
                        c.write_all(&[1, 0]).await.unwrap();
                        let mut r = [0u8; 4];
                        c.read_exact(&mut r).await.unwrap();
                        let host = match r[3] {
                            3 => {
                                let mut n = [0u8; 1];
                                c.read_exact(&mut n).await.unwrap();
                                let mut h = vec![0u8; n[0] as usize];
                                c.read_exact(&mut h).await.unwrap();
                                String::from_utf8(h).unwrap()
                            }
                            _ => {
                                let mut ip = [0u8; 4];
                                c.read_exact(&mut ip).await.unwrap();
                                std::net::Ipv4Addr::from(ip).to_string()
                            }
                        };
                        let mut p = [0u8; 2];
                        c.read_exact(&mut p).await.unwrap();
                        c.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
                        format!("{host}:{}", u16::from_be_bytes(p))
                    };
                    seen.lock().push(target.clone());
                    let (h, p) = target.rsplit_once(':').unwrap();
                    let h = if h.ends_with(".test") { "127.0.0.1" } else { h };
                    let mut up = TcpStream::connect((h, p.parse::<u16>().unwrap())).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
                });
            }
        });
        port
    }

    async fn roundtrip(io: &mut Io) -> Vec<u8> {
        io.write_all(b"ping").await.unwrap();
        let mut b = [0u8; 4];
        io.read_exact(&mut b).await.unwrap();
        b.to_vec()
    }

    #[tokio::test]
    async fn dials() {
        let target = echo().await;
        let seen = Arc::new(Mutex::new(vec![]));
        let hp = fake_proxy("http", seen.clone()).await;
        let sp = fake_proxy("socks", seen.clone()).await;
        let u = |s: String| url::Url::parse(&s).unwrap();
        // HTTP CONNECT，带用户名密码
        let mut io = dial("echo.test", target, Some(&u(format!("http://alice:pw@127.0.0.1:{hp}")))).await.unwrap();
        assert_eq!(roundtrip(&mut io).await, b"ping");
        assert!(matches!(dial("echo.test", target, Some(&u(format!("http://alice:bad@127.0.0.1:{hp}")))).await, Err(DialErr::Auth)));
        // SOCKS5（socks5h：域名交给代理）
        let mut io = dial("echo.test", target, Some(&u(format!("socks5h://alice:pw@127.0.0.1:{sp}")))).await.unwrap();
        assert_eq!(roundtrip(&mut io).await, b"ping");
        assert!(matches!(dial("echo.test", target, Some(&u(format!("socks5h://alice:no@127.0.0.1:{sp}")))).await, Err(DialErr::Auth)));
        // 类型不对：拿 HTTP 的说法去连 SOCKS5 端口
        assert!(matches!(dial("echo.test", target, Some(&u(format!("http://alice:pw@127.0.0.1:{sp}")))).await, Err(DialErr::Kind) | Err(DialErr::Proxy(_))));
        // 代理没开
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(matches!(dial("echo.test", target, Some(&u(format!("http://127.0.0.1:{closed}")))).await, Err(DialErr::Proxy(_))));
        let s = seen.lock().clone();
        assert!(s.contains(&format!("echo.test:{target}")));
    }

    #[test]
    fn child() {
        *ROUTE.write() = Arc::new(r("http://u:p@127.0.0.1:7890", &["intra.example"]));
        let mut env = HashMap::from([("HTTP_PROXY".to_string(), "http://old:1".to_string()), ("PATH".into(), "/bin".into())]);
        child_env(&mut env);
        assert_eq!(env["HTTPS_PROXY"], "http://u:p@127.0.0.1:7890");
        assert_eq!(env["http_proxy"], "http://u:p@127.0.0.1:7890");
        assert!(env["NO_PROXY"].contains("intra.example") && env["NO_PROXY"].contains("192.168.0.0/16"));
        *ROUTE.write() = Arc::new(Route { source: "off".into(), ..Default::default() });
        child_env(&mut env);
        assert!(!env.contains_key("HTTPS_PROXY") && env.contains_key("PATH"));
        *ROUTE.write() = Arc::new(Route::default());
    }
}
