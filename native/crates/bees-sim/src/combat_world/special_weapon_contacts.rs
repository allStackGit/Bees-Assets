//! Authored Bomb/Charge identity and actual child-trigger/body membership.
//! Shared by rendered commands and headless Levels, never inferred from range stats.
use super::*;
use super::weapon_ranges::{WeaponRangeContacts, refresh_circle_contacts};

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeSpecialWeaponSpec {
    pub weapon_id: i64,
    pub slot: usize,
    pub power: i32,
    /// Source Bomb.TargetShip whose damage lease was active at snapshot.
    #[serde(default)]
    pub initial_target_ship_id: Option<i64>,
    /// Captured Weapon.GetPosition relative to the ship, not its visual piece.
    pub mount_offset: Vec2,
    /// Source Weapon.HasClearLineOfFire starts from PieceTransform, not
    /// Weapon.GetPosition. Distinct from the authored gameplay muzzle.
    /// Only Barge's base Weapon performs this special-target LOS query.
    #[serde(default)]
    pub linecast_offset: Option<Vec2>,
    /// Charge.ShipsWithinRange, in ship-local coordinates.
    pub charge_range: Option<NativeTurretRangeSpec>,
    /// ProximityCollider.NearbyEnemyShips, in ship-local coordinates.
    pub proximity: Option<NativeTurretRangeSpec>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpecialWeaponContacts {
    spec: NativeSpecialWeaponSpec,
    charge: WeaponRangeContacts,
    proximity: WeaponRangeContacts,
    body: HashSet<i64>,
    // Scratch rebuilt at the next physical overlap sweep.
    #[serde(skip)]
    next_body: HashSet<i64>,
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SpecialWeaponMeasurements {
    pub grid_rebuilds: u64,
    pub candidates: u64,
    pub trigger_hull_tests: u64,
    pub trigger_entries: u64,
    pub trigger_exits: u64,
    pub body_hull_tests: u64,
    pub body_entries: u64,
    /// Strategy-only special-weapon eligibility queries. These run at
    /// HiveMind request boundaries, never in each fixed physics step.
    #[serde(default)]
    pub matchup_validity_queries: u64,
    #[serde(default)]
    pub matchup_bomb_candidates: u64,
    #[serde(default)]
    pub matchup_charge_contact_candidates: u64,
}

impl SpecialWeaponContacts {
    pub(super) fn contacts_enemy(&self, target_id: i64) -> bool {
        self.charge.contains(target_id) || self.proximity.contains(target_id)
    }

    /// Existing physical ProximityCollider contact from the shared combat
    /// sweep. A BombingRun may use this to continue closing into hull
    /// contact instead of stopping at the normal ShipTurningRadius.
    pub(super) fn selected_bomber_target_nearby(&self, target_id: i64) -> bool {
        self.spec.proximity.is_some_and(|spec| spec.enabled) &&
            self.proximity.contains(target_id)
    }

    /// Trigger exits owned by an expiring physical weapon. Retiring its
    /// cached membership now avoids a dead weapon's full contact refresh
    /// on every later fixed tick (especially Queen-spawned bombers).
    pub(super) fn active_trigger_count(&self) -> usize {
        self.charge.ids().len() + self.proximity.ids().len()
    }

    pub(super) fn source_spec(&self) -> NativeSpecialWeaponSpec {
        self.spec
    }

    pub(super) fn valid_recovery(&self, ship_type: u8) -> bool {
        self.spec.weapon_id > 0 && self.spec.slot < 5 &&
        self.spec.power >= 0 && self.spec.mount_offset.is_finite() &&
        self.spec.linecast_offset.is_none_or(|offset| offset.is_finite()) &&
        self.spec.initial_target_ship_id.is_none_or(|id| id > 0) &&
        self.spec.charge_range.is_none_or(|range| range.valid()) &&
        self.spec.proximity.is_none_or(|range| range.valid()) &&
        (ship_type == 0 && self.spec.charge_range.is_some() ||
            ship_type != 0 && self.spec.proximity.is_some()) &&
        self.charge.valid_recovery() && self.proximity.valid_recovery() &&
        self.body.iter().all(|&id| id > 0)
    }
}

impl CombatWorld {
    pub fn configure_special_weapon(&mut self, ship_id: i64, spec: NativeSpecialWeaponSpec)
        -> Result<(), CombatWorldError>
    {
        let ship = self.ship(ship_id).ok_or(CombatWorldError::UnknownShip)?;
        if !matches!(ship.ship_type, 0 | 10 | 19 | 22) || spec.weapon_id <= 0 ||
            spec.power < 0 || spec.slot >= 5 || !spec.mount_offset.is_finite() ||
            spec.linecast_offset.is_some_and(|offset| !offset.is_finite()) ||
            spec.charge_range.is_some_and(|value| !value.valid()) ||
            spec.proximity.is_some_and(|value| !value.valid()) ||
            (ship.ship_type == 0 && spec.charge_range.is_none()) ||
            (ship.ship_type != 0 && spec.proximity.is_none()) ||
            self.special_weapons.contains_key(&ship_id) ||
            self.special_weapons.values().any(|value| value.spec.weapon_id == spec.weapon_id) ||
            self.ship_by_id.contains_key(&spec.weapon_id) || self.projectile_by_id.contains_key(&spec.weapon_id) ||
            self.obstacle_by_id.contains_key(&spec.weapon_id) || self.map_objects.contains_key(&spec.weapon_id) {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        if spec.initial_target_ship_id.is_some_and(|id| id <= 0) {
            return Err(CombatWorldError::InvalidBombTarget);
        }
        let next = spec.weapon_id.checked_add(1).ok_or(CombatWorldError::EntityIdExhausted)?;
        self.reserved_entity_ids.remove(&spec.weapon_id);
        self.observe_entity_frontier(next);
        let initial_target_ship_id = spec.initial_target_ship_id;
        let mut persistent_spec = spec;
        persistent_spec.initial_target_ship_id = None;
        self.special_weapons.insert(ship_id, SpecialWeaponContacts { spec: persistent_spec,
            charge: WeaponRangeContacts::default(), proximity: WeaponRangeContacts::default(),
            body: HashSet::new(), next_body: HashSet::new() });
        if let Some(target_id) = initial_target_ship_id {
            self.assign_game_bomb_target(ship_id, spec.weapon_id, target_id, spec.power)?;
        }
        Ok(())
    }

    pub fn special_weapon_spec(&self, ship_id: i64) -> Option<NativeSpecialWeaponSpec> {
        self.special_weapons.get(&ship_id).map(|value| value.spec)
    }

    pub fn special_weapon_measurements(&self) -> SpecialWeaponMeasurements { self.special_weapon_measurements }

    pub fn special_weapon_origin(&self, ship_id: i64) -> Option<Vec2> {
        let spec = self.special_weapon_spec(ship_id)?;
        let body = self.ship_body(ship_id)?;
        Some(Pose { position: body.motion.position, rotation_degrees: body.motion.rotation_degrees }
            .transform_point(spec.mount_offset))
    }

    /// Original Weapon.IsShipValidTarget used when the source HiveMind
    /// constructs its matchup keys. Bomb overrides that predicate and
    /// accepts every living target; the Barge's base Weapon instead
    /// requires an actual RangeCollider contact and clear line of fire.
    ///
    /// This is deliberately distinct from whether a BombingRun/Charge
    /// can deliver damage NOW. The source chooses an enemy before movement
    /// or its wind-up, and a failed physical contact must not fabricate
    /// weapon eligibility. Uses the same world and trigger cache as attacks.
    pub fn is_special_weapon_ship_target_valid(
        &mut self, ship_id: i64, target_id: i64,
    ) -> Result<bool, CombatWorldError> {
        self.special_weapon_target_valid(ship_id, target_id, true)
    }

    pub(super) fn special_weapon_target_valid(
        &mut self, ship_id: i64, target_id: i64, measure_matchup: bool,
    ) -> Result<bool, CombatWorldError> {
        self.special_weapon_measurements.matchup_validity_queries += u64::from(measure_matchup);
        let special = self.special_weapons.get(&ship_id)
            .ok_or(CombatWorldError::MissingAutomaticTargetingInputs)?;
        let shooter = self.ship(ship_id).ok_or(CombatWorldError::UnknownShip)?;
        let target = self.ship(target_id).ok_or(CombatWorldError::UnknownShip)?;
        if shooter.vitals.is_dead() || target.vitals.is_dead() {
            return Ok(false);
        }
        match shooter.ship_type {
            // Source Bomb.IsShipValidTarget only checks a living Ship. Its
            // owner/target side and delivery range are not part of this
            // method, even though physical detonation enforces enemy side.
            10 | 19 | 22 => {
                self.special_weapon_measurements.matchup_bomb_candidates += u64::from(measure_matchup);
                Ok(true)
            },
            0 => {
                let charge = special.spec.charge_range
                    .ok_or(CombatWorldError::InvalidBombTarget)?;
                if !charge.enabled || !special.charge.contains(target_id) {
                    return Ok(false);
                }
                self.special_weapon_measurements.matchup_charge_contact_candidates += u64::from(measure_matchup);
                let level = self.level_geometry
                    .ok_or(CombatWorldError::MissingLevelGeometry)?;
                if !level.has_obstacles { return Ok(true); }
                // Unlike Turret.IsShipValidTarget, the Barge uses the
                // base Weapon.HasClearLineOfFire: no target bounds latch.
                // The source PieceTransform may differ from the actual
                // Weapon.GetPosition. Never guess when it is not exported.
                let offset = special.spec.linecast_offset
                    .ok_or(CombatWorldError::MissingAutomaticTargetingInputs)?;
                let body = self.ship_body(ship_id)
                    .ok_or(CombatWorldError::UnknownShip)?;
                let origin = Pose {
                    position: body.motion.position,
                    rotation_degrees: body.motion.rotation_degrees,
                }.transform_point(offset);
                let point = self.ship_body(target_id)
                    .ok_or(CombatWorldError::UnknownShip)?
                    .primary_closest_point_readonly(origin);
                Ok(!self.physics.primary_obstacle_linecast(
                    origin, point, 1u32 << 19,
                )?)
            },
            _ => Err(CombatWorldError::InvalidBombTarget),
        }
    }

    pub fn bomb_target_is_nearby(&self, ship_id: i64, target_id: i64) -> Result<bool, CombatWorldError> {
        let contacts = self.special_weapons.get(&ship_id).ok_or(CombatWorldError::MissingAutomaticTargetingInputs)?;
        if contacts.spec.proximity.is_none() { return Err(CombatWorldError::InvalidBombTarget); }
        Ok(contacts.proximity.contains(target_id) && self.ship(target_id).is_some_and(|ship| !ship.vitals.is_dead()))
    }

    /// Charge.Timer uses ship-center heading and center-to-center obstacle LOS,
    /// not Turret's bounds latch or closest-hull LOS predicate.
    pub fn barge_target_within_charging_range(&self, ship_id: i64, target_id: i64)
        -> Result<bool, CombatWorldError>
    {
        let contacts = self.special_weapons.get(&ship_id).ok_or(CombatWorldError::MissingAutomaticTargetingInputs)?;
        if contacts.spec.charge_range.is_none() { return Err(CombatWorldError::InvalidBombTarget); }
        let own = self.ship_body(ship_id).ok_or(CombatWorldError::UnknownShip)?;
        let target = self.ship_body(target_id).ok_or(CombatWorldError::UnknownShip)?;
        let heading = crate::geometry::heading_towards(target.motion.position - own.motion.position);
        Ok(own.active && target.active &&
            crate::geometry::delta_angle(own.motion.rotation_degrees, heading).abs() <= 3.0 &&
            !self.physics.primary_obstacle_linecast(own.motion.position, target.motion.position, 1u32 << 19)? &&
            contacts.charge.contains(target_id))
    }

    pub fn bomber_body_entries(&self) -> &[(i64, i64)] { &self.special_body_entries }

    pub(super) fn refresh_special_weapon_contacts(
        &mut self, collisions: &CollisionMatrix, map_object_counts: &mut StepCounts,
    ) {
        self.special_body_entries.clear();
        let mut counts = StepCounts::default();
        for (&id, contacts) in &mut self.special_weapons {
            let index = self.ship_by_id[&id];
            let ship = self.ships[index];
            let body = &self.physics.ships()[index];
            let active = body.active && !ship.vitals.is_dead() && !self.policy_ship_runtime.contains_key(&id);
            let pose = Pose { position: body.motion.position, rotation_degrees: body.motion.rotation_degrees };
            // Every Unity Weapon.RangeCollider contributes MapObject
            // visibility. Turrets are handled by the ordinary range pass;
            // Barge Charge is the sole special weapon with that collider.
            // Bombers' ProximityCollider is a separate gameplay trigger and
            // must not reveal objects outside a weapon range.
            if !self.map_objects.is_empty() {
                if let Some(range) = contacts.spec.charge_range
                    .filter(|range| range.enabled && body.active && !ship.vitals.is_dead())
                {
                    let visible = self.range_visible_map_objects_by_side
                        .entry(ship.side).or_default();
                    if visible.len() < self.map_objects.len() {
                        let center = pose.transform_point(range.offset);
                        map_object_counts.weapon_range_map_object_grid_rebuilds += u64::from(
                            self.physics.circle_obstacle_contact_candidates(
                                center, range.radius, &mut self.weapon_range_candidates,
                            ),
                        );
                        map_object_counts.weapon_range_map_object_candidates +=
                            self.weapon_range_candidates.len() as u64;
                        for &obstacle_index in &self.weapon_range_candidates {
                            let obstacle = &self.physics.obstacles()[obstacle_index];
                            if self.map_objects.contains_key(&obstacle.id) &&
                                !visible.contains(&obstacle.id) &&
                                collisions.allows(range.layer, obstacle.layer)
                            {
                                map_object_counts.weapon_range_map_object_exact_tests += 1;
                                if obstacle.primary_overlaps_circle(center, range.radius) {
                                    visible.insert(obstacle.id);
                                    self.range_visible_map_objects.insert(obstacle.id);
                                }
                            }
                        }
                    }
                }
            }
            for (spec, cache) in [(contacts.spec.charge_range, &mut contacts.charge),
                (contacts.spec.proximity, &mut contacts.proximity)] {
                if let Some(spec) = spec {
                    refresh_circle_contacts(&mut self.physics, &self.ships, ship.side, active,
                        NativeWeaponRange { origin: pose.position, center: pose.transform_point(spec.offset),
                            radius: spec.radius, layer: spec.layer, enabled: spec.enabled }, cache,
                        &mut self.weapon_range_candidates, &mut self.weapon_range_entering_ids, collisions, &mut counts);
                }
            }
            contacts.next_body.clear();
            if active && matches!(ship.ship_type, 19 | 22) {
                self.special_weapon_measurements.grid_rebuilds += u64::from(self.physics.ship_contact_candidates(index, &mut self.weapon_range_candidates));
                self.special_weapon_measurements.candidates += self.weapon_range_candidates.len() as u64;
                for &target_index in &self.weapon_range_candidates {
                    let target = self.ships[target_index];
                    if target.side == ship.side || target.vitals.is_dead() { continue; }
                    self.special_weapon_measurements.body_hull_tests += 1;
                    if self.physics.ship_hulls_overlap(index, target_index, collisions) {
                        contacts.next_body.insert(target.entity_id);
                        if !contacts.body.contains(&target.entity_id) {
                            self.special_body_entries.push((id, target.entity_id));
                            self.special_weapon_measurements.body_entries += 1;
                        }
                    }
                }
            }
            std::mem::swap(&mut contacts.body, &mut contacts.next_body);
        }
        // Unity invokes each ship's OnTriggerEnter2D as physical bodies
        // are processed. The native special-weapon registry is ordered by
        // ship ID, which may differ from original physical registration.
        // Resolve simultaneous callbacks
        // in the original CombatWorld ship registration order, including
        // the target order within one bomber. This only sorts *new* entry
        // contacts; ordinary empty frames allocate and sort nothing.
        if self.special_body_entries.len() > 1 {
            let slots = &self.ship_by_id;
            self.special_body_entries.sort_unstable_by_key(|&(bomber, target)|
                (slots[&bomber], slots[&target]));
        }
        self.special_weapon_measurements.grid_rebuilds += counts.weapon_range_grid_rebuilds;
        self.special_weapon_measurements.candidates += counts.weapon_range_candidates;
        self.special_weapon_measurements.trigger_hull_tests += counts.weapon_range_exact_tests;
        self.special_weapon_measurements.trigger_entries += counts.weapon_range_enters;
        self.special_weapon_measurements.trigger_exits += counts.weapon_range_exits;
    }
}
