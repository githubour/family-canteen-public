/**
 * 设置读写：settings 表的唯一入口。
 *
 * 单独成模块而不是挂在某个业务服务上：截单时间、默认人数、在外吃规则、通知 key
 * 都是横切配置，订单 / 考勤 / 营养 / 通知四个服务都要读，谁都不该成为别人的依赖。
 * 另带设置页的食材库复核与推送记录两个段（出参行形状见 shared/types.ts）。
 */
import { all, get, run } from '../db/index.js';
import { badRequest, notFound } from '../lib/errors.js';
import { broadcast } from '../lib/sse.js';
import { DEFAULT_CUTOFF, type IngredientRecord, type MealType, type NotifyOutboxItem } from '../types.js';

export function readSetting(key: string, fallback = ''): string {
  const row = get<{ value: string }>('SELECT value FROM settings WHERE key = ?', key);
  return row?.value ?? fallback;
}

export function writeSetting(key: string, value: string): void {
  run(
    `INSERT INTO settings (key, value) VALUES (?, ?)
     ON CONFLICT(key) DO UPDATE SET value = excluded.value`,
    key,
    value,
  );
}

/** 删掉设置行，读取端自然回各自的默认值——用于「清空即恢复默认」的设置项 */
export function deleteSetting(key: string): void {
  run('DELETE FROM settings WHERE key = ?', key);
}

export function getCutoff(mealType: MealType): string {
  return readSetting(`cutoff.${mealType}`, DEFAULT_CUTOFF[mealType]);
}

/**
 * 默认就餐人数：订单兜底、营养人均换算、统计口径三处共用的唯一兜底值，
 * seed 建库与设置页的「实际生效」展示也引它——改默认值只动这一个数字。
 */
export const DEFAULT_HEADCOUNT = 3;

/** 读「默认人数」设置；缺行或脏值都回落 DEFAULT_HEADCOUNT */
export function getDefaultHeadcount(): number {
  return Number(readSetting('default.headcount', String(DEFAULT_HEADCOUNT))) || DEFAULT_HEADCOUNT;
}

/* ------------------------- 设置页 · 食材库复核与推送记录 ------------------------- */

/** 食材库全量（设置页「食材」页签）：价格与营养复核都在这里改 */
export function listIngredientRecords(): IngredientRecord[] {
  return all<IngredientRecord>(
    `SELECT id, name, category, unit, buy_unit, buy_factor, is_pantry, price_per_100g,
            kcal, protein, fat, carb, sodium, fiber, nutrition_source
       FROM ingredients ORDER BY category, name`,
  );
}

/**
 * 食材复核：改「常备调料」标记、价格与营养来源。
 * 价格会直接乘用量进采购预估，空串/缺省 = 不填，其余必须是不小于 0 的有限数字。
 */
export function updateIngredientRecord(id: number, body: unknown): void {
  const row = get<{ id: number; is_pantry: number; price_per_100g: number | null; nutrition_source: string }>(
    'SELECT id, is_pantry, price_per_100g, nutrition_source FROM ingredients WHERE id = ?',
    id,
  );
  if (!row) throw notFound('食材不存在');

  const input = (body ?? {}) as Record<string, unknown>;
  // 复核动作只允许在 ai / manual 之间切：seed 是预置数据（《中国食物成分表》口径），
  // 不该被页面误标成别的来源，否则「待复核」这个信号就失去意义了
  const nextSource = input.nutrition_source;
  if (nextSource !== undefined && nextSource !== 'ai' && nextSource !== 'manual') {
    throw badRequest("nutrition_source 只能是 'ai'（待复核）或 'manual'（已复核）");
  }

  let nextPrice: number | null = row.price_per_100g;
  if (input.price_per_100g !== undefined) {
    if (input.price_per_100g === null || input.price_per_100g === '') {
      nextPrice = null;
    } else {
      const price = Number(input.price_per_100g);
      if (!Number.isFinite(price) || price < 0) throw badRequest('价格需要是不小于 0 的数字');
      nextPrice = price;
    }
  }

  run(
    'UPDATE ingredients SET is_pantry = ?, price_per_100g = ?, nutrition_source = ? WHERE id = ?',
    input.is_pantry === undefined ? row.is_pantry : input.is_pantry ? 1 : 0,
    nextPrice,
    nextSource ?? row.nutrition_source,
    id,
  );
  broadcast('dish:updated', { ingredientId: id });
}

/**
 * 最近的推送记录：设置页「通知」页签用它展示发送结果。
 * 网关失败时消息仍落在这里（status=failed + last_error），不会静默消失。
 */
export function listNotifyOutbox(limit: number): NotifyOutboxItem[] {
  return all<NotifyOutboxItem>(
    `SELECT id, order_id AS orderId, kind, title, status, channel,
            short_code AS shortCode, attempts, last_error AS lastError,
            created_at AS createdAt, updated_at AS updatedAt
       FROM notify_outbox
      ORDER BY id DESC
      LIMIT ?`,
    limit,
  );
}
