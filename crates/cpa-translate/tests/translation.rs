//! Golden tests over every registered translator pair. Each scenario is a synthetic turn
//! written once per format under `fixtures/translation/input/<format>/`: a client request
//! (`<scenario>.request.json`) and an upstream reply as a stream (`<scenario>.stream.sse`)
//! and, where the executor reads a JSON body, as one (`<scenario>.response.json`). Every
//! pair translates its client format's request and its upstream format's replies, and the
//! normalized outputs are compared with `fixtures/translation/golden/<client>__<upstream>/`.
//!
//! Upstream formats whose executors feed the translator through `cpa_exec::delivery`
//! run every delivery shape of that format: the first shape's output is the shared
//! golden, and another shape whose output differs has its own `<name>@<shape>` golden.
//!
//! `UPDATE_GOLDEN=1` rewrites the goldens. A golden changes only in the commit that
//! changes that behavior, with the reason in the commit message.

#[path = "translation/deliver.rs"]
mod deliver;
#[path = "translation/expect.rs"]
mod expect;
#[path = "translation/facts.rs"]
mod facts;
#[path = "translation/golden.rs"]
mod golden;
#[path = "translation/normalize.rs"]
mod normalize;

use cpa_core::format::Format;
use cpa_exec::delivery::{End, Fault, PayloadJoiner, Shape, Step};
use cpa_translate::{
    RequestCtx, ResponseCtx, pair, stream_with, token_count, translate_request, translate_token_count,
};
use deliver::Family;
use facts::{Kind, facts};
use golden::Goldens;
use normalize::normalize;

/// Scenario names, in the order they run.
const SCENARIOS: &[&str] = &[
    "text",
    "tool_call",
    "tool_result",
    "thinking",
    "image",
    "multi_turn",
    "max_tokens",
    "stream_error",
];

/// Inputs a format cannot express: (format, scenario, file kind, why). Any other missing
/// input fails, so a scenario cannot quietly skip a format.
const NO_ERROR_EVENT: &str =
    "its streams carry no error event: a failed reply arrives as an HTTP error, which the executor handles";
const FAILED_BODY: &str = "a failed reply arrives as an HTTP error, which the executor handles before translation";

/// Scenarios with no buffered reply: a buffered stream that fails is rejected before
/// translation (`validate_buffered` in `cpa-exec/src/claude/stream.rs`).
const STREAM_ONLY: &[&str] = &["stream_error"];

const NOT_EXPRESSIBLE: &[(Format, &str, &str, &str)] = &[
    (
        Format::Codex,
        "stream_error",
        "stream.sse",
        "the Codex executor ends the stream at response.failed or error before translation \
         (cpa-exec/src/codex_response.rs)",
    ),
    (Format::OpenAI, "stream_error", "stream.sse", NO_ERROR_EVENT),
    (Format::Gemini, "stream_error", "stream.sse", NO_ERROR_EVENT),
    (Format::Antigravity, "stream_error", "stream.sse", NO_ERROR_EVENT),
    (Format::OpenAI, "stream_error", "response.json", FAILED_BODY),
    (Format::Gemini, "stream_error", "response.json", FAILED_BODY),
    (Format::Antigravity, "stream_error", "response.json", FAILED_BODY),
    (Format::OpenAIResponse, "stream_error", "response.json", FAILED_BODY),
    (Format::Interactions, "stream_error", "response.json", FAILED_BODY),
];

/// Every input a pair would read exists, or is listed in [`NOT_EXPRESSIBLE`].
fn missing_inputs() -> Vec<String> {
    let mut failures = vec![];
    for scenario in SCENARIOS {
        for format in sorted_formats() {
            let client = sorted_formats().iter().any(|&u| pair(format, u).is_some());
            let upstream = sorted_formats().iter().any(|&c| pair(c, format).is_some());
            let mut kinds = vec![];
            if client {
                kinds.push("request.json");
            }
            if upstream {
                kinds.push("stream.sse");
                if !matches!(format, Format::Claude | Format::Codex) {
                    kinds.push("response.json");
                }
            }
            for kind in kinds {
                let listed = NOT_EXPRESSIBLE
                    .iter()
                    .any(|(f, s, k, _)| *f == format && s == scenario && *k == kind);
                let file = format!("{scenario}.{kind}");
                match (input(format, &file).is_some(), listed) {
                    (false, false) => failures.push(format!("input/{}/{file}: missing", format.as_str())),
                    (true, true) => failures.push(format!(
                        "input/{}/{file}: exists but listed as not expressible",
                        format.as_str()
                    )),
                    _ => {}
                }
            }
        }
    }
    failures
}

fn sorted_formats() -> Vec<Format> {
    let mut all = Format::ALL.to_vec();
    all.sort_by_key(|f| f.as_str());
    all
}

fn input(format: Format, file: &str) -> Option<Vec<u8>> {
    std::fs::read(golden::root().join("input").join(format.as_str()).join(file)).ok()
}

fn pair_dir(client: Format, upstream: Format, family: Family) -> String {
    format!("{}__{}{}", client.as_str(), upstream.as_str(), family.suffix())
}

/// One translation, run twice: a normalized output that differs between runs holds a
/// generated value the normalizer does not know.
fn twice(label: &str, failures: &mut Vec<String>, f: impl Fn() -> Vec<u8>) -> Vec<u8> {
    let first = normalize(&f());
    let second = normalize(&f());
    if first != second {
        failures.push(format!(
            "{label}: output changes between runs; add its generated value to normalize.rs\n--- first\n{}\n--- second\n{}",
            String::from_utf8_lossy(&first),
            String::from_utf8_lossy(&second)
        ));
    }
    if first.is_empty() {
        failures.push(format!("{label}: empty output"));
    }
    first
}

/// The client's request as it is sent for a streamed reply: formats that ask for a stream
/// in the body carry `"stream":true`; Gemini asks in the URL.
fn with_stream_flag(client: Format, request: &[u8]) -> Vec<u8> {
    if client == Format::Gemini {
        return request.to_vec();
    }
    let mut value: serde_json::Value = serde_json::from_slice(request).expect("fixture request is JSON");
    value["stream"] = serde_json::Value::Bool(true);
    serde_json::to_vec(&value).unwrap()
}

fn shown(result: Result<Vec<u8>, cpa_translate::Error>) -> Vec<u8> {
    result.unwrap_or_else(|e| format!("<error: {e}>").into_bytes())
}

/// The stream translator driven the way the upstream's executor drives it.
fn run_stream(client: Format, upstream: Format, ctx: &ResponseCtx<'_>, sse: &[u8]) -> Vec<u8> {
    let delivery = deliver::stream(upstream, sse);
    let mut t = stream_with(client, upstream, ctx, Default::default()).expect("registered pair");
    let mut out = Vec::new();
    let push = |frames: Result<Vec<bytes::Bytes>, cpa_translate::Error>, out: &mut Vec<u8>| match frames {
        Ok(frames) => frames.iter().for_each(|f| out.extend_from_slice(f)),
        Err(e) => out.extend_from_slice(format!("<error: {e}>\n").as_bytes()),
    };
    for event in &delivery.events {
        push(t.event(event), &mut out);
    }
    if delivery.finalize {
        push(Ok(t.finalize_tool_input()), &mut out);
    }
    if delivery.done {
        push(t.event(b"[DONE]"), &mut out);
    }
    push(t.finish(), &mut out);
    out
}

/// `bufio.ScanLines` over a whole body: lines without `\n`, one trailing `\r` dropped,
/// a final unterminated line kept.
fn scan_lines(body: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = body.split(|b| *b == b'\n').collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.into_iter().map(|l| l.strip_suffix(b"\r").unwrap_or(l)).collect()
}

/// Appends `steps`' chunks and any fault to `out`; true once a fault ended the stream.
fn render(steps: Vec<Step>, out: &mut Vec<u8>) -> bool {
    let mut faulted = false;
    for step in steps {
        match step {
            Step::Chunk(_, chunk) => out.extend_from_slice(&chunk),
            Step::Observe(..) => {}
            Step::Fault(fault) => {
                out.extend_from_slice(&shown_fault(&fault));
                faulted = true;
            }
        }
    }
    faulted
}

fn shown_fault(fault: &Fault) -> Vec<u8> {
    match fault {
        Fault::Translate(e) => format!("<error: {e}>\n").into_bytes(),
        Fault::Malformed(text) => format!("<fault: malformed: {text}>\n").into_bytes(),
        fault => format!("<fault: {}>\n", fault.name()).into_bytes(),
    }
}

/// The stream translator driven through `shape`, with the input its executor reads:
/// scanned lines, Antigravity's joined payloads (grounding resolution is not exercised),
/// AI Studio's relay chunk (the whole fixture), or Devin's events (each SSE event's data
/// payload). Input stops at the first fault, and once the shape ended the stream itself
/// (an OpenAI-compatible `[DONE]` frame), as the executor's stream does. Kimi's
/// apply_patch Responses bridge is not modeled: no fixture asks for apply_patch.
fn run_shape(shape: Shape, client: Format, ctx: &ResponseCtx<'_>, sse: &[u8]) -> Vec<u8> {
    let mut delivery = shape.stream(client, ctx);
    let inputs: Vec<Vec<u8>> = match shape {
        Shape::AntigravityPayloads => {
            let mut joiner = PayloadJoiner::default();
            scan_lines(sse)
                .into_iter()
                .filter_map(|line| joiner.push(line))
                .map(|payload| payload.to_vec())
                .collect()
        }
        Shape::GeminiWholeFrames => vec![sse.to_vec()],
        Shape::InteractionsEvents => deliver::event_payloads(sse),
        _ => scan_lines(sse).into_iter().map(<[u8]>::to_vec).collect(),
    };
    let mut out = Vec::new();
    for input in &inputs {
        // Devin builds its own failure event when the upstream fails: it finalizes tool
        // input, sends the failure, and ends the stream with an error instead of `[DONE]`.
        if shape == Shape::InteractionsEvents && is_failure_event(input) {
            if !render(delivery.end(End::Broken), &mut out) {
                render(delivery.line(input), &mut out);
            }
            return out;
        }
        if render(delivery.line(input), &mut out) {
            return out;
        }
        if delivery.ended() {
            break;
        }
    }
    render(delivery.end(End::Clean), &mut out);
    out
}

fn is_failure_event(event: &[u8]) -> bool {
    let value: serde_json::Value = serde_json::from_slice(event).unwrap_or_default();
    matches!(
        value["event_type"].as_str(),
        Some("interaction.failed" | "response.failed")
    )
}

/// Checks each shape's output: the first against `{base}.{ext}`, any other that differs
/// against `{base}@{shape}.{ext}`.
fn check_shapes(goldens: &mut Goldens, base: &str, ext: &str, outs: &[(Shape, Vec<u8>)]) {
    let Some((_, shared)) = outs.first() else { return };
    goldens.check(&format!("{base}.{ext}"), shared);
    for (shape, out) in &outs[1..] {
        if out != shared {
            goldens.check(&format!("{base}@{}.{ext}", shape.name()), out);
        }
    }
}

#[test]
fn translations_match_their_goldens() {
    cpa_translate::set_antigravity_signature_cache_config(false, false);
    let mut goldens = Goldens::new();
    let mut failures = missing_inputs();
    for client in sorted_formats() {
        for upstream in sorted_formats() {
            let Some(p) = pair(client, upstream) else { continue };
            for &family in Family::for_upstream(upstream) {
                let dir = pair_dir(client, upstream, family);
                let model = deliver::model_for(upstream, family);
                if token_count(client, upstream).is_some() {
                    let out = translate_token_count(client, upstream, 42, b"{}");
                    goldens.check(&format!("{dir}/token_count.json"), &normalize(&out));
                }
                for scenario in SCENARIOS {
                    let Some(request) = input(client, &format!("{scenario}.request.json")) else {
                        continue;
                    };
                    let label = format!("{dir}/{scenario}");
                    let streamed_request = with_stream_flag(client, &request);
                    let translate = |stream: bool| {
                        let body = if stream { &streamed_request } else { &request };
                        shown(translate_request(client, upstream, &RequestCtx { model, stream }, body))
                    };
                    let buffered = twice(&format!("{label}.request"), &mut failures, || translate(false));
                    let streamed = twice(&format!("{label}.request.stream"), &mut failures, || translate(true));
                    goldens.check(&format!("{label}.request.json"), &buffered);
                    for out in [&buffered, &streamed] {
                        failures.extend(expect::check(
                            &dir,
                            scenario,
                            Kind::Request,
                            &facts(upstream, Kind::Request, out),
                        ));
                    }
                    if streamed != buffered {
                        goldens.check(&format!("{label}.request.stream.json"), &streamed);
                    }
                    let sse = input(upstream, &format!("{scenario}.stream.sse"));
                    let json = input(upstream, &format!("{scenario}.response.json"));
                    let raw_buffered = translate(false);
                    let raw_streamed = translate(true);
                    let buffered_body = sse
                        .as_deref()
                        .and_then(|sse| deliver::non_stream(upstream, sse, json.as_deref()))
                        .or_else(|| json.clone())
                        .filter(|_| !STREAM_ONLY.contains(scenario));
                    let shapes = Shape::for_upstream(upstream);
                    if let Some(body) = buffered_body {
                        let ctx = ResponseCtx {
                            model,
                            original_request: &request,
                            translated_request: &raw_buffered,
                            portable: false,
                        };
                        let outs: Vec<(Option<Shape>, Vec<u8>)> = if shapes.is_empty() {
                            vec![(
                                None,
                                twice(&format!("{label}.response"), &mut failures, || {
                                    shown((p.non_stream)(&ctx, &body))
                                }),
                            )]
                        } else {
                            shapes
                                .iter()
                                .map(|&shape| {
                                    let out =
                                        twice(&format!("{label}.response@{}", shape.name()), &mut failures, || {
                                            shape
                                                .body(client, &ctx, &body)
                                                .unwrap_or_else(|fault| shown_fault(&fault))
                                        });
                                    (Some(shape), out)
                                })
                                .collect()
                        };
                        for (_, out) in &outs {
                            failures.extend(expect::check(
                                &dir,
                                scenario,
                                Kind::Response,
                                &facts(client, Kind::Response, out),
                            ));
                        }
                        match outs[0].0 {
                            None => goldens.check(&format!("{label}.response.json"), &outs[0].1),
                            Some(_) => {
                                let outs: Vec<_> = outs.into_iter().map(|(s, o)| (s.unwrap(), o)).collect();
                                check_shapes(&mut goldens, &format!("{label}.response"), "json", &outs);
                            }
                        }
                    }
                    if let Some(sse) = &sse {
                        let ctx = ResponseCtx {
                            model,
                            original_request: &streamed_request,
                            translated_request: &raw_streamed,
                            portable: false,
                        };
                        if shapes.is_empty() {
                            let out = twice(&format!("{label}.stream"), &mut failures, || {
                                run_stream(client, upstream, &ctx, sse)
                            });
                            goldens.check(&format!("{label}.stream.sse"), &out);
                            failures.extend(expect::check(
                                &dir,
                                scenario,
                                Kind::Stream,
                                &facts(client, Kind::Stream, &out),
                            ));
                        } else {
                            let outs: Vec<(Shape, Vec<u8>)> = shapes
                                .iter()
                                .map(|&shape| {
                                    let out = twice(&format!("{label}.stream@{}", shape.name()), &mut failures, || {
                                        run_shape(shape, client, &ctx, sse)
                                    });
                                    (shape, out)
                                })
                                .collect();
                            for (shape, out) in &outs {
                                failures.extend(
                                    expect::check(&dir, scenario, Kind::Stream, &facts(client, Kind::Stream, out))
                                        .into_iter()
                                        .map(|f| format!("{} shape: {f}", shape.name())),
                                );
                            }
                            check_shapes(&mut goldens, &format!("{label}.stream"), "sse", &outs);
                        }
                    }
                }
            }
        }
    }
    goldens.orphans();
    failures.extend(goldens.failures);
    assert!(
        failures.is_empty(),
        "{} failures:\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn every_registered_pair_has_goldens_and_no_other_pair_does() {
    let mut failures = vec![];
    for client in sorted_formats() {
        for upstream in sorted_formats() {
            let registered = pair(client, upstream).is_some();
            for &family in Family::for_upstream(upstream) {
                let dir = golden::root().join("golden").join(pair_dir(client, upstream, family));
                if registered != dir.is_dir() {
                    failures.push(format!(
                        "{}: registered {registered}, goldens {}",
                        pair_dir(client, upstream, family),
                        dir.is_dir()
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn ctx<'a>(original: &'a [u8]) -> ResponseCtx<'a> {
    ResponseCtx {
        model: "m",
        original_request: original,
        translated_request: b"{}",
        portable: false,
    }
}

/// Claude's other token-limit stop reason reads as a limit for every client, as the
/// Responses translator already treats it.
#[test]
fn a_claude_context_window_stop_is_a_limit_for_gemini_and_interactions_clients() {
    let body = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"c\",\"usage\":{\"input_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"model_context_window_exceeded\"},\"usage\":{\"output_tokens\":1}}\n\n";
    let gemini = (pair(Format::Gemini, Format::Claude).unwrap().non_stream)(&ctx(b"{}"), body).unwrap();
    let gemini: serde_json::Value = serde_json::from_slice(&gemini).unwrap();
    assert_eq!(gemini["candidates"][0]["finishReason"], "MAX_TOKENS");
    let interactions = (pair(Format::Interactions, Format::Claude).unwrap().non_stream)(&ctx(b"{}"), body).unwrap();
    let interactions: serde_json::Value = serde_json::from_slice(&interactions).unwrap();
    assert_eq!(interactions["status"], "incomplete");
}

/// Arguments streamed for two calls are not sent again when their items finish, whatever
/// order the items finish in.
#[test]
fn an_interactions_output_limit_in_camel_case_reaches_responses() {
    let body = br#"{"input":"hi","generation_config":{"maxOutputTokens":7}}"#;
    let out = translate_request(
        Format::Interactions,
        Format::OpenAIResponse,
        &RequestCtx {
            model: "m",
            stream: false,
        },
        body,
    )
    .unwrap();
    let out: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(out["max_output_tokens"], 7);
}
