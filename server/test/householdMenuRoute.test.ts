/** 家庭菜单路由：PUT 完整替换、空成员返回、非法餐次 400 */
import './setup.js';
import { strict as assert } from 'node:assert';
import { after, before, describe, it } from 'node:test';
import { run } from '../src/db/index.js';
import { addDays, todayString } from '../src/lib/units.js';
import { startTestServer, type TestServer } from './testServer.js';

let server: TestServer;
const date = addDays(todayString(), 2);

before(async () => {
  run("INSERT INTO ingredients (id, name, category) VALUES (1, '鸡蛋', '蛋奶')");
  run("INSERT INTO dishes (id, name, emoji, category) VALUES (1, '番茄炒蛋', '🍅', '荤菜')");
  run('INSERT INTO dish_ingredients (dish_id, ingredient_id, amount) VALUES (1, 1, 100)');
  server = await startTestServer();
});

after(() => server.close());

describe('PUT /api/household-menus', () => {
  it('新建与重复替换返回同一张单，订单查询 member 为 null', async () => {
    const first = await fetch(`${server.base}/api/household-menus/${date}/lunch`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ items: [{ dishId: 1, servings: 2 }] }),
    });
    assert.equal(first.status, 200);
    const firstBody = (await first.json()) as { order: { id: number; member_id: number | null; member: unknown } };
    assert.equal(firstBody.order.member_id, null);
    assert.equal(firstBody.order.member, null);

    const second = await fetch(`${server.base}/api/household-menus/${date}/lunch`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ items: [{ dishId: 1, servings: 1 }] }),
    });
    assert.equal(second.status, 200);
    const secondBody = (await second.json()) as { order: { id: number; items: { servings: number }[] } };
    assert.equal(secondBody.order.id, firstBody.order.id);
    assert.equal(secondBody.order.items[0].servings, 1);

    const list = await fetch(`${server.base}/api/orders?date=${date}&mealType=lunch`);
    const listBody = (await list.json()) as { orders: { member: unknown; member_id: number | null }[] };
    assert.equal(listBody.orders[0].member, null);
    assert.equal(listBody.orders[0].member_id, null);
  });

  it('非法餐次返回 400', async () => {
    const response = await fetch(`${server.base}/api/household-menus/${date}/brunch`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ items: [{ dishId: 1, servings: 1 }] }),
    });
    assert.equal(response.status, 400);
  });
});
