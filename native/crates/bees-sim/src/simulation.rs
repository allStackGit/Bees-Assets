//! Single authoritative fixed-step dispatch for game, training and evaluation.
//!
//! A world is independent of rendering and network control. A rules
//! implementation belongs to the game core, never to a training adapter.
//! This initial foundation deliberately does not substitute approximate
//! physics for Unity's behavior.

use rayon::prelude::*;
use std::num::{NonZeroU32, NonZeroUsize};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::policy::Decision;
use crate::telemetry::{Measurements, StepCounts};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct WorldId(pub u64);

/// Per-world random streams: fast native draws for scheduling and the
/// checkpointed legacy stream for Unity-authored gameplay draws.
#[derive(Clone, Debug)]
pub struct RandomStream {
    state: u64,
    unity: DotNetRandom,
}

impl RandomStream {
    pub const fn new(seed: u64) -> Self {
        Self { state: seed, unity: DotNetRandom::new_const(seed as i32) }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// Rejection sampling avoids modulo bias for seeded scenario and frame
    /// selection, while remaining allocation-free and world-local.
    pub fn next_below(&mut self, upper_exclusive: u64) -> u64 {
        assert!(upper_exclusive > 0, "random upper bound must be positive");
        let threshold = upper_exclusive.wrapping_neg() % upper_exclusive;
        loop {
            let value = self.next_u64();
            if value >= threshold {
                return value % upper_exclusive;
            }
        }
    }

    /// Save and restore the exact stream position with a world checkpoint.
    pub const fn state(&self) -> u64 {
        self.state
    }

    /// Source `Utilities.RandomInt`: the game's legacy Mono `System.Random`
    /// stream is kept separate from native scheduling randomness so adding a
    /// gameplay random draw cannot perturb rollout/window selection.
    pub fn unity_next(&mut self, max_exclusive: u32) -> u32 {
        self.unity.next(max_exclusive)
    }

    /// Source `Utilities.RandomFloat`: cast the legacy double sample to f32
    /// before multiplying, matching the C# expression's evaluation order.
    pub fn unity_float(&mut self, max: f32) -> f32 {
        (self.unity.next_double() as f32) * max
    }
}

/// The subtractive generator used by Unity/Mono `System.Random` and its
/// training obstacle layout authoring path.
#[derive(Clone, Debug)]
pub struct DotNetRandom {
    seed_array: [i32; 56],
    inext: usize,
    inextp: usize,
}

impl serde::Serialize for DotNetRandom {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        #[derive(serde::Serialize)]
        struct State<'a> {
            seed_array: &'a [i32],
            inext: usize,
            inextp: usize,
        }
        serde::Serialize::serialize(&State {
            seed_array: &self.seed_array,
            inext: self.inext,
            inextp: self.inextp,
        }, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for DotNetRandom {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct State {
            seed_array: Vec<i32>,
            inext: usize,
            inextp: usize,
        }
        let state: State = serde::Deserialize::deserialize(deserializer)?;
        let seed_array = state.seed_array.try_into().map_err(|_| {
            <D::Error as serde::de::Error>::custom(
                "legacy Unity random state must contain 56 values",
            )
        })?;
        Ok(Self { seed_array, inext: state.inext, inextp: state.inextp })
    }
}

impl DotNetRandom {
    const BIG: i32 = i32::MAX;
    const SEED: i32 = 161_803_398;

    const fn new_const(seed: i32) -> Self {
        let subtraction = if seed == i32::MIN {
            i32::MAX
        } else if seed < 0 {
            -seed
        } else {
            seed
        };
        let mut seed_array = [0; 56];
        let mut mj = Self::SEED - subtraction;
        seed_array[55] = mj;
        let mut mk = 1;
        let mut i = 1;
        while i < 55 {
            let index = (21 * i) % 55;
            seed_array[index] = mk;
            mk = mj - mk;
            if mk < 0 { mk += Self::BIG; }
            mj = seed_array[index];
            i += 1;
        }
        let mut pass = 0;
        while pass < 4 {
            i = 1;
            while i < 56 {
                seed_array[i] -= seed_array[1 + (i + 30) % 55];
                if seed_array[i] < 0 { seed_array[i] += Self::BIG; }
                i += 1;
            }
            pass += 1;
        }
        Self { seed_array, inext: 0, inextp: 21 }
    }

    pub fn new(seed: i32) -> Self {
        Self::new_const(seed)
    }

    fn valid_recovery(&self) -> bool {
        self.inext < 56 && self.inextp < 56 &&
            (self.inextp + 55 - self.inext) % 55 == 21 &&
            self.seed_array[0] == 0 &&
            self.seed_array.iter().all(|&value| (0..Self::BIG).contains(&value))
    }

    fn internal_sample(&mut self) -> i32 {
        self.inext += 1;
        if self.inext >= 56 { self.inext = 1; }
        self.inextp += 1;
        if self.inextp >= 56 { self.inextp = 1; }
        let mut value = self.seed_array[self.inext] - self.seed_array[self.inextp];
        if value == Self::BIG { value -= 1; }
        if value < 0 { value += Self::BIG; }
        self.seed_array[self.inext] = value;
        value
    }

    /// Equivalent to `System.Random.Next(maxValue)` for positive bounds.
    pub fn next(&mut self, max_exclusive: u32) -> u32 {
        assert!(max_exclusive > 0, "random upper bound must be positive");
        (self.next_double() * f64::from(max_exclusive)) as u32
    }

    /// Equivalent to `System.Random.NextDouble()` in the legacy Mono/.NET
    /// implementation (sample divided by `Int32.MaxValue`).
    pub fn next_double(&mut self) -> f64 {
        f64::from(self.internal_sample()) * (1.0 / f64::from(Self::BIG))
    }
}

/// Complete fixed-step world state at a checkpoint boundary. The caller
/// supplies the EXACT same authoritative gameplay state type S on restore:
/// no physics-only snapshot, synthetic command layer or reinitialization of
/// reward ownership may masquerade as a resumed game.
///
/// Borrowed S permits direct serialization without cloning CombatWorld;
/// owned S permits deserialization back into the same World<S>.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldCheckpoint<S> {
    schema_version: u32,
    id: WorldId,
    state: S,
    random_state: u64,
    #[serde(default)]
    unity_random_state: Option<DotNetRandom>,
    fixed_step_seconds: Option<f32>,
    tick: u64,
    episode_revision: u64,
    failed: bool,
    measurements: Measurements,
}

/// Recovering an authored state projection must not reset the World clock
/// or RNG until the Level's own transaction has completed.
#[derive(Debug)]
pub enum WorldOwnersRestoreError<E> {
    InvalidCheckpoint(&'static str),
    State(E),
}

impl<T> WorldCheckpoint<T> {
    pub fn tick(&self) -> u64 { self.tick }
    pub fn world_id(&self) -> WorldId { self.id }
    pub fn state(&self) -> &T { &self.state }
    pub fn episode_revision(&self) -> u64 { self.episode_revision }
    pub fn measurements(&self) -> Measurements { self.measurements }

    /// Split executable Level recovery data from the immutable World
    /// clock/RNG envelope without cloning battle state.
    pub fn split_state(self) -> (WorldCheckpoint<()>, T) {
        let WorldCheckpoint {
            schema_version, id, state, random_state, unity_random_state,
            fixed_step_seconds, tick, episode_revision, failed, measurements,
        } = self;
        (WorldCheckpoint {
            schema_version, id, state: (), random_state, unity_random_state,
            fixed_step_seconds, tick, episode_revision, failed, measurements,
        }, state)
    }
}

/// World-local state, owned by exactly one simulation. No Unity-style static
/// registries or global RNG: independent arenas can later run concurrently.
#[derive(Debug)]
pub struct World<S> {
    pub id: WorldId,
    pub state: S,
    pub random: RandomStream,
    fixed_step_seconds: Option<f32>,
    tick: u64,
    /// Monotonic episode identity for rejecting delayed policy inference
    /// after a world is reset with the same WorldId and agent identifiers.
    episode_revision: u64,
    failed: bool,
    /// Episode-local counts and sampled timings, independent for each arena.
    /// The Simulation also retains cumulative totals across all episodes.
    measurements: Measurements,
}

impl<S> World<S> {
    pub fn new(id: WorldId, seed: u64, state: S) -> Self {
        Self {
            id,
            state,
            random: RandomStream::new(seed),
            fixed_step_seconds: None,
            tick: 0,
            episode_revision: 0,
            failed: false,
            measurements: Measurements::default(),
        }
    }

    pub fn tick(&self) -> u64 {
        self.tick
    }

    pub fn episode_revision(&self) -> u64 {
        self.episode_revision
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    pub fn measurements(&self) -> Measurements {
        self.measurements
    }

    /// Project one authoritative state-owned checkpoint into the World
    /// envelope. The state projection comes from the existing Level owner;
    /// RNG, tick, episode revision and sampling counters are captured here.
    /// Never serialize executable callbacks or an alternate simulation.
    pub fn checkpoint_owner_state<T>(&self, state: T) -> WorldCheckpoint<T> {
        WorldCheckpoint {
            schema_version: 1,
            id: self.id,
            state,
            random_state: self.random.state(),
            unity_random_state: Some(self.random.unity.clone()),
            fixed_step_seconds: self.fixed_step_seconds,
            tick: self.tick,
            episode_revision: self.episode_revision,
            failed: self.failed,
            measurements: self.measurements,
        }
    }

    /// The normal fully-serializable S path reuses the same World envelope.
    fn checkpoint(&self) -> WorldCheckpoint<&S> {
        self.checkpoint_owner_state(&self.state)
    }

    /// Restore a state-specific Level ownership projection while retaining
    /// the existing executable state and its immutable source adapters.
    /// The callback must use an atomic prepare/commit like native Level
    /// recovery: rejected projections leave the game and World untouched.
    pub fn restore_owner_state<T, E>(
        &mut self,
        snapshot: WorldCheckpoint<T>,
        restore_level: impl FnOnce(&mut S, T, u64) -> Result<(), E>,
    ) -> Result<(), WorldOwnersRestoreError<E>> {
        self.validate_owner_checkpoint(&snapshot)
            .map_err(WorldOwnersRestoreError::InvalidCheckpoint)?;
        let (clock, state) = snapshot.split_state();
        restore_level(&mut self.state, state, clock.tick)
            .map_err(WorldOwnersRestoreError::State)?;
        self.commit_owner_checkpoint(clock);
        Ok(())
    }

    /// All worlds in a host checkpoint are validated before the first
    /// Level or RNG commit. This never samples the original random stream.
    pub fn validate_owner_checkpoint<T>(
        &self, snapshot: &WorldCheckpoint<T>,
    ) -> Result<(), &'static str> {
        if snapshot.schema_version != 1 ||
            snapshot.id != self.id ||
            snapshot.fixed_step_seconds.map(f32::to_bits) !=
                self.fixed_step_seconds.map(f32::to_bits) ||
            snapshot.fixed_step_seconds.is_some_and(|seconds|
                !seconds.is_finite() || seconds <= 0.0
            ) ||
            snapshot.measurements.ticks != snapshot.tick ||
            snapshot.measurements.sampled_ticks > snapshot.tick ||
            snapshot.measurements.sampled_failed_steps >
                snapshot.measurements.failed_steps ||
            snapshot.unity_random_state.as_ref()
                .is_some_and(|random| !random.valid_recovery())
        {
            return Err("native World ownership checkpoint disagrees with source identity or clock");
        }
        Ok(())
    }

    /// Infallible World clock commit only after the parent has staged the
    /// state-specific gameplay owners. The envelope contains no new state.
    pub fn commit_owner_checkpoint(&mut self, snapshot: WorldCheckpoint<()>) {
        self.random = RandomStream::new(snapshot.random_state);
        if let Some(unity) = snapshot.unity_random_state { self.random.unity = unity; }
        self.fixed_step_seconds = snapshot.fixed_step_seconds;
        self.tick = snapshot.tick;
        self.episode_revision = snapshot.episode_revision;
        self.failed = snapshot.failed;
        self.measurements = snapshot.measurements;
    }

    fn from_checkpoint(snapshot: WorldCheckpoint<S>) -> Result<Self, &'static str> {
        if snapshot.schema_version != 1 ||
            snapshot.fixed_step_seconds.is_some_and(|seconds|
                !seconds.is_finite() || seconds <= 0.0) ||
            snapshot.measurements.ticks != snapshot.tick ||
            snapshot.measurements.sampled_ticks > snapshot.tick ||
            snapshot.measurements.sampled_failed_steps > snapshot.measurements.failed_steps ||
            snapshot.unity_random_state.as_ref()
                .is_some_and(|random| !random.valid_recovery())
        {
            return Err("invalid native fixed-step World checkpoint");
        }
        Ok(Self {
            id: snapshot.id,
            state: snapshot.state,
            random: {
                let mut random = RandomStream::new(snapshot.random_state);
                if let Some(unity) = snapshot.unity_random_state { random.unity = unity; }
                random
            },
            fixed_step_seconds: snapshot.fixed_step_seconds,
            tick: snapshot.tick,
            episode_revision: snapshot.episode_revision,
            failed: snapshot.failed,
            measurements: snapshot.measurements,
        })
    }

    /// Explicit episode reset clears a failed/finished world; simply calling
    /// step again after an error is intentionally prohibited.
    pub fn reset_episode(&mut self, seed: u64, state: S) -> Result<(), &'static str> {
        // Check the identity before replacing any state. A restored World can
        // legitimately be at the end of the revision range.
        let revision = self.episode_revision.checked_add(1)
            .ok_or("native world episode identity exhausted")?;
        self.state = state;
        self.random = RandomStream::new(seed);
        self.tick = 0;
        self.episode_revision = revision;
        self.failed = false;
        self.measurements = Measurements::default();
        Ok(())
    }
}

/// Rules are implemented once in the shared game crate. The exact same type
/// must be linked into the graphical client and the headless worker.
pub trait GameRules<S> {
    type Error;

    // Rules are shared and stateless; all mutable world scratch/state must be
    // owned by World<S> so independent worlds can run in parallel.
    fn step(
        &self,
        world: &mut World<S>,
        decisions: &[Decision],
        dt_seconds: f32,
    ) -> Result<StepCounts, Self::Error>;

    /// A normal terminal episode is not a failed world. The scheduler
    /// must stop advancing it until the owner explicitly resets it.
    /// Physics-only worlds can use the default never-completed rule.
    fn is_complete(&self, _world: &World<S>) -> bool { false }
}

#[derive(Debug)]
pub enum StepError<E> {
    MissingWorld { index: usize },
    FailedWorld { id: WorldId },
    CompletedWorld { id: WorldId },
    ClockExhausted { id: WorldId },
    Rules { id: WorldId, source: E },
    /// A parallel worker panicked after its World may have been partially
    /// mutated. The scheduler retires every World in that batch before
    /// returning this error; each must be reset before further stepping.
    WorkerPanicked { id: WorldId },
}

/// Work assigned to one CPU worker in an independent simulation window.
/// Counters are aggregated after the worker finishes, without per-tick locks
/// or per-step trace allocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParallelWorkerMeasurements {
    pub arenas: usize,
    pub ticks: u64,
    pub integrated_bodies: u64,
    pub narrowphase_tests: u64,
    /// Whole worker wall time; sampled once per window, including queue
    /// claims but not aggregation on the caller thread.
    pub wall_elapsed: Duration,
}

impl ParallelWorkerMeasurements {
    fn from_report(
        arenas: usize, measurements: &Measurements, wall_elapsed: Duration,
    ) -> Self {
        Self {
            arenas, ticks: measurements.ticks,
            integrated_bodies: measurements.integrated_bodies,
            narrowphase_tests: measurements.narrowphase_tests,
            wall_elapsed,
        }
    }
}

/// Results for a bounded independent rollout window. A failed world is
/// marked failed by the same step implementation used in serial mode; other
/// worlds continue. The caller must reset failed worlds explicitly.
#[derive(Debug)]
pub struct ParallelWindow<E> {
    pub measurements: Measurements,
    pub failed_worlds: Vec<StepError<E>>,
    pub skipped_failed_worlds: usize,
    /// Worlds that finished normally (or were already complete) in
    /// this window; no failed-step measurement is recorded for them.
    pub completed_worlds: usize,
    /// Actual host wall elapsed, including worker startup and decision
    /// generation. Unlike summed per-step timings, this measures observed
    /// multi-core throughput for this specific window.
    pub wall_elapsed: Duration,
    /// Work completed by each worker, in worker-creation order; includes
    /// completed or already-failed arenas with zero successful ticks.
    pub worker_loads: Vec<ParallelWorkerMeasurements>,
}

impl<E> ParallelWindow<E> {
    pub fn steps_per_second(&self) -> Option<f64> {
        let seconds = self.wall_elapsed.as_secs_f64();
        if seconds == 0.0 { return None; }
        Some(self.measurements.ticks as f64 / seconds)
    }
}

impl<E> Default for ParallelWindow<E> {
    fn default() -> Self {
        Self {
            measurements: Measurements::default(),
            failed_worlds: Vec::new(),
            skipped_failed_worlds: 0,
            completed_worlds: 0,
            wall_elapsed: Duration::ZERO,
            worker_loads: Vec::new(),
        }
    }
}

type WindowWorkerOutcome<E> = std::thread::Result<(
    ParallelWindow<E>, usize, Duration,
)>;

/// The completed physics phase after one model inference batch. Worker
/// errors identify their actual world index; parallel execution does not
/// pretend its successful worlds form a serial prefix.
#[derive(Debug)]
pub struct ParallelSelectedStep<E> {
    pub worlds_stepped: usize,
    pub failed_worlds: Vec<(usize, StepError<E>)>,
    /// Populated by detailed APIs; empty in the aggregate-only hot path.
    pub worker_loads: Vec<ParallelWorkerMeasurements>,
    /// Sum of worker wall durations, including overlap. Hot rollout callers
    /// can aggregate this without retaining a per-worker vector each tick.
    pub worker_wall_elapsed: Duration,
    /// Number of parallel CPU workers (not including the source-ordered
    /// Stage-identity lane). One denotes serial execution.
    pub parallel_workers: usize,
    /// This successful batch assigned at most one active arena per worker
    /// without taking a secondary arena-claim mutex.
    pub direct_dispatch: bool,
    /// Live arenas stepped on the Stage-identity lane.
    pub serialized_arenas: usize,
}

/// Full scheduler checkpoint: the fixed timestep, sampling policy, lifetime
/// measurements and EACH World<S> are restored atomically. Runtime worker
/// threads and empty action buffers are deliberately recreated lazily; they
/// contain no authoritative game state and are never replay substitutes.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationCheckpoint<S> {
    schema_version: u32,
    dt_seconds: f32,
    sample_every: Option<NonZeroU32>,
    measurements: Measurements,
    worlds: Vec<WorldCheckpoint<S>>,
}

/// A single world scheduler defaults to the cheapest serial path. Long
/// independent rollout windows and model-batched physics reuse one bounded,
/// lazily initialized CPU pool across rounds. One-world dispatch stays inline.
pub struct Simulation<S, R: GameRules<S>> {
    rules: R,
    worlds: Vec<World<S>>,
    dt_seconds: f32,
    sample_every: Option<NonZeroU32>,
    measurements: Measurements,
    // Shared by model-batched ticks and independent long-window rollouts.
    // Rebuilt only if the explicit worker allocation changes.
    physics_pool: Option<(usize, rayon::ThreadPool)>,
    /// One reusable decision buffer per logical rollout worker; these
    /// persist across windows even when Rayon's physical thread changes.
    /// Model-batched inference retains its own separate action buffers.
    window_action_buffers: Vec<Vec<Decision>>,
    /// Reuse the outer worker-result allocation across rollout windows.
    window_worker_outcomes: Vec<WindowWorkerOutcome<R::Error>>,
    // Temporary merge rows are reused across model-batched fixed ticks.
    // Nothing from this aggregation belongs to a gameplay checkpoint.
    physics_worker_aggregates: Vec<(Measurements, usize, Duration)>,
    // Rayon fold outcomes retain their collection allocation across ticks.
    physics_worker_outcomes: Vec<(
        Option<usize>, Measurements, usize, Vec<(usize, StepError<R::Error>)>, Duration,
    )>,
}

impl<S, R: GameRules<S>> Simulation<S, R> {
    /// The fixed timestep is explicit; do not silently assume Unity's
    /// project-wide fixedDeltaTime is unchanged.
    pub fn new(rules: R, dt_seconds: f32) -> Result<Self, &'static str> {
        if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
            return Err("fixed-step seconds must be finite and positive");
        }
        Ok(Self {
            rules,
            worlds: Vec::new(),
            dt_seconds,
            sample_every: None,
            measurements: Measurements::default(),
            physics_pool: None,
            window_action_buffers: Vec::new(),
            window_worker_outcomes: Vec::new(),
            physics_worker_aggregates: Vec::new(),
            physics_worker_outcomes: Vec::new(),
        })
    }

    /// Reserve one persistent physics pool per Simulation, without leaking
    /// workers across unrelated experiments or the headless model backend.
    /// A new pool is fully constructed before replacing the current one.
    fn ensure_physics_pool(&mut self, workers: usize) -> Result<(), &'static str> {
        // Windows can request fewer workers as arenas become inactive.
        // Retain the largest pool already created instead of tearing down
        // and recreating persistent threads on each smaller window.
        if self.physics_pool.as_ref().is_some_and(|(capacity, _)| *capacity >= workers) {
            return Ok(());
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .map_err(|_| "unable to initialize native physics worker pool")?;
        self.physics_pool = Some((workers, pool));
        Ok(())
    }

    /// One consistent read-only checkpoint of the SAME world's real state
    /// used for rendering, multiplayer, training and evaluation. No model,
    /// game, or hidden network state is inferred by this scheduler.
    pub fn checkpoint(&self) -> SimulationCheckpoint<&S> {
        SimulationCheckpoint {
            schema_version: 1,
            dt_seconds: self.dt_seconds,
            sample_every: self.sample_every,
            measurements: self.measurements,
            worlds: self.worlds.iter().map(World::checkpoint).collect(),
        }
    }

    /// Restore one complete simulation with the existing stateless GameRules
    /// implementation. The caller must also restore any outer host state
    /// (durable HiveMind connection, resident policy, client presentation)
    /// at the SAME checkpoint boundary before accepting new commands.
    fn restored_worlds(
        items: Vec<WorldCheckpoint<S>>,
        aggregate: Measurements,
    ) -> Result<Vec<World<S>>, &'static str> {
        let mut worlds = Vec::with_capacity(items.len());
        let mut identities = HashSet::with_capacity(items.len());
        let mut active_ticks = 0u64;
        for item in items {
            let world = World::from_checkpoint(item)?;
            if !identities.insert(world.id) {
                return Err("duplicate World ID in native Simulation checkpoint");
            }
            active_ticks = active_ticks.checked_add(world.measurements.ticks)
                .ok_or("native Simulation checkpoint tick count overflow")?;
            worlds.push(world);
        }
        // Current episodes may have fewer steps than the lifetime
        // cumulative counters because reset_episode intentionally zeros
        // world-local telemetry; the reverse can never be authoritative.
        if active_ticks > aggregate.ticks {
            return Err("native Simulation checkpoint omits cumulative steps");
        }
        Ok(worlds)
    }

    /// Host startup first reconstructs the original approved world layout
    /// and GameRules. Restoration must not replace those source identities
    /// with unrelated IDs, world counts or physics clocks. Validate every
    /// member and prepare ALL restored state before the first mutation.
    pub fn restore_checkpoint(
        &mut self, snapshot: SimulationCheckpoint<S>,
    ) -> Result<(), &'static str> {
        if snapshot.schema_version != 1 ||
            snapshot.dt_seconds.to_bits() != self.dt_seconds.to_bits() ||
            snapshot.worlds.len() != self.worlds.len() ||
            snapshot.worlds.iter().zip(self.worlds.iter()).any(|(incoming, source)|
                incoming.id != source.id ||
                incoming.fixed_step_seconds.map(f32::to_bits) !=
                    source.fixed_step_seconds.map(f32::to_bits))
        {
            return Err("native checkpoint differs from the authored World identities or timestep");
        }
        let worlds = Self::restored_worlds(snapshot.worlds, snapshot.measurements)?;
        self.worlds = worlds;
        self.sample_every = snapshot.sample_every;
        self.measurements = snapshot.measurements;
        // Worker lanes and decisions are transient. They must not retain
        // pre-restore actions or be mistaken for persisted game ownership.
        self.physics_pool = None;
        self.window_action_buffers.clear();
        self.window_worker_outcomes.clear();
        self.physics_worker_aggregates.clear();
        self.physics_worker_outcomes.clear();
        Ok(())
    }

    pub fn set_timing_sample_period(&mut self, every: Option<NonZeroU32>) {
        self.sample_every = every;
    }

    /// Borrow the authoritative configuration without exposing mutation.
    pub fn rules(&self) -> &R { &self.rules }

    /// Common sampling policy for per-world step timing and the host's
    /// batched rollout timings. None disables both timing paths.
    pub fn timing_sample_period(&self) -> Option<NonZeroU32> {
        self.sample_every
    }

    pub fn world_fixed_step_seconds(&self, index: usize) -> Option<f32> {
        self.worlds.get(index).map(|world| world.fixed_step_seconds.unwrap_or(self.dt_seconds))
    }

    /// An imported Level keeps its authored clock across episode resets.
    pub fn add_world_with_fixed_step(&mut self, mut world: World<S>, seconds: f32)
        -> Result<usize, &'static str>
    {
        if !seconds.is_finite() || seconds <= 0.0 {
            return Err("fixed-step seconds must be finite and positive");
        }
        world.fixed_step_seconds = Some(seconds);
        self.add_world(world)
    }

    /// Register an authored cohort with one identity check per World.
    /// Validate the entire cohort before changing the Simulation so a bad
    /// timestep or duplicate ID cannot leave a partially registered batch.
    pub fn add_worlds_with_fixed_steps(
        &mut self,
        worlds: impl IntoIterator<Item = (World<S>, f32)>,
    ) -> Result<std::ops::Range<usize>, &'static str> {
        let mut ids: HashSet<WorldId> = self.worlds.iter().map(|world| world.id).collect();
        if ids.len() != self.worlds.len() {
            return Err("world IDs must be unique within a simulation");
        }
        let mut prepared = Vec::new();
        for (mut world, seconds) in worlds {
            if !seconds.is_finite() || seconds <= 0.0 {
                return Err("fixed-step seconds must be finite and positive");
            }
            if !ids.insert(world.id) {
                return Err("world IDs must be unique within a simulation");
            }
            world.fixed_step_seconds = Some(seconds);
            prepared.push(world);
        }
        let start = self.worlds.len();
        self.worlds.extend(prepared);
        Ok(start..self.worlds.len())
    }

    pub fn add_world(&mut self, world: World<S>) -> Result<usize, &'static str> {
        if self.worlds.iter().any(|existing| existing.id == world.id) {
            return Err("world IDs must be unique within a simulation");
        }
        let index = self.worlds.len();
        self.worlds.push(world);
        Ok(index)
    }

    pub fn world(&self, index: usize) -> Option<&World<S>> {
        self.worlds.get(index)
    }

    /// Access one owned world between simulation steps or parallel
    /// windows. The mutable borrow prevents concurrent scheduler work
    /// and lets a connection-owned transport apply/acknowledge pending
    /// Hive Mind retirements or refresh game adapters without process
    /// globals. Do not mutate physics mid-step or bypass reset semantics.
    pub fn world_mut(&mut self, index: usize) -> Option<&mut World<S>> {
        self.worlds.get_mut(index)
    }

    pub fn world_count(&self) -> usize {
        self.worlds.len()
    }

    /// Reset in place to avoid recreating world storage on every episode.
    pub fn reset_world(&mut self, index: usize, seed: u64, state: S) -> Result<(), &'static str> {
        let world = self.worlds.get_mut(index).ok_or("missing world index")?;
        world.reset_episode(seed, state)
    }

    pub fn measurements(&self) -> Measurements {
        self.measurements
    }

    /// Called only after the outer host validated the cumulative step
    /// counts against each staged World and committed the complete cohort.
    /// Worker-local action buffers and physical thread scheduling are
    /// transient; neither is replayed as authoritative game state.
    pub fn commit_recovered_measurements(&mut self, cumulative: Measurements) {
        self.measurements = cumulative;
        self.physics_pool = None;
        self.window_action_buffers.clear();
        self.window_worker_outcomes.clear();
        self.physics_worker_aggregates.clear();
        self.physics_worker_outcomes.clear();
    }

    pub fn step_world(
        &mut self,
        index: usize,
        decisions: &[Decision],
    ) -> Result<StepCounts, StepError<R::Error>> {
        let world = self.worlds
            .get_mut(index)
            .ok_or(StepError::MissingWorld { index })?;
        step_one(
            &self.rules, self.dt_seconds, self.sample_every,
            world, decisions, &mut self.measurements, false,
        )
    }

    /// Execute one already-validated model decision batch through the
    /// authoritative game rules. `active_worlds` controls scheduling;
    /// an active arena with an empty decision row advances without an AI
    /// action. All arenas keep unique mutable ownership. Model inference
    /// and durable delivery stay with the caller and never run on workers.
    pub fn step_selected_worlds_parallel(
        &mut self,
        actions: &[Vec<Decision>],
        active_worlds: &[bool],
        worker_count: NonZeroUsize,
    ) -> Result<ParallelSelectedStep<R::Error>, &'static str>
    where
        S: Send,
        R: Sync,
        R::Error: Send,
    {
        self.step_selected_worlds_partitioned(
            actions, active_worlds, worker_count, &[],
        )
    }

    /// The source Stage allocator is globally ordered across independent
    /// Levels. The sorted list names worlds allowed to create new Stage
    /// identities during the upcoming tick; only those worlds must execute
    /// serially in canonical index order. All other worlds may still run
    /// concurrently without changing the allocation stream.
    ///
    /// The caller must establish this set from *actual* current gameplay
    /// capabilities before the model batch is dispatched, not infer it from
    /// the absence of a policy decision. Failed worlds are still reported
    /// by their original indices; no partial batch is a valid trajectory.
    pub fn step_selected_worlds_partitioned(
        &mut self,
        actions: &[Vec<Decision>],
        active_worlds: &[bool],
        worker_count: NonZeroUsize,
        serialized_indices: &[usize],
    ) -> Result<ParallelSelectedStep<R::Error>, &'static str>
    where
        S: Send,
        R: Sync,
        R::Error: Send,
    {
        self.step_selected_worlds_partitioned_with_summary(
            actions, active_worlds, worker_count, serialized_indices, false,
        )
    }

    /// Summary variant for per-tick rollout loops that consume only aggregate
    /// worker time. It avoids building the diagnostic per-worker result vector.
    pub fn step_selected_worlds_partitioned_summary(
        &mut self,
        actions: &[Vec<Decision>],
        active_worlds: &[bool],
        worker_count: NonZeroUsize,
        serialized_indices: &[usize],
    ) -> Result<ParallelSelectedStep<R::Error>, &'static str>
    where
        S: Send,
        R: Sync,
        R::Error: Send,
    {
        self.step_selected_worlds_partitioned_with_summary(
            actions, active_worlds, worker_count, serialized_indices, true,
        )
    }

    fn step_selected_worlds_partitioned_with_summary(
        &mut self,
        actions: &[Vec<Decision>],
        active_worlds: &[bool],
        worker_count: NonZeroUsize,
        serialized_indices: &[usize],
        aggregate_only: bool,
    ) -> Result<ParallelSelectedStep<R::Error>, &'static str>
    where
        S: Send,
        R: Sync,
        R::Error: Send,
    {
        if actions.len() != self.worlds.len() ||
            active_worlds.len() != self.worlds.len() {
            return Err("parallel action count must match registered worlds");
        }
        if serialized_indices.windows(2).any(|pair| pair[0] >= pair[1]) ||
            serialized_indices.last().is_some_and(|&index| index >= self.worlds.len())
        {
            return Err("serialized world indices must be sorted, unique and in range");
        }
        let mut report = ParallelSelectedStep {
            worlds_stepped: 0,
            failed_worlds: Vec::new(),
            worker_loads: Vec::new(),
            worker_wall_elapsed: Duration::ZERO,
            parallel_workers: 0,
            direct_dispatch: false,
            serialized_arenas: 0,
        };
        let scheduled = active_worlds.iter().filter(|&&active| active).count();
        if scheduled == 0 { return Ok(report); }
        if scheduled as u128 > u128::from(u64::MAX - self.measurements.ticks) {
            return Err("native Simulation tick count exhausted");
        }
        // The validated serialized list is usually much smaller than the
        // arena cohort. Count only its active entries after counting all
        // scheduled worlds, avoiding a second full-cohort scan and search.
        let serialized_active = serialized_indices.iter()
            .filter(|&&index| active_worlds[index]).count();
        let parallel_count = scheduled - serialized_active;
        let workers = worker_count.get().min(parallel_count);
        // An arena allocation is stable across episode resets, whereas the
        // number of active arenas is not. Keep the pool at the smaller of the
        // requested CPU limit and registered worlds, rebuilding only if that
        // allocation changes, not each time an episode completes.
        // Initialize before stepping any world so failure cannot partially
        // apply a model batch.
        let pool_size = worker_count.get().min(self.worlds.len());
        if workers > 1 {
            self.ensure_physics_pool(pool_size)?;
        }
        let rules = &self.rules;
        let dt = self.dt_seconds;
        let sample = self.sample_every;
        if workers <= 1 {
            // With one available worker, preserve full source step order
            // including first-error semantics. Avoid creating any threads.
            let started = Instant::now();
            let mut measurements = Measurements::default();
            let mut arenas = 0;
            for (index, ((world, action), active)) in self.worlds.iter_mut()
                .zip(actions).zip(active_worlds).enumerate() {
                if !*active { continue; }
                arenas += 1;
                report.serialized_arenas += usize::from(
                    serialized_indices.binary_search(&index).is_ok());
                if let Err(error) = step_selected_world(
                    rules, dt, sample, world, action, &mut measurements, false,
                ) {
                    report.failed_worlds.push((index, error));
                    break;
                }
            }
            report.worlds_stepped = measurements.ticks as usize;
            report.parallel_workers = 1;
            let worker_elapsed = started.elapsed();
            report.worker_wall_elapsed += worker_elapsed;
            if !aggregate_only {
                report.worker_loads.push(ParallelWorkerMeasurements::from_report(
                    arenas, &measurements, worker_elapsed,
                ));
            }
            self.measurements.merge(&measurements);
            return Ok(report);
        }

        // First process the few identity-sensitive Levels in their exact
        // source order. The remaining Levels do not allocate Stage IDs,
        // so their own tick ordering can safely differ from these Levels.
        if !serialized_indices.is_empty() {
            let started = Instant::now();
            let mut measurements = Measurements::default();
            for &index in serialized_indices {
                if !active_worlds[index] { continue; }
                report.serialized_arenas += 1;
                let world = &mut self.worlds[index];
                if let Err(error) = step_selected_world(
                    rules, dt, sample, world, &actions[index], &mut measurements,
                    false,
                ) {
                    report.failed_worlds.push((index, error));
                    break;
                }
            }
            report.worlds_stepped += measurements.ticks as usize;
            let worker_elapsed = started.elapsed();
            report.worker_wall_elapsed += worker_elapsed;
            if !aggregate_only {
                report.worker_loads.push(ParallelWorkerMeasurements::from_report(
                    report.serialized_arenas, &measurements, worker_elapsed,
                ));
            }
            self.measurements.merge(&measurements);
            if !report.failed_worlds.is_empty() {
                // No unsafe resumption of a partially failed batch.
                // Non-sensitive worlds are still at the previous tick.
                report.parallel_workers = 1;
                return Ok(report);
            }
        }

        let pool = &self.physics_pool.as_ref()
            .expect("multi-worker physics pool initialized above").1;
        report.direct_dispatch = parallel_count == workers;
        if aggregate_only && pool.current_num_threads() <= u128::BITS as usize {
            // The rollout hot path needs only totals. Reduce worker-local
            // results directly instead of allocating one outcome record per
            // Rayon fold task and then merging that temporary Vec by worker.
            // Two bitsets retain the exact distinct-worker and duplicate-
            // assignment facts needed for the public summary counters.
            let summary = std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| {
                    pool.install(|| {
                        self.worlds.par_iter_mut().zip(actions.par_iter())
                            .zip(active_worlds.par_iter()).enumerate()
                            .filter_map(|(index, ((world, action), active))| {
                                if !*active ||
                                    serialized_indices.binary_search(&index).is_ok() {
                                    None
                                } else {
                                    Some((index, world, action.as_slice()))
                                }
                            })
                            .fold(
                                || (0u128, 0u128, Measurements::default(),
                                    Vec::new(), Instant::now()),
                                |(mut worker_mask, mut duplicate_mask,
                                    mut measurements, mut failures, started),
                                    (index, world, action)| {
                                    let worker = rayon::current_thread_index()
                                        .expect("native physics task ran outside worker pool");
                                    let bit = 1u128 << worker;
                                    if worker_mask & bit != 0 {
                                        duplicate_mask |= bit;
                                    }
                                    worker_mask |= bit;
                                    if let Err(error) = step_selected_world(
                                        rules, dt, sample, world, action,
                                        &mut measurements, false,
                                    ) {
                                        failures.push((index, error));
                                    }
                                    (worker_mask, duplicate_mask, measurements,
                                        failures, started)
                                },
                            )
                            .map(|(worker_mask, duplicate_mask, measurements,
                                failures, started)| {
                                (worker_mask, duplicate_mask, measurements,
                                    failures, started.elapsed())
                            })
                            .reduce(
                                || (0, 0, Measurements::default(), Vec::new(),
                                    Duration::ZERO),
                                |(left_mask, left_duplicates, mut left_measurements,
                                    mut left_failures, left_elapsed),
                                    (right_mask, right_duplicates, right_measurements,
                                    right_failures, right_elapsed)| {
                                    let overlap = left_mask & right_mask;
                                    left_measurements.merge(&right_measurements);
                                    left_failures.extend(right_failures);
                                    (left_mask | right_mask,
                                        left_duplicates | right_duplicates | overlap,
                                        left_measurements, left_failures,
                                        left_elapsed + right_elapsed)
                                },
                            )
                    })
                }),
            );
            let (worker_mask, duplicate_mask, measurements, failures,
                worker_elapsed) =
                match summary {
                    Ok(summary) => summary,
                    Err(_) => {
                        // Only selected worlds could have been mutated by
                        // this batch. Unselected arenas remain independent.
                        for (index, world) in self.worlds.iter_mut().enumerate() {
                            if !active_worlds[index] { continue; }
                            world.failed = true;
                            report.failed_worlds.push((index,
                                StepError::WorkerPanicked { id: world.id }));
                        }
                        return Ok(report);
                    }
                };
            report.parallel_workers = worker_mask.count_ones() as usize;
            report.direct_dispatch &= duplicate_mask == 0;
            report.worlds_stepped += measurements.ticks as usize;
            report.worker_wall_elapsed += worker_elapsed;
            report.failed_worlds.extend(failures);
            self.measurements.merge(&measurements);
            report.failed_worlds.sort_unstable_by_key(|(index, _)| *index);
            return Ok(report);
        }
        // Rayon already owns a persistent, bounded work-stealing queue.
        // Iterating disjoint world/action slices in parallel removes BOTH
        // the temporary Vec of direct-dispatch jobs and the old per-arena
        // claim mutex for large heterogeneous model batches. fold() retains
        // worker-local measurements and error vectors across consecutive
        // claims, so the common successful step does not allocate or lock.
        // This stays exclusively on the shared physics path: game and
        // training cannot drift into different collision implementations.
        let outcome_buffer = &mut self.physics_worker_outcomes;
        outcome_buffer.clear();
        let outcome_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pool.install(|| {
                let outcomes = self.worlds.par_iter_mut().zip(actions.par_iter())
                    .zip(active_worlds.par_iter()).enumerate()
                    .filter_map(|(index, ((world, action), active))| {
                        if !*active || serialized_indices.binary_search(&index).is_ok() {
                            None
                        } else {
                            Some((index, world, action.as_slice()))
                        }
                    })
                    .fold(
                        || (rayon::current_thread_index(),
                            Measurements::default(), 0_usize, Vec::new(),
                            Instant::now()),
                        |(worker, mut measurements, arenas, mut failures, started),
                            (index, world, action)| {
                            if let Err(error) = step_selected_world(
                                rules, dt, sample, world, action, &mut measurements,
                                false,
                            ) {
                                failures.push((index, error));
                            }
                            (worker, measurements, arenas + 1, failures, started)
                        },
                    )
                    .map(|(worker, measurements, arenas, failures, started)|
                        (worker, measurements, arenas, failures, started.elapsed()));
                outcome_buffer.par_extend(outcomes);
            })
        }));
        match outcome_result {
            Ok(()) => {}
            Err(_) => {
                // A worker panic may have left selected worlds partly
                // mutated. Retire the whole selected batch, preserving worlds
                // that were never dispatched.
                for (index, world) in self.worlds.iter_mut().enumerate() {
                    if !active_worlds[index] { continue; }
                    world.failed = true;
                    report.failed_worlds.push((index,
                        StepError::WorkerPanicked { id: world.id }));
                }
                return Ok(report);
            }
        }
        // Rayon's fold may split one physical worker into several tasks.
        // Merge by its actual pool thread index after all workers join so
        // measurements remain one entry per contributing CPU worker.
        let per_worker = &mut self.physics_worker_aggregates;
        per_worker.clear();
        per_worker.resize_with(pool.current_num_threads(),
            || (Measurements::default(), 0_usize, Duration::ZERO));
        for (worker, measurements, arenas, mut failures, elapsed) in
            self.physics_worker_outcomes.drain(..) {
            if arenas == 0 { continue; }
            let (aggregate, assigned, duration) =
                &mut per_worker[worker.expect("native physics task ran outside worker pool")];
            aggregate.merge(&measurements);
            *assigned += arenas;
            *duration += elapsed;
            report.failed_worlds.append(&mut failures);
        }
        for (measurements, arenas, elapsed) in per_worker.iter() {
            if *arenas == 0 { continue; }
            // Count contributing OS worker threads, not merely the requested
            // pool size. Direct dispatch means each participating worker
            // actually handled at most one arena this tick.
            report.parallel_workers += 1;
            report.direct_dispatch &= *arenas == 1;
            report.worlds_stepped += measurements.ticks as usize;
            report.worker_wall_elapsed += *elapsed;
            if !aggregate_only {
                report.worker_loads.push(ParallelWorkerMeasurements::from_report(
                    *arenas, measurements, *elapsed,
                ));
            }
            self.measurements.merge(measurements);
        }
        report.failed_worlds.sort_unstable_by_key(|(index, _)| *index);
        Ok(report)
    }

    /// Advance independent arenas for multiple fixed steps per CPU worker.
    /// Each world stays on exactly one worker for the entire window; no
    /// world state, RNG, or mutable game scratch is shared between workers.
    ///
    /// `decide` fills a worker-local reusable decision buffer for the
    /// current world. It must derive actions from real observations/policy
    /// state; the simulation does not invent neural actions. A model-batched
    /// pipeline should use `step_world` or `step_selected_worlds_parallel`
    /// after validating every model row, never infer inside this callback.
    ///
    /// One arena or one requested worker runs inline, with no thread spawn.
    /// Every multi-worker window uses the same persistent pool as the
    /// model-batched path: short windows use bounded disjoint partitions,
    /// while longer heterogeneous arenas use dynamically claimed worlds.
    /// A one-worker window still runs inline without scheduling overhead.
    /// Returns an allocation error before mutating worlds if the persistent
    /// multi-worker pool cannot be created.
    pub fn run_parallel_window<F>(
        &mut self,
        steps_per_world: NonZeroU32,
        worker_count: NonZeroUsize,
        decide: &F,
    ) -> Result<ParallelWindow<R::Error>, &'static str>
    where
        S: Send,
        R: Sync,
        R::Error: Send,
        F: Fn(&World<S>, &mut Vec<Decision>) + Sync,
    {
        let started = Instant::now();
        let mut result = ParallelWindow::default();
        if self.worlds.is_empty() {
            result.wall_elapsed = started.elapsed();
            return Ok(result);
        }
        // Worker-local counters are merged into the lifetime total after
        // dispatch. Reserve the maximum possible window before any mutation.
        let maximum_ticks = self.worlds.len() as u128 * u128::from(steps_per_world.get());
        if maximum_ticks > u128::from(u64::MAX - self.measurements.ticks) {
            return Err("native Simulation window exceeds the remaining tick count");
        }

        let workers = worker_count.get().min(self.worlds.len());
        let steps = steps_per_world.get();
        let dynamic_claims = steps >= 64 && self.worlds.len() > workers;
        if workers > 1 {
            // Reserve workers before any World changes so allocation
            // failure never partially advances this collection window.
            self.ensure_physics_pool(workers)?;
        }
        if self.window_action_buffers.len() < workers {
            self.window_action_buffers.resize_with(workers, Vec::new);
        }
        let rules = &self.rules;
        let dt = self.dt_seconds;
        let sample = self.sample_every;

        if workers == 1 {
            let decisions = &mut self.window_action_buffers[0];
            let mut part = ParallelWindow::default();
            let outcome = std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| run_partition(
                    rules, dt, sample, &mut self.worlds, steps, decide,
                    decisions, &mut part,
                )),
            );
            if outcome.is_err() {
                for world in &mut self.worlds {
                    world.failed = true;
                    part.failed_worlds.push(StepError::WorkerPanicked {
                        id: world.id,
                    });
                }
            }
            part.worker_loads.push(ParallelWorkerMeasurements::from_report(
                self.worlds.len(), &part.measurements, started.elapsed(),
            ));
            self.measurements.merge(&part.measurements);
            part.wall_elapsed = started.elapsed();
            return Ok(part);
        }

        // Dynamic claims balance heterogeneous multi-world workloads; the
        // worker-local decision buffer and full-episode state are never
        // shared. Keep the queue and its lock off short windows.
        let pool = &self.physics_pool.as_ref()
            .expect("multi-worker physics pool initialized above").1;
        // Split field borrows before either Rayon closure: the physical
        // worlds and reusable action storage have disjoint owners.
        let action_buffers = &mut self.window_action_buffers[..workers];
        let outcome_buffer = &mut self.window_worker_outcomes;
        outcome_buffer.clear();
        if dynamic_claims {
            let pending = Mutex::new(self.worlds.iter_mut());
            let work = |decisions: &mut Vec<Decision>| {
                let worker_started = Instant::now();
                let mut report = ParallelWindow::default();
                let mut assigned = 0;
                loop {
                    let next = pending.lock()
                        .expect("native arena queue poisoned").next();
                    let Some(world) = next else { break };
                    assigned += 1;
                    run_partition(
                        rules, dt, sample,
                        std::slice::from_mut(world), steps, decide, decisions,
                        &mut report,
                    );
                }
                (report, assigned, worker_started.elapsed())
            };
            // Rayon keeps the bounded OS threads across all subsequent
            // rollout windows and also serves model-batched physics.
            // Every worker owns a reusable action buffer for its claimed
            // arena sequence; only claims take the short queue mutex.
            pool.install(|| action_buffers.par_iter_mut().map(|decisions| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                        work(decisions)))
                }).collect_into_vec(outcome_buffer))
        } else {
            // Disjoint, near-equal contiguous partitions use the existing
            // pool instead of starting up to (workers-1) OS threads on EVERY
            // short collection window. Each partition reuses its own action
            // buffer, and no per-ship or per-world mutex is necessary.
            let base = self.worlds.len() / workers;
            let extras = self.worlds.len() % workers;
            let mut remaining = self.worlds.as_mut_slice();
            let mut chunks = Vec::with_capacity(workers);
            for index in 0..workers {
                let size = base + usize::from(index < extras);
                let (chunk, rest) = remaining.split_at_mut(size);
                chunks.push(chunk);
                remaining = rest;
            }
            pool.install(|| chunks.into_par_iter()
                .zip(action_buffers.par_iter_mut())
                .map(|(chunk, decisions)| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let worker_started = Instant::now();
                        let assigned = chunk.len();
                        let mut report = ParallelWindow::default();
                        run_partition(
                            rules, dt, sample, chunk, steps, decide, decisions,
                            &mut report,
                        );
                        (report, assigned, worker_started.elapsed())
                    }))
                }).collect_into_vec(outcome_buffer))
        }

        let mut panicked = false;
        for outcome in self.window_worker_outcomes.drain(..) {
            match outcome {
                Ok((part, assigned, worker_elapsed)) => {
                    result.worker_loads.push(ParallelWorkerMeasurements::from_report(
                        assigned, &part.measurements, worker_elapsed,
                    ));
                    self.measurements.merge(&part.measurements);
                    result.measurements.merge(&part.measurements);
                    result.skipped_failed_worlds += part.skipped_failed_worlds;
                    result.completed_worlds += part.completed_worlds;
                    result.failed_worlds.extend(part.failed_worlds);
                }
                Err(_) => panicked = true,
            }
        }
        if panicked {
            // A panicking policy or rules callback may have partially
            // mutated its world. Invalidate and report the whole window;
            // callers already handle failed worlds and can reset them.
            for world in &mut self.worlds {
                world.failed = true;
                result.failed_worlds.push(StepError::WorkerPanicked {
                    id: world.id,
                });
            }
        }
        result.wall_elapsed = started.elapsed();
        Ok(result)
    }
}

/// Contain callback failures at the arena boundary. A callback may have
/// mutated its world before unwinding, so it must be reset before reuse.
fn step_selected_world<S, R: GameRules<S>>(
    rules: &R,
    dt: f32,
    sample_every: Option<NonZeroU32>,
    world: &mut World<S>,
    decisions: &[Decision],
    aggregate: &mut Measurements,
    completion_prechecked: bool,
) -> Result<StepCounts, StepError<R::Error>> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        step_one(rules, dt, sample_every, world, decisions, aggregate, completion_prechecked)
    })) {
        Ok(result) => result,
        Err(_) => {
            world.failed = true;
            Err(StepError::WorkerPanicked { id: world.id })
        }
    }
}

/// One authoritative step, independent of serial or partitioned scheduling.
/// The only counters written during the step belong to this world and the
/// single caller-owned aggregate (never contended across threads).
fn step_one<S, R: GameRules<S>>(
    rules: &R,
    dt: f32,
    sample_every: Option<NonZeroU32>,
    world: &mut World<S>,
    decisions: &[Decision],
    aggregate: &mut Measurements,
    completion_prechecked: bool,
) -> Result<StepCounts, StepError<R::Error>> {
    if world.failed {
        return Err(StepError::FailedWorld { id: world.id });
    }
    // run_partition checks before its first tick and after each successful
    // tick, so the next tick in that same window needs no duplicate query.
    if !completion_prechecked && rules.is_complete(world) {
        return Err(StepError::CompletedWorld { id: world.id });
    }
    // Both clocks are persisted. Reject exhaustion before rules can mutate
    // the world, including when the lifetime aggregate spans many episodes.
    if world.tick == u64::MAX || aggregate.ticks == u64::MAX {
        return Err(StepError::ClockExhausted { id: world.id });
    }
    let sampled = sample_every.is_some_and(|period|
        world.tick % u64::from(period.get()) == 0
    );
    let start = if sampled { Some(Instant::now()) } else { None };
    let counts = match rules.step(world, decisions, world.fixed_step_seconds.unwrap_or(dt)) {
        Ok(counts) => counts,
        Err(source) => {
            // Rules may have partially mutated a world. It cannot be stepped
            // again until a caller explicitly resets its episode state.
            world.failed = true;
            let duration = start.map(|instant| instant.elapsed());
            world.measurements.record_failure(duration);
            aggregate.record_failure(duration);
            return Err(StepError::Rules { id: world.id, source });
        }
    };
    world.tick += 1;
    let duration = start.map(|instant| instant.elapsed());
    world.measurements.record(counts, duration);
    aggregate.record(counts, duration);
    Ok(counts)
}

fn run_partition<S, R, F>(
    rules: &R,
    dt: f32,
    sample_every: Option<NonZeroU32>,
    worlds: &mut [World<S>],
    steps: u32,
    decide: &F,
    decisions: &mut Vec<Decision>,
    report: &mut ParallelWindow<R::Error>,
)
where
    R: GameRules<S>,
    F: Fn(&World<S>, &mut Vec<Decision>),
{
    // Reuse action memory and result buffers across every world claimed
    // by this worker; do not allocate a new report for each queue claim.
    for world in worlds {
        // A callback can partially mutate this world before unwinding.
        // Keep the unwind boundary around this world so other arenas can
        // continue and their completed measurements remain available.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if world.failed {
                report.skipped_failed_worlds += 1;
                return;
            }
            if rules.is_complete(world) {
                report.completed_worlds += 1;
                return;
            }
            for _ in 0..steps {
                decisions.clear();
                decide(world, decisions);
                if let Err(error) = step_one(
                    rules, dt, sample_every, world, decisions.as_slice(),
                    &mut report.measurements, true,
                ) {
                    report.failed_worlds.push(error);
                    break;
                }
                if rules.is_complete(world) {
                    report.completed_worlds += 1;
                    break;
                }
            }
        }));
        if outcome.is_err() {
            world.failed = true;
            report.failed_worlds.push(StepError::WorkerPanicked { id: world.id });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct CountingRules;

    impl GameRules<u64> for CountingRules {
        type Error = ();

        fn step(
            &self,
            world: &mut World<u64>,
            decisions: &[Decision],
            _dt_seconds: f32,
        ) -> Result<StepCounts, Self::Error> {
            world.state += 1;
            Ok(StepCounts {
                decisions: decisions.len() as u64,
                active_ships: 1,
                ..StepCounts::default()
            })
        }
    }

    #[test]
    fn worlds_are_independent_and_episode_reset_restarts_only_one() {
        let mut simulation = Simulation::new(CountingRules, 0.02).unwrap();
        simulation.add_world(World::new(WorldId(1), 123, 0)).unwrap();
        simulation.add_world(World::new(WorldId(2), 456, 0)).unwrap();
        simulation.step_world(0, &[]).unwrap();
        simulation.step_world(0, &[]).unwrap();
        simulation.step_world(1, &[]).unwrap();
        assert_eq!(simulation.world(0).unwrap().state, 2);
        assert_eq!(simulation.world(1).unwrap().state, 1);

        simulation.reset_world(0, 123, 0).unwrap();
        assert_eq!(simulation.world(0).unwrap().tick(), 0);
        assert_eq!(simulation.world(1).unwrap().tick(), 1);
        assert_eq!(simulation.measurements().ticks, 3);
        assert_eq!(simulation.world(0).unwrap().measurements().ticks, 0);
        assert_eq!(simulation.world(1).unwrap().measurements().ticks, 1);
    }

    #[test]
    fn independent_parallel_rollout_matches_serial_world_state_and_work() {
        use crate::policy::Action;
        let build = || {
            let mut sim = Simulation::new(CountingRules, 0.02).unwrap();
            for id in 1..=7 {
                sim.add_world(World::new(WorldId(id), id * 100, 0)).unwrap();
            }
            sim
        };
        let mut serial = build();
        let mut parallel = build();
        let decide = |world: &World<u64>, out: &mut Vec<Decision>| {
            out.push(Decision {
                agent_id: world.id.0,
                action: Action::ZERO,
            });
            if world.tick() % 3 == 0 {
                out.push(Decision {
                    agent_id: world.id.0 + 100,
                    action: Action::ZERO,
                });
            }
        };
        let mut actions = Vec::new();
        for index in 0..7 {
            for _ in 0..13 {
                actions.clear();
                decide(serial.world(index).unwrap(), &mut actions);
                serial.step_world(index, &actions).unwrap();
            }
        }

        let report = parallel.run_parallel_window(
            NonZeroU32::new(13).unwrap(),
            NonZeroUsize::new(4).unwrap(),
            &decide,
        ).unwrap();
        assert!(report.failed_worlds.is_empty());
        assert_eq!(report.skipped_failed_worlds, 0);
        assert_eq!(report.measurements, serial.measurements());
        assert_eq!(parallel.measurements(), serial.measurements());
        assert_eq!(report.measurements.ticks, 91);
        assert!(report.steps_per_second().is_some());
        for index in 0..7 {
            let a = serial.world(index).unwrap();
            let b = parallel.world(index).unwrap();
            assert_eq!(a.id, b.id);
            assert_eq!(a.state, b.state);
            assert_eq!(a.tick(), b.tick());
            assert_eq!(a.random.state(), b.random.state());
            assert_eq!(a.measurements(), b.measurements());
        }
    }

    #[test]
    fn parallel_rollout_failures_do_not_advance_failed_arenas() {
        struct FailingRules;
        impl GameRules<u64> for FailingRules {
            type Error = &'static str;

            fn step(
                &self,
                world: &mut World<u64>,
                _: &[Decision],
                _: f32,
            ) -> Result<StepCounts, Self::Error> {
                if world.id.0 == 2 && world.tick() == 2 {
                    return Err("arena failed");
                }
                world.state += 1;
                Ok(StepCounts::default())
            }
        }

        let mut sim = Simulation::new(FailingRules, 0.02).unwrap();
        for id in 1..=3 {
            sim.add_world(World::new(WorldId(id), id * 10, 0)).unwrap();
        }
        let decide = |_: &World<u64>, _: &mut Vec<Decision>| {};
        let report = sim.run_parallel_window(
            NonZeroU32::new(5).unwrap(),
            NonZeroUsize::new(3).unwrap(),
            &decide,
        ).unwrap();
        assert_eq!(report.failed_worlds.len(), 1);
        assert_eq!(report.measurements.ticks, 12);
        assert_eq!(report.measurements.failed_steps, 1);
        assert_eq!(sim.world(1).unwrap().tick(), 2);
        assert!(sim.world(1).unwrap().is_failed());
        assert_eq!(sim.world(0).unwrap().tick(), 5);
        assert_eq!(sim.world(2).unwrap().tick(), 5);

        let next = sim.run_parallel_window(
            NonZeroU32::new(1).unwrap(),
            NonZeroUsize::new(3).unwrap(),
            &decide,
        ).unwrap();
        assert_eq!(next.skipped_failed_worlds, 1);
        assert!(next.failed_worlds.is_empty());
        assert_eq!(sim.world(1).unwrap().tick(), 2);
        assert_eq!(sim.world(0).unwrap().tick(), 6);
        assert_eq!(sim.world(2).unwrap().tick(), 6);
    }

    #[test]
    fn reproducible_world_random_stream_and_no_modulo_bias_path() {
        let mut one = RandomStream::new(987);
        let mut two = RandomStream::new(987);
        for _ in 0..100 {
            let a = one.next_below(12);
            let b = two.next_below(12);
            assert_eq!(a, b);
            assert!(a < 12);
        }
        assert_eq!(one.state(), two.state());
    }
}
