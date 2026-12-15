"""网络代理。

代理：测试自己起假代理（HTTP CONNECT / 普通转发、SOCKS5，都能要用户名密码），*.test 的主机由假代理连到 127.0.0.1；
本机和局域网始终直连，所以要走代理的请求都发给 *.test。不依赖、也不碰机器上真的代理。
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
        for m, path, body in [("put", "/api/proxy", {"mode": "off"}), ("post", "/api/proxy/test", {}), ("get", "/api/proxy/detect", None)]:
            r = getattr(s.http, m)(path, **({"json": body} if body is not None else {}))
            assert r.status_code == 403, (path, r.text)
    finally:
        s.stop()
