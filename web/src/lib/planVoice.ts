import type { Dish } from '../api/types';

export interface PlanDictationResult {
  /** 菜单里匹配到的菜（按首次出现顺序去重） */
  matched: Dish[];
  /** 菜单里没有的名字：保留原话，交给用户决定是否提新菜 */
  unmatched: string[];
}

/** 口述里常见的动词/客套前缀：去掉后再拿菜名匹配 */
const PREFIXES = [
  '我想吃',
  '我想做',
  '想吃',
  '要做',
  '我要吃',
  '来个',
  '来一道',
  '来一份',
  '来份',
  '加个',
  '加一道',
  '安排',
  '今天吃',
  '明天吃',
  '后天吃',
  '做',
];

const SUFFIXES = ['吧', '呀', '啊', '哦', '。', '！', '？', '?', '!'];

/** 去掉口述噪音；只处理句首/句尾，不碰菜名中间的字 */
function cleanToken(raw: string): string {
  let value = raw.trim();
  for (const prefix of PREFIXES) {
    if (value.startsWith(prefix)) {
      value = value.slice(prefix.length).trim();
      break;
    }
  }
  for (const suffix of SUFFIXES) {
    if (value.endsWith(suffix)) {
      value = value.slice(0, -suffix.length).trim();
      break;
    }
  }
  return value;
}

/**
 * 「连续报菜名」纯解析：把一段话拆成多个菜名，再和现有菜单匹配。
 *
 * 支持「、，,；; 换行 空格」以及「和 / 还有 / 以及 / 然后」分隔；
 * 先找完全同名，再找包含关系（至少 2 个字），避免「汤」这种单字乱命中。
 * 不在菜单里的名字原样返回，不自动提建议（是否提交由用户决定）。
 */
export function parseDishNames(text: string, dishes: Dish[]): PlanDictationResult {
  const tokens = text
    .split(/[、,，;；\n\s]+|和|还有|以及|然后/)
    .map(cleanToken)
    .filter((token) => token.length > 0);

  const matched = new Map<number, Dish>();
  const unmatched: string[] = [];
  for (const token of tokens) {
    const exact = dishes.find((dish) => dish.name === token);
    const hit =
      exact ??
      dishes.find(
        (dish) => token.length >= 2 && (dish.name.includes(token) || token.includes(dish.name)),
      );
    if (hit) matched.set(hit.id, hit);
    else if (!unmatched.includes(token)) unmatched.push(token);
  }
  return { matched: Array.from(matched.values()), unmatched };
}
