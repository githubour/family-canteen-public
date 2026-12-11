#!/usr/bin/env python3
"""跨日采购清单（GET /range + PATCH /range/state + POST /range/hidden）的双实现差异测试。

两侧各一份独立 SQLite 副本，先清空区间内的 purchase_state，再发同一串请求，
逐条比对响应 JSON，最后比对区间内 purchase_state 表（updated_at 归一化）。

用法：
  python3 server/rust/tests/range_parity.py --db-node PATH --db-rust PATH [--node URL] [--rust URL]
"""
import argparse
import datetime
import json
import sqlite3
import sys
import urllib.error
import urllib.parse
import urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--node", default="http://127.0.0.1:18795")
ap.add_argument("--rust", default="http://127.0.0.1:18796")
ap.add_argument("--db-node", required=True)
ap.add_argument("--db-rust", required=True)
args = ap.parse_args()

DYN = {"updated_at"}


def call(base, method, path, body=None):
    data = json.dumps(body).encode() if body is not None else b""
    req = urllib.request.Request(
        base + urllib.parse.quote(path, safe="/?=&"),
        data=data, method=method,
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as r:
            raw, status = r.read(), r.status
    except urllib.error.HTTPError as e:
        raw, status = e.read(), e.code
    try:
        return status, json.loads(raw)
    except ValueError:
        return status, {"raw": raw.decode("utf-8", "replace")[:200]}


def busy_date(db):
    conn = sqlite3.connect(db)
    row = conn.execute(
        "SELECT meal_date FROM orders WHERE status != 'cancelled' "
        "GROUP BY meal_date ORDER BY COUNT(*) DESC LIMIT 1"
    ).fetchone()
    conn.close()
    return row[0] if row else None


def ingredient_in_range(db, from_, to):
    conn = sqlite3.connect(db)
    row = conn.execute(
        "SELECT di.ingredient_id FROM order_items oi "
        "JOIN orders o ON o.id = oi.order_id JOIN dish_ingredients di ON di.dish_id = oi.dish_id "
        "WHERE o.meal_date BETWEEN ? AND ? AND o.status != 'cancelled' "
        "GROUP BY di.ingredient_id ORDER BY COUNT(*) DESC LIMIT 1",
        (from_, to),
    ).fetchone()
    conn.close()
    return row[0] if row else None


def clear(db, from_, to):
    conn = sqlite3.connect(db)
    conn.execute("DELETE FROM purchase_state WHERE meal_date BETWEEN ? AND ?", (from_, to))
    conn.commit()
    conn.close()


def scrub(o):
    if isinstance(o, dict):
        return {k: ("<ts>" if k in DYN else scrub(v)) for k, v in o.items()}
    if isinstance(o, list):
        return [scrub(v) for v in o]
    return o


def dump(db, from_, to):
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    rows = [dict(r) for r in conn.execute(
        "SELECT * FROM purchase_state WHERE meal_date BETWEEN ? AND ? ORDER BY meal_date, meal_type, ingredient_id",
        (from_, to),
    )]
    conn.close()
    return scrub(rows)


def main():
    date = busy_date(args.db_node)
    if not date:
        print("夹具库里没有订单", file=sys.stderr)
        return 2
    d = datetime.date.fromisoformat(date)
    from_ = (d - datetime.timedelta(days=2)).isoformat()
    to = (d + datetime.timedelta(days=2)).isoformat()
    ingredient = ingredient_in_range(args.db_node, from_, to)
    if ingredient is None:
        print("区间内没有配料", file=sys.stderr)
        return 2

    clear(args.db_node, from_, to)
    clear(args.db_rust, from_, to)

    steps = [
        ("GET", f"/api/purchase/range?from={from_}&to={to}", None),
        ("GET", f"/api/purchase/range?from={date}&to={date}", None),
        ("GET", "/api/purchase/range?to=2026-12-05", None),
        ("GET", f"/api/purchase/range?from={to}&to={from_}", None),
        ("GET", "/api/purchase/range?from=2026-01-01&to=2026-12-31", None),
        ("GET", "/api/purchase/range?from=bad&to=2026-12-05", None),
        ("PATCH", "/api/purchase/range/state", {"from": from_, "to": to, "ingredientId": ingredient, "checked": True}),
        ("PATCH", "/api/purchase/range/state", {"from": from_, "to": to, "ingredientId": ingredient, "overrideAmount": 420, "note": "跨日改量"}),
        ("PATCH", "/api/purchase/range/state", {"from": from_, "to": to, "ingredientId": ingredient, "overrideAmount": None}),
        ("PATCH", "/api/purchase/range/state", {"from": from_, "to": to, "ingredientId": ingredient, "overrideAmount": 0}),
        ("PATCH", "/api/purchase/range/state", {"from": from_, "to": to, "ingredientId": 999999, "checked": True}),
        ("PATCH", "/api/purchase/range/state", {"from": "bad", "to": to, "ingredientId": ingredient}),
        ("POST", "/api/purchase/range/hidden", {"from": from_, "to": to, "ingredientId": ingredient, "hidden": True}),
        ("POST", "/api/purchase/range/hidden", {"from": from_, "to": to, "ingredientId": ingredient, "hidden": False}),
        ("POST", "/api/purchase/range/hidden", {"from": from_, "to": to, "ingredientId": 999999, "hidden": True}),
        ("POST", "/api/purchase/range/hidden", {"from": from_, "to": "bad", "ingredientId": ingredient, "hidden": True}),
        # 收尾留下非空状态
        ("PATCH", "/api/purchase/range/state", {"from": from_, "to": to, "ingredientId": ingredient, "overrideAmount": 360, "checked": False}),
    ]

    fails = 0
    for idx, (method, path, body) in enumerate(steps, 1):
        s1, b1 = call(args.node, method, path, body)
        s2, b2 = call(args.rust, method, path, body)
        if s1 != s2 or b1 != b2:
            fails += 1
            print(f"FAIL #{idx} {method} {path} status {s1}/{s2}")
            a = json.dumps(b1, ensure_ascii=False)
            b = json.dumps(b2, ensure_ascii=False)
            for i in range(min(len(a), len(b))):
                if a[i] != b[i]:
                    print("   node:", a[max(0, i - 60):i + 140])
                    print("   rust:", b[max(0, i - 60):i + 140])
                    break
            else:
                print("   node:", a[:240])
                print("   rust:", b[:240])
        else:
            print(f"PASS #{idx} {method} {path} -> {s1} ({len(json.dumps(b1, ensure_ascii=False))} 字符)")

    a = dump(args.db_node, from_, to)
    b = dump(args.db_rust, from_, to)
    if a == b:
        print(f"PASS 表 purchase_state（{len(a)} 行一致）")
    else:
        fails += 1
        print("FAIL 表 purchase_state")
        print("   node:", json.dumps(a, ensure_ascii=False)[:600])
        print("   rust:", json.dumps(b, ensure_ascii=False)[:600])

    print(f"==== FAIL {fails}  range={from_}..{to} ingredient={ingredient}")
    return 0 if fails == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
