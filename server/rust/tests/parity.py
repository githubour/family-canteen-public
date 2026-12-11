#!/usr/bin/env python3
"""Node 版（Express）与 Rust 版只读接口的差异测试。

两侧各起一份**独立**的 SQLite 副本（Node 打开时会跑迁移、写 WAL，不能共用），
指向同一份 web/dist，逐个端点比 状态码 / content-type / 正文。

用法：
  DB=... PORT=18795 WEB_DIST=... npm run start -w server    # Node 侧
  DB=... PORT=18796 WEB_DIST=... ./server/rust/target/release/mealtime-server   # Rust 侧
  python3 server/rust/tests/parity.py [--node URL] [--rust URL]

白名单：/api/health 的 time / node / build（各自构建指纹），其余字段逐值比较。
已知差异（不算失败）：响应头大小写（hyper 全小写）、静态资源 ETag 缺失。
"""
import argparse
import glob
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--node", default="http://127.0.0.1:18795")
ap.add_argument("--rust", default="http://127.0.0.1:18796")
ap.add_argument("--web-dist", default=os.environ.get("WEB_DIST", "web/dist"))
args = ap.parse_args()

CASES = [
    "/api/members",
    "/api/settings",
    "/api/dishes",
    "/api/dishes?category=荤菜",
    "/api/dishes?q=土豆",
    "/api/dishes?q=西红柿炒",
    "/api/dishes?includeInactive=1",
    "/api/dishes?maxMinutes=30",
    "/api/dishes?tag=快手",
    "/api/dishes?spicy=1",
    "/api/fridge-stock",
    "/api/nutrition",
    "/api/nutrition?date=2026-12-01",
    "/api/nutrition?date=bad-date",
    "/api/analytics/overview?range=7",
    "/api/analytics/overview?range=30",
    "/api/analytics/overview",
    "/api/nope",
    "/order",
    "/",
]


def fetch(base, path):
    url = base + urllib.parse.quote(path, safe="/?=&")
    try:
        with urllib.request.urlopen(url, timeout=10) as r:
            return r.status, {k.lower(): v for k, v in r.headers.items()}, r.read()
    except urllib.error.HTTPError as e:
        return e.code, {k.lower(): v for k, v in e.headers.items()}, e.read()


def norm(o):
    if isinstance(o, bool):
        return o
    if isinstance(o, (int, float)):
        return round(float(o), 6)
    if isinstance(o, dict):
        return {k: norm(v) for k, v in o.items()}
    if isinstance(o, list):
        return [norm(v) for v in o]
    return o


def diff_json(a, b, path=""):
    problems = []
    if isinstance(a, bool) or isinstance(b, bool):
        return [] if a is b else [f"{path}: node={a!r} rust={b!r}"]
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        return [] if abs(float(a) - float(b)) < 1e-6 else [f"{path}: node={a!r} rust={b!r}"]
    if type(a) is not type(b):
        return [f"{path}: 类型 node={type(a).__name__} rust={type(b).__name__}"]
    if isinstance(a, dict):
        for k in sorted(set(a) | set(b)):
            if k not in a:
                problems.append(f"{path}.{k}: rust 多出")
            elif k not in b:
                problems.append(f"{path}.{k}: rust 缺失")
            else:
                problems += diff_json(a[k], b[k], f"{path}.{k}")
    elif isinstance(a, list):
        if len(a) != len(b):
            problems.append(f"{path}: 长度 node={len(a)} rust={len(b)}")
        else:
            for i, pair in enumerate(zip(a, b)):
                problems += diff_json(pair[0], pair[1], f"{path}[{i}]")
    elif a != b:
        problems.append(f"{path}: node={a!r} rust={b!r}")
    return problems


def main():
    fails = 0
    for path in CASES:
        s1, h1, b1 = fetch(args.node, path)
        s2, h2, b2 = fetch(args.rust, path)
        if s1 != s2:
            print(f"FAIL {path}: 状态 node={s1} rust={s2}")
            fails += 1
            continue
        if h1.get("content-type") != h2.get("content-type"):
            print(f"FAIL {path}: content-type node={h1.get('content-type')} rust={h2.get('content-type')}")
            fails += 1
        if path.startswith("/api"):
            d1, d2 = json.loads(b1), json.loads(b2)
            for d in (d1, d2):
                d.pop("time", None)
                d.pop("node", None)
                d.pop("build", None)
            problems = diff_json(norm(d1), norm(d2))
            if problems:
                fails += 1
                print(f"FAIL {path}")
                for p in problems[:10]:
                    print("   ", p)
            else:
                print(f"PASS {path}（{len(b1)}B）")
        else:
            same = b1 == b2
            fails += 0 if same else 1
            print(f"{'PASS' if same else 'FAIL'} {path}：node {len(b1)}B / rust {len(b2)}B")

    for f in sorted(glob.glob(os.path.join(args.web_dist, "assets", "*.js")))[:2]:
        p = "/assets/" + os.path.basename(f)
        s1, h1, b1 = fetch(args.node, p)
        s2, h2, b2 = fetch(args.rust, p)
        ok = s1 == s2 and b1 == b2 and h1.get("cache-control") == h2.get("cache-control")
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} {p} {s1}/{s2} cache={h1.get('cache-control')}/{h2.get('cache-control')}")

    # 导航入口与缺失静态资源的缓存契约：两侧必须一致
    for p in ("/", "/order", "/index.html", "/sw.js"):
        s1, h1, _ = fetch(args.node, p)
        s2, h2, _ = fetch(args.rust, p)
        ok = s1 == s2 == 200 and h1.get("cache-control") == h2.get("cache-control") == "no-cache"
        fails += 0 if ok else 1
        print(
            f"{'PASS' if ok else 'FAIL'} {p} 导航缓存 {s1}/{s2} "
            f"cache={h1.get('cache-control')}/{h2.get('cache-control')}"
        )

    for p in (f"/assets/missing-{os.getpid()}.js", "/manifest-missing.webmanifest"):
        s1, _, _ = fetch(args.node, p)
        s2, _, _ = fetch(args.rust, p)
        ok = s1 == s2 == 404
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} {p} 缺失资源 {s1}/{s2}")

    # uploads：两侧的 <db 目录>/uploads 放同名同内容文件即可比；没有文件就跳过
    uploads = os.environ.get("UPLOADS_PROBE")
    if uploads:
        s1, h1, b1 = fetch(args.node, uploads)
        s2, h2, b2 = fetch(args.rust, uploads)
        ok = s1 == s2 and b1 == b2 and h1.get("cache-control") == h2.get("cache-control")
        fails += 0 if ok else 1
        print(f"{'PASS' if ok else 'FAIL'} {uploads} {s1}/{s2}")
    else:
        print("SKIP uploads（设 UPLOADS_PROBE=/uploads/... 指定要对比的文件）")

    print(f"==== FAIL {fails}")
    return 0 if fails == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
