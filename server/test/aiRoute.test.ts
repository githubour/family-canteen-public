/**
 * AI 入口分流（POST /api/ai/route）。
 *
 * 首页只剩一个 AI 入口，加菜与登记库存靠这次判断分开。这里测的边界是：
 *   · 只判意图——不产草稿、不碰库；
 *   · 前置校验拦下的请求不消耗模型调用；
 *   · 模型给了个没听过的词时退回 dish，而不是把「一句话加菜」整个拦掉
 *     （两条流程都只产草稿，人在弹层里还能改判）。
 */
import './setup.js';
import { strict as assert } from 'node:assert';
import { after, before, describe, it } from 'node:test';
import { run } from '../src/db/index.js';
import { startTestServer, type TestServer } from './testServer.js';

const realFetch = globalThis.fetch;
let llmResponder: (() => Response) | null = null;
let llmCalls = 0;
/** 最近一次打到模型的 messages：验证「菜单只传一遍」这类拼装口径 */
let lastLlmMessages: { role: string; content: string }[] = [];

type FetchInput = Parameters<typeof fetch>[0];
type FetchInit = Parameters<typeof fetch>[1];

globalThis.fetch = ((input: FetchInput, init?: FetchInit) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  if (!url.startsWith('https://api.deepseek.com')) return realFetch(input, init);
  llmCalls += 1;
  if (typeof init?.body === 'string') {
    lastLlmMessages = (JSON.parse(init.body) as { messages: { role: string; content: string }[] }).messages;
  }
  if (!llmResponder) return Promise.reject(new Error('测试没设置 LLM 响应'));
  return Promise.resolve(llmResponder());
}) as typeof fetch;

/** 造一个 OpenAI 风格的补全响应 */
const llmReply = (content: string, status = 200): Response =>
  new Response(JSON.stringify({ choices: [{ message: { content } }] }), {
    status,
    headers: { 'content-type': 'application/json' },
  });

const routeReply = (intent: unknown) => llmReply(JSON.stringify({ intent, reason: '测试给的依据' }));

let server: TestServer | undefined;
let base = '';

const postRoute = (body: unknown) =>
  fetch(`${base}/api/ai/route`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });

const postMatch = (body: unknown) =>
  fetch(`${base}/api/ai/dish-match`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });

interface MatchGroup {
  query: string;
  matches: { dish_id: number; name: string; reason: string }[];
}

/** 批量菜名匹配的模型回包：按 query 分组，每组最多 3 个候选 */
const matchReply = (results: unknown) => llmReply(JSON.stringify({ results }));

interface RouteResponse {
  intent: 'dish' | 'fridge' | 'ingredient';
  reason: string;
  model: string;
}

before(async () => {
  server = await startTestServer();
  base = server.base;
});

after(() => {
  server?.close();
  server = undefined;
  globalThis.fetch = realFetch;
});

describe('AI 入口分流（POST /api/ai/route）', () => {
  it('没配 key 时整体关闭：503 AI_UNAVAILABLE', async () => {
    const saved = process.env.DEEPSEEK_API_KEY;
    delete process.env.DEEPSEEK_API_KEY;
    try {
      const res = await postRoute({ text: '加个沙姜鸡' });
      assert.equal(res.status, 503);
      assert.equal(((await res.json()) as { error: { code: string } }).error.code, 'AI_UNAVAILABLE');
    } finally {
      if (saved === undefined) delete process.env.DEEPSEEK_API_KEY;
      else process.env.DEEPSEEK_API_KEY = saved;
    }
  });

  it('空描述 / 超长 / 非字符串直接 400，不会白白调用一次模型', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';
    const before = llmCalls;

    assert.equal((await postRoute({ text: '   ' })).status, 400);
    assert.equal((await postRoute({ text: 'x'.repeat(201) })).status, 400);
    assert.equal((await postRoute({ text: 123 })).status, 400);

    assert.equal(llmCalls, before, '前置校验拦下的请求不该打到模型');
  });

  it('说冰箱里有什么 → fridge；说要加菜 → dish；说要删食材 → ingredient', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';

    llmResponder = () => routeReply('fridge');
    const fridge = (await (await postRoute({ text: '我有西红柿、土豆、鸡蛋' })).json()) as RouteResponse;
    assert.equal(fridge.intent, 'fridge');
    assert.equal(fridge.reason, '测试给的依据');

    llmResponder = () => routeReply('dish');
    const dish = (await (await postRoute({ text: '加个沙姜鸡' })).json()) as RouteResponse;
    assert.equal(dish.intent, 'dish');

    llmResponder = () => routeReply('ingredient');
    const ingredient = (await (await postRoute({ text: '把沙姜从食材库删掉' })).json()) as RouteResponse;
    assert.equal(ingredient.intent, 'ingredient');
  });

  it('模型给了没听过的意图就退回 dish，不把入口拦死', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';
    llmResponder = () => routeReply('cook');

    const res = await postRoute({ text: '随便说点什么' });
    assert.equal(res.status, 200);
    assert.equal(((await res.json()) as RouteResponse).intent, 'dish');
  });

  it('菜名匹配：不是数组 / 全是空白 / 单个名字超长 / 一次要得太多 → 400，不调模型', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';
    const before = llmCalls;

    assert.equal((await postMatch({ name: '番茄炒' })).status, 400);
    assert.equal((await postMatch({ names: [] })).status, 400);
    assert.equal((await postMatch({ names: ['  ', 1, null] })).status, 400);
    assert.equal((await postMatch({ names: ['x'.repeat(201)] })).status, 400);
    assert.equal((await postMatch({ names: Array.from({ length: 101 }, (_, index) => `菜${index}`) })).status, 400);

    assert.equal(llmCalls, before, '前置校验拦下的请求不该打到模型');
  });

  it('批量菜名匹配：多个名字只调一次模型，菜单只传一遍；候选按报的原名逐个对回，不建菜也不改菜', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';
    run(
      "INSERT INTO dishes (id, name, emoji, category) VALUES (901, '番茄炒蛋', '🍅', '荤菜'), (902, '葱油拌面', '🍜', '主食')",
    );
    llmResponder = () =>
      matchReply([
        { query: '番茄炒', matches: [{ name: '番茄炒蛋', reason: '少了一个字' }] },
        // 模型编了菜单外的名字、又给同一道菜报了两遍：都只留一条
        { query: '葱油面', matches: [{ name: '葱油拌面', reason: '叫法接近' }, { name: '葱油拌面' }, '牛肉面'] },
        // 没问过的名字不认；漏答的「紫菜汤」由服务端补成空数组
        { query: '没问过的', matches: [{ name: '番茄炒蛋' }] },
      ]);

    const before = llmCalls;
    const res = await postMatch({ names: ['番茄炒', '葱油面', '紫菜汤', '葱油面'] });
    assert.equal(res.status, 200);
    const body = (await res.json()) as { results: MatchGroup[] };
    assert.equal(llmCalls, before + 1, '四个名字（含重复）应合并成一次模型调用');
    assert.deepEqual(body.results, [
      { query: '番茄炒', matches: [{ dish_id: 901, name: '番茄炒蛋', reason: '少了一个字' }] },
      { query: '葱油面', matches: [{ dish_id: 902, name: '葱油拌面', reason: '叫法接近' }] },
      { query: '紫菜汤', matches: [] },
    ]);

    const asked = lastLlmMessages[1].content;
    assert.match(asked, /1\. 番茄炒\n2\. 葱油面\n3\. 紫菜汤/);
    assert.equal(asked.split('番茄炒蛋').length - 1, 1, '菜单在提示词里只出现一次');
    assert.ok(asked.includes('葱油拌面'));

    assert.equal(
      ((await (await fetch(`${base}/api/dishes`)).json()) as { dishes: { id: number }[] }).dishes.filter(
        (dish) => dish.id === 901 || dish.id === 902,
      ).length,
      2,
    );
  });

  it('批量菜名匹配：超过一批的上限就分批并行问，对前端仍是一次请求、一份对得上的结果', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';
    // 上一条用例插的两道菜还在：模型这回一个都不答，全部落成空数组
    const names = Array.from({ length: 12 }, (_, index) => `菜${index + 1}`);
    llmResponder = () => matchReply([]);

    const before = llmCalls;
    const res = await postMatch({ names });
    assert.equal(res.status, 200);
    const body = (await res.json()) as { results: MatchGroup[] };
    assert.equal(llmCalls, before + 2, '12 个名字应拆成 10 + 2 两次模型调用');
    assert.deepEqual(
      body.results.map((group) => group.query),
      names,
      '结果顺序与请求一致',
    );
    assert.ok(body.results.every((group) => group.matches.length === 0));
  });

  it('只判意图：库里不会因为分流多出任何东西', async () => {
    process.env.DEEPSEEK_API_KEY = 'test-key';
    llmResponder = () => routeReply('dish');

    const before = ((await (await fetch(`${base}/api/dishes`)).json()) as { dishes: unknown[] }).dishes.length;
    await postRoute({ text: '加个沙姜鸡' });
    const after = ((await (await fetch(`${base}/api/dishes`)).json()) as { dishes: unknown[] }).dishes.length;
    assert.equal(after, before);
  });
});
