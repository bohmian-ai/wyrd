//! Google Gemini Decisions `POST /v1beta/decisions` wire types.
//!
//! Decisions answers keyed questions about one shared `input` instead of
//! generating text. A request carries the native model, the input (text, one
//! content block, or an array of blocks, media included), and keyed `noul`,
//! `choice`, or `score` questions; the answer carries one typed
//! [`GoogleDecisionsAnswer`] per question key and Google's own usage shape.
//! [`GoogleDecisionsRequestView::validate`] enforces the documented bounds
//! before any provider IO. These are Google's contracts: Noul criteria use
//! `true_description`/`false_description`, Noul answers carry a confidence,
//! and nothing here is shared with or translated from Jev.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::wire::common::{TokenUsage, present};

/// Most questions one request may ask.
pub const GOOGLE_DECISIONS_MAX_QUESTIONS: usize = 1_000;
/// Longest question key, in characters.
pub const GOOGLE_DECISIONS_MAX_KEY_CHARS: usize = 64;
/// Fewest options one `choice` question may offer.
pub const GOOGLE_DECISIONS_MIN_CHOICE_OPTIONS: usize = 2;
/// Most options one `choice` question may offer.
pub const GOOGLE_DECISIONS_MAX_CHOICE_OPTIONS: usize = 255;
/// Longest option key, in characters.
pub const GOOGLE_DECISIONS_MAX_OPTION_CHARS: usize = 128;
/// Longest option key, in UTF-8 bytes.
pub const GOOGLE_DECISIONS_MAX_OPTION_BYTES: usize = 512;
/// Fewest levels one `score` question may define.
pub const GOOGLE_DECISIONS_MIN_SCORE_LEVELS: usize = 2;
/// Most levels one `score` question may define.
pub const GOOGLE_DECISIONS_MAX_SCORE_LEVELS: usize = 255;
/// Smallest Noul probability Google answers.
pub const GOOGLE_DECISIONS_MIN_NOUL: f64 = 0.01;
/// Largest Noul probability Google answers.
pub const GOOGLE_DECISIONS_MAX_NOUL: f64 = 0.99;

crate::wire_contract! {
    /// `POST /v1beta/decisions` request body.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct GoogleDecisionsRequest as GoogleDecisionsRequestView {
        /// Native Decisions model, such as `gemini-decision-1`.
        pub model: String,
        /// What every question is about.
        pub input: GoogleDecisionsInput,
        /// Questions keyed by the name their answer returns under.
        pub questions: BTreeMap<String, GoogleDecisionsQuestion>,
    }
}

crate::wire_contract! {
    /// The shared input: text, one content block, or ordered content blocks.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(untagged)]
    pub enum GoogleDecisionsInput as GoogleDecisionsInputView {
        /// Plain text.
        Text(String),
        /// One content block.
        Content(GoogleDecisionsContent),
        /// Content blocks in order; adjacent text joins without a separator.
        Contents(Vec<GoogleDecisionsContent>),
    }
}

crate::wire_contract! {
    /// One input content block, tagged by its `type`.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum GoogleDecisionsContent as GoogleDecisionsContentView {
        /// Text.
        Text {
            /// The text.
            text: String,
        },
        /// An image, inline or by URI.
        Image {
            /// Base64 bytes; exactly one of `data` and `uri`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            data: Option<String>,
            /// Files API, public, or signed HTTPS URI.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            uri: Option<String>,
            /// MIME type, such as `image/png`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            mime_type: Option<String>,
            /// Processing resolution.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            resolution: Option<GoogleDecisionsResolution>,
        },
        /// Audio, inline or by URI.
        Audio {
            /// Base64 bytes; exactly one of `data` and `uri`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            data: Option<String>,
            /// Files API, public, or signed HTTPS URI.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            uri: Option<String>,
            /// MIME type, such as `audio/wav`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            mime_type: Option<String>,
        },
        /// Video, inline or by URI.
        Video {
            /// Base64 bytes; exactly one of `data` and `uri`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            data: Option<String>,
            /// Files API, public, or signed HTTPS URI.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            uri: Option<String>,
            /// MIME type, such as `video/mp4`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            mime_type: Option<String>,
            /// Processing resolution; `ultra_high` is for images only.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            resolution: Option<GoogleDecisionsResolution>,
        },
        /// A PDF document, inline or by URI.
        Document {
            /// Base64 bytes; exactly one of `data` and `uri`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            data: Option<String>,
            /// Files API, public, or signed HTTPS URI.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            uri: Option<String>,
            /// MIME type; only `application/pdf`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            mime_type: Option<String>,
        },
    }
}

/// Processing resolution of an image or video block.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum GoogleDecisionsResolution {
    /// Low.
    Low,
    /// Medium.
    Medium,
    /// High.
    High,
    /// Ultra high; images only.
    UltraHigh,
}

crate::borrowed_as_self!(GoogleDecisionsResolution);

crate::wire_contract! {
    /// Question instructions: text, one text block, or text blocks.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(untagged)]
    pub enum GoogleDecisionsText as GoogleDecisionsTextView {
        /// Plain text.
        Text(String),
        /// One text block.
        Block(GoogleDecisionsTextBlock),
        /// Text blocks joined in order without a separator.
        Blocks(Vec<GoogleDecisionsTextBlock>),
    }
}

crate::wire_contract! {
    /// A `{"type": "text", "text": ...}` block.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum GoogleDecisionsTextBlock as GoogleDecisionsTextBlockView {
        /// Text.
        Text {
            /// The text.
            text: String,
        },
    }
}

crate::wire_contract! {
    /// One keyed Decisions question, tagged by its answer form.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
    pub enum GoogleDecisionsQuestion as GoogleDecisionsQuestionView {
        /// Yes/no question answered with a probability that it holds.
        Noul {
            /// What to decide about the input.
            instructions: GoogleDecisionsText,
            /// Optional descriptions of the true and false outcomes.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            criteria: Option<GoogleDecisionsNoulCriteria>,
        },
        /// Pick exactly one of the keyed options.
        Choice {
            /// What to choose about the input.
            instructions: GoogleDecisionsText,
            /// Option name to its description, which may be empty.
            criteria: BTreeMap<String, String>,
        },
        /// Grade on an ordered scale whose levels are indexed from zero.
        Score {
            /// What to grade about the input.
            instructions: GoogleDecisionsText,
            /// Level descriptions, lowest first.
            criteria: Vec<String>,
        },
    }
}

crate::wire_contract! {
    /// Outcome descriptions of a `noul` question.
    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    #[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
    #[serde(deny_unknown_fields)]
    pub struct GoogleDecisionsNoulCriteria as GoogleDecisionsNoulCriteriaView {
        /// When the answer is true.
        pub true_description: String,
        /// When the answer is false.
        pub false_description: String,
    }
}

/// `POST /v1beta/decisions` answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct GoogleDecisionsResponse {
    /// One typed answer per question key.
    pub answers: BTreeMap<String, GoogleDecisionsAnswer>,
    /// Token usage; absent when the provider omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<GoogleDecisionsUsage>,
}

/// One keyed Decisions answer, tagged by the form of the question it answers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GoogleDecisionsAnswer {
    /// Answer to a `noul` question.
    Noul {
        /// Probability, from 0.01 to 0.99, that the question holds.
        noul: f64,
        /// `max(noul, 1 - noul)`.
        confidence: f64,
    },
    /// Answer to a `choice` question.
    Choice {
        /// Name of the chosen option.
        choice: String,
        /// Probability of the chosen option.
        confidence: f64,
        /// Option name to its probability.
        probabilities: BTreeMap<String, f64>,
    },
    /// Answer to a `score` question.
    Score {
        /// Probability-weighted level index, from 0 to N-1 for N levels;
        /// possibly fractional, never normalized.
        score: f64,
        /// Level index, as a decimal string, to its description.
        legend: BTreeMap<String, String>,
        /// Level index to its probability.
        probabilities: BTreeMap<String, f64>,
        /// Probability of the most probable level.
        confidence: f64,
    },
}

/// Token usage of a [`GoogleDecisionsResponse`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct GoogleDecisionsUsage {
    /// Tokens of the input and questions.
    pub total_input_tokens: u64,
    /// Input tokens per modality.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_tokens_by_modality: Vec<GoogleDecisionsModalityTokens>,
    /// Output tokens; always zero today.
    pub total_output_tokens: u64,
    /// Input plus output tokens, or `None` when not reported; it may not be
    /// `null`.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub total_tokens: Option<u64>,
}

/// Input tokens of one modality.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct GoogleDecisionsModalityTokens {
    /// Modality, such as `text` or `image`.
    pub modality: String,
    /// Tokens of that modality.
    pub tokens: u64,
}

impl From<&GoogleDecisionsUsage> for TokenUsage {
    /// Decisions reports input and output totals; cache and reasoning counts
    /// are zero.
    fn from(usage: &GoogleDecisionsUsage) -> Self {
        Self {
            input_tokens: usage.total_input_tokens,
            output_tokens: usage.total_output_tokens,
            ..Self::default()
        }
    }
}

/// A request that breaks a documented Decisions bound.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {reason}")]
pub struct GoogleDecisionsRequestError {
    /// Request path of the offending member, such as `questions.tone.criteria`.
    pub field: String,
    /// Stable human-readable reason.
    pub reason: &'static str,
}

impl GoogleDecisionsRequestError {
    /// Builds the rejection of `field`.
    fn new(field: impl Into<String>, reason: &'static str) -> Self {
        Self {
            field: field.into(),
            reason,
        }
    }
}

impl GoogleDecisionsRequestView<'_> {
    /// Checks the documented Decisions bounds that decoding cannot express,
    /// on the borrowed projection so checking copies no request text.
    ///
    /// The model must be non-empty and the input non-empty; 1 to
    /// [`GOOGLE_DECISIONS_MAX_QUESTIONS`] questions keyed by 1 to 64
    /// characters of `[A-Za-z0-9_-]`, each with non-empty instructions; a
    /// `choice` offers 2 to 255 options whose keys are 1 to 128 characters
    /// (at most 512 bytes) without surrounding whitespace or control
    /// characters; a `score` defines 2 to 255 non-empty levels. Each media
    /// block names exactly one of `data` and `uri`, a document is
    /// `application/pdf`, and only an image takes `ultra_high`.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleDecisionsRequestError`] naming the first member that
    /// breaks a bound.
    pub fn validate(&self) -> Result<(), GoogleDecisionsRequestError> {
        if self.model.trim().is_empty() {
            return Err(GoogleDecisionsRequestError::new(
                "model",
                "must be non-empty",
            ));
        }
        self.input.validate()?;
        if self.questions.is_empty() || self.questions.len() > GOOGLE_DECISIONS_MAX_QUESTIONS {
            return Err(GoogleDecisionsRequestError::new(
                "questions",
                "must hold 1 to 1000 questions",
            ));
        }
        for (key, question) in &self.questions {
            let valid = (1..=GOOGLE_DECISIONS_MAX_KEY_CHARS).contains(&key.chars().count())
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
            if !valid {
                return Err(GoogleDecisionsRequestError::new(
                    format!("questions.{key}"),
                    "keys must be 1 to 64 characters of A-Z, a-z, 0-9, '_' or '-'",
                ));
            }
            question.validate(&format!("questions.{key}"))?;
        }
        Ok(())
    }
}

impl GoogleDecisionsInputView<'_> {
    /// Checks the input is not empty and every block is well formed.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleDecisionsRequestError`] naming `input` or the block.
    fn validate(&self) -> Result<(), GoogleDecisionsRequestError> {
        match self {
            Self::Text("") => Err(GoogleDecisionsRequestError::new(
                "input",
                "must be non-empty",
            )),
            Self::Text(_) => Ok(()),
            Self::Content(block) => block.validate("input"),
            Self::Contents(blocks) if blocks.is_empty() => Err(GoogleDecisionsRequestError::new(
                "input",
                "must hold at least one content block",
            )),
            Self::Contents(blocks) => blocks
                .iter()
                .enumerate()
                .try_for_each(|(index, block)| block.validate(&format!("input[{index}]"))),
        }
    }
}

impl GoogleDecisionsContentView<'_> {
    /// Checks one block at `field`.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleDecisionsRequestError`] for empty text, a media block
    /// without exactly one source, a non-PDF document, or `ultra_high` on a
    /// video.
    fn validate(&self, field: &str) -> Result<(), GoogleDecisionsRequestError> {
        let (data, uri) = match self {
            Self::Text { text: "" } => {
                return Err(GoogleDecisionsRequestError::new(
                    format!("{field}.text"),
                    "must be non-empty",
                ));
            }
            Self::Text { .. } => return Ok(()),
            Self::Image { data, uri, .. } | Self::Audio { data, uri, .. } => (data, uri),
            Self::Video {
                data,
                uri,
                resolution,
                ..
            } => {
                if *resolution == Some(GoogleDecisionsResolution::UltraHigh) {
                    return Err(GoogleDecisionsRequestError::new(
                        format!("{field}.resolution"),
                        "ultra_high applies to images only",
                    ));
                }
                (data, uri)
            }
            Self::Document {
                data,
                uri,
                mime_type,
            } => {
                if mime_type.is_some_and(|mime| mime != "application/pdf") {
                    return Err(GoogleDecisionsRequestError::new(
                        format!("{field}.mime_type"),
                        "documents must be application/pdf",
                    ));
                }
                (data, uri)
            }
        };
        if data.is_some() == uri.is_some() {
            return Err(GoogleDecisionsRequestError::new(
                field,
                "a media block names exactly one of data and uri",
            ));
        }
        if uri.is_some_and(|uri| !decisions_uri_accepted(uri)) {
            return Err(GoogleDecisionsRequestError::new(
                format!("{field}.uri"),
                "gs:// and YouTube URIs are not accepted",
            ));
        }
        Ok(())
    }
}

/// Whether Decisions accepts media `uri`: it refuses Cloud Storage
/// `gs://` and YouTube URIs.
#[must_use]
pub fn decisions_uri_accepted(uri: &str) -> bool {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return true;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host
        .split_once(':')
        .map_or(host, |(host, _)| host)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let youtube = ["youtube.com", "youtu.be"]
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
    !scheme.eq_ignore_ascii_case("gs") && !youtube
}

impl GoogleDecisionsTextView<'_> {
    /// Whether the joined text is empty or only whitespace.
    fn is_blank(&self) -> bool {
        match self {
            Self::Text(text) | Self::Block(GoogleDecisionsTextBlockView::Text { text }) => {
                text.trim().is_empty()
            }
            Self::Blocks(blocks) => blocks
                .iter()
                .all(|GoogleDecisionsTextBlockView::Text { text }| text.trim().is_empty()),
        }
    }
}

impl GoogleDecisionsQuestionView<'_> {
    /// Checks this question's bounds, naming members below `field`.
    ///
    /// # Errors
    ///
    /// Returns [`GoogleDecisionsRequestError`] for blank instructions, an
    /// option set outside 2 to 255 or a malformed option key, or a level
    /// count outside 2 to 255 or an empty level.
    fn validate(&self, field: &str) -> Result<(), GoogleDecisionsRequestError> {
        let instructions = match self {
            Self::Noul { instructions, .. }
            | Self::Choice { instructions, .. }
            | Self::Score { instructions, .. } => instructions,
        };
        if instructions.is_blank() {
            return Err(GoogleDecisionsRequestError::new(
                format!("{field}.instructions"),
                "must be non-empty",
            ));
        }
        let criteria = format!("{field}.criteria");
        match self {
            Self::Noul { .. } => Ok(()),
            Self::Choice {
                criteria: options, ..
            } => {
                if !(GOOGLE_DECISIONS_MIN_CHOICE_OPTIONS..=GOOGLE_DECISIONS_MAX_CHOICE_OPTIONS)
                    .contains(&options.len())
                {
                    return Err(GoogleDecisionsRequestError::new(
                        criteria,
                        "must offer 2 to 255 options",
                    ));
                }
                let malformed = |key: &str| {
                    !(1..=GOOGLE_DECISIONS_MAX_OPTION_CHARS).contains(&key.chars().count())
                        || key.len() > GOOGLE_DECISIONS_MAX_OPTION_BYTES
                        || key.trim() != key
                        || key.chars().any(char::is_control)
                };
                if options.keys().any(|key| malformed(key)) {
                    return Err(GoogleDecisionsRequestError::new(
                        criteria,
                        "option names must be 1 to 128 characters without surrounding whitespace or control characters",
                    ));
                }
                Ok(())
            }
            Self::Score {
                criteria: levels, ..
            } => {
                if !(GOOGLE_DECISIONS_MIN_SCORE_LEVELS..=GOOGLE_DECISIONS_MAX_SCORE_LEVELS)
                    .contains(&levels.len())
                {
                    return Err(GoogleDecisionsRequestError::new(
                        criteria,
                        "must define 2 to 255 levels",
                    ));
                }
                if levels.iter().any(|level| level.is_empty()) {
                    return Err(GoogleDecisionsRequestError::new(
                        criteria,
                        "levels must be non-empty",
                    ));
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, Value, json};

    /// Decodes and validates a request body through its borrowed view.
    fn checked(body: Value) -> Result<GoogleDecisionsRequest, String> {
        GoogleDecisionsRequestView::deserialize(&body)
            .map_err(|e| e.to_string())?
            .validate()
            .map_err(|e| e.to_string())?;
        serde_json::from_value(body).map_err(|e| e.to_string())
    }

    /// Every documented input and question form decodes, validates, and
    /// re-encodes to the same body.
    #[test]
    fn documented_forms_round_trip() {
        let questions = json!({
            "billing": {"type": "noul", "instructions": "Is it billing?",
                        "criteria": {"true_description": "a charge", "false_description": "not one"}},
            "plain": {"type": "noul", "instructions": {"type": "text", "text": "Plain?"}},
            "department": {"type": "choice",
                           "instructions": [{"type": "text", "text": "Which "}, {"type": "text", "text": "team?"}],
                           "criteria": {"billing": "Payments.", "technical": ""}},
            "urgency": {"type": "score", "instructions": "Urgency?",
                        "criteria": ["Routine", "Time-sensitive", "Immediate"]},
        });
        for input in [
            json!("The \"blue\" mug arrived cracked.\nRefund?"),
            json!({"type": "text", "text": "One block"}),
            json!([
                {"type": "text", "text": "Customer photo for return #8821."},
                {"type": "image", "data": "aGk=", "mime_type": "image/jpeg", "resolution": "low"},
                {"type": "image", "uri": "https://example.com/a.png", "mime_type": "image/png", "resolution": "ultra_high"},
                {"type": "audio", "uri": "https://example.com/a.wav", "mime_type": "audio/wav"},
                {"type": "video", "data": "aGk=", "mime_type": "video/mp4", "resolution": "high"},
                {"type": "document", "data": "aGk=", "mime_type": "application/pdf"},
            ]),
        ] {
            let body =
                json!({"model": "gemini-decision-1", "input": input, "questions": questions});
            let request = checked(body.clone()).expect("valid");
            assert_eq!(serde_json::to_value(&request).expect("encodes"), body);
        }
    }

    /// Bad forms and broken bounds fail with the offending member named,
    /// including Jev's criteria fields, which are not Google's.
    #[test]
    fn bad_forms_and_bounds_are_rejected() {
        let ask = |questions: Value| json!({"model": "gemini-decision-1", "input": "context", "questions": questions});
        let options: Map<String, Value> = (0..256).map(|i| (format!("o{i}"), json!("d"))).collect();
        let many: Map<String, Value> = (0..1001)
            .map(|i| {
                (
                    format!("q{i}"),
                    json!({"type": "noul", "instructions": "x"}),
                )
            })
            .collect();
        for (body, needle) in [
            (
                ask(json!({"q": {"type": "noul", "instructions": "x",
                                  "criteria": {"true": "yes", "false": "no"}}})),
                "unknown field",
            ),
            (
                ask(json!({"q": {"type": "essay", "instructions": "x"}})),
                "unknown variant",
            ),
            (ask(json!({})), "questions: must hold"),
            (ask(Value::Object(many)), "questions: must hold"),
            (
                ask(json!({"bad key": {"type": "noul", "instructions": "x"}})),
                "questions.bad key",
            ),
            (
                ask(json!({"q": {"type": "noul", "instructions": " "}})),
                "questions.q.instructions",
            ),
            (
                ask(
                    json!({"q": {"type": "choice", "instructions": "x", "criteria": {"only": "d"}}}),
                ),
                "2 to 255",
            ),
            (
                ask(json!({"q": {"type": "choice", "instructions": "x", "criteria": options}})),
                "2 to 255",
            ),
            (
                ask(json!({"q": {"type": "choice", "instructions": "x",
                                  "criteria": {" padded": "d", "b": "d"}}})),
                "option names",
            ),
            (
                ask(json!({"q": {"type": "score", "instructions": "x", "criteria": ["one"]}})),
                "2 to 255",
            ),
            (
                ask(json!({"q": {"type": "score", "instructions": "x", "criteria": ["a", ""]}})),
                "levels must be non-empty",
            ),
        ] {
            let error = checked(body).expect_err(needle);
            assert!(error.contains(needle), "{error} should mention {needle}");
        }
    }

    /// Bad inputs and members Google does not take fail with the offending
    /// member named.
    #[test]
    fn bad_inputs_and_members_are_rejected() {
        let noul = json!({"q": {"type": "noul", "instructions": "x"}});
        let with = |input: Value, questions: Value| json!({"model": "gemini-decision-1", "input": input, "questions": questions});
        for (body, needle) in [
            (
                with(
                    json!({"type": "image", "uri": "gs://bucket/a.png", "mime_type": "image/png"}),
                    noul.clone(),
                ),
                "input.uri",
            ),
            (
                with(
                    json!([{"type": "video", "uri": "https://www.youtube.com/watch?v=x"}]),
                    noul.clone(),
                ),
                "input[0].uri",
            ),
            (
                with(
                    json!([{"type": "video", "uri": "https://user@YouTube.COM:443/watch?v=x"}]),
                    noul.clone(),
                ),
                "input[0].uri",
            ),
            (
                with(
                    json!([{"type": "image", "uri": "GS://bucket/a.png"}]),
                    noul.clone(),
                ),
                "input[0].uri",
            ),
            (with(json!(""), noul.clone()), "input: must be non-empty"),
            (with(json!([]), noul.clone()), "input: must hold"),
            (
                with(
                    json!([{"type": "image", "mime_type": "image/png"}]),
                    noul.clone(),
                ),
                "input[0]",
            ),
            (
                with(
                    json!({"type": "document", "data": "aGk=", "mime_type": "text/plain"}),
                    noul.clone(),
                ),
                "input.mime_type",
            ),
            (
                with(
                    json!({"type": "video", "data": "aGk=", "resolution": "ultra_high"}),
                    noul.clone(),
                ),
                "input.resolution",
            ),
            (
                json!({"model": "", "input": "x", "questions": noul}),
                "model",
            ),
            (
                json!({"model": "m", "input": "x", "questions": noul, "tools": []}),
                "unknown field",
            ),
            (
                json!({"model": "m", "input": "x", "questions": noul, "generation_config": {}}),
                "unknown field",
            ),
        ] {
            let error = checked(body).expect_err(needle);
            assert!(error.contains(needle), "{error} should mention {needle}");
        }
    }

    /// Every documented answer form decodes typed, keeping Google's Noul
    /// confidence and its usage shape, and re-encodes to the same body.
    #[test]
    fn documented_answers_decode_typed() {
        let body = json!({
            "answers": {
                "is_damaged": {"type": "noul", "noul": 0.03, "confidence": 0.97},
                "tone": {"type": "choice", "choice": "polite", "confidence": 0.76,
                         "probabilities": {"polite": 0.76, "rude": 0.24}},
                "quality": {"type": "score", "score": 1.8, "confidence": 0.71,
                            "legend": {"0": "poor", "1": "ok", "2": "great"},
                            "probabilities": {"0": 0.05, "1": 0.1, "2": 0.85}}
            },
            "usage": {"total_input_tokens": 378,
                      "input_tokens_by_modality": [{"modality": "text", "tokens": 378}],
                      "total_output_tokens": 0, "total_tokens": 378}
        });
        let response: GoogleDecisionsResponse =
            serde_json::from_value(body.clone()).expect("decodes");
        assert_eq!(
            response.answers["is_damaged"],
            GoogleDecisionsAnswer::Noul {
                noul: 0.03,
                confidence: 0.97
            }
        );
        let usage = TokenUsage::from(response.usage.as_ref().expect("usage"));
        assert_eq!((usage.input_tokens, usage.output_tokens), (378, 0));
        assert_eq!(serde_json::to_value(&response).expect("encodes"), body);
        assert!(
            serde_json::from_value::<GoogleDecisionsResponse>(
                json!({"answers": {"q": {"type": "noul", "noul": 0.9}}})
            )
            .is_err(),
            "a Jev Noul answer without confidence is not a Google answer"
        );
    }
}
