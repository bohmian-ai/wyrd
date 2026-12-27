//! What a queued execution already recorded, and recording what it does next.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use serde_json::Value;
use wyrd_runtime::resources::ByteCharge;
use wyrd_spec::card::verifier::{Action, Check, VerifierSpec};
use wyrd_spec::verification::TaskId;
use wyrd_spec::verification::execution::{InputWait, InvocationSettlement, Producer, Speculation};
use wyrd_spec::verification::state::{ApprovalOccurrence, ControlRecord, ExecutionState};

use super::attempts::own;
use super::scope::StepDone;
use super::{Instance, VerificationGraph};
use crate::block::Retained;
use crate::calls::ToolCallsOwner;
use crate::checkpoints::{Checkpoints, Growth};
use crate::error::EngineError;

/// One queued execution's invocation record and what it already holds.
pub(super) struct Checkpointed<C> {
    /// Where attempts, settlements, and decisions commit.
    store: Arc<C>,
    /// Every settled invocation by block and instance.
    settled: HashMap<(TaskId, Instance), InvocationSettlement>,
    /// The highest attempt already recorded per block and instance, settled
    /// or not; a released refusal spends none.
    pub(super) attempts: HashMap<(TaskId, Instance), u32>,
    /// Tool requests unsettled attempts already spent per block and
    /// instance, as last persisted.
    tool_calls_spent: HashMap<(TaskId, Instance), u32>,
    /// Every recorded scheduling decision.
    controls: Vec<ControlRecord>,
}

/// The block and instance `producer` is an attempt of.
pub(super) fn instance_key(producer: &Producer) -> (TaskId, Instance) {
    (
        producer.step_id.clone(),
        (producer.item_index, producer.iteration_index),
    )
}

/// The attempt `attempt` of `task`'s invocation `instance`.
pub(super) fn producer(
    task: &TaskId,
    (item_index, iteration_index): Instance,
    attempt: u32,
) -> Producer {
    Producer {
        step_id: task.clone(),
        item_index,
        iteration_index,
        attempt,
    }
}

impl VerificationGraph {
    /// Hold `memory` for what [`Self::with_checkpoints`] copies next: twice
    /// what it restores, once for the run and once for its outcome, which
    /// keeps that half.
    #[must_use]
    pub fn with_restored_memory(mut self, memory: Option<ByteCharge>) -> Self {
        self.restored = memory.map(Arc::new);
        self
    }

    /// Record every block invocation of this queued execution in `store`,
    /// which already holds `state`: its invocation attempts and scheduling
    /// decisions. A settled invocation is restored instead of running again,
    /// an unsettled attempt counts as spent and its invocation resumes from
    /// its recorded tool spend, and a recorded decision is reproduced
    /// instead of made again.
    #[must_use]
    pub fn with_checkpoints<C: Checkpoints>(
        self,
        store: Arc<C>,
        state: &ExecutionState,
    ) -> VerificationGraph<C> {
        let mut checkpointed = Checkpointed {
            store,
            settled: HashMap::new(),
            attempts: HashMap::new(),
            tool_calls_spent: HashMap::new(),
            controls: state.controls.clone(),
        };
        for record in &state.invocations {
            let producer = &record.producer;
            let key = (
                producer.step_id.clone(),
                (producer.item_index, producer.iteration_index),
            );
            if !record.released {
                let seen = checkpointed.attempts.entry(key.clone()).or_default();
                *seen = (*seen).max(producer.attempt);
            }
            if let Some(settlement) = &record.settlement {
                checkpointed.settled.insert(key, settlement.clone());
                continue;
            }
            let spent = checkpointed.tool_calls_spent.entry(key).or_default();
            *spent = (*spent).max(record.tool_calls_spent);
        }
        VerificationGraph {
            actions: self.actions,
            checks: self.checks,
            traces: self.traces,
            drift: self.drift,
            permits: self.permits,
            evidence: self.evidence,
            clock: self.clock,
            defer_unlanded: self.defer_unlanded,
            reads: self.reads,
            attached: self.attached,
            checkpoints: Some(Arc::new(checkpointed)),
            restored: self.restored,
            budget: self.budget,
            run_permits: self.run_permits,
            decisions: self.decisions,
            begun: self.begun,
            host_work: self.host_work,
        }
    }
}

impl<C: Checkpoints> VerificationGraph<C> {
    /// The restored settlement of `task`'s `instance`, when an earlier
    /// attempt of this execution committed one.
    pub(super) fn restored(
        &self,
        task: &TaskId,
        instance: Instance,
    ) -> Option<&InvocationSettlement> {
        self.checkpoints
            .as_ref()?
            .settled
            .get(&(task.clone(), instance))
    }

    /// The restored action settlement of `step`'s `instance`.
    pub(super) fn restored_action(&self, step: &TaskId, instance: Instance) -> Option<StepDone> {
        match self.restored(step, instance)? {
            InvocationSettlement::Action { result, sources } => {
                Some(own((**result).clone(), sources.clone(), instance, None))
            }
            InvocationSettlement::Requirement { .. } => None,
        }
    }

    /// The tool-call allowance of `task`'s `instance`, resumed from what
    /// earlier runs of this execution recorded spending, leaving its host
    /// work to this run's [`HostWork`] if it is dropped unsettled.
    pub(super) fn resumed_tool_calls(
        &self,
        task: &TaskId,
        instance: Instance,
    ) -> ToolCallsOwner<C::Room> {
        let owner = ToolCallsOwner::resumed(
            self.checkpoints
                .as_ref()
                .and_then(|checkpointed| {
                    checkpointed
                        .tool_calls_spent
                        .get(&(task.clone(), instance))
                        .copied()
                })
                .unwrap_or(0),
        );
        owner.adopted_by(&self.host_work)
    }

    /// Record `tool_calls`' spend under the begun attempt `producer` as
    /// each request spends, when this run is checkpointed.
    // ponytail: the count persists in background without a wait per call,
    // so an interruption may re-spend the few requests not yet persisted;
    // await each write if that bound must be exact.
    pub(super) fn record_spend(&self, tool_calls: &ToolCallsOwner<C::Room>, producer: &Producer) {
        if let Some(checkpointed) = &self.checkpoints {
            let store = Arc::clone(&checkpointed.store);
            let producer = producer.clone();
            tool_calls.record_with(Arc::new(move |spent| store.spent(&producer, spent)));
        }
    }

    /// Attempts of `task`'s `instance` already recorded by earlier runs of
    /// this execution.
    pub(super) fn recorded(&self, task: &TaskId, instance: Instance) -> u32 {
        self.checkpoints
            .as_ref()
            .and_then(|checkpointed| {
                checkpointed
                    .attempts
                    .get(&(task.clone(), instance))
                    .copied()
            })
            .unwrap_or(0)
    }

    /// The frozen fanout items of `step`, when an earlier run recorded them.
    pub(super) fn frozen(&self, step: &TaskId) -> Option<&Vec<Value>> {
        self.checkpoints
            .as_ref()?
            .controls
            .iter()
            .find_map(|control| match control {
                ControlRecord::Items {
                    step: frozen,
                    items,
                } if frozen == step => Some(items),
                _ => None,
            })
    }

    /// The recorded disposition of speculative `step`, when an earlier run
    /// decided it.
    pub(super) fn disposition(&self, step: &TaskId) -> Option<(Speculation, String)> {
        self.checkpoints
            .as_ref()?
            .controls
            .iter()
            .find_map(|control| match control {
                ControlRecord::Disposition {
                    step: decided,
                    speculation,
                    reason,
                } if decided == step => Some((*speculation, reason.clone())),
                _ => None,
            })
    }

    /// Agent action and check attempts earlier runs of this execution
    /// recorded, which the run's budget has already spent.
    pub(super) fn agent_attempts(&self, spec: &VerifierSpec) -> u32 {
        let Some(checkpointed) = &self.checkpoints else {
            return 0;
        };
        let agents: BTreeSet<&TaskId> = spec
            .steps
            .iter()
            .filter(|step| matches!(step.action, Action::Agent(_)))
            .map(|step| &step.id)
            .chain(
                spec.steps
                    .iter()
                    .flat_map(|step| &step.requirements)
                    .chain(&spec.requirements)
                    .filter(|requirement| matches!(requirement.check, Check::Agent(_)))
                    .map(|requirement| &requirement.id),
            )
            .collect();
        checkpointed
            .attempts
            .iter()
            .filter(|((task, _), _)| agents.contains(task))
            .map(|(_, attempts)| *attempts)
            .sum()
    }

    /// Wait for room to record `growth`, which is built, and so measured or
    /// copied, only for a store with limits; any other has none to keep.
    ///
    /// # Errors
    /// Returns the store's refusal.
    pub(super) async fn room<'a>(
        &self,
        growth: impl FnOnce() -> Growth<'a>,
    ) -> Result<Option<C::Room>, EngineError> {
        match &self.checkpoints {
            Some(checkpointed) if C::LIMITED => checkpointed.store.admit(growth()).await.map(Some),
            _ => Ok(None),
        }
    }

    /// Keep room in `tool_calls` for the `growth` of its next attempt, which
    /// then spends only the tool requests it has room for. The last attempt's
    /// is given back first, so an invocation never waits for its own.
    ///
    /// # Errors
    /// Returns the store's refusal.
    pub(super) async fn keep<'a>(
        &self,
        tool_calls: &mut ToolCallsOwner<C::Room>,
        growth: impl FnOnce(&ToolCallsOwner<C::Room>) -> Growth<'a>,
    ) -> Result<(), EngineError> {
        tool_calls.release();
        let mut requests = 0;
        let room = self
            .room(|| {
                let growth = growth(tool_calls);
                requests = growth.tool_calls();
                growth
            })
            .await?;
        if let Some(room) = room {
            tool_calls.hold(room, requests);
        }
        Ok(())
    }

    /// Tell a store with limits what the outcome will hold beyond the
    /// declared inputs: everything so far, before any block runs, or what the
    /// attempt `producer` added, once it returned.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when it is more than there was
    /// room for.
    pub(super) fn consumed(&self, producer: Option<&Producer>) -> Result<(), EngineError> {
        let Some(checkpointed) = self.checkpoints.as_ref().filter(|_| C::LIMITED) else {
            return Ok(());
        };
        let read = self.evidence.as_ref().map(|reader| match producer {
            Some(producer) => reader.consumed_by(producer),
            None => reader.consumed(),
        });
        let mut evidence = read.unwrap_or_default();
        if producer.is_none() {
            let attached = self.attached.iter().flat_map(|(_, files)| files);
            evidence.extend(attached.map(|(_, slot, file)| (slot.clone(), file.clone())));
        }
        checkpointed
            .store
            .evidence(producer, &evidence)
            .map_err(EngineError::Checkpoint)
    }

    /// Record that the attempt `producer` starts, before it is dispatched.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when the record cannot commit.
    pub(super) fn begin(&self, producer: &Producer) -> Result<(), EngineError> {
        match &self.checkpoints {
            Some(checkpointed) => checkpointed
                .store
                .begin(producer)
                .map_err(EngineError::Checkpoint),
            None => Ok(()),
        }
    }

    /// Forget the unsettled attempt `producer`, refused process capacity or
    /// its definition after its host work settled, recording the
    /// `tool_calls_spent` its invocation had spent; the store keeps an
    /// attempt that already retained work.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when the record cannot commit.
    pub(super) fn forget(
        &self,
        producer: &Producer,
        tool_calls_spent: u32,
    ) -> Result<(), EngineError> {
        match &self.checkpoints {
            Some(checkpointed) => checkpointed
                .store
                .forget(producer, tool_calls_spent)
                .map_err(EngineError::Checkpoint),
            None => Ok(()),
        }
    }

    /// Commit `settled` as the settlement of the attempt `producer`, before
    /// anything reads it.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when the settlement cannot commit.
    pub(super) fn commit(
        &self,
        producer: &Producer,
        settled: Retained<InvocationSettlement>,
    ) -> Result<(), EngineError> {
        match &self.checkpoints {
            Some(checkpointed) => checkpointed
                .store
                .settle(producer, settled)
                .map_err(EngineError::Checkpoint),
            None => Ok(()),
        }
    }

    /// Record the scheduling decision `control`, before anything depends on
    /// it, once there is room for it.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when the decision cannot commit,
    /// and [`Self::room`]'s refusal.
    pub(super) async fn control(&self, control: &ControlRecord) -> Result<(), EngineError> {
        let Some(checkpointed) = &self.checkpoints else {
            return Ok(());
        };
        let _room = self.room(|| Growth::Control(control)).await?;
        checkpointed
            .store
            .control(control)
            .map_err(EngineError::Checkpoint)
    }

    /// Record `waits`, the complete snapshot of tasks held for deferred
    /// inputs, so a queued host reports them while independent work runs.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when the host cannot record it.
    pub(super) fn waits(&self, waits: &[InputWait]) -> Result<(), EngineError> {
        match &self.checkpoints {
            Some(checkpointed) => checkpointed
                .store
                .waits(waits)
                .map_err(EngineError::Checkpoint),
            None => Ok(()),
        }
    }

    /// Record that the approval `occurrences` were reached, once there is
    /// room for them, so a queued host offers them for a decision while
    /// independent work continues.
    ///
    /// # Errors
    /// Returns [`EngineError::Checkpoint`] when the host cannot record one,
    /// and [`Self::room`]'s refusal.
    pub(super) async fn reached(
        &self,
        occurrences: &[ApprovalOccurrence],
    ) -> Result<(), EngineError> {
        let Some(checkpointed) = &self.checkpoints else {
            return Ok(());
        };
        let _room = self.room(|| Growth::Approvals(occurrences)).await?;
        for occurrence in occurrences {
            checkpointed
                .store
                .reached(occurrence)
                .map_err(EngineError::Checkpoint)?;
        }
        Ok(())
    }
}
