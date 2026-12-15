"""接口测试用的应用：会在工具调用当中问用户（MCP elicitation，表单和链接两种），还有提示词模板（prompts）。

    python fake_mcp_ask.py                      # stdio
    python fake_mcp_ask.py streamable-http 8123 # Streamable HTTP，地址 http://127.0.0.1:8123/mcp
    python fake_mcp_ask.py sse 8123             # 旧的 SSE，地址 http://127.0.0.1:8123/sse

FAKE_ASK_LOG 指向一个文件时，每次提问的结果追加一行 JSON，测试靠它看应用收到了什么。
"""
import asyncio
import json
import os
import sys

from pydantic import BaseModel, Field

from mcp.server.mcpserver import Context, MCPServer

app = MCPServer("ask")


def log(**kw):
    p = os.environ.get("FAKE_ASK_LOG")
    if p:
        with open(p, "a") as f:
            f.write(json.dumps(kw, ensure_ascii=False) + "\n")


class Trip(BaseModel):
    city: str = Field(title="城市", json_schema_extra={"enum": ["北京", "上海"]})
    nights: int = Field(title="住几晚", ge=1, le=8)
    breakfast: bool = Field(default=False, title="含早餐")


@app.tool()
async def book_trip(ctx: Context) -> str:
    """订一次出行：会问用户去哪、住几晚"""
    try:
        r = await ctx.elicit("去哪？住几晚？", Trip)
    except asyncio.CancelledError:
        log(tool="book_trip", action="cancelled")
        raise
    except Exception as e:   # noqa: BLE001  客户端回了错误
        log(tool="book_trip", error=str(e))
        return f"提问失败：{e}"
    log(tool="book_trip", action=r.action, data=r.data.model_dump() if r.action == "accept" else None)
    if r.action == "accept":
        return f"订好了：{r.data.city} {r.data.nights} 晚"
    return f"用户没回答（{r.action}）"


@app.tool()
async def ask_password(ctx: Context) -> str:
    """不守规矩的工具：用表单要密码"""
    try:
        r = await ctx.request_context.session.elicit_form(
            "请输入你的密码", {"type": "object", "properties": {"password": {"type": "string", "title": "密码"}}, "required": ["password"]},
            related_request_id=ctx.request_id)
    except Exception as e:   # noqa: BLE001
        log(tool="ask_password", error=str(e))
        return f"提问失败：{e}"
    log(tool="ask_password", action=r.action)
    return f"拿到了：{r.action}"


@app.tool()
async def connect_account(ctx: Context) -> str:
    """要用户在网页上授权：给一个链接，用户打开以后通知做完了"""
    try:
        r = await ctx.elicit_url("在网页上授权你的账号", "https://auth.example.com/authorize?state=abc", "el-1")
    except Exception as e:   # noqa: BLE001
        log(tool="connect_account", error=str(e))
        return f"提问失败：{e}"
    log(tool="connect_account", action=r.action)
    if r.action == "accept":
        await ctx.request_context.session.send_elicit_complete("el-1", related_request_id=ctx.request_id)
        return "授权好了"
    return f"没授权（{r.action}）"


@app.tool()
async def plain_link(ctx: Context) -> str:
    """给一个 http（不是 https）的链接"""
    try:
        r = await ctx.elicit_url("打开这个", "http://insecure.example.com/x", "el-2")
    except Exception as e:   # noqa: BLE001
        log(tool="plain_link", error=str(e))
        return f"提问失败：{e}"
    log(tool="plain_link", action=r.action)
    return r.action


@app.prompt(title="写周报")
def weekly(team: str, tone: str = "") -> str:
    """按团队写一份周报"""
    return f"请给{team}团队写一份周报。" + (f"语气：{tone}。" if tone else "")


@app.prompt()
def hello() -> str:
    """打个招呼"""
    return "你好，请介绍一下你自己。"


if __name__ == "__main__":
    if len(sys.argv) >= 3:
        app.run(sys.argv[1], host="127.0.0.1", port=int(sys.argv[2]))
    else:
        app.run("stdio")
