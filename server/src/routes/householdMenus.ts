/**
 * 家庭菜单接口：按 (mealDate, mealType) 完整替换，没有个人归属。
 * 兼容旧客户端：POST /api/orders 仍保留在原 orders 路由。
 */
import { Router } from 'express';
import {
  notifyHouseholdSummary,
  replaceHouseholdMenu,
  type HouseholdSummaryGroup,
} from '../services/householdMenuService.js';
import { badRequest } from '../lib/errors.js';
import { MEAL_TYPES, isValidISODate, type MealType } from '../types.js';

export const householdMenusRouter = Router();

function readMealType(value: string): MealType {
  if (!(MEAL_TYPES as string[]).includes(value)) {
    throw badRequest(`餐次只能是 ${MEAL_TYPES.join(' / ')}`);
  }
  return value as MealType;
}

householdMenusRouter.put('/:mealDate/:mealType', (req, res) => {
  const mealDate = req.params.mealDate;
  if (!isValidISODate(mealDate)) throw badRequest('日期需要是有效的 YYYY-MM-DD');
  const body = req.body ?? {};
  const order = replaceHouseholdMenu({
    mealDate,
    mealType: readMealType(req.params.mealType),
    headcount: body.headcount !== undefined ? Number(body.headcount) : undefined,
    note: typeof body.note === 'string' ? body.note : undefined,
    late: Boolean(body.late),
    expectedUpdatedAt: typeof body.expectedUpdatedAt === 'string' ? body.expectedUpdatedAt : undefined,
    notify: body.notify === undefined ? true : Boolean(body.notify),
    items: Array.isArray(body.items) ? body.items : [],
  });
  res.json({ order });
});

householdMenusRouter.post('/notify-summary', (req, res) => {
  const body = req.body ?? {};
  if (!Array.isArray(body.groups)) throw badRequest('缺少 groups');
  const groups: HouseholdSummaryGroup[] = body.groups.map((raw: unknown) => {
    const group = (raw ?? {}) as Record<string, unknown>;
    if (!isValidISODate(group.mealDate)) throw badRequest('groups 里的日期不合法');
    if (!(MEAL_TYPES as string[]).includes(String(group.mealType))) {
      throw badRequest('groups 里的餐次不合法');
    }
    return {
      mealDate: group.mealDate,
      mealType: group.mealType as MealType,
      dishCount: Math.max(0, Math.floor(Number(group.dishCount) || 0)),
      servings: Math.max(0, Math.floor(Number(group.servings) || 0)),
    };
  });
  notifyHouseholdSummary(groups);
  res.json({ ok: true });
});
