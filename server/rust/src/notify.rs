//! 手机推送：统一走 push-gateway（对应 notifyService.ts）。
//! 主流程同步落一条 pending 记录，HTTP 发送在后台任务里完成，失败不影响下单/顺延。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde_json::{Map, Value};

const DEFAULT_GATEWAY_URL: &str = "http://127.0.0.1:8655/notify";
const SOURCE: &str = "family-canteen";

pub struct Notification {
    pub title: String,
    pub body: String,
    pub order_id: Option<i64>,
    pub kind: Option<String>,
    pub level: &'static str,
}

fn read_setting(conn: &Connection, key: &str) -> String {
    conn.query_row("SELECT value FROM settings WHERE key = ?", [key], |r| {
        r.get::<_, String>(0)
    })
    .unwrap_or_default()
}

fn gateway_url() -> String {
    let raw = std::env::var("PUSH_GATEWAY_URL").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_GATEWAY_URL.to_string()
    } else {
        trimmed.to_string()
    }
}

fn dedupe_key(msg: &Notification) -> String {
    match msg.order_id {
        Some(id) if id != 0 => format!("{}:{}", id, msg.kind.as_deref().unwrap_or("event")),
        _ => {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            format!("manual:{nanos}")
        }
    }
}

fn payload(msg: &Notification) -> Value {
    let mut m = Map::new();
    m.insert("title".into(), Value::String(msg.title.clone()));
    m.insert("content".into(), Value::String(msg.body.clone()));
    m.insert("level".into(), Value::String(msg.level.to_string()));
    m.insert("source".into(), Value::String(SOURCE.into()));
    if let Some(key) = msg.order_id.filter(|id| *id != 0) {
        m.insert(
            "dedupe_key".into(),
            Value::String(format!(
                "{}:{}",
                key,
                msg.kind.as_deref().unwrap_or("event")
            )),
        );
    }
    Value::Object(m)
}

struct GatewayResult {
    ok: bool,
    short_code: Option<String>,
    error: Option<String>,
}

async fn post_to_gateway(body: &Value) -> GatewayResult {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(35))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return GatewayResult {
                ok: false,
                short_code: None,
                error: Some(format!("请求网关失败：{e}")),
            }
        }
    };
    let response = client
        .post(gateway_url())
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(body).unwrap_or_default())
        .send()
        .await;
    match response {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            if !(200..300).contains(&status) {
                return GatewayResult {
                    ok: false,
                    short_code: None,
                    error: Some(format!(
                        "HTTP {status} {}",
                        text.chars().take(200).collect::<String>()
                    )),
                };
            }
            if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
                return GatewayResult {
                    ok: false,
                    short_code: None,
                    error: Some(format!(
                        "网关返回未成功：{}",
                        text.chars().take(200).collect::<String>()
                    )),
                };
            }
            GatewayResult {
                ok: true,
                short_code: parsed
                    .get("shortCode")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                error: None,
            }
        }
        Err(e) => GatewayResult {
            ok: false,
            short_code: None,
            error: Some(format!("请求网关失败：{e}")),
        },
    }
}

fn finish_attempt(conn: &Connection, id: i64, result: &GatewayResult) {
    if result.ok {
        let _ = conn.execute(
            "UPDATE notify_outbox
                SET status = 'sent', channel = 'gateway', short_code = ?,
                    attempts = attempts + 1, last_error = NULL,
                    updated_at = datetime('now','localtime')
              WHERE id = ?",
            params![result.short_code, id],
        );
    } else {
        let _ = conn.execute(
            "UPDATE notify_outbox
                SET status = 'failed', channel = 'gateway', attempts = attempts + 1,
                    last_error = ?, updated_at = datetime('now','localtime')
              WHERE id = ?",
            params![result.error.as_deref().unwrap_or("未知错误"), id],
        );
    }
}

/// 触发通知：未开启或同键已处理则跳过。pending 行同步落库，HTTP 在后台完成。
pub fn trigger(conn: &Connection, db_path: PathBuf, msg: Notification) {
    if read_setting(conn, "notify.enabled").trim() != "true" {
        return;
    }
    let key = dedupe_key(&msg);
    let inserted = conn.execute(
        "INSERT OR IGNORE INTO notify_outbox (dedupe_key, order_id, kind, title, body)
         VALUES (?, ?, ?, ?, ?)",
        params![
            key,
            msg.order_id,
            msg.kind.as_deref().unwrap_or("event"),
            msg.title,
            msg.body
        ],
    );
    if inserted.unwrap_or(0) == 0 {
        return;
    }
    let id = conn.last_insert_rowid();
    let body = payload(&msg);
    tokio::spawn(async move {
        let result = post_to_gateway(&body).await;
        if let Ok(conn) = Connection::open(&db_path) {
            finish_attempt(&conn, id, &result);
        }
    });
}

/// 启动时处理上一次进程退出留下的 pending 行（发送任务只活在内存里）。
///
/// 能否安全重试取决于网关是否收到过 dedupe_key：
/// - 有 order_id 的订单类通知：payload 带 `订单号:事件`，网关按它去重，重发最多
///   被网关挡下，不会重复打扰，属于可安全重试；
/// - 无 order_id 的一次性事件（如家庭菜单汇总）：payload 没有 dedupe_key，无法
///   判断上次是否已经送达，自动重发可能重复，直接标 failed 留给设置页查看。
///
/// 当前所有订单类通知的 level 都是 info，重发按同一级别构造。
pub fn recover_pending(conn: &Connection, db_path: PathBuf) {
    let enabled = read_setting(conn, "notify.enabled").trim() == "true";
    let mut stmt = match conn.prepare(
        "SELECT id, dedupe_key, order_id, kind, title, body
           FROM notify_outbox
          WHERE status = 'pending'
          ORDER BY id",
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[notify] 重启恢复查询失败：{e}");
            return;
        }
    };
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    });
    let rows: Vec<_> = match rows {
        Ok(iter) => iter.filter_map(Result::ok).collect(),
        Err(e) => {
            eprintln!("[notify] 重启恢复读取失败：{e}");
            return;
        }
    };
    for (id, dedupe_key, order_id, kind, title, body) in rows {
        if !enabled {
            mark_interrupted(conn, id, "通知已关闭，重启后未重发");
            continue;
        }
        match order_id.filter(|oid| *oid != 0) {
            Some(oid) => {
                let mut m = Map::new();
                m.insert("title".into(), Value::String(title));
                m.insert("content".into(), Value::String(body));
                m.insert("level".into(), Value::String("info".into()));
                m.insert("source".into(), Value::String(SOURCE.into()));
                m.insert("dedupe_key".into(), Value::String(dedupe_key));
                let payload = Value::Object(m);
                let db_path = db_path.clone();
                tokio::spawn(async move {
                    let result = post_to_gateway(&payload).await;
                    if let Ok(conn) = Connection::open(&db_path) {
                        finish_attempt(&conn, id, &result);
                    }
                });
                println!("[notify] 重启恢复：重发订单 #{oid} 的 {kind} 通知（outbox #{id}）");
            }
            None => {
                mark_interrupted(conn, id, "进程重启导致发送中断，未确认送达，不自动重试");
                println!(
                    "[notify] 重启恢复：一次性事件 outbox #{id} 标记失败（无去重键，不自动重试）"
                );
            }
        }
    }
}

fn mark_interrupted(conn: &Connection, id: i64, reason: &str) {
    let _ = conn.execute(
        "UPDATE notify_outbox
            SET status = 'failed', last_error = ?, updated_at = datetime('now','localtime')
          WHERE id = ? AND status = 'pending'",
        params![reason, id],
    );
}

/// `order.items` → 推送正文（与 Node 的 map().join('\n') 同形）
pub fn items_body(order: &Value) -> String {
    order
        .get("items")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    format!(
                        "{} {} × {}",
                        item.get("emoji").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                        item.get("servings").and_then(|v| v.as_i64()).unwrap_or(0)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
