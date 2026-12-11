import type { Dish } from '../../api/types';
import { Sheet } from '../ui/feedback';
import { AiDishPanel } from './AiDishPanel';

/**
 * AI 加菜弹层：库存弹层里认出净菜的「去加菜」、后台「新菜」页签的「AI 补齐」都用它；
 * 首页不再单独开这个入口，而是由 AiHelperSheet 分流后内嵌 AiDishPanel。
 *
 * 草稿跟着弹层走：关掉即弃，再开从一句话重新来；
 * seed 是外部带来的预填（如库存弹层认出净菜），只吃面板挂载那一次。
 */
export function AiDishSheet({
  open,
  onClose,
  seed = '',
  autoRun = false,
  onCreated,
}: {
  open: boolean;
  onClose: () => void;
  /** 外部带来的预填文案；换一份 seed 会重挂面板，旧草稿不残留 */
  seed?: string;
  /** 预填后立刻起草：新菜建议已经是一个明确菜名，不再让人多点一次「生成草稿」 */
  autoRun?: boolean;
  /** 入库成功的出口：后台新菜建议据此把对应条目从清单里回收 */
  onCreated?: (dish: Dish) => void;
}) {
  return (
    <Sheet open={open} onClose={onClose} title="AI 加菜" maxHeight="88%">
      {/* 弹层关着时面板整体卸载，状态天然归零；key=seed 让「换一个净菜再来」也能重新预填 */}
      <AiDishPanel key={seed} initialText={seed} autoRun={autoRun} onCreated={onCreated} />
    </Sheet>
  );
}
