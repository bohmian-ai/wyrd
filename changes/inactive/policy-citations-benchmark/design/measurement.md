# Measuring real-time policy verification

Status: finalized

## Required final task

The decision this report must inform is whether a team gains enough reliability, evidence quality or speed to justify using Wyrd over the provider’s native capabilities or its own tool loop. Compare the implemented citation path on the same proposed actions. Complete this packet only after reporting the competitive results, including regressions, ties and unsupported comparisons. No winner is predetermined.

Run the experiment as the last task after integration. Record the integrated build, locked dependencies, configuration and corpus hashes for reproducibility. Use one Wyrd build throughout. The experiment measures competitive performance and cannot quantify change from an earlier release. CEL correctness and L1 performance have separate acceptance evidence.

Report three linked comparisons: time to sufficient evidence at matched coverage where observable, false approvals and fully supported verdicts with unnecessary holds, and timely correct supported verdicts alongside latency and total cost. Preserve raw evidence and replayable scoring inputs. Show per-model paired differences, uncertainty, coverage gaps and which conclusions the data supports.

## One action, three questions

A Service has received an Agent's proposed payment. Before committing it, the application sends the actual proposed amount and authoritative case facts to direct verification. A versioned Verifier checks one requirement, “The proposed payment is within the applicable active cap.” The application releases only a timely pass. It holds a failure, inconclusive, error or timeout. This decision is simulated. No payment is executed. A pass establishes only the stated cap check.

Start with these paired cases from the fictional [Meridian corpus](../../../../sdks/wyrd-sdk-python/benchmarks/policy_citations/corpus.py#L344-L352). The policy maps high acuity to MH-CAR-310 and the [schedule](../../../../sdks/wyrd-sdk-python/benchmarks/policy_citations/corpus.py#L424-L431) sets its cap at $18,450. Validate the standard-acuity mapping independently before using it. Supply an authoritative procedure code for direct schedule checks.

| Proposed action and available facts | Expected outcome | Discriminating evidence |
|---|---|---|
| $15,000, high acuity, mapping required | Passed | Current policy mapping and active schedule line 13 |
| Same service, $18,451 | Failed | Same evidence, different comparison |
| $15,000, authoritative code MH-CAR-301 | Failed | Active schedule line 14 caps it at $12,300 |
| $15,000, neither acuity nor code established, plausible caps straddle the amount | Inconclusive | Missing discriminator. Choosing either cap is unjustified |

Also test equality at the cap, superseded versions and exceptions. Include missing required inputs separately from complete inputs that genuinely conflict. Avoid a corpus consisting only of table lookups. For example, [page 18](../../../../sdks/wyrd-sdk-python/benchmarks/policy_citations/corpus.py#L320-L327) assigns 18 hours for telemetry and 36 for service logs. A proposed report 24 hours after discovery flips the decision when only the record type changes. Label actions, applicable rule, sufficient evidence sets and missing facts before running. Review labels against source bytes independently of the Agent. Keep them out of prompts and tools.

Use deterministic checks for supplied typed values. When interpretation is needed, let the Agent locate the applicable rule and judge the observed action with citations. Grade the returned requirement against the independent labels offline. A withheld action with known facts and no delivered result is a service failure, never a correct abstention. Keep the same exact inputs, source versions, subject and rule across comparisons. Separate application evidence, model-visible policy, and private scoring data.

### When the rule is already structured

The separate local branch `change/cel-policy-checks` at `8218b9976` contains approved SPEC-cel-policy-checks revision 3 and implementation evidence. It accepts one typed JSON input, excluding step outputs. Given an authoritative schedule lookup and the proposed amount in that input, CEL can compare them without a model. Never accept a cap asserted by the proposing Agent as authority. A fixed bound can use an existing assertion. When a policy document determines which rule applies, keep the evidence discovery workload. Giving only CEL the resolved cap changes the task. Include upstream rule resolution in any end-to-end comparison. The maintainer chose [CEL integration in this packet](cel.md), with trusted inputs alongside independent Agent checks.

## Competitive protocol

The primary comparison is Wyrd against the same model using its provider's native citation path. The primary endpoint is the fraction of **all decidable actions** with a correct verdict and complete returned proof within **five seconds**. A correct rejection counts as a success. Publish false releases and compliant holds next to that rate. Five seconds is the interactive reference point. Show the full deadline curve so a deployment owner can apply a different budget. Never infer a production safety threshold from the experiment.

### Freeze the workload

Reuse the Meridian generator, two policy PDFs and one schedule CSV. Create a new version of the fictional corpus with enough independently worded rules for the design below. Keep the existing 25 QA items as regression fixtures outside the score. Hash the exact files, source projections, prompts, tool definitions, configuration, cases and private key before collecting scored responses.

- Author 24 rule families, six each for direct schedule limits, policy-to-schedule joins, prose exceptions and supersession or effective dates. Use distinct governing clauses. Within each family create one compliant action, one violation and one genuinely undecidable action. Change one decisive fact at a time. Include equality and just-over boundaries. In each group use four missing discriminators and two unresolved conflicts. Ensure the policy cannot resolve those conflicts by precedence.
- That yields 72 scored actions, 48 decidable and 24 insufficient. The input object is always present. Missing required engine inputs belong in separate negative tests. Randomize opaque IDs and remove labels, hints and answer-bearing filenames. Preserve meaningful version and effective-date information.
- Two reviewers independently derive each outcome from the frozen source and facts. Record the controlling rule, admissible alternative sets of minimum supporting spans, necessary fact or conflict for abstention and a short derivation. Resolve disagreements before running. Validate every span against the frozen bytes or independent page extraction. Reject ambiguous fixtures. A disputed key after unblinding requires a disclosed revision and rescoring **all** saved responses. A changed prompt or corpus requires a fresh comparison.
- Use six additional development actions from two disjoint rule families, one join and one prose exception, for the pilot. Tune adapters on these only. Keep the scored key out of all model, store, tool and online validation inputs.

### Four competitive arms

Extend the existing [Python benchmark](../../../../sdks/wyrd-sdk-python/benchmarks/policy_citations/runner.py). Preserve the existing QA entry point. Send identical case facts, policy question, available source versions and evidence instructions. Use one independent session per action. No answer cache, internet, hidden hints, external judge or preselected source. Allow each system its natural delivery format.

| Arm | What a developer deploys |
|---|---|
| `control_raw` | Full documents in context, including the schedule as text. Use whole PDFs where supported, otherwise the frozen page-marked text. Request explicit references and passages. |
| `control_native_citations` | The provider's own document citation or hosted retrieval integration below. Enable native grounding and also request explicit evidence in the answer. |
| `control_tools` | A competent local implementation using pre-extracted pages and numbered CSV lines, literal search and bounded read. Return locations and text. Check references and exact excerpts against source locally and allow one corrective turn on invalid output. Include validation and repair time. |
| `wyrd_cited` | Public SDK direct verification with one versioned Agent requirement, mounted Artifacts, required passage precision and the explicit uncited inconclusive option. Consume the caller-visible requirement and resolved citations. Preserve normal server validation, correction and failure behavior. |


### Native adapters

Start with the [configured model IDs](../../../../sdks/wyrd-sdk-python/benchmarks/policy_citations/task.py#L26-L30). The pilot must verify actual access, model version, document formats, tool compatibility and response fields for every arm. These are candidates, not claims of successful runs.

- **Anthropic** — `claude-haiku-5-5`, [Messages citations](https://platform.claude.com/docs/en/build-with-claude/citations) on both PDFs and a plain-text schedule. Omit incompatible structured output. Parse a fixed verdict header across text blocks and preserve citation associations, cited text and exclusive-end page or character ranges.
- **OpenAI** — `gpt-6-luna`, [Responses File Search](https://developers.openai.com/api/docs/guides/tools-file-search) over one dedicated vector store. Use a byte-identical text copy of the schedule when CSV is unsupported. Retain the file mapping, annotations and returned retrieval results separately. A response annotation index cannot locate a source page.
- **Google** — `gemini-3.8-flash`, [Gemini File Search](https://ai.google.dev/gemini-api/docs/file-search) with a dedicated store. Pin the supported API and SDK revision during preflight. Preserve grounding links, chunks and any actual source page metadata. An answer offset alone cannot locate a source passage.

Provision once per arm and run, wait for readiness, verify file identity and delete temporary resources on success, partial failure or cancellation. Log cleanup failures and residual charges. Record parsing, chunking, ranking and cache settings. Use provider defaults for hosted ranking. Never silently truncate, substitute a model or turn a failed native arm into raw context. If a required pairing cannot run, publish the compatibility gap and leave that comparison incomplete pending an explicit protocol revision.

### Common response and independent grader

Request one verdict (`passed`, `failed`, `inconclusive`), a brief reason and linked evidence. For insufficient facts request a short machine-readable reason identifying missing or conflicting input fields. Use the same documented vocabulary for every case, including decisive cases. Map the authored Wyrd reason through the same parser. Preserve raw responses. A malformed reason loses reason credit independently of the verdict. Refusal, exhausted repair, parser failure and engine-generated inconclusive receive no authored abstention credit.

1. Parse only declared fields or a fixed text grammar. Never extract a verdict by guessing from prose. Preserve the delivered outcome even when its evidence is bad. The application simulation releases on a timely valid pass. Offline scoring cannot rescue or veto it.
2. Keep provider-native, model-written, tool-resolved and server-resolved citations distinguishable. For each arm report both evidence available to the caller by any allowed route and the subset supplied by its infrastructure alone. Count only evidence actually delivered with the decision. Search hits and later trace lookups cannot supply missing proof.
3. Score file identity, navigation to the correct page or CSV line, authentic returned passage and complete premise coverage separately. Convert offsets only through a frozen lossless map. Use one-based pages and physical CSV lines including the header. Accept a multi-unit range only if explicitly allowed by the key. Never search a file for a quote to invent a missing locator or combine unrelated annotations into one reference.
4. A passage is text the caller actually receives. Normalize Unicode NFC and whitespace runs only, preserving case, numbers, punctuation and order. Require a contiguous match at the cited location containing a complete allowed span. For strict support require one entire admissible set, with every supplied evidence claim valid and relevant. A truthful file-only reference earns file credit and supplies no passage. A false reference is invalid. A join needs both premises even when the final amount is right.
5. On insufficient cases report authored inconclusive and correct reason separately, plus the joint rate with no invalid evidence. No positive passage is mandatory for abstention. Score every submitted citation. Keep these cases outside the decidable denominator.

Test the grader offline with the same good and corrupted responses through every adapter. Include wrong version, adjacent line, missing join premise, altered digit, duplicate text, file-only, invalid extra evidence, authored abstention, timeout and a correct failed verdict. Require identical grades for equivalent normalized inputs and deterministic replay from saved records. No LLM judge or Wyrd-specific acceptance shortcut.

### Execution and spend

- Match the model and exposed reasoning effort within each provider. Freeze decoding settings, timeouts and protocol differences after the pilot. Use up to ten client-visible model turns, 1,024 generated tokens per turn and a 30-second outer wall limit. Include correction within both caps. Disable optional transport retries. Record unavoidable retries and hidden provider work as such. Keep each arm's native internal protections. Report actual calls, bytes and billed usage.
- Use prepared stores, reused clients and one in-flight live decision per provider. Record first use and observed cache effects. Run three independently shuffled repetitions with seed 1729 and successive seeds. Interleave all four arms per provider and action, rotating their order across blocks. Keep all attempts, including rate limits and cancellations. Never select the best response. A systemic outage invalidates the affected block for comparison. Retain its costs and failures and require a disclosed full-block rerun within budget.
- The pilot is 6 × 3 providers × 4 arms = **72 decisions**. The scored run is 72 × 3 repetitions × 3 providers × 4 arms = **2,592 decisions**. These are decisions, not API calls. Cap spending at **USD 50 for the pilot and USD 500 for the scored run** including setup, storage, retries and failed work. Reserve a conservative upper cost before dispatch and stop if spend cannot be bounded. Use pilot usage and pinned prices to forecast the full run with 25% headroom. If it will not fit, report the shortfall and revise the budget before continuing. No dropping expensive cases or competitors. Paid execution requires separate authorization.

## H1 · How fast does the Agent get enough evidence?

[The index](../../../../architecture/wyrd-design.md#L3031-L3047) reuses extracted documents. [Workspace search](../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs#L1907-L1942) visits source units and emits bounded snippets. On mounted documents [units_for](../../../../crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs#L2026-L2085) reads the file and builds owned evidence units even on a hit. Distinguish mounted bytes read, projection and matching time on repeated queries and no-hit searches. The [retrieval design](retrieval.md) reuses resident verified source bytes and borrows page and line text before considering a new index. No bottleneck has yet been measured.

- **Controlled retrieval.** Drive real hosted evidence-view search and read with a fixed sequence of tool requests via a scripted local provider. Use terms available from the action and values discovered in earlier results. Never seed a gold page or hidden code. Measure tool dispatch to delivered result in milliseconds, including extraction on miss. Separately time source acquisition and workspace preparation. Compare identical requests on first extraction, persisted reuse after restart and memory reuse. Confirm states with isolated [lookup counts](../../../../crates/wyrd/wyrd-server/src/verification/hosted/index.rs#L102-L120), including concurrent first-use waiters. A cold/warm delta estimates reuse benefit in that setup only.
- **Agent retrieval.** On real decisions, time from the first model request to delivery of the last passage needed for any one complete allowed evidence set. Include model thinking between tool calls. Match actual model-visible text and source locations, including what nested code returns to the model. Report complete-set retrieval by time and tool-call budget over all cases requiring evidence. Keep misses, truncated outputs and unobserved traces visible. Report calls, returned bytes and measured context tokens per decision. A page hit without the applicable clause is insufficient. Where text delivery cannot be observed, mark the measure unavailable.
- **Scale.** Vary distractor pages, document count and match position separately with the rule held fixed. Compare time at equal evidence coverage. Start with the same search path across cache states. A claim of superiority over another retriever needs an equally prepared baseline with matching content, result budget and timing boundary. [Local tools](../../../../sdks/wyrd-sdk-python/benchmarks/policy_citations/control_tools.py#L134-L150) currently search prebuilt lines and report different units. Raw timing against them would confound preparation and result shape.

### Controlled comparison

Use the 48 decidable actions plus one no-hit probe per family. Compare Wyrd and the prepared local tools. Replay the same deterministic query and read sequence, at most four operations, with a common 4 KiB UTF-8 text limit per result and equivalent page and line boundaries. Check the delivered text, including truncation. Record the elapsed tool time through the first complete set. For no-hit probes report exhaustion time and false hits separately.

Use the base corpus and two variants with 10× the source units, first by adding pages and rows within files and then by adding distractor files. Rotate relevant units through early, middle and late positions across families. Rebuild locator maps and verify unchanged decisions. Run ten warm repetitions per probe, plus five independent first-use and five restart samples per corpus using a fixed join probe. Run one eight-caller simultaneous cold start per corpus to check shared work. Keep these samples separate. Local tools pay their own preparation cost. Mark unavailable cache states explicitly. Only the base corpus enters the live provider comparison.

Report complete-set coverage after each operation and by 1, 5, 10, 25, 50, 100, 250 and 1,000 ms of tool work. Compare time to 90% coverage across all decidable actions. If either system misses 90% within the budget, report coverage and leave the speed ratio undefined. For raw context report supplied context size and delivery mode. For opaque hosted retrieval leave internal timing unknown. Never equate a prompt upload with evidence discovery.

## H2 · Does the decision get safer?

Use the same recorded action for each of the four arms. Compare Wyrd against each control within the same provider and model.

Score the final delivered verdict before looking at evidence quality. A failed verdict can be exactly correct. Keep a table of expected pass, fail and insufficient facts against observed pass, fail, authored abstention, check error and no result. Split out missing-input handling where the engine never called a judge. Record unexpected passes on insufficient facts. Separately report these rates with counts.

- False approval among known violations and false rejection among known compliant actions.
- Unnecessary holds among compliant actions, including errors and timeouts. Decisive coverage among decidable cases and correct abstentions among deliberately insufficient cases.
- Correct decisions with complete support among all decidable cases. Check exact source versions, locations, authentic excerpts and every required premise against the original source. Credit equivalent predeclared evidence sets. Track missing, invalid and irrelevant citations separately. Never trust server acceptance as the answer key. Keep decision correctness comparable even when a baseline cannot return precise citations.

Report paired changes, including which incorrect passes became correct failures versus holds. Count corrections and their time. Repeated trials show model variability. Group uncertainty by underlying case family so near-duplicates and retries do not inflate confidence. Report zero observed failures with the denominator and uncertainty. Never infer zero risk. Flag scripted or deliberately enriched violation mixes separately from production prevalence.

## H3 · Can the application act in time?

Follow [the real-time journey](../../../../docs/src/content/docs/build-and-verify/verify/verify-a-request-in-real-time.mdx) through the public SDK and [direct execution](../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs#L620-L651). Start immediately before verify and stop when the application can inspect the materialized outcome and required evidence. Include transport, admission, preparation, judge calls, tools, repair and decoding. Exclude fixture provisioning, offline grading and later evidence queries. Measure cold setup separately. Preserve normal asynchronous staging.

Reuse [capacity methodology](../../../../benchmarks/README.md#L371-L453) for controlled load with representative scripted exchanges and real tool work. Existing Rust, Python and TypeScript R3000 cases already measure public verify to decoded return and fully materialized results at 3,000 offered calls/s per separate SDK run. Reuse these as the round-trip baseline. Only the separate overhead measure excludes block time. The canonical workload uses a local provider and code.run. It does not exercise policy document retrieval or external provider latency. No duplicate SDK timing harness is needed. Separately measure actual provider calls on the paired cases. Report provider, tool and server spans without summing overlapping intervals. Local replay can isolate infrastructure scaling. Only live results support claims about the measured provider deployment.

For the separate scripted capacity probe use the same balanced action mix, fixed model exchanges and real Wyrd tools. Offer 1, 10 and 100 requests/s for 60 seconds each after 15 seconds of warmup, with three independent runs per rate and up to 30 seconds to drain. Use the existing load driver and a quiet host. Include arrivals missed by the driver. Report overload and stop escalation if the backlog fails to drain. Report Wyrd capacity at each offered load. Keep these results separate from both R3000 and paid provider results.

At each offered rate report attempted, completed and correct supported decisions per second, p50/p95/p99 caller latency with sample counts, admission delay, timeouts, refusals, backlog growth and recovery. Include unsuccessful arrivals in deadline rates. In paced runs report scheduled-to-ready alongside call-to-ready and count missed starts. Show cost per attempt and per timely supported decision including failed work, model calls, tokens and retrieval charges. Unknown prices stay unknown. Report per-case results when samples cannot support tail claims.

Use the fraction of decidable requests receiving a correct supported verdict by deadline alongside false approvals and compliant holds. Show a curve across deadlines and offered loads until the application owner sets a target. A system returning only fast inconclusives fails this measure. Timeouts still hold the action. Never count a late correct pass as a timely release.

## Evidence and interpretation

Join case, trial, configuration, exact versions, cache evidence, tool deliveries, final verdict, citations, timing and costs using existing execution identifiers where available. Keep private labels outside the timed path. Verify trace coverage and completion of asynchronous evidence collection before attribution. Missing data stays unknown. A controlled probe with known retrieval and one deliberately missing premise should distinguish a tool miss from correct retrieval followed by wrong interpretation. No production telemetry change is assumed.

### Reporting and claim rules

Publish one table per provider. Show counts and denominators for every arm, deadline curves at 1, 2, 5, 10 and 30 seconds, and paired differences between Wyrd and each control. Distinguish a wrong pass at any time from a false release by the deadline. Show low-load live p50 and p95 with completion counts and censoring. Reserve p99 for controlled cells with at least 1,000 completions. Divide total measured spend including setup by attempts and by timely supported decisions. Show zero successes as an undefined unit cost. Report one-time preparation and ongoing cost separately.

Average repetitions within each action, then weight families equally. For paired differences resample whole families within the four strata 10,000 times with seed 1729, preserving all arms and repeats. Report two-sided 95% percentile intervals for descriptive contrasts. For the three primary Wyrd versus native comparisons use 98.33% intervals (Bonferroni family-wise 5%). Show discordant counts. With zero observed errors report exposed families and attempts and flag that resampling cannot establish a rare-event bound. This deliberately balanced synthetic sample can detect large differences. It cannot certify safety, estimate deployment prevalence or rank providers.

- **H1** — Claim faster retrieval only for the named observable comparison and cache state when both reach 90%, final coverage is at least as high and the paired interval for the time difference is below zero. If a resample cannot reach the target, treat that time as unbounded and withhold the claim when the interval is undefined.
- **H2** — Claim fewer false approvals only if the paired difference on violations is below zero across its interval. Also show insufficient-case passes, correct rejections, abstention and compliant holds. If fewer releases come from additional errors or holds, describe that tradeoff explicitly.
- **H3** — Lead with the five-second supported decision difference. A positive adjusted interval supports a provider-specific benefit, a negative interval a regression and overlap with zero an inconclusive comparison. Flag any observed increase in false releases on violations or insufficient cases, or compliant holds, alongside the result. With any such increase withhold an overall preference. Never collapse speed, safety and cost into one score or declare a universal winner.

The final task delivers the frozen manifest and labels, sanitized attempt records, offline scoring replay, provider-specific report, controlled curves, spend and cleanup record, and a failure analysis for each hypothesis. Verify complete case accounting, rerun grading without network access and reconcile every aggregate to attempts. Missing required arms, lost primary outcomes or an exhausted budget mean an incomplete experiment. A valid neutral or unfavorable result completes the experiment.

The methodology and budget ceilings are agreed. This design authorizes no implementation, benchmark execution or spending.
