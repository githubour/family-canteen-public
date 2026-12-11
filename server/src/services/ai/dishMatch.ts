/**
 * AI 菜名匹配：用户报的菜名不在菜单里时，从现有菜单挑最接近的候选。
 * **只读**：不写库、不建菜；是否加入候选池或直接加菜由人决定。
 *
 * 一次可以问多个菜名（面板里的「一键 AI 找相近」）：整批放进同一次模型调用——
 * 菜单只传一遍，也只占一个限流名额（20 次/分钟与语音转写共用，逐个名字各发一次很快就会撞上）。
 * 模型漏答的名字按「没找到」返回，前端那一行仍可单独再问。
 */
import { all } from '../../db/index.js';
import { badRequest } from '../../lib/errors.js';
import { chatJson, llmModel } from '../../lib/llm.js';
import { createLogger } from '../../lib/logger.js';
import type { AiDishMatch, AiDishMatchResult } from '../../types.js';
import { DISH_MATCH_SYSTEM_PROMPT, MAX_PROMPT_LENGTH, buildDishMatchUserPrompt } from './prompts.js';
import { readString } from './readers.js';

const log = createLogger('ai');

/** 一次模型调用最多一起问几个菜名：再多输出会拖长，拆成几批并行问 */
export const NAMES_PER_CALL = 10;
/**
 * 一次请求的菜名总数上限。面板输入框只有 200 字，全填单字名也到不了 100——
 * 这条只为挡住直接调接口的离谱请求，正常使用碰不到。
 */
export const MAX_MATCH_NAMES = 100;

interface RawMatchGroup {
  query?: unknown;
  matches?: unknown;
}

/** 取出要问的菜名：去空白、按完全相同的名字去重；一个都不剩就报错 */
function readMatchNames(value: unknown): string[] {
  if (!Array.isArray(value)) throw badRequest('要传一个菜名数组');
  const names: string[] = [];
  for (const entry of value) {
    if (typeof entry !== 'string') continue;
    const name = entry.trim();
    if (name === '' || names.includes(name)) continue;
    if (name.length > MAX_PROMPT_LENGTH) {
      throw badRequest(`菜名太长了（${MAX_PROMPT_LENGTH} 字以内）`);
    }
    names.push(name);
  }
  if (names.length === 0) throw badRequest('先报一个菜名');
  if (names.length > MAX_MATCH_NAMES) {
    throw badRequest(`一次最多问 ${MAX_MATCH_NAMES} 个菜名，分几批报吧`);
  }
  return names;
}

/** 一批菜名问一次模型：候选只认菜单原名，按报的原名（query）对回去 */
async function matchBatch(names: string[], byName: Map<string, { id: number; name: string }>) {
  const raw = await chatJson<{ results?: unknown }>({
    system: DISH_MATCH_SYSTEM_PROMPT,
    user: buildDishMatchUserPrompt(names, [...byName.keys()]),
    // 每个名字最多 3 个候选、各带一句理由；留不出额度会把 JSON 截断
    maxTokens: 200 + names.length * 150,
    temperature: 0.1,
  });

  const groups = new Map<string, AiDishMatch[]>();
  if (Array.isArray(raw.results)) {
    for (const item of raw.results) {
      const entry = (item ?? {}) as RawMatchGroup;
      const query = readString(entry.query);
      // 没问过的名字、同一个名字答了两遍：都不认，按漏答处理
      if (!query || !names.includes(query) || groups.has(query)) continue;
      const matches: AiDishMatch[] = [];
      if (Array.isArray(entry.matches)) {
        for (const candidate of entry.matches) {
          const name =
            typeof candidate === 'string' ? candidate.trim() : readString((candidate as { name?: unknown } | null)?.name);
          if (!name || matches.length >= 3) continue;
          const row = byName.get(name);
          if (!row || matches.some((match) => match.dish_id === row.id)) continue;
          matches.push({
            dish_id: row.id,
            name: row.name,
            reason:
              typeof candidate === 'string'
                ? '同名或叫法接近'
                : readString((candidate as { reason?: unknown } | null)?.reason) || '叫法接近',
          });
        }
      }
      groups.set(query, matches);
    }
  }
  // 模型漏答的名字补成空数组：出参永远与入参一一对应
  return names.map((name) => ({ query: name, matches: groups.get(name) ?? [] }));
}

export async function matchDishNames(input: unknown): Promise<AiDishMatchResult> {
  const names = readMatchNames(input);

  const rows = all<{ id: number; name: string }>(
    'SELECT id, name FROM dishes WHERE active = 1 ORDER BY name',
  );
  if (rows.length === 0) {
    return { results: names.map((name) => ({ query: name, matches: [] })), model: llmModel() };
  }
  const byName = new Map(rows.map((row) => [row.name, row]));

  const batches: string[][] = [];
  for (let index = 0; index < names.length; index += NAMES_PER_CALL) {
    batches.push(names.slice(index, index + NAMES_PER_CALL));
  }
  const results = (await Promise.all(batches.map((batch) => matchBatch(batch, byName)))).flat();

  log.info(`AI 菜名匹配「${names.join('、').slice(0, 30)}」→ ${results.reduce((sum, group) => sum + group.matches.length, 0)} 个候选`);
  return { results, model: llmModel() };
}
