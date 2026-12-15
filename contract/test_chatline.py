"""对话里天天用的几样：停止回复。

- 停止：流式输出中途停、连模型服务时停、两次工具调用之间停；写出来的留下、标“已停止”，下一轮 Bot 看得到；
  锁放开、排在后面的消息照常回答；群聊里后面排着的不说了；欠别的 Bot 的回信照样送（写明被停了）。
"""
import threading
import time

from conftest import idle, until
from fakellm_http import Call, Slow

PARTS = ["第一段。", "第二段。", "第三段。", "第四段。", "第五段。", "第六段。", "第七段。", "第八段。"]


def streamed(ws, chat_id, n=1):
    """等这个对话里的流式输出出了至少 n 段字"""
    until(lambda: len([e for e in ws.of("stream") if e.get("chat_id") == chat_id and e.get("delta")]) >= n,
          what="开始出字")


def test_stop_mid_stream(srv, fake, ws):
    b = srv.make_bot("Stopper")
    fake.script("router:Stopper", Slow(PARTS, gap=0.4))
    ws.say(b["chat_id"], "说一段长的")
    streamed(ws, b["chat_id"])
    t0 = time.time()
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    m = until(lambda: srv.find(b["chat_id"], role="assistant"), what="停下的回复")[0]
    assert time.time() - t0 < 3, "停止要马上生效，不等模型写完"
    assert m["meta"].get("stopped") is True
    assert m["content"].startswith("第一段。") and "第八段。" not in m["content"]
    assert until(lambda: [e for e in ws.of("stream_end") if e["chat_id"] == b["chat_id"]], what="stream_end")
    # 锁放开了：下一条照常回答，模型看得到上一条说到哪被停了
    fake.script("router:Stopper", "接着来")
    ws.say(b["chat_id"], "好，继续")
    until(lambda: srv.find(b["chat_id"], role="assistant", text="接着来"), what="下一条的回答")
    body = fake.bodies("router", "Stopper")[-1]
    said = [m for m in body["messages"] if m["role"] == "assistant"]
    assert said and "第一段。" in said[-1]["content"] and "被用户停止了" in said[-1]["content"]


def test_stop_when_idle_is_harmless(srv, fake, ws):
    b = srv.make_bot("Idle")
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    ws.send({"type": "stop", "chat_id": "不是数字"})
    fake.script("router:Idle", "在")
    ws.say(b["chat_id"], "在吗")
    m = until(lambda: srv.find(b["chat_id"], role="assistant"), what="回答")[0]
    assert m["content"] == "在" and not m["meta"].get("stopped")


def test_stop_before_first_word(srv, fake, ws):
    """模型服务迟迟不回（连接阶段）时停：存一条空的“已停止”，下一轮照常"""
    b = srv.make_bot("Slowpoke")
    gate = threading.Event()

    def hang(body):
        gate.wait(15)
        return "太晚了"
    fake.script("router:Slowpoke", hang)
    ws.say(b["chat_id"], "你好")
    until(lambda: fake.bodies("router", "Slowpoke"), what="请求发到模型")
    until(lambda: [e for e in ws.of("stream_start") if e["chat_id"] == b["chat_id"]], what="stream_start")
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    m = until(lambda: srv.find(b["chat_id"], role="assistant"), what="停下的回复")[0]
    gate.set()
    assert m["content"] == "" and m["meta"]["stopped"] is True
    page = srv.get(f"/api/chats/{b['chat_id']}/messages")
    assert any(x["meta"].get("stopped") for x in page if x["role"] == "assistant")
    fake.script("router:Slowpoke", "这次快")
    ws.say(b["chat_id"], "再来")
    until(lambda: srv.find(b["chat_id"], role="assistant", text="这次快"), what="下一轮")
    hist = [m for m in fake.bodies("router", "Slowpoke")[-1]["messages"] if m["role"] == "assistant"]
    assert hist and hist[-1]["content"].strip(), "空的停下的回复给模型时也要有字，不能是空的 assistant 消息"


def test_stop_cuts_pending_tool_calls(srv, fake, ws):
    """停在写工具调用之前：工具不执行；停在两次调用之间：后面那轮不再请求模型"""
    b = srv.make_bot("Toolstop")
    fake.script("router:Toolstop", Slow(["我记一下。"] * 6, gap=0.4, calls=[Call("remember", {"text": "不该记住的事"})]))
    ws.say(b["chat_id"], "记个东西")
    streamed(ws, b["chat_id"])
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    until(lambda: srv.find(b["chat_id"], role="assistant"), what="停下的回复")
    time.sleep(0.5)
    with srv.db() as c:
        assert not c.execute("select 1 from memories where text like '%不该记住%'").fetchone()

    # 第一轮调了工具，第二轮慢慢写的时候停：存下的只有一条文字回复，没有半截的工具调用
    fake.script("router:Toolstop", Call("list_routines", {}), Slow(PARTS, gap=0.4))
    n0 = len(fake.bodies("router", "Toolstop"))
    ws.say(b["chat_id"], "看看定时任务")
    until(lambda: len(fake.bodies("router", "Toolstop")) >= n0 + 2, what="第二次请求模型")
    streamed(ws, b["chat_id"], 2)
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    until(lambda: len(srv.find(b["chat_id"], role="assistant")) >= 2, what="第二条停下的回复")
    time.sleep(0.5)
    assert len(fake.bodies("router", "Toolstop")) == n0 + 2
    last = srv.find(b["chat_id"], role="assistant")[-1]
    assert last["meta"]["stopped"] and "tool_calls" not in last["meta"]


def test_stop_keeps_queue_and_dispatched_tasks(srv, fake, ws):
    """停的是正在写的这一轮：已经派出去的任务照常做，停之前排着的消息照常回答"""
    b = srv.make_bot("Queue")
    fake.script("router:Queue", Call("dispatch", {"goal": "查个东西"}), Slow(PARTS, gap=0.4), "第二条的回答")
    fake.script("worker", "查好了")
    ws.say(b["chat_id"], "第一条")
    streamed(ws, b["chat_id"])
    ws.say(b["chat_id"], "第二条")
    until(lambda: srv.find(b["chat_id"], role="user", text="第二条"), what="第二条进了对话")
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    until(lambda: srv.find(b["chat_id"], role="assistant", text="第二条的回答"), what="排着的消息照常回答")
    first = srv.find(b["chat_id"], role="assistant")[0]
    assert first["meta"]["stopped"] and first["meta"]["tasks"]
    idle(srv)
    res = srv.find(b["chat_id"], kind="result")
    assert res and res[0]["meta"]["status"] == "done"


def test_group_stop_drops_queue(srv, fake, ws):
    a, c = srv.make_bot("GA"), srv.make_bot("GB")
    g = srv.post("/api/groups", {"title": "停止群", "bot_ids": [a["id"], c["id"]]})
    fake.script("router:GA", Slow(PARTS, gap=0.4))
    fake.script("router:GB", "我不该说话")
    ws.say(g["id"], "@GA @GB 都说说")
    streamed(ws, g["id"])
    ws.send({"type": "stop", "chat_id": g["id"]})
    m = until(lambda: srv.find(g["id"], role="assistant", bot_id=a["id"]), what="GA 停下")[0]
    assert m["meta"]["stopped"]
    time.sleep(1.5)
    assert not srv.find(g["id"], role="assistant", bot_id=c["id"]) and not fake.bodies("router", "GB")
    # 之后的消息照常
    fake.reset()
    fake.script("router:GB", "现在轮到我")
    ws.say(g["id"], "@GB 你说")
    until(lambda: srv.find(g["id"], role="assistant", bot_id=c["id"]), what="GB 回答")


def test_stopped_dm_reply_still_answers(srv, fake, ws):
    """A 私信 B，B 回复时被停：A 照样收到回信（写明被停了），不会一直等"""
    a, b = srv.make_bot("Asker"), srv.make_bot("Helper")
    fake.script("router:Asker", Call("message_bot", {"to": "Helper", "text": "帮我写首诗"}), "等它回信", "它被停了，我知道了")
    fake.script("router:Helper", Slow(PARTS, gap=0.4))
    ws.say(a["chat_id"], "找 Helper 写诗")
    streamed(ws, b["chat_id"])
    ws.send({"type": "stop", "chat_id": b["chat_id"]})
    reply = until(lambda: srv.find(a["chat_id"], kind="dm_reply"), what="回信到 Asker")[0]
    assert reply["meta"].get("stopped") and "被用户停止了" in reply["content"] and "第一段。" in reply["content"]
    until(lambda: srv.find(a["chat_id"], role="assistant", text="它被停了"), what="Asker 收到回信后接着说")
