/**
 * 家庭菜单：一份菜单 = 一个 (meal_date, meal_type)，没有个人归属。
 *
 * 数据仍落在 orders / order_items：orders.member_id = NULL 表示家庭菜单，
 * 菜品快照沿用 createOrder 的同一套机制。接口按「餐次」完整替换：
 * 同一日期餐次重复调用不会累计份数；已进入备料中/已完成的菜单拒绝改写。
 */
import { get, run, transaction } from '../db/index.js';
import { buildOrderSnapshots, getDishesByIds } from './dishService.js';
import { broadcast } from '../lib/sse.js';
import { badRequest, conflict, notFound } from '../lib/errors.js';
import { createLogger } from '../lib/logger.js';
import { nowHHmm, todayString } from '../lib/units.js';
import {
  MEAL_LABEL,
  MEAL_TYPES,
  MAX_HEADCOUNT,
  isValidISODate,
  type MealType,
  type Order,
  type OrderRow,
} from '../types.js';
import { getCutoff, getDefaultHeadcount } from './settingsService.js';
import { sendNotification } from './notifyService.js';
import { getOrderById, isUniqueConstraintError } from './orderService.js';

const log = createLogger('household-menu');

export interface HouseholdMenuItemInput {
  dishId: number;
  servings?: number;
  note?: string;
}

export interface ReplaceHouseholdMenuInput {
  mealDate: string;
  mealType: MealType;
  headcount?: number;
  note?: string;
  /** 已过当天截单时间时，用户确认后置 true */
  late?: boolean;
  /** 编辑已存在的待接单菜单时带上打开时的 updated_at；不一致返回 409，避免静默覆盖别人刚改的内容 */
  expectedUpdatedAt?: string;
  /** false = 批量提交时先不发；由前端在整批结束后发一条摘要 */
  notify?: boolean;
  items: HouseholdMenuItemInput[];
}

function normalizeHeadcount(value: unknown): number {
  const requested = Number(value);
  const fallback = getDefaultHeadcount();
  const n = Number.isFinite(requested) ? requested : fallback;
  return Math.min(Math.max(Math.round(n), 1), MAX_HEADCOUNT);
}

function normalizeItems(items: HouseholdMenuItemInput[]): Map<number, { servings: number; note: string | null }> {
  if (!Array.isArray(items) || items.length === 0) throw badRequest('请至少安排一道菜');
  const merged = new Map<number, { servings: number; note: string | null }>();
  for (const item of items) {
    const dishId = Number(item.dishId);
    if (!Number.isInteger(dishId) || dishId <= 0) throw badRequest('菜品 id 不对');
    const rawServings = Number(item.servings ?? 1);
    const servings = Number.isFinite(rawServings) ? Math.min(Math.max(Math.round(rawServings), 1), 20) : 1;
    const note = item.note?.trim() || null;
    const previous = merged.get(dishId);
    if (previous) {
      previous.servings = Math.min(previous.servings + servings, 20);
      if (!previous.note) previous.note = note;
    } else {
      merged.set(dishId, { servings, note });
    }
  }
  return merged;
}

function validateDishes(ids: number[]): void {
  const dishes = getDishesByIds(ids);
  for (const id of ids) {
    const dish = dishes.get(id);
    if (!dish) throw badRequest(`菜品 #${id} 不存在`);
    if (!dish.active) throw badRequest(`「${dish.name}」已下架`);
  }
}

function findHouseholdMenu(mealDate: string, mealType: MealType): OrderRow | undefined {
  return get<OrderRow>(
    `SELECT * FROM orders
      WHERE meal_date = ? AND meal_type = ? AND member_id IS NULL AND status != 'cancelled'
      ORDER BY id DESC LIMIT 1`,
    mealDate,
    mealType,
  );
}

function insertItems(orderId: number, merged: Map<number, { servings: number; note: string | null }>): void {
  const snapshots = buildOrderSnapshots(Array.from(merged.keys()));
  for (const [dishId, item] of merged) {
    const snapshot = snapshots.get(dishId);
    if (!snapshot) continue;
    run(
      `INSERT INTO order_items
         (order_id, dish_id, servings, note, dish_name, dish_emoji, dish_category,
          dish_spicy, dish_tags, kcal_per_serving, bom)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      orderId,
      dishId,
      item.servings,
      item.note,
      snapshot.dish_name,
      snapshot.dish_emoji,
      snapshot.dish_category,
      snapshot.dish_spicy,
      snapshot.dish_tags,
      snapshot.kcal_per_serving,
      snapshot.bom,
    );
  }
}

/** 完整替换一份家庭菜单；同餐次重复调用幂等，不累计份数 */
export function replaceHouseholdMenu(input: ReplaceHouseholdMenuInput): Order {
  const { mealDate, mealType } = input;
  if (!isValidISODate(mealDate)) throw badRequest('日期需要是有效的 YYYY-MM-DD');
  if (!(MEAL_TYPES as string[]).includes(mealType)) throw badRequest(`餐次只能是 ${MEAL_TYPES.join(' / ')}`);
  if (mealDate < todayString()) throw badRequest('不能给已经过去的日期排家庭菜单');

  const cutoff = getCutoff(mealType);
  if (mealDate === todayString() && !input.late && nowHHmm() > cutoff) {
    throw conflict('CUTOFF_PASSED', `${MEAL_LABEL[mealType]}已过截单时间（${cutoff}），是否仍然提交？`, {
      cutoff,
      mealType,
    });
  }

  const headcount = normalizeHeadcount(input.headcount);
  const note = input.note?.trim() || null;
  const merged = normalizeItems(input.items);
  validateDishes(Array.from(merged.keys()));

  const existing = findHouseholdMenu(mealDate, mealType);
  if (existing && existing.status !== 'pending') {
    throw conflict('HOUSEHOLD_MENU_LOCKED', '这份家庭菜单已经开始做或已完成，不能再改写');
  }
  if (existing && input.expectedUpdatedAt && input.expectedUpdatedAt !== existing.updated_at) {
    throw conflict('HOUSEHOLD_MENU_CHANGED', '这份家庭菜单刚被别的设备改过，请刷新后再编辑', {
      updatedAt: existing.updated_at,
    });
  }

  let orderId: number;
  try {
    orderId = transaction(() => {
      if (existing) {
        run(
          `UPDATE orders
              SET headcount = ?, note = ?, updated_at = datetime('now','localtime')
            WHERE id = ?`,
          headcount,
          note,
          existing.id,
        );
        run('DELETE FROM order_items WHERE order_id = ?', existing.id);
        insertItems(existing.id, merged);
        return existing.id;
      }

      const id = run(
        `INSERT INTO orders (member_id, meal_date, meal_type, status, note, headcount, client_token)
         VALUES (NULL, ?, ?, 'pending', ?, ?, NULL)`,
        mealDate,
        mealType,
        note,
        headcount,
      ).lastInsertRowid;
      insertItems(id, merged);
      return id;
    });
  } catch (error) {
    if (isUniqueConstraintError(error)) {
      throw conflict('HOUSEHOLD_SLOT_TAKEN', '这一餐已经有家庭菜单了，请刷新后再改');
    }
    throw error;
  }

  const order = getOrderById(orderId);
  if (!order) throw notFound('家庭菜单创建异常');

  log.info(
    `家庭菜单 #${order.id}：${mealDate} ${MEAL_LABEL[mealType]} ${order.items.length} 道菜`,
  );
  broadcast(existing ? 'order:updated' : 'order:created', { order });
  if (input.notify !== false) {
    void sendNotification({
      orderId: order.id,
      kind: 'household-menu',
      level: 'info',
      title: `🍽 ${MEAL_LABEL[mealType]}家庭菜单`,
      body: order.items.map((item) => `${item.emoji} ${item.name} × ${item.servings}`).join('\n'),
    });
  }
  return order;
}

export interface HouseholdSummaryGroup {
  mealDate: string;
  mealType: MealType;
  dishCount: number;
  servings: number;
}

/** 多日批量提交后只发一条摘要；今天的即时通知已经由逐餐接口发过 */
export function notifyHouseholdSummary(groups: HouseholdSummaryGroup[]): void {
  if (!Array.isArray(groups) || groups.length === 0) return;
  const today = todayString();
  const future = groups.filter((group) => group.mealDate > today);
  if (future.length === 0) return;
  const lines = future.slice(0, 10).map(
    (group) => `${group.mealDate} ${MEAL_LABEL[group.mealType]}：${group.dishCount} 道 / ${group.servings} 份`,
  );
  if (future.length > 10) lines.push(`…还有 ${future.length - 10} 餐`);
  void sendNotification({
    kind: 'household-summary',
    level: 'info',
    title: `🗓 未来 ${future.length} 餐已排好`,
    body: lines.join('\n'),
  });
}
