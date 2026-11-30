//! What each executor hands its `cpa_exec::delivery` shape or non-stream translator.
//! Fixtures hold the upstream's wire form (an SSE stream, a JSON body); these functions
//! reshape them the way the executor driving that upstream does before translating, so a
//! golden records translator output for input the translator really sees.

use cpa_core::format::Format;

/// The model family a request is routed with. Only Antigravity serves both, and its
/// translators branch on it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    Default,
    Claude,
}

impl Family {
    pub fn for_upstream(upstream: Format) -> &'static [Family] {
        if upstream == Format::Antigravity {
            &[Family::Default, Family::Claude]
        } else {
            &[Family::Default]
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Family::Default => "",
            Family::Claude => "__claude",
        }
    }
}

/// A catalog model for the upstream, so translators that look a model up (thinking
/// budgets, Claude-over-Antigravity handling) take their real paths.
pub fn model_for(upstream: Format, family: Family) -> &'static str {
    match (upstream, family) {
        (Format::Antigravity, Family::Claude) | (Format::Claude, _) => "claude-sonnet-4-6",
        (Format::Antigravity, Family::Default) => "gemini-3-flash",
        (Format::Gemini | Format::Interactions, _) => "gemini-2.5-pro",
        (Format::Codex, _) => "gpt-5.5",
        (Format::OpenAI | Format::OpenAIResponse, _) => "kimi-k2.5",
    }
}

/// Blank-line separated SSE events, each without its trailing blank line.
fn sse_events(sse: &[u8]) -> Vec<Vec<u8>> {
    let text = String::from_utf8_lossy(sse).replace("\r\n", "\n");
    text.split("\n\n")
        .map(str::trim_end)
        .filter(|e| !e.is_empty())
        .map(|e| e.as_bytes().to_vec())
        .collect()
}

/// The `data:` payload of an SSE event.
fn data(event: &[u8]) -> Option<Vec<u8>> {
    let text = String::from_utf8_lossy(event);
    let lines: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n").into_bytes())
}

/// The terminal Codex event: the stream's last, as `codex_response::processed` stops
/// after it.
fn codex_terminal(payload: &[u8]) -> bool {
    let v: serde_json::Value = serde_json::from_slice(payload).unwrap_or_default();
    matches!(v["type"].as_str(), Some("response.completed" | "response.incomplete"))
}

/// Claude's input for `sse`: the native SSE events `claude::stream::relay` yields, each
/// line followed by `\n` and the event ended by its blank line, through `message_stop`.
/// Upstream error events and tool-name restoration are not modeled.
pub fn claude_events(sse: &[u8]) -> Vec<Vec<u8>> {
    let mut events = Vec::new();
    let mut event = Vec::new();
    for line in sse.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() && event.is_empty() {
            continue;
        }
        event.extend_from_slice(line);
        event.push(b'\n');
        if line.trim_ascii().is_empty() {
            let done = data(&event).is_some_and(|d| {
                let v: serde_json::Value = serde_json::from_slice(&d).unwrap_or_default();
                v["type"] == "message_stop"
            });
            events.push(std::mem::take(&mut event));
            if done {
                return events;
            }
        }
    }
    if !event.is_empty() {
        events.push(event);
    }
    events
}

/// Codex's input for `sse`: each SSE event as `Processor::event` renders it (CR dropped,
/// empty lines skipped, `data:` payloads trimmed behind `data: `, other lines kept, joined
/// with `\n` and ended by a blank line), through the terminal event. Error events,
/// keepalives and name restoration are not modeled.
pub fn codex_events(sse: &[u8]) -> Vec<Vec<u8>> {
    let mut events = Vec::new();
    for event in sse_events(sse) {
        let text = String::from_utf8_lossy(&event);
        let lines: Vec<String> = text
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .filter(|l| !l.is_empty())
            .map(|l| match l.strip_prefix("data:") {
                Some(payload) => format!("data: {}", payload.trim()),
                None => l.to_owned(),
            })
            .collect();
        if lines.is_empty() {
            continue;
        }
        let terminal = data(&event).is_some_and(|d| codex_terminal(&d));
        events.push(format!("{}\n\n", lines.join("\n")).into_bytes());
        if terminal {
            break;
        }
    }
    events
}

/// Devin's input for `sse`: the data payload of each SSE event, without `[DONE]`.
pub fn event_payloads(sse: &[u8]) -> Vec<Vec<u8>> {
    sse_events(sse)
        .iter()
        .filter_map(|e| data(e))
        .filter(|d| d.as_slice() != b"[DONE]")
        .collect()
}

/// The body an executor passes to the non-stream translator.
///
/// - Claude (`translate.rs`): the whole buffered SSE stream.
/// - Codex (`codex.rs` `non_stream_output`): the terminal `response.completed` or
///   `response.incomplete` event's payload.
/// - Others: the upstream's JSON body.
pub fn non_stream(upstream: Format, sse: &[u8], json: Option<&[u8]>) -> Option<Vec<u8>> {
    match upstream {
        Format::Claude => Some(sse.to_vec()),
        Format::Codex => sse_events(sse)
            .iter()
            .filter_map(|e| data(e))
            .find(|d| codex_terminal(d)),
        _ => json.map(<[u8]>::to_vec),
    }
}
