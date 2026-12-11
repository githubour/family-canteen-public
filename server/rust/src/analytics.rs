//! 汇总页：区间订单流水、菜品排行、成员画像、做菜统计与每日趋势。
//! 对应 server/src/services/analyticsService.ts。

use std::collections::BTreeMap;

use rusqlite::{params, Connection};
use serde_json::{Map, Number, Value};

use crate::attendance;
use crate::errors::ApiError;
use crate::nutrition;
use crate::orders::{add_days_public, today_string};

fn round(value: f64, digits: i32) -> f64 {
    let base = 10f64.powi(digits);
    ((value + f64::EPSILON) * base).round() / base
}

fn num(v: f64) -> Value {
    Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn js_num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9e15 {
        Value::Number(Number::from(v as i64))
    } else {
        num(v)
    }
}

const RANGE_CONDITION: &str = "o.status != 'cancelled' AND o.meal_date BETWEEN ? AND ?";

fn count_one(conn: &Connection, sql: &str, from: &str, to: &str) -> rusqlite::Result<i64> {
    conn.query_row(sql, params![from, to], |r| r.get::<_, i64>(0))
}

/// 份数降序、名称升序取第一名（与 Node 的 ORDER BY count DESC, name 同序）
fn pick_top(counts: &[(String, i64)]) -> Option<String> {
    let mut best: Option<(String, i64)> = None;
    for (name, count) in counts {
        best = match best {
            None => Some((name.clone(), *count)),
            Some((bname, bcount)) => {
                if *count > bcount || (*count == bcount && name < &bname) {
                    Some((name.clone(), *count))
                } else {
                    Some((bname, bcount))
                }
            }
        };
    }
    best.map(|(name, _)| name)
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

pub fn build_overview(conn: &Connection, range_days: f64) -> Result<Value, ApiError> {
    let days = (range_days.round() as i64).clamp(1, 60);
    let date_to = today_string();
    let date_from = add_days_public(&date_to, -(days - 1)).unwrap_or_else(|| date_to.clone());

    let order_count = count_one(
        conn,
        &format!("SELECT COUNT(*) FROM orders o WHERE {RANGE_CONDITION}"),
        &date_from,
        &date_to,
    )?;
    let item_count = count_one(
        conn,
        &format!("SELECT COUNT(*) FROM order_items oi JOIN orders o ON o.id = oi.order_id WHERE {RANGE_CONDITION}"),
        &date_from,
        &date_to,
    )?;
    let serving_count: f64 = conn.query_row(
        &format!(
            "SELECT COALESCE(SUM(oi.servings), 0) FROM order_items oi JOIN orders o ON o.id = oi.order_id WHERE {RANGE_CONDITION}"
        ),
        params![date_from, date_to],
        |r| r.get(0),
    )?;
    let slot_count = count_one(
        conn,
        &format!("SELECT COUNT(DISTINCT o.meal_date || '|' || o.meal_type) FROM orders o WHERE {RANGE_CONDITION}"),
        &date_from,
        &date_to,
    )?;
    let member_count: i64 = conn.query_row("SELECT COUNT(*) FROM members", [], |r| r.get(0))?;

    // 排行 / 分类：按订单行快照聚合
    let mut top_dishes: Vec<Value> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT MAX(oi.dish_id) AS dish_id, oi.dish_name AS name, oi.dish_emoji AS emoji,
                    SUM(oi.servings) AS count
               FROM order_items oi JOIN orders o ON o.id = oi.order_id
              WHERE {RANGE_CONDITION}
              GROUP BY oi.dish_name, oi.dish_emoji
              ORDER BY count DESC, oi.dish_name
              LIMIT 8"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (dish_id, name, emoji, count) = row?;
            let mut m = Map::new();
            m.insert(
                "dish_id".into(),
                dish_id.map(Value::from).unwrap_or(Value::Null),
            );
            m.insert("name".into(), Value::String(name));
            m.insert("emoji".into(), Value::String(emoji));
            m.insert("count".into(), Value::from(count));
            top_dishes.push(Value::Object(m));
        }
    }

    let mut category_distribution: Vec<Value> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT oi.dish_category AS category, SUM(oi.servings) AS count
               FROM order_items oi JOIN orders o ON o.id = oi.order_id
              WHERE {RANGE_CONDITION}
              GROUP BY oi.dish_category ORDER BY count DESC"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (category, count) = row?;
            let mut m = Map::new();
            m.insert("category".into(), Value::String(category));
            m.insert("count".into(), Value::from(count));
            category_distribution.push(Value::Object(m));
        }
    }

    // 成员 + 区间订单数
    let mut members: Vec<(i64, String, String, String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT m.id, m.name, m.avatar, m.color,
                    COUNT(DISTINCT CASE WHEN {RANGE_CONDITION} THEN o.id END) AS order_count
               FROM members m LEFT JOIN orders o ON o.member_id = m.id
              GROUP BY m.id ORDER BY m.sort_order, m.id"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            members.push(row?);
        }
    }

    // 画像：只按订单行快照
    let mut usage_rows: Vec<(i64, String, String, i64, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT o.member_id, oi.dish_name, oi.dish_category,
                    SUM(oi.servings) AS servings, SUM(oi.dish_spicy * oi.servings) AS spicy_weighted
               FROM order_items oi JOIN orders o ON o.id = oi.order_id
              WHERE {RANGE_CONDITION} AND o.member_id IS NOT NULL
              GROUP BY o.member_id, oi.dish_name, oi.dish_category"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            usage_rows.push(row?);
        }
    }
    let mut tag_rows: Vec<(i64, String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT o.member_id, oi.dish_tags, SUM(oi.servings) AS servings
               FROM order_items oi JOIN orders o ON o.id = oi.order_id
              WHERE {RANGE_CONDITION} AND o.member_id IS NOT NULL
              GROUP BY o.member_id, oi.dish_tags"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            tag_rows.push(row?);
        }
    }

    struct Agg {
        dish: Vec<(String, i64)>,
        category: Vec<(String, i64)>,
        servings: i64,
        spicy_weighted: i64,
        tags: Vec<(String, i64)>,
    }
    let mut by_member: BTreeMap<i64, Agg> = BTreeMap::new();
    for (member_id, dish_name, dish_category, servings, spicy) in &usage_rows {
        let entry = by_member.entry(*member_id).or_insert_with(|| Agg {
            dish: Vec::new(),
            category: Vec::new(),
            servings: 0,
            spicy_weighted: 0,
            tags: Vec::new(),
        });
        match entry.dish.iter_mut().find(|(n, _)| n == dish_name) {
            Some(v) => v.1 += servings,
            None => entry.dish.push((dish_name.clone(), *servings)),
        }
        match entry.category.iter_mut().find(|(c, _)| c == dish_category) {
            Some(v) => v.1 += servings,
            None => entry.category.push((dish_category.clone(), *servings)),
        }
        entry.servings += servings;
        entry.spicy_weighted += spicy;
    }
    for (member_id, tags, servings) in &tag_rows {
        let entry = by_member.entry(*member_id).or_insert_with(|| Agg {
            dish: Vec::new(),
            category: Vec::new(),
            servings: 0,
            spicy_weighted: 0,
            tags: Vec::new(),
        });
        for tag in parse_string_array(tags) {
            match entry.tags.iter_mut().find(|(t, _)| t == &tag) {
                Some(v) => v.1 += servings,
                None => entry.tags.push((tag, *servings)),
            }
        }
    }

    let mut member_profiles: Vec<Value> = Vec::new();
    for (id, name, avatar, color, order_count) in &members {
        let agg = by_member.get(id);
        let favorite = agg.and_then(|a| pick_top(&a.dish));
        let favorite_category = agg.and_then(|a| pick_top(&a.category));
        let avg_spicy = match agg {
            Some(a) if a.servings > 0 => round(a.spicy_weighted as f64 / a.servings as f64, 1),
            _ => 0.0,
        };
        let mut tags: Vec<(String, i64)> = agg.map(|a| a.tags.clone()).unwrap_or_default();
        tags.sort_by_key(|t| std::cmp::Reverse(t.1));
        let top_tags = tags.into_iter().take(3).map(|(t, _)| t).collect::<Vec<_>>();

        let mut m = Map::new();
        m.insert("member_id".into(), Value::from(*id));
        m.insert("name".into(), Value::String(name.clone()));
        m.insert("avatar".into(), Value::String(avatar.clone()));
        m.insert("color".into(), Value::String(color.clone()));
        m.insert("order_count".into(), Value::from(*order_count));
        m.insert(
            "favorite_dish".into(),
            favorite.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert(
            "favorite_category".into(),
            favorite_category.map(Value::String).unwrap_or(Value::Null),
        );
        m.insert("avg_spicy".into(), js_num(avg_spicy));
        m.insert(
            "top_tags".into(),
            Value::Array(top_tags.into_iter().map(Value::String).collect()),
        );
        member_profiles.push(Value::Object(m));
    }

    // 做菜统计
    let mut cook_stats: Vec<Value> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT cl.member_id, m.name, m.avatar, m.color,
                    COUNT(cl.id) AS cook_count,
                    COALESCE(SUM(cl.dishes), 0) AS dishes,
                    COALESCE(SUM(cl.servings), 0) AS servings,
                    COALESCE(SUM(cl.kcal), 0) AS kcal
               FROM cook_logs cl LEFT JOIN members m ON m.id = cl.member_id
              WHERE cl.meal_date BETWEEN ? AND ? AND cl.member_id IS NOT NULL
              GROUP BY cl.member_id ORDER BY servings DESC, cook_count DESC",
        )?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, f64>(7)?,
            ))
        })?;
        for row in rows {
            let (member_id, name, avatar, color, cook_count, dishes, servings, kcal) = row?;
            let mut m = Map::new();
            m.insert(
                "member_id".into(),
                member_id.map(Value::from).unwrap_or(Value::Null),
            );
            m.insert(
                "name".into(),
                Value::String(name.unwrap_or_else(|| "未记名".into())),
            );
            m.insert(
                "avatar".into(),
                Value::String(avatar.unwrap_or_else(|| "🍳".into())),
            );
            m.insert(
                "color".into(),
                Value::String(color.unwrap_or_else(|| "#9C948C".into())),
            );
            m.insert("cook_count".into(), Value::from(cook_count));
            m.insert("dishes".into(), Value::from(dishes));
            m.insert("servings".into(), Value::from(servings));
            m.insert("kcal".into(), js_num(round(kcal, 0)));
            cook_stats.push(Value::Object(m));
        }
    }

    let (cook_count, cook_dishes, cook_servings, cook_kcal): (i64, i64, i64, f64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(dishes), 0), COALESCE(SUM(servings), 0), COALESCE(SUM(kcal), 0)
           FROM cook_logs WHERE meal_date BETWEEN ? AND ?",
        params![date_from, date_to],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;

    // 趋势：区间一次取数，按日分组
    let mut headcount_by_date: Vec<(String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT o.meal_date, o.headcount FROM orders o WHERE {RANGE_CONDITION}"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (date, headcount) = row?;
            match headcount_by_date.iter_mut().find(|(d, _)| *d == date) {
                Some(entry) => entry.1 = entry.1.max(headcount),
                None => headcount_by_date.push((date, headcount)),
            }
        }
    }
    let mut items_by_date: Vec<(String, Vec<(i64, String)>)> = Vec::new();
    {
        let mut stmt = conn.prepare(&format!(
            "SELECT o.meal_date, oi.servings, oi.bom FROM order_items oi JOIN orders o ON o.id = oi.order_id WHERE {RANGE_CONDITION}"
        ))?;
        let rows = stmt.query_map(params![date_from, date_to], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (date, servings, bom) = row?;
            match items_by_date.iter_mut().find(|(d, _)| *d == date) {
                Some((_, list)) => list.push((servings, bom)),
                None => items_by_date.push((date, vec![(servings, bom)])),
            }
        }
    }
    let fallback_headcount = crate::orders::default_headcount(conn);
    let home_by_date =
        attendance::home_meal_count_by_date(conn, &date_from, &date_to).map_err(ApiError::from)?;

    let mut trend: Vec<Value> = Vec::new();
    let mut kcal_sum = 0.0;
    let mut kcal_days = 0i64;
    let mut home_total = 0i64;
    for index in (0..days).rev() {
        let date = add_days_public(&date_to, -index).unwrap_or_else(|| date_to.clone());
        let rows = items_by_date
            .iter()
            .find(|(d, _)| *d == date)
            .map(|(_, list)| list.clone())
            .unwrap_or_default();
        let headcount = headcount_by_date
            .iter()
            .find(|(d, _)| *d == date)
            .map(|(_, h)| *h)
            .unwrap_or(0);
        let divisor = if headcount > 0 {
            headcount
        } else {
            fallback_headcount
        };
        let kcal = round(nutrition::snapshot_kcal(&rows) / divisor as f64, 0);
        if !rows.is_empty() {
            kcal_sum += kcal;
            kcal_days += 1;
        }
        let home = home_by_date
            .iter()
            .find(|(d, _)| *d == date)
            .map(|(_, v)| *v)
            .unwrap_or(3);
        home_total += home;
        let mut m = Map::new();
        m.insert("date".into(), Value::String(date));
        m.insert("kcal".into(), js_num(kcal));
        m.insert("dishes".into(), Value::from(rows.len() as i64));
        m.insert("home_meals".into(), Value::from(home));
        trend.push(Value::Object(m));
    }

    let mut out = Map::new();
    out.insert("range_days".into(), Value::from(days));
    out.insert("order_count".into(), Value::from(order_count));
    out.insert("dish_count".into(), Value::from(item_count));
    out.insert("serving_count".into(), js_num(serving_count));
    out.insert("member_count".into(), Value::from(member_count));
    out.insert(
        "avg_dishes_per_meal".into(),
        js_num(if slot_count > 0 {
            round(item_count as f64 / slot_count as f64, 1)
        } else {
            0.0
        }),
    );
    out.insert(
        "avg_kcal_per_capita".into(),
        js_num(if kcal_days > 0 {
            round(kcal_sum / kcal_days as f64, 0)
        } else {
            0.0
        }),
    );
    out.insert("home_meal_count".into(), Value::from(home_total));
    out.insert(
        "away_meal_count".into(),
        Value::from((days * 3 - home_total).max(0)),
    );
    out.insert("top_dishes".into(), Value::Array(top_dishes));
    out.insert(
        "category_distribution".into(),
        Value::Array(category_distribution),
    );
    let mut totals = Map::new();
    totals.insert("cook_count".into(), Value::from(cook_count));
    totals.insert("dishes".into(), Value::from(cook_dishes));
    totals.insert("servings".into(), Value::from(cook_servings));
    totals.insert("kcal".into(), js_num(round(cook_kcal, 0)));
    out.insert("cook_totals".into(), Value::Object(totals));
    out.insert("cook_stats".into(), Value::Array(cook_stats));
    out.insert("member_profiles".into(), Value::Array(member_profiles));
    out.insert("trend".into(), Value::Array(trend));
    Ok(Value::Object(out))
}
