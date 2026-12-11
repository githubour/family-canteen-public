//! 家庭菜单：一个 (meal_date, meal_type) 一份，member_id = NULL。
//! 对应 server/src/services/householdMenuService.ts（推送未接，见 README）。

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::errors::ApiError;
use crate::orders;

pub struct Item {
    pub dish_id: i64,
    pub servings: Option<f64>,
    pub note: Option<String>,
}

pub struct Input {
    pub meal_date: String,
    pub meal_type: String,
    pub headcount: Option<f64>,
    pub note: Option<String>,
    pub late: bool,
    pub expected_updated_at: Option<String>,
    pub items: Vec<Item>,
}

struct Existing {
    id: i64,
    status: String,
    updated_at: String,
}

fn find_menu(
    conn: &Connection,
    meal_date: &str,
    meal_type: &str,
) -> Result<Option<Existing>, ApiError> {
    Ok(conn
        .query_row(
            "SELECT id, status, updated_at FROM orders
              WHERE meal_date = ? AND meal_type = ? AND member_id IS NULL AND status != 'cancelled'
              ORDER BY id DESC LIMIT 1",
            params![meal_date, meal_type],
            |r| {
                Ok(Existing {
                    id: r.get(0)?,
                    status: r.get(1)?,
                    updated_at: r.get(2)?,
                })
            },
        )
        .optional()?)
}

fn normalize_headcount(conn: &Connection, value: Option<f64>) -> i64 {
    let fallback = orders::default_headcount(conn) as f64;
    let requested = value.unwrap_or(f64::NAN);
    let n = if requested.is_finite() {
        requested
    } else {
        fallback
    };
    (n.round() as i64).clamp(1, 20)
}

fn normalize_items(items: &[Item]) -> Result<Vec<(i64, i64, Option<String>)>, ApiError> {
    if items.is_empty() {
        return Err(ApiError::bad_request("请至少安排一道菜"));
    }
    let mut merged: Vec<(i64, i64, Option<String>)> = Vec::new();
    for item in items {
        if item.dish_id <= 0 {
            return Err(ApiError::bad_request("菜品 id 不对"));
        }
        let raw = item.servings.unwrap_or(1.0);
        let servings = if raw.is_finite() {
            (raw.round() as i64).clamp(1, 20)
        } else {
            1
        };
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
    Ok(merged)
}

fn validate_dishes(conn: &Connection, ids: &[i64]) -> Result<(), ApiError> {
    for id in ids {
        let row: Option<(String, i64)> = conn
            .query_row("SELECT name, active FROM dishes WHERE id = ?", [id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?;
        match row {
            None => return Err(ApiError::bad_request(format!("菜品 #{id} 不存在"))),
            Some((name, active)) if active != 1 => {
                return Err(ApiError::bad_request(format!("「{name}」已下架")))
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn replace(conn: &mut Connection, input: &Input) -> Result<(Value, bool), ApiError> {
    if !orders::is_valid_iso_date(&input.meal_date) {
        return Err(ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"));
    }
    if !orders::MEAL_TYPES.contains(&input.meal_type.as_str()) {
        return Err(ApiError::bad_request(format!(
            "餐次只能是 {}",
            orders::MEAL_TYPES.join(" / ")
        )));
    }
    let today = orders::today_string();
    if input.meal_date < today {
        return Err(ApiError::bad_request("不能给已经过去的日期排家庭菜单"));
    }
    let cutoff = orders::cutoff_for(conn, &input.meal_type);
    if input.meal_date == today && !input.late && orders::now_hhmm() > cutoff {
        return Err(ApiError::conflict(
            "CUTOFF_PASSED",
            format!(
                "{}已过截单时间（{}），是否仍然提交？",
                orders::meal_label(&input.meal_type),
                cutoff
            ),
            json!({"cutoff": cutoff, "mealType": input.meal_type}),
        ));
    }

    let headcount = normalize_headcount(conn, input.headcount);
    let note = input
        .note
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string);
    let merged = normalize_items(&input.items)?;
    let ids: Vec<i64> = merged.iter().map(|(id, _, _)| *id).collect();
    validate_dishes(conn, &ids)?;

    let existing = find_menu(conn, &input.meal_date, &input.meal_type)?;
    if let Some(existing) = &existing {
        if existing.status != "pending" {
            return Err(ApiError::conflict(
                "HOUSEHOLD_MENU_LOCKED",
                "这份家庭菜单已经开始做或已完成，不能再改写",
                Value::Null,
            ));
        }
        if let Some(expected) = input.expected_updated_at.as_deref() {
            if expected != existing.updated_at {
                return Err(ApiError::conflict(
                    "HOUSEHOLD_MENU_CHANGED",
                    "这份家庭菜单刚被别的设备改过，请刷新后再编辑",
                    json!({"updatedAt": existing.updated_at}),
                ));
            }
        }
    }

    let snapshots = orders::build_snapshots(conn, &ids)?;
    let order_id = {
        let tx = conn.transaction()?;
        let id = match &existing {
            Some(current) => {
                tx.execute(
                    "UPDATE orders SET headcount = ?, note = ?, updated_at = datetime('now','localtime') WHERE id = ?",
                    params![headcount, note, current.id],
                )?;
                tx.execute("DELETE FROM order_items WHERE order_id = ?", [current.id])?;
                current.id
            }
            None => {
                tx.execute(
                    "INSERT INTO orders (member_id, meal_date, meal_type, status, note, headcount, client_token)
                     VALUES (NULL, ?, ?, 'pending', ?, ?, NULL)",
                    params![input.meal_date, input.meal_type, note, headcount],
                )?;
                tx.last_insert_rowid()
            }
        };
        for (dish_id, servings, item_note) in &merged {
            if let Some(snap) = snapshots.iter().find(|s| s.id == *dish_id) {
                tx.execute(
                    "INSERT INTO order_items
                       (order_id, dish_id, servings, note, dish_name, dish_emoji, dish_category,
                        dish_spicy, dish_tags, kcal_per_serving, bom)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        id,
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
        if let Err(e) = tx.commit() {
            let text = e.to_string().to_lowercase();
            if text.contains("unique constraint failed") {
                return Err(ApiError::conflict(
                    "HOUSEHOLD_SLOT_TAKEN",
                    "这一餐已经有家庭菜单了，请刷新后再改",
                    Value::Null,
                ));
            }
            return Err(ApiError::from(e));
        }
        id
    };

    let order = orders::get_order(conn, order_id)?
        .ok_or_else(|| ApiError::not_found("家庭菜单创建异常"))?;
    Ok((order, existing.is_none()))
}

/// 多日批量提交后的摘要推送文案；没有未来餐次时不发（对应 notifyHouseholdSummary）
pub fn summary_message(groups: &Value) -> Option<(String, String)> {
    let list = groups.as_array()?;
    let today = orders::today_string();
    let future: Vec<(&str, &str, i64, i64)> = list
        .iter()
        .filter_map(|raw| {
            let group = raw.as_object()?;
            let date = group.get("mealDate").and_then(|v| v.as_str())?;
            let meal = group.get("mealType").and_then(|v| v.as_str())?;
            let dish_count = group
                .get("dishCount")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .floor()
                .max(0.0) as i64;
            let servings = group
                .get("servings")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .floor()
                .max(0.0) as i64;
            (date > today.as_str()).then_some((date, meal, dish_count, servings))
        })
        .collect();
    if future.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = future
        .iter()
        .take(10)
        .map(|(date, meal, dish_count, servings)| {
            format!(
                "{date} {}：{dish_count} 道 / {servings} 份",
                orders::meal_label(meal)
            )
        })
        .collect();
    if future.len() > 10 {
        lines.push(format!("…还有 {} 餐", future.len() - 10));
    }
    Some((
        format!("🗓 未来 {} 餐已排好", future.len()),
        lines.join("\n"),
    ))
}

pub fn notify_summary(groups: &Value) -> Result<Value, ApiError> {
    let Some(list) = groups.as_array() else {
        return Err(ApiError::bad_request("缺少 groups"));
    };
    for raw in list {
        let Some(group) = raw.as_object() else {
            return Err(ApiError::bad_request("groups 里的日期不合法"));
        };
        let date = group.get("mealDate").and_then(|v| v.as_str()).unwrap_or("");
        if !orders::is_valid_iso_date(date) {
            return Err(ApiError::bad_request("groups 里的日期不合法"));
        }
        let meal = group.get("mealType").and_then(|v| v.as_str()).unwrap_or("");
        if !orders::MEAL_TYPES.contains(&meal) {
            return Err(ApiError::bad_request("groups 里的餐次不合法"));
        }
    }
    // 推送未接（B1.4）；接口语义只要求 200 {ok:true}
    let mut out = Map::new();
    out.insert("ok".into(), Value::Bool(true));
    Ok(Value::Object(out))
}
