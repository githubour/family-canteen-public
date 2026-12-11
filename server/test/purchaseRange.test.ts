/**
 * 跨日采购：同一食材在多日期/多餐次合并、勾选与改量按来源扇出写回，
 * 切范围不清已有日级状态。
 */
import './setup.js';
import { strict as assert } from 'node:assert';
import { after, before, describe, it } from 'node:test';
import { run } from '../src/db/index.js';
import { addDays, todayString } from '../src/lib/units.js';
import { replaceHouseholdMenu } from '../src/services/householdMenuService.js';
import {
  buildPurchaseList,
  buildRangePurchaseList,
  setRangePurchaseHidden,
  setRangePurchaseState,
} from '../src/services/purchaseService.js';
import { startTestServer, type TestServer } from './testServer.js';

const day1 = addDays(todayString(), 1);
const day2 = addDays(todayString(), 2);
const day3 = addDays(todayString(), 3);
let server: TestServer;

before(async () => {
  run("INSERT INTO ingredients (id, name, category, kcal, buy_unit, buy_factor) VALUES (1, '鸡蛋', '蛋奶', 144, 'g', 1)");
  run("INSERT INTO dishes (id, name, emoji, category) VALUES (1, '番茄炒蛋', '🍅', '荤菜')");
  run("INSERT INTO dishes (id, name, emoji, category) VALUES (2, '葱油拌面', '🍜', '主食')");
  run('INSERT INTO dish_ingredients (dish_id, ingredient_id, amount) VALUES (1, 1, 100)');
  run('INSERT INTO dish_ingredients (dish_id, ingredient_id, amount) VALUES (2, 1, 50)');

  replaceHouseholdMenu({
    mealDate: day1,
    mealType: 'lunch',
    late: true,
    items: [{ dishId: 1, servings: 2 }],
  });
  replaceHouseholdMenu({
    mealDate: day2,
    mealType: 'dinner',
    late: true,
    items: [{ dishId: 2, servings: 1 }],
  });
  server = await startTestServer();
});

after(() => server.close());

describe('跨日采购', () => {
  it('同一食材跨日期合并总量，并保留来源日期/餐次', () => {
    const list = buildRangePurchaseList(day1, day3);
    const egg = list.to_buy.find((item) => item.ingredient_id === 1);
    assert.ok(egg);
    assert.equal(egg?.amount, 250);
    assert.deepEqual(
      egg?.usage_dates.map((usage) => [usage.date, usage.meals.join(','), usage.amount]),
      [
        [day1, 'lunch', 200],
        [day2, 'dinner', 50],
      ],
    );
  });

  it('范围勾选扇出到各日期餐次，日视图同步', () => {
    setRangePurchaseState({ from: day1, to: day3, ingredientId: 1, checked: true });
    assert.equal(buildPurchaseList(day1, 'lunch').to_buy[0].checked, true);
    assert.equal(buildPurchaseList(day2, 'dinner').to_buy[0].checked, true);
    const list = buildRangePurchaseList(day1, day3);
    assert.equal(list.checked_count, 1);
  });

  it('范围改量按来源比例分摊，切范围后日级状态还在', () => {
    setRangePurchaseState({ from: day1, to: day3, ingredientId: 1, overrideAmount: 300 });
    assert.equal(buildPurchaseList(day1, 'lunch').to_buy[0].amount, 240);
    assert.equal(buildPurchaseList(day2, 'dinner').to_buy[0].amount, 60);
    assert.equal(buildRangePurchaseList(day1, day3).to_buy[0].amount, 300);

    // 只买第二天：范围变了，但已有的日级改量不清
    const subrange = buildRangePurchaseList(day2, day2);
    assert.equal(subrange.to_buy[0].amount, 60);
    assert.equal(subrange.to_buy[0].overridden, true);
  });

  it('范围隐藏写回所有来源；无菜单日期不产生条目', () => {
    setRangePurchaseHidden(day1, day3, 1, true);
    assert.equal(buildRangePurchaseList(day1, day3).hidden.length, 1);
    setRangePurchaseHidden(day1, day3, 1, false);
    assert.equal(buildRangePurchaseList(day1, day3).hidden.length, 0);

    const empty = buildRangePurchaseList(addDays(day3, 1), addDays(day3, 1));
    assert.equal(empty.total, 0);
    assert.equal(empty.generated_from, 0);
  });

  it('同一日期多餐次共享食材：按日期折叠，餐次列全', () => {
    const day4 = addDays(day3, 1);
    replaceHouseholdMenu({
      mealDate: day4,
      mealType: 'lunch',
      late: true,
      items: [{ dishId: 1, servings: 1 }],
    });
    replaceHouseholdMenu({
      mealDate: day4,
      mealType: 'dinner',
      late: true,
      items: [{ dishId: 2, servings: 1 }],
    });
    const list = buildRangePurchaseList(day4, day4);
    const egg = list.to_buy.find((item) => item.ingredient_id === 1);
    assert.ok(egg);
    assert.deepEqual(egg?.usage_dates, [{ date: day4, meals: ['lunch', 'dinner'], amount: 150 }]);
  });

  it('HTTP 路由：范围读取与勾选扇出', async () => {
    const read = await fetch(`${server.base}/api/purchase/range?from=${day1}&to=${day3}`);
    assert.equal(read.status, 200);
    const readBody = (await read.json()) as { list: { meal_type: string; to_buy: unknown[] } };
    assert.equal(readBody.list.meal_type, 'range');
    assert.ok(readBody.list.to_buy.length > 0);

    const patch = await fetch(`${server.base}/api/purchase/range/state`, {
      method: 'PATCH',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ from: day1, to: day3, ingredientId: 1, checked: false }),
    });
    assert.equal(patch.status, 200);
    const patchBody = (await patch.json()) as { list: { checked_count: number } };
    assert.equal(patchBody.list.checked_count, 0);
  });
});
