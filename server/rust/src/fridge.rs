//! 冰箱库存写路径：登记 / 撤掉 / 清空 / 批量，对齐 server/src/services/fridgeStockService.ts。
//! 校验与事务语义照抄；SSE 广播留到 B1.4。

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::db;
use crate::errors::ApiError;

pub fn add(conn: &Connection, ingredient_id: i64) -> Result<Value, ApiError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM ingredients WHERE id = ?",
            [ingredient_id],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(ApiError::bad_request("食材不存在，刷新后再试"));
    }
    conn.execute(
        "INSERT OR IGNORE INTO fridge_stock (ingredient_id) VALUES (?)",
        [ingredient_id],
    )?;
    db::list_fridge_stock(conn).map_err(ApiError::from)
}

pub fn remove(conn: &Connection, ingredient_id: i64) -> Result<Value, ApiError> {
    conn.execute(
        "DELETE FROM fridge_stock WHERE ingredient_id = ?",
        [ingredient_id],
    )?;
    db::list_fridge_stock(conn).map_err(ApiError::from)
}

pub fn clear(conn: &Connection) -> Result<Value, ApiError> {
    conn.execute("DELETE FROM fridge_stock", [])?;
    db::list_fridge_stock(conn).map_err(ApiError::from)
}

/// 非正整数剔除、去重、上限 100（与路由里的 readIdList 同口径）
pub fn read_id_list(value: Option<&Value>) -> Vec<i64> {
    let mut out: Vec<i64> = Vec::new();
    if let Some(Value::Array(items)) = value {
        for item in items {
            let id = match item {
                Value::Number(n) => n.as_f64().map(|f| f as i64),
                Value::String(s) => s.parse::<f64>().ok().map(|f| f as i64),
                _ => None,
            };
            if let Some(id) = id {
                if id > 0 && !out.contains(&id) {
                    out.push(id);
                    if out.len() >= 100 {
                        break;
                    }
                }
            }
        }
    }
    out
}

pub fn batch(conn: &mut Connection, add: Vec<i64>, remove: Vec<i64>) -> Result<Value, ApiError> {
    if add.is_empty() && remove.is_empty() {
        return Err(ApiError::bad_request("没有要改的食材"));
    }
    let mut wanted: Vec<i64> = add.iter().chain(remove.iter()).copied().collect();
    wanted.sort_unstable();
    wanted.dedup();
    let placeholders = wanted.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let known: Vec<i64> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT id FROM ingredients WHERE id IN ({placeholders})"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(wanted.iter()), |r| {
            r.get::<_, i64>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        out
    };
    let missing = wanted.iter().filter(|id| !known.contains(id)).count();
    if missing > 0 {
        return Err(ApiError::bad_request(format!(
            "有 {missing} 样食材已经不在食材库里了，刷新后再试"
        )));
    }

    // 顺序有意为之：先删后插（同一 id 同时在 add/remove 时最终「有」）
    let tx = conn.transaction()?;
    for id in &remove {
        tx.execute("DELETE FROM fridge_stock WHERE ingredient_id = ?", [id])?;
    }
    for id in &add {
        tx.execute(
            "INSERT OR IGNORE INTO fridge_stock (ingredient_id) VALUES (?)",
            [id],
        )?;
    }
    tx.commit()?;
    db::list_fridge_stock(conn).map_err(ApiError::from)
}
