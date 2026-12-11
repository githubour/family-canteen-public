//! 新菜建议与菜品反馈：CRUD + SSE 广播。对应 dishRequestsService / dishFeedbackService。

use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde_json::{Map, Value};

use crate::errors::ApiError;

const FEEDBACK_SELECT: &str = "SELECT f.id, f.dish_id, f.content, f.member_id, f.created_at,
       m.name AS member_name, m.avatar AS member_avatar, m.color AS member_color
  FROM dish_feedback f LEFT JOIN members m ON m.id = f.member_id";

const REQUEST_SELECT: &str = "SELECT r.id, r.name, r.note, r.member_id, r.created_at,
       m.name AS member_name, m.avatar AS member_avatar, m.color AS member_color
  FROM dish_requests r LEFT JOIN members m ON m.id = r.member_id";

fn member_ref(
    member_id: Option<i64>,
    name: Option<String>,
    avatar: Option<String>,
    color: Option<String>,
) -> Value {
    match member_id {
        None => Value::Null,
        Some(id) => {
            let mut m = Map::new();
            m.insert("id".into(), Value::from(id));
            m.insert(
                "name".into(),
                Value::String(name.unwrap_or_else(|| "已移除的家人".into())),
            );
            m.insert(
                "avatar".into(),
                Value::String(avatar.unwrap_or_else(|| "🙂".into())),
            );
            m.insert(
                "color".into(),
                Value::String(color.unwrap_or_else(|| "#FF6B35".into())),
            );
            Value::Object(m)
        }
    }
}

fn resolve_member_id(conn: &Connection, raw: Option<&Value>) -> Option<i64> {
    let wanted = match raw {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse::<f64>().ok(),
        _ => None,
    };
    match wanted {
        Some(v) if v.is_finite() && v > 0.0 => conn
            .query_row("SELECT id FROM members WHERE id = ?", [v as i64], |r| {
                r.get::<_, i64>(0)
            })
            .ok(),
        _ => None,
    }
}

fn truncated(value: Option<&Value>, max: usize) -> String {
    value
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .unwrap_or_default()
        .trim()
        .chars()
        .take(max)
        .collect()
}

fn request_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: i64 = row.get(0)?;
    let name: String = row.get(1)?;
    let note: Option<String> = row.get(2)?;
    let member_id: Option<i64> = row.get(3)?;
    let created_at: String = row.get(4)?;
    let member_name: Option<String> = row.get(5)?;
    let member_avatar: Option<String> = row.get(6)?;
    let member_color: Option<String> = row.get(7)?;
    let mut m = Map::new();
    m.insert("id".into(), Value::from(id));
    m.insert("name".into(), Value::String(name));
    m.insert(
        "note".into(),
        note.map(Value::String).unwrap_or(Value::Null),
    );
    m.insert(
        "member_id".into(),
        member_id.map(Value::from).unwrap_or(Value::Null),
    );
    m.insert(
        "member".into(),
        member_ref(member_id, member_name, member_avatar, member_color),
    );
    m.insert("created_at".into(), Value::String(created_at));
    Ok(Value::Object(m))
}

fn feedback_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let id: i64 = row.get(0)?;
    let dish_id: i64 = row.get(1)?;
    let content: String = row.get(2)?;
    let member_id: Option<i64> = row.get(3)?;
    let created_at: String = row.get(4)?;
    let member_name: Option<String> = row.get(5)?;
    let member_avatar: Option<String> = row.get(6)?;
    let member_color: Option<String> = row.get(7)?;
    let mut m = Map::new();
    m.insert("id".into(), Value::from(id));
    m.insert("dish_id".into(), Value::from(dish_id));
    m.insert("content".into(), Value::String(content));
    m.insert(
        "member_id".into(),
        member_id.map(Value::from).unwrap_or(Value::Null),
    );
    m.insert(
        "member".into(),
        member_ref(member_id, member_name, member_avatar, member_color),
    );
    m.insert("created_at".into(), Value::String(created_at));
    Ok(Value::Object(m))
}

pub fn list_requests(conn: &Connection) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(&format!(
        "{REQUEST_SELECT} ORDER BY r.created_at DESC, r.id DESC"
    ))?;
    let rows = stmt.query_map([], request_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn create_request(conn: &Connection, body: &Value) -> Result<Value, ApiError> {
    let input = body.as_object();
    let name = truncated(input.and_then(|o| o.get("name")), 24);
    if name.is_empty() {
        return Err(ApiError::bad_request("请填写想吃的菜名"));
    }
    let dish: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, active FROM dishes WHERE name = ?",
            [&name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((_, active)) = dish {
        let message = if active == 1 {
            format!("菜单里已经有「{name}」了，直接搜它就能点")
        } else {
            format!("菜单里有一道「{name}」（当前已下架），让大厨在设置里恢复就行")
        };
        return Err(ApiError::conflict("DISH_EXISTS", message, Value::Null));
    }
    let duplicated: Option<i64> = conn
        .query_row(
            "SELECT id FROM dish_requests WHERE name = ?",
            [&name],
            |r| r.get(0),
        )
        .optional()?;
    if duplicated.is_some() {
        return Err(ApiError::conflict(
            "REQUEST_EXISTS",
            format!("「{name}」已经提过了，等统一加入菜单"),
            Value::Null,
        ));
    }
    let note_raw = input.and_then(|o| o.get("note"));
    let note = match note_raw {
        None | Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        _ => Some(truncated(note_raw, 60)),
    };
    let member_id = resolve_member_id(conn, input.and_then(|o| o.get("memberId")));
    conn.execute(
        "INSERT INTO dish_requests (name, note, member_id) VALUES (?, ?, ?)",
        params![name, note, member_id],
    )?;
    let id = conn.last_insert_rowid();
    let mut stmt = conn.prepare(&format!("{REQUEST_SELECT} WHERE r.id = ?"))?;
    let value = stmt.query_row([id], request_row)?;
    Ok(value)
}

pub fn clear_requests(conn: &Connection) -> Result<i64, ApiError> {
    let removed = conn.execute("DELETE FROM dish_requests", [])?;
    Ok(removed as i64)
}

pub fn delete_request(conn: &Connection, id: i64) -> Result<(), ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dish_requests WHERE id = ?", [id], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("这条新菜建议不存在"));
    }
    conn.execute("DELETE FROM dish_requests WHERE id = ?", [id])?;
    Ok(())
}

pub fn list_feedback_groups(conn: &Connection) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.dish_id, f.content, f.member_id, f.created_at,
                d.name AS dish_name, d.emoji AS dish_emoji,
                m.name AS member_name, m.avatar AS member_avatar, m.color AS member_color
           FROM dish_feedback f JOIN dishes d ON d.id = f.dish_id
           LEFT JOIN members m ON m.id = f.member_id
          ORDER BY f.dish_id ASC, f.created_at ASC, f.id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            feedback_row(row)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
        ))
    })?;
    let mut groups: Vec<(i64, String, String, Vec<Value>)> = Vec::new();
    for row in rows {
        let (feedback, dish_id, dish_name, dish_emoji) = row?;
        match groups.iter_mut().find(|(id, _, _, _)| *id == dish_id) {
            Some(group) => group.3.push(feedback),
            None => groups.push((dish_id, dish_name, dish_emoji, vec![feedback])),
        }
    }
    Ok(groups
        .into_iter()
        .map(|(dish_id, dish_name, dish_emoji, feedbacks)| {
            let mut m = Map::new();
            m.insert("dish_id".into(), Value::from(dish_id));
            m.insert("dish_name".into(), Value::String(dish_name));
            m.insert("dish_emoji".into(), Value::String(dish_emoji));
            m.insert("feedbacks".into(), Value::Array(feedbacks));
            Value::Object(m)
        })
        .collect())
}

pub fn list_dish_feedbacks(conn: &Connection, dish_id: i64) -> Result<Vec<Value>, ApiError> {
    let mut stmt = conn.prepare(&format!(
        "{FEEDBACK_SELECT} WHERE f.dish_id = ? ORDER BY f.created_at ASC, f.id ASC"
    ))?;
    let rows = stmt.query_map([dish_id], feedback_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn create_dish_feedback(
    conn: &Connection,
    dish_id: i64,
    body: &Value,
) -> Result<Value, ApiError> {
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [dish_id], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("这道菜不存在"));
    }
    let input = body.as_object();
    let content = truncated(input.and_then(|o| o.get("content")), 500);
    if content.is_empty() {
        return Err(ApiError::bad_request("请填写反馈内容"));
    }
    let member_id = resolve_member_id(conn, input.and_then(|o| o.get("memberId")));
    conn.execute(
        "INSERT INTO dish_feedback (dish_id, content, member_id) VALUES (?, ?, ?)",
        params![dish_id, content, member_id],
    )?;
    let id = conn.last_insert_rowid();
    let mut stmt = conn.prepare(&format!("{FEEDBACK_SELECT} WHERE f.id = ?"))?;
    Ok(stmt.query_row([id], feedback_row)?)
}

pub fn remove_dish_feedbacks(conn: &Connection, ids: &[i64]) -> Result<(i64, Vec<i64>), ApiError> {
    let params: Vec<SqlValue> = ids.iter().map(|id| SqlValue::Integer(*id)).collect();
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut touched: Vec<i64> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT dish_id FROM dish_feedback WHERE id IN ({placeholders})"
        ))?;
        let rows = stmt.query_map(params_from_iter(params.iter()), |r| r.get::<_, i64>(0))?;
        for row in rows {
            touched.push(row?);
        }
    }
    let removed = conn.execute(
        &format!("DELETE FROM dish_feedback WHERE id IN ({placeholders})"),
        params_from_iter(params.iter()),
    )?;
    Ok((removed as i64, touched))
}

pub fn delete_dish_feedback(
    conn: &Connection,
    dish_id: i64,
    feedback_id: i64,
) -> Result<(), ApiError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM dish_feedback WHERE id = ? AND dish_id = ?",
            params![feedback_id, dish_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::not_found("这条反馈不存在"));
    }
    conn.execute("DELETE FROM dish_feedback WHERE id = ?", [feedback_id])?;
    Ok(())
}
