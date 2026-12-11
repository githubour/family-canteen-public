import { useMemo, useState } from 'react';
import { ChevronDown, Copy, ImageDown, Store } from 'lucide-react';
import { api } from '../../api/client';
import type { PurchaseRangeItem } from '../../api/types';
import { useServerEvents } from '../../api/sse';
import { AmountEditSheet } from './AmountEditSheet';
import { PurchaseRow } from '../PurchaseRow';
import { Button, cn } from '../ui/base';
import { EmptyState, ErrorState, Progress, Skeleton } from '../ui/feedback';
import { toast } from '../ui/toast';
import { useAsync } from '../../hooks/useAsync';
import { groupBy } from '../../lib/collection';
import { buildPoster, copyText, downloadPoster } from '../../lib/poster';
import { runAction } from '../../lib/runAction';

/**
 * 跨日采购视图：范围内所有未取消订单按食材合并，显示来源日期与总量。
 * 手动条目仍归单日清单；这里只处理菜谱自动聚合项。
 */
export function RangePurchaseView({ from, to }: { from: string; to: string }) {
  const query = useAsync(() => api.purchase.range(from, to), [from, to]);
  const current = query.data?.list ?? null;
  const [editing, setEditing] = useState<PurchaseRangeItem | null>(null);
  const [pantryOpen, setPantryOpen] = useState(false);
  const [optionalOpen, setOptionalOpen] = useState(false);
  const [hiddenOpen, setHiddenOpen] = useState(false);

  useServerEvents({
    'purchase:updated': query.reload,
    'order:created': query.reload,
    'order:updated': query.reload,
    'order:deleted': query.reload,
  });

  const groups = useMemo(
    () => [...groupBy(current?.to_buy ?? [], (item) => item.category).entries()],
    [current],
  );

  const toggle = async (item: PurchaseRangeItem) => {
    await runAction(async () => {
      const result = await api.purchase.setRangeState({
        from,
        to,
        ingredientId: item.ingredient_id as number,
        checked: !item.checked,
      });
      query.setData(result);
    }, '没勾上，请重试');
  };

  const saveEdit = async (item: PurchaseRangeItem, amount: number | null, note: string | null) => {
    await runAction(async () => {
      const result = await api.purchase.setRangeState({
        from,
        to,
        ingredientId: item.ingredient_id as number,
        overrideAmount: amount,
        note,
      });
      query.setData(result);
      setEditing(null);
      toast('已更新采购数量', 'success');
    }, '没保存上，请重试');
  };

  const hideItem = async (item: PurchaseRangeItem) => {
    await runAction(async () => {
      const result = await api.purchase.setRangeHidden({ from, to, ingredientId: item.ingredient_id as number, hidden: true });
      query.setData(result);
      setEditing(null);
      toast(`已把「${item.name}」从整个范围去掉`, 'success');
    }, '没去掉，请重试');
  };

  const restoreItem = async (item: PurchaseRangeItem) => {
    await runAction(async () => {
      const result = await api.purchase.setRangeHidden({ from, to, ingredientId: item.ingredient_id as number, hidden: false });
      query.setData(result);
      toast(`已恢复 ${item.name}`, 'success');
    }, '没恢复，请重试');
  };

  const exportText = async () => {
    if (!current) return;
    const rows = [
      `采购清单 ${from} ~ ${to}`,
      `共 ${current.total} 项 · 已买 ${current.checked_count} 项 · 预估 ¥${current.estimated_cost}`,
      ...groups.flatMap(([category, items]) => [
        `${category}`,
        ...items.map((item) => `${item.checked ? '☑' : '☐'} ${item.name}   ${item.amount_text}`),
      ]),
    ];
    const ok = await copyText(rows.join('\n'));
    toast(ok ? '清单文本已复制' : '复制失败，请手动选择文本', ok ? 'success' : 'error');
  };

  const exportImage = () => {
    if (!current || current.total === 0) {
      toast('清单还是空的', 'error');
      return;
    }
    const dataUrl = buildPoster({
      title: `采购清单 · ${from.slice(5)} ~ ${to.slice(5)}`,
      subtitle: `共 ${current.total} 项 · 已买 ${current.checked_count} 项 · 预估 ¥${current.estimated_cost}`,
      sections: groups.map(([category, items]) => ({
        heading: category,
        rows: items.map((item) => `${item.checked ? '☑' : '☐'} ${item.name}   ${item.amount_text}`),
      })),
      footer: `跨日采购 · ${from} 至 ${to}`,
    });
    downloadPoster(dataUrl, `采购清单-${from}-${to}.png`);
    toast('清单图已保存', 'success');
  };

  if (query.error && !current) {
    return (
      <div className="px-4 pt-4">
        <ErrorState title="跨日采购清单没加载出来" description={query.error} onRetry={query.reload} />
      </div>
    );
  }
  if (query.loading && !current) {
    return (
      <div className="space-y-2.5 px-4 pt-4">
        <Skeleton className="h-24 w-full" />
        <Skeleton className="h-14 w-full" />
        <Skeleton className="h-14 w-full" />
      </div>
    );
  }
  if (!current || (current.total === 0 && current.hidden.length === 0)) {
    return (
      <div className="px-4 pt-4">
        <EmptyState
          emoji="🧺"
          title="这个范围还没有需要买的东西"
          description="等家庭菜单排好，系统会按范围内所有餐次自动合并食材。"
        />
      </div>
    );
  }

  return (
    <>
      <section className="mt-3 px-4">
        <div className="card p-4">
          <div className="flex items-end justify-between">
            <div>
              <p className="text-[13px] text-ink-400">跨日采购进度</p>
              <p className="mt-0.5 text-[22px] font-semibold leading-none tabular-nums">
                {current.checked_count}
                <span className="text-[13px] font-normal text-ink-400"> / {current.total} 项</span>
              </p>
            </div>
            <div className="text-right">
              <p className="text-[11px] text-ink-400">预估花费</p>
              <p className="text-[16px] font-semibold text-brand-600 tabular-nums">¥{current.estimated_cost}</p>
            </div>
          </div>
          <div className="mt-3">
            <Progress value={current.checked_count} max={current.total} tone="fresh" />
          </div>
          <p className="mt-2 text-[11px] leading-4 text-ink-400">
            {from} ~ {to} · 来自 {current.generated_from} 份未取消订单；勾选/改量会写回各日期餐次
          </p>
        </div>
      </section>

      <div className={cn(groups.length > 1 && 'lg:grid lg:grid-cols-2 lg:items-start lg:gap-x-4')}>
        {groups.map(([category, items]) => (
          <section key={category} className="mt-4 px-4">
            <div className="mb-2 flex items-center gap-1.5">
              <Store size={14} className="text-brand-500" />
              <p className="text-[14px] font-semibold">{category}</p>
              <span className="text-[11px] text-ink-400">{items.length} 项</span>
            </div>
            <div className="space-y-2">
              {items.map((item) => (
                <PurchaseRow
                  key={item.ingredient_id}
                  item={item}
                  onToggle={() => void toggle(item)}
                  onEdit={() => setEditing(item)}
                />
              ))}
            </div>
          </section>
        ))}
      </div>

      {current.optional.length > 0 ? (
        <section className="mt-4 px-4">
          <button
            type="button"
            onClick={() => setOptionalOpen((value) => !value)}
            className="card press flex w-full items-center gap-2 border-dashed border-cream-400 p-3.5 text-left"
          >
            <span className="text-lg">🍃</span>
            <div className="flex-1">
              <p className="text-[14px] font-semibold">可选加购 {current.optional.length} 项</p>
              <p className="text-[11px] text-ink-400">不买也能做出这些菜，顺路想要再拿</p>
            </div>
            <ChevronDown size={16} className={cn('text-ink-400 transition', optionalOpen && 'rotate-180')} />
          </button>
          {optionalOpen ? (
            <div className="mt-2 space-y-2">
              {current.optional.map((item) => (
                <PurchaseRow
                  key={item.ingredient_id}
                  item={item}
                  onToggle={() => void toggle(item)}
                  onEdit={() => setEditing(item)}
                />
              ))}
            </div>
          ) : null}
        </section>
      ) : null}

      {current.pantry.length > 0 ? (
        <section className="mt-4 px-4">
          <button
            type="button"
            onClick={() => setPantryOpen((value) => !value)}
            className="card press flex w-full items-center gap-2 p-3.5 text-left"
          >
            <span className="text-lg">🧂</span>
            <div className="flex-1">
              <p className="text-[14px] font-semibold">常备调料 {current.pantry.length} 种</p>
              <p className="text-[11px] text-ink-400">家里通常都有，不用专门跑一趟</p>
            </div>
            <ChevronDown size={16} className={cn('text-ink-400 transition', pantryOpen && 'rotate-180')} />
          </button>
          {pantryOpen ? (
            <div className="mt-2 flex flex-wrap gap-1.5">
              {current.pantry.map((item) => (
                <span key={item.ingredient_id} className="glass-control rounded-full px-2.5 py-1 text-[12px] text-ink-600">
                  {item.name} {item.amount_text}
                </span>
              ))}
            </div>
          ) : null}
        </section>
      ) : null}

      {current.hidden.length > 0 ? (
        <section className="mt-4 px-4">
          <button
            type="button"
            onClick={() => setHiddenOpen((value) => !value)}
            className="glass-control press flex w-full items-center justify-between rounded-xl2 border border-dashed border-cream-400 px-3 py-2.5 text-[12px] text-ink-500"
          >
            <span>已去掉 {current.hidden.length} 项</span>
            <ChevronDown size={14} className={cn('transition', hiddenOpen && 'rotate-180')} />
          </button>
          {hiddenOpen ? (
            <div className="mt-2 space-y-2">
              {current.hidden.map((item) => (
                <div key={item.ingredient_id} className="flex items-center gap-2 rounded-xl2 bg-cream-100 px-3 py-2">
                  <span className="min-w-0 flex-1 truncate text-[13px] text-ink-500">{item.name}</span>
                  <button
                    type="button"
                    onClick={() => void restoreItem(item)}
                    className="press shrink-0 rounded-full bg-white px-2.5 py-1 text-[11px] font-medium text-brand-600"
                  >
                    恢复
                  </button>
                </div>
              ))}
            </div>
          ) : null}
        </section>
      ) : null}

      <section className="mt-4 px-4">
        <p className="rounded-xl2 bg-cream-100 px-3 py-2 text-[11px] leading-4 text-ink-400">
          跨日视图只汇总菜谱食材；手动添加的采购项请在单日清单里维护。
        </p>
      </section>

      <section className="mt-4 flex gap-2 px-4">
        <Button variant="outline" block onClick={() => void exportText()}>
          <Copy size={15} />
          复制文本
        </Button>
        <Button block onClick={exportImage}>
          <ImageDown size={15} />
          存成图片
        </Button>
      </section>

      {editing ? (
        <AmountEditSheet
          item={editing}
          scope="range"
          onClose={() => setEditing(null)}
          onSave={(amount, note) => saveEdit(editing, amount, note)}
          onHide={() => hideItem(editing)}
        />
      ) : null}
    </>
  );
}
