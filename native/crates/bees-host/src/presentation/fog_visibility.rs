use std::collections::HashMap;

use bees_gameplay::player_inputs::NativePlayerAuthority;
use bees_gameplay::squads::NativeSquadRoster;
use bees_sim::combat_world::{CombatEvent, CombatWorld};
use bees_sim::geometry::Vec2;

const FIRE_BARGE_SHIP_TYPE: u8 = 10;

/// Borrow a sight radius only from a living source already selected by the
/// caller's combat iterator and owned by the viewing faction.
pub(crate) fn player_fog_source_radius(roster: &NativeSquadRoster,
    authority: &dyn NativePlayerAuthority, side: i32, ship_id: i64,
) -> Option<f32> {
    let owner = roster.owning_squad(ship_id)?;
    if roster.get(owner)?.side != side || !authority.player_permissions(owner)?.user_controlled {
        return None;
    }
    authority.player_fog_vision_radius(ship_id)
        .filter(|radius| radius.is_finite() && *radius > 0.0)
}

#[derive(Clone, Copy)]
struct LiveSight {
    position: Vec2,
    radius: f32,
    ship_type: u8,
}

struct FadingSight {
    position: Vec2,
    radius: f32,
    death_tick: u64,
    hold_seconds: f32,
}

impl FadingSight {
    fn radius_at(&self, tick: u64, dt: f32) -> Option<f32> {
        let elapsed = tick.saturating_sub(self.death_tick) as f64 * f64::from(dt);
        // The authored fixed step is a float. Keep a nominal tenth-second
        // boundary on its intended tick when that step rounds down.
        let intervals = ((elapsed - f64::from(self.hold_seconds)) * 10.0 + 1e-5)
            .floor().max(0.0) as f32;
        let radius = self.radius * 0.8_f32.powf(intervals);
        (intervals == 0.0 || radius >= 1.5).then_some(radius)
    }
}

/// Transient sight for one viewer in one episode. The caller supplies only
/// that viewer's live sources. Only physical combat deaths leave a mask.
#[derive(Default)]
pub(crate) struct FogSight {
    live: HashMap<i64, LiveSight>,
    fades: Vec<FadingSight>,
}

impl FogSight {
    pub fn clear(&mut self) {
        self.live.clear();
        self.fades.clear();
    }

    pub fn advance(&mut self, tick: u64, dt: f32, combat: &CombatWorld,
        mut radius_for_ship: impl FnMut(i64) -> Option<f32>,
    ) {
        for event in combat.events() {
            let CombatEvent::ShipDied { victim_id, end_kill, .. } = event else { continue };
            let Some(source) = self.live.remove(victim_id) else { continue };
            if !*end_kill {
                let position = combat.ship_body(*victim_id).map(|body| body.motion.position)
                    .filter(|position| position.is_finite()).unwrap_or(source.position);
                self.fades.push(FadingSight {
                    position,
                    radius: source.radius,
                    death_tick: tick,
                    hold_seconds: if source.ship_type == FIRE_BARGE_SHIP_TYPE { 3.0 } else { 0.0 },
                });
            }
        }
        // A roster or ownership change alone cannot leave a fading mask.
        self.live.clear();
        for (ship, body) in combat.render_ships() {
            let Some(radius) = radius_for_ship(ship.entity_id) else { continue };
            if !body.motion.position.is_finite() { continue; }
            self.live.insert(ship.entity_id, LiveSight {
                position: body.motion.position,
                radius,
                ship_type: ship.ship_type,
            });
        }
        self.fades.retain(|fade| fade.radius_at(tick, dt).is_some());
    }

    pub fn live_count(&self) -> usize { self.live.len() }

    pub fn fading_count(&self) -> usize { self.fades.len() }

    pub fn fading_circles(&self, tick: u64, dt: f32) -> impl Iterator<Item = (Vec2, f32)> + '_ {
        self.fades.iter().filter_map(move |fade| Some((fade.position, fade.radius_at(tick, dt)?)))
    }

    pub fn circles(&self, tick: u64, dt: f32) -> impl Iterator<Item = (Vec2, f32)> + '_ {
        self.live.values().map(|source| (source.position, source.radius))
            .chain(self.fading_circles(tick, dt))
    }
}

/// Index the exact live and fading sight circles in world coordinates.
/// The camera and source roster are owned by the caller.
#[derive(Default)]
pub(crate) struct FogVisibility {
    sources: Vec<(Vec2, f32)>,
    largest_radius: f32,
    indexed: bool,
    grid: Option<HashMap<(i64, i64), Vec<usize>>>,
}

#[derive(Default)]
pub(crate) struct FogProbe {
    pub covered: bool,
    pub candidates: u64,
    pub used_grid: bool,
}

impl FogVisibility {
    fn cell(point: Vec2, radius: f32) -> Option<(i64, i64)> {
        if !point.is_finite() || !radius.is_finite() || radius <= 0.0 { return None; }
        let x = (f64::from(point.x) / f64::from(radius)).floor();
        let y = (f64::from(point.y) / f64::from(radius)).floor();
        let limit = (i64::MAX / 4) as f64;
        (x.abs() < limit && y.abs() < limit).then_some((x as i64, y as i64))
    }

    pub fn new(mut sources: Vec<(Vec2, f32)>) -> Self {
        sources.retain(|(point, _)| point.is_finite());
        let largest_radius = sources.iter().fold(0.0_f32, |radius, source| radius.max(source.1));
        // An extreme authored radius can overflow the squared predicate.
        // Keep its direct-scan behavior instead of pruning those circles.
        let indexed = sources.len() > 8 && (largest_radius * largest_radius).is_finite();
        if indexed { sources.sort_unstable_by(|left, right| left.0.x.total_cmp(&right.0.x)); }
        let grid = if indexed && sources.len() > 24 {
            let mut buckets = HashMap::<(i64, i64), Vec<usize>>::new();
            let mut valid = true;
            for (index, (position, _)) in sources.iter().enumerate() {
                let Some(cell) = Self::cell(*position, largest_radius) else { valid = false; break; };
                buckets.entry(cell).or_default().push(index);
            }
            valid.then_some(buckets)
        } else { None };
        Self { sources, largest_radius, indexed, grid }
    }

    pub fn indexed_sources(&self) -> u64 {
        if self.indexed { self.sources.len() as u64 } else { 0 }
    }

    pub fn circles(&self) -> &[(Vec2, f32)] { &self.sources }

    pub fn probe(&self, target: Vec2) -> FogProbe {
        let mut probe = FogProbe::default();
        if !target.is_finite() { return probe; }
        if let Some((grid, (x, y))) = self.grid.as_ref().and_then(|grid|
            Self::cell(target, self.largest_radius).map(|cell| (grid, cell)))
        {
            probe.used_grid = true;
            // A covering source center is at most one cell away on either axis.
            for dy in -1..=1 {
                for dx in -1..=1 {
                    if let Some(indices) = grid.get(&(x + dx, y + dy)) {
                        for &index in indices {
                            let (center, radius) = self.sources[index];
                            probe.candidates += 1;
                            if (target - center).length_squared() <= radius * radius {
                                probe.covered = true;
                                return probe;
                            }
                        }
                    }
                }
            }
            return probe;
        }
        let candidates = if self.indexed {
            let lower = target.x - self.largest_radius;
            let upper = target.x + self.largest_radius;
            let first = self.sources.partition_point(|(center, _)| center.x < lower);
            let last = self.sources.partition_point(|(center, _)| center.x <= upper);
            &self.sources[first..last]
        } else { &self.sources };
        for &(center, radius) in candidates {
            probe.candidates += 1;
            if (target - center).length_squared() <= radius * radius {
                probe.covered = true;
                break;
            }
        }
        probe
    }
}
