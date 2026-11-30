use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use cpa_core::format::Format;
use cpa_translate::{ResponseCtx, StreamTranslator};

use super::{End, Fault, Observed, Shape, Source, Step};

const GEMINI_TEXT: &[u8] =
    include_bytes!("../../cpa-translate/tests/fixtures/translation/input/gemini/text.response.json");

fn ctx() -> ResponseCtx<'static> {
    ResponseCtx {
        model: "gemini-2.5-pro",
        original_request: b"{}",
        translated_request: b"{}",
        portable: false,
    }
}

#[test]
fn body_without_a_pair_passes_the_body_through() {
    assert!(cpa_translate::pair(Format::Codex, Format::Gemini).is_none());
    let body = super::body(Format::Codex, Format::Gemini, &ctx(), br#"{"a":1}"#);
    assert_eq!(body, Ok(br#"{"a":1}"#.to_vec()));
}

#[test]
fn body_matches_the_registered_transform() {
    let pair = cpa_translate::pair(Format::OpenAI, Format::Gemini).unwrap();
    let expected = (pair.non_stream)(&ctx(), GEMINI_TEXT).unwrap();
    assert!(!expected.is_empty());
    assert_eq!(
        super::body(Format::OpenAI, Format::Gemini, &ctx(), GEMINI_TEXT),
        Ok(expected)
    );
}

#[test]
fn body_rejects_empty_output() {
    assert_eq!(
        super::body(Format::Codex, Format::Gemini, &ctx(), b""),
        Err(Fault::ApplyPatch)
    );
}

#[test]
fn for_upstream_lists_the_shared_shape_first() {
    assert_eq!(Shape::for_upstream(Format::Gemini)[0], Shape::GeminiPayloads);
    assert_eq!(Shape::for_upstream(Format::Antigravity), [Shape::AntigravityPayloads]);
    assert_eq!(Shape::for_upstream(Format::Interactions)[0], Shape::InteractionsLines);
    assert_eq!(
        Shape::for_upstream(Format::OpenAI),
        [Shape::OpenAIFrames, Shape::OpenAILines]
    );
    assert_eq!(Shape::for_upstream(Format::OpenAIResponse), [Shape::ResponsesLines]);
    assert_eq!(
        Shape::for_upstream(Format::Codex),
        [Shape::CodexEvents, Shape::XaiLines, Shape::MetaLines]
    );
    assert_eq!(Shape::for_upstream(Format::Claude), [Shape::ClaudeEvents]);
    for upstream in [
        Format::Gemini,
        Format::Antigravity,
        Format::Interactions,
        Format::OpenAI,
        Format::OpenAIResponse,
        Format::Codex,
        Format::Claude,
    ] {
        for shape in Shape::for_upstream(upstream) {
            assert_eq!(shape.upstream(), upstream, "{}", shape.name());
        }
    }
    for (shape, name, upstream) in [
        (Shape::CodexEvents, "codex", Format::Codex),
        (Shape::XaiLines, "xai", Format::Codex),
        (Shape::MetaLines, "meta", Format::Codex),
        (Shape::ClaudeEvents, "claude", Format::Claude),
    ] {
        assert_eq!(shape.name(), name);
        assert_eq!(shape.upstream(), upstream, "{name}");
    }
}

/// A translator that answers each event from a script (`Ok(chunk)` by default) and
/// records the events it was given.
#[derive(Default)]
struct Script {
    answers: VecDeque<Result<&'static str, &'static str>>,
    /// An event equal to this fails.
    fail_on: Option<&'static [u8]>,
    seen: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl StreamTranslator for Script {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        self.seen.lock().unwrap().push(event.to_vec());
        if self.fail_on == Some(event) {
            return Err(cpa_translate::Error("bad event".into()));
        }
        match self.answers.pop_front().unwrap_or(Ok("chunk")) {
            Ok(chunk) => Ok(vec![Bytes::from_static(chunk.as_bytes())]),
            Err(message) => Err(cpa_translate::Error(message.into())),
        }
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(vec![Bytes::from_static(b"finish")])
    }

    fn finalize_tool_input(&mut self) -> Vec<Bytes> {
        vec![Bytes::from_static(b"finalized")]
    }
}

fn sources(steps: &[Step]) -> Vec<Source> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Chunk(source, _) => Some(*source),
            _ => None,
        })
        .collect()
}

fn observed(steps: &[Step]) -> Vec<(Observed, Vec<u8>)> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Observe(kind, bytes) => Some((*kind, bytes.to_vec())),
            _ => None,
        })
        .collect()
}

const TEXT_LINE: &[u8] =
    br#"data: {"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":{"totalTokenCount":3}}"#;

#[test]
fn a_claude_client_without_a_finish_reason_ends_with_missing_finish() {
    let mut delivery = Shape::GeminiPayloads.stream_with_translator(Format::Claude, Some(Box::new(Script::default())));
    delivery.line(TEXT_LINE);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize]);
    assert_eq!(end.last(), Some(&Step::Fault(Fault::MissingFinish)));
}

#[test]
fn a_prompt_block_counts_as_a_finish_for_vertex() {
    let mut delivery = Shape::GeminiRawLines.stream_with_translator(Format::Claude, Some(Box::new(Script::default())));
    delivery.line(br#"data: {"promptFeedback":{"blockReason":"SAFETY"}}"#);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize, Source::Done, Source::Finish]);
    assert!(!end.iter().any(|step| matches!(step, Step::Fault(_))), "{end:?}");
}

#[test]
fn a_broken_end_only_finalizes() {
    for shape in [Shape::GeminiPayloads, Shape::GeminiRawLines] {
        let mut delivery = shape.stream_with_translator(Format::OpenAI, Some(Box::new(Script::default())));
        delivery.line(TEXT_LINE);
        assert_eq!(
            delivery.end(End::Broken),
            [Step::Chunk(Source::Finalize, Bytes::from_static(b"finalized"))]
        );
    }
}

#[test]
fn a_translate_error_stops_after_the_chunks_before_it() {
    let script = Script {
        answers: VecDeque::from([Ok("first"), Err("broken")]),
        ..Default::default()
    };
    let mut delivery = Shape::GeminiPayloads.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let first = delivery.line(TEXT_LINE);
    assert_eq!(
        first.last(),
        Some(&Step::Chunk(Source::Event, Bytes::from_static(b"first")))
    );
    let second = delivery.line(TEXT_LINE);
    assert_eq!(
        second.last(),
        Some(&Step::Fault(Fault::Translate(cpa_translate::Error("broken".into()))))
    );
}

#[test]
fn a_done_fault_skips_finish() {
    let script = Script {
        fail_on: Some(b"[DONE]"),
        ..Default::default()
    };
    let mut delivery = Shape::GeminiPayloads.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize]);
    assert!(matches!(end.last(), Some(Step::Fault(Fault::Translate(_)))), "{end:?}");
}

#[test]
fn gemini_observes_the_filtered_line_and_vertex_the_raw_line() {
    let filtered = crate::gemini_stream::filter_sse_usage_metadata(TEXT_LINE);
    assert_ne!(filtered, TEXT_LINE);

    let script = Script::default();
    let seen = script.seen.clone();
    let mut delivery = Shape::GeminiPayloads.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let steps = delivery.line(TEXT_LINE);
    assert_eq!(observed(&steps), [(Observed::Line, filtered.clone())]);
    assert_eq!(seen.lock().unwrap()[0], filtered.strip_prefix(b"data: ").unwrap());

    let script = Script::default();
    let seen = script.seen.clone();
    let mut delivery = Shape::GeminiRawLines.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let steps = delivery.line(TEXT_LINE);
    assert_eq!(observed(&steps), [(Observed::Line, TEXT_LINE.to_vec())]);
    assert_eq!(seen.lock().unwrap()[0], [TEXT_LINE, b"\r\n"].concat());
}

#[test]
fn a_tool_input_failure_stops_after_the_event_chunks() {
    struct Failing;
    impl StreamTranslator for Failing {
        fn event(&mut self, _: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
            Ok(vec![Bytes::from_static(b"failed event")])
        }
        fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
            Ok(vec![])
        }
        fn tool_input_failed(&self) -> bool {
            true
        }
    }
    let mut delivery = Shape::GeminiRawLines.stream_with_translator(Format::OpenAI, Some(Box::new(Failing)));
    let steps = delivery.line(TEXT_LINE);
    assert_eq!(
        steps[1..],
        [
            Step::Chunk(Source::Event, Bytes::from_static(b"failed event")),
            Step::Fault(Fault::ApplyPatch)
        ]
    );
}

#[test]
fn a_joined_payload_is_observed_as_a_model_line() {
    let mut delivery =
        Shape::AntigravityPayloads.stream_with_translator(Format::OpenAI, Some(Box::new(Script::default())));
    let steps = delivery.line(b"{\"a\":\n1}");
    assert_eq!(observed(&steps), [(Observed::ModelLine, b"{\"a\":\n1}".to_vec())]);
    assert_eq!(sources(&steps), [Source::Event]);
}

#[test]
fn an_error_object_outside_the_http_range_is_a_502() {
    let line = br#"data: {"error":{"code":7}}"#;
    let mut delivery =
        Shape::AntigravityPayloads.stream_with_translator(Format::OpenAI, Some(Box::new(Script::default())));
    let steps = delivery.line(line);
    assert_eq!(
        steps,
        [
            Step::Observe(Observed::Line, Bytes::from_static(line)),
            Step::Fault(Fault::UpstreamError {
                status: 502,
                payload: Bytes::from_static(br#"{"error":{"code":7}}"#),
            }),
        ]
    );
    let steps = delivery.line(br#"data: {"error":{"code":429}}"#);
    assert!(
        matches!(
            steps.last(),
            Some(Step::Fault(Fault::UpstreamError { status: 429, .. }))
        ),
        "{steps:?}"
    );
}

#[test]
fn antigravity_needs_no_finish_signal() {
    let mut delivery =
        Shape::AntigravityPayloads.stream_with_translator(Format::Claude, Some(Box::new(Script::default())));
    delivery.line(TEXT_LINE);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize, Source::Done, Source::Finish]);
    assert_eq!(sources(&delivery.end(End::Broken)), [Source::Finalize]);
}

#[test]
fn the_joiner_joins_a_split_payload() {
    let mut joiner = super::PayloadJoiner::default();
    assert_eq!(joiner.push(b"data: {\"a\":"), None);
    assert_eq!(joiner.push(b"1}"), Some(Bytes::from_static(b"{\"a\":\n1}")));
    assert_eq!(
        joiner.push(b"data: {\"b\":2}"),
        Some(Bytes::from_static(b"data: {\"b\":2}"))
    );
}

#[test]
fn a_relay_chunk_is_split_into_frames() {
    let script = Script::default();
    let seen = script.seen.clone();
    let mut delivery = Shape::GeminiWholeFrames.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let steps = delivery.line(b"data: {\"a\":1}\n\ndata: {\"b\":2}\n\n");
    assert_eq!(
        observed(&steps),
        [
            (Observed::Line, b"data: {\"a\":1}\n\n".to_vec()),
            (Observed::Line, b"data: {\"b\":2}\n\n".to_vec())
        ]
    );
    assert_eq!(sources(&steps), [Source::Event, Source::Event]);
    assert_eq!(
        *seen.lock().unwrap(),
        [b"data: {\"a\":1}\n\n".to_vec(), b"data: {\"b\":2}\n\n".to_vec()]
    );
}

#[test]
fn an_http_response_is_translated_unfiltered() {
    const PAYLOAD: &[u8] =
        br#"{"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":{"totalTokenCount":3}}"#;
    let script = Script::default();
    let seen = script.seen.clone();
    let mut delivery = Shape::GeminiWholeFrames.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let steps = delivery.whole(PAYLOAD);
    assert_eq!(*seen.lock().unwrap(), [PAYLOAD.to_vec(), b"[DONE]".to_vec()]);
    assert!(observed(&steps).is_empty());
    assert_eq!(
        sources(&steps),
        [Source::Event, Source::Finalize, Source::Done, Source::Finish]
    );
}

#[test]
fn only_a_clean_ai_studio_end_sends_done() {
    for (end, want_sources, want_seen) in [
        (
            End::Clean,
            &[Source::Finalize, Source::Done, Source::Finish][..],
            &[b"[DONE]".to_vec()][..],
        ),
        (End::Broken, &[Source::Finalize, Source::Finish][..], &[][..]),
    ] {
        let script = Script::default();
        let seen = script.seen.clone();
        let mut delivery = Shape::GeminiWholeFrames.stream_with_translator(Format::Claude, Some(Box::new(script)));
        assert_eq!(sources(&delivery.end(end)), want_sources, "{end:?}");
        assert_eq!(*seen.lock().unwrap(), want_seen, "{end:?}");
    }
}

#[test]
fn an_ai_studio_http_response_ends_a_claude_message() {
    let mut delivery = Shape::GeminiWholeFrames.stream(Format::Claude, &ctx());
    let steps = delivery.whole(GEMINI_TEXT);
    let done: Vec<&Bytes> = steps
        .iter()
        .filter_map(|step| match step {
            Step::Chunk(Source::Done, chunk) => Some(chunk),
            _ => None,
        })
        .collect();
    assert_eq!(
        done,
        [&Bytes::from_static(
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n\n"
        )]
    );
}

#[test]
fn a_codex_client_gets_colon_spaced_passthrough() {
    let payload = br#"{"a":1}"#;
    let spaced = crate::aistudio::ensure_colon_spaced_json(payload);
    assert_ne!(spaced, payload);
    let mut delivery = Shape::GeminiWholeFrames.stream(Format::Codex, &ctx());
    let steps = delivery.whole(payload);
    assert_eq!(steps.first(), Some(&Step::Chunk(Source::Event, Bytes::from(spaced))));
}

#[test]
fn each_frame_payload_is_observed_once() {
    let script = Script::default();
    let seen = script.seen.clone();
    let mut delivery = Shape::InteractionsLines.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let mut steps = Vec::new();
    for line in [&b"event: x"[..], b"data: {\"a\":1}", b"", b"data: {\"b\":2}"] {
        steps.extend(delivery.line(line));
    }
    steps.extend(delivery.end(End::Clean));
    assert_eq!(
        observed(&steps),
        [
            (Observed::Line, b"{\"a\":1}".to_vec()),
            (Observed::Line, b"{\"b\":2}".to_vec())
        ]
    );
    let seen = seen.lock().unwrap();
    assert_eq!(seen[1], b"data: {\"a\":1}\r\n");
    assert_eq!(seen.last().unwrap(), b"\n");
}

#[test]
fn a_broken_end_runs_the_full_end() {
    let mut delivery =
        Shape::InteractionsLines.stream_with_translator(Format::OpenAI, Some(Box::new(Script::default())));
    delivery.line(b"data: {\"a\":1}");
    assert_eq!(
        sources(&delivery.end(End::Broken)),
        [Source::Event, Source::Finalize, Source::Finish]
    );
}

#[test]
fn an_interactions_client_gets_frames_without_the_translator() {
    let event = br#"{"event_type":"content.delta"}"#;
    let mut delivery = Shape::InteractionsEvents.stream(Format::Interactions, &ctx());
    assert_eq!(
        delivery.line(event),
        [Step::Chunk(
            Source::Event,
            Bytes::from([&b"data: "[..], event, b"\n\n"].concat())
        )]
    );
    assert_eq!(delivery.end(End::Broken), []);
    assert_eq!(
        delivery.end(End::Clean),
        [Step::Chunk(Source::Done, Bytes::from_static(b"data: [DONE]\n\n"))]
    );
}

#[test]
fn a_devin_event_reaches_the_translator_as_one_sse_event() {
    let script = Script::default();
    let seen = script.seen.clone();
    let mut delivery = Shape::InteractionsEvents.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    assert_eq!(
        delivery.line(b"{}"),
        [Step::Chunk(Source::Event, Bytes::from_static(b"chunk"))]
    );
    assert_eq!(*seen.lock().unwrap(), [b"{}\n\n".to_vec()]);
}

#[test]
fn a_clean_end_runs_finish_after_a_done_error() {
    let script = Script {
        fail_on: Some(b"[DONE]\n\n"),
        ..Default::default()
    };
    let mut delivery = Shape::InteractionsEvents.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let end = delivery.end(End::Clean);
    assert_eq!(
        end,
        [
            Step::Fault(Fault::Translate(cpa_translate::Error("bad event".into()))),
            Step::Chunk(Source::Finish, Bytes::from_static(b"finish")),
        ]
    );
}

#[test]
fn a_broken_end_finalizes_and_allows_more_events() {
    let mut delivery =
        Shape::InteractionsEvents.stream_with_translator(Format::OpenAI, Some(Box::new(Script::default())));
    assert_eq!(
        delivery.end(End::Broken),
        [Step::Chunk(Source::Finalize, Bytes::from_static(b"finalized"))]
    );
    assert_eq!(
        delivery.line(b"{}"),
        [Step::Chunk(Source::Event, Bytes::from_static(b"chunk"))]
    );
}

#[test]
fn interactions_lines_without_a_pair_pass_lines_through() {
    assert!(cpa_translate::pair(Format::Codex, Format::Interactions).is_none());
    let mut delivery = Shape::InteractionsLines.stream(Format::Codex, &ctx());
    assert_eq!(
        delivery.line(b"data: {}"),
        [Step::Chunk(Source::Event, Bytes::from_static(b"data: {}"))]
    );
}

/// A translator whose tool input fails on one event or on finalization.
#[derive(Default)]
struct ToolCheck {
    fail_on: Option<&'static [u8]>,
    fail_on_finalize: bool,
    failed: bool,
    /// `flush_frames` answers `flushed`.
    flush: bool,
}

impl StreamTranslator for ToolCheck {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        self.failed |= self.fail_on == Some(event);
        Ok(vec![Bytes::from_static(b"chunk")])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(vec![Bytes::from_static(b"finish")])
    }

    fn finalize_tool_input(&mut self) -> Vec<Bytes> {
        self.failed |= self.fail_on_finalize;
        vec![Bytes::from_static(b"finalized")]
    }

    fn tool_input_failed(&self) -> bool {
        self.failed
    }

    fn flush_frames(&mut self) -> Vec<Bytes> {
        if self.flush {
            vec![Bytes::from_static(b"flushed")]
        } else {
            Vec::new()
        }
    }
}

type Seen = Arc<Mutex<Vec<Vec<u8>>>>;

fn scripted(shape: Shape, client: Format) -> (super::Delivery, Seen) {
    let script = Script::default();
    let seen = script.seen.clone();
    (shape.stream_with_translator(client, Some(Box::new(script))), seen)
}

fn feed(delivery: &mut super::Delivery, lines: &[&[u8]]) -> Vec<Step> {
    lines.iter().flat_map(|line| delivery.line(line)).collect()
}

fn faults(steps: &[Step]) -> Vec<Fault> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Fault(fault) => Some(fault.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn compat_translates_each_data_frame_as_one_event() {
    let (mut delivery, seen) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    let steps = feed(&mut delivery, &[br#"data: {"a":1}"#, b""]);
    assert_eq!(sources(&steps), [Source::Event]);
    assert_eq!(*seen.lock().unwrap(), [b"data: {\"a\":1}\n\n".to_vec()]);
    for line in [&b"id: 1"[..], b": ping", b"retry: 5", b"garbage", b""] {
        assert!(delivery.line(line).is_empty(), "{}", String::from_utf8_lossy(line));
    }
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn compat_done_frame_ends_the_stream() {
    let (mut delivery, seen) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    feed(&mut delivery, &[br#"data: {"a":1}"#, b"", b"data: [DONE]"]);
    assert!(!delivery.ended());
    let done = delivery.line(b"");
    assert_eq!(sources(&done), [Source::Done, Source::Finalize, Source::Finish]);
    assert!(faults(&done).is_empty(), "{done:?}");
    assert!(delivery.ended());
    assert!(delivery.line(br#"data: {"b":2}"#).is_empty());
    assert!(delivery.line(b"").is_empty());
    assert!(delivery.end(End::Clean).is_empty());
    assert!(delivery.end(End::Broken).is_empty());
    assert_eq!(
        *seen.lock().unwrap(),
        [b"data: {\"a\":1}\n\n".to_vec(), b"data: [DONE]\n\n".to_vec()]
    );
}

#[test]
fn compat_malformed_frames_name_their_text() {
    let cases: [(&[&[u8]], &str); 4] = [
        (&[b"event: error", b""], "upstream error event ended without data"),
        (
            &[b"data: {}", b"data: [DONE]", b""],
            "upstream stream ended with incomplete data before [DONE]",
        ),
        (
            &[b"event: error", b"data: [DONE]", b""],
            "upstream error event ended before [DONE]",
        ),
        (
            &[b"data: {", b""],
            "upstream stream ended with incomplete SSE data frame",
        ),
    ];
    for (lines, text) in cases {
        let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::OpenAI);
        let steps = feed(&mut delivery, lines);
        assert_eq!(steps.last(), Some(&Step::Fault(Fault::Malformed(text))), "{text}");
    }
    assert_eq!(Fault::Malformed("x").name(), "malformed");
}

#[test]
fn compat_error_payloads_carry_status_and_payload() {
    let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    assert_eq!(
        delivery.line(br#"  {"error":1}"#),
        [Step::Fault(Fault::UpstreamError {
            status: 502,
            payload: Bytes::from_static(br#"{"error":1}"#),
        })]
    );
    let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    let steps = feed(&mut delivery, &[br#"data: {"error":{"status":429}}"#, b""]);
    assert_eq!(
        steps,
        [Step::Fault(Fault::UpstreamError {
            status: 429,
            payload: Bytes::from_static(br#"{"error":{"status":429}}"#),
        })]
    );
}

#[test]
fn compat_eof_without_done_follows_the_client() {
    let stop: &[&[u8]] = &[br#"data: {"choices":[{"finish_reason":"stop"}]}"#, b""];
    let open: &[&[u8]] = &[br#"data: {"choices":[{"finish_reason":null}]}"#, b""];

    for client in [Format::OpenAI, Format::Claude] {
        let (mut delivery, seen) = scripted(Shape::OpenAIFrames, client);
        feed(&mut delivery, stop);
        let end = delivery.end(End::Clean);
        assert_eq!(
            sources(&end),
            [Source::Finalize, Source::Done, Source::Finish],
            "{client:?}"
        );
        assert!(faults(&end).is_empty(), "{end:?}");
        assert_eq!(seen.lock().unwrap().last().unwrap(), b"data: [DONE]\n\n");
    }

    let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::OpenAIResponse);
    feed(&mut delivery, stop);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize]);
    assert_eq!(end.last(), Some(&Step::Fault(Fault::MissingFinish)));

    let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::Claude);
    feed(&mut delivery, open);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize]);
    assert_eq!(end.last(), Some(&Step::Fault(Fault::MissingFinish)));
}

#[test]
fn compat_done_frame_end_fault_still_ends_the_stream() {
    let check = ToolCheck {
        fail_on_finalize: true,
        ..Default::default()
    };
    let mut delivery = Shape::OpenAIFrames.stream_with_translator(Format::OpenAI, Some(Box::new(check)));
    let done = feed(&mut delivery, &[b"data: [DONE]", b""]);
    assert_eq!(sources(&done), [Source::Done, Source::Finalize]);
    assert_eq!(faults(&done), [Fault::FinalizeApplyPatch]);
    assert!(delivery.ended());
    assert!(delivery.end(End::Clean).is_empty());
}

#[test]
fn compat_done_frame_translate_error_ends_the_stream() {
    let script = Script {
        fail_on: Some(b"data: [DONE]\n\n"),
        ..Default::default()
    };
    let mut delivery = Shape::OpenAIFrames.stream_with_translator(Format::OpenAI, Some(Box::new(script)));
    let done = feed(&mut delivery, &[b"data: [DONE]", b""]);
    assert!(sources(&done).is_empty(), "{done:?}");
    assert_eq!(
        faults(&done),
        [Fault::Translate(cpa_translate::Error("bad event".into()))]
    );
    assert!(delivery.ended());
    assert!(delivery.end(End::Clean).is_empty());
}

#[test]
fn compat_done_frame_pending_at_eof_ends_the_stream() {
    let (mut delivery, seen) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    feed(&mut delivery, &[br#"data: {"a":1}"#, b"", b"data: [DONE]"]);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Done, Source::Finalize, Source::Finish]);
    assert!(faults(&end).is_empty(), "{end:?}");
    assert!(delivery.ended());
    assert_eq!(seen.lock().unwrap().last().unwrap(), b"data: [DONE]\n\n");
}

#[test]
fn compat_eof_runs_a_pending_frame_only_with_data() {
    let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    delivery.line(b"event: error");
    let end = delivery.end(End::Clean);
    assert!(faults(&end).is_empty(), "{end:?}");
    assert_eq!(sources(&end), [Source::Finalize, Source::Done, Source::Finish]);

    let (mut delivery, seen) = scripted(Shape::OpenAIFrames, Format::OpenAI);
    delivery.line(br#"data: {"a":1}"#);
    let end = delivery.end(End::Clean);
    assert_eq!(
        sources(&end),
        [Source::Event, Source::Finalize, Source::Done, Source::Finish]
    );
    assert_eq!(seen.lock().unwrap()[0], b"data: {\"a\":1}\n\n");
}

#[test]
fn compat_broken_end_only_finalizes() {
    let (mut delivery, _) = scripted(Shape::OpenAIFrames, Format::OpenAIResponse);
    delivery.line(br#"data: {"a":1}"#);
    assert_eq!(
        delivery.end(End::Broken),
        [Step::Chunk(Source::Finalize, Bytes::from_static(b"finalized"))]
    );
}

#[test]
fn finalize_failures_are_their_own_fault() {
    assert_eq!(Fault::FinalizeApplyPatch.name(), "apply_patch");
    for shape in [Shape::OpenAIFrames, Shape::OpenAILines] {
        let check = ToolCheck {
            fail_on_finalize: true,
            ..Default::default()
        };
        let mut delivery = shape.stream_with_translator(Format::OpenAI, Some(Box::new(check)));
        let end = delivery.end(End::Clean);
        assert_eq!(sources(&end), [Source::Finalize], "{}", shape.name());
        assert_eq!(
            end.last(),
            Some(&Step::Fault(Fault::FinalizeApplyPatch)),
            "{}",
            shape.name()
        );
    }

    let check = ToolCheck {
        fail_on: Some(b"data: {\"a\":1}\n\n"),
        ..Default::default()
    };
    let mut delivery = Shape::OpenAIFrames.stream_with_translator(Format::OpenAI, Some(Box::new(check)));
    let steps = feed(&mut delivery, &[br#"data: {"a":1}"#, b""]);
    assert_eq!(steps.last(), Some(&Step::Fault(Fault::ApplyPatch)));

    let check = ToolCheck {
        fail_on: Some(b"{\"a\":1}"),
        ..Default::default()
    };
    let mut delivery = Shape::OpenAILines.stream_with_translator(Format::OpenAI, Some(Box::new(check)));
    let steps = delivery.line(br#"{"a":1}"#);
    assert_eq!(sources(&steps), [Source::Event]);
    assert_eq!(steps.last(), Some(&Step::Fault(Fault::ApplyPatch)));
}

#[test]
fn no_tool_check_after_done_or_finish() {
    let cases: [(Shape, &'static [u8]); 2] = [
        (Shape::OpenAIFrames, b"data: [DONE]\n\n"),
        (Shape::OpenAILines, b"[DONE]"),
    ];
    for (shape, done) in cases {
        let check = ToolCheck {
            fail_on: Some(done),
            ..Default::default()
        };
        let mut delivery = shape.stream_with_translator(Format::OpenAI, Some(Box::new(check)));
        let end = delivery.end(End::Clean);
        assert!(faults(&end).is_empty(), "{}: {end:?}", shape.name());
        assert_eq!(
            end.last(),
            Some(&Step::Chunk(Source::Finish, Bytes::from_static(b"finish"))),
            "{}",
            shape.name()
        );
    }
}

#[test]
fn kimi_skips_empty_lines_and_strips_one_blank_line() {
    let (mut delivery, seen) = scripted(Shape::OpenAILines, Format::OpenAI);
    assert!(delivery.line(b"").is_empty());
    let steps = feed(&mut delivery, &[b"a\n\n", b" "]);
    assert_eq!(sources(&steps), [Source::Event, Source::Event]);
    assert_eq!(*seen.lock().unwrap(), [b"a".to_vec(), b" ".to_vec()]);
}

#[test]
fn kimi_chat_end() {
    let (mut delivery, seen) = scripted(Shape::OpenAILines, Format::OpenAI);
    let end = delivery.end(End::Clean);
    assert_eq!(sources(&end), [Source::Finalize, Source::Done, Source::Finish]);
    assert_eq!(seen.lock().unwrap().last().unwrap(), b"[DONE]");

    let (mut delivery, _) = scripted(Shape::OpenAILines, Format::OpenAI);
    assert_eq!(sources(&delivery.end(End::Broken)), [Source::Finalize]);
}

#[test]
fn kimi_responses_end() {
    let (mut delivery, seen) = scripted(Shape::ResponsesLines, Format::OpenAI);
    assert_eq!(sources(&delivery.line(b"x")), [Source::Event]);
    assert_eq!(sources(&delivery.end(End::Clean)), [Source::Finish]);
    assert_eq!(*seen.lock().unwrap(), [b"x".to_vec()]);

    let (mut delivery, _) = scripted(Shape::ResponsesLines, Format::OpenAI);
    assert!(delivery.end(End::Broken).is_empty());
}

#[test]
fn identity_drops_done_and_passes_events() {
    let mut identity = super::Identity;
    assert!(identity.event(b"data: [DONE]\n\n").unwrap().is_empty());
    assert_eq!(
        identity.event(b"data: {}\n\n").unwrap(),
        [Bytes::from_static(b"data: {}\n\n")]
    );
}

fn chunks(steps: &[Step]) -> Vec<&[u8]> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Chunk(_, chunk) => Some(&chunk[..]),
            _ => None,
        })
        .collect()
}

fn checked(shape: Shape, client: Format, check: ToolCheck) -> super::Delivery {
    shape.stream_with_translator(client, Some(Box::new(check)))
}

#[test]
fn codex_events_translate_without_a_tool_check() {
    let check = ToolCheck {
        fail_on: Some(b"e1"),
        ..Default::default()
    };
    let mut delivery = checked(Shape::CodexEvents, Format::OpenAI, check);
    let steps = delivery.line(b"e1");
    assert_eq!(sources(&steps), [Source::Event]);
    assert!(faults(&steps).is_empty());
    assert!(delivery.tool_input_failed());
    assert_eq!(
        delivery.end(End::Clean),
        [Step::Chunk(Source::Finish, Bytes::from_static(b"finish"))]
    );
}

#[test]
fn codex_xai_and_meta_broken_ends_do_nothing() {
    for shape in [Shape::CodexEvents, Shape::XaiLines, Shape::MetaLines] {
        let mut delivery = checked(shape, Format::OpenAI, ToolCheck::default());
        assert!(delivery.end(End::Broken).is_empty(), "{}", shape.name());
        assert_eq!(sources(&delivery.end(End::Clean)), [Source::Finish], "{}", shape.name());
    }
}

#[test]
fn claude_rejection_follows_the_event_chunks() {
    let check = ToolCheck {
        fail_on: Some(b"e1"),
        ..Default::default()
    };
    let mut delivery = checked(Shape::ClaudeEvents, Format::OpenAI, check);
    let steps = delivery.line(b"e1");
    assert_eq!(sources(&steps), [Source::Event]);
    assert_eq!(steps.last(), Some(&Step::Fault(Fault::ApplyPatch)));
}

#[test]
fn claude_end_finalizes_then_flushes() {
    let mut delivery = checked(Shape::ClaudeEvents, Format::OpenAI, ToolCheck::default());
    assert_eq!(sources(&delivery.end(End::Clean)), [Source::Finalize, Source::Finish]);
    let mut delivery = checked(Shape::ClaudeEvents, Format::OpenAI, ToolCheck::default());
    assert_eq!(sources(&delivery.end(End::Broken)), [Source::Finalize]);
}

#[test]
fn claude_finalize_failure_skips_the_flush() {
    for end in [End::Clean, End::Broken] {
        let check = ToolCheck {
            fail_on_finalize: true,
            ..Default::default()
        };
        let mut delivery = checked(Shape::ClaudeEvents, Format::OpenAI, check);
        let steps = delivery.end(end);
        assert_eq!(sources(&steps), [Source::Finalize]);
        assert_eq!(steps.last(), Some(&Step::Fault(Fault::FinalizeApplyPatch)));
    }
}

#[test]
fn grouped_lines_check_tool_input_once_per_group() {
    for shape in [Shape::XaiLines, Shape::MetaLines] {
        let check = ToolCheck {
            fail_on: Some(b"l1"),
            ..Default::default()
        };
        let mut delivery = checked(shape, Format::OpenAI, check);
        let first = delivery.part(b"l1");
        assert_eq!(sources(&first), [Source::Event], "{}", shape.name());
        assert!(faults(&first).is_empty(), "{}", shape.name());
        assert!(delivery.tool_input_failed());
        assert_eq!(sources(&delivery.part(b"l2")), [Source::Event], "{}", shape.name());
        assert_eq!(
            delivery.close_group(),
            [Step::Fault(Fault::ApplyPatch)],
            "{}",
            shape.name()
        );
    }
}

#[test]
fn a_one_line_group_is_a_line() {
    let check = ToolCheck {
        fail_on: Some(b"l1"),
        ..Default::default()
    };
    let mut delivery = checked(Shape::XaiLines, Format::OpenAI, check);
    let steps = delivery.line(b"l1");
    assert_eq!(sources(&steps), [Source::Event]);
    assert_eq!(steps.last(), Some(&Step::Fault(Fault::ApplyPatch)));
}

#[test]
fn meta_part_strips_one_blank_line_and_flushes_complete_responses_lines() {
    let (mut delivery, seen) = scripted(Shape::MetaLines, Format::OpenAI);
    delivery.part(b"data: {\"a\":1}\n\n\n\n");
    assert_eq!(*seen.lock().unwrap(), [b"data: {\"a\":1}\n\n".to_vec()]);

    let flushing = || ToolCheck {
        flush: true,
        ..Default::default()
    };
    let mut delivery = checked(Shape::MetaLines, Format::OpenAIResponse, flushing());
    assert_eq!(chunks(&delivery.part(b"x\n\n")), [&b"chunk"[..], b"flushed"]);
    assert_eq!(chunks(&delivery.part(b"x")), [&b"chunk"[..]]);
    let mut delivery = checked(Shape::MetaLines, Format::OpenAI, flushing());
    assert_eq!(chunks(&delivery.part(b"x\n\n")), [&b"chunk"[..]]);
}

#[test]
fn meta_adds_responses_usage_details_to_the_input_line() {
    let line: &[u8] =
        br#"data: {"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":2}}}"#;
    let expected = crate::openai_compat_payload::ensure_responses_usage_details(line);
    assert_ne!(expected, line);
    let (mut delivery, seen) = scripted(Shape::MetaLines, Format::OpenAIResponse);
    delivery.part(line);
    assert_eq!(*seen.lock().unwrap(), [expected]);
    let (mut delivery, seen) = scripted(Shape::MetaLines, Format::OpenAI);
    delivery.part(line);
    assert_eq!(*seen.lock().unwrap(), [line.to_vec()]);
}

#[test]
fn xai_without_a_pair_passes_every_line_through() {
    assert!(cpa_translate::pair(Format::Codex, Format::Codex).is_none());
    let mut delivery = Shape::XaiLines.stream(Format::Codex, &ctx());
    assert_eq!(chunks(&delivery.line(b"data: [DONE]")), [&b"data: [DONE]"[..]]);
    assert!(delivery.end(End::Clean).is_empty());
}

#[test]
fn shapes_that_need_a_pair_fault_without_one() {
    let missing = || {
        Fault::Translate(cpa_translate::Error(
            "response translation pair is not registered".into(),
        ))
    };
    for shape in [
        Shape::InteractionsEvents,
        Shape::OpenAILines,
        Shape::ResponsesLines,
        Shape::CodexEvents,
        Shape::MetaLines,
        Shape::ClaudeEvents,
    ] {
        assert!(
            cpa_translate::pair(Format::Codex, shape.upstream()).is_none(),
            "{shape:?}"
        );
        let mut delivery = shape.stream(Format::Codex, &ctx());
        assert_eq!(faults(&delivery.line(b"data: {}\n\n")), [missing()], "{shape:?} line");
        let mut delivery = shape.stream(Format::Codex, &ctx());
        // Devin's clean end flushes even after its `[DONE]` faulted, so it can fault twice.
        assert_eq!(
            faults(&delivery.end(End::Clean)).first(),
            Some(&missing()),
            "{shape:?} end"
        );
    }
    let mut devin = Shape::InteractionsEvents.stream(Format::Interactions, &ctx());
    assert!(faults(&devin.line(b"{}")).is_empty());
}

/// Echoes each event; tool input fails on the event equal to `reject`.
pub(crate) struct RejectsOn {
    pub(crate) reject: &'static [u8],
    pub(crate) failed: bool,
}

impl StreamTranslator for RejectsOn {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        self.failed |= event == self.reject;
        Ok(vec![Bytes::copy_from_slice(event)])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(Vec::new())
    }

    fn tool_input_failed(&self) -> bool {
        self.failed
    }
}
