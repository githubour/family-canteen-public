/**
 * 前端领域类型入口。
 *
 * 跨端共用的类型与常量统一定义在仓库根 `shared/types.ts`，这里原样再导出，
 * 所以已有的 `import { type Dish, MEAL_LABEL } from '../api/types'` 一概不用改。
 * 本文件只留纯前端概念：看板聚合形状、设置表单、筛选选项与 UI 配色。
 */

import {
  DISH_CATEGORIES,
  MEAL_LABEL,
  MEAL_TYPES,
  type MealType,
} from '../../../shared/types';

export * from '../../../shared/types';

export const MEAL_EMOJI: Record<MealType, string> = { breakfast: '🌅', lunch: '☀️', dinner: '🌙' };

/** 餐别标签的展示顺序与配色，后台编辑和点菜页徽章共用；label/emoji 引 shared MEAL_LABEL 与 MEAL_EMOJI，不另抄一份 */
export const MEAL_TAG_META: Record<MealType, { label: string; emoji: string; chip: string; dot: string }> = {
  breakfast: { label: MEAL_LABEL.breakfast, emoji: MEAL_EMOJI.breakfast, chip: 'bg-amber-100 text-amber-700', dot: 'bg-amber-400' },
  lunch: { label: MEAL_LABEL.lunch, emoji: MEAL_EMOJI.lunch, chip: 'bg-brand-50 text-brand-600', dot: 'bg-brand-400' },
  dinner: { label: MEAL_LABEL.dinner, emoji: MEAL_EMOJI.dinner, chip: 'bg-cool/10 text-cool', dot: 'bg-cool' },
};

/** 餐次切换器的选项，顺序与 MEAL_TYPES 一致 */
export const MEAL_OPTIONS = MEAL_TYPES.map((value) => ({ value, label: MEAL_LABEL[value] }));

/** 点菜页分类筛选选项：「全部」是纯前端概念，其余 6 项与后端 DISH_CATEGORIES 同源 */
export const DISH_FILTER_OPTIONS = ['全部', ...DISH_CATEGORIES] as const;
