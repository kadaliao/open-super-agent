"""找本机的模型服务：GET /api/providers/local 按指纹认，不靠端口猜；演示模式和服务器锁下不探。

真的本机端口上可能正跑着 Ollama、magpie，所以测试用 OSA_LOCAL_PORTS 指到假的服务上，只探这几个。
"""
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from conftest import Server

OLLAMA = {"/api/version": {"version": "0.30.1"}, "/api/tags": {"models": [{"name": "qwen3:8b"}, {"name": "llama3.3"}, {"name": "nomic-embed-text"}]}}
LMSTUDIO = {"/api/v1/models": {"models": [{"key": "google/gemma-4", "type": "llm"}]}, "/v1/models": {"data": [{"id": "google/gemma-4"}]}}
LLAMACPP = {"/v1/models": {"data": [{"id": "model.gguf", "owned_by": "llamacpp"}]}}
VLLM = {"/v1/models": {"data": [{"id": "Qwen/Qwen3-8B", "owned_by": "vllm"}, {"id": "Qwen/Qwen3-32B", "owned_by": "vllm"}]}}
MAGPIE = {"/api/hello": {"name": "magpie", "version": "1.0"},
          "/v1/models": {"data": [{"id": "codex/gpt-6", "magpie_label": "x"}, {"id": "draw", "kind": "image", "magpie_label": "y"}]}}
# 同样回 /v1/models、但不是模型服务认得出的那种（随便哪个网站）：不该认成 vLLM
OTHER = {"/v1/models": {"data": [{"id": "x", "owned_by": "someone"}]}, "/api/hello": {"name": "other"}}


def fake_server(routes: dict) -> ThreadingHTTPServer:
    class H(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_GET(self):
            body = routes.get(self.path.split("?")[0])
            raw = json.dumps(body if body is not None else {"error": "not found"}).encode()
            self.send_response(200 if body is not None else 404)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)
    httpd = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=httpd.serve_forever, daemon=True).start()
    return httpd


@pytest.fixture(scope="module")
def locals_():
    servers = {k: fake_server(v) for k, v in
               {"ollama": OLLAMA, "lmstudio": LMSTUDIO, "llamacpp": LLAMACPP, "vllm": VLLM, "magpie": MAGPIE, "other": OTHER}.items()}
    yield {k: s.server_address[1] for k, s in servers.items()}
    for s in servers.values():
        s.shutdown()


def ports_env(p: dict) -> str:
    # other 的端口按 vllm、omlx、magpie、ollama 去探：都不该认出来；一个关着的端口也不该卡住
    return ",".join([f"ollama={p['ollama']}", f"lmstudio={p['lmstudio']}", f"llamacpp={p['llamacpp']}", f"vllm={p['vllm']}",
                     f"magpie={p['magpie']}", f"vllm={p['other']}", f"omlx={p['other']}", f"magpie={p['other']}",
                     f"ollama={p['other']}", "jan=9", f"omlx={p['vllm']}"])


@pytest.fixture(scope="module")
def lsrv(llm, locals_):
    s = Server(llm, env={"OSA_LOCAL_PORTS": ports_env(locals_)})
    yield s
    s.stop()


def test_finds_by_fingerprint(lsrv, locals_):
    r = lsrv.get("/api/providers/local")
    assert r["off"] == ""
    got = {(x["id"], x["base_url"]): x for x in r["items"]}
    want = {("ollama", f"http://localhost:{locals_['ollama']}/v1"): 3,
            ("lmstudio", f"http://localhost:{locals_['lmstudio']}/v1"): 1,
            ("llamacpp", f"http://localhost:{locals_['llamacpp']}/v1"): 1,
            ("vllm", f"http://localhost:{locals_['vllm']}/v1"): 2,
            ("magpie", f"http://localhost:{locals_['magpie']}/v1"): 1}   # 画图模型不算
    assert {k: v["models"] for k, v in got.items()} == want
    o = got[("ollama", f"http://localhost:{locals_['ollama']}/v1")]
    assert o["title"] == "Ollama" and o["preset"] == "ollama" and o["sample"] == ["qwen3:8b", "llama3.3", "nomic-embed-text"]
    assert o["added"] is None


def test_add_found(lsrv, locals_):
    url = f"http://localhost:{locals_['ollama']}/v1"
    r = lsrv.post("/api/providers", {"preset": "ollama", "title": "Ollama", "base_url": url})
    p = next(x for x in r["settings"]["providers"] if x["name"] == r["name"])
    assert p["preset"] == "ollama" and p["needs_key"] is False
    item = next(x for x in lsrv.get("/api/providers/local")["items"] if x["id"] == "ollama")
    assert item["added"] == r["name"]   # 加过了：127.0.0.1 和 localhost 算同一个
    lsrv.delete(f"/api/providers/{r['name']}")


def test_presets_grouped(lsrv):
    ps = lsrv.get("/api/settings")["presets"]
    ids = [p["id"] for p in ps]
    assert len(ids) == len(set(ids)) and ids[0] == "deepseek" and ids[-1] == "custom"
    assert {p.get("group") for p in ps} == {"cn", "intl", "hub", "local", None}
    assert {"ollama", "lmstudio", "llamacpp", "vllm", "omlx", "magpie"} <= {p["id"] for p in ps if p.get("group") == "local"}
    assert all(p["base_url"].startswith(("http://", "https://")) for p in ps if p["id"] != "custom")
    assert not any("baidu" in json.dumps(p).lower() or "qianfan" in json.dumps(p).lower() for p in ps)
    # 本机的不用密钥；能加上，名字按预设来
    for p in ps:
        if p.get("group") == "local":
            assert p.get("no_key") is True, p["id"]


@pytest.mark.parametrize("cfg,word", [({"security": {"demo": True}}, "演示"), ({"security": {"exec": "sandbox"}}, "锁")])
def test_not_probed_when_locked(llm, locals_, cfg, word):
    s = Server(llm, env={"OSA_LOCAL_PORTS": ports_env(locals_)}, config=cfg)
    try:
        r = s.get("/api/providers/local")
        assert r["items"] == [] and word in r["off"]
    finally:
        s.stop()
