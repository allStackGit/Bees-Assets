//! Striker's actual Bomb weapon is a ship special, not a turret.
//!
//! Sources: Striker.TryToDropBombs / DropBomb / CheckCarrierReload,
//! StrikerBomb.Setup/KillSequence, RlOneVsOneAgent.ApplySpecialAction.
//! Game and policy Strikers share one world-owned carrier relation and
//! reload lifecycle. The existing StrikerBombFuse retains delayed damage,
//! original target and shooter-fleet credit after a Striker is destroyed.

use super::*;

use super::carrier::CARRIER_SHIP_TYPE;

/// The source-authored game Striker's persistent Carrier relationship.
/// Caller supplies the actual Level spawn offset and configured return
/// radius; neither comes from a training heuristic or collider dimensions.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GameStrikerCarrier {
    /// Source CarrierShip.Carrier identity. Unity clears this when its
    /// Carrier dies and no replacement exists.
    pub carrier_id: Option<i64>,
    /// Source Striker.LastCarrierPosition. Carrier.Kill updates it only when
    /// the dead Carrier has no same-side replacement.
    #[serde(default)]
    pub last_carrier_position: Vec2,
    /// Spawn formation in imported scenes and existing checkpoints.
    /// Active gameplay orders use the current survivor formation.
    pub offset_from_center: Vec2,
    pub refill_distance: f32,
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub struct StrikerInitialState {
    pub bomb_ready: bool,
    pub reload_timer: ScaledTimer,
}

impl GameStrikerCarrier {
    pub(super) fn valid(self) -> bool {
        self.carrier_id.is_none_or(|id| id > 0) &&
            self.last_carrier_position.is_finite() &&
            self.offset_from_center.is_finite() &&
            self.refill_distance.is_finite() && self.refill_distance > 0.0
    }
}

/// Ship-owned IsBombReady and one-second CheckCarrierReload timer. The
/// rendered game advances the timer per frame and defers its proximity
/// callback to physics; policy-only worlds stay on their fixed-step clock.
/// Command-owned HasDroppedBomb/HasCompletedRun/HasReturnedToCarrier
/// remain separate because they reset with each BombingRun.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct GameStrikerRuntime {
    pub(super) carrier: GameStrikerCarrier,
    pub(super) ready: bool,
    pub(super) reload_timer: ScaledTimer,
    #[serde(default)]
    pub(super) pending_reload_check: bool,
}

/// The RL special repeatedly attempts an actual contact drop. There is no
/// BombingRun command in native policy control, just as in Unity's RL path.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct PolicyStrikerRuntime {
    /// Source CarrierShip.Carrier reference, cleared when its Carrier dies
    /// and no replacement exists.
    pub(super) carrier_id: Option<i64>,
    #[serde(default)]
    pub(super) last_carrier_position: Vec2,
    pub(super) bomb_power: i32,
    pub(super) ready: bool,
    pub(super) reload_timer: ScaledTimer,
    #[serde(default)]
    pub(super) pending_reload_check: bool,
}

impl CombatWorld {
    /// Bind a source game Striker after its FleetShip identity and body
    /// have been installed. A later call can reassign or clear its Carrier
    /// without resetting IsBombReady or the independent reload timer.
    /// BombingRun completion flags remain owned by the live command.
    pub fn configure_game_striker(
        &mut self, striker_id: i64, carrier: GameStrikerCarrier,
    ) -> Result<(), CombatWorldError> {
        if !carrier.valid() {
            return Err(CombatWorldError::InvalidGameStriker);
        }
        let &index = self.ship_by_id.get(&striker_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[index].ship_type != 19 ||
            self.ships[index].vitals.is_dead() ||
            !self.physics.ships()[index].active ||
            self.policy_ship_runtime.contains_key(&striker_id) ||
            (self.physics.ships()[index].motion.is_policy_controlled &&
                !self.physics.ships()[index].motion.user_controlled) ||
            !self.fleet_id_by_ship.get(&striker_id)
                .is_some_and(|&id| id != 0) {
            return Err(CombatWorldError::InvalidGameStriker);
        }
        if let Some(carrier_id) = carrier.carrier_id {
            let &carrier_index = self.ship_by_id.get(&carrier_id)
                .ok_or(CombatWorldError::UnknownShip)?;
            if carrier_id == striker_id ||
                self.ships[carrier_index].ship_type != CARRIER_SHIP_TYPE ||
                self.ships[carrier_index].side != self.ships[index].side ||
                self.ships[carrier_index].vitals.is_dead() ||
                !self.physics.ships()[carrier_index].active {
                return Err(CombatWorldError::InvalidGameStriker);
            }
        }
        if let Some(runtime) = self.game_strikers.get_mut(&striker_id) {
            runtime.carrier = carrier;
        } else {
            self.game_strikers.insert(striker_id, GameStrikerRuntime {
                carrier, ready: true,
                reload_timer: ScaledTimer::new(1.0, true, false),
                pending_reload_check: false,
            });
        }
        Ok(())
    }

    pub fn game_striker_bomb_ready(&self, striker_id: i64) -> Option<bool> {
        self.game_strikers.get(&striker_id).map(|state| state.ready)
    }

    pub fn restore_striker_initial_state(
        &mut self, striker_id: i64, initial: StrikerInitialState,
    ) -> Result<(), CombatWorldError> {
        if !initial.reload_timer.valid_recovery() ||
            initial.reload_timer.canceled || !initial.reload_timer.recurring ||
            (initial.reload_timer.length_seconds - 1.0).abs() > 0.001 {
            return Err(CombatWorldError::InvalidGameStriker);
        }
        if let Some(runtime) = self.game_strikers.get_mut(&striker_id) {
            runtime.ready = initial.bomb_ready;
            runtime.reload_timer = initial.reload_timer;
        } else if let Some(runtime) = self.policy_ship_runtime
            .get_mut(&striker_id).and_then(|ship| match ship.special.as_mut() {
                Some(PolicyShipSpecial::Striker(runtime)) => Some(runtime),
                _ => None,
            }) {
            runtime.ready = initial.bomb_ready;
            runtime.reload_timer = initial.reload_timer;
        } else {
            return Err(CombatWorldError::InvalidGameStriker);
        }
        Ok(())
    }

    pub fn game_striker_carrier(&self, striker_id: i64)
        -> Option<GameStrikerCarrier>
    {
        Some(self.game_strikers.get(&striker_id)?.carrier)
    }

    /// Source ReturnToCarrierIfNecessary can replenish immediately at
    /// the configured return radius, independent of the 1s reload timer.
    /// The caller checks its game command's return/completion conditions.
    pub fn rearm_game_striker_near_carrier(
        &mut self, striker_id: i64, return_point: Vec2,
    ) -> Result<bool, CombatWorldError> {
        if !return_point.is_finite() {
            return Err(CombatWorldError::InvalidGameStriker);
        }
        let runtime = self.game_strikers.get(&striker_id)
            .ok_or(CombatWorldError::InvalidGameStriker)?;
        let Some(carrier_id) = runtime.carrier.carrier_id else {
            return Ok(false);
        };
        let Some(&striker_index) = self.ship_by_id.get(&striker_id) else {
            return Ok(false);
        };
        let Some(&carrier_index) = self.ship_by_id.get(&carrier_id) else {
            return Ok(false);
        };
        if self.ships[striker_index].vitals.is_dead() ||
            self.ships[carrier_index].vitals.is_dead() ||
            !self.physics.ships()[striker_index].active ||
            !self.physics.ships()[carrier_index].active {
            return Ok(false);
        }
        let striker = self.physics.ships()[striker_index].motion.position;
        let carrier_pos = self.physics.ships()[carrier_index].motion.position;
        let distance_sq = runtime.carrier.refill_distance.powi(2);
        if (striker - carrier_pos).length_squared() >= distance_sq &&
            (striker - return_point).length_squared() >= distance_sq {
            return Ok(false);
        }
        if let Some(runtime) = self.game_strikers.get_mut(&striker_id) {
            if !runtime.ready {
                runtime.ready = true;
                self.game_bomb_measurements.striker_reloads += 1;
                self.events.push(CombatEvent::StrikerBombReloaded {
                    ship_id: striker_id, carrier_id,
                });
            }
        }
        Ok(true)
    }

    /// Every live game Striker runs CheckCarrierReload every scaled second
    /// regardless of its current command. In particular, a completed
    /// BombingRun must not own or cancel a ship's reload clock.
    pub(super) fn advance_game_striker_reloads(&mut self, dt: f32) {
        let rendered_clock = self.rendered_game_clock;
        for (&ship_id, runtime) in &mut self.game_strikers {
            let should_check = if rendered_clock {
                std::mem::take(&mut runtime.pending_reload_check)
            } else if let Some(due) = runtime.reload_timer.begin_update(dt) {
                runtime.reload_timer.finish_update(due);
                true
            } else {
                false
            };
            if !should_check { continue; }
            if !runtime.ready {
                if let Some(carrier_id) = runtime.carrier.carrier_id {
                    if let (Some(&ship_index), Some(&carrier_index)) = (
                        self.ship_by_id.get(&ship_id),
                        self.ship_by_id.get(&carrier_id),
                    ) {
                        if !self.ships[ship_index].vitals.is_dead() &&
                            !self.ships[carrier_index].vitals.is_dead() &&
                            self.physics.ships()[ship_index].active &&
                            self.physics.ships()[carrier_index].active {
                            let a = self.physics.ships()[ship_index].motion.position;
                            let b = self.physics.ships()[carrier_index].motion.position;
                            if (a - b).length_squared() < 15.0 * 15.0 {
                                runtime.ready = true;
                                self.game_bomb_measurements.striker_reloads += 1;
                                self.events.push(CombatEvent::StrikerBombReloaded {
                                    ship_id, carrier_id,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    /// Advance every gameplay Striker's Level-owned recurring timer once
    /// per rendered frame. The carrier proximity read and reload event are
    /// applied at the next physics boundary, where roster mutations belong.
    pub fn advance_rendered_game_striker_reloads(&mut self, dt: f32) {
        if !self.rendered_game_clock || !dt.is_finite() || dt < 0.0 { return; }
        for runtime in self.game_strikers.values_mut() {
            if let Some(due) = runtime.reload_timer.begin_update(dt) {
                runtime.reload_timer.finish_update(due);
                runtime.pending_reload_check = true;
            }
        }
        for runtime in self.policy_ship_runtime.values_mut() {
            let Some(PolicyShipSpecial::Striker(profile)) = runtime.special.as_mut()
                else { continue };
            if let Some(due) = profile.reload_timer.begin_update(dt) {
                profile.reload_timer.finish_update(due);
                profile.pending_reload_check = true;
            }
        }
    }

    /// Bind the current Striker's real Carrier and authored Bomb.Power.
    /// The fleet identity must already be bound for delayed damage credit.
    /// Unity Striker is ShipTypes.Striker=19, WeaponTypes.Bomb=0.
    pub fn configure_policy_striker(
        &mut self,
        striker_id: i64,
        carrier_id: Option<i64>,
        last_carrier_position: Vec2,
        bomb_power: i32,
    ) -> Result<(), CombatWorldError> {
        let &ship_index = self.ship_by_id.get(&striker_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let ship = &self.ships[ship_index];
        if ship.ship_type != 19 || ship.vitals.is_dead() ||
            !last_carrier_position.is_finite() ||
            !self.physics.ships()[ship_index].active || bomb_power < 0 {
            return Err(CombatWorldError::InvalidPolicyStriker);
        }
        if let Some(id) = carrier_id {
            let &index = self.ship_by_id.get(&id).ok_or(CombatWorldError::UnknownShip)?;
            let carrier = &self.ships[index];
            if carrier.ship_type != CARRIER_SHIP_TYPE || id == striker_id ||
                ship.side != carrier.side || carrier.vitals.is_dead() ||
                !self.physics.ships()[index].active {
                return Err(CombatWorldError::InvalidPolicyStriker);
            }
        }
        if !self.fleet_id_by_ship.get(&striker_id)
            .is_some_and(|&fleet_id| fleet_id != 0) {
            return Err(CombatWorldError::InvalidFleetIdentity);
        }
        let runtime = self.policy_ship_runtime.get_mut(&striker_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if runtime.special.is_some() {
            return Err(CombatWorldError::InvalidPolicyStriker);
        }
        runtime.special = Some(PolicyShipSpecial::Striker(PolicyStrikerRuntime {
            carrier_id,
            last_carrier_position,
            bomb_power,
            ready: true, // Striker.ClearData: IsBombReady = true
            reload_timer: ScaledTimer::new(1.0, true, false),
            pending_reload_check: false,
        }));
        Ok(())
    }

    /// Current authoritative loaded state for UI and RL observations.
    pub fn policy_striker_bomb_ready(&self, striker_id: i64) -> Option<bool> {
        match self.policy_ship_runtime.get(&striker_id)?.special {
            Some(PolicyShipSpecial::Striker(striker)) => Some(striker.ready),
            _ => None,
        }
    }

    /// Source CarrierShip.Carrier identity used by reload and command
    /// behavior. Liveness is derived from the referenced ship separately.
    pub fn policy_striker_carrier(&self, striker_id: i64) -> Option<Option<i64>> {
        match self.policy_ship_runtime.get(&striker_id)?.special {
            Some(PolicyShipSpecial::Striker(striker)) => Some(striker.carrier_id),
            _ => None,
        }
    }

    pub fn policy_striker_last_carrier_position(&self, striker_id: i64) -> Option<Vec2> {
        match self.policy_ship_runtime.get(&striker_id)?.special {
            Some(PolicyShipSpecial::Striker(striker)) =>
                Some(striker.last_carrier_position),
            _ => None,
        }
    }

    /// Source Striker.OnTriggerEnter2D + DropBomb, for a *commanded* game
    /// Striker. CombatWorld owns IsBombReady while the live BombingRun
    /// owns HasDroppedBomb; both must permit the contact delivery.
    /// The world checks the original selected Bomb.TargetShip and the
    /// exact authored hull contact before transferring its one reservation
    /// into the existing two-second StrikerBomb fuse.
    ///
    /// Call at the owning Level's combat event boundary, so the emitted
    /// StrikerBombDropped event is reconciled with the same episode tick.
    /// This does not implement return-to-carrier or command completion.
    pub fn drop_game_striker_bomb_on_contact(
        &mut self,
        striker_id: i64, contacted_target_id: i64,
        command_outcome_id: Option<i64>,
        collisions: &CollisionMatrix,
        random: &mut RandomStream,
    ) -> Result<bool, CombatWorldError> {
        if command_outcome_id.is_some_and(|id| id <= 0) {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        let &ship_index = self.ship_by_id.get(&striker_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        if self.ships[ship_index].ship_type != 19 {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        let body = &self.physics.ships()[ship_index];
        if body.motion.is_policy_controlled && !body.motion.user_controlled {
            return Err(CombatWorldError::UnsupportedPolicyActions);
        }
        if self.frozen_after_elimination ||
            !self.game_strikers.get(&striker_id).is_some_and(|s| s.ready) ||
            self.ships[ship_index].vitals.is_dead() || !body.active {
            return Ok(false);
        }
        let Some(&target_index) = self.ship_by_id.get(&contacted_target_id) else {
            return Ok(false);
        };
        let target = &self.ships[target_index];
        if target.vitals.is_dead() || !self.physics.ships()[target_index].active ||
            target.side == self.ships[ship_index].side {
            return Ok(false);
        }
        let Some(&weapon_id) = self.game_bomb_weapon_by_ship.get(&striker_id)
        else { return Ok(false) };
        let Some(held) = self.reservations.held_by(weapon_id)
        else { return Ok(false) };
        if held.target_id != contacted_target_id ||
            held.side != self.ships[ship_index].side {
            return Ok(false);
        }
        self.game_bomb_measurements.striker_contact_checks += 1;
        if !self.physics.ship_hulls_overlap(
            ship_index, target_index, collisions,
        ) {
            self.game_bomb_measurements.striker_contact_misses += 1;
            return Ok(false);
        }
        let fleet_id = *self.fleet_id_by_ship.get(&striker_id)
            .ok_or(CombatWorldError::InvalidFleetIdentity)?;
        let shot_id = self.reserve_entity_ids(1)?;
        // Unique projectile ownership must be available before the spawn.
        // No reservation changes between this check and the transfer.
        if self.reservations.held_by(shot_id).is_some() {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        let position = self.game_striker_attachment_point(ship_index, target_index, random);
        self.spawn_striker_bomb(
            shot_id,
            ShotOwner {
                shooter_id: striker_id,
                shooter_side: self.ships[ship_index].side,
                shooter_is_fire_barge: false,
                self_detonation: false,
            },
            contacted_target_id, fleet_id, held.amount,
            ProjectileMotion::new(
                position, 0.0, 0.0, 0.0, shot_id, command_outcome_id.unwrap_or(0),
            ),
        )?;
        // This transfer is infallible after preflight: the original weapon
        // still holds the lease and the new projectile ID has no holder.
        // Death/command cleanup may now release the old weapon harmlessly.
        let transferred = self.reservations.transfer(weapon_id, shot_id)?;
        debug_assert!(transferred, "validated Bomb lease must transfer");
        self.game_strikers.get_mut(&striker_id)
            .expect("preflighted game Striker").ready = false;
        self.events.push(CombatEvent::StrikerBombDropped {
            ship_id: striker_id,
            target_id: contacted_target_id,
            projectile_id: shot_id,
        });
        self.game_bomb_measurements.striker_bombs_dropped += 1;
        let target_center = self.physics.ships()[target_index].motion.position;
        self.game_bomb_measurements.striker_off_center_attachments +=
            u64::from(position != target_center);
        Ok(true)
    }

    /// Ship.GetRandomPointOnShip samples the contacted hull near the
    /// Striker, with the same nested RandomCoordinate retries and bounded
    /// grid fallback. Its Unity random draws belong to the world checkpoint.
    fn game_striker_attachment_point(
        &self, striker_index: usize, target_index: usize, random: &mut RandomStream,
    ) -> Vec2 {
        let target = &self.ships[target_index];
        let body = &self.physics.ships()[target_index];
        let center = body.motion.position;
        let Some(profile) = self.ship_collision_profiles.get(&target.entity_id) else {
            return center;
        };
        if profile.size_class == 1.0 { return center; }
        let Some(size) = crate::ship_assets::authored_sprite_size(target.ship_type) else {
            return center;
        };
        let Some(&front) = self.ship_target_front_offsets.get(&target.entity_id) else {
            return center;
        };
        let half_width = size.x * 0.5 - front;
        let half_height = size.y * 0.5 - front;
        let source_clamp = |value: f32, minimum: f32, maximum: f32| {
            if value < minimum { minimum }
            else if value > maximum { maximum }
            else { value }
        };
        let random_width = source_clamp(10.0, -half_width, half_width);
        let random_height = source_clamp(10.0, -half_height, half_height);
        let origin = self.physics.ships()[striker_index].motion.position;
        let mut last_sampled_point = center;
        for _ in 0..21 {
            let mut offset = Vec2::ZERO;
            for _ in 0..35 {
                let x = random.unity_float(random_width) *
                    if random.unity_next(2) > 0 { 1.0 } else { -1.0 };
                let y = random.unity_float(random_height) *
                    if random.unity_next(2) > 0 { 1.0 } else { -1.0 };
                offset = Vec2::new(x, y);
                let in_bounds = self.level_geometry.is_none_or(|geometry|
                    offset.x > geometry.map_bounds.min.x &&
                    offset.x < geometry.map_bounds.max.x &&
                    offset.y > geometry.map_bounds.min.y &&
                    offset.y < geometry.map_bounds.max.y
                );
                if offset != Vec2::ZERO && in_bounds { break; }
            }
            let point = origin + offset;
            last_sampled_point = point;
            if body.primary_contains_point(point) { return point; }
        }
        for x in (-half_width as i32)..(half_width as i32) {
            for y in (-half_height as i32)..(half_height as i32) {
                let point = origin + Vec2::new(x as f32, y as f32);
                if body.primary_contains_point(point) { return point; }
            }
        }
        // Ship.GetRandomPointOnShip returns its final RandomCoordinate
        // sample when neither the 21 samples nor integer-grid fallback
        // finds a point inside the hull.
        last_sampled_point
    }

    /// Striker.TryToDropBombs is a contact-triggered ship special. Find an
    /// enemy physically touching the *real* collider, never one merely
    /// within an invented radius. Unity caches its most recent TouchingShip;
    /// native ambiguity is resolved by stable runtime entity ID.
    pub(super) fn try_drop_policy_striker_bomb(
        &mut self, striker_id: i64, collisions: &CollisionMatrix,
    ) -> Result<bool, CombatWorldError> {
        let &ship_index = self.ship_by_id.get(&striker_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let runtime = self.policy_ship_runtime.get(&striker_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let Some(PolicyShipSpecial::Striker(profile)) = runtime.special else {
            return Err(CombatWorldError::InvalidPolicyStriker);
        };
        if !profile.ready || !self.physics.ships()[ship_index].active ||
            self.ships[ship_index].vitals.is_dead() {
            return Ok(false);
        }
        let side = self.ships[ship_index].side;
        let contact = self.find_touching_enemy_ship(ship_index, collisions);
        self.policy_special_measurements.striker_hull_checks += contact.candidates;
        self.policy_special_measurements.striker_distance_rejections +=
            contact.distance_rejections;
        self.policy_special_measurements.striker_exact_overlap_tests +=
            contact.exact_tests;
        let Some(target_id) = contact.target_id else {
            self.policy_special_measurements.striker_contact_misses += 1;
            return Ok(false);
        };
        let fleet_id = *self.fleet_id_by_ship.get(&striker_id)
            .ok_or(CombatWorldError::InvalidFleetIdentity)?;
        let shot_id = self.reserve_entity_ids(1)?;
        // Unity RL training resolves this as a Level-owned two-second
        // timer. The native game world uses the already-authored equivalent
        // StrikerBombFuse (1.5s attachment + 0.5s damage). Projectile #12
        // has no physical collision body, so attaching at the target center
        // changes no hit/damage outcome. A rendered Level may choose the
        // source random cosmetic attach point when it imports the event.
        let target_index = *self.ship_by_id.get(&target_id)
            .ok_or(CombatWorldError::UnknownShip)?;
        let position = self.physics.ships()[target_index].motion.position;
        self.spawn_striker_bomb(
            shot_id,
            ShotOwner {
                shooter_id: striker_id,
                shooter_side: side,
                shooter_is_fire_barge: false,
                self_detonation: false,
            },
            target_id, fleet_id, profile.bomb_power,
            ProjectileMotion::new(position, 0.0, 0.0, 0.0, shot_id, 0),
        )?;
        // Do not consume readiness unless the real bomb/fuse was created.
        if let Some(PolicyShipSpecial::Striker(profile)) =
            self.policy_ship_runtime.get_mut(&striker_id)
                .expect("validated Striker runtime").special.as_mut() {
            profile.ready = false;
        } else {
            unreachable!("validated Striker bomb profile");
        }
        self.events.push(CombatEvent::StrikerBombDropped {
            ship_id: striker_id,
            target_id,
            projectile_id: shot_id,
        });
        self.policy_special_measurements.striker_bombs_dropped += 1;
        Ok(true)
    }

    /// Actual Striker.CheckCarrierReload uses its recurring 1s Level timer:
    /// loaded state returns when the Striker is within 15 world units of
    /// its still-living Carrier. No magical replenishment by cooldown alone.
    pub(super) fn advance_policy_striker_reloads(&mut self, dt: f32) {
        let rendered_clock = self.rendered_game_clock;
        for (&ship_id, runtime) in &mut self.policy_ship_runtime {
            let Some(PolicyShipSpecial::Striker(profile)) =
                runtime.special.as_mut() else { continue };
            let should_check = if rendered_clock {
                std::mem::take(&mut profile.pending_reload_check)
            } else if let Some(due) = profile.reload_timer.begin_update(dt) {
                profile.reload_timer.finish_update(due);
                true
            } else {
                false
            };
            if !should_check { continue; }
            let ready_before = profile.ready;
            if !profile.ready {
                if let (Some(&striker_index), Some(&carrier_index)) = (
                    self.ship_by_id.get(&ship_id),
                    profile.carrier_id.and_then(|id| self.ship_by_id.get(&id)),
                ) {
                    let striker = &self.ships[striker_index];
                    let carrier = &self.ships[carrier_index];
                    if !striker.vitals.is_dead() && !carrier.vitals.is_dead() &&
                        self.physics.ships()[striker_index].active &&
                        self.physics.ships()[carrier_index].active {
                        let a = self.physics.ships()[striker_index].motion.position;
                        let b = self.physics.ships()[carrier_index].motion.position;
                        if (a - b).length_squared() < 15.0 * 15.0 {
                            profile.ready = true;
                        }
                    }
                }
            }
            if !ready_before && profile.ready {
                self.policy_special_measurements.striker_reloads += 1;
                self.events.push(CombatEvent::StrikerBombReloaded {
                    ship_id,
                    carrier_id: profile.carrier_id
                        .expect("reloaded Striker must have a living Carrier"),
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::collision::Aabb;
    use crate::combat::ShipVitals;
    use crate::movement::ShipMotion;
    use crate::policy::Action;
    use crate::projectile_assets::ProjectileAssetCatalog;
    use crate::ship_assets::ShipAssetCatalog;
    use crate::simulation::{World, WorldId};

    fn striker_contact_matrix(world: &CombatWorld) -> CollisionMatrix {
        let striker_layer = world.physics.ships()[0].layer;
        let target_layer = world.physics.ships()[2].layer;
        let mut rows = [0u32; 32];
        rows[usize::from(striker_layer)] |= 1u32 << target_layer;
        rows[usize::from(target_layer)] |= 1u32 << striker_layer;
        CollisionMatrix::from_rows(rows)
    }

    fn actual_striker_world() -> CombatWorld {
        let projectiles = Arc::new(ProjectileAssetCatalog::embedded().unwrap());
        let hulls = ShipAssetCatalog::embedded().unwrap();
        let mut world = CombatWorld::new(Aabb {
            min: Vec2::new(-200.0, -200.0),
            max: Vec2::new(200.0, 200.0),
        }, 8.0, projectiles).unwrap();

        // 19=Striker; 5=Carrier; 21=Wasp. These use their actual
        // prefab hulls, not a training-only collision radius.
        for (id, ship_type, side, position) in [
            (1, 19, 1, Vec2::new(-100.0, 0.0)),
            (2, 5, 1, Vec2::new(-75.0, 0.0)),
            (3, 21, 2, Vec2::new(75.0, 0.0)),
        ] {
            world.spawn_ship(
                hulls.by_type(ship_type).unwrap(), id, side,
                ShipVitals::new(100, 100, 1000, 0).unwrap(),
                ShipMotion::new(position, 0.0, 0.0, 0.0, 3.0),
            ).unwrap();
        }
        world.set_ship_fleet_identity(1, 101).unwrap();
        world.bind_policy_ship(1, PolicyFrame::new(0), false).unwrap();
        world.configure_policy_striker(1, Some(2), Vec2::ZERO, 25).unwrap();
        world
    }

    #[test]
    fn actual_hull_contact_triggers_striker_special_and_delayed_projectile_damage() {
        let state = actual_striker_world();
        assert_eq!(state.policy_action_mask(1).unwrap().fire, [false; 5]);
        assert_eq!(state.policy_action_mask(1).unwrap().special,
            [true, true, false, false, false]);
        let mut world = World::new(WorldId(23), 7, state);
        let rules = CombatWorldRules {
            collision_matrix: striker_contact_matrix(&world.state),
        };
        let mut action = Action::ZERO;
        action.discrete[5] = 1; // Unity ShipSpecialAction
        let command = Decision { agent_id: 1, action };

        // A ready Striker cannot bomb a distant enemy. No projectile or
        // readiness change occurs until the authored colliders touch.
        rules.step(&mut world, &[command], 0.02).unwrap();
        assert_eq!(world.state.policy_striker_bomb_ready(1), Some(true));
        assert_eq!(world.state.projectile_storage_metrics().active_projectiles, 0);
        let far = world.state.policy_special_measurements();
        assert_eq!(far.striker_hull_checks, 1);
        assert_eq!(far.striker_distance_rejections, 1);
        assert_eq!(far.striker_exact_overlap_tests, 0);

        // Move the actual Striker collider into the Wasp's hull, then
        // execute the identical RL special through real CombatWorldRules.
        let target_position = world.state.physics.ships()[2].motion.position;
        world.state.physics.ships_mut()[0].motion.position = target_position;
        rules.step(&mut world, &[command], 0.02).unwrap();
        let shot_id = world.state.events().iter().find_map(|event| match event {
            CombatEvent::StrikerBombDropped {
                ship_id: 1, target_id: 3, projectile_id,
            } => Some(*projectile_id),
            _ => None,
        }).expect("contacted Striker must drop its real bomb");
        let index = *world.state.projectile_by_id.get(&shot_id).unwrap();
        assert!(world.state.physics.projectiles()[index].active);
        assert_eq!(world.state.projectiles()[index].projectile_type, 12);
        assert_eq!(world.state.projectiles()[index].power, 25);
        assert_eq!(world.state.projectiles()[index].owner.shooter_id, 1);
        assert_eq!(world.state.policy_striker_bomb_ready(1), Some(false));
        assert!(!world.state.policy_action_mask(1).unwrap().special[1]);
        assert_eq!(world.state.ship(3).unwrap().vitals.health(), 100);

        // The same native StrikerBombFuse owns detonation at 1.5 seconds
        // and damage 0.5 seconds later. Before the second callback the
        // target's health remains unaffected.
        let mut detonated = false;
        let mut hit = false;
        for _ in 0..120 {
            rules.step(&mut world, &[], 0.02).unwrap();
            detonated |= world.state.events().iter().any(|event|
                matches!(event, CombatEvent::BombDetonated {
                    projectile_id, target_id: 3, ..
                } if *projectile_id == shot_id));
            hit |= world.state.events().iter().any(|event|
                matches!(event, CombatEvent::Hit(h)
                    if h.projectile_id == shot_id && h.attacker_id == 1));
        }
        assert!(detonated);
        assert!(hit);
        assert_eq!(world.state.ship(3).unwrap().vitals.health(), 75);
        assert!(!world.state.physics.projectiles()[index].active);
        assert!(!world.state.policy_action_mask(1).unwrap().special[1]);
    }

    #[test]
    fn bomb_reloads_on_carrier_timer_not_on_elapsed_bomb_fuse() {
        let mut state = actual_striker_world();
        let collisions = striker_contact_matrix(&state);
        let target_pos = state.physics.ships()[2].motion.position;
        state.physics.ships_mut()[0].motion.position = target_pos;
        let mut action = Action::ZERO;
        action.discrete[5] = 1;
        state.apply_policy_decisions(&[Decision { agent_id: 1, action }])
            .unwrap();
        state.step_fixed(0.02, &collisions)
            .unwrap();
        assert_eq!(state.policy_striker_bomb_ready(1), Some(false));
        assert_eq!(state.projectile_storage_metrics().active_projectiles, 1);

        // The carrier is far away: neither time alone nor a completed
        // bomb fuse can rearm the Striker.
        state.advance_policy_striker_reloads(2.0);
        assert_eq!(state.policy_striker_bomb_ready(1), Some(false));

        // Reapproach the actual carrier; the next recurring one-second
        // check makes another policy special legal.
        let carrier_pos = state.physics.ships()[1].motion.position;
        state.physics.ships_mut()[0].motion.position = carrier_pos;
        state.advance_policy_striker_reloads(1.02);
        assert_eq!(state.policy_striker_bomb_ready(1), Some(true));
        assert!(state.policy_action_mask(1).unwrap().special[1]);
        assert!(state.events().iter().any(|event|
            matches!(event, CombatEvent::StrikerBombReloaded {
                ship_id: 1, carrier_id: 2,
            })));

        // Physically touching the target again creates a SECOND distinct
        // fuse without replacing the first, which is still in flight.
        state.physics.ships_mut()[0].motion.position = target_pos;
        state.apply_policy_decisions(&[Decision { agent_id: 1, action }])
            .unwrap();
        state.step_fixed(0.02, &collisions)
            .unwrap();
        assert_eq!(state.projectile_storage_metrics().active_projectiles, 2);
        assert_eq!(state.policy_striker_bomb_ready(1), Some(false));
    }
}
