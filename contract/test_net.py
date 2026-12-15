"""网络代理和对外通知（出站 webhook）。

代理：测试自己起假代理（HTTP CONNECT / 普通转发、SOCKS5，都能要用户名密码），*.test 的主机由假代理连到 127.0.0.1；
本机和局域网始终直连，所以要走代理的请求都发给 *.test。不依赖、也不碰机器上真的代理。
对外通知：一个假的接收方记下收到的请求，按排好的状态码回。
"""
import base64
import hashlib
import hmac
import json
import socket
import sqlite3
import subprocess
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

import pytest

from conftest import ROOT, Server, Socket, until
from fakellm_http import Call


def _host(h: str) -> str:
    return "127.0.0.1" if h.endswith(".test") else h


def _recv(c: socket.socket, n: int) -> bytes:
    b = b""
    while len(b) < n:
        d = c.recv(n - len(b))
        if not d:
            raise ConnectionError("closed")
        b += d
    return b


def _pipe(a: socket.socket, b: socket.socket):
    def one(x, y):
        try:
            while d := x.recv(65536):
                y.sendall(d)
        except OSError:
            pass
        for s in (x, y):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
    threading.Thread(target=one, args=(a, b), daemon=True).start()
    threading.Thread(target=one, args=(b, a), daemon=True).start()


class FakeProxy:
    """kind：http（CONNECT 和 GET http://… 都认）或 socks5；auth=(用户名, 密码) 时要验。seen 记下每次要连的目标"""

    def __init__(self, kind: str = "http", auth: tuple[str, str] | None = None):
        self.kind, self.auth = kind, auth
        self.seen: list[tuple[str, str]] = []
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen(50)
        self.port = self.sock.getsockname()[1]
        self.url = f"{'http' if kind == 'http' else 'socks5h'}://127.0.0.1:{self.port}"
        threading.Thread(target=self._loop, daemon=True).start()

    def hosts(self) -> list[str]:
        return [t.rsplit(":", 1)[0] for _, t in self.seen]

    def _loop(self):
        while True:
            c, _ = self.sock.accept()
            threading.Thread(target=self._one, args=(c,), daemon=True).start()

    def _one(self, c):
        try:
            (self._http if self.kind == "http" else self._socks)(c)
        except (OSError, ConnectionError, ValueError):
            c.close()

    def _http(self, c):
        buf = b""
        while b"\r\n\r\n" not in buf:
            d = c.recv(4096)
            if not d:
                return c.close()
            buf += d
        head, rest = buf.split(b"\r\n\r\n", 1)
        lines = head.decode("latin1").split("\r\n")
        method, target, ver = lines[0].split(" ", 2)
        hs = {k.strip().lower(): v.strip() for k, v in (x.split(":", 1) for x in lines[1:] if ":" in x)}
        if self.auth and hs.get("proxy-authorization") != "Basic " + base64.b64encode(":".join(self.auth).encode()).decode():
            c.sendall(b'HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm="t"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n')
            return c.close()
        if method == "CONNECT":
            host, port = target.rsplit(":", 1)
            self.seen.append(("CONNECT", target))
            try:
                up = socket.create_connection((_host(host.strip("[]")), int(port)), 5)
            except OSError:
                c.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                return c.close()
            c.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
            if rest:
                up.sendall(rest)
            return _pipe(c, up)
        u = urlsplit(target)
        self.seen.append((method, f"{u.hostname}:{u.port or 80}"))
        up = socket.create_connection((_host(u.hostname), u.port or 80), 5)
        keep = [x for x in lines[1:] if not x.lower().startswith(("proxy-", "connection"))]
        path = (u.path or "/") + (f"?{u.query}" if u.query else "")
        up.sendall("\r\n".join([f"{method} {path} {ver}", *keep, "Connection: close", "", ""]).encode("latin1") + rest)
        _pipe(c, up)

    def _socks(self, c):
        ver = _recv(c, 1)[0]
        if ver != 5:   # 和真的 SOCKS5 服务一样：不是 SOCKS5 的话直接断开
            return c.close()
        methods = _recv(c, _recv(c, 1)[0])
        if self.auth:
            if 2 not in methods:
                c.sendall(b"\x05\xff")
                return c.close()
            c.sendall(b"\x05\x02")
            _, ul = _recv(c, 2)
            user = _recv(c, ul).decode()
            pw = _recv(c, _recv(c, 1)[0]).decode()
            if (user, pw) != self.auth:
                c.sendall(b"\x01\x01")
                return c.close()
            c.sendall(b"\x01\x00")
        else:
            c.sendall(b"\x05\x00")
        _, _, _, atyp = _recv(c, 4)
        if atyp == 3:
            host = _recv(c, _recv(c, 1)[0]).decode()
        elif atyp == 1:
            host = socket.inet_ntoa(_recv(c, 4))
        else:
            host = socket.inet_ntop(socket.AF_INET6, _recv(c, 16))
        port = int.from_bytes(_recv(c, 2), "big")
        self.seen.append(("SOCKS", f"{host}:{port}"))
        try:
            up = socket.create_connection((_host(host), port), 5)
        except OSError:
            c.sendall(b"\x05\x05\x00\x01" + b"\x00" * 6)
            return c.close()
        c.sendall(b"\x05\x00\x00\x01" + b"\x00" * 6)
        _pipe(c, up)


class Site:
    """假的网站 / 对外通知的接收方：记下收到的请求，按 codes 里排好的状态码回（排完了回 200）"""

    def __init__(self):
        self.got: list[dict] = []
        self.codes: list[int] = []
        self.lock = threading.Lock()
        site = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def _reply(self):
                body = self.rfile.read(int(self.headers.get("content-length") or 0))
                with site.lock:
                    site.got.append({"method": self.command, "path": self.path, "headers": {k.lower(): v for k, v in self.headers.items()},
                                     "body": body})
                    code = site.codes.pop(0) if site.codes else 200
                out = b"hello"
                self.send_response(code)
                if code == 429:
                    self.send_header("retry-after", "120")
                self.send_header("content-length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

            do_GET = do_POST = _reply

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.port = self.httpd.server_address[1]
        self.url = f"http://127.0.0.1:{self.port}"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def posts(self, event: str | None = None) -> list[dict]:
        with self.lock:
            return [g for g in self.got if g["method"] == "POST" and (event is None or g["headers"].get("x-osa-event") == event)]


def _closed_port() -> int:
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


# ---------- 网络代理 ----------

@pytest.fixture(scope="module")
def net(llm):
    """服务的环境变量里设了 HTTP_PROXY（跟随系统），模型服务的地址是 llm.test：要经代理才连得上"""
    hp = FakeProxy("http", auth=None)
    ap = FakeProxy("http", auth=("alice", "s3cret"))
    sp = FakeProxy("socks5", auth=("bob", "pa:ss"))
    site = Site()
    llm_port = urlsplit(llm.url).port
    closed = _closed_port()
    s = Server(llm, env={"HTTP_PROXY": hp.url, "HTTPS_PROXY": hp.url, "NO_PROXY": "", "no_proxy": ""},
               config={"providers": {"fake": {"base_url": f"http://llm.test:{llm_port}/v1", "api_key_env": "FAKE_LLM_KEY"}},
                       "proxy": {"test_urls": [{"name": "国内", "url": f"http://cn.test:{site.port}/"},
                                               {"name": "国外", "url": f"http://intl.test:{site.port}/x"}],
                                 "probe_ports": [hp.port, sp.port, closed]}})
    yield s, hp, ap, sp, site
    s.stop()


def test_proxy_settings_default_save_and_secret(net):
    srv, hp, ap, sp, site = net
    p = srv.get("/api/proxy")
    # 没设过：跟随系统，和以前一样认环境变量
    assert p["mode"] == "system" and p["url"] == "" and p["has_password"] is False and p["locked"] is False
    assert p["current"]["source"] == "env" and p["current"]["http"] == hp.url and p["current"]["https"] == hp.url
    # 整条粘贴：用户名密码拆出来，密码进保险库，接口里不回显
    r = srv.http.put("/api/proxy", json={"mode": "manual", "url": f"http://alice:s3cret@127.0.0.1:{ap.port}", "bypass": "intra.example\n10.8.0.0/16"})
    assert r.status_code == 200 and "s3cret" not in r.text
    p = r.json()
    assert p["mode"] == "manual" and p["url"] == f"http://127.0.0.1:{ap.port}" and p["username"] == "alice" and p["has_password"] is True
    assert p["bypass"] == ["intra.example", "10.8.0.0/16"] and p["current"]["source"] == "manual"
    assert p["current"]["http"] == f"http://alice@127.0.0.1:{ap.port}"
    assert "s3cret" not in srv.http.get("/api/proxy").text
    assert "net_proxy_password" in [v["name"] for v in srv.get("/api/vault")]
    assert "s3cret" not in srv.http.get("/api/vault").text
    # 只改模式：地址、密码留着
    p = srv.put("/api/proxy", {"mode": "system"})
    assert p["mode"] == "system" and p["url"] == f"http://127.0.0.1:{ap.port}" and p["has_password"] is True
    assert p["current"]["source"] == "env"
    for bad, why in [({"mode": "nope"}, "代理方式只能是"), ({"mode": "manual", "url": ""}, "要填代理地址"),
                     ({"mode": "manual", "url": "ftp://1.2.3.4:21"}, "代理地址看不懂")]:
        r = srv.http.put("/api/proxy", json=bad)
        assert r.status_code == 400 and why in r.json()["detail"], r.text


def test_proxy_test_reports_why(net):
    srv, hp, ap, sp, site = net
    good = srv.post("/api/proxy/test", {"mode": "manual", "url": f"http://127.0.0.1:{ap.port}", "username": "alice", "password": "s3cret"})
    assert [(r["name"], r["ok"], r["proxy"]) for r in good["results"]] == [("国内", True, True), ("国外", True, True)]
    assert "cn.test" in ap.hosts() and "intl.test" in ap.hosts()
    bad = srv.post("/api/proxy/test", {"mode": "manual", "url": f"http://alice:wrong@127.0.0.1:{ap.port}"})["results"][0]
    assert bad["ok"] is False and "用户名和密码" in bad["error"]
    off = srv.post("/api/proxy/test", {"mode": "manual", "url": f"http://127.0.0.1:{_closed_port()}"})["results"][0]
    assert off["ok"] is False and "连不上代理" in off["error"]
    kind = srv.post("/api/proxy/test", {"mode": "manual", "url": f"http://127.0.0.1:{sp.port}"})["results"][0]
    assert kind["ok"] is False and "类型不对" in kind["error"], kind
    socks = srv.post("/api/proxy/test", {"mode": "manual", "url": f"socks5h://bob:pa%3Ass@127.0.0.1:{sp.port}"})["results"]
    assert all(r["ok"] for r in socks), socks
    # socks5://（不带 h）：域名在本机解析，*.test 本机解析不了
    local = srv.post("/api/proxy/test", {"mode": "manual", "url": f"socks5://bob:pa%3Ass@127.0.0.1:{sp.port}"})["results"][0]
    assert local["ok"] is False and local["proxy"] is True, local
    assert "cn.test" in sp.hosts()
    nope = srv.post("/api/proxy/test", {"mode": "manual", "url": f"socks5://bob:no@127.0.0.1:{sp.port}"})["results"][0]
    assert nope["ok"] is False and "用户名和密码" in nope["error"]
    # 不用代理：*.test 本机解析不了，直连不通
    direct = srv.post("/api/proxy/test", {"mode": "off"})["results"][0]
    assert direct["ok"] is False and direct["proxy"] is False
    # 测试不改设置
    assert srv.get("/api/proxy")["mode"] == "system"


def test_proxy_detect(net):
    srv, hp, ap, sp, site = net
    found = srv.get("/api/proxy/detect")["found"]
    urls = {f["url"]: f["source"] for f in found}
    assert urls[hp.url] == "环境变量 HTTPS_PROXY"
    assert f"socks5://127.0.0.1:{sp.port}" in urls and urls[f"socks5://127.0.0.1:{sp.port}"] == f"本机 {sp.port} 端口"
    # 普通的 HTTP 代理端口和环境变量里的是同一个，只列一次；没开的端口不列
    assert sum(1 for f in found if f["url"] == hp.url) == 1
    assert not [u for u in urls if str(_closed_port()) in u]


def test_models_follow_proxy_without_restart(net, fake):
    srv, hp, ap, sp, site = net
    srv.put("/api/proxy", {"mode": "system"})
    b = srv.make_bot("Net")
    ws = Socket(srv)
    try:
        # 跟随系统：环境变量里的 HTTP 代理
        fake.script(f"router:{b['name']}", "经 HTTP 代理")
        ws.say(b["chat_id"], "你好")
        until(lambda: srv.find(b["chat_id"], role="assistant", text="经 HTTP 代理"), what="经环境变量里的代理回话")
        assert "llm.test" in hp.hosts()
        # 改成 SOCKS5（带密码），不重启就生效
        n = len(sp.seen)
        srv.put("/api/proxy", {"mode": "manual", "url": f"socks5h://127.0.0.1:{sp.port}", "username": "bob", "password": "pa:ss"})
        fake.script(f"router:{b['name']}", "经 SOCKS5")
        ws.say(b["chat_id"], "再来")
        until(lambda: srv.find(b["chat_id"], role="assistant", text="经 SOCKS5"), what="经 SOCKS5 回话")
        assert "llm.test" in [t.rsplit(":", 1)[0] for _, t in sp.seen[n:]]
        # 不用代理：llm.test 直连解析不了，报错
        srv.put("/api/proxy", {"mode": "off"})
        ws.say(b["chat_id"], "还在吗")
        until(lambda: [e for e in ws.of("error") if e.get("chat_id") == b["chat_id"]], timeout=60, what="直连报错")
    finally:
        ws.close()
        srv.put("/api/proxy", {"mode": "system"})


def test_fetch_checks_with_proxy(net, fake):
    """走代理时域名由代理解析：先在本机解析，内网的拦；本机解析不了的也拦（说不清它是什么）"""
    srv, hp, ap, sp, site = net
    srv.put("/api/proxy", {"mode": "manual", "url": hp.url})
    try:
        b = srv.make_bot("Fetcher")
        fake.script("worker", Call("fetch_url", {"url": f"{site.url}/secret"}),
                    Call("fetch_url", {"url": f"http://nowhere.test:{site.port}/"}), "看完了")
        n = len(site.got)
        need = srv.post("/api/needs", {"title": "看看这两个网址", "assignee_bot_id": b["id"], "start": True})
        until(lambda: srv.get(f"/api/needs/{need['id']}")["column"] == "done", timeout=30, what="任务做完")
        results = [m["content"] for body in fake.bodies("worker") for m in body["messages"] if m["role"] == "tool"]
        assert any("本机或内网地址" in r for r in results), results
        assert any("解析不了 nowhere.test" in r for r in results), results
        assert len(site.got) == n   # 两个都没真的去抓
        assert "nowhere.test" not in hp.hosts()
    finally:
        srv.put("/api/proxy", {"mode": "system"})


def test_chat_app_http_and_websocket_through_proxy(llm):
    """钉钉：开放平台的 HTTP 接口和 Stream 长连接都经代理（设置里手动填的）"""
    from websockets.sync.server import serve
    proxy = FakeProxy("http")
    conns = []
    wsd = serve(lambda c: (conns.append(c), [None for _ in c]), "127.0.0.1", 0)
    ws_port = wsd.socket.getsockname()[1]
    threading.Thread(target=wsd.serve_forever, daemon=True).start()

    class H(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *a):
            pass

        def do_POST(self):
            self.rfile.read(int(self.headers.get("content-length") or 0))
            path = self.path.split("?")[0]
            d = {"accessToken": "dt", "expireIn": 7200} if path == "/v1.0/oauth2/accessToken" else \
                {"endpoint": f"ws://dd-ws.test:{ws_port}/", "ticket": "tk"} if path == "/v1.0/gateway/connections/open" else {}
            body = json.dumps(d).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    api = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=api.serve_forever, daemon=True).start()
    s = Server(llm, env={"OSA_DINGTALK_API": f"http://dd.test:{api.server_address[1]}"})
    try:
        s.put("/api/proxy", {"mode": "manual", "url": proxy.url})
        b = s.make_bot("Ding")
        s.post("/api/channels", {"kind": "dingtalk", "fields": {"app_key": "k", "app_secret": "sec", "name": "钉钉"}, "chat_id": b["chat_id"]})
        until(lambda: conns, timeout=20, what="长连接经代理连上")
        assert "dd.test" in proxy.hosts() and f"dd-ws.test:{ws_port}" in [t for _, t in proxy.seen]
    finally:
        s.stop()
        wsd.shutdown()
        api.shutdown()


def test_proxy_locked_in_demo(llm):
    s = Server(llm, config={"security": {"demo": True}})
    try:
        assert s.get("/api/proxy")["locked"] is True
        for m, path, body in [("put", "/api/proxy", {"mode": "off"}), ("post", "/api/proxy/test", {}), ("get", "/api/proxy/detect", None),
                              ("post", "/api/outhooks", {"url": "https://example.com/x"})]:
            r = getattr(s.http, m)(path, **({"json": body} if body is not None else {}))
            assert r.status_code == 403, (path, r.text)
    finally:
        s.stop()


# ---------- 对外通知 ----------

@pytest.fixture(scope="module")
def hooks(llm):
    site = Site()
    s = Server(llm)
    yield s, site
    s.stop()


def _verify(secret: str, req: dict) -> dict:
    t, v1 = (x.split("=", 1)[1] for x in req["headers"]["x-osa-signature-256"].split(","))
    want = hmac.new(secret.encode(), f"{t}.".encode() + req["body"], hashlib.sha256).hexdigest()
    assert hmac.compare_digest(want, v1), "签名不对"
    assert abs(time.time() - int(t)) < 60
    body = json.loads(req["body"])
    assert req["headers"]["x-osa-delivery"] == body["id"] and req["headers"]["x-osa-event"] == body["event"]
    assert set(body) == {"id", "event", "time", "data"}
    return body


def _hook(srv, site, **kw) -> tuple[dict, str]:
    r = srv.post("/api/outhooks", {"url": f"{site.url}/in", "private": True, **kw})
    return r["hook"], r["secret"]


def _deliveries(srv, hid):
    return srv.get(f"/api/outhooks/{hid}/deliveries")["deliveries"]


def test_outhook_address_checks_and_secret(hooks):
    srv, site = hooks
    r = srv.http.post("/api/outhooks", json={"url": f"{site.url}/in"})
    assert r.status_code == 400 and "本机或内网地址" in r.json()["detail"] and "允许内网地址" in r.json()["detail"]
    for bad, why in [({"url": "ftp://x.com/a"}, "http:// 或 https://"), ({"url": f"{site.url}/in", "private": True, "events": ["nope"]}, "不认识的事件"),
                     ({"url": f"{site.url}/in", "private": True, "events": []}, "至少选一种事件")]:
        r = srv.http.post("/api/outhooks", json=bad)
        assert r.status_code == 400 and why in r.json()["detail"], r.text
    h, secret = _hook(srv, site, name="本机接收")
    assert secret.startswith("whsec_") and h["private"] is True and h["enabled"] is True and h["name"] == "本机接收"
    assert set(h["events"]) == {"task.done", "task.failed", "approval.pending", "approval.resolved", "routine.finished", "card.done"}
    lst = srv.http.get("/api/outhooks")
    assert secret not in lst.text and f"outhook_{h['id']}" in [v["name"] for v in srv.get("/api/vault")]
    # 改成不许内网：地址检查又生效
    r = srv.http.put(f"/api/outhooks/{h['id']}", json={"private": False})
    assert r.status_code == 400 and "本机或内网地址" in r.json()["detail"]
    srv.delete(f"/api/outhooks/{h['id']}")
    assert f"outhook_{h['id']}" not in [v["name"] for v in srv.get("/api/vault")]


def test_outhook_test_delivery_signed(hooks):
    srv, site = hooks
    h, secret = _hook(srv, site, name="签名")
    n = len(site.posts("ping"))
    d = srv.post(f"/api/outhooks/{h['id']}/test")["delivery"]
    assert d["status"] == "ok" and d["code"] == 200 and d["attempts"] == 1
    req = site.posts("ping")[n]
    body = _verify(secret, req)
    assert body["event"] == "ping" and body["id"] == d["id"] and body["data"]["hook"]["id"] == h["id"]
    assert req["headers"]["content-type"] == "application/json"
    # 测试失败：不自动重试，原因写清楚
    site.codes = [500]
    d = srv.post(f"/api/outhooks/{h['id']}/test")["delivery"]
    assert d["status"] == "failed" and d["code"] == 500 and d["error"] == "HTTP 500"
    assert srv.get("/api/outhooks")["hooks"][-1]["last"]["status"] == "failed"
    srv.delete(f"/api/outhooks/{h['id']}")


def test_outhook_events_from_board_flow(hooks, fake):
    """确认卡片弹出 → 等你处理；点了允许 → 已处理；任务做完 → task.done；卡完成 → card.done。内容里没有确认卡片的参数"""
    srv, site = hooks
    until(lambda: any(a["name"] == "demo" and a.get("state") == "connected" for a in srv.get("/api/apps")["apps"]), timeout=30, what="假应用连上")
    h, secret = _hook(srv, site, name="全部")
    only, _ = _hook(srv, site, name="只要失败", events=["task.failed"])
    ws = Socket(srv)
    try:
        k = srv.make_bot("Noter")
        fake.script("worker", Call("demo__create_note", {"text": "机密的笔记内容"}), "记好了")
        n = srv.post("/api/needs", {"title": "记一条笔记", "assignee_bot_id": k["id"], "start": True})
        card = until(lambda: [e for e in ws.of("approval") if e.get("status") == "pending" and e["tool"] == "demo__create_note"], what="确认卡片")[0]
        pend = until(lambda: site.posts("approval.pending"), what="等你处理")
        b = _verify(secret, pend[-1])
        assert b["data"]["id"] == card["id"] and b["data"]["kind"] == "approval" and b["data"]["tool"] == "demo__create_note"
        assert b["data"]["bot"] == {"id": k["id"], "name": "Noter"}
        assert "机密的笔记内容" not in pend[-1]["body"].decode()
        ws.send({"type": "approve", "id": card["id"], "ok": True})
        res = until(lambda: site.posts("approval.resolved"), what="已处理")
        r = _verify(secret, res[-1])
        assert r["data"]["id"] == card["id"] and r["data"]["status"] == "approved" and r["data"]["kind"] == "approval"
        done = until(lambda: site.posts("task.done"), what="任务做完")
        d = _verify(secret, done[-1])
        assert d["data"]["status"] == "done" and "记好了" in d["data"]["result"] and d["data"]["bot"]["name"] == "Noter"
        cd = until(lambda: [p for p in site.posts("card.done") if json.loads(p["body"])["data"]["id"] == n["id"]], what="卡完成")
        assert _verify(secret, cd[-1])["data"]["title"] == "记一条笔记"
        ids = [json.loads(p["body"])["id"] for p in site.posts()]
        assert len(ids) == len(set(ids))
        # 只订了 task.failed 的那条什么都没收到
        assert _deliveries(srv, only["id"]) == []
        assert {x["event"] for x in _deliveries(srv, h["id"])} >= {"approval.pending", "approval.resolved", "task.done", "card.done"}
    finally:
        ws.close()
        srv.delete(f"/api/outhooks/{h['id']}")
        srv.delete(f"/api/outhooks/{only['id']}")


def test_outhook_routine_and_failed_task(hooks, fake):
    srv, site = hooks
    h, secret = _hook(srv, site, events=["routine.finished", "task.failed"])
    b = srv.make_bot("Cron")
    r = srv.post(f"/api/bots/{b['id']}/routines", {"name": "日报", "prompt": "写日报", "trigger": {"kind": "daily", "times": ["08:00"]}})
    fake.script("worker", "日报写好了")
    srv.post(f"/api/routines/{r['id']}/test")
    fin = until(lambda: site.posts("routine.finished"), timeout=30, what="定时任务跑完")
    d = _verify(secret, fin[-1])["data"]
    assert d["id"] == r["id"] and d["name"] == "日报" and d["kind"] == "schedule" and d["status"] == "done" and d["task_id"]
    assert d["bot"] == {"id": b["id"], "name": "Cron"}
    assert {x["event"] for x in _deliveries(srv, h["id"])} == {"routine.finished"}   # 没订的（task.done）不发
    # 任务失败
    fake.fail(400)
    srv.post("/api/needs", {"title": "会失败", "assignee_bot_id": b["id"], "start": True})
    f = until(lambda: site.posts("task.failed"), timeout=30, what="任务失败")
    fd = _verify(secret, f[-1])["data"]
    assert fd["status"] == "failed" and fd["bot"]["name"] == "Cron" and fd["goal"]
    srv.delete(f"/api/outhooks/{h['id']}")


def _card_done(srv, title: str):
    n = srv.post("/api/needs", {"title": title})
    srv.post(f"/api/needs/{n['id']}/done")


def test_outhook_retry_backoff_and_manual_resend(hooks):
    srv, site = hooks
    h, secret = _hook(srv, site, events=["card.done"])
    site.codes = [500]
    _card_done(srv, "会先失败一次")
    d = until(lambda: [x for x in _deliveries(srv, h["id"]) if x["status"] == "retrying"], what="排上重试")[0]
    assert d["attempts"] == 1 and d["code"] == 500 and 25 < d["next_at"] - time.time() <= 31
    first = site.posts("card.done")[-1]
    # 手动重发：同一个投递编号
    r = srv.post(f"/api/outhooks/deliveries/{d['id']}/retry")["delivery"]
    assert r["status"] == "ok" and r["id"] == d["id"]
    again = site.posts("card.done")[-1]
    assert again["headers"]["x-osa-delivery"] == first["headers"]["x-osa-delivery"] == d["id"]
    # 4xx 不重试；429 照样重试，按对方说的 Retry-After 往后推
    site.codes = [404]
    _card_done(srv, "地址不对")
    f = until(lambda: [x for x in _deliveries(srv, h["id"]) if x["code"] == 404], what="404")[0]
    assert f["status"] == "failed" and f["attempts"] == 1 and f["next_at"] is None
    site.codes = [429]
    _card_done(srv, "被限流")
    q = until(lambda: [x for x in _deliveries(srv, h["id"]) if x["code"] == 429], what="429")[0]
    assert q["status"] == "retrying" and q["next_at"] - time.time() > 100
    assert srv.http.post("/api/outhooks/deliveries/nope/retry").status_code == 404
    # 停用的不发
    srv.put(f"/api/outhooks/{h['id']}", {"enabled": False})
    n = len(_deliveries(srv, h["id"]))
    _card_done(srv, "停用了")
    time.sleep(0.5)
    assert len(_deliveries(srv, h["id"])) == n
    srv.delete(f"/api/outhooks/{h['id']}")


def test_outhook_resumes_after_restart(hooks):
    srv, site = hooks
    h, secret = _hook(srv, site, events=["card.done"])
    site.codes = [503]
    _card_done(srv, "重启后接着发")
    d = until(lambda: [x for x in _deliveries(srv, h["id"]) if x["status"] == "retrying"], what="排上重试")[0]
    srv.proc.terminate()
    srv.proc.wait(30)
    c = sqlite3.connect(srv.data / "osa.db", timeout=20)
    c.execute("update outhook_deliveries set next_at=? where id=?", (time.time(), d["id"]))
    c.commit()
    c.close()
    srv.log.close()
    srv.log = open(srv.tmp / "server.log", "a")
    srv.proc = subprocess.Popen(srv._cmd, cwd=ROOT, env=srv._env, stdout=srv.log, stderr=subprocess.STDOUT)
    srv._wait_up()
    ok = until(lambda: [x for x in _deliveries(srv, h["id"]) if x["id"] == d["id"] and x["status"] == "ok"], timeout=20, what="重启后发出去")[0]
    assert ok["attempts"] == 2
    assert [p["headers"]["x-osa-delivery"] for p in site.posts("card.done")][-2:] == [d["id"], d["id"]]
    srv.delete(f"/api/outhooks/{h['id']}")


def test_outhook_private_needs_unlocked_server(llm):
    site = Site()
    s = Server(llm, config={"security": {"local_exec": False}})
    try:
        r = s.http.post("/api/outhooks", json={"url": f"{site.url}/in", "private": True})
        assert r.status_code == 403 and "服务器锁" in r.json()["detail"]
        assert s.get("/api/outhooks")["private_ok"] is False
    finally:
        s.stop()
