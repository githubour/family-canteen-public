#!/usr/bin/env python3
"""通知 outbox 重启恢复：验证 pending 行的安全重试口径。

场景：
  1. notify.enabled=true，库里各留一条订单类与一次性事件的 pending 行，
     重启服务后订单类应重发成功（带 dedupe_key），一次性事件应标 failed 且不发送。
  2. notify.enabled=false，再留一条订单类 pending，重启后应标 failed，不碰网关。

用法：
  python3 server/rust/tests/notify_recovery.py [--bin path/to/mealtime-server]
"""
import argparse
import http.server
import json
import os
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

ap = argparse.ArgumentParser()
ap.add_argument(
    "--bin",
    default=os.path.join(os.path.dirname(__file__), "..", "target", "debug", "mealtime-server"),
)
args = ap.parse_args()
BIN = os.path.abspath(args.bin)


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    port = s.getsockname()[1]
    s.close()
    return port


class Gateway(http.server.BaseHTTPRequestHandler):
    records = []

    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        Gateway.records.append(json.loads(self.rfile.read(n)))
        body = b'{"ok":true,"shortCode":"RECOVERY"}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def wait_health(port, proc, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"服务提前退出，code={proc.returncode}")
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/health", timeout=1) as r:
                if r.status == 200:
                    return
        except Exception:
            time.sleep(0.2)
    raise RuntimeError("服务未在超时内就绪")


def wait_row(db, key, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        conn = sqlite3.connect(db)
        row = conn.execute(
            "SELECT status, short_code, attempts, last_error FROM notify_outbox WHERE dedupe_key=?",
            (key,),
        ).fetchone()
        conn.close()
        if row and row[0] != "pending":
            return row
        time.sleep(0.2)
    raise RuntimeError(f"{key} 未在超时内离开 pending")


def start_server(db, web_dist, gateway_url, port):
    env = os.environ.copy()
    env.update(
        DB_PATH=db,
        PORT=str(port),
        WEB_DIST=web_dist,
        PUSH_GATEWAY_URL=gateway_url,
        BACKUP_ENABLED="false",
    )
    return subprocess.Popen(
        [BIN],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def main():
    if not os.path.isfile(BIN):
        print(f"FAIL 找不到二进制：{BIN}", file=sys.stderr)
        return 1
    tmp = tempfile.mkdtemp(prefix="mealtime-notify-")
    fails = 0
    proc = None
    httpd = None
    try:
        db = os.path.join(tmp, "mealtime.db")
        subprocess.run([BIN, "--init-db", db], check=True, capture_output=True)

        conn = sqlite3.connect(db)
        conn.execute("UPDATE settings SET value='true' WHERE key='notify.enabled'")
        conn.execute(
            "INSERT INTO notify_outbox (dedupe_key, order_id, kind, title, body, status)"
            " VALUES ('1:created', 1, 'created', '订单通知', '番茄炒蛋 × 1', 'pending')"
        )
        conn.execute(
            "INSERT INTO notify_outbox (dedupe_key, order_id, kind, title, body, status)"
            " VALUES ('manual:test', NULL, 'household-summary', '菜单汇总', '今天吃什么', 'pending')"
        )
        conn.commit()
        conn.close()

        gateway_port = free_port()
        httpd = http.server.ThreadingHTTPServer(("127.0.0.1", gateway_port), Gateway)
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        gateway_url = f"http://127.0.0.1:{gateway_port}/notify"

        port = free_port()
        web_dist = os.path.join(tmp, "no-web")
        proc = start_server(db, web_dist, gateway_url, port)
        wait_health(port, proc)

        status, code, attempts, err = wait_row(db, "1:created")
        ok = status == "sent" and code == "RECOVERY" and attempts == 1
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} 订单类 pending 重发：status={status} code={code} attempts={attempts}")

        status, code, attempts, err = wait_row(db, "manual:test")
        ok = status == "failed" and attempts == 0 and "不自动重试" in (err or "")
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} 一次性事件不重发：status={status} attempts={attempts} err={err}")

        ok = len(Gateway.records) == 1 and Gateway.records[0].get("dedupe_key") == "1:created"
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} 网关只收到订单类一条：{Gateway.records}")

        # 第二轮：通知关闭时，订单类 pending 也不发，标失败留痕
        stop(proc)
        proc = None
        conn = sqlite3.connect(db)
        conn.execute("UPDATE settings SET value='false' WHERE key='notify.enabled'")
        conn.execute(
            "INSERT INTO notify_outbox (dedupe_key, order_id, kind, title, body, status)"
            " VALUES ('2:created', 2, 'created', '订单通知', '葱油拌面 × 1', 'pending')"
        )
        conn.commit()
        conn.close()

        port = free_port()
        proc = start_server(db, web_dist, gateway_url, port)
        wait_health(port, proc)
        status, code, attempts, err = wait_row(db, "2:created")
        ok = status == "failed" and "通知已关闭" in (err or "")
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} 通知关闭不重发：status={status} err={err}")
        ok = len(Gateway.records) == 1
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} 网关无新增请求：共 {len(Gateway.records)} 条")

        print(f"==== FAIL {fails}")
        return 0 if fails == 0 else 1
    finally:
        if proc is not None:
            stop(proc)
        if httpd is not None:
            httpd.shutdown()
            httpd.server_close()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
