//! Ordinary ship-targeting passes. The common mounted scheduler remains the
//! sole aim/charge/cooldown/projectile owner; policies never enter this path.

use super::*;
use super::weapons::MountedTurret;
use super::weapon_ranges::WeaponRangeContacts;
use crate::targeting::sort_shooting_targets;

#[derive(Clone, Copy, Debug)]
pub struct NativeAutomaticWeaponInputs {
    pub strategy_id: u8,
    pub has_command: bool,
    /// Real command origin + sequence/outcome, used only for ClearTargets.
    pub command_key: Option<(u8, u64)>,
    /// Live MapObject selected by an active scripted bombardment.
    pub bombard_map_object: Option<i64>,
}

/// Borrowed Level authority: implementations inspect the ONE canonical roster
/// and command director. Neither is cloned or stored by a physical weapon.
pub trait NativeAutomaticWeaponContext {
    fn inputs(&self, ship_id: i64) -> Result<NativeAutomaticWeaponInputs, CombatWorldError>;
    fn prefers(&self, ship_id: i64, target_id: i64) -> bool;
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AutomaticWeaponMeasurements {
    pub target_queries: u64,
    pub queue_builds: u64,
    pub distance_queries: u64,
    pub shots: u64,
    #[serde(default)]
    pub beam_target_restores: u64,
    #[serde(default)]
    pub asteroid_target_refreshes: u64,
    #[serde(default)]
    pub asteroid_candidates_examined: u64,
    #[serde(default)]
    pub asteroid_targets_selected: u64,
}

pub struct NativeAutomaticTurretStatus<'a> {
    pub target_ship: Option<i64>,
    pub target_asteroid: Option<i64>,
    pub asteroid_aim_point: Option<Vec2>,
    /// Source cached target order. Live values remain in the physical world.
    pub cached_targets: &'a [i64],
    pub targeting_passes: u8,
    pub ready_to_fire: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct AutomaticTurret {
    pub(super) target: Option<i64>,
    pub(super) target_asteroid: Option<i64>,
    queue: Vec<i64>,
    cached_range: Option<u64>,
    cached_strategy: u8,
    cached_kill: u64,
    command_key: Option<(u8, u64)>,
}

impl AutomaticTurret {
    pub(super) fn valid_recovery(&self) -> bool {
        self.target.is_none_or(|id| id > 0) &&
        self.target_asteroid.is_none_or(|id| id > 0) &&
        self.queue.iter().all(|&id| id > 0)
    }

    pub(super) fn command_changed(&mut self, key: Option<(u8, u64)>) {
        if self.command_key != key {
            if key.is_some() { // source Execute.ClearTargets, not command expiry
                self.target = None;
                self.queue.clear();
                self.cached_range = None;
            }
            self.command_key = key;
        }
    }
}

fn set_target(mount: &mut MountedTurret, target: i64, cease_fire: bool) {
    // BeamCannon.SetTargetShip ignores fresh selections while its beam lives.
    if mount.active_beam_projectile_id.is_some() { return; }
    mount.automatic_state_mut().target = Some(target);
    mount.eye_acquired_target(!cease_fire);
    // LaserBuilder.SetTargetShip activates the same clip for both subclasses.
    if matches!(mount.spec.fire_pattern, NativeFirePattern::LaserBuilder | NativeFirePattern::FullShipTurret) {
        mount.charge_elapsed_seconds.get_or_insert(0.0);
    }
}

impl CombatWorld {
    pub fn automatic_weapon_measurements(&self) -> AutomaticWeaponMeasurements {
        self.automatic_weapon_measurements
    }

    pub fn weapon_automatic_status(&self, ship_id: i64, slot: usize)
        -> Result<Option<NativeAutomaticTurretStatus<'_>>, CombatWorldError>
    {
        if slot >= 5 { return Err(CombatWorldError::InvalidAutomaticTargeting); }
        if self.weapon_rank_history.frame.is_none() || self.policy_ship_runtime.contains_key(&ship_id) { return Ok(None); }
        let Some(owner) = self.ship_weapons.get(&ship_id) else { return Ok(None) };
        let Some(mount) = owner.turrets[slot].as_ref() else { return Ok(None) };
        let Some(automatic) = mount.automatic.as_deref() else { return Ok(None) };
        let asteroid_aim_point = if owner.cease_fire || owner.manual_map_object.is_some() ||
            mount.manual_target.is_some() || automatic.target.is_some()
        {
            None
        } else {
            self.automatic_asteroid_aim_point(automatic)
        };
        Ok(Some(NativeAutomaticTurretStatus { target_ship: automatic.target,
            target_asteroid: automatic.target_asteroid,
            asteroid_aim_point,
            cached_targets: &automatic.queue, targeting_passes: mount.state.targeting_passes,
            ready_to_fire: mount.state.ready_to_fire }))
    }

    pub(super) fn automatic_target_valid(&mut self, ship_id: i64,
        contacts: &WeaponRangeContacts, range: NativeWeaponRange, target: i64,
    ) -> Result<bool, CombatWorldError> {
        self.automatic_weapon_measurements.target_queries += 1;
        self.is_ship_target_valid_in_range(ship_id, range, contacts.contains(target), target)
    }

    /// BeamCannon.Aim restores its fired-on ship after a targeting pass or
    /// command clears TargetShip. The beam's existing damage reservation is
    /// the source of that identity and expires with the same projectile.
    pub(super) fn restore_automatic_beam_target(&mut self, mount: &mut MountedTurret) {
        let Some(beam_id) = mount.active_beam_projectile_id else { return; };
        if mount.automatic_state().target.is_some() { return; }
        if let Some(lease) = self.reservations.held_by(beam_id) {
            mount.automatic_state_mut().target = Some(lease.target_id);
            self.automatic_weapon_measurements.beam_target_restores += 1;
        }
    }

    pub(super) fn automatic_aim_point(&mut self, ship_id: i64, mount: &MountedTurret,
        contacts: &WeaponRangeContacts, range: NativeWeaponRange,
    ) -> Result<Option<Vec2>, CombatWorldError> {
        let automatic = mount.automatic_state();
        let Some(target) = automatic.target else {
            return Ok(self.automatic_asteroid_aim_point(automatic));
        };
        if !self.automatic_target_valid(ship_id, contacts, range, target)? { return Ok(None); }
        Ok(Some(self.target_point_for_range(range, mount.aim_at_front_of_ship
            .ok_or(CombatWorldError::MissingWeaponTargetingGeometry)?, target)?))
    }

    fn automatic_asteroid_aim_point(&self, automatic: &AutomaticTurret) -> Option<Vec2> {
        let asteroid = automatic.target_asteroid?;
        let index = self.live_automatic_asteroid(asteroid)?;
        self.asteroid_border_states.get(&asteroid)
            .filter(|state| state.has_entered_map)
            .map(|_| self.physics.obstacles()[index].pose.position)
    }

    pub(super) fn live_automatic_asteroid(&self, id: i64) -> Option<usize> {
        let index = *self.obstacle_by_id.get(&id)?;
        let body = &self.physics.obstacles()[index];
        (body.active && self.obstacles[index].kind == ObstacleKind::CollisionAsteroid &&
            self.obstacles[index].vitals
            .is_some_and(|vitals| !vitals.is_dead)).then_some(index)
    }

    pub(super) fn refresh_automatic_asteroid_target(
        &mut self, ship_id: i64, mount: &mut MountedTurret,
    ) {
        if mount.automatic_state().target.is_none() &&
            !matches!(mount.spec.fire_pattern, NativeFirePattern::FullShipTurret)
        {
            let mut examined = 0u64;
            let target = self.nearby_asteroids_by_ship.get(&ship_id)
                .and_then(|ids| ids.iter().copied().find(|&id| {
                    examined += 1;
                    self.live_automatic_asteroid(id).is_some()
                }));
            self.automatic_weapon_measurements.asteroid_target_refreshes += 1;
            self.automatic_weapon_measurements.asteroid_candidates_examined += examined;
            self.automatic_weapon_measurements.asteroid_targets_selected += u64::from(target.is_some());
            mount.automatic_state_mut().target_asteroid = target;
        }
    }

    fn choose_automatic_target(&mut self, ship_id: i64, mount: &mut MountedTurret,
        contacts: &WeaponRangeContacts, range: NativeWeaponRange, cease_fire: bool,
    ) -> Result<bool, CombatWorldError> {
        let side = self.ship(ship_id).ok_or(CombatWorldError::UnknownShip)?.side;
        // Source selects the first damage-reservable valid target, then
        // falls back to the first valid target if *none* can be reserved.
        // Save that fallback in the same pass. A second full traversal
        // repeats every collider/range validation, which is particularly
        // expensive for unarmed or outnumbered automatic fleets.
        let mut first_valid = None;
        for index in 0..mount.automatic_state().queue.len() {
            let target = mount.automatic_state().queue[index];
            if !self.automatic_target_valid(ship_id, contacts, range, target)? {
                continue;
            }
            if first_valid.is_none() {
                first_valid = Some(target);
            }
            if self.target_damage_status(side, target)?.can_select_target() {
                set_target(mount, target, cease_fire);
                return Ok(true);
            }
        }
        if let Some(target) = first_valid {
            set_target(mount, target, cease_fire);
            return Ok(true);
        }
        Ok(false)
    }

    fn try_automatic_fire(&mut self, ship_id: i64, mount: &mut MountedTurret,
        contacts: &WeaponRangeContacts, range: NativeWeaponRange, cease_fire: bool,
    ) -> Result<bool, CombatWorldError> {
        if mount.automatic_state().target.is_none() {
            // Source FireNext uses the existing cached queue, without a sort.
            if !self.choose_automatic_target(ship_id, mount, contacts, range, cease_fire)? { return Ok(false); }
        }
        if cease_fire { return Ok(false); }
        // A live BeamCannon may have refused FireNext's candidate.
        let Some(target) = mount.automatic_state().target else { return Ok(false); };
        if !self.automatic_target_valid(ship_id, contacts, range, target)? { return Ok(false); }
        if mount.state.is_aligned_with_target {
            mount.state.ready_to_fire = false;
            return Ok(true);
        }
        // Source GetAimedAtTarget can choose another already aligned candidate.
        // TargetPoint remains the Aim pass's point until the NEXT fixed update.
        for index in 0..mount.automatic_state().queue.len() {
            let candidate = mount.automatic_state().queue[index];
            if !self.automatic_target_valid(ship_id, contacts, range, candidate)? { continue; }
            let point = self.target_point_for_range(range, mount.aim_at_front_of_ship
                .ok_or(CombatWorldError::MissingWeaponTargetingGeometry)?, candidate)?;
            let desired = crate::geometry::heading_towards(point - range.origin);
            if crate::geometry::delta_angle(mount.state.rotation_degrees, desired).abs() <= 3.0 {
                set_target(mount, candidate, cease_fire);
                mount.state.ready_to_fire = false;
                return Ok(true);
            }
        }
        mount.state.ready_to_fire = true;
        Ok(false)
    }

    pub(super) fn automatic_targeting_pass(&mut self, ship_id: i64, mount: &mut MountedTurret,
        contacts: &WeaponRangeContacts, range: NativeWeaponRange,
        inputs: NativeAutomaticWeaponInputs, cease_fire: bool, user_controlled: bool,
        aiming_at_asteroid: bool,
        random: &mut RandomStream, context: &dyn NativeAutomaticWeaponContext,
    ) -> Result<bool, CombatWorldError> {
        mount.state.targeting_passes += 1;
        if (mount.state.ready_to_fire && mount.state.is_aligned_with_target) || mount.state.targeting_passes == 3 {
            let fire = if aiming_at_asteroid {
                mount.state.is_aligned_with_target && !cease_fire
            } else {
                self.try_automatic_fire(ship_id, mount, contacts, range, cease_fire)?
            };
            mount.state.targeting_passes = 0;
            return Ok(fire);
        }
        if cease_fire { return Ok(false); }
        mount.automatic_state_mut().target = None;
        if !(user_controlled || inputs.has_command) { return Ok(false); }
        let kill = self.weapon_rank_history.kill_revisions.get(&ship_id).copied().unwrap_or(0);
        if mount.automatic_state().cached_range != Some(contacts.revision()) ||
            mount.automatic_state().cached_strategy != inputs.strategy_id || mount.automatic_state().cached_kill != kill {
            self.automatic_weapon_measurements.queue_builds += 1;
            // Only IDs persist per weapon. All mounts reuse one world-local
            // ranking/distance scratch, including large multi-weapon fleets.
            let mut candidates = std::mem::take(&mut self.automatic_rank_candidates);
            candidates.clear();
            let preferred = inputs.has_command && contacts.ids().iter().any(|&id| context.prefers(ship_id, id));
            for &id in contacts.ids() {
                if preferred && !context.prefers(ship_id, id) { continue; }
                candidates.push(self.weapon_target_rank_stats(id)?);
            }
            let mut distances = std::mem::take(&mut self.automatic_distance_keys);
            distances.clear();
            if matches!(inputs.strategy_id, 9 | 10) {
                for target in &candidates {
                    let point = self.ship_body(target.ship_id).expect("registered range target")
                        .primary_closest_point_readonly(range.origin);
                    // Sorting nearest/farthest is monotonic in nonnegative
                    // squared distance. Do not spend a square root per
                    // candidate per turret rebuild for the same ordering.
                    distances.insert(target.ship_id, (point - range.origin).length_squared());
                    self.automatic_weapon_measurements.distance_queries += 1;
                }
            }
            sort_shooting_targets(self, inputs.strategy_id, random, &mut candidates, |id| distances[&id])
                .map_err(|_| CombatWorldError::InvalidAutomaticTargeting)?;
            let automatic = mount.automatic_state_mut();
            automatic.queue.clear();
            automatic.queue.extend(candidates.iter().map(|target| target.ship_id));
            automatic.cached_range = Some(contacts.revision());
            automatic.cached_strategy = inputs.strategy_id;
            automatic.cached_kill = kill;
            self.automatic_rank_candidates = candidates;
            self.automatic_distance_keys = distances;
        }
        self.choose_automatic_target(ship_id, mount, contacts, range, cease_fire)?;
        Ok(false)
    }
}
