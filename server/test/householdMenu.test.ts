/**
 * 家庭菜单（v28）：member_id 可空、同餐次唯一、完整替换幂等、
 * 顺延/取消/恢复的冲突、做菜统计的家庭/个人口径。
 */
import './setup.js';
import { strict as assert } from 'node:assert';
import { before, describe, it } from 'node:test';
import { all, get, run } from '../src/db/index.js';
import { ApiError } from '../src/lib/errors.js';
import { addDays, todayString } from '../src/lib/units.js';
import { replaceHouseholdMenu } from '../src/services/householdMenuService.js';
import { deferOrder, listOrders, mealSummary, updateOrderStatus } from '../src/services/orderService.js';
import { buildOverview } from '../src/services/analyticsService.js';

const today = todayString();
const tomorrow = addDays(today, 1);

function httpErrorOf(fn: () => unknown): ApiError {
  try {
    fn();
    throw new Error('预期抛出 ApiError，但没有');
  } catch (error) {
    assert.ok(error instanceof ApiError, `应抛 ApiError，实际 ${String(error)}`);
    return error;
  }
}

before(() => {
  run("INSERT INTO members (id, name, avatar) VALUES (1, '甲', '🙂')");
  run("INSERT INTO ingredients (id, name, category, kcal) VALUES (1, '鸡蛋', '蛋奶', 144)");
  run("INSERT INTO dishes (id, name, emoji, category) VALUES (1, '番茄炒蛋', '🍅', '荤菜')");
  run("INSERT INTO dishes (id, name, emoji, category) VALUES (2, '葱油拌面', '🍜', '主食')");
  run('INSERT INTO dish_ingredients (dish_id, ingredient_id, amount) VALUES (1, 1, 100)');
  run('INSERT INTO dish_ingredients (dish_id, ingredient_id, amount) VALUES (2, 1, 50)');
});

describe('家庭菜单：数据契约与完整替换', () => {
  it('新建后 member_id / member 都是 null，菜品快照正常，摘要按家庭菜单计数', () => {
    const order = replaceHouseholdMenu({
      mealDate: today,
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 1, servings: 2, note: '少辣' }],
    });
    assert.equal(order.member_id, null);
    assert.equal(order.member, null);
    assert.equal(order.items.length, 1);
    assert.equal(order.items[0].name, '番茄炒蛋');
    assert.equal(order.items[0].servings, 2);

    const listed = listOrders({ date: today, mealType: 'dinner' });
    assert.equal(listed[0].member, null);

    const summary = mealSummary(today, 'dinner');
    assert.equal(summary.household_menu_count, 1);
    assert.equal(summary.member_count, 0);
  });

  it('同餐次重复完整替换：同一单、份数不累计、旧菜品被替换', () => {
    const first = replaceHouseholdMenu({
      mealDate: today,
      mealType: 'lunch',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    const second = replaceHouseholdMenu({
      mealDate: today,
      mealType: 'lunch',
      late: true,
      items: [{ dishId: 2, servings: 3, note: '多葱' }],
    });
    assert.equal(second.id, first.id);
    assert.equal(second.items.length, 1);
    assert.equal(second.items[0].name, '葱油拌面');
    assert.equal(second.items[0].servings, 3);
    const rows = all<{ c: number }>('SELECT COUNT(*) AS c FROM orders WHERE meal_date = ? AND meal_type = ? AND member_id IS NULL AND status != \'cancelled\'', today, 'lunch');
    assert.equal(Number(rows[0].c), 1);
  });

  it('待接单可以改；备料中/已完成拒绝改写', () => {
    const order = replaceHouseholdMenu({
      mealDate: tomorrow,
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    updateOrderStatus(order.id, 'cooking');
    const error = httpErrorOf(() =>
      replaceHouseholdMenu({
        mealDate: tomorrow,
        mealType: 'dinner',
        late: true,
        items: [{ dishId: 2, servings: 1 }],
      }),
    );
    assert.equal(error.code, 'HOUSEHOLD_MENU_LOCKED');
  });

  it('expectedUpdatedAt 不一致返回 409，不静默覆盖', () => {
    const order = replaceHouseholdMenu({
      mealDate: tomorrow,
      mealType: 'breakfast',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    const error = httpErrorOf(() =>
      replaceHouseholdMenu({
        mealDate: tomorrow,
        mealType: 'breakfast',
        late: true,
        expectedUpdatedAt: '2000-01-01 00:00:00',
        items: [{ dishId: 2, servings: 1 }],
      }),
    );
    assert.equal(error.code, 'HOUSEHOLD_MENU_CHANGED');
    assert.ok(order.id > 0);
  });
});

describe('家庭菜单：顺延 / 取消 / 恢复', () => {
  it('顺延到已有家庭菜单的餐次返回 409，不覆盖目标菜单', () => {
    const source = replaceHouseholdMenu({
      mealDate: addDays(today, 2),
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    replaceHouseholdMenu({
      mealDate: addDays(today, 3),
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 2, servings: 1 }],
    });
    const error = httpErrorOf(() => deferOrder(source.id, addDays(today, 3)));
    assert.equal(error.code, 'HOUSEHOLD_SLOT_TAKEN');
    const target = get<{ member_id: number | null; id: number }>(
      'SELECT id, member_id FROM orders WHERE meal_date = ? AND meal_type = ? AND member_id IS NULL AND status != \'cancelled\'',
      addDays(today, 3),
      'dinner',
    );
    assert.ok(target);
    assert.equal(target?.member_id, null);
  });

  it('取消后释放餐次；已有新菜单时恢复旧单返回 409', () => {
    const old = replaceHouseholdMenu({
      mealDate: addDays(today, 4),
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    updateOrderStatus(old.id, 'cancelled');
    const fresh = replaceHouseholdMenu({
      mealDate: addDays(today, 4),
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 2, servings: 1 }],
    });
    assert.notEqual(fresh.id, old.id);
    const error = httpErrorOf(() => updateOrderStatus(old.id, 'pending'));
    assert.equal(error.code, 'HOUSEHOLD_SLOT_TAKEN');
  });
});

describe('家庭菜单：做菜统计口径', () => {
  it('家庭做菜记录 member_id 为空；家庭总量包含它，个人排行不记给任何成员', () => {
    const household = replaceHouseholdMenu({
      mealDate: today,
      mealType: 'breakfast',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    updateOrderStatus(household.id, 'cooking', 1);
    const log = get<{ member_id: number | null }>(
      'SELECT member_id FROM cook_logs WHERE order_id = ? ORDER BY id DESC LIMIT 1',
      household.id,
    );
    assert.equal(log?.member_id, null);

    const overview = buildOverview(7);
    assert.ok(overview.cook_totals.cook_count >= 1);
    assert.ok(overview.cook_totals.servings >= 1);
    assert.equal(overview.cook_stats.some((stat) => stat.member_id === null), false);
  });
});
