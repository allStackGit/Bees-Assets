//! Source Barge.ChargeForward, HitShip and StopCharge for RL control.
//! Phases, health, movement and collision all live in the normal combat world.

use super::*;
use crate::movement::STOP_MOVEMENT;
use crate::geometry::heading_towards;

const WINDUP: f32 = 2.0;
const CHARGING: f32 = 1.0;
const COOLDOWN: f32 = 10.0;
const CHARGE_SPEED: f32 = 80.0;
const FINISH_DAMAGE: i32 = 200;
const RENDERED_BARGE_ACTIVATE: u8 = 1 << 0;
const RENDERED_BARGE_STOP: u8 = 1 << 1;
const RENDERED_BARGE_FINISH: u8 = 1 << 2;

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct PolicyBargeCharge {
    pub(super) power: i32,
    /// 0 ready; 1 wind-up; 2 charging; 3 cooldown (Unity RlChargePhase).
    pub(super) phase: u8,
    pub(super) elapsed: f32,
    pub(super) heading: u16,
    #[serde(default)]
    pub(super) pending_rendered_transitions: u8,
}

/// A scripted Barge runs the same authored phase durations and physical
/// hit transaction as a policy Barge; its selected Bomb weapon and the
/// originating HiveMind command determine target and attribution.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct GameBargeCharge {
    pub(super) phase: u8, // 1 wind-up, 2 charge, 3 cooldown, 4 completed
    pub(super) elapsed: f32,
    pub(super) target_id: Option<i64>,
    /// Barge.ChargeForward aims at Level.ForceBounds(target.GetPosition)
    /// at wind-up completion, even when the Barge itself can override
    /// bounds (Ship.MoveToDirectionOfPoint always calls ForceBounds).
    pub(super) map_bounds: Aabb,
    /// Source Ship.CanOverrideBounds, supplied by the owning Level.
    pub(super) can_override_bounds: bool,
    pub(super) power: i32,
    pub(super) command_outcome_id: Option<i64>,
    /// Source SquadActionBox.Charge remembers an additional player click
    /// while wind-up, rush or cooldown owns the movement lock.
    #[serde(default)]
    pub(super) waiting_for_new_charge: bool,
    /// Logical WaitForSeconds transitions are applied to physics at the
    /// next fixed boundary. The bit order preserves activation/stop/finish
    /// when several rendered frames pass without a physics step.
    #[serde(default)]
    pub(super) pending_rendered_transitions: u8,
}

/// Source Barge wind-up, active charge, or cooldown captured from a
/// player-triggered ChargeForward. Command-owned charges retain their
/// command director state separately and are not accepted as scene seeds.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GameBargeChargeInitialState {
    pub phase: u8,
    pub elapsed_seconds: f32,
    #[serde(default)]
    pub command_owned: bool,
    #[serde(default)]
    pub queued_charge: bool,
    #[serde(default)]
    pub hit_ship_ids: Vec<i64>,
}

impl CombatWorld {
    /// Clear one attacker's contact ledger while retaining its victim-set
    /// allocation for the next charge by the same ship. The flat set remains
    /// the sole lookup path during per-tick contact checks.
    fn clear_barge_charge_hits_for(&mut self, ship_id: i64) {
        if let Some(victims) = self.barge_charge_hit_victims_by_ship.get_mut(&ship_id) {
            for &victim in victims.iter() {
                self.barge_charge_hits.remove(&(ship_id, victim));
            }
            victims.clear();
        }
    }

    /// Remove all remembered contacts where this ship was either the
    /// charging Barge or a victim. Victim cleanup runs only at retirement.
    pub(super) fn retire_barge_charge_contacts(&mut self, ship_id: i64) {
        self.clear_barge_charge_hits_for(ship_id);
        for (&attacker, victims) in &mut self.barge_charge_hit_victims_by_ship {
            if let Some(index) = victims.iter().position(|&victim| victim == ship_id) {
                victims.swap_remove(index);
                self.barge_charge_hits.remove(&(attacker, ship_id));
            }
        }
        self.barge_charge_hit_victims_by_ship
            .retain(|_, victims| !victims.is_empty());
    }

    /// Initiate a real scripted Barge.ChargeForward only after the owning
    /// Level's HasTargetsWithinChargingRange verified heading, obstacles
    /// and current Charge.ShipsWithinRange membership. This world checks
    /// the originally reserved Bomb target, real ship state and movement
    /// profile before accepting the command.
    pub fn try_start_game_barge_charge(
        &mut self, ship_id: i64, command_outcome_id: Option<i64>,
        map_bounds: Aabb, can_override_bounds: bool,
    ) -> Result<bool, CombatWorldError> {
        if !map_bounds.min.is_finite() || !map_bounds.max.is_finite() ||
            map_bounds.min.x > map_bounds.max.x ||
            map_bounds.min.y > map_bounds.max.y {
            return Err(CombatWorldError::InvalidGameMovementOrder);
        }
        if command_outcome_id.is_some_and(|id| id <= 0) {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        let &ship_index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[ship_index].ship_type != 0 {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        if self.frozen_after_elimination ||
            self.ships[ship_index].vitals.is_dead() ||
            !self.physics.ships()[ship_index].active {
            return Ok(false);
        }
        if self.policy_ship_runtime.contains_key(&ship_id) {
            return Err(CombatWorldError::UnsupportedPolicyActions);
        }
        if self.game_barge_charges.contains_key(&ship_id) {
            return Ok(false);
        }
        self.validate_ship_game_order(ship_id)?;
        let weapon_id = *self.game_bomb_weapon_by_ship.get(&ship_id)
            .ok_or(CombatWorldError::InvalidBombTarget)?;
        let held = self.reservations.held_by(weapon_id)
            .ok_or(CombatWorldError::InvalidBombTarget)?;
        if held.side != self.ships[ship_index].side {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        let Some(&target_index) = self.ship_by_id.get(&held.target_id) else {
            return Ok(false);
        };
        if self.ships[target_index].vitals.is_dead() ||
            !self.physics.ships()[target_index].active ||
            self.ships[target_index].side == held.side {
            return Ok(false);
        }
        let target_id = held.target_id;
        let power = held.amount;
        self.begin_game_barge_charge(ship_index, Some(target_id),
            map_bounds, can_override_bounds, power, command_outcome_id)
    }

    /// An exact non-policy Barge prefab can be activated by the player
    /// even without a BombingRun target reservation, as in Unity's
    /// SquadActionBox.Charge -> Barge.ChargeForward(null).
    pub fn configure_game_barge(
        &mut self, ship_id: i64, power: i32, can_override_bounds: bool,
    ) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[index].ship_type != 0 ||
            self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active || power < 0 ||
            self.policy_ship_runtime.contains_key(&ship_id) ||
            self.game_barge_player_config.contains_key(&ship_id) {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        self.game_barge_player_config.insert(ship_id, (power, can_override_bounds));
        Ok(())
    }

    /// Restore a source-authored, player-triggered ChargeForward after the
    /// Barge's static ability configuration and imported motion are installed.
    /// This carries the one physical timer owner through scene handoff; a
    /// server command identity or targeted Charge run is never fabricated.
    pub fn restore_manual_game_barge_charge(
        &mut self, ship_id: i64, initial: GameBargeChargeInitialState,
    ) -> Result<(), CombatWorldError> {
        if initial.command_owned || !(1..=3).contains(&initial.phase) ||
            !initial.elapsed_seconds.is_finite() || initial.elapsed_seconds < 0.0 ||
            (initial.phase == 0 && initial.queued_charge) ||
            (initial.phase != 2 && !initial.hit_ship_ids.is_empty()) {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let Some(&(power, can_override_bounds)) = self.game_barge_player_config.get(&ship_id)
            else { return Err(CombatWorldError::InvalidPolicyBarge) };
        let side = self.ships[index].side;
        let mut unique_hits = HashSet::with_capacity(initial.hit_ship_ids.len());
        for &target_id in &initial.hit_ship_ids {
            let Some(&target_index) = self.ship_by_id.get(&target_id) else {
                return Err(CombatWorldError::InvalidPolicyBarge);
            };
            if target_id <= 0 || target_id == ship_id || !unique_hits.insert(target_id) ||
                self.ships[target_index].side == side ||
                self.ships[target_index].vitals.is_dead() ||
                !self.physics.ships()[target_index].active {
                return Err(CombatWorldError::InvalidPolicyBarge);
            }
        }
        if self.ships[index].ship_type != 0 || self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active ||
            self.policy_ship_runtime.contains_key(&ship_id) ||
            self.game_barge_charges.contains_key(&ship_id) ||
            self.physics.ships()[index].motion.is_policy_controlled {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        let map_bounds = self.level_geometry.as_ref()
            .ok_or(CombatWorldError::InvalidGameMovementOrder)?.map_bounds;
        self.game_barge_charges.insert(ship_id, GameBargeCharge {
            phase: initial.phase,
            elapsed: initial.elapsed_seconds,
            target_id: None,
            map_bounds,
            can_override_bounds,
            power,
            command_outcome_id: None,
            waiting_for_new_charge: initial.queued_charge,
            pending_rendered_transitions: 0,
        });
        self.clear_barge_charge_hits_for(ship_id);
        for target_id in initial.hit_ship_ids {
            self.barge_charge_hits.insert((ship_id, target_id));
            self.barge_charge_hit_victims_by_ship.entry(ship_id)
                .or_default().push(target_id);
        }
        self.physics.ships_mut()[index].motion.cannot_change_movement_orders = true;
        Ok(())
    }

    /// Restore an active scripted Charge command's per-Barge physical
    /// phase after the Bomb target lease and source motion are installed.
    pub fn restore_command_game_barge_charge(
        &mut self, ship_id: i64, initial: GameBargeChargeInitialState,
    ) -> Result<(), CombatWorldError> {
        if !initial.command_owned || !(1..=4).contains(&initial.phase) ||
            !initial.elapsed_seconds.is_finite() || initial.elapsed_seconds < 0.0 ||
            initial.phase == 4 && (initial.elapsed_seconds != 0.0 ||
                initial.queued_charge || !initial.hit_ship_ids.is_empty()) ||
            (initial.phase != 2 && !initial.hit_ship_ids.is_empty()) {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let Some(&(power, can_override_bounds)) = self.game_barge_player_config.get(&ship_id)
            else { return Err(CombatWorldError::InvalidPolicyBarge) };
        if self.ships[index].ship_type != 0 || self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active ||
            self.policy_ship_runtime.contains_key(&ship_id) ||
            self.game_barge_charges.contains_key(&ship_id) ||
            self.physics.ships()[index].motion.is_policy_controlled {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        // A dying source target can clear Bomb.TargetShip while the Barge's
        // coroutine still owns its wind-up. In that case ChargeForward
        // completes the wind-up along the already-authored heading.
        let target_id = self.game_bomb_current_target(ship_id);
        let side = self.ships[index].side;
        let mut unique_hits = HashSet::with_capacity(initial.hit_ship_ids.len());
        for &target_id in &initial.hit_ship_ids {
            let Some(&target_index) = self.ship_by_id.get(&target_id) else {
                return Err(CombatWorldError::InvalidPolicyBarge);
            };
            if target_id <= 0 || target_id == ship_id || !unique_hits.insert(target_id) ||
                self.ships[target_index].side == side ||
                self.ships[target_index].vitals.is_dead() ||
                !self.physics.ships()[target_index].active {
                return Err(CombatWorldError::InvalidPolicyBarge);
            }
        }
        let map_bounds = self.level_geometry.as_ref()
            .ok_or(CombatWorldError::InvalidGameMovementOrder)?.map_bounds;
        self.game_barge_charges.insert(ship_id, GameBargeCharge {
            phase: initial.phase,
            elapsed: initial.elapsed_seconds,
            target_id,
            map_bounds,
            can_override_bounds,
            power,
            command_outcome_id: None,
            waiting_for_new_charge: initial.queued_charge,
            pending_rendered_transitions: 0,
        });
        self.clear_barge_charge_hits_for(ship_id);
        for target_id in initial.hit_ship_ids {
            self.barge_charge_hits.insert((ship_id, target_id));
            self.barge_charge_hit_victims_by_ship.entry(ship_id)
                .or_default().push(target_id);
        }
        if initial.phase != 4 {
            self.physics.ships_mut()[index].motion.cannot_change_movement_orders = true;
        }
        Ok(())
    }

    pub fn player_game_barge_configured(&self, ship_id: i64) -> bool {
        self.game_barge_player_config.contains_key(&ship_id)
    }

    pub fn player_game_barge_charge_ready(&self, ship_id: i64) -> bool {
        if self.frozen_after_elimination ||
            !self.game_barge_player_config.contains_key(&ship_id) ||
            !self.game_ship_steering.contains_key(&ship_id) ||
            self.pending_player_barge_charges.contains(&ship_id) {
            return false;
        }
        let Some(ship) = self.ship(ship_id) else { return false };
        let Some(body) = self.ship_body(ship_id) else { return false };
        if ship.vitals.is_dead() || !body.active || body.motion.is_policy_controlled {
            return false;
        }
        // Unity SquadActionBox.Charge records WaitingForNewCharge while a
        // running ChargeForward holds the movement lock. Repeated clicks
        // coalesce; a completed command-owned charge retains its completion
        // token until the owning command director finalizes it.
        if let Some(charge) = self.game_barge_charges.get(&ship_id) {
            return charge.phase != 4 && !charge.waiting_for_new_charge;
        }
        !body.motion.cannot_change_movement_orders
    }

    /// A read-only UI projection of the source WaitingForNewCharge flag.
    /// Also covers the fixed-step input queued before the first wind-up
    /// and a completed command awaiting its ordinary finalization.
    pub fn player_game_barge_charge_queued(&self, ship_id: i64) -> bool {
        self.pending_player_barge_charges.contains(&ship_id) ||
            self.game_barge_charges.get(&ship_id)
                .is_some_and(|charge| charge.waiting_for_new_charge)
    }

    pub fn queue_player_barge_charge(
        &mut self, ship_id: i64,
    ) -> Result<bool, CombatWorldError> {
        if !self.game_barge_player_config.contains_key(&ship_id) {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        if !self.player_game_barge_charge_ready(ship_id) { return Ok(false); }
        if let Some(charge) = self.game_barge_charges.get_mut(&ship_id) {
            charge.waiting_for_new_charge = true;
        } else {
            self.pending_player_barge_charges.push(ship_id);
        }
        Ok(true)
    }

    pub(super) fn apply_pending_player_barge_charges(
        &mut self,
    ) -> Result<(), CombatWorldError> {
        // Player input is prepared before the fixed-step command handoff.
        // A HiveMind or scripted order can acquire a movement lock during
        // that interval; it must not be silently superseded by a queued
        // local ChargeForward. Keep the accepted input in the same bounded
        // one-click queue until ordinary game movement can resume.
        self.deferred_player_barge_charges.clear();
        for index in 0..self.pending_player_barge_charges.len() {
            let ship_id = self.pending_player_barge_charges[index];
            let Some(&(power, can_override_bounds)) =
                self.game_barge_player_config.get(&ship_id) else { continue };
            let Some(&ship_index) = self.ship_by_id.get(&ship_id) else { continue };
            let body = &self.physics.ships()[ship_index];
            if self.frozen_after_elimination ||
                self.ships[ship_index].vitals.is_dead() ||
                !body.active || body.motion.is_policy_controlled ||
                !self.game_ship_steering.contains_key(&ship_id) {
                continue;
            }
            if let Some(charge) = self.game_barge_charges.get_mut(&ship_id) {
                if charge.phase == 4 {
                    // The command director still owns the completion
                    // receipt. Recheck only after finalization releases it.
                    self.deferred_player_barge_charges.push(ship_id);
                } else {
                    // A charge started after input admission. Its source
                    // WaitingForNewCharge latch owns this click now.
                    charge.waiting_for_new_charge = true;
                }
                continue;
            }
            if body.motion.cannot_change_movement_orders {
                self.deferred_player_barge_charges.push(ship_id);
                continue;
            }
            let map_bounds = self.level_geometry.as_ref()
                .ok_or(CombatWorldError::InvalidGameMovementOrder)?
                .map_bounds;
            self.validate_ship_game_order(ship_id)?;
            self.begin_game_barge_charge(ship_index, None, map_bounds,
                can_override_bounds, power, None)?;
        }
        std::mem::swap(
            &mut self.pending_player_barge_charges,
            &mut self.deferred_player_barge_charges,
        );
        self.deferred_player_barge_charges.clear();
        Ok(())
    }

    /// The original targeted command and manual forward charge share one
    /// phase/collision/recoil machine; only target choice and attribution
    /// differ, not physics or combat damage.
    fn begin_game_barge_charge(
        &mut self, ship_index: usize, target_id: Option<i64>,
        map_bounds: Aabb, can_override_bounds: bool, power: i32,
        command_outcome_id: Option<i64>,
    ) -> Result<bool, CombatWorldError> {
        let ship_id = self.ships[ship_index].entity_id;
        self.stop_ship_game_movement(ship_id)?;
        self.physics.ships_mut()[ship_index].motion
            .cannot_change_movement_orders = true;
        self.clear_barge_charge_hits_for(ship_id);
        self.game_barge_charges.insert(ship_id, GameBargeCharge {
            phase: 1, elapsed: 0.0, target_id,
            map_bounds, can_override_bounds, power, command_outcome_id,
            waiting_for_new_charge: false,
            pending_rendered_transitions: 0,
        });
        self.game_barge_measurements.starts += 1;
        self.events.push(CombatEvent::BargeChargeStarted { ship_id });
        Ok(true)
    }

    pub fn game_barge_charge_completed(&self, ship_id: i64) -> Option<bool> {
        self.game_barge_charges.get(&ship_id)
            .map(|state| state.phase == 4)
    }

    /// Read-only source Barge animation clock. This exposes the actual
    /// CombatWorld charge phase to optional local/LAN presentation; the
    /// renderer does not own a parallel charge timer or invent visual
    /// state from elapsed wall time. 1=wind-up, 2=active rush. Cooldown,
    /// ready, finished and dead ships display no charge overlay.
    pub fn barge_charge_visual_phase(&self, ship_id: i64) -> Option<(u8, f32)> {
        if !self.ship(ship_id).is_some_and(|ship|
            ship.ship_type == 0 && !ship.vitals.is_dead()) {
            return None;
        }
        if let Some(state) = self.game_barge_charges.get(&ship_id) {
            return matches!(state.phase, 1 | 2)
                .then_some((state.phase, state.elapsed.max(0.0)));
        }
        let runtime = self.policy_ship_runtime.get(&ship_id)?;
        let PolicyShipSpecial::Barge(state) = runtime.special? else {
            return None;
        };
        matches!(state.phase, 1 | 2)
            .then_some((state.phase, state.elapsed.max(0.0)))
    }

    /// Charge.SetFinalize cancels wind-up/charge/cooldown and resets its
    /// movement lock. All in-flight game charges have one owner, the
    /// authoritative Barge ship; no orphan timer can fire after reset.
    pub fn reset_game_barge_charge(&mut self, ship_id: i64) {
        let Some(charge) = self.game_barge_charges.remove(&ship_id) else {
            return;
        };
        self.clear_barge_charge_hits_for(ship_id);
        let Some(&index) = self.ship_by_id.get(&ship_id) else {
            return;
        };
        if self.physics.ships()[index].active &&
            !self.ships[index].vitals.is_dead() {
            let motion = &mut self.physics.ships_mut()[index].motion;
            motion.cannot_change_movement_orders = false;
            motion.current_speed = motion.base_speed;
            if charge.phase != 4 {
                // The old charge's direction is still in steering. While
                // the movement lock was held, the replacement's point
                // orders were stored independently in pending_game_point_orders.
                // Stop only old steering; retain those pending orders for
                // the normal next-tick unlocked-order handoff. After phase 4
                // a replacement could already have installed new steering.
                if let Some(controller) = self.game_ship_steering.get_mut(&ship_id) {
                    controller.stop(motion);
                } else {
                    motion.stop_moving();
                }
            }
            // A completed command-owned charge cannot be replaced before
            // its owner observes phase 4. Deliver a queued player click
            // through the ordinary next-tick input path after finalization.
            if charge.phase == 4 && charge.target_id.is_some() &&
                charge.waiting_for_new_charge &&
                self.game_barge_player_config.contains_key(&ship_id) &&
                !self.pending_player_barge_charges.contains(&ship_id) {
                self.pending_player_barge_charges.push(ship_id);
            }
        }
    }

    /// Unity Barge.ChargeForward / StopCharge / FinishCoolDown. Gameplay
    /// uses rendered scaled time; headless simulation keeps its fixed clock.
    pub(super) fn advance_game_barge_phases(
        &mut self, dt: f32,
    ) -> Result<(), CombatWorldError> {
        let rendered_clock = self.rendered_game_clock;
        self.game_barge_transitions.clear();
        for (&ship_id, charge) in &mut self.game_barge_charges {
            if rendered_clock {
                let pending = std::mem::take(&mut charge.pending_rendered_transitions);
                for (bit, phase) in [
                    (RENDERED_BARGE_ACTIVATE, 2),
                    (RENDERED_BARGE_STOP, 3),
                    (RENDERED_BARGE_FINISH, 4),
                ] {
                    if pending & bit != 0 {
                        self.game_barge_transitions.push((ship_id, phase));
                    }
                }
            } else {
                if charge.phase == 4 { continue }
                charge.elapsed += dt;
                match charge.phase {
                    1 if charge.elapsed >= WINDUP => {
                        charge.phase = 2;
                        charge.elapsed -= WINDUP;
                        self.game_barge_transitions.push((ship_id, 2));
                    }
                    2 if charge.elapsed >= CHARGING =>
                        self.game_barge_transitions.push((ship_id, 3)),
                    3 if charge.elapsed >= COOLDOWN =>
                        self.game_barge_transitions.push((ship_id, 4)),
                    _ => {}
                }
            }
        }
        for transition_index in 0..self.game_barge_transitions.len() {
            let (ship_id, next_phase) =
                self.game_barge_transitions[transition_index];
            let Some(&index) = self.ship_by_id.get(&ship_id) else {
                self.game_barge_charges.remove(&ship_id);
                continue;
            };
            if self.ships[index].vitals.is_dead() ||
                !self.physics.ships()[index].active {
                self.game_barge_charges.remove(&ship_id);
                continue;
            }
            match next_phase {
                2 => {
                    let charge = self.game_barge_charges[&ship_id];
                    let origin = self.physics.ships()[index].motion.position;
                    let rotation = self.physics.ships()[index].motion
                        .rotation_degrees;
                    let heading = charge.target_id
                        .and_then(|id| self.ship_body(id).filter(|body| body.active)
                        .and_then(|body| self.ship(id)
                            .filter(|target| !target.vitals.is_dead())
                            .map(|_| {
                                let destination = Vec2::new(
                                    body.motion.position.x.clamp(
                                        charge.map_bounds.min.x,
                                        charge.map_bounds.max.x,
                                    ),
                                    body.motion.position.y.clamp(
                                        charge.map_bounds.min.y,
                                        charge.map_bounds.max.y,
                                    ),
                                );
                                destination - origin
                            })))
                        .map_or(rotation, heading_towards);
                    // ChargeForward briefly releases the movement lock to
                    // install its heading. Unity's MoveInDirection stops
                    // *current* movement but does not erase the separately
                    // stored WaitingTargetCoordinates from the wind-up.
                    // Public move_ship_in_direction would clear that pending
                    // order; use the same steering operation directly here.
                    let steering = self.game_ship_steering.get_mut(&ship_id)
                        .ok_or(CombatWorldError::MissingGameMovementProfile)?;
                    let motion = &mut self.physics.ships_mut()[index].motion;
                    motion.cannot_change_movement_orders = false;
                    if !steering.set_direction(motion, heading) {
                        return Err(CombatWorldError::InvalidGameMovementOrder);
                    }
                    motion.current_speed = CHARGE_SPEED;
                    motion.cannot_change_movement_orders = true;
                    self.events.push(CombatEvent::BargeChargeActivated { ship_id });
                }
                3 => self.stop_game_barge_charge(ship_id, true)?,
                4 => {
                    let motion = &mut self.physics.ships_mut()[index].motion;
                    motion.current_speed = motion.base_speed;
                    motion.cannot_change_movement_orders = false;
                    self.game_ship_steering.get_mut(&ship_id)
                        .ok_or(CombatWorldError::MissingGameMovementProfile)?
                        .stop(motion);
                    if let Some(charge) = self.game_barge_charges.get_mut(&ship_id) {
                        charge.phase = 4;
                    }
                    self.game_barge_measurements.completions += 1;
                    // A manually triggered ChargeForward has no command
                    // owner that will later retire the completed state.
                    // Release it at the normal cooldown boundary to avoid
                    // scanning inert per-ship timers forever. Targeted
                    // commands retain their completion token until their
                    // existing command-finalization path observes it.
                    if let Some(charge) = self.game_barge_charges.get(&ship_id)
                        .copied().filter(|charge| charge.target_id.is_none())
                    {
                        self.reset_game_barge_charge(ship_id);
                        // FinishCoolDown immediately calls ChargeForward
                        // when WaitingForNewCharge was set. It uses the same
                        // gameplay charge engine and preserves its normal
                        // wind-up, collision and recoil behavior.
                        if charge.waiting_for_new_charge {
                            if let Some(&(power, can_override_bounds)) =
                                self.game_barge_player_config.get(&ship_id)
                            {
                                self.begin_game_barge_charge(index, None,
                                    charge.map_bounds, can_override_bounds, power, None)?;
                            }
                        }
                    }
                }
                _ => unreachable!("authored game Barge phase"),
            }
        }
        Ok(())
    }

    /// Advance source WaitForSeconds phases once per rendered frame. Phase
    /// state is immediately visible to command/UI owners; physical movement,
    /// damage and events are deferred to the next fixed boundary.
    pub fn advance_rendered_game_barge_timers(&mut self, dt: f32) {
        if !self.rendered_game_clock || !dt.is_finite() || dt < 0.0 { return; }
        for charge in self.game_barge_charges.values_mut() {
            if charge.phase == 4 { continue; }
            charge.elapsed += dt;
            let transition = match charge.phase {
                1 if charge.elapsed >= WINDUP => Some((2, RENDERED_BARGE_ACTIVATE)),
                2 if charge.elapsed >= CHARGING => Some((3, RENDERED_BARGE_STOP)),
                3 if charge.elapsed >= COOLDOWN => Some((4, RENDERED_BARGE_FINISH)),
                _ => None,
            };
            if let Some((phase, pending)) = transition {
                charge.phase = phase;
                charge.elapsed = 0.0;
                charge.pending_rendered_transitions |= pending;
            }
        }
        for runtime in self.policy_ship_runtime.values_mut() {
            let Some(PolicyShipSpecial::Barge(charge)) = runtime.special.as_mut()
                else { continue };
            if charge.phase == 0 { continue; }
            charge.elapsed += dt;
            let transition = match charge.phase {
                1 if charge.elapsed >= WINDUP => Some((2, RENDERED_BARGE_ACTIVATE)),
                2 if charge.elapsed >= CHARGING => Some((3, RENDERED_BARGE_STOP)),
                3 if charge.elapsed >= COOLDOWN => Some((0, RENDERED_BARGE_FINISH)),
                _ => None,
            };
            if let Some((phase, pending)) = transition {
                charge.phase = phase;
                charge.elapsed = 0.0;
                charge.pending_rendered_transitions |= pending;
            }
        }
    }

    fn stop_game_barge_charge(
        &mut self, ship_id: i64, timer_transition: bool,
    ) -> Result<(), CombatWorldError> {
        let Some(&index) = self.ship_by_id.get(&ship_id) else {
            return Ok(());
        };
        let Some(charge) = self.game_barge_charges.get_mut(&ship_id)
        else { return Ok(()) };
        if charge.phase == 2 {
            charge.phase = 3;
            charge.elapsed = 0.0;
        } else if !(timer_transition && matches!(charge.phase, 3 | 4)) {
            return Ok(())
        }
        let steering = self.game_ship_steering.get_mut(&ship_id)
            .ok_or(CombatWorldError::MissingGameMovementProfile)?;
        let motion = &mut self.physics.ships_mut()[index].motion;
        motion.current_speed = 0.0;
        // Unity StopCharge calls StopMoving, clearing TargetDirection
        // as well as velocity. Otherwise fixed_step would continue
        // turning the stationary Barge throughout cooldown.
        // The separate WaitingTargetCoordinates must survive.
        steering.stop(motion);
        motion.cannot_change_movement_orders = true;
        self.clear_barge_charge_hits_for(ship_id);
        self.game_barge_measurements.stops += 1;
        self.events.push(CombatEvent::BargeChargeStopped { ship_id });
        if let Some(delta) = self.ships[index].vitals
            .apply_damage(FINISH_DAMAGE, false)? {
            self.reservations.target_health_changed(
                ship_id, self.ships[index].vitals.health(),
            );
            self.events.push(CombatEvent::UnattributedDamage {
                target_id: ship_id, delta,
            });
            if delta.killed {
                self.retire_dead_ship(index, 0, 0)?;
            }
        }
        Ok(())
    }

    /// Unity MapBorder.OnTriggerEnter2D calls StopCharge when a game Barge
    /// is still in its forward-charge phase. This consumes the existing
    /// primary-hull entry stream, not another all-ship border scan.
    /// Charge stops only on ENTER, not while resting inside the border.
    pub(super) fn resolve_game_barge_border_contacts(
        &mut self,
    ) -> Result<(), CombatWorldError> {
        // Most training worlds never run scripted Barge commands. Keep
        // their extra border-event processing constant-time and empty.
        if self.game_barge_charges.is_empty() ||
            self.physics.ship_obstacle_entries().is_empty() {
            return Ok(());
        }
        for i in 0..self.physics.ship_obstacle_entries().len() {
            let contact = self.physics.ship_obstacle_entries()[i];
            let Some(&obstacle_index) =
                self.obstacle_by_id.get(&contact.obstacle_id)
            else { continue };
            if self.obstacles[obstacle_index].kind != ObstacleKind::MapBorder {
                continue;
            }
            if self.ship_bounds_overrides.contains(&contact.ship_id) {
                // MapBorder returns immediately for source
                // Ship.CanOverrideBounds, before Barge.StopCharge.
                continue;
            }
            if self.game_barge_charges.get(&contact.ship_id)
                .is_some_and(|charge|
                    charge.phase == 2 && !charge.can_override_bounds
                ) {
                self.stop_game_barge_charge(contact.ship_id, false)?;
                self.game_barge_measurements.border_stops += 1;
            }
        }
        Ok(())
    }

    /// Shared real hull-contact broadphase and identical Barge recoil
    /// transaction used by policy charges. No guessed contact radius.
    pub(super) fn resolve_game_barge_contacts(
        &mut self, collisions: &CollisionMatrix,
    ) -> Result<(), CombatWorldError> {
        let mut after_id = 0_i64;
        loop {
            use std::ops::Bound::{Excluded, Unbounded};
            let next = self.game_barge_charges
                .range((Excluded(after_id), Unbounded))
                .find_map(|(&id, state)|
                    (state.phase == 2).then_some(id)
                );
            let Some(ship_id) = next else { break };
            after_id = ship_id;
            let Some(&index) = self.ship_by_id.get(&ship_id) else { continue };
            let charge = self.game_barge_charges[&ship_id];
            let side = self.ships[index].side;
            if self.physics.ship_contact_candidates(
                index, &mut self.barge_contact_candidates,
            ) {
                self.game_barge_measurements.grid_rebuilds += 1;
            }
            self.game_barge_measurements.candidates +=
                self.barge_contact_candidates.len() as u64;
            for i in 0..self.barge_contact_candidates.len() {
                let target_index = self.barge_contact_candidates[i];
                if !self.physics.ships()[index].active ||
                    self.ships[index].vitals.is_dead() {
                    break;
                }
                let target_id = self.ships[target_index].entity_id;
                if index == target_index || self.ships[target_index].side == side ||
                    self.ships[target_index].vitals.is_dead() ||
                    !self.physics.ships()[target_index].active ||
                    self.barge_charge_hits.contains(&(ship_id, target_id)) {
                    continue;
                }
                self.game_barge_measurements.contact_checks += 1;
                if !self.physics.ship_hulls_overlap(
                    index, target_index, collisions,
                ) { continue }
                if self.barge_charge_hits.insert((ship_id, target_id)) {
                    self.barge_charge_hit_victims_by_ship.entry(ship_id)
                        .or_default().push(target_id);
                }
                self.game_barge_measurements.hits += 1;
                let (enemy_killed, barge_killed) =
                    self.apply_barge_charge_hit(
                        index, target_index, charge.power,
                        charge.command_outcome_id,
                    )?;
                if barge_killed { break }
                if !enemy_killed {
                    self.stop_game_barge_charge(ship_id, false)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// The authored Charge.Power comes from Barge.Weapons[0].Power.
    pub fn configure_policy_barge(
        &mut self, ship_id: i64, charge_power: i32,
    ) -> Result<(), CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[index].ship_type != 0 ||
            self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active || charge_power < 0 {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        let runtime = self.policy_ship_runtime.get_mut(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if runtime.special.is_some() {
            return Err(CombatWorldError::InvalidPolicyBarge);
        }
        runtime.special = Some(PolicyShipSpecial::Barge(PolicyBargeCharge {
            power: charge_power, phase: 0, elapsed: 0.0,
            heading: STOP_MOVEMENT,
            pending_rendered_transitions: 0,
        }));
        Ok(())
    }

    /// The RL special reserves charge immediately and prevents later
    /// movement actions from interrupting its phase-locked heading.
    pub(super) fn try_begin_policy_barge_charge(
        &mut self, ship_id: i64,
    ) -> Result<bool, CombatWorldError> {
        let &index = self.ship_by_id.get(&ship_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let Some(PolicyShipSpecial::Barge(barge)) =
            self.policy_ship_runtime.get_mut(&ship_id)
                .and_then(|runtime| runtime.special.as_mut())
        else {
            return Err(CombatWorldError::InvalidPolicyBarge);
        };
        if barge.phase != 0 || barge.pending_rendered_transitions != 0 ||
            self.ships[index].vitals.is_dead() {
            return Ok(false);
        }
        barge.phase = 1;
        barge.elapsed = 0.0;
        let motion = &mut self.physics.ships_mut()[index].motion;
        motion.stop_moving();
        motion.cannot_change_movement_orders = true;
        self.clear_barge_charge_hits_for(ship_id);
        self.events.push(CombatEvent::BargeChargeStarted { ship_id });
        self.policy_special_measurements.barge_charges_started += 1;
        Ok(true)
    }

    /// Barge's phase timers use the simulation dt, matching its scaled
    /// training clock. The original Unity coroutine moves forward on the
    /// heading at wind-up completion, not toward a guessed enemy position.
    pub(super) fn advance_policy_barge_phases(
        &mut self, dt: f32,
    ) -> Result<(), CombatWorldError> {
        let rendered_clock = self.rendered_game_clock;
        self.policy_barge_transitions.clear();
        for (&ship_id, runtime) in &mut self.policy_ship_runtime {
            let Some(PolicyShipSpecial::Barge(barge)) =
                runtime.special.as_mut() else { continue };
            if rendered_clock {
                if barge.pending_rendered_transitions & RENDERED_BARGE_ACTIVATE != 0 {
                    barge.pending_rendered_transitions &= !RENDERED_BARGE_ACTIVATE;
                    let index = self.ship_by_id[&ship_id];
                    let motion = &mut self.physics.ships_mut()[index].motion;
                    barge.heading = motion.rotation_degrees.round_ties_even()
                        .rem_euclid(360.0) as u16;
                    motion.current_speed = CHARGE_SPEED;
                    motion.movement_direction = barge.heading;
                    motion.cannot_change_movement_orders = true;
                    self.events.push(CombatEvent::BargeChargeActivated { ship_id });
                }
                if barge.pending_rendered_transitions & RENDERED_BARGE_STOP != 0 {
                    self.policy_barge_transitions.push((ship_id, 3));
                }
                if barge.pending_rendered_transitions & RENDERED_BARGE_FINISH != 0 {
                    self.policy_barge_transitions.push((ship_id, 4));
                }
                continue;
            }
            if barge.phase == 0 { continue; }
            barge.elapsed += dt;
            let index = self.ship_by_id[&ship_id];
            let motion = &mut self.physics.ships_mut()[index].motion;
            match barge.phase {
                1 if barge.elapsed >= WINDUP => {
                    barge.phase = 2;
                    barge.elapsed -= WINDUP;
                    barge.heading = motion.rotation_degrees.round_ties_even()
                        .rem_euclid(360.0) as u16;
                    motion.current_speed = CHARGE_SPEED;
                    motion.movement_direction = barge.heading;
                    motion.cannot_change_movement_orders = true;
                    self.events.push(CombatEvent::BargeChargeActivated { ship_id });
                }
                2 if barge.elapsed >= CHARGING => {
                    barge.phase = 4;
                    self.policy_barge_transitions.push((ship_id, 4));
                }
                3 if barge.elapsed >= COOLDOWN => {
                    barge.phase = 0;
                    barge.elapsed = 0.0;
                    motion.current_speed = motion.base_speed;
                    motion.cannot_change_movement_orders = false;
                    motion.stop_moving();
                }
                _ => {}
            }
        }
        if rendered_clock {
            // Preserve source ordering: every stop is applied before any
            // cooldown completion, with each queue already in stable ID order.
            for phase in [3, 4] {
                for transition_index in 0..self.policy_barge_transitions.len() {
                    let (ship_id, transition) =
                        self.policy_barge_transitions[transition_index];
                    if transition != phase { continue; }
                    let pending = self.policy_ship_runtime.get(&ship_id)
                        .and_then(|runtime| runtime.special)
                        .and_then(|special| match special {
                            PolicyShipSpecial::Barge(barge) =>
                                Some(barge.pending_rendered_transitions),
                            _ => None,
                        }).unwrap_or(0);
                    let bit = if phase == 3 {
                        RENDERED_BARGE_STOP
                    } else {
                        RENDERED_BARGE_FINISH
                    };
                    if pending & bit == 0 { continue; }
                    if let Some(PolicyShipSpecial::Barge(barge)) = self.policy_ship_runtime
                        .get_mut(&ship_id).and_then(|runtime| runtime.special.as_mut()) {
                        barge.pending_rendered_transitions &= !bit;
                    }
                    if phase == 3 {
                        self.finish_policy_barge_charge(ship_id, true)?;
                    } else {
                        let index = self.ship_by_id[&ship_id];
                        let motion = &mut self.physics.ships_mut()[index].motion;
                        motion.current_speed = motion.base_speed;
                        motion.cannot_change_movement_orders = false;
                        motion.stop_moving();
                    }
                }
            }
        } else {
            for transition_index in 0..self.policy_barge_transitions.len() {
                let (ship_id, phase) = self.policy_barge_transitions[transition_index];
                if phase == 4 {
                    self.finish_policy_barge_charge(ship_id, false)?;
                }
            }
        }
        Ok(())
    }

    /// End the active rush exactly once: source StopCharge applies the
    /// fixed 200-damage exhaustion before the 10-second cooldown.
    fn finish_policy_barge_charge(
        &mut self, ship_id: i64, rendered_transition: bool,
    ) -> Result<(), CombatWorldError> {
        let Some(&index) = self.ship_by_id.get(&ship_id) else {
            return Err(CombatWorldError::UnknownShip);
        };
        let Some(PolicyShipSpecial::Barge(barge)) =
            self.policy_ship_runtime.get_mut(&ship_id)
                .and_then(|runtime| runtime.special.as_mut())
        else { return Ok(()) };
        if barge.phase != 2 && barge.phase != 4 &&
            !(rendered_transition && matches!(barge.phase, 0 | 3))
        { return Ok(()); }
        let rendered_phase = rendered_transition.then_some((barge.phase, barge.elapsed));
        barge.phase = 3;
        barge.elapsed = 0.0;
        let motion = &mut self.physics.ships_mut()[index].motion;
        motion.current_speed = 0.0;
        motion.stop_moving();
        motion.cannot_change_movement_orders = true;
        self.clear_barge_charge_hits_for(ship_id);
        self.events.push(CombatEvent::BargeChargeStopped { ship_id });
        self.policy_special_measurements.barge_charges_stopped += 1;
        if let Some(delta) = self.ships[index].vitals
            .apply_damage(FINISH_DAMAGE, false)? {
            self.reservations.target_health_changed(
                ship_id, self.ships[index].vitals.health(),
            );
            self.events.push(CombatEvent::UnattributedDamage {
                target_id: ship_id, delta,
            });
            if delta.killed {
                self.retire_dead_ship(index, 0, 0)?;
            }
        }
        if let Some((phase, elapsed)) = rendered_phase {
            if let Some(PolicyShipSpecial::Barge(barge)) = self.policy_ship_runtime
                .get_mut(&ship_id).and_then(|runtime| runtime.special.as_mut()) {
                barge.phase = phase;
                barge.elapsed = elapsed;
            }
        }
        Ok(())
    }

    /// Unity calls HitShip for physical trigger enter/stay. A Barge
    /// damages each enemy once per charge and takes .75 of the actually
    /// applied target health damage as reciprocal self-inflicted recoil.
    pub(super) fn resolve_policy_barge_contacts(
        &mut self, collisions: &CollisionMatrix,
    ) -> Result<(), CombatWorldError> {
        // Advance by stable ship ID, not a mutable roster offset.
        // A lethal charge may remove this or another policy controller.
        let mut after_id = 0_i64;
        loop {
            use std::ops::Bound::{Excluded, Unbounded};
            let next = self.policy_ship_runtime
                .range((Excluded(after_id), Unbounded))
                .next().map(|(&ship_id, _)| ship_id);
            let Some(ship_id) = next else { break };
            after_id = ship_id;
            let Some(PolicyShipSpecial::Barge(barge)) =
                self.policy_ship_runtime.get(&ship_id).and_then(|r| r.special)
            else { continue };
            if barge.phase != 2 { continue; }
            let ship_index = self.ship_by_id[&ship_id];
            let side = self.ships[ship_index].side;
            // Reuse the physics step's existing ship spatial grid instead
            // of scanning every combat ship at 50 ticks per second.
            if self.physics.ship_contact_candidates(
                ship_index, &mut self.barge_contact_candidates,
            ) {
                self.policy_special_measurements.barge_ship_grid_rebuilds += 1;
            }
            self.policy_special_measurements.barge_broadphase_candidates +=
                self.barge_contact_candidates.len() as u64;
            for candidate in 0..self.barge_contact_candidates.len() {
                let target_index = self.barge_contact_candidates[candidate];
                if !self.physics.ships()[ship_index].active ||
                    self.ships[ship_index].vitals.is_dead() {
                    break;
                }
                let target_id = self.ships[target_index].entity_id;
                if target_index == ship_index || self.ships[target_index].side == side ||
                    self.ships[target_index].vitals.is_dead() ||
                    !self.physics.ships()[target_index].active ||
                    self.barge_charge_hits.contains(&(ship_id, target_id)) {
                    continue;
                }
                let target_side = self.ships[target_index].side;
                self.policy_special_measurements.barge_contact_checks += 1;
                if !self.physics.ship_hulls_overlap(
                    ship_index, target_index, collisions,
                ) { continue; }
                if self.barge_charge_hits.insert((ship_id, target_id)) {
                    self.barge_charge_hit_victims_by_ship.entry(ship_id)
                        .or_default().push(target_id);
                }
                self.policy_special_measurements.barge_contact_hits += 1;
                let (enemy_killed, barge_killed) =
                    self.apply_barge_charge_hit(
                        ship_index, target_index, barge.power, None,
                    )?;
                if barge_killed {
                    break;
                }
                // Unity Barge.HitShip also stops after a last-side kill in
                // policy episodes, where elimination is the terminal rule.
                if !enemy_killed || self.living_mobile_ships_on_side(target_side) == 0 {
                    self.finish_policy_barge_charge(ship_id, false)?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// One authoritative physical Barge charge contact transaction for
    /// policy and game commands. Call only after the real authored hull
    /// overlap and one-hit-per-charge lease have been validated. The
    /// caller owns wind-up/cooldown transitions; this method alone owns
    /// target damage, reciprocal recoil, death and combat attribution.
    ///
    /// Returns (enemy_killed, barge_killed). The source keeps charging
    /// through killed enemies and stops on a surviving enemy.
    fn apply_barge_charge_hit(
        &mut self, ship_index: usize, target_index: usize,
        power: i32, command_outcome_id: Option<i64>,
    ) -> Result<(bool, bool), CombatWorldError> {
        // Existing combat events use zero for absence of a server outcome,
        // including neural-policy hits. Local commands earn no server credit.
        let command_outcome_id = command_outcome_id.unwrap_or(0);
        let ship_id = self.ships[ship_index].entity_id;
        let target_id = self.ships[target_index].entity_id;
        let side = self.ships[ship_index].side;
        let target_side = self.ships[target_index].side;
        self.events.push(CombatEvent::BargeChargeHit {
            ship_id, target_id,
        });
        // Unity Ship.LogAttackingDamage respects MakeShotsHarmless for
        // both direct Charge damage and its own reciprocal recoil.
        let enemy_delta = self.ships[target_index].vitals
            .apply_damage(power, self.shots_harmless)?
            .expect("validated living Barge target");
        let recoil_power = ((enemy_delta.applied_damage as f32) * 0.75) as i32;
        let self_delta = self.ships[ship_index].vitals
            .apply_damage(recoil_power, self.shots_harmless)?
            .expect("validated living charging Barge");
        self.reservations.target_health_changed(
            target_id, self.ships[target_index].vitals.health(),
        );
        self.reservations.target_health_changed(
            ship_id, self.ships[ship_index].vitals.health(),
        );
        self.events.push(CombatEvent::Hit(HitEvent::new(
            0, 0, ship_id, target_id, side, target_side,
            command_outcome_id, DamageSource::Charge, enemy_delta, false,
        )));
        self.events.push(CombatEvent::Hit(HitEvent::new(
            0, 0, target_id, ship_id, target_side, side,
            0, DamageSource::Charge, self_delta, true,
        )));
        if enemy_delta.killed {
            self.retire_dead_ship(
                target_index, ship_id, command_outcome_id,
            )?;
        }
        if self_delta.killed {
            // The reciprocal hit is not a second credited command attack.
            self.retire_dead_ship(ship_index, target_id, 0)?;
        }
        Ok((enemy_delta.killed, self_delta.killed))
    }

    /// Source RlCombatPerception.GetSpecialCooldownFraction: remaining
    /// authored time for current phase plus future cooldown, over 13s.
    /// Unlike RlChargePhase this continuously decreases while wind-up,
    /// charge, or cooldown is running.
    pub fn policy_barge_charge_cooldown_fraction(&self, ship_id: i64) -> Option<f32> {
        let PolicyShipSpecial::Barge(barge) =
            self.policy_ship_runtime.get(&ship_id)?.special? else { return None };
        let remaining = match barge.phase {
            0 => 0.0,
            1 => (WINDUP - barge.elapsed).max(0.0) + CHARGING + COOLDOWN,
            2 => (CHARGING - barge.elapsed).max(0.0) + COOLDOWN,
            3 => (COOLDOWN - barge.elapsed).max(0.0),
            _ => COOLDOWN,
        };
        Some((remaining / (WINDUP + CHARGING + COOLDOWN)).clamp(0.0, 1.0))
    }

    /// Snapshot exposed to the RL observation adapter.
    pub fn policy_barge_charge_phase(&self, ship_id: i64) -> Option<f32> {
        let PolicyShipSpecial::Barge(barge) =
            self.policy_ship_runtime.get(&ship_id)?.special? else { return None };
        Some(barge.phase.min(3) as f32 / 3.0)
    }
}
