//! 用餐考勤：dayAttendance 纯读推导，lockAttendanceHistory 在改规则前把历史固化。
//! 对应 server/src/services/attendanceService.ts。

use chrono::{Datelike, Local, NaiveDate};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};

use crate::orders::MEAL_TYPES;

pub const DEFAULT_AWAY: [(&str, &str); 3] =
    [("breakfast", ""), ("lunch", "1,2,3,4,5"), ("dinner", "")];

pub fn read_setting(conn: &Connection, key: &str, fallback: &str) -> String {
    conn.query_row("SELECT value FROM settings WHERE key = ?", [key], |r| {
        r.get::<_, String>(0)
    })
    .optional()
    .ok()
    .flatten()
    .unwrap_or_else(|| fallback.to_string())
}

fn away_key(meal: &str) -> String {
    format!("away.{meal}")
}

fn default_away(meal: &str) -> &'static str {
    DEFAULT_AWAY
        .iter()
        .find(|(m, _)| *m == meal)
        .map(|(_, v)| *v)
        .unwrap_or("")
}

fn weekday_of(date: &str) -> Option<u32> {
    NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .ok()
        .map(|d| d.weekday().num_days_from_sunday())
}

fn read_away_weekdays(conn: &Connection, meal: &str) -> Vec<u32> {
    let raw = read_setting(conn, &away_key(meal), default_away(meal));
    raw.split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .filter_map(|p| p.parse::<u32>().ok())
        .filter(|v| *v <= 6)
        .collect()
}

pub fn write_setting(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub fn delete_setting(conn: &Connection, key: &str) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM settings WHERE key = ?", [key])?;
    Ok(())
}

fn away_rules(conn: &Connection) -> Vec<Vec<u32>> {
    MEAL_TYPES
        .iter()
        .map(|m| read_away_weekdays(conn, m))
        .collect()
}

/// 某天三餐的判定（纯读）：订单 > 已落库判定 > 星期规则 > 默认在家
#[allow(dead_code)] // /api/nutrition、/api/analytics 使用（下一批）
pub fn day_attendance(conn: &Connection, date: &str) -> rusqlite::Result<Vec<Value>> {
    let mut rows_book: Vec<(String, i64, i64, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT meal_type, at_home, locked, source FROM meal_attendance WHERE meal_date = ?",
        )?;
        let rows = stmt.query_map([date], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            rows_book.push(row?);
        }
    }
    let mut counts: Vec<(String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT meal_type, COUNT(*) AS c FROM orders
              WHERE meal_date = ? AND status != 'cancelled' GROUP BY meal_type",
        )?;
        let rows = stmt.query_map([date], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            counts.push(row?);
        }
    }
    let rules = away_rules(conn);
    let weekday = weekday_of(date);

    let mut out = Vec::new();
    for (idx, meal) in MEAL_TYPES.iter().enumerate() {
        let order_count = counts
            .iter()
            .find(|(m, _)| m == meal)
            .map(|(_, c)| *c)
            .unwrap_or(0);
        let mut m = Map::new();
        m.insert("meal_type".into(), Value::String(meal.to_string()));
        if order_count > 0 {
            m.insert("at_home".into(), Value::Bool(true));
            m.insert("source".into(), Value::String("orders".into()));
            m.insert("order_count".into(), Value::from(order_count));
            m.insert("locked".into(), Value::Bool(false));
            out.push(Value::Object(m));
            continue;
        }
        if let Some((_, at_home, locked, source)) =
            rows_book.iter().find(|(mt, _, _, _)| mt == meal)
        {
            m.insert("at_home".into(), Value::Bool(*at_home == 1));
            m.insert("source".into(), Value::String(source.clone()));
            m.insert("order_count".into(), Value::from(0));
            m.insert("locked".into(), Value::Bool(*locked == 1));
            out.push(Value::Object(m));
            continue;
        }
        let away = weekday.map(|w| rules[idx].contains(&w)).unwrap_or(false);
        m.insert("at_home".into(), Value::Bool(!away));
        m.insert(
            "source".into(),
            Value::String(if away {
                "rule".into()
            } else {
                "default".into()
            }),
        );
        m.insert("order_count".into(), Value::from(0));
        m.insert("locked".into(), Value::Bool(false));
        out.push(Value::Object(m));
    }
    Ok(out)
}

/// 区间内每天「在家吃」的餐次数（趋势图用）。纯读，不写库。
pub fn home_meal_count_by_date(
    conn: &Connection,
    from: &str,
    to: &str,
) -> Result<Vec<(String, i64)>, rusqlite::Error> {
    let mut overrides: Vec<(String, bool)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT meal_date, meal_type, at_home FROM meal_attendance WHERE meal_date BETWEEN ? AND ?",
        )?;
        let rows = stmt.query_map(params![from, to], |r| {
            Ok((
                format!("{}|{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                r.get::<_, i64>(2)? == 1,
            ))
        })?;
        for row in rows {
            overrides.push(row?);
        }
    }
    let mut order_counts: Vec<(String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT meal_date, meal_type, COUNT(*) AS c FROM orders
              WHERE meal_date BETWEEN ? AND ? AND status != 'cancelled'
              GROUP BY meal_date, meal_type",
        )?;
        let rows = stmt.query_map(params![from, to], |r| {
            Ok((
                format!("{}|{}", r.get::<_, String>(0)?, r.get::<_, String>(1)?),
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            order_counts.push(row?);
        }
    }
    let rules = away_rules(conn);
    let mut out: Vec<(String, i64)> = Vec::new();
    let mut cursor = from.to_string();
    while cursor.as_str() <= to {
        let weekday = weekday_of(&cursor);
        let mut home = 0;
        for (idx, meal) in MEAL_TYPES.iter().enumerate() {
            let key = format!("{cursor}|{meal}");
            if order_counts.iter().any(|(k, c)| k == &key && *c > 0) {
                home += 1;
                continue;
            }
            if let Some((_, at_home)) = overrides.iter().find(|(k, _)| k == &key) {
                if *at_home {
                    home += 1;
                }
                continue;
            }
            let away = weekday.map(|w| rules[idx].contains(&w)).unwrap_or(false);
            if !away {
                home += 1;
            }
        }
        out.push((cursor.clone(), home));
        match add_days(&cursor, 1) {
            Some(next) => cursor = next,
            None => break,
        }
    }
    Ok(out)
}

fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

fn add_days(date: &str, days: i64) -> Option<String> {
    parse_date(date)
        .and_then(|d| d.checked_add_signed(chrono::Duration::days(days)))
        .map(|d| d.format("%Y-%m-%d").to_string())
}

fn collect_keys(
    conn: &Connection,
    sql: &str,
    from: &str,
    to: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![from, to], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn lock_range(conn: &Connection, from: &str, to: &str) -> Result<i64, rusqlite::Error> {
    let yesterday = add_days(&Local::now().format("%Y-%m-%d").to_string(), -1).unwrap_or_default();
    let effective_to = if to < yesterday.as_str() {
        to
    } else {
        yesterday.as_str()
    };
    if from.is_empty() || from > effective_to {
        return Ok(0);
    }

    let existing = collect_keys(
        conn,
        "SELECT meal_date || '|' || meal_type FROM meal_attendance WHERE meal_date BETWEEN ? AND ?",
        from,
        effective_to,
    )?;
    let ordered = collect_keys(
        conn,
        "SELECT meal_date || '|' || meal_type FROM orders
          WHERE meal_date BETWEEN ? AND ? AND status != 'cancelled'
          GROUP BY meal_date, meal_type",
        from,
        effective_to,
    )?;

    let rules = away_rules(conn);
    let mut pending: Vec<(String, &str, bool, &str)> = Vec::new();
    let mut cursor = from.to_string();
    while cursor.as_str() <= effective_to {
        let weekday = weekday_of(&cursor);
        for (idx, meal) in MEAL_TYPES.iter().enumerate() {
            let key = format!("{cursor}|{meal}");
            if existing.iter().any(|k| k == &key) || ordered.iter().any(|k| k == &key) {
                continue;
            }
            let away = weekday.map(|w| rules[idx].contains(&w)).unwrap_or(false);
            pending.push((
                cursor.clone(),
                meal,
                !away,
                if away { "rule" } else { "default" },
            ));
        }
        match add_days(&cursor, 1) {
            Some(next) => cursor = next,
            None => break,
        }
    }
    if pending.is_empty() {
        return Ok(0);
    }
    for (date, meal, at_home, source) in &pending {
        conn.execute(
            "INSERT INTO meal_attendance (meal_date, meal_type, at_home, source, locked, updated_at)
             VALUES (?, ?, ?, ?, 1, datetime('now','localtime'))
             ON CONFLICT(meal_date, meal_type) DO NOTHING",
            params![date, meal, if *at_home { 1 } else { 0 }, source],
        )?;
    }
    Ok(pending.len() as i64)
}

fn earliest_attendance_date(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT MIN(d) AS d FROM (
           SELECT MIN(meal_date) AS d FROM orders
           UNION ALL
           SELECT MIN(meal_date) AS d FROM meal_attendance
         )",
        [],
        |r| r.get::<_, Option<String>>(0),
    )
}

/// 改动 away.* 规则之前必须先调用：把今天之前未落库的判定按当前规则固化（幂等）
pub fn lock_attendance_history(conn: &Connection) -> Result<i64, rusqlite::Error> {
    let from = match earliest_attendance_date(conn)? {
        Some(d) if !d.is_empty() => d,
        _ => return Ok(0),
    };
    let yesterday = add_days(&Local::now().format("%Y-%m-%d").to_string(), -1).unwrap_or_default();
    lock_range(conn, &from, &yesterday)
}
