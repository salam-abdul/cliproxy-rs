//! How executors feed the stream translator. Each [`Shape`] is one executor's way of
//! passing what it read from the upstream: which bytes make one translator event, what
//! the end of the stream sends, and which conditions end the stream with a fault. The
//! translation goldens drive the same shapes, so they record translator output for the
//! input the translator really sees.
//!
//! A [`Delivery`] owns the translator and returns [`Step`]s. Client-side work (framing
//! for the client, usage details, the Claude input-token estimate, usage and capture
//! sinks, and building the error a fault ends the stream with) stays in the executor.

use bytes::Bytes;
use cpa_core::format::Format;
use cpa_translate::stream::StreamOptions;
use cpa_translate::{ResponseCtx, StreamTranslator};

/// One executor's way of feeding the stream translator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// `gemini.rs` generateContent: each scanned line's bare JSON payload, with
    /// non-terminal usage filtered.
    GeminiPayloads,
    /// `antigravity.rs`: each payload after the Antigravity joining stage, as one whole
    /// event.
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
    /// A Claude client's stream closed before any finish signal.
    MissingFinish,
    /// The upstream sent an error object in the stream.
    UpstreamError { status: u16, payload: Bytes },
}

impl Fault {
    /// The name a golden records.
    pub fn name(&self) -> &'static str {
        match self {
            Fault::ApplyPatch => "apply_patch",
            Fault::Translate(_) => "translate",
            Fault::MissingFinish => "missing_finish",
            Fault::UpstreamError { .. } => "upstream_error",
        }
    }
}

/// One result of feeding the translator. A batch of steps holds at most one fault, and
/// it is last, except where [`End::Clean`] of [`Shape::InteractionsEvents`] says
/// otherwise.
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
        }
    }

    /// The upstream format the translator reads.
    pub fn upstream(self) -> Format {
        match self {
            Shape::GeminiPayloads | Shape::GeminiRawLines | Shape::GeminiWholeFrames => Format::Gemini,
            Shape::AntigravityPayloads => Format::Antigravity,
            Shape::InteractionsLines | Shape::InteractionsEvents => Format::Interactions,
        }
    }

    /// Every shape that feeds `upstream`, the one whose output the shared goldens
    /// record first.
    pub fn for_upstream(upstream: Format) -> &'static [Shape] {
        match upstream {
            Format::Gemini => &[Shape::GeminiPayloads, Shape::GeminiRawLines, Shape::GeminiWholeFrames],
            Format::Antigravity => &[Shape::AntigravityPayloads],
            Format::Interactions => &[Shape::InteractionsLines, Shape::InteractionsEvents],
            _ => &[],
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
    /// options. Without a registered pair, Gemini-upstream shapes pass each event through
    /// (Go's `TranslateStream` fallback) and Interactions shapes translate nothing.
    pub fn stream(self, client: Format, ctx: &ResponseCtx<'_>) -> Delivery {
        let options = self.options();
        let translator = cpa_translate::stream_with(client, self.upstream(), ctx, options).or_else(|| {
            (self.upstream() != Format::Interactions)
                .then(|| Box::new(Unregistered(options)) as Box<dyn StreamTranslator>)
        });
        self.stream_with_translator(client, translator)
    }

    /// [`Shape::stream`] with a given translator.
    pub fn stream_with_translator(self, client: Format, translator: Option<Box<dyn StreamTranslator>>) -> Delivery {
        Delivery {
            shape: self,
            client,
            translator,
        }
    }

    /// The non-stream translation: the registered transform, or the body itself when
    /// none is registered. A failed or empty translation is [`Fault::ApplyPatch`] (Go's
    /// empty-output check).
    pub fn body(self, client: Format, ctx: &ResponseCtx<'_>, data: &[u8]) -> Result<Vec<u8>, Fault> {
        let out = match cpa_translate::pair(client, self.upstream()) {
            Some(pair) => (pair.non_stream)(ctx, data).map_err(|_| Fault::ApplyPatch)?,
            None => data.to_vec(),
        };
        if out.is_empty() {
            return Err(Fault::ApplyPatch);
        }
        Ok(out)
    }
}

/// The translator and per-stream state of one shape.
pub struct Delivery {
    shape: Shape,
    #[allow(dead_code)]
    client: Format,
    translator: Option<Box<dyn StreamTranslator>>,
}

impl Delivery {
    /// One input: a scanned line, a joined payload, a relay chunk or a built event,
    /// depending on the shape.
    pub fn line(&mut self, input: &[u8]) -> Vec<Step> {
        let _ = input;
        unimplemented!("{:?} line", self.shape)
    }

    /// [`Shape::GeminiWholeFrames`]: a whole relay HTTP response, then the clean end.
    pub fn whole(&mut self, payload: &[u8]) -> Vec<Step> {
        let _ = payload;
        unimplemented!("{:?} whole", self.shape)
    }

    /// The end of the upstream stream.
    pub fn end(&mut self, end: End) -> Vec<Step> {
        let _ = end;
        unimplemented!("{:?} end", self.shape)
    }

    /// Client frames still pending, before a terminal error is written.
    pub fn flush(&mut self) -> Vec<Bytes> {
        self.translator.as_mut().map(|t| t.flush_frames()).unwrap_or_default()
    }
}

/// Go's `TranslateStream` without a registered transform: the payload as one chunk.
/// Only Gemini upstreams reach it (a Codex client); every client format that takes the
/// native Interactions path has a registered Interactions pair. Executors that pass
/// scanned lines as line events get the line back without the terminator.
#[derive(Default)]
pub(crate) struct Unregistered(pub(crate) StreamOptions);

impl StreamTranslator for Unregistered {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, cpa_translate::Error> {
        let line = if self.0.whole_events {
            event
        } else {
            event.strip_suffix(crate::gemini::LINE_END).unwrap_or(event)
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

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod tests;
