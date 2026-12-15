"""假模型，真的 HTTP 服务：服务进程照常按 config.yaml 里的地址连过来。

剧本按角色排队（router、router:名字、worker、reviewer、other），按系统提示词的开头认角色。
一条可以是字符串（直接回答）、Call / [Call, ...]（调用工具）、bytes（原样发出去的流）、Slow（一段一段慢慢写，测停止回复），
或者函数 (body) -> 上面几种之一。
"""
import json
import re
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


@dataclass
class Call:
    name: str
    args: dict = field(default_factory=dict)


@dataclass
class Slow:
    """一段一段慢慢写出来的回复：每段之间停 gap 秒，最后可以接几个工具调用。客户端中途断开就不写了（closed 置位）。"""
    parts: list
    gap: float = 0.5
    calls: list = field(default_factory=list)
    closed: threading.Event = field(default_factory=threading.Event)


def _chunk(delta: dict, finish=None) -> dict:
    return {"id": "chatcmpl-fake", "object": "chat.completion.chunk", "created": 0, "model": "fake",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


def sse(reply) -> bytes:
    if isinstance(reply, Call):
        reply = [reply]
    if isinstance(reply, str):
        # 分两块发：测流式拼接
        half = len(reply) // 2
        events = [_chunk({"role": "assistant", "content": ""})]
        events += [_chunk({"content": p}) for p in (reply[:half], reply[half:]) if p]
        finish = "stop"
    else:
        calls = [{"index": i, "id": f"call_{i}", "type": "function",
                  "function": {"name": c.name, "arguments": json.dumps(c.args, ensure_ascii=False)}}
                 for i, c in enumerate(reply)]
        events, finish = [_chunk({"role": "assistant", "content": None, "tool_calls": calls})], "tool_calls"
    events.append(_chunk({}, finish))
    events.append({"id": "chatcmpl-fake", "object": "chat.completion.chunk", "created": 0, "model": "fake", "choices": [],
                   "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}})
    return ("".join(f"data: {json.dumps(e, ensure_ascii=False)}\n\n" for e in events) + "data: [DONE]\n\n").encode()


def system_of(body: dict) -> str:
    return next((m.get("content") or "" for m in body["messages"] if m["role"] == "system"), "")


def role_of(body: dict) -> tuple[str, str]:
    s = system_of(body)
    if m := re.match(r"你是「(.+?)」", s):
        return "router", m.group(1)
    if s.startswith("你是执行任务的 Worker"):
        return "worker", ""
    if s.startswith("你是审稿人"):
        return "reviewer", ""
    return "other", ""


class FakeLLM:
    def __init__(self):
        self.lock = threading.Lock()
        self.requests: list[tuple[str, str, dict]] = []
        self.scripts: dict[str, list] = {}
        self.failures: list[int] = []
        self.failures_now: list[int] = []   # fail_now：带 x-should-retry: false，客户端不自己重试
        self.model_failures: dict[str, list] = {}   # fail_model：按模型名报错
        self.failed: list[tuple[str, int]] = []      # 按模型名报过的错：(模型, 状态码)
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), self._handler())
        self.port = self.httpd.server_address[1]
        self.url = f"http://127.0.0.1:{self.port}/v1"
        threading.Thread(target=self.httpd.serve_forever, daemon=True).start()

    def reset(self):
        with self.lock:
            self.requests.clear()
            self.scripts.clear()
            self.failures.clear()
            self.failures_now.clear()
            self.model_failures.clear()
            self.failed.clear()

    def script(self, who: str, *replies):
        with self.lock:
            self.scripts.setdefault(who, []).extend(replies)

    def fail(self, *codes: int):
        with self.lock:
            self.failures.extend(codes)

    def fail_now(self, *codes: int):
        """接下来几次请求按顺序返回这些状态码，并告诉客户端别自己重试（测任务自己的重试）。"""
        with self.lock:
            self.failures_now.extend(codes)

    def fail_model(self, model: str, status: int, message: str = "Service Unavailable (fake)", code: str = "",
                   times: int | None = None, headers: dict | None = None):
        """请求这个模型时报错（测备用模型）：times 次以后恢复，None 是一直报到 reset。
        headers 不给就带 x-should-retry: false（客户端不自己重试），给了就只带给的；状态码 0 是直接断开连接。"""
        with self.lock:
            self.model_failures.setdefault(model, []).append(
                [status, message, code, times, {"x-should-retry": "false"} if headers is None else headers])

    def models(self, role: str, name: str = "") -> list[str]:
        """这个角色成功的请求各用的哪个模型"""
        return [b.get("model") for b in self.bodies(role, name)]

    def bodies(self, role: str, name: str = "") -> list[dict]:
        with self.lock:
            return [b for r, n, b in self.requests if r == role and (not name or n == name)]

    def _next(self, role: str, name: str, body: dict):
        """取剧本里的下一条（拿着锁调）。函数原样返回，由调用方放开锁以后再调：它可能要等别的请求。"""
        for key in (f"{role}:{name}", role):
            if self.scripts.get(key):
                return self.scripts[key].pop(0)
        return "好的" if role == "router" else "完成"

    def _handler(self):
        fake = self

        class H(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a):
                pass

            def _send(self, code: int, body: bytes, ctype: str, headers: dict | None = None):
                self.send_response(code)
                for k, v in (headers or {}).items():
                    self.send_header(k, v)
                self.send_header("content-type", ctype)
                self.send_header("content-length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def _slow(self, r: Slow):
                import time
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.send_header("connection", "close")
                self.end_headers()
                self.close_connection = True
                events = [_chunk({"role": "assistant", "content": ""})] + [_chunk({"content": p}) for p in r.parts]
                if r.calls:
                    events.append(_chunk({"tool_calls": [{"index": i, "id": f"call_{i}", "type": "function",
                                                          "function": {"name": c.name, "arguments": json.dumps(c.args, ensure_ascii=False)}}
                                                         for i, c in enumerate(r.calls)]}))
                events.append(_chunk({}, "tool_calls" if r.calls else "stop"))
                try:
                    for i, e in enumerate(events):
                        if i > 1:
                            time.sleep(r.gap)
                        self.wfile.write(f"data: {json.dumps(e, ensure_ascii=False)}\n\n".encode())
                        self.wfile.flush()
                    self.wfile.write(b"data: [DONE]\n\n")
                    self.wfile.flush()
                except OSError:
                    r.closed.set()

            def do_GET(self):
                if self.path.endswith("/models"):
                    self._send(200, json.dumps({"object": "list", "data": [{"id": "fake", "object": "model"}]}).encode(),
                               "application/json")
                else:
                    self._send(404, b'{"error":{"message":"not found"}}', "application/json")

            def do_POST(self):
                n = int(self.headers.get("content-length") or 0)
                raw = self.rfile.read(n)
                if not self.path.endswith("/chat/completions"):
                    self._send(404, b'{"error":{"message":"not found"}}', "application/json")
                    return
                with fake.lock:
                    if fake.failures_now:
                        code = fake.failures_now.pop(0)
                        self._send(code, json.dumps({"error": {"message": "Service Unavailable (fake)", "type": "server_error"}}).encode(),
                                   "application/json", {"x-should-retry": "false"})
                        return
                    if fake.failures:
                        code = fake.failures.pop(0)
                        self._send(code, json.dumps({"error": {"message": "Internal Server Error (request_id: fake-0000)",
                                                               "type": "server_error"}}).encode(), "application/json")
                        return
                    body = json.loads(raw)
                    fails = fake.model_failures.get(body.get("model") or "")
                    if fails:
                        status, message, code, times, headers = fails[0]
                        if times is not None:
                            fails[0][3] -= 1
                            if fails[0][3] <= 0:
                                fails.pop(0)
                        fake.failed.append((body.get("model"), status))
                        if status == 0:
                            self.close_connection = True
                            self.connection.shutdown(2)
                            return
                        self._send(status, json.dumps({"error": {"message": message, "code": code or None, "type": "error"}},
                                                      ensure_ascii=False).encode(), "application/json", headers)
                        return
                    role, name = role_of(body)
                    fake.requests.append((role, name, body))
                    reply = fake._next(role, name, body)
                if callable(reply):
                    reply = reply(body)
                if isinstance(reply, bytes):   # 原样发出去的流，测回复到一半出错
                    self._send(200, reply, "text/event-stream")
                    return
                if isinstance(reply, Slow):
                    self._slow(reply)
                    return
                if not body.get("tools") and not isinstance(reply, str):
                    reply = "（没给工具，只能回答）"
                if not body.get("stream"):
                    text = reply if isinstance(reply, str) else ""
                    out = {"id": "chatcmpl-fake", "object": "chat.completion", "created": 0, "model": "fake",
                           "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
                           "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}}
                    self._send(200, json.dumps(out, ensure_ascii=False).encode(), "application/json")
                    return
                self._send(200, sse(reply), "text/event-stream")

        return H
