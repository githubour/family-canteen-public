#!/usr/bin/env python3
"""Rust 迁移器与 Node 迁移器的差异测试（路线图 P0：点菜迁移数据回填）。

对 v9 / v12 / v15 / v20 四个旧版本夹具，分别用 Node 的 runMigrations 和
Rust 的 `--init-db` 升到 v28，逐表比较；并显式断言 v10/v13/v16/v21 的回填结果
与「用户改过的值不被覆盖」。

用法（在 family-canteen 仓根）：
  (cd server/rust && cargo build)
  python3 server/rust/tests/migration_parity.py
"""
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", "..", ".."))
FIXTURE = os.path.join(REPO, "server", "rust", "tests", "migration_fixture.ts")
BIN = os.environ.get("MEALTIME_BIN", os.path.join(REPO, "server", "rust", "target", "debug", "mealtime-server"))
if not os.path.exists(BIN):
    alt = os.path.join(REPO, "server", "rust", "target", "release", "mealtime-server")
    if os.path.exists(alt):
        BIN = alt
    else:
        sys.exit(f"缺少 Rust 二进制：{BIN}\n先跑：cd server/rust && cargo build")

VERSIONS = [9, 12, 15, 20]
PUBLIC = ["番茄炒蛋", "葱油拌面", "紫菜蛋花汤"]
CUSTOM = "测试自定义菜"


def run(cmd, **kw):
    result = subprocess.run(cmd, cwd=REPO, capture_output=True, text=True, **kw)
    if result.returncode != 0:
        print("命令失败：", " ".join(cmd), file=sys.stderr)
        print(result.stdout, file=sys.stderr)
        print(result.stderr, file=sys.stderr)
        raise SystemExit(1)
    return result.stdout


def tsx(*args):
    return run(["npx", "tsx", FIXTURE, *args])


def rows(db_path, sql):
    conn = sqlite3.connect(db_path)
    try:
        return conn.execute(sql).fetchall()
    finally:
        conn.close()


def compare(version, node_db, rust_db, expected):
    problems = []
    checks = [
        ("schema_version", "SELECT version FROM schema_version ORDER BY version"),
        ("dishes", "SELECT id, name, emoji, steps, meal_types, category, tags, active FROM dishes ORDER BY id"),
        ("dish_ingredients", "SELECT id, dish_id, ingredient_id, amount, unit, note, required FROM dish_ingredients ORDER BY id"),
        ("ingredients", "SELECT id, name FROM ingredients ORDER BY id"),
        ("members", "SELECT id, name FROM members ORDER BY id"),
    ]
    for label, sql in checks:
        a = rows(node_db, sql)
        b = rows(rust_db, sql)
        if a != b:
            problems.append(f"{label} 不一致\n  node={a}\n  rust={b}")
    if not problems:
        versions = [v for (v,) in rows(rust_db, "SELECT version FROM schema_version ORDER BY version")]
        if versions != [1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 23, 24, 25, 26, 27, 28]:
            problems.append(f"schema_version 序列异常：{versions}")

    # 显式断言回填内容（不只比 Node==Rust，防止两边一起错）。
    dish_rows = {r[1]: r for r in rows(rust_db, "SELECT id, name, emoji, steps, meal_types FROM dishes")}
    for dish in expected["dishes"]:
        got = dish_rows.get(dish["name"])
        if not got:
            problems.append(f"缺少菜品 {dish['name']}")
            continue
        _, _, emoji, steps, meal_types = got
        if emoji != dish["emoji"]:
            problems.append(f"{dish['name']} emoji={emoji!r} 期望 {dish['emoji']!r}")
        if steps != dish["steps"]:
            problems.append(f"{dish['name']} steps={steps!r} 期望 {dish['steps']!r}")
        if version >= 15 and dish["name"] == "番茄炒蛋":
            # 夹具在 v15 之后模拟用户手标餐别，v16 必须保留。
            if meal_types != '["breakfast"]':
                problems.append(f"番茄炒蛋 meal_types={meal_types!r}，用户编辑被 v16 覆盖")
        elif meal_types != dish["mealTypes"]:
            problems.append(f"{dish['name']} meal_types={meal_types!r} 期望 {dish['mealTypes']!r}")
        for optional in dish["optionals"]:
            row = rows(
                rust_db,
                f"""SELECT required FROM dish_ingredients
                    WHERE dish_id = (SELECT id FROM dishes WHERE name = '{dish['name']}')
                      AND ingredient_id = (SELECT id FROM ingredients WHERE name = '{optional}')""",
            )
            if not row or row[0][0] != 0:
                problems.append(f"{dish['name']} 的可选食材 {optional} required 未回填为 0（{row}）")

    custom = dish_rows.get(CUSTOM)
    if not custom:
        problems.append(f"缺少自定义菜 {CUSTOM}")
    else:
        _, _, emoji, steps, meal_types = custom
        if emoji != "🧪":
            problems.append(f"自定义菜 emoji 被 v13 改成了 {emoji!r}")
        if steps != ("自有做法" if version >= 10 else ""):
            problems.append(f"自定义菜 steps={steps!r}")
        if meal_types != ('["breakfast"]' if version >= 15 else "[]"):
            problems.append(f"自定义菜 meal_types={meal_types!r}")

    if version >= 20:
        row = rows(
            rust_db,
            """SELECT required FROM dish_ingredients
               WHERE dish_id = (SELECT id FROM dishes WHERE name = '紫菜蛋花汤')
                 AND ingredient_id = (SELECT id FROM ingredients WHERE name = '鸡蛋')""",
        )
        if not row or row[0][0] != 0:
            problems.append(f"用户手动改的「紫菜蛋花汤/鸡蛋 required=0」被 v21 覆盖（{row}）")

    return problems


def main():
    expected = json.loads(tsx("expect"))
    total = 0
    failed = 0
    for version in VERSIONS:
        total += 1
        with tempfile.TemporaryDirectory(prefix=f"migrate-v{version}-") as tmp:
            fixture = os.path.join(tmp, "fixture.db")
            node_db = os.path.join(tmp, "node.db")
            rust_db = os.path.join(tmp, "rust.db")
            tsx("create", fixture, str(version))
            shutil.copy2(fixture, node_db)
            shutil.copy2(fixture, rust_db)
            tsx("migrate", node_db)
            run([BIN, "--init-db", rust_db])
            problems = compare(version, node_db, rust_db, expected)
            if problems:
                failed += 1
                print(f"FAIL v{version} → v28")
                for problem in problems:
                    print("  -", problem)
            else:
                print(f"ok   v{version} → v28（Node / Rust 逐表一致，回填断言通过）")
    print(f"\n通过 {total - failed} / {total}")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
