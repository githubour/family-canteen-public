import { Router } from 'express';
import { createMember, deleteMember, listMembers } from '../services/membersService.js';

export const membersRouter = Router();

membersRouter.get('/', (_req, res) => {
  res.json({ members: listMembers() });
});

membersRouter.post('/', (req, res) => {
  const member = createMember(req.body);
  res.status(201).json({ member });
});

membersRouter.delete('/:id', (req, res) => {
  deleteMember(Number(req.params.id));
  res.json({ ok: true });
});
