#!/usr/bin/env python3
"""收尾批次的双实现差异测试：孤立食材/食材增删、设置页食材复核、notify outbox 与推送、
菜品写接口（含实拍图）、随机/推荐、以及 schema/seed 启动前置。

需要两侧已设置 PUSH_GATEWAY_URL 指向同一个假网关（返回 ok:true + 固定 shortCode），
且两侧 DB 副本里 notify.enabled=true。

用法：
  python3 server/rust/tests/tails_parity.py --db-node PATH --db-rust PATH [--node URL] [--rust URL]
"""
import argparse
import base64
import json
import re
import sqlite3
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

ap = argparse.ArgumentParser()
ap.add_argument("--node", default="http://127.0.0.1:18795")
ap.add_argument("--rust", default="http://127.0.0.1:18796")
ap.add_argument("--db-node", required=True)
ap.add_argument("--db-rust", required=True)
args = ap.parse_args()

DYN = {"created_at", "updated_at", "createdAt", "updatedAt"}


def normalize(o):
    if isinstance(o, dict):
        out = {}
        for k, v in o.items():
            if k in DYN:
                out[k] = "<ts>"
            elif k == "image_url" and isinstance(v, str) and v.startswith("/uploads/dishes/"):
                out[k] = re.sub(r"dish-\d+-\d+\.\w+", "<photo>", v)
            elif k == "dedupe_key" and isinstance(v, str) and v.startswith("manual:"):
                out[k] = "<manual>"
            else:
                out[k] = normalize(v)
        return out
    if isinstance(o, list):
        return [normalize(v) for v in o]
    return o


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
        return status, normalize(json.loads(raw))
    except ValueError:
        return status, {"raw": raw.decode("utf-8", "replace")[:200]}


def dump(db, table, order="id"):
    conn = sqlite3.connect(db)
    conn.row_factory = sqlite3.Row
    rows = [dict(r) for r in conn.execute(f"SELECT * FROM {table} ORDER BY {order}")]
    conn.close()
    return normalize(rows)


def set_flag(db):
    conn = sqlite3.connect(db)
    conn.execute(
        "INSERT INTO settings (key, value) VALUES ('notify.enabled', 'true') "
        "ON CONFLICT(key) DO UPDATE SET value = 'true'"
    )
    conn.commit()
    conn.close()


def main():
    set_flag(args.db_node)
    set_flag(args.db_rust)

    # 1x1 JPEG（最小合法文件头）
    jpeg = base64.b64encode(b"\xff\xd8\xff\xe0" + b"JFIF\x00" + b"\x00" * 20).decode()
    photo_data = f"data:image/jpeg;base64,{jpeg}"

    steps = [
        # 孤立食材 / 食材增删
        ("GET", "/api/purchase/orphans", None),
        ("POST", "/api/purchase/ingredients", {"name": "临时食材A", "category": "其他", "is_pantry": True}),
        ("POST", "/api/purchase/ingredients", {"name": "临时食材A", "category": "其他"}),
        ("POST", "/api/purchase/ingredients", {"name": "", "category": "其他"}),
        ("POST", "/api/purchase/ingredients", {"name": "临时食材B", "category": "调料", "is_pantry": False}),
        ("GET", "/api/purchase/orphans", None),
        ("DELETE", "/api/purchase/ingredients/0", None),
        # 设置页食材复核
        ("GET", "/api/settings/ingredients", None),
        ("PATCH", "/api/settings/ingredients/1", {"is_pantry": True, "price_per_100g": 3.5, "nutrition_source": "manual"}),
        ("PATCH", "/api/settings/ingredients/1", {"nutrition_source": "seed"}),
        ("PATCH", "/api/settings/ingredients/1", {"price_per_100g": -1}),
        ("PATCH", "/api/settings/ingredients/999999", {"is_pantry": True}),
        ("GET", "/api/settings/ingredients", None),
        # notify-outbox 读
        ("GET", "/api/settings/notify-outbox?limit=20", None),
        ("GET", "/api/settings/notify-outbox?limit=0", None),
        ("GET", "/api/settings/notify-outbox?limit=bad", None),
        ("GET", "/api/settings/notify-outbox?limit=1000", None),
        # 菜品写
        ("POST", "/api/dishes", {
            "name": "Rust 测试菜", "category": "荤菜", "spicy": 1, "difficulty": 2,
            "minutes": 25, "baseServings": 3, "emoji": "🍲", "description": " 临时简介 ",
            "tags": ["家常", "家常", "  "], "steps": [" 第一步 ", "", "第二步"],
            "mealTypes": ["dinner", "lunch", "lunch"],
            "ingredients": [{"name": "番茄炒蛋用蛋", "amount": 100, "required": False}],
            "newIngredients": [{
                "name": "番茄炒蛋用蛋", "category": "肉禽蛋", "buyUnit": "个",
                "buyFactor": 50, "isPantry": False, "kcal": 155, "protein": 20,
                "fat": 8, "carb": 1, "sodium": 40, "fiber": 0, "price": 2.5,
            }],
        }),
        ("POST", "/api/dishes", {"name": "Rust 测试菜", "category": "荤菜", "ingredients": [{"name": "番茄炒蛋用蛋", "amount": 10}]}),
        ("POST", "/api/dishes", {"name": "坏分类菜", "category": "不存在", "ingredients": [{"name": "番茄炒蛋用蛋", "amount": 10}]}),
        ("POST", "/api/dishes", {"name": "坏配料菜", "category": "荤菜", "ingredients": []}),
        ("GET", "/api/dishes?includeInactive=1", None),
        # 通知：订单创建（notify.enabled=true）
        ("POST", "/api/orders", {"memberId": 1, "mealType": "dinner", "mealDate": "2026-12-06", "late": True, "clientToken": "tails-1", "items": [{"dishId": 1, "servings": 2}]}),
    ]

    fails = 0
    created_orphan_ids = {}
    created_dish_ids = {}
    created_order_ids = {}
    created_ingredient_ids = {}

    for idx, (method, path, body) in enumerate(steps, 1):
        s1, b1 = call(args.node, method, path, body)
        s2, b2 = call(args.rust, method, path, body)
        if idx == 2:  # 新建孤立食材
            created_orphan_ids["node"] = b1.get("ingredient", {}).get("id")
            created_orphan_ids["rust"] = b2.get("ingredient", {}).get("id")
        if idx == 18:  # 新建菜品
            created_dish_ids["node"] = b1.get("dish", {}).get("id")
            created_dish_ids["rust"] = b2.get("dish", {}).get("id")
            created_ingredient_ids["node"] = (
                b1.get("dish", {}).get("ingredients", [{}])[0].get("ingredient_id")
            )
            created_ingredient_ids["rust"] = (
                b2.get("dish", {}).get("ingredients", [{}])[0].get("ingredient_id")
            )
        if idx == 23:
            created_order_ids["node"] = b1.get("order", {}).get("id")
            created_order_ids["rust"] = b2.get("order", {}).get("id")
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
            print(f"PASS #{idx} {method} {path} -> {s1}")

    # 删除刚建的孤立食材（两侧各自的 id）
    for side, (base, oid) in {"node": (args.node, created_orphan_ids["node"]), "rust": (args.rust, created_orphan_ids["rust"])}.items():
        s, b = call(base, "DELETE", f"/api/purchase/ingredients/{oid}")
        print(f"PASS 删除孤立食材 {side} -> {s}")
    s1, b1 = call(args.node, "DELETE", f"/api/purchase/ingredients/{created_orphan_ids['node']}")
    s2, b2 = call(args.rust, "DELETE", f"/api/purchase/ingredients/{created_orphan_ids['rust']}")
    if s1 != s2 or b1 != b2:
        fails += 1
        print("FAIL 重复删除孤立食材")

    # 删除被菜谱引用的食材 -> 409
    s1, b1 = call(args.node, "DELETE", "/api/purchase/ingredients/1")
    s2, b2 = call(args.rust, "DELETE", "/api/purchase/ingredients/1")
    if s1 != s2 or b1 != b2:
        fails += 1
        print(f"FAIL 删除在用食材 {s1}/{s2}")
    else:
        print(f"PASS 删除在用食材 -> {s1}")

    # 菜品 PATCH / 配料 / 实拍图 / 删除（使用两侧各自的 dish id）
    dish_steps = [
        ("PATCH", "{id}", {"name": "Rust 测试菜改名", "category": "素菜", "spicy": 2, "tags": ["清淡"], "steps": "一行\r\n两行", "active": False, "seasonMonths": [12, 1, 1], "hideUntil": "2027-01", "mealTypes": ["lunch"]}),
        ("PATCH", "{id}", {}),
        ("PATCH", "{id}", {"hideUntil": "2027-13"}),
        ("PUT", "{id}/ingredients", {"ingredients": [{"name": "番茄炒蛋用蛋", "amount": 120, "required": True}]}),
        ("PATCH", "{id}/ingredients/{iid}", {"required": False}),
        ("PATCH", "{id}/ingredients/{iid}", {"required": "yes"}),
        ("POST", "{id}/photo", {"data": photo_data}),
        ("POST", "{id}/photo", {"data": "data:image/jpeg;base64,AAAA"}),
        ("DELETE", "{id}/photo", None),
        ("GET", "/api/dishes?includeInactive=1", None),
        ("DELETE", "{id}", None),
        ("DELETE", "{id}", None),
        ("GET", "/api/dishes/random?count=3&mealType=lunch", None),
        ("GET", "/api/dishes/recommend?headcount=4&mealType=dinner", None),
    ]
    for idx, (method, path_tpl, body) in enumerate(dish_steps, 100):
        absolute = path_tpl.startswith("/")
        p1 = path_tpl.replace("{id}", str(created_dish_ids["node"])).replace(
            "{iid}", str(created_ingredient_ids["node"])
        )
        p2 = path_tpl.replace("{id}", str(created_dish_ids["rust"])).replace(
            "{iid}", str(created_ingredient_ids["rust"])
        )
        full1 = p1 if absolute else "/api/dishes/" + p1
        full2 = p2 if absolute else "/api/dishes/" + p2
        s1, b1 = call(args.node, method, full1, body)
        s2, b2 = call(args.rust, method, full2, body)
        # 随机/推荐：只比状态码与顶层结构（结果本身是随机的）
        if path_tpl.startswith("/api/dishes/random") or path_tpl.startswith("/api/dishes/recommend"):
            def shape(x):
                if not isinstance(x, dict):
                    return x
                out = {}
                for k, v in x.items():
                    if k == "dishes":
                        out[k] = {"array": isinstance(v, list), "len": len(v)}
                    elif k == "per_serving_kcal":
                        # 由随机挑中的菜累加而来，两侧都合法但不会相同
                        out[k] = "<random>"
                    else:
                        out[k] = v
                return out
            ok = s1 == s2 and shape(b1) == shape(b2)
            if not ok:
                fails += 1
                print(f"FAIL #{idx} {method} {path_tpl} 形状不一致 {s1}/{s2} {shape(b1)} vs {shape(b2)}")
            else:
                print(f"PASS #{idx} {method} {path_tpl} -> {s1}（形状，结果随机）")
            continue
        if s1 != s2 or b1 != b2:
            fails += 1
            print(f"FAIL #{idx} {method} {path_tpl} status {s1}/{s2}")
            a = json.dumps(b1, ensure_ascii=False)
            b = json.dumps(b2, ensure_ascii=False)
            for i in range(min(len(a), len(b))):
                if a[i] != b[i]:
                    print("   node:", a[max(0, i - 60):i + 160])
                    print("   rust:", b[max(0, i - 60):i + 160])
                    break
            else:
                print("   node:", a[:240])
                print("   rust:", b[:240])
        else:
            print(f"PASS #{idx} {method} {path_tpl} -> {s1}")

    # 通知：幂等重放 / 家庭菜单 / 摘要 / 顺延
    time.sleep(0.4)
    notify_steps = [
        ("POST", "/api/orders", {"memberId": 1, "mealType": "dinner", "mealDate": "2026-12-06", "late": True, "clientToken": "tails-1", "items": [{"dishId": 1}]}),
        ("PUT", "/api/household-menus/2026-12-07/dinner", {"items": [{"dishId": 2, "servings": 1}]}),
        ("POST", "/api/household-menus/notify-summary", {"groups": [{"mealDate": "2026-12-08", "mealType": "lunch", "dishCount": 2, "servings": 3}]}),
        ("POST", "/api/household-menus/notify-summary", {"groups": [{"mealDate": "2020-01-01", "mealType": "lunch", "dishCount": 1, "servings": 1}]}),
        ("GET", "/api/settings/notify-outbox?limit=50", None),
    ]
    for idx, (method, path, body) in enumerate(notify_steps, 200):
        s1, b1 = call(args.node, method, path, body)
        s2, b2 = call(args.rust, method, path, body)
        if s1 != s2 or b1 != b2:
            fails += 1
            print(f"FAIL #{idx} {method} {path} status {s1}/{s2}")
            a = json.dumps(b1, ensure_ascii=False)
            b = json.dumps(b2, ensure_ascii=False)
            print("   node:", a[:400])
            print("   rust:", b[:400])
        else:
            print(f"PASS #{idx} {method} {path} -> {s1}")

    time.sleep(0.6)
    for table, order in (
        ("ingredients", "id"),
        ("dishes", "id"),
        ("dish_ingredients", "id"),
        ("notify_outbox", "id"),
        ("purchase_custom", "id"),
    ):
        a = dump(args.db_node, table, order)
        b = dump(args.db_rust, table, order)
        if a == b:
            print(f"PASS 表 {table}（{len(a)} 行一致）")
        else:
            fails += 1
            print(f"FAIL 表 {table}")
            print("   node:", json.dumps(a, ensure_ascii=False)[:800])
            print("   rust:", json.dumps(b, ensure_ascii=False)[:800])

    print(f"==== FAIL {fails}")
    return 0 if fails == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
