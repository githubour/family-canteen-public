//! 语音转写：multipart 解析 + 转发语音网关。对应 voiceService.ts / routes/voice.ts。

use serde_json::Value;

use crate::errors::ApiError;

pub const VOICE_COPY_UNCONFIGURED: &str = "语音服务暂时不可用，可以直接打字";
pub const VOICE_COPY_UNAUTHORIZED: &str = "语音服务未授权，请联系维护者";
pub const VOICE_COPY_TOO_LONG: &str = "说话太长了，10 秒以内再说一次";
pub const VOICE_COPY_UNRECOGNIZED: &str = "没听清，再说一次，或者直接打字";
pub const VOICE_COPY_BUSY: &str = "语音服务忙，等几秒再试";
pub const VOICE_COPY_UNAVAILABLE: &str = "语音服务暂时不可用，可以直接打字";

pub struct AudioFile {
    pub name: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

pub fn is_voice_enabled() -> bool {
    !std::env::var("VOICEGW_TOKEN")
        .unwrap_or_default()
        .trim()
        .is_empty()
}

fn base_url() -> String {
    let raw = std::env::var("VOICEGW_URL").unwrap_or_default();
    let trimmed = raw.trim();
    let url = if trimmed.is_empty() {
        "http://192.168.1.10:8644"
    } else {
        trimmed
    };
    url.trim_end_matches('/').to_string()
}

const CONTAINERS: [&str; 10] = [
    "wav", "mp3", "m4a", "mp4", "aac", "ogg", "oga", "opus", "webm", "flac",
];

pub fn container_for(file: &AudioFile) -> String {
    let from_name = file.name.rsplit('.').next().unwrap_or("").to_lowercase();
    if CONTAINERS.contains(&from_name.as_str()) {
        return from_name;
    }
    let mime = file.mime.to_lowercase();
    if mime.contains("webm") {
        "webm".into()
    } else if mime.contains("mp4") || mime.contains("m4a") || mime.contains("aac") {
        "m4a".into()
    } else if mime.contains("ogg") || mime.contains("opus") {
        "ogg".into()
    } else if mime.contains("wav") {
        "wav".into()
    } else if mime.contains("mpeg") || mime.contains("mp3") {
        "mp3".into()
    } else {
        "webm".into()
    }
}

/// 从 multipart/form-data 里取 `file` 字段（不引入 multipart 依赖）
pub fn parse_multipart(content_type: &str, body: &[u8]) -> Result<AudioFile, ApiError> {
    let boundary = content_type
        .split(';')
        .map(|part| part.trim())
        .find_map(|part| part.strip_prefix("boundary="))
        .map(|b| b.trim_matches('"').to_string())
        .ok_or_else(|| ApiError::bad_request(VOICE_COPY_UNRECOGNIZED))?;
    let marker = format!("--{boundary}").into_bytes();
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    while let Some(pos) = find_subslice(&body[start..], &marker) {
        let begin = start + pos + marker.len();
        if begin + 2 > body.len() || &body[begin..begin + 2] == b"--" {
            break;
        }
        let mut content_start = begin + 2;
        while content_start < body.len()
            && (body[content_start] == b'\r' || body[content_start] == b'\n')
        {
            content_start += 1;
        }
        start = content_start;
        if let Some(next) = find_subslice(&body[start..], &marker) {
            let mut end = start + next;
            // 去掉分隔前的 CRLF
            while end > content_start && (body[end - 1] == b'\r' || body[end - 1] == b'\n') {
                end -= 1;
            }
            parts.push(&body[content_start..end]);
            start += next;
        } else {
            break;
        }
    }
    for part in parts {
        let Some(header_end) = find_subslice(part, b"\r\n\r\n") else {
            continue;
        };
        let header = String::from_utf8_lossy(&part[..header_end]);
        let content = &part[header_end + 4..];
        if !header.contains("name=\"file\"") {
            continue;
        }
        let name = header
            .lines()
            .find_map(|line| {
                let lower = line.to_lowercase();
                let idx = lower.find("filename=\"")?;
                let rest = &line[idx + 10..];
                Some(rest.trim_end_matches('"').to_string())
            })
            .unwrap_or_default();
        let mime = header
            .lines()
            .find_map(|line| {
                let lower = line.to_lowercase();
                if lower.starts_with("content-type:") {
                    Some(line[13..].trim().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        if content.is_empty() {
            return Err(ApiError::bad_request(VOICE_COPY_UNRECOGNIZED));
        }
        return Ok(AudioFile {
            name,
            mime,
            bytes: content.to_vec(),
        });
    }
    Err(ApiError::bad_request(VOICE_COPY_UNRECOGNIZED))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

fn upstream_error(status: u16) -> ApiError {
    match status {
        401 | 403 => ApiError {
            status,
            code: "VOICE_UNAUTHORIZED",
            message: VOICE_COPY_UNAUTHORIZED.into(),
            details: Value::Null,
        },
        413 => ApiError {
            status: 413,
            code: "VOICE_TOO_LONG",
            message: VOICE_COPY_TOO_LONG.into(),
            details: Value::Null,
        },
        429 => ApiError {
            status: 429,
            code: "VOICE_BUSY",
            message: VOICE_COPY_BUSY.into(),
            details: Value::Null,
        },
        504 => ApiError {
            status: 504,
            code: "VOICE_UPSTREAM_TIMEOUT",
            message: VOICE_COPY_UNAVAILABLE.into(),
            details: Value::Null,
        },
        400 | 415 => ApiError {
            status: 400,
            code: "VOICE_UNRECOGNIZED",
            message: VOICE_COPY_UNRECOGNIZED.into(),
            details: Value::Null,
        },
        _ => ApiError {
            status: 502,
            code: "VOICE_UPSTREAM_UNAVAILABLE",
            message: VOICE_COPY_UNAVAILABLE.into(),
            details: Value::Null,
        },
    }
}

fn multipart_body(file: &AudioFile) -> (String, Vec<u8>) {
    let boundary = "----mealtime-voice-boundary";
    let container = container_for(file);
    let mut out: Vec<u8> = Vec::new();
    let push = |out: &mut Vec<u8>, text: &str| out.extend_from_slice(text.as_bytes());
    push(&mut out, &format!("--{boundary}\r\n"));
    push(
        &mut out,
        &format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"speech.{container}\"\r\n"
        ),
    );
    push(&mut out, "Content-Type: application/octet-stream\r\n\r\n");
    out.extend_from_slice(&file.bytes);
    push(&mut out, "\r\n");
    for (name, value) in [
        ("model", "voicegw-stt"),
        ("language", "zh-CN"),
        ("response_format", "json"),
    ] {
        push(&mut out, &format!("--{boundary}\r\n"));
        push(
            &mut out,
            &format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n"),
        );
        push(&mut out, value);
        push(&mut out, "\r\n");
    }
    push(&mut out, &format!("--{boundary}--\r\n"));
    (format!("multipart/form-data; boundary={boundary}"), out)
}

pub async fn transcribe(file: AudioFile) -> Result<String, ApiError> {
    let token = std::env::var("VOICEGW_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        return Err(ApiError {
            status: 503,
            code: "VOICE_NOT_CONFIGURED",
            message: VOICE_COPY_UNCONFIGURED.into(),
            details: Value::Null,
        });
    }
    let (content_type, body) = multipart_body(&file);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| ApiError {
            status: 502,
            code: "VOICE_UPSTREAM_UNAVAILABLE",
            message: VOICE_COPY_UNAVAILABLE.into(),
            details: Value::Null,
        })?;
    let response = client
        .post(format!("{}/v1/audio/transcriptions", base_url()))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", content_type)
        .body(body)
        .send()
        .await
        .map_err(|_| ApiError {
            status: 502,
            code: "VOICE_UPSTREAM_UNAVAILABLE",
            message: VOICE_COPY_UNAVAILABLE.into(),
            details: Value::Null,
        })?;
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(upstream_error(status));
    }
    let parsed: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return Err(ApiError {
                status: 502,
                code: "VOICE_UPSTREAM_UNAVAILABLE",
                message: VOICE_COPY_UNAVAILABLE.into(),
                details: Value::Null,
            })
        }
    };
    let value = parsed
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if value.is_empty() {
        return Err(ApiError {
            status: 400,
            code: "VOICE_UNRECOGNIZED",
            message: VOICE_COPY_UNRECOGNIZED.into(),
            details: Value::Null,
        });
    }
    Ok(value)
}
