//! One accelerator inference pass over multiple native gameplay worlds.
//!
//! The caller supplies the complete live v26 observation snapshots and a
//! real model backend. This orchestration never manufactures actions,
//! rewrites physics or takes ownership of a second game simulation.
//! World-local rewards, command completions and squad changes remain in
//! each Level's persistent tick-stamped notification outbox.

use bees_hivemind::session::{HiveMindSession, SquadLifetime};
use bees_sim::policy::Decision;
use bees_sim::policy_batch::PolicyBatchError;
use bees_sim::simulation::{Simulation, StepError, World};
use std::num::NonZeroUsize;
use std::time::Instant;

use crate::inference::{
    NativeInferenceError, NativeInferenceRunError, NativeLevelInferenceBatch,
    NativePolicyInference,
};
use crate::level_events::NativeLevelEventError;
use crate::level_rules::{
    NativeLevelCommandContext, NativeLevelRewardMetadata, NativeLevelRules,
    NativeLevelState, NativeLevelStepError,
};
use crate::squads::SquadRosterError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NativeBatchedStepCounts {
    pub worlds_stepped: usize,
    pub worlds_complete_or_failed: usize,
    /// Subset of skipped worlds with explicit EpisodeAborted delivery.
    pub worlds_aborted: usize,
    pub policy_agents_inferred: usize,
    /// Live worlds advanced without invoking a pointless observation
    /// builder because no policy controller is due on this physics tick.
    pub worlds_without_due_agents: usize,
    /// Actual source controller membership transitions, not sampled
    /// observations or inferred model rows.
    pub controller_bindings: u64,
    pub controller_rebindings: u64,
    pub controller_retirements: u64,
    /// Number of actual CPU workers used by this round's physical phase.
    /// Zero denotes the ordinary serial path or no live worlds.
    pub parallel_physics_workers: usize,
    /// One arena per active physics worker without a model-step queue lock.
    pub parallel_physics_direct_dispatch: bool,
    /// Sum of worker wall durations, including scheduling overhead. This
    /// deliberately differs from real elapsed wall time when workers overlap.
    pub parallel_physics_worker_nanos: u128,
    /// Shared Stage squad IDs cannot be allocated in arbitrary worker order
    /// without changing observable lifetime identity across replay runs.
    pub serialized_for_stage_ids: bool,
    /// Number of actual arena ticks on the source-ordered lane.
    pub serialized_stage_arenas: usize,
    /// False when Simulation timing sampling is disabled or this call
    /// was not selected. The three durations are then exactly zero.
    pub phase_timing_sampled: bool,
    /// Sampled host wall time across each world's observation
    /// assembly, roster checks and snapshot validation.
    pub observation_build_nanos: u128,
    /// Sampled full inference boundary including model and action checks.
    /// For asynchronous accelerators this measures synchronization only
    /// when the backend waits for completion.
    pub inference_and_validation_nanos: u128,
    /// Sampled host wall time to dispatch actions and advance worlds.
    /// Shared Simulation already measures sampled individual world steps.
    pub world_dispatch_and_step_nanos: u128,
}

#[derive(Debug)]
pub enum NativeBatchedStepError<SourceError, BackendError> {
    MissingWorld { index: usize },
    WorldSelectionCount { expected: usize, actual: usize },
    Source { index: usize, error: SourceError },
    IncompleteObservations {
        index: usize, expected: usize, actual: usize,
    },
    WrongObservationWorld { index: usize },
    UnexpectedDecisionAgent { index: usize, agent: u64 },
    Inference(NativeInferenceRunError<BackendError>),
    Dispatch { index: usize, error: NativeInferenceError },
    /// Earlier indexed worlds may already have stepped. The caller
    /// must not replay their decisions or mix the partial window with
    /// successful complete PPO training batches.
    Step {
        index: usize,
        worlds_stepped: usize,
        error: StepError<NativeLevelStepError>,
    },
    /// A parallel model batch may step worlds after the first failing
    /// index. The whole policy batch must be discarded, not assumed to
    /// have a successful contiguous prefix.
    ParallelStep {
        worlds_stepped: usize,
        failures: Vec<(usize, StepError<NativeLevelStepError>)>,
    },
    ParallelPlan(&'static str),
    BatchLifecycle(NativeInferenceError),
}

/// Synchronous GPU/CPU model batching across all current worlds.
///
/// `build_observations` is a source-authored Level adapter. It must
/// enumerate the participating policy controllers and call
/// `batch.push_agent(world, id, &snapshot, frame)` with genuine live
/// observation data. Missing observations and unsupported actions
/// remain host errors; no all-zero fallback is supplied.
///
/// The observation callback receives the authoritative Simulation world
/// index, so per-world perception scratch can be accessed in O(1) without
/// another world-ID lookup. The same index is used for dispatch.
/// Model outputs are validated for the WHOLE batch before any world
/// mutates. Each world then advances exactly once via NativeLevelRules.
/// Level notifications are kept in its persistent outbox, so repeated
/// calls cannot silently overwrite earlier rewards even if the host
/// flushes them only at the end of a rollout window.
/// Preserve the serial gameplay/client path and its first-failure
/// semantics while sharing every model/observation preflight with the
/// optional multi-core physics dispatcher.
pub fn step_batched_levels<M, A, B, F, SourceError>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    batch: &mut NativeLevelInferenceBatch,
    backend: &mut B,
    build_observations: &mut F,
    decisions: &mut Vec<Decision>,
) -> Result<NativeBatchedStepCounts,
    NativeBatchedStepError<SourceError, B::Error>>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
    B: NativePolicyInference,
    F: FnMut(
        usize, &World<NativeLevelState<M, A>>, &mut NativeLevelInferenceBatch,
    ) -> Result<(), SourceError>,
{
    step_batched_levels_selected(simulation, batch, backend, build_observations,
        decisions, None)
}

/// Advance only selected worlds while preserving shared inference and the
/// ordinary per-world identity/decision validation. Unselected worlds do not
/// consume policy rows or physical ticks.
pub fn step_batched_levels_selected<M, A, B, F, SourceError>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    batch: &mut NativeLevelInferenceBatch,
    backend: &mut B,
    build_observations: &mut F,
    decisions: &mut Vec<Decision>,
    selected: Option<&[bool]>,
) -> Result<NativeBatchedStepCounts,
    NativeBatchedStepError<SourceError, B::Error>>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
    B: NativePolicyInference,
    F: FnMut(usize, &World<NativeLevelState<M, A>>, &mut NativeLevelInferenceBatch)
        -> Result<(), SourceError>,
{
    step_batched_levels_with_dispatch(
        simulation, batch, backend, build_observations, decisions,
        selected,
        |simulation, batch, decisions, counts| {
            for index in 0..simulation.world_count() {
                if selected.is_some_and(|selected| !selected.get(index).copied().unwrap_or(false)) {
                    continue;
                }
                let world = simulation.world(index)
                    .ok_or(NativeBatchedStepError::MissingWorld { index })?;
                if world.is_failed() || world.state.events.completed() ||
                    world.state.events.was_aborted() {
                    continue;
                }
                batch.decisions_for_world(world, decisions)
                    .map_err(|error|
                        NativeBatchedStepError::Dispatch { index, error }
                    )?;
                simulation.step_world(index, decisions).map_err(|error|
                    NativeBatchedStepError::Step {
                        index, worlds_stepped: counts.worlds_stepped, error,
                    }
                )?;
                counts.worlds_stepped += 1;
            }
            Ok(())
        },
    )
}

/// Optional multi-core physical execution AFTER the same complete model
/// inference and action validation. Only world-owned gameplay runs on CPU
/// workers; policy calls and notification/credit delivery are unchanged.
/// The output vector is retained across frames to avoid hot-path allocation.
pub fn step_batched_levels_parallel<M, A, B, F, SourceError>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    batch: &mut NativeLevelInferenceBatch,
    backend: &mut B,
    build_observations: &mut F,
    decisions: &mut Vec<Decision>,
    per_world_actions: &mut Vec<Vec<Decision>>,
    active_worlds: &mut Vec<bool>,
    serialized_worlds: &mut Vec<usize>,
    workers: NonZeroUsize,
) -> Result<NativeBatchedStepCounts,
    NativeBatchedStepError<SourceError, B::Error>>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext + Send,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError> + Send,
    B: NativePolicyInference,
    F: FnMut(
        usize, &World<NativeLevelState<M, A>>, &mut NativeLevelInferenceBatch,
    ) -> Result<(), SourceError>,
{
    step_batched_levels_parallel_selected(simulation, batch, backend,
        build_observations, decisions, per_world_actions, active_worlds,
        serialized_worlds,
        workers, None)
}

pub fn step_batched_levels_parallel_selected<M, A, B, F, SourceError>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    batch: &mut NativeLevelInferenceBatch,
    backend: &mut B,
    build_observations: &mut F,
    decisions: &mut Vec<Decision>,
    per_world_actions: &mut Vec<Vec<Decision>>,
    active_worlds: &mut Vec<bool>,
    serialized_worlds: &mut Vec<usize>,
    workers: NonZeroUsize,
    selected: Option<&[bool]>,
) -> Result<NativeBatchedStepCounts,
    NativeBatchedStepError<SourceError, B::Error>>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext + Send,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError> + Send,
    B: NativePolicyInference,
    F: FnMut(usize, &World<NativeLevelState<M, A>>, &mut NativeLevelInferenceBatch)
        -> Result<(), SourceError>,
{
    step_batched_levels_with_dispatch(
        simulation, batch, backend, build_observations, decisions,
        selected,
        |simulation, batch, _decisions, counts| {
            per_world_actions.resize_with(simulation.world_count(), Vec::new);
            per_world_actions.truncate(simulation.world_count());
            active_worlds.resize(simulation.world_count(), false);
            active_worlds.truncate(simulation.world_count());
            active_worlds.fill(false);
            // Prepare ALL world actions and prove their current identity
            // before *any* physical world advances.
            for index in 0..simulation.world_count() {
                if selected.is_some_and(|selected| !selected.get(index).copied().unwrap_or(false)) {
                    continue;
                }
                let world = simulation.world(index)
                    .ok_or(NativeBatchedStepError::MissingWorld { index })?;
                if world.is_failed() || world.state.events.completed() ||
                    world.state.events.was_aborted() {
                    continue;
                }
                let output = &mut per_world_actions[index];
                batch.decisions_for_world(world, output)
                    .map_err(|error|
                        NativeBatchedStepError::Dispatch { index, error }
                    )?;
                active_worlds[index] = true;
            }
            // A live Scout can spawn a Beacon and claim a globally
            // ordered Stage SquadLifetime this fixed tick. Only worlds
            // containing a living Scout need to run in source order:
            // unrelated arenas can still exploit CPU parallelism without
            // changing the allocator's deterministic request sequence.
            serialized_worlds.clear();
            for index in 0..simulation.world_count() {
                if !active_worlds[index] { continue; }
                let world = simulation.world(index)
                    .expect("validated current native world index");
                // The fixed-step clock is authoritative for the next
                // Scout cooldown or Queen wave advance. Only arenas
                // capable of creating Stage-owned minion IDs *this tick*
                // need the source-ordered lane; others stay parallel.
                let dt = simulation.world_fixed_step_seconds(index)
                    .expect("registered native world has an authored step");
                if world.state.combat.may_spawn_scout_beacon_during(dt) ||
                    world.state.combat.may_spawn_queen_minion_during(dt) {
                    serialized_worlds.push(index);
                }
            }
            counts.serialized_for_stage_ids =
                !serialized_worlds.is_empty() && workers.get() > 1;
            let report = simulation.step_selected_worlds_partitioned_summary(
                per_world_actions, active_worlds, workers, serialized_worlds,
            ).map_err(NativeBatchedStepError::ParallelPlan)?;
            counts.worlds_stepped = report.worlds_stepped;
            counts.serialized_stage_arenas = report.serialized_arenas;
            counts.parallel_physics_workers = report.parallel_workers;
            counts.parallel_physics_direct_dispatch = report.direct_dispatch;
            counts.parallel_physics_worker_nanos =
                report.worker_wall_elapsed.as_nanos();
            if !report.failed_worlds.is_empty() {
                return Err(NativeBatchedStepError::ParallelStep {
                    worlds_stepped: report.worlds_stepped,
                    failures: report.failed_worlds,
                });
            }
            Ok(())
        },
    )
}

fn step_batched_levels_with_dispatch<M, A, B, F, SourceError, D>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    batch: &mut NativeLevelInferenceBatch,
    backend: &mut B,
    build_observations: &mut F,
    decisions: &mut Vec<Decision>,
    selected: Option<&[bool]>,
    dispatch: D,
) -> Result<NativeBatchedStepCounts,
    NativeBatchedStepError<SourceError, B::Error>>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
    B: NativePolicyInference,
    F: FnMut(
        usize, &World<NativeLevelState<M, A>>, &mut NativeLevelInferenceBatch,
    ) -> Result<(), SourceError>,
    D: FnOnce(
        &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
        &NativeLevelInferenceBatch,
        &mut Vec<Decision>,
        &mut NativeBatchedStepCounts,
    ) -> Result<(), NativeBatchedStepError<SourceError, B::Error>>,
{
    if let Some(selected) = selected {
        if selected.len() != simulation.world_count() {
            return Err(NativeBatchedStepError::WorldSelectionCount {
                expected: simulation.world_count(),
                actual: selected.len(),
            });
        }
    }
    let sample_phases =
        batch.sample_rollout_phase_timing(simulation.timing_sample_period());
    batch.begin_batch_for_worlds(
        (0..simulation.world_count()).map(|index| {
            simulation.world(index)
                .expect("registered world index remains valid during batch setup")
                .id
        }),
    ).map_err(NativeBatchedStepError::BatchLifecycle)?;
    let mut counts = NativeBatchedStepCounts {
        phase_timing_sampled: sample_phases,
        ..NativeBatchedStepCounts::default()
    };
    let observations_started = sample_phases.then(Instant::now);
    for index in 0..simulation.world_count() {
        if selected.is_some_and(|selected| !selected.get(index).copied().unwrap_or(false)) {
            continue;
        }
        {
            let world = simulation.world_mut(index)
                .ok_or(NativeBatchedStepError::MissingWorld { index })?;
            if !world.is_failed() && !world.state.events.is_failed() &&
                !world.state.events.completed() {
                let tick = world.tick();
                let state = &mut world.state;
                let before = state.decisions.measurements();
                state.decisions.synchronize(&state.combat, tick);
                let after = state.decisions.measurements();
                counts.controller_bindings +=
                    after.controller_bindings - before.controller_bindings;
                counts.controller_rebindings +=
                    after.controller_rebindings - before.controller_rebindings;
                counts.controller_retirements +=
                    after.controller_retirements - before.controller_retirements;
            }
        }
        let world = simulation.world(index)
            .ok_or(NativeBatchedStepError::MissingWorld { index })?;
        if world.is_failed() || world.state.events.completed() ||
            world.state.events.was_aborted() {
            counts.worlds_complete_or_failed += 1;
            counts.worlds_aborted +=
                usize::from(world.state.events.was_aborted());
            continue;
        }
        if world.state.events.is_failed() {
            return Err(NativeBatchedStepError::Dispatch {
                index, error: NativeInferenceError::WorldUnavailable,
            });
        }
        let next_tick = world.tick().checked_add(1)
            .ok_or(NativeBatchedStepError::Dispatch {
                index, error: NativeInferenceError::WorldUnavailable,
            })?;
        let expected = world.state.decisions.due_count(next_tick);
        let start = batch.keys().len();
        if expected == 0 {
            // The Level still advances physics, rewards and command timers
            // below; only policy perception has no consumer on this tick.
            counts.worlds_without_due_agents += 1;
        } else {
            let capacity = start.checked_add(expected).ok_or(
                NativeBatchedStepError::Dispatch {
                    index,
                    error: NativeInferenceError::Batch(
                        PolicyBatchError::CapacityOverflow,
                    ),
                },
            )?;
            batch.reserve_agents(capacity).map_err(|error|
                NativeBatchedStepError::Dispatch { index, error }
            )?;
            batch.reserve_world_rows(world.id, expected).map_err(|error|
                NativeBatchedStepError::Dispatch { index, error }
            )?;
            build_observations(index, world, batch).map_err(|error|
                NativeBatchedStepError::Source { index, error }
            )?;
        }
        let added = &batch.keys()[start..];
        if added.len() != expected {
            return Err(NativeBatchedStepError::IncompleteObservations {
                index, expected, actual: added.len(),
            });
        }
        if (start..batch.keys().len()).any(|row|
            !batch.is_row_current_for(world, row)
        ) {
            return Err(NativeBatchedStepError::WrongObservationWorld { index });
        }
        for key in added {
            let Ok(agent_id) = i64::try_from(key.agent) else {
                return Err(NativeBatchedStepError::UnexpectedDecisionAgent {
                    index, agent: key.agent,
                });
            };
            if !world.state.decisions.is_due(agent_id, next_tick) {
                return Err(NativeBatchedStepError::UnexpectedDecisionAgent {
                    index, agent: key.agent,
                });
            }
        }
        // Every pushed agent is checked against the real world's
        // action mask by push_agent(), which rejects unregistered
        // agents and duplicate keys. Equal counts therefore establish
        // a complete one-to-one roster for this world.
    }
    counts.policy_agents_inferred = batch.keys().len();
    if let Some(started) = observations_started {
        counts.observation_build_nanos = started.elapsed().as_nanos();
    }
    let inference_started = sample_phases.then(Instant::now);
    if batch.keys().is_empty() {
        batch.finalize().map_err(|err|
            NativeBatchedStepError::Inference(
                NativeInferenceRunError::Boundary(err),
            )
        )?;
    } else {
        let sample_model = batch.sample_model_timing(simulation.timing_sample_period());
        batch.infer_with_timing(backend, sample_model)
            .map_err(NativeBatchedStepError::Inference)?;
    }
    if let Some(started) = inference_started {
        counts.inference_and_validation_nanos = started.elapsed().as_nanos();
    }
    let dispatch_started = sample_phases.then(Instant::now);
    dispatch(simulation, batch, decisions, &mut counts)?;
    if let Some(started) = dispatch_started {
        counts.world_dispatch_and_step_nanos = started.elapsed().as_nanos();
    }
    Ok(counts)
}

#[derive(Debug)]
pub enum NativeFailedLevelAbortError {
    MissingWorld { index: usize },
    NotFailed { index: usize },
    AlreadyComplete { index: usize },
    Events(NativeLevelEventError),
}

/// Explicitly convert an irrecoverable native episode's remaining HiveMind
/// command selections into discard obligations. No gameplay callbacks or
/// reward credit may run after a failed step. The caller must persist and
/// acknowledge the emitted notifications and flush surviving lifetimes to
/// its shared HiveMindSession before calling reset_level_after_delivery.
pub fn abort_failed_level<M, A>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    index: usize,
) -> Result<usize, NativeFailedLevelAbortError>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
{
    let world = simulation.world_mut(index)
        .ok_or(NativeFailedLevelAbortError::MissingWorld { index })?;
    if !world.is_failed() && !world.state.events.is_failed() {
        return Err(NativeFailedLevelAbortError::NotFailed { index });
    }
    if world.state.events.terminal_was_published() {
        return Err(NativeFailedLevelAbortError::AlreadyComplete { index });
    }
    world.state.events.drain_failed_level_reservations()
        .map_err(NativeFailedLevelAbortError::Events)
}

#[derive(Debug)]
pub enum NativeLevelCancelError {
    MissingWorld { index: usize },
    AlreadyComplete { index: usize },
    Events(NativeLevelEventError),
}

/// Stop a live or already-failed native Level without manufacturing an
/// episode result. Every living HiveMind squad lifetime is queued for
/// shared-session retirement, including squads with no active command.
/// Aborted command reservations become durable discard obligations.
pub fn cancel_level<M, A>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    index: usize,
) -> Result<usize, NativeLevelCancelError>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
{
    let world = simulation.world_mut(index)
        .ok_or(NativeLevelCancelError::MissingWorld { index })?;
    if world.state.events.terminal_was_published() {
        return Err(NativeLevelCancelError::AlreadyComplete { index });
    }
    world.state.events.cancel_live_level()
        .map_err(NativeLevelCancelError::Events)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeLevelResetError {
    MissingWorld { index: usize },
    WorldReset { index: usize, reason: &'static str },
    PendingNotifications { count: usize },
    PendingSessionRetirements { count: usize },
    /// A failed episode must still explicitly settle any live commands;
    /// replacing the world would silently lose their OutcomeIds.
    ActiveCommands { count: usize },
    /// A started episode needs a successfully published terminal result
    /// or a deliberate abort. This holds even when every squad died.
    UnresolvedEpisodeLifecycle,
}

/// A successful or failed episode must not be discarded while group
/// rewards, command completions or shared-session retirement instructions
/// remain unacknowledged. Callers explicitly deliver/acknowledge the
/// pending notifications and apply HiveMindSession retirements first.
/// World::reset_episode then increments the revision, invalidating late
/// inference results for this reused WorldId.
pub fn reset_level_after_delivery<M, A>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    index: usize,
    seed: u64,
    replacement: NativeLevelState<M, A>,
) -> Result<(), NativeLevelResetError>
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
{
    let world = simulation.world(index)
        .ok_or(NativeLevelResetError::MissingWorld { index })?;
    let remaining = world.state.events.pending_notifications().len();
    if remaining > 0 {
        return Err(NativeLevelResetError::PendingNotifications {
            count: remaining,
        });
    }
    let retirements =
        world.state.events.pending_session_retirements().len();
    if retirements > 0 {
        return Err(NativeLevelResetError::PendingSessionRetirements {
            count: retirements,
        });
    }
    let active = world.state.events.active_command_count();
    if active > 0 {
        return Err(NativeLevelResetError::ActiveCommands {
            count: active,
        });
    }
    if world.state.events.has_unresolved_episode_lifecycle() {
        return Err(NativeLevelResetError::UnresolvedEpisodeLifecycle);
    }
    // Indices are validated above, and this call preserves the
    // Simulation's existing episode-reset and measurement semantics.
    simulation.reset_world(index, seed, replacement)
        .map_err(|reason| NativeLevelResetError::WorldReset { index, reason })
}

/// The network connection owns exactly one HiveMindSession shared by
/// many Levels. Apply all pending retirement instructions between
/// rollout windows, before handling delayed strategy responses.
/// No RPCs or OutcomeId settlements are performed here.
pub fn flush_all_squad_retirements<M, A>(
    simulation: &mut Simulation<NativeLevelState<M, A>, NativeLevelRules>,
    connection: &mut HiveMindSession,
) -> usize
where
    M: NativeLevelRewardMetadata + NativeLevelCommandContext,
    A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
{
    let mut total = 0;
    for index in 0..simulation.world_count() {
        if let Some(world) = simulation.world_mut(index) {
            total += world.state.events
                .flush_retirements_to_connection(connection);
        }
    }
    total
}
