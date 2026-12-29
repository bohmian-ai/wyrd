# How Bifrost finds and ranks evidence

[Initiative](design.md) · [Caller diagram](multi-consumer-search.svg) · [Query execution](query-execution.svg) · [SQL and discovery](interfaces.md) · [Physical reads](storage.md) · [Runtime limits](operations.md)

## One plan and one view

1. Bind the typed request or SQL expression to a validated predicate tree.
   Resolve field identity, analyzer, comparison, projection and authority once.
   Reject an invalid or forbidden request as a whole before source reads.
2. Oracle captures one authorized view across sources. Pin definitions,
   Iceberg snapshots and deletes, committed hot objects and live Scribe
   batches with the existing visibility fences. Assign disjoint ranges to
   workers. Keep the capture and its replayable row locators until terminal
   delivery. A later publication cannot add or duplicate rows.
3. Lower through the current Oracle planner into the existing Interactive
   or Analytical execution path. Use the same bound expression for exact
   Arrow evaluation, native Vortex selection and the residual expression.
   Share equivalent subexpressions across WHERE, projection and order.
   Feed the [scan](../../../crates/vala/bifrost-execution/src/vortex_scan)
   ascending granule-local row selections. Use one reader for a covered
   range and exact evaluation for its uncovered counterpart, never both.
   Preserve selection through the [fused operators](../../../crates/vala/bifrost-execution/src/fused)
   and existing exchanges. There is no SQL session in the storage kernel.
4. Apply deletes, tenant, field and row visibility before any population
   or winner calculation. Keep a separate candidate mask for user filters.
   A row excluded by the caller's time range can still affect rarity.
   A hidden row cannot. Pin both during replay.
5. Filter, count, group or rank. Merge final identities before fetching
   payloads. Recheck authority before further output. A lost range,
   expired view, invalid peer or missing reduction fails the whole request.

## Text profile v1

The [analyzer dependency policy](crates.md#analyzer-identity) keeps
segmentation, normalization, classification and folding together in
storage. The execution crate owns query-specific pattern matching.

Pin Unicode 17.0.0 UAX #29 word boundaries and case data. Split underscore,
dot, slash and hyphen even between digits. Retain words containing letters
or decimal digits with attached marks. Keep leading zeros, alphanumeric
runs, repetitions and order. Canonicalize U+2019 between letters to the
straight apostrophe and retain the internal apostrophe. A separator adds
no position. Emit consecutive zero-based positions and half-open original
UTF-8 byte ranges. Use NFD, default full non-Turkic case folding, then NFC
for keys. Keep original values unchanged. No stop list, stemming, accent
removal, camel splitting, language inference or truncation.

Use an ASCII scan on complete safe runs. Carry incomplete scalars, word
boundary context and unfinished tokens across chunks. Fall back to the
Unicode path at a mixed boundary before committing the boundary. Long
tokens and combining sequences use charged, interruptible buffers.
Analyze values, query terms and wildcard literal runs identically for
normalization. Parse wildcard operators first. Compile regex unchanged
against normalized keys. Literal mode searches the original decoded string.

`PAYMENT_FAILED` has two positions. `Straße` and `STRASSE` have one
common key with different original extents. `İ` and `i` differ. An analyzer
revision changes the retained definition and invalidates reuse of older
postings for that query. Evaluate their original values exactly.

## Selection and late reads

Use one value as the document for scalar text, one decoded eligible part
for mapped messages. Reset position state at each document. The exact path streams
tokens into the bound predicates and collects only requested counts,
positions or evidence. It works on all readable values, including live
and uncovered rows. It also supplies the independent execution path for
parity checks. Keep hand-labeled expectations for both paths.

| Request | Physical execution |
|---|---|
| Equality or token | Seek the dictionary by key, intersect posting IDs with the visible selection. A negative Bloom result only prunes a compatible predicate. |
| All, any, minimum | Deduplicate normalized keys. Drive AND by the shortest list and seek other cursors by last-ID fences. Union sparse lists by ordered merge. For dense unions reuse a granule bitmap or saturating counters, once per distinct key. |
| Negation | Keep truth and validity separately. Complement within valid visible rows. Tokenless present values can satisfy NOT. Preserve SQL unknown through Boolean composition. |
| Phrase and proximity | Intersect document IDs first. For each next term stream its positions against all reachable previous positions in the inclusive gap window. Retain each reachable end once. Use separate cursors for repeated terms. Never commit greedily to one early occurrence. |
| Prefix, wildcard, regex, fuzzy | Seek the normalized prefix interval where justified. Otherwise stream dictionary keys. Use scalar-aware wildcard matching, bounded regex automata and banded edit-distance rows. Union matches in bounded batches. If expansion state cannot fit, restart the affected range exactly before committing results or fail on resource exhaustion. Never stop at a term cap. |
| Count and groups | Use dictionary df alone only for an unfiltered, fully visible single term. Otherwise count visible selected IDs. Count selected bits directly for a granule wholly in one minute. Gather grouping keys only for matches. Aggregate dictionary codes locally and reconcile by logical values across dictionaries. Use existing UTC buckets, partial aggregates and final ordering. |
| Latest or unordered limit | Merge all overlapping runs with their actual sort keys. Stop ordered work only when every remaining bound loses including ties. Stop unordered work after enough fully eligible rows. Fetch selected payloads in batches. |
| Trace witness | Semi-join distinct valid nonempty matching binary trace IDs to authorized witness IDs by hash exchange. Deduplicate across workers before counting. A witness can occur outside the matching file. |

Avoid lexical setup entirely for structured-only queries. A filter needs
no score coordination. A covered phrase count needs positions and zero
original text. A group reads its dimensions. A ranked read needs scoring
columns and tie keys before final payloads. Use the existing managed
row ID to break discovery ties without reading the original body.
SQL continues to use the caller's ordering.

## Ranking

Score only on request. Lower negation to the leaves with SQL three-valued
logic. Keep terms in satisfied positive branches only. For `(a AND b) OR c`
a document containing just a and c scores c. For `a OR NOT b` a present
value containing neither scores zero. Repeated phrase terms constrain
truth. A satisfied minimum clause contributes its matching terms.

Use exact integer counts over the authorized field, excluding null and
zero-token documents. N counts documents, df counts documents containing
a term, L counts tokens in this document, tf counts this term's occurrences,
and A is total tokens divided by N. An empty population has no positive
match. Compute each weight once using natural log.

```text
idf = ln(1 + (N - df + 0.5) / (df + 0.5))
contribution = idf * tf * 2.2 / (tf + 1.2 * (0.25 + 0.75 * L / A))
```

Each expansion clause contributes its strongest matching term, ties by
ascending normalized bytes. Deduplicate across clauses, then sum binary64
contributions once in normalized byte order. Compare unrounded scores.
No boosts. In three equal-length documents, a term appearing once in each
of two scores ln(1.6) for both even when a service filter removes one.

**Scalar fields.** Count every visible row independently. Reduce N, total
length and query-term df from disjoint contributions. Use stored totals
only when they describe the entire eligible population of that range.
Otherwise intersect lengths, validity and postings with visibility or
analyze original values. Include scanned and live contributions.

**Message fields.** Count each distinct decoded UTF-8 byte string once per
logical field across all authorized occurrences, before normalization.
Role, kind, service and conversation filters restrict winners. They do
not redefine this population. Sensitive categories are separate fields.
Use the following exact distributed algorithm.

1. Within each range emit each locally distinct text with a visible
   occurrence, field, byte length, content hash, replay locator, token
   count and relevant term frequencies. Use the same XXH3-128 digest of
   decoded bytes and byte length on live and persisted inputs. Local
   duplicate elimination is optional when memory is tight. Keep live bytes pinned or forward them
   under the same grant.
2. Partition by field, length and hash through Oracle. Sort bounded runs.
   A singleton contributes directly. For a repeated key, coalesce reads
   of the original decoded bytes and compare in chunks. Sort collision
   groups by full bytes using charged spill when needed. Count adjacent
   equals once. Neither a hash nor a local ID proves equality.
3. Reduce the resulting integer totals and per-term df. Distribute final
   weights and mean length as identical binary64 bits to scoring workers. For a large expansion partition and join
   weights by term, reduce expansion maxima per clause and regroup by
   document before summation. Fail if the complete reduction cannot fit
   the admitted memory and spill. No approximate or shard-local scores.
4. Score eligible occurrences on the original view. Reuse computations by
   field, text and population within that view. Releasing the statistics
   stream must leave the occurrence and evidence mapping intact.

**Competitive skipping.** For score-ordered top K, use block-max WAND
over compatible cursors. Bound each positive term with global IDF,
block maximum tf and minimum positive length. Sum conservative upper
bounds over all possible contributing terms for the skipped interval,
rounding outward. Only skip when strictly below a full heap's threshold.
Include offset in K. Disable skipping for incomplete bounds, unresolved
identity reduction, non-monotone ordering, matches attainable solely by
negation or operations needing all matches. Exact enumeration is always
valid. A local limit needs proof of disjoint final identities and complete
ordering. Otherwise merge first.

## Discovery reduction

1. Reduce by source, field and logical record across workers before
   truncation. For logs and custom rows use the table and
   [managed `wyrd_row_id`](../../../architecture/bifrost-design.md#table-and-row-identity).
   Two rows with identical values remain distinct. For spans group by
   binary trace/span pair. Within a field retain the best matching capture,
   breaking equal capture ranks by ascending `wyrd_row_id`. Within one
   capture break part ties by message, part and nested occurrence order.
   For literals keep the earliest matching occurrence within the capture.
2. Order each field by decreasing score then ascending stable key, using
   trace then span for spans and managed row ID for ordinary records.
   Literals omit score. Keep each chosen record's own locations. Use
   physical coordinates only for replay within the pinned view. Never
   expose Iceberg's hidden `_row_id` or use it as a public sort key.
3. Keep K+1 distinct records per field. Merge by field-local rank then
   declared field order, retaining the first appearance of each record.
   This prefix is sufficient because every omitted record already has
   K+1 different predecessors in its own field. Never compare raw scores
   across fields or sources.
4. Take one hit per nonempty source per round in request order until K
   or exhaustion. With 1,000, 2, 0 and 100 hits and K=20, return 9, 2,
   0 and 9. A further distinct record proves `has_more` for that group.
5. Keep the capture selected by the first winning field. Never combine
   evidence from different captures of a trace/span pair. Replay all
   selected fields on that capture in bounded batches, including
   fields below their local cutoff. Return all matched fields in request
   order. Reanalyze original winner text to locate the primary excerpt.
   Preserve that field's score, terms and original spelling together.
   Fail on mismatched replay, missing evidence or excess encoded bytes.
