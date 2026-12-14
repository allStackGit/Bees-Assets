//! Source SquadMaker formation layouts applied to the real campaign fleet.
//! This is a setup-time edit of the SAME physical scene used by play,
//! headless execution and training. No separate presentation formation exists.

use super::*;
use serde::{Deserialize, Serialize};

const SLOT_SPACING: f32 = 15.0 * 1.05;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeSquadFormationKind {
    Authored,
    Line,
    Box,
    Rectangle,
    Pyramid,
    HollowPyramid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeSavedSquadFormation {
    pub kind: NativeSquadFormationKind,
    /// Unity's ConfigData.Configuration.MaxSquadWidth. For game-created
    /// squads the player can change this without requiring Unity settings.
    pub max_width: u8,
    /// Source SquadMaker permits rotating the deployed formation. Quarter
    /// turns avoid platform-dependent trigonometry in the physical scene.
    #[serde(default)]
    pub clockwise_quarters: u8,
    /// Reverse the saved ship order across the source formation's X axis.
    #[serde(default)]
    pub mirrored: bool,
    /// Persistent SquadMaker deployment displacement in authored world units.
    /// Applied to the complete physical Carrier family at scene setup only.
    #[serde(default)]
    pub translation: [i16; 2],
    /// A generated or copied squad keeps its relative slots and deploys as a unit in
    /// clear space near its intended starting point.
    #[serde(default, skip_serializing_if = "is_false")]
    pub seek_clear_deployment: bool,
    /// Newly edited layouts use the actual ship hulls. Old saved and
    /// recorded layouts retain their original clearance behavior.
    #[serde(default, skip_serializing_if = "is_false")]
    pub exact_hull_clearance: bool,
}

impl NativeSavedSquadFormation {
    pub fn authored() -> Self {
        Self {
            kind: NativeSquadFormationKind::Authored, max_width: 5,
            clockwise_quarters: 0, mirrored: false, translation: [0, 0],
            seek_clear_deployment: false, exact_hull_clearance: false,
        }
    }

    pub fn is_valid(self) -> bool {
        (1..=32).contains(&self.max_width) && self.clockwise_quarters < 4 &&
            self.translation.iter().all(|&n| (-4096..=4096).contains(&i32::from(n))) &&
            (self.kind != NativeSquadFormationKind::Authored ||
                (self.clockwise_quarters == 0 && !self.mirrored))
    }

    pub fn cycle_kind(self) -> Self {
        use NativeSquadFormationKind::*;
        let kind = match self.kind {
            Authored => Line,
            Line => Box,
            Box => Rectangle,
            Rectangle => Pyramid,
            Pyramid => HollowPyramid,
            HollowPyramid => Authored,
        };
        if kind == Authored {
            Self { kind, clockwise_quarters: 0, mirrored: false, ..self }
        } else { Self { kind, ..self } }
    }

    pub fn rotate_clockwise(self) -> Self {
        if self.kind == NativeSquadFormationKind::Authored { return self; }
        Self { clockwise_quarters: (self.clockwise_quarters + 1) % 4, ..self }
    }

    pub fn mirror(self) -> Self {
        if self.kind == NativeSquadFormationKind::Authored { return self; }
        Self { mirrored: !self.mirrored, ..self }
    }

    pub fn move_deployment(self, dx: i16, dy: i16) -> Self {
        let next = |old: i16, delta: i16| old.saturating_add(delta).clamp(-4096, 4096);
        Self {
            translation: [next(self.translation[0], dx), next(self.translation[1], dy)],
            ..self
        }
    }

    /// The campaign editor's illustrative layout uses precisely the same
    /// slot algorithm as physical deployment. Source-authored formations
    /// intentionally have no synthetic preview positions.
    pub fn preview_slots(self, members: usize) -> Option<Vec<Vec2>> {
        if self.kind == NativeSquadFormationKind::Authored { return None; }
        source_formation_slots(self, members).ok()
    }

    pub fn label(self) -> &'static str {
        use NativeSquadFormationKind::*;
        match self.kind {
            Authored => "source",
            Line => "line",
            Box => "box",
            Rectangle => "rectangle",
            Pyramid => "pyramid",
            HollowPyramid => "hollow-pyramid",
        }
    }
}

/// Match the original Dropper.LineMaker, MultiLine, Box, Rectangle and
/// Pyramid placement rules: center-out horizontal ordering, 1.05*ShipOffset,
/// and the hollow-row rule that leaves interior source icons unplaced until
/// a subsequent row. An overfull formation is rejected rather than silently
/// deleting persistent FleetShips as the Unity drag workspace can.
/// Emit one source Dropper row, leaving hollow interior ships pending for
/// subsequent rows without moving, dropping or duplicating a FleetShip.
fn emit_source_row(
    pending: &mut Vec<usize>, positions: &mut [Option<Vec2>],
    max_width: usize, requested: usize, hollow: bool, row: usize,
) {
    let columns = requested.min(max_width);
    let available = columns.min(pending.len());
    for slot in 0..available {
        if hollow && columns >= 3 && slot < columns - 2 { continue; }
        let steps = if slot % 2 == 0 {
            (slot / 2) as f32
        } else {
            -(((slot + 1) / 2) as f32)
        };
        positions[pending[slot]] = Some(Vec2::new(
            steps * SLOT_SPACING, -(row as f32) * SLOT_SPACING,
        ));
    }
    pending.retain(|&id| positions[id].is_none());
}

fn source_formation_slots(
    formation: NativeSavedSquadFormation, members: usize,
) -> Result<Vec<Vec2>, NativeSnapshotError> {
    let invalid = NativeSnapshotError::InvalidNativeLayout;
    if !formation.is_valid() || members > 1024 {
        return Err(invalid("invalid native saved squad formation width or size"));
    }
    if members == 0 { return Ok(Vec::new()); }
    let width = usize::from(formation.max_width);
    let mut pending: Vec<usize> = (0..members).collect();
    let mut positions = vec![None; members];
    let mut row = 0_usize;
    use NativeSquadFormationKind::*;
    match formation.kind {
        Authored => return Err(invalid("authored formation requires no squad repositioning")),
        Line => {
            while !pending.is_empty() && row < members {
                emit_source_row(&mut pending, &mut positions, width, width, false, row);
                row += 1;
            }
        }
        Box => {
            let columns = if members < 4 { members }
                else if members == 4 { 2 }
                else if members < 10 { 3 }
                else if members < 17 { 4 }
                else { 5 };
            while !pending.is_empty() && row < members {
                emit_source_row(&mut pending, &mut positions, width, columns, false, row);
                row += 1;
            }
        }
        Rectangle => {
            if members < 5 {
                emit_source_row(&mut pending, &mut positions, width, members, false, row);
            } else {
                let columns = if members < 11 {
                    (members / 2).clamp(3, width.max(3))
                } else {
                    ((members - 4) / 2).clamp(3, width.max(3))
                };
                emit_source_row(&mut pending, &mut positions, width, columns, false, row);
                row += 1;
                emit_source_row(&mut pending, &mut positions, width, columns, true, row);
                row += 1;
                if members >= 11 {
                    emit_source_row(&mut pending, &mut positions, width, columns, true, row);
                    row += 1;
                    let final_width = pending.len().max(columns);
                    emit_source_row(&mut pending, &mut positions, width, final_width, false, row);
                } else {
                    emit_source_row(&mut pending, &mut positions, width, columns, false, row);
                }
            }
        }
        Pyramid | HollowPyramid => {
            while !pending.is_empty() && row < members {
                emit_source_row(&mut pending, &mut positions, width, row.saturating_mul(2).saturating_add(1),
                    formation.kind == HollowPyramid, row);
                row += 1;
            }
        }
    }
    let mut slots = positions.into_iter().collect::<Option<Vec<_>>>().ok_or(
        invalid("formation cannot place every persistent FleetShip within the requested width"),
    )?;
    // Modify only setup-time slot geometry. Same per-ship IDs, physical
    // motion, Carrier descendants and authoritative weapon ownership survive.
    for slot in &mut slots {
        if formation.mirrored { slot.x = -slot.x; }
        *slot = match formation.clockwise_quarters {
            0 => *slot,
            1 => Vec2::new(slot.y, -slot.x),
            2 => Vec2::new(-slot.x, -slot.y),
            3 => Vec2::new(-slot.y, slot.x),
            _ => unreachable!("validated formation quarter turn"),
        };
    }
    Ok(slots)
}

pub(super) fn find_clear_formation_position(
    preferred: Vec2, spacing: f32, max_rings: i32, clear: impl Fn(Vec2) -> bool,
) -> Option<Vec2> {
    if clear(preferred) { return Some(preferred); }
    for ring in 1..=max_rings {
        for y in -ring..=ring {
            for x in -ring..=ring {
                if x.abs().max(y.abs()) != ring { continue; }
                let candidate = preferred + Vec2::new(x as f32, y as f32) * spacing;
                if clear(candidate) { return Some(candidate); }
            }
        }
    }
    None
}

fn overlaps_formation_hull(left: Vec2, left_size: Vec2, right: Vec2, right_size: Vec2) -> bool {
    (left.x - right.x).abs() < left_size.x + right_size.x &&
        (left.y - right.y).abs() < left_size.y + right_size.y
}

struct FormationHull {
    body: bees_sim::physics::ShipBody,
    bounds: Aabb,
    original_position: Vec2,
    family: Option<i64>,
}

pub(super) struct ExactCampaignPlacement<'a> {
    moving: Vec<FormationHull>,
    occupied: Vec<FormationHull>,
    obstacles: Vec<(&'a ObstacleBody, Aabb)>,
}

impl<'a> ExactCampaignPlacement<'a> {
    fn new(moving: Vec<FormationHull>, occupied: Vec<FormationHull>,
        obstacles: &'a [ObstacleBody],
    ) -> Self {
        let obstacles = obstacles.iter().filter_map(|obstacle|
            obstacle.primary_bounds().map(|bounds| (obstacle, bounds))).collect();
        Self { moving, occupied, obstacles }
    }

    pub(super) fn fits(&self, scene: &NativePhysicalScene, shift: Vec2) -> bool {
        shift.is_finite() && self.moving.iter().all(|hull| {
            let bounds = Aabb { min: hull.bounds.min + shift, max: hull.bounds.max + shift };
            let position = hull.body.motion.position + shift;
            scene.formation_hull_bounds_allowed(hull.original_position, bounds) &&
                !self.occupied.iter().any(|peer| bounds.overlaps(peer.bounds) &&
                    hull.body.primary_overlaps_ship_at(&peer.body, position)) &&
                !self.obstacles.iter().any(|(obstacle, obstacle_bounds)|
                    bounds.overlaps(*obstacle_bounds) &&
                    obstacle.primary_overlaps_ship_at(&hull.body, position))
        })
    }
}

impl NativePhysicalScene {
    fn clear_formation_shift(
        &self, squad: &HashMap<i64, Vec2>, placed: &HashMap<i64, Vec2>,
        family_owners: &HashMap<i64, i64>, obstacles: &[ObstacleBody],
    ) -> Option<Vec2> {
        let mut moving = Vec::with_capacity(squad.len());
        let mut occupied = Vec::new();
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            let original = ship.motion.position;
            let size = Vec2::new(
                ship.game_movement.half_width.max(1.0),
                ship.game_movement.half_height.max(1.0),
            );
            if let Some(&destination) = squad.get(&ship.entity_id) {
                moving.push((family_owners.get(&ship.entity_id).copied(), original, destination, size));
            } else {
                occupied.push((placed.get(&ship.entity_id).copied().unwrap_or(original), size));
            }
        }
        // Translation cannot repair a collision within the copied layout.
        if moving.iter().enumerate().any(|(index, &(family, _, position, size))|
            moving[..index].iter().any(|&(peer_family, _, peer, extent)|
                (family.is_none() || family != peer_family) &&
                    overlaps_formation_hull(position, size, peer, extent)))
        {
            return None;
        }
        let fits = |shift: Vec2| moving.iter().all(|&(_, original, destination, size)| {
            let candidate = destination + shift;
            let terrain_clearance = size.length_squared().sqrt();
            self.campaign_position_allowed(original, candidate, size.x.max(size.y)) &&
                occupied.iter().all(|&(peer, extent)|
                    !overlaps_formation_hull(candidate, size, peer, extent)) &&
                obstacles.iter().all(|obstacle|
                    !obstacle.primary_overlaps_circle(candidate, terrain_clearance))
        });
        let spacing = moving.iter().map(|&(_, _, _, size)| size.x.max(size.y))
            .fold(4.0_f32, f32::max).min(24.0);
        find_clear_formation_position(Vec2::ZERO, spacing, 32, fits)
    }

    fn formation_hull_bounds_allowed(&self, original: Vec2, hull: Aabb) -> bool {
        let authored_on_map = original.x >= self.bounds.min.x && original.x <= self.bounds.max.x &&
            original.y >= self.bounds.min.y && original.y <= self.bounds.max.y;
        !authored_on_map || (hull.min.x >= self.bounds.min.x && hull.max.x <= self.bounds.max.x &&
            hull.min.y >= self.bounds.min.y && hull.max.y <= self.bounds.max.y)
    }

    fn exact_formation_hull(
        ship: &NativeAuthoredShip, position: Vec2, assets: &NativeSceneAssets,
        family: Option<i64>,
    ) -> Result<FormationHull, NativeSnapshotError> {
        let mut motion = ship.motion.clone();
        motion.position = position;
        let asset = assets.ship_catalog().by_type(ship.ship_type)
            .ok_or(NativeSnapshotError::InvalidShip(ship.entity_id))?;
        let body = asset.spawn_physics_body(ship.entity_id, motion)
            .map_err(|_| NativeSnapshotError::InvalidShip(ship.entity_id))?;
        let bounds = body.primary_bounds().ok_or(NativeSnapshotError::InvalidShip(ship.entity_id))?;
        Ok(FormationHull { body, bounds, original_position: ship.motion.position, family })
    }

    pub(super) fn prepare_exact_fleet_placement<'a, 's>(
        moving: impl Iterator<Item = &'s NativeAuthoredShip>,
        occupied: impl Iterator<Item = &'s NativeAuthoredShip>,
        anchor: Vec2, obstacles: &'a [ObstacleBody], assets: &NativeSceneAssets,
    ) -> Result<ExactCampaignPlacement<'a>, NativeSnapshotError> {
        let moving = moving.map(|ship| {
            let mut hull = Self::exact_formation_hull(ship, ship.motion.position, assets, None)?;
            hull.original_position = anchor;
            Ok(hull)
        }).collect::<Result<Vec<_>, NativeSnapshotError>>()?;
        let occupied = occupied.filter(|ship| !ship.vitals.is_dead())
            .map(|ship| Self::exact_formation_hull(ship, ship.motion.position, assets, None))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ExactCampaignPlacement::new(moving, occupied, obstacles))
    }

    fn clear_exact_formation_shift(
        &self, squad: &HashMap<i64, Vec2>, placed: &HashMap<i64, Vec2>, family_owners: &HashMap<i64, i64>,
        obstacles: &[ObstacleBody], assets: &NativeSceneAssets,
    ) -> Result<Option<Vec2>, NativeSnapshotError> {
        let mut moving = Vec::with_capacity(squad.len());
        let mut occupied = Vec::new();
        let mut spacing = 4.0_f32;
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            if ship.vitals.is_dead() { continue; }
            if let Some(&target) = squad.get(&ship.entity_id) {
                let family = family_owners.get(&ship.entity_id).copied();
                let hull = Self::exact_formation_hull(ship, target, assets, family)?;
                let extent = hull.bounds.max - hull.bounds.min;
                spacing = spacing.max(extent.x.max(extent.y) * 0.5);
                moving.push(hull);
            } else {
                let position = placed.get(&ship.entity_id).copied().unwrap_or(ship.motion.position);
                occupied.push(Self::exact_formation_hull(ship, position, assets, None)?);
            }
        }
        // Translating a squad cannot separate intersecting members.
        if moving.iter().enumerate().any(|(index, hull)|
            moving[..index].iter().any(|peer|
                (hull.family.is_none() || hull.family != peer.family) &&
                hull.body.primary_overlaps_ship(&peer.body)))
        {
            return Ok(None);
        }
        let placement = ExactCampaignPlacement::new(moving, occupied, obstacles);
        Ok(find_clear_formation_position(Vec2::ZERO, spacing.min(24.0), 32,
            |shift| placement.fits(self, shift)))
    }

    /// Reposition all selected SavedSquad hulls after purchases, original
    /// reassignment and death filtering. Parent Carriers move their authentic
    /// free children by the same displacement, without cloning or rebuilding
    /// any physical gameplay state. Each adjusted member gets a true new
    /// formation offset, used by both player and scripted movement.
    pub fn apply_campaign_formations(
        &mut self, side: i32, settings: &[NativeSavedSquadTactics], assets: &NativeSceneAssets,
    ) -> Result<usize, NativeSnapshotError> {
        let invalid = NativeSnapshotError::InvalidNativeLayout;
        if !matches!(side, 1 | 2) || !self.allows_campaign_fleet_edit(side) {
            return Err(invalid("native formation editing requires a player-owned campaign Level"));
        }
        let mut targets: HashMap<i64, Vec2> = HashMap::new();
        let mut offsets: HashMap<i64, Vec2> = HashMap::new();
        let mut family_owners = HashMap::new();
        let mut exact_members = HashSet::new();
        let mut changed_squads = 0;
        let obstacles = if settings.iter().any(|entry|
            entry.formation.is_some_and(|form| form.seek_clear_deployment))
        {
            self.deployment_obstacles(assets)?
        } else { Vec::new() };
        let mut ordered = settings.iter().collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|entry| (
            entry.formation.is_some_and(|form| form.seek_clear_deployment), entry.saved_squad_id,
        ));
        for entry in ordered {
            let formation = entry.formation.unwrap_or_else(NativeSavedSquadFormation::authored);
            if !formation.is_valid() || !entry.placements_valid() || entry.side != side {
                return Err(invalid("invalid native formation settings or player ownership"));
            }
            // Original authored squad geometry can also be translated
            // without choosing an automatic slot rearrangement.
            let authored = formation.kind == NativeSquadFormationKind::Authored;
            let manually_placed = entry.placements.as_deref().unwrap_or(&[]);
            let keep_original = formation.translation == [0, 0] && manually_placed.is_empty() &&
                !formation.seek_clear_deployment;
            if authored && keep_original {
                continue;
            }
            let squad = self.source_squads.iter().find(|squad|
                squad.saved_squad_id == Some(entry.saved_squad_id) &&
                squad.side == side && squad.player_permissions.user_controlled &&
                !squad.hivemind.as_ref()
                    .is_some_and(|source| source.hivemind_controlled)
            ).ok_or(invalid("formation requires one authorized saved player squad"))?;
            if squad.members.is_empty() || (squad.members.len() == 1 && keep_original) {
                continue;
            }
            let mut originals = Vec::with_capacity(squad.members.len());
            for &id in &squad.members {
                let position = self.entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == id =>
                        Some(ship.motion.position),
                    _ => None,
                }).ok_or(invalid("formation source squad contains a missing physical ship"))?;
                if !self.source_formation.contains_key(&id) {
                    return Err(invalid("formation source ship has no original offset"));
                }
                originals.push(position);
            }
            // For authored geometry, preserve the exact original formation
            // offsets rather than reconstructing them from ship centers.
            let slots = if authored {
                originals.clone()
            } else {
                source_formation_slots(formation, squad.members.len())?
            };
            let translation = Vec2::new(
                f32::from(formation.translation[0]), f32::from(formation.translation[1]),
            );
            // Current FleetShip IDs are the only durable position keys.
            // Missing/dead/reserved/transferred identities stay in the
            // career ledger without moving an unrelated physical ship.
            let overrides = manually_placed.iter().map(|placement|
                (placement.fleet_ship_id, (Vec2::new(
                    placement.offset[0], placement.offset[1],
                ), placement.absolute_slot))).collect::<HashMap<_, _>>();
            let divisor = squad.members.len() as f32;
            let original_center = originals.iter().copied()
                .fold(Vec2::ZERO, |sum, item| sum + item) * divisor.recip();
            let slot_center = slots.iter().copied()
                .fold(Vec2::ZERO, |sum, item| sum + item) * divisor.recip();
            let mut squad_targets = HashMap::new();
            for ((&id, original), slot) in squad.members.iter()
                .zip(originals.into_iter()).zip(slots)
            {
                let ship = self.entities.iter().find_map(|entity| match entity {
                    NativeAuthoredEntity::Ship(ship) if ship.entity_id == id => Some(ship),
                    _ => None,
                }).ok_or(invalid("formation source squad contains a missing physical ship"))?;
                // A Carrier's free children already move with the parent.
                // A shared FleetShip ID never gives a child its own edit.
                if Self::authored_carrier_parent(ship).is_some() ||
                    (formation.seek_clear_deployment && !self.fleet.get(id)
                        .is_some_and(|hull| hull.has_persistent_fleet_value))
                {
                    continue;
                }
                let custom = ship.fleet_ship_id.and_then(|key| overrides.get(&key)).copied();
                // An authored slot carries the real movement offset. Use
                // it to recover the anchor from the current physical pose
                // even after a purchase or transfer has placed the hull.
                let base = if authored {
                    self.source_formation.get(&id)
                        .expect("validated authored source ship offset").offset
                } else {
                    slot - slot_center
                };
                let offset = match custom {
                    Some((placement, true)) => placement,
                    Some((placement, false)) => base + placement,
                    None => base,
                };
                // Keep existing native additive placement arithmetic.
                let destination = if authored {
                    let delta = match custom {
                        Some((placement, true)) => placement - base,
                        Some((placement, false)) => placement,
                        None => Vec2::ZERO,
                    };
                    original + delta + translation
                } else { original_center + offset + translation };
                // An individual saved placement must not disturb the
                // remaining source-authored ships. Skip untouched owners
                // instead of revalidating/copying their entire families.
                if !formation.seek_clear_deployment && authored && formation.translation == [0, 0] &&
                    (custom.is_none() || (offset == base && destination == original)) {
                    continue;
                }
                let delta = destination - original;
                let family = self.movable_authored_family(side, id)
                    .ok_or(invalid("formation cannot move an active or ambiguous Carrier family"))?;
                for family_id in family {
                    let current = self.entities.iter().find_map(|entity| match entity {
                        NativeAuthoredEntity::Ship(ship) if ship.entity_id == family_id =>
                            Some(ship.motion.position),
                        _ => None,
                    }).ok_or(invalid("formation Carrier family has no physical ship"))?;
                    if targets.contains_key(&family_id) ||
                        squad_targets.insert(family_id, current + delta).is_some()
                    {
                        return Err(invalid("formation moves a physical ship through two owners"));
                    }
                    family_owners.insert(family_id, id);
                    if formation.exact_hull_clearance {
                        exact_members.insert(family_id);
                    }
                }
                if !authored || custom.is_some() { offsets.insert(id, offset); }
            }
            if formation.seek_clear_deployment {
                let shift = if formation.exact_hull_clearance {
                    self.clear_exact_formation_shift(&squad_targets, &targets, &family_owners, &obstacles, assets)?
                } else {
                    self.clear_formation_shift(&squad_targets, &targets, &family_owners, &obstacles)
                }.ok_or(invalid("no clear deployment space for the saved formation"))?;
                for destination in squad_targets.values_mut() {
                    *destination += shift;
                }
            }
            targets.extend(squad_targets);
            changed_squads += 1;
        }
        if targets.is_empty() { return Ok(0); }
        // Build final collider poses once per route, and only for saves
        // that use real hull clearance. Mixed old/new pairs use the exact
        // contact check whenever either member carries a new edit.
        let mut hulls = HashMap::new();
        if !exact_members.is_empty() {
            for entity in &self.entities {
                let NativeAuthoredEntity::Ship(ship) = entity else { continue };
                if ship.vitals.is_dead() { continue; }
                let position = targets.get(&ship.entity_id).copied().unwrap_or(ship.motion.position);
                let hull = Self::exact_formation_hull(ship, position, assets, None)?;
                hulls.insert(ship.entity_id, hull);
            }
        }
        for entity in &self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            let Some(&destination) = targets.get(&ship.entity_id) else { continue };
            let half_width = ship.game_movement.half_width.max(1.0);
            let half_height = ship.game_movement.half_height.max(1.0);
            let exact = exact_members.contains(&ship.entity_id);
            let original = ship.motion.position;
            let in_bounds = if exact && !ship.vitals.is_dead() {
                hulls.get(&ship.entity_id).is_some_and(|hull|
                    self.formation_hull_bounds_allowed(original, hull.bounds))
            } else {
                self.campaign_position_allowed(original, destination, half_width.max(half_height))
            };
            if !in_bounds {
                return Err(invalid("formation places a fleet hull outside the authored Level"));
            }
            let family = family_owners.get(&ship.entity_id);
            if self.entities.iter().any(|other| match other {
                NativeAuthoredEntity::Ship(peer) if peer.entity_id != ship.entity_id &&
                    (family.is_none() || family != family_owners.get(&peer.entity_id)) => {
                    if exact || exact_members.contains(&peer.entity_id) {
                        return hulls.get(&ship.entity_id).zip(hulls.get(&peer.entity_id))
                            .is_some_and(|(left, right)| left.body.primary_overlaps_ship(&right.body));
                    }
                    let peer_pos = targets.get(&peer.entity_id).copied().unwrap_or(peer.motion.position);
                    overlaps_formation_hull(destination, Vec2::new(half_width, half_height),
                        peer_pos, Vec2::new(
                            peer.game_movement.half_width.max(1.0),
                            peer.game_movement.half_height.max(1.0),
                        ))
                }
                _ => false,
            }) {
                return Err(invalid("formation overlaps another physical fleet hull"));
            }
        }
        for entity in &mut self.entities {
            let NativeAuthoredEntity::Ship(ship) = entity else { continue };
            let Some(&target) = targets.get(&ship.entity_id) else { continue };
            ship.motion.position = target;
            if let Some(geometry) = &mut ship.target_geometry {
                geometry.bounds_latched = false;
            }
            if let Some(activity) = &mut ship.combat_activity {
                activity.elapsed_seconds = None;
            }
        }
        for (id, offset) in offsets {
            self.source_formation.get_mut(&id)
                .expect("validated physical fleet formation offset").offset = offset;
        }
        Ok(changed_squads)
    }
}
