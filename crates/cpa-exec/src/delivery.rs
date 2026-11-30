//! How executors feed the stream translator. Each [`Shape`] is one executor's way of
//! passing what it read from the upstream: which bytes make one translator event, what
//! the end of the stream sends, and which conditions end the stream with a fault. The
//! translation goldens drive the same shapes, so they record translator output for the
//! input the translator really sees.
//!
//! A [`Delivery`] owns the translator and returns [`Step`]s. Client-side work (framing
//! for the client, usage details on translated chunks, the Claude input-token estimate,
//! usage and capture sinks, and building the error a fault ends the stream with) stays
//! in the executor. Meta's usage details on the input line are a shape edit.

use bytes::Bytes;
use cpa_common::json as gj;
use cpa_core::config::go_trim_space;
use cpa_core::exec::ExecStream;
use cpa_core::format::Format;
use cpa_translate::stream::StreamOptions;
use cpa_translate::{ResponseCtx, StreamTranslator};
use futures_util::StreamExt;

use crate::openai_compat_payload::error_event;

/// One executor's way of feeding the stream translator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// `gemini.rs` generateContent: each scanned line's bare JSON payload, with
    /// non-terminal usage filtered.
    GeminiPayloads,
    /// `antigravity.rs`: each payload after [`antigravity_payloads`] joined it, as one
    /// whole event.
    AntigravityPayloads,
    /// `vertex.rs`: every scanned line, prefixes and blank lines included.
    GeminiRawLines,
    /// `aistudio.rs`: each SSE frame of a relay chunk as one whole event.
    GeminiWholeFrames,
    /// `gemini.rs` native Interactions: every scanned line; the translator groups them
    /// into frames.
    InteractionsLines,
    /// `devin.rs`: Interactions events the executor builds from Devin's own protocol.
    InteractionsEvents,
    /// `openai_compat.rs`: scanned SSE lines grouped into frames; each data frame's
    /// trimmed payload as one `data: <payload>\n\n` event, with Go's frame checks.
    OpenAIFrames,
    /// `kimi.rs` chat completions: each non-empty scanned line, one trailing blank line
    /// stripped.
    OpenAILines,
    /// `kimi.rs` native Responses translated for another client: each non-empty scanned
    /// line, one trailing blank line stripped.
    ResponsesLines,
    /// `codex.rs` `translate_stream`: each processed Codex event. Tool input is not
    /// checked: the executor keeps streaming after a rejection and reads
    /// [`Delivery::tool_input_failed`] to skip its post-processing.
    CodexEvents,
    /// `xai.rs`: the apply_patch bridge's lines for one upstream line, fed with
    /// [`Delivery::part`] and closed with [`Delivery::close_group`].
    XaiLines,
    /// `meta.rs`: as xAI, with one trailing blank line stripped, Responses usage details
    /// added to each line for a Responses client, and that client's frame flushed after
    /// a line that ended in a blank line.
    MetaLines,
    /// `translate.rs`: each native SSE event the Claude relay yields.
    ClaudeEvents,
}

/// How the upstream stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The upstream finished normally.
    Clean,
    /// A read error, or a stream that ended without its terminator.
    Broken,
}

/// What produced a chunk; executors post-process chunks by source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// An upstream event.
    Event,
    /// The translator's tool-input finalization.
    Finalize,
    /// A synthetic `[DONE]`.
    Done,
    /// The translator's final flush.
    Finish,
}

/// Which usage observation a payload feeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Observed {
    /// A line or frame payload the usage reporter reads model and usage from.
    Line,
    /// A payload the reporter reads only the response model from.
    ModelLine,
}

/// A condition that ends the stream; the executor builds the error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The translator rejected apply_patch tool input, or a non-stream translation
    /// failed or came out empty.
    ApplyPatch,
    /// The translator returned an error.
    Translate(cpa_translate::Error),
    /// The upstream ended before the end the client needs.
    MissingFinish,
    /// The upstream sent an error object in the stream.
    UpstreamError { status: u16, payload: Bytes },
    /// An OpenAI-compatible frame Go rejects; the text is the error message.
    Malformed(&'static str),
    /// The translator rejected apply_patch tool input during the finalization at the end
    /// of an OpenAI-compatible, Kimi chat or Claude-upstream stream.
    FinalizeApplyPatch,
}

impl Fault {
    /// The name a golden records.
    pub fn name(&self) -> &'static str {
        match self {
            Fault::ApplyPatch | Fault::FinalizeApplyPatch => "apply_patch",
            Fault::Translate(_) => "translate",
            Fault::MissingFinish => "missing_finish",
            Fault::UpstreamError { .. } => "upstream_error",
            Fault::Malformed(_) => "malformed",
        }
    }
}

/// One result of feeding the translator. A fault ends a batch of steps, except in a
/// Devin clean end, which flushes after a `[DONE]` fault (see [`Delivery::end`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Chunk(Source, Bytes),
    Observe(Observed, Bytes),
    Fault(Fault),
}

impl Shape {
    /// The name goldens use for this shape's own files.
    pub fn name(self) -> &'static str {
        match self {
            Shape::GeminiPayloads => "gemini",
            Shape::AntigravityPayloads => "antigravity",
            Shape::GeminiRawLines => "vertex",
            Shape::GeminiWholeFrames => "aistudio",
            Shape::InteractionsLines => "interactions",
            Shape::InteractionsEvents => "devin",
            Shape::OpenAIFrames => "compat",
            Shape::OpenAILines => "kimi",
            Shape::ResponsesLines => "kimi-responses",
            Shape::CodexEvents => "codex",
            Shape::XaiLines => "xai",
            Shape::MetaLines => "meta",
            Shape::ClaudeEvents => "claude",
        }
    }

    /// The upstream format the translator reads.
    pub fn upstream(self) -> Format {
        match self {
            Shape::GeminiPayloads | Shape::GeminiRawLines | Shape::GeminiWholeFrames => Format::Gemini,
            Shape::AntigravityPayloads => Format::Antigravity,
            Shape::InteractionsLines | Shape::InteractionsEvents => Format::Interactions,
            Shape::OpenAIFrames | Shape::OpenAILines => Format::OpenAI,
            Shape::ResponsesLines => Format::OpenAIResponse,
            Shape::CodexEvents | Shape::XaiLines | Shape::MetaLines => Format::Codex,
            Shape::ClaudeEvents => Format::Claude,
        }
    }

    /// Every shape that feeds `upstream`, the one whose output the shared goldens
    /// record first.
    pub fn for_upstream(upstream: Format) -> &'static [Shape] {
        match upstream {
            Format::Gemini => &[Shape::GeminiPayloads, Shape::GeminiRawLines, Shape::GeminiWholeFrames],
            Format::Antigravity => &[Shape::AntigravityPayloads],
            Format::Interactions => &[Shape::InteractionsLines, Shape::InteractionsEvents],
            Format::OpenAI => &[Shape::OpenAIFrames, Shape::OpenAILines],
            Format::OpenAIResponse => &[Shape::ResponsesLines],
            Format::Codex => &[Shape::CodexEvents, Shape::XaiLines, Shape::MetaLines],
            Format::Claude => &[Shape::ClaudeEvents],
        }
    }

    fn options(self) -> StreamOptions {
        match self {
            Shape::AntigravityPayloads => StreamOptions {
                whole_events: true,
                ..Default::default()
            },
            Shape::GeminiWholeFrames => StreamOptions {
                whole_events: true,
                chunk: Some(crate::aistudio::ensure_colon_spaced_json),
            },
            _ => StreamOptions::default(),
        }
    }

    /// A delivery for `client` with the registered translator, built with this shape's
    /// options, or without a registered pair one that passes each event through (Go's
    /// `TranslateStream` fallback; [`Identity`] for OpenAI-compatible frames,
    /// [`PassThrough`] for xAI). Devin, Kimi, Codex, Meta and Claude need a pair: their
    /// executors check for one first, and without it the stream ends with
    /// [`Fault::Translate`] instead of passing nothing. Devin frames events itself for an
    /// Interactions client.
    pub fn stream(self, client: Format, ctx: &ResponseCtx<'_>) -> Delivery {
        if self == Shape::InteractionsEvents && client == Format::Interactions {
            return self.stream_with_translator(client, None);
        }
        let options = self.options();
        let translator =
            cpa_translate::stream_with(client, self.upstream(), ctx, options).or_else(|| self.fallback(options));
        self.stream_with_translator(client, translator)
    }

    /// The translator without a registered pair (see [`Shape::stream`]).
    fn fallback(self, options: StreamOptions) -> Option<Box<dyn StreamTranslator>> {
        match self {
            Shape::InteractionsEvents
            | Shape::OpenAILines
            | Shape::ResponsesLines
            | Shape::CodexEvents
            | Shape::MetaLines
            | Shape::ClaudeEvents => Some(Box::new(NotRegistered)),
            Shape::OpenAIFrames => Some(Box::new(Identity)),
            Shape::XaiLines => Some(Box::new(PassThrough)),
            _ => Some(Box::new(Unregistered(options))),
        }
    }

    /// [`Shape::stream`] with a given translator.
    pub fn stream_with_translator(self, client: Format, translator: Option<Box<dyn StreamTranslator>>) -> Delivery {
        Delivery {
            shape: self,
            client,
            translator,
            state: match self {
                Shape::GeminiPayloads | Shape::GeminiRawLines => ShapeState::Finish(false),
                Shape::InteractionsLines => ShapeState::Frame(Vec::new()),
                Shape::OpenAIFrames => ShapeState::OpenAI(OpenAIFrames::default()),
                _ => ShapeState::None,
            },
        }
    }
}

/// The non-stream translation of an `upstream` body for `client`: the registered
/// transform, or the body itself when none is registered. A failed or empty translation
/// is [`Fault::ApplyPatch`] (Go's empty-output check).
pub fn body(client: Format, upstream: Format, ctx: &ResponseCtx<'_>, data: &[u8]) -> Result<Vec<u8>, Fault> {
    let out = match cpa_translate::pair(client, upstream) {
        Some(pair) => (pair.non_stream)(ctx, data).map_err(|_| Fault::ApplyPatch)?,
        None => data.to_vec(),
    };
    if out.is_empty() {
        return Err(Fault::ApplyPatch);
    }
    Ok(out)
}

/// The translator and per-stream state of one shape.
pub struct Delivery {
    shape: Shape,
    client: Format,
    translator: Option<Box<dyn StreamTranslator>>,
    state: ShapeState,
}

/// Stream state that only some shapes keep; the shape picks its variant.
enum ShapeState {
    None,
    /// Gemini and Vertex: a line carried a finish signal (`geminiStreamHasFinishSignal`).
    Finish(bool),
    /// Interactions lines: Go's frame, whose payload each blank line and the end hand to
    /// the usage reporter (emitFrame's observation).
    Frame(Vec<u8>),
    OpenAI(OpenAIFrames),
}

/// The OpenAI-compatible frame loop's state.
#[derive(Default)]
struct OpenAIFrames {
    /// The pending frame's event name and data lines.
    event: String,
    data: Vec<Vec<u8>>,
    /// A choice carried a `finish_reason`.
    saw_finish: bool,
    /// A `[DONE]` frame went through the translator.
    seen_done: bool,
    /// A `[DONE]` frame ended the stream (see [`Delivery::ended`]).
    ended: bool,
}

impl Delivery {
    /// One input: a scanned line, a joined payload, a relay chunk or a built event,
    /// depending on the shape.
    pub fn line(&mut self, input: &[u8]) -> Vec<Step> {
        let mut steps = Vec::new();
        if self.ended() {
            return steps;
        }
        match self.shape {
            Shape::GeminiPayloads => {
                self.note_finish(input);
                let filtered = crate::gemini_stream::filter_sse_usage_metadata(input);
                // Go observes the response model on the raw line and usage on the
                // filtered payload; the filter only drops non-terminal usageMetadata,
                // which the model reader ignores.
                steps.push(Step::Observe(Observed::Line, Bytes::copy_from_slice(&filtered)));
                if let Some(payload) = crate::gemini_stream::json_payload(&filtered) {
                    self.translate(payload, Source::Event, &mut steps);
                }
            }
            Shape::GeminiRawLines => {
                // Go's reporter sees each raw line (model and usage, unfiltered).
                steps.push(Step::Observe(Observed::Line, Bytes::copy_from_slice(input)));
                self.note_finish(input);
                self.translate(&line_event(input), Source::Event, &mut steps);
            }
            Shape::AntigravityPayloads => self.antigravity_payload(input, &mut steps),
            Shape::GeminiWholeFrames => {
                for frame in crate::aistudio::split_relay_frames(input) {
                    let filtered = crate::gemini_stream::filter_sse_usage_metadata(&frame);
                    steps.push(Step::Observe(Observed::Line, Bytes::copy_from_slice(&filtered)));
                    if self.translate(&filtered, Source::Event, &mut steps) {
                        break;
                    }
                }
            }
            Shape::InteractionsLines => {
                if input.trim_ascii().is_empty() {
                    self.report_frame(&mut steps);
                } else if let ShapeState::Frame(frame) = &mut self.state {
                    if !frame.is_empty() {
                        frame.push(b'\n');
                    }
                    frame.extend_from_slice(input);
                }
                self.translate(&line_event(input), Source::Event, &mut steps);
            }
            Shape::InteractionsEvents => {
                if self.client == Format::Interactions {
                    steps.push(Step::Chunk(Source::Event, sse_data(input)));
                } else {
                    // The shared Interactions-upstream adapter reads SSE: one event per
                    // blank line.
                    self.translate(&[input, b"\n\n"].concat(), Source::Event, &mut steps);
                }
            }
            Shape::OpenAIFrames => self.openai_line(input, &mut steps),
            Shape::OpenAILines | Shape::ResponsesLines => {
                // Bridge frames end in a blank line; Go hands the translator the whole
                // chunk, which it trims.
                if !input.is_empty() {
                    let line = input.strip_suffix(b"\n\n").unwrap_or(input);
                    self.translate(line, Source::Event, &mut steps);
                }
            }
            Shape::CodexEvents => {
                self.send(input, Source::Event, &mut steps);
            }
            Shape::ClaudeEvents => {
                self.translate(input, Source::Event, &mut steps);
            }
            Shape::XaiLines | Shape::MetaLines => {
                steps = self.part(input);
                if !steps.iter().any(|step| matches!(step, Step::Fault(_))) {
                    steps.extend(self.close_group());
                }
            }
        }
        steps
    }

    /// One line of a bridge group (xAI and Meta), without the tool-input check, which
    /// [`Delivery::close_group`] runs once for the group. Any other shape: [`Delivery::line`].
    pub fn part(&mut self, input: &[u8]) -> Vec<Step> {
        let mut steps = Vec::new();
        match self.shape {
            Shape::XaiLines => {
                self.send(input, Source::Event, &mut steps);
            }
            Shape::MetaLines => {
                // Bridge frames end in a blank line; Go hands the translator the whole
                // chunk, which it trims, and a Responses route's framer ends the frame at
                // that blank line.
                let complete = input.ends_with(b"\n\n");
                let line = input.strip_suffix(b"\n\n").unwrap_or(input);
                let responses = self.client == Format::OpenAIResponse;
                let line = if responses {
                    crate::openai_compat_payload::ensure_responses_usage_details(line)
                } else {
                    line.to_vec()
                };
                if !self.send(&line, Source::Event, &mut steps) && complete && responses {
                    steps.extend(self.flush().into_iter().map(|chunk| Step::Chunk(Source::Event, chunk)));
                }
            }
            _ => return self.line(input),
        }
        steps
    }

    /// The tool-input check that closes a bridge group: [`Fault::ApplyPatch`] once tool
    /// input failed.
    pub fn close_group(&mut self) -> Vec<Step> {
        let mut steps = Vec::new();
        if !self.ended() {
            self.checked(&mut steps);
        }
        steps
    }

    /// Whether the translator rejected apply_patch tool input.
    pub fn tool_input_failed(&self) -> bool {
        self.translator.as_ref().is_some_and(|t| t.tool_input_failed())
    }

    /// True once the shape ended the stream itself: an OpenAI-compatible `[DONE]` frame
    /// ran the clean end in the batch that carried it, or its translation faulted. The
    /// caller stops reading; every later call returns no steps.
    pub fn ended(&self) -> bool {
        matches!(&self.state, ShapeState::OpenAI(frames) if frames.ended)
    }

    /// [`Shape::GeminiWholeFrames`]: a whole relay HTTP response, then the clean end.
    pub fn whole(&mut self, payload: &[u8]) -> Vec<Step> {
        let mut steps = Vec::new();
        if !self.ended() && !self.translate(payload, Source::Event, &mut steps) {
            steps.extend(self.end(End::Clean));
        }
        steps
    }

    /// The end of the upstream stream.
    ///
    /// Gemini and Vertex: a clean end finalizes tool input, then sends `[DONE]` and the
    /// final flush; a Claude client whose stream carried no finish signal gets
    /// [`Fault::MissingFinish`] instead. A broken end only finalizes.
    ///
    /// Antigravity: as Gemini, without the finish-signal rule. AI Studio: as Antigravity,
    /// with a broken end that also runs the final flush. Interactions lines, either way:
    /// the pending frame (Go's final emitFrame), then finalization and the final flush.
    ///
    /// Devin events: a clean end sends `[DONE]` and the final flush without finalizing,
    /// and runs the flush even after a `[DONE]` fault, so its steps may hold a fault
    /// before more chunks. An Interactions client gets `data: [DONE]` instead. A broken
    /// end only finalizes, and the executor may still send events after it.
    ///
    /// OpenAI frames: a `[DONE]` frame runs this clean end itself (see
    /// [`Delivery::ended`]). A clean end processes a pending frame that has data, then
    /// finalizes; without `[DONE]`, a Responses client, or a Claude client
    /// whose stream carried no `finish_reason`, gets [`Fault::MissingFinish`] and every
    /// other client a synthetic `data: [DONE]`; then the final flush. Kimi chat lines: a
    /// clean end finalizes, then sends `[DONE]` and the final flush. Both shapes' broken
    /// end only finalizes, their finalization fails with [`Fault::FinalizeApplyPatch`],
    /// and neither checks tool input after the synthetic `[DONE]` or the final flush.
    /// Kimi Responses lines, Codex events, and xAI and Meta lines: a clean end is only
    /// the final flush, with no tool-input check after it, and a broken end does nothing.
    ///
    /// Claude events, either way: finalization, whose failure is
    /// [`Fault::FinalizeApplyPatch`], then for a clean end the final flush with no
    /// tool-input check.
    pub fn end(&mut self, end: End) -> Vec<Step> {
        let mut steps = Vec::new();
        if self.ended() {
            return steps;
        }
        match (self.shape, end) {
            (Shape::GeminiPayloads | Shape::GeminiRawLines, End::Broken) => {
                self.finalize(&mut steps);
            }
            (Shape::GeminiPayloads | Shape::GeminiRawLines, End::Clean) => {
                if self.client == Format::Claude && !self.saw_finish() {
                    if !self.finalize(&mut steps) {
                        steps.push(Step::Fault(Fault::MissingFinish));
                    }
                } else {
                    self.end_with_done(b"[DONE]", &mut steps);
                }
            }
            (Shape::AntigravityPayloads, End::Broken) => {
                self.finalize(&mut steps);
            }
            (Shape::AntigravityPayloads | Shape::GeminiWholeFrames, End::Clean) => {
                self.end_with_done(b"[DONE]", &mut steps);
            }
            (Shape::GeminiWholeFrames, End::Broken) => {
                let _ = self.finalize(&mut steps) || self.finish(&mut steps);
            }
            (Shape::InteractionsLines, _) => {
                self.report_frame(&mut steps);
                let _ = self.translate(b"\n", Source::Event, &mut steps)
                    || self.finalize(&mut steps)
                    || self.finish(&mut steps);
            }
            (Shape::InteractionsEvents, End::Clean) => {
                if self.client == Format::Interactions {
                    steps.push(Step::Chunk(Source::Done, sse_data(b"[DONE]")));
                } else {
                    // Devin sends the synthetic `[DONE]` like an event, then flushes
                    // whatever that answered.
                    self.translate(b"[DONE]\n\n", Source::Done, &mut steps);
                    self.finish(&mut steps);
                }
            }
            (Shape::InteractionsEvents, End::Broken) => {
                self.finalize(&mut steps);
            }
            (Shape::OpenAIFrames, End::Clean) => self.openai_end(&mut steps),
            (Shape::OpenAIFrames | Shape::OpenAILines, End::Broken) => {
                self.finalize(&mut steps);
            }
            (Shape::OpenAILines, End::Clean) => {
                let _ = self.finalize(&mut steps)
                    || self.send(b"[DONE]", Source::Done, &mut steps)
                    || self.close(&mut steps);
            }
            (Shape::ResponsesLines | Shape::CodexEvents | Shape::XaiLines | Shape::MetaLines, End::Clean) => {
                self.close(&mut steps);
            }
            (Shape::ResponsesLines | Shape::CodexEvents | Shape::XaiLines | Shape::MetaLines, End::Broken) => {}
            (Shape::ClaudeEvents, End::Clean) => {
                let _ = self.finalize(&mut steps) || self.close(&mut steps);
            }
            (Shape::ClaudeEvents, End::Broken) => {
                self.finalize(&mut steps);
            }
        }
        steps
    }

    /// Client frames still pending, before a terminal error is written.
    pub fn flush(&mut self) -> Vec<Bytes> {
        self.translator.as_mut().map(|t| t.flush_frames()).unwrap_or_default()
    }

    /// One Antigravity payload from [`antigravity_payloads`].
    fn antigravity_payload(&mut self, item: &[u8], steps: &mut Vec<Step>) {
        // A payload joined from several lines; its usage is not observed (Go reads usage
        // from each scanned line, and no part of a split payload parses alone).
        let assembled = item.contains(&b'\n');
        if !assembled {
            steps.push(Step::Observe(Observed::Line, Bytes::copy_from_slice(item)));
        }
        let Some(payload) = crate::gemini_stream::json_payload(item) else {
            return;
        };
        // Go v8.0.27 (4e4dede4): an `error` object ends the stream with its code (502
        // outside 400 to 599) and the payload as the message.
        let error = gj::get(payload, "error");
        if error.exists() {
            let code = error.get("code").int();
            let status = u16::try_from(code)
                .ok()
                .filter(|c| (400..=599).contains(c))
                .unwrap_or(502);
            steps.push(Step::Fault(Fault::UpstreamError {
                status,
                payload: Bytes::copy_from_slice(payload),
            }));
            return;
        }
        if assembled {
            steps.push(Step::Observe(Observed::ModelLine, Bytes::copy_from_slice(payload)));
        }
        self.translate(payload, Source::Event, steps);
    }

    /// One OpenAI-compatible scanned line: a blank line processes the pending frame, and
    /// a bare JSON line is an upstream error payload.
    fn openai_line(&mut self, input: &[u8], steps: &mut Vec<Step>) {
        let line = go_trim_space(input);
        if line.is_empty() {
            self.openai_frame(steps);
            return;
        }
        let ShapeState::OpenAI(frames) = &mut self.state else {
            return;
        };
        if let Some(rest) = line.strip_prefix(b"data:") {
            frames.data.push(go_trim_space(rest).to_vec());
        } else if let Some(rest) = line.strip_prefix(b"event:") {
            frames.event = String::from_utf8_lossy(go_trim_space(rest)).into_owned();
        } else if line.starts_with(b"{") || line.starts_with(b"[") {
            steps.push(Step::Fault(Fault::UpstreamError {
                status: 502,
                payload: Bytes::copy_from_slice(line),
            }));
        }
    }

    /// `processFrame`: the pending OpenAI-compatible frame; true once the stream must
    /// stop.
    fn openai_frame(&mut self, steps: &mut Vec<Step>) -> bool {
        let ShapeState::OpenAI(frames) = &mut self.state else {
            return false;
        };
        let event = std::mem::take(&mut frames.event);
        let data = std::mem::take(&mut frames.data);
        let mut fault = |fault| {
            steps.push(Step::Fault(fault));
            true
        };
        if data.is_empty() {
            return error_event(&event) && fault(Fault::Malformed("upstream error event ended without data"));
        }
        if data.len() > 1 && data.iter().any(|d| go_trim_space(d) == b"[DONE]") {
            return fault(Fault::Malformed(
                "upstream stream ended with incomplete data before [DONE]",
            ));
        }
        let joined = data.join(&b"\n"[..]);
        let payload = go_trim_space(&joined);
        let done = payload == b"[DONE]";
        if done && error_event(&event) {
            return fault(Fault::Malformed("upstream error event ended before [DONE]"));
        }
        if !done {
            if !crate::openai_compat_go::json_valid(payload) {
                return fault(Fault::Malformed("upstream stream ended with incomplete SSE data frame"));
            }
            if let Some(status) = crate::openai_compat_payload::stream_data_error(payload, &event) {
                return fault(Fault::UpstreamError {
                    status,
                    payload: Bytes::copy_from_slice(payload),
                });
            }
            frames.saw_finish |= gj::get(payload, "choices")
                .array()
                .iter()
                .any(|choice| !go_trim_space(&choice.get("finish_reason").bytes()).is_empty());
        }
        let source = if done { Source::Done } else { Source::Event };
        let failed = self.translate(&[&b"data: "[..], payload, b"\n\n"].concat(), source, steps);
        if !done {
            return failed;
        }
        if let ShapeState::OpenAI(frames) = &mut self.state {
            frames.seen_done = !failed;
            frames.ended = true;
        }
        if !failed {
            self.openai_end(steps);
        }
        true
    }

    /// The OpenAI-compatible clean end (see [`Delivery::end`]).
    fn openai_end(&mut self, steps: &mut Vec<Step>) {
        let (seen_done, pending) = match &self.state {
            ShapeState::OpenAI(frames) => (frames.seen_done, !frames.data.is_empty()),
            _ => (false, false),
        };
        if !seen_done && pending && self.openai_frame(steps) {
            return;
        }
        if self.finalize(steps) {
            return;
        }
        if !seen_done {
            if self.client == Format::OpenAIResponse || (self.client == Format::Claude && !self.saw_finish()) {
                steps.push(Step::Fault(Fault::MissingFinish));
                return;
            }
            if self.send(b"data: [DONE]\n\n", Source::Done, steps) {
                return;
            }
        }
        self.close(steps);
    }

    /// emitFrame's `ObserveResponseModel(payload)` and `ParseInteractionsStreamUsage`.
    fn report_frame(&mut self, steps: &mut Vec<Step>) {
        let ShapeState::Frame(frame) = &mut self.state else {
            return;
        };
        let payload = cpa_translate::stream::interactions_frame_payload(frame);
        frame.clear();
        if !payload.is_empty() {
            steps.push(Step::Observe(Observed::Line, Bytes::from(payload)));
        }
    }

    /// Gemini and Vertex: records a line's finish signal.
    fn note_finish(&mut self, line: &[u8]) {
        if let ShapeState::Finish(seen) = &mut self.state {
            *seen |= crate::gemini::gemini_stream_has_finish_signal(line);
        }
    }

    /// Whether the upstream signalled its finish: a Gemini finish signal or an
    /// OpenAI-compatible `finish_reason`.
    fn saw_finish(&self) -> bool {
        match &self.state {
            ShapeState::Finish(seen) => *seen,
            ShapeState::OpenAI(frames) => frames.saw_finish,
            ShapeState::None | ShapeState::Frame(_) => false,
        }
    }

    /// One translator event, then the tool-input check; true once the stream must stop.
    fn translate(&mut self, event: &[u8], source: Source, steps: &mut Vec<Step>) -> bool {
        self.send(event, source, steps) || self.checked(steps)
    }

    /// One translator event without the tool-input check; true on a translate error.
    fn send(&mut self, event: &[u8], source: Source, steps: &mut Vec<Step>) -> bool {
        let Some(translator) = self.translator.as_mut() else {
            return false;
        };
        match translator.event(event) {
            Ok(chunks) => steps.extend(chunks.into_iter().map(|chunk| Step::Chunk(source, chunk))),
            Err(error) => {
                steps.push(Step::Fault(Fault::Translate(error)));
                return true;
            }
        }
        false
    }

    /// helps.EndApplyPatchStream: the tool-input finalization when the upstream ends,
    /// before any synthetic `[DONE]`.
    fn finalize(&mut self, steps: &mut Vec<Step>) -> bool {
        let Some(translator) = self.translator.as_mut() else {
            return false;
        };
        let chunks = translator.finalize_tool_input();
        steps.extend(chunks.into_iter().map(|chunk| Step::Chunk(Source::Finalize, chunk)));
        match self.shape {
            Shape::OpenAIFrames | Shape::OpenAILines | Shape::ClaudeEvents => {
                let failed = translator.tool_input_failed();
                if failed {
                    steps.push(Step::Fault(Fault::FinalizeApplyPatch));
                }
                failed
            }
            _ => self.checked(steps),
        }
    }

    /// The translator's final flush, then the tool-input check.
    fn finish(&mut self, steps: &mut Vec<Step>) -> bool {
        self.close(steps) || self.checked(steps)
    }

    /// The translator's final flush without the tool-input check; true on a translate
    /// error.
    fn close(&mut self, steps: &mut Vec<Step>) -> bool {
        let Some(translator) = self.translator.as_mut() else {
            return false;
        };
        match translator.finish() {
            Ok(chunks) => steps.extend(chunks.into_iter().map(|chunk| Step::Chunk(Source::Finish, chunk))),
            Err(error) => {
                steps.push(Step::Fault(Fault::Translate(error)));
                return true;
            }
        }
        false
    }

    /// Finalization, then `done` through the translator, then the final flush, each
    /// only while the stream has not stopped.
    fn end_with_done(&mut self, done: &[u8], steps: &mut Vec<Step>) -> bool {
        self.finalize(steps) || self.translate(done, Source::Done, steps) || self.finish(steps)
    }

    /// helps.StopApplyPatchStream: invalid apply_patch input ends the stream after the
    /// frames already returned.
    fn checked(&self, steps: &mut Vec<Step>) -> bool {
        let failed = self.translator.as_ref().is_some_and(|t| t.tool_input_failed());
        if failed {
            steps.push(Step::Fault(Fault::ApplyPatch));
        }
        failed
    }
}

/// The Antigravity stream loop's line handling before a payload is used (Go v8.0.27,
/// 4e4dede4): each scanned line with its non-terminal usage filtered, and a JSON payload
/// split over several lines joined (each later line trimmed and without `data:`,
/// newline-separated) until the joined text parses. A joined payload is one item with
/// newlines in it, which a scanned line never has. Lines that end no pending payload
/// are not validated again, so joining stays linear in the payload's size.
#[derive(Default)]
pub struct PayloadJoiner {
    pending: Vec<u8>,
}

impl PayloadJoiner {
    /// The item `line` completes, if any.
    pub fn push(&mut self, line: &[u8]) -> Option<Bytes> {
        let filtered = crate::gemini_stream::filter_sse_usage_metadata(line);
        if self.pending.is_empty() {
            return match crate::gemini_stream::json_payload(&filtered) {
                Some(payload) if !gj::valid(payload) => {
                    self.pending = payload.to_vec();
                    None
                }
                _ => Some(Bytes::from(filtered)),
            };
        }
        let mut piece = go_trim_space(&filtered);
        if let Some(rest) = piece.strip_prefix(b"data:") {
            piece = go_trim_space(rest);
        }
        if !piece.is_empty() {
            self.pending.push(b'\n');
            self.pending.extend_from_slice(piece);
        }
        // The pending text starts with `{` and its pieces are trimmed, so it can only
        // become valid with a piece that ends in `}`.
        (piece.ends_with(b"}") && gj::valid(&self.pending)).then(|| Bytes::from(std::mem::take(&mut self.pending)))
    }
}

/// [`PayloadJoiner`] over a stream of scanned lines; errors pass through.
pub fn antigravity_payloads(lines: ExecStream) -> ExecStream {
    lines
        .scan(PayloadJoiner::default(), |joiner, item| {
            let out = match item {
                Ok(line) => joiner.push(&line).map(Ok),
                Err(error) => Some(Err(error)),
            };
            std::future::ready(Some(out))
        })
        .filter_map(std::future::ready)
        .boxed()
}

/// `data: <payload>\n\n`.
fn sse_data(payload: &[u8]) -> Bytes {
    Bytes::from([&b"data: "[..], payload, b"\n\n"].concat())
}

/// The terminator executors append to a scanned line to pass it as one translator
/// event. The translators split events like bufio.ScanLines, which drops one `\r`
/// before each `\n`, so `\r\n` hands them the line exactly as Go's scanner returned it
/// (including a trailing `\r` of its own).
pub(crate) const LINE_END: &[u8] = b"\r\n";

pub(crate) fn line_event(line: &[u8]) -> Vec<u8> {
    [line, LINE_END].concat()
}

/// Go's `TranslateStream` without a registered transform: the payload as one chunk.
/// The Gemini, Antigravity, Vertex, AI Studio and Interactions-lines shapes use it when no
/// pair is registered (today a Codex client of a Gemini upstream). Executors that pass scanned lines as line events get the line back
/// without the terminator.
#[derive(Default)]
pub(crate) struct Unregistered(pub(crate) StreamOptions);

impl StreamTranslator for Unregistered {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        let line = if self.0.whole_events {
            event
        } else {
            event.strip_suffix(LINE_END).unwrap_or(event)
        };
        Ok(vec![match self.0.chunk {
            Some(hook) => Bytes::from(hook(line)),
            None => Bytes::copy_from_slice(line),
        }])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(Vec::new())
    }
}

/// The translator of a shape that needs a registered pair when none is: every event and
/// the final flush fail, so the stream ends with an error instead of empty.
struct NotRegistered;

impl StreamTranslator for NotRegistered {
    fn event(&mut self, _event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Err(not_registered())
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Err(not_registered())
    }
}

fn not_registered() -> cpa_translate::Error {
    cpa_translate::Error("response translation pair is not registered".into())
}

/// Same-format passthrough when no pair is registered: one `data:` event per frame.
pub(crate) struct Identity;

impl StreamTranslator for Identity {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(if event.starts_with(b"data: [DONE]") {
            Vec::new()
        } else {
            vec![Bytes::copy_from_slice(event)]
        })
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;

/// xAI without a registered pair: every event as one chunk, `[DONE]` included (Go's
/// `TranslateStream` returns the line).
pub(crate) struct PassThrough;

impl StreamTranslator for PassThrough {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(vec![Bytes::copy_from_slice(event)])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, cpa_translate::Error> {
        Ok(Vec::new())
    }
}
