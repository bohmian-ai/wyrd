//! The synthetic document questions every path answers, and the answers the
//! simulated provider gives.
//!
//! Every sentence is ten tokens of OpenAI's `o200k_base`: nine words of
//! [`ADJECTIVES`], [`NOUNS`], [`VERBS`], [`PREPOSITIONS`] and [`NIBBLES`],
//! each one token with its leading space, and a full stop. Token counts
//! therefore hold by construction; `benchmarks/leaderboard/check_tokens.py`
//! confirms them with the tokenizer itself from the `documents.json` every
//! run saves. Counts cover message content, never the few framing tokens a
//! provider adds around each message.
//!
//! The last four sentences of a question spell its request id, so the
//! provider can name the call it received whatever headers a gateway drops.

#![warn(clippy::cognitive_complexity, clippy::too_many_lines)]

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

/// The tokenizer the counts are stated in.
pub const TOKENIZER: &str = "o200k_base";

/// Input tokens of the system instructions, chat history, retrieved
/// passages and question, in that order.
pub const SECTION_TOKENS: [usize; 4] = [500, 1_500, 5_500, 500];

/// Input tokens of every call.
pub const INPUT_TOKENS: u64 = 8_000;

/// Tokens of every answer.
pub const ANSWER_TOKENS: u64 = 300;

/// Content chunks a streamed answer arrives in.
pub const CHUNKS: usize = 50;

/// Distinct questions the sequence replays.
pub const QUESTIONS: usize = 20;

/// Callers the sequence rotates through.
pub const CALLERS: usize = 4;

/// Tokens in one sentence.
const SENTENCE: usize = 10;

/// Alternating user and assistant turns the history is split into.
const TURNS: usize = 6;

/// Sentences at the end of a question that spell the request id.
const REFERENCE: usize = 4;

/// Opens each sentence of a request id; no other sentence holds it.
const REFERENCE_WORD: &str = " Reference";

/// Single-token adjectives.
const ADJECTIVES: &str = "annual clear complete current daily direct early final formal general \
    initial internal local main minor modern monthly new open original previous primary private \
    public recent regular routine second shared simple small special standard strong technical \
    weekly";

/// Single-token nouns.
const NOUNS: &str = "account agreement analysis audit balance board budget case change claim \
    client committee contract customer decision delivery department document employee estimate \
    invoice issue item letter manager market meeting notice office order page partner payment \
    plan policy price product project proposal purchase record report request response result \
    review schedule section service site statement supplier system table team transfer update \
    value vendor version";

/// Single-token verbs.
const VERBS: &str = "affects changes confirms covers describes explains follows includes lists \
    mentions needs notes records replaces requires shows states supports tracks uses";

/// Single-token prepositions.
const PREPOSITIONS: &str = "after before during for from in near on under with";

/// The word of each hexadecimal digit, `0` to `f`.
const NIBBLES: [&str; 16] = [
    "red", "blue", "green", "black", "white", "gray", "orange", "yellow", "north", "south", "east",
    "west", "spring", "summer", "autumn", "winter",
];

/// Draws words in a fixed pseudorandom order (SplitMix64), so the corpus is
/// the same on every host and toolchain.
struct Writer {
    /// The generator's state.
    state: u64,
    /// The word lists a sentence draws from, in its order.
    words: [Vec<&'static str>; 8],
}

impl Writer {
    /// A writer starting from `seed`.
    fn new(seed: u64) -> Self {
        let list = |words: &'static str| words.split_whitespace().collect::<Vec<_>>();
        Self {
            state: seed,
            words: [
                ADJECTIVES,
                NOUNS,
                VERBS,
                "the",
                ADJECTIVES,
                NOUNS,
                PREPOSITIONS,
                NOUNS,
            ]
            .map(list),
        }
    }

    /// The next pseudorandom index below `bound`.
    ///
    /// # Panics
    ///
    /// Panics when `bound` is zero.
    fn below(&mut self, bound: usize) -> usize {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        let bounded = (mixed ^ (mixed >> 31)) % bound as u64;
        usize::try_from(bounded).expect("an index below a usize bound fits usize")
    }

    /// The tokens of `tokens / SENTENCE` sentences, one element per token;
    /// the first has no leading space.
    fn tokens(&mut self, tokens: usize) -> Vec<String> {
        let mut written = Vec::with_capacity(tokens);
        for _ in 0..tokens / SENTENCE {
            written.push(" The".to_owned());
            for list in 0..self.words.len() {
                let word = self.below(self.words[list].len());
                written.push(format!(" {}", self.words[list][word]));
            }
            written.push(".".to_owned());
        }
        if let Some(first) = written.first_mut() {
            first.remove(0);
        }
        written
    }

    /// The text of [`Self::tokens`].
    fn text(&mut self, tokens: usize) -> String {
        self.tokens(tokens).concat()
    }
}

/// One question: everything a request says but its id, and its answer.
struct Question {
    /// The system instructions and history as chat messages.
    context: Vec<Value>,
    /// The final user message up to the request id: passages, then question.
    prompt: String,
    /// The answer's content chunks.
    answer: Vec<String>,
}

/// The fixed set of questions.
pub struct Corpus {
    /// The questions in replay order.
    questions: Vec<Question>,
}

impl Corpus {
    /// Writes the corpus; every call returns the same one.
    #[must_use]
    pub fn new() -> Self {
        let [system, history, passages, question] = SECTION_TOKENS;
        let instructions = Writer::new(0).text(system);
        let questions = (1..=QUESTIONS as u64)
            .map(|seed| {
                let mut writer = Writer::new(seed);
                let mut context = vec![json!({"role": "system", "content": instructions})];
                context.extend((0..TURNS).map(|turn| {
                    let role = ["user", "assistant"][turn % 2];
                    json!({"role": role, "content": writer.text(history / TURNS)})
                }));
                let prompt = [
                    writer.text(passages),
                    writer.text(question - REFERENCE * SENTENCE),
                ]
                .join(" ");
                let answer = writer
                    .tokens(usize::try_from(ANSWER_TOKENS).unwrap_or_default())
                    .chunks(usize::try_from(ANSWER_TOKENS).unwrap_or_default() / CHUNKS)
                    .map(<[String]>::concat)
                    .collect();
                Question {
                    context,
                    prompt,
                    answer,
                }
            })
            .collect();
        Self { questions }
    }

    /// The question and caller of call `index`. Every caller asks every
    /// question before the sequence repeats.
    #[must_use]
    pub fn sequence(index: u64) -> (usize, usize) {
        let index = usize::try_from(index).unwrap_or(usize::MAX);
        (index % QUESTIONS, (index / QUESTIONS + index) % CALLERS)
    }

    /// The chat messages of `question` asked as request `id`.
    ///
    /// # Panics
    ///
    /// Panics when `question` is not below [`QUESTIONS`].
    #[must_use]
    pub fn messages(&self, question: usize, id: Uuid) -> Vec<Value> {
        let asked = &self.questions[question];
        let mut messages = asked.context.clone();
        messages.push(json!({
            "role": "user",
            "content": format!("{}{}", asked.prompt, reference(id)),
        }));
        messages
    }

    /// The content chunks of `question`'s answer.
    ///
    /// # Panics
    ///
    /// Panics when `question` is not below [`QUESTIONS`].
    #[must_use]
    pub fn answer(&self, question: usize) -> &[String] {
        &self.questions[question].answer
    }

    /// The request id `messages` carry, and the question they ask when they
    /// are exactly its messages.
    #[must_use]
    pub fn recognize(&self, messages: &[Value]) -> (Option<Uuid>, Option<usize>) {
        let Some((prompt, id)) = messages
            .last()
            .and_then(|message| message["content"].as_str())
            .and_then(|content| content.split_at_checked(content.find(REFERENCE_WORD)?))
        else {
            return (None, None);
        };
        let Some(id) = dereference(id) else {
            return (None, None);
        };
        let question = self
            .questions
            .iter()
            .position(|question| question.prompt == prompt)
            .filter(|question| self.messages(*question, id) == messages);
        (Some(id), question)
    }

    /// Whether `text` quotes a message or an answer, found by the opening
    /// words of each or by a request id spelled out. An answer opens with its
    /// first two chunks, one being too short to tell apart.
    #[must_use]
    pub fn quoted(&self, text: &str) -> bool {
        /// Long enough to name one message, short enough to find a
        /// truncated body.
        const OPENING: usize = 40;
        let opens = |message: &str| {
            message
                .get(..OPENING)
                .is_some_and(|opening| text.contains(opening))
        };
        text.contains(REFERENCE_WORD)
            || self.questions.iter().any(|question| {
                question
                    .context
                    .iter()
                    .filter_map(|message| message["content"].as_str())
                    .chain([question.prompt.as_str()])
                    .any(opens)
                    || opens(&question.answer.iter().take(2).cloned().collect::<String>())
            })
    }

    /// Every message and answer, as a run publishes them; request ids are
    /// the nil id.
    #[must_use]
    pub fn document(&self) -> Value {
        json!({
            "tokenizer": TOKENIZER,
            "section_tokens": SECTION_TOKENS,
            "answer_tokens": ANSWER_TOKENS,
            "questions": (0..QUESTIONS)
                .map(|question| json!({
                    "messages": self.messages(question, Uuid::nil()),
                    "answer": self.answer(question),
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// SHA-256 of [`Self::document`], which names the workload.
    #[must_use]
    pub fn hash(&self) -> String {
        hex::encode(Sha256::digest(self.document().to_string()))
    }
}

/// The sentences spelling `id`.
fn reference(id: Uuid) -> String {
    let mut text = String::new();
    for quarter in id.as_bytes().chunks(16 / REFERENCE) {
        text.push_str(REFERENCE_WORD);
        for byte in quarter {
            for nibble in [byte >> 4, byte & 0xf] {
                text.push(' ');
                text.push_str(NIBBLES[usize::from(nibble)]);
            }
        }
        text.push('.');
    }
    text
}

/// The id `text` spells, when it is exactly one [`reference`].
fn dereference(text: &str) -> Option<Uuid> {
    let digits: String = text
        .split([' ', '.'])
        .filter_map(|word| NIBBLES.iter().position(|nibble| *nibble == word))
        .filter_map(|nibble| char::from_digit(u32::try_from(nibble).ok()?, 16))
        .collect();
    Uuid::parse_str(&digits)
        .ok()
        .filter(|id| reference(*id) == text)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::{ANSWER_TOKENS, CHUNKS, Corpus, INPUT_TOKENS, QUESTIONS, SECTION_TOKENS};

    /// The corpus hash the published token counts were confirmed for with
    /// `benchmarks/leaderboard/check_tokens.py`. A new hash is a new
    /// workload: confirm its counts, then replace this one.
    const CONFIRMED: &str = "c568d8bf51545bc0ccb7ec32abc8d1adb2c801ee40455dcd3d4e837bd55056f5";

    /// Words and full stops in `text`: its tokens, by construction.
    fn tokens(text: &str) -> usize {
        text.split(' ').count() + text.matches('.').count()
    }

    /// Every question holds the stated tokens per section, the workload is
    /// the confirmed one, and answers stream in the stated chunks.
    ///
    /// # Panics
    ///
    /// Panics when the corpus drifts from its published counts or hash.
    #[test]
    fn every_question_holds_the_published_tokens() {
        let corpus = Corpus::new();
        for question in 0..QUESTIONS {
            let messages = corpus.messages(question, Uuid::from_u128(7));
            let counts: Vec<usize> = messages
                .iter()
                .map(|message| tokens(message["content"].as_str().unwrap()))
                .collect();
            let [system, history, passages, asked] = SECTION_TOKENS;
            assert_eq!(counts[0], system);
            assert_eq!(counts[1..7].iter().sum::<usize>(), history);
            assert_eq!(counts[7], passages + asked);
            assert_eq!(counts.iter().sum::<usize>() as u64, INPUT_TOKENS);
            let answer = corpus.answer(question);
            assert_eq!(answer.len(), CHUNKS);
            assert_eq!(tokens(&answer.concat()) as u64, ANSWER_TOKENS);
        }
        assert_eq!(corpus.hash(), CONFIRMED);
    }

    /// The provider recovers a call's id and question from its messages
    /// alone, and a changed message keeps the id but names no question.
    ///
    /// # Panics
    ///
    /// Panics when a request is misread or an altered one is recognized.
    #[test]
    fn an_altered_request_names_no_question() {
        let corpus = Corpus::new();
        let id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        let mut messages = corpus.messages(3, id);
        assert_eq!(corpus.recognize(&messages), (Some(id), Some(3)));
        messages[2]["content"] = json!("The short answer.");
        assert_eq!(corpus.recognize(&messages), (Some(id), None));
        assert_eq!(
            corpus.recognize(&[json!({"role": "user", "content": "Hello."})]),
            (None, None)
        );
    }

    /// A stored record quoting a request or an answer is caught, and
    /// ordinary metadata is not.
    ///
    /// # Panics
    ///
    /// Panics when a body goes unseen or metadata is mistaken for one.
    #[test]
    fn a_quoted_body_is_found() {
        let corpus = Corpus::new();
        let messages = corpus.messages(19, Uuid::from_u128(9));
        for message in &messages {
            let stored = json!({"metadata": {"request": message}}).to_string();
            assert!(corpus.quoted(&stored));
        }
        assert!(corpus.quoted(&corpus.answer(19).concat()));
        assert!(!corpus.quoted(r#"{"model":"doc-model","caller":"caller-1","status":"success"}"#));
    }
}
