//! 派到你的 Mac 上做的任务用的电脑：每台登记过的 Mac 一个 Computer，后端是 Host 的 Mac 那一种
//! （host.rs 的 Place::Mac），动手的那一步经 link.rs 的连接交给那台 Mac 上的小程序。
//!
//! 服务器上的 Bot 平时用服务器自己的电脑（Docker 沙盒 / 云电脑）；有些事只有你的 Mac 上才做得了（Mac 上登录着的 App、本地文件、
//! 只装在 Mac 上的软件），Bot 就把那个任务派到某一台 Mac 上（dispatch 的 mac，每次先问你，见 router.rs）。
//! 这个任务里的电脑工具用的就是那台 Mac：每台 Mac 一个 MacComputer。
//!
//! 和本机电脑（host.rs）一样：Bot 用 Mac 上单独开的 Chrome，文件只在 Mac 的工作文件夹里，有权限的话还能用屏幕和鼠标键盘。
//! 排队、确认卡片、你一动鼠标就停这些都在服务器上照常做，只是真正动手的那一步经连接交给 Mac：
//! 浏览器控制脚本、整个屏幕的动作、截图、读写文件、终端命令。不同的地方：
//! - 终端每台单独开关（电脑面板里，哪台设备上都能开关，默认关），不看服务器锁；那台 Mac 上的 App 太旧时没有。
//!   每条命令照样先问你（approvals.rs 把你的 Mac 和本机一样对待）。
//! - 操作整个屏幕看那台 Mac 的两个权限。
//! - 不看服务器的服务器锁（security）：动手的是你的 Mac，不是服务器。

use super::base::Computer;
use super::host::Host;
use crate::{config, i18n, security, server};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

static MACS: LazyLock<Mutex<BTreeMap<i64, Arc<Computer>>>> = LazyLock::new(Default::default);
static QUEUED: AtomicBool = AtomicBool::new(false);

/// 某台 Mac 的状态变了（连上、断开、谁在用、接手）：告诉前端（几件事前后脚发生时只发一次）
pub fn changed() {
    if QUEUED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(h) = tokio::runtime::Handle::try_current() else {
        QUEUED.store(false, Ordering::SeqCst);
        return;
    };
    h.spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        QUEUED.store(false, Ordering::SeqCst);
        server::broadcast(json!({"type": "macs", "macs": macs_state().await}));
    });
}

/// 那台 Mac 的电脑（不管连没连着；用的时候没连上会报错）
pub fn get(lid: i64) -> Arc<Computer> {
    MACS.lock()
        .entry(lid)
        .or_insert_with(|| {
            let c = Computer::new(0, Box::new(Host::mac(lid)), Some(Arc::new(changed)));
            {
                let mut s = c.st.lock();
                s.width = config::get_i64("computer.width", 1280);
                s.height = config::get_i64("computer.height", 800);
            }
            c
        })
        .clone()
}

pub fn drop_mac(lid: i64) {
    MACS.lock().remove(&lid);
}

pub fn computers() -> Vec<Arc<Computer>> {
    MACS.lock().values().cloned().collect()
}

/// 一台 Mac 给前端的样子
pub async fn mac_state(r: &Value) -> Value {
    let lid = r["id"].as_i64().unwrap_or(0);
    let lk = super::link::connected(lid);
    let mut out = r.clone();
    out["can_shell"] = json!(lk.as_ref().is_some_and(|l| l.can_shell));
    out["users"] = json!([]);
    out["controller"] = json!("bot");
    if lk.is_some() {
        let c = get(lid);
        let desk = match tokio::time::timeout(std::time::Duration::from_secs(10), c.backend.desk_state(&c)).await {
            Ok(d) => d,
            Err(_) => json!({"supported": true, "problem": i18n::t("「{name}」没有回应（超时）", &[("name", r["name"].clone())])}),
        };
        out["users"] = json!(super::users_of(&c));
        let s = c.st.lock();
        out["waiting"] = json!(s.waiting.values().cloned().collect::<Vec<_>>());
        out["controller"] = json!(s.controller);
        drop(s);
        out["desktop"] = desk;
    }
    out
}

/// 登记过的 Mac（派任务的去处）。演示服务器上没有
pub async fn macs_state() -> Vec<Value> {
    if security::demo() {
        return vec![];
    }
    let rows = super::link::rows();
    futures::future::join_all(rows.iter().map(mac_state)).await
}
