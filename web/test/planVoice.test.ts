import { strict as assert } from 'node:assert';
import { describe, it } from 'node:test';
import type { Dish } from '../src/api/types';
import { parseDishNames } from '../src/lib/planVoice';

const dish = (id: number, name: string): Dish => ({ id, name }) as Dish;
const dishes = [dish(1, '番茄炒蛋'), dish(2, '葱油拌面'), dish(3, '紫菜蛋花汤'), dish(4, '糖醋鲤鱼')];

describe('连续报菜名解析', () => {
  it('顿号、和、还有、空格都能拆开，并去掉口述前缀', () => {
    const result = parseDishNames('我想吃番茄炒蛋、葱油拌面还有紫菜蛋花汤', dishes);
    assert.deepEqual(result.matched.map((item) => item.name), ['番茄炒蛋', '葱油拌面', '紫菜蛋花汤']);
    assert.deepEqual(result.unmatched, []);

    const withAnd = parseDishNames('来个番茄炒蛋和葱油拌面吧', dishes);
    assert.deepEqual(withAnd.matched.map((item) => item.name), ['番茄炒蛋', '葱油拌面']);

    const spaced = parseDishNames('番茄炒蛋 糖醋鲤鱼', dishes);
    assert.deepEqual(spaced.matched.map((item) => item.name), ['番茄炒蛋', '糖醋鲤鱼']);
  });

  it('部分菜名至少两个字才参与包含匹配；单字不瞎命中', () => {
    assert.deepEqual(parseDishNames('番茄', dishes).matched.map((item) => item.name), ['番茄炒蛋']);
    assert.deepEqual(parseDishNames('鱼', dishes).matched, []);
  });

  it('菜单里没有的名字原样保留并去重；重复菜名只匹配一次', () => {
    const result = parseDishNames('佛跳墙、番茄炒蛋、番茄炒蛋、佛跳墙', dishes);
    assert.deepEqual(result.matched.map((item) => item.name), ['番茄炒蛋']);
    assert.deepEqual(result.unmatched, ['佛跳墙']);
  });
});
