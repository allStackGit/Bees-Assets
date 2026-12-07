//! Shared, source-timed HiveMind command admission for rendered and headless
//! native Levels. The launcher supplies its already authenticated socket
//! worker and setup readiness; no command, hash, socket or game state is
//! owned here. Each entry point uses the same canonical host command owner.
//!
//! Source Unity ScaledTimer fires when elapsed > length, not at equality.
//! Keep a fractional second schedule rather than rounding every 0.25s
//! pulse to a fixed number of steps, which would drift on 0.02s worlds.

use std::collections::HashSet;
use std::io::{self, ErrorKind};

use bees_gameplay::inference::NativePolicyInference;
use bees_gameplay::level_host::{NativeLevelActivationContext,
    NativeLevelNotificationSink, NativeLevelObservationContext};
use bees_gameplay::level_rules::NativeLevelRewardMetadata;
use bees_gameplay::squads::SquadRosterError;
use bees_hivemind::session::SquadLifetime;

use crate::runtime::{NativeHostRuntime, NativeSourceCommandPulse};
use crate::socket_worker::NativeSocketWorker;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NativeSourceScheduleMeasurements {
    /// Initial one-shot callbacks that installed recurring command timers.
    #[serde(default)]
    pub initial_timer_activations: u64,
    /// Real source timer beats, not per-step or per-ship work.
    pub due_beats: u64,
    /// Due beats which had a connected transport and an active Level.
    pub ready_beats: u64,
    /// Beats missed while setup/transport was not ready.
    pub transport_blocked_beats: u64,
    /// Due beats discarded because this Level is inactive or complete.
    pub inactive_level_beats: u64,
    /// Additional periods skipped when a caller advances past a pulse.
    pub skipped_overdue_beats: u64,
    /// Source HiveMind clock initializations after a new episode or an
    /// inactive-to-active Stage transition. The serialized field name is
    /// retained for existing schedule receipts.
    pub episode_clock_resets: u64,
    /// Render frames which did not advance Unity's scaled Level clock.
    #[serde(default)]
    pub rendered_paused_frames: u64,
    /// Render frames blocked before all HiveMind Levels were connected.
    #[serde(default)]
    pub rendered_disconnected_frames: u64,
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceCommandClock {
    revision: u64,
    next_due_tick: u64,
    next_due_seconds: f64,
    #[serde(default)]
    elapsed_seconds: Option<f64>,
    /// Historical checkpoints had already entered the recurring phase.
    #[serde(default)]
    initial_pending: bool,
}

/// Registration and its timer always move together, including append-only
/// runtime enrollment and per-episode reset. The connection still owns
/// all request IDs and the Level owns each SquadLifetime.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceWorldClock {
    level_id: i32,
    fixed_dt: f32,
    clock: Option<SourceCommandClock>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn source_command_ticks(seconds: f64, dt: f32) -> io::Result<u64> {
    if !dt.is_finite() || dt <= 0.0 || !seconds.is_finite() || seconds < 0.0 {
        return Err(invalid("invalid source HiveMind timer configuration"));
    }
    let ticks = (seconds / f64::from(dt)).floor() + 1.0;
    if ticks >= u64::MAX as f64 {
        return Err(invalid("source HiveMind timer exceeds fixed-step clock range"));
    }
    Ok(ticks as u64)
}

/// Per-World source clock and reusable due set, independent of transport.
/// A caller may own one scheduler per native game/trainer session; no
/// scheduler is installed in CombatWorld and pure CPU PPO stays unchanged.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSourceCommandSchedulerCheckpoint {
    schema_version: u32,
    worlds: Vec<SourceWorldClock>,
    measurements: NativeSourceCommandPulse,
    schedule_measurements: NativeSourceScheduleMeasurements,
}

pub struct NativeSourceCommandScheduler {
    worlds: Vec<SourceWorldClock>,
    due_levels: HashSet<i64>,
    measurements: NativeSourceCommandPulse,
    schedule_measurements: NativeSourceScheduleMeasurements,
}

impl NativeSourceCommandScheduler {
    pub fn new(level_ids: &[i32], fixed_dt_by_world: &[f32]) -> io::Result<Self> {
        if fixed_dt_by_world.is_empty() || level_ids.len() != fixed_dt_by_world.len() {
            return Err(invalid("source HiveMind scheduler needs matching nonempty Level registrations"));
        }
        let mut known_levels = HashSet::with_capacity(level_ids.len());
        let mut worlds = Vec::with_capacity(level_ids.len());
        for (&level_id, &fixed_dt) in level_ids.iter().zip(fixed_dt_by_world) {
            if level_id <= 0 || !known_levels.insert(level_id) {
                return Err(invalid("source HiveMind scheduler requires unique positive Level IDs"));
            }
            source_command_ticks(0.25, fixed_dt)?;
            worlds.push(SourceWorldClock { level_id, fixed_dt, clock: None });
        }
        Ok(Self {
            worlds,
            due_levels: HashSet::new(),
            measurements: NativeSourceCommandPulse::default(),
            schedule_measurements: NativeSourceScheduleMeasurements::default(),
        })
    }

    /// Preserve the single Stage clock, including fractional seconds and
    /// skipped/blocked pulses. Re-creating timers from resumed world ticks
    /// would issue the same HiveMind commands twice.
    pub fn recovery_checkpoint(&self) -> NativeSourceCommandSchedulerCheckpoint {
        NativeSourceCommandSchedulerCheckpoint {
            schema_version: 1, worlds: self.worlds.clone(),
            measurements: self.measurements,
            schedule_measurements: self.schedule_measurements,
        }
    }

    pub fn restore_recovery_checkpoint(
        &mut self, saved: NativeSourceCommandSchedulerCheckpoint,
    ) -> io::Result<()> {
        if saved.schema_version != 1 || saved.worlds.len() != self.worlds.len() ||
            saved.worlds.iter().zip(&self.worlds).any(|(prior, current)|
                prior.level_id != current.level_id ||
                prior.fixed_dt.to_bits() != current.fixed_dt.to_bits() ||
                prior.clock.is_some_and(|clock|
                    clock.next_due_tick == 0 || clock.revision == u64::MAX ||
                    !clock.next_due_seconds.is_finite() ||
                    clock.next_due_seconds < 0.0 ||
                    clock.elapsed_seconds.is_some_and(|seconds|
                        !seconds.is_finite() || seconds < 0.0) ||
                    source_command_ticks(clock.next_due_seconds, current.fixed_dt)
                        .map_or(true, |tick| tick != clock.next_due_tick)))
        {
            return Err(invalid("source HiveMind scheduler recovery changed Level clocks"));
        }
        self.worlds = saved.worlds;
        self.measurements = saved.measurements;
        self.schedule_measurements = saved.schedule_measurements;
        self.due_levels.clear();
        Ok(())
    }

    pub fn measurements(&self) -> NativeSourceCommandPulse {
        self.measurements
    }

    pub fn schedule_measurements(&self) -> NativeSourceScheduleMeasurements {
        self.schedule_measurements
    }

    pub fn registered_worlds(&self) -> usize {
        self.worlds.len()
    }

    /// The shared native host can add an independently seeded Level
    /// in-place. Admit its source clock AFTER successful host registration;
    /// all existing worlds preserve their absolute timer deadlines.
    /// No scheduler-side copy of the Level or its commands is created.
    pub fn register_added_world<M, A, B, S>(
        &mut self,
        host: &NativeHostRuntime<M, A, B, S>,
        index: usize,
        level_id: i32,
    ) -> io::Result<()>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        if index != self.worlds.len() ||
            host.simulation().world_count() != index + 1 {
            return Err(invalid("source HiveMind scheduler requires append-only registration"));
        }
        if level_id <= 0 || self.worlds.iter().any(|world| world.level_id == level_id) {
            return Err(invalid("source HiveMind scheduler requires unique positive Level IDs"));
        }
        let fixed_dt = host.simulation().world_fixed_step_seconds(index)
            .ok_or_else(|| invalid("added native Level has no fixed-step clock"))?;
        source_command_ticks(0.25, fixed_dt)?;
        self.worlds.push(SourceWorldClock { level_id, fixed_dt, clock: None });
        Ok(())
    }

    fn ensure_clock(
        &mut self, index: usize, revision: u64, first_delay: i32,
        tick: u64, roster_order: &[SquadLifetime],
    ) -> io::Result<()> {
        if self.worlds[index].clock.is_none_or(|clock| clock.revision != revision) {
            // Validate this source Level's owner once per episode, not on
            // every fixed step. A misplaced registration must not issue
            // a targeting request for another world's SquadLifetime.
            let level_id = i64::from(self.worlds[index].level_id);
            if roster_order.iter().any(|owner| owner.level_id != level_id) {
                return Err(invalid("source HiveMind scheduler Level ID does not match its squads"));
            }
            self.schedule_measurements.episode_clock_resets += 1;
            // Unity SetupHivemind's initial one-shot timer is
            // (InitialDelay - 0.25) followed by recurring quarter seconds.
            // Even a zero initial delay starts at the first timer callback.
            let initial = (f64::from(first_delay.max(0)) - 0.25).max(0.0);
            let fixed_dt = self.worlds[index].fixed_dt;
            let next_due_tick = tick.saturating_add(
                source_command_ticks(initial, fixed_dt)?,
            );
            let origin_seconds = tick as f64 * f64::from(fixed_dt);
            if !origin_seconds.is_finite() {
                return Err(invalid("source HiveMind timer origin overflowed"));
            }
            self.worlds[index].clock = Some(SourceCommandClock {
                revision, next_due_tick,
                next_due_seconds: origin_seconds + initial,
                elapsed_seconds: Some(origin_seconds),
                initial_pending: true,
            });
        }
        Ok(())
    }

    /// Tick one source timer per registered World, then ask the ONE host
    /// command owner to emit requests for due Levels. Transport setup
    /// readiness is passed by the caller; missed beats are not replayed
    /// in a burst after an outage.
    pub fn issue_due<M, A, B, S>(
        &mut self,
        host: &mut NativeHostRuntime<M, A, B, S>,
        worker: &NativeSocketWorker,
        setup_complete: bool,
    ) -> io::Result<()>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        self.issue_due_with_readiness(host, worker.ready(), setup_complete)
    }

    /// The original source clock also drives authenticated offline network
    /// recordings. The replay supplies its recorded setup readiness, while
    /// request identities and actual commands stay in the same native host.
    pub fn issue_due_with_readiness<M, A, B, S>(
        &mut self,
        host: &mut NativeHostRuntime<M, A, B, S>,
        transport_ready: bool,
        setup_complete: bool,
    ) -> io::Result<()>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        self.issue_due_with_level_readiness(host, transport_ready, |_| setup_complete)
    }

    /// Advance the shared Stage clock independently for each Level that has
    /// completed its own server setup. A slower sibling Level must not stall
    /// command timers for already connected Levels.
    pub fn issue_due_with_level_readiness<M, A, B, S>(
        &mut self,
        host: &mut NativeHostRuntime<M, A, B, S>,
        transport_ready: bool,
        level_is_setup: impl FnMut(i64) -> bool,
    ) -> io::Result<()>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        self.issue_due_with_clock(host, transport_ready, level_is_setup, None)
            .map(|_| ())
    }

    /// Advance Unity's ScaledTimer once for the rendered Level frame. The
    /// returned Level IDs are timer callbacks that were ready to dispatch;
    /// callers recording live network play persist this event for playback.
    pub fn issue_rendered_frame<M, A, B, S>(
        &mut self,
        host: &mut NativeHostRuntime<M, A, B, S>,
        worker: &NativeSocketWorker,
        setup_complete: bool,
        delta_seconds: f32,
    ) -> io::Result<Vec<i32>>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        self.issue_rendered_frame_with_level_readiness(
            host, worker, |_| setup_complete, delta_seconds,
        )
    }

    /// Rendered-timer variant with per-Level server setup state. Each Level
    /// advances its scaled timer only while its own setup is accepted.
    pub fn issue_rendered_frame_with_level_readiness<M, A, B, S>(
        &mut self,
        host: &mut NativeHostRuntime<M, A, B, S>,
        worker: &NativeSocketWorker,
        mut level_is_setup: impl FnMut(i64) -> bool,
        delta_seconds: f32,
    ) -> io::Result<Vec<i32>>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        if !delta_seconds.is_finite() || delta_seconds < 0.0 {
            return Err(invalid("rendered HiveMind timer delta must be finite and nonnegative"));
        }
        // Level.Update skips UpdateTimers while paused or disconnected.
        // A zero-delta frame must not drain a callback left overdue by a
        // long prior frame, and a disconnected frame must not age the timer.
        if delta_seconds == 0.0 {
            self.schedule_measurements.rendered_paused_frames += 1;
            return Ok(Vec::new());
        }
        if !worker.ready() {
            self.schedule_measurements.rendered_disconnected_frames += 1;
            return Ok(Vec::new());
        }
        if !self.worlds.iter().any(|world|
            level_is_setup(i64::from(world.level_id)))
        {
            self.schedule_measurements.rendered_disconnected_frames += 1;
            return Ok(Vec::new());
        }
        self.issue_due_with_clock(host, worker.ready(), &mut level_is_setup, Some(delta_seconds))
    }

    fn issue_due_with_clock<M, A, B, S>(
        &mut self,
        host: &mut NativeHostRuntime<M, A, B, S>,
        transport_ready: bool,
        mut level_is_setup: impl FnMut(i64) -> bool,
        rendered_delta: Option<f32>,
    ) -> io::Result<Vec<i32>>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        if host.simulation().world_count() != self.worlds.len() {
            return Err(invalid("source HiveMind scheduler World count changed"));
        }
        self.due_levels.clear();
        for index in 0..self.worlds.len() {
            let world = host.simulation().world(index)
                .ok_or_else(|| invalid("registered native Level disappeared"))?;
            // A Stage that has disabled HiveMind does not have a source
            // command timer. Do not require an initial delay, construct
            // a dormant clock, or consume a quarter-second callback for it.
            match world.state.metadata.source_hivemind_active() {
                Some(false) => {
                    // SetupHivemind cancels its initial and recurring timers.
                    // A later campaign cue must start a fresh initial delay.
                    self.worlds[index].clock = None;
                    continue;
                },
                Some(true) => {},
                None => return Err(invalid("source HiveMind authorization missing from Level")),
            }
            let initial = world.state.metadata.source_hivemind_initial_delay_seconds()
                .ok_or_else(|| invalid("source HiveMind delay missing from Level"))?;
            let level_id = self.worlds[index].level_id;
            let setup_ready = level_is_setup(i64::from(level_id));
            let tick = world.tick();
            self.ensure_clock(index, world.episode_revision(), initial,
                tick, world.state.events.roster().source_order())?;
            let fixed_dt = self.worlds[index].fixed_dt;
            let clock = self.worlds[index].clock.as_mut().expect("initialized source clock");
            // Unity does not advance a Level's timer until that same Level's
            // authenticated setup has completed. Keep its phase untouched
            // while another Level is still connecting.
            if !setup_ready { continue; }
            let elapsed = match rendered_delta {
                Some(delta) => {
                    let current = clock.elapsed_seconds.unwrap_or(
                        tick as f64 * f64::from(fixed_dt),
                    ) + f64::from(delta);
                    if !current.is_finite() {
                        return Err(invalid("rendered HiveMind timer overflowed"));
                    }
                    clock.elapsed_seconds = Some(current);
                    current
                }
                None => {
                    let current = tick as f64 * f64::from(fixed_dt);
                    clock.elapsed_seconds = Some(current);
                    current
                }
            };
            let due = if rendered_delta.is_some() {
                elapsed > clock.next_due_seconds
            } else {
                tick >= clock.next_due_tick
            };
            if due {
                if clock.initial_pending {
                    // The first Unity timer only adds the recurring timer.
                    // Its first command callback occurs after a fresh .25s
                    // interval, beginning on the following Level frame.
                    clock.initial_pending = false;
                    self.schedule_measurements.initial_timer_activations += 1;
                    clock.next_due_seconds = elapsed + 0.25;
                    let next_tick = source_command_ticks(
                        clock.next_due_seconds, fixed_dt,
                    )?;
                    clock.next_due_tick = if rendered_delta.is_some() { next_tick }
                        else { next_tick.max(tick.saturating_add(1)) };
                    continue;
                }
                self.schedule_measurements.due_beats += 1;
                let active = !world.is_failed() && !world.state.events.is_failed() &&
                    !world.state.events.completed() && !world.state.events.was_aborted();
                if transport_ready && active {
                    self.schedule_measurements.ready_beats += 1;
                    self.due_levels.insert(i64::from(level_id));
                } else if !transport_ready {
                    self.schedule_measurements.transport_blocked_beats += 1;
                } else {
                    self.schedule_measurements.inactive_level_beats += 1;
                }
                // Unity's recurring timer subtracts one interval per
                // rendered frame, even when that frame was unusually long.
                // Headless stepping retains the bounded catch-up policy.
                let overdue = (elapsed - clock.next_due_seconds).max(0.0);
                let periods = if rendered_delta.is_some() { 1.0 }
                    else { (overdue / 0.25).floor() + 1.0 };
                self.schedule_measurements.skipped_overdue_beats +=
                    (periods - 1.0).min(u64::MAX as f64) as u64;
                clock.next_due_seconds += periods * 0.25;
                let next_tick = source_command_ticks(
                    clock.next_due_seconds, fixed_dt,
                )?;
                clock.next_due_tick = if rendered_delta.is_some() { next_tick }
                    else { next_tick.max(tick.saturating_add(1)) };
            }
        }
        if !self.due_levels.is_empty() {
            let result = host.issue_due_source_targeting_when_ready(
                transport_ready, usize::MAX, |id| self.due_levels.contains(&id),
            ).map_err(|error| io::Error::other(format!(
                "source HiveMind command pulse: {error:?}",
            )))?;
            self.measurements.eligible += result.eligible;
            self.measurements.issued += result.issued;
            self.measurements.out_of_bounds += result.out_of_bounds;
            self.measurements.home_moves += result.home_moves;
            self.measurements.home_unreachable += result.home_unreachable;
            self.measurements.unauthored_minions += result.unauthored_minions;
            self.measurements.enemy_type_scans += result.enemy_type_scans;
            self.measurements.enemy_type_scan_reuses += result.enemy_type_scan_reuses;
        }
        let mut due_levels: Vec<_> = self.due_levels.iter()
            .filter_map(|id| i32::try_from(*id).ok()).collect();
        due_levels.sort_unstable();
        Ok(due_levels)
    }

    /// Cap a synchronous inference window at the next source command
    /// boundary. Graphical windows are already one fixed tick at a time;
    /// a headless host must use this limit to preserve real-time command
    /// sequencing instead of stepping over the due timer.
    pub fn rounds_until_next_pulse<M, A, B, S>(
        &mut self,
        host: &NativeHostRuntime<M, A, B, S>,
        setup_complete: bool,
    ) -> io::Result<u64>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        self.rounds_until_next_pulse_with_level_readiness(host, |_| setup_complete)
    }

    /// Return the next timer boundary among only Levels whose own server
    /// setup is complete. Unready Levels cannot hold back active siblings.
    pub fn rounds_until_next_pulse_with_level_readiness<M, A, B, S>(
        &mut self,
        host: &NativeHostRuntime<M, A, B, S>,
        mut level_is_setup: impl FnMut(i64) -> bool,
    ) -> io::Result<u64>
    where
        M: NativeLevelRewardMetadata + NativeLevelActivationContext +
            NativeLevelObservationContext,
        A: FnMut(SquadLifetime, i64) -> Result<SquadLifetime, SquadRosterError>,
        B: NativePolicyInference,
        S: NativeLevelNotificationSink,
    {
        if host.simulation().world_count() != self.worlds.len() {
            return Err(invalid("source HiveMind scheduler World count changed"));
        }
        let mut limit = u64::MAX;
        for index in 0..self.worlds.len() {
            let world = host.simulation().world(index)
                .ok_or_else(|| invalid("registered native Level disappeared"))?;
            if world.state.metadata.source_hivemind_active() == Some(false) {
                self.worlds[index].clock = None;
            }
            if world.is_failed() || world.state.events.is_failed() ||
                world.state.events.completed() || world.state.events.was_aborted() ||
                world.state.metadata.source_hivemind_active() != Some(true) {
                continue;
            }
            if !level_is_setup(i64::from(self.worlds[index].level_id)) {
                continue;
            }
            let initial = world.state.metadata.source_hivemind_initial_delay_seconds()
                .ok_or_else(|| invalid("source HiveMind delay missing from Level"))?;
            self.ensure_clock(index, world.episode_revision(), initial,
                world.tick(), world.state.events.roster().source_order())?;
            let due = self.worlds[index].clock.expect("initialized source clock").next_due_tick;
            limit = limit.min(due.saturating_sub(world.tick()).max(1));
        }
        Ok(limit)
    }
}
