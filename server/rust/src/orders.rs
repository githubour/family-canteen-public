//! 订单写入路径（create / list / recent / status / defer / delete），对齐 server/src/services/orderService.ts。
//!
//! 已迁移：幂等 client_token、日期与截单校验、菜品存在/下架校验、同菜合并、下单快照、状态机、
//! 做菜记录 cook_logs、取消/删单/顺延时清 purchase_state。
//! 未迁移（B1.4 再做）：SSE 广播与 notify_outbox 推送。

use chrono::{Local, NaiveDate};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::{Map, Number, Value};

use crate::errors::ApiError;

pub const MEAL_TYPES: [&str; 3] = ["breakfast", "lunch", "dinner"];
pub const ORDER_STATUSES: [&str; 4] = ["pending", "cooking", "done", "cancelled"];
const MAX_HEADCOUNT: i64 = 20;

pub fn meal_label(meal: &str) -> &'static str {
    match meal {
        "breakfast" => "早餐",
        "lunch" => "午餐",
        "dinner" => "晚餐",
        _ => "",
    }
}

pub fn today_string() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

pub fn now_hhmm() -> String {
    Local::now().format("%H:%M").to_string()
}

pub fn is_valid_iso_date(value: &str) -> bool {
    if value.len() != 10 {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    if !value
        .chars()
        .enumerate()
        .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return false;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

pub fn add_days_public(date: &str, days: i64) -> Option<String> {
    add_days(date, days)
}

fn add_days(date: &str, days: i64) -> Option<String> {
    let d = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    d.checked_add_signed(chrono::Duration::days(days))
        .map(|x| x.format("%Y-%m-%d").to_string())
}

/// JS 的数字序列化：整数值输出 `100`，小数输出原值（保证 BOM 快照文本与 Node 一致）
fn js_num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9e15 {
        Value::Number(Number::from(v as i64))
    } else {
        Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

fn opt_text(v: Option<String>) -> Value {
    v.map(Value::String).unwrap_or(Value::Null)
}

struct OrderRow {
    id: i64,
    member_id: Option<i64>,
    meal_date: String,
    meal_type: String,
    status: String,
    note: Option<String>,
    headcount: i64,
    created_at: String,
    updated_at: String,
    member_name: Option<String>,
    member_avatar: Option<String>,
    member_color: Option<String>,
}

const ORDER_SELECT: &str =
    "SELECT o.*, m.name AS member_name, m.avatar AS member_avatar, m.color AS member_color
   FROM orders o LEFT JOIN members m ON m.id = o.member_id";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<OrderRow> {
    Ok(OrderRow {
        id: row.get("id")?,
        member_id: row.get("member_id")?,
        meal_date: row.get("meal_date")?,
        meal_type: row.get("meal_type")?,
        status: row.get("status")?,
        note: row.get("note")?,
        headcount: row.get("headcount")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        member_name: row.get("member_name")?,
        member_avatar: row.get("member_avatar")?,
        member_color: row.get("member_color")?,
    })
}

fn hydrate(conn: &Connection, rows: Vec<OrderRow>) -> Result<Vec<Value>, ApiError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT oi.id, oi.order_id, oi.dish_id, oi.servings, oi.note,
                oi.dish_name AS name, oi.dish_emoji AS emoji, oi.dish_category AS category
           FROM order_items oi WHERE oi.order_id IN ({placeholders}) ORDER BY oi.id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let items = stmt.query_map(params_from_iter(ids.iter()), |row| {
        Ok((
            row.get::<_, i64>("order_id")?,
            row.get::<_, i64>("id")?,
            row.get::<_, Option<i64>>("dish_id")?,
            row.get::<_, i64>("servings")?,
            row.get::<_, Option<String>>("note")?,
            row.get::<_, String>("name")?,
            row.get::<_, String>("emoji")?,
            row.get::<_, String>("category")?,
        ))
    })?;
    let mut grouped: Vec<(i64, Vec<Value>)> = Vec::new();
    for row in items {
        let (order_id, id, dish_id, servings, note, name, emoji, category) = row?;
        let mut m = Map::new();
        m.insert("id".into(), Value::from(id));
        m.insert(
            "dish_id".into(),
            dish_id.map(Value::from).unwrap_or(Value::Null),
        );
        m.insert("name".into(), Value::String(name));
        m.insert("emoji".into(), Value::String(emoji));
        m.insert("category".into(), Value::String(category));
        m.insert("servings".into(), Value::from(servings));
        m.insert("note".into(), opt_text(note));
        match grouped.iter_mut().find(|(id, _)| *id == order_id) {
            Some((_, list)) => list.push(Value::Object(m)),
            None => grouped.push((order_id, vec![Value::Object(m)])),
        }
    }

    let mut out = Vec::new();
    for r in rows {
        let mut m = Map::new();
        m.insert("id".into(), Value::from(r.id));
        m.insert(
            "member_id".into(),
            r.member_id.map(Value::from).unwrap_or(Value::Null),
        );
        m.insert("meal_date".into(), Value::String(r.meal_date));
        m.insert("meal_type".into(), Value::String(r.meal_type));
        m.insert("status".into(), Value::String(r.status));
        m.insert("note".into(), opt_text(r.note));
        m.insert("headcount".into(), Value::from(r.headcount));
        m.insert("created_at".into(), Value::String(r.created_at));
        m.insert("updated_at".into(), Value::String(r.updated_at));
        match r.member_id {
            None => m.insert("member".into(), Value::Null),
            Some(id) => {
                let mut member = Map::new();
                member.insert("id".into(), Value::from(id));
                member.insert(
                    "name".into(),
                    Value::String(r.member_name.unwrap_or_default()),
                );
                member.insert(
                    "avatar".into(),
                    Value::String(r.member_avatar.unwrap_or_else(|| "🙂".into())),
                );
                member.insert(
                    "color".into(),
                    Value::String(r.member_color.unwrap_or_else(|| "#FF6B35".into())),
                );
                m.insert("member".into(), Value::Object(member))
            }
        };
        m.insert(
            "items".into(),
            grouped
                .iter()
                .find(|(id, _)| *id == r.id)
                .map(|(_, list)| Value::Array(list.clone()))
                .unwrap_or_else(|| Value::Array(Vec::new())),
        );
        out.push(Value::Object(m));
    }
    Ok(out)
}

pub fn get_order(conn: &Connection, id: i64) -> Result<Option<Value>, ApiError> {
    let mut stmt = conn.prepare(&format!("{ORDER_SELECT} WHERE o.id = ?"))?;
    let rows = stmt.query_map([id], read_row)?;
    let mut collected = Vec::new();
    for row in rows {
        collected.push(row?);
    }
    Ok(hydrate(conn, collected)?.into_iter().next())
}

pub struct ListFilter {
    date: Option<String>,
    from: Option<String>,
    to: Option<String>,
    meal_type: Option<String>,
    status: Option<String>,
    member_id: Option<i64>,
    limit: Option<i64>,
}

pub fn list_orders(conn: &Connection, f: &ListFilter) -> Result<Vec<Value>, ApiError> {
    let mut conditions: Vec<&str> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(d) = &f.date {
        conditions.push("o.meal_date = ?");
        params.push(SqlValue::Text(d.clone()));
    }
    if let Some(d) = &f.from {
        conditions.push("o.meal_date >= ?");
        params.push(SqlValue::Text(d.clone()));
    }
    if let Some(d) = &f.to {
        conditions.push("o.meal_date <= ?");
        params.push(SqlValue::Text(d.clone()));
    }
    if let Some(m) = &f.meal_type {
        conditions.push("o.meal_type = ?");
        params.push(SqlValue::Text(m.clone()));
    }
    if let Some(s) = &f.status {
        conditions.push("o.status = ?");
        params.push(SqlValue::Text(s.clone()));
    }
    if let Some(id) = f.member_id {
        conditions.push("o.member_id = ?");
        params.push(SqlValue::Integer(id));
    }
    let where_clause = if conditions.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", conditions.join(" AND "))
    };
    let limit = match f.limit {
        Some(v) if v > 0 => format!("LIMIT {v}"),
        _ => String::new(),
    };
    let sql = format!(
        "{ORDER_SELECT} {where_clause}
         ORDER BY o.meal_date DESC,
                  CASE o.meal_type WHEN 'breakfast' THEN 1 WHEN 'lunch' THEN 2 WHEN 'dinner' THEN 3 ELSE 4 END,
                  o.created_at DESC {limit}"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params.iter()), read_row)?;
    let mut collected = Vec::new();
    for row in rows {
        collected.push(row?);
    }
    hydrate(conn, collected)
}

pub fn recent_orders(conn: &Connection, limit: i64) -> Result<Vec<Value>, ApiError> {
    let safe = limit.clamp(1, 20);
    let sql = format!("{ORDER_SELECT} ORDER BY o.updated_at DESC, o.id DESC LIMIT {safe}");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], read_row)?;
    let mut collected = Vec::new();
    for row in rows {
        collected.push(row?);
    }
    hydrate(conn, collected)
}

fn read_setting(conn: &Connection, key: &str, fallback: &str) -> String {
    conn.query_row("SELECT value FROM settings WHERE key = ?", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .ok()
    .flatten()
    .unwrap_or_else(|| fallback.to_string())
}

pub fn cutoff_for(conn: &Connection, meal: &str) -> String {
    let fallback = match meal {
        "breakfast" => "08:00",
        "lunch" => "10:30",
        _ => "16:30",
    };
    read_setting(conn, &format!("cutoff.{meal}"), fallback)
}

pub fn default_headcount(conn: &Connection) -> i64 {
    read_setting(conn, "default.headcount", "3")
        .parse::<i64>()
        .unwrap_or(3)
}

fn clamp_i64(v: i64, min: i64, max: i64) -> i64 {
    v.max(min).min(max)
}

pub struct DishSnap {
    pub id: i64,
    pub name: String,
    pub emoji: String,
    pub category: String,
    pub spicy: i64,
    pub tags: String,
    pub kcal_per_serving: f64,
    pub bom: String,
}

pub fn build_snapshots(conn: &Connection, ids: &[i64]) -> Result<Vec<DishSnap>, ApiError> {
    let mut out = Vec::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut stmt = conn.prepare(&format!(
        "SELECT * FROM dishes WHERE id IN ({placeholders})"
    ))?;
    let rows = stmt.query_map(params_from_iter(ids.iter()), |row| {
        Ok((
            row.get::<_, i64>("id")?,
            row.get::<_, String>("name")?,
            row.get::<_, String>("emoji")?,
            row.get::<_, String>("category")?,
            row.get::<_, i64>("spicy")?,
            row.get::<_, String>("tags")?,
        ))
    })?;
    let mut basic = Vec::new();
    for row in rows {
        basic.push(row?);
    }
    for (id, name, emoji, category, spicy, tags) in basic {
        let mut bs = conn.prepare(
            "SELECT di.ingredient_id, di.amount, di.unit, di.required, i.name, i.category, i.is_pantry,
                    i.kcal, i.protein, i.fat, i.carb, i.sodium, i.fiber
               FROM dish_ingredients di JOIN ingredients i ON i.id = di.ingredient_id
              WHERE di.dish_id = ? ORDER BY di.id",
        )?;
        let rows = bs.query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, f64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, f64>(7)?,
                row.get::<_, f64>(8)?,
                row.get::<_, f64>(9)?,
                row.get::<_, f64>(10)?,
                row.get::<_, f64>(11)?,
                row.get::<_, f64>(12)?,
            ))
        })?;
        let mut bom_items: Vec<Value> = Vec::new();
        let mut kcal = 0.0;
        for row in rows {
            let (
                ingredient_id,
                amount,
                unit,
                required,
                iname,
                icategory,
                is_pantry,
                k,
                p,
                f,
                c,
                s,
                fb,
            ) = row?;
            kcal += k * (amount / 100.0);
            let mut item = Map::new();
            item.insert("ingredient_id".into(), Value::from(ingredient_id));
            item.insert("name".into(), Value::String(iname));
            item.insert("category".into(), Value::String(icategory));
            item.insert("amount".into(), js_num(amount));
            item.insert("unit".into(), Value::String(unit));
            // 快照里 Node 存的是数据库原值 0/1（不是布尔）：buildOrderSnapshots 直接透传 BomRow
            item.insert("is_pantry".into(), Value::from(is_pantry));
            item.insert("required".into(), Value::from(required));
            item.insert("kcal".into(), js_num(k));
            item.insert("protein".into(), js_num(p));
            item.insert("fat".into(), js_num(f));
            item.insert("carb".into(), js_num(c));
            item.insert("sodium".into(), js_num(s));
            item.insert("fiber".into(), js_num(fb));
            bom_items.push(Value::Object(item));
        }
        out.push(DishSnap {
            id,
            name,
            emoji,
            category,
            spicy,
            tags,
            kcal_per_serving: ((kcal + f64::EPSILON) * 1.0).round() / 1.0,
            bom: Value::Array(bom_items).to_string(),
        });
    }
    Ok(out)
}

pub struct CreateItem {
    pub dish_id: i64,
    pub servings: Option<f64>,
    pub note: Option<String>,
}

pub struct CreateInput {
    pub member_id: i64,
    pub meal_date: Option<String>,
    pub meal_type: String,
    pub headcount: Option<f64>,
    pub note: Option<String>,
    pub late: bool,
    pub client_token: Option<String>,
    pub items: Vec<CreateItem>,
}

fn unique_violation(e: &rusqlite::Error) -> bool {
    e.to_string()
        .to_lowercase()
        .contains("unique constraint failed")
}

/// 返回 (订单, 是否真的新建, 成员名, 成员头像)；幂等命中时 created=false（Node 也不会再发通知）
pub fn create_order(
    conn: &mut Connection,
    input: &CreateInput,
) -> Result<(Value, bool, String, String), ApiError> {
    let meal_date = input.meal_date.clone().unwrap_or_else(today_string);
    if !is_valid_iso_date(&meal_date) {
        return Err(ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"));
    }
    let member: Option<(String, String)> = conn
        .query_row(
            "SELECT name, avatar FROM members WHERE id = ?",
            [input.member_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (member_name, member_avatar) = member.ok_or_else(|| ApiError::not_found("成员不存在"))?;
    if !MEAL_TYPES.contains(&input.meal_type.as_str()) {
        return Err(ApiError::bad_request(format!(
            "餐次只能是 {}",
            MEAL_TYPES.join(" / ")
        )));
    }
    if input.items.is_empty() {
        return Err(ApiError::bad_request("请至少点一道菜"));
    }

    let token = input
        .client_token
        .as_deref()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if let Some(token) = token.as_deref() {
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM orders WHERE client_token = ?",
                [token],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            if let Some(order) = get_order(conn, id)? {
                return Ok((order, false, member_name, member_avatar));
            }
        }
    }

    let today = today_string();
    if meal_date < today {
        return Err(ApiError::bad_request("不能给已经过去的日期补录订单"));
    }
    let cutoff = cutoff_for(conn, &input.meal_type);
    if meal_date == today && !input.late && now_hhmm() > cutoff {
        let mut details = Map::new();
        details.insert("cutoff".into(), Value::String(cutoff.clone()));
        details.insert("mealType".into(), Value::String(input.meal_type.clone()));
        return Err(ApiError::conflict(
            "CUTOFF_PASSED",
            format!(
                "{}已过截单时间（{}），是否仍然提交？",
                meal_label(&input.meal_type),
                cutoff
            ),
            Value::Object(details),
        ));
    }

    for item in &input.items {
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT name, active FROM dishes WHERE id = ?",
                [item.dish_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?;
        match row {
            None => {
                return Err(ApiError::bad_request(format!(
                    "菜品 #{} 不存在",
                    item.dish_id
                )))
            }
            Some((name, active)) if active != 1 => {
                return Err(ApiError::bad_request(format!("「{name}」已下架")))
            }
            _ => {}
        }
    }

    let fallback = default_headcount(conn);
    let requested = input.headcount.unwrap_or(f64::NAN);
    let headcount = clamp_i64(
        if requested.is_finite() {
            requested.round() as i64
        } else {
            fallback
        },
        1,
        MAX_HEADCOUNT,
    );

    // 同一道菜合并成一行：份数相加（上限 20），备注取第一个非空的
    let mut merged: Vec<(i64, i64, Option<String>)> = Vec::new();
    for item in &input.items {
        let servings = clamp_i64(item.servings.unwrap_or(1.0).round() as i64, 1, 20);
        let note = item
            .note
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string);
        match merged.iter_mut().find(|(id, _, _)| *id == item.dish_id) {
            Some(entry) => {
                entry.1 = (entry.1 + servings).min(20);
                if entry.2.is_none() {
                    entry.2 = note;
                }
            }
            None => merged.push((item.dish_id, servings, note)),
        }
    }

    let ids: Vec<i64> = merged.iter().map(|(id, _, _)| *id).collect();
    let snapshots = build_snapshots(conn, &ids)?;
    let note = input
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);

    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO orders (member_id, meal_date, meal_type, status, note, headcount, client_token)
         VALUES (?, ?, ?, 'pending', ?, ?, ?)",
        params![input.member_id, meal_date, input.meal_type, note, headcount, token],
    )?;
    let order_id = tx.last_insert_rowid();
    for (dish_id, servings, item_note) in &merged {
        if let Some(snap) = snapshots.iter().find(|s| s.id == *dish_id) {
            tx.execute(
                "INSERT INTO order_items
                   (order_id, dish_id, servings, note, dish_name, dish_emoji, dish_category,
                    dish_spicy, dish_tags, kcal_per_serving, bom)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    order_id,
                    dish_id,
                    servings,
                    item_note,
                    snap.name,
                    snap.emoji,
                    snap.category,
                    snap.spicy,
                    snap.tags,
                    snap.kcal_per_serving,
                    snap.bom
                ],
            )?;
        }
    }
    tx.commit()?;

    let order = get_order(conn, order_id)?.ok_or_else(|| ApiError::not_found("订单创建异常"))?;
    Ok((order, true, member_name, member_avatar))
}

fn resolve_chef(conn: &Connection, chef_id: Option<i64>) -> Option<i64> {
    let id = chef_id?;
    if id <= 0 {
        return None;
    }
    conn.query_row("SELECT id FROM members WHERE id = ?", [id], |r| {
        r.get::<_, i64>(0)
    })
    .optional()
    .ok()
    .flatten()
}

fn sync_cook_log(
    conn: &Connection,
    current: &OrderRow,
    status: &str,
    chef_id: i64,
    chef_allowed: bool,
) -> Result<(), ApiError> {
    if status == "cooking" {
        if current.status == "cooking" || current.status == "done" {
            return Ok(());
        }
        let chef = if chef_allowed {
            resolve_chef(conn, Some(chef_id))
        } else {
            None
        };
        let (dishes, servings, kcal): (i64, i64, f64) = conn.query_row(
            "SELECT COUNT(*) AS dishes, COALESCE(SUM(oi.servings), 0) AS servings,
                    COALESCE(SUM(oi.servings * oi.kcal_per_serving), 0) AS kcal
               FROM order_items oi WHERE oi.order_id = ?",
            [current.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        conn.execute(
            "INSERT INTO cook_logs (order_id, member_id, meal_date, meal_type, dishes, servings, kcal)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                current.id,
                chef,
                current.meal_date,
                current.meal_type,
                dishes,
                servings,
                ((kcal + f64::EPSILON) * 10.0).round() / 10.0
            ],
        )?;
        return Ok(());
    }
    if status == "done" {
        let chef = if chef_allowed {
            resolve_chef(conn, Some(chef_id))
        } else {
            None
        };
        if let Some(chef) = chef {
            conn.execute(
                "UPDATE cook_logs SET member_id = ?
                  WHERE id = (SELECT id FROM cook_logs WHERE order_id = ? ORDER BY id DESC LIMIT 1)
                    AND member_id IS NULL",
                params![chef, current.id],
            )?;
        }
        return Ok(());
    }
    if status == "pending" || status == "cancelled" {
        conn.execute(
            "DELETE FROM cook_logs WHERE id = (SELECT id FROM cook_logs WHERE order_id = ? ORDER BY id DESC LIMIT 1)",
            [current.id],
        )?;
    }
    Ok(())
}

fn clear_purchase_state_if_empty(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
) -> rusqlite::Result<()> {
    let remaining: i64 = conn.query_row(
        "SELECT COUNT(*) AS c FROM orders WHERE meal_date = ? AND meal_type = ? AND status != 'cancelled'",
        params![meal_date, meal_type],
        |r| r.get(0),
    )?;
    if remaining == 0 {
        conn.execute(
            "DELETE FROM purchase_state WHERE meal_date = ? AND meal_type = ?",
            params![meal_date, meal_type],
        )?;
    }
    Ok(())
}

fn fetch_row(conn: &Connection, id: i64) -> Result<Option<OrderRow>, ApiError> {
    let mut stmt = conn.prepare("SELECT * FROM orders WHERE id = ?")?;
    let row = stmt
        .query_row([id], |r| {
            Ok(OrderRow {
                id: r.get("id")?,
                member_id: r.get("member_id")?,
                meal_date: r.get("meal_date")?,
                meal_type: r.get("meal_type")?,
                status: r.get("status")?,
                note: r.get("note")?,
                headcount: r.get("headcount")?,
                created_at: r.get("created_at")?,
                updated_at: r.get("updated_at")?,
                member_name: None,
                member_avatar: None,
                member_color: None,
            })
        })
        .optional()?;
    Ok(row)
}

pub fn update_status(
    conn: &mut Connection,
    id: i64,
    status: &str,
    chef_id: Option<i64>,
) -> Result<Value, ApiError> {
    if !ORDER_STATUSES.contains(&status) {
        return Err(ApiError::bad_request("订单状态不合法"));
    }
    let current = fetch_row(conn, id)?.ok_or_else(|| ApiError::not_found("订单不存在"))?;
    let allowed: &[&str] = match current.status.as_str() {
        "pending" => &["cooking", "cancelled"],
        "cooking" => &["done", "pending", "cancelled"],
        "done" => &["cooking"],
        _ => &["pending"],
    };
    if current.status != status && !allowed.contains(&status) {
        return Err(ApiError::conflict(
            "INVALID_TRANSITION",
            format!("不能从「{}」直接变更为「{}」", current.status, status),
            Value::Null,
        ));
    }

    let chef_allowed = current.member_id.is_some();
    let chef = chef_id.unwrap_or(0);
    let result = (|| -> Result<(), ApiError> {
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE orders SET status = ?, updated_at = datetime('now','localtime') WHERE id = ?",
            params![status, id],
        )?;
        sync_cook_log(&tx, &current, status, chef, chef_allowed)?;
        if status == "cancelled" {
            clear_purchase_state_if_empty(&tx, &current.meal_date, &current.meal_type)?;
        }
        tx.commit()?;
        Ok(())
    })();

    if let Err(e) = result {
        if e.status == 500
            && e.details
                .as_str()
                .map(|s| s.to_lowercase().contains("unique constraint"))
                .unwrap_or(false)
        {
            return Err(ApiError::conflict(
                "HOUSEHOLD_SLOT_TAKEN",
                "这一餐已经有家庭菜单了，先把原来的取消或合并后再恢复",
                Value::Null,
            ));
        }
        return Err(e);
    }

    get_order(conn, id)?.ok_or_else(|| ApiError::not_found("订单不存在"))
}

pub fn defer_order(
    conn: &mut Connection,
    id: i64,
    meal_date: Option<&str>,
) -> Result<(Value, String), ApiError> {
    let current = fetch_row(conn, id)?.ok_or_else(|| ApiError::not_found("订单不存在"))?;
    if current.status != "pending" {
        return Err(ApiError::conflict(
            "NOT_PENDING",
            "只有待接单的订单可以顺延",
            Value::Null,
        ));
    }
    let target = match meal_date {
        Some(d) => d.to_string(),
        None => add_days(&current.meal_date, 1)
            .ok_or_else(|| ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"))?,
    };
    if !is_valid_iso_date(&target) {
        return Err(ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"));
    }
    if target < today_string() {
        return Err(ApiError::bad_request("不能顺延到已经过去的日期"));
    }
    if target == current.meal_date {
        return Err(ApiError::bad_request("订单已经在这天了，选个别的日子"));
    }

    let tx = conn.transaction()?;
    tx.execute(
        "UPDATE orders SET meal_date = ?, updated_at = datetime('now','localtime') WHERE id = ?",
        params![target, id],
    )?;
    clear_purchase_state_if_empty(&tx, &current.meal_date, &current.meal_type)?;
    if let Err(e) = tx.commit() {
        if unique_violation(&e) {
            return Err(ApiError::conflict(
                "HOUSEHOLD_SLOT_TAKEN",
                "目标日期这一餐已经有家庭菜单了，请先合并或换个日子",
                Value::Null,
            ));
        }
        return Err(ApiError::from(e));
    }

    let order = get_order(conn, id)?.ok_or_else(|| ApiError::not_found("订单不存在"))?;
    Ok((order, current.meal_date))
}

/// 返回被删订单的 (meal_date, meal_type)，供上层广播 purchase:updated
pub fn delete_order(conn: &mut Connection, id: i64) -> Result<(String, String), ApiError> {
    let current = fetch_row(conn, id)?.ok_or_else(|| ApiError::not_found("订单不存在"))?;
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM orders WHERE id = ?", [id])?;
    clear_purchase_state_if_empty(&tx, &current.meal_date, &current.meal_type)?;
    tx.commit()?;
    Ok((current.meal_date, current.meal_type))
}

/// 供 main.rs 的出参：过滤参数解析后可直接用
pub fn parse_list_filter(params: &[(String, String)]) -> Result<ListFilter, ApiError> {
    let get = |k: &str| {
        params
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
    };
    let date = get("date").filter(|v| !v.is_empty());
    let from = get("from").filter(|v| !v.is_empty());
    let to = get("to").filter(|v| !v.is_empty());
    for (label, value) in [("date", &date), ("from", &from), ("to", &to)] {
        if let Some(v) = value {
            if !is_valid_iso_date(v) {
                return Err(ApiError::bad_request(format!(
                    "{label} 需要是有效的 YYYY-MM-DD"
                )));
            }
        }
    }
    if let (Some(f), Some(t)) = (&from, &to) {
        if f > t {
            return Err(ApiError::bad_request("from 不能晚于 to"));
        }
    }
    let status = get("status");
    if let Some(s) = &status {
        if !ORDER_STATUSES.contains(&s.as_str()) {
            return Err(ApiError::bad_request(format!(
                "status 只能是 {}",
                ORDER_STATUSES.join(" / ")
            )));
        }
    }
    let meal_type = get("mealType").filter(|v| MEAL_TYPES.contains(&v.as_str()));
    Ok(ListFilter {
        date,
        from,
        to,
        meal_type,
        status,
        member_id: get("memberId").and_then(|v| v.parse::<i64>().ok()),
        limit: get("limit")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .map(|v| v.floor() as i64),
    })
}

pub fn list_via_filter(
    conn: &Connection,
    params: &[(String, String)],
) -> Result<Vec<Value>, ApiError> {
    let f = parse_list_filter(params)?;
    list_orders(conn, &f)
}
