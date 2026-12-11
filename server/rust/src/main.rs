//! family-canteen（今日菜单）Rust 后端的首个垂直切片：
//! 只读接口 + SSE 连接保活 + 同一份前端产物/上传目录的静态托管。
//!
//! 与 Node 版共用同一个 SQLite 文件与 uploads 目录；写路径尚未迁移（见 README「本次切片范围」）。

mod ai;
mod ai_prompts;
mod analytics;
mod attendance;
mod bootstrap;
mod db;
mod dishes_write;
mod errors;
mod feedback;
mod fridge;
mod household;
mod notify;
mod nutrition;
mod orders;
mod purchase;
mod settings_extra;
mod synonyms;
mod voice;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, Method, StatusCode, Uri};
use axum::response::Response;
use axum::Router;
use chrono::Utc;
use rusqlite::Connection;
use serde_json::{Map, Value};

use errors::ApiError;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const HEARTBEAT: Duration = Duration::from_secs(25);

/// SSE 广播中心：一条长连接一个 mpsc，写入后向所有客户端推 event 帧
pub struct SseHub {
    pub tx: tokio::sync::broadcast::Sender<String>,
    pub clients: AtomicUsize,
}

impl SseHub {
    fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(256);
        Self {
            tx,
            clients: AtomicUsize::new(0),
        }
    }
}

/// AI 与语音共用的 20 次/分钟/来源固定窗口限流
struct RateLimiter {
    buckets: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// POST 才计数；超限返回带 Retry-After 的 429
    fn check(
        &self,
        key: &str,
        code: &'static str,
        message: impl Fn(i64) -> String,
    ) -> Result<(), Box<(ApiError, u16)>> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap();
        buckets.retain(|_, (started, _)| now.duration_since(*started) < Duration::from_secs(60));
        match buckets.get_mut(key) {
            Some((_, count)) if *count < 20 => {
                *count += 1;
                Ok(())
            }
            Some((started, _)) => {
                let retry = ((Duration::from_secs(60) - now.duration_since(*started)).as_secs() + 1)
                    .max(1) as i64;
                Err(Box::new((
                    ApiError {
                        status: 429,
                        code,
                        message: message(retry),
                        details: Value::Null,
                    },
                    retry as u16,
                )))
            }
            None => {
                buckets.insert(key.to_string(), (now, 1));
                Ok(())
            }
        }
    }
}

struct AppState {
    db: Mutex<Connection>,
    db_path: PathBuf,
    rate: RateLimiter,
    sse: Arc<SseHub>,
    web_dist: PathBuf,
    uploads: PathBuf,
    has_web: bool,
    started: Instant,
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// 仓库根：优先 MEALTIME_ROOT，其次当前目录含 data/ 时用它，最后回落到编译期路径
fn repo_root() -> PathBuf {
    if let Some(p) = env_path("MEALTIME_ROOT") {
        return p;
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("data").is_dir() {
            return cwd;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn json_response(status: u16, body: &Value) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

fn error_response(e: ApiError) -> Response {
    // 与 app.ts 一致：ApiError 原样带状态与业务码返回；真正未处理异常才在构造处转 INTERNAL
    json_response(e.status, &e.body())
}

async fn body_json(req: axum::extract::Request) -> Result<Value, ApiError> {
    let bytes = axum::body::to_bytes(req.into_body(), 1024 * 1024)
        .await
        .map_err(|_| ApiError::bad_request("请求内容太大了"))?;
    if bytes.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("请求体格式不正确"))
}

async fn body_json_limit(req: axum::extract::Request, limit: usize) -> Result<Value, ApiError> {
    let bytes = axum::body::to_bytes(req.into_body(), limit)
        .await
        .map_err(|_| ApiError::bad_request("请求内容太大了"))?;
    if bytes.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(&bytes).map_err(|_| ApiError::bad_request("请求体格式不正确"))
}

fn internal_error() -> Response {
    json_response(
        500,
        &serde_json::json!({"error": {"code": "INTERNAL", "message": "服务出了点问题，请稍后再试"}}),
    )
}

fn api_not_found() -> Response {
    json_response(
        404,
        &serde_json::json!({"error": {"code": "NOT_FOUND", "message": "接口不存在"}}),
    )
}

fn query_params(uri: &Uri) -> Vec<(String, String)> {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    None => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    let time = Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let mut build = Map::new();
    build.insert(
        "commit".into(),
        Value::String(env!("MEALTIME_COMMIT").to_string()),
    );
    build.insert(
        "builtAt".into(),
        Value::String(env!("MEALTIME_BUILT").to_string()),
    );
    build.insert("dirty".into(), Value::Bool(env!("MEALTIME_DIRTY") == "1"));
    let mut body = Map::new();
    body.insert("ok".into(), Value::Bool(true));
    body.insert("time".into(), Value::String(time));
    body.insert("web".into(), Value::Bool(state.has_web));
    body.insert(
        "node".into(),
        Value::String(format!("rust {}", env!("CARGO_PKG_VERSION"))),
    );
    body.insert("build".into(), Value::Object(build));
    json_response(200, &Value::Object(body))
}

async fn members(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match db::list_members(&conn) {
        Ok(list) => {
            let mut body = Map::new();
            body.insert("members".into(), list);
            json_response(200, &Value::Object(body))
        }
        Err(_) => internal_error(),
    }
}

async fn settings(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match db::read_settings(&conn) {
        Ok(map) => {
            let mut body = Map::new();
            body.insert("settings".into(), map);
            json_response(200, &Value::Object(body))
        }
        Err(_) => internal_error(),
    }
}

async fn fridge_stock(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match db::list_fridge_stock(&conn) {
        Ok(items) => {
            let mut body = Map::new();
            body.insert("items".into(), items);
            json_response(200, &Value::Object(body))
        }
        Err(_) => internal_error(),
    }
}

async fn dishes(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let filter = db::DishFilter {
        category: get("category"),
        q: get("q"),
        tag: get("tag"),
        max_minutes: get("maxMinutes").and_then(|v| v.parse::<i64>().ok()),
        spicy: get("spicy").and_then(|v| v.parse::<i64>().ok()),
        include_inactive: get("includeInactive").as_deref() == Some("1"),
    };
    let q = filter.q.clone();

    let conn = state.db.lock().unwrap();
    match db::list_dishes(&conn, &filter) {
        Ok((list, tags, inactive_total)) => {
            let total = list.as_array().map(|a| a.len()).unwrap_or(0);
            let search_terms = match q {
                Some(q) if !q.trim().is_empty() => Value::Array(
                    synonyms::expand_search_terms(&q)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                ),
                _ => Value::Array(Vec::new()),
            };
            let mut body = Map::new();
            body.insert("dishes".into(), list);
            body.insert("tags".into(), tags);
            body.insert("total".into(), Value::from(total));
            body.insert("inactive_total".into(), Value::from(inactive_total));
            body.insert("search_terms".into(), search_terms);
            body.insert(
                "substitute_groups".into(),
                Value::Array(
                    synonyms::SYNONYM_GROUPS
                        .iter()
                        .map(|group| {
                            Value::Array(
                                group.iter().map(|a| Value::String(a.to_string())).collect(),
                            )
                        })
                        .collect(),
                ),
            );
            json_response(200, &Value::Object(body))
        }
        Err(_) => internal_error(),
    }
}

async fn events(State(state): State<Arc<AppState>>) -> Response {
    let hub = state.sse.clone();
    let (tx, rx) = mpsc::channel::<Result<Vec<u8>, std::io::Error>>(64);
    let mut subscription = hub.tx.subscribe();
    // Node 的 clientCount() 在 addClient 之前取，所以报的是「除自己以外的在线数」
    let others = hub.clients.fetch_add(1, Ordering::SeqCst);
    let hello = format!(": connected\n\nevent: ping\ndata: {{\"clients\":{others}}}\n\n");
    tokio::spawn(async move {
        let _guard = ClientGuard(hub);
        if tx.send(Ok(hello.into_bytes())).await.is_err() {
            return;
        }
        let mut ticker = tokio::time::interval(HEARTBEAT);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    if tx.send(Ok(b": ping\n\n".to_vec())).await.is_err() {
                        break;
                    }
                }
                message = subscription.recv() => {
                    match message {
                        Ok(frame) => {
                            if tx.send(Ok(frame.into_bytes())).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache, no-transform")
        .header(header::CONNECTION, "keep-alive")
        .header("X-Accel-Buffering", "no")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

// ---------------------------------------------------------------- 订单写路径

async fn orders_list(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let conn = state.db.lock().unwrap();
    match orders::list_via_filter(&conn, &params) {
        Ok(list) => {
            let mut body = Map::new();
            body.insert("orders".into(), Value::Array(list));
            json_response(200, &Value::Object(body))
        }
        Err(e) => error_response(e),
    }
}

async fn orders_recent(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let limit = params
        .iter()
        .find(|(k, _)| k == "limit")
        .and_then(|(_, v)| v.parse::<f64>().ok())
        .map(|v| v.floor() as i64)
        .unwrap_or(5);
    let conn = state.db.lock().unwrap();
    match orders::recent_orders(&conn, limit) {
        Ok(list) => {
            let mut body = Map::new();
            body.insert("orders".into(), Value::Array(list));
            json_response(200, &Value::Object(body))
        }
        Err(e) => error_response(e),
    }
}

async fn orders_create(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let items = match body.get("items") {
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(|item| {
                let dish_id = item
                    .get("dishId")
                    .and_then(|v| v.as_f64())
                    .map(|v| v as i64)?;
                Some(orders::CreateItem {
                    dish_id,
                    servings: item.get("servings").and_then(|v| v.as_f64()),
                    note: item
                        .get("note")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                })
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let input = orders::CreateInput {
        member_id: body
            .get("memberId")
            .and_then(|v| v.as_f64())
            .map(|v| v as i64)
            .unwrap_or(0),
        meal_date: body
            .get("mealDate")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        meal_type: body
            .get("mealType")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        headcount: body.get("headcount").and_then(|v| v.as_f64()),
        note: body
            .get("note")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        late: body.get("late").and_then(|v| v.as_bool()).unwrap_or(false),
        client_token: body
            .get("clientToken")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        items,
    };
    let mut conn = state.db.lock().unwrap();
    match orders::create_order(&mut conn, &input) {
        Ok((order, created, member_name, member_avatar)) => {
            broadcast(
                &state,
                "order:created",
                &serde_json::json!({"order": order}),
            );
            if created {
                notify::trigger(
                    &conn,
                    state.db_path.clone(),
                    notify::Notification {
                        title: format!(
                            "{} {} 点了{}",
                            member_avatar,
                            member_name,
                            orders::meal_label(&input.meal_type)
                        ),
                        body: notify::items_body(&order),
                        order_id: order.get("id").and_then(|v| v.as_i64()),
                        kind: Some("created".into()),
                        level: "info",
                    },
                );
            }
            let mut out = Map::new();
            out.insert("order".into(), order);
            json_response(201, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn orders_status(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id: i64 = id.parse().unwrap_or(0);
    let status = body
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let chef = body
        .get("chefId")
        .and_then(|v| v.as_f64())
        .map(|v| v as i64);
    let mut conn = state.db.lock().unwrap();
    match orders::update_status(&mut conn, id, &status, chef) {
        Ok(order) => {
            broadcast(
                &state,
                "order:updated",
                &serde_json::json!({"order": order}),
            );
            if status == "cancelled" {
                let meal_date = order.get("meal_date").cloned().unwrap_or(Value::Null);
                let meal_type = order.get("meal_type").cloned().unwrap_or(Value::Null);
                broadcast(
                    &state,
                    "purchase:updated",
                    &serde_json::json!({"mealDate": meal_date, "mealType": meal_type}),
                );
            }
            let mut out = Map::new();
            out.insert("order".into(), order);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn orders_defer(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id: i64 = id.parse().unwrap_or(0);
    let meal_date = body
        .get("mealDate")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let mut conn = state.db.lock().unwrap();
    match orders::defer_order(&mut conn, id, meal_date.as_deref()) {
        Ok((order, old_date)) => {
            broadcast(
                &state,
                "order:updated",
                &serde_json::json!({"order": order}),
            );
            let meal_type = order.get("meal_type").cloned().unwrap_or(Value::Null);
            for date in [
                Value::String(old_date.clone()),
                order.get("meal_date").cloned().unwrap_or(Value::Null),
            ] {
                broadcast(
                    &state,
                    "purchase:updated",
                    &serde_json::json!({"mealDate": date, "mealType": meal_type}),
                );
            }
            let who = match order.get("member") {
                Some(Value::Object(m)) => format!(
                    "{} {}",
                    m.get("avatar").and_then(|v| v.as_str()).unwrap_or("🙂"),
                    m.get("name").and_then(|v| v.as_str()).unwrap_or("")
                ),
                _ => "家庭菜单".to_string(),
            };
            let meal_label = order
                .get("meal_type")
                .and_then(|v| v.as_str())
                .map(orders::meal_label)
                .unwrap_or("");
            let target = order
                .get("meal_date")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            notify::trigger(
                &conn,
                state.db_path.clone(),
                notify::Notification {
                    title: format!("📅 {who}的{meal_label}订单顺延了"),
                    body: format!("{old_date} → {target}，菜还是原来那些"),
                    order_id: order.get("id").and_then(|v| v.as_i64()),
                    kind: Some("deferred".into()),
                    level: "info",
                },
            );
            let mut out = Map::new();
            out.insert("order".into(), order);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn orders_delete(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let id: i64 = id.parse().unwrap_or(0);
    let mut conn = state.db.lock().unwrap();
    match orders::delete_order(&mut conn, id) {
        Ok((meal_date, meal_type)) => {
            broadcast(
                &state,
                "order:deleted",
                &serde_json::json!({"id": id, "mealDate": meal_date, "mealType": meal_type}),
            );
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": meal_date, "mealType": meal_type}),
            );
            json_response(200, &serde_json::json!({"ok": true}))
        }
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 设置 PATCH

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn is_hhmm(value: &str) -> bool {
    let bytes = value.as_bytes();
    value.len() == 5
        && bytes[2] == b':'
        && bytes[..2].iter().all(|b| b.is_ascii_digit())
        && bytes[3..].iter().all(|b| b.is_ascii_digit())
        && (value[..2].parse::<u32>().map(|h| h < 24).unwrap_or(false))
        && (value[3..].parse::<u32>().map(|m| m < 60).unwrap_or(false))
}

async fn settings_patch(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let Some(obj) = body.as_object() else {
        return error_response(ApiError::bad_request("请求体格式不正确"));
    };

    let mut writes: Vec<(String, Option<String>)> = Vec::new(); // None = delete
    let mut updated: Vec<String> = Vec::new();
    let mut touches_away = false;

    for key in db::SETTING_KEYS {
        let Some(value) = obj.get(key) else { continue };
        if key.starts_with("cutoff.") {
            let text = js_string(value);
            if !text.is_empty() && !is_hhmm(&text) {
                return error_response(ApiError::bad_request(format!(
                    "「{key}」需要是 HH:mm 格式的时间，如 10:30"
                )));
            }
            writes.push((
                key.to_string(),
                if text.is_empty() { None } else { Some(text) },
            ));
            updated.push(key.to_string());
            continue;
        }
        if key.starts_with("away.") {
            let raw = js_string(value);
            let parts: Vec<&str> = raw
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .collect();
            if parts.iter().any(|p| {
                p.len() != 1 || !p.as_bytes()[0].is_ascii_digit() || p.as_bytes()[0] > b'6'
            }) {
                return error_response(ApiError::bad_request(format!(
                    "「{key}」只能是 0~6 的星期组合（0 = 周日）"
                )));
            }
            let weekdays: Vec<u32> = parts
                .iter()
                .map(|p| p.parse::<u32>().unwrap_or(0))
                .collect();
            let meal = key.strip_prefix("away.").unwrap_or("").to_string();
            writes.push((
                format!("@away:{meal}"),
                Some(
                    weekdays
                        .iter()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>()
                        .join(","),
                ),
            ));
            touches_away = true;
            updated.push(key.to_string());
            continue;
        }
        if key == "default.headcount" {
            let number = value.as_f64();
            let valid = matches!(number, Some(n) if n.fract() == 0.0 && (1.0..=20.0).contains(&n));
            if !valid {
                return error_response(ApiError::bad_request("「默认人数」需要是 1~20 的整数"));
            }
            writes.push((key.to_string(), Some(format!("{}", number.unwrap() as i64))));
            updated.push(key.to_string());
            continue;
        }
        writes.push((key.to_string(), Some(js_string(value))));
        updated.push(key.to_string());
    }

    if updated.is_empty() {
        return error_response(ApiError::bad_request("没有可更新的设置项"));
    }

    let mut conn = state.db.lock().unwrap();
    if touches_away {
        // 改规则前先把历史固化（Node 也是先 lock 再写，两者都在同一连接上，顺序一致）
        if let Err(e) = attendance::lock_attendance_history(&conn) {
            return error_response(ApiError::from(e));
        }
    }

    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => return error_response(ApiError::from(e)),
    };
    for (key, value) in &writes {
        let result = match (key.strip_prefix("@away:"), value) {
            (Some(meal), Some(v)) => attendance::write_setting(&tx, &format!("away.{meal}"), v),
            (Some(meal), None) => attendance::delete_setting(&tx, &format!("away.{meal}")),
            (None, Some(v)) => attendance::write_setting(&tx, key, v),
            (None, None) => attendance::delete_setting(&tx, key),
        };
        if let Err(e) = result {
            return error_response(ApiError::from(e));
        }
    }
    if let Err(e) = tx.commit() {
        return error_response(ApiError::from(e));
    }

    broadcast(
        &state,
        "settings:updated",
        &serde_json::json!({"keys": updated}),
    );
    let settings = match db::read_settings(&conn) {
        Ok(s) => s,
        Err(e) => return error_response(ApiError::from(e)),
    };
    let mut out = Map::new();
    out.insert("settings".into(), settings);
    out.insert(
        "updated".into(),
        Value::Array(updated.into_iter().map(Value::String).collect()),
    );
    json_response(200, &Value::Object(out))
}

async fn analytics_overview(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let raw = params
        .iter()
        .find(|(k, _)| k == "range")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let parsed: f64 = raw.parse::<f64>().unwrap_or(f64::NAN);
    // Node: Number(range ?? 7) || 7，NaN/0 都回落到 7
    let range = if parsed.is_finite() && parsed != 0.0 {
        parsed
    } else {
        7.0
    };
    let conn = state.db.lock().unwrap();
    match analytics::build_overview(&conn, range) {
        Ok(overview) => {
            let mut out = Map::new();
            out.insert("overview".into(), overview);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn nutrition_report(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let raw = params
        .iter()
        .find(|(k, _)| k == "date")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let date = if raw.is_empty() {
        orders::today_string()
    } else {
        raw
    };
    if !orders::is_valid_iso_date(&date) {
        return error_response(ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"));
    }
    let conn = state.db.lock().unwrap();
    match nutrition::build_report(&conn, &date) {
        Ok(report) => {
            let mut out = Map::new();
            out.insert("report".into(), report);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_random(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let conn = state.db.lock().unwrap();
    match dishes_write::random_dishes(&conn, &params) {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

async fn dishes_recommend(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let conn = state.db.lock().unwrap();
    match dishes_write::recommend(&conn, &params) {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

fn rate_response(e: ApiError, retry_after: u16) -> Response {
    // lib/rateLimit.ts 直接拼 {error:{code,message}}，不带 details
    let mut err = Map::new();
    err.insert("code".into(), Value::String(e.code.to_string()));
    err.insert("message".into(), Value::String(e.message));
    let mut body = Map::new();
    body.insert("error".into(), Value::Object(err));
    let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_default();
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header("Retry-After", retry_after.to_string())
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .body(Body::from(bytes))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

async fn voice_transcribe(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    // 内网单客户端场景用单一桶，与 Node 的 per-IP 桶在限流行为上等价
    if let Err(boxed) = state.rate.check("local", "VOICE_RATE_LIMITED", |_| {
        voice::VOICE_COPY_BUSY.to_string()
    }) {
        let (e, retry) = *boxed;
        return rate_response(e, retry);
    }
    if !voice::is_voice_enabled() {
        return error_response(ApiError {
            status: 503,
            code: "VOICE_NOT_CONFIGURED",
            message: voice::VOICE_COPY_UNCONFIGURED.into(),
            details: Value::Null,
        });
    }
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !content_type
        .to_lowercase()
        .starts_with("multipart/form-data")
    {
        return error_response(ApiError {
            status: 400,
            code: "VOICE_UNRECOGNIZED",
            message: voice::VOICE_COPY_UNRECOGNIZED.into(),
            details: Value::Null,
        });
    }
    let declared = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok());
    if declared.map(|n| n > 8 * 1024 * 1024).unwrap_or(false) {
        return error_response(ApiError {
            status: 413,
            code: "VOICE_TOO_LONG",
            message: voice::VOICE_COPY_TOO_LONG.into(),
            details: Value::Null,
        });
    }
    let bytes = match axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024 + 1).await {
        Ok(b) => b,
        Err(_) => {
            return error_response(ApiError {
                status: 413,
                code: "VOICE_TOO_LONG",
                message: voice::VOICE_COPY_TOO_LONG.into(),
                details: Value::Null,
            })
        }
    };
    let file = match voice::parse_multipart(&content_type, &bytes) {
        Ok(f) => f,
        Err(_) => {
            return error_response(ApiError {
                status: 400,
                code: "VOICE_UNRECOGNIZED",
                message: voice::VOICE_COPY_UNRECOGNIZED.into(),
                details: Value::Null,
            })
        }
    };
    if file.bytes.len() > 8 * 1024 * 1024 {
        return error_response(ApiError {
            status: 413,
            code: "VOICE_TOO_LONG",
            message: voice::VOICE_COPY_TOO_LONG.into(),
            details: Value::Null,
        });
    }
    match voice::transcribe(file).await {
        Ok(text) => {
            let mut out = Map::new();
            out.insert("text".into(), Value::String(text));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

fn ai_rate(state: &AppState) -> Result<(), Response> {
    state
        .rate
        .check("local", "AI_RATE_LIMITED", |retry| {
            format!("AI 操作太频繁，请 {retry} 秒后再试")
        })
        .map_err(|boxed| {
            let (e, retry) = *boxed;
            rate_response(e, retry)
        })
}

fn ai_text(body: &Value) -> &str {
    body.get("text").and_then(|v| v.as_str()).unwrap_or("")
}

async fn ai_status() -> Response {
    let mut out = Map::new();
    out.insert("enabled".into(), Value::Bool(ai::is_llm_enabled()));
    out.insert("model".into(), Value::String(ai::llm_model()));
    json_response(200, &Value::Object(out))
}

async fn ai_route(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    if let Err(r) = ai_rate(&state) {
        return r;
    }
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    match ai::route_text(&state.db_path, ai_text(&body)).await {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

async fn ai_dish_match(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(r) = ai_rate(&state) {
        return r;
    }
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let names = body.get("names").cloned().unwrap_or(Value::Null);
    match ai::dish_match(&state.db_path, &names).await {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

async fn ai_draft(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    if let Err(r) = ai_rate(&state) {
        return r;
    }
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    match ai::dish_draft(&state.db_path, ai_text(&body)).await {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

async fn ai_fridge_draft(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(r) = ai_rate(&state) {
        return r;
    }
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    match ai::fridge_draft(&state.db_path, ai_text(&body)).await {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

async fn ai_ingredient_draft(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(r) = ai_rate(&state) {
        return r;
    }
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    match ai::ingredient_draft(&state.db_path, ai_text(&body)).await {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

async fn ai_revision_draft(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(r) = ai_rate(&state) {
        return r;
    }
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let dish_id = body.get("dishId").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if dish_id.fract() != 0.0 || dish_id <= 0.0 {
        return error_response(ApiError::bad_request("dishId 要传一个正整数的菜品 id"));
    }
    match ai::revision_draft(&state.db_path, dish_id as i64).await {
        Ok(out) => json_response(200, &out),
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 新菜建议 / 菜品反馈

async fn dish_requests_list(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match feedback::list_requests(&conn) {
        Ok(requests) => {
            let mut out = Map::new();
            out.insert("requests".into(), Value::Array(requests));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_requests_create(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let conn = state.db.lock().unwrap();
    match feedback::create_request(&conn, &body) {
        Ok(request) => {
            broadcast(
                &state,
                "dish-request:updated",
                &serde_json::json!({"id": request.get("id").cloned().unwrap_or(Value::Null)}),
            );
            let mut out = Map::new();
            out.insert("request".into(), request);
            json_response(201, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_requests_clear(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match feedback::clear_requests(&conn) {
        Ok(removed) => {
            broadcast(
                &state,
                "dish-request:updated",
                &serde_json::json!({"cleared": true}),
            );
            let mut out = Map::new();
            out.insert("ok".into(), Value::Bool(true));
            out.insert("removed".into(), Value::from(removed));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_requests_delete(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match feedback::delete_request(&conn, id) {
        Ok(()) => {
            broadcast(
                &state,
                "dish-request:updated",
                &serde_json::json!({"id": id}),
            );
            json_response(200, &serde_json::json!({"ok": true}))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_feedback_groups(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match feedback::list_feedback_groups(&conn) {
        Ok(groups) => {
            let mut out = Map::new();
            out.insert("groups".into(), Value::Array(groups));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_feedback_remove(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let ids: Vec<i64> = body
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|items| {
            let mut out = Vec::new();
            for item in items {
                let n = match item {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.parse::<f64>().ok(),
                    _ => None,
                };
                if let Some(v) = n {
                    if v.fract() == 0.0 && v > 0.0 && !out.contains(&(v as i64)) {
                        out.push(v as i64);
                    }
                }
            }
            out
        })
        .unwrap_or_default();
    if ids.is_empty() {
        return error_response(ApiError::bad_request("没有要删的反馈"));
    }
    let conn = state.db.lock().unwrap();
    match feedback::remove_dish_feedbacks(&conn, &ids) {
        Ok((removed, touched)) => {
            for dish_id in touched {
                broadcast(
                    &state,
                    "dish-feedback:updated",
                    &serde_json::json!({"dishId": dish_id}),
                );
            }
            let mut out = Map::new();
            out.insert("removed".into(), Value::from(removed));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_feedback_list(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(dish_id): axum::extract::Path<String>,
) -> Response {
    let dish_id: i64 = dish_id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match feedback::list_dish_feedbacks(&conn, dish_id) {
        Ok(feedbacks) => {
            let mut out = Map::new();
            out.insert("feedbacks".into(), Value::Array(feedbacks));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_feedback_create(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(dish_id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let dish_id: i64 = dish_id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match feedback::create_dish_feedback(&conn, dish_id, &body) {
        Ok(feedback_item) => {
            broadcast(
                &state,
                "dish-feedback:updated",
                &serde_json::json!({"dishId": dish_id}),
            );
            let mut out = Map::new();
            out.insert("feedback".into(), feedback_item);
            json_response(201, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dish_feedback_delete(
    State(state): State<Arc<AppState>>,
    axum::extract::Path((dish_id, feedback_id)): axum::extract::Path<(String, String)>,
) -> Response {
    let dish_id: i64 = dish_id.parse().unwrap_or(0);
    let feedback_id: i64 = feedback_id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match feedback::delete_dish_feedback(&conn, dish_id, feedback_id) {
        Ok(()) => {
            broadcast(
                &state,
                "dish-feedback:updated",
                &serde_json::json!({"dishId": dish_id}),
            );
            json_response(200, &serde_json::json!({"ok": true}))
        }
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 菜品写接口

async fn dishes_create(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let mut conn = state.db.lock().unwrap();
    match dishes_write::create_dish(&mut conn, &body) {
        Ok(dish) => {
            let id = dish.get("id").cloned().unwrap_or(Value::Null);
            broadcast(
                &state,
                "dish:updated",
                &serde_json::json!({"id": id, "created": true}),
            );
            let mut out = Map::new();
            out.insert("dish".into(), dish);
            json_response(201, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_delete(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match dishes_write::delete_dish(&conn, id) {
        Ok(result) => {
            dishes_write::remove_dish_photos(&state.uploads, id, None);
            broadcast(&state, "dish:deleted", &serde_json::json!({"id": id}));
            let mut out = Map::new();
            out.insert("ok".into(), Value::Bool(true));
            out.insert("name".into(), Value::String(result.name));
            out.insert(
                "removed_feedback".into(),
                Value::from(result.removed_feedback),
            );
            out.insert("kept_orders".into(), Value::from(result.kept_orders));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_patch(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match dishes_write::update_dish(&conn, id, &body) {
        Ok(dish) => {
            let active = body.get("active").and_then(|v| v.as_bool());
            let mut payload = serde_json::json!({"id": id});
            if let Some(a) = active {
                payload
                    .as_object_mut()
                    .unwrap()
                    .insert("active".into(), Value::Bool(a));
            }
            broadcast(&state, "dish:updated", &payload);
            let mut out = Map::new();
            out.insert("dish".into(), dish);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_put_ingredients(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id: i64 = id.parse().unwrap_or(0);
    let mut conn = state.db.lock().unwrap();
    match dishes_write::replace_ingredients(&mut conn, id, &body) {
        Ok(dish) => {
            broadcast(&state, "dish:updated", &serde_json::json!({"id": id}));
            let mut out = Map::new();
            out.insert("dish".into(), dish);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_patch_ingredient(
    State(state): State<Arc<AppState>>,
    axum::extract::Path((id, ingredient_id)): axum::extract::Path<(String, String)>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let required = match body.get("required").and_then(|v| v.as_bool()) {
        Some(v) => v,
        None => {
            return error_response(ApiError::bad_request(
                "required 需要是布尔值（true 必有 / false 可选）",
            ))
        }
    };
    let id: i64 = id.parse().unwrap_or(0);
    let ingredient_id: i64 = ingredient_id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match dishes_write::set_required(&conn, id, ingredient_id, required) {
        Ok(dish) => {
            broadcast(&state, "dish:updated", &serde_json::json!({"id": id}));
            let mut out = Map::new();
            out.insert("dish".into(), dish);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_post_photo(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json_limit(req, 10 * 1024 * 1024).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Err(e) = dishes_write::require_dish_exists(&conn, id) {
        return error_response(e);
    }
    let data = body.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let filename = match dishes_write::write_photo(&state.uploads, id, data) {
        Ok(f) => f,
        Err(e) => return error_response(e),
    };
    dishes_write::remove_dish_photos(&state.uploads, id, Some(&filename));
    let image_url = format!("/uploads/dishes/{filename}");
    match dishes_write::set_dish_image(&conn, id, &image_url) {
        Ok(dish) => {
            broadcast(&state, "dish:updated", &serde_json::json!({"id": id}));
            let mut out = Map::new();
            out.insert("dish".into(), dish);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn dishes_delete_photo(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    if let Err(e) = dishes_write::require_dish_exists(&conn, id) {
        return error_response(e);
    }
    dishes_write::remove_dish_photos(&state.uploads, id, None);
    match dishes_write::set_dish_image(&conn, id, "") {
        Ok(dish) => {
            broadcast(&state, "dish:updated", &serde_json::json!({"id": id}));
            let mut out = Map::new();
            out.insert("dish".into(), dish);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 采购清单（读）

fn purchase_scope(params: &[(String, String)]) -> Result<(String, String), ApiError> {
    let meal = params
        .iter()
        .find(|(k, _)| k == "mealType")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    if meal != "day" && !orders::MEAL_TYPES.contains(&meal.as_str()) {
        return Err(ApiError::bad_request(format!(
            "请指定 mealType={}|day",
            orders::MEAL_TYPES.join("|")
        )));
    }
    let raw_date = params
        .iter()
        .find(|(k, _)| k == "date")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let date = if raw_date.is_empty() {
        orders::today_string()
    } else {
        raw_date
    };
    if !orders::is_valid_iso_date(&date) {
        return Err(ApiError::bad_request("日期需要是有效的 YYYY-MM-DD"));
    }
    Ok((date, meal))
}

fn purchase_list_for(
    conn: &rusqlite::Connection,
    date: &str,
    scope: &str,
) -> Result<Value, ApiError> {
    if scope == "day" {
        purchase::build_day_list(conn, date)
    } else {
        purchase::build_list(conn, date, scope)
    }
}

async fn purchase_list(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let (date, scope) = match purchase_scope(&params) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let conn = state.db.lock().unwrap();
    match purchase_list_for(&conn, &date, &scope) {
        Ok(list) => {
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_text(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let (date, scope) = match purchase_scope(&params) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let conn = state.db.lock().unwrap();
    match purchase_list_for(&conn, &date, &scope) {
        Ok(list) => {
            let text = purchase::build_text(&list);
            let mut out = Map::new();
            out.insert("text".into(), Value::String(text));
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

struct ScopeBody {
    date: String,
    scope: String,
}

fn read_scope_body(body: &Value) -> Result<ScopeBody, ApiError> {
    let meal = body.get("mealType").and_then(|v| v.as_str()).unwrap_or("");
    let date = body.get("mealDate").and_then(|v| v.as_str()).unwrap_or("");
    let valid_scope = meal == "day" || orders::MEAL_TYPES.contains(&meal);
    if date.is_empty() || !valid_scope {
        return Err(ApiError::bad_request("缺少 mealDate 或 mealType"));
    }
    if !orders::is_valid_iso_date(date) {
        return Err(ApiError::bad_request("mealDate 需要是有效的 YYYY-MM-DD"));
    }
    Ok(ScopeBody {
        date: date.to_string(),
        scope: meal.to_string(),
    })
}

fn positive_id(value: Option<&Value>, message: &str) -> Result<i64, ApiError> {
    let id = match value {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse::<f64>().ok(),
        _ => None,
    };
    match id {
        Some(v) if v.fract() == 0.0 && v > 0.0 => Ok(v as i64),
        _ => Err(ApiError::bad_request(message)),
    }
}

/// undefined 不改 / null 或空串 = 恢复 / 其余必须是有限正数
fn read_override(value: Option<&Value>) -> Result<Option<Option<f64>>, ApiError> {
    match value {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) if s.is_empty() => Ok(Some(None)),
        Some(v) => {
            let amount = match v {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.parse::<f64>().ok(),
                _ => None,
            };
            match amount {
                Some(a) if a.is_finite() && a > 0.0 && a <= 100_000.0 => Ok(Some(Some(a))),
                _ => Err(ApiError::bad_request("数量要大于 0 且不超过 100000")),
            }
        }
    }
}

fn read_note(value: Option<&Value>) -> Option<Option<String>> {
    match value {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        Some(_) => None,
    }
}

async fn purchase_state(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let ingredient_id = match positive_id(body.get("ingredientId"), "缺少 ingredientId") {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let input = purchase::StateInput {
        checked: body
            .get("checked")
            .and_then(|v| v.as_bool())
            .map(|b| if b { 1 } else { 0 }),
        override_amount: match read_override(body.get("overrideAmount")) {
            Ok(v) => v,
            Err(e) => return error_response(e),
        },
        note: read_note(body.get("note")),
    };
    let mut conn = state.db.lock().unwrap();
    let result = if scope.scope == "day" {
        purchase::set_day_state(
            &mut conn,
            &scope.date,
            ingredient_id,
            input.checked,
            input.override_amount,
            input.note.clone(),
        )
    } else {
        purchase::set_state(&mut conn, &scope.date, &scope.scope, ingredient_id, &input)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_batch_check(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let checked = body
        .get("checked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut conn = state.db.lock().unwrap();
    let result = if scope.scope == "day" {
        purchase::batch_day_check(&mut conn, &scope.date, checked)
    } else {
        purchase::batch_check(&mut conn, &scope.date, &scope.scope, checked)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_reset(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let mut conn = state.db.lock().unwrap();
    let result = if scope.scope == "day" {
        purchase::reset_day(&mut conn, &scope.date)
    } else {
        purchase::reset(&mut conn, &scope.date, &scope.scope)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_hidden(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let ingredient_id = match positive_id(body.get("ingredientId"), "缺少 ingredientId") {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let hidden = body
        .get("hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut conn = state.db.lock().unwrap();
    let result = if scope.scope == "day" {
        purchase::set_day_hidden(&mut conn, &scope.date, ingredient_id, hidden)
    } else {
        purchase::set_hidden(&mut conn, &scope.date, &scope.scope, ingredient_id, hidden)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_custom(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return error_response(ApiError::bad_request("先填一下食材名称"));
    }
    if name.chars().count() > 30 {
        return error_response(ApiError::bad_request("食材名称太长了（30 字以内）"));
    }
    let amount_text: String = body
        .get("amountText")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(40)
        .collect();
    let mut conn = state.db.lock().unwrap();
    let result = if scope.scope == "day" {
        purchase::add_day_custom(&mut conn, &scope.date, &name, &amount_text)
    } else {
        purchase::add_custom(&conn, &scope.date, &scope.scope, &name, &amount_text)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

fn read_custom_name(body: &Value) -> Result<String, ApiError> {
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(ApiError::bad_request("缺少 name"));
    }
    Ok(name)
}

async fn purchase_custom_state(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let checked = body
        .get("checked")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let result = if scope.scope == "day" {
        let name = match read_custom_name(&body) {
            Ok(v) => v,
            Err(e) => return error_response(e),
        };
        let conn = state.db.lock().unwrap();
        purchase::set_day_custom_state(&conn, &scope.date, &name, checked)
    } else {
        let custom_id = match positive_id(body.get("customId"), "缺少 customId") {
            Ok(v) => v,
            Err(e) => return error_response(e),
        };
        let conn = state.db.lock().unwrap();
        purchase::set_custom_state(&conn, &scope.date, &scope.scope, custom_id, checked)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_custom_remove(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let scope = match read_scope_body(&body) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let result = if scope.scope == "day" {
        let name = match read_custom_name(&body) {
            Ok(v) => v,
            Err(e) => return error_response(e),
        };
        let conn = state.db.lock().unwrap();
        purchase::remove_day_custom(&conn, &scope.date, &name)
    } else {
        let custom_id = match positive_id(body.get("customId"), "缺少 customId") {
            Ok(v) => v,
            Err(e) => return error_response(e),
        };
        let conn = state.db.lock().unwrap();
        purchase::remove_custom(&conn, &scope.date, &scope.scope, custom_id)
    };
    match result {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": scope.date, "mealType": scope.scope}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn settings_notify_outbox(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let raw = params
        .iter()
        .find(|(k, _)| k == "limit")
        .map(|(_, v)| v.clone());
    let limit: i64 = match raw {
        None => 20,
        Some(v) => match v.parse::<f64>().ok() {
            Some(n) if n.fract() == 0.0 && n.is_finite() => (n as i64).clamp(1, 100),
            _ => 20,
        },
    };
    let conn = state.db.lock().unwrap();
    match settings_extra::list_notify_outbox(&conn, limit) {
        Ok(items) => {
            let mut out = Map::new();
            out.insert("items".into(), Value::Array(items));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn settings_ingredients(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match settings_extra::list_ingredient_records(&conn) {
        Ok(ingredients) => {
            let mut out = Map::new();
            out.insert("ingredients".into(), Value::Array(ingredients));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn settings_ingredient_patch(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id: i64 = id.parse().unwrap_or(0);
    let conn = state.db.lock().unwrap();
    match settings_extra::update_ingredient_record(&conn, id, &body) {
        Ok(()) => {
            broadcast(
                &state,
                "dish:updated",
                &serde_json::json!({"ingredientId": id}),
            );
            json_response(200, &serde_json::json!({"ok": true}))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_orphans(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match purchase::list_orphans(&conn) {
        Ok(ingredients) => {
            let mut out = Map::new();
            out.insert("ingredients".into(), Value::Array(ingredients));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_ingredients_create(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let name = body.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let category = body.get("category").and_then(|v| v.as_str()).unwrap_or("");
    let is_pantry = body.get("is_pantry").and_then(|v| v.as_bool()) == Some(true);
    let conn = state.db.lock().unwrap();
    match purchase::create_ingredient(&conn, name, category, is_pantry) {
        Ok(ingredient) => {
            let mut out = Map::new();
            out.insert("ingredient".into(), ingredient);
            json_response(201, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_ingredients_delete(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let id: i64 = match id.parse::<i64>().ok().filter(|v| *v > 0) {
        Some(v) => v,
        None => return error_response(ApiError::bad_request("食材 id 不对")),
    };
    let mut conn = state.db.lock().unwrap();
    match purchase::delete_ingredient(&mut conn, id) {
        Ok((ingredients, had_stock)) => {
            if had_stock {
                broadcast(
                    &state,
                    "fridge:updated",
                    &serde_json::json!({"ingredientId": id}),
                );
            }
            let mut out = Map::new();
            out.insert("ingredients".into(), Value::Array(ingredients));
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 采购清单（跨日范围）

fn range_params(
    value: Option<&Value>,
    key: &str,
    is_query: bool,
    params: &[(String, String)],
) -> String {
    if is_query {
        return params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
    }
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

async fn purchase_range(State(state): State<Arc<AppState>>, uri: Uri) -> Response {
    let params = query_params(&uri);
    let from = range_params(None, "from", true, &params);
    let to = range_params(None, "to", true, &params);
    let conn = state.db.lock().unwrap();
    match purchase::build_range_list(&conn, &from, &to) {
        Ok(list) => {
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_range_state(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let ingredient_id = match positive_id(body.get("ingredientId"), "缺少 ingredientId") {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let from = range_params(body.get("from"), "from", false, &[]);
    let to = range_params(body.get("to"), "to", false, &[]);
    let checked = body
        .get("checked")
        .and_then(|v| v.as_bool())
        .map(|b| if b { 1 } else { 0 });
    let override_amount = match read_override(body.get("overrideAmount")) {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let note = read_note(body.get("note"));
    let normalized_from = match purchase::normalize_range(&from, &to) {
        Ok((f, _)) => f,
        Err(e) => return error_response(e),
    };
    let mut conn = state.db.lock().unwrap();
    match purchase::set_range_state(
        &mut conn,
        &from,
        &to,
        ingredient_id,
        checked,
        override_amount,
        note,
    ) {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": normalized_from, "mealType": "day"}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn purchase_range_hidden(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let ingredient_id = match positive_id(body.get("ingredientId"), "缺少 ingredientId") {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let from = range_params(body.get("from"), "from", false, &[]);
    let to = range_params(body.get("to"), "to", false, &[]);
    let hidden = body
        .get("hidden")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let normalized_from = match purchase::normalize_range(&from, &to) {
        Ok((f, _)) => f,
        Err(e) => return error_response(e),
    };
    let mut conn = state.db.lock().unwrap();
    match purchase::set_range_hidden(&mut conn, &from, &to, ingredient_id, hidden) {
        Ok(list) => {
            broadcast(
                &state,
                "purchase:updated",
                &serde_json::json!({"mealDate": normalized_from, "mealType": "day"}),
            );
            let mut out = Map::new();
            out.insert("list".into(), list);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 家庭菜单

async fn household_put(
    State(state): State<Arc<AppState>>,
    axum::extract::Path((meal_date, meal_type)): axum::extract::Path<(String, String)>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let items = match body.get("items") {
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(|item| {
                let dish_id = item
                    .get("dishId")
                    .and_then(|v| v.as_f64())
                    .map(|v| v as i64)?;
                Some(household::Item {
                    dish_id,
                    servings: item.get("servings").and_then(|v| v.as_f64()),
                    note: item
                        .get("note")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                })
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let notify_flag = body.get("notify").and_then(|v| v.as_bool()) != Some(false);
    let meal_label = orders::meal_label(&meal_type).to_string();
    let input = household::Input {
        meal_date,
        meal_type,
        headcount: body.get("headcount").and_then(|v| v.as_f64()),
        note: body
            .get("note")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        late: body.get("late").and_then(|v| v.as_bool()).unwrap_or(false),
        expected_updated_at: body
            .get("expectedUpdatedAt")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        items,
    };
    let mut conn = state.db.lock().unwrap();
    match household::replace(&mut conn, &input) {
        Ok((order, created)) => {
            let event = if created {
                "order:created"
            } else {
                "order:updated"
            };
            broadcast(&state, event, &serde_json::json!({"order": order}));
            if notify_flag {
                notify::trigger(
                    &conn,
                    state.db_path.clone(),
                    notify::Notification {
                        title: format!("🍽 {meal_label}家庭菜单"),
                        body: notify::items_body(&order),
                        order_id: order.get("id").and_then(|v| v.as_i64()),
                        kind: Some("household-menu".into()),
                        level: "info",
                    },
                );
            }
            let mut out = Map::new();
            out.insert("order".into(), order);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn household_notify_summary(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let groups = body.get("groups").cloned().unwrap_or(Value::Null);
    match household::notify_summary(&groups) {
        Ok(out) => {
            if let Some((title, body_text)) = household::summary_message(&groups) {
                let conn = state.db.lock().unwrap();
                notify::trigger(
                    &conn,
                    state.db_path.clone(),
                    notify::Notification {
                        title,
                        body: body_text,
                        order_id: None,
                        kind: Some("household-summary".into()),
                        level: "info",
                    },
                );
            }
            json_response(200, &out)
        }
        Err(e) => error_response(e),
    }
}

// ---------------------------------------------------------------- 冰箱库存写路径

async fn fridge_add(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let id = body
        .get("ingredientId")
        .and_then(|v| v.as_f64())
        .map(|v| v as i64)
        .filter(|v| *v > 0);
    let Some(id) = id else {
        return error_response(ApiError::bad_request("要登记的食材不对"));
    };
    let conn = state.db.lock().unwrap();
    match fridge::add(&conn, id) {
        Ok(items) => {
            broadcast(&state, "fridge:updated", &serde_json::json!({}));
            let mut out = Map::new();
            out.insert("items".into(), items);
            json_response(201, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn fridge_remove(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let conn = state.db.lock().unwrap();
    let ingredient_id = id.parse::<i64>().ok().filter(|v| *v > 0);
    let result = match ingredient_id {
        Some(v) => fridge::remove(&conn, v),
        None => db::list_fridge_stock(&conn).map_err(ApiError::from),
    };
    match result {
        Ok(items) => {
            broadcast(&state, "fridge:updated", &serde_json::json!({}));
            let mut out = Map::new();
            out.insert("items".into(), items);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn fridge_clear(State(state): State<Arc<AppState>>) -> Response {
    let conn = state.db.lock().unwrap();
    match fridge::clear(&conn) {
        Ok(items) => {
            broadcast(&state, "fridge:updated", &serde_json::json!({}));
            let mut out = Map::new();
            out.insert("items".into(), items);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

async fn fridge_batch(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let body = match body_json(req).await {
        Ok(v) => v,
        Err(e) => return error_response(e),
    };
    let add = fridge::read_id_list(body.get("add"));
    let remove = fridge::read_id_list(body.get("remove"));
    let mut conn = state.db.lock().unwrap();
    match fridge::batch(&mut conn, add, remove) {
        Ok(items) => {
            broadcast(&state, "fridge:updated", &serde_json::json!({}));
            let mut out = Map::new();
            out.insert("items".into(), items);
            json_response(200, &Value::Object(out))
        }
        Err(e) => error_response(e),
    }
}

struct ClientGuard(Arc<SseHub>);
impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 向所有在线客户端广播一条事件（无客户端时静默丢弃）
fn broadcast(state: &AppState, event: &str, payload: &Value) {
    if state.sse.clients.load(Ordering::SeqCst) == 0 {
        return;
    }
    let frame = format!(
        "event: {event}\ndata: {}\n\n",
        serde_json::to_string(payload).unwrap_or_else(|_| "{}".into())
    );
    let _ = state.sse.tx.send(frame);
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "map" => "application/json",
        _ => "application/octet-stream",
    }
}

/// 把 URI 路径安全地落到 base 下：拒绝 ..、规范化后必须仍在 base 内
fn resolve_under(base: &Path, path: &str) -> Option<PathBuf> {
    let rel = path.trim_start_matches('/');
    if rel.split('/').any(|seg| seg == "..") {
        return None;
    }
    let joined = base.join(rel);
    let canon_base = base.canonicalize().ok()?;
    let canon = joined.canonicalize().ok()?;
    if canon.starts_with(&canon_base) {
        Some(canon)
    } else {
        None
    }
}

fn serve_file(path: &Path, cache_control: &str, immutable: bool) -> Option<Response> {
    let bytes = std::fs::read(path).ok()?;
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type(path))
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::CONTENT_LENGTH, bytes.len().to_string());
    if immutable {
        builder = builder.header("X-Content-Type-Options", "nosniff");
    }
    builder.body(Body::from(bytes)).ok()
}

async fn static_handler(State(state): State<Arc<AppState>>, method: Method, uri: Uri) -> Response {
    let path = uri.path().to_string();

    if path.starts_with("/api") {
        return api_not_found();
    }
    if method != Method::GET && method != Method::HEAD {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("Not Found"))
            .unwrap();
    }

    if let Some(rest) = path.strip_prefix("/uploads") {
        if let Some(file) = resolve_under(&state.uploads, rest) {
            if file.is_file() {
                if let Some(resp) = serve_file(&file, "public, max-age=31536000, immutable", true) {
                    return resp;
                }
            }
        }
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from("Not Found"))
            .unwrap();
    }

    if state.has_web {
        if let Some(file) = resolve_under(&state.web_dist, &path) {
            if file.is_file() {
                let lower = path.to_ascii_lowercase();
                let (cache, immutable) = if lower.contains("/assets/") {
                    ("public, max-age=31536000, immutable", false)
                } else if lower.ends_with("sw.js") || lower.ends_with("registersw.js") {
                    ("no-cache", false)
                } else if lower == "/index.html" || lower.ends_with("/index.html") {
                    // 显式访问 /index.html 与 /、/order 必须是同一套缓存口径：
                    // 导航入口一旦被浏览器缓存 1 小时，PWA 更新会卡在旧壳上。
                    ("no-cache", false)
                } else {
                    ("public, max-age=3600", false)
                };
                if let Some(resp) = serve_file(&file, cache, immutable) {
                    return resp;
                }
            }
        }
        // 静态资源缺失要 404，不能回 SPA 的 HTML：<script>/<img> 拿到 200 的
        // 假资源会掩盖部署缺文件，也会让 PWA 更新判断失真。带扩展名的路径
        // 与 /assets/* 都按静态资源处理，其余路径才交给前端路由。
        let last_segment = path.rsplit('/').next().unwrap_or("");
        if path.starts_with("/assets/") || last_segment.contains('.') {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(Body::from("Not Found"))
                .unwrap();
        }
        // SPA fallback：未命中的 GET/HEAD 一律回 index.html
        if let Ok(index) = std::fs::read(state.web_dist.join("index.html")) {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                .header(header::CACHE_CONTROL, "no-cache")
                .body(Body::from(index))
                .unwrap();
        }
    }

    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Not Found"))
        .unwrap()
}

/// 迁移与种子已由 Rust 自己接管（见 bootstrap.rs），这里只做结果复核。
fn ensure_schema(conn: &Connection) -> Result<(), String> {
    let version: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("读 schema_version 失败: {e}"))?;
    if version < 28 {
        return Err(format!("迁移后 schema 版本仍为 {version}，初始化失败"));
    }
    let members: i64 = conn
        .query_row("SELECT COUNT(*) FROM members", [], |r| r.get(0))
        .map_err(|e| format!("读 members 失败: {e}"))?;
    if members == 0 {
        return Err("种子导入后 members 仍为空，初始化失败".to_string());
    }
    Ok(())
}

fn open_db(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("打开数据库失败: {e}"))?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|e| e.to_string())?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(|e| e.to_string())?;
    conn.pragma_update(None, "busy_timeout", 5000)
        .map_err(|e| e.to_string())?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

#[tokio::main]
async fn main() {
    // --init-db <path>：不启服务，只建库 + 迁移 + 种子（部署/对照测试用）
    let raw_args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if let Some(pos) = raw_args.iter().position(|a| a == "--init-db") {
        let path = PathBuf::from(raw_args.get(pos + 1).cloned().unwrap_or_default());
        if path.as_os_str().is_empty() {
            eprintln!("用法: mealtime-server --init-db <path>");
            std::process::exit(2);
        }
        match bootstrap::init_db(&path) {
            Ok(()) => println!("已初始化数据库：{}", path.display()),
            Err(e) => {
                eprintln!("初始化失败: {e}");
                std::process::exit(1);
            }
        }
        return;
    }

    let root = repo_root();
    let db_path = env_path("DB_PATH").unwrap_or_else(|| root.join("data").join("mealtime.db"));
    let uploads = db_path
        .parent()
        .map(|p| p.join("uploads"))
        .unwrap_or_else(|| root.join("data/uploads"));
    let web_dist = env_path("WEB_DIST").unwrap_or_else(|| root.join("web").join("dist"));
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8787);

    let mut conn = match open_db(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[mealtime] {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = bootstrap::run_migrations(&mut conn) {
        eprintln!("[mealtime] 迁移失败: {e}");
        std::process::exit(1);
    }
    if let Err(e) = bootstrap::seed_if_empty(&mut conn) {
        eprintln!("[mealtime] 种子导入失败: {e}");
        std::process::exit(1);
    }
    if let Err(e) = ensure_schema(&conn) {
        eprintln!("[mealtime] 启动前置检查失败: {e}");
        std::process::exit(1);
    }
    notify::recover_pending(&conn, db_path.clone());
    bootstrap::start_backup_task(db_path.clone(), uploads.clone());
    let has_web = web_dist.is_dir();

    let state = Arc::new(AppState {
        db: Mutex::new(conn),
        db_path: db_path.clone(),
        rate: RateLimiter::new(),
        sse: Arc::new(SseHub::new()),
        web_dist,
        uploads,
        has_web,
        started: Instant::now(),
    });

    let app = Router::new()
        .route("/api/health", axum::routing::get(health))
        .route("/api/members", axum::routing::get(members))
        .route(
            "/api/settings",
            axum::routing::get(settings).patch(settings_patch),
        )
        .route(
            "/api/settings/notify-outbox",
            axum::routing::get(settings_notify_outbox),
        )
        .route(
            "/api/settings/ingredients",
            axum::routing::get(settings_ingredients),
        )
        .route(
            "/api/settings/ingredients/{id}",
            axum::routing::patch(settings_ingredient_patch),
        )
        .route(
            "/api/dishes",
            axum::routing::get(dishes).post(dishes_create),
        )
        .route(
            "/api/voice/transcribe",
            axum::routing::post(voice_transcribe),
        )
        .route("/api/ai/status", axum::routing::get(ai_status))
        .route("/api/ai/route", axum::routing::post(ai_route))
        .route("/api/ai/dish-match", axum::routing::post(ai_dish_match))
        .route("/api/ai/draft", axum::routing::post(ai_draft))
        .route("/api/ai/fridge-draft", axum::routing::post(ai_fridge_draft))
        .route(
            "/api/ai/ingredient-draft",
            axum::routing::post(ai_ingredient_draft),
        )
        .route(
            "/api/ai/dish-revision-draft",
            axum::routing::post(ai_revision_draft),
        )
        .route(
            "/api/dish-requests",
            axum::routing::get(dish_requests_list)
                .post(dish_requests_create)
                .delete(dish_requests_clear),
        )
        .route(
            "/api/dish-requests/{id}",
            axum::routing::delete(dish_requests_delete),
        )
        .route(
            "/api/dish-feedback",
            axum::routing::get(dish_feedback_groups),
        )
        .route(
            "/api/dish-feedback/remove",
            axum::routing::post(dish_feedback_remove),
        )
        .route(
            "/api/dish-feedback/{dish_id}",
            axum::routing::get(dish_feedback_list).post(dish_feedback_create),
        )
        .route(
            "/api/dish-feedback/{dish_id}/{feedback_id}",
            axum::routing::delete(dish_feedback_delete),
        )
        .route("/api/dishes/random", axum::routing::get(dishes_random))
        .route(
            "/api/dishes/recommend",
            axum::routing::get(dishes_recommend),
        )
        .route(
            "/api/dishes/{id}",
            axum::routing::patch(dishes_patch).delete(dishes_delete),
        )
        .route(
            "/api/dishes/{id}/ingredients",
            axum::routing::put(dishes_put_ingredients),
        )
        .route(
            "/api/dishes/{id}/ingredients/{ingredient_id}",
            axum::routing::patch(dishes_patch_ingredient),
        )
        .route(
            "/api/dishes/{id}/photo",
            axum::routing::post(dishes_post_photo).delete(dishes_delete_photo),
        )
        .route(
            "/api/fridge-stock",
            axum::routing::get(fridge_stock)
                .post(fridge_add)
                .delete(fridge_clear),
        )
        .route("/api/fridge-stock/batch", axum::routing::post(fridge_batch))
        .route(
            "/api/fridge-stock/{ingredient_id}",
            axum::routing::delete(fridge_remove),
        )
        .route(
            "/api/orders",
            axum::routing::get(orders_list).post(orders_create),
        )
        .route("/api/orders/recent", axum::routing::get(orders_recent))
        .route(
            "/api/orders/{id}/status",
            axum::routing::patch(orders_status),
        )
        .route("/api/orders/{id}/defer", axum::routing::post(orders_defer))
        .route("/api/orders/{id}", axum::routing::delete(orders_delete))
        .route(
            "/api/household-menus/{meal_date}/{meal_type}",
            axum::routing::put(household_put),
        )
        .route(
            "/api/household-menus/notify-summary",
            axum::routing::post(household_notify_summary),
        )
        .route("/api/nutrition", axum::routing::get(nutrition_report))
        .route("/api/purchase", axum::routing::get(purchase_list))
        .route("/api/purchase/text", axum::routing::get(purchase_text))
        .route("/api/purchase/range", axum::routing::get(purchase_range))
        .route(
            "/api/purchase/range/state",
            axum::routing::patch(purchase_range_state),
        )
        .route(
            "/api/purchase/range/hidden",
            axum::routing::post(purchase_range_hidden),
        )
        .route(
            "/api/purchase/orphans",
            axum::routing::get(purchase_orphans),
        )
        .route(
            "/api/purchase/ingredients",
            axum::routing::post(purchase_ingredients_create),
        )
        .route(
            "/api/purchase/ingredients/{id}",
            axum::routing::delete(purchase_ingredients_delete),
        )
        .route("/api/purchase/state", axum::routing::patch(purchase_state))
        .route(
            "/api/purchase/batch-check",
            axum::routing::post(purchase_batch_check),
        )
        .route("/api/purchase/reset", axum::routing::post(purchase_reset))
        .route("/api/purchase/hidden", axum::routing::post(purchase_hidden))
        .route("/api/purchase/custom", axum::routing::post(purchase_custom))
        .route(
            "/api/purchase/custom/state",
            axum::routing::post(purchase_custom_state),
        )
        .route(
            "/api/purchase/custom/remove",
            axum::routing::post(purchase_custom_remove),
        )
        .route(
            "/api/analytics/overview",
            axum::routing::get(analytics_overview),
        )
        .route("/api/events", axum::routing::get(events))
        .fallback(static_handler)
        .with_state(state.clone());

    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[mealtime] 监听 {port} 失败: {e}");
            std::process::exit(1);
        }
    };
    println!(
        "[mealtime] Rust 版已启动：http://0.0.0.0:{port}（db={}, web={}, uptime0={}s）",
        db_path.display(),
        if has_web {
            "已挂载"
        } else {
            "未找到前端产物"
        },
        state.started.elapsed().as_secs()
    );

    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
    {
        eprintln!("[mealtime] 服务退出: {e}");
    }
}
