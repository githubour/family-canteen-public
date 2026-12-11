/**
 * 菜品反馈路由：参数拆包 + 委托 dishFeedbackService（校验、SQL 与 SSE 广播都在服务层）。
 * 真正的「改配方」不在这层：AI 只产出草稿，落库走 dishService 的
 * updateDish / replaceDishIngredients（与手工改菜同一条路径）。
 */
import { Router } from 'express';
import { badRequest } from '../lib/errors.js';
import {
  createDishFeedback,
  deleteDishFeedback,
  listDishFeedbacks,
  listFeedbackGroups,
  removeDishFeedbacks,
} from '../services/dishFeedbackService.js';

export const dishFeedbackRouter = Router();

dishFeedbackRouter.get('/', (_req, res) => {
  res.json({ groups: listFeedbackGroups() });
});

/**
 * 批量删除：改完一批配方后清掉「被这次改动覆盖到」的条目。
 * id 清单在这里归一（正整数、去重），删除的幂等语义与广播见服务层。
 */
dishFeedbackRouter.post('/remove', (req, res) => {
  const raw = (req.body as { ids?: unknown })?.ids;
  const ids = [
    ...new Set(
      (Array.isArray(raw) ? raw : [])
        .map((value) => Number(value))
        .filter((value) => Number.isInteger(value) && value > 0),
    ),
  ];
  if (ids.length === 0) throw badRequest('没有要删的反馈');
  res.json({ removed: removeDishFeedbacks(ids).removed });
});

dishFeedbackRouter.get('/:dishId', (req, res) => {
  res.json({ feedbacks: listDishFeedbacks(Number(req.params.dishId)) });
});

dishFeedbackRouter.post('/:dishId', (req, res) => {
  const feedback = createDishFeedback(Number(req.params.dishId), req.body);
  res.status(201).json({ feedback });
});

dishFeedbackRouter.delete('/:dishId/:feedbackId', (req, res) => {
  deleteDishFeedback(Number(req.params.dishId), Number(req.params.feedbackId));
  res.json({ ok: true });
});
