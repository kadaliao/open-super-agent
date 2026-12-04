"""Open Artifact（见 docs/plans/open-artifact.md）：应用市场里加上以后，服务起 `open-artifact harness --stdio` 接 daemon；
每个 Bot 一个会话，Worker 用 open-artifact__ 开头的工具做作品，太长的结果分段读；页面上发给 Bot 的消息叫醒做它的那个 Bot。

只在桌面 App 里有（服务器上是连站点的 open-artifact-site，见 test_apps.py），所以这里的服务带着 OSA_DESKTOP=1。
要有 open-artifact 程序：OSA_ARTIFACT_BIN（可以是 scripts/open-artifact.mjs），或者 PATH 上的（npm i -g @open-artifact/cli）。
每个测试服务的 daemon 放在它自己的临时目录里（OPEN_ARTIFACT_HOME），测完停掉。"""
import json
import os
import re
import shutil
import subprocess
import tempfile
from pathlib import Path

import httpx
import pytest

from conftest import Server, Socket, until
from fakellm_http import Call

BIN = os.environ.get("OSA_ARTIFACT_BIN") or shutil.which("open-artifact")
pytestmark = [pytest.mark.skipif(not BIN, reason="没有 open-artifact 程序")]
APP = "open-artifact"


def cli(home: Path, *args):
    cmd = ["node", BIN] if BIN.endswith((".mjs", ".js")) else [BIN]
    env = {**os.environ, "OPEN_ARTIFACT_HOME": str(home)}
    return subprocess.run(cmd + list(args), env=env, capture_output=True, text=True, timeout=60)


@pytest.fixture(scope="module")
def asrv(llm):
    tmp = Path(tempfile.mkdtemp(prefix="osa-oa-"))
    env = {"OSA_ARTIFACT_BIN": BIN or "", "OSA_DESKTOP": "1", "OPEN_ARTIFACT_HOME": str(tmp / "home"),
           "OPEN_ARTIFACT_HOME_WORKSPACE": str(tmp / "works"), "OPEN_ARTIFACT_RUNTIME_UPDATE": "off"}
    s = Server(llm, env=env)
    s.oa_home, s.oa_works = tmp / "home", tmp / "works"
    r = s.http.post(f"/api/market/{APP}", json={}, timeout=180)
    assert r.status_code == 200, r.text
    yield s
    s.stop()
    cli(s.oa_home, "daemon", "stop")
    shutil.rmtree(tmp, ignore_errors=True)


@pytest.fixture
def aws(asrv):
    s = Socket(asrv)
    yield s
    s.close()


def daemon(srv):
    d = json.loads((srv.oa_home / "daemon.json").read_text())
    return httpx.Client(base_url=f"http://127.0.0.1:{d['port']}", headers={"Authorization": f"Bearer {d['token']}"}, trust_env=False)


def tool_results(body) -> list[str]:
    return [m["content"] for m in body["messages"] if m["role"] == "tool"]


def test_market_app_connects_with_three_tools(asrv):
    apps = {a["name"]: a for a in asrv.get("/api/apps")["apps"]}
    a = apps[APP]
    assert a["type"] == "builtin" and a["connected"] and a["state"] == "connected"
    assert a["tools"] == ["Artifact", "ArtifactComments", "ArtifactData"]
    cat = {c["id"]: c for c in asrv.get("/api/apps")["catalog"]}
    assert cat[APP]["recommended"] is True and cat[APP]["remote"] is False and cat[APP]["kind"] == "none"
    # 桌面 App 里只有内置连接这一个，连站点的那个是服务器上用的
    assert "open-artifact-site" not in cat
    assert (asrv.oa_home / "daemon.json").exists()


def test_worker_makes_an_artifact_and_reads_long_results_in_parts(asrv, fake, aws):
    b = asrv.make_bot("Maker")
    fake.script("router:Maker", Call("dispatch", {"goal": "做一个小页面"}), "派了")
    seen = {}

    def write(body):
        first = tool_results(body)[-1]
        seen["first"] = first
        seen["url"] = re.search(r'"url":\s*"(open-artifact://artifact/[^"]+)"', first)[1]
        seen["root"] = re.search(r'"root":\s*"([^"]+)"', first)[1]
        return Call(f"{APP}__Artifact", {"action": "publish", "url": seen["url"], "files": {"index.html": "<!doctype html><title>你好</title><h1>你好</h1>"}})

    fake.script(
        "worker",
        Call(f"{APP}__Artifact", {"action": "publish", "type_url": "open-artifact://type/docs", "title": "长说明", "open": "never"}),
        Call(f"{APP}__Artifact", {"action": "more", "part": 2}),
        Call(f"{APP}__Artifact", {"action": "publish", "type_url": "open-artifact://type/page", "title": "小页面", "open": "never"}),
        write,
        "做好了",
    )
    aws.say(b["chat_id"], "做个页面")
    tasks = until(lambda: [t for t in asrv.get("/api/tasks", params={"bot_id": b["id"]}) if t["status"] not in ("running", "queued")],
                  timeout=60, what="任务做完")
    assert tasks[0]["status"] == "done", tasks
    bodies = fake.bodies("worker")
    system = bodies[0]["messages"][0]["content"]
    assert "<open_artifact>" in system and f"{APP}__Artifact" in system and "一律改用" in system
    tools = {t["function"]["name"]: t["function"] for t in bodies[0]["tools"]}
    acts = tools[f"{APP}__ArtifactComments"]["parameters"]["properties"]["action"]["enum"]
    assert "wait" not in acts and "more" in acts
    out = [tool_results(x) for x in bodies]
    created = out[1][-1]
    assert "分成了" in created and 'action: "more", part: 2' in created and len(created) < 8000
    assert "第 2 段" in out[2][-1]
    written = out[4][-1]
    assert "工具报错" not in written, written
    assert (Path(seen["root"]) / "index.html").read_text() == "<!doctype html><title>你好</title><h1>你好</h1>"
    assert str(asrv.oa_works) in seen["root"]
    # 对话里只给评论工具
    rtools = {t["function"]["name"] for t in fake.bodies("router", "Maker")[0]["tools"]}
    assert f"{APP}__ArtifactComments" in rtools and f"{APP}__Artifact" not in rtools
    seen["bot"] = b
    test_worker_makes_an_artifact_and_reads_long_results_in_parts.seen = seen


def test_page_request_wakes_the_bot_that_made_it(asrv, fake):
    seen = getattr(test_worker_makes_an_artifact_and_reads_long_results_in_parts, "seen", None)
    if not seen:
        pytest.skip("上一个测试没做出作品")
    b = seen["bot"]
    fake.script("router:Maker", "收到，标题改好了")
    aid = seen["url"].rsplit("/", 1)[1]
    r = daemon(asrv).post("/api/open-artifact.artifacts.ask", json={"id": aid, "text": "把标题改成再见"})
    assert r.status_code == 200, r.text
    until(lambda: asrv.find(b["chat_id"], role="task", text="[作品消息]《你好》"), timeout=20, what="私聊里的消息")
    sent = str(until(lambda: [x for x in fake.bodies("router", "Maker") if "Open Artifact 作品的页面上" in str(x["messages"])],
                     timeout=20, what="叫醒")[-1]["messages"])
    assert "把标题改成再见" in sent and f"{APP}__ArtifactComments" in sent
    until(lambda: asrv.find(b["chat_id"], role="assistant", text="收到，标题改好了"), what="回复")


def test_renamed_and_deleted_bots_follow(asrv):
    b = asrv.make_bot("Temp")
    d = daemon(asrv)

    def sessions():
        r = d.get("/api/open-artifact.harnesses").json()
        return {s.get("session"): s for h in r.get("harnesses", []) for s in h.get("sessions", [])} if isinstance(r, dict) else {}
    until(lambda: f"bot-{b['id']}" in sessions(), what="挂上会话")
    asrv.http.patch(f"/api/bots/{b['id']}", json={"name": "Renamed"})
    until(lambda: sessions().get(f"bot-{b['id']}", {}).get("title") == "Renamed", what="改名")
    asrv.http.delete(f"/api/bots/{b['id']}")
    until(lambda: f"bot-{b['id']}" not in sessions(), what="摘掉会话")


def test_disable_and_enable(asrv):
    assert asrv.http.post(f"/api/apps/{APP}/disable").status_code == 200
    until(lambda: not {a["name"]: a for a in asrv.get("/api/apps")["apps"]}[APP]["connected"], what="停用")
    assert asrv.http.post(f"/api/apps/{APP}/enable", timeout=180).status_code == 200
    until(lambda: {a["name"]: a for a in asrv.get("/api/apps")["apps"]}[APP]["connected"], timeout=60, what="重新连上")


def bridges(srv) -> list[int]:
    """服务起的桥进程。Linux 直接读 /proc（测试镜像里没有 pgrep），macOS 用 pgrep"""
    want = "harness --stdio --harness osa"
    if not os.path.isdir("/proc"):
        out = subprocess.run(["pgrep", "-P", str(srv.proc.pid), "-f", want], capture_output=True, text=True).stdout
        return [int(x) for x in out.split()]
    found = []
    for d in os.listdir("/proc"):
        if not d.isdigit():
            continue
        try:
            ppid = int(Path(f"/proc/{d}/stat").read_text().rsplit(")", 1)[1].split()[1])
            cmd = Path(f"/proc/{d}/cmdline").read_bytes().replace(b"\0", b" ").decode(errors="replace")
        except (OSError, IndexError, ValueError):
            continue   # 进程刚好退了
        if ppid == srv.proc.pid and want in cmd:
            found.append(int(d))
    return found


def test_bridge_that_dies_comes_back(asrv):
    old = until(lambda: bridges(asrv), what="桥的进程")
    for pid in old:
        os.kill(pid, 9)
    new = until(lambda: [p for p in bridges(asrv) if p not in old], timeout=30, what="桥重新起来")
    assert new
    until(lambda: {a["name"]: a for a in asrv.get("/api/apps")["apps"]}[APP]["connected"], timeout=30, what="重新连上")
    d = daemon(asrv)
    until(lambda: any(s.get("session", "").startswith("bot-") for h in d.get("/api/open-artifact.harnesses").json().get("harnesses", [])
                      for s in h.get("sessions", [])), what="会话重新挂上")
