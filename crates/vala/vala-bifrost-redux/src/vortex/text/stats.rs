//! Caller-supplied field population statistics and the REQ-005 term score.

use super::error::SearchError;

/// Statistics of one authorized logical field population.
///
/// The caller computes them over every nonempty tokenized value of the field
/// it is authorized to rank, so filtering a batch never changes rarity. Keys
/// are normalized analyzer keys. The scorer uses exactly these values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldStats {
    /// N: nonempty tokenized values in the population.
    documents: u64,
    /// Total tokens across those values; `tokens / documents` is A.
    tokens: u64,
    /// Document frequency per normalized key, sorted by key bytes.
    terms: Box<[(Box<str>, u64)]>,
}

impl FieldStats {
    /// Validates and stores a population's counts.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when a key is empty or repeated, a
    /// document frequency is zero or exceeds `documents`, fewer tokens than
    /// documents are reported, or an empty population reports tokens.
    pub fn try_new(
        documents: u64,
        tokens: u64,
        terms: &[(&str, u64)],
    ) -> Result<Self, SearchError> {
        if tokens < documents {
            return Err(SearchError::invalid(
                "every counted document has at least one token",
            ));
        }
        if documents == 0 && tokens > 0 {
            return Err(SearchError::invalid("an empty population has no tokens"));
        }
        let mut sorted: Vec<(Box<str>, u64)> = terms
            .iter()
            .map(|&(key, frequency)| (Box::from(key), frequency))
            .collect();
        sorted.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        for (index, (key, frequency)) in sorted.iter().enumerate() {
            if key.is_empty() {
                return Err(SearchError::invalid("a statistics key is empty"));
            }
            if *frequency == 0 || *frequency > documents {
                return Err(SearchError::invalid(format!(
                    "document frequency {frequency} of {key:?} is outside 1..={documents}"
                )));
            }
            if index > 0 && sorted[index - 1].0 == *key {
                return Err(SearchError::invalid(format!(
                    "statistics repeat the key {key:?}"
                )));
            }
        }
        Ok(Self {
            documents,
            tokens,
            terms: sorted.into_boxed_slice(),
        })
    }

    /// Scores one matched term with frequency `tf` in a value of `length`
    /// tokens.
    ///
    /// # Errors
    ///
    /// Returns [`SearchError::Invalid`] when the population is empty or has
    /// no document frequency for `key`, since a supplied population that
    /// cannot contain a match is inconsistent with it.
    pub(super) fn score(&self, key: &[u8], tf: usize, length: u32) -> Result<f64, SearchError> {
        #[cfg(test)]
        SCORES.with(|scores| scores.set(scores.get() + 1));
        if self.documents == 0 {
            return Err(SearchError::invalid(
                "the supplied population is empty but a value matched",
            ));
        }
        let index = self
            .terms
            .binary_search_by(|(term, _)| term.as_bytes().cmp(key))
            .map_err(|_| {
                SearchError::invalid(format!(
                    "no supplied document frequency for the matched key {:?}",
                    String::from_utf8_lossy(key)
                ))
            })?;
        let documents = self.documents as f64;
        let frequency = self.terms[index].1 as f64;
        let idf = (1.0 + (documents - frequency + 0.5) / (frequency + 0.5)).ln();
        let average = self.tokens as f64 / documents;
        let tf = tf as f64;
        let ratio = f64::from(length) / average;
        Ok(idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * ratio)))
    }
}

#[cfg(test)]
thread_local! {
    /// Term scores computed on this thread, counted independently of the
    /// work meter.
    static SCORES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Returns how many term scores `operation` computes on this thread.
#[cfg(test)]
pub(super) fn count_scores_for_test(operation: impl FnOnce()) -> usize {
    let before = SCORES.with(std::cell::Cell::get);
    operation();
    SCORES.with(std::cell::Cell::get) - before
}
