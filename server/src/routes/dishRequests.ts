/**
 * 新菜建议路由：参数拆包 + 委托 dishRequestsService（校验、SQL 与 SSE 广播都在服务层）。
 * 这里刻意不落任何菜品属性（分类、配料、营养）——那些由开发者统一补齐后写入 dishes，
 * 所以本模块只负责「收集」这一件事。
 */
import { Router } from 'express';
import { clearRequests, createRequest, deleteRequest, listRequests } from '../services/dishRequestsService.js';

export const dishRequestsRouter = Router();

dishRequestsRouter.get('/', (_req, res) => {
  res.json({ requests: listRequests() });
});

dishRequestsRouter.post('/', (req, res) => {
  const request = createRequest(req.body);
  res.status(201).json({ request });
});

/** 统一加入菜单后清空清单（放在 /:id 之前，避免被参数路由吃掉） */
dishRequestsRouter.delete('/', (_req, res) => {
  res.json({ ok: true, ...clearRequests() });
});

dishRequestsRouter.delete('/:id', (req, res) => {
  deleteRequest(Number(req.params.id));
  res.json({ ok: true });
});
