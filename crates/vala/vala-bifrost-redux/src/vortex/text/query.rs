//! Predicate operands and their validated, charged compiled form.
//!
//! Binding resolves every operand once before any value is scanned: literal
//! operands are analyzed into interned normalized keys, list duplicates and
//! minima are resolved, gaps are checked and patterns are compiled. The
//! compiled [`Query`] holds every byte in charged arenas until it drops.

use std::ops::Range;

use super::analyzer::{Tokenizer, Tokens};
use super::error::{SearchError, coordinate};
use super::pattern::{Operands, Pattern, Wild};
use super::work::{ChargeKind, Charged, ChargedString, TextWork};

/// A lexical predicate over one text field value.
///
/// Literal operands are analyzed by the field's analyzer. Pattern operands
/// use normalized spelling and match whole keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Predicate<'a> {
    /// Exactly one analyzed term, matched in full.
    Token(&'a str),
    /// Every distinct listed term; each element is exactly one term.
    All(&'a [&'a str]),
    /// At least `min` of the distinct listed terms.
    Any(&'a [&'a str], usize),
    /// The analyzed words at consecutive positions, repeats included.
    Phrase(&'a str),
    /// The analyzed words in order with inclusive minimum and maximum
    /// intervening word counts between each adjacent pair.
    Proximity(&'a str, u32, u32),
    /// Keys starting with one analyzed term.
    Prefix(&'a str),
    /// Keys fully matching a regular expression.
    Regex(&'a str),
    /// Keys matching a wildcard pattern: `%` spans zero or more scalars, `_`
    /// one, and `\` escapes the next scalar.
    Like(&'a str),
    /// Keys within one or two Levenshtein edits of one analyzed term.
    Fuzzy(&'a str, u8),
    /// Both predicates.
    And(Box<Predicate<'a>>, Box<Predicate<'a>>),
    /// Either predicate.
    Or(Box<Predicate<'a>>, Box<Predicate<'a>>),
    /// The negated predicate.
    Not(Box<Predicate<'a>>),
}

/// A half-open `u32` range into one of the query's arenas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Span {
    /// First index.
    pub(super) start: u32,
    /// One past the last index.
    pub(super) end: u32,
}

impl Span {
    /// Returns the spanned elements of `arena`.
    ///
    /// # Panics
    ///
    /// Panics when the span lies outside `arena`; every span is created
    /// from the arena it indexes.
    pub(super) fn of<T>(self, arena: &[T]) -> &[T] {
        &arena[self.start as usize..self.end as usize]
    }

    /// Returns the span as an index range.
    pub(super) const fn range(self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    /// Returns the spanned substring of `arena`.
    ///
    /// # Panics
    ///
    /// Panics when the span lies outside `arena`; every span is created
    /// from the arena it indexes.
    pub(super) fn of_str(self, arena: &str) -> &str {
        &arena[self.start as usize..self.end as usize]
    }
}

/// One compiled predicate node.
#[derive(Debug, Clone, Copy)]
pub(super) enum Node {
    /// A literal term id.
    Term(u32),
    /// A pattern id.
    Pattern(u32),
    /// Every distinct term in the sequence span.
    All(Span),
    /// At least `min` distinct terms of the sequence span.
    Any(Span, u32),
    /// Terms in sequence order with bounded gaps.
    Phrase {
        /// Term ids in order, repeats included.
        terms: Span,
        /// Fewest intervening words per adjacent pair.
        min_gap: u32,
        /// Most intervening words per adjacent pair.
        max_gap: u32,
    },
    /// Both child nodes.
    And(u32, u32),
    /// Either child node.
    Or(u32, u32),
    /// The negated child node.
    Not(u32),
}

/// Charged arenas literal analysis appends to.
#[derive(Debug)]
struct Arenas {
    /// Validated UTF-8 literal keys and pattern operand keys.
    bytes: ChargedString,
    /// Literal term id to key span.
    terms: Charged<Span>,
    /// Term id sequences of list and phrase nodes.
    sequences: Charged<u32>,
}

impl Arenas {
    /// Returns the id of the literal `key`, interning it when new.
    ///
    /// Lookup is linear in the interned terms, so binding is quadratic in a
    /// query's literal terms.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when an arena is refused.
    fn intern(&mut self, key: &str, work: &mut TextWork) -> Result<u32, SearchError> {
        if let Some(id) = self
            .terms
            .iter()
            .position(|span| span.of_str(self.bytes.as_str()) == key)
        {
            return coordinate(id, "query terms");
        }
        let span = self.append(key, work)?;
        let id = coordinate(self.terms.len(), "query terms")?;
        self.terms.push(span, work)?;
        Ok(id)
    }

    /// Appends `key` to the byte arena and returns its span.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the arena is refused or grows
    /// past `u32` coordinates.
    fn append(&mut self, key: &str, work: &mut TextWork) -> Result<Span, SearchError> {
        let start = coordinate(self.bytes.len(), "query bytes")?;
        self.bytes.push_str(key, work)?;
        let end = coordinate(self.bytes.len(), "query bytes")?;
        Ok(Span { start, end })
    }
}

/// Receives the analyzed words of one literal operand.
struct Operand<'q> {
    /// Arenas words are interned or appended into.
    arenas: &'q mut Arenas,
    /// Whether words become literal terms rather than one pattern key.
    literal: bool,
    /// Words seen.
    count: usize,
    /// Span of the latest appended pattern key.
    key: Span,
}

impl Tokens for Operand<'_> {
    /// Interns a literal word into the sequence arena, or appends a pattern
    /// operand key.
    fn token(
        &mut self,
        key: &str,
        _source: Range<usize>,
        _position: u32,
        work: &mut TextWork,
    ) -> Result<(), SearchError> {
        self.count += 1;
        if self.literal {
            let id = self.arenas.intern(key, work)?;
            self.arenas.sequences.push(id, work)?;
        } else if self.count == 1 {
            self.key = self.arenas.append(key, work)?;
        }
        Ok(())
    }
}

/// A validated predicate with interned keys and compiled patterns.
#[derive(Debug)]
pub(super) struct Query {
    /// Literal keys, sequences and pattern operand keys.
    arenas: Arenas,
    /// Literal term ids ordered by key bytes, for lookup.
    order: Charged<u32>,
    /// Parsed wildcard items.
    wilds: Charged<Wild>,
    /// Fuzzy operand scalars.
    chars: Charged<char>,
    /// Compiled patterns by id.
    patterns: Charged<Pattern>,
    /// Predicate nodes; children precede parents.
    nodes: Charged<Node>,
    /// Whether a scored request has a positive clause to score.
    positive: bool,
}

impl Query {
    /// Validates and compiles `predicate`.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for an empty or tokenless operand, an
    /// operand that must be one term but is not, an empty list, a minimum
    /// outside one through the distinct count, a minimum gap above the
    /// maximum, a proximity with fewer than two words, an invalid pattern or
    /// a fuzzy distance outside one and two; [`SearchError::Resource`] when
    /// a compiled arena is refused; and analysis interruptions.
    pub(super) fn compile(
        predicate: &Predicate<'_>,
        work: &mut TextWork,
    ) -> Result<Self, SearchError> {
        let mut query = Self {
            arenas: Arenas {
                bytes: ChargedString::new(work, ChargeKind::Compile),
                terms: Charged::new(work, ChargeKind::Compile),
                sequences: Charged::new(work, ChargeKind::Compile),
            },
            order: Charged::new(work, ChargeKind::Compile),
            wilds: Charged::new(work, ChargeKind::Compile),
            chars: Charged::new(work, ChargeKind::Compile),
            patterns: Charged::new(work, ChargeKind::Compile),
            nodes: Charged::new(work, ChargeKind::Compile),
            positive: false,
        };
        let mut tokenizer = Tokenizer::new(work);
        query.node(predicate, false, &mut tokenizer, work)?;
        let terms = query.arenas.terms.len();
        query.order.reserve_exact(terms, work)?;
        for id in 0..terms {
            query.order.push(coordinate(id, "query terms")?, work)?;
        }
        let (bytes, spans) = (&query.arenas.bytes, &query.arenas.terms);
        query.order.sort_unstable_by(|a, b| {
            spans[*a as usize]
                .of_str(bytes.as_str())
                .cmp(spans[*b as usize].of_str(bytes.as_str()))
        });
        Ok(query)
    }

    /// Compiles one predicate and returns its node id.
    ///
    /// `negated` is the parity of enclosing `NOT`s: a leaf at even depth is
    /// a positive clause that can score.
    ///
    /// # Errors
    ///
    /// Returns the validation, resource and interruption errors of
    /// [`Self::compile`] for this subtree.
    fn node(
        &mut self,
        predicate: &Predicate<'_>,
        negated: bool,
        tokenizer: &mut Tokenizer,
        work: &mut TextWork,
    ) -> Result<u32, SearchError> {
        let node = match predicate {
            Predicate::Token(text) => {
                let terms = self.literal(text, tokenizer, work)?;
                if terms.end - terms.start != 1 {
                    return Err(SearchError::invalid(
                        "a token operand must analyze to exactly one term",
                    ));
                }
                let id = self.arenas.sequences[terms.start as usize];
                self.arenas.sequences.truncate(terms.start as usize);
                Node::Term(id)
            }
            Predicate::All(list) => Node::All(self.list(list, tokenizer, work)?),
            Predicate::Any(list, min) => {
                let terms = self.list(list, tokenizer, work)?;
                let distinct = (terms.end - terms.start) as usize;
                if *min == 0 || *min > distinct {
                    return Err(SearchError::invalid(format!(
                        "minimum {min} is outside 1..={distinct} distinct terms"
                    )));
                }
                Node::Any(terms, coordinate(*min, "minimum")?)
            }
            Predicate::Phrase(text) => {
                let terms = self.literal(text, tokenizer, work)?;
                if terms.start == terms.end {
                    return Err(SearchError::invalid("a phrase has no words"));
                }
                Node::Phrase {
                    terms,
                    min_gap: 0,
                    max_gap: 0,
                }
            }
            Predicate::Proximity(text, min_gap, max_gap) => {
                if min_gap > max_gap {
                    return Err(SearchError::invalid(format!(
                        "minimum gap {min_gap} exceeds maximum gap {max_gap}"
                    )));
                }
                let terms = self.literal(text, tokenizer, work)?;
                if terms.end - terms.start < 2 {
                    return Err(SearchError::invalid("a proximity needs at least two words"));
                }
                Node::Phrase {
                    terms,
                    min_gap: *min_gap,
                    max_gap: *max_gap,
                }
            }
            Predicate::Prefix(text) => {
                let key = self.single(text, tokenizer, work)?;
                self.pattern(Pattern::Prefix(key), work)?
            }
            Predicate::Regex(text) => {
                let pattern = Pattern::regex(text, work)?;
                self.pattern(pattern, work)?
            }
            Predicate::Like(text) => {
                let pattern = Pattern::like(text, &mut self.wilds, work)?;
                self.pattern(pattern, work)?
            }
            Predicate::Fuzzy(text, distance) => {
                if !(1..=2).contains(distance) {
                    return Err(SearchError::invalid(format!(
                        "fuzzy distance {distance} is outside 1..=2"
                    )));
                }
                let key = self.single(text, tokenizer, work)?;
                let start = coordinate(self.chars.len(), "fuzzy scalars")?;
                for c in key.of_str(self.arenas.bytes.as_str()).chars() {
                    self.chars.push(c, work)?;
                }
                let end = coordinate(self.chars.len(), "fuzzy scalars")?;
                self.pattern(
                    Pattern::Fuzzy {
                        chars: Span { start, end },
                        distance: *distance,
                    },
                    work,
                )?
            }
            Predicate::And(left, right) => Node::And(
                self.node(left, negated, tokenizer, work)?,
                self.node(right, negated, tokenizer, work)?,
            ),
            Predicate::Or(left, right) => Node::Or(
                self.node(left, negated, tokenizer, work)?,
                self.node(right, negated, tokenizer, work)?,
            ),
            Predicate::Not(inner) => Node::Not(self.node(inner, !negated, tokenizer, work)?),
        };
        let leaf = !matches!(node, Node::And(..) | Node::Or(..) | Node::Not(_));
        self.positive |= leaf && !negated;
        let id = coordinate(self.nodes.len(), "predicate nodes")?;
        self.nodes.push(node, work)?;
        Ok(id)
    }

    /// Analyzes a literal operand into the sequence arena.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when an arena is refused and
    /// analysis interruptions.
    fn literal(
        &mut self,
        text: &str,
        tokenizer: &mut Tokenizer,
        work: &mut TextWork,
    ) -> Result<Span, SearchError> {
        let start = coordinate(self.arenas.sequences.len(), "query sequences")?;
        let mut operand = Operand {
            arenas: &mut self.arenas,
            literal: true,
            count: 0,
            key: Span { start: 0, end: 0 },
        };
        tokenizer.analyze(text, &mut operand, work)?;
        let end = coordinate(self.arenas.sequences.len(), "query sequences")?;
        Ok(Span { start, end })
    }

    /// Analyzes list elements, each exactly one term, and keeps distinct ids.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] for an empty list or an element that
    /// is not exactly one term, [`SearchError::Resource`] when an arena is
    /// refused, and analysis interruptions.
    fn list(
        &mut self,
        list: &[&str],
        tokenizer: &mut Tokenizer,
        work: &mut TextWork,
    ) -> Result<Span, SearchError> {
        if list.is_empty() {
            return Err(SearchError::invalid("a term list is empty"));
        }
        let start = self.arenas.sequences.len();
        for element in list {
            let terms = self.literal(element, tokenizer, work)?;
            if terms.end - terms.start != 1 {
                return Err(SearchError::invalid(
                    "each list element must analyze to exactly one term",
                ));
            }
        }
        let ids = &mut self.arenas.sequences[start..];
        ids.sort_unstable();
        let mut kept = 0;
        for index in 0..ids.len() {
            if index == 0 || ids[index] != ids[kept - 1] {
                ids[kept] = ids[index];
                kept += 1;
            }
        }
        self.arenas.sequences.truncate(start + kept);
        Ok(Span {
            start: coordinate(start, "query sequences")?,
            end: coordinate(start + kept, "query sequences")?,
        })
    }

    /// Analyzes a pattern operand that must be exactly one key.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] unless the operand is exactly one
    /// term, [`SearchError::Resource`] when an arena is refused, and analysis
    /// interruptions.
    fn single(
        &mut self,
        text: &str,
        tokenizer: &mut Tokenizer,
        work: &mut TextWork,
    ) -> Result<Span, SearchError> {
        let mut operand = Operand {
            arenas: &mut self.arenas,
            literal: false,
            count: 0,
            key: Span { start: 0, end: 0 },
        };
        tokenizer.analyze(text, &mut operand, work)?;
        if operand.count != 1 {
            return Err(SearchError::invalid(
                "a prefix or fuzzy operand must analyze to exactly one term",
            ));
        }
        Ok(operand.key)
    }

    /// Stores a compiled pattern and returns its leaf node.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Resource`] when the pattern arena is refused.
    fn pattern(&mut self, pattern: Pattern, work: &mut TextWork) -> Result<Node, SearchError> {
        let id = coordinate(self.patterns.len(), "patterns")?;
        self.patterns.push(pattern, work)?;
        Ok(Node::Pattern(id))
    }

    /// Rejects scoring a predicate whose every clause is negated.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when `scored` and no positive clause
    /// exists.
    pub(super) fn require_scorable(&self, scored: bool) -> Result<(), SearchError> {
        if scored && !self.positive {
            return Err(SearchError::invalid(
                "a score needs at least one positive lexical clause",
            ));
        }
        Ok(())
    }

    /// Returns the root node id.
    ///
    /// # Panics
    ///
    /// Never: compilation always pushes the root last.
    pub(super) fn root(&self) -> u32 {
        u32::try_from(self.nodes.len() - 1).expect("node ids were checked at compile")
    }

    /// Returns one node.
    pub(super) fn node_at(&self, id: u32) -> Node {
        self.nodes[id as usize]
    }

    /// Returns the term ids of a list or phrase span.
    pub(super) fn sequence(&self, span: Span) -> &[u32] {
        span.of(&self.arenas.sequences)
    }

    /// Returns the number of literal terms; pattern slots follow them.
    pub(super) fn term_count(&self) -> u32 {
        u32::try_from(self.arenas.terms.len()).expect("term ids were checked at compile")
    }

    /// Returns a literal term's key.
    pub(super) fn term(&self, id: u32) -> &[u8] {
        self.arenas.terms[id as usize].of(self.arenas.bytes.as_str().as_bytes())
    }

    /// Finds the literal term id of `key`.
    pub(super) fn find(&self, key: &[u8]) -> Option<u32> {
        self.order
            .binary_search_by(|id| self.term(*id).cmp(key))
            .ok()
            .map(|index| self.order[index])
    }

    /// Returns the compiled patterns by id.
    pub(super) fn patterns(&self) -> &[Pattern] {
        &self.patterns
    }

    /// Returns the operand arenas patterns read from.
    pub(super) fn operands(&self) -> Operands<'_> {
        Operands {
            bytes: self.arenas.bytes.as_str().as_bytes(),
            wilds: &self.wilds,
            chars: &self.chars,
        }
    }
}
