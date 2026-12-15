//! 停止回复：Bot 正在回复时，用户点停止（网页的停止键、输入框空着时按 Esc，WebSocket `{"type":"stop","chat_id":N}`；
//! 聊天软件里的 /stop 也会停）。
//!
//! - 一个 Bot 一次只说一轮（router.rs 的锁），这里记着每个 Bot 正在哪个对话里说、这一轮的停止信号。
//! - 停一个对话：正在这个对话里说的那一轮收到信号。流式输出马上断开，已经写出来的留下、标“已停止”（meta.stopped），
//!   Bot 下一轮看得到自己说到哪；还没执行的工具调用不再执行，正在执行的不改东西的工具不再等；已经派出去的任务不受影响。
//!   这一轮照常收尾：锁放开、借用的电脑还回去、欠别的 Bot 的回信照样送（写明被停了）。
//! - 群聊另外记一个“停过几次”（epoch）：后面排队要说的 Bot 这一轮不说了，正在等锁、还没开口的也不说了。
//! - 私聊里只停正在说的这一轮：排在后面的消息（停之前或之后发的）照常回答，免得发出去的话没人理。

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio_util::sync::CancellationToken;

/// 正在说的一轮：(这一轮的编号, 正在说的对话, 这一轮的停止信号)
type Turn = (u64, i64, CancellationToken);
/// bot_id → 它正在说的一轮
static ACTIVE: LazyLock<Mutex<HashMap<i64, Turn>>> = LazyLock::new(Default::default);
/// chat_id → 停过几次
static EPOCH: LazyLock<Mutex<HashMap<i64, u64>>> = LazyLock::new(Default::default);
static SERIAL: AtomicU64 = AtomicU64::new(1);

/// 一轮开始时登记；这一轮结束（Guard 丢掉）时自动撤掉
pub struct Guard {
    bot_id: i64,
    serial: u64,
    pub token: CancellationToken,
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut a = ACTIVE.lock();
        // 只撤自己这一轮的
        if a.get(&self.bot_id).is_some_and(|(s, _, _)| *s == self.serial) {
            a.remove(&self.bot_id);
        }
    }
}

pub fn begin(bot_id: i64, chat_id: i64) -> Guard {
    let token = CancellationToken::new();
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    ACTIVE.lock().insert(bot_id, (serial, chat_id, token.clone()));
    Guard { bot_id, serial, token }
}

/// 停下这个对话里正在说的回复；群聊里后面排队的也不说了。返回停了几个 Bot 的回复
pub fn stop(chat_id: i64) -> usize {
    *EPOCH.lock().entry(chat_id).or_insert(0) += 1;
    let a = ACTIVE.lock();
    let mut n = 0;
    for (_, cid, token) in a.values() {
        if *cid == chat_id && !token.is_cancelled() {
            token.cancel();
            n += 1;
        }
    }
    n
}

/// 这个对话停过几次：开始排队时记一下，轮到时变了就是排队期间被停过
pub fn epoch(chat_id: i64) -> u64 {
    EPOCH.lock().get(&chat_id).copied().unwrap_or(0)
}

/// 这个对话里有没有 Bot 正在说
pub fn busy(chat_id: i64) -> bool {
    ACTIVE.lock().values().any(|(_, cid, t)| *cid == chat_id && !t.is_cancelled())
}
