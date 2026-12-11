//! 菜品写接口：建菜 / 改菜 / 删菜 / 整表替换配料 / 必有标记 / 实拍图。
//! 对应 dishService.ts 的写段与 routes/dishes.ts 的路由校验。

use std::fs;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::db;
use crate::errors::ApiError;
use crate::orders::MEAL_TYPES;

const DISH_CATEGORIES: [&str; 6] = ["荤菜", "素菜", "汤", "主食", "饮品", "点心"];

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn num_of(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Null => Some(0.0),
        _ => None,
    }
}

fn is_number(v: &Value) -> bool {
    matches!(v, Value::Number(_))
}

fn as_str(v: &Value) -> Option<&str> {
    v.as_str()
}

fn get_dish(conn: &Connection, id: i64) -> Result<Value, ApiError> {
    let filter = db::DishFilter {
        include_inactive: true,
        ..Default::default()
    };
    let (dishes, _, _) = db::list_dishes(conn, &filter)?;
    dishes
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .find(|d| d.get("id").and_then(|v| v.as_i64()) == Some(id))
        .ok_or_else(|| ApiError::not_found("菜品不存在"))
}

fn opt_int(v: &Value, min: i64, max: i64, message: &str) -> Result<i64, ApiError> {
    match v {
        Value::Null | Value::String(_) | Value::Bool(_) | Value::Array(_) | Value::Object(_) => {
            Err(ApiError::bad_request(message))
        }
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f >= min as f64 && f <= max as f64 => Ok(f as i64),
            _ => Err(ApiError::bad_request(message)),
        },
    }
}

fn opt_num_required(v: Option<&Value>, message: &str) -> Result<f64, ApiError> {
    match v {
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() && f >= 0.0 => Ok(f),
            _ => Err(ApiError::bad_request(message)),
        },
        _ => Err(ApiError::bad_request(message)),
    }
}

fn normalize_meal_types(list: &[Value]) -> Vec<String> {
    let mut present = Vec::new();
    for value in list {
        if let Some(s) = value.as_str() {
            if MEAL_TYPES.contains(&s) && !present.contains(&s.to_string()) {
                present.push(s.to_string());
            }
        }
    }
    MEAL_TYPES
        .iter()
        .filter(|m| present.iter().any(|p| p == **m))
        .map(|m| m.to_string())
        .collect()
}

fn clean_steps(value: &Value) -> Result<String, ApiError> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            if items.iter().any(|i| !matches!(i, Value::String(_))) {
                return Err(ApiError::bad_request("steps 需要是字符串数组（一行一步）"));
            }
            items
                .iter()
                .map(|i| i.as_str().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => {
            return Err(ApiError::bad_request(
                "steps 需要是文本（一行一步）或字符串数组",
            ))
        }
    };
    let steps = text
        .replace("\r\n", "\n")
        .split('\n')
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if steps.chars().count() > 4000 {
        return Err(ApiError::bad_request("做法太长了（4000 字以内）"));
    }
    Ok(steps)
}

fn clean_tags(value: &Value) -> Result<Vec<String>, ApiError> {
    let items = match value {
        Value::Array(v) => v,
        _ => return Err(ApiError::bad_request("tags 需要是字符串数组")),
    };
    if items.iter().any(|i| !matches!(i, Value::String(_))) {
        return Err(ApiError::bad_request("tags 需要是字符串数组"));
    }
    let mut tags: Vec<String> = Vec::new();
    for item in items {
        let t = item.as_str().unwrap_or("").trim().to_string();
        if !t.is_empty() && !tags.contains(&t) {
            tags.push(t);
        }
    }
    if tags.len() > 8 {
        return Err(ApiError::bad_request("tags 最多 8 个"));
    }
    if tags.iter().any(|t| t.chars().count() > 12) {
        return Err(ApiError::bad_request("每个 tag 12 字以内"));
    }
    Ok(tags)
}

struct BomEntry {
    name: String,
    amount: f64,
    required: bool,
}

fn read_bom(value: Option<&Value>) -> Result<Vec<BomEntry>, ApiError> {
    let items = match value {
        Some(Value::Array(v)) if !v.is_empty() => v,
        _ => return Err(ApiError::bad_request("ingredients 至少要有一条配料")),
    };
    let mut out = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for raw in items {
        let entry = raw.as_object();
        let name = entry
            .and_then(|o| o.get("name"))
            .and_then(as_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if name.is_empty() || name.chars().count() > 20 {
            return Err(ApiError::bad_request("配料名需要是 1~20 个字符"));
        }
        if seen.contains(&name) {
            return Err(ApiError::bad_request(format!("配料里出现重复的「{name}」")));
        }
        let amount = entry.and_then(|o| o.get("amount")).and_then(|v| {
            if is_number(v) {
                v.as_f64()
            } else {
                None
            }
        });
        match amount {
            Some(a) if a.is_finite() && a > 0.0 && a <= 5000.0 => {}
            _ => {
                return Err(ApiError::bad_request(format!(
                    "「{name}」的 amount 需要是 0~5000 克之间的每人份用量"
                )))
            }
        }
        let required = match entry.and_then(|o| o.get("required")) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Null) | None => true,
            _ => {
                return Err(ApiError::bad_request(format!(
                    "「{name}」的 required 需要是布尔值"
                )))
            }
        };
        seen.push(name.clone());
        out.push(BomEntry {
            name,
            amount: amount.unwrap(),
            required,
        });
    }
    Ok(out)
}

struct NewIngredient {
    name: String,
    category: String,
    buy_unit: String,
    buy_factor: f64,
    is_pantry: bool,
    kcal: f64,
    protein: f64,
    fat: f64,
    carb: f64,
    sodium: f64,
    fiber: f64,
    price: Option<f64>,
    source: String,
}

fn read_new_ingredients(
    value: Option<&Value>,
    default_source: &str,
) -> Result<Vec<NewIngredient>, ApiError> {
    if let Some(v) = value {
        if !matches!(v, Value::Array(_)) {
            return Err(ApiError::bad_request("newIngredients 需要是对象数组"));
        }
    }
    let items = match value {
        Some(Value::Array(v)) => v.as_slice(),
        _ => &[],
    };
    let mut out = Vec::new();
    for raw in items {
        let entry = raw.as_object();
        let name = entry
            .and_then(|o| o.get("name"))
            .and_then(as_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if name.is_empty() || name.chars().count() > 20 {
            return Err(ApiError::bad_request(
                "newIngredients 的食材名需要是 1~20 个字符",
            ));
        }
        let get_trim = |key: &str, default: &str| -> String {
            match entry.and_then(|o| o.get(key)) {
                None => default.to_string(),
                Some(v) => js_string(v).trim().to_string(),
            }
        };
        let category = get_trim("category", "其他");
        if category.is_empty() || category.chars().count() > 10 {
            return Err(ApiError::bad_request(format!(
                "「{name}」的分类不对（10 字以内）"
            )));
        }
        let buy_unit = get_trim("buyUnit", "g");
        if buy_unit.is_empty() || buy_unit.chars().count() > 10 {
            return Err(ApiError::bad_request(format!(
                "「{name}」的购买单位不对（10 字以内）"
            )));
        }
        let buy_factor = match entry.and_then(|o| o.get("buyFactor")) {
            None => 1.0,
            Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
            Some(_) => f64::NAN,
        };
        if !buy_factor.is_finite() || buy_factor <= 0.0 || buy_factor > 100000.0 {
            return Err(ApiError::bad_request(format!(
                "「{name}」的 buyFactor 需要是正数"
            )));
        }
        if let Some(v) = entry.and_then(|o| o.get("isPantry")) {
            if !matches!(v, Value::Bool(_)) {
                return Err(ApiError::bad_request(format!(
                    "「{name}」的 isPantry 需要是布尔值"
                )));
            }
        }
        let price = match entry.and_then(|o| o.get("price")) {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_f64() {
                Some(p) if p.is_finite() && p >= 0.0 => Some(p),
                _ => {
                    return Err(ApiError::bad_request(format!(
                        "「{name}」的 price 需要是非负数或 null"
                    )))
                }
            },
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "「{name}」的 price 需要是非负数或 null"
                )))
            }
        };
        let msg =
            format!("「{name}」的六项营养（kcal/protein/fat/carb/sodium/fiber）都需要是非负数");
        let mut source = default_source.to_string();
        if let Some(v) = entry.and_then(|o| o.get("nutritionSource")) {
            match v.as_str() {
                Some("seed") | Some("ai") => source = v.as_str().unwrap().to_string(),
                _ => {
                    return Err(ApiError::bad_request(format!(
                        "「{name}」的 nutritionSource 只能是 'seed' 或 'ai'"
                    )))
                }
            }
        }
        let nutrition = |key: &str| -> Result<f64, ApiError> {
            opt_num_required(entry.and_then(|o| o.get(key)), &msg)
        };
        out.push(NewIngredient {
            name,
            category,
            buy_unit,
            buy_factor,
            is_pantry: entry
                .and_then(|o| o.get("isPantry"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            kcal: nutrition("kcal")?,
            protein: nutrition("protein")?,
            fat: nutrition("fat")?,
            carb: nutrition("carb")?,
            sodium: nutrition("sodium")?,
            fiber: nutrition("fiber")?,
            price,
            source,
        });
    }
    Ok(out)
}

fn upsert_ingredients(conn: &Connection, entries: &[NewIngredient]) -> rusqlite::Result<()> {
    for item in entries {
        conn.execute(
            "INSERT INTO ingredients (name, category, buy_unit, buy_factor, is_pantry,
                kcal, protein, fat, carb, sodium, fiber, price_per_100g, nutrition_source)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(name) DO UPDATE SET
                category = excluded.category, buy_unit = excluded.buy_unit, buy_factor = excluded.buy_factor,
                is_pantry = excluded.is_pantry, kcal = excluded.kcal, protein = excluded.protein,
                fat = excluded.fat, carb = excluded.carb, sodium = excluded.sodium, fiber = excluded.fiber,
                price_per_100g = excluded.price_per_100g, nutrition_source = excluded.nutrition_source",
            params![
                item.name,
                item.category,
                item.buy_unit,
                item.buy_factor,
                if item.is_pantry { 1 } else { 0 },
                item.kcal,
                item.protein,
                item.fat,
                item.carb,
                item.sodium,
                item.fiber,
                item.price,
                item.source
            ],
        )?;
    }
    Ok(())
}

fn insert_bom_rows(conn: &Connection, dish_id: i64, bom: &[BomEntry]) -> Result<(), ApiError> {
    for item in bom {
        let ingredient: Option<i64> = conn
            .query_row(
                "SELECT id FROM ingredients WHERE name = ?",
                [&item.name],
                |r| r.get(0),
            )
            .optional()?;
        let id = ingredient.ok_or_else(|| {
            ApiError::bad_request(format!(
                "食材库里没有「{}」，把它放进 newIngredients 就能连营养一起入库",
                item.name
            ))
        })?;
        conn.execute(
            "INSERT INTO dish_ingredients (dish_id, ingredient_id, amount, unit, note, required) VALUES (?, ?, ?, ?, NULL, ?)",
            params![dish_id, id, item.amount, "g", if item.required { 1 } else { 0 }],
        )?;
    }
    Ok(())
}

pub fn create_dish(conn: &mut Connection, body: &Value) -> Result<Value, ApiError> {
    let input = match body.as_object() {
        Some(o) => o,
        None => return Err(ApiError::bad_request("请填写菜名")),
    };
    let source = match input.get("origin") {
        None => "manual".to_string(),
        Some(Value::String(s)) if s == "ai" || s == "manual" => s.clone(),
        _ => return Err(ApiError::bad_request("origin 只能是 'ai' 或 'manual'")),
    };

    let name = input
        .get("name")
        .and_then(as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        return Err(ApiError::bad_request("请填写菜名"));
    }
    if name.chars().count() > 24 {
        return Err(ApiError::bad_request("菜名太长了（24 字以内）"));
    }
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE name = ?", [&name], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_some() {
        return Err(ApiError::conflict(
            "DISH_EXISTS",
            format!("菜单里已经有「{name}」了"),
            Value::Null,
        ));
    }
    let category = input
        .get("category")
        .and_then(as_str)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !DISH_CATEGORIES.contains(&category.as_str()) {
        return Err(ApiError::bad_request(format!(
            "category 需要是 {} 之一",
            DISH_CATEGORIES.join(" / ")
        )));
    }
    let spicy = match input.get("spicy") {
        None => 0,
        Some(v) => opt_int(v, 0, 3, "spicy 是 0~3 的辣度")?,
    };
    let difficulty = match input.get("difficulty") {
        None => 1,
        Some(v) => opt_int(v, 1, 3, "difficulty 是 1~3 的难度")?,
    };
    let minutes = match input.get("minutes") {
        None => 20,
        Some(v) => opt_int(v, 1, 600, "minutes 是 1~600 的整数分钟")?,
    };
    let base_servings = match input.get("baseServings") {
        None => 2,
        Some(v) => opt_int(v, 1, 20, "baseServings 是 1~20 的基准份数")?,
    };
    if let Some(v) = input.get("isFried") {
        if !matches!(v, Value::Bool(_)) {
            return Err(ApiError::bad_request("isFried 需要是布尔值"));
        }
    }
    let is_fried = input
        .get("isFried")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let emoji = match input.get("emoji") {
        None => "🍽️".to_string(),
        Some(Value::String(s)) => {
            let t = s.trim().to_string();
            if t.is_empty() || s.chars().count() > 8 {
                return Err(ApiError::bad_request("emoji 只能是 1~8 个字符"));
            }
            t
        }
        Some(_) => return Err(ApiError::bad_request("emoji 只能是 1~8 个字符")),
    };
    let description = match input.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim().to_string();
            if t.chars().count() > 120 {
                return Err(ApiError::bad_request("简介太长了（120 字以内）"));
            }
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
        Some(_) => return Err(ApiError::bad_request("description 需要是文本")),
    };
    let tags = match input.get("tags") {
        None => Vec::new(),
        Some(v) => clean_tags(v)?,
    };
    let steps = match input.get("steps") {
        None => String::new(),
        Some(v) => clean_steps(v)?,
    };
    let meal_types = match input.get("mealTypes") {
        None => Vec::new(),
        Some(Value::Array(list)) => {
            if list
                .iter()
                .any(|v| !matches!(v.as_str(), Some(s) if MEAL_TYPES.contains(&s)))
            {
                return Err(ApiError::bad_request(
                    "meal_types 只能包含 breakfast / lunch / dinner",
                ));
            }
            normalize_meal_types(list)
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "meal_types 需要是餐次数组，如 [\"breakfast\",\"lunch\"]",
            ))
        }
    };
    let bom = read_bom(input.get("ingredients"))?;
    let new_ingredients = read_new_ingredients(input.get("newIngredients"), &source)?;

    let tx = conn.transaction()?;
    upsert_ingredients(&tx, &new_ingredients)?;
    tx.execute(
        "INSERT INTO dishes (name, category, spicy, tags, cook_minutes, difficulty, base_servings,
            emoji, description, is_fried, steps, meal_types)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            name,
            category,
            spicy,
            Value::Array(tags.iter().map(|t| Value::String(t.clone())).collect()).to_string(),
            minutes,
            difficulty,
            base_servings,
            emoji,
            description,
            if is_fried { 1 } else { 0 },
            steps,
            Value::Array(
                meal_types
                    .iter()
                    .map(|m| Value::String(m.clone()))
                    .collect()
            )
            .to_string()
        ],
    )?;
    let dish_id = tx.last_insert_rowid();
    insert_bom_rows(&tx, dish_id, &bom)?;
    tx.commit()?;
    get_dish(conn, dish_id)
}

pub fn update_dish(conn: &Connection, id: i64, body: &Value) -> Result<Value, ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [id], |r| r.get(0))
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("菜品不存在"));
    }
    let input = match body.as_object() {
        Some(o) => o,
        None => return Err(ApiError::bad_request("没有要更新的字段")),
    };
    let mut updates: Vec<String> = Vec::new();
    let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
    let mut push = |column: &str, value: rusqlite::types::Value| {
        updates.push(format!("{column} = ?"));
        params_vec.push(value);
    };

    if let Some(v) = input.get("name") {
        let name = as_str(v).map(|s| s.trim().to_string()).unwrap_or_default();
        if name.is_empty() {
            return Err(ApiError::bad_request("菜名不能为空"));
        }
        if name.chars().count() > 24 {
            return Err(ApiError::bad_request("菜名太长了（24 字以内）"));
        }
        let clash: Option<i64> = conn
            .query_row(
                "SELECT id FROM dishes WHERE name = ? AND id <> ?",
                params![name, id],
                |r| r.get(0),
            )
            .optional()?;
        if clash.is_some() {
            return Err(ApiError::conflict(
                "DISH_EXISTS",
                format!("菜单里已经有「{name}」了"),
                Value::Null,
            ));
        }
        push("name", rusqlite::types::Value::Text(name));
    }
    if let Some(v) = input.get("category") {
        let category = as_str(v).map(|s| s.trim().to_string()).unwrap_or_default();
        if !DISH_CATEGORIES.contains(&category.as_str()) {
            return Err(ApiError::bad_request(format!(
                "category 需要是 {} 之一",
                DISH_CATEGORIES.join(" / ")
            )));
        }
        push("category", rusqlite::types::Value::Text(category));
    }
    if let Some(v) = input.get("spicy") {
        push(
            "spicy",
            rusqlite::types::Value::Integer(opt_int(v, 0, 3, "spicy 是 0~3 的辣度")?),
        );
    }
    if let Some(v) = input.get("difficulty") {
        push(
            "difficulty",
            rusqlite::types::Value::Integer(opt_int(v, 1, 3, "difficulty 是 1~3 的难度")?),
        );
    }
    if let Some(v) = input.get("minutes") {
        push(
            "cook_minutes",
            rusqlite::types::Value::Integer(opt_int(v, 1, 600, "minutes 是 1~600 的整数分钟")?),
        );
    }
    if let Some(v) = input.get("baseServings") {
        push(
            "base_servings",
            rusqlite::types::Value::Integer(opt_int(v, 1, 20, "baseServings 是 1~20 的基准份数")?),
        );
    }
    if let Some(v) = input.get("emoji") {
        match v {
            Value::String(s) => {
                let t = s.trim().to_string();
                if t.is_empty() || s.chars().count() > 8 {
                    return Err(ApiError::bad_request("emoji 只能是 1~8 个字符"));
                }
                push("emoji", rusqlite::types::Value::Text(t));
            }
            _ => return Err(ApiError::bad_request("emoji 只能是 1~8 个字符")),
        }
    }
    if let Some(v) = input.get("description") {
        match v {
            Value::Null => push("description", rusqlite::types::Value::Null),
            Value::String(s) => {
                let t = s.trim().to_string();
                if t.chars().count() > 120 {
                    return Err(ApiError::bad_request("简介太长了（120 字以内）"));
                }
                if t.is_empty() {
                    push("description", rusqlite::types::Value::Null);
                } else {
                    push("description", rusqlite::types::Value::Text(t));
                }
            }
            _ => return Err(ApiError::bad_request("description 需要是文本或 null")),
        }
    }
    if let Some(v) = input.get("tags") {
        let tags = clean_tags(v)?;
        push(
            "tags",
            rusqlite::types::Value::Text(
                Value::Array(tags.iter().map(|t| Value::String(t.clone())).collect()).to_string(),
            ),
        );
    }
    if let Some(v) = input.get("steps") {
        push("steps", rusqlite::types::Value::Text(clean_steps(v)?));
    }
    let meal_input = input.get("mealTypes").or_else(|| input.get("meal_types"));
    if let Some(v) = meal_input {
        match v {
            Value::Array(list) => {
                if list
                    .iter()
                    .any(|v| !matches!(v.as_str(), Some(s) if MEAL_TYPES.contains(&s)))
                {
                    return Err(ApiError::bad_request(
                        "mealTypes 只能包含 breakfast / lunch / dinner",
                    ));
                }
                push(
                    "meal_types",
                    rusqlite::types::Value::Text(
                        Value::Array(
                            normalize_meal_types(list)
                                .iter()
                                .map(|m| Value::String(m.clone()))
                                .collect(),
                        )
                        .to_string(),
                    ),
                );
            }
            _ => {
                return Err(ApiError::bad_request(
                    "mealTypes 需要是餐次数组，如 [\"breakfast\",\"lunch\"]",
                ))
            }
        }
    }
    if let Some(v) = input.get("active") {
        match v {
            Value::Bool(b) => push(
                "active",
                rusqlite::types::Value::Integer(if *b { 1 } else { 0 }),
            ),
            _ => {
                return Err(ApiError::bad_request(
                    "active 需要是布尔值（true 在售 / false 下架）",
                ))
            }
        }
    }
    let season_input = input
        .get("seasonMonths")
        .or_else(|| input.get("season_months"));
    if let Some(v) = season_input {
        let list = match v {
            Value::Array(v) => v,
            _ => {
                return Err(ApiError::bad_request(
                    "seasonMonths 需要月份数组，如 [9,10,11]",
                ))
            }
        };
        let mut months: Vec<i64> = Vec::new();
        for item in list {
            if let Some(n) = num_of(item) {
                if n.fract() == 0.0 && (1.0..=12.0).contains(&n) && !months.contains(&(n as i64)) {
                    months.push(n as i64);
                }
            }
        }
        months.sort_unstable();
        push(
            "season_months",
            rusqlite::types::Value::Text(
                Value::Array(months.iter().map(|m| Value::from(*m)).collect()).to_string(),
            ),
        );
    }
    let hide_input = input.get("hideUntil").or_else(|| input.get("hide_until"));
    if let Some(v) = hide_input {
        let value = js_string(v).trim().to_string();
        let valid = value.is_empty()
            || (value.len() == 7
                && value.as_bytes()[4] == b'-'
                && value[..4].chars().all(|c| c.is_ascii_digit())
                && matches!(value[5..].parse::<u32>(), Ok(m) if (1..=12).contains(&m)));
        if !valid {
            return Err(ApiError::bad_request(
                "hideUntil 需要 YYYY-MM 格式的月份，或空串表示立即恢复",
            ));
        }
        push("hide_until", rusqlite::types::Value::Text(value));
    }
    if updates.is_empty() {
        return Err(ApiError::bad_request("没有要更新的字段"));
    }
    let sql = format!("UPDATE dishes SET {} WHERE id = ?", updates.join(", "));
    params_vec.push(rusqlite::types::Value::Integer(id));
    conn.execute(&sql, rusqlite::params_from_iter(params_vec.iter()))?;
    get_dish(conn, id)
}

pub fn replace_ingredients(
    conn: &mut Connection,
    id: i64,
    body: &Value,
) -> Result<Value, ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [id], |r| r.get(0))
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("菜品不存在"));
    }
    let input = body.as_object();
    let bom = read_bom(input.and_then(|o| o.get("ingredients")))?;
    let new_ingredients =
        read_new_ingredients(input.and_then(|o| o.get("newIngredients")), "manual")?;

    let tx = conn.transaction()?;
    upsert_ingredients(&tx, &new_ingredients)?;
    let mut resolved: Vec<(i64, f64, bool)> = Vec::new();
    for item in &bom {
        let ingredient: Option<i64> = tx
            .query_row(
                "SELECT id FROM ingredients WHERE name = ?",
                [&item.name],
                |r| r.get(0),
            )
            .optional()?;
        let id = ingredient.ok_or_else(|| {
            ApiError::bad_request(format!(
                "食材库里没有「{}」，把它放进 newIngredients 就能连营养一起入库",
                item.name
            ))
        })?;
        resolved.push((id, item.amount, item.required));
    }
    tx.execute("DELETE FROM dish_ingredients WHERE dish_id = ?", [id])?;
    for (ingredient_id, amount, required) in resolved {
        tx.execute(
            "INSERT INTO dish_ingredients (dish_id, ingredient_id, amount, unit, note, required) VALUES (?, ?, ?, ?, NULL, ?)",
            params![id, ingredient_id, amount, "g", if required { 1 } else { 0 }],
        )?;
    }
    tx.commit()?;
    get_dish(conn, id)
}

pub fn set_required(
    conn: &Connection,
    dish_id: i64,
    ingredient_id: i64,
    required: bool,
) -> Result<Value, ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [dish_id], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("菜品不存在"));
    }
    let link: Option<i64> = conn
        .query_row(
            "SELECT id FROM dish_ingredients WHERE dish_id = ? AND ingredient_id = ?",
            params![dish_id, ingredient_id],
            |r| r.get(0),
        )
        .optional()?;
    let link = link.ok_or_else(|| ApiError::not_found("这道菜的配料表里没有这个食材"))?;
    conn.execute(
        "UPDATE dish_ingredients SET required = ? WHERE id = ?",
        params![if required { 1 } else { 0 }, link],
    )?;
    get_dish(conn, dish_id)
}

pub struct DeleteResult {
    pub name: String,
    pub removed_feedback: i64,
    pub kept_orders: i64,
}

pub fn delete_dish(conn: &Connection, id: i64) -> Result<DeleteResult, ApiError> {
    let name: Option<String> = conn
        .query_row("SELECT name FROM dishes WHERE id = ?", [id], |r| r.get(0))
        .optional()?;
    let name = name.ok_or_else(|| ApiError::not_found("菜品不存在"))?;
    let kept: i64 = conn.query_row(
        "SELECT COUNT(*) FROM order_items WHERE dish_id = ?",
        [id],
        |r| r.get(0),
    )?;
    let feedback: i64 = conn.query_row(
        "SELECT COUNT(*) FROM dish_feedback WHERE dish_id = ?",
        [id],
        |r| r.get(0),
    )?;
    conn.execute("DELETE FROM dishes WHERE id = ?", [id])?;
    Ok(DeleteResult {
        name,
        removed_feedback: feedback,
        kept_orders: kept,
    })
}

pub fn require_dish_exists(conn: &Connection, id: i64) -> Result<(), ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [id], |r| r.get(0))
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("菜品不存在"));
    }
    Ok(())
}

pub fn set_dish_image(conn: &Connection, id: i64, image_url: &str) -> Result<Value, ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [id], |r| r.get(0))
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("菜品不存在"));
    }
    conn.execute(
        "UPDATE dishes SET image_url = ? WHERE id = ?",
        params![image_url, id],
    )?;
    get_dish(conn, id)
}

/// 删除某道菜的旧实拍图（保留 keep），对应 routes/dishes.ts 的 removeDishPhotos
pub fn remove_dish_photos(uploads: &Path, dish_id: i64, keep: Option<&str>) {
    let dir = uploads.join("dishes");
    let prefix = format!("dish-{dish_id}-");
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && Some(name.as_str()) != keep {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// data URL 校验 + 落盘，返回文件名
pub fn write_photo(uploads: &Path, dish_id: i64, data: &str) -> Result<String, ApiError> {
    let (mime, encoded, ext) = match data.strip_prefix("data:") {
        Some(rest) => {
            let semi = rest
                .find(';')
                .ok_or_else(|| ApiError::bad_request("请传 data:image/jpeg;base64,… 格式的图片"))?;
            let mime = &rest[..semi];
            let encoded = rest[semi + 1..]
                .strip_prefix("base64,")
                .ok_or_else(|| ApiError::bad_request("请传 data:image/jpeg;base64,… 格式的图片"))?;
            let ext = match mime {
                "image/jpeg" => "jpg",
                "image/png" => "png",
                "image/webp" => "webp",
                _ => {
                    return Err(ApiError::bad_request(
                        "请传 data:image/jpeg;base64,… 格式的图片",
                    ))
                }
            };
            (mime.to_string(), encoded.to_string(), ext)
        }
        None => {
            return Err(ApiError::bad_request(
                "请传 data:image/jpeg;base64,… 格式的图片",
            ))
        }
    };
    if encoded.is_empty()
        || !encoded
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
    {
        return Err(ApiError::bad_request(
            "请传 data:image/jpeg;base64,… 格式的图片",
        ));
    }
    let buffer = base64_decode(&encoded);
    if buffer.is_empty() {
        return Err(ApiError::bad_request("图片内容是空的"));
    }
    if buffer.len() > 3 * 1024 * 1024 {
        return Err(ApiError::bad_request("图片太大了（3MB 以内），换张小点的"));
    }
    let magic_ok = match mime.as_str() {
        "image/jpeg" => {
            buffer.len() >= 3 && buffer[0] == 0xff && buffer[1] == 0xd8 && buffer[2] == 0xff
        }
        "image/png" => {
            buffer.len() >= 8 && buffer[..8] == [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]
        }
        "image/webp" => buffer.len() >= 12 && &buffer[..4] == b"RIFF" && &buffer[8..12] == b"WEBP",
        _ => false,
    };
    if !magic_ok {
        return Err(ApiError::bad_request(
            "图片内容与声明格式不符，请重新选择图片",
        ));
    }
    let dir = uploads.join("dishes");
    fs::create_dir_all(&dir).map_err(|_| ApiError::bad_request("无法创建图片目录"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let filename = format!("dish-{dish_id}-{now}.{ext}");
    fs::write(dir.join(&filename), &buffer).map_err(|_| ApiError::bad_request("图片写入失败"))?;
    Ok(filename)
}

// ---------------------------------------------------------------- 随机 / 推荐（读）

fn seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64 ^ d.as_secs())
        .unwrap_or(1)
}

fn shuffle(mut input: Vec<Value>) -> Vec<Value> {
    let mut state = seed() | 1;
    for i in (1..input.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let j = (state as usize) % (i + 1);
        input.swap(i, j);
    }
    input
}

fn has_meal(dish: &Value, meal: &str) -> bool {
    dish.get("meal_types")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().any(|m| m.as_str() == Some(meal)))
        .unwrap_or(false)
}

fn shuffle_tiered(pool: Vec<Value>, meal: &str) -> Vec<Value> {
    let mut preferred = Vec::new();
    let mut rest = Vec::new();
    for dish in pool {
        if has_meal(&dish, meal) {
            preferred.push(dish);
        } else {
            rest.push(dish);
        }
    }
    let mut out = shuffle(preferred);
    out.extend(shuffle(rest));
    out
}

fn recommend_structure(headcount: f64, meal: &str) -> (i64, i64) {
    if meal == "breakfast" {
        return (2, 0);
    }
    let people = (headcount.round() as i64).clamp(1, 8);
    let mains = (people + 1).clamp(2, 6);
    let soups = if people >= 3 { 1 } else { 0 };
    (mains, soups)
}

fn pool_for(conn: &Connection, category: Option<&str>) -> Result<Vec<Value>, ApiError> {
    let filter = db::DishFilter {
        category: category.map(str::to_string),
        ..Default::default()
    };
    let (dishes, _, _) = db::list_dishes(conn, &filter)?;
    Ok(dishes.as_array().cloned().unwrap_or_default())
}

fn exclude_ids(params: &[(String, String)]) -> Vec<i64> {
    params
        .iter()
        .find(|(k, _)| k == "exclude")
        .map(|(_, v)| {
            v.split(',')
                .filter_map(|s| s.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n > 0.0)
                .map(|n| n as i64)
                .collect()
        })
        .unwrap_or_default()
}

pub fn random_dishes(conn: &Connection, params: &[(String, String)]) -> Result<Value, ApiError> {
    let count = params
        .iter()
        .find(|(k, _)| k == "count")
        .and_then(|(_, v)| v.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n != 0.0)
        .unwrap_or(1.0)
        .clamp(1.0, 8.0) as usize;
    let category = params
        .iter()
        .find(|(k, _)| k == "category")
        .map(|(_, v)| v.as_str());
    let meal = params
        .iter()
        .find(|(k, _)| k == "mealType")
        .map(|(_, v)| v.as_str())
        .filter(|m| MEAL_TYPES.contains(m));
    let exclude = exclude_ids(params);
    let candidates: Vec<Value> = pool_for(conn, category)?
        .into_iter()
        .filter(|d| !exclude.contains(&d.get("id").and_then(|v| v.as_i64()).unwrap_or(0)))
        .collect();
    let picked = match meal {
        Some(m) => {
            let ordered = shuffle_tiered(candidates, m);
            let preferred: Vec<Value> =
                ordered.iter().filter(|d| has_meal(d, m)).cloned().collect();
            let source = if preferred.is_empty() {
                ordered
            } else {
                preferred
            };
            source.into_iter().take(count).collect()
        }
        None => shuffle(candidates).into_iter().take(count).collect(),
    };
    let mut out = serde_json::Map::new();
    out.insert("dishes".into(), Value::Array(picked));
    Ok(Value::Object(out))
}

pub fn recommend(conn: &Connection, params: &[(String, String)]) -> Result<Value, ApiError> {
    let headcount = params
        .iter()
        .find(|(k, _)| k == "headcount")
        .and_then(|(_, v)| v.parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n != 0.0)
        .unwrap_or(3.0);
    let meal = params
        .iter()
        .find(|(k, _)| k == "mealType")
        .map(|(_, v)| v.as_str())
        .filter(|m| MEAL_TYPES.contains(m))
        .unwrap_or("lunch");
    let exclude = exclude_ids(params);
    let pool: Vec<Value> = pool_for(conn, None)?
        .into_iter()
        .filter(|d| !exclude.contains(&d.get("id").and_then(|v| v.as_i64()).unwrap_or(0)))
        .collect();
    let (mains, soups) = recommend_structure(headcount, meal);
    let mut picked: Vec<Value> = Vec::new();
    let mut used: Vec<i64> = Vec::new();
    let cat = |name: &str| -> Vec<Value> {
        pool.iter()
            .filter(|d| d.get("category").and_then(|v| v.as_str()) == Some(name))
            .cloned()
            .collect()
    };
    let take = |picked: &mut Vec<Value>, used: &mut Vec<i64>, from: Vec<Value>, mut count: i64| {
        for dish in from {
            if picked.len() as i64 >= mains + soups || count <= 0 {
                return;
            }
            let id = dish.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            if used.contains(&id) {
                continue;
            }
            picked.push(dish);
            used.push(id);
            count -= 1;
        }
    };
    if meal == "breakfast" {
        take(&mut picked, &mut used, shuffle_tiered(cat("主食"), meal), 1);
        take(
            &mut picked,
            &mut used,
            shuffle_tiered(pool.clone(), meal),
            mains,
        );
    } else {
        take(
            &mut picked,
            &mut used,
            shuffle_tiered(cat("汤"), meal),
            soups,
        );
        let meat_count = (mains as f64 * 0.5).round().max(1.0) as i64;
        let veg_count = (mains - meat_count).max(0);
        take(
            &mut picked,
            &mut used,
            shuffle_tiered(cat("荤菜"), meal),
            meat_count,
        );
        take(
            &mut picked,
            &mut used,
            shuffle_tiered(cat("素菜"), meal),
            veg_count,
        );
        take(&mut picked, &mut used, shuffle_tiered(cat("主食"), meal), 1);
        take(
            &mut picked,
            &mut used,
            shuffle_tiered(pool.clone(), meal),
            mains + soups,
        );
    }
    picked.truncate((mains + soups) as usize);
    let total_kcal: f64 = picked
        .iter()
        .map(|d| {
            d.get("nutrition")
                .and_then(|n| n.get("kcal"))
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
        })
        .sum();
    let mut structure = serde_json::Map::new();
    structure.insert("mains".into(), Value::from(mains));
    structure.insert("soups".into(), Value::from(soups));
    let mut out = serde_json::Map::new();
    out.insert("dishes".into(), Value::Array(picked));
    out.insert("structure".into(), Value::Object(structure));
    out.insert(
        "per_serving_kcal".into(),
        Value::from(total_kcal.round() as i64),
    );
    Ok(Value::Object(out))
}

fn base64_decode(input: &str) -> Vec<u8> {
    let table = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in input.bytes() {
        if c == b'=' {
            break;
        }
        let Some(v) = table(c) else { continue };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}
