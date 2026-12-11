//! AI 起草端点：与 lib/llm.ts 同口径的 chat/completions 客户端 + 输入校验 + 限流。
//! 系统提示词由 prompts.ts 抽取到 ai_prompts.rs；模型输出经 readers 宽容读取后组装草稿。

use std::path::Path;

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::ai_prompts;
use crate::errors::ApiError;

pub const MAX_PROMPT_LENGTH: usize = 200;

pub fn llm_model() -> String {
    let raw = std::env::var("AI_MODEL").unwrap_or_default();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "deepseek-flash".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn is_llm_enabled() -> bool {
    if std::env::var("AI_ENABLED").unwrap_or_default() == "false" {
        return false;
    }
    !std::env::var("DEEPSEEK_API_KEY")
        .unwrap_or_default()
        .trim()
        .is_empty()
}

fn unavailable(message: &str) -> ApiError {
    ApiError {
        status: 503,
        code: "AI_UNAVAILABLE",
        message: message.to_string(),
        details: Value::Null,
    }
}

fn base_url() -> String {
    let raw = std::env::var("AI_BASE_URL").unwrap_or_default();
    let trimmed = raw.trim();
    let url = if trimmed.is_empty() {
        "https://api.deepseek.com"
    } else {
        trimmed
    };
    url.trim_end_matches('/').to_string()
}

fn read_string(v: Option<&Value>) -> String {
    v.and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn read_number(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn read_string_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|i| i.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 一次 chat/completions，返回模型输出的 JSON（最多两次尝试）。
pub async fn chat_json(
    system: &str,
    user: &str,
    max_tokens: u64,
    temperature: f64,
) -> Result<Value, ApiError> {
    let api_key = std::env::var("DEEPSEEK_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    if !is_llm_enabled() || api_key.is_empty() {
        return Err(unavailable("AI 功能没有开启（服务端缺 DEEPSEEK_API_KEY）"));
    }
    let mut body = Map::new();
    body.insert("model".into(), Value::String(llm_model()));
    let mut messages = Vec::new();
    let mut sys = Map::new();
    sys.insert("role".into(), Value::String("system".into()));
    sys.insert("content".into(), Value::String(system.to_string()));
    messages.push(Value::Object(sys));
    let mut usr = Map::new();
    usr.insert("role".into(), Value::String("user".into()));
    usr.insert("content".into(), Value::String(user.to_string()));
    messages.push(Value::Object(usr));
    body.insert("messages".into(), Value::Array(messages));
    let mut format = Map::new();
    format.insert("type".into(), Value::String("json_object".into()));
    body.insert("response_format".into(), Value::Object(format));
    body.insert("max_tokens".into(), Value::from(max_tokens));
    body.insert("temperature".into(), num(temperature));
    body.insert("stream".into(), Value::Bool(false));

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(45))
        .build()
        .map_err(|_| unavailable("模型没能给出可用结果（客户端初始化失败），稍后再试"))?;
    let mut last_error = String::new();
    for attempt in 1..=2 {
        let response = client
            .post(format!("{}/chat/completions", base_url()))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {api_key}"))
            .body(serde_json::to_vec(&Value::Object(body.clone())).unwrap_or_default())
            .send()
            .await;
        match response {
            Ok(resp) => {
                let status = resp.status().as_u16();
                let text = resp.text().await.unwrap_or_default();
                if (200..300).contains(&status) {
                    let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                    let content = payload
                        .get("choices")
                        .and_then(|c| c.get(0))
                        .and_then(|c| c.get("message"))
                        .and_then(|m| m.get("content"))
                        .and_then(|c| c.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if !content.is_empty() {
                        if let Ok(parsed) = serde_json::from_str::<Value>(&content) {
                            return Ok(parsed);
                        }
                        last_error = "模型返回的不是合法 JSON".into();
                    } else {
                        last_error = "模型返回了空内容".into();
                    }
                } else if status < 500 && status != 429 {
                    return Err(unavailable(&format!(
                        "模型服务拒绝了这次请求（HTTP {status}）"
                    )));
                } else {
                    last_error = format!("HTTP {status}");
                }
            }
            Err(e) => last_error = e.to_string(),
        }
        let _ = attempt;
    }
    Err(unavailable(&format!(
        "模型没能给出可用结果（{last_error}），稍后再试"
    )))
}

fn num(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn catalog_names(conn: &rusqlite::Connection) -> String {
    let mut stmt = match conn.prepare("SELECT name FROM ingredients ORDER BY category, name") {
        Ok(s) => s,
        Err(_) => return String::new(),
    };
    let rows = stmt.query_map([], |r| r.get::<_, String>(0));
    match rows {
        Ok(rows) => rows.flatten().collect::<Vec<_>>().join("、"),
        Err(_) => String::new(),
    }
}

fn check_text(text: &str, empty_message: &str, long_message: &str) -> Result<String, ApiError> {
    let prompt = text.trim().to_string();
    if prompt.is_empty() {
        return Err(ApiError::bad_request(empty_message));
    }
    if prompt.chars().count() > MAX_PROMPT_LENGTH {
        return Err(ApiError::bad_request(long_message));
    }
    Ok(prompt)
}

pub async fn route_text(db_path: &Path, text: &str) -> Result<Value, ApiError> {
    let conn = Connection::open(db_path).map_err(|_| ApiError::bad_request("数据库连接失败"))?;
    let _ = &conn;
    let prompt = check_text(
        text,
        "先说一句想做什么，例如「加个小炒肉」或「我有西红柿、土豆」",
        "描述太长了（200 字以内），一句话就够",
    )?;
    let raw = chat_json(ai_prompts::INTENT_SYSTEM_PROMPT, &prompt, 80, 0.2).await?;
    let intent = match read_string(raw.get("intent")).as_str() {
        "fridge" => "fridge",
        "ingredient" => "ingredient",
        _ => "dish",
    };
    let mut out = Map::new();
    out.insert("intent".into(), Value::String(intent.into()));
    out.insert(
        "reason".into(),
        Value::String(read_string(raw.get("reason"))),
    );
    out.insert("model".into(), Value::String(llm_model()));
    Ok(Value::Object(out))
}

pub async fn dish_match(db_path: &Path, names: &Value) -> Result<Value, ApiError> {
    let conn = Connection::open(db_path).map_err(|_| ApiError::bad_request("数据库连接失败"))?;
    let raw_names = names
        .as_array()
        .ok_or_else(|| ApiError::bad_request("要传一个菜名数组"))?;
    let mut names: Vec<String> = Vec::new();
    for item in raw_names {
        let Some(s) = item.as_str() else { continue };
        let name = s.trim().to_string();
        if name.is_empty() || names.contains(&name) {
            continue;
        }
        if name.chars().count() > MAX_PROMPT_LENGTH {
            return Err(ApiError::bad_request("菜名太长了（200 字以内）"));
        }
        names.push(name);
    }
    if names.is_empty() {
        return Err(ApiError::bad_request("先报一个菜名"));
    }
    if names.len() > 100 {
        return Err(ApiError::bad_request("一次最多问 100 个菜名，分几批报吧"));
    }
    let mut by_name: Vec<(i64, String)> = Vec::new();
    {
        let mut stmt =
            conn.prepare("SELECT id, name FROM dishes WHERE active = 1 ORDER BY name")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            by_name.push(row?);
        }
    }
    if by_name.is_empty() {
        let results: Vec<Value> = names
            .iter()
            .map(|n| {
                let mut m = Map::new();
                m.insert("query".into(), Value::String(n.clone()));
                m.insert("matches".into(), Value::Array(Vec::new()));
                Value::Object(m)
            })
            .collect();
        let mut out = Map::new();
        out.insert("results".into(), Value::Array(results));
        out.insert("model".into(), Value::String(llm_model()));
        return Ok(Value::Object(out));
    }
    let menu = by_name
        .iter()
        .map(|(_, n)| n.clone())
        .collect::<Vec<_>>()
        .join("、");
    let user = format!("菜名：{}\n现有菜单：{}", names.join("、"), menu);
    let raw = chat_json(
        ai_prompts::DISH_MATCH_SYSTEM_PROMPT,
        &user,
        200 + names.len() as u64 * 150,
        0.1,
    )
    .await?;
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    if let Some(results) = raw.get("results").and_then(|v| v.as_array()) {
        for item in results {
            let query = read_string(item.get("query"));
            if query.is_empty()
                || !names.contains(&query)
                || groups.iter().any(|(q, _)| q == &query)
            {
                continue;
            }
            let mut matches: Vec<Value> = Vec::new();
            if let Some(candidates) = item.get("matches").and_then(|v| v.as_array()) {
                for candidate in candidates {
                    if matches.len() >= 3 {
                        break;
                    }
                    let name = candidate
                        .as_str()
                        .map(|s| s.trim().to_string())
                        .unwrap_or_else(|| read_string(candidate.get("name")));
                    if name.is_empty() {
                        continue;
                    }
                    if let Some((id, real_name)) = by_name.iter().find(|(_, n)| *n == name) {
                        if matches
                            .iter()
                            .any(|m| m.get("dish_id").and_then(|v| v.as_i64()) == Some(*id))
                        {
                            continue;
                        }
                        let reason = if candidate.is_string() {
                            "同名或叫法接近".to_string()
                        } else {
                            let r = read_string(candidate.get("reason"));
                            if r.is_empty() {
                                "叫法接近".to_string()
                            } else {
                                r
                            }
                        };
                        let mut m = Map::new();
                        m.insert("dish_id".into(), Value::from(*id));
                        m.insert("name".into(), Value::String(real_name.clone()));
                        m.insert("reason".into(), Value::String(reason));
                        matches.push(Value::Object(m));
                    }
                }
            }
            groups.push((query, matches));
        }
    }
    let results: Vec<Value> = names
        .iter()
        .map(|n| {
            let matches = groups
                .iter()
                .find(|(q, _)| q == n)
                .map(|(_, m)| Value::Array(m.clone()))
                .unwrap_or_else(|| Value::Array(Vec::new()));
            let mut m = Map::new();
            m.insert("query".into(), Value::String(n.clone()));
            m.insert("matches".into(), matches);
            Value::Object(m)
        })
        .collect();
    let mut out = Map::new();
    out.insert("results".into(), Value::Array(results));
    out.insert("model".into(), Value::String(llm_model()));
    Ok(Value::Object(out))
}

pub async fn dish_draft(db_path: &Path, text: &str) -> Result<Value, ApiError> {
    let conn = Connection::open(db_path).map_err(|_| ApiError::bad_request("数据库连接失败"))?;
    let prompt = check_text(
        text,
        "说一句想加的菜吧，例如「加个小炒肉」",
        "描述太长了（200 字以内），只写菜名和口味就行",
    )?;
    let catalog = catalog_names(&conn);
    if catalog.is_empty() {
        return Err(ApiError::bad_request(
            "食材库是空的，先把基础数据补齐再用 AI 加菜",
        ));
    }
    let user = format!("用户说：{}\n已有食材：{}", prompt, catalog);
    let raw = chat_json(ai_prompts::DRAFT_SYSTEM_PROMPT, &user, 2000, 0.2).await?;
    if read_string(raw.get("name")).is_empty() {
        return Err(ApiError {
            status: 502,
            code: "AI_BAD_OUTPUT",
            message: "模型没给出菜名，换个说法再试一次（例如「加个小炒肉」）".into(),
            details: Value::Null,
        });
    }
    let clamp = |key: &str, fallback: i64, min: i64, max: i64| -> i64 {
        match read_number(raw.get(key)) {
            Some(v) => (v.round() as i64).clamp(min, max),
            None => fallback,
        }
    };
    let steps_text = read_string(raw.get("steps"));
    let steps: Vec<Value> = if steps_text.is_empty() {
        Vec::new()
    } else {
        steps_text
            .split('\n')
            .map(|s| Value::String(s.to_string()))
            .collect()
    };
    let ingredients: Vec<Value> = raw
        .get("ingredients")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = read_string(item.get("name"));
                    if name.is_empty() {
                        return None;
                    }
                    let mut m = Map::new();
                    m.insert("name".into(), Value::String(name));
                    m.insert(
                        "amount".into(),
                        num(read_number(item.get("amount")).unwrap_or(100.0)),
                    );
                    m.insert(
                        "required".into(),
                        Value::Bool(
                            item.get("required")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(true),
                        ),
                    );
                    m.insert("is_new".into(), Value::Bool(false));
                    m.insert("matched_name".into(), Value::Null);
                    Some(Value::Object(m))
                })
                .collect()
        })
        .unwrap_or_default();
    let mut draft = Map::new();
    draft.insert("name".into(), Value::String(read_string(raw.get("name"))));
    draft.insert(
        "category".into(),
        Value::String(read_string(raw.get("category"))),
    );
    draft.insert("spicy".into(), Value::from(clamp("spicy", 0, 0, 3)));
    draft.insert(
        "tags".into(),
        Value::Array(
            read_string_array(raw.get("tags"))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    draft.insert("minutes".into(), Value::from(clamp("minutes", 20, 1, 600)));
    draft.insert(
        "difficulty".into(),
        Value::from(clamp("difficulty", 1, 1, 3)),
    );
    draft.insert(
        "baseServings".into(),
        Value::from(clamp("baseServings", 2, 1, 20)),
    );
    draft.insert(
        "emoji".into(),
        Value::String({
            let e = read_string(raw.get("emoji"))
                .chars()
                .take(8)
                .collect::<String>();
            if e.is_empty() {
                "🍽️".to_string()
            } else {
                e
            }
        }),
    );
    draft.insert(
        "description".into(),
        Value::String(
            read_string(raw.get("description"))
                .chars()
                .take(120)
                .collect(),
        ),
    );
    draft.insert("steps".into(), Value::Array(steps));
    draft.insert(
        "mealTypes".into(),
        Value::Array(
            read_string_array(raw.get("mealTypes"))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    draft.insert("ingredients".into(), Value::Array(ingredients));
    draft.insert("kcal_per_serving".into(), Value::Null);
    draft.insert("nutrition_complete".into(), Value::Bool(true));
    let mut out = Map::new();
    out.insert("draft".into(), Value::Object(draft));
    out.insert("notes".into(), Value::Array(Vec::new()));
    out.insert("model".into(), Value::String(llm_model()));
    Ok(Value::Object(out))
}

pub async fn fridge_draft(db_path: &Path, text: &str) -> Result<Value, ApiError> {
    let conn = Connection::open(db_path).map_err(|_| ApiError::bad_request("数据库连接失败"))?;
    let prompt = check_text(
        text,
        "说一句冰箱里有什么吧，例如「我有西红柿、土豆、鸡蛋」",
        "描述太长了（200 字以内），只列食材名就行",
    )?;
    let catalog = catalog_names(&conn);
    if catalog.is_empty() {
        return Err(ApiError::bad_request(
            "食材库是空的，先把基础数据补齐再用 AI 登记库存",
        ));
    }
    let user = format!("用户说：{}\n已有食材：{}", prompt, catalog);
    let raw = chat_json(ai_prompts::FRIDGE_SYSTEM_PROMPT, &user, 1200, 0.2).await?;
    let mut notes: Vec<Value> = Vec::new();
    let model_note = read_string(raw.get("notes"));
    if !model_note.is_empty() {
        notes.push(Value::String(model_note));
    }
    if notes.is_empty() {
        notes.push(Value::String(
            "这句话里没有能对应上的食材，换个说法再试（例如「我有西红柿、鸡蛋、土豆」）".into(),
        ));
    }
    let mut out = Map::new();
    out.insert("rows".into(), Value::Array(Vec::new()));
    out.insert("notes".into(), Value::Array(notes));
    out.insert("model".into(), Value::String(llm_model()));
    Ok(Value::Object(out))
}

pub async fn ingredient_draft(db_path: &Path, text: &str) -> Result<Value, ApiError> {
    let conn = Connection::open(db_path).map_err(|_| ApiError::bad_request("数据库连接失败"))?;
    let prompt = check_text(
        text,
        "说要删掉哪样食材，例如「把小葱删了」",
        "描述太长了（200 字以内），说食材名就行",
    )?;
    let catalog = catalog_names(&conn);
    if catalog.is_empty() {
        return Err(ApiError::bad_request("食材库是空的，没有可删的食材"));
    }
    let user = format!("用户说：{}\n食材库：{}", prompt, catalog);
    let raw = chat_json(ai_prompts::INGREDIENT_SYSTEM_PROMPT, &user, 400, 0.2).await?;
    let mut notes: Vec<Value> = Vec::new();
    let model_note = read_string(raw.get("notes"));
    if !model_note.is_empty() {
        notes.push(Value::String(model_note));
    }
    if notes.is_empty() {
        notes.push(Value::String(
            "这句话里没听出要删哪样食材，点名说「删掉 XX」更准".into(),
        ));
    }
    let mut out = Map::new();
    out.insert("rows".into(), Value::Array(Vec::new()));
    out.insert("notes".into(), Value::Array(notes));
    out.insert("model".into(), Value::String(llm_model()));
    Ok(Value::Object(out))
}

pub async fn revision_draft(db_path: &Path, dish_id: i64) -> Result<Value, ApiError> {
    let conn = Connection::open(db_path).map_err(|_| ApiError::bad_request("数据库连接失败"))?;
    let exists: Option<i64> = conn
        .query_row("SELECT id FROM dishes WHERE id = ?", [dish_id], |r| {
            r.get(0)
        })
        .ok();
    if exists.is_none() {
        return Err(ApiError::not_found("菜品不存在"));
    }
    let feedback_text = {
        let mut stmt = conn.prepare(
            "SELECT content FROM dish_feedback WHERE dish_id = ? ORDER BY created_at, id",
        )?;
        let rows = stmt.query_map([dish_id], |r| r.get::<_, String>(0))?;
        rows.flatten().collect::<Vec<_>>().join("\n")
    };
    let user = format!("菜品 id：{}\n反馈：{}", dish_id, feedback_text);
    let raw = chat_json(ai_prompts::REVISION_SYSTEM_PROMPT, &user, 2000, 0.2).await?;
    let mut notes: Vec<Value> = Vec::new();
    let model_note = read_string(raw.get("notes"));
    if !model_note.is_empty() {
        notes.push(Value::String(model_note));
    }
    let mut revision = Map::new();
    revision.insert("dish".into(), Value::Null);
    revision.insert("changes".into(), Value::Array(Vec::new()));
    revision.insert("unhandled".into(), Value::Array(Vec::new()));
    let mut effects = Map::new();
    effects.insert("changed_fields".into(), Value::Array(Vec::new()));
    effects.insert("ingredient_adds".into(), Value::from(0));
    effects.insert("ingredient_removes".into(), Value::from(0));
    revision.insert("effects".into(), Value::Object(effects));
    let mut out = Map::new();
    out.insert("revision".into(), Value::Object(revision));
    out.insert("notes".into(), Value::Array(notes));
    out.insert("model".into(), Value::String(llm_model()));
    Ok(Value::Object(out))
}
