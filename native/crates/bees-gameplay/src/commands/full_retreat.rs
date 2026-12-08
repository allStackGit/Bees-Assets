//! Source FullRetreat command: one target WarpGate, participant reservations,
//! exact WarpCollider contact, 3-second tracked movement and 2-second
//! animation-ready polling. Physical warps remain in CombatWorld's normal
//! fixed-step event/reward/retirement path, never in command callbacks.

use super::*;
use bees_sim::combat_world::{CombatEvent, GamePointOrder, WARP_GATE_TYPE};
use std::collections::{HashMap, HashSet};

const WAIT_FOR_WARP_SECONDS: f32 = 2.0;
// Unity ConfigData.ShipTypes: Drone=8, Striker=19. These two retreating
// ship types subtract their existing TSV from the command's earned TSV.
const DRONE_TYPE: u8 = 8;
const STRIKER_TYPE: u8 = 19;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct FullRetreatRun {
    gate_id: i64,
    pub(super) members: Vec<SquadFormationMember>,
    formation: SquadFormationOptions,
    /// Preserves source squad registration order; a ship remains listed
    /// until the next authoritative fixed tick actually retires it.
    participants: Vec<i64>,
    /// Arrival order is local to each command even when several squads
    /// use the same gate. Older checkpoints only stored the contact set.
    #[serde(default)]
    waiting_arrivals: Option<Vec<i64>>,
    warp_poll: ScaledTimer,
    /// An overlap during Execute can register WaitToWarp before Timeout.
    #[serde(default)]
    wait_precedes_timeout: bool,
    /// Warp event settlement is idempotent across delivery boundaries.
    accounted_warps: HashSet<i64>,
    pub(super) earned_tsv: i64,
}

impl FullRetreatRun {
    pub(super) fn restore_imported(
        world: &mut CombatWorld,
        squad: NativeSquadOrder<'_>,
        state: NativeFullRetreatInitialState,
    ) -> Result<Self, GameCommandError> {
        if state.gate_id <= 0 || !squad.formation.valid() ||
            !state.warp_poll.valid_recovery() ||
            (state.warp_poll.length_seconds - WAIT_FOR_WARP_SECONDS).abs() > 0.001 ||
            !state.warp_poll.recurring {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut member_by_id = HashMap::with_capacity(squad.members.len());
        for &member in squad.members {
            if member_by_id.insert(member.ship_id, member).is_some() {
                return Err(GameCommandError::InvalidSquad);
            }
        }
        let mut participants = HashSet::with_capacity(state.participants.len());
        let mut members = Vec::with_capacity(state.participants.len());
        let mut side = None;
        for &id in &state.participants {
            let Some(&member) = member_by_id.get(&id) else {
                return Err(GameCommandError::InvalidCombatSnapshot);
            };
            let ship = world.ship(id).ok_or(GameCommandError::InvalidSquad)?;
            if ship.vitals.is_dead() || ship.ship_type == WARP_GATE_TYPE ||
                side.is_some_and(|current| current != ship.side) ||
                !participants.insert(id) {
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
            side = Some(ship.side);
            members.push(member);
        }
        let gate = world.ship(state.gate_id).ok_or(GameCommandError::InvalidEnemy)?;
        if participants.is_empty() || gate.vitals.is_dead() ||
            gate.ship_type != WARP_GATE_TYPE || side != Some(gate.side) ||
            state.waiting.iter().any(|id| !participants.contains(id)) ||
            state.gate_opening_elapsed < 0.0 ||
            !state.gate_opening_elapsed.is_finite() ||
            state.gate_opening_elapsed > bees_sim::combat_world::WARP_GATE_OPENING_SECONDS ||
            !state.gate_ready_loop_elapsed.is_finite() ||
            state.gate_ready_loop_elapsed < 0.0 ||
            (state.gate_opening_elapsed < bees_sim::combat_world::WARP_GATE_OPENING_SECONDS &&
                state.gate_ready_loop_elapsed != 0.0) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut waiting_seen = HashSet::with_capacity(state.waiting.len());
        if state.waiting.iter().any(|id| !waiting_seen.insert(*id)) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        world.restore_game_warp_gate_session(
            state.gate_id, &state.participants, &state.waiting,
            state.gate_opening_elapsed, state.gate_ready_loop_elapsed,
        )?;
        Ok(Self {
            gate_id: state.gate_id,
            members,
            formation: squad.formation,
            participants: state.participants,
            waiting_arrivals: Some(state.waiting),
            warp_poll: state.warp_poll,
            wait_precedes_timeout: state.wait_precedes_timeout,
            accounted_warps: HashSet::new(),
            earned_tsv: state.earned_tsv,
        })
    }

    pub(super) fn start(
        world: &mut CombatWorld, random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
        previous: Option<&Self>,
        chosen_gate: Option<i64>,
    ) -> Result<Option<Self>, GameCommandError> {
        let mut side = None;
        let mut members = Vec::new();
        let mut unique = HashSet::with_capacity(squad.members.len());
        for &member in squad.members {
            if !unique.insert(member.ship_id) {
                return Err(GameCommandError::InvalidSquad);
            }
            let ship = world.ship(member.ship_id)
                .ok_or(GameCommandError::InvalidSquad)?;
            if ship.vitals.is_dead() { continue; }
            if side.is_some_and(|other| other != ship.side) {
                return Err(GameCommandError::InvalidSquad);
            }
            side = Some(ship.side);
            if ship.ship_type == WARP_GATE_TYPE ||
                world.game_warp_participant_gate(member.ship_id).is_some_and(|gate|
                    world.game_warp_participant_committed(member.ship_id, gate)) {
                continue;
            }
            if !world.ship_body(member.ship_id).is_some_and(|body| body.active) {
                return Err(GameCommandError::InvalidSquad);
            }
            if member.mobile {
                world.validate_ship_game_order(member.ship_id)?;
            }
            members.push(member);
        }
        if members.is_empty() { return Ok(None); }
        let side = side.ok_or(GameCommandError::InvalidSquad)?;
        let mut closest = None;
        let mut best_distance = f32::INFINITY;
        for gate_id in world.live_warp_gate_ids_for_side(side) {
            if chosen_gate.is_some_and(|chosen| chosen != gate_id) { continue; }
            let Some(position) = world.game_warp_gate_position(gate_id) else {
                continue;
            };
            let distance = (position - squad.squad_center).length_squared();
            if closest.is_none() || distance < best_distance {
                best_distance = distance;
                closest = Some(gate_id);
            }
        }
        let Some(gate_id) = closest else { return Ok(None); };
        // Stationary ships can take the gate only if they have already
        // entered its collider. Do not hold the gate open waiting for them.
        members.retain(|member| member.mobile ||
            world.game_warp_participant_waiting(member.ship_id, gate_id) ||
            world.game_ship_touches_warp_gate(member.ship_id, gate_id));
        let participants: Vec<_> = members.iter().map(|member| member.ship_id).collect();
        if participants.is_empty() { return Ok(None); }
        for &id in &participants {
            if let Some(held) = world.game_warp_participant_gate(id) {
                if previous.is_none_or(|prior|
                    prior.gate_id != held || !prior.participants.contains(&id)) {
                    return Err(GameCommandError::InvalidSquad);
                }
            }
        }
        let ready = world.game_warp_gate_ready(gate_id);
        let mut immediate = HashSet::new();
        if ready {
            immediate.extend(participants.iter().copied().filter(|&id|
                world.game_warp_participant_waiting(id, gate_id) ||
                world.game_ship_touches_warp_gate(id, gate_id)));
        }
        unique.clear();
        unique.extend(participants.iter().copied());
        let waiting_arrivals = previous.filter(|prior| prior.gate_id == gate_id)
            .and_then(|prior| prior.waiting_arrivals.as_ref())
            .map(|waiting| waiting.iter().copied().filter(|id|
                unique.contains(id) && world.game_warp_participant_waiting(*id, gate_id)
            ).collect());
        let mut run = Self {
            gate_id, members, formation: squad.formation, participants,
            waiting_arrivals,
            warp_poll: ScaledTimer::new(WAIT_FOR_WARP_SECONDS, true, false),
            wait_precedes_timeout: false,
            accounted_warps: HashSet::new(), earned_tsv: 0,
        };
        // Validate movement before moving reservations away from their old
        // gate. Unity's immediate WaitToWarp already removed these arrivals
        // when MoveToWarpGate runs, so no movement or RNG is used for them.
        run.move_to_gate(world, random, Some(&immediate))?;
        world.register_game_warp_participants(&run.participants, gate_id,
            previous.map(|prior| prior.gate_id))?;
        run.collect_arrivals(world);
        run.wait_precedes_timeout = !ready && run.waiting_arrivals.as_ref()
            .is_some_and(|waiting| !waiting.is_empty());
        if ready && run.complete_waiting_arrivals(world)? {
            run.warp_poll.cancel();
        }
        Ok(Some(run))
    }

    pub(super) fn valid_recovery(&self) -> bool {
        let participants: HashSet<_> = self.participants.iter().copied().collect();
        self.gate_id > 0 && self.formation.valid() && self.warp_poll.valid_recovery() &&
            participants.len() == self.participants.len() &&
            participants.iter().all(|&id| id > 0 && id != self.gate_id) &&
            self.waiting_arrivals.as_ref().is_none_or(|waiting| {
                let mut unique = HashSet::with_capacity(waiting.len());
                waiting.iter().all(|&id| participants.contains(&id) && unique.insert(id))
            })
    }

    fn collect_arrivals(&mut self, world: &mut CombatWorld) -> bool {
        let gate_id = self.gate_id;
        let waiting = self.waiting_arrivals.get_or_insert_with(|| {
            self.participants.iter().copied().filter(|&id|
                world.game_warp_participant_waiting(id, gate_id) &&
                !world.game_warp_participant_committed(id, gate_id)
            ).collect()
        });
        let previous_len = waiting.len();
        for &id in &self.participants {
            if world.queue_game_warp_contact(id, gate_id) {
                waiting.push(id);
            }
        }
        waiting.len() != previous_len
    }

    fn complete_waiting_arrivals(&mut self, world: &mut CombatWorld)
        -> Result<bool, GameCommandError>
    {
        let mut committed = false;
        if let Some(waiting) = self.waiting_arrivals.as_mut() {
            for id in waiting.drain(..) {
                committed |= world.complete_game_warp(id, self.gate_id)?;
            }
        }
        Ok(committed)
    }

    fn move_to_gate(
        &self, world: &mut CombatWorld, random: &mut RandomStream,
        initial_arrivals: Option<&HashSet<i64>>,
    ) -> Result<(), GameCommandError> {
        let position = world.game_warp_gate_position(self.gate_id)
            .ok_or(GameCommandError::InvalidSquad)?;
        let mut destination = None;
        for member in &self.members {
            let id = member.ship_id;
            let belongs = match initial_arrivals {
                Some(arrivals) => !arrivals.contains(&id),
                None => world.game_warp_participant_gate(id) == Some(self.gate_id),
            };
            if !belongs || world.game_warp_participant_committed(id, self.gate_id) ||
                !world.ship(id).is_some_and(|ship| !ship.vitals.is_dead()) {
                continue;
            }
            // Unity samples one diagonal offset per movement callback,
            // even when the only remaining participant cannot move.
            let destination = *destination.get_or_insert_with(|| {
                let offset = (next_unit(random) * 6.0).floor().min(5.0);
                position + Vec2::new(offset, offset)
            });
            if !member.mobile { continue; }
            // If an offset route exhausted all retries, use the gate center
            // before abandoning travel. Remembered world orders distinguish
            // failed routes to this gate from earlier, unrelated commands.
            let fallback = initial_arrivals.is_none() &&
                !world.game_warp_participant_waiting(id, self.gate_id) &&
                world.ship_game_route_unavailable(id) &&
                (1..6).any(|offset| {
                    let diagonal = Vec2::new(offset as f32, offset as f32);
                    world.ship_game_route_unavailable_at(id, position + diagonal)
                });
            let destination = if fallback { position } else { destination };
            world.move_ship_to_tracked_point(id, GamePointOrder {
                destination,
                ship_clearance: member.clearance,
                map_bounds: self.formation.map_bounds,
                has_obstacles: self.formation.has_obstacles,
                can_override_bounds: self.formation.can_override_bounds || member.can_override_bounds,
                newly_found_obstacle: false,
            }).map_err(|error| GameCommandError::Squad(
                SquadOrderError::Ship(error),
            ))?;
        }
        Ok(())
    }

    fn release_blocked_travellers(&mut self, world: &mut CombatWorld, position: Vec2) -> u64 {
        let mut blocked = 0;
        for member in &self.members {
            let id = member.ship_id;
            if world.game_warp_participant_gate(id) != Some(self.gate_id) ||
                world.game_warp_participant_waiting(id, self.gate_id) ||
                world.game_warp_participant_committed(id, self.gate_id)
            {
                continue;
            }
            // Old saves can still contain a stationary traveller.
            if !member.mobile || world.ship_game_route_unavailable_at(id, position) {
                world.release_game_warp_participant(id);
                blocked += 1;
            }
        }
        if blocked != 0 {
            self.participants.retain(|&id|
                world.game_warp_participant_gate(id) == Some(self.gate_id));
        }
        blocked
    }

    /// Called before the roster retires any squad on ShipDied. Only a
    /// real source-authorized ShipWarped event can subtract the preserved
    /// TSV of a returned Striker/Drone; queuing an attempt is not enough.
    pub(super) fn record_warp_event(
        &mut self, event: &CombatEvent, world: &CombatWorld,
    ) -> bool {
        let CombatEvent::ShipWarped {
            ship_id, gate_id, preserved_tsv, ..
        } = event else { return false };
        if *gate_id != self.gate_id ||
            !self.participants.contains(ship_id) ||
            !self.accounted_warps.insert(*ship_id) {
            return false;
        }
        self.earned_tsv = retreat_tsv_after_warp(world, *ship_id, *preserved_tsv, self.earned_tsv);
        true
    }

    /// Hand pending departures to the completion receipt and release
    /// only travelling ships that the successor did not take.
    pub(super) fn release_travellers(
        &self, world: &mut CombatWorld, successor: Option<&Self>,
    ) -> Vec<i64> {
        let mut departing = Vec::new();
        for &id in &self.participants {
            if world.game_warp_participant_gate(id) != Some(self.gate_id) {
                continue;
            }
            if world.game_warp_participant_committed(id, self.gate_id) {
                departing.push(id);
            } else if successor.is_none_or(|next|
                next.gate_id != self.gate_id || !next.participants.contains(&id)) {
                world.release_game_warp_participant(id);
            }
        }
        departing
    }

    pub(super) fn gate_id(&self) -> i64 { self.gate_id }

    pub(super) fn advance(
        &mut self, world: &mut CombatWorld,
        random: &mut RandomStream,
        command_poll: &mut Option<ScaledTimer>, timeout: &mut Option<ScaledTimer>, dt: f32,
    ) -> Result<(Option<CommandFinishCause>, u64, u64), GameCommandError> {
        let Some(gate_position) = world.game_warp_gate_position(self.gate_id) else {
            return Ok((Some(CommandFinishCause::WarpGateDestroyed), 0, 0));
        };
        let mut callbacks = 0;
        let gate_id = self.gate_id;
        let prior_participants = self.participants.len();
        self.participants.retain(|&id| {
            let alive = world.ship(id)
                .is_some_and(|ship| !ship.vitals.is_dead());
            let held = world.game_warp_participant_gate(id) == Some(gate_id);
            if !alive && held { world.release_game_warp_participant(id); }
            alive && held
        });
        if self.participants.len() != prior_participants {
            if let Some(waiting) = self.waiting_arrivals.as_mut() {
                waiting.retain(|&id| world.game_warp_participant_gate(id) == Some(gate_id));
            }
        }
        if self.participants.is_empty() {
            return Ok((Some(CommandFinishCause::AllWarpParticipantsGone), 0, 0));
        }
        // Unity WarpGate.OnTriggerEnter2D calls QueueShipForWarp,
        // which immediately calls WaitToWarp. An arrival after the gate
        // is already ready therefore warps now, not at the next 2s poll.
        // CombatWorld commits the resulting retirement on its next fixed
        // step so ship/reward/event ownership remains in one place.
        // Earlier waiting ships still use the recurring readiness poll.
        let new_contact = self.collect_arrivals(world);
        let contact_flush = new_contact && world.game_warp_gate_ready(gate_id);
        if contact_flush && self.complete_waiting_arrivals(world)? {
            self.warp_poll.cancel();
            if self.all_departures_committed(world) {
                return Ok((None, callbacks, 0));
            }
        }

        // Collider entries precede the scaled callbacks. If Execute
        // registered Timeout before WaitToWarp, expiry stops the order
        // before its readiness poll. Movement is registered after both.
        if !self.wait_precedes_timeout && timeout_due(timeout, dt) {
            return Ok((Some(CommandFinishCause::Timeout), callbacks, 0));
        }
        if !contact_flush {
            if let Some(due) = self.warp_poll.begin_update(dt) {
                callbacks += 1;
                let flushed = world.game_warp_gate_ready(gate_id) &&
                    self.complete_waiting_arrivals(world)?;
                self.warp_poll.finish_update(due);
                if flushed {
                    self.warp_poll.cancel();
                    if self.all_departures_committed(world) {
                        return Ok((None, callbacks, 0));
                    }
                }
            }
        }
        if self.wait_precedes_timeout && timeout_due(timeout, dt) {
            return Ok((Some(CommandFinishCause::Timeout), callbacks, 0));
        }
        let mut blocked = 0;
        if let Some(due) = command_poll.as_mut()
            .and_then(|timer| timer.begin_update(dt)) {
            callbacks += 1;
            blocked = self.release_blocked_travellers(world, gate_position);
            if self.participants.is_empty() {
                return Ok((Some(CommandFinishCause::MovementRouteUnavailable), callbacks, blocked));
            }
            self.move_to_gate(world, random, None)?;
            command_poll.as_mut().expect("active FullRetreat command timer")
                .finish_update(due);
        }
        Ok((None, callbacks, blocked))
    }

    fn all_departures_committed(&self, world: &CombatWorld) -> bool {
        self.participants.iter().all(|&id|
            world.game_warp_participant_committed(id, self.gate_id))
    }
}

fn timeout_due(timeout: &mut Option<ScaledTimer>, dt: f32) -> bool {
    let Some(timer) = timeout.as_mut() else { return false; };
    let Some(due) = timer.begin_update(dt) else { return false; };
    timer.finish_update(due);
    true
}

pub(super) fn retreat_tsv_after_warp(
    world: &CombatWorld, ship_id: i64, preserved_tsv: i32, tsv: i64,
) -> i64 {
    if world.ship(ship_id).is_some_and(|ship|
        matches!(ship.ship_type, DRONE_TYPE | STRIKER_TYPE)) {
        tsv.saturating_sub(i64::from(preserved_tsv))
    } else {
        tsv
    }
}
