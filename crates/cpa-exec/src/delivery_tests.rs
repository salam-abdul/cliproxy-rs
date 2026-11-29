use cpa_core::format::Format;
use cpa_translate::ResponseCtx;

use super::Shape;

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
    let body = Shape::GeminiPayloads.body(Format::Codex, &ctx(), br#"{"a":1}"#);
    assert_eq!(body, Ok(br#"{"a":1}"#.to_vec()));
}

#[test]
fn body_matches_the_registered_transform() {
    let pair = cpa_translate::pair(Format::OpenAI, Format::Gemini).unwrap();
    let expected = (pair.non_stream)(&ctx(), GEMINI_TEXT).unwrap();
    assert!(!expected.is_empty());
    assert_eq!(
        Shape::GeminiPayloads.body(Format::OpenAI, &ctx(), GEMINI_TEXT),
        Ok(expected)
    );
}

#[test]
fn for_upstream_lists_the_shared_shape_first() {
    assert_eq!(Shape::for_upstream(Format::Gemini)[0], Shape::GeminiPayloads);
    assert_eq!(Shape::for_upstream(Format::Antigravity), [Shape::AntigravityPayloads]);
    assert_eq!(Shape::for_upstream(Format::Interactions)[0], Shape::InteractionsLines);
    assert!(Shape::for_upstream(Format::Codex).is_empty());
    for shape in Shape::for_upstream(Format::Gemini) {
        assert_eq!(shape.upstream(), Format::Gemini, "{}", shape.name());
    }
}
