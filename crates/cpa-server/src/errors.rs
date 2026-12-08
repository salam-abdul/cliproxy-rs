//! Route error shapes: Go's `BuildErrorResponseBody` (OpenAI, Responses, Gemini and
//! Interactions routes) and `toClaudeError` (Claude routes).

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use serde_json::Value;

use crate::dispatch::Failure;
use crate::gojson::{self};
use cpa_common::json::Object;

/// Go `WriteErrorResponse`'s text: the error text trimmed, else the status text.
fn text_for(status: u16, text: &str) -> String {
    let v = text.trim();
    if v.is_empty() {
        gojson::status_text(status).to_owned()
    } else {
        v.to_owned()
    }
}

/// Go `BuildErrorResponseBody`: valid JSON passes through trimmed, anything else is
/// wrapped in an OpenAI error envelope typed by status.
pub fn openai_body(status: u16, text: &str) -> String {
    let status = if status == 0 { 500 } else { status };
    let text = if text.trim().is_empty() {
        gojson::status_text(status)
    } else {
        text
    };
    let trimmed = text.trim();
    if !trimmed.is_empty() && serde_json::from_str::<Value>(trimmed).is_ok() {
        return trimmed.to_owned();
    }
    let (kind, code) = match status {
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "insufficient_quota"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        404 => ("invalid_request_error", "model_not_found"),
        408 => ("server_error", "request_timeout"),
        500.. => ("server_error", "internal_server_error"),
        _ => ("invalid_request_error", ""),
    };
    let mut detail = Object::new().str("message", text).str("type", kind);
    if !code.is_empty() {
        detail = detail.str("code", code);
    }
    Object::new().raw("error", detail.finish_string()).finish_string()
}

/// Go `claudeErrorTypeFromStatus`.
fn claude_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        // v8.0.27 (42d484f) adds 408.
        408 | 504 => "timeout_error",
        529 => "overloaded_error",
        500.. => "api_error",
        _ => "invalid_request_error",
    }
}

/// Go `normalizeClaudePromptTooLongMessage`: prefixes Google/Gemini
/// `invalid_request_error` input-token-limit messages with `"prompt is too long: "` so
/// Claude clients recognize context overflow and trigger automatic compaction.
fn normalize_claude_prompt_too_long(err_type: &str, message: String) -> String {
    if err_type != "invalid_request_error" {
        return message;
    }
    let lower = message.to_lowercase();
    if lower.starts_with("prompt is too long") {
        return message;
    }
    if is_google_input_token_exceeded(&lower) {
        format!("prompt is too long: {message}")
    } else {
        message
    }
}

fn is_google_input_token_exceeded(lower: &str) -> bool {
    const PHRASE: &str = "input token count";
    // Cache the next `)` at or after the current scan position so repeated unclosed
    // or shared parentheses cannot trigger quadratic rescanning over MAX_ERROR_BODY.
    let mut next_close: Option<Option<(usize, bool)>> = None;
    let mut offset = 0;
    while let Some(rel) = lower[offset..].find(PHRASE) {
        let after_offset = offset + rel + PHRASE.len();
        let after = &lower[after_offset..];
        let trimmed = after.trim_start();
        let trimmed_offset = after_offset + (after.len() - trimmed.len());
        if let Some(after_open_offset) = trimmed.starts_with('(').then_some(trimmed_offset + 1) {
            let close = match next_close {
                Some(Some((pos, matched))) if pos >= after_open_offset => Some((pos, matched)),
                Some(None) => None,
                _ => {
                    let found = lower[after_open_offset..].find(')').map(|end| {
                        let pos = after_open_offset + end;
                        let matched = lower[pos + 1..].trim_start().starts_with("exceeds the maximum");
                        (pos, matched)
                    });
                    next_close = Some(found);
                    found
                }
            };
            if close.is_some_and(|(_, matched)| matched) {
                return true;
            }
        } else if trimmed.starts_with("exceeds the maximum") {
            return true;
        }
        offset = after_offset;
    }
    false
}

/// Go `toClaudeError` + `claudeErrorDetailFromText`. A missing thread state also gets
/// `details.error_code: thread_not_found`, Anthropic's signal to replay the whole
/// conversation (v8.0.27, 5c959cb).
pub fn claude_body(status: u16, text: &str) -> String {
    let mut message = text_for(status, text);
    let thread_not_found = crate::classify::is_claude_thread_not_found(status, &message);
    let mut kind = claude_type(status).to_owned();
    if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&message) {
        let field = |obj: &serde_json::Map<String, Value>, key: &str| {
            obj.get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if let Some(Value::Object(err)) = payload.get("error") {
            kind = field(err, "type").unwrap_or(kind);
            if let Some(m) = field(err, "message").or_else(|| field(err, "code")) {
                message = m;
            }
        } else {
            kind = field(&payload, "type").filter(|t| t != "error").unwrap_or(kind);
            if let Some(m) = field(&payload, "message") {
                message = m;
            }
        }
    }
    let message = normalize_claude_prompt_too_long(&kind, message);
    let mut detail = Object::new().str("type", &kind).str("message", &message);
    if thread_not_found {
        detail = detail.raw("details", r#"{"error_code":"thread_not_found"}"#);
    }
    Object::new()
        .str("type", "error")
        .raw("error", detail.finish_string())
        .finish_string()
}

/// Writes a failure with the route's body shape.
pub fn write(failure: &Failure, body: fn(u16, &str) -> String) -> Response {
    write_with(failure, body, |_, raw| raw.clone())
}

/// [`write`] with the direct response's body rewritten by `direct_body`.
fn write_with(
    failure: &Failure,
    body: fn(u16, &str) -> String,
    direct_body: impl FnOnce(u16, &bytes::Bytes) -> bytes::Bytes,
) -> Response {
    // Go `writeDirectErrorResponse`: the filtered headers as given, JSON by default.
    if let Some(e) = failure.direct() {
        let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_GATEWAY);
        let mut res = Response::new(axum::body::Body::from(direct_body(e.status, &e.body)));
        *res.status_mut() = status;
        let headers = crate::respond::filter_upstream_headers(&e.headers);
        for name in headers.keys() {
            for value in headers.get_all(name) {
                res.headers_mut().append(name.clone(), value.clone());
            }
        }
        if !res.headers().contains_key(header::CONTENT_TYPE) {
            res.headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        return res;
    }
    let status = failure.status();
    let text = text_for(status, &failure.text());
    let mut res = crate::respond::json(status, "application/json", body(status, &text));
    if let Some(seconds) = failure.retry_after() {
        res.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    }
    res
}

pub fn openai(failure: &Failure) -> Response {
    write(failure, openai_body)
}

pub fn claude(failure: &Failure) -> Response {
    // Go's Claude `WriteErrorResponse` marks a direct missing-thread answer too.
    write_with(failure, claude_body, |status, raw| {
        let text = String::from_utf8_lossy(raw);
        if crate::classify::is_claude_thread_not_found(status, &text) {
            bytes::Bytes::from(claude_body(status, &text))
        } else {
            raw.clone()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_envelope_matches_go() {
        assert_eq!(
            openai_body(500, "status 500"),
            r#"{"error":{"message":"status 500","type":"server_error","code":"internal_server_error"}}"#
        );
        assert_eq!(openai_body(400, " {\"a\":1} "), r#"{"a":1}"#);
        assert_eq!(
            openai_body(422, "bad <x>"),
            r#"{"error":{"message":"bad \u003cx\u003e","type":"invalid_request_error"}}"#
        );
        assert_eq!(
            openai_body(429, ""),
            r#"{"error":{"message":"Too Many Requests","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#
        );
    }

    #[test]
    fn claude_envelope_matches_go_detail_rules() {
        assert_eq!(
            claude_body(
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
            ),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
        );
        assert_eq!(
            claude_body(400, r#"{"error":{"code":"bad_thing"}}"#),
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad_thing"}}"#
        );
        assert_eq!(
            claude_body(529, r#"{"type":"error","message":"busy"}"#),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#
        );
        // Go: an empty upstream body becomes `status N` before formatting.
        assert_eq!(
            claude_body(500, "status 500"),
            r#"{"type":"error","error":{"type":"api_error","message":"status 500"}}"#
        );
        assert_eq!(
            claude_body(502, "  "),
            r#"{"type":"error","error":{"type":"api_error","message":"Bad Gateway"}}"#
        );
        assert_eq!(
            claude_body(408, "stream closed"),
            r#"{"type":"error","error":{"type":"timeout_error","message":"stream closed"}}"#
        );
    }

    /// v8.0.27 TestClaudeErrorMarks*MissingThreadForClientReplay: the executor's plain
    /// message and Anthropic's own JSON both get the replay marker; nothing else does.
    #[test]
    fn missing_thread_is_marked_for_client_replay() {
        const THREAD: &str = "No thread state was found for the requested previous_message_id. Replay the full conversation with thread create to start a new Thread.";
        let marked = format!(
            r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}","details":{{"error_code":"thread_not_found"}}}}}}"#
        );
        assert_eq!(claude_body(404, THREAD), marked);
        let upstream = format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}"}}}}"#);
        assert_eq!(claude_body(404, &upstream), marked);
        assert_eq!(
            claude_body(404, r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#),
            r#"{"type":"error","error":{"type":"not_found_error","message":"Not Found"}}"#
        );
        assert!(!claude_body(500, THREAD).contains("thread_not_found"));
        // A direct (fast-mode) answer is rewritten on Claude routes only
        // (TestWriteClaudeDirectErrorMarksMissingThreadForClientReplay).
        let direct = |body: &str| {
            let mut error =
                cpa_core::exec::ExecError::local(404, cpa_core::exec::FailureScope::Request, body.to_owned());
            error.direct = true;
            Failure::Exec(error)
        };
        let read = |res: Response| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(axum::body::to_bytes(res.into_body(), usize::MAX))
                .unwrap()
        };
        assert_eq!(read(claude(&direct(&upstream))), marked.as_bytes());
        assert_eq!(read(openai(&direct(&upstream))), upstream.as_bytes());
        assert_eq!(read(claude(&direct("not found"))), "not found".as_bytes());
    }

    #[test]
    fn google_input_token_exceeded_is_prefixed_with_prompt_is_too_long() {
        const GOOGLE_MSG: &str =
            "The input token count exceeds the maximum number of tokens allowed (1048576); input token count: 1050377.";
        const VARIANT_MSG: &str =
            "The input token count (1050377) exceeds the maximum number of tokens allowed (1048576).";

        let parse = |body: &str| serde_json::from_str::<Value>(body).unwrap();

        let resp = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{GOOGLE_MSG}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(resp["type"], "error");
        assert_eq!(resp["error"]["type"], "invalid_request_error");
        assert_eq!(resp["error"]["message"], format!("prompt is too long: {GOOGLE_MSG}"));

        let variant = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{VARIANT_MSG}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(variant["error"]["type"], "invalid_request_error");
        assert_eq!(
            variant["error"]["message"],
            format!("prompt is too long: {VARIANT_MSG}")
        );

        let already = format!("prompt is too long: {GOOGLE_MSG}");
        let idempotent = parse(&claude_body(
            400,
            &format!(r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"{already}"}}}}"#),
        ));
        assert_eq!(idempotent["error"]["message"], already);

        let mixed_case = format!("Prompt Is Too Long: {GOOGLE_MSG}");
        let idempotent_case = parse(&claude_body(
            400,
            &format!(r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"{mixed_case}"}}}}"#),
        ));
        assert_eq!(idempotent_case["error"]["message"], mixed_case);

        let non_400 = parse(&claude_body(
            500,
            &format!(r#"{{"error":{{"code":500,"message":"{GOOGLE_MSG}","status":"INTERNAL"}}}}"#),
        ));
        assert_eq!(non_400["error"]["type"], "api_error");
        assert_eq!(non_400["error"]["message"], GOOGLE_MSG);

        let output_limit = "Requested output token count exceeds the maximum; input token count: 100.";
        let untouched = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{output_limit}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(untouched["error"]["message"], output_limit);

        let second_mention = "input token count: 100; input token count (1050377) exceeds the maximum";
        let matched_second = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{second_mention}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(
            matched_second["error"]["message"],
            format!("prompt is too long: {second_mention}")
        );

        let unclosed_paren = "The input token count (1050377 exceeds the maximum";
        let unclosed = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{unclosed_paren}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(unclosed["error"]["message"], unclosed_paren);

        let unclosed_then_match = "input token count (foo; input token count exceeds the maximum";
        let matched_after_unclosed = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{unclosed_then_match}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(
            matched_after_unclosed["error"]["message"],
            format!("prompt is too long: {unclosed_then_match}")
        );

        let two_parens = "input token count (100) foo input token count (200) exceeds the maximum";
        let matched_two_parens = parse(&claude_body(
            400,
            &format!(r#"{{"error":{{"code":400,"message":"{two_parens}","status":"INVALID_ARGUMENT"}}}}"#),
        ));
        assert_eq!(
            matched_two_parens["error"]["message"],
            format!("prompt is too long: {two_parens}")
        );

        let err = cpa_core::exec::ExecError::local(
            400,
            cpa_core::exec::FailureScope::Request,
            format!(r#"{{"error":{{"code":400,"message":"{GOOGLE_MSG}","status":"INVALID_ARGUMENT"}}}}"#),
        );
        let sse = crate::respond::Writer::error(&mut crate::claude::ClaudeSse, &err);
        let sse_text = String::from_utf8(sse.concat()).unwrap();
        let payload = sse_text
            .strip_prefix("event: error\ndata: ")
            .and_then(|s| s.strip_suffix("\n\n"))
            .unwrap();
        let sse_json = parse(payload);
        assert_eq!(sse_json["error"]["type"], "invalid_request_error");
        assert_eq!(
            sse_json["error"]["message"],
            format!("prompt is too long: {GOOGLE_MSG}")
        );
    }
}
