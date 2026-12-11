#!/usr/bin/env python3
"""采购清单（读 + 写）双实现差异测试。

阶段 1（读）：写入同一批 purchase_state / purchase_custom 夹具，比对 day/单餐/text 共 8 个 GET。
阶段 2（写）：两侧先清空该日状态，再发同一串写请求（勾选/改量/备注/隐藏/手动条目/批量/重置/校验失败），
逐条比对响应 JSON，最后比对 purchase_state / purchase_custom 两张表（updated_at 归一化）。

用法：
  python3 server/rust/tests/purchase_parity.py --db-node PATH --db-rust PATH [--node URL] [--rust URL]
"""
import argparse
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
        data=data,
        method=method,
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as r:
            raw, status = r.read(), r.status
    except urllib.error.HTTPError as e:
        raw, status = e.read(), e.code
    try:
        return status, json.loads(raw)
    except ValueError:
        return status, {"raw": raw.decode("utf-8", "replace")[:200]}


def pick_date(db):
    conn = sqlite3.connect(db)
    row = conn.execute(
        "SELECT meal_date FROM orders WHERE status != 'cancelled' "
        "GROUP BY meal_date ORDER BY COUNT(*) DESC LIMIT 1"
    ).fetchone()
    conn.close()
    return row[0] if row else None


def ingredient_ids(db, date, limit=3):
    conn = sqlite3.connect(db)
    ids = [r[0] for r in conn.execute(
        "SELECT DISTINCT di.ingredient_id FROM order_items oi "
        "JOIN orders o ON o.id = oi.order_id JOIN dish_ingredients di ON di.dish_id = oi.dish_id "
        "WHERE o.meal_date = ? AND o.status != 'cancelled' ORDER BY di.ingredient_id LIMIT ?",
        (date, limit),
    )]
    conn.close()
    return ids


def clear(db, date):
    conn = sqlite3.connect(db)
    conn.execute("DELETE FROM purchase_state WHERE meal_date = ?", (date,))
    conn.execute("DELETE FROM purchase_custom WHERE meal_date = ?", (date,))
    conn.commit()
    conn.close()


def scrub(o):
    if isinstance(o, dict):
        return {k: ("<ts>" if k in DYN else scrub(v)) for k, v in o.items()}
    if isinstance(o, list):
        return [scrub(v) for v in o]
    return o


def dump(db, table, date):
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    rows = [dict(r) for r in conn.execute(f"SELECT * FROM {table} WHERE meal_date = ? ORDER BY 1", (date,))]
    conn.close()
    return scrub(rows)


def seed_read_fixture(db, date, ids):
    conn = sqlite3.connect(db)
    if len(ids) >= 2:
        conn.execute(
            "INSERT INTO purchase_state (meal_date, meal_type, ingredient_id, checked, override_amount, note, hidden) "
            "VALUES (?, 'lunch', ?, 1, 600, '多买一点', 0)", (date, ids[0]))
        conn.execute(
            "INSERT INTO purchase_state (meal_date, meal_type, ingredient_id, checked, override_amount, note, hidden) "
            "VALUES (?, 'lunch', ?, 0, NULL, NULL, 1)", (date, ids[1]))
        conn.execute(
            "INSERT INTO purchase_state (meal_date, meal_type, ingredient_id, checked, override_amount, note, hidden) "
            "VALUES (?, 'dinner', ?, 1, NULL, NULL, 0)", (date, ids[0]))
    conn.execute("INSERT INTO purchase_custom (meal_date, meal_type, name, amount_text, checked) VALUES (?, 'lunch', '一次性手套', '1 包', 0)", (date,))
    conn.execute("INSERT INTO purchase_custom (meal_date, meal_type, name, amount_text, checked) VALUES (?, 'dinner', '一次性手套', '1 包', 1)", (date,))
    conn.execute("INSERT INTO purchase_custom (meal_date, meal_type, name, amount_text, checked) VALUES (?, 'breakfast', '牛奶', '2 盒', 0)", (date,))
    conn.commit()
    conn.close()


def main():
    date = pick_date(args.db_node)
    if not date:
        print("夹具库里没有订单，跳过", file=sys.stderr)
        return 2
    ids = ingredient_ids(args.db_node, date)
    if len(ids) < 2:
        print("夹具库里配料不足，跳过", file=sys.stderr)
        return 2

    fails = 0

    # ---------- 阶段 1：读 ----------
    clear(args.db_node, date)
    clear(args.db_rust, date)
    seed_read_fixture(args.db_node, date, ids)
    seed_read_fixture(args.db_rust, date, ids)
    read_cases = [
        f"/api/purchase?mealType=day&date={date}",
        f"/api/purchase?mealType=lunch&date={date}",
        f"/api/purchase?mealType=dinner&date={date}",
        f"/api/purchase?mealType=breakfast&date={date}",
        f"/api/purchase/text?mealType=day&date={date}",
        f"/api/purchase/text?mealType=lunch&date={date}",
        "/api/purchase?date=2026-12-05",
        "/api/purchase?mealType=lunch&date=bad",
    ]
    for path in read_cases:
        s1, b1 = call(args.node, "GET", path)
        s2, b2 = call(args.rust, "GET", path)
        if s1 != s2 or b1 != b2:
            fails += 1
            print(f"FAIL[read] {path} status {s1}/{s2}")
        else:
            print(f"PASS[read] {path}")

    # ---------- 阶段 2：写 ----------
    clear(args.db_node, date)
    clear(args.db_rust, date)
    id1, id2 = ids[0], ids[1]
    steps = [
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "lunch", "ingredientId": id1, "checked": True}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "lunch", "ingredientId": id1, "overrideAmount": 750, "note": "少买"}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "lunch", "ingredientId": id1, "overrideAmount": None}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "lunch", "ingredientId": id1, "overrideAmount": 0}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "day", "ingredientId": id1, "overrideAmount": 300, "checked": True}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "day", "ingredientId": id1, "overrideAmount": None, "note": "总共三天的量"}),
        ("POST", "/api/purchase/hidden", {"mealDate": date, "mealType": "lunch", "ingredientId": id2, "hidden": True}),
        ("POST", "/api/purchase/hidden", {"mealDate": date, "mealType": "lunch", "ingredientId": id2, "hidden": False}),
        ("POST", "/api/purchase/hidden", {"mealDate": date, "mealType": "day", "ingredientId": id2, "hidden": True}),
        ("POST", "/api/purchase/custom", {"mealDate": date, "mealType": "lunch", "name": "一次性手套", "amountText": "1 包"}),
        ("POST", "/api/purchase/custom", {"mealDate": date, "mealType": "day", "name": "牛奶", "amountText": "2 盒"}),
        ("POST", "/api/purchase/custom/state", {"mealDate": date, "mealType": "day", "name": "牛奶", "checked": True}),
        ("POST", "/api/purchase/custom/remove", {"mealDate": date, "mealType": "day", "name": "牛奶"}),
        ("POST", "/api/purchase/custom", {"mealDate": date, "mealType": "lunch", "name": " ", "amountText": ""}),
        ("POST", "/api/purchase/batch-check", {"mealDate": date, "mealType": "lunch", "checked": True}),
        ("POST", "/api/purchase/batch-check", {"mealDate": date, "mealType": "day", "checked": True}),
        ("POST", "/api/purchase/reset", {"mealDate": date, "mealType": "day"}),
        ("PATCH", "/api/purchase/state", {"mealType": "lunch", "ingredientId": id1, "checked": True}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "day", "ingredientId": 999999, "checked": True}),
        ("POST", "/api/purchase/custom/state", {"mealDate": date, "mealType": "lunch", "customId": 0, "checked": True}),
        # 收尾留下非空状态，让表比对真的比到东西
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "lunch", "ingredientId": id1, "overrideAmount": 500, "note": "收尾"}),
        ("PATCH", "/api/purchase/state", {"mealDate": date, "mealType": "dinner", "ingredientId": id2, "checked": True}),
        ("POST", "/api/purchase/custom", {"mealDate": date, "mealType": "lunch", "name": "纸巾", "amountText": "3 包"}),
        ("POST", "/api/purchase/hidden", {"mealDate": date, "mealType": "dinner", "ingredientId": id1, "hidden": True}),
    ]
    for idx, (method, path, body) in enumerate(steps, 1):
        s1, b1 = call(args.node, method, path, body)
        s2, b2 = call(args.rust, method, path, body)
        if s1 != s2 or b1 != b2:
            fails += 1
            print(f"FAIL[write] #{idx} {method} {path} status {s1}/{s2}")
            a = json.dumps(b1, ensure_ascii=False)
            b = json.dumps(b2, ensure_ascii=False)
            for i in range(min(len(a), len(b))):
                if a[i] != b[i]:
                    print("   node:", a[max(0, i - 60):i + 120])
                    print("   rust:", b[max(0, i - 60):i + 120])
                    break
            else:
                print("   node:", a[:200])
                print("   rust:", b[:200])
        else:
            print(f"PASS[write] #{idx} {method} {path} -> {s1}")

    for table in ("purchase_state", "purchase_custom"):
        a = dump(args.db_node, table, date)
        b = dump(args.db_rust, table, date)
        if a == b:
            print(f"PASS 表 {table}（{len(a)} 行一致）")
        else:
            fails += 1
            print(f"FAIL 表 {table}")
            print("   node:", json.dumps(a, ensure_ascii=False)[:500])
            print("   rust:", json.dumps(b, ensure_ascii=False)[:500])

    print(f"==== FAIL {fails}  date={date}")
    return 0 if fails == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
