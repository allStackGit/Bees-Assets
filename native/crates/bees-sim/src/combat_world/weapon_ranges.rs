//! Source RangeCollider enemy entries/exits and owning-projectile exits.
//! Runs once after the same physics step used by graphical and headless worlds.
//! Source callback order is not guaranteed; simultaneous native entries use
//! canonical ship insertion order. Continuing contacts retain their old order.

use super::*;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(super) struct WeaponRangeContacts {
    ships: Vec<i64>,
    membership: HashMap<i64, u64>,
    sweep: u64,
    revision: u64,
}

impl WeaponRangeContacts {
    pub(super) fn valid_recovery(&self) -> bool {
        let mut seen = HashSet::with_capacity(self.ships.len());
        self.ships.len() == self.membership.len() &&
        self.ships.iter().all(|id|
            *id > 0 && seen.insert(*id) && self.membership.contains_key(id)
        )
    }

    pub(super) fn remove(&mut self, ship_id: i64) -> bool {
        if self.membership.remove(&ship_id).is_none() { return false; }
        self.ships.retain(|&id| id != ship_id);
        self.revision = self.revision.saturating_add(1);
        true
    }
    pub(super) fn remove_retired(&mut self, mut live: impl FnMut(i64) -> bool) {
        let mut removed = 0u64;
        self.ships.retain(|&id| {
            if live(id) { true } else { removed += 1; false }
        });
        if removed == 0 { return; }
        self.membership.retain(|&id, _| live(id));
        self.revision = self.revision.saturating_add(removed);
    }
    pub(super) fn ids(&self) -> &[i64] { &self.ships }
    pub(super) fn revision(&self) -> u64 { self.revision }
    pub(super) fn contains(&self, ship_id: i64) -> bool { self.membership.contains_key(&ship_id) }
}

/// Borrowed authoritative enemy cache, not a newly sorted geometric preview.
/// Revision changes only on actual entries/exits, for target-queue invalidation.
#[derive(Clone, Copy, Debug)]
pub struct NativeWeaponRangeContacts<'a> {
    pub ship_ids: &'a [i64],
    pub revision: u64,
}

impl CombatWorld {
    pub fn weapon_range_contacts(&self, ship_id: i64, slot: usize)
        -> Result<Option<NativeWeaponRangeContacts<'_>>, CombatWorldError>
    {
        if self.weapon_range(ship_id, slot)?.is_none() { return Ok(None); }
        let contacts = &self.ship_weapons[&ship_id].range_contacts[slot];
        Ok(Some(NativeWeaponRangeContacts { ship_ids: &contacts.ships, revision: contacts.revision }))
    }

    /// Pluto I reads the first weapon's physical RangeCollider cache.
    /// Cease-fire suppresses firing while leaving these contacts intact.
    pub fn first_weapon_has_enemy_contact(&self, ship_id: i64) -> bool {
        self.ship_weapons.get(&ship_id)
            .is_some_and(|weapons| !weapons.range_contacts[0].ids().is_empty())
    }

    /// Uranus I's original discovery trigger reads Ship.ShipsWithinRange:
    /// the union of genuine post-physics weapon RangeCollider contacts for
    /// every living human ship. This is the existing combat target cache,
    /// not an extra mission-specific distance search or a new AI sensor.
    pub fn player_combat_contacts_enemy(&self, player_side: i32, enemy_id: i64) -> bool {
        if !self.ship(enemy_id).is_some_and(|ship|
            ship.side != player_side && !ship.vitals.is_dead()
        ) {
            return false;
        }
        let living_ally = |id| self.ship(id).is_some_and(|ship|
            ship.side == player_side && !ship.vitals.is_dead());
        self.armed_weapon_ships.iter().any(|&ship_id|
            living_ally(ship_id) &&
            self.ship_weapons[&ship_id].range_contacts.iter()
                .any(|contacts| contacts.contains(enemy_id))
        ) || self.special_weapons.iter().any(|(&ship_id, contacts)|
            living_ally(ship_id) && contacts.contacts_enemy(enemy_id)
        )
    }

    /// Scouts and Beacons check an authored proximity circle against the
    /// post-physics enemy hull without allocating a contact registry.
    pub fn source_scout_or_beacon_contact(
        &self, observer_id: i64, enemy_id: i64, radius: f32,
    ) -> bool {
        if !radius.is_finite() || radius <= 0.0 { return false; }
        let (Some(&observer_index), Some(&enemy_index)) =
            (self.ship_by_id.get(&observer_id), self.ship_by_id.get(&enemy_id))
        else { return false };
        let observer = &self.ships[observer_index];
        let enemy = &self.ships[enemy_index];
        if observer.side == enemy.side ||
            !matches!(observer.ship_type, scout::SCOUT_TYPE | crate::ship_assets::BEACON_TYPE) ||
            observer.vitals.is_dead() || enemy.vitals.is_dead() ||
            !self.physics.ships()[observer_index].active ||
            !self.physics.ships()[enemy_index].active {
            return false;
        }
        self.physics.ship_primary_overlaps_circle(
            enemy_index, self.physics.ships()[observer_index].motion.position, radius,
        )
    }

    pub(super) fn refresh_weapon_range_contacts(&mut self, collisions: &CollisionMatrix)
        -> StepCounts
    {
        let mut counts = StepCounts { weapon_range_exits: std::mem::take(&mut self.pending_weapon_range_exits), ..StepCounts::default() };
        self.range_visible_map_objects.clear();
        // Reuse per-side sets rather than reallocating them at every tick.
        self.range_visible_map_objects_by_side.values_mut()
            .for_each(HashSet::clear);
        // One physical obstacle query serves both the authored global
        // MapObject union and remote commanders' faction-specific visibility.
        // A side that sees every object can skip its remaining range queries,
        // without stopping another side from discovering the same objects.
        if !self.map_objects.is_empty() {
            for &ship_id in &self.armed_weapon_ships {
                let weapons = &self.ship_weapons[&ship_id];
                let owner_index = self.ship_by_id[&ship_id];
                let body = &self.physics.ships()[owner_index];
                if !body.active || self.ships[owner_index].vitals.is_dead() { continue; }
                let side = self.ships[owner_index].side;
                let visible = self.range_visible_map_objects_by_side
                    .entry(side).or_default();
                if visible.len() == self.map_objects.len() { continue; }
                let position = body.motion.position;
                let rotation = body.motion.rotation_degrees;
                for mount in weapons.turrets.iter().flatten() {
                    if visible.len() == self.map_objects.len() { break; }
                    let Ok(range) = mount.world_range(
                        position, rotation, weapons.last_hull_rotation,
                    ) else { continue };
                    if !range.enabled { continue; }
                    counts.weapon_range_map_object_grid_rebuilds += u64::from(
                        self.physics.circle_obstacle_contact_candidates(
                            range.center, range.radius, &mut self.weapon_range_candidates,
                        ),
                    );
                    counts.weapon_range_map_object_candidates +=
                        self.weapon_range_candidates.len() as u64;
                    for &index in &self.weapon_range_candidates {
                        let obstacle = &self.physics.obstacles()[index];
                        let id = obstacle.id;
                        if self.map_objects.contains_key(&id) &&
                            !visible.contains(&id) &&
                            collisions.allows(range.layer, obstacle.layer)
                        {
                            counts.weapon_range_map_object_exact_tests += 1;
                            if obstacle.primary_overlaps_circle(range.center, range.radius) {
                                visible.insert(id);
                                self.range_visible_map_objects.insert(id);
                            }
                        }
                    }
                }
            }
        }
        let mut has_ranges = false;
        for &ship_id in &self.armed_weapon_ships {
            let weapons = self.ship_weapons.get_mut(&ship_id)
                .expect("live mounted index owns weapon range contacts");
            let owner_index = self.ship_by_id[&ship_id];
            let body = &self.physics.ships()[owner_index];
            let position = body.motion.position;
            let rotation = body.motion.rotation_degrees;
            let side = self.ships[owner_index].side;
            let active = body.active && !self.ships[owner_index].vitals.is_dead();
            // Faction counts are updated at authoritative ship spawn/death
            // boundaries. An enemy-free range needs only to clear stale
            // contacts; it cannot produce a new enemy trigger.
            let has_hostiles = self.live_ship_total >
                self.live_ships_by_side.get(&side).copied().unwrap_or(0);
            for slot in 0..weapons.turrets.len() {
                let Some(mount) = weapons.turrets[slot].as_ref() else { continue };
                // Schema20/direct legacy setups have no real range trigger.
                // Do not infer one from nominal range or add query overhead.
                let Ok(range) = mount.world_range(position, rotation, weapons.last_hull_rotation)
                    else { continue };
                has_ranges = true;
                refresh_circle_contacts(&mut self.physics, &self.ships, side,
                    active && has_hostiles, range,
                    &mut weapons.range_contacts[slot], &mut self.weapon_range_candidates,
                    &mut self.weapon_range_entering_ids, collisions, &mut counts);
                if active && range.enabled && !has_hostiles {
                    counts.weapon_range_queries_skipped_no_enemies += 1;
                }
            }
        }

        if !has_ranges { return counts; }

        // Each shot knows its actual weapon slot, so this is linear in shots,
        // not weapons x shots. Match collider overlap, not center distance.
        let mut live_slot = 0;
        while live_slot < self.physics.active_projectile_indices().len() {
            let index = self.physics.active_projectile_indices()[live_slot];
            let shot = &self.projectiles[index];
            let Some(slot) = shot.source_turret_slot else {
                live_slot += 1;
                continue;
            };
            // Source exceptions never need range-exit tracking.
            if matches!(shot.projectile_type, 13 | 15) {
                live_slot += 1;
                continue;
            }
            let owner_alive = self.ship(shot.owner.shooter_id).is_some_and(|owner| !owner.vitals.is_dead());
            let range = self.weapon_range(shot.owner.shooter_id, usize::from(slot)).ok().flatten();
            let within = if let Some(range) = range.filter(|range| range.enabled &&
                collisions.allows(range.layer, self.physics.projectiles()[index].layer)) {
                counts.weapon_range_projectile_tests += 1;
                self.physics.projectiles()[index].primary_overlaps_circle(range.center, range.radius)
            } else { false };
            let exited = self.projectiles[index].within_source_range && !within;
            self.projectiles[index].within_source_range = within;
            // RocketExplosion=13 / FireTankExplosion=15 are explicit source
            // exceptions. Death of the weapon's ship must not kill surviving shots.
            if exited && owner_alive {
                self.end_projectile(index);
                counts.weapon_range_projectile_exits += 1;
                // Retirement shifts the next physical slot into this
                // ordinal; do not skip its source RangeCollider check.
            } else {
                live_slot += 1;
            }
        }
        counts
    }
}

// Shared exact trigger membership; only newly entering IDs are sorted.
pub(super) fn refresh_circle_contacts(physics: &mut KinematicPhysics, ships: &[CombatShip],
    side: i32, active: bool, range: NativeWeaponRange, contacts: &mut WeaponRangeContacts,
    candidates: &mut Vec<usize>, entering: &mut Vec<i64>, collisions: &CollisionMatrix,
    counts: &mut StepCounts,
) {
    entering.clear();
    contacts.sweep = contacts.sweep.wrapping_add(1);
    if contacts.sweep == 0 {
        // A stamp wrap must not resurrect a contact from an old sweep.
        contacts.sweep = 1;
        for stamp in contacts.membership.values_mut() { *stamp = 0; }
    }
    if active && range.enabled {
        counts.weapon_range_grid_rebuilds += u64::from(physics.circle_ship_contact_candidates(
            range.center, range.radius, candidates));
        counts.weapon_range_candidates += candidates.len() as u64;
        for &index in candidates.iter() {
            let target = &ships[index];
            let hull = &physics.ships()[index];
            if target.side == side || target.vitals.is_dead() ||
                !collisions.allows(range.layer, hull.layer) { continue; }
            counts.weapon_range_exact_tests += 1;
            if physics.ship_primary_overlaps_circle(index, range.center, range.radius) {
                if contacts.membership.insert(target.entity_id, contacts.sweep).is_none() {
                    entering.push(target.entity_id);
                }
            }
        }
    }
    // Stamp existing contacts rather than sorting the whole live
    // range every tick. Sort only new simultaneous entries; preserve
    // the history of every continuing contact.
    let old_len = contacts.ships.len();
    contacts.ships.retain(|id| {
        if contacts.membership.get(id) == Some(&contacts.sweep) { true }
        else { contacts.membership.remove(id); false }
    });
    let exits = old_len - contacts.ships.len();
    entering.sort_unstable();
    let enters = entering.len() as u64;
    contacts.ships.extend_from_slice(entering);
    if exits > 0 || enters > 0 {
        contacts.revision = contacts.revision.saturating_add(1);
    }
    counts.weapon_range_enters += enters;
    counts.weapon_range_exits += exits as u64;
}
