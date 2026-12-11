#!/usr/bin/env python3
"""备份失败分支：图片复制失败要写日志、不留半截目标，数据库快照照常保留。

用悬空软链制造 copy 失败；同日重试由 Rust 单测
（bootstrap::tests::backup_retries_same_day_after_uploads_failure）覆盖。

用法：
  python3 server/rust/tests/backup_failure.py [--bin path/to/mealtime-server]
"""
import argparse
import os
import shutil
import socket
import subprocess
import sys
import tempfile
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


def main():
    if not os.path.isfile(BIN):
        print(f"FAIL 找不到二进制：{BIN}", file=sys.stderr)
        return 1
    tmp = tempfile.mkdtemp(prefix="mealtime-backup-")
    proc = None
    log = None
    try:
        db = os.path.join(tmp, "mealtime.db")
        subprocess.run([BIN, "--init-db", db], check=True, capture_output=True)
        uploads = os.path.join(tmp, "uploads")
        os.makedirs(uploads)
        with open(os.path.join(uploads, "ok.jpg"), "wb") as f:
            f.write(b"image-bytes")
        os.symlink(os.path.join(tmp, "missing-target"), os.path.join(uploads, "broken.jpg"))

        log_path = os.path.join(tmp, "server.log")
        log = open(log_path, "w")
        env = os.environ.copy()
        env.update(
            DB_PATH=db,
            PORT=str(free_port()),
            WEB_DIST=os.path.join(tmp, "no-web"),
            BACKUP_STARTUP_DELAY_MS="0",
        )
        proc = subprocess.Popen([BIN], env=env, stdout=log, stderr=log, text=True)
        wait_health(int(env["PORT"]), proc)

        deadline = time.time() + 10
        content = ""
        while time.time() < deadline:
            with open(log_path, "r", errors="replace") as f:
                content = f.read()
            if "[backup] 备份失败" in content:
                break
            time.sleep(0.2)

        stamp = time.strftime("%Y%m%d")
        backup_dir = os.path.join(tmp, "auto-backup")
        db_snapshot = os.path.join(backup_dir, f"mealtime-{stamp}.db")
        uploads_target = os.path.join(backup_dir, f"mealtime-{stamp}.uploads")
        checks = [
            ("失败写入日志", "[backup] 备份失败" in content and "图片备份失败" in content),
            ("数据库快照仍生成", os.path.isfile(db_snapshot)),
            ("半截图片目录未落成", not os.path.exists(uploads_target)),
        ]
        fails = 0
        for name, ok in checks:
            fails += 0 if ok else 1
            print(f"{'PASS' if ok else 'FAIL'} {name}")
        if fails:
            print("---- server.log ----")
            print(content)
        print(f"==== FAIL {fails}")
        return 0 if fails == 0 else 1
    finally:
        if proc is not None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        if log is not None:
            log.close()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
