import { useState } from 'react';
import { ArrowLeft, CalendarDays, Check, Plus, Sparkles } from 'lucide-react';
import { api } from '../../api/client';
import type { AiDishMatch, Dish } from '../../api/types';
import type { PlanDictationResult } from '../../lib/planVoice';
import { Button } from '../ui/base';

interface AiMatchState {
  loading: boolean;
  matches: AiDishMatch[];
  error: string | null;
}

/**
 * 「连续报菜名排菜」面板：只做匹配预览与候选池入口，不直接提交菜单。
 * 菜单里没有的名字可以 AI 找相近菜（多个名字可一键一起找），或直接转 AI 加菜草稿。
 */
export function AiPlanPanel({
  text,
  result,
  dishes,
  loading,
  error,
  existingIds,
  candidateCount,
  onRetry,
  onBack,
  onAddMatch,
  onDirectAdd,
  onGoPlan,
}: {
  text: string;
  result: PlanDictationResult;
  dishes: Dish[];
  loading: boolean;
  error: string | null;
  /** 已经在候选池里的菜：显示「已在候选池」，不重复加 */
  existingIds: Set<number>;
  candidateCount: number;
  onRetry: () => void;
  onBack: () => void;
  /** AI 找到相近菜后，把它加入候选池 */
  onAddMatch: (dishId: number) => void;
  /** 菜单里没有：转 AI 加菜草稿 */
  onDirectAdd: (name: string) => void;
  onGoPlan: () => void;
}) {
  const [ai, setAi] = useState<Record<string, AiMatchState>>({});

  /** 一次问一批（单个名字也是一批）：结果按报的原名对回各自那一行 */
  const askAi = async (names: string[]) => {
    const write = (stateOf: (name: string) => AiMatchState) =>
      setAi((previous) => {
        const next = { ...previous };
        for (const name of names) next[name] = stateOf(name);
        return next;
      });
    write(() => ({ loading: true, matches: [], error: null }));
    try {
      const { results } = await api.ai.matchDish(names);
      write((name) => ({
        loading: false,
        matches: results.find((group) => group.query === name)?.matches ?? [],
        error: null,
      }));
    } catch (error) {
      const message = error instanceof Error ? error.message : 'AI 没看成，请稍后再试';
      write(() => ({ loading: false, matches: [], error: message }));
    }
  };

  /** 还没出结果的名字（没问过、正在问、或上次问失败）：「一键」只管这些，不重复问已经有结果的 */
  const pending = result.unmatched.filter((name) => {
    const state = ai[name];
    return !state || state.loading || state.error !== null;
  });
  /** 有名字正在问（逐个点或一键都算）：一键按钮先歇着，免得同一个名字问两遍 */
  const asking = pending.some((name) => ai[name]?.loading);

  return (
    <div className="space-y-3 pb-4">
      <div className="flex items-center justify-between gap-2">
        <button
          type="button"
          onClick={onBack}
          className="press inline-flex items-center gap-1 text-[12px] text-ink-500"
        >
          <ArrowLeft size={13} />
          返回 AI 帮手
        </button>
        <span className="inline-flex items-center gap-1 text-[11px] text-ink-400">
          <Sparkles size={12} className="text-brand-500" />
          连续报菜名 · 自动匹配菜单
        </span>
      </div>

      <div className="glass-control rounded-xl2 p-3.5">
        <p className="text-[13px] leading-5 text-ink-600">
          一次说几道想吃的菜，名字用顿号、逗号或「和」隔开；识别完会追加到当前清单，可以继续说下一批。
        </p>
        <p className="mt-1 text-[11px] leading-4 text-ink-400">
          只会加入菜单里已有的菜；菜单里没有的，点「一键 AI 找相近」批量找，或直接加菜。
        </p>
      </div>

      {loading ? (
        <p className="rounded-xl2 bg-cream-100 px-3 py-2.5 text-[12px] text-ink-400">正在加载菜单…</p>
      ) : error ? (
        <div className="rounded-xl2 bg-alert/10 px-3 py-2.5 text-[12px] text-alert">
          {error}
          <button type="button" onClick={onRetry} className="ml-2 font-medium underline">
            重试
          </button>
        </div>
      ) : text.trim() === '' ? (
        <p className="rounded-xl2 bg-cream-100 px-3 py-2.5 text-[12px] leading-5 text-ink-400">
          还没有报菜名。按住下方「按住说话」连续说，或直接打字。
        </p>
      ) : (
        <>
          {result.matched.length > 0 ? (
            <section>
              <p className="mb-1.5 text-[12px] font-semibold text-ink-600">
                匹配到 {result.matched.length} 道菜
              </p>
              <div className="space-y-1.5">
                {result.matched.map((dish) => {
                  const already = existingIds.has(dish.id);
                  return (
                    <div
                      key={dish.id}
                      className="glass-control flex items-center gap-2 rounded-xl2 px-2.5 py-2"
                    >
                      <span className="text-lg">{dish.emoji}</span>
                      <div className="min-w-0 flex-1">
                        <p className="truncate text-[13px] font-medium">{dish.name}</p>
                        <p className="text-[10px] text-ink-400">{dish.category} · {dish.nutrition.kcal} kcal/份</p>
                      </div>
                      {already ? (
                        <span className="inline-flex shrink-0 items-center gap-0.5 rounded-full bg-fresh/10 px-2 py-0.5 text-[10px] font-medium text-fresh">
                          <Check size={10} /> 已在候选池
                        </span>
                      ) : (
                        <span className="shrink-0 rounded-full bg-brand-50 px-2 py-0.5 text-[10px] font-medium text-brand-600">
                          将加入
                        </span>
                      )}
                    </div>
                  );
                })}
              </div>
            </section>
          ) : null}

          {result.unmatched.length > 0 ? (
            <section>
              <div className="mb-1.5 flex items-center justify-between gap-2">
                <p className="text-[12px] font-semibold text-ink-600">菜单里还没有</p>
                {pending.length >= 2 ? (
                  <button
                    type="button"
                    disabled={asking}
                    onClick={() => void askAi(pending)}
                    className="press inline-flex shrink-0 items-center gap-0.5 rounded-full bg-white px-2 py-1 text-[11px] font-medium text-brand-600 disabled:opacity-50"
                  >
                    <Sparkles size={11} />
                    {asking ? 'AI 正在找…' : `一键 AI 找相近（${pending.length}）`}
                  </button>
                ) : null}
              </div>
              <div className="space-y-1.5">
                {result.unmatched.map((name) => {
                  const state = ai[name];
                  return (
                    <div key={name} className="rounded-xl2 bg-cream-100 px-2.5 py-2">
                      <div className="flex items-center gap-2">
                        <span className="min-w-0 flex-1 truncate text-[13px] text-ink-500">{name}</span>
                        <button
                          type="button"
                          disabled={state?.loading}
                          onClick={() => void askAi([name])}
                          className="press inline-flex shrink-0 items-center gap-0.5 rounded-full bg-white px-2 py-1 text-[11px] font-medium text-brand-600 disabled:opacity-50"
                        >
                          <Sparkles size={11} />
                          AI 找相近
                        </button>
                        <button
                          type="button"
                          onClick={() => onDirectAdd(name)}
                          className="press inline-flex shrink-0 items-center gap-0.5 rounded-full bg-white px-2 py-1 text-[11px] font-medium text-ink-600"
                        >
                          <Plus size={11} />
                          直接加菜
                        </button>
                      </div>
                      {state?.loading ? (
                        <p className="mt-1 text-[11px] text-ink-400">AI 正在从菜单里找相近菜名…</p>
                      ) : state?.error ? (
                        <p className="mt-1 text-[11px] text-alert">{state.error}</p>
                      ) : state ? (
                        state.matches.length > 0 ? (
                          <div className="mt-1.5 space-y-1">
                            {state.matches.map((match) => {
                              const dish = dishes.find((item) => item.id === match.dish_id);
                              const already = existingIds.has(match.dish_id);
                              return (
                                <button
                                  key={match.dish_id}
                                  type="button"
                                  disabled={already || !dish}
                                  onClick={() => onAddMatch(match.dish_id)}
                                  className="press flex w-full items-center gap-2 rounded-lg bg-white px-2 py-1.5 text-left disabled:opacity-60"
                                >
                                  <span className="text-sm">{dish?.emoji ?? '🍽️'}</span>
                                  <span className="min-w-0 flex-1 truncate text-[12px] font-medium">{match.name}</span>
                                  <span className="max-w-[45%] truncate text-[10px] text-ink-400">{match.reason}</span>
                                  <span className={`shrink-0 text-[10px] ${already ? 'text-fresh' : 'text-brand-600'}`}>
                                    {already ? '已在候选池' : '加入'}
                                  </span>
                                </button>
                              );
                            })}
                          </div>
                        ) : (
                          <p className="mt-1 text-[11px] text-ink-400">AI 没找到相近的，直接加个新菜吧。</p>
                        )
                      ) : null}
                    </div>
                  );
                })}
              </div>
            </section>
          ) : null}
        </>
      )}

      {candidateCount > 0 ? (
        <Button variant="outline" block onClick={onGoPlan}>
          <CalendarDays size={15} />
          去排日期（候选池 {candidateCount} 道）
        </Button>
      ) : null}
    </div>
  );
}
