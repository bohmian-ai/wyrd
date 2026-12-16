# Tokenization and matching

Status: finalized for revision 3, including the Unicode pin and L1 examples.

The examples describe the agreed analyzer. See the [engine design](engine.md#query-contract-for-specification) for SQL spellings.
Use one versioned analyzer for lexical fields. Keep typed IDs and original
values intact. Do not choose a different analyzer by caller, locale, data
sample or availability of an index.

## What the caller sees

Discovery matches any query term by default. An explicit all-terms
predicate requires every distinct term in the same searchable unit, in
any order. Ask explicitly for minimum-match, exact token order, a gap,
a pattern or typo tolerance. Treat user text as data.
Do not interpret punctuation, quotation marks or the word OR as query syntax.
An SDK or Agent tool can expose a typed match choice. Only a request for a
score or relevance order activates scoring. A ranked discovery tool can
request that order explicitly.

| Input | Lexical terms | Consequence |
|---|---|---|
| HTTP/2 503 payment_failed | http, 2, 503, payment, failed | A phrase for payment failed matches across the underscore |
| gen_ai.input.messages | gen, ai, input, messages | Use the typed field selector to identify the actual attribute |
| ERR42 userID | err42, userid | Neither 42 nor user is a whole term |
| POL-0042 and POL/0042 | pol, 0042, and, pol, 0042 | Use literal search to distinguish separators |
| failed to place order | failed, to, place, order | Stop words count in phrases and lengths |
| C++ and C# | c, and, c | Searching by technology name needs literal matching |
| Résumé | résumé | Equivalent decomposed accents match. Resume does not |

Use exact typed equality for IDs, service identity, field names and versions.
For punctuation-sensitive text, expose literal substring matching over the
original authorized value, case-sensitive by default. Reuse existing string
operations. A token miss cannot disprove a substring. Preserve ordinary SQL
LIKE, ILIKE and regex. Never use token phrases as proof of an exact quote.
For example, a hit on POL-0042 can discover POL/0042 but cannot validate
POL-0042 as a quotation of that source.

## Analyzer

- Start from Unicode word boundaries and tailor them consistently for all
  fields. Break at underscores, periods, slashes and hyphens, including
  between digits. Keep internal straight and curly apostrophes between
  letters and map both to the same search key. Keep letters, decimal digits
  and attached marks. Preserve leading zeros and repeated terms in order.
  No stemming, stop list, camel-case expansion or automatic fuzzy search.
- Use canonical caseless matching for token keys. Follow
  [Unicode D145](https://www.unicode.org/versions/Unicode17.0.0/core-spec/chapter-3/)
  with canonical decomposition, default full case folding and canonical
  normalization. Store keys consistently in NFC after folding. Pin Unicode
  data and normalization behavior in the analyzer version. Preserve original
  source text and use original source ranges for highlights. Folding may
  change length. Never apply a normalized byte offset to original text.
- Use a byte-oriented fast path for ASCII with identical boundaries even
  when a non-ASCII letter or combining mark follows. Avoid temporary strings
  per token on the normal ASCII path.
- For E1 use the locked Unicode 17.0.0 tables in `unicode-segmentation`
  1.13.3 and `unicode-normalization` 0.1.25. Declare direct use at the
  Bifrost owner. Neither provides full folding. Use the default, non-Turkic
  [ICU4X fold](https://docs.rs/icu_casemap/2.2.0/icu_casemap/struct.CaseMapperBorrowed.html#method.fold)
  from `icu_casemap` 2.2.0 with compiled data. Reuse its borrowed mapper.
  Verify the folding step against Unicode 17 [CaseFolding.txt](https://www.unicode.org/Public/17.0.0/ucd/CaseFolding.txt)
  using C and F mappings, before final normalization. Reject a data mismatch
  rather than silently changing the profile. Lowercasing and simple folding
  cannot implement the required expansions. Coordinate manifest and lock
  edits in the implementation worktree without disturbing OLAP fork pins.
- One token advances position by one. Punctuation and line breaks introduce
  no additional position. Physical compression blocks introduce no boundary.
  Never concatenate unrelated fields, messages or extraction units. Long
  Artifact passages split for ranking need an explicit boundary and coverage
  rule in the Artifact packet. Avoid counting overlap as separate evidence.
- Default word boundaries can split text without spaces too finely or too
  coarsely. They do not establish language-specific retrieval quality.
  [Unicode segmentation guidance](https://www.unicode.org/reports/tr29/)
  describes the need for tailored segmentation. Support literal search now.
  Add language-specific segmentation only for a demonstrated corpus need.
- Never drop or truncate a long token. If a value cannot fit the admitted
  index builder, retain canonical data and use the engine's explicit uncovered
  field path. Preserve exact query behavior or return a resource error when
  execution cannot complete under its limits. No partial success.

## Matching rules

| Operation | Semantics |
|---|---|
| Single term | Require exactly one analyzed query token. Compare the full key. |
| All, any, minimum | Count distinct normalized query terms present. Repetitions in a document cannot satisfy two different terms. Require minimum between one and the distinct query count. |
| Phrase | Same ordered consecutive positions including repeats. The phrase error error requires two occurrences. |
| Ordered proximity | Specify minimum and maximum intervening tokens per adjacent pair. Both zero means a phrase. For failed to place order the gap between failed and order is two. Reversal never matches. |
| Prefix | Start of one normalized token. Never silently append a wildcard to the last word. |
| Token wildcard and regex | Match the entire normalized token. Wildcard % spans zero or more Unicode scalars and _ exactly one, with explicit escaping. Compile regex against normalized keys, preserving syntax and character classes. Patterns use normalized spelling. Never tokenize a regex as prose. |
| Fuzzy | Explicit Levenshtein distance one or two over normalized Unicode scalars. Insertion, deletion and substitution each cost one. A swap can cost two. No automatic fuzzy fallback. |
| Boolean | Combine predicates at the same document identity. Different clauses can match different tokens. Use SQL three-valued logic, including NOT. |

Reject empty lexical requests, punctuation-only lexical input, invalid
patterns and invalid distances before scanning. A null field yields unknown.
A present field with zero tokens yields false for positive lexical matches.
A plain search for a punctuation-bearing value such as C++ is lossy under
these rules. Document the literal option prominently. A literal-only query
does not enter BM25. Reject empty literal requests on the search
surface without changing SQL's existing string behavior.

For user-defined text the unit is one value of the selected column in
one row. For logs the unit is the body. For agent search require one eligible part
to satisfy a compound lexical request before lifting to spans. Separate
parts cannot jointly satisfy one discovery request.
For Artifacts use a single authorized passage. Rank only allowed sources.
Preserve exact version, locator, selected content and citation validation.

## Evidence and remaining limits

The [SereneDB adapter](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/create.sql)
uses lowercased split tokens at write and query time. This supports the
ASCII baseline, not a claim of full Unicode equivalence. Its
[queries](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/queries.sql)
exercise numbers, stop words, exact phrases, proximity and patterns.
Use the [L1 cases](../spec.md#req-020--log-workload-and-leadership) for Q13 and Q24. The [Postgres mapping](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/postgres/queries.sql)
uses an exact positional distance of two, one intervening term. Do not
assume that equals up to two intervening terms. Q24 combines fuzzy and
prefix conditions. [ClickHouse](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/clickhouse/queries.sql)
uses Damerau-Levenshtein there, while Postgres uses Levenshtein. The
[SereneDB note](https://github.com/serenedb/searchbench/blob/16739a8c4e6d75b6156128a6f0511401a9c99521/serenedb/README.md)
records differing counts. Validate the chosen benchmark mapping explicitly.
Never encode a query-number exception in the engine.

Check client-visible hits, positions and original excerpts across live,
sealed, compacted and incompatible-analyzer sources. Use independently
hand-labeled examples as well as forced scans. Two paths sharing a faulty
analyzer can agree. Include composed and decomposed text, repeated terms,
symbol-heavy identifiers, distinct-token conjunctions, mixed permissions,
long tokens and a phrase crossing a storage block but not a logical boundary.
Verify position reads on a true phrase, zero ranking work for filters and
bounded cancellation during expansion. Cache by analyzer identity. Treat
an incompatible index as uncovered until rebuilt. Missing required data or
a failed read remains an error.

## Comparison with other tokenizers

A lexical term determines membership, phrase positions, frequency and BM25
length. A model token is an input ID from a trained vocabulary. I ran the
[MiniLM WordPiece tokenizer](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2/blob/1110a243fdf4706b3f48f1d95db1a4f5529b4d41/tokenizer.json)
on `PaymentService failed: ERR_PAYMENT_503`. Ignoring padding and special
tokens, the first identifier became `payments ##er ##vic ##e` and the
status code became `50 ##3`. Those boundaries would obscure whole-token
lookup. The [encoder and pooling](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2)
supply semantic similarity. Keep any future embedding tokenizer paired
with its model and independent of lexical positions and citation coordinates.

Use the same analyzer for every lexical field. No identifier expansion,
language profiles or secondary token indexes in the initial design.
For example, PaymentService yields one term, paymentservice. A caller
looking for a character sequence inside it can use existing string
predicates. Revisit specialized analysis only for a measured retrieval
gap that the shared operations cannot address.

## Word boundary comparison

I inspected the output of unicode-segmentation 1.13.3 unicode_words()
with original case preserved. This was a boundary check, not an ingestion
or search benchmark.

| Input | Default Unicode words | Wyrd lexical keys |
|---|---|---|
| payment_failed | payment_failed | payment, failed |
| gen_ai.input.messages | gen_ai.input.messages | gen, ai, input, messages |
| report.pdf | report.pdf | report, pdf |
| don't | don't | don't |
| 12.50 | 12.50 | 12, 50 |
| PaymentService | PaymentService | paymentservice |
| 退款政策 | 退, 款, 政, 策 | Default boundaries require evaluation for this language |

Preserving every dotted word loses common component searches. Splitting
punctuation can also conflate amounts and versions. Use typed comparisons
or verify the exact original for amounts, codes, file names and version
strings. Use explicit literal matching for original spelling.
Never infer that a matching number establishes an amount or version.

## Ranked discovery across sources

A discovery request accepts ordinary text plus an explicit allowed
scope. A caller can use it for one collection. Unified discovery across authorized
sources is an [agreed goal](engine.md#unified-discovery). A deterministic SQL predicate still
means exactly what it asks for. The [discovery behavior](engine.md#agreed-discovery-behavior) uses
any-term matching, source groups and explicit phrase or literal requests. Keep typed filters mandatory. Do not broaden a
Verifier's declared authority. Preserve distinct matching spans and passages. Avoid comparing raw BM25 scores across different corpora.
Start with grouped results. Test a blended list only against judged queries.

Index authorized Artifact metadata and extracted passage text as separate
fields. Combine by immutable source identity without copying the title into
every passage. A filename hit can find a document but cannot support a
quotation. For image-only evidence, distinguish metadata hits, actual OCR
text and visual interpretation. Preserve native locators and coverage gaps.
Test exact codes, partial names, paraphrases, multilingual examples and
contradictory passages. Measure first relevant rank, required evidence
recalled in the first few results, duplicate rate and successful reopening.
Use those results to decide whether further retrieval methods are justified.
