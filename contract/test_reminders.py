"""看板卡片的到期和提醒（reminders.rs）：

- 时间：接口收本地时间字符串（这台机器的时区）或时间戳，格式不对、过去的时间报错，null 去掉；夏令时跳过的那一小时往后挪；
- 到点在负责的 Bot（没写或已删除的是主 Bot）的私聊里发一条提醒（meta.kind=reminder），同时到点的合成一条；
- 同一次只发一次，重启也不重发；改了时间会再叫；一张卡同时有到期和提醒，只在提醒时间叫一次；
- 服务停着时错过的，起来补发一次，多张合成一条；归档、完成、取消的不叫，拿回来也不补叫；项目删了照样叫；
- 过会儿提醒（1 小时、明天、下周）；看板按“今天到期 / 过期”筛；
- Bot 的 add_need、update_need（schedule）：格式不对、过去的时间把正确格式和现在几点告诉模型；状态里有现在的时间；
- 老数据（needs 表没有这几列）升级。
"""
import datetime
import sqlite3
import subprocess
import time

from conftest import ROOT, Server, until
from fakellm_http import Call

SH = datetime.timezone(datetime.timedelta(hours=8))   # 测试服务的 TZ 是 Asia/Shanghai


def local(s: str) -> float:
    return datetime.datetime.strptime(s, "%Y-%m-%d %H:%M").replace(tzinfo=SH).timestamp()


def primary(srv) -> dict:
    return next(b for b in srv.get("/api/bootstrap")["bots"] if b["is_primary"])


def need(srv, title: str, **kw) -> dict:
    return srv.post("/api/needs", {"title": title, "start": False, **kw})


def reminders(srv, chat_id: int, text: str = "") -> list[dict]:
    return [m for m in srv.find(chat_id, kind="reminder") if text in m["content"]]


def tool_text(body: dict) -> str:
    return "\n".join(m["content"] for m in body["messages"] if m["role"] == "tool")


def user_text(body: dict) -> str:
    return "\n".join(m["content"] for m in body["messages"] if m["role"] == "user" and isinstance(m["content"], str))


def soon(s: float = 1.5) -> float:
    return time.time() + s


def test_time_format_and_errors(srv):
    n = need(srv, "定时间", due="2099-01-01 10:00", remind=local("2098-12-31 09:30"))
    assert n["due"] == local("2099-01-01 10:00") and n["remind"] == local("2098-12-31 09:30") and n["overdue"] is False
    assert srv.get(f"/api/needs/{n['id']}")["due"] == n["due"]
    for bad in ("明天十点", "2099-01-01", "2099/01/01 10:00", True):
        r = srv.http.post("/api/needs", json={"title": "x", "start": False, "due": bad})
        assert r.status_code == 400 and "YYYY-MM-DD HH:MM" in r.json()["detail"], bad
    r = srv.http.post("/api/needs", json={"title": "x", "start": False, "remind": "2000-01-01 10:00"})
    assert r.status_code == 400 and "已经过了" in r.json()["detail"]
    r = srv.http.patch(f"/api/needs/{n['id']}", json={"due": time.time() - 3600})
    assert r.status_code == 400 and "已经过了" in r.json()["detail"]
    # T 分隔也认；null 是去掉；只改一项另一项不动
    u = srv.patch(f"/api/needs/{n['id']}", {"due": "2099-02-01T08:00"})
    assert u["due"] == local("2099-02-01 08:00") and u["remind"] == n["remind"]
    u = srv.patch(f"/api/needs/{n['id']}", {"remind": None})
    assert u["remind"] is None and u["due"] == local("2099-02-01 08:00")
    assert srv.get("/api/needs/" + str(need(srv, "没时间")["id"]))["due"] is None


def test_fires_once_in_primary_chat(srv):
    p = primary(srv)
    # 同时有提醒和到期：只在提醒时间叫一次
    n = need(srv, "跟进合同", remind=soon(1.5), due=soon(3))
    m = until(lambda: reminders(srv, p["chat_id"], "跟进合同"), what="到点提醒")[0]
    assert m["role"] == "task" and m["bot_id"] == p["id"] and m["content"].startswith("⏰")
    assert m["meta"]["needs"][0]["id"] == n["id"] and m["meta"]["needs"][0]["title"] == "跟进合同"
    time.sleep(2.5)   # 到期时间也过了
    assert len(reminders(srv, p["chat_id"], "跟进合同")) == 1
    c = srv.get(f"/api/needs/{n['id']}")
    assert c["overdue"] is True and c["column"] == "todo"
    # 原样传回已经过了的时间（改别的）照收
    assert srv.patch(f"/api/needs/{n['id']}", {"remind": c["remind"], "title": "跟进合同（改）"})["title"] == "跟进合同（改）"
    # 重启：不重发
    srv.restart()
    time.sleep(1.5)
    assert len(reminders(srv, p["chat_id"], "跟进合同")) == 1
    # 改了提醒时间：再叫一次
    srv.patch(f"/api/needs/{n['id']}", {"remind": soon(1)})
    until(lambda: len(reminders(srv, p["chat_id"], "跟进合同")) == 2, what="改了时间再叫")


def test_assignee_deleted_bot_and_project(srv):
    p = primary(srv)
    a = srv.make_bot("Reminded")
    gone = srv.make_bot("Gone")
    proj = srv.post("/api/projects", {"key": "RMD", "name": "提醒项目"})
    n1 = need(srv, "交给它的", assignee_bot_id=a["id"], remind=soon(2))
    n2 = need(srv, "交给删掉的", assignee_bot_id=gone["id"], remind=soon(2))
    n3 = need(srv, "项目没了的", project_id=proj["id"], remind=soon(2))
    assert n3["key"].startswith("RMD-")
    srv.delete(f"/api/bots/{gone['id']}")
    srv.delete(f"/api/projects/{proj['id']}")
    m = until(lambda: reminders(srv, a["chat_id"], "交给它的"), what="负责的 Bot 的对话里")[0]
    assert m["bot_id"] == a["id"]
    until(lambda: reminders(srv, p["chat_id"], "交给删掉的"), what="Bot 删了：主 Bot 的对话里")
    r = until(lambda: reminders(srv, p["chat_id"], "项目没了的"), what="项目删了照样提醒")[0]
    assert "RMD-" not in r["content"]
    assert not reminders(srv, p["chat_id"], "交给它的")
    assert {n1["id"], n2["id"], n3["id"]}


def test_ended_cards_not_reminded(srv):
    p = primary(srv)
    arch = need(srv, "归档的卡", remind=soon(1.5))
    done = need(srv, "完成的卡", remind=soon(1.5))
    canc = need(srv, "取消的卡", remind=soon(1.5))
    srv.post(f"/api/needs/{arch['id']}/archive")
    srv.post(f"/api/needs/{done['id']}/done")
    srv.post(f"/api/needs/{canc['id']}/cancel")
    live = need(srv, "活着的卡", remind=soon(2))
    until(lambda: reminders(srv, p["chat_id"], "活着的卡"), what="没结束的照常提醒")
    for t in ("归档的卡", "完成的卡", "取消的卡"):
        assert not reminders(srv, p["chat_id"], t), t
    # 拿回来也不补叫
    srv.post(f"/api/needs/{arch['id']}/restore")
    time.sleep(1.5)
    assert not reminders(srv, p["chat_id"], "归档的卡")
    # 结束了的不能“过会儿提醒”
    assert srv.http.post(f"/api/needs/{done['id']}/snooze", json={"for": "1h"}).status_code == 400
    assert live


def test_missed_while_stopped_merged(srv):
    p = primary(srv)
    a = need(srv, "停服务时到点 A", remind=soon(2))
    b = need(srv, "停服务时到点 B", remind=soon(2))
    srv.proc.terminate()
    srv.proc.wait(30)
    time.sleep(3)
    srv.log = open(srv.tmp / "server.log", "a")
    srv.proc = subprocess.Popen(srv._cmd, cwd=ROOT, env=srv._env, stdout=srv.log, stderr=subprocess.STDOUT)
    srv._wait_up()
    m = until(lambda: reminders(srv, p["chat_id"], "停服务时到点 A"), what="起来以后补发")
    assert len(m) == 1 and "停服务时到点 B" in m[0]["content"]   # 两张合成一条
    assert {x["id"] for x in m[0]["meta"]["needs"]} == {a["id"], b["id"]}
    time.sleep(1)
    assert len(reminders(srv, p["chat_id"], "停服务时到点")) == 1


def test_snooze(srv):
    n = need(srv, "过会儿提醒")
    now = time.time()
    s = srv.post(f"/api/needs/{n['id']}/snooze", {"for": "1h"})
    assert abs(s["remind"] - (now + 3600)) < 5
    s = srv.post(f"/api/needs/{n['id']}/snooze", {"for": "tomorrow"})
    d = datetime.datetime.fromtimestamp(s["remind"], SH)
    assert (d.hour, d.minute) == (9, 0) and d.date() == (datetime.datetime.now(SH) + datetime.timedelta(days=1)).date()
    s = srv.post(f"/api/needs/{n['id']}/snooze", {"for": "week"})
    d = datetime.datetime.fromtimestamp(s["remind"], SH)
    assert d.weekday() == 0 and (d.hour, d.minute) == (9, 0) and d.date() > datetime.datetime.now(SH).date()
    r = srv.http.post(f"/api/needs/{n['id']}/snooze", json={"for": "later"})
    assert r.status_code == 400 and r.json()["detail"]
    assert srv.http.post("/api/needs/999999/snooze", json={"for": "1h"}).status_code == 404


def test_board_due_filter(srv):
    late = need(srv, "筛选：过期", due=soon(1))
    today_end = datetime.datetime.now(SH).replace(hour=23, minute=59, second=0).timestamp()
    later = need(srv, "筛选：今天晚点", due=today_end) if today_end > time.time() + 60 else None
    need(srv, "筛选：明年", due="2099-06-01 10:00")
    done = need(srv, "筛选：做完的过期", due=soon(1))
    srv.post(f"/api/needs/{done['id']}/done")
    time.sleep(1.5)

    def ids(**q):
        b = srv.get("/api/board", params=q)
        return {c["id"] for cs in b["columns"].values() for c in cs}, b["counts"]

    over, counts = ids(due="overdue")
    assert late["id"] in over and done["id"] not in over and counts["done"] == 0
    today, _ = ids(due="today")
    assert late["id"] in today and done["id"] not in today
    if later:
        assert later["id"] in today and later["id"] not in over
    assert all(srv.get(f"/api/needs/{i}")["due"] for i in today | over)
    assert srv.http.get("/api/board", params={"due": "soon"}).status_code == 400
    assert srv.get(f"/api/needs/{late['id']}")["overdue"] is True
    assert srv.get(f"/api/needs/{done['id']}")["overdue"] is False   # 完成了的不算过期


def test_tools_add_need_and_schedule(srv, fake, ws):
    p = primary(srv)
    name = p["name"]
    fake.script(f"router:{name}",
                Call("add_need", {"title": "跟进合同", "remind": "明天上午十点"}),
                Call("add_need", {"title": "跟进合同", "due": "2000-01-01 10:00"}),
                Call("add_need", {"title": "跟进合同", "body": "和王总", "due": "2099-03-01 18:00", "remind": "2099-03-01 10:00"}),
                "记下了")
    ws.say(p["chat_id"], "明天上午十点提醒我跟进合同")
    bodies = until(lambda: len(fake.bodies("router", name)) >= 4 and fake.bodies("router", name), what="三次 add_need")
    bad_fmt, past, good = tool_text(bodies[1]), tool_text(bodies[2]), tool_text(bodies[3])
    assert "YYYY-MM-DD HH:MM" in bad_fmt and "现在是" in bad_fmt and "没记" in bad_fmt
    assert "已经过了" in past and "现在是" in past
    assert "已记下待办卡片" in good and "没有派任务" in good
    assert "现在是 " in user_text(bodies[0])   # 状态里有现在的时间
    b = srv.get("/api/board")
    cards = [c for cs in b["columns"].values() for c in cs if c["title"] == "跟进合同"]
    assert len(cards) == 1
    c = cards[0]
    assert c["column"] == "todo" and c["tasks"] == [] and c["body"] == "和王总" and c["assignee_bot_id"] is None
    assert c["due"] == local("2099-03-01 18:00") and c["remind"] == local("2099-03-01 10:00")
    assert c["origin"]["chat_id"] == p["chat_id"] and c["source_text"] == "明天上午十点提醒我跟进合同"
    assert not srv.find(p["chat_id"], kind="dispatch")

    # update_need 的 schedule：去掉提醒、改到期；格式不对告诉模型；状态里列着卡的时间
    fake.script(f"router:{name}",
                Call("update_need", {"id": str(c["id"]), "action": "schedule", "remind": "none", "due": "2099-03-02 18:00"}),
                Call("update_need", {"id": str(c["id"]), "action": "schedule", "due": "下周"}),
                Call("update_need", {"id": str(c["id"]), "action": "schedule"}),
                "改好了")
    ws.say(p["chat_id"], "合同改到 3 月 2 号，不用提醒了")
    bodies = until(lambda: len(fake.bodies("router", name)) >= 8 and fake.bodies("router", name), what="三次 update_need")
    assert "已改好卡片" in tool_text(bodies[5]) and "到期 2099-03-02" in tool_text(bodies[5])
    assert "YYYY-MM-DD HH:MM" in tool_text(bodies[6])
    assert "要写 due 或 remind" in tool_text(bodies[7])
    c2 = srv.get(f"/api/needs/{c['id']}")
    assert c2["remind"] is None and c2["due"] == local("2099-03-02 18:00")
    assert "到期 2099-03-01" in user_text(bodies[4])   # 看板状态里列着卡的到期时间


def test_old_database_upgrade(llm):
    s = Server(llm)
    try:
        nid = need(s, "老卡片")["id"]
        s.proc.terminate()
        s.proc.wait(30)
        c = sqlite3.connect(s.data / "osa.db")
        for col in ("due", "remind", "alarmed"):
            c.execute(f"alter table needs drop column {col}")
        c.commit()
        c.close()
        s.restart()
        n = s.get(f"/api/needs/{nid}")
        assert n["title"] == "老卡片" and n["due"] is None and n["remind"] is None and n["overdue"] is False
        assert s.patch(f"/api/needs/{nid}", {"due": "2099-01-01 10:00"})["due"] == local("2099-01-01 10:00")
    finally:
        s.stop()


def test_dst_gap(llm):
    """纽约 2027-03-14 02:00 跳到 03:00：02:30 不存在，挪到 03:30（UTC 07:30）；01:30 在 11-07 重复，取前一次（UTC 05:30）。"""
    s = Server(llm, env={"TZ": "America/New_York"})
    try:
        utc = datetime.timezone.utc
        n = need(s, "夏令时", due="2027-03-14 02:30", remind="2027-11-07 01:30")
        assert n["due"] == datetime.datetime(2027, 3, 14, 7, 30, tzinfo=utc).timestamp()
        assert n["remind"] == datetime.datetime(2027, 11, 7, 5, 30, tzinfo=utc).timestamp()
    finally:
        s.stop()
