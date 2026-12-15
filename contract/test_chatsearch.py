"""搜索所有对话（chatsearch.rs）：⌘K 面板的 /api/search/all，和 search_memory 里“以前的对话”。

- 中文两字一组、单个字、英文前缀都能搜到；对话里发过的文件，按里面的文字也能搜到；
- 讨论串、群聊里的消息能搜到，带着在哪个对话里；按 Bot 筛只看它在的对话；
- 删掉的对话、Bot 跟着从结果里消失；老数据库升级后在后台把以前的消息建进索引；
- search_memory 只搜这个 Bot 自己看得到的对话；资料库用的 /api/search 返回的样子不变；备份里不带这个索引。
"""
import io
import sqlite3
import subprocess
import time
import zipfile

import pytest

import docfiles
from conftest import ROOT, Server, until
from fakellm_http import Call


def everything(srv, q: str, **kw) -> dict:
    return srv.get("/api/search/all", params={"q": q, **kw})


def test_messages_and_files(srv, fake, ws):
    bot = srv.make_bot("Finder")
    fake.script("router:Finder", "好的，Hangzhou trip 记下了", "收到报销单")
    ws.say(bot["chat_id"], "下周三去杭州出差，帮我订好高铁票")
    until(lambda: srv.find(bot["chat_id"], role="assistant", text="Hangzhou"), what="回复")
    up = srv.http.put("/api/files/content", params={"dir": "uploads", "name": "报销单.docx"},
                      content=docfiles.docx(["差旅报销标准：每晚住宿四百元。"])).json()
    ws.say(bot["chat_id"], "这是报销单", attachments=[{"name": "报销单.docx", "doc": up["doc"]}])
    until(lambda: srv.find(bot["chat_id"], role="assistant", text="收到报销单"), what="回复")

    r = everything(srv, "杭州出差")
    hit = next(h for h in r["messages"] if h["chat_id"] == bot["chat_id"])
    assert hit["role"] == "user" and "杭州出差" in hit["snippet"] and hit["place"] == {"kind": "direct", "title": "Finder", "bot_id": bot["id"]}
    assert r["pending"] == 0 and "pages" in r and "cards" in r
    assert everything(srv, "杭")["messages"]            # 单个字
    assert any(h["role"] == "assistant" for h in everything(srv, "hangz")["messages"])   # 英文按前缀
    f = everything(srv, "住宿四百")
    assert not f["messages"] and f["files"][0]["file"]["name"] == "报销单.docx" and "住宿四百" in f["files"][0]["snippet"]
    assert f["files"][0]["file"]["doc"] == up["doc"]
    assert everything(srv, "完全没有说过的话题")["messages"] == []
    assert srv.http.get("/api/search/all", params={"q": ""}).json()["messages"] == []


def test_threads_groups_filter_and_delete(srv, fake, ws):
    a, b, c = srv.make_bot("Alpha"), srv.make_bot("Beta"), srv.make_bot("Gamma")
    g = srv.post("/api/groups", {"bot_ids": [a["id"], b["id"]], "title": "预算小组"})
    fake.script("router", "好")
    ws.say(g["id"], "@Alpha 群里讨论一下明年的营销预算")
    until(lambda: srv.find(g["id"], role="user", text="营销预算"), what="群消息")
    root = srv.find(g["id"], role="user")[0]
    th = srv.post(f"/api/chats/{g['id']}/threads", {"root": root["id"]})
    ws.say(th["id"], "讨论串里补充：预算上限五十万")
    until(lambda: srv.find(th["id"], role="user"), what="讨论串消息")

    # 新消息是后台建进索引的，搜索不等它：等索引跟上再查
    hits = until(lambda: [h for h in everything(srv, "预算上限")["messages"] if h["chat_id"] == th["id"]], what="讨论串消息进索引")
    t = hits[0]
    assert t["place"]["kind"] == "thread" and t["place"]["parent"] == g["id"] and t["place"]["root"] == root["id"]
    assert t["place"]["title"] == "预算小组"
    until(lambda: any(h["chat_id"] == g["id"] for h in everything(srv, "营销预算")["messages"]), what="群消息进索引")
    # 按 Bot 筛：只看它在的对话（群和群里的讨论串）
    assert everything(srv, "预算", bot_id=a["id"])["messages"]
    assert everything(srv, "预算", bot_id=c["id"])["messages"] == []

    # 删群：群里和讨论串里的消息都搜不到了
    srv.delete(f"/api/chats/{g['id']}")
    until(lambda: not everything(srv, "预算")["messages"], what="删群以后搜不到")
    # 删 Bot：它私聊里的消息也搜不到了
    fake.script("router:Gamma", "记住了")
    ws.say(c["chat_id"], "伽马的私事：周五牙医")
    # 删了群：最新的那些消息 id 空出来，新消息会重用它们（id 不是 autoincrement），也要建进索引
    until(lambda: everything(srv, "牙医")["messages"], what="搜到")
    srv.delete(f"/api/bots/{c['id']}")
    until(lambda: not everything(srv, "牙医")["messages"], what="删 Bot 以后搜不到")
    # 改动都处理掉了：删 Bot 之后后台还会清掉几条，留下的改动后台每分钟、搜索时当场跟上（正在建的时候搜索不等它，所以多搜几次）
    until(lambda: everything(srv, "牙医")["pending"] == 0, what="索引跟上")


def test_search_memory_only_sees_own_chats(srv, fake, ws):
    me, other = srv.make_bot("Memo"), srv.make_bot("Private")
    fake.script("router:Private", "好")
    ws.say(other["chat_id"], "只跟 Private 说：保险柜钥匙在书房抽屉")
    until(lambda: srv.find(other["chat_id"], role="assistant"), what="回复")
    fake.script("router:Memo", "记下了", Call("search_memory", {"query": "保险柜 钥匙"}), "没找到",
                Call("search_memory", {"query": "钥匙", "scope": "chats"}), "找到了")
    ws.say(me["chat_id"], "我的备用钥匙放在门口鞋柜里")
    until(lambda: srv.find(me["chat_id"], role="assistant", text="记下了"), what="回复")
    ws.say(me["chat_id"], "上次我说的钥匙在哪")
    until(lambda: srv.find(me["chat_id"], role="assistant", text="没找到"), what="第一次查")
    ws.say(me["chat_id"], "再找找")
    until(lambda: srv.find(me["chat_id"], role="assistant", text="找到了"), what="第二次查")
    bodies = fake.bodies("router", "Memo")
    first = [m["content"] for m in bodies[2]["messages"] if m["role"] == "tool"][-1]
    second = [m["content"] for m in bodies[4]["messages"] if m["role"] == "tool"][-1]
    assert "保险柜" not in first and "书房" not in first            # 别的 Bot 的私聊看不到
    assert "鞋柜" in second and "用户说" in second and "对话 #" in second and "书房" not in second


def test_library_search_shape_unchanged(srv):
    srv.post("/api/pages", {"title": "旅行清单", "content": "护照、充电器、雨伞"})
    r = srv.get("/api/search", params={"kind": "all", "q": "充电器"})
    assert set(r) == {"hits", "info"} and r["hits"][0]["kind"] == "page" and set(r["info"]) >= {"chunks", "embedding"}
    assert everything(srv, "充电器")["pages"][0]["title"] == "旅行清单"


def test_backup_leaves_index_out(srv):
    from test_backup import PASS, decrypt
    r = srv.http.post("/api/backup/export", json={"passphrase": PASS})
    assert r.status_code == 200
    z = zipfile.ZipFile(io.BytesIO(decrypt(r.content, PASS)))
    tmp = srv.tmp / "bk.db"
    tmp.write_bytes(z.read("osa.db"))
    with sqlite3.connect(tmp) as db:
        names = {n for (n,) in db.execute("select name from sqlite_master")}
    assert "chat_fts" not in names and "chat_fts_upd" not in names and "messages" in names


@pytest.mark.skipif(sqlite3.sqlite_version_info < (3, 43),
                    reason="测试要用 Python 删掉索引，它的 SQLite 低于 3.43 不认 contentless_delete（服务自己带新版 SQLite，不受影响）")
def test_old_database_gets_indexed(llm):
    """老版本的数据库（没有索引，已经有很多消息）：启动不卡，后台建好以后都能搜到。"""
    s = Server(llm)
    try:
        bot = s.make_bot("Old")
        s.proc.terminate()
        s.proc.wait(10)
        with sqlite3.connect(s.data / "osa.db") as db:
            db.executescript("drop trigger chat_fts_upd; drop trigger chat_fts_del; drop trigger chat_fts_ins; drop table chat_fts; drop table chat_fts_dirty;"
                             "delete from settings where key='chat_fts_upto';")
            now = time.time()
            db.executemany("insert into messages(ts, role, content, meta, chat_id, bot_id) values(?,?,?,?,?,?)",
                           [(now + i, "user", f"第{i}条旧消息" + ("：去年的年终总结写在共享盘" if i == 1500 else ""), "{}", bot["chat_id"], None)
                            for i in range(2000)])
        s.proc = subprocess.Popen(s._cmd, cwd=ROOT, env=s._env, stdout=s.log, stderr=subprocess.STDOUT)
        t0 = time.time()
        s._wait_up()
        assert time.time() - t0 < 10
        hit = until(lambda: everything(s, "年终总结")["messages"], timeout=30, what="老消息建进索引")
        assert "共享盘" in hit[0]["snippet"]
        until(lambda: everything(s, "旧消息")["pending"] == 0, timeout=30, what="建完")
    finally:
        s.stop()
