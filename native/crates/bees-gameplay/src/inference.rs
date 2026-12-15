//! One v26 observation/action-batch bridge for native Levels.
//!
//! Source values are supplied by PolicyPerceptionSnapshot (the same
//! authoritative Unity-ported writer). This bridge binds action masks to
//! the *live* CombatWorld and inference keys to WorldId, episode revision
//! and completed tick, so a GPU batch cannot silently apply stale actions.
//! The model backend is external; no guessed action or network here.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::time::Instant;

use bees_sim::combat_world::CombatWorldError;
use bees_sim::combat_perception_bridge::{
    live_ship_counts, observed_current_speed,
};
use bees_sim::full_perception::{
    NativePerceptionWriter, PerceptionWork, PolicyPerceptionSnapshot,
};
use bees_sim::policy::{CONTINUOUS_ACTIONS, DISCRETE_BRANCHES, Decision};
use bees_sim::policy_batch::{
    PocaActivityBatchError, PolicyActionMask, PolicyAgentKey, PolicyBatch,
    PolicyBatchError, PolicyBatchFootprint,
};
use bees_sim::ppo_activity::PolicyDimensionActivity;
use bees_sim::simulation::{World, WorldId};

use crate::level_rules::NativeLevelState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeInferenceError {
    InvalidBehaviorStatistics,
    InvalidAgent,
    RepeatedGroupAgent { world: WorldId, agent: u64 },
    UnregisteredGroupAgent { world: WorldId, agent: u64 },
    SnapshotIdentityMismatch,
    SnapshotStateMismatch(&'static str),
    UnmatchedTeamRoute,
    WorldUnavailable,
    AlreadyFinalized,
    NotFinalized,
    FailedBatch,
    Combat(CombatWorldError),
    Batch(PolicyBatchError),
    StaleAction(PolicyAgentKey),
}

impl From<CombatWorldError> for NativeInferenceError {
    fn from(value: CombatWorldError) -> Self { Self::Combat(value) }
}
impl From<PolicyBatchError> for NativeInferenceError {
    fn from(value: PolicyBatchError) -> Self { Self::Batch(value) }
}

/// The native host resolves this row's actual learner/opponent model
/// from the episode's team and checkpoint schedule. The numeric model
/// slot is opaque to the simulator, but must reference a real loaded
/// policy in the backend. Different rows can route to different models.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativePolicyRoute {
    pub team_id: u8,
    pub model_slot: u32,
}

/// Backend-independent execution of one exact v26 policy batch. A
/// CPU/ROCm/ONNX implementation may batch multiple native worlds into
/// one call without accessing or mutating the game simulation. Outputs
/// are row-major [agent][16 continuous] and [agent][6 discrete].
/// All keys, policy routes, and masks contain exactly one entry per
/// observation row; the backend uses the route to dispatch learner versus
/// opponent weights. It must apply masks BEFORE discrete sampling.
/// Final validation independently
/// rejects any masked action that slips through.
pub trait NativePolicyInference {
    type Error;

    fn forward(
        &mut self,
        keys: &[PolicyAgentKey],
        routes: &[NativePolicyRoute],
        observations: &[f32],
        action_masks: &[PolicyActionMask],
        continuous: &mut [f32],
        discrete: &mut [u8],
    ) -> Result<(), Self::Error>;

    /// Process-local model incarnation for attribution of sampled policy
    /// actions. Non-reloading backends retain generation zero. A learner
    /// must also retain the run identity and immutable model artifact SHA.
    fn model_generation(&self) -> u64 { 0 }

    /// A restart must bind the original resident weight artifact, not
    /// merely a policy file path or matching model generation. Inference
    /// backends that cannot prove identity cannot resume live episodes.
    /// Weight identity alone does not imply that stochastic sampler/RNG
    /// state has been recovered by the backend.
    fn checkpoint_model_digest(&self) -> Option<[u8; 32]> { None }

    /// A restart needs the stochastic policy sampler as well as the model
    /// weights. This is an explicit between-batch operation, never a
    /// per-step copy. An absent snapshot refuses recovery of a live policy.
    fn checkpoint_sampling_state(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(None)
    }

    /// Restore the exact backend sampling stream after the rest of the
    /// Level cohort has passed preflight. False means unsupported; no
    /// gameplay state may be committed from that checkpoint.
    fn restore_sampling_state(&mut self, _saved: &[u8]) -> Result<bool, Self::Error> {
        Ok(false)
    }

    /// Per row: raw continuous samples, continuous log probabilities,
    /// then selected discrete log probabilities. Empty for inference-only models.
    fn behavior_statistics(&self) -> &[f32] { &[] }
}

pub const BEHAVIOR_STATS_PER_ROW: usize = CONTINUOUS_ACTIONS * 2 + DISCRETE_BRANCHES.len();

/// Ordinary game-only Levels can use the canonical fixed-step simulation
/// without starting a neural policy worker. The batch driver skips forward
/// calls when no policy agent is due. If a controller actually needs an
/// action, fail closed instead of inventing a zero-action policy.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoPolicyInference;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PolicyInferenceRequired;

impl NativePolicyInference for NoPolicyInference {
    type Error = PolicyInferenceRequired;

    fn checkpoint_model_digest(&self) -> Option<[u8; 32]> {
        // Distinct sentinel for explicitly model-free gameplay Levels.
        Some([0_u8; 32])
    }

    fn checkpoint_sampling_state(&mut self) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(Some(Vec::new()))
    }

    fn restore_sampling_state(&mut self, saved: &[u8]) -> Result<bool, Self::Error> {
        Ok(saved.is_empty())
    }

    fn forward(
        &mut self,
        _keys: &[PolicyAgentKey],
        _routes: &[NativePolicyRoute],
        _observations: &[f32],
        _action_masks: &[PolicyActionMask],
        _continuous: &mut [f32],
        _discrete: &mut [u8],
    ) -> Result<(), Self::Error> {
        Err(PolicyInferenceRequired)
    }
}

#[derive(Debug)]
pub enum NativePocaExportError {
    Boundary(NativeInferenceError),
    Activity(PocaActivityBatchError),
}

#[derive(Debug)]
pub enum NativeInferenceRunError<E> {
    Boundary(NativeInferenceError),
    Backend(E),
}

/// Cumulative, low-cardinality measurements: avoid tracing every action
/// or allocating a per-row timestamp. Model forward elapsed includes
/// accelerator launch/synchronization only when its backend synchronizes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeInferenceMeasurements {
    pub model_calls: u64,
    pub model_rows: u64,
    /// Validated action rows with a real MA-POCA participant identity,
    /// distinct from the live ship ID. A missing identity is never
    /// silently repaired by substituting the physical ship ID.
    pub grouped_actor_rows: u64,
    /// Last successfully validated model batch's generation. A new run or
    /// non-reloading model starts at 0. This is not a checkpoint hash.
    pub last_model_generation: Option<u64>,
    /// Wall time of calls selected for timing, not the sum of all calls.
    pub model_forward_nanos: u128,
    pub model_forward_timed_calls: u64,
    pub model_forward_timed_rows: u64,
    pub backend_failures: u64,
    pub invalid_action_batches: u64,
}

/// Reuse numeric observation and action buffers across inference requests.
/// A single instance may contain agents from multiple independent native
/// Levels, enabling CPU/GPU batching without a process-global world state.
/// Only cumulative inference measurements and cadence belong to a durable
/// checkpoint. Per-batch action tensors never outlive a simulation step.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeInferenceCheckpoint {
    schema_version: u32,
    measurements: NativeInferenceMeasurements,
    rollout_calls: u64,
}

#[derive(Default)]
pub struct NativeLevelInferenceBatch {
    batch: PolicyBatch,
    behavior_statistics: Vec<f32>,
    writer: NativePerceptionWriter,
    keyed_decisions: Vec<(PolicyAgentKey, Decision)>,
    /// Reused per-world row positions, avoiding rescanning every agent
    /// in the multi-world model batch at every dispatch.
    world_rows: HashMap<WorldId, Vec<usize>>,
    /// Current cohort identity scratch. Retaining only these worlds' row
    /// caches bounds memory when a batch instance is reused for new arenas.
    live_world_ids: std::collections::HashSet<WorldId>,
    /// Preserve cohort order so the common unchanged-cohort batch avoids
    /// rebuilding membership and pruning maps on every inference pass.
    cohort_world_order: Vec<WorldId>,
    routes: Vec<NativePolicyRoute>,
    /// Source MA-POCA Agent identity per inference row, distinct from
    /// PolicyAgentKey.agent which is always the current physical ship.
    group_agent_ids: Vec<Option<u64>>,
    group_agents_seen: std::collections::HashSet<(WorldId, u64)>,
    /// Actual controller instance at the moment each observation row was
    /// encoded; an agent ID can outlive a controller rebind on the same tick.
    binding_revisions: Vec<u64>,
    finalized: bool,
    failed: bool,
    /// Largest fully reserved logical agent batch. All backing buffers are
    /// retained across clear(), so smaller future rows need only this check.
    reserved_agent_rows: usize,
    measurements: NativeInferenceMeasurements,
    /// Never reset by clear(): the sampling schedule spans batch reuse.
    rollout_calls: u64,
}

impl NativeLevelInferenceBatch {
    pub fn new() -> Self { Self::default() }

    pub fn recovery_checkpoint(&self) -> NativeInferenceCheckpoint {
        NativeInferenceCheckpoint {
            schema_version: 1,
            measurements: self.measurements,
            rollout_calls: self.rollout_calls,
        }
    }

    pub fn prepare_recovery(
        checkpoint: NativeInferenceCheckpoint,
    ) -> Result<Self, &'static str> {
        if checkpoint.schema_version != 1 ||
            checkpoint.measurements.last_model_generation.is_some_and(|generation|
                generation == u64::MAX
            ) ||
            checkpoint.measurements.model_forward_timed_calls >
                checkpoint.measurements.model_calls ||
            checkpoint.measurements.model_forward_timed_rows >
                checkpoint.measurements.model_rows ||
            checkpoint.measurements.grouped_actor_rows >
                checkpoint.measurements.model_rows {
            return Err("invalid native inference checkpoint");
        }
        let mut inference = Self::new();
        inference.measurements = checkpoint.measurements;
        inference.rollout_calls = checkpoint.rollout_calls;
        Ok(inference)
    }

    pub fn clear(&mut self) {
        self.clear_batch_fields();
        let live_world_ids = &self.live_world_ids;
        self.world_rows.retain(|world, rows| {
            if live_world_ids.contains(world) {
                rows.clear();
                true
            } else {
                false
            }
        });
    }

    /// Begin a batch for the current simulation cohort. Reuse row-index
    /// allocations for surviving worlds and drop caches for retired WorldIds
    /// so a long-lived inference batch does not grow with cohort turnover.
    pub fn begin_batch_for_worlds<I>(
        &mut self,
        world_ids: I,
    ) -> Result<(), NativeInferenceError>
    where
        I: ExactSizeIterator<Item = WorldId> + Clone,
    {
        let count = world_ids.len();
        let same_cohort = count == self.cohort_world_order.len() &&
            world_ids.clone().zip(self.cohort_world_order.iter().copied())
                .all(|(current, previous)| current == previous);
        self.clear_batch_fields();
        if same_cohort {
            for rows in self.world_rows.values_mut() {
                rows.clear();
            }
            return Ok(());
        }

        let allocation_error = ||
            NativeInferenceError::Batch(PolicyBatchError::AllocationFailed);
        self.cohort_world_order
            .try_reserve(count.saturating_sub(self.cohort_world_order.len()))
            .map_err(|_| allocation_error())?;
        self.live_world_ids
            .try_reserve(count.saturating_sub(self.live_world_ids.len()))
            .map_err(|_| allocation_error())?;
        self.cohort_world_order.clear();
        self.live_world_ids.clear();
        self.cohort_world_order.extend(world_ids.clone());
        self.live_world_ids.extend(world_ids);
        let live_world_ids = &self.live_world_ids;
        self.world_rows.retain(|world, rows| {
            if live_world_ids.contains(world) {
                rows.clear();
                true
            } else {
                false
            }
        });
        Ok(())
    }

    fn clear_batch_fields(&mut self) {
        self.behavior_statistics.clear();
        self.batch.clear();
        self.keyed_decisions.clear();
        self.routes.clear();
        self.group_agent_ids.clear();
        self.group_agents_seen.clear();
        self.binding_revisions.clear();
        self.finalized = false;
        self.failed = false;
    }

    pub fn reserve_agents(&mut self, count: usize)
        -> Result<(), NativeInferenceError>
    {
        if count <= self.reserved_agent_rows {
            return Ok(());
        }
        self.batch.reserve_agents(count)?;
        let statistics = count.checked_mul(BEHAVIOR_STATS_PER_ROW)
            .ok_or(NativeInferenceError::Batch(
                PolicyBatchError::CapacityOverflow,
            ))?;
        if self.behavior_statistics.capacity() >= statistics &&
            self.keyed_decisions.capacity() >= count &&
            self.routes.capacity() >= count &&
            self.group_agent_ids.capacity() >= count &&
            self.group_agents_seen.capacity() >= count &&
            self.binding_revisions.capacity() >= count {
            self.reserved_agent_rows = count;
            return Ok(());
        }
        self.behavior_statistics.try_reserve(
            statistics.saturating_sub(self.behavior_statistics.len()),
        ).map_err(|_| NativeInferenceError::Batch(
            PolicyBatchError::AllocationFailed,
        ))?;
        self.keyed_decisions.try_reserve(
            count.saturating_sub(self.keyed_decisions.len()),
        ).map_err(|_| NativeInferenceError::Batch(
            PolicyBatchError::AllocationFailed,
        ))?;
        self.routes.try_reserve(
            count.saturating_sub(self.routes.len()),
        ).map_err(|_| NativeInferenceError::Batch(
            PolicyBatchError::AllocationFailed,
        ))?;
        self.group_agent_ids.try_reserve(
            count.saturating_sub(self.group_agent_ids.len()),
        ).map_err(|_| NativeInferenceError::Batch(
            PolicyBatchError::AllocationFailed,
        ))?;
        self.group_agents_seen.try_reserve(
            count.saturating_sub(self.group_agents_seen.len()),
        ).map_err(|_| NativeInferenceError::Batch(
            PolicyBatchError::AllocationFailed,
        ))?;
        self.binding_revisions.try_reserve(
            count.saturating_sub(self.binding_revisions.len()),
        ).map_err(|_| NativeInferenceError::Batch(
            PolicyBatchError::AllocationFailed,
        ))?;
        self.reserved_agent_rows = count;
        Ok(())
    }

    /// Reserve a world's row-index slice before its observations are encoded.
    pub(crate) fn reserve_world_rows(
        &mut self,
        world: WorldId,
        count: usize,
    ) -> Result<(), NativeInferenceError> {
        if self.world_rows.get(&world)
            .is_some_and(|rows| rows.capacity() >= count) {
            return Ok(());
        }
        if !self.world_rows.contains_key(&world) {
            self.world_rows.try_reserve(1).map_err(|_|
                NativeInferenceError::Batch(PolicyBatchError::AllocationFailed)
            )?;
            self.world_rows.insert(world, Vec::new());
        }
        let rows = self.world_rows.get_mut(&world)
            .expect("reserved world row entry is present");
        rows.try_reserve(count.saturating_sub(rows.len())).map_err(|_|
            NativeInferenceError::Batch(PolicyBatchError::AllocationFailed)
        )?;
        Ok(())
    }

    pub fn measurements(&self) -> NativeInferenceMeasurements {
        self.measurements
    }

    /// Use Simulation's existing optional timing sample period for
    /// complete rollout phases, not a separate always-on profiler.
    /// One counter increment per call when timing is disabled; the
    /// clock is queried only on selected calls.
    pub(crate) fn sample_rollout_phase_timing(
        &mut self,
        every: Option<NonZeroU32>,
    ) -> bool {
        let sequence = self.rollout_calls;
        self.rollout_calls = self.rollout_calls.wrapping_add(1);
        every.is_some_and(|period|
            sequence % u64::from(period.get()) == 0
        )
    }

    /// Count actual model calls so a fixed simulation sampling phase
    /// cannot miss every inference on a periodic decision clock.
    pub(crate) fn sample_model_timing(&self, every: Option<NonZeroU32>) -> bool {
        every.is_some_and(|period| self.measurements.model_calls % u64::from(period.get()) == 0)
    }

    pub fn perceptions(&self) -> PerceptionWork {
        self.writer.measurements()
    }

    pub fn footprint(&self) -> PolicyBatchFootprint {
        let mut footprint = self.batch.footprint();
        let f32_bytes = std::mem::size_of::<f32>();
        footprint.behavior_statistics_payload_bytes = self.behavior_statistics
            .len().saturating_mul(f32_bytes);
        footprint.reserved_numeric_capacity_bytes =
            footprint.reserved_numeric_capacity_bytes.saturating_add(
                self.behavior_statistics.capacity().saturating_mul(f32_bytes),
            );
        footprint
    }

    pub fn observations(&self) -> &[f32] {
        self.batch.observations()
    }

    pub fn keys(&self) -> &[PolicyAgentKey] {
        self.batch.keys()
    }

    pub fn routes(&self) -> &[NativePolicyRoute] {
        &self.routes
    }

    /// The caller must wait for successful world dispatch before consuming these rows.
    pub fn validated_policy_outputs(&self) -> Option<(&[PolicyActionMask], &[f32], &[u8])> {
        if !self.finalized || self.failed || self.batch.is_empty() {
            return None;
        }
        let (continuous, discrete) = self.batch.actions();
        Some((self.batch.masks(), continuous, discrete))
    }

    /// Row-aligned with keys()/observations()/routes()/actions().
    /// None is reserved for the non-group game and older source scenes.
    /// The owner must not fabricate an MA-POCA Agent from its ship ID.
    pub fn group_agent_ids(&self) -> &[Option<u64>] {
        &self.group_agent_ids
    }

    pub fn binding_revisions(&self) -> &[u64] {
        &self.binding_revisions
    }

    pub fn behavior_statistics(&self) -> &[f32] {
        &self.behavior_statistics
    }

    /// An inference library fills BOTH buffers: 16 continuous channels
    /// and 6 discrete branches per agent. The underlying PolicyBatch
    /// performs complete finite/range/mask validation at finalization.
    pub fn output_buffers_mut(
        &mut self,
    ) -> Result<(&mut [f32], &mut [u8]), NativeInferenceError> {
        if self.finalized {
            return Err(NativeInferenceError::AlreadyFinalized);
        }
        if self.failed { return Err(NativeInferenceError::FailedBatch); }
        Ok(self.batch.output_buffers_mut())
    }

    /// Authoritative input only: the snapshot's exact living ship/side
    /// must match the live native Level, and action masks always come
    /// from the real turret/special state, never an optimistic model.
    pub fn push_agent<M, A>(
        &mut self,
        world: &World<NativeLevelState<M, A>>,
        ship_id: i64,
        route: NativePolicyRoute,
        group_agent_id: Option<u64>,
        snapshot: &PolicyPerceptionSnapshot<'_>,
    ) -> Result<(), NativeInferenceError> {
        if self.finalized { return Err(NativeInferenceError::AlreadyFinalized); }
        if self.failed { return Err(NativeInferenceError::FailedBatch); }
        if world.is_failed() || world.state.events.is_failed() ||
            world.state.events.completed() ||
            world.state.combat.frozen_after_elimination {
            return Err(NativeInferenceError::WorldUnavailable);
        }
        let agent = u64::try_from(ship_id)
            .map_err(|_| NativeInferenceError::InvalidAgent)?;
        if agent == 0 { return Err(NativeInferenceError::InvalidAgent); }
        if group_agent_id == Some(0) {
            return Err(NativeInferenceError::InvalidAgent);
        }
        if group_agent_id.is_some_and(|group_agent|
            self.group_agents_seen.contains(&(world.id, group_agent))
        ) {
            return Err(NativeInferenceError::RepeatedGroupAgent {
                world: world.id,
                agent: group_agent_id.expect("validated group agent"),
            });
        }
        let ship = world.state.combat.ship(ship_id)
            .ok_or(NativeInferenceError::InvalidAgent)?;
        if snapshot.self_entity_id != ship_id ||
            snapshot.side != ship.side {
            return Err(NativeInferenceError::SnapshotIdentityMismatch);
        }
        // The snapshot's identity/order-dependent observations remain the
        // authored Level's responsibility. But physical self-features,
        // live side counts and bound special readiness MUST be projected
        // from THIS world at THIS decision boundary, not cached from a
        // previous tick or an externally fabricated training roster.
        let combat = &world.state.combat;
        let body = combat.ship_body(ship_id)
            .ok_or(NativeInferenceError::SnapshotStateMismatch("missing ship body"))?;
        let counts = live_ship_counts(combat, ship.side)
            .map_err(|_| NativeInferenceError::SnapshotStateMismatch("invalid live ship counts"))?;
        let policy_state = combat.policy_observation_state(ship_id)
            .ok_or(NativeInferenceError::SnapshotStateMismatch("missing policy observation state"))?;
        let special = policy_state.special;
        let capabilities = policy_state.capabilities;
        let obs = snapshot.ship;
        let mismatch = if !body.active || ship.vitals.is_dead() {
            Some("inactive or dead ship")
        } else if obs.ship_type != ship.ship_type {
            Some("ship type")
        } else if obs.position != body.motion.position {
            Some("position")
        } else if obs.rotation_degrees != body.motion.rotation_degrees {
            Some("rotation")
        } else if obs.health != ship.vitals.health() {
            Some("health")
        } else if obs.max_health != ship.vitals.max_health() {
            Some("maximum health")
        } else if obs.speed != body.motion.base_speed {
            Some("base speed")
        } else if obs.current_speed != observed_current_speed(body) {
            Some("current speed")
        } else if obs.rotation_speed != body.motion.rotation_speed_degrees_per_second {
            Some("rotation speed")
        } else if obs.linear_velocity != body.motion.body_velocity {
            Some("linear velocity")
        } else if obs.live_allies_including_self != counts.same_side {
            Some("live ally count")
        } else if obs.live_enemies != counts.opponents {
            Some("live enemy count")
        } else if obs.has_special != special.has_special {
            Some("special weapon presence")
        } else if obs.special_ready != special.ready {
            Some("special weapon readiness")
        } else if snapshot.capability.mining_possible != capabilities.mining_possible {
            Some("mining capability")
        } else if snapshot.capability.healing_possible != capabilities.healing_possible {
            Some("healing capability")
        } else if snapshot.capability.warp_possible != capabilities.warp_possible {
            Some("warp capability")
        } else if snapshot.capability.special_resource_fraction != special.resource_fraction {
            Some("special resource fraction")
        } else if snapshot.capability.special_cooldown_fraction != special.cooldown_fraction {
            Some("special cooldown fraction")
        } else if snapshot.capability.special_phase != special.phase {
            Some("special phase")
        } else {
            None
        };
        if let Some(field) = mismatch {
            return Err(NativeInferenceError::SnapshotStateMismatch(field));
        }
        if !world.state.events.sides().contains(&ship.side) {
            return Err(NativeInferenceError::SnapshotStateMismatch("episode side"));
        }
        if world.state.events.policy_team_id(ship.side)
            .is_some_and(|team| team != route.team_id) {
            return Err(NativeInferenceError::UnmatchedTeamRoute);
        }
        // The group-reward owner alone admits source MA-POCA Agent
        // identities. A caller-provided number, even one unique within
        // this model batch, cannot create a training participant or
        // attach an observation to the wrong faction's reward group.
        // Non-group gameplay controllers legitimately use None.
        if let Some(group_agent) = group_agent_id {
            if !world.state.events.group_delivery()
                .is_some_and(|group| group.is_registered(ship.side, group_agent))
            {
                return Err(NativeInferenceError::UnregisteredGroupAgent {
                    world: world.id, agent: group_agent,
                });
            }
        }
        let mask = combat.policy_action_mask(ship_id)?;
        let frame = combat.policy_frame(ship_id)
            .ok_or(NativeInferenceError::InvalidAgent)?;
        let bind_revision = combat.policy_binding_revision(ship_id)
            .ok_or(NativeInferenceError::InvalidAgent)?;
        let next_rows = self.batch.len().checked_add(1)
            .ok_or(NativeInferenceError::Batch(
                PolicyBatchError::CapacityOverflow,
            ))?;
        // Reserve every row-aligned destination before the observation
        // writer commits its row. This keeps allocation failures from
        // publishing a batch with missing routes or ownership metadata.
        self.reserve_agents(next_rows)?;
        // Bulk rollout setup normally reserved this map entry already.
        // Preserve the standalone push_agent contract too: a new world key
        // must not trigger an infallible HashMap growth after this point.
        if self.world_rows.len() == self.world_rows.capacity() {
            self.world_rows.try_reserve(1)
                .map_err(|_| NativeInferenceError::Batch(
                    PolicyBatchError::AllocationFailed,
                ))?;
        }
        let world_rows = self.world_rows.entry(world.id).or_default();
        let next_world_rows = world_rows.len().checked_add(1)
            .ok_or(NativeInferenceError::Batch(
                PolicyBatchError::CapacityOverflow,
            ))?;
        world_rows.try_reserve(next_world_rows - world_rows.len())
            .map_err(|_| NativeInferenceError::Batch(
                PolicyBatchError::AllocationFailed,
            ))?;
        let key = PolicyAgentKey::from_world(world, agent);
        self.writer.push_to_batch(&mut self.batch, key, mask, snapshot, frame)?;
        let row = self.batch.keys().len() - 1;
        world_rows.push(row);
        self.routes.push(route);
        self.group_agent_ids.push(group_agent_id);
        if let Some(group_agent) = group_agent_id {
            self.group_agents_seen.insert((world.id, group_agent));
        }
        self.binding_revisions.push(bind_revision);
        Ok(())
    }

    /// Finish exactly once after model inference. Invalid/missing outputs
    /// fail the entire batch, rather than silently substituting zeros.
    pub fn finalize(&mut self)
        -> Result<&[(PolicyAgentKey, Decision)], NativeInferenceError>
    {
        if self.finalized { return Err(NativeInferenceError::AlreadyFinalized); }
        if self.failed { return Err(NativeInferenceError::FailedBatch); }
        if let Err(error) = self.batch.collect_decisions(
            &mut self.keyed_decisions,
        ) {
            self.failed = true;
            self.measurements.invalid_action_batches += 1;
            return Err(NativeInferenceError::Batch(error));
        }
        self.measurements.grouped_actor_rows = self.measurements
            .grouped_actor_rows
            .saturating_add(self.group_agents_seen.len() as u64);
        self.finalized = true;
        Ok(&self.keyed_decisions)
    }

    /// Standalone inference records model forward elapsed time as before.
    /// A multi-world rollout can instead use its shared timing sampling
    /// policy via infer_with_timing to avoid a clock read on every call.
    pub fn infer<B: NativePolicyInference>(
        &mut self,
        backend: &mut B,
    ) -> Result<&[(PolicyAgentKey, Decision)], NativeInferenceRunError<B::Error>> {
        self.infer_with_timing(backend, true)
    }

    /// Execute one complete model inference against the v26 buffers.
    /// Failure invalidates the whole batch, including partially written
    /// actions. All calls count model rows; only selected calls contribute
    /// wall time, with their own sample denominators.
    pub(crate) fn infer_with_timing<B: NativePolicyInference>(
        &mut self,
        backend: &mut B,
        sample_timing: bool,
    ) -> Result<&[(PolicyAgentKey, Decision)], NativeInferenceRunError<B::Error>> {
        if self.finalized {
            return Err(NativeInferenceRunError::Boundary(
                NativeInferenceError::AlreadyFinalized,
            ));
        }
        if self.failed {
            return Err(NativeInferenceRunError::Boundary(
                NativeInferenceError::FailedBatch,
            ));
        }
        let (keys, observations, action_masks, continuous, discrete) =
            self.batch.inference_buffers_mut();
        debug_assert_eq!(keys.len(), self.routes.len());
        let started = sample_timing.then(Instant::now);
        let result = backend.forward(
            keys, &self.routes, observations, action_masks,
            continuous, discrete,
        );
        self.measurements.model_calls += 1;
        self.measurements.model_rows += keys.len() as u64;
        if let Some(started) = started {
            self.measurements.model_forward_timed_calls += 1;
            self.measurements.model_forward_timed_rows += keys.len() as u64;
            self.measurements.model_forward_nanos =
                self.measurements.model_forward_nanos
                    .saturating_add(started.elapsed().as_nanos());
        }
        if let Err(error) = result {
            self.failed = true;
            self.measurements.backend_failures += 1;
            return Err(NativeInferenceRunError::Backend(error));
        }
        let generation = backend.model_generation();
        let stats = backend.behavior_statistics();
        if !stats.is_empty() {
            if stats.len() != self.keys().len() * BEHAVIOR_STATS_PER_ROW ||
                stats.iter().any(|value| !value.is_finite())
            {
                self.failed = true;
                self.measurements.invalid_action_batches += 1;
                return Err(NativeInferenceRunError::Boundary(
                    NativeInferenceError::InvalidBehaviorStatistics,
                ));
            }
            self.behavior_statistics.extend_from_slice(stats);
        }
        self.finalize().map_err(NativeInferenceRunError::Boundary)?;
        // Record only a fully validated batch. Drop the temporary borrow
        // returned by finalize before updating the cumulative measurement.
        self.measurements.last_model_generation = Some(generation);
        Ok(&self.keyed_decisions)
    }

    /// Export the complete source-defined PPO action activity weights
    /// after one inference batch has been validated. The caller supplies
    /// the actual POCA live-groupmate count for each action row, including
    /// zero for a truly isolated agent. No implicit group or fabricated
    /// critic estimate is created by this method.
    pub fn poca_dimension_activity(
        &self,
        groupmate_counts: &[u32],
        output: &mut Vec<PolicyDimensionActivity>,
    ) -> Result<(), NativePocaExportError> {
        if self.failed {
            return Err(NativePocaExportError::Boundary(
                NativeInferenceError::FailedBatch,
            ));
        }
        if !self.finalized {
            return Err(NativePocaExportError::Boundary(
                NativeInferenceError::NotFinalized,
            ));
        }
        // finalize() validated the exact action buffers and this wrapper
        // forbids mutation after finalization. Reuse that proof instead of
        // repeating action validation during PPO activity export.
        self.batch.poca_dimension_activity_after_validated_outputs(
            groupmate_counts, output,
        ).map_err(NativePocaExportError::Activity)
    }

    /// World and controller instance must both still match the row's
    /// original observation. Rebinding can occur without advancing a tick.
    pub fn is_row_current_for<M, A>(
        &self,
        world: &World<NativeLevelState<M, A>>,
        row: usize,
    ) -> bool {
        let (Some(key), Some(&expected)) = (
            self.batch.keys().get(row),
            self.binding_revisions.get(row),
        ) else {
            return false;
        };
        key.is_current_for(world) &&
            i64::try_from(key.agent).ok().and_then(|ship_id|
                world.state.combat.policy_binding_revision(ship_id)
            ) == Some(expected)
    }

    /// Dispatch only this world's indexed rows. Check all keys against
    /// current episode/tick and reserve output before changing its contents.
    /// Interleaved world rows retain their insertion order.
    pub fn decisions_for_world<M, A>(
        &self,
        world: &World<NativeLevelState<M, A>>,
        output: &mut Vec<Decision>,
    ) -> Result<(), NativeInferenceError> {
        if self.failed { return Err(NativeInferenceError::FailedBatch); }
        if !self.finalized { return Err(NativeInferenceError::NotFinalized); }
        if world.is_failed() || world.state.events.is_failed() ||
            world.state.events.completed() ||
            world.state.combat.frozen_after_elimination {
            return Err(NativeInferenceError::WorldUnavailable);
        }
        let rows = self.world_rows.get(&world.id);
        if let Some(rows) = rows {
            for &row in rows {
                let key = self.keyed_decisions[row].0;
                if !self.is_row_current_for(world, row) {
                    return Err(NativeInferenceError::StaleAction(key));
                }
            }
        }
        let row_count = rows.map_or(0, |indices| indices.len());
        output.try_reserve(row_count.saturating_sub(output.len()))
            .map_err(|_| NativeInferenceError::Batch(
                PolicyBatchError::AllocationFailed,
            ))?;
        output.clear();
        if let Some(rows) = rows {
            for &row in rows {
                output.push(self.keyed_decisions[row].1);
            }
        }
        Ok(())
    }
}
