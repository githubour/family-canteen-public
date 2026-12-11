#!/usr/bin/env python3
"""订单 / 冰箱库存写路径的双实现差异测试。

对 Node 与 Rust 各发**同一串**请求（顺序一致），比对：
  1) 每个请求的状态码与响应 JSON（除 created_at/updated_at 等动态字段）；
  2) 结束后 orders / order_items / cook_logs / fridge_stock / purchase_state / settings 六张表的内容。

两侧各用一份独立 SQLite 副本（Node 会跑迁移并写 WAL，不能共用）。

用法：
  python3 server/rust/tests/write_parity.py --node http://127.0.0.1:18795 --rust http://127.0.0.1:18796 \
      --db-node /tmp/a/mealtime.db --db-rust /tmp/b/mealtime.db
"""
import argparse
import json
import sqlite3
import sys
import urllib.error
import urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--node", default="http://127.0.0.1:18795")
ap.add_argument("--rust", default="http://127.0.0.1:18796")
ap.add_argument("--db-node", required=True)
ap.add_argument("--db-rust", required=True)
args = ap.parse_args()

DYN = {"created_at", "updated_at"}


def call(base, method, path, body=None):
    data = json.dumps(body).encode() if body is not None else b""
    req = urllib.request.Request(base + path, data=data, method=method,
                                 headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            raw = r.read()
            status = r.status
    except urllib.error.HTTPError as e:
        raw = e.read()
        status = e.code
    try:
        parsed = json.loads(raw)
    except ValueError:
        parsed = {"raw": raw.decode("utf-8", "replace")[:200]}
    return status, scrub(parsed)


def scrub(o):
    if isinstance(o, dict):
        return {k: ("<ts>" if k in DYN else scrub(v)) for k, v in o.items()}
    if isinstance(o, list):
        return [scrub(v) for v in o]
    return o


def dump(db, table):
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    rows = [dict(r) for r in conn.execute(f"SELECT * FROM {table} ORDER BY 1")]
    conn.close()
    return scrub(rows)


def main():
    import datetime
    today = datetime.date.today().isoformat()
    tomorrow = (datetime.date.today() + datetime.timedelta(days=1)).isoformat()

    # 迁移：Rust 版不跑 migrations，副本必须先由 Node 打开一次（见 README「迁移未迁移」）
    steps = [
        ("POST", "/api/orders", {"memberId": 1, "mealType": "breakfast", "items": [{"dishId": 1}]}),
        ("POST", "/api/orders", {"memberId": 1, "mealType": "lunch", "headcount": 4, "note": "  测试订单  ",
                                 "late": True, "clientToken": "tok-1",
                                 "items": [{"dishId": 1, "servings": 2}, {"dishId": 2}, {"dishId": 1, "note": "多加"}]}),
        ("POST", "/api/orders", {"memberId": 1, "mealType": "lunch", "late": True, "clientToken": "tok-1",
                                 "items": [{"dishId": 2}]}),
        ("POST", "/api/orders", {"memberId": 999, "mealType": "lunch", "late": True, "items": [{"dishId": 1}]}),
        ("POST", "/api/orders", {"memberId": 1, "mealType": "lunch", "late": True, "items": []}),
        ("POST", "/api/orders", {"memberId": 1, "mealDate": "2020-01-01", "mealType": "lunch", "items": [{"dishId": 1}]}),
        ("POST", "/api/orders", {"memberId": 1, "mealType": "lunch", "late": True, "items": [{"dishId": 99999}]}),
        ("GET", f"/api/orders?date={today}", None),
        ("GET", "/api/orders/recent?limit=3", None),
        ("PATCH", "@id/status", {"status": "cooking", "chefId": 2}),
        ("PATCH", "@id/status", {"status": "done"}),
        ("PATCH", "@id/status", {"status": "pending"}),
        ("PATCH", "@id/status", {"status": "nope"}),
        ("PATCH", "/api/orders/9999/status", {"status": "cooking"}),
        ("POST", "@id/defer", {"mealDate": tomorrow}),
        ("DELETE", "@id", None),
        ("DELETE", "/api/orders/9999", None),
        ("POST", "/api/fridge-stock", {"ingredientId": 1}),
        ("POST", "/api/fridge-stock", {"ingredientId": 1}),
        ("POST", "/api/fridge-stock", {"ingredientId": 99999}),
        ("POST", "/api/fridge-stock/batch", {"add": [2], "remove": [1]}),
        ("DELETE", "/api/fridge-stock/2", None),
        ("POST", "/api/fridge-stock/batch", {"add": [], "remove": []}),
        ("DELETE", "/api/fridge-stock", None),
        ("PATCH", "/api/settings", {}),
        ("PATCH", "/api/settings", {"cutoff.lunch": "25:00"}),
        ("PATCH", "/api/settings", {"cutoff.lunch": "10:45"}),
        ("PATCH", "/api/settings", {"cutoff.lunch": ""}),
        ("PATCH", "/api/settings", {"default.headcount": 0}),
        ("PATCH", "/api/settings", {"default.headcount": 5}),
        ("PATCH", "/api/settings", {"away.lunch": "0,6"}),
        ("PATCH", "/api/settings", {"notify.enabled": True}),
        ("PATCH", "/api/settings", {"default.headcount": "abc"}),
        ("GET", "/api/settings", None),
        ("PUT", f"/api/household-menus/{tomorrow}/dinner", {"items": [{"dishId": 3, "servings": 2}, {"dishId": 4}]}),
        ("PUT", f"/api/household-menus/{tomorrow}/dinner", {"items": [{"dishId": 5, "servings": 1}], "note": "改"}),
        ("PUT", f"/api/household-menus/{tomorrow}/dinner", {"items": [{"dishId": 5}], "expectedUpdatedAt": "2000-01-01 00:00:00"}),
        ("PUT", f"/api/household-menus/2020-01-01/dinner", {"items": [{"dishId": 5}]}),
        ("PUT", f"/api/household-menus/{today}/breakfast", {"items": [{"dishId": 5}]}),
        ("POST", "/api/household-menus/notify-summary", {"groups": [{"mealDate": tomorrow, "mealType": "dinner", "dishCount": 2, "servings": 3}]}),
        ("POST", "/api/household-menus/notify-summary", {}),
    ]

    fails = 0
    created = {"node": None, "rust": None}
    for idx, (method, path, body) in enumerate(steps, 1):
        path1 = path.replace("@id", f"/api/orders/{created['node']}")
        path2 = path.replace("@id", f"/api/orders/{created['rust']}")
        s1, b1 = call(args.node, method, path1, body)
        s2, b2 = call(args.rust, method, path2, body)
        if idx == 2:
            created["node"] = b1.get("order", {}).get("id")
            created["rust"] = b2.get("order", {}).get("id")
        if s1 != s2 or b1 != b2:
            fails += 1
            print(f"FAIL #{idx} {method} {path1} / {path2}")
            if s1 != s2:
                print(f"   状态 node={s1} rust={s2}")
            if b1 != b2:
                print(f"   node={json.dumps(b1, ensure_ascii=False)[:400]}")
                print(f"   rust={json.dumps(b2, ensure_ascii=False)[:400]}")
        else:
            print(f"PASS #{idx} {method} {path1.replace(str(created['node']), '<id>')} → {s1}")

    for table in (
        "orders",
        "order_items",
        "cook_logs",
        "fridge_stock",
        "purchase_state",
        "settings",
        "meal_attendance",
    ):
        a = dump(args.db_node, table)
        b = dump(args.db_rust, table)
        if a == b:
            print(f"PASS 表 {table}（{len(a)} 行一致）")
        else:
            fails += 1
            print(f"FAIL 表 {table}")
            print("   node:", json.dumps(a, ensure_ascii=False)[:600])
            print("   rust:", json.dumps(b, ensure_ascii=False)[:600])

    print(f"==== FAIL {fails}")
    return 0 if fails == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
