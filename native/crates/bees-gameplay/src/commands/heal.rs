//! Unity Heal command lifecycle: globally reserved Beehive slots, tracked
//! movement, authored HealCollider arrival and 1-second healing intervals.
//! Physical health/TSV and reservations live only in CombatWorld.

use super::*;
use std::collections::{HashMap, HashSet, VecDeque};
use bees_sim::combat_world::{BEEHIVE_TYPE, GamePointOrder};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct HealRun {
    /// Fixed Socket.HandleStrategicCommandResponse target order: nearest
    /// Beehive to Squad.GetPosition(), tied by live registry order.
    hives: Vec<i64>,
    pending: VecDeque<i64>,
    /// Exactly the ships holding CombatWorld reservations.
    assigned: HashMap<i64, i64>,
    /// Exhausted routes are excluded for the remainder of this command.
    #[serde(default)]
    blocked_hives: HashSet<(i64, i64)>,
    /// Previously owned by the same squad command during replacement.
    /// Failed activation may not steal that command's Beehive slots.
    borrowed_at_start: HashSet<i64>,
    waiting: Vec<i64>,
    /// Source ShipReachedBeehive order, used for HealShips callbacks.
    healing: Vec<i64>,
    members: HashMap<i64, SquadFormationMember>,
    formation: SquadFormationOptions,
    healing_timer: Option<ScaledTimer>,
    cleanup_scratch: Vec<(i64, bool)>,
    /// Reused removal membership avoids quadratic Vec::retain calls
    /// when a large group completes healing or loses its Beehive.
    released_scratch: HashSet<i64>,
    pub(super) earned_tsv: i64,
}

impl HealRun {
    pub(super) fn valid_recovery(&self, original_members: &[i64]) -> bool {
        let mut queued = HashSet::with_capacity(
            self.pending.len().saturating_add(self.assigned.len()),
        );
        let mut active = HashSet::with_capacity(
            self.waiting.len().saturating_add(self.healing.len()),
        );
        self.formation.valid() && !self.hives.is_empty() && {
            let mut hives = HashSet::with_capacity(self.hives.len());
            self.hives.iter().all(|&id| id > 0 && hives.insert(id)) &&
                self.members.iter().all(|(&id, member)|
                    id > 0 && id == member.ship_id && original_members.contains(&id) &&
                        member.clearance >= 0 && member.offset_from_center.is_finite()
                ) &&
                self.pending.iter().all(|&id|
                    self.members.contains_key(&id) && queued.insert(id)
                ) && self.assigned.iter().all(|(&id, &hive)|
                    self.members.contains_key(&id) && hives.contains(&hive) &&
                        queued.insert(id)
                ) && self.waiting.iter().chain(&self.healing).all(|id|
                    self.assigned.contains_key(id) && active.insert(*id)
                ) && active.len() == self.assigned.len() &&
                self.blocked_hives.iter().all(|&(ship, hive)|
                    self.members.contains_key(&ship) && hives.contains(&hive)
                ) && self.borrowed_at_start.iter().all(|id|
                    self.members.contains_key(id)
                ) && self.healing_timer.is_none_or(|timer| timer.valid_recovery()) &&
                (self.healing.is_empty() || self.healing_timer.is_some())
        }
    }

    pub(super) fn start(
        world: &mut CombatWorld, squad: NativeSquadOrder<'_>,
        chosen_hives: Option<&[i64]>, previous: Option<&HealRun>,
    ) -> Result<Option<Self>, GameCommandError> {
        let mut side = None;
        let mut seen = HashSet::with_capacity(squad.members.len());
        let mut candidates = Vec::new();
        let mut members = HashMap::with_capacity(squad.members.len());
        for &member in squad.members {
            if !seen.insert(member.ship_id) {
                return Err(GameCommandError::InvalidSquad);
            }
            let ship = world.ship(member.ship_id)
                .ok_or(GameCommandError::InvalidSquad)?;
            if ship.vitals.is_dead() { continue; }
            if side.is_some_and(|other| other != ship.side) {
                return Err(GameCommandError::InvalidSquad);
            }
            side = Some(ship.side);
            if ship.vitals.health() >= ship.vitals.max_health() {
                continue;
            }
            candidates.push((member.ship_id, ship.vitals.health()));
            members.insert(member.ship_id, member);
        }
        if candidates.is_empty() { return Ok(None); }
        let Some(side) = side else { return Ok(None); };
        // Unity Heal keeps every live target Beehive even when its four
        // slots are currently full. Those slots may free during this run;
        // filtering here would permanently exclude that Beehive from the
        // later AssignAvailableHealingSlots callbacks.
        let mut hives: Vec<(i64, f32)> = world.live_beehive_ids_for_side(side)
            .filter_map(|id| {
                let position = world.ship_body(id)?.motion.position;
                Some((id, (position - squad.squad_center).length_squared()))
            }).collect();
        if let Some(chosen) = chosen_hives {
            // Source Heal.Execute preserves the supplied live Beehive list,
            // including its order; only the server dispatcher sorts by range.
            let live: HashMap<_, _> = hives.into_iter().collect();
            hives = chosen.iter().filter_map(|id|
                live.get(id).map(|&distance| (*id, distance))).collect();
        } else {
            hives.sort_by(|a, b| a.1.total_cmp(&b.1));
        }
        seen.clear();
        hives.retain(|&(id, _)| seen.insert(id));
        if hives.is_empty() { return Ok(None); }
        for (id, deficit) in &mut candidates {
            let original = world.game_ship_original_health(*id)
                .ok_or(GameCommandError::MissingOriginalShipHealth(*id))?;
            *deficit -= original;
            if members[&*id].mobile {
                world.validate_ship_game_order(*id)?;
            }
        }
        // Stable sort retains source squad order for equal injury gaps.
        candidates.sort_by_key(|&(_, deficit)| deficit);
        let mut run = Self {
            hives: hives.into_iter().map(|(id, _)| id).collect(),
            pending: candidates.into_iter().map(|(id, _)| id).collect(),
            assigned: HashMap::new(),
            blocked_hives: HashSet::new(),
            borrowed_at_start: HashSet::new(),
            waiting: Vec::new(),
            healing: Vec::new(),
            members,
            formation: squad.formation,
            healing_timer: None,
            cleanup_scratch: Vec::new(),
            released_scratch: HashSet::new(),
            earned_tsv: 0,
        };
        if let Some(previous) = previous {
            // A full hive still has room for the same ship to keep
            // its existing slot while this replacement is validated.
            run.pending.retain(|&id| {
                if let Some(&hive) = previous.assigned.get(&id).filter(|&&hive|
                    seen.contains(&hive) && world.reserved_healing_beehive(id) == Some(hive) &&
                    (run.members[&id].mobile || world.ship_touches_beehive_healing_zone(id, hive))) {
                    run.assigned.insert(id, hive);
                    run.borrowed_at_start.insert(id);
                    run.waiting.push(id);
                    false
                } else {
                    true
                }
            });
        }
        if let Err(err) = run.assign_slots(world) {
            run.release_startup_claims(world);
            return Err(err);
        }
        if run.assigned.is_empty() { return Ok(None); }
        // Do not alter the previous command's active-arrival markers
        // during preparation; activation can still fail below.
        run.register_arrivals(world, false);
        if let Err(err) = run.move_waiting(world) {
            run.release_startup_claims(world);
            return Err(err);
        }
        Ok(Some(run))
    }

    pub(super) fn restore_imported(
        world: &mut CombatWorld,
        squad: NativeSquadOrder<'_>,
        state: NativeHealInitialState,
    ) -> Result<Self, GameCommandError> {
        if !squad.formation.valid() {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut side = None;
        let mut members = HashMap::with_capacity(squad.members.len());
        for &member in squad.members {
            let ship = world.ship(member.ship_id)
                .ok_or(GameCommandError::InvalidSquad)?;
            if ship.vitals.is_dead() || side.is_some_and(|current| current != ship.side) {
                return Err(GameCommandError::InvalidSquad);
            }
            side = Some(ship.side);
            if ship.vitals.health() < ship.vitals.max_health() {
                members.insert(member.ship_id, member);
            }
        }
        let side = side.ok_or(GameCommandError::InvalidSquad)?;
        let live_hives: HashSet<_> = world.live_beehive_ids_for_side(side).collect();
        let mut hives_seen = HashSet::with_capacity(state.hives.len());
        if state.hives.is_empty() || state.hives.iter().any(|&id|
            id <= 0 || !live_hives.contains(&id) || !hives_seen.insert(id)
        ) || state.earned_tsv < 0 ||
            state.healing_timer.is_some_and(|timer| !timer.valid_recovery() ||
                timer.canceled || !timer.recurring ||
                (timer.length_seconds - 1.0).abs() > 0.001) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut pending = VecDeque::with_capacity(state.pending.len());
        let mut all_candidates = HashSet::with_capacity(members.len());
        for id in state.pending {
            if !members.contains_key(&id) || !all_candidates.insert(id) {
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
            pending.push_back(id);
        }
        let mut assigned = HashMap::with_capacity(state.assigned.len());
        for (ship_id, hive_id) in state.assigned {
            if !members.contains_key(&ship_id) || !hives_seen.contains(&hive_id) ||
                !all_candidates.insert(ship_id) || ship_id == hive_id ||
                assigned.insert(ship_id, hive_id).is_some() {
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
        }
        if all_candidates.is_empty() {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        members.retain(|id, _| all_candidates.contains(id));
        let mut queue_members = HashSet::with_capacity(assigned.len());
        if state.waiting.iter().chain(&state.healing).any(|id|
            !assigned.contains_key(id) || !queue_members.insert(*id)
        ) || queue_members.len() != assigned.len() ||
            (!state.healing.is_empty() && state.healing_timer.is_none()) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        for (&ship_id, &hive_id) in &assigned {
            let ship = world.ship(ship_id).ok_or(GameCommandError::InvalidSquad)?;
            let hive = world.ship(hive_id).ok_or(GameCommandError::InvalidSquad)?;
            if ship.side != side || hive.side != side || hive.ship_type != BEEHIVE_TYPE ||
                ship.vitals.is_dead() || ship.vitals.health() >= ship.vitals.max_health() ||
                world.reserved_healing_beehive(ship_id).is_some() {
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
        }
        let mut reserved = Vec::with_capacity(assigned.len());
        for (&ship_id, &hive_id) in &assigned {
            match world.try_reserve_beehive_healing_slot(ship_id, hive_id) {
                Ok(true) => reserved.push(ship_id),
                Ok(false) => {
                    for id in reserved { world.release_beehive_healing_slot(id); }
                    return Err(GameCommandError::InvalidCombatSnapshot);
                }
                Err(error) => {
                    for id in reserved { world.release_beehive_healing_slot(id); }
                    return Err(error.into());
                }
            }
        }
        for &ship_id in &state.healing {
            if !world.set_command_healing_active(ship_id, assigned[&ship_id], true) {
                for id in reserved { world.release_beehive_healing_slot(id); }
                return Err(GameCommandError::InvalidCombatSnapshot);
            }
        }
        Ok(Self {
            hives: state.hives,
            pending,
            assigned,
            blocked_hives: HashSet::new(),
            borrowed_at_start: HashSet::new(),
            waiting: state.waiting,
            healing: state.healing,
            members,
            formation: squad.formation,
            healing_timer: state.healing_timer,
            cleanup_scratch: Vec::new(),
            released_scratch: HashSet::new(),
            earned_tsv: state.earned_tsv,
        })
    }

    /// The only reservation allocator. World owns capacity shared across
    /// commands; the command maintains only its own pending/active order.
    fn assign_slots(&mut self, world: &mut CombatWorld)
        -> Result<(), GameCommandError>
    {
        let members = &self.members;
        let blocked_hives = &self.blocked_hives;
        let can_use_hive = |world: &CombatWorld, id, hive| {
            id != hive && ((members.get(&id).is_some_and(|member| member.mobile) &&
                !blocked_hives.contains(&(id, hive))) ||
                world.ship_touches_beehive_healing_zone(id, hive))
        };
        self.pending.retain(|&id|
            !self.assigned.contains_key(&id) &&
            self.hives.iter().any(|&hive| can_use_hive(world, id, hive)) &&
            world.ship(id).is_some_and(|ship|
                !ship.vitals.is_dead() && ship.vitals.health() < ship.vitals.max_health()));
        for &hive in &self.hives {
            let mut available = world.beehive_healing_slots_available(hive);
            let mut index = 0;
            while available > 0 && index < self.pending.len() {
                let id = self.pending[index];
                // A reservation owned by a different command can block
                // this ship without blocking everyone behind it.
                if !can_use_hive(world, id, hive) || world.reserved_healing_beehive(id).is_some() {
                    index += 1;
                    continue;
                }
                if !world.try_reserve_beehive_healing_slot(id, hive)? {
                    break;
                }
                let _ = self.pending.remove(index);
                self.assigned.insert(id, hive);
                self.waiting.push(id);
                available -= 1;
            }
        }
        Ok(())
    }

    fn register_arrivals(&mut self, world: &mut CombatWorld, committed: bool) {
        let mut i = 0;
        while i < self.waiting.len() {
            let id = self.waiting[i];
            let Some(&hive) = self.assigned.get(&id) else {
                i += 1;
                continue;
            };
            if world.ship_touches_beehive_healing_zone(id, hive) {
                self.healing.push(self.waiting.remove(i));
                if committed {
                    world.set_command_healing_active(id, hive, true);
                }
                if self.healing_timer.is_none() {
                    self.healing_timer = Some(ScaledTimer::new(1.0, true, false));
                }
            } else {
                i += 1;
            }
        }
    }

    fn release_unavailable(&mut self, world: &mut CombatWorld) {
        self.cleanup_scratch.clear();
        for &id in self.waiting.iter().chain(self.healing.iter()) {
            let hive = self.assigned.get(&id).copied();
            let (live, damaged) = world.ship(id).map_or((false, false), |s|
                (!s.vitals.is_dead(),
                    !s.vitals.is_dead() &&
                        s.vitals.health() < s.vitals.max_health())
            );
            let hive_dead = hive.is_some_and(|h| world.ship(h).is_none_or(|s|
                s.vitals.is_dead()));
            if hive_dead {
                self.cleanup_scratch.push((id, damaged));
            } else if !live || !damaged ||
                hive.is_none_or(|h|
                    world.reserved_healing_beehive(id) != Some(h)) {
                self.cleanup_scratch.push((id, false));
            }
        }
        self.release_unavailable_assignments(world);
    }

    pub(super) fn blocked_route_count(&self) -> u64 {
        self.blocked_hives.len() as u64
    }

    fn release_blocked_routes(&mut self, world: &mut CombatWorld) {
        self.cleanup_scratch.clear();
        for &id in &self.waiting {
            let hive = self.assigned[&id];
            // Arrival registration already ran. An immobile ship restored
            // outside its assigned zone cannot travel to claim this slot.
            if !self.members[&id].mobile {
                self.cleanup_scratch.push((id, true));
            } else if world.ship_body(hive).is_some_and(|body|
                world.ship_game_route_unavailable_at(id, body.motion.position))
            {
                self.blocked_hives.insert((id, hive));
                self.cleanup_scratch.push((id, true));
            }
        }
        self.release_unavailable_assignments(world);
    }

    fn release_unavailable_assignments(&mut self, world: &mut CombatWorld) {
        self.released_scratch.clear();
        for &(id, requeue) in &self.cleanup_scratch {
            if let Some(hive) = self.assigned.remove(&id) {
                release_owned_slot(world, id, hive);
            }
            self.released_scratch.insert(id);
            if requeue { self.pending.push_back(id); }
        }
        if !self.released_scratch.is_empty() {
            self.waiting.retain(|id| !self.released_scratch.contains(id));
            self.healing.retain(|id| !self.released_scratch.contains(id));
        }
    }

    fn move_waiting(&self, world: &mut CombatWorld)
        -> Result<(), GameCommandError>
    {
        for &id in &self.waiting {
            let hive = *self.assigned.get(&id)
                .ok_or(GameCommandError::InvalidSquad)?;
            let member = self.members.get(&id)
                .ok_or(GameCommandError::InvalidSquad)?;
            if !member.mobile { continue; }
            let destination = world.ship_body(hive)
                .ok_or(GameCommandError::InvalidSquad)?
                .motion.position;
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

    /// Roll back a failed activation without stealing slots from an
    /// existing command. Successful replacement transfers ownership.
    fn release_startup_claims(&mut self, world: &mut CombatWorld) {
        for (&id, &hive) in &self.assigned {
            if !self.borrowed_at_start.contains(&id) {
                release_owned_slot(world, id, hive);
            }
        }
        self.assigned.clear();
        self.waiting.clear();
        self.healing.clear();
        self.pending.clear();
    }

    /// Superseding Heal transfers any identical reservations to the
    /// already-validated replacement command. Old-only slots are released
    /// immediately; neither command can duplicate a shared Beehive slot.
    pub(super) fn release_superseded(
        &mut self, world: &mut CombatWorld, successor: Option<&HealRun>,
    ) {
        for (&id, &hive) in &self.assigned {
            let transferred = successor
                .and_then(|next| next.assigned.get(&id))
                == Some(&hive);
            if !transferred {
                release_owned_slot(world, id, hive);
            }
        }
        self.assigned.clear();
        self.waiting.clear();
        self.healing.clear();
        self.pending.clear();
        self.healing_timer = None;
    }

    pub(super) fn release_all(&mut self, world: &mut CombatWorld) {
        for (&id, &hive) in &self.assigned {
            release_owned_slot(world, id, hive);
        }
        self.assigned.clear();
        self.waiting.clear();
        self.healing.clear();
        self.pending.clear();
        self.healing_timer = None;
    }

    /// GameState.RemoveShip calls Heal.ShipBecameUnavailable before the
    /// surviving Squad's next command timer. CombatWorld has already
    /// released the dead ship's physical Beehive reservation; reconcile
    /// this command's waiting/active queues and offer any freed slot to
    /// another pending member now, not up to three seconds later.
    pub(super) fn ship_became_unavailable(
        &mut self, world: &mut CombatWorld,
    ) -> Result<bool, GameCommandError> {
        self.pending.retain(|&id| world.ship(id).is_some_and(|ship|
            !ship.vitals.is_dead() &&
                ship.vitals.health() < ship.vitals.max_health()
        ));
        self.release_unavailable(world);
        self.assign_slots(world)?;
        Ok(self.pending.is_empty() && self.waiting.is_empty() &&
            self.healing.is_empty())
    }

    /// Committing one replacement transfers physical reservations without
    /// inheriting the old command's reached-hive state if the new command
    /// has not entered its authored healing collider.
    pub(super) fn commit_active_arrivals(&mut self, world: &mut CombatWorld) -> u64 {
        for (&id, &hive) in &self.assigned {
            world.set_command_healing_active(
                id, hive, self.healing.contains(&id),
            );
        }
        let reused = self.borrowed_at_start.len() as u64;
        self.borrowed_at_start.clear();
        reused
    }

    pub(super) fn advance(
        &mut self, world: &mut CombatWorld,
        command_poll: &mut Option<ScaledTimer>, dt: f32,
    ) -> Result<(Option<CommandFinishCause>, u64), GameCommandError> {
        self.register_arrivals(world, true);
        let mut callbacks = 0;
        if let Some(due) = command_poll.as_mut()
            .and_then(|timer| timer.begin_update(dt)) {
            callbacks += 1;
            self.release_unavailable(world);
            self.hives.retain(|&id| world.ship(id).is_some_and(|s|
                !s.vitals.is_dead()));
            if self.hives.is_empty() {
                return Ok((Some(CommandFinishCause::HealingBeehivesDestroyed), callbacks));
            }
            self.release_blocked_routes(world);
            self.move_waiting(world)?;
            self.assign_slots(world)?;
            command_poll.as_mut().expect("poll timer exists").finish_update(due);
        }
        if let Some(due) = self.healing_timer.as_mut()
            .and_then(|timer| timer.begin_update(dt)) {
            callbacks += 1;
            self.release_unavailable(world);
            // Unity spawns one cross per active hive per command pulse,
            // not one per healed ship. Reuse the existing temporary ID
            // set before its usual release bookkeeping later in this tick.
            self.released_scratch.clear();
            for &id in &self.healing {
                let hive = self.assigned[&id];
                if self.released_scratch.insert(hive) {
                    world.emit_command_healing_cross(hive, id);
                }
            }
            self.cleanup_scratch.clear();
            for &id in &self.healing {
                let hive = self.assigned[&id];
                match world.heal_reserved_command_ship(id, hive)? {
                    Some(gain) => {
                        self.earned_tsv = self.earned_tsv
                            .checked_add(i64::from(gain))
                            .ok_or(GameCommandError::InvalidCapabilityAccounting)?;
                    }
                    None => {}
                }
                if world.ship(id).is_some_and(|ship|
                    ship.vitals.health() >= ship.vitals.max_health()) {
                    self.cleanup_scratch.push((id, false));
                }
            }
            self.released_scratch.clear();
            for &(id, _) in &self.cleanup_scratch {
                if let Some(hive) = self.assigned.remove(&id) {
                    release_owned_slot(world, id, hive);
                }
                self.released_scratch.insert(id);
            }
            if !self.released_scratch.is_empty() {
                self.healing.retain(|id| !self.released_scratch.contains(id));
            }
            self.assign_slots(world)?;
            self.healing_timer.as_mut()
                .expect("healing timer remains installed").finish_update(due);
        }
        if self.pending.is_empty() && self.waiting.is_empty() &&
            self.healing.is_empty() {
            return Ok((Some(CommandFinishCause::HealingCompleted), callbacks));
        }
        Ok((None, callbacks))
    }
}

/// A stale controller must not release a reservation now held elsewhere.
fn release_owned_slot(world: &mut CombatWorld, ship: i64, hive: i64) {
    if world.reserved_healing_beehive(ship) == Some(hive) {
        world.release_beehive_healing_slot(ship);
    }
}
