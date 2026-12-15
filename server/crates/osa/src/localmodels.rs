//! 找本机的模型服务：GET /api/providers/local。
//!
//! 挨个试常用的端口，按“指纹”认是哪一种，不靠端口猜（8000 上可能是 vLLM，也可能是 oMLX 或者别的网站）：
//! - Ollama（11434）：GET /api/version 有 version
//! - LM Studio（1234）：它自己的接口 GET /api/v1/models 有 models，或 /api/v0/models 有 data
//! - llama.cpp（新版 9931，老版 8080）：/v1/models 的 owned_by 是 llamacpp，或 GET /props 有 default_generation_settings / total_slots
//! - vLLM、oMLX（8000）：/v1/models 的 owned_by 是 vllm / omlx
//! - Jan（1337）：/v1/models 的 owned_by 是 llama.cpp / mlx / remote
//! - Xinference（9997）：GET /v1/cluster/version 有 version，或 owned_by 是 xinference
//! - magpie（~/.config/magpie/settings.json 的 port，默认 3425）：GET /api/hello 回 {"name": "magpie"}
//!
//! 在 Docker 里（/.dockerenv）另试 host.docker.internal。演示模式和服务器锁下不探：服务器上的“本机”是服务器自己。
//! 每个地址最多等 1.5 秒，一起探；不走代理。OSA_LOCAL_PORTS（kind=端口,…）只给测试用：只探列出的这几个。

use crate::{providers, security};
use futures::future::join_all;
use serde_json::{Value, json};
use std::time::Duration;

/// 认得出的几种：id（也是服务商预设的 id）、名字、默认端口
const KINDS: [(&str, &str, &[u16]); 8] = [
    ("ollama", "Ollama", &[11434]),
    ("lmstudio", "LM Studio", &[1234]),
    ("llamacpp", "llama.cpp", &[9931, 8080]),
    ("vllm", "vLLM", &[8000]),
    ("omlx", "oMLX", &[8000]),
    ("jan", "Jan", &[1337]),
    ("xinference", "Xinference", &[9997]),
    ("magpie", "magpie", &[3425]),
];

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().timeout(Duration::from_millis(1500)).build().expect("http client")
}

async fn get_json(c: &reqwest::Client, url: &str) -> Option<Value> {
    let r = c.get(url).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json::<Value>().await.ok()
}

fn ids(v: &Value) -> Vec<String> {
    v["data"].as_array().map(|a| a.iter().filter_map(|x| x["id"].as_str().map(String::from)).collect()).unwrap_or_default()
}

fn owned_by(v: &Value, words: &[&str]) -> bool {
    v["data"].as_array().is_some_and(|a| {
        a.iter().any(|x| {
            let o = x["owned_by"].as_str().unwrap_or("").to_lowercase();
            words.iter().any(|w| o.contains(w))
        })
    })
}

/// 看一个地址是不是这一种。是的话返回它的模型
async fn probe(c: &reqwest::Client, kind: &str, root: &str) -> Option<Vec<String>> {
    let models = || async { get_json(c, &format!("{root}/v1/models")).await };
    match kind {
        "ollama" => {
            let v = get_json(c, &format!("{root}/api/version")).await?;
            v.get("version")?;
            let tags = get_json(c, &format!("{root}/api/tags")).await.unwrap_or(json!({}));
            Some(tags["models"].as_array().map(|a| a.iter().filter_map(|m| m["name"].as_str().map(String::from)).collect()).unwrap_or_default())
        }
        "lmstudio" => {
            if let Some(v) = get_json(c, &format!("{root}/api/v1/models")).await.filter(|v| v["models"].is_array()) {
                let keys = v["models"].as_array().map(|a| a.iter().filter_map(|m| m["key"].as_str().map(String::from)).collect());
                return Some(keys.unwrap_or_default());
            }
            let v = get_json(c, &format!("{root}/api/v0/models")).await.filter(|v| v["data"].is_array())?;
            Some(ids(&v))
        }
        "llamacpp" => {
            let v = models().await?;
            if owned_by(&v, &["llamacpp", "llama.cpp"]) {
                return Some(ids(&v));
            }
            let p = get_json(c, &format!("{root}/props")).await?;
            (p.get("default_generation_settings").is_some() || p.get("total_slots").is_some()).then(|| ids(&v))
        }
        "vllm" => {
            let v = models().await?;
            owned_by(&v, &["vllm"]).then(|| ids(&v))
        }
        "omlx" => {
            let v = models().await?;
            owned_by(&v, &["omlx"]).then(|| ids(&v))
        }
        "jan" => {
            let v = models().await?;
            owned_by(&v, &["llama.cpp", "mlx", "remote"]).then(|| ids(&v))
        }
        "xinference" => {
            let v = models().await?;
            if owned_by(&v, &["xinference"]) {
                return Some(ids(&v));
            }
            get_json(c, &format!("{root}/v1/cluster/version")).await?.get("version")?;
            Some(ids(&v))
        }
        "magpie" => {
            let h = get_json(c, &format!("{root}/api/hello")).await?;
            if h["name"] != "magpie" {
                return None;
            }
            let v = get_json(c, &format!("{root}/v1/models")).await.unwrap_or(json!({}));
            // 只数对话模型（画图、视频的另外标了 kind）
            Some(
                v["data"]
                    .as_array()
                    .map(|a| a.iter().filter(|x| x["kind"].is_null() || x["kind"] == "chat").filter_map(|x| x["id"].as_str().map(String::from)).collect())
                    .unwrap_or_default(),
            )
        }
        _ => None,
    }
}

/// magpie 自己的设置里写的端口
fn magpie_port() -> u16 {
    let dir = match std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        Some(x) => std::path::PathBuf::from(x),
        None => match std::env::var_os("HOME") {
            Some(h) => std::path::PathBuf::from(h).join(".config"),
            None => return 3425,
        },
    };
    std::fs::read_to_string(dir.join("magpie").join("settings.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["port"].as_u64())
        .filter(|p| *p > 0 && *p < 65536)
        .map(|p| p as u16)
        .unwrap_or(3425)
}

fn in_container() -> bool {
    std::path::Path::new("/.dockerenv").exists() || std::path::Path::new("/run/.containerenv").exists()
}

/// 要试的 (种类, 端口)
fn targets() -> Vec<(String, u16)> {
    if let Ok(s) = std::env::var("OSA_LOCAL_PORTS") {
        return s
            .split(',')
            .filter_map(|x| {
                let (k, p) = x.trim().split_once('=')?;
                Some((k.trim().to_string(), p.trim().parse().ok()?))
            })
            .collect();
    }
    KINDS
        .iter()
        .flat_map(|(k, _, ps)| ps.iter().map(|p| (k.to_string(), if *k == "magpie" { magpie_port() } else { *p })))
        .collect()
}

fn title_of(kind: &str) -> &'static str {
    KINDS.iter().find(|k| k.0 == kind).map(|k| k.1).unwrap_or("")
}

/// 地址是不是指同一个本机服务：localhost、127.0.0.1、::1 算一样，再比端口
fn same_local(a: &str, b: &str) -> bool {
    let norm = |u: &str| {
        let p = reqwest::Url::parse(u).ok()?;
        let h = p.host_str()?.trim_matches(['[', ']']).to_lowercase();
        let h = if h == "localhost" || h == "127.0.0.1" || h == "::1" || h == "0.0.0.0" { "local".to_string() } else { h };
        Some((h, p.port_or_known_default()?))
    };
    norm(a).is_some() && norm(a) == norm(b)
}

/// 不探的原因（演示模式、服务器锁）；能探是空
pub fn off_reason() -> String {
    if security::demo() {
        return t!("演示服务器上不找本机的模型服务");
    }
    if !security::local_exec() {
        return t!("这台服务器锁着，不找本机的模型服务");
    }
    String::new()
}

pub async fn discover() -> Value {
    let off = off_reason();
    if !off.is_empty() {
        return json!({"items": [], "off": off});
    }
    let mut hosts = vec!["127.0.0.1"];
    if in_container() {
        hosts.push("host.docker.internal");
    }
    let c = http();
    let jobs: Vec<(String, String, u16)> =
        hosts.iter().flat_map(|h| targets().into_iter().map(move |(k, p)| (k, h.to_string(), p))).collect();
    let found = join_all(jobs.iter().map(|(k, h, p)| {
        let c = c.clone();
        async move { probe(&c, k, &format!("http://{h}:{p}")).await }
    }))
    .await;
    let existing = providers::public();
    let mut items: Vec<Value> = vec![];
    for ((kind, host, port), models) in jobs.into_iter().zip(found) {
        let Some(models) = models else { continue };
        let shown = if host == "127.0.0.1" { "localhost" } else { host.as_str() };
        let base_url = format!("http://{shown}:{port}/v1");
        // 同一个端口认出两种（不会，但防一下）：只留第一个
        if items.iter().any(|x| same_local(x["base_url"].as_str().unwrap_or(""), &base_url)) {
            continue;
        }
        let added = existing.iter().find(|p| same_local(p["base_url"].as_str().unwrap_or(""), &base_url)).map(|p| p["name"].clone());
        items.push(json!({"id": kind, "title": title_of(&kind), "preset": kind, "base_url": base_url, "models": models.len(),
                          "sample": models.iter().take(3).collect::<Vec<_>>(), "added": added.unwrap_or(Value::Null)}));
    }
    json!({"items": items, "off": ""})
}

pub fn routes() -> axum::Router {
    axum::Router::new().route("/api/providers/local", axum::routing::get(api_local))
}

async fn api_local() -> crate::web::Res {
    crate::web::ok(discover().await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_urls() {
        assert!(same_local("http://localhost:11434/v1", "http://127.0.0.1:11434"));
        assert!(same_local("http://[::1]:1234/v1", "http://localhost:1234/v1"));
        assert!(!same_local("http://localhost:11434/v1", "http://localhost:1234/v1"));
        assert!(!same_local("http://localhost:8000/v1", "http://host.docker.internal:8000/v1"));
        assert!(!same_local("nope", "nope"));
    }
}
