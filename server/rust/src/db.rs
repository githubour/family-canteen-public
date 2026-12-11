//! 只读查询与出参装配：字段顺序与 `server/src/services/*` 的 JSON 形状逐字段对齐。

use rusqlite::{params_from_iter, Connection};
use serde_json::{Map, Value};

pub const SETTING_KEYS: [&str; 8] = [
    "cutoff.breakfast",
    "cutoff.lunch",
    "cutoff.dinner",
    "default.headcount",
    "notify.enabled",
    "away.breakfast",
    "away.lunch",
    "away.dinner",
];

/// 行缺失时界面应看到「实际生效」的兜底值（同 routes/settings.ts 的 KEY_FALLBACK）
fn setting_fallback(key: &str) -> &'static str {
    match key {
        "cutoff.breakfast" => "08:00",
        "cutoff.lunch" => "10:30",
        "cutoff.dinner" => "16:30",
        "default.headcount" => "3",
        "away.lunch" => "1,2,3,4,5",
        _ => "",
    }
}

fn num_f64(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// JS `round(value, digits)`（Math.round((v+EPSILON)*base)/base）
fn round(value: f64, digits: i32) -> f64 {
    let base = 10f64.powi(digits);
    ((value + f64::EPSILON) * base).round() / base
}

fn parse_string_array(raw: &str) -> Vec<String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .map(|item| match item {
                Value::String(s) => s,
                other => other.to_string(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_season_months(raw: &str) -> Vec<i64> {
    let mut months: Vec<i64> = match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| match item {
                Value::Number(n) => n.as_i64(),
                Value::String(s) => s.parse::<i64>().ok(),
                _ => None,
            })
            .filter(|m| (1..=12).contains(m))
            .collect(),
        _ => Vec::new(),
    };
    months.sort_unstable();
    months.dedup();
    months
}

fn parse_meal_types(raw: &str) -> Vec<String> {
    let order = ["breakfast", "lunch", "dinner"];
    let values = parse_string_array(raw);
    let mut out: Vec<String> = Vec::new();
    for meal in order {
        if values.iter().any(|v| v == meal) {
            out.push(meal.to_string());
        }
    }
    out
}

pub fn list_members(conn: &Connection) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare("SELECT * FROM members ORDER BY sort_order, id")?;
    let rows = stmt.query_map([], |row| {
        let dislikes: String = row.get("dislikes")?;
        let mut m = Map::new();
        m.insert("id".into(), Value::from(row.get::<_, i64>("id")?));
        m.insert("name".into(), Value::String(row.get("name")?));
        m.insert("avatar".into(), Value::String(row.get("avatar")?));
        m.insert("color".into(), Value::String(row.get("color")?));
        m.insert("role".into(), Value::String(row.get("role")?));
        m.insert(
            "dislikes".into(),
            Value::Array(
                parse_string_array(&dislikes)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
        m.insert(
            "sort_order".into(),
            Value::from(row.get::<_, i64>("sort_order")?),
        );
        m.insert("created_at".into(), Value::String(row.get("created_at")?));
        Ok(Value::Object(m))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(Value::Array(out))
}

pub fn read_settings(conn: &Connection) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare("SELECT value FROM settings WHERE key = ?")?;
    let mut map = Map::new();
    for key in SETTING_KEYS {
        let stored: Option<String> = stmt.query_row([key], |row| row.get(0)).ok();
        let value = stored.unwrap_or_else(|| setting_fallback(key).to_string());
        map.insert(key.to_string(), Value::String(value));
    }
    Ok(Value::Object(map))
}

pub fn list_fridge_stock(conn: &Connection) -> rusqlite::Result<Value> {
    let mut stmt = conn.prepare(
        "SELECT fs.ingredient_id, i.name, i.category
           FROM fridge_stock fs JOIN ingredients i ON i.id = fs.ingredient_id
          ORDER BY fs.created_at DESC, fs.ingredient_id DESC",
    )?;
    let rows = stmt.query_map([], |row| {
        let mut m = Map::new();
        m.insert("ingredient_id".into(), Value::from(row.get::<_, i64>(0)?));
        m.insert("name".into(), Value::String(row.get(1)?));
        m.insert("category".into(), Value::String(row.get(2)?));
        Ok(Value::Object(m))
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(Value::Array(out))
}

#[derive(Debug, Default, Clone)]
pub struct DishFilter {
    pub category: Option<String>,
    pub q: Option<String>,
    pub tag: Option<String>,
    pub max_minutes: Option<i64>,
    pub spicy: Option<i64>,
    pub include_inactive: bool,
}

#[derive(Clone)]
struct Bom {
    ingredient_id: i64,
    name: String,
    category: String,
    amount: f64,
    unit: String,
    note: Option<String>,
    is_pantry: bool,
    required: bool,
    kcal: f64,
    protein: f64,
    fat: f64,
    carb: f64,
    sodium: f64,
    fiber: f64,
}

/// 与 dishService.listDishes 同一查询（搜索暂不做同义词联想，见 rust/README 的已知缺口）
pub fn list_dishes(
    conn: &Connection,
    filter: &DishFilter,
) -> rusqlite::Result<(Value, Value, usize)> {
    let mut conditions: Vec<String> = Vec::new();
    let mut params: Vec<Value> = Vec::new();

    if !filter.include_inactive {
        conditions.push("active = 1".to_string());
        conditions.push(
            "(hide_until = '' OR hide_until <= strftime('%Y-%m', 'now', 'localtime'))".to_string(),
        );
        conditions.push(
            "(season_months IN ('', '[]') OR (json_valid(season_months) AND EXISTS (
               SELECT 1 FROM json_each(dishes.season_months)
                WHERE json_each.value = CAST(strftime('%m', 'now', 'localtime') AS INTEGER))))"
                .to_string(),
        );
    }
    if let Some(category) = filter.category.as_deref() {
        if !category.is_empty() && category != "全部" {
            conditions.push("category = ?".to_string());
            params.push(Value::String(category.to_string()));
        }
    }
    if let Some(q) = filter.q.as_deref().filter(|q| !q.is_empty()) {
        // 每个联想词各自一组 OR，与 Node 一样整串并入 conditions（含同源的优先级怪癖：
        // 多词时的 OR 不被整体括号包住，见 rust/README「已知怪癖」）
        let term_clause = "(name LIKE ? OR description LIKE ? OR tags LIKE ? OR EXISTS (
                SELECT 1 FROM dish_ingredients di JOIN ingredients i ON i.id = di.ingredient_id
                 WHERE di.dish_id = dishes.id AND i.name LIKE ?))";
        let terms = crate::synonyms::expand_search_terms(q);
        conditions.push(
            terms
                .iter()
                .map(|_| term_clause)
                .collect::<Vec<_>>()
                .join(" OR "),
        );
        for term in &terms {
            let like = format!("%{term}%");
            for _ in 0..4 {
                params.push(Value::String(like.clone()));
            }
        }
    }
    if let Some(spicy) = filter.spicy {
        conditions.push("spicy = ?".to_string());
        params.push(Value::from(spicy));
    }
    if let Some(max) = filter.max_minutes {
        conditions.push("cook_minutes <= ?".to_string());
        params.push(Value::from(max));
    }

    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };
    let sql = format!(
        "SELECT * FROM dishes {where_clause}
          ORDER BY CASE category
                    WHEN '荤菜' THEN 1 WHEN '素菜' THEN 2 WHEN '汤' THEN 3 WHEN '主食' THEN 4
                    WHEN '饮品' THEN 5 WHEN '点心' THEN 6 ELSE 7 END, id"
    );

    let mut stmt = conn.prepare(&sql)?;
    let sql_params: Vec<rusqlite::types::Value> = params
        .iter()
        .map(|v| match v {
            Value::String(s) => rusqlite::types::Value::Text(s.clone()),
            Value::Number(n) => rusqlite::types::Value::Integer(n.as_i64().unwrap_or(0)),
            _ => rusqlite::types::Value::Null,
        })
        .collect();
    let rows = stmt.query_map(params_from_iter(sql_params.iter()), |row| {
        Ok((
            row.get::<_, i64>("id")?,
            row.get::<_, String>("name")?,
            row.get::<_, String>("category")?,
            row.get::<_, i64>("spicy")?,
            row.get::<_, String>("tags")?,
            row.get::<_, i64>("cook_minutes")?,
            row.get::<_, i64>("difficulty")?,
            row.get::<_, i64>("base_servings")?,
            row.get::<_, String>("emoji")?,
            row.get::<_, Option<String>>("description")?,
            row.get::<_, i64>("is_fried")?,
            row.get::<_, i64>("active")?,
            row.get::<_, String>("created_at")?,
            row.get::<_, String>("season_months")?,
            row.get::<_, String>("hide_until")?,
            row.get::<_, String>("steps")?,
            row.get::<_, String>("image_url")?,
            row.get::<_, String>("meal_types")?,
        ))
    })?;

    let mut dishes: Vec<Value> = Vec::new();
    let mut order: Vec<i64> = Vec::new();
    let mut rows_data = Vec::new();
    for row in rows {
        rows_data.push(row?);
    }
    let bom_map = load_bom(conn, &rows_data.iter().map(|r| r.0).collect::<Vec<_>>())?;

    for r in &rows_data {
        order.push(r.0);
        let bom = bom_map
            .iter()
            .find(|(id, _)| *id == r.0)
            .map(|(_, b)| b)
            .cloned()
            .unwrap_or_default();
        let ingredients: Vec<Value> = bom
            .iter()
            .map(|b| {
                let mut m = Map::new();
                m.insert("ingredient_id".into(), Value::from(b.ingredient_id));
                m.insert("name".into(), Value::String(b.name.clone()));
                m.insert("category".into(), Value::String(b.category.clone()));
                m.insert("amount".into(), num_f64(b.amount));
                m.insert("unit".into(), Value::String(b.unit.clone()));
                m.insert(
                    "note".into(),
                    b.note.clone().map(Value::String).unwrap_or(Value::Null),
                );
                m.insert("is_pantry".into(), Value::Bool(b.is_pantry));
                m.insert("required".into(), Value::Bool(b.required));
                Value::Object(m)
            })
            .collect();

        let (mut kcal, mut protein, mut fat, mut carb, mut sodium, mut fiber) =
            (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
        for b in &bom {
            let factor = b.amount / 100.0;
            kcal += b.kcal * factor;
            protein += b.protein * factor;
            fat += b.fat * factor;
            carb += b.carb * factor;
            sodium += b.sodium * factor;
            fiber += b.fiber * factor;
        }
        let mut nutrition = Map::new();
        nutrition.insert("kcal".into(), num_f64(round(kcal, 0)));
        nutrition.insert("protein".into(), num_f64(round(protein, 1)));
        nutrition.insert("fat".into(), num_f64(round(fat, 1)));
        nutrition.insert("carb".into(), num_f64(round(carb, 1)));
        nutrition.insert("sodium".into(), num_f64(round(sodium, 0)));
        nutrition.insert("fiber".into(), num_f64(round(fiber, 1)));

        let mut m = Map::new();
        m.insert("id".into(), Value::from(r.0));
        m.insert("name".into(), Value::String(r.1.clone()));
        m.insert("category".into(), Value::String(r.2.clone()));
        m.insert("spicy".into(), Value::from(r.3));
        m.insert(
            "tags".into(),
            Value::Array(
                parse_string_array(&r.4)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
        m.insert("cook_minutes".into(), Value::from(r.5));
        m.insert("difficulty".into(), Value::from(r.6));
        m.insert("base_servings".into(), Value::from(r.7));
        m.insert("emoji".into(), Value::String(r.8.clone()));
        m.insert(
            "description".into(),
            r.9.clone().map(Value::String).unwrap_or(Value::Null),
        );
        m.insert("is_fried".into(), Value::Bool(r.10 == 1));
        m.insert("active".into(), Value::Bool(r.11 == 1));
        m.insert("created_at".into(), Value::String(r.12.clone()));
        m.insert(
            "season_months".into(),
            Value::Array(
                parse_season_months(&r.13)
                    .into_iter()
                    .map(Value::from)
                    .collect(),
            ),
        );
        m.insert("hide_until".into(), Value::String(r.14.clone()));
        m.insert(
            "meal_types".into(),
            Value::Array(
                parse_meal_types(&r.17)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
        m.insert("steps".into(), Value::String(r.15.clone()));
        m.insert("image_url".into(), Value::String(r.16.clone()));
        m.insert("ingredients".into(), Value::Array(ingredients));
        m.insert("nutrition".into(), Value::Object(nutrition));
        dishes.push(Value::Object(m));
    }

    if let Some(tag) = filter.tag.as_deref() {
        dishes.retain(|dish| {
            dish.get("tags")
                .and_then(|v| v.as_array())
                .map(|tags| tags.iter().any(|t| t.as_str() == Some(tag)))
                .unwrap_or(false)
        });
    }

    let inactive_total = if filter.include_inactive {
        dishes
            .iter()
            .filter(|d| d.get("active").and_then(|v| v.as_bool()) == Some(false))
            .count()
    } else {
        0
    };

    let mut tags: Vec<String> = Vec::new();
    for dish in &dishes {
        if let Some(list) = dish.get("tags").and_then(|v| v.as_array()) {
            for tag in list {
                if let Some(s) = tag.as_str() {
                    if !tags.iter().any(|t| t == s) {
                        tags.push(s.to_string());
                    }
                }
            }
        }
    }
    tags.truncate(24);

    let _ = order;
    Ok((
        Value::Array(dishes),
        Value::Array(tags.into_iter().map(Value::String).collect()),
        inactive_total,
    ))
}

fn load_bom(conn: &Connection, dish_ids: &[i64]) -> rusqlite::Result<Vec<(i64, Vec<Bom>)>> {
    if dish_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = dish_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT di.dish_id, di.ingredient_id, di.amount, di.unit, di.note, di.required,
                i.name, i.category, i.is_pantry, i.kcal, i.protein, i.fat, i.carb, i.sodium, i.fiber
           FROM dish_ingredients di JOIN ingredients i ON i.id = di.ingredient_id
          WHERE di.dish_id IN ({placeholders})
          ORDER BY di.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(dish_ids.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            Bom {
                ingredient_id: row.get(1)?,
                amount: row.get(2)?,
                unit: row.get(3)?,
                note: row.get(4)?,
                required: row.get::<_, i64>(5)? != 0,
                name: row.get(6)?,
                category: row.get(7)?,
                is_pantry: row.get::<_, i64>(8)? == 1,
                kcal: row.get(9)?,
                protein: row.get(10)?,
                fat: row.get(11)?,
                carb: row.get(12)?,
                sodium: row.get(13)?,
                fiber: row.get(14)?,
            },
        ))
    })?;
    let mut grouped: Vec<(i64, Vec<Bom>)> = Vec::new();
    for row in rows {
        let (dish_id, bom) = row?;
        match grouped.iter_mut().find(|(id, _)| *id == dish_id) {
            Some((_, list)) => list.push(bom),
            None => grouped.push((dish_id, vec![bom])),
        }
    }
    Ok(grouped)
}
