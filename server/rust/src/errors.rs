//! 统一错误形状：{"error":{"code","message","details"}}，状态码与 Node 的 ApiError 一致。

use serde_json::{Map, Value};

pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub details: Value,
}

impl ApiError {
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            code: "BAD_REQUEST",
            message: message.into(),
            details: Value::Null,
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            status: 404,
            code: "NOT_FOUND",
            message: message.into(),
            details: Value::Null,
        }
    }

    pub fn conflict(code: &'static str, message: impl Into<String>, details: Value) -> Self {
        Self {
            status: 409,
            code,
            message: message.into(),
            details,
        }
    }

    pub fn body(&self) -> Value {
        let mut err = Map::new();
        err.insert("code".into(), Value::String(self.code.to_string()));
        err.insert("message".into(), Value::String(self.message.clone()));
        err.insert("details".into(), self.details.clone());
        let mut root = Map::new();
        root.insert("error".into(), Value::Object(err));
        Value::Object(root)
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        // 唯一约束在业务层会转成 409；走到这里的都是意外，按 500 处理
        Self {
            status: 500,
            code: "INTERNAL",
            message: "服务出了点问题，请稍后再试".to_string(),
            details: Value::String(e.to_string()),
        }
    }
}
