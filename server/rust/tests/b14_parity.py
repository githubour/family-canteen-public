#!/usr/bin/env python3
"""B1.4 收尾批次的双实现差异测试：AI 起草、语音转写、新菜建议/菜品反馈。

脚本自带两个假上游：
  18799 语音网关（按上传文件名 speech.<container> 返回不同状态）
  18800 LLM（按系统提示词返回固定的 JSON content）
两侧进程需设置 VOICEGW_TOKEN / VOICEGW_URL / DEEPSEEK_API_KEY / AI_BASE_URL。

用法：
  python3 server/rust/tests/b14_parity.py --db-node PATH --db-rust PATH [--node URL] [--rust URL]
"""
import argparse
import json
import re
import sqlite3
import threading
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer

ap = argparse.ArgumentParser()
ap.add_argument("--node", default="http://127.0.0.1:18795")
ap.add_argument("--rust", default="http://127.0.0.1:18796")
ap.add_argument("--db-node", required=True)
ap.add_argument("--db-rust", required=True)
args = ap.parse_args()

DYN = {"created_at", "createdAt", "updated_at", "updatedAt"}


class LlmHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        size = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(size)
        try:
            payload = json.loads(raw)
            system = payload["messages"][0]["content"]
        except Exception:
            system = ""
        if "入口分流器" in system:
            content = {"intent": "fridge", "reason": "提到冰箱里的食材"}
        elif "菜名匹配助手" in system:
            content = {"results": [{"query": "小炒肉", "matches": [{"name": "番茄炒蛋", "reason": "叫法接近"}]}]}
        else:
            content = {}
        out = json.dumps({"choices": [{"message": {"content": json.dumps(content, ensure_ascii=False)}}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *args):
        pass


class VoiceHandler(BaseHTTPRequestHandler):
    def do_POST(self):
        size = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(size)
        text = raw.decode("utf-8", "replace")
        m = re.search(r'filename="speech\.(\w+)"', text)
        ext = m.group(1) if m else "webm"
        table = {
            "webm": (200, {"text": "今天想吃番茄炒蛋"}),
            "mp3": (429, {"error": {"message": "busy"}}),
            "m4a": (401, {"error": {"message": "unauthorized"}}),
            "wav": (413, {"error": {"message": "too long"}}),
            "ogg": (415, {"error": {"message": "bad format"}}),
            "flac": (504, {"error": {"message": "timeout"}}),
            "opus": (200, {"text": ""}),
            "aac": (200, "not-json"),
        }
        status, body = table.get(ext, (200, {"text": "兜底"}))
        out = json.dumps(body).encode() if isinstance(body, dict) else b"not-json"
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(out)))
        self.end_headers()
        self.wfile.write(out)

    def log_message(self, *args):
        pass


def serve(handler, port):
    HTTPServer(("127.0.0.1", port), handler).serve_forever()


threading.Thread(target=serve, args=(LlmHandler, 18800), daemon=True).start()
threading.Thread(target=serve, args=(VoiceHandler, 18799), daemon=True).start()


def normalize(o):
    if isinstance(o, dict):
        return {k: ("<ts>" if k in DYN else normalize(v)) for k, v in o.items()}
    if isinstance(o, list):
        return [normalize(v) for v in o]
    return o


def call(base, method, path, body=None, raw=None, content_type="application/json"):
    data = raw if raw is not None else (json.dumps(body).encode() if body is not None else b"")
    req = urllib.request.Request(
        base + urllib.parse.quote(path, safe="/?=&"),
        data=data, method=method,
        headers={"Content-Type": content_type},
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            payload, status = r.read(), r.status
    except urllib.error.HTTPError as e:
        payload, status = e.read(), e.code
    try:
        return status, normalize(json.loads(payload))
    except ValueError:
        return status, {"raw": payload.decode("utf-8", "replace")[:200]}


def multipart(filename, mime="audio/webm"):
    boundary = "----b14test"
    body = (
        f"--{boundary}\r\n"
        f'Content-Disposition: form-data; name="file"; filename="{filename}"\r\n'
        f"Content-Type: {mime}\r\n\r\n"
        "fake-audio-bytes" + f"\r\n--{boundary}--\r\n"
    )
    return body.encode(), f"multipart/form-data; boundary={boundary}"


def dump(db, table):
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    rows = [dict(r) for r in conn.execute(f"SELECT * FROM {table} ORDER BY 1")]
    conn.close()
    return normalize(rows)


def check(idx, method, path, body=None, raw=None, content_type="application/json", shape_only=False):
    s1, b1 = call(args.node, method, path, body, raw, content_type)
    s2, b2 = call(args.rust, method, path, body, raw, content_type)
    if shape_only:
        def shape(x):
            if not isinstance(x, dict):
                return x
            return {k: ({"keys": sorted(v.keys())} if isinstance(v, dict) else
                         ("array" if isinstance(v, list) else v)) for k, v in x.items()}
        ok = s1 == s2 and shape(b1) == shape(b2)
    else:
        ok = s1 == s2 and b1 == b2
    if ok:
        print(f"PASS #{idx} {method} {path} -> {s1}")
        return True
    print(f"FAIL #{idx} {method} {path} status {s1}/{s2}")
    print("   node:", json.dumps(b1, ensure_ascii=False)[:350])
    print("   rust:", json.dumps(b2, ensure_ascii=False)[:350])
    return False


fails = 0
steps = [
    (1, "GET", "/api/ai/status", None, None, "application/json", False),
    (2, "POST", "/api/ai/route", {"text": "我有西红柿和鸡蛋"}, None, "application/json", False),
    (3, "POST", "/api/ai/route", {"text": ""}, None, "application/json", False),
    (4, "POST", "/api/ai/route", {"text": "x" * 250}, None, "application/json", False),
    (5, "POST", "/api/ai/dish-match", {"names": ["小炒肉"]}, None, "application/json", False),
    (6, "POST", "/api/ai/dish-match", {"names": []}, None, "application/json", False),
    (7, "POST", "/api/ai/draft", {"text": "加个小炒肉"}, None, "application/json", False),
    (8, "POST", "/api/ai/fridge-draft", {"text": "我有西红柿"}, None, "application/json", False),
    (9, "POST", "/api/ai/ingredient-draft", {"text": "把小葱删了"}, None, "application/json", False),
    (10, "POST", "/api/ai/dish-revision-draft", {"dishId": 0}, None, "application/json", False),
    (11, "POST", "/api/ai/dish-revision-draft", {"dishId": 999999}, None, "application/json", True),
    (12, "GET", "/api/dish-requests", None, None, "application/json", False),
    (13, "POST", "/api/dish-requests", {"name": "想吃小炒肉", "note": "微辣", "memberId": 1}, None, "application/json", False),
    (14, "POST", "/api/dish-requests", {"name": "想吃小炒肉"}, None, "application/json", False),
    (15, "POST", "/api/dish-requests", {"name": "番茄炒蛋"}, None, "application/json", False),
    (16, "POST", "/api/dish-requests", {"name": ""}, None, "application/json", False),
    (17, "GET", "/api/dish-feedback", None, None, "application/json", False),
    (18, "GET", "/api/dish-feedback/1", None, None, "application/json", False),
    (19, "POST", "/api/dish-feedback/1", {"content": "  有点咸  ", "memberId": 2}, None, "application/json", False),
    (20, "POST", "/api/dish-feedback/999999", {"content": "x"}, None, "application/json", False),
    (21, "POST", "/api/dish-feedback/remove", {"ids": []}, None, "application/json", False),
]
for idx, method, path, body, raw, ct, shape_only in steps:
    if not check(idx, method, path, body, raw, ct, shape_only):
        fails += 1

# 语音：不同文件名触发不同上游状态（Node/Rust 都会把文件名规范成 speech.<container>）
voice_cases = ["a.webm", "a.mp3", "a.m4a", "a.wav", "a.ogg", "a.flac", "a.opus", "a.aac"]
for idx, filename in enumerate(voice_cases, 100):
    raw, ct = multipart(filename)
    if not check(idx, "POST", "/api/voice/transcribe", None, raw, ct):
        fails += 1
if not check(110, "POST", "/api/voice/transcribe", {"text": "x"}, None, "application/json"):
    fails += 1

# 请求/反馈的删除路径（用两侧各自的 id）
s1, b1 = call(args.node, "GET", "/api/dish-requests")
s2, b2 = call(args.rust, "GET", "/api/dish-requests")
req_ids = [r["id"] for r in b1.get("requests", [])]
for rid in req_ids[:1]:
    if not check(120, "DELETE", f"/api/dish-requests/{rid}"):
        fails += 1
if not check(121, "DELETE", "/api/dish-requests/999999"):
    fails += 1
if not check(122, "DELETE", "/api/dish-requests"):
    fails += 1
s1, b1 = call(args.node, "GET", "/api/dish-feedback/1")
s2, b2 = call(args.rust, "GET", "/api/dish-feedback/1")
fb_ids = [r["id"] for r in b1.get("feedbacks", [])]
for fid in fb_ids[:1]:
    if not check(130, "DELETE", f"/api/dish-feedback/1/{fid}"):
        fails += 1
if not check(131, "POST", "/api/dish-feedback/remove", {"ids": [999999]}):
    fails += 1

for table in ("dish_requests", "dish_feedback"):
    a, b = dump(args.db_node, table), dump(args.db_rust, table)
    if a == b:
        print(f"PASS 表 {table}（{len(a)} 行一致）")
    else:
        fails += 1
        print(f"FAIL 表 {table}")
        print("   node:", json.dumps(a, ensure_ascii=False)[:500])
        print("   rust:", json.dumps(b, ensure_ascii=False)[:500])

print(f"==== FAIL {fails}")
raise SystemExit(0 if fails == 0 else 1)
