import { useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate, useSearchParams } from 'react-router-dom';
import { CalendarDays, ChevronLeft, ChevronRight, Copy, Move, Search, Trash2 } from 'lucide-react';
import { api } from '../api/client';
import { ApiRequestError } from '../api/errors';
import { useServerEvents } from '../api/sse';
import {
  DISH_FILTER_OPTIONS,
  MEAL_LABEL,
  MEAL_TYPES,
  isValidISODate,
  type Dish,
  type MealType,
} from '../api/types';
import { DishCard } from '../components/DishCard';
import { DishRecipeDetail, type SummaryDish } from '../components/DishRecipeDetail';
import { PageHeader } from '../components/PageHeader';
import { Button, cn } from '../components/ui/base';
import { ConfirmSheet } from '../components/ui/ConfirmSheet';
import { EmptyState, ErrorState, Sheet, Skeleton } from '../components/ui/feedback';
import { toast } from '../components/ui/toast';
import { useAsync } from '../hooks/useAsync';
import { useSettings } from '../hooks/useCurrentMember';
import { useDebouncedValue } from '../hooks/useDebouncedValue';
import { useDishStockInfo } from '../hooks/useDishStockInfo';
import { formatWeekday, relativeDayLabel, shiftDay, todayISO } from '../lib/format';
import { runAction } from '../lib/runAction';
import {
  cartGroups,
  lineKey,
  useCart,
  type CandidateLine,
  type CartGroupKey,
  type CartLine,
} from '../store/cart';

const PLAN_DAYS = 7;

/** 与购物车/服务端一致的「餐次顺序」 */
const MEALS = MEAL_TYPES;

function groupKeyOf(group: CartGroupKey): string {
  return `${group.mealDate}|${group.mealType}`;
}

function sumServings(lines: CartLine[]): number {
  return lines.reduce((sum, line) => sum + line.servings, 0);
}

/** 备注输入：候选池与已排菜共用 */
function NoteSheet({
  open,
  title,
  initial,
  onClose,
  onSave,
}: {
  open: boolean;
  title: string;
  initial: string;
  onClose: () => void;
  onSave: (note: string) => void;
}) {
  const [value, setValue] = useState(initial);
  useEffect(() => {
    if (open) setValue(initial);
  }, [open, initial]);
  return (
    <Sheet open={open} onClose={onClose} title={title}>
      <div className="space-y-3 pb-6">
        <textarea
          value={value}
          onChange={(event) => setValue(event.target.value)}
          rows={3}
          placeholder="例如：少辣、多放葱"
          className="glass-control w-full resize-none rounded-xl2 px-3 py-2 text-[14px] text-ink-700 outline-none"
        />
        <Button
          block
          onClick={() => {
            onSave(value.trim());
            onClose();
          }}
        >
          保存备注
        </Button>
      </div>
    </Sheet>
  );
}

export function PlanPage() {
  const navigate = useNavigate();
  const [searchParams] = useSearchParams();
  const [startDate, setStartDate] = useState(() => {
    const wanted = searchParams.get('date');
    return wanted && wanted >= todayISO() ? wanted : todayISO();
  });
  const dates = useMemo(
    () => Array.from({ length: PLAN_DAYS }, (_, index) => shiftDay(startDate, index)),
    [startDate],
  );
  /** 大厨看板点空餐次进来时预选日期/餐次 */
  const presetTarget = useMemo<CartGroupKey | null>(() => {
    const date = searchParams.get('date');
    const meal = searchParams.get('meal') as MealType | null;
    if (!date || !isValidISODate(date) || date < todayISO() || !meal || !(MEALS as string[]).includes(meal)) return null;
    return { mealDate: date, mealType: meal };
  }, [searchParams]);
  const [keyword, setKeyword] = useState('');
  const query = useDebouncedValue(keyword, 300).trim();
  const [category, setCategory] = useState<string>('全部');
  const [onlyCanMake, setOnlyCanMake] = useState(false);

  const settings = useSettings();
  const lines = useCart((state) => state.lines);
  const candidates = useCart((state) => state.candidates);
  const headcount = useCart((state) => state.headcount);
  const setHeadcount = useCart((state) => state.setHeadcount);
  const addCandidate = useCart((state) => state.addCandidate);
  const setCandidateServings = useCart((state) => state.setCandidateServings);
  const removeCandidate = useCart((state) => state.removeCandidate);
  const setCandidateNote = useCart((state) => state.setCandidateNote);
  const scheduleCandidate = useCart((state) => state.scheduleCandidate);
  const setServings = useCart((state) => state.setServings);
  const setLineNote = useCart((state) => state.setLineNote);
  const removeLine = useCart((state) => state.remove);
  const moveLine = useCart((state) => state.moveLine);
  const copyLine = useCart((state) => state.copyLine);

  const dishes = useAsync(() => api.dishes.list({ category, q: query }), [category, query]);
  const fridge = useAsync(() => api.fridge.list(), []);
  const { stockInfo, hasStock, canMakeCount, listedDishes, ingredientHits, substitutions } =
    useDishStockInfo(dishes.data, fridge.data, onlyCanMake, 'dinner');

  useServerEvents({
    'dish:updated': dishes.reload,
    'dish:deleted': dishes.reload,
    'fridge:updated': fridge.reload,
  });

  const groups = useMemo(() => cartGroups(lines).filter((group) => group.lines.length > 0), [lines]);
  const plannedServings = useMemo(() => {
    const map = new Map<number, number>();
    for (const line of [...lines, ...candidates]) map.set(line.dishId, (map.get(line.dishId) ?? 0) + line.servings);
    return map;
  }, [lines, candidates]);

  /** 已排菜数量：候选池会挡住提交，必须让用户明确处理 */
  const [noteCandidate, setNoteCandidate] = useState<CandidateLine | null>(null);
  const [noteLine, setNoteLine] = useState<CartLine | null>(null);
  const [detailDish, setDetailDish] = useState<Dish | null>(null);
  const [arrange, setArrange] = useState<
    | { kind: 'candidate'; dishId: number; title: string }
    | { kind: 'line'; line: CartLine; mode: 'move' | 'copy' }
    | null
  >(null);
  const [arrangeDate, setArrangeDate] = useState(() => presetTarget?.mealDate ?? todayISO());
  const [arrangeMeal, setArrangeMeal] = useState<MealType>(presetTarget?.mealType ?? 'dinner');
  /** 点日期格里的「+ 安排」时，先让用户从候选池选一道 */
  const [pickSlot, setPickSlot] = useState<CartGroupKey | null>(null);
  const [confirmOpen, setConfirmOpen] = useState(false);
  const [reviewOpen, setReviewOpen] = useState(false);
  const [lateConfirm, setLateConfirm] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const submittingRef = useRef(false);

  // 设置加载后的第一次填充用默认用餐人数；之后用户改过的值不再覆盖
  const defaultHeadcountApplied = useRef(false);
  useEffect(() => {
    if (defaultHeadcountApplied.current || !settings) return;
    defaultHeadcountApplied.current = true;
    if (lines.length > 0 || candidates.length > 0) return;
    const raw = Number(settings['default.headcount']);
    if (Number.isFinite(raw) && raw >= 1) setHeadcount(Math.round(raw));
  }, [settings, lines.length, candidates.length, setHeadcount]);
  const hydratedEditRef = useRef(false);
  /** 从总览进入编辑时记下打开时的 updated_at；提交带上，别的设备刚改过就 409 */
  const [expectedUpdatedAt, setExpectedUpdatedAt] = useState<Record<string, string>>({});

  // 从大厨看板的「待接单菜单」进来：把服务端菜单载入目标餐次的草稿，
  // 只替换这一餐，不动本机其它日期/餐次。
  useEffect(() => {
    if (hydratedEditRef.current) return;
    const date = searchParams.get('date');
    const meal = searchParams.get('meal') as MealType | null;
    if (searchParams.get('edit') !== '1' || !date || !meal || !(MEALS as string[]).includes(meal)) return;
    hydratedEditRef.current = true;
    void runAction(async () => {
      const result = await api.orders.list({ date });
      const order = result.orders.find(
        (item) => item.member_id == null && item.status === 'pending' && item.meal_type === meal,
      );
      if (!order) {
        toast('这一餐没有可编辑的家庭菜单', 'info');
        return;
      }
      const editable = order.items.filter((item) => item.dish_id != null);
      if (editable.length < order.items.length) {
        toast('有菜品已被删除，已跳过；可重新从菜单挑选', 'info');
      }
      useCart.getState().loadGroup(
        { mealDate: date, mealType: meal },
        editable.map((item) => ({
          dishId: item.dish_id as number,
          name: item.name,
          emoji: item.emoji,
          category: item.category,
          servings: item.servings,
          note: item.note ?? '',
        })),
      );
      setExpectedUpdatedAt({ [`${date}|${meal}`]: order.updated_at });
      toast('已载入菜单，可继续调整', 'success');
    }, '菜单没载入成功');
  }, [searchParams]);

  const openArrange = (target: NonNullable<typeof arrange>, from?: CartGroupKey) => {
    setArrange(target);
    setArrangeDate(from?.mealDate ?? presetTarget?.mealDate ?? dates[0] ?? todayISO());
    setArrangeMeal(from?.mealType ?? presetTarget?.mealType ?? 'dinner');
  };

  const confirmArrange = () => {
    if (!arrange) return;
    const to = { mealDate: arrangeDate, mealType: arrangeMeal };
    if (arrange.kind === 'candidate') scheduleCandidate(arrange.dishId, to);
    else if (arrange.mode === 'move') moveLine(arrange.line, to);
    else copyLine(arrange.line, to);
    // 目标日期在 7 天窗口外时把窗口挪过去，避免「已排好但看板上找不到」
    if (arrangeDate < dates[0] || arrangeDate > dates[dates.length - 1]) {
      const nextStart = arrangeDate < dates[0] ? arrangeDate : shiftDay(arrangeDate, -(PLAN_DAYS - 1));
      setStartDate(nextStart < todayISO() ? todayISO() : nextStart);
    }
    setArrange(null);
    toast(
      arrange.kind === 'candidate'
        ? `已把「${arrange.title}」安排到 ${relativeDayLabel(arrangeDate)}·${MEAL_LABEL[arrangeMeal]}`
        : `已${arrange.mode === 'move' ? '移动' : '复制'}到 ${relativeDayLabel(arrangeDate)}·${MEAL_LABEL[arrangeMeal]}`,
      'success',
    );
  };

  const submitNow = async (late = false) => {
    if (submittingRef.current) return;
    const currentCandidates = useCart.getState().candidates;
    if (currentCandidates.length > 0) {
      setConfirmOpen(true);
      return;
    }
    const currentGroups = cartGroups(useCart.getState().lines).filter((group) => group.lines.length > 0);
    if (currentGroups.length === 0) {
      toast('还没有安排任何菜', 'error');
      return;
    }

    submittingRef.current = true;
    setSubmitting(true);
    const succeededKeys = new Set<string>();
    try {
      for (const group of currentGroups) {
        await api.householdMenus.put({
          mealDate: group.mealDate,
          mealType: group.mealType,
          headcount,
          note: useCart.getState().orderNote,
          late,
          expectedUpdatedAt: expectedUpdatedAt[groupKeyOf(group)],
          // 今天的菜单走即时通知；未来多日由整批结束后的一条摘要统一推送
          notify: group.mealDate === todayISO(),
          items: group.lines.map((line) => ({ dishId: line.dishId, servings: line.servings, note: line.note })),
        });
        succeededKeys.add(groupKeyOf(group));
        // 成功的组立刻从草稿里摘掉：重试时只处理失败组
        for (const line of group.lines) removeLine(line);
      }
      const succeededGroups = currentGroups.filter((group) => succeededKeys.has(groupKeyOf(group)));
      const future = succeededGroups.filter((group) => group.mealDate > todayISO());
      if (future.length > 0) {
        void api.householdMenus.notifySummary(
          future.map((group) => ({
            mealDate: group.mealDate,
            mealType: group.mealType,
            dishCount: group.lines.length,
            servings: sumServings(group.lines),
          })),
        );
      }
      useCart.setState({ orderNote: '' });
      toast(`已排好 ${succeededGroups.length} 餐`, 'success');
      navigate(`/chef?date=${succeededGroups[0]?.mealDate ?? todayISO()}`);
    } catch (error) {
      const done = succeededKeys.size;
      if (error instanceof ApiRequestError && error.code === 'CUTOFF_PASSED') {
        setLateConfirm(
          done > 0 ? `${done} 餐已经排好；${error.message}` : error.message,
        );
      } else {
        const message = error instanceof Error ? error.message : '提交失败';
        toast(done > 0 ? `${done} 餐已排好，剩下的没提交成功：${message}` : message, 'error');
      }
    } finally {
      submittingRef.current = false;
      setSubmitting(false);
    }
  };

  // 只读菜谱详情：多日排菜页不重复做日期/份数弹层，直接复用备料页的配料+做法展示
  const detailSummary = useMemo<SummaryDish | null>(() => {
    if (!detailDish) return null;
    return {
      dish_id: detailDish.id,
      name: detailDish.name,
      emoji: detailDish.emoji,
      category: detailDish.category,
      servings: 1,
      order_count: 1,
      is_fried: detailDish.is_fried,
      cook_minutes: detailDish.cook_minutes,
      steps: detailDish.steps,
      image_url: detailDish.image_url,
      ingredients: detailDish.ingredients.map((item) => ({
        name: item.name,
        amount: item.amount,
        is_pantry: item.is_pantry,
        required: item.required,
      })),
    };
  }, [detailDish]);

  const removeAllCandidatesAndSubmit = () => {
    for (const candidate of useCart.getState().candidates) removeCandidate(candidate.dishId);
    setConfirmOpen(false);
    void submitNow(false);
  };

  return (
    <div className="pb-28 lg:pb-8">
      <PageHeader
        title="多日排菜"
        back
        subtitle="先挑菜放进候选池，再点选安排到未来几天"
        action={
          <Button size="sm" disabled={submitting} onClick={() => setReviewOpen(true)}>
            {submitting ? '提交中…' : '去确认'}
          </Button>
        }
      />

      <section className="mt-3 px-4">
        <div className="card flex items-center gap-2 p-3">
          <button
            type="button"
            aria-label="上一周"
            onClick={() => setStartDate((current) => (shiftDay(current, -PLAN_DAYS) < todayISO() ? todayISO() : shiftDay(current, -PLAN_DAYS)))}
            className="glass-control press flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-ink-600"
          >
            <ChevronLeft size={15} />
          </button>
          <div className="min-w-0 flex-1 text-center">
            <p className="text-[13px] font-semibold">
              {relativeDayLabel(dates[0])} → {relativeDayLabel(dates[dates.length - 1])}
            </p>
            <p className="text-[10px] text-ink-400">
              {dates[0]} ~ {dates[dates.length - 1]} · 未来 {PLAN_DAYS} 天
            </p>
          </div>
          <button
            type="button"
            aria-label="下一周"
            onClick={() => setStartDate((current) => shiftDay(current, PLAN_DAYS))}
            className="glass-control press flex h-8 w-8 shrink-0 items-center justify-center rounded-full text-ink-600"
          >
            <ChevronRight size={15} />
          </button>
        </div>
        <div className="mt-2 flex items-center justify-between gap-2 rounded-xl2 bg-cream-100 px-3 py-2">
          <span className="text-[12px] text-ink-500">用餐人数（每餐相同）</span>
          <div className="flex items-center gap-2">
            <button
              type="button"
              disabled={headcount <= 1}
              onClick={() => setHeadcount(headcount - 1)}
              className="press flex h-7 w-7 items-center justify-center rounded-full bg-white text-ink-600 disabled:opacity-40"
            >
              −
            </button>
            <span className="w-6 text-center text-[14px] font-semibold tabular-nums">{headcount}</span>
            <button
              type="button"
              onClick={() => setHeadcount(headcount + 1)}
              className="press flex h-7 w-7 items-center justify-center rounded-full bg-white text-ink-600"
            >
              +
            </button>
          </div>
        </div>
      </section>

      {presetTarget ? (
        <p className="mx-4 mt-2 rounded-xl2 bg-brand-50 px-3 py-2 text-[11px] leading-4 text-brand-600">
          已从总览预选 {relativeDayLabel(presetTarget.mealDate)}·{MEAL_LABEL[presetTarget.mealType]}；点候选菜的「安排」会默认落到这里。
        </p>
      ) : null}

      <section className="mt-4 px-4">
        <div className="card p-3">
          <div className="flex items-center justify-between">
            <p className="text-[14px] font-semibold">候选池 {candidates.length > 0 ? `· ${candidates.length} 道` : ''}</p>
            <span className="text-[11px] text-ink-400">先挑菜，不急着定日期</span>
          </div>
          {candidates.length === 0 ? (
            <p className="mt-2 rounded-xl2 bg-cream-100 px-3 py-2.5 text-[12px] leading-5 text-ink-400">
              下面挑几道想做的菜放进候选池；也可以直接点日期旁边的「安排」。
            </p>
          ) : (
            <div className="mt-2 space-y-2">
              {candidates.map((candidate) => (
                <div key={candidate.dishId} className="glass-control rounded-xl2 px-2.5 py-2">
                  <div className="flex items-center gap-2">
                    <span className="text-lg">{candidate.emoji}</span>
                    <div className="min-w-0 flex-1">
                      <p className="truncate text-[13px] font-medium">{candidate.name}</p>
                      <p className="text-[10px] text-ink-400">{candidate.category}{candidate.note ? ` · ${candidate.note}` : ''}</p>
                    </div>
                    <div className="flex shrink-0 items-center gap-1">
                      <button
                        type="button"
                        aria-label="减少份数"
                        onClick={() => setCandidateServings(candidate.dishId, candidate.servings - 1)}
                        className="flex h-6 w-6 items-center justify-center rounded-full bg-cream-200 text-[13px]"
                      >
                        −
                      </button>
                      <span className="w-5 text-center text-[12px] tabular-nums">{candidate.servings}</span>
                      <button
                        type="button"
                        aria-label="增加份数"
                        onClick={() => setCandidateServings(candidate.dishId, candidate.servings + 1)}
                        className="flex h-6 w-6 items-center justify-center rounded-full bg-cream-200 text-[13px]"
                      >
                        +
                      </button>
                    </div>
                  </div>
                  <div className="mt-1 flex items-center justify-end gap-1.5">
                    <button
                      type="button"
                      onClick={() => setNoteCandidate(candidate)}
                      className="press rounded-full bg-cream-200 px-2 py-1 text-[11px] text-ink-600"
                    >
                      备注
                    </button>
                    <button
                      type="button"
                      onClick={() => openArrange({ kind: 'candidate', dishId: candidate.dishId, title: candidate.name })}
                      className="press rounded-full bg-brand-50 px-2.5 py-1 text-[11px] font-medium text-brand-600"
                    >
                      安排
                    </button>
                    <button
                      type="button"
                      aria-label={`移除 ${candidate.name}`}
                      onClick={() => removeCandidate(candidate.dishId)}
                      className="press flex h-7 w-7 items-center justify-center rounded-full bg-alert/10 text-alert"
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      </section>

      <section className="mt-4 px-4">
        <div className="mb-2 flex items-center justify-between">
          <p className="text-[14px] font-semibold">已排菜</p>
          <span className="text-[11px] text-ink-400">{groups.length} 餐 · {sumServings(lines)} 份</span>
        </div>
        {groups.some((group) => !dates.includes(group.mealDate)) ? (
          <p className="mb-2 rounded-xl2 bg-warn/10 px-3 py-2 text-[11px] leading-4 text-[#8A4B00]">
            还有 {groups.filter((group) => !dates.includes(group.mealDate)).length} 餐在当前 7 天窗口外；确认时会一并提交，切上一周/下一周可查看。
          </p>
        ) : null}
        <div className="space-y-2">
          {dates.map((date) => (
            <div key={date} className="card p-3">
              <div className="flex items-center justify-between">
                <p className="text-[13px] font-semibold">
                  {relativeDayLabel(date)}
                  <span className="ml-1 text-[11px] font-normal text-ink-400">{formatWeekday(date)}</span>
                </p>
                <span className="text-[10px] text-ink-400">{date}</span>
              </div>
              <div className="mt-2 space-y-2">
                {MEALS.map((meal) => {
                  const items = lines.filter((line) => line.mealDate === date && line.mealType === meal);
                  return (
                    <div key={meal} className="rounded-xl2 bg-cream-100/70 p-2">
                      <div className="flex items-center justify-between">
                        <span className="text-[12px] font-medium text-ink-600">
                          {MEAL_LABEL[meal]}
                          {items.length > 0 ? <span className="ml-1 text-[10px] font-normal text-ink-400">{items.length} 道 / {sumServings(items)} 份</span> : null}
                        </span>
                        <button
                          type="button"
                          onClick={() => {
                            if (candidates.length === 0) {
                              toast('候选池是空的，先在下面挑菜', 'info');
                              return;
                            }
                            setPickSlot({ mealDate: date, mealType: meal });
                          }}
                          className="press rounded-full bg-white px-2 py-0.5 text-[10px] font-medium text-brand-600"
                        >
                          + 安排
                        </button>
                      </div>
                      {items.length === 0 ? (
                        <p className="mt-1 text-[10px] text-ink-400">空餐次</p>
                      ) : (
                        <div className="mt-1 space-y-1">
                          {items.map((line) => (
                            <div key={lineKey(line)} className="rounded-lg bg-white/80 px-2 py-1.5">
                              <div className="flex items-center gap-1.5">
                                <span className="text-sm">{line.emoji}</span>
                                <span className="min-w-0 flex-1 truncate text-[12px]">{line.name}</span>
                                <button
                                  type="button"
                                  aria-label="减少份数"
                                  onClick={() => setServings(line, line.servings - 1)}
                                  className="flex h-5 w-5 items-center justify-center rounded-full bg-cream-200 text-[12px]"
                                >
                                  −
                                </button>
                                <span className="w-4 text-center text-[11px] tabular-nums">{line.servings}</span>
                                <button
                                  type="button"
                                  aria-label="增加份数"
                                  onClick={() => setServings(line, line.servings + 1)}
                                  className="flex h-5 w-5 items-center justify-center rounded-full bg-cream-200 text-[12px]"
                                >
                                  +
                                </button>
                              </div>
                              <div className="mt-1 flex items-center justify-end gap-1.5">
                                <button
                                  type="button"
                                  aria-label="备注"
                                  onClick={() => setNoteLine(line)}
                                  className="press rounded-full bg-cream-200 px-2 py-0.5 text-[10px] text-ink-600"
                                >
                                  备注
                                </button>
                                <button
                                  type="button"
                                  aria-label="移动"
                                  onClick={() => openArrange({ kind: 'line', line, mode: 'move' }, { mealDate: line.mealDate, mealType: line.mealType })}
                                  className="press flex h-6 w-6 items-center justify-center rounded-full bg-cream-200 text-ink-600"
                                >
                                  <Move size={11} />
                                </button>
                                <button
                                  type="button"
                                  aria-label="复制"
                                  onClick={() => openArrange({ kind: 'line', line, mode: 'copy' }, { mealDate: line.mealDate, mealType: line.mealType })}
                                  className="press flex h-6 w-6 items-center justify-center rounded-full bg-cream-200 text-ink-600"
                                >
                                  <Copy size={11} />
                                </button>
                                <button
                                  type="button"
                                  aria-label={`移除 ${line.name}`}
                                  onClick={() => removeLine(line)}
                                  className="press flex h-6 w-6 items-center justify-center rounded-full bg-alert/10 text-alert"
                                >
                                  <Trash2 size={11} />
                                </button>
                              </div>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
          ))}
        </div>
      </section>

      <section className="mt-5 px-4">
        <div className="mb-2 flex items-center gap-2">
          <Search size={14} className="text-brand-500" />
          <p className="text-[14px] font-semibold">挑菜</p>
          {hasStock ? (
            <button
              type="button"
              onClick={() => setOnlyCanMake((value) => !value)}
              className={cn(
                'ml-auto rounded-full px-2.5 py-1 text-[11px] font-medium',
                onlyCanMake ? 'bg-fresh text-white' : 'bg-cream-200 text-ink-600',
              )}
            >
              只看能做 · {canMakeCount}
            </button>
          ) : null}
        </div>
        <div className="card space-y-2 p-3">
          <input
            value={keyword}
            onChange={(event) => setKeyword(event.target.value)}
            placeholder="搜菜名或食材"
            className="glass-control h-10 w-full rounded-xl2 px-3 text-[13px] outline-none"
          />
          <div className="flex gap-1.5 overflow-x-auto pb-1">
            {DISH_FILTER_OPTIONS.map((option) => (
              <button
                key={option}
                type="button"
                onClick={() => setCategory(option)}
                className={cn(
                  'shrink-0 rounded-full px-3 py-1.5 text-[12px] font-medium',
                  category === option ? 'warm-gradient text-white' : 'bg-cream-200 text-ink-600',
                )}
              >
                {option}
              </button>
            ))}
          </div>
        </div>
        <div className="mt-3">
          {dishes.error && !dishes.data ? (
            <ErrorState title="菜单没加载出来" description={dishes.error} onRetry={dishes.reload} />
          ) : dishes.loading && !dishes.data ? (
            <div className="grid grid-cols-2 gap-3">
              <Skeleton className="h-48 w-full" />
              <Skeleton className="h-48 w-full" />
            </div>
          ) : listedDishes.length === 0 ? (
            <EmptyState emoji="🔍" title="没找到这道菜" description="换个关键词或分类试试。" />
          ) : (
            <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
              {listedDishes.map((dish: Dish) => (
                <DishCard
                  key={dish.id}
                  dish={dish}
                  servings={plannedServings.get(dish.id)}
                  ingredientHits={ingredientHits.get(dish.id)}
                  stockInfo={stockInfo.get(dish.id)}
                  substitutions={substitutions.get(dish.id)}
                  onAdd={() => {
                    addCandidate(dish);
                    toast(`已加入候选池：${dish.name}`, 'success');
                  }}
                  onOpen={() => setDetailDish(dish)}
                />
              ))}
            </div>
          )}
        </div>
      </section>

      <Sheet open={detailDish !== null} onClose={() => setDetailDish(null)} title={detailDish?.name ?? '菜品详情'}>
        <div className="pb-6">
          {detailSummary ? <DishRecipeDetail dish={detailSummary} /> : null}
          <div className="px-4 pt-2">
            <Button
              block
              onClick={() => {
                if (!detailDish) return;
                addCandidate(detailDish);
                toast(`已加入候选池：${detailDish.name}`, 'success');
                setDetailDish(null);
              }}
            >
              加入候选池
            </Button>
          </div>
        </div>
      </Sheet>

      <NoteSheet
        open={noteCandidate !== null}
        title={`${noteCandidate?.name ?? ''} 的备注`}
        initial={noteCandidate?.note ?? ''}
        onClose={() => setNoteCandidate(null)}
        onSave={(note) => {
          if (noteCandidate) setCandidateNote(noteCandidate.dishId, note);
        }}
      />
      <NoteSheet
        open={noteLine !== null}
        title={`${noteLine?.name ?? ''} 的备注`}
        initial={noteLine?.note ?? ''}
        onClose={() => setNoteLine(null)}
        onSave={(note) => {
          if (noteLine) setLineNote(noteLine, note);
        }}
      />

      <Sheet
        open={pickSlot !== null}
        onClose={() => setPickSlot(null)}
        title={pickSlot ? `从候选池安排到 ${relativeDayLabel(pickSlot.mealDate)}·${MEAL_LABEL[pickSlot.mealType]}` : '从候选池安排'}
      >
        <div className="space-y-2 pb-6">
          {candidates.map((candidate) => (
            <button
              key={candidate.dishId}
              type="button"
              onClick={() => {
                if (!pickSlot) return;
                scheduleCandidate(candidate.dishId, pickSlot);
                setPickSlot(null);
                toast(`已把「${candidate.name}」放到 ${relativeDayLabel(pickSlot.mealDate)}·${MEAL_LABEL[pickSlot.mealType]}`, 'success');
              }}
              className="glass-control press flex w-full items-center gap-2 rounded-xl2 px-3 py-2.5 text-left"
            >
              <span className="text-lg">{candidate.emoji}</span>
              <span className="min-w-0 flex-1 truncate text-[13px] font-medium">{candidate.name}</span>
              <span className="text-[11px] text-ink-400">× {candidate.servings}</span>
            </button>
          ))}
        </div>
      </Sheet>

      <Sheet
        open={arrange !== null}
        onClose={() => setArrange(null)}
        title={arrange?.kind === 'candidate' ? `安排「${arrange.title}」` : arrange?.mode === 'move' ? '移动到' : '复制到'}
      >
        <div className="space-y-3 pb-6">
          <p className="text-[12px] text-ink-400">选一个日期和餐次；同餐次已有同名菜时会合并份数。</p>
          <div className="grid grid-cols-2 gap-2">
            {dates.map((date) => (
              <button
                key={date}
                type="button"
                onClick={() => setArrangeDate(date)}
                className={cn(
                  'rounded-xl2 border px-2.5 py-2 text-left text-[12px]',
                  arrangeDate === date ? 'border-brand-300 bg-brand-50 font-medium' : 'glass-control',
                )}
              >
                <span className="block">{relativeDayLabel(date)}</span>
                <span className="text-[10px] text-ink-400">{date}</span>
              </button>
            ))}
          </div>
          <div className="flex gap-2">
            {MEALS.map((meal) => (
              <button
                key={meal}
                type="button"
                onClick={() => setArrangeMeal(meal)}
                className={cn(
                  'flex-1 rounded-full py-2 text-[13px] font-medium',
                  arrangeMeal === meal ? 'warm-gradient text-white' : 'bg-cream-200 text-ink-600',
                )}
              >
                {MEAL_LABEL[meal]}
              </button>
            ))}
          </div>
          <input
            type="date"
            value={arrangeDate}
            min={todayISO()}
            onChange={(event) => {
              if (event.target.value) setArrangeDate(event.target.value);
            }}
            className="glass-control h-10 w-full rounded-xl2 px-3 text-[13px] text-ink-600"
          />
          <Button block disabled={!arrangeDate} onClick={confirmArrange}>
            确认{arrange?.kind === 'candidate' ? '安排' : arrange?.mode === 'move' ? '移动' : '复制'}
          </Button>
        </div>
      </Sheet>

      <ConfirmSheet
        open={reviewOpen}
        title="确认多日菜单"
        confirmLabel={candidates.length > 0 ? '移除未安排并提交' : '确认提交'}
        cancelLabel="再改改"
        busy={submitting}
        summary={
          <div className="space-y-2">
            <div className="max-h-72 space-y-1.5 overflow-auto">
              {groups.length === 0 ? (
                <p className="rounded-xl2 bg-cream-100 px-3 py-2 text-[12px] text-ink-400">
                  还没有安排任何菜，先回到排菜板把候选菜放进日期餐次。
                </p>
              ) : (
                groups.map((group) => (
                  <div key={groupKeyOf(group)} className="rounded-xl2 bg-cream-100 px-3 py-2">
                    <p className="text-[13px] font-semibold">
                      {relativeDayLabel(group.mealDate)} · {MEAL_LABEL[group.mealType]}
                      <span className="ml-1.5 text-[11px] font-normal text-ink-400">
                        {group.lines.length} 道 / {sumServings(group.lines)} 份
                      </span>
                    </p>
                    <p className="mt-0.5 text-[11px] leading-4 text-ink-500">
                      {group.lines.map((line) => `${line.name}×${line.servings}${line.note ? `（${line.note}）` : ''}`).join('、')}
                    </p>
                  </div>
                ))
              )}
            </div>
            {candidates.length > 0 ? (
              <p className="rounded-xl2 bg-warn/10 px-3 py-2 text-[11px] leading-4 text-[#8A4B00]">
                候选池还有 {candidates.length} 道未安排；点「移除未安排并提交」会把它们从本机草稿删掉。
              </p>
            ) : null}
            <p className="text-[11px] text-ink-400">用餐人数：{headcount} 人 · 每餐相同</p>
          </div>
        }
        warning="提交后按日期餐次逐组替换家庭菜单；已开始做菜或已完成的餐次会被服务端拒绝，成功的餐次会立即从草稿移除。"
        onClose={() => setReviewOpen(false)}
        onConfirm={() => {
          setReviewOpen(false);
          if (useCart.getState().candidates.length > 0) {
            removeAllCandidatesAndSubmit();
          } else {
            void submitNow(false);
          }
        }}
      />

      <ConfirmSheet
        open={confirmOpen}
        title="还有菜没安排"
        confirmLabel="移除并提交"
        cancelLabel="先回去安排"
        summary={
          <div className="rounded-xl2 bg-cream-100 p-3">
            <p className="text-[14px] font-semibold">候选池里还有 {candidates.length} 道菜</p>
            <p className="mt-1 text-[11px] leading-5 text-ink-400">
              {candidates.map((item) => item.name).join('、')}。提交只会把这些菜留在本机候选池，不会进入任何一餐。
            </p>
          </div>
        }
        warning="选择「移除并提交」会把未安排的菜从候选池删掉；它们不会进入家庭菜单。"
        onClose={() => setConfirmOpen(false)}
        onConfirm={removeAllCandidatesAndSubmit}
      />

      <ConfirmSheet
        open={lateConfirm !== null}
        title="已过截单时间"
        confirmLabel="仍然提交"
        cancelLabel="先不提交"
        summary={
          <div className="rounded-xl2 bg-warn/10 p-3 text-[13px] leading-5 text-[#8A4B00]">
            {lateConfirm}
          </div>
        }
        warning="仍然提交会覆盖这一天这一餐的家庭菜单（如已开始做菜则会被拒绝）。"
        onClose={() => setLateConfirm(null)}
        onConfirm={() => {
          setLateConfirm(null);
          void submitNow(true);
        }}
      />

      <div className="mt-4 flex items-center justify-center pb-4 text-[11px] text-ink-400">
        <CalendarDays size={12} className="mr-1" />
        确认后会出现在大厨看板和采购清单
      </div>
    </div>
  );
}
