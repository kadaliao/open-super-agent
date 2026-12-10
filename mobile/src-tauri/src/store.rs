//! App 自己的设置：连的是哪台服务器、同意过哪一版 AI 说明。放在 App 的数据目录（Library/Application Support/<bundle id>/mobile.json）。
//! 登录状态是服务器种的 cookie，在 WKWebView 自己的存储里；推送的钥匙在钥匙串里（Swift 那边管）。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Config {
    /// 连的服务器，只留到域名和端口，比如 https://osa.example.com
    pub url: Option<String>,
    /// 同意过的“AI 和你的数据”说明是第几版（0 是还没同意过）。说明改了就把 lib.rs 的 NOTICE_VERSION 加 1，大家再看一次
    #[serde(default)]
    pub ai_notice: u32,
}

fn file(dir: &PathBuf) -> PathBuf {
    let _ = std::fs::create_dir_all(dir);
    dir.join("mobile.json")
}

pub fn load(dir: &PathBuf) -> Config {
    std::fs::read(file(dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save(dir: &PathBuf, cfg: &Config) {
    if let Ok(b) = serde_json::to_vec_pretty(cfg) {
        let _ = std::fs::write(file(dir), b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_config_has_no_ai_notice() {
        let c: Config = serde_json::from_str(r#"{"url":"https://osa.example.com"}"#).unwrap();
        assert_eq!((c.url.as_deref(), c.ai_notice), (Some("https://osa.example.com"), 0));
    }
}
