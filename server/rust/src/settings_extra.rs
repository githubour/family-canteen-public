//! 设置页的食材库复核与推送记录，对应 settingsService 后两段。

use rusqlite::{params, Connection};
use serde_json::{Map, Value};

use crate::errors::ApiError;

fn num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9e15 {
        Value::Number(serde_json::Number::from(v as i64))
    } else {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

pub fn list_ingredient_records(conn: &Connection) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, category, unit, buy_unit, buy_factor, is_pantry, price_per_100g,
                kcal, protein, fat, carb, sodium, fiber, nutrition_source
           FROM ingredients ORDER BY category, name",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, f64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, Option<f64>>(7)?,
            r.get::<_, f64>(8)?,
            r.get::<_, f64>(9)?,
            r.get::<_, f64>(10)?,
            r.get::<_, f64>(11)?,
            r.get::<_, f64>(12)?,
            r.get::<_, f64>(13)?,
            r.get::<_, String>(14)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            name,
            category,
            unit,
            buy_unit,
            buy_factor,
            is_pantry,
            price,
            kcal,
            protein,
            fat,
            carb,
            sodium,
            fiber,
            source,
        ) = row?;
        let mut m = Map::new();
        m.insert("id".into(), Value::from(id));
        m.insert("name".into(), Value::String(name));
        m.insert("category".into(), Value::String(category));
        m.insert("unit".into(), Value::String(unit));
        m.insert("buy_unit".into(), Value::String(buy_unit));
        m.insert("buy_factor".into(), num(buy_factor));
        m.insert("is_pantry".into(), Value::from(is_pantry));
        m.insert(
            "price_per_100g".into(),
            price.map(num).unwrap_or(Value::Null),
        );
        m.insert("kcal".into(), num(kcal));
        m.insert("protein".into(), num(protein));
        m.insert("fat".into(), num(fat));
        m.insert("carb".into(), num(carb));
        m.insert("sodium".into(), num(sodium));
        m.insert("fiber".into(), num(fiber));
        m.insert("nutrition_source".into(), Value::String(source));
        out.push(Value::Object(m));
    }
    Ok(out)
}

fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

pub fn update_ingredient_record(conn: &Connection, id: i64, body: &Value) -> Result<(), ApiError> {
    let row: Option<(i64, Option<f64>, String)> = conn
        .query_row(
            "SELECT is_pantry, price_per_100g, nutrition_source FROM ingredients WHERE id = ?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    let (is_pantry, price, source) = row.ok_or_else(|| ApiError::not_found("食材不存在"))?;

    let input = body.as_object();
    let next_source = input.and_then(|o| o.get("nutrition_source")).cloned();
    if let Some(value) = &next_source {
        match value.as_str() {
            Some("ai") | Some("manual") => {}
            _ => {
                return Err(ApiError::bad_request(
                    "nutrition_source 只能是 'ai'（待复核）或 'manual'（已复核）",
                ))
            }
        }
    }

    let mut next_price = price;
    if let Some(value) = input.and_then(|o| o.get("price_per_100g")) {
        match value {
            Value::Null => next_price = None,
            Value::String(s) if s.is_empty() => next_price = None,
            other => {
                let parsed = match other {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.parse::<f64>().ok(),
                    _ => None,
                };
                match parsed {
                    Some(p) if p.is_finite() && p >= 0.0 => next_price = Some(p),
                    _ => return Err(ApiError::bad_request("价格需要是不小于 0 的数字")),
                }
            }
        }
    }

    let next_pantry = match input.and_then(|o| o.get("is_pantry")) {
        None => is_pantry,
        Some(v) => {
            if js_truthy(v) {
                1
            } else {
                0
            }
        }
    };
    let next_source = match next_source {
        Some(Value::String(s)) => s,
        _ => source,
    };

    conn.execute(
        "UPDATE ingredients SET is_pantry = ?, price_per_100g = ?, nutrition_source = ? WHERE id = ?",
        params![next_pantry, next_price, next_source, id],
    )?;
    Ok(())
}

pub fn list_notify_outbox(conn: &Connection, limit: i64) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT id, order_id AS orderId, kind, title, status, channel,
                short_code AS shortCode, attempts, last_error AS lastError,
                created_at AS createdAt, updated_at AS updatedAt
           FROM notify_outbox ORDER BY id DESC LIMIT ?",
    )?;
    let rows = stmt.query_map([limit], |r| {
        Ok((
            r.get::<_, i64>("id")?,
            r.get::<_, Option<i64>>("orderId")?,
            r.get::<_, String>("kind")?,
            r.get::<_, String>("title")?,
            r.get::<_, String>("status")?,
            r.get::<_, Option<String>>("channel")?,
            r.get::<_, Option<String>>("shortCode")?,
            r.get::<_, i64>("attempts")?,
            r.get::<_, Option<String>>("lastError")?,
            r.get::<_, String>("createdAt")?,
            r.get::<_, String>("updatedAt")?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            id,
            order_id,
            kind,
            title,
            status,
            channel,
            short_code,
            attempts,
            last_error,
            created_at,
            updated_at,
        ) = row?;
        let mut m = Map::new();
        m.insert("id".into(), Value::from(id));
        m.insert(
            "orderId".into(),
            order_id.map(Value::from).unwrap_or(Value::Null),
        );
        m.insert("kind".into(), Value::String(kind));
        m.insert("title".into(), Value::String(title));
        m.insert("status".into(), Value::String(status));
        m.insert(
            "channel".into(),
            channel.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert(
            "shortCode".into(),
            short_code.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert("attempts".into(), Value::from(attempts));
        m.insert(
            "lastError".into(),
            last_error.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert("createdAt".into(), Value::String(created_at));
        m.insert("updatedAt".into(), Value::String(updated_at));
        out.push(Value::Object(m));
    }
    Ok(out)
}
