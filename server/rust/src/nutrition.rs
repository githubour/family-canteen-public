//! 每日营养报告：BOM 快照 → 人均摄入 → 对照膳食指南 + 建议文案。
//! 对应 server/src/services/nutritionService.ts（文案逐字对齐）。

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::attendance;
use crate::errors::ApiError;
use crate::orders::is_valid_iso_date;

const STARCHY: [&str; 7] = ["土豆", "山药", "莲藕", "玉米", "红薯", "芋头", "南瓜"];

struct Limits {
    energy_min: f64,
    energy_max: f64,
    protein_min: f64,
    protein_max: f64,
    fat_min: f64,
    fat_max: f64,
    carb_min: f64,
    carb_max: f64,
    fiber_min: f64,
    fiber_max: f64,
    salt_max: f64,
    vegetable_min: f64,
    vegetable_max: f64,
    meat_min: f64,
    meat_max: f64,
    seafood_min: f64,
    seafood_max: f64,
}

const BASE: Limits = Limits {
    energy_min: 1600.0,
    energy_max: 2400.0,
    protein_min: 55.0,
    protein_max: 90.0,
    fat_min: 45.0,
    fat_max: 75.0,
    carb_min: 250.0,
    carb_max: 350.0,
    fiber_min: 25.0,
    fiber_max: 30.0,
    salt_max: 5.0,
    vegetable_min: 300.0,
    vegetable_max: 500.0,
    meat_min: 40.0,
    meat_max: 75.0,
    seafood_min: 40.0,
    seafood_max: 75.0,
};

fn round(value: f64, digits: i32) -> f64 {
    let base = 10f64.powi(digits);
    ((value + f64::EPSILON) * base).round() / base
}

fn scale_limits(scale: f64) -> Limits {
    Limits {
        energy_min: round(BASE.energy_min * scale, 0),
        energy_max: round(BASE.energy_max * scale, 0),
        protein_min: round(BASE.protein_min * scale, 0),
        protein_max: round(BASE.protein_max * scale, 0),
        fat_min: round(BASE.fat_min * scale, 0),
        fat_max: round(BASE.fat_max * scale, 0),
        carb_min: round(BASE.carb_min * scale, 0),
        carb_max: round(BASE.carb_max * scale, 0),
        fiber_min: round(BASE.fiber_min * scale, 0),
        fiber_max: round(BASE.fiber_max * scale, 0),
        salt_max: round(BASE.salt_max * scale, 0),
        vegetable_min: round(BASE.vegetable_min * scale, 0),
        vegetable_max: round(BASE.vegetable_max * scale, 0),
        meat_min: round(BASE.meat_min * scale, 0),
        meat_max: round(BASE.meat_max * scale, 0),
        seafood_min: round(BASE.seafood_min * scale, 0),
        seafood_max: round(BASE.seafood_max * scale, 0),
    }
}

#[derive(Default, Clone, Copy)]
struct Facts {
    kcal: f64,
    protein: f64,
    fat: f64,
    carb: f64,
    sodium: f64,
    fiber: f64,
}

impl Facts {
    fn add(&mut self, other: Facts) {
        self.kcal += other.kcal;
        self.protein += other.protein;
        self.fat += other.fat;
        self.carb += other.carb;
        self.sodium += other.sodium;
        self.fiber += other.fiber;
    }

    fn scale(&self, factor: f64) -> Facts {
        Facts {
            kcal: self.kcal * factor,
            protein: self.protein * factor,
            fat: self.fat * factor,
            carb: self.carb * factor,
            sodium: self.sodium * factor,
            fiber: self.fiber * factor,
        }
    }

    fn rounded(&self) -> Facts {
        Facts {
            kcal: round(self.kcal, 0),
            protein: round(self.protein, 1),
            fat: round(self.fat, 1),
            carb: round(self.carb, 1),
            sodium: round(self.sodium, 0),
            fiber: round(self.fiber, 1),
        }
    }

    fn as_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("kcal".into(), num(self.kcal));
        m.insert("protein".into(), num(self.protein));
        m.insert("fat".into(), num(self.fat));
        m.insert("carb".into(), num(self.carb));
        m.insert("sodium".into(), num(self.sodium));
        m.insert("fiber".into(), num(self.fiber));
        Value::Object(m)
    }
}

fn num(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

struct Usage {
    ingredient_id: i64,
    name: String,
    category: String,
    amount: f64,
    facts: Facts,
}

/// BOM 快照逐条校验后合并（同 parseBomSnapshot：身份、用量、六项营养齐全才收）
fn parse_bom(raw: &str) -> Vec<(i64, String, String, f64, Facts)> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let ingredient_id = obj.get("ingredient_id").and_then(|v| v.as_i64());
        let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let amount = obj.get("amount").and_then(|v| v.as_f64());
        let nums: Vec<Option<f64>> = ["kcal", "protein", "fat", "carb", "sodium", "fiber"]
            .iter()
            .map(|k| obj.get(*k).and_then(|v| v.as_f64()))
            .collect();
        let (Some(id), false, Some(amount)) = (ingredient_id, name.is_empty(), amount) else {
            continue;
        };
        if nums.iter().any(|n| n.is_none()) {
            continue;
        }
        let f = |i: usize| nums[i].unwrap_or(0.0);
        let category = obj
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push((
            id,
            name.to_string(),
            category,
            amount,
            Facts {
                kcal: f(0),
                protein: f(1),
                fat: f(2),
                carb: f(3),
                sodium: f(4),
                fiber: f(5),
            },
        ));
    }
    out
}

fn build_usage(rows: &[(i64, String)]) -> Vec<Usage> {
    let mut usage: Vec<Usage> = Vec::new();
    for (servings, bom) in rows {
        for (id, name, category, amount, facts) in parse_bom(bom) {
            let total_amount = amount * (*servings as f64);
            match usage.iter_mut().find(|u| u.ingredient_id == id) {
                Some(existing) => existing.amount += total_amount,
                None => usage.push(Usage {
                    ingredient_id: id,
                    name,
                    category,
                    amount: total_amount,
                    facts,
                }),
            }
        }
    }
    usage
}

/// 供汇总页趋势复用：BOM 快照展开后的未舍入总热量
pub fn snapshot_kcal(rows: &[(i64, String)]) -> f64 {
    totals_of(&build_usage(rows)).kcal
}

fn totals_of(usage: &[Usage]) -> Facts {
    let mut totals = Facts::default();
    for row in usage {
        totals.add(row.facts.scale(row.amount / 100.0));
    }
    totals
}

fn status_of(value: f64, min: f64, max: f64) -> &'static str {
    if value < min {
        "low"
    } else if value > max {
        "high"
    } else {
        "ok"
    }
}

fn reference(label: &str, value: f64, unit: &str, min: f64, max: f64, scale: f64) -> Value {
    let scaled_min = round(min * scale, 0);
    let scaled_max = round(max * scale, 0);
    let mut m = Map::new();
    m.insert("label".into(), Value::String(label.to_string()));
    m.insert("value".into(), num(round(value, 1)));
    m.insert("unit".into(), Value::String(unit.to_string()));
    m.insert("min".into(), num(scaled_min));
    m.insert("max".into(), num(scaled_max));
    m.insert(
        "status".into(),
        Value::String(status_of(value, scaled_min, scaled_max).into()),
    );
    Value::Object(m)
}

fn grams(value: f64) -> String {
    format!("{}g", value.round() as i64)
}

fn range_text(label: &str, min: f64, max: f64, partial: bool) -> String {
    if partial {
        format!(
            "按在家餐次折算，{label}推荐约 {}~{}g。",
            min as i64, max as i64
        )
    } else {
        format!(
            "膳食指南建议每人每天 {label} {}~{}g。",
            min as i64, max as i64
        )
    }
}

fn advice(id: &str, level: &str, title: String, detail: String) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), Value::String(id.to_string()));
    m.insert("level".into(), Value::String(level.to_string()));
    m.insert("title".into(), Value::String(title));
    m.insert("detail".into(), Value::String(detail));
    Value::Object(m)
}

struct Ctx {
    salt: f64,
    fat_ratio: f64,
    vegetable: f64,
    seafood: f64,
    dish_count: i64,
    home_meals: i64,
    scale: f64,
}

fn build_advice(
    conn: &Connection,
    meal_date: &str,
    per_capita: &Facts,
    ctx: &Ctx,
    limits: &Limits,
) -> Result<Vec<Value>, ApiError> {
    if ctx.dish_count == 0 {
        return Ok(vec![advice(
            "empty",
            "info",
            "这一天还没有点菜".into(),
            "去点菜页选几道菜，营养分析会自动根据配料表生成。".into(),
        )]);
    }
    let mut out: Vec<Value> = Vec::new();
    let partial = ctx.scale < 1.0;

    if partial {
        out.push(advice(
            "partial-day",
            "info",
            format!("只统计了在家吃的 {} 餐", ctx.home_meals),
            format!(
                "这一天另有 {} 餐在外吃，不计入这里的人均口径；下面的推荐区间已按在家餐次等比折算，数值偏低不代表当天摄入不足。",
                3 - ctx.home_meals
            ),
        ));
    }

    if ctx.vegetable < limits.vegetable_min {
        out.push(advice(
            "vegetable-low",
            "warn",
            format!("蔬菜只有 {}，明显偏少", grams(ctx.vegetable)),
            format!(
                "{}加一道清炒西兰花或清炒时蔬就能补上，成本很低。",
                range_text("蔬菜", limits.vegetable_min, limits.vegetable_max, partial)
            ),
        ));
    } else if ctx.vegetable > limits.vegetable_max * 1.3 {
        out.push(advice(
            "vegetable-high",
            "info",
            format!("蔬菜 {}，量很足", grams(ctx.vegetable)),
            "已超过推荐上限，注意主食与蛋白质的搭配别被挤掉。".into(),
        ));
    } else {
        out.push(advice(
            "vegetable-ok",
            "good",
            format!("蔬菜 {}，落在推荐区间", grams(ctx.vegetable)),
            "维持这个蔬菜量，长期来看很稳。".into(),
        ));
    }

    if ctx.salt > limits.salt_max {
        out.push(advice(
            "salt-high",
            "warn",
            format!(
                "折合食盐约 {:.1}g，超过 {}g 上限",
                ctx.salt, limits.salt_max as i64
            ),
            "主要来自酱油、豆瓣酱等调味料。下一顿炒菜可以少放半勺生抽，或改用醋、柠檬提味。".into(),
        ));
    } else if ctx.salt > 0.0 && ctx.salt <= limits.salt_max * 0.6 {
        out.push(advice(
            "salt-low",
            "good",
            format!("食盐约 {:.1}g，口味清淡", ctx.salt),
            format!(
                "远低于{} {}g 的建议上限，继续保持。",
                if partial { "折算后" } else { "每日" },
                limits.salt_max as i64
            ),
        ));
    }

    if ctx.fat_ratio > 35.0 {
        out.push(advice(
            "fat-high",
            "warn",
            format!("脂肪供能比 {:.1}%，偏高", ctx.fat_ratio),
            "今天菜里有油炸或红烧类。下一餐可以换成清蒸、白灼，把用油量压下来。".into(),
        ));
    } else if ctx.fat_ratio > 0.0 && ctx.fat_ratio < 20.0 {
        out.push(advice(
            "fat-low",
            "info",
            format!("脂肪供能比 {:.1}%，偏低", ctx.fat_ratio),
            "适量油脂有助于吸收脂溶性维生素，可以加一小勺坚果或芝麻油。".into(),
        ));
    }

    if per_capita.protein < limits.protein_min {
        out.push(advice(
            "protein-low",
            "info",
            format!("蛋白质 {}，略低于推荐", grams(per_capita.protein)),
            format!(
                "{}下一餐加一道白灼虾、香菇炖鸡或一个水煮蛋，就能补足。",
                range_text("蛋白质", limits.protein_min, limits.protein_max, partial)
            ),
        ));
    } else {
        out.push(advice(
            "protein-ok",
            "good",
            format!("蛋白质 {}，达标", grams(per_capita.protein)),
            "优质蛋白来源覆盖得不错。".into(),
        ));
    }

    if per_capita.fiber < limits.fiber_min {
        out.push(advice(
            "fiber-low",
            "info",
            format!("膳食纤维 {}，偏少", grams(per_capita.fiber)),
            format!(
                "{}把部分白米饭换成杂粮饭，或多一道菌菇、豆类菜，提升很快。",
                range_text("膳食纤维", limits.fiber_min, limits.fiber_max, partial)
            ),
        ));
    }

    if ctx.seafood == 0.0 {
        out.push(advice(
            "seafood-none",
            "info",
            "今天没有水产品".into(),
            "指南建议每周吃鱼 2 次或水产品 300~500g，白灼虾、蒜蓉粉丝蒸扇贝都是低油做法。".into(),
        ));
    }

    // 近 3 天重复出现的菜（按订单行上的菜名快照，菜被删也能识别）
    let start =
        crate::orders::add_days_public(meal_date, -2).unwrap_or_else(|| meal_date.to_string());
    let mut stmt = conn.prepare(
        "SELECT oi.dish_name AS name, COUNT(DISTINCT o.meal_date) AS days
           FROM order_items oi JOIN orders o ON o.id = oi.order_id
          WHERE o.meal_date >= ? AND o.meal_date <= ? AND o.status != 'cancelled'
          GROUP BY oi.dish_name HAVING days >= 2 ORDER BY days DESC LIMIT 3",
    )?;
    let rows = stmt.query_map([start, meal_date.to_string()], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
    })?;
    let mut repeats = Vec::new();
    for row in rows {
        repeats.push(row?);
    }
    for (name, days) in repeats {
        out.push(advice(
            &format!("repeat-{name}"),
            "info",
            format!("「{name}」近 3 天出现了 {days} 次"),
            "同一道菜连着吃容易腻，也减少了食材多样性。可以试试同类别里其它菜。".into(),
        ));
    }

    if out
        .iter()
        .all(|item| item.get("level").and_then(|v| v.as_str()) == Some("good"))
    {
        out.push(advice(
            "overall",
            "good",
            "今日搭配整体均衡".into(),
            "蔬菜、蛋白质、油盐都在合理范围内，保持这个节奏就好。".into(),
        ));
    }
    Ok(out)
}

pub fn build_report(conn: &Connection, meal_date: &str) -> Result<Value, ApiError> {
    if !is_valid_iso_date(meal_date) {
        return Err(ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"));
    }
    let meals = attendance::day_attendance(conn, meal_date)?;
    let home_meals = meals
        .iter()
        .filter(|m| m.get("at_home").and_then(|v| v.as_bool()) == Some(true))
        .count() as i64;
    let scale = if home_meals > 0 {
        home_meals as f64 / 3.0
    } else {
        0.0
    };
    let limits = scale_limits(scale);

    let mut item_rows: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT oi.servings, oi.bom FROM order_items oi JOIN orders o ON o.id = oi.order_id
              WHERE o.meal_date = ? AND o.status != 'cancelled'",
        )?;
        let rows = stmt.query_map([meal_date], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            item_rows.push(row?);
        }
    }
    let dish_count = item_rows.len() as i64;

    let max_headcount: i64 = conn.query_row(
        "SELECT COALESCE(MAX(headcount), 0) FROM orders WHERE meal_date = ? AND status != 'cancelled'",
        [meal_date],
        |r| r.get(0),
    )?;
    let headcount = if max_headcount > 0 {
        max_headcount
    } else {
        crate::orders::default_headcount(conn)
    };

    let usage = build_usage(&item_rows);
    let totals = totals_of(&usage);

    let mut vegetable_gram = 0.0;
    let mut meat_gram = 0.0;
    let mut seafood_gram = 0.0;
    let mut category_kcal: Vec<(String, f64)> = Vec::new();
    for row in &usage {
        let kcal = row.facts.kcal * (row.amount / 100.0);
        match category_kcal.iter_mut().find(|(c, _)| *c == row.category) {
            Some(entry) => entry.1 += kcal,
            None => category_kcal.push((row.category.clone(), kcal)),
        }
        if row.category == "蔬果" && !STARCHY.contains(&row.name.as_str()) {
            vegetable_gram += row.amount;
        }
        if row.category == "肉禽蛋" {
            meat_gram += row.amount;
        }
        if row.category == "水产" {
            seafood_gram += row.amount;
        }
    }

    let per_capita = totals.scale(1.0 / headcount as f64);
    let salt_gram = per_capita.sodium * 2.54 / 1000.0;
    let fat_ratio = if per_capita.kcal > 0.0 {
        ((per_capita.fat * 9.0) / per_capita.kcal) * 100.0
    } else {
        0.0
    };
    let vegetable_per_capita = vegetable_gram / headcount as f64;
    let meat_per_capita = meat_gram / headcount as f64;
    let seafood_per_capita = seafood_gram / headcount as f64;

    let references = vec![
        reference(
            "能量",
            per_capita.kcal,
            "kcal",
            BASE.energy_min,
            BASE.energy_max,
            scale,
        ),
        reference(
            "蛋白质",
            per_capita.protein,
            "g",
            BASE.protein_min,
            BASE.protein_max,
            scale,
        ),
        reference(
            "脂肪",
            per_capita.fat,
            "g",
            BASE.fat_min,
            BASE.fat_max,
            scale,
        ),
        reference(
            "碳水化合物",
            per_capita.carb,
            "g",
            BASE.carb_min,
            BASE.carb_max,
            scale,
        ),
        reference(
            "膳食纤维",
            per_capita.fiber,
            "g",
            BASE.fiber_min,
            BASE.fiber_max,
            scale,
        ),
        reference("食盐", salt_gram, "g", 0.0, BASE.salt_max, scale),
        reference(
            "蔬菜",
            vegetable_per_capita,
            "g",
            BASE.vegetable_min,
            BASE.vegetable_max,
            scale,
        ),
        reference(
            "畜禽肉",
            meat_per_capita,
            "g",
            BASE.meat_min,
            BASE.meat_max,
            scale,
        ),
        reference(
            "水产品",
            seafood_per_capita,
            "g",
            BASE.seafood_min,
            BASE.seafood_max,
            scale,
        ),
    ];

    let mut by_category: Vec<Value> = category_kcal
        .iter()
        .map(|(category, kcal)| {
            let mut m = Map::new();
            m.insert("category".into(), Value::String(category.clone()));
            m.insert("kcal".into(), num(round(kcal / headcount as f64, 0)));
            Value::Object(m)
        })
        .collect();
    by_category.sort_by(|a, b| {
        b.get("kcal")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .partial_cmp(&a.get("kcal").and_then(|v| v.as_f64()).unwrap_or(0.0))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let ctx = Ctx {
        salt: salt_gram,
        fat_ratio,
        vegetable: vegetable_per_capita,
        seafood: seafood_per_capita,
        dish_count,
        home_meals,
        scale,
    };
    let advice_list = build_advice(conn, meal_date, &per_capita, &ctx, &limits)?;

    let mut out = Map::new();
    out.insert("meal_date".into(), Value::String(meal_date.to_string()));
    out.insert("headcount".into(), Value::from(headcount));
    out.insert("dish_count".into(), Value::from(dish_count));
    out.insert("meals".into(), Value::Array(meals));
    out.insert("home_meals".into(), Value::from(home_meals));
    out.insert("totals".into(), totals.rounded().as_json());
    out.insert("per_capita".into(), per_capita.rounded().as_json());
    out.insert("salt_gram".into(), num(round(salt_gram, 1)));
    out.insert("fat_energy_ratio".into(), num(round(fat_ratio, 1)));
    out.insert("vegetable_gram".into(), num(round(vegetable_per_capita, 0)));
    out.insert("meat_gram".into(), num(round(meat_per_capita, 0)));
    out.insert("seafood_gram".into(), num(round(seafood_per_capita, 0)));
    out.insert("references".into(), Value::Array(references));
    out.insert("by_category".into(), Value::Array(by_category));
    out.insert("advice".into(), Value::Array(advice_list));
    Ok(Value::Object(out))
}
