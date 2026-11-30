"""带图的请求报 400：去掉图片再试一次，整段回复收完了才记成“这个模型不能看图”。

记下来以后不会自己恢复，要在设置里重新点“测试”，所以别的原因报的 400 不能算在图片头上。
"""
import json

import pytest

from conftest import idle, until
from test_dm_files import images, seeing, upload  # noqa: F401  seeing：每项测试前都测成能看图


def ask(srv, ws, bot: dict, text: str, pic: dict):
    ws.say(bot["chat_id"], text, attachments=[pic])


def sees_next(srv, fake, ws, bot: dict, pic: dict) -> bool:
    """再发一张图，看请求里有没有带上。"""
    fake.script(f"router:{bot['name']}", "第二轮好了")
    ask(srv, ws, bot, "再看一次", pic)
    until(lambda: srv.find(bot["chat_id"], role="assistant", text="第二轮好了"), what="第二轮回复")
    idle(srv)
    return bool(images(fake.bodies("router", bot["name"])[-1]))


def test_remembers_when_retry_without_images_works(srv, fake, ws):
    bot, pic = srv.make_bot("Blind"), upload(srv, 60, "a.png")
    fake.script("router:Blind", "没看到图")
    fake.fail_now(400)
    ask(srv, ws, bot, "看一下", pic)
    until(lambda: srv.find(bot["chat_id"], role="assistant", text="没看到图"), what="去掉图片后的回复")
    idle(srv)
    assert images(fake.bodies("router", "Blind")[0]) == []
    assert not sees_next(srv, fake, ws, bot, pic)


def test_keeps_vision_when_retry_also_fails(srv, fake, ws):
    """去掉图片还是 400：问题不在图片上。"""
    bot, pic = srv.make_bot("Seer"), upload(srv, 70, "b.png")
    fake.fail_now(400, 400)
    ask(srv, ws, bot, "看一下", pic)
    until(lambda: not fake.failures_now and [e for e in ws.of("error") if e.get("chat_id") == bot["chat_id"]], what="报错")
    idle(srv)
    assert sees_next(srv, fake, ws, bot, pic)


@pytest.mark.parametrize("partial", ["", "说到一"])
def test_keeps_vision_when_retry_breaks_midway(srv, fake, ws, partial):
    """去掉图片后开始回复了，但没说完就报错：也不算成功。"""
    bot, pic = srv.make_bot("Cut" + str(len(partial))), upload(srv, 80 + len(partial), "c.png")
    events = [{"choices": [{"index": 0, "delta": {"content": partial}}]}] if partial else []
    events.append({"error": {"message": "bad request (fake)"}})
    fake.script(f"router:{bot['name']}", "".join(f"data: {json.dumps(e)}\n\n" for e in events).encode())
    fake.fail_now(400)
    ask(srv, ws, bot, "看一下", pic)
    until(lambda: [e for e in ws.of("error") if e.get("chat_id") == bot["chat_id"]], what="报错")
    idle(srv)
    assert sees_next(srv, fake, ws, bot, pic)
