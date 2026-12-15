"""备用模型和每个 Bot 自己的模型（见 docs/plans/crewbase.md“约定 → model”）。

- 还没出字时首选出错（额度用完、限流、5xx、连不上、密钥无效、模型不存在）换下一个；请求本身有问题的 400 不换；
  已经出了字才断的，对话里照旧报错，任务里这一步用下一个模型重来。
- 换下来的冷却一阵，设置里看得到、能“现在重试”；都在冷却时仍用首选，把它的错误照实报出来。
- 换过的回复、任务结果下面带 meta.switched；用量按实际的模型记。没有备用时和以前一样。
- Bot 能自己选对话、后台任务的模型；服务被删了退回跟随设置；导出模板不带；get_bot 看得到。
"""
import json
import sqlite3
import time

import pytest
import yaml

from conftest import ROOT, Server, Socket, idle, until
from fakellm_http import Call
from test_dm_files import images, upload

BASE_LIMITS = yaml.safe_load((ROOT / "config.yaml").read_text())["limits"]
QUOTA = "You exceeded your current quota, please check your plan and billing details."


@pytest.fixture(scope="module")
def fsrv(llm):
    s = Server(llm, config={"limits": {**BASE_LIMITS, "task_retry_s": [0.2, 0.2, 0.2]}})
    # 后台任务用另一个模型名：按模型名报错时不连带对话
    s.put("/api/settings", {"roles": {"worker": {"model": "work-model"}}})
    yield s
    s.stop()


@pytest.fixture
def fws(fsrv):
    s = Socket(fsrv)
    yield s
    s.close()


@pytest.fixture(autouse=True)
def clean(fsrv):
    yield
    fsrv.put("/api/settings", {"roles": {r: {"fallbacks": []} for r in ("router", "worker", "reviewer", "filter")}})
    for c in fsrv.get("/api/models/cooling")["cooling"]:
        fsrv.post("/api/models/cooling/reset", {"provider": c["provider"], "model": c["model"]})


def backups(srv, role: str, *models: str):
    s = srv.put("/api/settings", {"roles": {role: {"fallbacks": [{"provider": "fake", "model": m} for m in models]}}})
    assert s["roles"][role]["fallbacks"] == [{"provider": "fake", "model": m} for m in models]


def cooling(srv) -> list[tuple[str, str]]:
    return [(c["model"], c["why"]) for c in srv.get("/api/models/cooling")["cooling"]]


def errors(ws, chat_id: int) -> list[str]:
    return [e["message"] for e in ws.of("error") if e.get("chat_id") == chat_id]


def calls(srv, bot_id: int) -> list[tuple]:
    with srv.db() as c:
        return c.execute("select role, model, provider, err is not null from llm_calls where bot_id=? order by rowid",
                         (bot_id,)).fetchall()


def sse(*events) -> bytes:
    return "".join(f"data: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events).encode()


def delta(**d) -> dict:
    return {"choices": [{"index": 0, "delta": d}]}


# ---------- 设置 ----------
def test_settings(fsrv):
    s = fsrv.put("/api/settings", {"roles": {"router": {"fallbacks": [
        {"provider": "fake", "model": " b1 "}, {"provider": "fake", "model": "b1"}, {"provider": "", "model": ""}]}}})
    assert s["roles"]["router"] == {"provider": "fake", "model": "fake-model", "fallbacks": [{"provider": "fake", "model": "b1"}]}
    assert "fake/b1" in s["model_info"] and s["cooling"] == []
    for body, word in [({"fallbacks": [{"provider": "nope", "model": "x"}]}, "nope"),
                       ({"fallbacks": [{"provider": "fake", "model": " "}]}, "模型名字不能为空"),
                       ({"fallbacks": [{"provider": "fake", "model": f"m{i}"} for i in range(6)]}, "最多"),
                       ({"fallbacks": "b1"}, "格式")]:
        r = fsrv.http.put("/api/settings", json={"roles": {"router": body}})
        assert r.status_code == 400 and word in r.json()["detail"], (body, r.text)
    assert fsrv.get("/api/settings")["roles"]["router"]["fallbacks"] == [{"provider": "fake", "model": "b1"}]
    with fsrv.db() as c:
        o = json.loads(c.execute("select value from settings where key='overrides'").fetchone()[0])
    assert o["roles"]["router"]["fallbacks"] == [{"provider": "fake", "model": "b1"}]


# ---------- 对话 ----------
def test_chat_switches_when_quota_runs_out(fsrv, fake, fws):
    backups(fsrv, "router", "backup-a")
    bot = fsrv.make_bot("Quota1")
    fake.fail_model("fake-model", 429, QUOTA, "insufficient_quota", headers={})   # 不叫客户端别重试：额度用完它自己就不重试
    fake.script("router:Quota1", "备用的回答", "第二轮")
    fws.say(bot["chat_id"], "你好")
    m = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="备用的回答"), what="备用模型的回复")[0]
    assert m["meta"]["switched"] == {"provider": "fake", "model": "backup-a", "title": "fake", "from": "fake-model", "why": "quota"}
    assert fake.failed == [("fake-model", 429)]          # 只试了一次，马上换
    assert fake.models("router", "Quota1") == ["backup-a"]
    cool = fsrv.get("/api/models/cooling")["cooling"]
    assert [(c["model"], c["why"]) for c in cool] == [("fake-model", "quota")]
    assert 3500 < cool[0]["until"] - time.time() <= 3601 and "429" in cool[0]["error"] and cool[0]["reason"]
    assert fsrv.get("/api/settings")["cooling"] == cool
    # 下一轮：首选还在冷却，直接用备用，也带着小字
    fws.say(bot["chat_id"], "再说一句")
    m2 = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="第二轮"), what="第二轮")[0]
    assert m2["meta"]["switched"]["model"] == "backup-a" and fake.failed == [("fake-model", 429)]
    idle(fsrv)
    # 用量按实际的模型记：首选那次记成出错
    assert calls(fsrv, bot["id"]) == [("router", "fake-model", "fake", 1), ("router", "backup-a", "fake", 0), ("router", "backup-a", "fake", 0)]
    # 现在重试：清掉冷却，下一轮回到首选
    fake.reset()
    assert fsrv.post("/api/models/cooling/reset", {"provider": "fake", "model": "fake-model"})["cooling"] == []
    fake.script("router:Quota1", "首选回来了")
    fws.say(bot["chat_id"], "第三句")
    m3 = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="首选回来了"), what="第三轮")[0]
    assert "switched" not in m3["meta"] and fake.models("router", "Quota1") == ["fake-model"]


@pytest.mark.parametrize("status,message,why", [(503, "Service Unavailable", "down"), (401, "Incorrect API key provided", "auth"),
                                                (404, "The model `fake-model` does not exist", "missing"),
                                                (429, "Rate limit reached for requests", "rate")])
def test_chat_switches_on(fsrv, fake, fws, status, message, why):
    backups(fsrv, "router", "backup-b")
    name = f"Sw{status}"
    bot = fsrv.make_bot(name)
    fake.fail_model("fake-model", status, message, times=1)
    fake.script(f"router:{name}", "换了")
    fws.say(bot["chat_id"], "你好")
    m = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="换了"), what="备用模型的回复")[0]
    assert m["meta"]["switched"]["why"] == why and fake.models("router", name) == ["backup-b"]
    assert cooling(fsrv) == [("fake-model", why)]
    idle(fsrv)


@pytest.mark.parametrize("status,headers", [(503, {}), (429, {"retry-after": "30"}), (0, {})])
def test_switches_without_long_waits(fsrv, fake, fws, status, headers):
    """有备用时不把客户端自带的重试（5 次、十几秒）等完，也不照着 Retry-After 干等：快速再试一次就换。"""
    backups(fsrv, "router", "backup-q")
    name = f"Quick{status}"
    bot = fsrv.make_bot(name)
    fake.fail_model("fake-model", status, "busy", headers=headers)
    fake.script(f"router:{name}", "很快换了")
    t = time.time()
    fws.say(bot["chat_id"], "你好")
    until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="很快换了"), what="备用模型的回复")
    assert time.time() - t < 6
    idle(fsrv)


def test_chat_bad_request_not_switched(fsrv, fake, fws):
    backups(fsrv, "router", "backup-c")
    bot = fsrv.make_bot("Bad400")
    fake.fail_model("fake-model", 400, "Invalid 'messages[1].content'", "invalid_request_error", times=1)
    fws.say(bot["chat_id"], "你好")
    until(lambda: errors(fws, bot["chat_id"]), what="报错")
    idle(fsrv)
    assert fake.models("router", "Bad400") == [] and cooling(fsrv) == []


def test_chat_error_after_output_not_switched(fsrv, fake, fws):
    """已经出了字才断：对话里照旧报错，不换、不冷却。还没出字就断的换。"""
    backups(fsrv, "router", "backup-d")
    bot = fsrv.make_bot("Midway")
    fake.script("router:Midway", sse(delta(content="说到一"), {"error": {"message": "boom (fake)"}}))
    fws.say(bot["chat_id"], "你好")
    until(lambda: errors(fws, bot["chat_id"]), what="报错")
    idle(fsrv)
    assert fake.models("router", "Midway") == ["fake-model"] and cooling(fsrv) == []
    # 第一块就是错误：还没出字，换
    fake.script("router:Midway", sse({"error": {"message": "upstream overloaded (fake)"}}), "备用说完了")
    fws.say(bot["chat_id"], "再来")
    m = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="备用说完了"), what="备用的回复")[0]
    assert m["meta"]["switched"]["model"] == "backup-d" and fake.models("router", "Midway")[-2:] == ["fake-model", "backup-d"]


def test_chat_all_cooling_reports_primary(fsrv, fake, fws):
    backups(fsrv, "router", "backup-e")
    bot = fsrv.make_bot("AllOut")
    fake.fail_model("fake-model", 429, QUOTA, "insufficient_quota")
    fake.fail_model("backup-e", 402, "Insufficient Balance")
    fws.say(bot["chat_id"], "你好")
    until(lambda: errors(fws, bot["chat_id"]), what="第一次报错")
    assert fake.failed == [("fake-model", 429), ("backup-e", 402)]
    assert sorted(cooling(fsrv)) == [("backup-e", "quota"), ("fake-model", "quota")]
    idle(fsrv)
    # 都在冷却：用首选，报它的错
    fws.say(bot["chat_id"], "再试")
    until(lambda: len(errors(fws, bot["chat_id"])) >= 2, what="第二次报错")
    assert fake.failed[2:] == [("fake-model", 429)]
    assert "429" in errors(fws, bot["chat_id"])[-1]
    idle(fsrv)


def test_no_fallback_same_as_before(fsrv, fake, fws):
    """没设备用：额度用完照旧报错（客户端照旧自己重试），不记冷却"""
    bot = fsrv.make_bot("Lonely")
    fake.fail_model("fake-model", 503, "down", times=1)
    fake.script("router:Lonely", "等一下就好了")
    fws.say(bot["chat_id"], "你好")
    until(lambda: errors(fws, bot["chat_id"]), what="报错")
    idle(fsrv)
    assert cooling(fsrv) == [] and fake.models("router", "Lonely") == []
    fake.fail_model("fake-model", 503, "down", times=1, headers={})   # 不带 x-should-retry: false：客户端自己重试一次就好了
    fws.say(bot["chat_id"], "再来")
    m = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="等一下就好了"), what="自己重试后的回复")[0]
    assert "switched" not in m["meta"] and cooling(fsrv) == []


def test_switch_adapts_messages(fsrv, fake, fws):
    """换过去的模型不能看图就去掉图片；上一个模型的 reasoning_content 不带过去"""
    fake.script("other", "红色")
    assert fsrv.post("/api/models/test", {"provider": "fake", "model": "fake-model"})["vision"] == "yes"
    backups(fsrv, "router", "blind-backup")
    bot, pic = fsrv.make_bot("Seer2"), upload(fsrv, 91, "seer2.png")

    def first(body):   # 首选第一次：想了想、调一个工具；之后它就挂了
        fake.fail_model("fake-model", 503, times=1)
        return sse(delta(role="assistant", reasoning_content="先查一下记忆"),
                   delta(tool_calls=[{"index": 0, "id": "call_0", "type": "function",
                                      "function": {"name": "search_memory", "arguments": json.dumps({"query": "图"})}}]),
                   {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
    fake.script("router:Seer2", first, "图里是红色的")
    fws.say(bot["chat_id"], "看看这张图", attachments=[pic])
    until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="图里是红色的"), what="备用的回复")
    idle(fsrv)
    a, b = fake.bodies("router", "Seer2")
    assert a["model"] == "fake-model" and images(a)
    assert b["model"] == "blind-backup" and images(b) == []
    assert "这个模型不收图片" in json.dumps(b["messages"], ensure_ascii=False)
    assert not any("reasoning_content" in m for m in b["messages"])
    assert any(m.get("tool_calls") for m in b["messages"])


# ---------- 任务 ----------
def start_task(srv, ws, fake, name: str, goal: str = "查点东西"):
    bot = srv.make_bot(name)
    fake.script(f"router:{name}", Call("dispatch", {"goal": goal}), "派了")
    ws.say(bot["chat_id"], "帮我" + goal)
    task = until(lambda: srv.find(bot["chat_id"], kind="dispatch"), what="派发")[0]
    return bot, task["id"]


def result(srv, chat_id: int, tid: int) -> dict:
    return until(lambda: [m for m in srv.find(chat_id, kind="result") if m["meta"].get("task_id") == tid], what="任务结果")[0]


def notes(srv, tid: int) -> list[str]:
    return [s["title"] for s in srv.get(f"/api/tasks/{tid}")["steps"] if s["kind"] == "note"]


def test_task_switches_before_waiting(fsrv, fake, fws):
    backups(fsrv, "worker", "backup-w")
    fake.fail_model("work-model", 503)
    fake.script("worker", "备用做完了")
    bot, tid = start_task(fsrv, fws, fake, "TaskSw")
    r = result(fsrv, bot["chat_id"], tid)
    assert r["meta"]["status"] == "done" and "备用做完了" in r["content"]
    assert r["meta"]["switched"]["model"] == "backup-w" and r["meta"]["switched"]["why"] == "down"
    ns = notes(fsrv, tid)
    assert any("换成 backup-w" in n for n in ns) and not any("临时出错" in n for n in ns)   # 先换模型，不等
    assert fake.failed == [("work-model", 503)] and fake.models("worker") == ["backup-w"]
    idle(fsrv)
    assert ("worker", "backup-w", "fake", 0) in calls(fsrv, bot["id"])


def test_task_without_fallback_waits_as_before(fsrv, fake, fws):
    fake.fail_model("work-model", 503, times=2)
    fake.script("worker", "等了两次做完了")
    bot, tid = start_task(fsrv, fws, fake, "TaskWait")
    r = result(fsrv, bot["chat_id"], tid)
    assert r["meta"]["status"] == "done" and "switched" not in r["meta"]
    assert sum("临时出错" in n for n in notes(fsrv, tid)) == 2 and cooling(fsrv) == []
    idle(fsrv)


def test_task_redoes_step_after_midway_break(fsrv, fake, fws):
    """任务里出了字才断的：这一步用下一个模型重来"""
    backups(fsrv, "worker", "backup-x")
    fake.script("worker", sse(delta(content="做了一半"), {"error": {"message": "connection reset (fake)"}}), "备用重做完了")
    bot, tid = start_task(fsrv, fws, fake, "TaskMid")
    r = result(fsrv, bot["chat_id"], tid)
    assert r["meta"]["status"] == "done" and "备用重做完了" in r["content"]
    assert fake.models("worker") == ["work-model", "backup-x"]
    idle(fsrv)


def test_task_stays_on_backup(fsrv, fake, fws):
    """任务做到一半换了就不换回来：首选好了也接着用备用；下一个任务再试首选"""
    backups(fsrv, "worker", "backup-y")
    fake.fail_model("work-model", 503, times=1)
    fake.script("worker", Call("search_memory", {"query": "x"}), "两步做完了")
    bot, tid = start_task(fsrv, fws, fake, "TaskStay")
    result(fsrv, bot["chat_id"], tid)
    assert fake.models("worker") == ["backup-y", "backup-y"]
    idle(fsrv)
    fsrv.post("/api/models/cooling/reset", {"provider": "fake", "model": "work-model"})
    fake.reset()
    fake.script("worker", "首选做的")
    bot2, tid2 = start_task(fsrv, fws, fake, "TaskStay2")
    assert "switched" not in result(fsrv, bot2["chat_id"], tid2)["meta"] and fake.models("worker") == ["work-model"]
    idle(fsrv)


# ---------- 每个 Bot 的模型 ----------
def test_bot_models(fsrv, fake, fws):
    a, b = fsrv.make_bot("OwnA"), fsrv.make_bot("OwnB")
    assert a["models"] == {}
    r = fsrv.patch(f"/api/bots/{a['id']}", {"models": {"router": {"provider": "fake", "model": " own-chat "},
                                                         "worker": {"provider": "fake", "model": "own-work"}, "ghost": {}}})
    assert r["models"] == {"router": {"provider": "fake", "model": "own-chat", "gone": False},
                           "worker": {"provider": "fake", "model": "own-work", "gone": False}}
    for body, word in [({"router": {"provider": "nope", "model": "x"}}, "nope"), ({"router": {"provider": "fake", "model": ""}}, "模型名字"),
                       ("x", "格式")]:
        resp = fsrv.http.patch(f"/api/bots/{a['id']}", json={"models": body})
        assert resp.status_code == 400 and word in resp.json()["detail"], (body, resp.text)
    assert "fake/own-chat" in fsrv.get("/api/settings")["model_info"]
    # 群聊里各用各的
    g = fsrv.post("/api/groups", {"bot_ids": [a["id"], b["id"]], "lead": a["id"]})
    fake.script("router:OwnA", "A 说")
    fake.script("router:OwnB", "B 说")
    fws.say(g["id"], "@OwnA @OwnB 都说一句")
    until(lambda: fsrv.find(g["id"], role="assistant", bot_id=b["id"]), what="B 说")
    idle(fsrv)
    assert fake.models("router", "OwnA") == ["own-chat"] and fake.models("router", "OwnB") == ["fake-model"]
    # 后台任务也用它自己的
    fake.script("router:OwnA", Call("dispatch", {"goal": "查"}), "派了")
    fake.script("worker", "查完了")
    fws.say(a["chat_id"], "帮我查")
    task = until(lambda: fsrv.find(a["chat_id"], kind="dispatch"), what="派发")[0]
    result(fsrv, a["chat_id"], task["id"])
    assert fake.models("worker") == ["own-work"]
    idle(fsrv)
    assert ("worker", "own-work", "fake", 0) in calls(fsrv, a["id"])
    # 改回跟随设置
    r = fsrv.patch(f"/api/bots/{a['id']}", {"models": {"worker": None}})
    assert set(r["models"]) == {"router"}


def test_bot_model_with_fallback(fsrv, fake, fws):
    """Bot 自己的模型是首选，设置里的备用跟在后面"""
    backups(fsrv, "router", "backup-own")
    bot = fsrv.make_bot("OwnFb")
    fsrv.patch(f"/api/bots/{bot['id']}", {"models": {"router": {"provider": "fake", "model": "own-flaky"}}})
    fake.fail_model("own-flaky", 503, times=1)
    fake.script("router:OwnFb", "备用接上了")
    fws.say(bot["chat_id"], "你好")
    m = until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="备用接上了"), what="回复")[0]
    assert m["meta"]["switched"]["from"] == "own-flaky" and m["meta"]["switched"]["model"] == "backup-own"
    idle(fsrv)


def test_bot_model_provider_deleted(fsrv, fake, fws):
    url = fsrv.get("/api/settings")["providers"][0]["base_url"]
    name = fsrv.post("/api/providers", {"title": "Spare", "base_url": url, "preset": "custom"})["name"]
    bot = fsrv.make_bot("Orphan")
    fsrv.patch(f"/api/bots/{bot['id']}", {"models": {"router": {"provider": name, "model": "spare-model"}}})
    fake.script("router:Orphan", "用自己的", "跟随设置了")
    fws.say(bot["chat_id"], "你好")
    until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="用自己的"), what="第一轮")
    idle(fsrv)
    fsrv.delete(f"/api/providers/{name}")   # Bot 用着也能删：退回跟随设置
    me = next(x for x in fsrv.get("/api/bootstrap")["bots"] if x["id"] == bot["id"])
    assert me["models"]["router"] == {"provider": name, "model": "spare-model", "gone": True}
    fws.say(bot["chat_id"], "再来")
    until(lambda: fsrv.find(bot["chat_id"], role="assistant", text="跟随设置了"), what="第二轮")
    idle(fsrv)
    assert fake.models("router", "Orphan") == ["spare-model", "fake-model"]


def test_bot_model_not_in_template_and_seen_by_get_bot(fsrv, fake, fws):
    bot = fsrv.make_bot("Tmpl")
    fsrv.patch(f"/api/bots/{bot['id']}", {"models": {"router": {"provider": "fake", "model": "tmpl-model"}}})
    text = fsrv.http.get(f"/api/bots/{bot['id']}/template").text
    assert "tmpl-model" not in text and "models" not in yaml.safe_load(text)
    primary = next(b for b in fsrv.get("/api/bootstrap")["bots"] if b["is_primary"])
    fake.script(f"router:{primary['name']}", Call("get_bot", {"name": "Tmpl"}), "看过了")
    fws.say(primary["chat_id"], "Tmpl 用什么模型")
    until(lambda: fsrv.find(primary["chat_id"], role="assistant", text="看过了"), what="回复")
    out = [m["content"] for m in fake.bodies("router", primary["name"])[-1]["messages"] if m["role"] == "tool"][-1]
    assert "对话用 fake/tmpl-model（这个 Bot 自己选的）" in out and "后台任务跟随设置（fake/work-model）" in out
    idle(fsrv)


def test_bot_models_column_upgrade(llm):
    """老数据库没有 bots.models：启动时加上，老 Bot 跟随设置"""
    s = Server(llm)
    try:
        bot = s.make_bot("Old")
        s.proc.terminate()
        s.proc.wait(10)
        c = sqlite3.connect(s.data / "osa.db")
        c.execute("alter table bots drop column models")
        c.commit()
        c.close()
        s.restart()
        me = next(x for x in s.get("/api/bootstrap")["bots"] if x["id"] == bot["id"])
        assert me["models"] == {}
        assert s.patch(f"/api/bots/{bot['id']}", {"models": {"router": {"provider": "fake", "model": "m"}}})["models"]["router"]["model"] == "m"
    finally:
        s.stop()
