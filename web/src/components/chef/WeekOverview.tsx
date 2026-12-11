import { ChevronLeft, ChevronRight, PencilLine, Plus } from 'lucide-react';
import { MEAL_LABEL, MEAL_TYPES, type MealType, type Order } from '../../api/types';
import { formatWeekday, relativeDayLabel, shiftDay, todayISO } from '../../lib/format';
import { cn } from '../ui/base';

/** 大厨看板的「未来一周」总览：只读扫描 + 空餐次/待接单菜单的入口 */
export function WeekOverview({
  startDate,
  onChangeStart,
  orders,
  loading,
  error,
  onRetry,
  onSelectDate,
  onEmptySlot,
  onEditMenu,
}: {
  startDate: string;
  onChangeStart: (date: string) => void;
  orders: Order[] | null;
  loading: boolean;
  error: string | null;
  onRetry: () => void;
  onSelectDate: (date: string) => void;
  onEmptySlot: (date: string, mealType: MealType) => void;
  onEditMenu: (date: string, mealType: MealType) => void;
}) {
  const dates = Array.from({ length: 7 }, (_, index) => shiftDay(startDate, index));

  return (
    <section className="mt-3 px-4">
      <div className="card overflow-hidden">
        <div className="flex items-center gap-2 border-b border-cream-200 px-3 py-2.5">
          <div className="min-w-0 flex-1">
            <p className="text-[14px] font-semibold">未来一周</p>
            <p className="text-[10px] text-ink-400">
              {dates[0]} ~ {dates[dates.length - 1]} · 点空餐次去排菜，点待接单菜单去编辑
            </p>
          </div>
          <button
            type="button"
            aria-label="上一周"
            onClick={() => onChangeStart(shiftDay(startDate, -7))}
            className="glass-control press flex h-7 w-7 items-center justify-center rounded-full text-ink-600"
          >
            <ChevronLeft size={14} />
          </button>
          <button
            type="button"
            aria-label="回到今天"
            onClick={() => onChangeStart(todayISO())}
            className="glass-control press rounded-full px-2 py-1 text-[10px] text-ink-600"
          >
            今天
          </button>
          <button
            type="button"
            aria-label="下一周"
            onClick={() => onChangeStart(shiftDay(startDate, 7))}
            className="glass-control press flex h-7 w-7 items-center justify-center rounded-full text-ink-600"
          >
            <ChevronRight size={14} />
          </button>
        </div>

        {error ? (
          <div className="px-3 py-4 text-center text-[12px] text-alert">
            {error}
            <button type="button" onClick={onRetry} className="ml-2 font-medium underline">
              重试
            </button>
          </div>
        ) : loading && orders === null ? (
          <div className="space-y-2 p-3">
            <div className="h-8 animate-pulse rounded-lg bg-cream-200" />
            <div className="h-8 animate-pulse rounded-lg bg-cream-200" />
            <div className="h-8 animate-pulse rounded-lg bg-cream-200" />
          </div>
        ) : (
          <div className="divide-y divide-cream-200">
            {dates.map((date) => (
              <div key={date} className="px-3 py-2">
                <button
                  type="button"
                  onClick={() => onSelectDate(date)}
                  className="flex w-full items-baseline gap-1.5 text-left"
                >
                  <span className="text-[12px] font-semibold">{relativeDayLabel(date)}</span>
                  <span className="text-[10px] text-ink-400">{formatWeekday(date)} · {date}</span>
                </button>
                <div className="mt-1 grid grid-cols-3 gap-1.5">
                  {MEAL_TYPES.map((meal) => {
                    const active = (orders ?? []).filter(
                      (order) =>
                        order.meal_date === date && order.meal_type === meal && order.status !== 'cancelled',
                    );
                    const household = active.find((order) => order.member_id == null);
                    const dishMap = new Map<string, number>();
                    for (const order of active) {
                      for (const item of order.items) {
                        dishMap.set(item.name, (dishMap.get(item.name) ?? 0) + item.servings);
                      }
                    }
                    const dishes = Array.from(dishMap.entries());
                    const status = active.some((order) => order.status === 'cooking')
                      ? '备料中'
                      : active.length > 0 && active.every((order) => order.status === 'done')
                        ? '已完成'
                        : active.length > 0
                          ? '待接单'
                          : '';
                    return (
                      <div
                        key={meal}
                        className={cn(
                          'rounded-lg px-1.5 py-1.5 text-left',
                          active.length > 0 ? 'bg-cream-100' : 'border border-dashed border-cream-300',
                        )}
                      >
                        <div className="flex items-center justify-between gap-1">
                          <span className="text-[10px] font-medium text-ink-600">{MEAL_LABEL[meal]}</span>
                          {active.length === 0 ? (
                            <button
                              type="button"
                              aria-label={`${date} ${MEAL_LABEL[meal]} 去排菜`}
                              onClick={() => onEmptySlot(date, meal)}
                              className="press flex h-5 w-5 items-center justify-center rounded-full bg-white text-brand-600"
                            >
                              <Plus size={11} />
                            </button>
                          ) : household?.status === 'pending' ? (
                            <button
                              type="button"
                              aria-label="编辑家庭菜单"
                              onClick={() => onEditMenu(date, meal)}
                              className="press flex h-5 w-5 items-center justify-center rounded-full bg-white text-brand-600"
                            >
                              <PencilLine size={10} />
                            </button>
                          ) : status ? (
                            <span className="text-[9px] text-ink-400">{status}</span>
                          ) : null}
                        </div>
                        <p className="mt-0.5 line-clamp-2 text-[10px] leading-4 text-ink-500">
                          {dishes.length > 0
                            ? dishes.map(([name, servings]) => `${name}×${servings}`).join(' · ')
                            : '空'}
                        </p>
                      </div>
                    );
                  })}
                </div>
              </div>
            ))}
          </div>
        )}
      </div>
    </section>
  );
}
