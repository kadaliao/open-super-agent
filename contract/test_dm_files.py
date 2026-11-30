"""Bot 私信时带上图片：收信的 Bot 看得到图，不用再派任务去识图（issue #10）。"""
import struct
import zlib

import pytest

from conftest import idle, until
from fakellm_http import Call


def png(r: int) -> bytes:
    """颜色不同的小图：图片按内容存，内容一样会算成同一张。"""
    raw = b"".join(b"\x00" + bytes([r, 30, 30]) * 4 for _ in range(4))

    def chunk(t, data):
        return struct.pack(">I", len(data)) + t + data + struct.pack(">I", zlib.crc32(t + data) & 0xFFFFFFFF)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", 4, 4, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw)) + chunk(b"IEND", b""))


@pytest.fixture(autouse=True)
def seeing(srv, fake):
    fake.script("other", "红色")   # 设置里点“测试”，测出来能看图
    assert srv.post("/api/models/test", {"provider": "fake", "model": "fake-model"})["vision"] == "yes"


def upload(srv, r: int, name: str) -> dict:
    m = srv.http.put("/api/media", params={"name": name}, content=png(r)).json()
    return {"name": name, "path": f"uploads/{name}", "media": m["id"]}


def stored(srv, chat_id: int) -> list[dict]:
    """用户消息里存下来的附件：路径已经补成工作文件夹里的完整路径。"""
    return next(m for m in srv.find(chat_id, role="user") if m["meta"].get("attachments"))["meta"]["attachments"]


def images(body: dict) -> list[str]:
    return [p["image_url"]["url"] for m in body["messages"] if isinstance(m["content"], list)
            for p in m["content"] if p["type"] == "image_url"]


def letter(body: dict) -> dict:
    """请求里别的 Bot 私信来的那条消息。"""
    return next(m for m in body["messages"] if m["role"] == "user" and "私信了你，不是用户说的话" in str(m["content"]))


def test_dm_carries_mentioned_images(srv, fake, ws):
    nexus, doc = srv.make_bot("Nexus"), srv.make_bot("DocKeeper")
    a, b, other = upload(srv, 10, "image_a1.png"), upload(srv, 20, "image_b2.png"), upload(srv, 30, "image_c3.png")
    fake.script("router:Nexus", "收到三张图")
    fake.script("router:DocKeeper", "图片里写着：你好")

    ws.say(nexus["chat_id"], "看一下", attachments=[a, b, other])
    until(lambda: srv.find(nexus["chat_id"], role="assistant", text="收到三张图"), what="Nexus 看到图")
    paths = [x["path"] for x in stored(srv, nexus["chat_id"])][:2]
    fake.script("router:Nexus", Call("message_bot", {
        "to": "DocKeeper", "text": f"请把这两张图片里的文字整理成文档。图片路径：{paths}"}), "交给 DocKeeper 了", "整理好了")
    ws.say(nexus["chat_id"], "帮我把上面前两张图片让 DocKeeper 整理一下")
    until(lambda: srv.find(nexus["chat_id"], role="assistant", text="整理好了"), what="Nexus 转告回信")
    idle(srv)

    got = srv.find(doc["chat_id"], kind="dm")[0]
    assert [x["media"] for x in got["meta"]["attachments"]] == [a["media"], b["media"]]   # 没提到的第三张不带
    body = fake.bodies("router", "DocKeeper")[0]
    parts = letter(body)["content"]
    assert paths[0] in parts[0]["text"] and len(images(body)) == 2   # 图就附在私信那条消息里
    assert [p["type"] for p in parts][:3] == ["text", "image_url", "image_url"]
    assert "别的 Bot 私信里带来的" in body["messages"][0]["content"]
    # 发信的对话里图片本来就在，不重复附一遍
    assert "attachments" not in srv.find(nexus["chat_id"], kind="dm")[0]["meta"]


def test_dm_passes_images_on(srv, fake, ws):
    """收到图的 Bot 再转给下一个 Bot，图还在；只写编号（没有路径的图片）也行。"""
    first, second, third = srv.make_bot("First"), srv.make_bot("Second"), srv.make_bot("Third")
    pic = {k: v for k, v in upload(srv, 40, "chat.png").items() if k != "path"}
    fake.script("router:First", Call("message_bot", {"to": "Second", "text": f"看看 {pic['media']}"}), "转了", "好了")
    fake.script("router:Second", Call("message_bot", {"to": "Third", "text": f"你来看 {pic['media']}"}), "再转", "Third 看过了")
    fake.script("router:Third", "是一块红色")

    ws.say(first["chat_id"], "让 Second 看看", attachments=[pic])
    until(lambda: srv.find(first["chat_id"], role="assistant", text="好了"), what="一路回到 First")
    idle(srv)
    assert len(images(fake.bodies("router", "Second")[0])) == 1
    assert len(images(fake.bodies("router", "Third")[0])) == 1


def test_dm_only_carries_what_sender_can_see(srv, fake, ws):
    """别的对话里的图片，哪怕路径、编号写对了也不带。"""
    owner, sender, to = srv.make_bot("Owner"), srv.make_bot("Sender"), srv.make_bot("Receiver")
    secret = upload(srv, 50, "secret.png")
    fake.script("router:Owner", "看到了")
    ws.say(owner["chat_id"], "只给你看", attachments=[secret])
    until(lambda: srv.find(owner["chat_id"], role="assistant", text="看到了"), what="Owner 回复")

    path = stored(srv, owner["chat_id"])[0]["path"]
    fake.script("router:Sender", Call("message_bot", {"to": "Receiver", "text": f"看 {path} {secret['media']}"}),
                "发了", "收到回信")
    fake.script("router:Receiver", "没有图")
    ws.say(sender["chat_id"], "发给 Receiver")
    until(lambda: srv.find(sender["chat_id"], role="assistant", text="收到回信"), what="Sender 收到回信")
    idle(srv)
    assert "attachments" not in srv.find(to["chat_id"], kind="dm")[0]["meta"]
    assert images(fake.bodies("router", "Receiver")[0]) == []
