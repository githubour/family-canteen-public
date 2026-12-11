/**
 * 冰箱库存服务：家里现成有哪些食材，点菜页据此把带库存的菜排到前面。
 * 登记条目带食材名与分类，前端展示库存芯片时不用再查一次食材表。
 * 写入与 SSE 广播同层：任何写动作后统一一条 broadcast('fridge:updated')。
 */
import { all, get, run, transaction } from '../db/index.js';
import { badRequest } from '../lib/errors.js';
import { broadcast } from '../lib/sse.js';
import type { FridgeStockItem } from '../types.js';

export function listFridgeStock(): FridgeStockItem[] {
  return all(
    `SELECT fs.ingredient_id, i.name, i.category
       FROM fridge_stock fs JOIN ingredients i ON i.id = fs.ingredient_id
      ORDER BY fs.created_at DESC, fs.ingredient_id DESC`,
  );
}

/** 登记一样冰箱里有的食材；重复登记幂等（库存是个集合）。ingredientId 已由路由归一。 */
export function addFridgeStock(ingredientId: number): FridgeStockItem[] {
  const ingredient = get('SELECT id FROM ingredients WHERE id = ?', ingredientId);
  if (!ingredient) throw badRequest('食材不存在，刷新后再试');
  run('INSERT OR IGNORE INTO fridge_stock (ingredient_id) VALUES (?)', ingredientId);
  broadcast('fridge:updated', {});
  return listFridgeStock();
}

/** 撤掉一样（用完了 / 记错了）。ingredientId 已由路由归一。 */
export function removeFridgeStock(ingredientId: number): FridgeStockItem[] {
  run('DELETE FROM fridge_stock WHERE ingredient_id = ?', ingredientId);
  broadcast('fridge:updated', {});
  return listFridgeStock();
}

/** 一键清空：库存消化完，点菜页回到普通排序 */
export function clearFridgeStock(): FridgeStockItem[] {
  run('DELETE FROM fridge_stock');
  broadcast('fridge:updated', {});
  return listFridgeStock();
}

/**
 * 批量登记 / 撤掉——给「说一句话整理库存」的草稿确认用。add / remove 已由路由归一
 * （非正整数剔除、去重、上限 100）。
 *
 * 为什么要一个批量端点而不是让前端循环调单条：
 *   · 一次整理是**一件事**，半途失败会留下一个谁也不认识的中间状态；包进同一个事务后
 *     要么全成要么全不成，草稿还在屏幕上，重试即可（两个动作本身也都是幂等的）；
 *   · 一条 SSE 广播就够，不会因为一次确认给所有设备推十几条 fridge:updated。
 * 与 POST /api/purchase/batch-check 同一套路。
 */
export function batchUpdateFridgeStock(add: number[], remove: number[]): FridgeStockItem[] {
  if (add.length === 0 && remove.length === 0) throw badRequest('没有要改的食材');

  // 外键能拦住不存在的 id，但那会以 500 冒出来；这里先挡一道，给一句能看懂的话
  const wanted = [...new Set([...add, ...remove])];
  const placeholders = wanted.map(() => '?').join(',');
  const known = new Set(
    all<{ id: number }>(`SELECT id FROM ingredients WHERE id IN (${placeholders})`, ...wanted).map((row) => row.id),
  );
  const missing = wanted.filter((id) => !known.has(id));
  if (missing.length > 0) throw badRequest(`有 ${missing.length} 样食材已经不在食材库里了，刷新后再试`);

  // 顺序有意为之：先删后插。这样万一同一个 id 既在 add 又在 remove（草稿前端不会这么发，
  // 但接口是公开的），最终结果是「有」——与提示词那条「宁可多登记一样，也不要错删」保持一致。
  transaction(() => {
    for (const id of remove) run('DELETE FROM fridge_stock WHERE ingredient_id = ?', id);
    for (const id of add) run('INSERT OR IGNORE INTO fridge_stock (ingredient_id) VALUES (?)', id);
  });
  broadcast('fridge:updated', {});
  return listFridgeStock();
}
