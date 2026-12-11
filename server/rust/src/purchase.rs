//! 采购清单（读路径）：按餐聚合 → 清单条目 → 文本。对应 purchaseService 的
//! aggregateIngredientUsage / makeAutoItem / assembleList / buildPurchaseList /
//! buildDayPurchaseList / buildPurchaseText。写端点（勾选/改量/隐藏/手动条目）下一批。

use rusqlite::{params, params_from_iter, Connection};
use serde_json::{Map, Value};

use crate::errors::ApiError;
use crate::orders::MEAL_TYPES;

const SEP: char = '\u{1f}';
const CUSTOM_CATEGORY: &str = "手动添加";

fn round(value: f64, digits: i32) -> f64 {
    let base = 10f64.powi(digits);
    ((value + f64::EPSILON) * base).round() / base
}

fn num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9e15 {
        Value::Number(serde_json::Number::from(v as i64))
    } else {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

fn opt_num(v: Option<f64>) -> Value {
    v.map(num).unwrap_or(Value::Null)
}

fn meal_label(meal: &str) -> &'static str {
    match meal {
        "breakfast" => "早餐",
        "lunch" => "午餐",
        "dinner" => "晚餐",
        _ => "",
    }
}

/// units.ts 的 formatBuyAmount
pub fn format_buy_amount(amount: f64, buy_unit: &str, buy_factor: f64) -> String {
    let grams = amount.round() as i64;
    if buy_unit.is_empty() || buy_unit == "g" {
        if amount >= 500.0 {
            let jin = amount / 500.0;
            let fixed = if jin >= 10.0 {
                format!("{jin:.0}")
            } else {
                format!("{jin:.1}")
            };
            let trimmed = fixed.trim_end_matches(".0").to_string();
            return format!("{trimmed} 斤（约 {grams}g）");
        }
        return format!("{grams} g");
    }
    let factor = if buy_factor > 0.0 { buy_factor } else { 1.0 };
    let count = (amount / factor).ceil().max(1.0);
    format!("{} {buy_unit}（约 {grams}g）", count as i64)
}

#[derive(Clone)]
struct AggRow {
    ingredient_id: i64,
    name: String,
    category: String,
    unit: String,
    buy_unit: String,
    buy_factor: f64,
    is_pantry: i64,
    price: Option<f64>,
    amount: f64,
    dish_names: Vec<String>,
    required_max: i64,
}

fn by_category_name(a: &AggRow, b: &AggRow) -> std::cmp::Ordering {
    a.category
        .cmp(&b.category)
        .then_with(|| a.name.cmp(&b.name))
}

fn parse_bom(raw: &str) -> Vec<(i64, String, String, String, f64, i64, i64)> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(ingredient_id) = obj.get("ingredient_id").and_then(|v| v.as_i64()) else {
            continue;
        };
        let Some(name) = obj
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Some(amount) = obj.get("amount").and_then(|v| v.as_f64()) else {
            continue;
        };
        let category = obj
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let unit = obj
            .get("unit")
            .and_then(|v| v.as_str())
            .unwrap_or("g")
            .to_string();
        let is_pantry = obj.get("is_pantry").and_then(|v| v.as_i64()).unwrap_or(0);
        let required = obj.get("required").and_then(|v| v.as_i64()).unwrap_or(1);
        out.push((
            ingredient_id,
            name.to_string(),
            category,
            unit,
            amount,
            is_pantry,
            required,
        ));
    }
    out
}

fn aggregate(conn: &Connection, meal_date: &str, meal_type: &str) -> Result<Vec<AggRow>, ApiError> {
    let mut merged: Vec<AggRow> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT i.id AS ingredient_id, i.name, i.category, i.unit, i.buy_unit, i.buy_factor,
                    i.is_pantry, i.price_per_100g,
                    SUM(di.amount * oi.servings) AS amount,
                    MAX(di.required) AS required_max,
                    GROUP_CONCAT(COALESCE(NULLIF(oi.dish_name, ''), d.name), char(31)) AS dish_names
               FROM order_items oi
               JOIN orders o ON o.id = oi.order_id
               JOIN dish_ingredients di ON di.dish_id = oi.dish_id
               JOIN ingredients i ON i.id = di.ingredient_id
               LEFT JOIN dishes d ON d.id = oi.dish_id
              WHERE o.meal_date = ? AND o.meal_type = ? AND o.status != 'cancelled'
              GROUP BY i.id",
        )?;
        let rows = stmt.query_map(params![meal_date, meal_type], |r| {
            Ok(AggRow {
                ingredient_id: r.get(0)?,
                name: r.get(1)?,
                category: r.get(2)?,
                unit: r.get(3)?,
                buy_unit: r.get(4)?,
                buy_factor: r.get(5)?,
                is_pantry: r.get(6)?,
                price: r.get(7)?,
                amount: r.get(8)?,
                required_max: r.get(9)?,
                dish_names: r
                    .get::<_, Option<String>>(10)?
                    .unwrap_or_default()
                    .split(SEP)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
            })
        })?;
        for row in rows {
            merged.push(row?);
        }
    }

    // 菜品被删 / 没录配料的订单行回退到下单快照
    let mut fallback: Vec<(String, i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT oi.dish_name, oi.servings, oi.bom
               FROM order_items oi JOIN orders o ON o.id = oi.order_id
              WHERE o.meal_date = ? AND o.meal_type = ? AND o.status != 'cancelled'
                AND NOT EXISTS (SELECT 1 FROM dish_ingredients di WHERE di.dish_id = oi.dish_id)",
        )?;
        let rows = stmt.query_map(params![meal_date, meal_type], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            fallback.push(row?);
        }
    }
    if fallback.is_empty() {
        merged.sort_by(by_category_name);
        return Ok(merged);
    }

    struct SnapItem {
        ingredient_id: i64,
        dish_name: String,
        amount: f64,
        name: String,
        category: String,
        unit: String,
        is_pantry: i64,
        required: i64,
    }
    let mut snaps: Vec<SnapItem> = Vec::new();
    for (dish_name, servings, bom) in &fallback {
        for (ingredient_id, name, category, unit, amount, is_pantry, required) in parse_bom(bom) {
            snaps.push(SnapItem {
                ingredient_id,
                dish_name: dish_name.clone(),
                amount: amount * (*servings as f64),
                name,
                category,
                unit,
                is_pantry,
                required,
            });
        }
    }
    if snaps.is_empty() {
        merged.sort_by(by_category_name);
        return Ok(merged);
    }

    let ids: Vec<i64> = {
        let mut v: Vec<i64> = snaps.iter().map(|s| s.ingredient_id).collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    let mut live: Vec<AggRow> = Vec::new();
    {
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT id, name, category, unit, buy_unit, buy_factor, is_pantry, price_per_100g
               FROM ingredients WHERE id IN ({placeholders})"
        ))?;
        let rows = stmt.query_map(params_from_iter(ids.iter()), |r| {
            Ok(AggRow {
                ingredient_id: r.get(0)?,
                name: r.get(1)?,
                category: r.get(2)?,
                unit: r.get(3)?,
                buy_unit: r.get(4)?,
                buy_factor: r.get(5)?,
                is_pantry: r.get(6)?,
                price: r.get(7)?,
                amount: 0.0,
                dish_names: Vec::new(),
                required_max: 0,
            })
        })?;
        for row in rows {
            live.push(row?);
        }
    }

    for snap in snaps {
        let live_row = live
            .iter()
            .find(|l| l.ingredient_id == snap.ingredient_id)
            .cloned();
        if let Some(existing) = merged
            .iter_mut()
            .find(|m| m.ingredient_id == snap.ingredient_id)
        {
            existing.amount += snap.amount;
            existing.dish_names.push(snap.dish_name);
            existing.required_max = existing.required_max.max(snap.required);
            continue;
        }
        merged.push(match live_row {
            Some(l) => AggRow {
                amount: snap.amount,
                dish_names: vec![snap.dish_name],
                required_max: snap.required,
                ..l
            },
            None => AggRow {
                ingredient_id: snap.ingredient_id,
                name: snap.name,
                category: snap.category,
                unit: snap.unit.clone(),
                buy_unit: snap.unit,
                buy_factor: 1.0,
                is_pantry: snap.is_pantry,
                price: None,
                amount: snap.amount,
                dish_names: vec![snap.dish_name],
                required_max: snap.required,
            },
        });
    }
    merged.sort_by(by_category_name);
    Ok(merged)
}

struct StateRow {
    checked: i64,
    override_amount: Option<f64>,
    note: Option<String>,
    hidden: i64,
}

fn read_states(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
) -> rusqlite::Result<Vec<(i64, StateRow)>> {
    let mut stmt = conn.prepare(
        "SELECT ingredient_id, checked, override_amount, note, hidden FROM purchase_state
          WHERE meal_date = ? AND meal_type = ?",
    )?;
    let rows = stmt.query_map(params![meal_date, meal_type], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            StateRow {
                checked: r.get(1)?,
                override_amount: r.get(2)?,
                note: r.get(3)?,
                hidden: r.get(4)?,
            },
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn auto_item(
    row: &AggRow,
    amount: f64,
    checked: bool,
    note: Option<String>,
    overridden: bool,
    dishes: Vec<String>,
    meals: Vec<&str>,
) -> Value {
    let mut m = Map::new();
    m.insert("ingredient_id".into(), Value::from(row.ingredient_id));
    m.insert("name".into(), Value::String(row.name.clone()));
    m.insert("category".into(), Value::String(row.category.clone()));
    m.insert("amount".into(), num(round(amount, 1)));
    m.insert("unit".into(), Value::String(row.unit.clone()));
    m.insert("buy_unit".into(), Value::String(row.buy_unit.clone()));
    m.insert("buy_factor".into(), num(row.buy_factor));
    m.insert(
        "amount_text".into(),
        Value::String(format_buy_amount(amount, &row.buy_unit, row.buy_factor)),
    );
    m.insert("is_pantry".into(), Value::Bool(row.is_pantry == 1));
    m.insert("checked".into(), Value::Bool(checked));
    m.insert(
        "note".into(),
        note.map(Value::String).unwrap_or(Value::Null),
    );
    m.insert("overridden".into(), Value::Bool(overridden));
    m.insert(
        "from_dishes".into(),
        Value::Array(dishes.into_iter().map(Value::String).collect()),
    );
    m.insert("price".into(), opt_num(row.price));
    m.insert("is_custom".into(), Value::Bool(false));
    m.insert("custom_id".into(), Value::Null);
    m.insert(
        "meals".into(),
        Value::Array(
            meals
                .into_iter()
                .map(|m| Value::String(m.to_string()))
                .collect(),
        ),
    );
    m.insert("is_optional".into(), Value::Bool(row.required_max == 0));
    Value::Object(m)
}

fn custom_item(
    id: i64,
    name: String,
    amount_text: String,
    checked: bool,
    meals: Vec<&str>,
) -> Value {
    let mut m = Map::new();
    m.insert("ingredient_id".into(), Value::Null);
    m.insert("name".into(), Value::String(name));
    m.insert("category".into(), Value::String(CUSTOM_CATEGORY.into()));
    m.insert("amount".into(), Value::from(0));
    m.insert("unit".into(), Value::String("".into()));
    m.insert("buy_unit".into(), Value::String("".into()));
    m.insert("buy_factor".into(), Value::from(1));
    m.insert("amount_text".into(), Value::String(amount_text));
    m.insert("is_pantry".into(), Value::Bool(false));
    m.insert("checked".into(), Value::Bool(checked));
    m.insert("note".into(), Value::Null);
    m.insert("overridden".into(), Value::Bool(false));
    m.insert("from_dishes".into(), Value::Array(Vec::new()));
    m.insert("price".into(), Value::Null);
    m.insert("is_custom".into(), Value::Bool(true));
    m.insert("custom_id".into(), Value::from(id));
    m.insert(
        "meals".into(),
        Value::Array(
            meals
                .into_iter()
                .map(|m| Value::String(m.to_string()))
                .collect(),
        ),
    );
    m.insert("is_optional".into(), Value::Bool(false));
    Value::Object(m)
}

fn assemble(
    meal_date: &str,
    meal_type: &str,
    auto_items: Vec<Value>,
    hidden_ids: &[i64],
    custom_items: Vec<Value>,
    generated_from: i64,
) -> Value {
    let is_hidden = |item: &Value| {
        item.get("ingredient_id")
            .and_then(|v| v.as_i64())
            .map(|id| hidden_ids.contains(&id))
            .unwrap_or(false)
    };
    let visible: Vec<Value> = auto_items
        .iter()
        .filter(|i| !is_hidden(i))
        .cloned()
        .collect();
    let hidden: Vec<Value> = auto_items
        .iter()
        .filter(|i| is_hidden(i))
        .cloned()
        .collect();
    let mut items: Vec<Value> = visible;
    items.extend(custom_items);

    let flag = |item: &Value, key: &str| item.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    let to_buy: Vec<Value> = items
        .iter()
        .filter(|i| !flag(i, "is_pantry") && !flag(i, "is_optional"))
        .cloned()
        .collect();
    let optional: Vec<Value> = items
        .iter()
        .filter(|i| !flag(i, "is_pantry") && flag(i, "is_optional"))
        .cloned()
        .collect();
    let pantry: Vec<Value> = items
        .iter()
        .filter(|i| flag(i, "is_pantry"))
        .cloned()
        .collect();

    let mut estimated = 0.0;
    for item in &to_buy {
        let price = item.get("price").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let amount = item.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.0);
        estimated += price * (amount / 100.0);
    }
    let checked_count = to_buy.iter().filter(|i| flag(i, "checked")).count() as i64;

    let mut m = Map::new();
    m.insert("meal_date".into(), Value::String(meal_date.to_string()));
    m.insert("meal_type".into(), Value::String(meal_type.to_string()));
    m.insert("generated_from".into(), Value::from(generated_from));
    m.insert("to_buy".into(), Value::Array(to_buy.clone()));
    m.insert("pantry".into(), Value::Array(pantry));
    m.insert("optional".into(), Value::Array(optional));
    m.insert("hidden".into(), Value::Array(hidden));
    m.insert("total".into(), Value::from(to_buy.len() as i64));
    m.insert("checked_count".into(), Value::from(checked_count));
    m.insert("estimated_cost".into(), num(round(estimated, 1)));
    Value::Object(m)
}

pub fn build_list(conn: &Connection, meal_date: &str, meal_type: &str) -> Result<Value, ApiError> {
    let rows = aggregate(conn, meal_date, meal_type)?;
    let states = read_states(conn, meal_date, meal_type).map_err(ApiError::from)?;
    let hidden_ids: Vec<i64> = states
        .iter()
        .filter(|(_, s)| s.hidden == 1)
        .map(|(id, _)| *id)
        .collect();

    let auto_items: Vec<Value> = rows
        .iter()
        .map(|row| {
            let state = states
                .iter()
                .find(|(id, _)| *id == row.ingredient_id)
                .map(|(_, s)| s);
            let overridden = state.and_then(|s| s.override_amount).is_some();
            let amount = match state.and_then(|s| s.override_amount) {
                Some(v) => v,
                None => row.amount,
            };
            let mut dishes: Vec<String> = Vec::new();
            for dish in &row.dish_names {
                if !dishes.contains(dish) {
                    dishes.push(dish.clone());
                }
            }
            auto_item(
                row,
                amount,
                state.map(|s| s.checked == 1).unwrap_or(false),
                state.and_then(|s| s.note.clone()),
                overridden,
                dishes,
                vec![meal_type],
            )
        })
        .collect();

    let mut custom_items = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, name, amount_text, checked FROM purchase_custom WHERE meal_date = ? AND meal_type = ? ORDER BY id",
        )?;
        let rows = stmt.query_map(params![meal_date, meal_type], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (id, name, amount_text, checked) = row?;
            custom_items.push(custom_item(id, name, amount_text, checked == 1, Vec::new()));
        }
    }

    let order_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM orders WHERE meal_date = ? AND meal_type = ? AND status != 'cancelled'",
        params![meal_date, meal_type],
        |r| r.get(0),
    )?;

    Ok(assemble(
        meal_date,
        meal_type,
        auto_items,
        &hidden_ids,
        custom_items,
        order_count,
    ))
}

pub fn build_day_list(conn: &Connection, meal_date: &str) -> Result<Value, ApiError> {
    struct Bucket {
        row: AggRow,
        amount: f64,
        meals: Vec<&'static str>,
        checked: bool,
        hidden: bool,
        overridden: bool,
        note: Option<String>,
        dishes: Vec<String>,
        required_max: i64,
    }
    let mut buckets: Vec<(i64, Bucket)> = Vec::new();

    for meal in MEAL_TYPES {
        let rows = aggregate(conn, meal_date, meal)?;
        let states = read_states(conn, meal_date, meal).map_err(ApiError::from)?;
        for row in rows {
            let state = states
                .iter()
                .find(|(id, _)| *id == row.ingredient_id)
                .map(|(_, s)| s);
            let effective = match state.and_then(|s| s.override_amount) {
                Some(v) => v,
                None => row.amount,
            };
            match buckets.iter_mut().find(|(id, _)| *id == row.ingredient_id) {
                Some((_, bucket)) => {
                    bucket.amount += effective;
                    bucket.required_max = bucket.required_max.max(row.required_max);
                    bucket.meals.push(meal);
                    bucket.checked =
                        bucket.checked && state.map(|s| s.checked == 1).unwrap_or(false);
                    bucket.hidden = bucket.hidden && state.map(|s| s.hidden == 1).unwrap_or(false);
                    bucket.overridden =
                        bucket.overridden || state.and_then(|s| s.override_amount).is_some();
                    if bucket.note.is_none() {
                        bucket.note = state.and_then(|s| s.note.clone());
                    }
                    for dish in &row.dish_names {
                        if !bucket.dishes.contains(dish) {
                            bucket.dishes.push(dish.clone());
                        }
                    }
                }
                None => {
                    let mut dishes = Vec::new();
                    for dish in &row.dish_names {
                        if !dishes.contains(dish) {
                            dishes.push(dish.clone());
                        }
                    }
                    buckets.push((
                        row.ingredient_id,
                        Bucket {
                            amount: effective,
                            meals: vec![meal],
                            checked: state.map(|s| s.checked == 1).unwrap_or(false),
                            hidden: state.map(|s| s.hidden == 1).unwrap_or(false),
                            overridden: state.and_then(|s| s.override_amount).is_some(),
                            note: state.and_then(|s| s.note.clone()),
                            dishes,
                            required_max: row.required_max,
                            row,
                        },
                    ));
                }
            }
        }
    }

    buckets.sort_by(|a, b| by_category_name(&a.1.row, &b.1.row));
    let mut hidden_ids: Vec<i64> = Vec::new();
    let mut auto_items: Vec<Value> = Vec::new();
    for (id, bucket) in &buckets {
        if bucket.hidden {
            hidden_ids.push(*id);
        }
        auto_items.push(auto_item(
            &bucket.row,
            bucket.amount,
            bucket.checked,
            bucket.note.clone(),
            bucket.overridden,
            bucket.dishes.clone(),
            bucket.meals.clone(),
        ));
    }

    // 手动条目按名称折叠（三餐各有一行同名）
    let mut custom_items = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, name, amount_text, checked FROM purchase_custom WHERE meal_date = ? ORDER BY id",
        )?;
        let rows = stmt.query_map(params![meal_date], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        let mut folded: Vec<(String, i64, String, bool)> = Vec::new();
        for row in rows {
            let (id, name, amount_text, checked) = row?;
            match folded.iter_mut().find(|(n, _, _, _)| *n == name) {
                Some(entry) => {
                    entry.3 = entry.3 && checked == 1;
                    if entry.2.is_empty() && !amount_text.is_empty() {
                        entry.2 = amount_text;
                    }
                }
                None => folded.push((name, id, amount_text, checked == 1)),
            }
        }
        for (name, id, amount_text, checked) in folded {
            custom_items.push(custom_item(id, name, amount_text, checked, Vec::new()));
        }
    }

    let order_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM orders WHERE meal_date = ? AND status != 'cancelled'",
        params![meal_date],
        |r| r.get(0),
    )?;
    Ok(assemble(
        meal_date,
        "day",
        auto_items,
        &hidden_ids,
        custom_items,
        order_count,
    ))
}

// ---------------------------------------------------------------- 孤立食材 / 食材库

pub fn list_orphans(conn: &Connection) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT i.id, i.name, i.category, i.is_pantry
           FROM ingredients i
          WHERE NOT EXISTS (SELECT 1 FROM dish_ingredients di WHERE di.ingredient_id = i.id)
          ORDER BY i.category, i.name",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, category, is_pantry) = row?;
        let mut m = Map::new();
        m.insert("id".into(), Value::from(id));
        m.insert("name".into(), Value::String(name));
        m.insert("category".into(), Value::String(category));
        m.insert("is_pantry".into(), Value::Bool(is_pantry != 0));
        out.push(Value::Object(m));
    }
    Ok(out)
}

pub fn create_ingredient(
    conn: &Connection,
    name: &str,
    category: &str,
    is_pantry: bool,
) -> Result<Value, ApiError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("先写食材名称"));
    }
    if trimmed.chars().count() > 20 {
        return Err(ApiError::bad_request("食材名称太长了（20 字以内）"));
    }
    let trimmed_category = category.trim();
    if trimmed_category.is_empty() || trimmed_category.chars().count() > 10 {
        return Err(ApiError::bad_request("分类不对"));
    }
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM ingredients WHERE name = ?",
            [trimmed],
            |r| r.get(0),
        )
        .ok();
    if exists.is_some() {
        return Err(ApiError::bad_request(format!(
            "食材库里已经有「{trimmed}」了"
        )));
    }
    conn.execute(
        "INSERT INTO ingredients (name, category, is_pantry, nutrition_source) VALUES (?, ?, ?, 'manual')",
        params![trimmed, trimmed_category, if is_pantry { 1 } else { 0 }],
    )?;
    let id: i64 = conn.query_row(
        "SELECT id FROM ingredients WHERE name = ?",
        [trimmed],
        |r| r.get(0),
    )?;
    let mut m = Map::new();
    m.insert("id".into(), Value::from(id));
    m.insert("name".into(), Value::String(trimmed.to_string()));
    m.insert(
        "category".into(),
        Value::String(trimmed_category.to_string()),
    );
    m.insert("is_pantry".into(), Value::Bool(is_pantry));
    Ok(Value::Object(m))
}

/// 返回 (刷新后的孤立清单, 是否删掉了库存条目——供上层广播 fridge:updated)
pub fn delete_ingredient(conn: &mut Connection, id: i64) -> Result<(Vec<Value>, bool), ApiError> {
    let row: Option<String> = conn
        .query_row("SELECT name FROM ingredients WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .ok();
    let name = row.ok_or_else(|| ApiError::not_found("食材不存在"))?;
    let used: i64 = conn.query_row(
        "SELECT COUNT(*) FROM dish_ingredients WHERE ingredient_id = ?",
        [id],
        |r| r.get(0),
    )?;
    if used > 0 {
        return Err(ApiError::conflict(
            "INGREDIENT_IN_USE",
            format!("「{name}」已经用在菜谱里了，先从菜里去掉再删"),
            Value::Null,
        ));
    }
    let had_stock: bool = conn
        .query_row(
            "SELECT ingredient_id FROM fridge_stock WHERE ingredient_id = ?",
            [id],
            |r| r.get::<_, i64>(0),
        )
        .ok()
        .is_some();
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM purchase_state WHERE ingredient_id = ?", [id])?;
    tx.execute("DELETE FROM ingredients WHERE id = ?", [id])?;
    tx.commit()?;
    Ok((list_orphans(conn)?, had_stock))
}

// ---------------------------------------------------------------- 写端点

#[derive(Default)]
pub struct Patch {
    pub checked: Option<i64>,
    /// Some(None) = 显式清空（恢复系统计算值）；None = 不改
    pub override_amount: Option<Option<f64>>,
    pub note: Option<Option<String>>,
    pub hidden: Option<i64>,
}

#[derive(Default)]
pub struct StateInput {
    pub checked: Option<i64>,
    pub override_amount: Option<Option<f64>>,
    pub note: Option<Option<String>>,
}

fn upsert_state(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
    ingredient_id: i64,
    patch: &Patch,
) -> rusqlite::Result<()> {
    let override_flag = patch.override_amount.is_some();
    let note_flag = patch.note.is_some();
    let override_value = patch.override_amount.flatten();
    let note_value = patch.note.clone().flatten();
    conn.execute(
        "INSERT INTO purchase_state (meal_date, meal_type, ingredient_id, checked, override_amount, note, hidden, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, datetime('now','localtime'))
         ON CONFLICT(meal_date, meal_type, ingredient_id)
         DO UPDATE SET checked = COALESCE(?, purchase_state.checked),
                       override_amount = CASE WHEN ? THEN ? ELSE purchase_state.override_amount END,
                       note = CASE WHEN ? THEN ? ELSE purchase_state.note END,
                       hidden = COALESCE(?, purchase_state.hidden),
                       updated_at = datetime('now','localtime')",
        params![
            meal_date,
            meal_type,
            ingredient_id,
            patch.checked.unwrap_or(0),
            override_value,
            note_value,
            patch.hidden.unwrap_or(0),
            patch.checked,
            if override_flag { 1 } else { 0 },
            override_value,
            if note_flag { 1 } else { 0 },
            note_value,
            patch.hidden,
        ],
    )?;
    Ok(())
}

fn validate_amount(value: Option<f64>) -> Result<(), ApiError> {
    if let Some(v) = value {
        if !v.is_finite() || v <= 0.0 || v > 100_000.0 {
            return Err(ApiError::bad_request("数量要大于 0 且不超过 100000"));
        }
    }
    Ok(())
}

struct DayDetail {
    meal: &'static str,
    amount: f64,
}

fn day_details(
    conn: &Connection,
    meal_date: &str,
    ingredient_id: i64,
) -> Result<Vec<DayDetail>, ApiError> {
    let mut out = Vec::new();
    for meal in MEAL_TYPES {
        let rows = aggregate(conn, meal_date, meal)?;
        let Some(row) = rows.iter().find(|r| r.ingredient_id == ingredient_id) else {
            continue;
        };
        let states = read_states(conn, meal_date, meal).map_err(ApiError::from)?;
        let state = states
            .iter()
            .find(|(id, _)| *id == ingredient_id)
            .map(|(_, s)| s);
        let amount = match state.and_then(|s| s.override_amount) {
            Some(v) => v,
            None => row.amount,
        };
        out.push(DayDetail { meal, amount });
    }
    Ok(out)
}

pub fn set_state(
    conn: &mut Connection,
    meal_date: &str,
    meal_type: &str,
    ingredient_id: i64,
    input: &StateInput,
) -> Result<Value, ApiError> {
    validate_amount(input.override_amount.flatten())?;
    let tx = conn.transaction()?;
    let patch = Patch {
        checked: input.checked,
        override_amount: input.override_amount,
        note: input.note.clone(),
        hidden: None,
    };
    upsert_state(&tx, meal_date, meal_type, ingredient_id, &patch)?;
    tx.commit()?;
    build_list(conn, meal_date, meal_type)
}

pub fn set_day_state(
    conn: &mut Connection,
    meal_date: &str,
    ingredient_id: i64,
    checked: Option<i64>,
    override_amount: Option<Option<f64>>,
    note: Option<Option<String>>,
) -> Result<Value, ApiError> {
    validate_amount(override_amount.flatten())?;
    let details = day_details(conn, meal_date, ingredient_id)?;
    if details.is_empty() {
        return Err(ApiError::not_found("今天的清单里没有这个食材"));
    }
    let tx = conn.transaction()?;
    match &override_amount {
        Some(None) => {
            for d in &details {
                upsert_state(
                    &tx,
                    meal_date,
                    d.meal,
                    ingredient_id,
                    &Patch {
                        override_amount: Some(None),
                        ..Default::default()
                    },
                )?;
            }
        }
        Some(Some(target)) => {
            let total: f64 = details.iter().map(|d| d.amount).sum();
            let mut remaining = *target;
            for (index, d) in details.iter().enumerate() {
                let is_last = index + 1 == details.len();
                let share = if total > 0.0 {
                    round(target * (d.amount / total), 1)
                } else if index == 0 {
                    *target
                } else {
                    0.0
                };
                let value = if is_last { round(remaining, 1) } else { share };
                remaining -= value;
                upsert_state(
                    &tx,
                    meal_date,
                    d.meal,
                    ingredient_id,
                    &Patch {
                        override_amount: Some(Some(value)),
                        ..Default::default()
                    },
                )?;
            }
        }
        None => {}
    }
    if let Some(checked) = checked {
        for d in &details {
            upsert_state(
                &tx,
                meal_date,
                d.meal,
                ingredient_id,
                &Patch {
                    checked: Some(checked),
                    ..Default::default()
                },
            )?;
        }
    }
    if let Some(value) = &note {
        for d in &details {
            upsert_state(
                &tx,
                meal_date,
                d.meal,
                ingredient_id,
                &Patch {
                    note: Some(value.clone()),
                    ..Default::default()
                },
            )?;
        }
    }
    tx.commit()?;
    build_day_list(conn, meal_date)
}

pub fn set_hidden(
    conn: &mut Connection,
    meal_date: &str,
    meal_type: &str,
    ingredient_id: i64,
    hidden: bool,
) -> Result<Value, ApiError> {
    if hidden {
        let patch = Patch {
            hidden: Some(1),
            ..Default::default()
        };
        let tx = conn.transaction()?;
        upsert_state(&tx, meal_date, meal_type, ingredient_id, &patch)?;
        tx.commit()?;
    } else {
        conn.execute(
            "UPDATE purchase_state SET hidden = 0, updated_at = datetime('now','localtime')
              WHERE meal_date = ? AND meal_type = ? AND ingredient_id = ?",
            params![meal_date, meal_type, ingredient_id],
        )?;
    }
    build_list(conn, meal_date, meal_type)
}

pub fn set_day_hidden(
    conn: &mut Connection,
    meal_date: &str,
    ingredient_id: i64,
    hidden: bool,
) -> Result<Value, ApiError> {
    let details = day_details(conn, meal_date, ingredient_id)?;
    if details.is_empty() {
        return Err(ApiError::not_found("今天的清单里没有这个食材"));
    }
    let tx = conn.transaction()?;
    for d in &details {
        upsert_state(
            &tx,
            meal_date,
            d.meal,
            ingredient_id,
            &Patch {
                hidden: Some(if hidden { 1 } else { 0 }),
                ..Default::default()
            },
        )?;
    }
    tx.commit()?;
    build_day_list(conn, meal_date)
}

pub fn add_custom(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
    name: &str,
    amount_text: &str,
) -> Result<Value, ApiError> {
    conn.execute(
        "INSERT INTO purchase_custom (meal_date, meal_type, name, amount_text) VALUES (?, ?, ?, ?)",
        params![meal_date, meal_type, name, amount_text],
    )?;
    build_list(conn, meal_date, meal_type)
}

pub fn add_day_custom(
    conn: &mut Connection,
    meal_date: &str,
    name: &str,
    amount_text: &str,
) -> Result<Value, ApiError> {
    let tx = conn.transaction()?;
    for meal in MEAL_TYPES {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM purchase_custom WHERE meal_date = ? AND meal_type = ? AND name = ?",
                params![meal_date, meal, name],
                |r| r.get(0),
            )
            .ok();
        if exists.is_some() {
            continue;
        }
        tx.execute(
            "INSERT INTO purchase_custom (meal_date, meal_type, name, amount_text) VALUES (?, ?, ?, ?)",
            params![meal_date, meal, name, amount_text],
        )?;
    }
    tx.commit()?;
    build_day_list(conn, meal_date)
}

pub fn set_custom_state(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
    custom_id: i64,
    checked: bool,
) -> Result<Value, ApiError> {
    conn.execute(
        "UPDATE purchase_custom SET checked = ? WHERE id = ? AND meal_date = ? AND meal_type = ?",
        params![if checked { 1 } else { 0 }, custom_id, meal_date, meal_type],
    )?;
    build_list(conn, meal_date, meal_type)
}

pub fn set_day_custom_state(
    conn: &Connection,
    meal_date: &str,
    name: &str,
    checked: bool,
) -> Result<Value, ApiError> {
    conn.execute(
        "UPDATE purchase_custom SET checked = ? WHERE meal_date = ? AND name = ?",
        params![if checked { 1 } else { 0 }, meal_date, name],
    )?;
    build_day_list(conn, meal_date)
}

pub fn remove_custom(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
    custom_id: i64,
) -> Result<Value, ApiError> {
    conn.execute(
        "DELETE FROM purchase_custom WHERE id = ? AND meal_date = ? AND meal_type = ?",
        params![custom_id, meal_date, meal_type],
    )?;
    build_list(conn, meal_date, meal_type)
}

pub fn remove_day_custom(
    conn: &Connection,
    meal_date: &str,
    name: &str,
) -> Result<Value, ApiError> {
    conn.execute(
        "DELETE FROM purchase_custom WHERE meal_date = ? AND name = ?",
        params![meal_date, name],
    )?;
    build_day_list(conn, meal_date)
}

fn clear_state(conn: &Connection, meal_date: &str, meal_type: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM purchase_state WHERE meal_date = ? AND meal_type = ?",
        params![meal_date, meal_type],
    )?;
    conn.execute(
        "DELETE FROM purchase_custom WHERE meal_date = ? AND meal_type = ?",
        params![meal_date, meal_type],
    )?;
    Ok(())
}

pub fn reset(conn: &mut Connection, meal_date: &str, meal_type: &str) -> Result<Value, ApiError> {
    let tx = conn.transaction()?;
    clear_state(&tx, meal_date, meal_type)?;
    tx.commit()?;
    build_list(conn, meal_date, meal_type)
}

pub fn reset_day(conn: &mut Connection, meal_date: &str) -> Result<Value, ApiError> {
    let tx = conn.transaction()?;
    for meal in MEAL_TYPES {
        clear_state(&tx, meal_date, meal)?;
    }
    tx.commit()?;
    build_day_list(conn, meal_date)
}

/// 批量勾选：一条 INSERT..SELECT 落库（冲突行只改 checked），再把手动条目一并改
fn apply_batch_checked(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
    checked: bool,
) -> Result<(), ApiError> {
    let list = build_list(conn, meal_date, meal_type)?;
    let ids: Vec<i64> = list
        .get("to_buy")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|i| i.get("ingredient_id").and_then(|v| v.as_i64()))
                .collect()
        })
        .unwrap_or_default();
    if !ids.is_empty() {
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let mut params_vec: Vec<rusqlite::types::Value> = vec![
            rusqlite::types::Value::Text(meal_date.to_string()),
            rusqlite::types::Value::Text(meal_type.to_string()),
            rusqlite::types::Value::Integer(if checked { 1 } else { 0 }),
        ];
        params_vec.extend(ids.iter().map(|id| rusqlite::types::Value::Integer(*id)));
        conn.execute(
            &format!(
                "INSERT INTO purchase_state (meal_date, meal_type, ingredient_id, checked, override_amount, note, hidden, updated_at)
                 SELECT ?, ?, i.id, ?, NULL, NULL, 0, datetime('now','localtime')
                   FROM ingredients i WHERE i.id IN ({placeholders})
                 ON CONFLICT(meal_date, meal_type, ingredient_id)
                 DO UPDATE SET checked = excluded.checked, updated_at = datetime('now','localtime')"
            ),
            params_from_iter(params_vec.iter()),
        )?;
    }
    conn.execute(
        "UPDATE purchase_custom SET checked = ? WHERE meal_date = ? AND meal_type = ?",
        params![if checked { 1 } else { 0 }, meal_date, meal_type],
    )?;
    Ok(())
}

pub fn batch_check(
    conn: &mut Connection,
    meal_date: &str,
    meal_type: &str,
    checked: bool,
) -> Result<Value, ApiError> {
    let tx = conn.transaction()?;
    apply_batch_checked(&tx, meal_date, meal_type, checked)?;
    tx.commit()?;
    build_list(conn, meal_date, meal_type)
}

pub fn batch_day_check(
    conn: &mut Connection,
    meal_date: &str,
    checked: bool,
) -> Result<Value, ApiError> {
    let tx = conn.transaction()?;
    for meal in MEAL_TYPES {
        apply_batch_checked(&tx, meal_date, meal, checked)?;
    }
    tx.commit()?;
    build_day_list(conn, meal_date)
}

// ---------------------------------------------------------------- 跨日范围

pub fn normalize_range(from: &str, to: &str) -> Result<(String, String), ApiError> {
    if !crate::orders::is_valid_iso_date(from) {
        return Err(ApiError::bad_request("from 需要是有效的 YYYY-MM-DD"));
    }
    if !crate::orders::is_valid_iso_date(to) {
        return Err(ApiError::bad_request("to 需要是有效的 YYYY-MM-DD"));
    }
    if from > to {
        return Err(ApiError::bad_request("开始日期不能晚于结束日期"));
    }
    let mut days = 0;
    let mut cursor = from.to_string();
    while cursor.as_str() <= to {
        days += 1;
        if days > 31 {
            return Err(ApiError::bad_request("一次最多看 31 天"));
        }
        match crate::orders::add_days_public(&cursor, 1) {
            Some(next) => cursor = next,
            None => break,
        }
    }
    Ok((from.to_string(), to.to_string()))
}

fn range_dates(from: &str, to: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = from.to_string();
    while cursor.as_str() <= to {
        out.push(cursor.clone());
        match crate::orders::add_days_public(&cursor, 1) {
            Some(next) => cursor = next,
            None => break,
        }
    }
    out
}

struct RangeUsage {
    date: String,
    meals: Vec<&'static str>,
    amount: f64,
}

struct RangeBucket {
    row: AggRow,
    amount: f64,
    usage: Vec<RangeUsage>,
    checked: bool,
    hidden: bool,
    overridden: bool,
    note: Option<String>,
    dishes: Vec<String>,
    required_max: i64,
}

fn build_range_buckets(
    conn: &Connection,
    from: &str,
    to: &str,
) -> Result<Vec<(i64, RangeBucket)>, ApiError> {
    let mut buckets: Vec<(i64, RangeBucket)> = Vec::new();
    for date in range_dates(from, to) {
        for meal in MEAL_TYPES {
            let rows = aggregate(conn, &date, meal)?;
            if rows.is_empty() {
                continue;
            }
            let states = read_states(conn, &date, meal).map_err(ApiError::from)?;
            for row in rows {
                let state = states
                    .iter()
                    .find(|(id, _)| *id == row.ingredient_id)
                    .map(|(_, s)| s);
                let effective = match state.and_then(|s| s.override_amount) {
                    Some(v) => v,
                    None => row.amount,
                };
                match buckets.iter_mut().find(|(id, _)| *id == row.ingredient_id) {
                    Some((_, bucket)) => {
                        bucket.amount += effective;
                        bucket.required_max = bucket.required_max.max(row.required_max);
                        bucket.checked =
                            bucket.checked && state.map(|s| s.checked == 1).unwrap_or(false);
                        bucket.hidden =
                            bucket.hidden && state.map(|s| s.hidden == 1).unwrap_or(false);
                        bucket.overridden =
                            bucket.overridden || state.and_then(|s| s.override_amount).is_some();
                        if bucket.note.is_none() {
                            bucket.note = state.and_then(|s| s.note.clone());
                        }
                        if let Some(usage) = bucket.usage.iter_mut().find(|u| u.date == date) {
                            if !usage.meals.contains(&meal) {
                                usage.meals.push(meal);
                            }
                            usage.amount += effective;
                        } else {
                            bucket.usage.push(RangeUsage {
                                date: date.clone(),
                                meals: vec![meal],
                                amount: effective,
                            });
                        }
                        for dish in &row.dish_names {
                            if !bucket.dishes.contains(dish) {
                                bucket.dishes.push(dish.clone());
                            }
                        }
                    }
                    None => {
                        let mut dishes = Vec::new();
                        for dish in &row.dish_names {
                            if !dishes.contains(dish) {
                                dishes.push(dish.clone());
                            }
                        }
                        buckets.push((
                            row.ingredient_id,
                            RangeBucket {
                                amount: effective,
                                usage: vec![RangeUsage {
                                    date: date.clone(),
                                    meals: vec![meal],
                                    amount: effective,
                                }],
                                checked: state.map(|s| s.checked == 1).unwrap_or(false),
                                hidden: state.map(|s| s.hidden == 1).unwrap_or(false),
                                overridden: state.and_then(|s| s.override_amount).is_some(),
                                note: state.and_then(|s| s.note.clone()),
                                dishes,
                                required_max: row.required_max,
                                row,
                            },
                        ));
                    }
                }
            }
        }
    }
    Ok(buckets)
}

fn to_range_item(bucket: &RangeBucket) -> Value {
    let mut row = bucket.row.clone();
    row.required_max = bucket.required_max;
    let mut meals: Vec<&'static str> = Vec::new();
    for usage in &bucket.usage {
        for meal in &usage.meals {
            if !meals.contains(meal) {
                meals.push(meal);
            }
        }
    }
    let ordered: Vec<&'static str> = MEAL_TYPES
        .iter()
        .copied()
        .filter(|m| meals.contains(m))
        .collect();
    let mut item = auto_item(
        &row,
        bucket.amount,
        bucket.checked,
        bucket.note.clone(),
        bucket.overridden,
        bucket.dishes.clone(),
        ordered,
    );
    let mut usage_dates: Vec<RangeUsage> = bucket
        .usage
        .iter()
        .map(|u| RangeUsage {
            date: u.date.clone(),
            meals: MEAL_TYPES
                .iter()
                .copied()
                .filter(|m| u.meals.contains(m))
                .collect(),
            amount: round(u.amount, 1),
        })
        .collect();
    usage_dates.sort_by(|a, b| a.date.cmp(&b.date));
    if let Value::Object(m) = &mut item {
        m.insert(
            "usage_dates".into(),
            Value::Array(
                usage_dates
                    .iter()
                    .map(|u| {
                        let mut um = Map::new();
                        um.insert("date".into(), Value::String(u.date.clone()));
                        um.insert(
                            "meals".into(),
                            Value::Array(
                                u.meals
                                    .iter()
                                    .map(|m| Value::String(m.to_string()))
                                    .collect(),
                            ),
                        );
                        um.insert("amount".into(), num(u.amount));
                        Value::Object(um)
                    })
                    .collect(),
            ),
        );
    }
    item
}

pub fn build_range_list(
    conn: &Connection,
    from_input: &str,
    to_input: &str,
) -> Result<Value, ApiError> {
    let (from, to) = normalize_range(from_input, to_input)?;
    let mut buckets = build_range_buckets(conn, &from, &to)?;
    buckets.sort_by(|a, b| by_category_name(&a.1.row, &b.1.row));

    let mut visible: Vec<Value> = Vec::new();
    let mut hidden: Vec<Value> = Vec::new();
    for (_, bucket) in &buckets {
        let item = to_range_item(bucket);
        if bucket.hidden {
            hidden.push(item);
        } else {
            visible.push(item);
        }
    }

    let flag = |item: &Value, key: &str| item.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    let to_buy: Vec<Value> = visible
        .iter()
        .filter(|i| !flag(i, "is_pantry") && !flag(i, "is_optional"))
        .cloned()
        .collect();
    let optional: Vec<Value> = visible
        .iter()
        .filter(|i| !flag(i, "is_pantry") && flag(i, "is_optional"))
        .cloned()
        .collect();
    let pantry: Vec<Value> = visible
        .iter()
        .filter(|i| flag(i, "is_pantry"))
        .cloned()
        .collect();

    let mut estimated = 0.0;
    for item in &to_buy {
        estimated += item.get("price").and_then(|v| v.as_f64()).unwrap_or(0.0)
            * (item.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.0) / 100.0);
    }
    let order_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM orders WHERE meal_date BETWEEN ? AND ? AND status != 'cancelled'",
        params![from, to],
        |r| r.get(0),
    )?;

    let mut m = Map::new();
    m.insert("date_from".into(), Value::String(from));
    m.insert("date_to".into(), Value::String(to));
    m.insert("meal_type".into(), Value::String("range".into()));
    m.insert("generated_from".into(), Value::from(order_count));
    m.insert("to_buy".into(), Value::Array(to_buy.clone()));
    m.insert("pantry".into(), Value::Array(pantry));
    m.insert("optional".into(), Value::Array(optional));
    m.insert("hidden".into(), Value::Array(hidden));
    m.insert("total".into(), Value::from(to_buy.len() as i64));
    m.insert(
        "checked_count".into(),
        Value::from(to_buy.iter().filter(|i| flag(i, "checked")).count() as i64),
    );
    m.insert("estimated_cost".into(), num(round(estimated, 1)));
    Ok(Value::Object(m))
}

struct RangeDetail {
    date: String,
    meal: &'static str,
    amount: f64,
}

fn range_ingredient_details(
    conn: &Connection,
    from: &str,
    to: &str,
    ingredient_id: i64,
) -> Result<Vec<RangeDetail>, ApiError> {
    let mut out = Vec::new();
    for date in range_dates(from, to) {
        for meal in MEAL_TYPES {
            let rows = aggregate(conn, &date, meal)?;
            let Some(row) = rows.iter().find(|r| r.ingredient_id == ingredient_id) else {
                continue;
            };
            let states = read_states(conn, &date, meal).map_err(ApiError::from)?;
            let state = states
                .iter()
                .find(|(id, _)| *id == ingredient_id)
                .map(|(_, s)| s);
            let amount = match state.and_then(|s| s.override_amount) {
                Some(v) => v,
                None => row.amount,
            };
            out.push(RangeDetail {
                date: date.clone(),
                meal,
                amount,
            });
        }
    }
    Ok(out)
}

pub fn set_range_state(
    conn: &mut Connection,
    from_input: &str,
    to_input: &str,
    ingredient_id: i64,
    checked: Option<i64>,
    override_amount: Option<Option<f64>>,
    note: Option<Option<String>>,
) -> Result<Value, ApiError> {
    let (from, to) = normalize_range(from_input, to_input)?;
    let details = range_ingredient_details(conn, &from, &to, ingredient_id)?;
    if details.is_empty() {
        return Err(ApiError::not_found("这个日期范围内没有这个食材"));
    }
    validate_amount(override_amount.flatten())?;

    let tx = conn.transaction()?;
    match &override_amount {
        Some(None) => {
            for d in &details {
                upsert_state(
                    &tx,
                    &d.date,
                    d.meal,
                    ingredient_id,
                    &Patch {
                        override_amount: Some(None),
                        ..Default::default()
                    },
                )?;
            }
        }
        Some(Some(target)) => {
            let total: f64 = details.iter().map(|d| d.amount).sum();
            let mut remaining = *target;
            for (index, d) in details.iter().enumerate() {
                let is_last = index + 1 == details.len();
                let share = if total > 0.0 {
                    round(target * (d.amount / total), 1)
                } else if index == 0 {
                    *target
                } else {
                    0.0
                };
                let value = if is_last { round(remaining, 1) } else { share };
                remaining -= value;
                upsert_state(
                    &tx,
                    &d.date,
                    d.meal,
                    ingredient_id,
                    &Patch {
                        override_amount: Some(Some(value)),
                        ..Default::default()
                    },
                )?;
            }
        }
        None => {}
    }
    if let Some(checked) = checked {
        for d in &details {
            upsert_state(
                &tx,
                &d.date,
                d.meal,
                ingredient_id,
                &Patch {
                    checked: Some(checked),
                    ..Default::default()
                },
            )?;
        }
    }
    if let Some(value) = &note {
        for d in &details {
            upsert_state(
                &tx,
                &d.date,
                d.meal,
                ingredient_id,
                &Patch {
                    note: Some(value.clone()),
                    ..Default::default()
                },
            )?;
        }
    }
    tx.commit()?;
    build_range_list(conn, &from, &to)
}

pub fn set_range_hidden(
    conn: &mut Connection,
    from_input: &str,
    to_input: &str,
    ingredient_id: i64,
    hidden: bool,
) -> Result<Value, ApiError> {
    let (from, to) = normalize_range(from_input, to_input)?;
    let details = range_ingredient_details(conn, &from, &to, ingredient_id)?;
    if details.is_empty() {
        return Err(ApiError::not_found("这个日期范围内没有这个食材"));
    }
    let tx = conn.transaction()?;
    for d in &details {
        upsert_state(
            &tx,
            &d.date,
            d.meal,
            ingredient_id,
            &Patch {
                hidden: Some(if hidden { 1 } else { 0 }),
                ..Default::default()
            },
        )?;
    }
    tx.commit()?;
    build_range_list(conn, &from, &to)
}

pub fn build_text(list: &Value) -> String {
    let mut lines: Vec<String> = Vec::new();
    let meal_type = list.get("meal_type").and_then(|v| v.as_str()).unwrap_or("");
    let meal_date = list.get("meal_date").and_then(|v| v.as_str()).unwrap_or("");
    let scope_label = if meal_type == "day" {
        ""
    } else {
        meal_label(meal_type)
    };
    lines.push(format!("【{meal_date} {scope_label}采购清单】"));
    let total = list.get("total").and_then(|v| v.as_i64()).unwrap_or(0);
    let generated = list
        .get("generated_from")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    lines.push(format!("共 {total} 项，来自 {generated} 份点单"));
    lines.push(String::new());

    let to_buy = list
        .get("to_buy")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    for item in &to_buy {
        let category = item
            .get("category")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        match groups.iter_mut().find(|(c, _)| *c == category) {
            Some((_, bucket)) => bucket.push(item.clone()),
            None => groups.push((category, vec![item.clone()])),
        }
    }
    for (category, items) in groups {
        lines.push(format!("◆ {category}"));
        for item in items {
            let checked = item
                .get("checked")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let amount_text = item
                .get("amount_text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let note = item.get("note").and_then(|v| v.as_str());
            let note_part = match note {
                Some(n) => format!("（{n}）"),
                None => String::new(),
            };
            lines.push(format!(
                "  {} {name}  {amount_text}{note_part}",
                if checked { "✔" } else { "□" }
            ));
        }
        lines.push(String::new());
    }

    let optional = list
        .get("optional")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if !optional.is_empty() {
        lines.push("◆ 可选加购（不买也能做出今天的菜）".to_string());
        for item in optional {
            let checked = item
                .get("checked")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let amount_text = item
                .get("amount_text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            lines.push(format!(
                "  {} {name}  {amount_text}",
                if checked { "✔" } else { "□" }
            ));
        }
        lines.push(String::new());
    }

    let pantry = list
        .get("pantry")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if !pantry.is_empty() {
        lines.push("◆ 常备调料（家里通常已有）".to_string());
        let names: Vec<String> = pantry
            .iter()
            .map(|item| {
                item.get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            })
            .collect();
        lines.push(format!("  {}", names.join("、")));
    }
    lines.join("\n").trim().to_string()
}
