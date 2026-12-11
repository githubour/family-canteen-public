/**
 * 迁移夹具生成器，供 migration_parity.py 调用。
 *
 *   create <db> <version>  建到 v9 → 插入公开三菜夹具 → 用 Node 迁移到 <version>
 *   migrate <db>           用 Node 的 runMigrations 升到最新
 *   expect                 输出公开三菜的种子期望（JSON），供 Python 断言
 *
 * 夹具只用公开种子三菜（导出时不会被私有菜名污染），另加一道不在种子里的
 * 「测试自定义菜」验证 v13/v16 不会误改用户数据。
 *
 * 版本选择：数据在 v9 schema 上插入，再用 Node 迁到目标版本，保证目标版本里
 * 已有 v10/v13/... 的回填结果——这才是真实旧库的样子。测试只比较「目标版本之后」
 * 的迁移：v9 测 v10/v13/v16/v21，v12 测 v13 起，v15 测 v16 起，v20 测 v21。
 */
import { DatabaseSync } from 'node:sqlite';
import { MIGRATIONS, runMigrations } from '../../src/db/migrations.ts';
import { SEED_DISHES } from '../../src/db/seed/dishes.ts';

const PUBLIC_DISHES = ['番茄炒蛋', '葱油拌面', '紫菜蛋花汤'];
const CUSTOM_DISH = '测试自定义菜';

function publicDishes() {
  return PUBLIC_DISHES.map((name) => {
    const dish = SEED_DISHES.find((d) => d.name === name);
    if (!dish) throw new Error(`公开种子缺少菜品：${name}`);
    return dish;
  });
}

/** 复刻 runMigrations 的循环，只应用 (after, until] 区间的版本。 */
function applyRange(db: DatabaseSync, after: number, until: number): void {
  for (const migration of MIGRATIONS) {
    if (migration.version <= after || migration.version > until) continue;
    const foreignKeysOff = migration.foreignKeys === 'off';
    if (foreignKeysOff) db.exec('PRAGMA foreign_keys = OFF');
    db.exec('BEGIN');
    try {
      if (migration.sql.trim().length > 0) db.exec(migration.sql);
      for (const statement of migration.statements ?? []) {
        db.prepare(statement.sql).run(...(statement.params ?? []));
      }
      db.prepare('INSERT INTO schema_version (version) VALUES (?)').run(migration.version);
      db.exec('COMMIT');
    } catch (error) {
      db.exec('ROLLBACK');
      throw error;
    } finally {
      if (foreignKeysOff) db.exec('PRAGMA foreign_keys = ON');
    }
  }
}

function createFixture(dbPath: string, target: number): void {
  const db = new DatabaseSync(dbPath);
  db.exec('PRAGMA foreign_keys = ON');
  db.exec(`CREATE TABLE IF NOT EXISTS schema_version (
    version INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL DEFAULT (datetime('now','localtime'))
  );`);

  // 1. v9 是夹具的基座：此时还没有 steps / image_url / meal_types / required。
  applyRange(db, 0, 9);

  db.prepare("INSERT INTO members (name, role) VALUES ('夹具成员', 'admin')").run();

  const dishes = publicDishes();
  const ingredientNames = Array.from(
    new Set([...dishes.flatMap((d) => d.ingredients.map(([name]) => name)), '测试食材']),
  );
  for (const name of ingredientNames) {
    db.prepare('INSERT INTO ingredients (name, kcal) VALUES (?, 100)').run(name);
  }

  const insertDish = (dish: {
    name: string;
    category: string;
    spicy: number;
    tags: string[];
    minutes: number;
    difficulty: number;
    baseServings: number;
    description?: string;
    fried?: boolean;
  }, emoji: string) => {
    db.prepare(`INSERT INTO dishes
      (name, category, spicy, tags, cook_minutes, difficulty, base_servings, emoji, description, is_fried, active)
      VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1)`)
      .run(
        dish.name, dish.category, dish.spicy, JSON.stringify(dish.tags), dish.minutes,
        dish.difficulty, dish.baseServings, emoji, dish.description ?? null,
        dish.fried ? 1 : 0,
      );
    return Number(db.prepare('SELECT id FROM dishes WHERE name = ?').get(dish.name)!.id);
  };

  for (const dish of dishes) {
    const dishId = insertDish(dish, '❓');
    for (const [name, amount] of dish.ingredients) {
      const ingredientId = Number(
        db.prepare('SELECT id FROM ingredients WHERE name = ?').get(name)!.id,
      );
      db.prepare(`INSERT INTO dish_ingredients
        (dish_id, ingredient_id, amount, unit, note) VALUES (?, ?, ?, 'g', NULL)`)
        .run(dishId, ingredientId, amount);
    }
  }

  const customId = insertDish(
    {
      name: CUSTOM_DISH, category: '荤菜', spicy: 0, tags: ['自定义'],
      minutes: 10, difficulty: 1, baseServings: 1,
    },
    '🧪',
  );
  const customIngredientId = Number(
    db.prepare("SELECT id FROM ingredients WHERE name = '测试食材'").get()!.id,
  );
  db.prepare(`INSERT INTO dish_ingredients
    (dish_id, ingredient_id, amount, unit, note) VALUES (?, ?, 50, 'g', NULL)`)
    .run(customId, customIngredientId);

  // 2. 用 Node 迁移到目标版本，让目标版本带上真实的 v10/v13/... 结果。
  applyRange(db, 9, target);

  // 3. 模拟目标版本之后、下一版迁移之前用户手改的数据。
  if (target >= 10) {
    db.prepare("UPDATE dishes SET steps = '自有做法' WHERE name = ?").run(CUSTOM_DISH);
  }
  if (target >= 15) {
    db.prepare("UPDATE dishes SET meal_types = '[\"breakfast\"]' WHERE name = ?").run(CUSTOM_DISH);
    // 模拟用户在 v15 之后手动标过餐别：v16 必须保留，不能覆盖。
    db.prepare("UPDATE dishes SET meal_types = '[\"breakfast\"]' WHERE name = '番茄炒蛋'").run();
  }
  if (target >= 20) {
    // 模拟用户手动把「鸡蛋」标成可选：v21 只动种子 optionals，不应碰它。
    db.prepare(`UPDATE dish_ingredients SET required = 0
                WHERE dish_id = (SELECT id FROM dishes WHERE name = '紫菜蛋花汤')
                  AND ingredient_id = (SELECT id FROM ingredients WHERE name = '鸡蛋')`).run();
  }

  db.close();
}

function expectJson(): string {
  return JSON.stringify({
    dishes: publicDishes().map((dish) => ({
      name: dish.name,
      emoji: dish.emoji,
      steps: dish.steps.join('\n'),
      mealTypes: JSON.stringify(dish.mealTypes),
      optionals: dish.optionals ?? [],
    })),
    customDish: CUSTOM_DISH,
  });
}

const [mode, dbPath, version] = process.argv.slice(2);
if (mode === 'create' && dbPath && version) {
  createFixture(dbPath, Number(version));
} else if (mode === 'migrate' && dbPath) {
  const db = new DatabaseSync(dbPath);
  db.exec('PRAGMA foreign_keys = ON');
  runMigrations(db);
  db.close();
} else if (mode === 'expect') {
  console.log(expectJson());
} else {
  console.error('用法：migration_fixture.ts create <db> <version> | migrate <db> | expect');
  process.exit(2);
}
