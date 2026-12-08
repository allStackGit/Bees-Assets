//! Unity WarpGate.ShipsWarpingHere and FullRetreat participant lifecycle.
//! This is world-local gameplay state, not a second warp simulation.
//! The rendered WarpGate animation and headless clock use the same
//! authored ChangeSpriteLoop readiness point at 2.375 scaled seconds.

use super::*;
use super::policy::WARP_GATE_TYPE;

/// Sprites/Ships/Animations/Warp Gate Opening.anim: ChangeSpriteLoop event.
pub const WARP_GATE_OPENING_SECONDS: f32 = 2.375;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct GameWarpGateSession {
    elapsed: f32,
    #[serde(default)]
    ready_loop_elapsed: f32,
    participants: HashSet<i64>,
    /// The actual authored WarpCollider has been touched at least once.
    /// Unity FullRetreat retains a ship in ShipsWaitingToWarp after contact.
    waiting: HashSet<i64>,
    /// Authenticated warp completions are queued for the next fixed step,
    /// so the ordinary death/economic/terminal consumers see them once.
    committed: HashSet<i64>,
}

impl GameWarpGateSession {
    /// Source continuation state is valid only when all remaining
    /// participants share this real gate and callback progress.
    pub(super) fn valid_recovery(
        &self, gate_id: i64, by_ship: &HashMap<i64, i64>,
    ) -> bool {
        self.elapsed.is_finite() && self.elapsed >= 0.0 &&
        self.ready_loop_elapsed.is_finite() && self.ready_loop_elapsed >= 0.0 &&
        self.waiting.is_subset(&self.participants) &&
        self.committed.is_subset(&self.waiting) &&
        (self.committed.is_empty() || self.ready()) &&
        self.participants.iter().all(|id|
            by_ship.get(id) == Some(&gate_id)
        )
    }

    pub(super) fn contains_participant(&self, ship_id: i64) -> bool {
        self.participants.contains(&ship_id)
    }

    pub(super) fn contains_committed(&self, ship_id: i64) -> bool {
        self.committed.contains(&ship_id)
    }

    pub(super) fn committed_count(&self) -> usize {
        self.committed.len()
    }

    fn new() -> Self {
        Self {
            elapsed: 0.0,
            ready_loop_elapsed: 0.0,
            participants: HashSet::new(),
            waiting: HashSet::new(),
            committed: HashSet::new(),
        }
    }

    fn ready(&self) -> bool {
        self.elapsed >= WARP_GATE_OPENING_SECONDS
    }
}

impl CombatWorld {
    /// Authored live WarpGate registry: filtered from the same index used
    /// by policy action masks. The ID order matches GameState live order
    /// for stable command target selection by its owning Level adapter.
    pub fn live_warp_gate_ids_for_side(
        &self, side: i32,
    ) -> impl Iterator<Item = i64> + '_ {
        self.support_zone_ids
            .get(&(WARP_GATE_TYPE, side))
            .into_iter()
            .flat_map(|ids| ids.iter().copied())
            .filter(|id| self.ship(*id).is_some_and(|ship|
                !ship.vitals.is_dead() && ship.ship_type == WARP_GATE_TYPE
            ))
    }

    /// All authored live gates, regardless of faction. Presentation audio
    /// must not assume the battle contains only sides 1 and 2. Iterate the
    /// existing support registry instead of scanning historical ship slots.
    pub fn live_warp_gate_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.support_zone_ids.iter()
            .filter(|((kind, _), _)| *kind == WARP_GATE_TYPE)
            .flat_map(|(_, ids)| ids.iter().copied())
            .filter(|id| self.ship(*id).is_some_and(|ship|
                !ship.vitals.is_dead() && ship.ship_type == WARP_GATE_TYPE
            ))
    }

    pub fn game_warp_gate_position(&self, gate_id: i64) -> Option<Vec2> {
        let &index = self.ship_by_id.get(&gate_id)?;
        let ship = &self.ships[index];
        let body = &self.physics.ships()[index];
        if ship.ship_type != WARP_GATE_TYPE ||
            ship.vitals.is_dead() || !body.active ||
            !self.support_zone_ids
                .get(&(WARP_GATE_TYPE, ship.side))
                .is_some_and(|ids| ids.binary_search(&gate_id).is_ok()) {
            return None;
        }
        Some(body.motion.position)
    }

    /// Exact child WarpCollider, not the WarpGate's primary hull.
    pub fn game_ship_touches_warp_gate(
        &self, ship_id: i64, gate_id: i64,
    ) -> bool {
        let Some(&ship_index) = self.ship_by_id.get(&ship_id) else {
            return false;
        };
        let Some(&gate_index) = self.ship_by_id.get(&gate_id) else {
            return false;
        };
        let ship = &self.ships[ship_index];
        let gate = &self.ships[gate_index];
        ship_id != gate_id && ship.side == gate.side &&
            gate.ship_type == WARP_GATE_TYPE &&
            ship.ship_type != WARP_GATE_TYPE &&
            !ship.vitals.is_dead() && !gate.vitals.is_dead() &&
            self.physics.ships()[ship_index].active &&
            self.physics.ships()[gate_index].active &&
            self.physics.ships()[gate_index].warp_zone_touches(
                &self.physics.ships()[ship_index],
            )
    }

    /// Reserve one live non-WarpGate ship for one gate.
    pub fn register_game_warp_participant(
        &mut self, ship_id: i64, gate_id: i64,
    ) -> Result<bool, CombatWorldError> {
        let added = self.game_warp_participant_gate(ship_id).is_none();
        self.register_game_warp_participants(&[ship_id], gate_id, None)?;
        Ok(added)
    }

    /// Reserve a retreat squad together. An existing command may transfer
    /// its travelling participants from its previous gate. Committed
    /// departures keep their original gate and pending retirement.
    pub fn register_game_warp_participants(
        &mut self, ships: &[i64], gate_id: i64, previous_gate: Option<i64>,
    ) -> Result<(), CombatWorldError> {
        let gate = self.ship(gate_id).filter(|_| self.game_warp_gate_position(gate_id).is_some())
            .ok_or(CombatWorldError::InvalidPolicyWarp)?;
        let side = gate.side;
        for &ship_id in ships {
            let ship = self.ship(ship_id).ok_or(CombatWorldError::UnknownShip)?;
            if ship.vitals.is_dead() || ship.ship_type == WARP_GATE_TYPE || ship.side != side ||
                !self.ship_body(ship_id).is_some_and(|body| body.active) {
                return Err(CombatWorldError::InvalidPolicyWarp);
            }
            if let Some(held) = self.game_warp_participant_gate(ship_id) {
                if held != gate_id && (previous_gate != Some(held) ||
                    self.game_warp_participant_committed(ship_id, held)) {
                    return Err(CombatWorldError::InvalidPolicyWarp);
                }
            }
        }
        for &ship_id in ships {
            if self.game_warp_participant_gate(ship_id) == Some(gate_id) { continue; }
            self.release_game_warp_participant(ship_id);
            self.game_warp_gate_by_ship.insert(ship_id, gate_id);
            self.game_warp_gate_sessions
                .entry(gate_id).or_insert_with(GameWarpGateSession::new)
                .participants.insert(ship_id);
        }
        Ok(())
    }

    /// Reconstruct a source FullRetreat gate session during scene import.
    /// The source animator's opening phase and already accepted collider
    /// contacts are authoritative; registering again from current geometry
    /// could lose contacts after a ship drifted out of the WarpCollider.
    pub fn restore_game_warp_gate_session(
        &mut self,
        gate_id: i64,
        participants: &[i64],
        waiting: &[i64],
        opening_elapsed: f32,
        ready_loop_elapsed: f32,
    ) -> Result<(), CombatWorldError> {
        let Some(gate_position) = self.game_warp_gate_position(gate_id) else {
            return Err(CombatWorldError::InvalidPolicyWarp);
        };
        let gate_side = self.ship(gate_id)
            .ok_or(CombatWorldError::InvalidPolicyWarp)?.side;
        let mut participant_set = HashSet::with_capacity(participants.len());
        let mut waiting_set = HashSet::with_capacity(waiting.len());
        if participants.is_empty() || !gate_position.is_finite() ||
            !opening_elapsed.is_finite() || opening_elapsed < 0.0 ||
            opening_elapsed > WARP_GATE_OPENING_SECONDS ||
            !ready_loop_elapsed.is_finite() || ready_loop_elapsed < 0.0 ||
            (opening_elapsed < WARP_GATE_OPENING_SECONDS && ready_loop_elapsed != 0.0) ||
            self.game_warp_gate_sessions.get(&gate_id).is_some_and(|session|
                (session.elapsed - opening_elapsed).abs() > 0.001 ||
                (session.ready_loop_elapsed - ready_loop_elapsed).abs() > 0.001
            ) ||
            participants.iter().any(|&id| {
                !participant_set.insert(id) || id == gate_id ||
                self.game_warp_participant_gate(id).is_some() ||
                !self.ship(id).is_some_and(|ship| !ship.vitals.is_dead() &&
                    ship.side == gate_side && ship.ship_type != WARP_GATE_TYPE &&
                    self.ship_body(id).is_some_and(|body| body.active))
            }) || waiting.iter().any(|&id|
                !participant_set.contains(&id) || !waiting_set.insert(id)
            ) {
            return Err(CombatWorldError::InvalidPolicyWarp);
        }
        self.register_game_warp_participants(participants, gate_id, None)?;
        let session = self.game_warp_gate_sessions.get_mut(&gate_id)
            .ok_or(CombatWorldError::InvalidPolicyWarp)?;
        // Several active squads may share a gate. They share its animator
        // phase and participant session, while each command retains its own
        // accepted waiting arrivals.
        session.elapsed = opening_elapsed;
        session.ready_loop_elapsed = ready_loop_elapsed;
        session.waiting.extend(waiting_set);
        Ok(())
    }

    pub fn game_warp_participant_gate(&self, ship_id: i64) -> Option<i64> {
        self.game_warp_gate_by_ship.get(&ship_id).copied()
    }

    /// Has this participant already completed the source WaitToWarp
    /// callback? The world still owns its pending next-fixed-step
    /// retirement, but no gameplay command should reissue movement.
    pub fn game_warp_participant_committed(
        &self, ship_id: i64, gate_id: i64,
    ) -> bool {
        self.game_warp_participant_gate(ship_id) == Some(gate_id) &&
            self.game_warp_gate_sessions.get(&gate_id)
                .is_some_and(|session| session.committed.contains(&ship_id))
    }

    pub fn game_warp_participant_waiting(&self, ship_id: i64, gate_id: i64) -> bool {
        self.game_warp_gate_sessions.get(&gate_id)
            .is_some_and(|session| session.waiting.contains(&ship_id))
    }

    /// A collision entry is checked against the *real* WarpCollider once.
    /// The waiting registration survives later drift, as in FullRetreat.
    pub fn queue_game_warp_contact(
        &mut self, ship_id: i64, gate_id: i64,
    ) -> bool {
        if self.game_warp_participant_gate(ship_id) != Some(gate_id) {
            return false;
        }
        // A source QueueShipForWarp contact remains waiting even after
        // drifting out of the WarpCollider. Checking its exact hull again
        // every fixed tick wastes collision work in long FullRetreat runs.
        if self.game_warp_participant_waiting(ship_id, gate_id) {
            return false;
        }
        if !self.game_ship_touches_warp_gate(ship_id, gate_id) {
            return false;
        }
        self.game_warp_gate_sessions.get_mut(&gate_id)
            .is_some_and(|session| session.waiting.insert(ship_id))
    }

    /// Total elapsed animation time for the original opening and looping
    /// audio clips. The live gate and its readiness still use the opening clock.
    pub fn game_warp_gate_animation_elapsed(&self, gate_id: i64) -> Option<f32> {
        self.game_warp_gate_position(gate_id)?;
        self.game_warp_gate_sessions.get(&gate_id)
            .map(|session| session.elapsed + session.ready_loop_elapsed)
    }

    pub fn game_warp_gate_animation_phase(&self, gate_id: i64) -> Option<(u8, f32)> {
        self.game_warp_gate_position(gate_id)?;
        let session = self.game_warp_gate_sessions.get(&gate_id)?;
        Some(if session.ready() { (1, session.ready_loop_elapsed) } else { (0, session.elapsed) })
    }

    /// Read-only animation state for renderer and headless commands.
    pub fn game_warp_gate_ready(&self, gate_id: i64) -> bool {
        self.game_warp_gate_sessions.get(&gate_id)
            .is_some_and(GameWarpGateSession::ready) &&
            self.game_warp_gate_position(gate_id).is_some()
    }

    pub fn game_warp_gate_active(&self, gate_id: i64) -> bool {
        self.game_warp_gate_sessions.contains_key(&gate_id)
    }

    /// Inactive gates cost nothing per fixed step. Unlike policy training's
    /// immediate contact warp, FullRetreat waits for the authored
    /// animation's ChangeSpriteLoop event on the scaled world clock.
    pub(super) fn advance_game_warp_gate_animations(&mut self, dt: f32) {
        if self.rendered_game_clock { return; }
        self.advance_game_warp_gate_animations_by(dt);
    }

    /// Interactive Unity animation advances from scaled rendered-frame
    /// time. Keep readiness on the same clock as the Level command timer;
    /// the resulting ship retirement still waits for the next fixed step.
    pub fn advance_rendered_game_warp_gate_animations(&mut self, dt: f32) {
        if !self.rendered_game_clock || !dt.is_finite() || dt < 0.0 { return; }
        self.advance_game_warp_gate_animations_by(dt);
    }

    fn advance_game_warp_gate_animations_by(&mut self, dt: f32) {
        for session in self.game_warp_gate_sessions.values_mut() {
            let opening_remaining = (WARP_GATE_OPENING_SECONDS - session.elapsed).max(0.0);
            session.ready_loop_elapsed += (dt - opening_remaining).max(0.0);
            session.elapsed =
                (session.elapsed + dt).min(WARP_GATE_OPENING_SECONDS);
        }
    }

    /// A ready, physically queued participant is committed for the NEXT
    /// fixed combat step. Unity's command timer executes between physics
    /// ticks; retirement in the next fixed step preserves the existing
    /// roster, economic, terminal and policy attribution sequence.
    /// Never retire a gameplay ship after that sequence has already run.
    pub fn complete_game_warp(
        &mut self, ship_id: i64, gate_id: i64,
    ) -> Result<bool, CombatWorldError> {
        if !self.game_warp_gate_ready(gate_id) ||
            self.game_warp_participant_gate(ship_id) != Some(gate_id) ||
            !self.game_warp_gate_sessions.get(&gate_id)
                .is_some_and(|session| session.waiting.contains(&ship_id)) {
            return Ok(false);
        }
        let Some(ship) = self.ship(ship_id) else { return Ok(false) };
        if ship.vitals.is_dead() { return Ok(false); }
        let Some(session) = self.game_warp_gate_sessions.get_mut(&gate_id)
        else { return Ok(false) };
        if !session.committed.insert(ship_id) {
            return Ok(false);
        }
        self.pending_game_warps.push((ship_id, gate_id));
        Ok(true)
    }

    /// Applies only source-authorized returns at the earliest ordinary
    /// fixed-step event boundary. Preserve the order in which command
    /// callbacks accepted departures, including each group's arrival order.
    pub(super) fn apply_pending_game_warps(
        &mut self,
    ) -> Result<(), CombatWorldError> {
        let mut pending = std::mem::take(&mut self.pending_game_warps);
        for &(ship_id, gate_id) in &pending {
            if self.game_warp_participant_gate(ship_id) != Some(gate_id) ||
                !self.game_warp_gate_ready(gate_id) ||
                !self.game_warp_gate_sessions.get(&gate_id)
                    .is_some_and(|session| session.committed.contains(&ship_id)) {
                continue;
            }
            let Some(ship) = self.ship(ship_id) else { continue };
            if ship.vitals.is_dead() { continue; }
            self.end_kill_warp_ship(ship_id, gate_id)?;
        }
        pending.clear();
        pending.append(&mut self.pending_game_warps);
        self.pending_game_warps = pending;
        Ok(())
    }

    /// Source FullRetreat.SetFinalize removes only its own participants.
    /// Returning the gate to the inactive state when the final participant
    /// leaves resets animation readiness for the next command.
    pub fn release_game_warp_participant(&mut self, ship_id: i64) -> bool {
        let Some(gate_id) = self.game_warp_gate_by_ship.remove(&ship_id)
        else { return false };
        let empty = if let Some(session) =
            self.game_warp_gate_sessions.get_mut(&gate_id) {
            session.participants.remove(&ship_id);
            session.waiting.remove(&ship_id);
            if session.committed.remove(&ship_id) {
                self.pending_game_warps.retain(|&pair| pair != (ship_id, gate_id));
            }
            session.participants.is_empty()
        } else { false };
        if empty {
            self.game_warp_gate_sessions.remove(&gate_id);
        }
        true
    }

    /// Gate death is rare; ordinary reservations use O(1) release.
    pub(super) fn retire_game_warp_gate(&mut self, gate_id: i64) {
        if let Some(session) = self.game_warp_gate_sessions.remove(&gate_id) {
            self.pending_game_warps.retain(|&(_, gate)| gate != gate_id);
            for ship_id in session.participants {
                self.game_warp_gate_by_ship.remove(&ship_id);
            }
        }
    }

    /// Shared physical warp retirement for training policy, live-game
    /// policy and FullRetreat. Policy decides immediate vs animation-ready
    /// timing outside this method; all paths preserve the same TSV and
    /// emit ShipWarped before ShipDied, without attributed combat damage.
    pub(super) fn end_kill_warp_ship(
        &mut self, ship_id: i64, gate_id: i64,
    ) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let side = self.ships[index].side;
        let preserved_tsv = self.ships[index].vitals.tsv().max(0);
        self.ships[index].vitals.kill_without_hit();
        self.events.push(CombatEvent::ShipWarped {
            ship_id, gate_id, side, preserved_tsv,
        });
        self.retire_dead_ship_with_mode(index, 0, 0, true)
    }
}
