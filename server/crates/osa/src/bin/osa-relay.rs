//! osa-relay：手机 App 的推送中转（单独运行，见 osa::relay）。用法：`osa-relay --host … --port …`。

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    osa::relay::main().await
}
