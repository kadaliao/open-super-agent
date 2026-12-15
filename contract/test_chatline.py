"""对话里天天用的几样：停止回复、引用、从回复起草技能 / 定时任务。

- 停止：流式输出中途停、连模型服务时停、两次工具调用之间停；写出来的留下、标“已停止”，下一轮 Bot 看得到；
  锁放开、排在后面的消息照常回答；群聊里后面排着的不说了；欠别的 Bot 的回信照样送（写明被停了）。
- 引用：meta.quote {message_id, name, text}，别的对话的消息不认，模型看得到引用的是谁的哪句话。
- 起草：从一条 Bot 回复（含它派的任务的过程）起草技能 / 定时任务，用“整理”角色的模型，不保存；长度有限制；不是回复的不认。
"""
import json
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


def test_quote(srv, fake, ws):
    b = srv.make_bot("Quoter")
    other = srv.make_bot("Other")
    fake.script("router:Quoter", "北京今天晴，最高 12 度。", "说的是 12 度")
    fake.script("router:Other", "别的对话里的话")
    ws.say(other["chat_id"], "你好")
    elsewhere = until(lambda: srv.find(other["chat_id"], role="assistant"), what="别的对话的回复")[0]
    ws.say(b["chat_id"], "天气怎样")
    said = until(lambda: srv.find(b["chat_id"], role="assistant"), what="回复")[0]
    ws.say(b["chat_id"], "这个温度准吗", quote={"message_id": said["id"], "text": "最高 12 度", "name": "乱写的名字"})
    until(lambda: len(srv.find(b["chat_id"], role="assistant")) >= 2, what="第二个回复")
    u = srv.find(b["chat_id"], role="user", text="这个温度准吗")[0]
    assert u["meta"]["quote"] == {"message_id": said["id"], "name": "Quoter", "text": "最高 12 度"}
    body = fake.bodies("router", "Quoter")[-1]
    last_user = [m for m in body["messages"] if m["role"] == "user"][-1]
    text = last_user["content"] if isinstance(last_user["content"], str) else json.dumps(last_user["content"], ensure_ascii=False)
    assert "引用了 Quoter" in text and "最高 12 度" in text
    # 引用自己说的话：name 为空，模型看到的是“用户自己”
    mine = srv.find(b["chat_id"], role="user", text="天气怎样")[0]
    fake.script("router:Quoter", "嗯")
    ws.say(b["chat_id"], "我刚才问的", quote={"message_id": mine["id"], "text": "天气怎样"})
    until(lambda: srv.find(b["chat_id"], role="user", text="我刚才问的"), what="第三条")
    assert srv.find(b["chat_id"], role="user", text="我刚才问的")[0]["meta"]["quote"]["name"] == ""
    # 别的对话的消息、空的引用：不认，消息照常发出
    fake.script("router:Quoter", "好", "好")
    ws.say(b["chat_id"], "偷引用", quote={"message_id": elsewhere["id"], "text": "别的对话里的话"})
    ws.say(b["chat_id"], "空引用", quote={"message_id": said["id"], "text": "   "})
    u2 = until(lambda: srv.find(b["chat_id"], role="user", text="偷引用"), what="偷引用那条")[0]
    u3 = until(lambda: srv.find(b["chat_id"], role="user", text="空引用"), what="空引用那条")[0]
    assert "quote" not in u2["meta"] and "quote" not in u3["meta"]
    # 很长的引用截短
    fake.script("router:Quoter", "好")
    ws.say(b["chat_id"], "长引用", quote={"message_id": said["id"], "text": "字" * 5000})
    u4 = until(lambda: srv.find(b["chat_id"], role="user", text="长引用"), what="长引用那条")[0]
    assert len(u4["meta"]["quote"]["text"]) == 1000
    idle(srv)


def test_quote_root_in_thread(srv, fake, ws):
    b = srv.make_bot("ThreadQuote")
    fake.script("router:ThreadQuote", "原话：周五开会", "收到")
    ws.say(b["chat_id"], "提醒")
    root = until(lambda: srv.find(b["chat_id"], role="assistant"), what="回复")[0]
    th = srv.post(f"/api/chats/{b['chat_id']}/threads", {"root": root["id"]})
    ws.say(th["id"], "几点？", quote={"message_id": root["id"], "text": "周五开会"})
    u = until(lambda: srv.find(th["id"], role="user"), what="讨论串里的消息")[0]
    assert u["meta"]["quote"]["message_id"] == root["id"]


def test_draft_skill_and_routine_from_reply(srv, fake, ws):
    b = srv.make_bot("Drafter")
    fake.script("router:Drafter", Call("dispatch", {"goal": "整理今天的 AI 新闻，挑 5 条"}), "派了个任务去整理")
    fake.script("worker", "整理好了：1. …… 2. ……")
    ws.say(b["chat_id"], "帮我整理今天的 AI 新闻")
    until(lambda: srv.find(b["chat_id"], kind="result"), what="任务结果")
    reply = until(lambda: srv.find(b["chat_id"], role="assistant"), what="回复")[0]
    fake.script("other", json.dumps({"name": "AI 新闻/早报", "description": "整理当天 AI 新闻", "body": "1. 搜新闻\n2. 挑 5 条"}, ensure_ascii=False))
    d = srv.post(f"/api/messages/{reply['id']}/draft", {"kind": "skill"})
    assert d["kind"] == "skill" and d["bot_id"] == b["id"]
    assert d["draft"]["name"] == "AI新闻早报" and d["draft"]["body"].startswith("1. 搜新闻")
    body = fake.bodies("other")[-1]
    prompt = "\n".join(str(m["content"]) for m in body["messages"])
    assert "帮我整理今天的 AI 新闻" in prompt and "整理今天的 AI 新闻，挑 5 条" in prompt and "整理好了" in prompt
    assert "密钥" in body["messages"][0]["content"]
    assert not srv.get(f"/api/bots/{b['id']}/skills") or all(s["name"] != "AI新闻早报" for s in srv.get(f"/api/bots/{b['id']}/skills"))

    fake.script("other", "```json\n" + json.dumps({"name": "AI 早报", "prompt": "整理当天 AI 新闻，挑 5 条", "trigger": {"kind": "daily", "times": ["08:30"], "days": [1, 2, 3, 4, 5]}}, ensure_ascii=False) + "\n```")
    r = srv.post(f"/api/messages/{reply['id']}/draft", {"kind": "routine"})
    assert r["kind"] == "routine" and r["draft"]["name"] == "AI 早报"
    assert r["draft"]["trigger"] == {"kind": "daily", "times": ["08:30"], "days": [1, 2, 3, 4, 5]}
    assert not [x for x in srv.get(f"/api/bots/{b['id']}/routines") if x["name"] == "AI 早报"]

    # 模型乱写的时间：退回每天 9 点；什么都没写出来：用原话兜底
    fake.script("other", json.dumps({"name": "x", "prompt": "", "trigger": {"kind": "every", "minutes": 1}}))
    r = srv.post(f"/api/messages/{reply['id']}/draft", {"kind": "routine"})
    assert r["draft"]["trigger"] == {"kind": "daily", "times": ["09:00"], "days": []}
    assert r["draft"]["prompt"]

    # 不是 Bot 回复的、没有的、种类不对的
    user = srv.find(b["chat_id"], role="user")[0]
    assert srv.http.post(f"/api/messages/{user['id']}/draft", json={"kind": "skill"}).status_code == 400
    assert srv.http.post("/api/messages/99999999/draft", json={"kind": "skill"}).status_code == 404
    assert srv.http.post(f"/api/messages/{reply['id']}/draft", json={"kind": "pizza"}).status_code == 400


def test_draft_limits_length_and_reports_model_error(srv, fake, ws):
    b = srv.make_bot("LongDraft")
    fake.script("router:LongDraft", "长" * 30000)
    ws.say(b["chat_id"], "写" * 20000)
    reply = until(lambda: srv.find(b["chat_id"], role="assistant"), what="回复")[0]
    fake.script("other", json.dumps({"name": "长", "description": "", "body": "步骤"}))
    srv.post(f"/api/messages/{reply['id']}/draft", {"kind": "skill"})
    body = fake.bodies("other")[-1]
    assert sum(len(str(m["content"])) for m in body["messages"]) < 20000
    fake.fail_now(400)
    r = srv.http.post(f"/api/messages/{reply['id']}/draft", json={"kind": "skill"})
    assert r.status_code == 502 and r.json()["detail"]
