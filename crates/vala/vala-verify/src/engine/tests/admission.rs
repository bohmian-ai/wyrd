//! What a submission needs before its work may run: free capacity on both
//! sides, a durable input, and a Verifier that can complete within its history.

use vala_verify_history::{Extent, FRAME_BYTES};
use wyrd_spec::card::verifier::Step;
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::state::ExecutionIdentity;

use super::*;

/// Assert the free queue and recording slots of `engine`.
///
/// # Panics
/// Panics when either count differs.
fn assert_free(engine: &MemoryEngine, queue: usize, recording: usize, case: &str) {
    assert_eq!(
        (
            engine.queue.slots.available_permits(),
            engine.recording.slots.available_permits(),
        ),
        (queue, recording),
        "{case}: free (queue, recording) slots"
    );
}

/// The input `answer` holding `value` for the Cards of `target`.
///
/// # Panics
/// Panics when the static input does not decode.
fn input(target: &MemoryTarget, value: &Value) -> Admission {
    Admission {
        identity: ExecutionIdentity {
            verifier: target.verifier.clone(),
            subject: target.subject.clone(),
            deployment_environment: None,
            group_id: None,
            owner_card_uid: None,
        },
        inputs: serde_json::from_value(json!({ "answer": { "kind": "json", "value": value } }))
            .expect("the input decodes"),
        routes: BTreeMap::new(),
        source: None,
    }
}

/// A new execution's key.
fn key() -> HistoryKey {
    HistoryKey {
        tenant: DataTenantId::new_v7(),
        execution: ExecutionId::new_v7(),
        admission_at: DateTime::UNIX_EPOCH,
    }
}

/// Queued work becomes runnable only through the acknowledgement of its own
/// input: a later input's acknowledgement admits that execution alone, a lost
/// input admits nothing, and each releases exactly the capacity it held.
///
/// # Panics
/// Panics when work is runnable early, under another tenant or twice, or
/// capacity is lost.
#[test]
fn only_its_own_durable_input_makes_work_runnable() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let target = engine.resources.target.clone().expect("a target");
    let runnable = || engine.queue.runnable();
    let (first, second) = (key(), key());
    for (key, work) in [(first, "held"), (second, "acknowledged")] {
        let capacity = engine.reserve_submission().expect("capacity is free");
        let input = input(&target, &json!(1));
        engine
            .submit_history(|| Ok(capacity), key, &(), &target.spec, &input, work)
            .expect("the input is staged");
    }
    assert_free(&engine, 0, 0, "staged inputs hold their capacity");
    assert_eq!(runnable(), [], "nothing runs before its input is durable");

    let staged = || engine.recording.history.staged.lock().expect("staged");
    let held = staged().remove(0);
    engine.recording.history.acknowledge();
    assert_eq!(runnable(), [(second.tenant, "acknowledged")]);
    assert_free(&engine, 1, 1, "the held input keeps its capacity");

    drop(held);
    assert_eq!(runnable(), [(second.tenant, "acknowledged")], "lost input");
    assert_free(&engine, 2, 2, "a lost input releases its capacity");
}

/// An execution recorded as a history becomes runnable only once every frame
/// of its input is acknowledged, exactly once, with exactly that input
/// selected; an input lost with one frame outstanding activates nothing and
/// releases its capacity.
///
/// # Panics
/// Panics when a partly durable input is runnable, another pair is selected,
/// or capacity is lost.
#[test]
fn only_a_wholly_durable_input_is_selected() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let target = engine.resources.target.clone().expect("a target");
    let input = input(&target, &json!("x".repeat(600_000)));
    for lost in [true, false] {
        let key = key();
        let capacity = engine.reserve_submission().expect("capacity is free");
        engine
            .submit_history(|| Ok(capacity), key, &(), &target.spec, &input, "history")
            .expect("the input is staged");
        let history = &engine.recording.history;
        let mut staged = history.staged.lock().expect("staged").remove(0);
        let [first, second, last] = [0, 1, 2].map(|at: usize| staged.frames[at].id());
        for frame in [last, first, first] {
            (staged.acknowledged)(frame);
        }
        assert_eq!(engine.queue.runnable(), [], "a frame is not durable");
        if lost {
            drop(staged);
            assert_eq!(engine.queue.runnable(), [], "a lost input");
            assert_free(&engine, 2, 2, "a lost input releases its capacity");
            continue;
        }
        for frame in [second, second] {
            (staged.acknowledged)(frame);
        }
        assert_eq!(engine.queue.runnable(), [(key.tenant, "history")]);
        assert_eq!(engine.queue.selected(key), staged.frames[0].header.pointer);
        assert_eq!(engine.queue.selected(key).revision, 0);
    }
}

/// A Verifier that cannot complete over its input within what an execution
/// records is refused before anything is staged: its input alone leaves too
/// little, or its steps and checks certainly make more invocations than fit,
/// down to the last fact and however their paths rejoin. The items a fanout
/// freezes before its first member are one more fact and are stored once
/// more, in frames of their own. A step or check that reads a field of its
/// item counts only where every value is there. Work that might never run is
/// not held against it. Agents beyond the Agent budget count as the cheapest
/// that could spend it, beside the items their fanout freezes regardless,
/// also after an Agent the budget may stop, unless it reads that one's output.
///
/// # Panics
/// Panics when impossible work is staged, possible work is refused, or a
/// refusal keeps capacity.
#[test]
fn work_that_can_never_fit_is_refused() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    let target = engine.resources.target.clone().expect("a target");
    let input = |answer: Value| input(&target, &answer);
    let fanout = |count: u32, more: Value| {
        let mut step = json!({
            "id": "each", "foreach": { "count": count },
            "action": { "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } }
        });
        let fields = step.as_object_mut().expect("a step");
        fields.extend(more.as_object().expect("fields").clone());
        let spec = json!({
            "inputs": { "answer": { "type": "json" } }, "steps": [step], "requirements": []
        });
        serde_json::from_value::<VerifierSpec>(spec).expect("a spec")
    };
    let when = json!({
        "when": { "path": "inputs.answer", "operator": "equals", "expected": "x" }
    });
    let whole = |count: u32, requirements: Value| {
        let mut spec = fanout(count, json!({}));
        spec.requirements = serde_json::from_value(requirements).expect("requirements");
        spec
    };
    let checks = json!([{
        "id": "answered", "statement": "There is an answer.",
        "check": { "kind": "assert", "path": "inputs.answer", "operator": "equals", "expected": "x" }
    }]);
    // Two steps after the first join in twenty more pairs, each after both of
    // the last, so naming every path to the end would never finish.
    let diamond = |count: u32| {
        let code =
            json!({ "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } });
        let none = json!({ "items": "inputs.answer", "max_items": 1 });
        let mut steps = vec![json!({ "id": "s0", "foreach": { "count": count }, "action": code })];
        for side in ["a", "b"] {
            steps.push(json!({ "id": format!("{side}0"), "depends_on": ["s0"],
                "foreach": { "count": count }, "action": code }));
        }
        for at in 1..=20 {
            let after = ["a", "b"].map(|side| format!("{side}{}", at - 1));
            for side in ["a", "b"] {
                steps.push(json!({ "id": format!("{side}{at}"), "depends_on": after,
                    "foreach": none, "action": code }));
            }
        }
        let spec = json!({
            "inputs": { "answer": { "type": "json" } }, "steps": steps, "requirements": []
        });
        serde_json::from_value::<VerifierSpec>(spec).expect("a spec")
    };
    let over = |items: &str| {
        let items = json!({ "items": items, "max_items": 100_000 });
        fanout(0, json!({ "foreach": items }))
    };
    let (every, nested) = (over("inputs.answer"), over("inputs.answer[1]"));
    let ordinary = usize::try_from(Extent::ORDINARY.bytes).expect("addressable");
    let text = |length: usize| json!("x".repeat(length));
    let members = |count: usize| json!(vec![0; count]);
    // One item takes its bytes in the input and again once frozen, each in as
    // many frames; what else is recorded beside them is less than `beside`.
    let header = Extent::fact(0).bytes - size_of::<u64>() as u64;
    let copy = Extent::ORDINARY.bytes / 2;
    let headers = 2 * header * copy.div_ceil(FRAME_BYTES as u64);
    let headers = usize::try_from(headers).expect("addressable");
    let beside = 2 * 1024;
    let item = |stored: usize| json!([text(stored / 2)]);
    let titled = |with: usize, without: usize| {
        let mut items = vec![json!({ "title": 0 }); with];
        items.extend(vec![json!({}); without]);
        json!(items)
    };
    let reads = json!({ "kind": "code", "entrypoint": "f",
        "source": { "inline": "def f(): ..." }, "inputs": { "title": "item.title" } });
    let items = json!({ "items": "inputs.answer", "max_items": 100_000 });
    let read = fanout(0, json!({ "foreach": items, "action": reads }));
    let judged = fanout(
        0,
        json!({ "foreach": items, "requirements": [{
            "id": "titled", "statement": "It has a title.",
            "check": { "kind": "assert", "path": "item.title", "operator": "equals", "expected": 0 }
        }] }),
    );
    let agent = json!({ "kind": "agent", "agent": {
        "execution_route": { "kind": "wyrd_gateway", "deployment": "openai" },
        "prompt": { "provider": "openai", "model": "gpt-4o", "response_format": "verdict",
            "messages": [{ "role": "user", "content": "Weigh it." }] }
    } });
    let budgeted = |budget: u32, mut spec: VerifierSpec| {
        let limits = json!({ "max_agent_invocations": budget });
        spec.limits = serde_json::from_value(limits).expect("limits");
        spec
    };
    let counted = |budget| budgeted(budget, fanout(25_001, json!({ "action": agent })));
    let frozen = |budget| {
        let fields = json!({ "foreach": items, "action": agent });
        budgeted(budget, fanout(0, fields))
    };
    // The same after `count` members of another Agent step, reading `reads`.
    let after = |budget, count: u32, reads: Value| {
        let mut spec = frozen(budget);
        let mut each = serde_json::to_value(&spec.steps[0]).expect("a step");
        each["depends_on"] = json!(["first"]);
        let action = each["action"].as_object_mut().expect("an action");
        action.extend(reads.as_object().expect("fields").clone());
        let first = json!({ "id": "first", "foreach": { "count": count }, "action": agent,
            "requirements": [{ "id": "sound", "statement": "It is sound.", "check": agent }] });
        spec.steps = serde_json::from_value(json!([first, each])).expect("steps");
        spec
    };
    let ordered = |budget| {
        let mut spec = after(budget, 1, json!({}));
        spec.steps[0].foreach = None;
        spec.steps[0].requirements.clear();
        spec
    };
    let mut weighing = agent["agent"].clone();
    weighing["prompt"]["messages"][0]["content"] = json!("Weigh ${it}.");
    let reads = |reference: &str| json!({ "agent": weighing, "inputs": { "it": reference } });
    let reading = |budget, reference: &str| after(budget, 30_000, reads(reference));
    // The budget stops the check of the one step this reads.
    let single = |reference: &str| {
        let mut spec = after(1, 1, reads(reference));
        spec.steps[0].foreach = None;
        spec
    };
    let mut listing = agent["agent"].clone();
    listing["tool_names"] = json!(["fs.read"]);
    let collected =
        json!({ "agent": listing, "workspace": { "/inputs/all": "steps.first.publications" } });
    let mut skippable = fanout(25_000, json!({ "depends_on": ["first"] }));
    let mut first = fanout(1, when.clone()).steps.remove(0);
    first.id = TaskId::new("first").expect("task id");
    skippable.steps.push(first);
    // The fanout now reads a step that repeats until the skippable one answers.
    let mut unsettled = skippable.clone();
    let mut again = serde_json::to_value(&fanout(1, json!({})).steps[0]).expect("a step");
    again["id"] = json!("again");
    again["repeat"] = json!({ "max_iterations": 2,
        "until": { "path": "steps.first.output", "operator": "equals", "expected": 0 } });
    unsettled
        .steps
        .push(serde_json::from_value(again).expect("a step"));
    let each = json!({ "id": "each", "foreach": { "count": 25_000 }, "action": {
        "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." },
        "inputs": { "it": "steps.again.output" } } });
    unsettled.steps[0] = serde_json::from_value(each).expect("a step");
    // Nothing can fail the same step without a member.
    let mut vacant = unsettled.clone();
    for step in &mut vacant.steps {
        if step.id.as_str() == "again" {
            step.foreach = serde_json::from_value(items.clone()).expect("a fanout");
        }
    }
    // Agents that repeat until the skippable step answers.
    let repeated = |budget| {
        let again = json!({ "action": agent, "repeat": { "max_iterations": 2,
            "until": { "path": "steps.first.output", "operator": "equals", "expected": 0 } } });
        let mut spec = fanout(25_001, again);
        spec.steps.push(skippable.steps[1].clone());
        budgeted(budget, spec)
    };
    // Every member of the last fanout reads a step that repeats until `path`
    // equals `expected`, after a fanout of `count` or, for none, of the input.
    let until = |count: u32, path: &str, expected: Value| {
        let mut spec = unsettled.clone();
        for step in &mut spec.steps {
            if step.id.as_str() == "first" {
                step.when = None;
                let counted = json!({ "count": count });
                let foreach = if count == 0 { &items } else { &counted };
                step.foreach = serde_json::from_value(foreach.clone()).expect("a fanout");
            } else if let Some(repeat) = &mut step.repeat {
                let read = json!({ "path": path, "operator": "equals", "expected": expected });
                repeat.until = serde_json::from_value(read).expect("a condition");
            }
        }
        spec
    };
    // The step that repeats is itself a fanout over `foreach`, with a check.
    let across = |foreach: Value, path: &str, expected: Value| {
        let mut spec = until(1, path, expected);
        let again = spec.steps.iter_mut().find(|step| step.repeat.is_some());
        let again = again.expect("a repeat");
        again.foreach = serde_json::from_value(foreach).expect("a fanout");
        again.requirements = serde_json::from_value(checks.clone()).expect("requirements");
        spec
    };
    let verdict = |expected: &str| {
        let path = "steps.again.requirements.answered.outcome";
        across(json!({ "count": 1 }), path, json!(expected))
    };
    // Every member of the last fanout reads one Agent step with `fields`, beside
    // another that may be skipped.
    let spending = |budget, fields: Value| {
        let mut spec = unsettled.clone();
        let mut again = json!({ "id": "again", "action": agent });
        let step = again.as_object_mut().expect("a step");
        step.extend(fields.as_object().expect("fields").clone());
        let again: Step = serde_json::from_value(again).expect("a step");
        spec.steps.retain(|step| step.id != again.id);
        spec.steps.push(again);
        budgeted(budget, spec)
    };
    let ends = |path: &str, expected: Value| {
        json!({ "repeat": { "max_iterations": 2, "until": {
            "path": path, "operator": "equals", "expected": expected } } })
    };
    let index = |expected: u32| ends("iteration.index", json!(expected));
    let first = || ends("item_index", json!(0));
    let twice = |budget, repeat: Value| {
        let mut spec = fanout(12_501, repeat);
        spec.steps[0].action = serde_json::from_value(agent.clone()).expect("an action");
        budgeted(budget, spec)
    };
    let checked = |count: u32| {
        let mut spec = fanout(count, index(1));
        spec.steps[0].requirements = serde_json::from_value(checks.clone()).expect("requirements");
        spec
    };
    // Items of which `once` stop at the first iteration, and the rest at the
    // last; then those with a field, which a check of every iteration reads.
    let mut mixed = every.clone();
    let repeat = ends("item", json!(0))["repeat"].clone();
    mixed.steps[0].repeat = serde_json::from_value(repeat).expect("a repeat");
    let ones = |once: usize, more: usize| json!([vec![0; once], vec![1; more]].concat());
    let mut partly = judged.clone();
    let repeat = first()["repeat"].clone();
    partly.steps[0].repeat = serde_json::from_value(repeat).expect("a repeat");
    let contested = |budget| {
        let mut spec = spending(budget, json!({}));
        let first = spec.steps.iter_mut().find(|step| step.when.is_some());
        first.expect("a condition").action =
            serde_json::from_value(agent.clone()).expect("an action");
        spec
    };
    // Beside the one Agent step, a repeat over the input has an Agent check of
    // `reference`.
    let weighed = |budget, reference: &str| {
        let mut spec = spending(budget, json!({}));
        let mut step = partly.steps[0].clone();
        step.id = TaskId::new("weighed").expect("task id");
        let mut check = reads(reference);
        check["kind"] = json!("agent");
        let sound = json!([{ "id": "sound", "statement": "It is sound.", "check": check }]);
        step.requirements = serde_json::from_value(sound).expect("requirements");
        spec.steps.push(step);
        spec
    };
    // One long item among `count`, which leaves `free` bytes once frozen.
    let long = |free: usize, count: usize| {
        let mut items = vec![json!(0); count - 1];
        items.push(text((ordinary - headers - free) / 2));
        json!(items)
    };
    // Every certain Agent check repeats a long statement. A second step, which
    // may be skipped, has Agents that could spend the budget for less.
    let costly = |other: &Value| {
        let mut spec = fanout(
            30,
            json!({ "requirements": [{
                "id": "judged", "statement": "x".repeat(1 << 20), "check": agent
            }] }),
        );
        let step = json!({ "id": "other", "foreach": { "count": 30 },
            "when": when["when"], "action": other });
        spec.steps
            .push(serde_json::from_value(step).expect("a step"));
        budgeted(20, spec)
    };
    let code = json!({ "kind": "code", "entrypoint": "f", "source": { "inline": "def f(): ..." } });
    for (case, spec, answer, fits) in [
        ("a small input", &*target.spec, text(1), true),
        ("a filling input", &*target.spec, text(ordinary), false),
        (
            "a fanout that fits",
            &fanout(24_000, json!({})),
            text(1),
            true,
        ),
        (
            "a fanout too wide",
            &fanout(25_000, json!({})),
            text(1),
            false,
        ),
        (
            "exactly every fact",
            &whole(24_999, json!([])),
            text(1),
            true,
        ),
        (
            "one check too many",
            &whole(24_999, checks.clone()),
            text(1),
            false,
        ),
        ("items for every fact", &every, members(24_998), true),
        ("one item too many", &every, members(24_999), false),
        (
            "nested items that fit",
            &nested,
            json!([0, members(24_998)]),
            true,
        ),
        (
            "a nested item too many",
            &nested,
            json!([0, members(24_999)]),
            false,
        ),
        (
            "an item stored twice",
            &every,
            item(ordinary - headers - beside),
            true,
        ),
        (
            "an item only its frames keep out",
            &every,
            item(ordinary - headers),
            false,
        ),
        ("a field of every item", &read, titled(24_998, 0), true),
        ("a field of one too many", &read, titled(24_999, 0), false),
        ("a field one item lacks", &read, titled(24_998, 1), true),
        ("a field no item has", &read, titled(0, 24_999), true),
        (
            "checks of the items with a field",
            &judged,
            titled(4_998, 15_002),
            true,
        ),
        (
            "one check of an item too many",
            &judged,
            titled(4_999, 15_001),
            false,
        ),
        ("a diamond that fits", &diamond(8_326), members(0), true),
        ("a diamond too wide", &diamond(8_327), members(0), false),
        (
            "one that may be skipped",
            &fanout(25_000, when.clone()),
            text(1),
            true,
        ),
        ("a budget for every fact", &counted(24_999), text(1), true),
        ("a budget past every fact", &counted(25_000), text(1), false),
        (
            "a budget beside frozen items",
            &frozen(24_998),
            members(25_001),
            true,
        ),
        (
            "a budget past frozen items",
            &frozen(24_999),
            members(25_001),
            false,
        ),
        (
            "a long item beside its budget",
            &frozen(1),
            long(8 * 1024, 2),
            true,
        ),
        (
            "a long item frozen on any budget",
            &frozen(1),
            long(0, 2),
            false,
        ),
        (
            "bytes for a small budget",
            &frozen(500),
            long(2 << 20, 10_000),
            true,
        ),
        (
            "bytes a larger budget spends",
            &frozen(9_000),
            long(2 << 20, 10_000),
            false,
        ),
        (
            "items frozen after an Agent",
            &ordered(24_998),
            members(25_001),
            true,
        ),
        (
            "items frozen after an Agent past every fact",
            &ordered(24_999),
            members(25_001),
            false,
        ),
        (
            "a long item after an Agent",
            &ordered(1),
            long(8 * 1024, 2),
            true,
        ),
        (
            "a long item frozen after an Agent",
            &ordered(1),
            long(0, 2),
            false,
        ),
        (
            "items never frozen without an output",
            &reading(24_999, "steps.first.output"),
            members(25_001),
            true,
        ),
        (
            "items frozen beside a status",
            &reading(24_999, "steps.first.status"),
            members(25_001),
            false,
        ),
        (
            "items frozen beside a verdict",
            &single("steps.first.requirements.sound.outcome"),
            long(0, 2),
            false,
        ),
        (
            "items frozen beside a collection",
            &after(24_999, 30_000, collected),
            members(25_001),
            false,
        ),
        (
            "a fanout after one that may be skipped",
            &skippable,
            text(1),
            false,
        ),
        (
            "a fanout reading one that may never settle on an answer",
            &unsettled,
            text(1),
            true,
        ),
        (
            "a fanout reading an empty one that repeats",
            &vacant,
            members(0),
            false,
        ),
        (
            "no items frozen without an output",
            &reading(24_998, "steps.first.output"),
            members(0),
            true,
        ),
        (
            "no items frozen past every fact",
            &reading(24_999, "steps.first.output"),
            members(0),
            false,
        ),
        (
            "first iterations for every fact",
            &repeated(24_999),
            text(1),
            true,
        ),
        (
            "first iterations past every fact",
            &repeated(25_000),
            text(1),
            false,
        ),
        (
            "an index an empty output lacks",
            &until(0, "steps.first.output[0]", json!(0)),
            members(0),
            true,
        ),
        (
            "an empty output that never matches",
            &until(0, "steps.first.output", json!([0])),
            members(0),
            true,
        ),
        (
            "an empty output that matches",
            &until(0, "steps.first.output", json!([])),
            members(0),
            false,
        ),
        (
            "an empty status that never matches",
            &until(0, "steps.first.status", json!("failed")),
            members(0),
            true,
        ),
        (
            "an empty status that matches",
            &until(0, "steps.first.status", json!("succeeded")),
            members(0),
            false,
        ),
        (
            "an output that is not empty",
            &until(1, "steps.first.output", json!([])),
            text(1),
            true,
        ),
        (
            "an output only the run knows",
            &until(1, "steps.first.output[0]", json!(0)),
            text(1),
            true,
        ),
        (
            "a status only the run knows",
            &until(1, "steps.first.status", json!("succeeded")),
            text(1),
            true,
        ),
        (
            "a verdict there is none of",
            &verdict("impossible"),
            text(1),
            true,
        ),
        (
            "a verdict only the run knows",
            &verdict("passed"),
            text(1),
            true,
        ),
        (
            "no previous output to compare",
            &until(1, "iteration.previous", Value::Null),
            text(1),
            true,
        ),
        (
            "an input that never matches",
            &until(1, "inputs.answer", json!("y")),
            text(1),
            true,
        ),
        (
            "an input that matches",
            &until(1, "inputs.answer", json!("x")),
            text(1),
            false,
        ),
        (
            "an iteration past the last",
            &until(1, "iteration.index", json!(2)),
            text(1),
            true,
        ),
        (
            "the last iteration",
            &until(1, "iteration.index", json!(1)),
            text(1),
            false,
        ),
        (
            "a member past the last",
            &until(1, "item_index", json!(1)),
            text(1),
            true,
        ),
        (
            "the only member",
            &until(1, "item_index", json!(0)),
            text(1),
            false,
        ),
        (
            "one member of two",
            &across(json!({ "count": 2 }), "item_index", json!(0)),
            text(1),
            true,
        ),
        (
            "one item of two",
            &across(items.clone(), "item", json!(0)),
            json!([0, 1]),
            true,
        ),
        (
            "every item",
            &across(items.clone(), "item", json!(0)),
            members(2),
            false,
        ),
        (
            "a budget short of the iteration it waits for",
            &spending(1, index(1)),
            text(1),
            true,
        ),
        (
            "a budget for the iteration it waits for",
            &spending(2, index(1)),
            text(1),
            false,
        ),
        (
            "a budget for the first iteration it stops at",
            &spending(1, index(0)),
            text(1),
            false,
        ),
        (
            "a budget short of a retry",
            &spending(1, json!({ "retries": 1 })),
            text(1),
            true,
        ),
        (
            "a budget another Agent may spend",
            &contested(1),
            text(1),
            true,
        ),
        ("a budget for both Agents", &contested(2), text(1), false),
        (
            "second iterations on a budget for every fact",
            &twice(24_999, index(1)),
            text(1),
            true,
        ),
        (
            "second iterations on a budget past every fact",
            &twice(25_000, index(1)),
            text(1),
            false,
        ),
        (
            "second iterations that fit",
            &fanout(12_499, index(1)),
            text(1),
            true,
        ),
        (
            "second iterations past every fact",
            &fanout(12_500, index(1)),
            text(1),
            false,
        ),
        (
            "checks of second iterations that fit",
            &checked(6_249),
            text(1),
            true,
        ),
        (
            "checks of second iterations past every fact",
            &checked(6_250),
            text(1),
            false,
        ),
        (
            "every iteration of one that never stops",
            &fanout(12_500, ends("inputs.answer", json!("y"))),
            text(1),
            false,
        ),
        (
            "one iteration of one that cannot be read",
            &fanout(12_500, ends("inputs.answer", json!(0))),
            text(1),
            true,
        ),
        (
            "one iteration of one that may stop",
            &fanout(12_500, ends("iteration.output", json!(0))),
            text(1),
            true,
        ),
        (
            "a second iteration of every member but one",
            &fanout(12_500, first()),
            text(1),
            true,
        ),
        (
            "a second iteration of one member too many",
            &fanout(12_501, first()),
            text(1),
            false,
        ),
        (
            "a budget beside the member that stops at once",
            &twice(24_999, first()),
            text(1),
            true,
        ),
        (
            "a budget past the member that stops at once",
            &twice(25_000, first()),
            text(1),
            false,
        ),
        (
            "a second iteration of some items",
            &mixed,
            ones(2, 12_498),
            true,
        ),
        (
            "a second iteration of one item too many",
            &mixed,
            ones(1, 12_499),
            false,
        ),
        (
            "checks of the iterations of items with a field",
            &partly,
            titled(2_500, 7_500),
            true,
        ),
        (
            "one item too many with checked iterations",
            &partly,
            titled(2_501, 7_499),
            false,
        ),
        (
            "a budget for the items a check can read",
            &weighed(2, "item.title"),
            titled(1, 1),
            false,
        ),
        (
            "a budget short of the items a check can read",
            &weighed(1, "item.title"),
            titled(1, 1),
            true,
        ),
        (
            "a budget short of every item a check can read",
            &weighed(2, "item.title"),
            titled(2, 0),
            true,
        ),
        (
            "a budget beside a check of nothing",
            &weighed(1, "inputs.answer[2]"),
            titled(1, 1),
            false,
        ),
        ("costly checks", &costly(&code), text(1), false),
        (
            "costly checks a cheaper step may spare",
            &costly(&agent),
            text(1),
            true,
        ),
    ] {
        let valid = spec.validate();
        assert!(valid.is_ok(), "{case}: {valid:?}");
        let key = HistoryKey {
            tenant: DataTenantId::new_v7(),
            execution: ExecutionId::new_v7(),
            admission_at: DateTime::UNIX_EPOCH,
        };
        let capacity = engine.reserve_submission().expect("capacity is free");
        let submitted =
            engine.submit_history(|| Ok(capacity), key, &(), spec, &input(answer), "history");
        let staged = || engine.recording.history.staged.lock().expect("staged");
        assert_eq!(submitted.is_ok(), fits, "{case}: {submitted:?}");
        assert_eq!(staged().len(), usize::from(fits), "{case}");
        if let Err(refusal) = submitted {
            assert_eq!(refusal.code(), "WYRD_VERIFICATION_413_INPUT_TOO_LARGE");
        }
        staged().clear();
        assert_free(&engine, 2, 2, case);
    }
}

/// A submission is reserved whole or not at all, before anything is staged:
/// either full side refuses without keeping the other's slot, and a producer
/// that finds no work releases both.
///
/// # Panics
/// Panics when a refusal differs or leaves capacity held or input staged.
#[test]
fn a_refused_submission_holds_nothing() {
    let engine = hosted(MemoryResources::new(answer_is_one()));
    for (slots, owner, free) in [
        (&engine.queue.slots, "queue", (0, 2)),
        (&engine.recording.slots, "recording", (2, 0)),
    ] {
        let taken = Arc::clone(slots)
            .try_acquire_many_owned(SLOTS)
            .expect("the slots are free");
        let refusal = engine
            .reserve_submission()
            .err()
            .expect("the full side refuses");
        assert_eq!(refusal.code(), "WYRD_VERIFICATION_429_STAGING_FULL");
        assert!(refusal.to_string().contains(owner), "{refusal}");
        assert_free(&engine, free.0, free.1, owner);
        drop(taken);
    }

    let unused = engine.reserve_submission().expect("capacity is free");
    assert_free(&engine, 1, 1, "reserved");
    drop(unused);
    assert_free(&engine, 2, 2, "unused");
    assert!(
        engine
            .recording
            .history
            .staged
            .lock()
            .expect("staged")
            .is_empty()
    );
}
