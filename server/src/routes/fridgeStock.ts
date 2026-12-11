/**
 * 冰箱库存路由：参数拆包 + 委托 fridgeStockService（校验、SQL 与 SSE 广播都在服务层）。
 * id 清单在路由归一（非正整数剔除、去重、上限 100），业务校验与事务在服务层。
 */
import { Router } from 'express';
import { badRequest } from '../lib/errors.js';
import {
  addFridgeStock,
  batchUpdateFridgeStock,
  clearFridgeStock,
  listFridgeStock,
  removeFridgeStock,
} from '../services/fridgeStockService.js';

export const fridgeStockRouter = Router();

fridgeStockRouter.get('/', (_req, res) => {
  res.json({ items: listFridgeStock() });
});

/** 登记一样冰箱里有的食材；重复登记幂等（库存是个集合） */
fridgeStockRouter.post('/', (req, res) => {
  const ingredientId = Number(req.body?.ingredientId);
  if (!Number.isInteger(ingredientId) || ingredientId <= 0) throw badRequest('要登记的食材不对');
  res.status(201).json({ items: addFridgeStock(ingredientId) });
});

/** 撤掉一样（用完了 / 记错了）：非正整数静默跳过（幂等），原样回当前库存 */
fridgeStockRouter.delete('/:ingredientId', (req, res) => {
  const ingredientId = Number(req.params.ingredientId);
  if (Number.isInteger(ingredientId) && ingredientId > 0) {
    removeFridgeStock(ingredientId);
  }
  res.json({ items: listFridgeStock() });
});

/** 一键清空：库存消化完，点菜页回到普通排序 */
fridgeStockRouter.delete('/', (_req, res) => {
  res.json({ items: clearFridgeStock() });
});

/** 读一组 id：非正整数、去重、上限 100（一次整理不会超过这个量级） */
function readIdList(value: unknown): number[] {
  if (!Array.isArray(value)) return [];
  const ids = new Set<number>();
  for (const entry of value) {
    const id = Number(entry);
    if (Number.isInteger(id) && id > 0) ids.add(id);
    if (ids.size >= 100) break;
  }
  return [...ids];
}

/** 批量登记 / 撤掉——给「说一句话整理库存」的草稿确认用（事务与广播语义见服务层）。 */
fridgeStockRouter.post('/batch', (req, res) => {
  const body = (req.body ?? {}) as { add?: unknown; remove?: unknown };
  res.json({ items: batchUpdateFridgeStock(readIdList(body.add), readIdList(body.remove)) });
});
