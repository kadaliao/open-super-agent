"""密钥（secrets）：Bot 用 request_secret 弹卡片要密钥（值走单独的接口进保险库）、命令里用保险库的密钥（secrets 参数，
值作为环境变量给那一步，输出里出现会被换成 [保险库:名字]）、应用在工具调用当中问用户（MCP elicitation）、应用的提示词模板、
聊天软件里的这两种卡片和发来的密钥。

密钥都是测试里随机生成的假值。每个测试最后查一遍：值没出现在数据库文件（保险库是加密的）、服务日志、给模型的请求、推给网页的事件里。
Docker 的电脑、Mac 上的小程序这两段借用 test_computer.py / test_mac.py 的做法（没有 Docker 镜像就跳过 Docker 那段）。
"""
import base64
import json
import os
import random
import string
import subprocess
import sys
import tempfile
import time
import urllib.parse
from pathlib import Path

import pytest

from conftest import HERE, Server, Socket, _free_port, idle, until
from fakellm_http import Call

ASK_LOG = Path(tempfile.mkdtemp(prefix="osa-ask-")) / "ask.log"
MARK = "[保险库:{}]"


def rand(n: int = 20) -> str:
    return "".join(random.choice(string.ascii_letters + string.digits) for _ in range(n))


def ask_app(name: str = "ask") -> dict:
    return {name: {"enabled": True, "command": sys.executable, "args": [str(HERE / "fake_mcp_ask.py")], "confirm": "none"}}


@pytest.fixture(scope="module")
def srv(llm):
    s = Server(llm, env={"FAKE_ASK_LOG": str(ASK_LOG)}, config={"mcp_servers": ask_app()})   # stdio 应用继承服务的环境变量
    yield s
    s.stop()


def pending(ws, pred, what: str, timeout: float = 20) -> dict:
    """推过来的、还没有结果的卡片里第一张满足 pred 的"""
    def find():
        done = {e["id"] for e in ws.of("approval") if e.get("status") not in (None, "pending")}
        return [e for e in ws.of("approval") if e.get("status") == "pending" and e["id"] not in done and pred(e)]
    return until(find, timeout, what)[0]


def status(ws, aid: int) -> str:
    got = [e.get("status") for e in ws.of("approval") if e["id"] == aid]
    return got[-1] if got else ""


def tool_outs(fake, role: str = "worker", name: str = "") -> list[str]:
    outs = [m["content"] for b in fake.bodies(role, name) for m in b["messages"] if m["role"] == "tool"]
    return list(dict.fromkeys(outs))


def assert_nowhere(srv, ws, fake, *values: str):
    """值只在保险库（加密的）和那条命令的环境里：数据库文件、日志、给模型的请求、推给网页的事件里都没有"""
    blobs = [p.read_bytes() for p in srv.data.rglob("*") if p.is_file()]
    blobs.append((srv.tmp / "server.log").read_bytes())
    blobs.append(json.dumps([b for _, _, b in fake.requests], ensure_ascii=False).encode())
    blobs.append(json.dumps(ws.events, ensure_ascii=False).encode())
    for v in values:
        for form in {v, json.dumps(v)[1:-1], urllib.parse.quote(v, safe=""), base64.b64encode(v.encode()).decode()}:
            assert not any(form.encode() in b for b in blobs), "密钥的值出现在了不该出现的地方"


# ---------- request_secret ----------
def test_request_secret_in_chat(srv, fake, ws):
    b = srv.make_bot("Keys")
    value = "ghs-" + rand(28)
    fake.script("router:Keys", Call("request_secret", {"name": "GH_TOKEN", "why": "推代码到 GitHub"}), "请在卡片里填")
    fake.script("router:Keys", "收到，接着推代码")
    ws.say(b["chat_id"], "帮我推代码")
    card = pending(ws, lambda e: e.get("kind") == "secret", "密钥卡片")
    assert card["secret"] == {"name": "GH_TOKEN", "why": "推代码到 GitHub", "exists": False}
    assert card["chat_id"] == b["chat_id"] and card["tool"] == "request_secret"
    assert any(c["id"] == card["id"] for c in srv.get("/api/bootstrap")["approvals"])
    out = until(lambda: tool_outs(fake, "router", "Keys"), what="Router 的工具结果")[0]
    assert out.startswith("已在对话里弹出密钥卡片（GH_TOKEN）")

    # 普通的同意（网页的 approve、带 note）不算：卡片还开着
    ws.send({"type": "approve", "id": card["id"], "ok": True, "note": value})
    time.sleep(0.5)
    assert status(ws, card["id"]) == "pending"
    r = srv.http.post(f"/api/approvals/{card['id']}/answer", json={"value": "  "})
    assert r.status_code == 400
    r = srv.http.post(f"/api/approvals/{card['id']}/answer", json={"value": "a\u0000b"})
    assert r.status_code == 400
    assert srv.post(f"/api/approvals/{card['id']}/answer", {"value": value}) == {"ok": True}
    until(lambda: status(ws, card["id"]) == "approved", what="卡片有了结果")
    assert srv.http.post(f"/api/approvals/{card['id']}/answer", json={"value": value}).status_code == 404
    assert any(v["name"] == "GH_TOKEN" and v["ok"] for v in srv.get("/api/vault"))
    until(lambda: srv.find(b["chat_id"], text="已存进保险库：GH_TOKEN"), what="对话里记一笔")
    until(lambda: srv.find(b["chat_id"], role="assistant", text="收到，接着推代码"), what="Bot 被叫醒接着说")
    woke = fake.bodies("router", "Keys")[-1]["messages"]
    assert any("你请用户填的密钥有结果了" in (m.get("content") or "") for m in woke)
    assert_nowhere(srv, ws, fake, value)


def test_request_secret_refusals(srv, fake, ws):
    b = srv.make_bot("Keys2")
    fake.script("router:Keys2", Call("request_secret", {"name": "LLM_KEY_OPENAI", "why": "换模型"}), "好",
                Call("request_secret", {"name": "bad name", "why": "x"}), "好",
                Call("request_secret", {"name": "SOME_KEY", "why": ""}), "好")
    for i in range(3):
        ws.say(b["chat_id"], f"第 {i} 次")
        until(lambda: len(srv.find(b["chat_id"], role="assistant")) > i, what="回复")
    outs = tool_outs(fake, "router", "Keys2")
    assert len(outs) == 3 and all(o.startswith("没弹卡片：") for o in outs), outs
    assert not [e for e in ws.of("approval") if e.get("kind") == "secret" and e["chat_id"] == b["chat_id"]]
    # 拒绝：Bot 也接着说一轮
    fake.script("router:Keys2", Call("request_secret", {"name": "NPM_TOKEN", "why": "发包"}), "请填", "那就不发了")
    ws.say(b["chat_id"], "发个包")
    card = pending(ws, lambda e: e.get("kind") == "secret" and e["secret"]["name"] == "NPM_TOKEN", "密钥卡片")
    ws.send({"type": "approve", "id": card["id"], "ok": False})
    until(lambda: srv.find(b["chat_id"], text="没有给密钥 NPM_TOKEN"), what="拒绝记一笔")
    until(lambda: srv.find(b["chat_id"], role="assistant", text="那就不发了"), what="Bot 接着说")
    assert not any(v["name"] == "NPM_TOKEN" for v in srv.get("/api/vault"))


def run_code_task(srv, fake, ws, bot: str, *calls) -> dict:
    b = srv.make_bot(bot)
    fake.script(f"router:{bot}", Call("dispatch", {"goal": "用密钥跑代码"}), "派了")
    fake.script("worker", *calls, "完成")
    ws.say(b["chat_id"], "用密钥跑代码")
    return b


CODE = ("import os, json, urllib.parse, base64\nv = os.environ['API_TOKEN']\nprint('raw=' + v)\nprint('json=' + json.dumps(v))\n"
        "print('url=' + urllib.parse.quote(v, safe=''))\nprint('b64=' + base64.b64encode(v.encode()).decode())\nprint('len=%d' % len(v))")


def test_worker_asks_then_uses_secret(srv, fake, ws):
    value = "Tk/" + rand(16) + '+"&=x'
    b = run_code_task(srv, fake, ws, "Coder", Call("request_secret", {"name": "API_TOKEN", "why": "调接口"}),
                      Call("run_code", {"code": CODE, "secrets": ["API_TOKEN"]}))
    card = pending(ws, lambda e: e.get("kind") == "secret" and e.get("bot_id") == b["id"], "Worker 要密钥的卡片")
    assert isinstance(card["task_id"], int)
    srv.post(f"/api/approvals/{card['id']}/answer", {"value": value})
    run = pending(ws, lambda e: e["tool"] == "run_code" and e.get("bot_id") == b["id"], "带密钥的 run_code 卡片")
    assert run["secrets"] == ["API_TOKEN"] and run["scopes"] == ["once"] and "API_TOKEN" in run["args"]
    ws.send({"type": "approve", "id": run["id"], "ok": True})
    until(lambda: srv.find(b["chat_id"], kind="result"), 30, "任务结果")
    idle(srv, 30)
    outs = tool_outs(fake)
    assert outs[0].startswith("用户已把密钥 API_TOKEN 存进保险库")
    out = outs[1]
    assert out.startswith("退出码 0") and f"len={len(value)}" in out, out
    for k in ("raw", "json", "url", "b64"):
        assert any(line.startswith(k + "=") and MARK.format("API_TOKEN") in line for line in out.splitlines()), (k, out)
    assert_nowhere(srv, ws, fake, value)


def test_secret_errors_and_old_rules(srv, fake, ws):
    srv.put("/api/vault/OLD_STYLE", {"value": "old-" + rand(20)})   # 以前在设置里存的密钥照样能用
    rule = srv.post("/api/rules", {"pattern": "run_code", "action": "allow"})   # 以前加的“总是允许 run_code”
    try:
        b = run_code_task(srv, fake, ws, "Coder2",
                          Call("run_code", {"code": "print(1)", "secrets": ["NOT_THERE"]}),
                          Call("run_code", {"code": "print(1)", "secrets": ["LLM_KEY_X"]}),
                          Call("run_code", {"code": "print(1)", "secrets": "bad name"}),
                          Call("run_code", {"code": "import os\nprint(len(os.environ['OLD_STYLE']))", "secrets": ["OLD_STYLE"]}),
                          Call("run_code", {"code": "print(2)"}))
        card = pending(ws, lambda e: e["tool"] == "run_code" and e.get("bot_id") == b["id"], "老规则管不到带密钥的")
        ws.send({"type": "approve", "id": card["id"], "ok": True})
        until(lambda: srv.find(b["chat_id"], kind="result"), 30, "任务结果")
        idle(srv, 30)
        outs = tool_outs(fake)
        assert outs[0].startswith("保险库里没有 NOT_THERE"), outs[0]
        assert "是应用或系统自己的密钥" in outs[1], outs[1]
        assert "不是保险库里的名字" in outs[2], outs[2]
        assert outs[3].startswith("退出码 0\n24"), outs[3]
        assert outs[4].startswith("退出码 0\n2")   # 不带密钥的照旧按规则自动允许
        assert len([e for e in ws.of("approval") if e.get("bot_id") == b["id"] and e.get("status") == "pending"]) == 1
    finally:
        srv.delete(f"/api/rules/{rule['id']}")


# ---------- 应用的中途提问（elicitation） ----------
def ask_log() -> list[dict]:
    return [json.loads(x) for x in ASK_LOG.read_text().splitlines()] if ASK_LOG.exists() else []


def app_ready(srv, name: str):
    return until(lambda: next((a for a in srv.get("/api/apps")["apps"] if a["name"] == name and a.get("state") == "connected"), None),
                 30, f"应用 {name} 连上")


def elicit_task(srv, fake, ws, bot: str, app: str, tool: str):
    app_ready(srv, app)
    b = srv.make_bot(bot)
    fake.script(f"router:{bot}", Call("dispatch", {"goal": "用应用办事"}), "派了")
    fake.script("worker", Call(f"{app}__{tool}", {}), "完成")
    ws.say(b["chat_id"], "办事")
    return b


def finish(srv, fake, b) -> str:
    until(lambda: srv.find(b["chat_id"], kind="result"), 30, "任务结果")
    idle(srv, 30)
    return tool_outs(fake)[-1]


def form_round(srv, fake, ws, bot: str, app: str):
    n = len(ask_log())
    b = elicit_task(srv, fake, ws, bot, app, "book_trip")
    card = pending(ws, lambda e: e.get("kind") == "elicit" and e.get("bot_id") == b["id"], "提问卡片")
    e = card["elicit"]
    assert e["app"] == app and e["mode"] == "form" and e["message"] == "去哪？住几晚？"
    fields = {f["key"]: f for f in e["form"]["fields"]}
    assert fields["city"]["options"] == [{"value": "北京", "title": "北京"}, {"value": "上海", "title": "上海"}]
    assert fields["nights"]["type"] == "integer" and fields["nights"]["maximum"] == 8 and fields["nights"]["required"] is True
    ws.send({"type": "approve", "id": card["id"], "ok": True, "note": "北京"})   # 普通的同意不算回答
    time.sleep(0.3)
    assert status(ws, card["id"]) == "pending"
    for bad in ({"city": "广州", "nights": 2}, {"city": "北京", "nights": 9}, {"city": "北京"}):
        r = srv.http.post(f"/api/approvals/{card['id']}/answer", json={"content": bad})
        assert r.status_code == 400, bad
    srv.post(f"/api/approvals/{card['id']}/answer", {"content": {"city": "北京", "nights": "2", "breakfast": True, "extra": 1}})
    assert finish(srv, fake, b) == "订好了：北京 2 晚"
    got = ask_log()[n:]
    assert got[-1] == {"tool": "book_trip", "action": "accept", "data": {"city": "北京", "nights": 2, "breakfast": True}}


def test_elicit_form_stdio(srv, fake, ws):
    form_round(srv, fake, ws, "Asker", "ask")
    # 不回答：应用收到 decline
    b = elicit_task(srv, fake, ws, "Asker2", "ask", "book_trip")
    card = pending(ws, lambda e: e.get("kind") == "elicit" and e.get("bot_id") == b["id"], "提问卡片")
    ws.send({"type": "approve", "id": card["id"], "ok": False})
    assert finish(srv, fake, b) == "用户没回答（decline）"


def test_elicit_rejects_password_form_and_http_link(srv, fake, ws):
    b = elicit_task(srv, fake, ws, "Asker3", "ask", "ask_password")
    out = finish(srv, fake, b)
    assert out.startswith("提问失败") and "MCP 规范不允许用表单要这些" in out, out
    assert not [e for e in ws.of("approval") if e.get("bot_id") == b["id"]]
    b = elicit_task(srv, fake, ws, "Asker4", "ask", "plain_link")
    out = finish(srv, fake, b)
    assert out.startswith("提问失败") and "https" in out, out
    assert not [e for e in ws.of("approval") if e.get("bot_id") == b["id"]]


def test_elicit_url(srv, fake, ws):
    b = elicit_task(srv, fake, ws, "Linker", "ask", "connect_account")
    card = pending(ws, lambda e: e.get("kind") == "elicit" and e.get("bot_id") == b["id"], "链接卡片")
    e = card["elicit"]
    assert e["mode"] == "url" and e["host"] == "auth.example.com" and e["url"] == "https://auth.example.com/authorize?state=abc"
    srv.post(f"/api/approvals/{card['id']}/answer", {})   # 网页上点了“打开”
    assert finish(srv, fake, b) == "授权好了"
    assert ask_log()[-1] == {"tool": "connect_account", "action": "accept"}


def test_elicit_cancelled_when_task_stops(srv, fake, ws):
    b = elicit_task(srv, fake, ws, "Stopper", "ask", "book_trip")
    card = pending(ws, lambda e: e.get("kind") == "elicit" and e.get("bot_id") == b["id"], "提问卡片")
    srv.post(f"/api/tasks/{card['task_id']}/cancel")
    until(lambda: status(ws, card["id"]) == "cancelled", what="卡片跟着取消")
    until(lambda: ask_log() and ask_log()[-1].get("action") in ("cancel", "cancelled"), what="应用知道取消了")
    idle(srv, 30)


def _listening(port: int) -> bool:
    import socket
    try:
        socket.create_connection(("127.0.0.1", port), timeout=0.5).close()
        return True
    except OSError:
        return False


@pytest.mark.parametrize("kind", ["http", "sse"])
def test_elicit_remote_transports(srv, fake, ws, kind):
    port = _free_port()
    p = subprocess.Popen([sys.executable, str(HERE / "fake_mcp_ask.py"), "streamable-http" if kind == "http" else "sse", str(port)],
                         env={**os.environ, "FAKE_ASK_LOG": str(ASK_LOG)}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    name = f"ask{kind}"
    try:
        until(lambda: _listening(port), 20, "远程应用起来")
        url = f"http://127.0.0.1:{port}/" + ("mcp" if kind == "http" else "sse")
        srv.put(f"/api/apps/{name}", {"type": kind, "url": url, "enabled": True, "confirm": "none"})
        form_round(srv, fake, ws, f"Remote{kind}", name)
    finally:
        srv.http.delete(f"/api/apps/{name}")
        p.terminate()
        p.wait(10)


# ---------- 提示词模板 ----------
def test_prompts(srv):
    a = app_ready(srv, "ask")
    ps = {p["name"]: p for p in a["prompts"]}
    assert ps["weekly"]["title"] == "写周报" and ps["weekly"]["arguments"][0] == {
        "name": "team", "title": "", "description": "", "required": True}
    assert ps["hello"]["arguments"] == []
    r = srv.http.post("/api/prompts/ask/weekly", json={"arguments": {}})
    assert r.status_code == 400 and "team" in r.json()["detail"]
    out = srv.post("/api/prompts/ask/weekly", {"arguments": {"team": "销售", "tone": "轻松"}})
    assert out == {"text": "请给销售团队写一份周报。语气：轻松。", "omitted": 0, "truncated": False}
    assert srv.post("/api/prompts/ask/hello", {})["text"] == "你好，请介绍一下你自己。"
    assert srv.http.post("/api/prompts/ask/nope", json={}).status_code == 404
    assert srv.http.post("/api/prompts/nobody/hello", json={}).status_code == 404


# ---------- Docker 的电脑：终端命令带密钥、“总是允许”、后台任务 ----------
from test_computer import box  # noqa: E402,F401  借用测试用的电脑容器（没 Docker 镜像就跳过）


@pytest.fixture(scope="module")
def pcsrv(llm, box):  # noqa: F811
    s = Server(llm, env={"OSA_COMPUTER_SOCKET": box.path},
               config={"computer": {"enabled": True, "backend": "local", "parallel": 2, "width": 1280, "height": 800, "idle_pause_s": 900}})
    yield s
    s.stop()


def shell_task(s, fake, ws, bot: str, *calls) -> dict:
    b = s.make_bot(bot)
    fake.script(f"router:{bot}", Call("dispatch", {"goal": "用电脑"}), "好")
    fake.script("worker", *calls, "做完了")
    ws.say(b["chat_id"], "用电脑")
    return b


def test_docker_shell_secrets(pcsrv, fake):
    s = pcsrv
    ws = Socket(s)
    tok, other = "dk-" + rand(24), "ot-" + rand(24)
    s.put("/api/vault/TOK", {"value": tok})
    s.put("/api/vault/OTHER", {"value": other})
    try:
        # 第一次：要确认，能“总是允许”这个前缀；值进了环境，输出里换掉
        b = shell_task(s, fake, ws, "Pc1", Call("computer_shell", {"cmd": "printenv TOK", "secrets": ["TOK"]}),
                       Call("computer_shell", {"cmd": "echo plain-$((1+1))"}))
        card = pending(ws, lambda e: e["tool"] == "computer_shell" and e.get("bot_id") == b["id"], "带密钥的终端卡片", 60)
        assert card["secrets"] == ["TOK"] and "always" in card["scopes"] and "task" not in card["scopes"] and card["prefix"] == "printenv"
        ws.send({"type": "approve", "id": card["id"], "ok": True, "always": True, "scope": "always", "prefix": "printenv"})
        until(lambda: s.find(b["chat_id"], kind="result"), 120, "任务结果")
        idle(s, 60)
        outs = tool_outs(fake)
        assert outs[0] == "退出码 0\n" + MARK.format("TOK"), outs[0]
        assert outs[1].startswith("退出码 0\nplain-2")   # 不带密钥的照旧不问
        rules = [r["pattern"] for r in s.get("/api/rules")]
        assert "secret:TOK:computer_shell:printenv *" in rules and "computer_shell:printenv *" not in rules
        # 普通的“总是允许 printenv”管不到带密钥的
        plain = s.post("/api/rules", {"pattern": "computer_shell:printenv *", "action": "allow"})
        fake.reset()
        b = shell_task(s, fake, ws, "Pc2", Call("computer_shell", {"cmd": "printenv TOK", "secrets": ["TOK"]}),
                       Call("computer_shell", {"cmd": "printenv OTHER", "secrets": ["OTHER"]}),
                       Call("computer_shell", {"cmd": "printenv TOK; cat /etc/hostname", "secrets": ["TOK"]}))
        card = pending(ws, lambda e: e.get("bot_id") == b["id"], "别的密钥要问", 60)
        assert card["secrets"] == ["OTHER"]
        ws.send({"type": "approve", "id": card["id"], "ok": True})
        card = pending(ws, lambda e: e.get("bot_id") == b["id"] and "cat" in e["args"], "带 ; 的要问", 60)
        assert card.get("compound") is True
        ws.send({"type": "approve", "id": card["id"], "ok": False})
        until(lambda: s.find(b["chat_id"], kind="result"), 120, "任务结果")
        idle(s, 60)
        outs = tool_outs(fake)
        assert outs[0] == "退出码 0\n" + MARK.format("TOK") and outs[1] == "退出码 0\n" + MARK.format("OTHER"), outs
        assert len([e for e in ws.of("approval") if e.get("bot_id") == b["id"] and e.get("status") == "pending"]) == 2
        s.delete(f"/api/rules/{plain['id']}")
        # 后台任务（定时任务）：规则不算，照样问，卡片有期限
        fake.reset()
        rb = s.make_bot("PcBg")
        r = s.post(f"/api/bots/{rb['id']}/routines", {"name": "查环境", "prompt": "看一下 TOK", "trigger": {"kind": "daily", "times": ["08:00"]}})
        fake.script("worker", Call("computer_shell", {"cmd": "printenv TOK", "secrets": ["TOK"]}), "看完了")
        s.post(f"/api/routines/{r['id']}/test")
        card = pending(ws, lambda e: e.get("bot_id") == rb["id"], "后台任务也要问", 60)
        assert card["expires"] and card["scopes"] == ["once"]
        ws.send({"type": "approve", "id": card["id"], "ok": True})
        until(lambda: s.find(rb["chat_id"], kind="result"), 120, "任务结果")
        idle(s, 60)
        assert tool_outs(fake)[0] == "退出码 0\n" + MARK.format("TOK")
        assert_nowhere(s, ws, fake, tok, other)
    finally:
        ws.close()


# ---------- 你的 Mac：小程序收到的环境变量 ----------
def test_mac_shell_secret(llm, fake):
    from test_mac import Agent
    s = Server(llm, config={"computer": {"enabled": True, "backend": "local", "width": 1280, "height": 800}})
    ws = Socket(s)
    ag = None
    try:
        link = s.post("/api/computer/links", {"name": "SecretMac"})
        ag = Agent(s, link["token"])
        lid = link["id"]
        until(lambda: next((m for m in s.get("/api/computer/macs") if m["id"] == lid and m["connected"]), None), 30, "Mac 连上")
        s.put(f"/api/computer/macs/{lid}", {"shell": True})
        value = "mac-" + rand(24)
        s.put("/api/vault/MAC_TOKEN", {"value": value})
        a = s.make_bot("MacKey")
        fake.script("router:MacKey", Call("dispatch", {"goal": "在 Mac 上用密钥", "mac": f"#{lid}"}), "好")
        fake.script("worker", Call("computer_shell", {"cmd": 'printf %s "$MAC_TOKEN" > tok.txt && cat tok.txt', "secrets": ["MAC_TOKEN"]}), "好了")
        ws.say(a["chat_id"], "在 Mac 上用密钥")
        card = pending(ws, lambda e: e["tool"] == "use_mac", "派到 Mac 的卡片")
        ws.send({"type": "approve", "id": card["id"], "ok": True})
        card = pending(ws, lambda e: e["tool"] == "computer_shell", "终端卡片")
        assert card["secrets"] == ["MAC_TOKEN"] and card["mac"] == lid
        ws.send({"type": "approve", "id": card["id"], "ok": True})
        until(lambda: s.find(a["chat_id"], kind="result"), 30, "任务结果")
        idle(s)
        out = tool_outs(fake)[0]
        assert out == "退出码 0\n" + MARK.format("MAC_TOKEN"), out
        assert (ag.workspace / "tok.txt").read_text() == value   # 值确实到了那条命令的环境里
        (ag.workspace / "tok.txt").unlink()
        assert_nowhere(s, ws, fake, value)
    finally:
        if ag:
            ag.stop()
        ws.close()
        s.stop()


# ---------- 云电脑：拒绝 ----------
def test_instabox_refuses_secrets(llm, fake):
    from test_computer import FakeInstabox
    f = FakeInstabox()
    s = Server(llm, env={"INSTABOX_API_URL": f.url}, config={"computer": {"enabled": True, "backend": "auto", "parallel": 1}})
    ws = Socket(s)
    try:
        s.post("/api/market/instabox", {"values": {"api_key": "good-key"}})
        s.put("/api/settings", {"computer_backend": "instabox"})
        s.put("/api/vault/IB_TOKEN", {"value": "ib-" + rand(24)})
        b = shell_task(s, fake, ws, "Cloud", Call("computer_shell", {"cmd": "printenv IB_TOKEN", "secrets": ["IB_TOKEN"]}),
                       Call("run_code", {"code": "print(1)", "secrets": ["IB_TOKEN"]}))
        until(lambda: s.find(b["chat_id"], kind="result"), 60, "任务结果")
        idle(s, 30)
        outs = [m["content"] for m in fake.bodies("worker")[-1]["messages"] if m["role"] == "tool"]
        assert len(outs) == 2 and all(o.startswith("云电脑（Instabox）上不能带保险库的密钥") for o in outs), outs
        assert not [e for e in ws.of("approval") if e.get("bot_id") == b["id"]]
    finally:
        ws.close()
        s.stop()
        f.httpd.shutdown()


# ---------- 聊天软件 ----------
def test_telegram_cards_and_pasted_secret(llm, fake):
    from test_channels import OWNER, TOKEN, FakeTelegram
    tg = FakeTelegram()
    s = Server(llm, env={"OSA_TELEGRAM_API": tg.url}, config={"mcp_servers": ask_app()})
    try:
        bot = s.make_bot("TeleKey")
        ch = s.post("/api/channels", {"kind": "telegram", "fields": {"token": TOKEN}, "chat_id": bot["chat_id"]})
        until(lambda: tg.of("setMyCommands"), what="连上 Telegram")
        tg.say(OWNER, f"/start {ch['pair_code']}")
        until(lambda: any("配对成功" in t for t in tg.texts(OWNER)), what="配对成功")
        # 发来的消息里有密钥：提醒去换掉
        leaked = "ghp_" + rand(36)
        fake.script("router:TeleKey", "收到")
        tg.say(OWNER, f"我的 token 是 {leaked}")
        until(lambda: any("GitHub Token" in t and "作废" in t for t in tg.texts(OWNER)), what="提醒换掉")
        tg.say(OWNER, "示例 sk-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx 和 ghp_your_token_here")
        until(lambda: len(s.find(bot["chat_id"], role="user")) >= 2, what="第二条消息")
        time.sleep(0.5)
        assert sum("作废" in t for t in tg.texts(OWNER)) == 1   # 占位的不算
        # 密钥卡片：只有说明和“不给”，不在这里收值
        fake.script("router:TeleKey", Call("request_secret", {"name": "TG_KEY", "why": "调接口"}), "请在网页卡片里填", "好的不用了")
        tg.say(OWNER, "要一个密钥")
        card = until(lambda: [m for m in tg.of("sendMessage", OWNER) if "TG_KEY" in m.get("text", "")], what="密钥卡片")[0]
        buttons = [b for row in card["reply_markup"]["inline_keyboard"] for b in row]
        assert "网页" in card["text"] and [b for b in buttons if b.get("callback_data", "").endswith(":no")]
        assert not [b for b in buttons if b.get("callback_data", "").endswith(":ok")]
        no = next(b for b in buttons if b.get("callback_data", "").endswith(":no"))
        tg.press(OWNER, no["callback_data"])
        until(lambda: s.find(bot["chat_id"], text="没有给密钥 TG_KEY"), what="在 Telegram 里点了不给")
        until(lambda: any("没有给" in (b.get("text") or "") for b in tg.of("editMessageText", OWNER)), what="卡片改成结果")
    finally:
        s.stop()
        tg.httpd.shutdown()
