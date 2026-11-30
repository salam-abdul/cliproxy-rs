//! Go's Antigravity credits fallback through the real router, runtime and executor
//! (sdk/cliproxy/auth antigravity_credits_test.go
//! TestManagerExecuteStream_AntigravityCreditsFallbackAfterBootstrap429): a Claude-model
//! request whose normal attempt ends on quota is tried again on the Antigravity
//! credential with credits enabled; other models and a disabled switch end on the 429.
//! The upstream is a local mock reached through the credential's `base_url`.

use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use cpa_core::config::Config;
use cpa_exec::Executors;
use cpa_exec::claude::ClaudeExecutor;
use cpa_server::router;

/// Path with query and body of every upstream request.
type Seen = Mutex<Vec<(String, String)>>;

const QUOTA: &str = r#"{"error":{"code":429,"message":"You have exhausted your capacity on this model.","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"3600s"}]}}"#;
const INVALID: &str =
    r#"{"error":{"code":400,"message":"Request contains an invalid argument.","status":"INVALID_ARGUMENT"}}"#;
const ANSWER: &str = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"paid with credits"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":7},"modelVersion":"claude-sonnet-4-6","responseId":"msg-credits"},"traceId":"t"}"#;

/// The executor's credits lookup: every credential has credits. A lookup answer without
/// `paidTier.availableCredits` would mark the credential as having none and drop it from
/// the credits candidates, depending on when the background lookup lands.
const CREDITS: &str = r#"{"paidTier":{"id":"g1-pro-tier","availableCredits":[{"creditType":"GOOGLE_ONE_AI","creditAmount":"100","minimumCreditAmountForUsage":"1"}]}}"#;

/// Records the request and returns its body, or `None` for a credits lookup.
async fn record(seen: &Seen, req: Request) -> Option<String> {
    let path = req.uri().path_and_query().map(|p| p.to_string()).unwrap_or_default();
    let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    seen.lock().unwrap().push((path.clone(), body.clone()));
    if path.contains("loadCodeAssist") {
        return None;
    }
    Some(body)
}

fn credits_lookup() -> Response {
    ([("content-type", "application/json")], CREDITS).into_response()
}

/// Quota-exhausted until a request asks for credits.
async fn upstream(State(seen): State<Arc<Seen>>, req: Request) -> Response {
    let Some(body) = record(&seen, req).await else {
        return credits_lookup();
    };
    if !body.contains(r#""enabledCreditTypes":["GOOGLE_ONE_AI"]"#) {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            [("content-type", "application/json")],
            QUOTA,
        )
            .into_response();
    }
    let sse = format!("data: {ANSWER}\r\n\r\n");
    ([("content-type", "text/event-stream")], sse).into_response()
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// A private `auth-dir`, so nothing reads or writes the user's `~/.cli-proxy-api`.
fn auth_dir(id: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("cpa-{id}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn proxy(credits: bool, id: &str) -> (String, Arc<Seen>) {
    proxy_with(credits, &[id], upstream).await
}

/// The proxy over Antigravity credentials `ids`, all served by the mock `handler`.
async fn proxy_with<H, T>(credits: bool, ids: &[&str], handler: H) -> (String, Arc<Seen>)
where
    H: axum::handler::Handler<T, Arc<Seen>>,
    T: 'static,
{
    let seen = Arc::new(Seen::default());
    let up = serve(axum::Router::new().fallback(handler).with_state(seen.clone())).await;
    let config = Config::parse(&format!(
        "auth-dir: {}\naccess:\n  api-keys: [client-key]\nquota-exceeded:\n  antigravity-credits: {credits}\n",
        auth_dir(ids[0]).display()
    ))
    .unwrap();
    let credentials = ids
        .iter()
        .map(|id| {
            let mut metadata = serde_json::Map::new();
            for (k, v) in [
                ("type", "antigravity"),
                ("access_token", "ya29.fake-credits"),
                ("expired", "2099-01-01T00:00:00Z"),
                ("project_id", "proj-credits"),
                ("email", "credits@example.com"),
            ] {
                metadata.insert(k.into(), v.into());
            }
            let dir = std::path::Path::new("/fixture");
            let mut credential =
                cpa_core::credential::Credential::from_file(dir, &dir.join(format!("{id}.json")), metadata).unwrap();
            credential.attributes.insert("base_url".into(), up.clone());
            credential
        })
        .collect();
    let executors = Executors {
        claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    let rt = Arc::new(cpa_server::testing::runtime(config, credentials, executors));
    (serve(router(rt)).await, seen)
}

async fn messages(url: &str, model: &str) -> (u16, String) {
    let res = wreq::Client::new()
        .post(format!("{url}/v1/messages"))
        .header("x-api-key", "client-key")
        .body(format!(
            r#"{{"model":"{model}","max_tokens":64,"messages":[{{"role":"user","content":"credits please"}}]}}"#
        ))
        .send()
        .await
        .unwrap();
    (res.status().as_u16(), res.text().await.unwrap())
}

fn generate_bodies(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.contains("enerateContent"))
        .map(|(_, body)| body.clone())
        .collect()
}

#[tokio::test]
async fn claude_quota_falls_back_to_credits() {
    let (url, seen) = proxy(true, "ag-credits-claude").await;
    let (status, body) = messages(&url, "claude-sonnet-4-6").await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("paid with credits"), "{body}");
    let bodies = generate_bodies(&seen);
    assert_eq!(bodies.len(), 2, "{bodies:?}");
    assert!(!bodies[0].contains("enabledCreditTypes"), "{}", bodies[0]);
    assert!(
        bodies[1].contains(r#""enabledCreditTypes":["GOOGLE_ONE_AI"]"#),
        "{}",
        bodies[1]
    );
}

#[tokio::test]
async fn gemini_quota_does_not_use_credits() {
    let (url, seen) = proxy(true, "ag-credits-gemini").await;
    let (status, body) = messages(&url, "gemini-3-flash").await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(generate_bodies(&seen).len(), 1);
}

#[tokio::test]
async fn credits_switch_off_keeps_the_quota_error() {
    let (url, seen) = proxy(false, "ag-credits-off").await;
    let (status, body) = messages(&url, "claude-sonnet-4-6").await;
    assert_eq!(status, 429, "{body}");
    assert_eq!(generate_bodies(&seen).len(), 1);
}

/// Go's ExecuteCount has no credits fallback: a Claude-model token count that ends on
/// quota returns the 429 after one countTokens request.
#[tokio::test]
async fn token_counts_do_not_use_credits() {
    let (url, seen) = proxy(true, "ag-credits-count").await;
    let res = wreq::Client::new()
        .post(format!("{url}/v1/messages/count_tokens"))
        .header("x-api-key", "client-key")
        .body(r#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"count please"}]}"#)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let body = res.text().await.unwrap();
    assert_eq!(status, 429, "{body}");
    let counts: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.contains("countTokens"))
        .map(|(path, _)| path.clone())
        .collect();
    assert_eq!(counts.len(), 1, "{counts:?}");
}

/// Quota-exhausted without credits, and an invalid-request answer with them.
async fn invalid_with_credits(State(seen): State<Arc<Seen>>, req: Request) -> Response {
    let Some(body) = record(&seen, req).await else {
        return credits_lookup();
    };
    let (status, answer) = if body.contains(r#""enabledCreditTypes":["GOOGLE_ONE_AI"]"#) {
        (axum::http::StatusCode::BAD_REQUEST, INVALID)
    } else {
        (axum::http::StatusCode::TOO_MANY_REQUESTS, QUOTA)
    };
    (status, [("content-type", "application/json")], answer).into_response()
}

/// A credits attempt whose failure stops the request ends it there, as the normal
/// credential loop does: the next credential with credits gets no request.
#[tokio::test]
async fn a_stopping_credits_failure_is_not_tried_on_the_next_credential() {
    let (url, seen) = proxy_with(true, &["ag-credits-stop-a", "ag-credits-stop-b"], invalid_with_credits).await;
    let (status, body) = messages(&url, "claude-sonnet-4-6").await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("invalid argument"), "{body}");
    let bodies = generate_bodies(&seen);
    let with_credits = bodies.iter().filter(|b| b.contains("enabledCreditTypes")).count();
    assert_eq!(with_credits, 1, "{bodies:?}");
}
