//! Small, window-independent tactical renderer of authoritative live geometry.
//! Owns only pixels/camera/selection; it never mutates or steps a battle.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::{Arc, OnceLock};
use bees_sim::collision::{Aabb, Pose};
use bees_sim::combat_world::{CombatEvent, CombatWorld};
use bees_gameplay::squads::NativeSquadRoster;
use bees_gameplay::player_inputs::NativePlayerAuthority;
use bees_sim::geometry::Vec2;
use bees_sim::physics::ShipShape;
use bees_sim::simulation::{DotNetRandom, WorldId};
use crate::unity_scene_snapshot::{NativeCameraMotion, NativeMapBackdrop};
use super::{beacon_alerts_for, BeaconAlertWorkspace, NativeRenderWorldView, NativeSquadSelection,
    battle_outcome_label, battle_outcome_reason, text};
use super::minimap::MiniMapLayout;
use super::fog_visibility::{player_fog_source_radius, FogSight, FogVisibility};
use super::tactical_hud;

/// Cosmetic time sampled between authoritative ticks by the LAN renderer.
#[derive(Clone, Copy)]
pub(super) struct VisualClock {
    tick: u64,
    fixed_dt: f32,
    lag_ticks: f32,
}

impl VisualClock {
    pub(super) fn new(tick: u64, fixed_dt: f32, lag_ticks: f32) -> Self {
        Self { tick, fixed_dt, lag_ticks }
    }

    fn at_tick(tick: u64, fixed_dt: f32) -> Self {
        Self::new(tick, fixed_dt, 0.0)
    }

    fn age(self, born_tick: u64) -> Option<f32> {
        let ticks = self.tick.checked_sub(born_tick)?;
        // A newly received cue can start immediately. Hold its first frame
        // until interpolated time reaches its birth tick.
        Some((ticks as f32 - self.lag_ticks).max(0.0) * self.fixed_dt)
    }

    pub(super) fn seconds(self) -> f64 {
        (self.tick as f64 - f64::from(self.lag_ticks)).max(0.0) * f64::from(self.fixed_dt)
    }

    pub(super) fn sample_age(self, snapshot_age: f32) -> Option<f32> {
        (snapshot_age.is_finite() && snapshot_age >= 0.0)
            .then(|| (snapshot_age - self.lag_ticks * self.fixed_dt).max(0.0))
    }

    fn is_valid(self) -> bool {
        self.fixed_dt.is_finite() && self.fixed_dt > 0.0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct NativeCamera {
    pub center: Vec2,
    pub pixels_per_unit: f32,
}

impl NativeCamera {
    pub fn fit(bounds: Aabb, width: usize, height: usize) -> Self {
        Self {
            center: (bounds.min + bounds.max) * 0.5,
            pixels_per_unit: ((width as f32 / (bounds.max.x - bounds.min.x).max(1.0))
                .min(height as f32 / (bounds.max.y - bounds.min.y).max(1.0)) * 0.9)
                .clamp(0.001, 1000.0),
        }
    }

    pub(crate) fn stage_start(
        map: Aabb, (width, height): (usize, usize),
        limits: Option<(f32, f32)>, motion: Option<NativeCameraMotion>,
    ) -> Self {
        let mut camera = Self::fit(map, width, height);
        if let Some(source) = motion {
            if let Some([x, y]) = source.initial_center.filter(|[x, y]| x.is_finite() && y.is_finite()) {
                camera.center = Vec2::new(x, y);
            }
            if let Some(half_height) = source.initial_half_height.filter(|&value| value > 0 && height > 0) {
                camera.pixels_per_unit = height as f32 / (2.0 * half_height as f32);
            }
        }
        camera.constrain_source_zoom(limits, height);
        camera.constrain_stage_pan(map, width, height, motion);
        camera
    }

    pub fn screen_to_world(self, x: f32, y: f32, width: usize, height: usize) -> Vec2 {
        self.center + Vec2::new(x - width as f32 * 0.5, height as f32 * 0.5 - y)
            * (1.0 / self.pixels_per_unit)
    }

    /// Convert the source's orthographic half-height limits into native
    /// pixels per world unit using the current viewport height.
    pub fn constrain_source_zoom(
        &mut self, limits: Option<(f32, f32)>, height: usize,
    ) -> bool {
        let Some((min, max)) = limits else { return false };
        if !min.is_finite() || !max.is_finite() ||
            min <= 0.0 || max < min || height == 0 { return false; }
        let low = height as f32 / (2.0 * max);
        let high = height as f32 / (2.0 * min);
        if !low.is_finite() || !high.is_finite() || low <= 0.0 {
            return false;
        }
        let previous = self.pixels_per_unit;
        self.pixels_per_unit = previous.clamp(low, high);
        self.pixels_per_unit != previous
    }

    pub fn zoom_at(
        &mut self, factor: f32, x: f32, y: f32, width: usize, height: usize,
        authored: Option<(f32, f32)>,
    ) -> bool {
        if !factor.is_finite() || factor <= 0.0 { return false; }
        let before = self.screen_to_world(x, y, width, height);
        self.pixels_per_unit = (self.pixels_per_unit * factor).clamp(0.001, 1000.0);
        let constrained = self.constrain_source_zoom(authored, height);
        self.center += before - self.screen_to_world(x, y, width, height);
        constrained
    }

    pub(crate) fn resize_orthographic_view(&mut self, old_height: usize, new_height: usize) {
        if old_height > 0 && new_height > 0 {
            self.pixels_per_unit *= new_height as f32 / old_height as f32;
        }
    }

    pub(crate) fn keyboard_zoom(
        &mut self, direction: f32, elapsed: f32, height: usize, limits: Option<(f32, f32)>,
    ) -> bool {
        // Preserve the LAN keyboard rate at its original 30 FPS while
        // allowing either client to render or pause at a different cadence.
        let next = self.pixels_per_unit * 1.035_f32.powf(direction * 30.0 * elapsed);
        self.pixels_per_unit = if limits.is_some() { next } else { next.clamp(0.001, 1000.0) };
        self.constrain_source_zoom(limits, height)
    }

    pub(crate) fn pan_distance(
        self, elapsed: f32, motion: Option<NativeCameraMotion>, mouse_edge: bool,
    ) -> f32 {
        let world_units_per_second = motion.map_or_else(|| 500.0 / self.pixels_per_unit, |source| {
            // Unity repeats the keyboard action every .02 seconds and
            // adds ScrollSpeed * 20 per second for mouse-edge scrolling.
            let rate = if mouse_edge { 20.0 } else { 50.0 };
            source.scroll_step as f32 * rate
        });
        elapsed * world_units_per_second
    }

    pub(crate) fn edge_pan(
        self, (x, y): (f32, f32), (width, height): (usize, usize), elapsed: f32,
        motion: Option<NativeCameraMotion>,
    ) -> Vec2 {
        let [horizontal, vertical] = motion.and_then(|source| source.mouse_edge_distance)
            .filter(|edges| edges.iter().all(|edge| edge.is_finite()))
            .map_or([18.0, 18.0], |edges| edges.map(|edge| edge.abs() * self.pixels_per_unit));
        let width = width as f32;
        let height = height as f32;
        let step = self.pan_distance(elapsed, motion, true);
        let dx = if horizontal == 0.0 { 0.0 }
            else if x < horizontal { -step }
            else if x >= width - horizontal { step }
            else { 0.0 };
        // Unity's screen-space Y increases from the bottom edge.
        let dy = if vertical == 0.0 { 0.0 }
            else if y > height - vertical { -step }
            else if y <= vertical { step }
            else { 0.0 };
        Vec2::new(dx, dy)
    }

    pub(crate) fn wheel_pan(
        self, wheel: (f32, f32), shift: bool, control: bool, motion: Option<NativeCameraMotion>,
    ) -> Vec2 {
        let step = motion.map_or_else(|| 120.0 / self.pixels_per_unit, |source| source.scroll_step as f32);
        let horizontal = wheel.0.clamp(-10.0, 10.0);
        let vertical = wheel.1.clamp(-10.0, 10.0);
        if shift {
            Vec2::new(horizontal - vertical, 0.0) * step
        } else {
            Vec2::new(horizontal, if control { vertical } else { 0.0 }) * step
        }
    }

    pub(crate) fn wheel_zoom(
        &mut self, vertical: f32, (x, y): (f32, f32), (width, height): (usize, usize),
        limits: Option<(f32, f32)>, motion: Option<NativeCameraMotion>,
    ) -> bool {
        let ticks = vertical.clamp(-10.0, 10.0);
        if let Some(source) = motion {
            if height == 0 || source.zoom_step == 0 { return false; }
            // Orthographic zoom changes the world half-height by the
            // authored amount and preserves the view center.
            let half_pixels = height as f32 * 0.5;
            let desired = half_pixels / self.pixels_per_unit - ticks * source.zoom_step as f32;
            let (min, max) = limits.unwrap_or((half_pixels / 1000.0, half_pixels / 0.001));
            let next = desired.clamp(min, max);
            self.pixels_per_unit = half_pixels / next;
            desired != next
        } else {
            self.zoom_at(1.15_f32.powf(ticks), x, y, width, height, limits)
        }
    }

    pub(crate) fn constrain_stage_pan(
        &mut self, map: Aabb, width: usize, height: usize, motion: Option<NativeCameraMotion>,
    ) -> bool {
        !motion.is_some_and(|source| source.unlocked) && self.constrain_to_map(map, width, height)
    }

    /// Source LevelInputManager.MaintainScrollBoundary uses the map extent
    /// minus the camera's orthographic half-width and half-height. If the
    /// viewport is wider than the map, center that axis instead of asking
    /// f32::clamp to use reversed bounds. This is presentation-only.
    pub fn constrain_to_map(
        &mut self, map: Aabb, width: usize, height: usize,
    ) -> bool {
        if !self.center.is_finite() || !self.pixels_per_unit.is_finite() ||
            self.pixels_per_unit <= 0.0 { return false; }
        let half_width = width as f32 * 0.5 / self.pixels_per_unit;
        let half_height = height as f32 * 0.5 / self.pixels_per_unit;
        let constrain = |value: f32, low: f32, high: f32, half: f32| {
            let min = low + half;
            let max = high - half;
            if min > max { (low + high) * 0.5 }
            else { value.clamp(min, max) }
        };
        let before = self.center;
        self.center.x = constrain(before.x, map.min.x, map.max.x, half_width);
        self.center.y = constrain(before.y, map.min.y, map.max.y, half_height);
        self.center != before
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct NativeRenderCounts {
    pub ships: usize,
    pub terrain_sprite_draws: usize,
    /// Exact Beacon alert hull checks after the render-only spatial broadphase.
    pub beacon_alert_hull_tests: usize,
    pub beacon_alert_grid_candidates: usize,
    pub beacon_alert_grid_cells_indexed: usize,
    pub beacon_alert_grid_buckets_reused: usize,
    /// Actual backdrop pixels emitted by the native client, not an estimate.
    pub map_background_pixels: usize,
    /// Fast framebuffer copies used instead of per-pixel RGBA sampling.
    pub map_background_cached_pixels: usize,
    pub map_background_art_loaded: usize,
    /// Original Uranus Ring Sparkle, one drawn rotated child layer.
    pub map_ring_layer_draws: usize,
    /// Source PNG sprites rendered instead of the fallback hull outline.
    pub ship_sprite_draws: usize,
    /// Real source Carrier deck overlays matched to a custom squad color.
    pub carrier_deck_overlay_draws: usize,
    /// Original wind-up / active Barge charge clip overlays, drawn on
    /// physically charged hulls only, never on an inferred UI timer.
    pub barge_charge_effect_draws: usize,
    pub rocket_flare_draws: usize,
    pub weapon_charge_sprite_draws: usize,
    pub weapon_mount_sprite_draws: usize,
    pub weapon_targeting_marker_draws: usize,
    pub ship_health_bar_draws: usize,
    /// Original Queen.prefab crown/eye sprites rendered from the real hull.
    pub queen_part_sprite_draws: usize,
    /// Frames from original Carpenter, Factory and WarpGate clips.
    pub ship_animated_sprite_draws: usize,
    pub ship_animation_clips_loaded: usize,
    /// Actual rendered source-color fleet sprites, not plain faction outlines.
    pub custom_ship_color_draws: usize,
    /// One-time source sprite recolor variants built this frame.
    pub ship_color_cache_misses: usize,
    pub ship_color_cache_variants: usize,
    /// Number of visible sprite-pixel candidates inspected by the software
    /// rasterizer, including ships, shots, debris and special effects.
    pub sprite_raster_candidate_pixels: u64,
    /// Sprite draws using the zero-rotation sampler that resolves source rows once.
    pub sprite_axis_aligned_fast_draws: u64,
    /// Actual fully opaque samples that skipped destination blending.
    pub sprite_raster_opaque_pixels: u64,
    /// Actual translucent samples that required destination blending.
    pub sprite_raster_blended_pixels: u64,
    pub ship_fallback_hulls: usize,
    /// Source CombatEvent::ShipDied events admitted this frame.
    pub ship_deaths_observed: usize,
    /// Rendered short explosion flashes and five-second ship remains.
    pub ship_explosion_visual_draws: usize,
    pub ship_remains_draws: usize,
    /// Original imported source ship-remains frames, excluding fallback art.
    pub ship_remains_source_frame_draws: usize,
    /// Source QueenExplosionAnimation has four real 4s sprite layers.
    pub queen_explosion_layer_draws: usize,
    /// Original 1.4s Beehive Shrinking clip and delayed final blast.
    pub beehive_shrinking_frame_draws: usize,
    pub beehive_final_blast_draws: usize,
    pub ship_remains_art_classes_loaded: usize,
    pub ship_remains_color_cache_variants: usize,
    /// Oldest effects evicted to keep large battles bounded.
    pub ship_death_visuals_dropped: usize,
    /// Source CombatEvent::Hit feedback from real physical damage, presentation only.
    pub combat_impacts_observed: usize,
    pub combat_impact_visual_draws: usize,
    pub combat_impact_visuals_dropped: usize,
    /// Source Heal.HealShips visual pulses and the active 2.5s crosses.
    pub healing_crosses_observed: usize,
    pub healing_crosses_drawn: usize,
    pub healing_crosses_dropped: usize,
    /// Loaded source-art types, not the number of active ship entities.
    pub ship_art_types_loaded: usize,
    pub asteroid_sprite_draws: usize,
    pub cracked_asteroid_sprite_draws: usize,
    pub mining_asteroid_sprite_draws: usize,
    pub asteroid_piece_sprite_draws: usize,
    pub asteroid_fallback_hulls: usize,
    pub asteroid_art_types_loaded: usize,
    pub cracked_asteroid_art_types_loaded: usize,
    pub mining_asteroid_art_types_loaded: usize,
    pub asteroid_plumes_observed: usize,
    pub asteroid_plume_draws: usize,
    pub asteroid_plumes_dropped: usize,
    pub projectile_sprite_draws: usize,
    pub tinted_beam_draws: usize,
    /// Real Rocket / Fire Barge explosion sprite draws (a subset of projectiles).
    pub projectile_explosion_sprite_draws: usize,
    pub projectile_fallback_hulls: usize,
    pub projectile_art_types_loaded: usize,
    pub obstacles: usize,
    pub culled_ships: usize,
    pub culled_obstacles: usize,
    pub projectiles: usize,
    pub pieces: usize,
    pub culled_projectiles: usize,
    pub culled_pieces: usize,
    pub range_queries: usize,
    /// Enemy ships excluded by the simulator's existing weapon-range
    /// contact cache, without inspecting their hulls in the renderer.
    pub range_candidates_culled: usize,
    pub range_contacts: usize,
    pub aim_points: usize,
    pub automatic_targets: usize,
    pub missing_aim_data: usize,
    pub range_overlaps: usize,
    pub obstructed_ranges: usize,
    pub missing_range_data: usize,
    pub minimap_ship_markers: usize,
    pub minimap_visible_enemy_markers: usize,
    pub minimap_terrain_markers: usize,
    pub minimap_briefing_mining_markers: usize,
    pub minimap_extraction_exit_markers: usize,
    pub numbered_squad_rows: usize,
    pub pluto_tutorial_control_highlights: usize,
    pub special_ready_ships: usize,
    /// Real game/policy Striker loaded indicators drawn for visible hulls.
    pub striker_bomb_indicators: usize,
    pub striker_carried_bomb_draws: usize,
    pub scout_beacon_charge_bars: usize,
    pub campaign_mining_progress_bars: usize,
    pub tactical_buttons_drawn: usize,
    pub selected_command_rows: usize,
    pub command_target_markers: usize,
    pub destination_markers: usize,
    pub point_fire_markers: usize,
    pub scout_alarm_markers: usize,
    /// Presentation-only pixel coverage; headless physics does no work.
    pub fog_sources: usize,
    pub fog_fading_sources: usize,
    pub fog_occluded_pixels: usize,
    /// Pixels using source SpriteRenderer fog art, not estimated coverage.
    pub fog_source_texture_pixels: usize,
    /// One non-stencil, fully exposed viewport this frame.
    pub fog_full_viewport_skips: usize,
    /// One direct dark fill with no player sight sources remaining.
    pub fog_empty_viewport_fills: usize,
}

pub struct NativeSoftwareRenderer {
    width: usize,
    height: usize,
    pixels: Vec<u32>,
    /// Cosmetic source Map.SpriteRenderer; never included in game physics.
    map_background: Option<NativeMapBackdrop>,
    /// One render-only cached planet surface. Do not allocate it until a
    /// camera and ring phase repeat; a continuously panning view never
    /// pays an extra copy of its newly sampled backdrop.
    cached_map_background: Vec<u32>,
    cached_map_key: Option<(NativeMapBackdrop, usize, usize, u32, u32, u32, u16)>,
    last_drawn_map_key: Option<(NativeMapBackdrop, usize, usize, u32, u32, u32, u16)>,
    /// Allocated only for fog-enabled graphical Levels and reused by frame.
    fog_coverage: Vec<u8>,
    /// Original FreePlay's ToggleFogOfWar. Never available in a campaign
    /// or on a remote client whose World projection is visibility-limited.
    /// This flag changes rendering and picking only; no physical rules.
    fog_override_off: bool,
    /// Campaign LevelOptions.HasSquadActionBox controls the clickable
    /// tactical panel; keyboard bindings remain available independently.
    squad_action_box_enabled: bool,
    /// Unity turns Pluto's panel on during its opening mission and leaves
    /// it on for that mission's remaining dialogue and combat. Scope the
    /// runtime unlock to one world episode so a restart gets the authored
    /// initial setting again.
    squad_action_box_unlock: Option<(WorldId, u64)>,
    /// UI lifecycle only: Unity FogOfWarVision remains after a ship death,
    /// shrinking its mask by 0.8 every 0.1 simulation seconds.
    fog_sight_frame: Option<FogVisibilityFrame>,
    fog_sight: FogSight,
    fog_visibility: RefCell<Option<(FogVisibilityFrame, FogVisibility)>>,
    fog_visibility_measurements: Cell<FogVisibilityMeasurements>,
    /// Original Codex discoveries are presentation-only until a career
    /// receipt explicitly owns them. Never share one commander's sightings
    /// with another player or another world.
    codex_owner: Option<(WorldId, u64, i32)>,
    codex_seen: [bool; bees_sim::ship_assets::SHIP_TYPE_COUNT],
    codex_scan_tick: Option<u64>,
    pub camera: NativeCamera,
    /// Selection is scoped to a WorldId AND episode revision by the client.
    pub selected_ship: Option<i64>,
    pub selection: NativeSquadSelection,
    /// Presentation-only viewport; the canonical squad registry never
    /// gets a second mutable ownership or numbering table.
    squad_tab_offset: usize,
    // Reused only for large selections; small squads need no hash allocation.
    selected_squad_lookup: HashSet<bees_hivemind::session::SquadLifetime>,
    /// Cache exact source-mask recolors by (ship class, SavedSquad RGB).
    /// Shared physical templates and PPO workers never allocate here.
    custom_ship_art: HashMap<(u8, [u8; 3]), Arc<NativeSprite>>,
    /// Source Carrier deck HSV selection is constant for each squad RGB.
    /// Cache the bounded match instead of recomputing 13 HSV distances
    /// for every Carrier in every rendered frame of a large battle.
    carrier_deck_match_cache: HashMap<[u8; 3], Option<usize>>,
    /// A render-tick cache for local Beacon warning sprites. Candidate hulls
    /// come from source primary bounds; final alerts still use exact hulls.
    beacon_alert_frame: Option<(WorldId, u64, u64, usize, Option<i32>)>,
    beacon_alert_workspace: BeaconAlertWorkspace,
    /// Recolor variants of source clips, owned only by the visible UI.
    animated_ship_art: HashMap<(u8, u8, usize, [u8; 3]), Arc<NativeSprite>>,
    /// Frames and recolor of actual 20-frame source ShipRemains, never
    /// retained by the physical world or headless learner.
    colored_ship_remains: HashMap<(u8, usize, [u8; 3]), Arc<NativeSprite>>,
    sprite_raster_candidate_pixels: u64,
    sprite_axis_aligned_fast_draws: u64,
    sprite_raster_opaque_pixels: u64,
    sprite_raster_blended_pixels: u64,
    pub selection_box: Option<Aabb>,
    /// Optional inspection only. Disabled means no range or linecast work.
    pub show_weapon_ranges: bool,
    /// Presentation-only tactical overview, never used by headless worlds.
    pub show_minimap: bool,
    pub minimap_toggle_hovered: bool,
    pub opening_hud_locked: bool,
    pub(crate) spectator_mode: bool,
    pub(crate) show_campaign_tooltips: bool,
    pub(crate) pluto_control_tip_focus: Option<super::campaign_dialogue::PlutoControlTipFocus>,
    pub hide_terminal_banner: bool,
    pub pluto_finale_reveal: bool,
    /// Only affects the window; training runs keep the same headless world.
    pub show_shooting_menu: bool,
    pub focused_shooting_strategy: u8,
    pub active_tactical_action: Option<super::HudAction>,
    pub locked_selection_all: bool,
    pub chasing_selection_all: bool,
    pub matched_speed_selection_all: bool,
    pub ceasefire_selection_all: bool,
    pub attack_on_sight_selection_all: bool,
    pub hovered_tactical_action: Option<super::HudAction>,
    debris_frame: Option<(WorldId, u64, u64)>,
    obstacle_debris: Vec<ObstacleDebris>,
    /// Optional source-identified death presentation, bounded independently
    /// of the underlying CombatWorld's entity and training lifetimes.
    death_owner: Option<(WorldId, u64)>,
    /// Source-event admission counters accumulated during unrendered
    /// simulation ticks and transferred to the next visible frame.
    pending_visual_event_counts: NativeRenderCounts,
    /// A graphical frame can redraw the same fixed tick many times and
    /// the live per-tick observer may already have consumed it. Never
    /// rescan an authoritative combat event buffer twice.
    last_visual_event_batch: Option<(WorldId, u64, u64)>,
    death_effects: Vec<ShipDeathVisual>,
    impact_effects: Vec<CombatImpactVisual>,
    asteroid_plumes: Vec<AsteroidPlumeVisual>,
    healing_crosses: Vec<HealingCrossVisual>,
    /// Cosmetic first-seen ticks belong to the displayed world and
    /// episode. No world model state or RNG changes when sprites animate.
    projectile_art_owner: Option<(WorldId, u64)>,
    projectile_art_ticks: HashMap<i64, (u64, u64)>,
    tinted_beam_frames: HashMap<(usize, [u8; 3]), Arc<NativeSprite>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FogVisibilityFrame {
    context: (WorldId, u64, Option<i32>),
    tick: u64,
}

impl FogVisibilityFrame {
    fn for_view(view: &NativeRenderWorldView<'_>) -> Self {
        Self {
            context: (view.world_id, view.episode_revision, view.player_authority.player_viewer_side()),
            tick: view.tick,
        }
    }
}

#[derive(Clone, Copy, Default, serde::Serialize)]
struct FogVisibilityMeasurements {
    sight_updates: u64,
    fading_source_updates: u64,
    views_built: u64,
    indexed_sources: u64,
    queries: u64,
    grid_queries: u64,
    candidate_checks: u64,
    build_wall_seconds: f64,
}

/// The source ShipRemains is visible for five simulated seconds. This
/// read-only snapshot is captured only from an authenticated ShipDied event,
/// never from absence in a rendered roster (fog or extraction also hides ships).
#[derive(Clone, Copy)]
struct ShipDeathVisual {
    ship_id: i64,
    born_tick: u64,
    ship_type: u8,
    position: Vec2,
    rotation_degrees: f32,
    radius: f32,
    side: i32,
    color_rgb: Option<[u8; 3]>,
}

/// Ordinary projectiles create a splash at their own position. A
/// persistent beam or area explosion uses the individual target marker.
pub(crate) fn projectile_splash(
    combat: &CombatWorld, projectile_id: i64,
) -> Option<(u8, Vec2)> {
    combat.recent_projectile_impact(projectile_id).filter(|(kind, point)|
        matches!(*kind, 1..=4 | 6 | 7 | 9..=11) && point.is_finite())
}

/// No additional damage or physics: an ephemeral rendering of an actual hit.
#[derive(Clone, Copy)]
struct CombatImpactVisual {
    born_tick: u64,
    projectile_id: i64,
    target_id: i64,
    position: Vec2,
    fatal: bool,
    projectile_type: Option<u8>,
    target_local_offset: Option<Vec2>,
}

/// Unity starts this cosmetic clip after the collision death timer, while
/// the physical asteroid remains authoritative through its delayed kill.
#[derive(Clone, Copy)]
struct AsteroidPlumeVisual {
    asteroid_id: i64,
    born_tick: u64,
    position: Vec2,
    clip: u8,
    delay_seconds: f32,
}

/// Pure rendering of the source Beehive.SpawnHealingCross callback. The
/// physical Heal timer decides when one exists; the renderer owns only
/// its 2.5-second lifetime and upward movement.
#[derive(Clone, Copy)]
struct HealingCrossVisual {
    beehive_id: i64,
    source_ship_id: i64,
    born_tick: u64,
    origin: Vec2,
}

struct ObstacleDebris {
    born: u64,
    position: Vec2,
    velocity: Vec2,
    rotation: f32,
    spin: f32,
    lifetime: f32,
    damping: f32,
    scale: f32,
    sprite: usize,
}

#[inline]
fn next_source_random_float(random: &mut DotNetRandom) -> f32 {
    random.next_double() as f32
}

struct NativeSprite {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    /// Alpha-only visible rectangle in source pixel coordinates.
    /// Computed once on load; ship and projectile rasterization never
    /// rescans transparent padding on every rendered frame.
    painted_bounds: Option<(usize, usize, usize, usize)>,
}

impl NativeSprite {
    fn new(width: usize, height: usize, pixels: Vec<u8>) -> Self {
        let mut left = width;
        let mut top = height;
        let mut right = 0;
        let mut bottom = 0;
        for (i, color) in pixels.chunks_exact(4).enumerate() {
            if color[3] == 0 { continue; }
            let x = i % width;
            let y = i / width;
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
        let painted_bounds = (left < right && top < bottom)
            .then_some((left, top, right, bottom));
        Self { width, height, pixels, painted_bounds }
    }

    fn with_tint(&self, rgb: [u8; 3]) -> Self {
        let mut pixels = self.pixels.clone();
        for pixel in pixels.chunks_exact_mut(4) {
            for (component, tint) in pixel[..3].iter_mut().zip(rgb) {
                *component = ((u16::from(*component) * u16::from(tint) + 127) / 255) as u8;
            }
        }
        Self { width: self.width, height: self.height, pixels, painted_bounds: self.painted_bounds }
    }
}

struct SpriteAtlas {
    pixels_per_unit: f32,
    sprites: Vec<NativeSprite>,
}

impl SpriteAtlas {
    fn decode(data: &[u8]) -> Self {
        assert_eq!(&data[..4], b"BDS2");
        let read_u16 = |bytes: &[u8]| usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
        let pixels_per_unit = read_u16(&data[4..]) as f32;
        let count = read_u16(&data[6..]);
        let mut rest = &data[8..];
        let sprites = (0..count).map(|_| {
            let width = read_u16(rest);
            let height = read_u16(&rest[2..]);
            rest = &rest[4..];
            let size = width * height * 4;
            let mut pixels = Vec::with_capacity(size);
            while pixels.len() < size {
                let length = read_u16(rest);
                assert!(length > 0 && pixels.len() + length * 4 <= size);
                for _ in 0..length { pixels.extend_from_slice(&rest[2..6]); }
                rest = &rest[6..];
            }
            NativeSprite::new(width, height, pixels)
        }).collect();
        assert!(rest.is_empty() && count > 0 && pixels_per_unit > 0.0);
        Self { pixels_per_unit, sprites }
    }
}

/// Decoder for bounded operator-generated sprite atlases. The original
/// PNGs are converted once, never decoded by a physics or PPO worker.
fn source_art_u16(bytes: &[u8], at: &mut usize) -> Option<usize> {
    let end = (*at).checked_add(2)?;
    let raw = bytes.get(*at..end)?;
    *at = end;
    Some(usize::from(u16::from_le_bytes([raw[0], raw[1]])))
}

fn source_art_sprite(
    bytes: &[u8], at: &mut usize, width: usize, height: usize,
) -> io::Result<NativeSprite> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData,
        "invalid native source sprite data");
    let expected = width.checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(invalid)?;
    let mut pixels = Vec::with_capacity(expected);
    while pixels.len() < expected {
        let end = (*at).checked_add(6).ok_or_else(invalid)?;
        let run = bytes.get(*at..end).ok_or_else(invalid)?;
        *at = end;
        let length = usize::from(u16::from_le_bytes([run[0], run[1]]));
        let to_write = length.checked_mul(4).ok_or_else(invalid)?;
        if length == 0 || pixels.len() + to_write > expected {
            return Err(invalid());
        }
        for _ in 0..length { pixels.extend_from_slice(&run[2..6]); }
    }
    Ok(NativeSprite::new(width, height, pixels))
}

#[cfg(feature = "client")]
pub(super) struct RemoteShipArt {
    pub ship_type: u8,
    pub pose: Pose,
    pub color_rgb: Option<[u8; 3]>,
    pub animation: Option<(u8, f32)>,
    pub barge_charge: Option<(u8, f32)>,
    pub beacon_alert: bool,
    pub rocket_flares: Option<(u8, f32)>,
    pub weapon_charge: Option<f32>,
    pub mounts: Option<WeaponMountPoses>,
    pub seconds: f32,
    pub striker_loaded: bool,
    pub aiming_eyes: u8,
}

#[cfg(feature = "client")]
pub(super) struct RemoteShipArtDraws {
    pub hull: bool,
    pub animated_hull: bool,
    pub carrier_deck: bool,
    pub barge_charge: usize,
    pub queen_parts: usize,
    pub rocket_flares: usize,
    pub weapon_charge: bool,
    pub weapon_mounts: usize,
    pub striker_carried_bomb: bool,
}

const SOURCE_SHIP_TYPES: usize = 24;
// Health Bar.prefab instance overrides in ShipTypes order. Each bar's
// left pivot is at -width / 2, and the source texture is a solid white unit square.
const SHIP_HEALTH_BARS: [[f32; 3]; 23] = [
    // Width, local y, height
    [18.0, -8.0, 0.5],    // Barge
    [2.0, -1.5, 0.25],    // Beacon
    [32.0, -18.0, 0.5],   // Beehive
    [12.0, -6.5, 0.5],    // Bumblebee
    [11.0, -9.0, 0.5],    // Carpenter Bee
    [12.0, -9.0, 0.5],    // Carrier
    [8.0, -6.5, 0.5],     // Cruiser
    [8.0, -6.0, 0.5],     // Dreadnought
    [4.0, -2.75, 0.5],    // Drone
    [11.0, -11.0, 0.5],   // Factory
    [18.0, -8.0, 0.5],    // Fire Barge
    [14.0, -10.0, 0.5],   // Flagship
    [6.0, -5.0, 0.5],     // Frigate
    [6.0, -5.5, 0.5],     // Gunship
    [4.0, -3.0, 0.5],     // Honeybee
    [4.0, -3.0, 0.5],     // Hornet
    [8.0, -5.0, 0.5],     // Leafcutter
    [80.0, -68.0, 1.0],   // Queen
    [5.0, -3.0, 0.5],     // Scout
    [4.0, -3.0, 0.5],     // Striker
    [24.0, -13.0, 0.5],   // Warp Gate
    [6.0, -4.0, 0.5],     // Wasp
    [4.0, -2.5, 0.5],     // Yellow Jacket
];

const SOURCE_SHIP_ANIMATION_VARIANTS: usize = 8;
const WEAPON_MOUNT_ANIMATION_VARIANT: usize = 7;
const WEAPON_CHARGE_ANIMATION_VARIANT: usize = 6;
const SOURCE_PROJECTILE_TYPES: usize = 16;
const SOURCE_ASTEROID_PREFABS: usize = 29; // zero is unused

struct SourceShipArt {
    pixels_per_unit: f32,
    sprite: NativeSprite,
    /// Exact ConfigData.ChangeableShipColors selection, prepared by the
    /// offline converter. No source-color comparisons occur per game frame.
    recolor_mask: Option<Vec<u8>>,
}

impl SourceShipArt {
    fn recolored(&self, color: [u8; 3]) -> NativeSprite {
        let mut pixels = self.sprite.pixels.clone();
        if let Some(mask) = &self.recolor_mask {
            for (rgba, &colored) in pixels.chunks_exact_mut(4).zip(mask) {
                if colored != 0 {
                    rgba[..3].copy_from_slice(&color);
                }
            }
        }
        NativeSprite::new(self.sprite.width, self.sprite.height, pixels)
    }
}

/// One byte per pixel, RLE compressed: 1 means source artwork may
/// substitute SavedSquad.Color while preserving each pixel's alpha.
fn source_art_color_mask(bytes: &[u8], at: &mut usize, count: usize)
    -> io::Result<Option<Vec<u8>>>
{
    let invalid = || io::Error::new(io::ErrorKind::InvalidData,
        "invalid native source squad color mask");
    let mut mask = Vec::with_capacity(count);
    let mut has_color = false;
    while mask.len() < count {
        let end = (*at).checked_add(3).ok_or_else(invalid)?;
        let run = bytes.get(*at..end).ok_or_else(invalid)?;
        *at = end;
        let length = usize::from(u16::from_le_bytes([run[0], run[1]]));
        if length == 0 || length > count - mask.len() || run[2] > 1 {
            return Err(invalid());
        }
        has_color |= run[2] != 0;
        mask.resize(mask.len() + length, run[2]);
    }
    Ok(has_color.then_some(mask))
}

/// The conversion format is deliberately small and independently validated.
/// A malformed or absent optional artwork file can never change combat or
/// prevent the tactical client from rendering its physical hull fallback.
struct SourceShipAtlas {
    sprites: [Option<SourceShipArt>; SOURCE_SHIP_TYPES],
    loaded: usize,
}

#[derive(serde::Deserialize)]
struct SourceTerrainLayer {
    sprite_guid: String,
    position: [f32; 3],
    rotation: [f32; 4],
    scale: [f32; 3],
    sorting_layer_id: i64,
    sorting_order: i32,
    sibling_index: usize,
    flip_x: bool,
    flip_y: bool,
    draw_mode: u8,
    color: [f32; 4],
}

fn source_terrain_layers() -> Option<&'static Vec<(usize, SourceTerrainLayer)>> {
    static LAYERS: OnceLock<Option<Vec<(usize, SourceTerrainLayer)>>> = OnceLock::new();
    LAYERS.get_or_init(|| {
        let catalog: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../assets/unity-freeplay-environment.json")).ok()?;
        let forest = catalog.get("layouts")?.get("Forest")?.as_array()?;
        let children = forest.iter().find(|item| item.get("visual_prefab_guid").and_then(|value| value.as_str()) ==
            Some("ae1039ce8a41d7444af952a5f2b8d702"))?.get("visual_children")?.clone();
        let mut layers: Vec<SourceTerrainLayer> = serde_json::from_value(children).ok()?;
        if layers.len() != 26 || layers.iter().any(|layer|
            layer.scale != [1.0, 1.0, 0.0] || layer.color != [1.0; 4] ||
            layer.flip_x || layer.flip_y || layer.draw_mode != 0 ||
            layer.rotation[0] != 0.0 || layer.rotation[1] != 0.0 ||
            layer.position.iter().chain(layer.rotation.iter()).any(|v| !v.is_finite())
        ) { return None; }
        let mut guids: Vec<String> = layers.iter().map(|layer| layer.sprite_guid.clone()).collect();
        guids.sort_unstable();
        guids.dedup();
        if guids.len() != 21 { return None; }
        // Default sorting layer precedes the authored obstacle layer.
        layers.sort_by_key(|layer| (layer.sorting_layer_id != 0, layer.sorting_order, layer.sibling_index));
        layers.into_iter().map(|layer| {
            let index = guids.binary_search(&layer.sprite_guid).ok()?;
            Some((index, layer))
        }).collect()
    }).as_ref()
}

fn source_terrain_art() -> Option<&'static SourceShipAtlas> {
    static ATLAS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art("terrain-sprites.rgba", SourceShipAtlas::decode)).as_ref()
}

impl SourceShipAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid native ship sprite atlas");
        let source_color_masks = match bytes.get(..4) {
            Some(magic) if magic == b"BSS2" => true,
            Some(magic) if magic == b"BSS1" => false, // earlier non-recolorable atlas
            _ => return Err(invalid()),
        };
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count > SOURCE_SHIP_TYPES { return Err(invalid()); }
        let mut sprites = std::array::from_fn(|_| None);
        for _ in 0..count {
            let ty = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            let ppu = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let width = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let height = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            if ty >= SOURCE_SHIP_TYPES || sprites[ty].is_some() ||
                ppu == 0 || width == 0 || height == 0 ||
                width > 2048 || height > 2048
            {
                return Err(invalid());
            }
            let sprite = source_art_sprite(bytes, &mut at, width, height)?;
            let recolor_mask = if source_color_masks {
                source_art_color_mask(bytes, &mut at, width * height)?
            } else { None };
            sprites[ty] = Some(SourceShipArt {
                pixels_per_unit: ppu as f32, sprite, recolor_mask,
            });
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { sprites, loaded: count })
    }
}

/// Carrier.SetColor: an authored 13-cell atlas, with deck sprites already
/// stretched to the base Carrier's world-space bounds by the offline importer.
/// The overlay's choice is derived from SavedSquad.Color; no extra fleet field
/// is persisted or mirrored into the remote wire projection.
struct SourceCarrierDeckAtlas {
    pixels_per_unit: f32,
    sprites: Vec<NativeSprite>,
}

impl SourceCarrierDeckAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid native Carrier deck atlas");
        if bytes.get(..4) != Some(&b"BCD1"[..]) { return Err(invalid()); }
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        let ppu = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        let width = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        let height = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count != 13 || ppu == 0 || width == 0 || height == 0 ||
            width > 512 || height > 512 {
            return Err(invalid());
        }
        let mut sprites = Vec::with_capacity(count);
        for _ in 0..count {
            sprites.push(source_art_sprite(bytes, &mut at, width, height)?);
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { pixels_per_unit: ppu as f32, sprites })
    }
}

fn source_carrier_decks() -> Option<&'static SourceCarrierDeckAtlas> {
    static ATLAS: OnceLock<Option<SourceCarrierDeckAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "carrier-decks.rgba", SourceCarrierDeckAtlas::decode,
    )).as_ref()
}

fn carrier_deck_hsv(rgb: [u8; 3]) -> (f32, f32, f32) {
    let [r, g, b] = rgb.map(|v| f32::from(v) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    if delta <= f32::EPSILON { return (0.0, 0.0, max); }
    let hue = if max == r { ((g - b) / delta).rem_euclid(6.0) }
        else if max == g { (b - r) / delta + 2.0 }
        else { (r - g) / delta + 4.0 };
    (hue / 6.0, if max == 0.0 { 0.0 } else { delta / max }, max)
}

/// Source CarrierDeckVariants.GetDeckIndex: bounded HSV neighborhoods,
/// nearest-source anchor, and *no overlay* for unmatched custom colors.
fn carrier_deck_index(rgb: [u8; 3]) -> Option<usize> {
    const ANCHORS: [[u8; 3]; 13] = [
        [195, 98, 107], [193, 111, 56], [220, 213, 74],
        [147, 204, 93], [68, 137, 108], [79, 180, 79],
        [98, 180, 197], [95, 108, 195], [155, 124, 171],
        [214, 135, 189], [152, 104, 104], [184, 196, 221],
        [105, 168, 63],
    ];
    let (h, s, v) = carrier_deck_hsv(rgb);
    let mut selected = None;
    let mut best = f32::MAX;
    for (index, anchor) in ANCHORS.into_iter().enumerate() {
        let (ah, asat, av) = carrier_deck_hsv(anchor);
        let ds = (s - asat).abs();
        let dv = (v - av).abs();
        let distance = if asat < 0.2 {
            if ds > 0.10 || dv > 0.12 { continue; }
            ds + dv
        } else {
            let dh = (h - ah).abs();
            let dh = dh.min(1.0 - dh);
            if dh > 0.035 || ds > 0.18 || dv > 0.18 { continue; }
            dh * 3.2 + ds * 0.15 + dv * 0.1
        };
        if distance < best {
            best = distance;
            selected = Some(index);
        }
    }
    selected
}

/// Optional original animated ship art. The offline importer preserves
/// source clip FPS, Unity pixels-per-unit and exact recolorable pixels.
/// Two variants per ship type permit the physically gated WarpGate opening
/// to switch to its original ready loop without changing game state.
struct SourceShipAnimationArt {
    frames_per_second: f32,
    frames: Vec<SourceShipArt>,
}

/// Common decoder for living ship clips and death remains. Keeping the
/// same pixels-per-unit and source recolor mask rules avoids drift between
/// ordinary and destroyed source sprites.
fn decode_ship_clip(
    bytes: &[u8], at: &mut usize, ppu: usize, fps: usize,
    frame_count: usize, total_pixels: &mut usize,
) -> io::Result<SourceShipAnimationArt> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData,
        "invalid native animated ship source frame");
    if ppu == 0 || !(1..=120).contains(&fps) ||
        !(1..=64).contains(&frame_count) {
        return Err(invalid());
    }
    let mut frames = Vec::with_capacity(frame_count);
    for _ in 0..frame_count {
        let width = source_art_u16(bytes, at).ok_or_else(invalid)?;
        let height = source_art_u16(bytes, at).ok_or_else(invalid)?;
        if !(1..=2048).contains(&width) || !(1..=2048).contains(&height) {
            return Err(invalid());
        }
        *total_pixels = total_pixels.checked_add(width * height)
            .ok_or_else(invalid)?;
        if *total_pixels > 16_777_216 { return Err(invalid()); }
        frames.push(SourceShipArt {
            pixels_per_unit: ppu as f32,
            sprite: source_art_sprite(bytes, at, width, height)?,
            recolor_mask: source_art_color_mask(bytes, at, width * height)?,
        });
    }
    Ok(SourceShipAnimationArt { frames_per_second: fps as f32, frames })
}

#[derive(Clone, Copy)]
struct RocketFlare {
    clip_ship: usize,
    variant: usize,
    x: f32,
    y: f32,
    angle: f32,
    foreground: bool,
}

const fn flare(clip_ship: usize, variant: usize, x: f32, y: f32) -> RocketFlare {
    RocketFlare { clip_ship, variant, x, y, angle: 0.0, foreground: false }
}

/// The original prefab lists center and side mounts separately. Right
/// mounts mirror the left transforms, including the Factory turn jets.
type RocketFlareLayout = (&'static [RocketFlare], &'static [RocketFlare], bool);

const NO_FLARES: RocketFlareLayout = (&[], &[], false);
const BARGE_FLARES: RocketFlareLayout =
    (&[], &[flare(0, 4, -5.55, -4.75), flare(0, 4, -2.45, -4.75)], false);
const ROCKET_FLARES: [RocketFlareLayout; 23] = [
    BARGE_FLARES, NO_FLARES, NO_FLARES, NO_FLARES, NO_FLARES,
    (&[], &[flare(5, 4, -4.95, -7.5)], false),
    (&[], &[flare(6, 4, -3.0, -4.75)], false),
    (&[], &[flare(7, 4, -3.25, -3.6), flare(7, 5, -0.945, -4.5)], false),
    (&[flare(8, 4, 0.0, -1.75)], &[], false),
    (&[flare(9, 4, 0.0, -8.65)], &[
        RocketFlare { angle: -90.0, ..flare(20, 5, -3.1, -4.8) },
    ], true),
    BARGE_FLARES,
    (&[flare(11, 4, 0.0, -8.0)], &[
        flare(5, 4, -7.05, -4.5), flare(5, 4, -4.95, -4.5), flare(5, 4, -5.2, 0.75),
    ], false),
    (&[flare(12, 5, 0.0, -2.6)], &[flare(12, 4, -2.0, -3.35)], false),
    (&[RocketFlare { foreground: true, ..flare(13, 4, 0.0, -3.5) }], &[], false),
    NO_FLARES, NO_FLARES, NO_FLARES, NO_FLARES,
    (&[RocketFlare { foreground: true, ..flare(18, 4, 0.0, -1.6) }], &[], false),
    (&[], &[RocketFlare { foreground: true, ..flare(19, 4, -1.25, -1.75) }], false),
    (&[], &[flare(20, 4, -11.5, -9.0), flare(20, 5, -5.55, -7.1)], false),
    NO_FLARES, NO_FLARES,
];

fn rocket_flare_layout(ship: u8) -> RocketFlareLayout {
    ROCKET_FLARES.get(usize::from(ship)).copied().unwrap_or(NO_FLARES)
}

pub(crate) fn has_rocket_flare_art(ship_type: u8) -> bool {
    let (center, sides, _) = rocket_flare_layout(ship_type);
    !(center.is_empty() && sides.is_empty())
}

pub(crate) type WeaponMountPoses = [Option<[f32; 3]>; 5];

struct WeaponMountLayout {
    weapon_type: u8,
    slots: usize,
    y: f32,
    scale: f32,
    foreground: bool,
    /// Gunship's single DualCannon mount has two sprite renderers.
    barrel_offset: Option<f32>,
}

fn weapon_mount_layout(ship_type: u8) -> Option<WeaponMountLayout> {
    let (weapon_type, slots, y, scale) = match ship_type {
        3 => (3, 1, 2.4, 1.0),    // Bumblebee Bowtie Turret
        6 => (1, 1, 0.48, 1.0),   // Cruiser Beam Cannon
        7 => (2, 1, 0.8, 1.0),    // Dreadnought Light Cannon
        8 => (3, 1, 0.4, 1.0),    // Drone Cannon
        11 => (3, 2, 0.4, 1.0),   // Flagship Huge Ship Cannons
        12 => (5, 2, 0.5, 1.0),   // Frigate Rocket Launchers
        13 => (6, 1, 0.5, 1.0),   // Gunship Dual Cannon
        15 => (7, 1, 0.15, 0.5),  // Hornet Eye
        21 => (7, 1, 0.45, 1.5),  // Wasp Eye
        _ => return None,
    };
    Some(WeaponMountLayout {
        weapon_type, slots, y, scale,
        foreground: ship_type != 13,
        barrel_offset: (ship_type == 13).then_some(1.1),
    })
}

/// Only the visible mount pose is projected to multiplayer clients.
pub(crate) fn weapon_mount_poses(world: &CombatWorld, ship_id: i64, ship_type: u8) -> Option<WeaponMountPoses> {
    let (slots, weapon_types) = if ship_type == 17 {
        (5, [7, 8, 8, 8, 8])
    } else {
        let layout = weapon_mount_layout(ship_type)?;
        (layout.slots, [layout.weapon_type; 5])
    };
    let poses: WeaponMountPoses = std::array::from_fn(|slot| {
        if slot >= slots { return None; }
        world.weapon_mount_pose(ship_id, slot, weapon_types[slot])
            .map(|pose| [pose.position.x, pose.position.y, pose.rotation_degrees])
    });
    poses.iter().any(Option::is_some).then_some(poses)
}

struct SourceShipAnimationAtlas {
    clips: [Option<SourceShipAnimationArt>; SOURCE_SHIP_TYPES * SOURCE_SHIP_ANIMATION_VARIANTS],
    loaded: usize,
}

impl SourceShipAnimationAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid native animated ship artwork");
        if bytes.get(..4) != Some(&b"BSA1"[..]) { return Err(invalid()); }
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count > SOURCE_SHIP_TYPES * SOURCE_SHIP_ANIMATION_VARIANTS { return Err(invalid()); }
        let mut clips = std::array::from_fn(|_| None);
        let mut pixels_total = 0usize;
        for _ in 0..count {
            let ty = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            let variant = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            let ppu = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let fps = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let frames = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            if ty >= SOURCE_SHIP_TYPES || variant >= SOURCE_SHIP_ANIMATION_VARIANTS || ppu == 0 ||
                !(1..=120).contains(&fps) || !(1..=64).contains(&frames) ||
                clips[ty * SOURCE_SHIP_ANIMATION_VARIANTS + variant].is_some() {
                return Err(invalid());
            }
            clips[ty * SOURCE_SHIP_ANIMATION_VARIANTS + variant] = Some(decode_ship_clip(
                bytes, &mut at, ppu, fps, frames, &mut pixels_total,
            )?);
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { clips, loaded: count })
    }
}

/// Lazy source ShipRemains atlas. Separate from living sprite animation
/// data so 20-frame wreck sheets consume no memory until actual combat
/// destruction is displayed; old Windows/Linux PCs keep small 1v1 loads.
struct SourceShipRemainsAtlas {
    clips: [Option<SourceShipAnimationArt>; SOURCE_SHIP_TYPES],
    loaded: usize,
}

impl SourceShipRemainsAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid source ship remains atlas");
        if bytes.get(..4) != Some(&b"BSR1"[..]) { return Err(invalid()); }
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count > SOURCE_SHIP_TYPES { return Err(invalid()); }
        let mut clips = std::array::from_fn(|_| None);
        let mut total_pixels = 0;
        for _ in 0..count {
            let kind = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            let ppu = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let fps = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let frames = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            if kind >= SOURCE_SHIP_TYPES || clips[kind].is_some() {
                return Err(invalid());
            }
            clips[kind] = Some(decode_ship_clip(
                bytes, &mut at, ppu, fps, frames, &mut total_pixels,
            )?);
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { clips, loaded: count })
    }
}

/// Real projectile sprites may have multiple source-authored animation
/// slices. The global tick only determines cosmetic animation phase;
/// projectile lifetime, hit geometry and root-shot identity stay in CombatWorld.
struct SourceProjectileArt {
    pixels_per_unit: f32,
    frames_per_second: f32,
    looped: bool,
    frames: Vec<NativeSprite>,
}

impl SourceProjectileArt {
    fn frame_index(&self, age_seconds: f32) -> usize {
        let elapsed = (age_seconds.max(0.0) * self.frames_per_second).floor() as usize;
        let count = self.frames.len();
        if self.looped { elapsed % count } else { elapsed.min(count - 1) }
    }

    fn frame(&self, age_seconds: f32) -> &NativeSprite {
        &self.frames[self.frame_index(age_seconds)]
    }
}

struct SourceProjectileAtlas {
    sprites: [Option<SourceProjectileArt>; SOURCE_PROJECTILE_TYPES],
    loaded: usize,
}

impl SourceProjectileAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_with_magic(bytes, b"BAS1", 28)
    }

    fn decode_asteroid_plumes(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_with_magic(bytes, true)
    }

    fn decode_with_magic(bytes: &[u8], asteroid_plumes: bool) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid native projectile sprite atlas");
        let legacy = match (asteroid_plumes, bytes.get(..4)) {
            (false, Some(signature)) if signature == b"BPS1" => true,
            (false, Some(signature)) if signature == b"BPS2" => false,
            (true, Some(signature)) if signature == b"BAP1" => false,
            _ => return Err(invalid()),
        };
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count > SOURCE_PROJECTILE_TYPES { return Err(invalid()); }
        let mut sprites = std::array::from_fn(|_| None);
        let mut all_pixels = 0usize;
        for _ in 0..count {
            let kind = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            let ppu = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let frame_count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let (fps, looped) = if legacy {
                let fps = match kind { 2 | 7 => 4, 8 => 24, 15 => 10, _ => 8 };
                (fps, !matches!(kind, 13..=15))
            } else {
                let fps = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
                let looped = match *bytes.get(at).ok_or_else(invalid)? {
                    0 => false, 1 => true, _ => return Err(invalid()),
                };
                at += 1;
                (fps, looped)
            };
            if !(1..=120).contains(&fps) || kind >= SOURCE_PROJECTILE_TYPES || sprites[kind].is_some() ||
                ppu == 0 || !(1..=64).contains(&frame_count) {
                return Err(invalid());
            }
            let mut frames = Vec::with_capacity(frame_count);
            for _ in 0..frame_count {
                let width = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
                let height = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
                if width == 0 || height == 0 || width > 2048 || height > 2048 {
                    return Err(invalid());
                }
                all_pixels = all_pixels.checked_add(width * height).ok_or_else(invalid)?;
                if all_pixels > 16_777_216 { return Err(invalid()); }
                frames.push(source_art_sprite(bytes, &mut at, width, height)?);
            }
            sprites[kind] = Some(SourceProjectileArt {
                pixels_per_unit: ppu as f32, frames_per_second: fps as f32, looped, frames,
            });
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { sprites, loaded: count })
    }
}

/// Load optional packed art once when the software renderer first needs
/// it. Packaged games need only the small .rgba outputs, not Pillow,
/// Unity, or the source PNGs.
fn source_art_path(filename: &str) -> Option<std::path::PathBuf> {
    let requested = std::env::var_os("BEES_NATIVE_ASSETS")
        .map(|dir| std::path::PathBuf::from(dir).join(filename));
    if let Some(requested) = requested {
        return requested.is_file().then_some(requested);
    }
    if let Some(root) = super::packaged_asset_root() {
        let path = root.join(filename);
        return path.is_file().then_some(path);
    }
    let mut candidates = vec![
        std::path::PathBuf::from("native/assets").join(filename),
        std::path::PathBuf::from("assets").join(filename),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("assets").join(filename));
        }
    }
    candidates.push(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets").join(filename));
    candidates.into_iter().find(|path| path.is_file())
}

fn load_source_art<T>(filename: &str, decoder: fn(&[u8]) -> io::Result<T>) -> Option<T> {
    let path = source_art_path(filename)?;
    match std::fs::read(&path).and_then(|bytes| decoder(&bytes)) {
        Ok(atlas) => Some(atlas),
        Err(error) => {
            eprintln!("Ignoring invalid native artwork at {}: {error}", path.display());
            None
        }
    }
}

fn source_map_fog_art() -> Option<&'static SourceShipAtlas> {
    // Cosmetic source FogOfWar SpriteRenderer atlas, with prefab's 56/255
    // RGB tint applied by the offline importer. Loading never touches
    // gameplay, training, or the native policy worker.
    static ATLAS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "map-fog.rgba", SourceShipAtlas::decode,
    )).as_ref()
}

/// Replace obscured pixels with the original tinted map fog texture.
/// NEVER blend against rendered ships: a partly transparent fog texel
/// must not reveal enemies withheld by the authoritative vision mask.
/// The only underlying color is the known inert, dark backdrop.
fn obscure_fog_pixels(
    pixels: &mut [u32], coverage: Option<&[u8]>,
    stride: usize, field_width: usize, field_height: usize,
    camera: NativeCamera, background: Option<NativeMapBackdrop>,
) -> (usize, usize) {
    const DARK: u32 = 0x080e19;
    let art = background.and_then(|kind| {
        let index = match kind {
            NativeMapBackdrop::Pluto => 0,
            NativeMapBackdrop::Neptune => 1,
            NativeMapBackdrop::Titania => 2,
            NativeMapBackdrop::Uranus => 3,
        };
        let half = if matches!(kind,
            NativeMapBackdrop::Pluto | NativeMapBackdrop::Titania) {
            256.0_f32
        } else { 512.0 };
        let sprite = &source_map_fog_art()?.sprites[index].as_ref()?.sprite;
        Some((sprite, half))
    });
    let inv_ppu = if camera.pixels_per_unit > 0.0 &&
        camera.pixels_per_unit.is_finite() {
        camera.pixels_per_unit.recip()
    } else { 0.0 };
    let Some((sprite, half)) = art else {
        let mut obscured = 0usize;
        for (y, row) in pixels.chunks_exact_mut(stride).take(field_height).enumerate() {
            for (x, pixel) in row[..field_width].iter_mut().enumerate() {
                if coverage.is_none_or(|mask|
                    mask[y * field_width + x] == 0) {
                    *pixel = DARK;
                    obscured += 1;
                }
            }
        }
        return (0, obscured);
    };
    let sx = sprite.width as f32 / (half * 2.0);
    let sy = sprite.height as f32 / (half * 2.0);
    let du = inv_ppu * sx;
    let u_first = (camera.center.x +
        (0.5 - field_width as f32 * 0.5) * inv_ppu + half) * sx;
    let mut sampled = 0usize;
    let mut obscured = 0usize;
    for (y, row) in pixels.chunks_exact_mut(stride).take(field_height).enumerate() {
        let v = (half - camera.center.y +
            (y as f32 + 0.5 - field_height as f32 * 0.5) * inv_ppu) * sy;
        let source_row = (0.0..sprite.height as f32).contains(&v)
            .then(|| v as usize * sprite.width);
        for (x, pixel) in row[..field_width].iter_mut().enumerate() {
            if coverage.is_some_and(|mask| mask[y * field_width + x] != 0) {
                continue;
            }
            obscured += 1;
            let u = u_first + x as f32 * du;
            let rgba = source_row.and_then(|start|
                (0.0..sprite.width as f32).contains(&u)
                    .then(|| &sprite.pixels[(start + u as usize)*4..
                                          (start + u as usize)*4 + 4])
            );
            *pixel = if let Some(rgba) = rgba {
                let rgb = [rgba[0], rgba[1], rgba[2]];
                sampled += 1;
                if rgba[3] == 255 {
                    u32::from(rgb[0]) << 16 |
                    u32::from(rgb[1]) << 8 | u32::from(rgb[2])
                } else {
                    text::blend(DARK, rgb, u32::from(rgba[3]))
                }
            } else { DARK };
        }
    }
    (sampled, obscured)
}

fn source_map_backgrounds() -> Option<&'static SourceShipAtlas> {
    static ATLAS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "map-backgrounds.rgba", SourceShipAtlas::decode,
    )).as_ref()
}

/// Every source CutsceneManager.Portraits entry includes a speaking and
/// resting frame. The portable client loads both without Unity/PNG decoding.
const SOURCE_CAMPAIGN_PORTRAITS: usize = 14;

struct SourceDialoguePortraitAtlas {
    frames: [Option<[NativeSprite; 2]>; SOURCE_CAMPAIGN_PORTRAITS],
}

impl SourceDialoguePortraitAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid native source campaign portrait");
        if bytes.get(..4) != Some(&b"BDP1"[..]) { return Err(invalid()); }
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count != SOURCE_CAMPAIGN_PORTRAITS { return Err(invalid()); }
        let mut frames = std::array::from_fn(|_| None);
        let mut total_pixels = 0usize;
        for _ in 0..count {
            let id = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            if id >= SOURCE_CAMPAIGN_PORTRAITS || frames[id].is_some() {
                return Err(invalid());
            }
            let mut read_frame = || -> io::Result<NativeSprite> {
                let width = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
                let height = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
                if !(1..=1024).contains(&width) ||
                    !(1..=1024).contains(&height) { return Err(invalid()); }
                total_pixels = total_pixels.checked_add(width * height)
                    .ok_or_else(invalid)?;
                if total_pixels > 8_388_608 { return Err(invalid()); }
                source_art_sprite(bytes, &mut at, width, height)
            };
            let first = read_frame()?;
            let second = read_frame()?;
            frames[id] = Some([first, second]);
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { frames })
    }
}

fn source_dialogue_portraits() -> Option<&'static SourceDialoguePortraitAtlas> {
    static ATLAS: OnceLock<Option<SourceDialoguePortraitAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "dialogue-portraits.rgba", SourceDialoguePortraitAtlas::decode,
    )).as_ref()
}

/// Draw the actual source speaker portrait in fixed UI coordinates. Source
/// dialogue finishes on portrait A; B is retained as a frame for the
/// authored character-by-character talking presentation. Unknown speakers
/// have a neutral text-only UI, never another person's portrait.
pub(super) fn draw_dialogue_portrait(
    pixels: &mut [u32], pitch: usize, canvas_width: usize,
    canvas_height: usize, speaker: &str, x: usize, y: usize,
    box_size: usize, speaking_frame: bool,
) -> bool {
    let id = match speaker {
        "Samuel" => 0, "Tom" => 1, "High Command" => 2,
        "Oviya" => 3, "Marco" => 4, "Yoshiko" => 5,
        "Joey" => 6, "Wesley" => 7, "Alejandra" => 8,
        "Emilia" => 9, "Fritz" => 10, "Marge" => 11,
        "Barge Pilot" => 12, "AMI" | "A.M.I." => 13,
        _ => return false,
    };
    let Some(sprite) = source_dialogue_portraits()
        .and_then(|atlas| atlas.frames[id].as_ref())
        .map(|frames| &frames[usize::from(speaking_frame)]) else {
        return false;
    };
    if box_size == 0 || x >= canvas_width || y >= canvas_height ||
        pitch < canvas_width || pixels.len() < pitch * canvas_height {
        return false;
    }
    let scale = (box_size as f32 / sprite.width as f32)
        .min(box_size as f32 / sprite.height as f32);
    let width = ((sprite.width as f32 * scale).round() as usize)
        .max(1).min(box_size).min(canvas_width - x);
    let height = ((sprite.height as f32 * scale).round() as usize)
        .max(1).min(box_size).min(canvas_height - y);
    blit_ui_sprite(pixels, pitch, sprite, x, y, width, height);
    true
}

fn blit_ui_sprite(
    pixels: &mut [u32], pitch: usize, sprite: &NativeSprite,
    x: usize, y: usize, width: usize, height: usize,
) {
    for row in 0..height {
        let source_y = row * sprite.height / height;
        for col in 0..width {
            let source_x = col * sprite.width / width;
            let pos = (source_y * sprite.width + source_x) * 4;
            let rgba = &sprite.pixels[pos..pos + 4];
            let alpha = u32::from(rgba[3]);
            if alpha == 0 { continue; }
            let dest = &mut pixels[(y + row) * pitch + x + col];
            *dest = if alpha == 255 {
                u32::from(rgba[0]) << 16 |
                u32::from(rgba[1]) << 8 | u32::from(rgba[2])
            } else {
                text::blend(*dest, [rgba[0], rgba[1], rgba[2]], alpha)
            };
        }
    }
}

fn source_beacon_enemy_art() -> Option<&'static SourceShipAtlas> {
    // Single source variant, including the same editable-color mask as
    // Beacon Standard. Entirely optional in a headless game installation.
    static ATLAS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "beacon-enemy.rgba", SourceShipAtlas::decode,
    )).as_ref()
}

fn source_ship_art() -> Option<&'static SourceShipAtlas> {
    static ATLAS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "ship-sprites.rgba", SourceShipAtlas::decode,
    )).as_ref()
}

#[cfg(feature = "client")]
pub(super) fn draw_formation_hull(
    pixels: &mut [u32], width: usize, height: usize, ship_type: u8,
    [left, top, right, bottom]: [usize; 4],
) {
    let Some(sprite) = source_ship_art().and_then(|atlas|
        atlas.sprites.get(usize::from(ship_type))?.as_ref())
        .map(|art| &art.sprite) else { return; };
    if left >= right || top >= bottom || right > width || bottom > height ||
        pixels.len() < width * height
    {
        return;
    }
    let bounds_width = right - left;
    let bounds_height = bottom - top;
    let scale = (bounds_width as f32 / sprite.width as f32)
        .min(bounds_height as f32 / sprite.height as f32);
    let sprite_width = ((sprite.width as f32 * scale).round() as usize).clamp(1, bounds_width);
    let sprite_height = ((sprite.height as f32 * scale).round() as usize).clamp(1, bounds_height);
    blit_ui_sprite(pixels, width, sprite, left + (bounds_width - sprite_width) / 2,
        top + (bounds_height - sprite_height) / 2, sprite_width, sprite_height);
}

fn source_ship_effects() -> Option<&'static SourceShipAtlas> {
    // BSS1 contains immutable source prefab sprites, independent of
    // game state and lazy until a visible healing event needs them.
    static ATLAS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "ship-effects.rgba", SourceShipAtlas::decode,
    )).as_ref()
}

/// Draw the source Movement Marker over the composed viewport, including fog.
pub(super) fn draw_movement_marker(
    pixels: &mut [u32], pitch: usize, viewport: (usize, usize),
    camera: NativeCamera, destination: Vec2, color: u32,
) -> Option<bool> {
    let art = source_ship_effects()?.sprites[5].as_ref()?;
    let sprite = &art.sprite;
    let (width, height) = viewport;
    let scale = camera.pixels_per_unit / art.pixels_per_unit;
    if !destination.is_finite() || !scale.is_finite() || scale <= 0.0 ||
        pitch < width || pixels.len() < pitch.saturating_mul(height)
    {
        return Some(false);
    }
    let center_x = (destination.x - camera.center.x) * camera.pixels_per_unit + width as f32 * 0.5;
    let center_y = (camera.center.y - destination.y) * camera.pixels_per_unit + height as f32 * 0.5;
    // Triangle.png's custom (0.5, 0.28866667) pivot is measured from bottom left.
    let origin_x = center_x - (sprite.width as f32 * 0.5) * scale;
    let origin_y = center_y - (sprite.height as f32 * (1.0 - 0.28866667)) * scale;
    let left = origin_x.floor().clamp(0.0, width as f32) as usize;
    let top = origin_y.floor().clamp(0.0, height as f32) as usize;
    let right = (origin_x + sprite.width as f32 * scale).ceil().clamp(0.0, width as f32) as usize;
    let bottom = (origin_y + sprite.height as f32 * scale).ceil().clamp(0.0, height as f32) as usize;
    let [_, r, g, b] = color.to_be_bytes();
    let mut drawn = false;
    let inverse_scale = scale.recip();
    for y in top..bottom {
        let row = ((y as f32 + 0.5 - origin_y) * inverse_scale).floor() as isize;
        if row < 0 || row >= sprite.height as isize { continue; }
        for x in left..right {
            let col = ((x as f32 + 0.5 - origin_x) * inverse_scale).floor() as isize;
            if col < 0 || col >= sprite.width as isize { continue; }
            let alpha = u32::from(sprite.pixels[(row as usize * sprite.width + col as usize) * 4 + 3]);
            if alpha == 0 { continue; }
            let pixel = &mut pixels[y * pitch + x];
            *pixel = if alpha == 255 { color } else { text::blend(*pixel, [r, g, b], alpha) };
            drawn = true;
        }
    }
    Some(drawn)
}

/// The Space and Survival stages both use cursor1.png with a (0, 0) hotspot.
#[cfg(feature = "client")]
pub(super) fn draw_manual_fire_cursor(
    pixels: &mut [u32], width: usize, height: usize, x: f32, y: f32,
) -> bool {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 ||
        x >= width as f32 || y >= height as f32 || pixels.len() < width.saturating_mul(height)
    {
        return false;
    }
    let Some(art) = source_ship_effects().and_then(|atlas| atlas.sprites[2].as_ref())
    else { return false; };
    let (left, top) = (x as usize, y as usize);
    let sprite = &art.sprite;
    for row in 0..sprite.height.min(height - top) {
        for col in 0..sprite.width.min(width - left) {
            let src = 4 * (row * sprite.width + col);
            let dst = (top + row) * width + left + col;
            let rgba = &sprite.pixels[src..src + 4];
            if rgba[3] != 0 {
                pixels[dst] = text::blend(pixels[dst], [rgba[0], rgba[1], rgba[2]], u32::from(rgba[3]));
            }
        }
    }
    true
}

fn source_queen_parts() -> Option<&'static SourceShipAtlas> {
    // BSS1 is the same immutable source sprite envelope without color
    // masks. This is loaded only if the player actually sees a Queen.
    static PARTS: OnceLock<Option<SourceShipAtlas>> = OnceLock::new();
    PARTS.get_or_init(|| load_source_art(
        "queen-parts.rgba", SourceShipAtlas::decode,
    )).as_ref()
}

fn source_ship_animation_art() -> Option<&'static SourceShipAnimationAtlas> {
    static ATLAS: OnceLock<Option<SourceShipAnimationAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "ship-animations.rgba", SourceShipAnimationAtlas::decode,
    )).as_ref()
}

fn source_ship_animation_frame(ship_type: u8, (variant, elapsed): (u8, f32))
    -> Option<(&'static SourceShipAnimationArt, u8, usize)>
{
    if usize::from(variant) >= SOURCE_SHIP_ANIMATION_VARIANTS || !elapsed.is_finite() || elapsed < 0.0 {
        return None;
    }
    let clip = source_ship_animation_art()?.clips
        .get(usize::from(ship_type) * SOURCE_SHIP_ANIMATION_VARIANTS + usize::from(variant))?
        .as_ref()?;
    let elapsed_frames = (elapsed * clip.frames_per_second).floor() as usize;
    let frame = if ship_type == 20 && variant == 0 {
        elapsed_frames.min(clip.frames.len() - 1)
    } else {
        elapsed_frames % clip.frames.len()
    };
    Some((clip, variant, frame))
}

static SOURCE_SHIP_REMAINS_ATLAS: OnceLock<Option<SourceShipRemainsAtlas>> =
    OnceLock::new();

fn source_queen_explosion() -> Option<&'static SourceShipRemainsAtlas> {
    // The original Queen's 4x40-frame death clips are large and rare.
    // Never load or decode them during normal combat or headless training.
    static ATLAS: OnceLock<Option<SourceShipRemainsAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "queen-explosion.rgba", SourceShipRemainsAtlas::decode,
    )).as_ref()
}

fn source_ship_remains_art() -> Option<&'static SourceShipRemainsAtlas> {
    SOURCE_SHIP_REMAINS_ATLAS.get_or_init(|| load_source_art(
        "ship-remains.rgba", SourceShipRemainsAtlas::decode,
    )).as_ref()
}

fn loaded_ship_remains_art_classes() -> usize {
    // A per-frame gauge must not accidentally decode every 20-frame
    // source wreck sheet at game startup before a single ship dies.
    SOURCE_SHIP_REMAINS_ATLAS.get()
        .and_then(Option::as_ref).map_or(0, |atlas| atlas.loaded)
}

fn source_projectile_art() -> Option<&'static SourceProjectileAtlas> {
    static ATLAS: OnceLock<Option<SourceProjectileAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "projectile-sprites.rgba", SourceProjectileAtlas::decode,
    )).as_ref()
}

fn source_asteroid_plume(clip: u8) -> Option<&'static SourceProjectileArt> {
    static SMALL: OnceLock<Option<SourceProjectileAtlas>> = OnceLock::new();
    static PLUME_768: OnceLock<Option<SourceProjectileAtlas>> = OnceLock::new();
    static PLUME_1024: OnceLock<Option<SourceProjectileAtlas>> = OnceLock::new();
    let atlas = match clip {
        6 => PLUME_768.get_or_init(|| load_source_art(
            "asteroid-plume-768.rgba", SourceProjectileAtlas::decode_asteroid_plumes,
        )),
        7 => PLUME_1024.get_or_init(|| load_source_art(
            "asteroid-plume-1024.rgba", SourceProjectileAtlas::decode_asteroid_plumes,
        )),
        _ => SMALL.get_or_init(|| load_source_art(
            "asteroid-plumes.rgba", SourceProjectileAtlas::decode_asteroid_plumes,
        )),
    };
    atlas.as_ref()?.sprites.get(usize::from(clip))?.as_ref()
}

fn asteroid_plume_for_prefab(prefab: u8) -> Option<u8> {
    // Prefab ExplosionAnimation references, including Asteroid 1 inheritance.
    match prefab {
        1..=6 | 19 => Some(4),
        12..=18 => Some(2),
        11 | 20..=22 | 24 | 26..=28 => Some(6),
        7..=10 | 23 | 25 => Some(7),
        _ => None,
    }
}

/// One presentation receipt from a physical lethal collision. Both local and
/// LAN clients use this source mapping; only the host may send it through fog.
pub(crate) struct AsteroidPlumeCue {
    pub asteroid_id: i64,
    pub position: Vec2,
    pub clip: u8,
    pub delay_seconds: f32,
}

pub(crate) fn asteroid_plume_cue(
    _combat: &CombatWorld, event: &CombatEvent,
) -> Option<AsteroidPlumeCue> {
    match event {
        CombatEvent::AsteroidPlume { obstacle_id, prefab_number, position } =>
            Some(AsteroidPlumeCue {
                asteroid_id: *obstacle_id, position: *position,
                clip: asteroid_plume_for_prefab(*prefab_number)?, delay_seconds: 0.0,
            }),
        _ => None,
    }
}

/// Original Asteroid 1..28 PNGs, indexed by the same prefab numbers
/// as the physical collision catalog. No visual-only asteroid inventory.
struct SourceAsteroidArt {
    pixels_per_unit: f32,
    sprite: NativeSprite,
}

struct SourceAsteroidAtlas {
    sprites: [Option<SourceAsteroidArt>; SOURCE_ASTEROID_PREFABS],
    loaded: usize,
}

impl SourceAsteroidAtlas {
    fn decode(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_with_magic(bytes, false)
    }

    fn decode_mining(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_with_magic(bytes, b"BMS1", 6)
    }

    fn decode_pieces(bytes: &[u8]) -> io::Result<Self> {
        Self::decode_with_magic(bytes, b"BFP1", 18)
    }

    fn decode_with_magic(bytes: &[u8], magic: &[u8; 4], max_prefab: usize) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData,
            "invalid native asteroid sprite atlas");
        if bytes.get(..4) != Some(&magic[..]) { return Err(invalid()); }
        let mut at = 4usize;
        let count = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
        if count > max_prefab { return Err(invalid()); }
        let mut sprites = std::array::from_fn(|_| None);
        for _ in 0..count {
            let prefab = usize::from(*bytes.get(at).ok_or_else(invalid)?);
            at += 1;
            let ppu = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let width = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            let height = source_art_u16(bytes, &mut at).ok_or_else(invalid)?;
            if prefab == 0 || prefab > max_prefab ||
                sprites[prefab].is_some() || ppu == 0 ||
                width == 0 || height == 0 || width > 2048 || height > 2048 {
                return Err(invalid());
            }
            let sprite = source_art_sprite(bytes, &mut at, width, height)?;
            sprites[prefab] = Some(SourceAsteroidArt {
                pixels_per_unit: ppu as f32, sprite,
            });
        }
        if at != bytes.len() { return Err(invalid()); }
        Ok(Self { sprites, loaded: count })
    }
}

fn source_asteroid_art() -> Option<&'static SourceAsteroidAtlas> {
    static ATLAS: OnceLock<Option<SourceAsteroidAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "asteroid-sprites.rgba", SourceAsteroidAtlas::decode,
    )).as_ref()
}

fn source_cracked_asteroid_art() -> Option<&'static SourceAsteroidAtlas> {
    static ATLAS: OnceLock<Option<SourceAsteroidAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "asteroid-cracked-sprites.rgba", SourceAsteroidAtlas::decode,
    )).as_ref()
}

fn source_asteroid_piece_art() -> Option<&'static SourceAsteroidAtlas> {
    static ATLAS: OnceLock<Option<SourceAsteroidAtlas>> = OnceLock::new();
    ATLAS.get_or_init(|| load_source_art(
        "asteroid-piece-sprites.rgba", SourceAsteroidAtlas::decode_pieces,
    )).as_ref()
}

static SOURCE_MINING_ASTEROID_ATLAS: OnceLock<Option<SourceAsteroidAtlas>> = OnceLock::new();

fn source_mining_asteroid_art() -> Option<&'static SourceAsteroidAtlas> {
    SOURCE_MINING_ASTEROID_ATLAS.get_or_init(|| load_source_art(
        "mining-asteroid-sprites.rgba", SourceAsteroidAtlas::decode_mining,
    )).as_ref()
}

fn loaded_mining_asteroid_art_classes() -> usize {
    SOURCE_MINING_ASTEROID_ATLAS.get()
        .and_then(Option::as_ref).map_or(0, |atlas| atlas.loaded)
}

fn asteroid_sprite(atlas: Option<&'static SourceAsteroidAtlas>, prefab: u8)
    -> Option<&'static SourceAsteroidArt>
{
    atlas?.sprites.get(usize::from(prefab))?.as_ref()
}

fn fire_tank_debris_atlas() -> &'static SpriteAtlas {
    static ATLAS: OnceLock<SpriteAtlas> = OnceLock::new();
    ATLAS.get_or_init(|| SpriteAtlas::decode(include_bytes!("../../../../assets/fire-tank-debris.rgba")))
}

impl NativeSoftwareRenderer {
    fn source_ship_catalog() -> &'static bees_sim::ship_assets::ShipAssetCatalog {
        static SHIPS: OnceLock<bees_sim::ship_assets::ShipAssetCatalog> = OnceLock::new();
        SHIPS.get_or_init(|| bees_sim::ship_assets::ShipAssetCatalog::embedded()
            .expect("native ship catalog is loaded by gameplay startup"))
    }

    pub fn new(width: usize, height: usize, bounds: Aabb) -> io::Result<Self> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 ||
            !bounds.min.is_finite() || !bounds.max.is_finite() ||
            bounds.min.x >= bounds.max.x || bounds.min.y >= bounds.max.y {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid viewport or bounds"));
        }
        Ok(Self { width, height, pixels: vec![0; width * height],
            map_background: None,
            cached_map_background: Vec::new(),
            cached_map_key: None, last_drawn_map_key: None,
            fog_coverage: Vec::new(), fog_override_off: false,
            squad_action_box_enabled: true,
            squad_action_box_unlock: None,
            fog_sight_frame: None, fog_sight: FogSight::default(),
            fog_visibility: RefCell::new(None),
            fog_visibility_measurements: Cell::default(),
            codex_owner: None,
            codex_seen: [false; bees_sim::ship_assets::SHIP_TYPE_COUNT],
            codex_scan_tick: None,
            camera: NativeCamera::fit(bounds, width, height), selected_ship: None,
            selection: NativeSquadSelection::default(),
            squad_tab_offset: 0,
            selected_squad_lookup: HashSet::new(),
            custom_ship_art: HashMap::new(), animated_ship_art: HashMap::new(),
            carrier_deck_match_cache: HashMap::new(),
            beacon_alert_frame: None, beacon_alert_workspace: BeaconAlertWorkspace::default(),
            colored_ship_remains: HashMap::new(),
            sprite_raster_candidate_pixels: 0,
            sprite_axis_aligned_fast_draws: 0,
            sprite_raster_opaque_pixels: 0,
            sprite_raster_blended_pixels: 0,
            selection_box: None, show_weapon_ranges: false,
            show_minimap: true, minimap_toggle_hovered: false,
            opening_hud_locked: false, hide_terminal_banner: false,
            spectator_mode: false,
            show_campaign_tooltips: true, pluto_control_tip_focus: None,
            pluto_finale_reveal: false, show_shooting_menu: false,
            focused_shooting_strategy: 1,
            active_tactical_action: None, locked_selection_all: false,
            chasing_selection_all: false,
            matched_speed_selection_all: false,
            ceasefire_selection_all: false,
            attack_on_sight_selection_all: false,
            hovered_tactical_action: None,
            debris_frame: None, obstacle_debris: Vec::new(),
            death_owner: None,
            pending_visual_event_counts: NativeRenderCounts::default(),
            last_visual_event_batch: None,
            death_effects: Vec::new(),
            impact_effects: Vec::new(), asteroid_plumes: Vec::new(),
            healing_crosses: Vec::new(),
            projectile_art_owner: None, projectile_art_ticks: HashMap::new(),
            tinted_beam_frames: HashMap::new(),
        })
    }

    /// Capture authored visual cues on each completed physical tick. A
    /// graphical catch-up window may simulate several ticks without drawing;
    /// transient ship deaths, hits and healing callbacks must still survive
    /// until the next render. This only records already committed events and
    /// never changes gameplay or consumes the simulation's random stream.
    pub(crate) fn observe_combat_events(
        &mut self, world: WorldId, revision: u64, tick: u64,
        combat: &CombatWorld, roster: &NativeSquadRoster,
        player_authority: &dyn NativePlayerAuthority,
        counts: &mut NativeRenderCounts,
    ) {
        if !self.begin_combat_visual_event_batch(world, revision, tick) { return; }
        for event in combat.events() {
            if let Some(plume) = asteroid_plume_cue(combat, event) {
                let (admitted, dropped) = self.record_asteroid_plume(
                    plume.asteroid_id, tick, plume.position, plume.clip,
                    plume.delay_seconds,
                );
                counts.asteroid_plumes_observed += usize::from(admitted);
                counts.asteroid_plumes_dropped += usize::from(dropped);
            }
            if let bees_sim::combat_world::CombatEvent::CommandHealingCross {
                beehive_id, source_ship_id,
            } = event {
                if let Some(body) = combat.ship_body(*beehive_id) {
                    let (admitted, dropped) = self.record_healing_cross(
                        tick, *beehive_id, *source_ship_id, body.motion.position,
                    );
                    counts.healing_crosses_observed += usize::from(admitted);
                    counts.healing_crosses_dropped += usize::from(dropped);
                }
                continue;
            }
            if let bees_sim::combat_world::CombatEvent::Hit(hit) = event {
                if hit.delta.applied_damage > 0 {
                    if let Some(body) = combat.ship_body(hit.target_id) {
                        let splash = projectile_splash(combat, hit.projectile_id);
                        let (admitted, dropped) = self.record_combat_impact(
                            tick, hit.projectile_id, hit.target_id,
                            splash.map_or(body.motion.position, |(_, point)| point),
                            hit.delta.killed, splash.map(|(kind, _)| kind),
                            None,
                        );
                        counts.combat_impacts_observed += usize::from(admitted);
                        counts.combat_impact_visuals_dropped += usize::from(dropped);
                    }
                }
                continue;
            }
            if let bees_sim::combat_world::CombatEvent::BombDetonated {
                projectile_id, target_id, origin, target_local_offset,
            } = event {
                if let Some(position) = (*origin).or_else(||
                    combat.ship_body(*target_id).map(|body| body.motion.position))
                {
                    let (admitted, dropped) = self.record_combat_impact(
                        tick, *projectile_id, *target_id, position, false, Some(12),
                        *target_local_offset,
                    );
                    counts.combat_impacts_observed += usize::from(admitted);
                    counts.combat_impact_visuals_dropped += usize::from(dropped);
                }
                continue;
            }
            // Asteroids, static walls and destructible MapObjects share the
            // canonical obstacle collider. Its identity lookup is O(1), not
            // a scan over every obstacle per impact in a large battle.
            let obstacle_impact = match event {
                bees_sim::combat_world::CombatEvent::StaticObstacleImpact {
                    projectile_id, obstacle_id,
                } | bees_sim::combat_world::CombatEvent::AsteroidDamaged {
                    projectile_id, obstacle_id, ..
                } | bees_sim::combat_world::CombatEvent::MapObjectDamaged {
                    projectile_id, object_id: obstacle_id, ..
                } => Some((*projectile_id, *obstacle_id)),
                _ => None,
            };
            if let Some((projectile_id, obstacle_id)) = obstacle_impact {
                if let Some(body) = combat.obstacle_body(obstacle_id) {
                    let splash = projectile_splash(combat, projectile_id);
                    let (admitted, dropped) = self.record_combat_impact(
                        tick, projectile_id, obstacle_id,
                        splash.map_or(body.pose.position, |(_, point)| point),
                        false, splash.map(|(kind, _)| kind),
                        None,
                    );
                    counts.combat_impacts_observed += usize::from(admitted);
                    counts.combat_impact_visuals_dropped += usize::from(dropped);
                }
                continue;
            }
            if let bees_sim::combat_world::CombatEvent::ShipDied { victim_id, .. } = event {
                // Source Beehive.ClearData/Kill immediately retires its
                // attached healing sprites even for a nonlethal EndKill.
                if combat.ship(*victim_id).is_some_and(|ship|
                    ship.ship_type == bees_sim::combat_world::BEEHIVE_TYPE) {
                    self.retire_beehive_healing_crosses(*victim_id);
                }
            }
            // EndKill (WarpGate return or physical extraction) removes the
            // ship without Source Ship.DropExplosionAnimation or ShipRemains.
            // Only lethal combat deaths produce the five-second visual.
            let bees_sim::combat_world::CombatEvent::ShipDied {
                victim_id, end_kill: false, ..
            } = event else { continue };
            let (Some(ship), Some(body)) = (
                combat.ship(*victim_id), combat.ship_body(*victim_id),
            ) else { continue };
            let radius = body.primary_bounds().map(|bounds|
                (bounds.max.x - bounds.min.x)
                    .max(bounds.max.y - bounds.min.y) * 0.5
            ).unwrap_or(3.0);
            let custom_color = roster.owning_squad(*victim_id)
                .and_then(|owner|
                    player_authority.player_squad_color_rgb(owner));
            let (observed, dropped) = self.record_ship_death(
                *victim_id, tick, ship.ship_type, ship.side,
                body.motion.position, body.motion.rotation_degrees,
                radius, custom_color,
            );
            counts.ship_deaths_observed += usize::from(observed);
            counts.ship_death_visuals_dropped += usize::from(dropped);
        }
    }

    /// Local frames and LAN snapshots can both be drawn several times per
    /// physical tick. Admit transient effects once before drawing them.
    pub(super) fn begin_combat_visual_event_batch(
        &mut self, world: WorldId, revision: u64, tick: u64,
    ) -> bool {
        let key = (world, revision, tick);
        if self.last_visual_event_batch == Some(key) { return false; }
        self.begin_death_scene(world, revision);
        self.last_visual_event_batch = Some(key);
        true
    }

    /// Preserve both the transient visual effects and their actual measured
    /// admissions when the client simulates without drawing this tick.
    pub(crate) fn capture_unrendered_combat_events(
        &mut self, world: WorldId, revision: u64, tick: u64, dt: f32,
        combat: &CombatWorld, roster: &NativeSquadRoster,
        player_authority: &dyn NativePlayerAuthority, viewer_side: Option<i32>,
    ) {
        let frame = FogVisibilityFrame {
            context: (world, revision, viewer_side),
            tick,
        };
        self.advance_fog_sight(frame, dt, combat, roster, player_authority);
        if self.death_owner != Some((world, revision)) {
            self.pending_visual_event_counts = NativeRenderCounts::default();
        }
        let mut counts = std::mem::take(&mut self.pending_visual_event_counts);
        self.observe_combat_events(world, revision, tick, combat, roster,
            player_authority, &mut counts);
        self.pending_visual_event_counts = counts;
    }

    /// A source-scoped gameplay death is rendered from its exact physical
    /// last pose, not from a missing ship or separate cosmetic simulation.
    /// Remote snapshots use the same method after host-side fog filtering.
    pub(super) fn begin_death_scene(&mut self, world: WorldId, revision: u64) {
        let owner = (world, revision);
        if self.death_owner != Some(owner) {
            self.death_owner = Some(owner);
            self.death_effects.clear();
            self.impact_effects.clear();
            self.asteroid_plumes.clear();
            self.healing_crosses.clear();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_ship_death(&mut self,
        ship_id: i64, born_tick: u64, ship_type: u8, side: i32,
        position: Vec2, rotation_degrees: f32, radius: f32,
        color_rgb: Option<[u8; 3]>,
    ) -> (bool, bool) {
        if !position.is_finite() || !rotation_degrees.is_finite() ||
            !radius.is_finite() || radius <= 0.0 ||
            self.death_effects.iter().any(|effect|
                effect.ship_id == ship_id && effect.born_tick == born_tick)
        {
            return (false, false);
        }
        let dropped = if self.death_effects.len() == 512 {
            self.death_effects.remove(0);
            true
        } else { false };
        self.death_effects.push(ShipDeathVisual {
            ship_id, born_tick, ship_type, side, position,
            rotation_degrees, radius: radius.clamp(1.0, 100.0),
            color_rgb,
        });
        (true, dropped)
    }

    /// Capture physical impact or detonation events. Multiple drawing passes
    /// over one tick must not restart an effect, and old episodes cannot leak.
    pub(super) fn record_combat_impact(&mut self,
        born_tick: u64, projectile_id: i64, target_id: i64,
        position: Vec2, fatal: bool, projectile_type: Option<u8>,
        target_local_offset: Option<Vec2>,
    ) -> (bool, bool) {
        if !position.is_finite() || self.impact_effects.iter().any(|fx|
            fx.born_tick == born_tick && fx.projectile_id == projectile_id &&
            fx.target_id == target_id) {
            return (false, false);
        }
        let dropped = if self.impact_effects.len() == 512 {
            self.impact_effects.remove(0);
            true
        } else { false };
        self.impact_effects.push(CombatImpactVisual {
            born_tick, projectile_id, target_id, position, fatal, projectile_type,
            target_local_offset: target_local_offset.filter(|point| point.is_finite()),
        });
        (true, dropped)
    }

    pub(super) fn record_asteroid_plume(&mut self, asteroid_id: i64,
        born_tick: u64, position: Vec2, clip: u8, delay_seconds: f32,
    ) -> (bool, bool) {
        if !position.is_finite() || !(1..=7).contains(&clip) ||
            !delay_seconds.is_finite() || !(0.0..=1.0).contains(&delay_seconds) ||
            self.asteroid_plumes.iter().any(|plume|
                plume.asteroid_id == asteroid_id && plume.born_tick == born_tick)
        {
            return (false, false);
        }
        let dropped = if self.asteroid_plumes.len() == 512 {
            self.asteroid_plumes.remove(0);
            true
        } else { false };
        self.asteroid_plumes.push(AsteroidPlumeVisual {
            asteroid_id, born_tick, position, clip, delay_seconds,
        });
        (true, dropped)
    }

    pub(super) fn draw_asteroid_plumes(&mut self, clock: VisualClock) -> usize {
        if !clock.is_valid() || self.asteroid_plumes.is_empty() { return 0; }
        self.asteroid_plumes.retain(|plume| {
            let Some(age) = clock.age(plume.born_tick) else { return false };
            if age < plume.delay_seconds { return true }
            let duration = source_asteroid_plume(plume.clip)
                .map_or(1.6, |art| art.frames.len() as f32 / art.frames_per_second);
            age < plume.delay_seconds + duration
        });
        let mut drawn = 0;
        for index in 0..self.asteroid_plumes.len() {
            let plume = self.asteroid_plumes[index];
            let Some(age) = clock.age(plume.born_tick) else { continue };
            if age < plume.delay_seconds { continue; }
            let Some(art) = source_asteroid_plume(plume.clip) else { continue };
            drawn += usize::from(self.draw_sprite(
                art.frame(age - plume.delay_seconds), plume.position, 0.0,
                self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
            ));
        }
        drawn
    }

    #[cfg(feature = "client")]
    pub(super) fn has_attached_combat_impacts(&self) -> bool {
        self.impact_effects.iter().any(|effect| effect.target_local_offset.is_some())
    }

    /// A short fixed-step flash shared by local and authenticated LAN views.
    /// Nothing here changes collision, combat RNG or training state.
    pub(super) fn draw_combat_impact_visuals(&mut self,
        clock: VisualClock,
        ship_pose: impl Fn(i64) -> Option<Pose>,
    ) -> usize {
        if !clock.is_valid() { return 0; }
        if self.impact_effects.is_empty() { return 0; }
        static ATLAS: OnceLock<Option<SourceProjectileAtlas>> = OnceLock::new();
        let atlas = ATLAS.get_or_init(|| load_source_art(
            "projectile-impacts.rgba", SourceProjectileAtlas::decode,
        )).as_ref();
        let clip = |kind: Option<u8>| {
            atlas?.sprites.get(usize::from(kind?))?.as_ref()
        };
        self.impact_effects.retain(|fx| {
            let duration = clip(fx.projectile_type)
                .map_or(0.3, |art| art.frames.len() as f32 / art.frames_per_second);
            clock.age(fx.born_tick).is_some_and(|age| age < duration)
        });
        let mut drawn = 0;
        for i in 0..self.impact_effects.len() {
            let fx = self.impact_effects[i];
            let (position, rotation) = if let Some(offset) = fx.target_local_offset {
                let Some(pose) = ship_pose(fx.target_id) else { continue };
                (pose.transform_point(offset), pose.rotation_degrees.to_radians())
            } else {
                (fx.position, 0.0)
            };
            let Some(elapsed) = clock.age(fx.born_tick) else { continue };
            if let Some(art) = clip(fx.projectile_type) {
                drawn += usize::from(self.draw_sprite(art.frame(elapsed), position, rotation,
                    self.camera.pixels_per_unit / art.pixels_per_unit, 1.0));
                continue;
            }
            let progress = (elapsed / 0.3).clamp(0.0, 1.0);
            let radius = 0.7 + progress * (if fx.fatal { 4.0 } else { 2.4 });
            let (x, y) = self.project(position);
            let pixels = radius * self.camera.pixels_per_unit;
            if x < -pixels || y < -pixels ||
                x > self.width as f32 + pixels ||
                y > self.height as f32 + pixels {
                continue;
            }
            self.shape(&ShipShape::Circle { offset: Vec2::ZERO, radius },
                Pose { position, rotation_degrees: 0.0 },
                if fx.fatal { 0xff8e77 } else { 0xffe19c });
            drawn += 1;
        }
        drawn
    }

    /// Record one real command-timer pulse, using the Beehive's physical
    /// position at that callback. Repeated graphical frames cannot rearm
    /// the same effect, and previous world/episode pulses are cleared.
    pub(super) fn record_healing_cross(
        &mut self, born_tick: u64, beehive_id: i64, source_ship_id: i64, origin: Vec2,
    ) -> (bool, bool) {
        if !origin.is_finite() || self.healing_crosses.iter().any(|effect|
            effect.born_tick == born_tick && effect.beehive_id == beehive_id &&
            effect.source_ship_id == source_ship_id) {
            return (false, false);
        }
        let dropped = if self.healing_crosses.len() == 512 {
            self.healing_crosses.remove(0);
            true
        } else { false };
        self.healing_crosses.push(HealingCrossVisual {
            beehive_id, source_ship_id, born_tick, origin,
        });
        (true, dropped)
    }

    /// The source Beehive.Kill immediately recycles every cross attached
    /// to that hive. Do not leave these effects behind until their timer.
    pub(super) fn retire_beehive_healing_crosses(&mut self, beehive_id: i64) {
        self.healing_crosses.retain(|fx| fx.beehive_id != beehive_id);
    }

    /// The original HealingCross drifts 0.5 world units every 0.1 seconds
    /// and expires at 2.5 seconds. The cosmetic spawn position uses a
    /// repeatable event-derived hash instead of consuming game RNG.
    pub(super) fn draw_healing_cross_visuals(
        &mut self, clock: VisualClock,
    ) -> usize {
        if !clock.is_valid() { return 0; }
        self.healing_crosses.retain(|effect| clock.age(effect.born_tick)
            .is_some_and(|age| age < 2.5));
        let mut drawn = 0;
        for index in 0..self.healing_crosses.len() {
            let effect = self.healing_crosses[index];
            let Some(elapsed) = clock.age(effect.born_tick) else { continue };
            let seed = (effect.beehive_id as u64)
                .wrapping_mul(0x9e3779b97f4a7c15) ^ effect.born_tick ^
                (effect.source_ship_id as u64).rotate_left(23);
            let hash = |value: u64| {
                let mut x = value.wrapping_add(0x9e3779b97f4a7c15);
                x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
                (x ^ (x >> 31)) as u32
            };
            let x = hash(seed) as f32 / u32::MAX as f32 * 16.0 - 8.0;
            let y = hash(seed ^ 0x94d049bb133111eb) as f32 /
                u32::MAX as f32 * 16.0 - 8.0;
            let point = effect.origin + Vec2::new(
                x, y + (elapsed / 0.1).floor() * 0.5,
            );
            let (px, py) = self.project(point);
            if px < -8.0 || py < -8.0 ||
                px > self.width as f32 + 8.0 || py > self.height as f32 + 8.0 {
                continue;
            }
            let original = source_ship_effects()
                .and_then(|atlas| atlas.sprites[0].as_ref());
            let painted = original.is_some_and(|art|
                self.draw_sprite(&art.sprite, point, 0.0,
                    self.camera.pixels_per_unit / art.pixels_per_unit, 1.0)
            );
            if !painted {
                // Minimal packages lacking optional visual assets retain
                // readable healing feedback without synthetic game effects.
                self.cross(point, 5.0, 0x75dbab);
            }
            drawn += 1;
        }
        drawn
    }

    /// No physics, RNG, allocation or enemy discovery is performed here.
    /// The ordinary post-render fog stencil masks every visual sample.
    /// A paused simulation keeps its remains indefinitely until time runs.
    /// Source ShipRemains.Place uses the final physical ship pose and
    /// animates its real sprite slices before Kill at five world seconds.
    /// Beehive overrides DropExplosionAnimation: its shrinking clip triggers
    /// FinalExplosion at 1.4s and never spawns an ordinary ShipRemains.
    /// The original 20-slice clips stop on their last sprite; no timer,
    /// corpse collider or new actor is added to physics or training.
    pub(super) fn draw_ship_death_visuals(
        &mut self, clock: VisualClock,
    ) -> (usize, usize, usize, usize, usize, usize) {
        if !clock.is_valid() {
            return (0, 0, 0, 0, 0, 0);
        }
        self.death_effects.retain(|fx| clock.age(fx.born_tick).is_some_and(|age|
            age < match fx.ship_type {
                2 => 1.8, // Beehive shrink callback at 1.4s, then explosion flash
                17 => 9.0, // Queen 4s animation then five-second remains
                _ => 5.0,
            }));
        let mut remains_drawn = 0;
        let mut flashes_drawn = 0;
        let mut source_frames_drawn = 0;
        let mut queen_layers_drawn = 0;
        let mut beehive_shrinking = 0;
        let mut beehive_blasts = 0;
        let authored_remains = if self.death_effects.is_empty() {
            None
        } else {
            source_ship_remains_art()
        };
        let queen_explosion = self.death_effects.iter()
            .any(|fx| fx.ship_type == 17).then(source_queen_explosion)
            .flatten();
        for index in 0..self.death_effects.len() {
            let fx = self.death_effects[index];
            let Some(seconds) = clock.age(fx.born_tick) else { continue };
            if fx.ship_type == 2 {
                // Beehive.DropExplosionAnimation does NOT call ShipRemains.Place.
                // The original source Beehive Shrinking.anim has fifteen
                // frames at 10 FPS and fires its Kill/FinalExplosion callback
                // at 1.4s. The imported BSR1 entry for class 2 is that clip,
                // not a persistent wreck. Render it as a separate lifecycle.
                if seconds < 1.4 {
                    let source = authored_remains
                        .and_then(|atlas| atlas.clips.get(2))
                        .and_then(Option::as_ref);
                    let drawn = source.is_some_and(|clip| {
                        let frame = ((seconds * clip.frames_per_second).floor()
                            as usize).min(clip.frames.len() - 1);
                        let art = &clip.frames[frame];
                        self.draw_sprite(&art.sprite, fx.position,
                            fx.rotation_degrees.to_radians(),
                            self.camera.pixels_per_unit / art.pixels_per_unit, 1.0)
                    });
                    if !drawn {
                        // Keep a visible death animation if optional source
                        // artwork is absent from a minimal native package.
                        self.shape(&ShipShape::Circle {
                            offset: Vec2::ZERO,
                            radius: fx.radius * (1.0 - seconds / 1.4).max(0.05),
                        }, Pose { position: fx.position, rotation_degrees: 0.0 },
                            0x75dbab);
                    }
                    beehive_shrinking += usize::from(drawn);
                } else {
                    // Source FinalExplosion begins only after the shrinking
                    // callback, not on the same frame as the lethal hit.
                    let progress = ((seconds - 1.4) / 0.4).clamp(0.0, 1.0);
                    self.shape(&ShipShape::Circle {
                        offset: Vec2::ZERO,
                        radius: fx.radius * (0.75 + 1.5 * progress),
                    }, Pose { position: fx.position, rotation_degrees: 0.0 },
                        if fx.side == 1 { 0xffca81 } else { 0xffa281 });
                    beehive_blasts += 1;
                    flashes_drawn += 1;
                }
                continue;
            }
            if fx.ship_type == 17 && seconds < 4.0 {
                if let Some(queen) = queen_explosion {
                    // Queen Explosion Body.anim fires Kill at 4s. Until
                    // that moment its four original sorted SpriteRenderers
                    // replace (not overlay) the ordinary ship corpse.
                    for clip in queen.clips.iter().take(4).flatten() {
                        let index = ((seconds * clip.frames_per_second).floor()
                            as usize).min(clip.frames.len() - 1);
                        let frame = &clip.frames[index];
                        queen_layers_drawn += usize::from(self.draw_sprite(
                            &frame.sprite, fx.position,
                            fx.rotation_degrees.to_radians(),
                            self.camera.pixels_per_unit / frame.pixels_per_unit, 1.0,
                        ));
                    }
                    continue;
                }
            }
            // QueenExplosionAnimation.Kill calls Remains.Place at 4s.
            // Its independent five-second source corpse clock starts then.
            let corpse_seconds = if fx.ship_type == 17 {
                (seconds - 4.0).max(0.0)
            } else { seconds };
            // Beacon, Fire Barge and HumanTarget have no source remains.
            // The Fire Barge's real physical explosion continues independently.
            let has_corpse = !matches!(fx.ship_type, 1 | 10 | 23);
            if has_corpse {
                let clip = authored_remains
                    .and_then(|atlas| atlas.clips.get(usize::from(fx.ship_type)))
                    .and_then(Option::as_ref);
                let original = clip.map(|clip| {
                    let frame = ((corpse_seconds * clip.frames_per_second).floor() as usize)
                        .min(clip.frames.len() - 1);
                    (frame, &clip.frames[frame])
                });
                let art = original.map(|(_, art)| art)
                    .or_else(|| source_ship_art()
                        .and_then(|atlas| atlas.sprites.get(usize::from(fx.ship_type)))
                        .and_then(Option::as_ref));
                let tinted = art.and_then(|art| art.recolor_mask.as_ref()
                    .and_then(|_| fx.color_rgb.map(|rgb| (art, rgb))))
                    .map(|(art, rgb)| {
                        if let Some((frame, _)) = original {
                            let key = (fx.ship_type, frame, rgb);
                            if !self.colored_ship_remains.contains_key(&key) {
                                // One-time color cache; never allow an old
                                // 128-ship multiplayer match to accumulate
                                // unbounded colored corpse images.
                                if self.colored_ship_remains.len() >= 256 {
                                    self.colored_ship_remains.clear();
                                }
                                self.colored_ship_remains.insert(
                                    key, Arc::new(art.recolored(rgb)),
                                );
                            }
                            Arc::clone(self.colored_ship_remains.get(&key)
                                .expect("installed source wreck recolor"))
                        } else {
                            let key = (fx.ship_type, rgb);
                            if !self.custom_ship_art.contains_key(&key) {
                                if self.custom_ship_art.len() >= 96 {
                                    self.custom_ship_art.clear();
                                }
                                self.custom_ship_art.insert(
                                    key, Arc::new(art.recolored(rgb)),
                                );
                            }
                            Arc::clone(self.custom_ship_art.get(&key)
                                .expect("installed fallback ship recolor"))
                        }
                    });
                let sprite_drawn = art.is_some_and(|art| {
                    let sprite = tinted.as_deref().unwrap_or(&art.sprite);
                    self.draw_sprite(sprite, fx.position,
                        fx.rotation_degrees.to_radians(),
                        self.camera.pixels_per_unit / art.pixels_per_unit,
                        // Source sprite animation is opaque until its
                        // real 5s removal; only fallback stills fade.
                        if original.is_some() { 1.0 }
                        else { 0.6 * (1.0 - corpse_seconds / 5.0).clamp(0.0, 1.0) })
                });
                if sprite_drawn && original.is_some() {
                    source_frames_drawn += 1;
                }
                if !sprite_drawn {
                    // Missing optional atlas should never erase the
                    // authoritative destruction marker.
                    self.cross(fx.position, fx.radius.min(4.0), 0x66717d);
                }
                remains_drawn += 1;
            }
            if seconds < 0.4 {
                let progress = seconds / 0.4;
                let radius = fx.radius * (0.75 + 1.5 * progress);
                self.shape(&ShipShape::Circle {
                    offset: Vec2::ZERO, radius,
                }, Pose { position: fx.position, rotation_degrees: 0.0 },
                if fx.side == 1 { 0xffca81 } else { 0xffa281 });
                flashes_drawn += 1;
            }
        }
        (remains_drawn, flashes_drawn, source_frames_drawn, queen_layers_drawn,
            beehive_shrinking, beehive_blasts)
    }

    pub fn size(&self) -> (usize, usize) { (self.width, self.height) }
    pub fn pixels(&self) -> &[u32] { &self.pixels }

    #[cfg(feature = "client")]
    pub(crate) fn draw_campaign_retreat_button(&mut self, rect: tactical_hud::HudRect, hovered: bool) {
        tactical_hud::draw_retreat_button(&mut self.pixels, self.width, rect, hovered);
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_battle_speed_button(&mut self, rect: tactical_hud::HudRect, speed: f64, hovered: bool) {
        tactical_hud::draw_speed_button(&mut self.pixels, self.width, rect, speed, hovered);
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_manual_fire_cursor(&mut self, x: f32, y: f32) -> bool {
        draw_manual_fire_cursor(&mut self.pixels, self.width, self.height, x, y)
    }

    /// Source FreePlay toggles the existing local fog renderer, not an
    /// independent visibility model. The caller authorizes the game mode.
    pub fn toggle_freeplay_fog(&mut self) -> bool {
        self.fog_override_off=!self.fog_override_off;
        // No old fading sight discs may survive a display-mode change.
        self.clear_fog_sight();
        !self.fog_override_off
    }

    /// Remote clients draw the host's authenticated physical snapshots
    /// through the EXACT SAME sprite atlas, pivot, PPU and rasterizer as
    /// local gameplay. Only pixels are produced; no shadow physics,
    /// collisions, policy state, or second ship asset definitions exist.
    #[cfg(feature = "client")]
    pub(super) fn begin_remote_art(
        &mut self, camera: NativeCamera, clock: VisualClock,
    ) -> (usize, usize, usize, usize) {
        self.camera = camera;
        self.sprite_raster_candidate_pixels = 0;
        self.sprite_axis_aligned_fast_draws = 0;
        self.sprite_raster_opaque_pixels = 0;
        self.sprite_raster_blended_pixels = 0;
        self.draw_map_background(clock)
    }

    #[cfg(feature = "client")]
    pub(super) fn remote_raster_counts(&self) -> (u64, u64, u64, u64) {
        (
            self.sprite_raster_candidate_pixels,
            self.sprite_axis_aligned_fast_draws,
            self.sprite_raster_opaque_pixels,
            self.sprite_raster_blended_pixels,
        )
    }

    #[cfg(feature = "client")]
    pub(super) fn remote_ship_recolor_cache_size(&self) -> usize {
        self.custom_ship_art.len() + self.animated_ship_art.len()
    }

    /// Render the exact source Carrier deck as a transparent post-pass
    /// over the recolored carrier sprite. Both local play and authenticated
    /// LAN use the same color matcher, static atlas and native rasterizer.
    fn draw_carrier_deck(
        &mut self, color: Option<[u8; 3]>, position: Vec2, radians: f32,
    ) -> bool {
        let Some(color) = color else { return false; };
        let index = if let Some(cached) = self.carrier_deck_match_cache.get(&color) {
            *cached
        } else {
            let match_index = carrier_deck_index(color);
            if self.carrier_deck_match_cache.len() >= 256 {
                self.carrier_deck_match_cache.clear();
            }
            self.carrier_deck_match_cache.insert(color, match_index);
            match_index
        };
        let Some(index) = index else { return false; };
        let Some(atlas) = source_carrier_decks() else { return false; };
        self.draw_sprite(
            &atlas.sprites[index], position, radians,
            self.camera.pixels_per_unit / atlas.pixels_per_unit, 1.0,
        )
    }

    pub(super) fn draw_ship_health_bar(
        &mut self, ship_type: u8, hull: Pose, health: f32, maximum: f32,
    ) -> bool {
        let Some(&[width, y, height]) = SHIP_HEALTH_BARS.get(usize::from(ship_type))
        else { return false; };
        if !health.is_finite() || !maximum.is_finite() || maximum <= 0.0 { return false; }
        static BAR_COLORS: OnceLock<[NativeSprite; 4]> = OnceLock::new();
        let [empty, good, medium, bad] = BAR_COLORS.get_or_init(|| [
            [255, 255, 255, 255], [35, 165, 90, 255],
            [248, 236, 13, 255], [242, 63, 67, 255],
        ].map(|rgba| NativeSprite::new(1, 1, rgba.to_vec())));
        let fraction = (health / maximum).clamp(0.0, 1.0);
        let fill = if fraction > 0.5 { good } else if fraction > 0.25 { medium } else { bad };
        let angle = hull.rotation_degrees.to_radians();
        let ppu = self.camera.pixels_per_unit;
        let mut drawn = false;
        // Draw the two adjoining sections directly instead of overwriting
        // most of the white background again for every healthy ship.
        if fraction < 1.0 {
            drawn |= self.draw_scaled_sprite(
                empty, hull.transform_point(Vec2::new(width * fraction * 0.5, y)),
                angle, width * (1.0 - fraction) * ppu, height * ppu, 1.0,
            );
        }
        if fraction > 0.0 {
            drawn |= self.draw_scaled_sprite(
                fill, hull.transform_point(Vec2::new(width * (fraction - 1.0) * 0.5, y)),
                angle, width * fraction * ppu, height * ppu, 1.0,
            );
        }
        drawn
    }

    fn eye_pupil_sprite(sprite: &NativeSprite, aiming: bool) -> &NativeSprite {
        if !aiming { return sprite; }
        static AIMING: OnceLock<NativeSprite> = OnceLock::new();
        AIMING.get_or_init(|| sprite.with_tint([242, 63, 67]))
    }

    pub(super) fn draw_attack_target_marker(&mut self, hull: Pose, age: f32) -> bool {
        if !age.is_finite() || !(0.0..bees_gameplay::level_events::PLAYER_ATTACK_MARKER_SECONDS).contains(&age) {
            return false;
        }
        let frame = (age * 2.0).floor() as usize % 2;
        if let Some(art) = source_ship_effects().and_then(|atlas| atlas.sprites[3 + frame].as_ref()) {
            return self.draw_sprite(
                &art.sprite, hull.position, hull.rotation_degrees.to_radians(),
                self.camera.pixels_per_unit * 0.5 / art.pixels_per_unit, 1.0,
            );
        }
        let (x, y) = self.project(hull.position);
        let radius = if frame == 0 { 11.0 } else { 9.0 };
        if x + radius < 0.0 || y + radius < 0.0 ||
            x - radius >= self.width as f32 || y - radius >= self.height as f32
        {
            return false;
        }
        self.line(x - radius, y, x, y - radius, 0xffba6d);
        self.line(x, y - radius, x + radius, y, 0xffba6d);
        self.line(x + radius, y, x, y + radius, 0xffba6d);
        self.line(x, y + radius, x - radius, y, 0xffba6d);
        true
    }

    pub(super) fn draw_weapon_targeting_marker(&mut self, point: Vec2) -> bool {
        let Some(art) = source_ship_effects().and_then(|atlas| atlas.sprites[1].as_ref())
        else { return false; };
        // Targeting Marker.prefab uses a unit-scale, red-orange circle.
        static MARKER: OnceLock<NativeSprite> = OnceLock::new();
        let sprite = MARKER.get_or_init(|| art.sprite.with_tint([255, 25, 0]));
        self.draw_sprite(sprite, point, 0.0, self.camera.pixels_per_unit / art.pixels_per_unit, 1.0)
    }

    /// The Crown and four Queen Eyes rotate around independent weapon mounts.
    /// The authored poses also keep older LAN snapshots visually intact.
    fn draw_queen_parts(&mut self, hull: Pose, mounts: Option<WeaponMountPoses>, aiming_eyes: u8) -> usize {
        let Some(parts) = source_queen_parts() else { return 0; };
        const SOURCE_MOUNTS: [[f32; 3]; 5] = [
            [0.0, 54.0, 0.0],
            [-65.29, 47.06, 0.0],
            [-59.2, 12.4, 0.0],
            [65.6, 46.8, 0.0],
            [59.2, 12.4, 0.0],
        ];
        let mounts = mounts.unwrap_or([None; 5]);
        let mut drawn = 0;
        for (slot, (pose, fallback)) in mounts.into_iter().zip(SOURCE_MOUNTS).enumerate() {
            let [x, y, angle] = pose.filter(|pose| pose.iter().all(|value| value.is_finite()))
                .unwrap_or(fallback);
            let mount = Pose {
                position: hull.transform_point(Vec2::new(x, y)),
                rotation_degrees: hull.rotation_degrees + angle,
            };
            let radians = mount.rotation_degrees.to_radians();
            let is_eye = slot != 0;
            let scale = if is_eye { 1.1 } else { 1.0 };
            if let Some(art) = parts.sprites[usize::from(is_eye)].as_ref() {
                drawn += usize::from(self.draw_sprite(
                    &art.sprite, mount.position, radians,
                    self.camera.pixels_per_unit * scale / art.pixels_per_unit, 1.0,
                ));
            }
            if is_eye {
                if let Some(art) = parts.sprites[2].as_ref() {
                    let point = mount.transform_point(Vec2::new(0.0, 3.0 * scale));
                    drawn += usize::from(self.draw_sprite(
                        Self::eye_pupil_sprite(&art.sprite, aiming_eyes & (1 << slot) != 0),
                        point, radians, self.camera.pixels_per_unit * 2.0 * scale / art.pixels_per_unit, 1.0,
                    ));
                }
            }
        }
        drawn
    }

    fn draw_striker_carried_bomb(&mut self, hull: Pose) -> bool {
        // Carried Striker Bomb uses the second sprite in the projectile clip
        // as a static attachment, underneath the hull at local y = -1.35.
        let Some(art) = source_projectile_art().and_then(|atlas| atlas.sprites[12].as_ref())
        else { return false; };
        let Some(sprite) = art.frames.get(1) else { return false; };
        self.draw_sprite(
            sprite, hull.transform_point(Vec2::new(0.0, -1.35)), hull.rotation_degrees.to_radians(),
            self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
        )
    }

    /// The source Barge prefab owns three independent presentation clips:
    /// wind-up (0), active rush (1), and a charge-image trail (2). Phase
    /// and elapsed time always come from the real CombatWorld. The trail
    /// runs its authentic 0.8 second clip and 0.25 second downward shifts.
    /// This is a post-pass on the ordinary (recolored) ship sprite.
    fn draw_barge_charge_effect(
        &mut self, phase: Option<(u8, f32)>, color: Option<[u8; 3]>,
        position: Vec2, radians: f32,
    ) -> usize {
        let Some((phase, elapsed)) = phase.filter(|(phase, seconds)|
            matches!(phase, 1 | 2) && seconds.is_finite() && *seconds >= 0.0)
        else { return 0; };
        let Some(atlas) = source_ship_animation_art() else { return 0; };
        let main_variant = usize::from(phase - 1);
        let mut drawn = 0;
        for variant in [main_variant, 2usize] {
            if variant == 2 && (phase != 2 || elapsed >= 0.8) {
                continue;
            }
            let Some(clip) = atlas.clips.get(variant).and_then(Option::as_ref) else {
                continue;
            };
            let frame = ((elapsed * clip.frames_per_second).floor() as usize)
                % clip.frames.len();
            let art = &clip.frames[frame];
            let recolored = color.filter(|_| art.recolor_mask.is_some()).map(|rgb| {
                let key = (0, variant as u8, frame, rgb);
                if !self.animated_ship_art.contains_key(&key) {
                    if self.animated_ship_art.len() >= 512 {
                        self.animated_ship_art.clear();
                    }
                    self.animated_ship_art.insert(key, Arc::new(art.recolored(rgb)));
                }
                Arc::clone(self.animated_ship_art.get(&key)
                    .expect("installed source Barge animation recolor"))
            });
            // Original child transforms: loading (0,0), charge (0,-1.5),
            // charge-image (0,-1.5) with -0.35 each 0.25 scaled seconds.
            let offset = if phase == 1 { 0.0 }
                else if variant == 2 {
                    1.5 + 0.35 * (elapsed / 0.25).floor()
                } else { 1.5 };
            let point = position + Vec2::new(
                offset * radians.sin(), -offset * radians.cos(),
            );
            let sprite = recolored.as_deref().unwrap_or(&art.sprite);
            drawn += usize::from(self.draw_sprite(
                sprite, point, radians,
                self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
            ));
        }
        if phase == 2 {
            // Barge.prefab owns four Charge Rocket Flare children, each
            // at one of these source offsets, all with a looping 2 FPS
            // sprite clip. No particle system or secondary timer exists.
            if let Some(clip) = atlas.clips.get(3).and_then(Option::as_ref) {
                let frame = ((elapsed * clip.frames_per_second).floor() as usize)
                    % clip.frames.len();
                let art = &clip.frames[frame];
                let tinted = color.filter(|_| art.recolor_mask.is_some()).map(|rgb| {
                    let key = (0, 3, frame, rgb);
                    if !self.animated_ship_art.contains_key(&key) {
                        if self.animated_ship_art.len() >= 512 {
                            self.animated_ship_art.clear();
                        }
                        self.animated_ship_art.insert(key, Arc::new(art.recolored(rgb)));
                    }
                    Arc::clone(self.animated_ship_art.get(&key)
                        .expect("installed source Barge flare color"))
                });
                let sprite = tinted.as_deref().unwrap_or(&art.sprite);
                let (sin, cos) = radians.sin_cos();
                for x in [-5.55_f32, -2.45, 2.45, 5.55] {
                    let y = -4.75_f32;
                    let point = position + Vec2::new(
                        x * cos - y * sin, x * sin + y * cos,
                    );
                    drawn += usize::from(self.draw_sprite(
                        sprite, point, radians,
                        self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
                    ));
                }
            }
        }
        drawn
    }

    fn draw_rocket_flares(
        &mut self, ship_type: u8, motion: Option<(u8, f32)>, point: Vec2,
        radians: f32, foreground: bool,
    ) -> usize {
        let Some((bank, seconds)) = motion.filter(|(bank, seconds)|
            *bank <= 2 && seconds.is_finite() && *seconds >= 0.0
        ) else { return 0; };
        let Some(atlas) = source_ship_animation_art() else { return 0; };
        let (center, sides, turn_only) = rocket_flare_layout(ship_type);
        let (sin, cos) = radians.sin_cos();
        let can_draw_sides = bank != 0 || !turn_only;
        let mounts = center.iter().map(|mount| (mount, 1.0))
            .chain(sides.iter().filter(|_| can_draw_sides && bank != 2).map(|mount| (mount, 1.0)))
            .chain(sides.iter().filter(|_| can_draw_sides && bank != 1).map(|mount| (mount, -1.0)));
        let mut draws = 0;
        for (mount, mirror) in mounts.filter(|(mount, _)| mount.foreground == foreground) {
            let key = mount.clip_ship * SOURCE_SHIP_ANIMATION_VARIANTS + mount.variant;
            let Some(clip) = atlas.clips[key].as_ref() else { continue; };
            let frame = (seconds * clip.frames_per_second).floor() as usize % clip.frames.len();
            let art = &clip.frames[frame];
            let x = mount.x * mirror;
            let position = point + Vec2::new(x * cos - mount.y * sin, x * sin + mount.y * cos);
            draws += usize::from(self.draw_sprite(
                &art.sprite, position, radians + (mount.angle * mirror).to_radians(),
                self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
            ));
        }
        draws
    }

    fn draw_weapon_mount_art(
        &mut self, ship_type: u8, mounts: Option<WeaponMountPoses>, hull: Pose,
        color_rgb: Option<[u8; 3]>, seconds: f32, foreground: bool, aiming_eyes: u8,
    ) -> usize {
        let (Some(mounts), Some(layout)) = (mounts, weapon_mount_layout(ship_type))
        else { return 0; };
        if layout.foreground != foreground { return 0; }
        let key = usize::from(ship_type) * SOURCE_SHIP_ANIMATION_VARIANTS + WEAPON_MOUNT_ANIMATION_VARIANT;
        let Some(clip) = source_ship_animation_art().and_then(|atlas| atlas.clips[key].as_ref())
        else { return 0; };
        let frame = (seconds * clip.frames_per_second).floor() as usize % clip.frames.len();
        let art = &clip.frames[frame];
        let tinted = color_rgb.filter(|_| art.recolor_mask.is_some()).map(|rgb| {
            let key = (ship_type, WEAPON_MOUNT_ANIMATION_VARIANT as u8, frame, rgb);
            if !self.animated_ship_art.contains_key(&key) {
                if self.animated_ship_art.len() >= 512 {
                    self.animated_ship_art.clear();
                }
                self.animated_ship_art.insert(key, Arc::new(art.recolored(rgb)));
            }
            Arc::clone(&self.animated_ship_art[&key])
        });
        let sprite = if matches!(ship_type, 15 | 21) {
            Self::eye_pupil_sprite(&art.sprite, aiming_eyes & 1 != 0)
        } else {
            tinted.as_deref().unwrap_or(&art.sprite)
        };
        let scale = self.camera.pixels_per_unit * layout.scale / art.pixels_per_unit;
        let barrels = layout.barrel_offset.map_or([0.0, 0.0], |x| [-x, x]);
        let barrel_count = 1 + usize::from(layout.barrel_offset.is_some());
        let mut draws = 0;
        for [x, y, angle] in mounts.into_iter().take(layout.slots).flatten() {
            if !x.is_finite() || !y.is_finite() || !angle.is_finite() { continue; }
            let mount = Pose {
                position: hull.transform_point(Vec2::new(x, y)),
                rotation_degrees: hull.rotation_degrees + angle,
            };
            for &x in &barrels[..barrel_count] {
                draws += usize::from(self.draw_sprite(
                    sprite, mount.transform_point(Vec2::new(x, layout.y)),
                    mount.rotation_degrees.to_radians(), scale, 1.0,
                ));
            }
        }
        draws
    }

    fn draw_weapon_charge_art(
        &mut self, ship_type: u8, seconds: Option<f32>, position: Vec2, radians: f32,
        foreground: bool,
    ) -> bool {
        // Flagship's charge is above its hull. Leafcutter's builder is below it.
        let y = match (ship_type, foreground) {
            (11, true) => 1.9,
            (16, false) => 3.35,
            _ => return false,
        };
        let Some(seconds) = seconds.filter(|s| s.is_finite() && *s >= 0.0) else { return false; };
        let key = usize::from(ship_type) * SOURCE_SHIP_ANIMATION_VARIANTS + WEAPON_CHARGE_ANIMATION_VARIANT;
        let Some(clip) = source_ship_animation_art().and_then(|atlas| atlas.clips[key].as_ref())
        else { return false; };
        let frame = (seconds * clip.frames_per_second).floor() as usize;
        let Some(art) = clip.frames.get(frame) else { return false; };
        let position = position + Vec2::new(-y * radians.sin(), y * radians.cos());
        self.draw_sprite(
            &art.sprite, position, radians, self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
        )
    }

    #[cfg(feature = "client")]
    pub(super) fn remote_ship_art(&mut self, draw: RemoteShipArt) -> Option<RemoteShipArtDraws> {
        let RemoteShipArt {
            ship_type, pose, color_rgb, animation, barge_charge, beacon_alert,
            mut rocket_flares, weapon_charge, mounts, seconds, striker_loaded, aiming_eyes,
        } = draw;
        let point = pose.position;
        // Authenticated host packets select a presentation clip only for
        // already visible ships. Both local and remote use the *same*
        // native original-art decoder and exact source squad recolor mask.
        let animated = animation.and_then(|phase| source_ship_animation_frame(ship_type, phase));
        let Some(art) = animated
            .map(|(clip, _, frame)| &clip.frames[frame])
            .or_else(|| (ship_type == bees_sim::ship_assets::BEACON_TYPE && beacon_alert)
                .then(source_beacon_enemy_art)
                .flatten()
                .and_then(|atlas| atlas.sprites.first())
                .and_then(Option::as_ref))
            .or_else(|| source_ship_art()
                .and_then(|atlas| atlas.sprites.get(usize::from(ship_type)))
                .and_then(Option::as_ref))
        else { return None };
        let recolored = color_rgb.filter(|_| art.recolor_mask.is_some())
            .map(|rgb| {
                if let Some((_, variant, frame)) = animated {
                    let key = (ship_type, variant, frame, rgb);
                    if !self.animated_ship_art.contains_key(&key) {
                        if self.animated_ship_art.len() >= 512 {
                            self.animated_ship_art.clear();
                        }
                        self.animated_ship_art.insert(
                            key, Arc::new(art.recolored(rgb)),
                        );
                    }
                    Arc::clone(self.animated_ship_art.get(&key)
                        .expect("installed animated native squad recolor"))
                } else {
                    let key = (ship_type + if beacon_alert { 64 } else { 0 }, rgb);
                    if !self.custom_ship_art.contains_key(&key) {
                        if self.custom_ship_art.len() >= 96 {
                            self.custom_ship_art.clear();
                        }
                        self.custom_ship_art.insert(
                            key, Arc::new(art.recolored(rgb)),
                        );
                    }
                    Arc::clone(self.custom_ship_art.get(&key)
                        .expect("installed static native squad recolor"))
                }
            });
        let sprite = recolored.as_deref().unwrap_or(&art.sprite);
        let radians = pose.rotation_degrees.to_radians();
        if ship_type == 0 && barge_charge.is_some_and(|(phase, _)| phase == 2) {
            rocket_flares = None;
        }
        let behind = self.draw_rocket_flares(ship_type, rocket_flares, point, radians, false);
        let charge_behind = self.draw_weapon_charge_art(ship_type, weapon_charge, point, radians, false);
        let mounts_behind = self.draw_weapon_mount_art(ship_type, mounts, pose, color_rgb, seconds, false, aiming_eyes);
        let striker_carried_bomb = ship_type == 19 && striker_loaded && self.draw_striker_carried_bomb(pose);
        let hull = self.draw_sprite(
            sprite, point, radians,
            self.camera.pixels_per_unit / art.pixels_per_unit, 1.0,
        );
        Some(RemoteShipArtDraws {
            hull,
            animated_hull: hull && animated.is_some(),
            carrier_deck: hull && ship_type == 5 && self.draw_carrier_deck(color_rgb, point, radians),
            barge_charge: if hull && ship_type == 0 {
                self.draw_barge_charge_effect(barge_charge, color_rgb, point, radians)
            } else { 0 },
            queen_parts: if ship_type == 17 { self.draw_queen_parts(pose, mounts, aiming_eyes) }
            else { 0 },
            rocket_flares: behind + self.draw_rocket_flares(ship_type, rocket_flares, point, radians, true),
            weapon_mounts: mounts_behind + self.draw_weapon_mount_art(
                ship_type, mounts, pose, color_rgb, seconds, true, aiming_eyes,
            ),
            striker_carried_bomb,
            weapon_charge: charge_behind ||
                self.draw_weapon_charge_art(ship_type, weapon_charge, point, radians, true),
        })
    }

    #[cfg(feature = "client")]
    pub(super) fn remote_projectile_art(
        &mut self, shot_type: u8, point: Vec2, rotation_degrees: f32,
        elapsed_seconds: f32, beam_half_extents: Option<Vec2>, beam_color: Option<[u8; 3]>,
    ) -> bool {
        let Some(art) = source_projectile_art()
            .and_then(|atlas| atlas.sprites.get(usize::from(shot_type)))
            .and_then(Option::as_ref)
        else { return false };
        self.draw_projectile_sprite(art, shot_type, point, rotation_degrees,
            elapsed_seconds, beam_half_extents, beam_color)
    }

    fn draw_projectile_sprite(
        &mut self, art: &SourceProjectileArt, kind: u8, position: Vec2,
        rotation_degrees: f32, age: f32, beam_half_extents: Option<Vec2>, beam_color: Option<[u8; 3]>,
    ) -> bool {
        let frame = art.frame_index(age);
        let sprite = &art.frames[frame];
        let screen_scale = self.camera.pixels_per_unit;
        if kind == 8 {
            let Some(extents) = beam_half_extents.filter(|value|
                value.is_finite() && value.x > 0.0 && value.y > 0.0)
                else { return false };
            let scale_x = 2.0 * extents.x * screen_scale / sprite.width as f32;
            let scale_y = 2.0 * extents.y * screen_scale / sprite.height as f32;
            let tinted = beam_color.filter(|&rgb| rgb != [255, 255, 255]).map(|rgb| {
                let key = (frame, rgb);
                if self.tinted_beam_frames.len() >= 256 && !self.tinted_beam_frames.contains_key(&key) {
                    self.tinted_beam_frames.clear();
                }
                Arc::clone(self.tinted_beam_frames.entry(key)
                    .or_insert_with(|| Arc::new(sprite.with_tint(rgb))))
            });
            return self.draw_scaled_sprite(tinted.as_deref().unwrap_or(sprite),
                position, rotation_degrees.to_radians(), scale_x, scale_y, 1.0);
        }
        self.draw_sprite(sprite, position, rotation_degrees.to_radians(),
            screen_scale / art.pixels_per_unit, 1.0)
    }

    /// Source collision-asteroid and fragment art share atlas identity,
    /// pivot, physical scale and the authoritative fragment opacity.
    pub(super) fn draw_asteroid_art(
        &mut self, prefab: u8, point: Vec2, rotation_degrees: f32, opacity: f32,
        cracked: bool,
    ) -> bool {
        let Some(art) = (if cracked {
            asteroid_sprite(source_cracked_asteroid_art(), prefab)
        } else { None }).or_else(|| asteroid_sprite(source_asteroid_art(), prefab))
        else { return false };
        self.draw_sprite(
            &art.sprite, point, rotation_degrees.to_radians(),
            self.camera.pixels_per_unit / art.pixels_per_unit, opacity,
        )
    }

    pub(super) fn draw_mining_asteroid_art(&mut self, prefab: u8, point: Vec2,
        rotation_degrees: f32) -> bool {
        let Some(art) = asteroid_sprite(source_mining_asteroid_art(), prefab) else { return false };
        self.draw_sprite(&art.sprite, point, rotation_degrees.to_radians(),
            self.camera.pixels_per_unit / art.pixels_per_unit, 1.0)
    }

    /// Draw the original fragment fallback only when texture art is not
    /// available. This is render-only; no client-side fragment motion.
    pub(super) fn draw_asteroid_piece(&mut self, prefab: u8, pose: Pose,
        opacity: f32) -> bool {
        if !opacity.is_finite() || opacity <= 0.0 { return false; }
        if let Some(art) = asteroid_sprite(source_asteroid_piece_art(), prefab) {
            if self.draw_sprite(&art.sprite, pose.position, pose.rotation_degrees.to_radians(),
                self.camera.pixels_per_unit / art.pixels_per_unit, opacity.clamp(0.0, 1.0)) {
                return true;
            }
        }
        let c = (opacity.clamp(0.0, 1.0) * 160.0) as u32;
        self.cross(pose.position, 1.0, c * 0x010101);
        false
    }

    /// Draw the source Forest composite in obstacle-local coordinates.
    pub(super) fn draw_terrain_art(&mut self, visual: u8, pose: Pose) -> Option<usize> {
        if visual != 1 { return None; }
        let atlas = source_terrain_art()?;
        let layers = source_terrain_layers()?;
        if layers.iter().any(|(index, _)| atlas.sprites[*index].is_none()) { return None; }
        let mut drawn = 0;
        for (index, layer) in layers {
            let art = atlas.sprites[*index].as_ref().expect("validated terrain atlas");
            let position = pose.transform_point(Vec2::new(layer.position[0], layer.position[1]));
            let local_angle = 2.0 * layer.rotation[2].atan2(layer.rotation[3]);
            drawn += usize::from(self.draw_sprite(&art.sprite, position,
                pose.rotation_degrees.to_radians() + local_angle,
                self.camera.pixels_per_unit / art.pixels_per_unit, 1.0));
        }
        Some(drawn)
    }

    /// A rotation-independent bound around the actual fragment sprite.
    /// Used for viewport admission; the rasterizer performs exact clipping.
    pub(super) fn asteroid_piece_radius(prefab: u8) -> f32 {
        asteroid_sprite(source_asteroid_piece_art(), prefab).map_or(1.0, |art| {
            let width = art.sprite.width as f32;
            let height = art.sprite.height as f32;
            (width * width + height * height).sqrt() * 0.5 / art.pixels_per_unit
        })
    }

    /// Resize presentation storage only. Preserve camera world scale and
    /// center, so exposing more pixels shows more of the same battlefield.
    /// Never allocate a new simulation or touch the authoritative world.
    pub fn resize(&mut self, width: usize, height: usize) -> io::Result<bool> {
        if width == self.width && height == self.height { return Ok(false); }
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid viewport size"));
        }
        self.pixels.resize(width * height, 0);
        if !self.fog_coverage.is_empty() {
            self.fog_coverage.resize(width * height, 0);
        }
        self.width = width;
        self.height = height;
        self.selection_box = None;
        if tactical_hud::shooting_rect(width, height, 0).is_none() {
            self.show_shooting_menu = false;
        }
        Ok(true)
    }

    /// The same coordinate frame used by drawing and click/drag navigation.
    /// Returns None when the overview is hidden or the window is too small.
    pub fn minimap_world_at(&self, bounds: Aabb, x: f32, y: f32) -> Option<Vec2> {
        if self.show_shooting_menu || self.opening_hud_locked { return None; }
        self.show_minimap.then(|| MiniMapLayout::new(self.width, self.height, bounds))
            .flatten()?.world_at(x, y)
    }

    pub(crate) fn minimap_toggle_at(&self, bounds: Aabb, x: f32, y: f32) -> bool {
        !self.show_shooting_menu && !self.opening_hud_locked &&
            MiniMapLayout::new(self.width, self.height, bounds)
                .is_some_and(|layout| layout.toggle_rect().contains(x, y))
    }

    /// UI-only action hit-test; the client converts intent into the exact
    /// same typed player inputs used by keyboard shortcuts and replay.
    pub fn tactical_action_at(
        &mut self, view: &NativeRenderWorldView<'_>, x: f32, y: f32,
    ) -> Option<super::HudAction> {
        if !self.squad_action_box_enabled_for(view) || self.show_shooting_menu ||
            self.opening_hud_locked || self.spectator_mode { return None; }
        let action = tactical_hud::hit(self.width, self.height, x, y)?;
        let available = match action {
            super::HudAction::SelectAll => true,
            super::HudAction::Beacon => self.selection_has_beacon_enabled_scout(view),
            _ => !self.selection.squads().is_empty(),
        };
        available.then_some(action)
    }

    pub fn set_squad_action_box_enabled(&mut self, enabled: bool) {
        self.squad_action_box_enabled = enabled;
    }

    fn squad_action_box_enabled_for(&mut self, view: &NativeRenderWorldView<'_>) -> bool {
        if view.campaign_dialogue.is_some_and(|(_, cue)|
            cue == bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipBriefingComplete)
        {
            self.squad_action_box_unlock = Some((view.world_id, view.episode_revision));
        }
        self.squad_action_box_enabled || self.squad_action_box_unlock ==
            Some((view.world_id, view.episode_revision))
    }

    pub(crate) fn selection_has_beacon_enabled_scout(&self, view: &NativeRenderWorldView<'_>) -> bool {
        self.selection.squads().iter().copied().any(|owner|
            view.is_local_player_squad(owner) && view.squad_has_beacon_enabled_scout(owner))
    }

    fn squad_tab_label(
        number: u32, ship_type: u8, ships: usize, source_name: Option<&str>,
    ) -> String {
        let key = if number == 10 { 0 } else { number };
        let class_name = Self::source_ship_catalog().by_type(ship_type)
            .map_or("Unknown", |asset| asset.name.as_str());
        let name = source_name.filter(|name| !name.trim().is_empty())
            .unwrap_or(class_name);
        let label = format!("{key}: {name} / {ships} ships");
        text::fit(&label, 212).to_owned()
    }

    /// The original 1..0 shortcuts remain physical keyboard bindings,
    /// but additional genuine numbered squads also need clickable tabs.
    fn squad_tab_capacity(&self) -> usize {
        (0..64).take_while(|&row| tactical_hud::squad_tab_rect(
            self.width, self.height, row, text::HEIGHT, 0,
        ).is_some()).count()
    }

    fn squad_tab_count(&self, view: &NativeRenderWorldView<'_>) -> usize {
        view.roster.source_order().iter().filter(|&&owner|
            view.is_local_player_squad(owner) &&
            view.roster.get(owner).is_some_and(|squad|
                squad.source_hotkey_number.is_some() &&
                squad.members.first().is_some_and(|&id|
                    view.combat.ship(id).is_some()))
        ).count()
    }

    pub fn reset_squad_tab_view(&mut self) {
        self.squad_tab_offset = 0;
    }

    /// Reveal an exact source squad selected through the keyboard, without
    /// maintaining a separate mutable squad list in the window.
    pub fn reveal_squad_tab(
        &mut self, view: &NativeRenderWorldView<'_>,
        target: bees_hivemind::session::SquadLifetime,
    ) {
        let visible = self.squad_tab_capacity();
        if visible == 0 { return; }
        let mut index = 0usize;
        for &owner in view.roster.source_order() {
            let Some(squad) = view.roster.get(owner) else { continue };
            if squad.source_hotkey_number.is_none() ||
                !view.is_local_player_squad(owner) ||
                !squad.members.first().is_some_and(|&id|
                    view.combat.ship(id).is_some()) {
                continue;
            }
            if owner == target {
                if index < self.squad_tab_offset {
                    self.squad_tab_offset = index;
                } else if index >= self.squad_tab_offset.saturating_add(visible) {
                    self.squad_tab_offset = index + 1 - visible;
                }
                return;
            }
            index += 1;
        }
    }

    /// Returns true only when the mouse wheel was consumed by a genuine,
    /// overflowing squad strip. World cameras retain their existing zoom
    /// behavior elsewhere and on small squad rosters.
    pub fn scroll_squad_tabs(
        &mut self, view: &NativeRenderWorldView<'_>, x: f32, y: f32, vertical: f32,
    ) -> bool {
        if !vertical.is_finite() || vertical == 0.0 ||
            x < 9.0 || x > 240.0 || y < 10.0 || y >= self.height as f32 / 2.0 {
            return false;
        }
        let visible = self.squad_tab_capacity();
        let maximum = self.squad_tab_count(view).saturating_sub(visible);
        if visible == 0 || maximum == 0 { return false; }
        self.squad_tab_offset = if vertical > 0.0 {
            self.squad_tab_offset.saturating_sub(vertical.ceil() as usize)
        } else {
            self.squad_tab_offset.saturating_add((-vertical).ceil() as usize)
                .min(maximum)
        };
        true
    }

    /// Pick a live, user-controllable source squad by the exact tab drawn in
    /// this same render frame, not from a guessed row/squad index.
    pub fn squad_tab_at(&self, view: &NativeRenderWorldView<'_>,
        x: f32, y: f32,
    ) -> Option<bees_hivemind::session::SquadLifetime> {
        if self.show_shooting_menu { return None; }
        let visible = self.squad_tab_capacity();
        let mut row = 0usize;
        let mut skipped = 0usize;
        for &owner in view.roster.source_order() {
            let Some(squad) = view.roster.get(owner) else { continue };
            let Some(number) = squad.source_hotkey_number else { continue };
            if !view.is_local_player_squad(owner) {
                continue;
            }
            let Some(&ship_id) = squad.members.first() else { continue };
            let Some(ship) = view.combat.ship(ship_id) else { continue };
            if skipped < self.squad_tab_offset {
                skipped += 1;
                continue;
            }
            let label = Self::squad_tab_label(
                number, ship.ship_type, squad.members.len(),
                squad.source_name.as_deref());
            let rect = tactical_hud::squad_tab_rect(
                self.width, self.height, row, text::HEIGHT,
                text::width(&label, 1))?;
            if rect.contains(x, y) { return Some(owner); }
            row += 1;
            if row == visible { break; }
        }
        None
    }

    pub fn shooting_strategy_at(&self, x: f32, y: f32) -> Option<u8> {
        if !self.show_shooting_menu { return None; }
        tactical_hud::shooting_hit(self.width, self.height, x, y)
    }

    fn clear_fog_sight(&mut self) {
        self.fog_sight.clear();
        self.fog_sight_frame = None;
        self.fog_visibility.get_mut().take();
    }

    fn advance_fog_sight(&mut self, frame: FogVisibilityFrame, dt: f32,
        combat: &CombatWorld, roster: &NativeSquadRoster, authority: &dyn NativePlayerAuthority,
    ) {
        if self.fog_override_off || !authority.player_fog_of_war_enabled() {
            self.clear_fog_sight();
            return;
        }
        if self.fog_sight_frame == Some(frame) { return; }
        if self.fog_sight_frame.is_none_or(|previous|
            previous.context != frame.context || frame.tick < previous.tick)
        {
            self.clear_fog_sight();
        }
        if let Some(side) = frame.context.2 {
            self.fog_sight.advance(frame.tick, dt, combat, |ship_id|
                player_fog_source_radius(roster, authority, side, ship_id));
            let counts = self.fog_visibility_measurements.get_mut();
            counts.sight_updates += 1;
            counts.fading_source_updates += self.fog_sight.fading_count() as u64;
        }
        self.fog_sight_frame = Some(frame);
        self.fog_visibility.get_mut().take();
    }

    fn displays_player_fog(&self, view: &NativeRenderWorldView<'_>) -> bool {
        !self.fog_override_off && !self.pluto_finale_reveal &&
            view.player_authority.player_fog_of_war_enabled()
    }

    /// UI-only hit testing must not choose a ship or obstacle hidden by
    /// the source fog mask. The world continues simulating every entity.
    fn fog_visible_at(&self, view: &NativeRenderWorldView<'_>, point: Vec2) -> bool {
        if !self.displays_player_fog(view) { return true; }
        if !point.is_finite() { return false; }
        let frame = FogVisibilityFrame::for_view(view);
        let mut cache = self.fog_visibility.borrow_mut();
        let mut counts = self.fog_visibility_measurements.get();
        if cache.as_ref().is_none_or(|(previous, _)| *previous != frame) {
            let started = std::time::Instant::now();
            let circles = if self.fog_sight_frame == Some(frame) {
                self.fog_sight.circles(view.tick, view.fixed_step_seconds).collect()
            } else {
                let mut circles = view.combat.render_ships().filter_map(|(ship, body)| {
                    let radius = player_fog_source_radius(
                        view.roster, view.player_authority, frame.context.2?, ship.entity_id,
                    )?;
                    Some((body.motion.position, radius))
                }).collect::<Vec<_>>();
                if self.fog_sight_frame.is_some_and(|previous|
                    previous.context == frame.context && previous.tick <= frame.tick)
                {
                    circles.extend(self.fog_sight.fading_circles(view.tick, view.fixed_step_seconds));
                }
                circles
            };
            let visibility = FogVisibility::new(circles);
            counts.views_built += 1;
            counts.indexed_sources += visibility.indexed_sources();
            counts.build_wall_seconds += started.elapsed().as_secs_f64();
            *cache = Some((frame, visibility));
        }
        let probe = cache.as_ref().expect("fog visibility for the current frame").1.probe(point);
        counts.queries += 1;
        counts.grid_queries += u64::from(probe.used_grid);
        counts.candidate_checks += probe.candidates;
        self.fog_visibility_measurements.set(counts);
        probe.covered
    }

    #[cfg(feature = "client")]
    pub(crate) fn fog_query_measurements(&self) -> serde_json::Value {
        serde_json::json!(self.fog_visibility_measurements.get())
    }

    /// Rasterize overlapping source sight discs into one reusable screen
    /// mask. Each observer costs one square root per covered scanline, not
    /// one geometry test for every pixel or other ship. No fog work happens
    /// in the headless simulation or in levels whose source disables fog.
    /// The inexpensive fast path for a source mask covering all four
    /// viewport corners. Only one fully covering disc is needed; unions
    /// of smaller discs take the regular stencil path.
    fn fog_covers_viewport(&self, position: Vec2, source_radius: f32) -> bool {
        let radius = source_radius * self.camera.pixels_per_unit;
        if !radius.is_finite() || radius <= 0.0 { return false; }
        let (x, y) = self.project(position);
        if !x.is_finite() || !y.is_finite() { return false; }
        let dx = x.abs().max((self.width as f32 - x).abs());
        let dy = y.abs().max((self.height as f32 - y).abs());
        radius * radius >= dx * dx + dy * dy
    }

    /// Fill only visible scanline intervals. Keeping this helper free of
    /// renderer borrows allows iterating the reusable live-source map
    /// without allocating/copying it into a second visual registry.
    pub(super) fn reveal_fog_circle(
        stencil: &mut [u8], camera: NativeCamera, width: usize, height: usize,
        position: Vec2, source_radius: f32,
    ) {
        let radius = source_radius * camera.pixels_per_unit;
        if !radius.is_finite() || radius <= 0.0 { return; }
        let cx = (position.x - camera.center.x) * camera.pixels_per_unit + width as f32 * 0.5;
        let cy = (camera.center.y - position.y) * camera.pixels_per_unit + height as f32 * 0.5;
        if !cx.is_finite() || !cy.is_finite() ||
            cx + radius < 0.0 || cx - radius >= width as f32 ||
            cy + radius < 0.0 || cy - radius >= height as f32 {
            return;
        }
        let first_y = (cy - radius).floor().max(0.0) as usize;
        let last_y = (cy + radius).ceil().min(height as f32 - 1.0) as usize;
        let radius_squared = radius * radius;
        for y in first_y..=last_y {
            let dy = y as f32 + 0.5 - cy;
            if dy.abs() > radius { continue; }
            let half_width = (radius_squared - dy * dy).max(0.0).sqrt();
            if cx + half_width < 0.0 || cx - half_width >= width as f32 {
                continue;
            }
            let first_x = (cx - half_width).ceil().max(0.0) as usize;
            let last_x = (cx + half_width).floor()
                .min(width as f32 - 1.0) as usize;
            if first_x <= last_x {
                let row = y * width;
                stencil[row + first_x..=row + last_x].fill(1);
            }
        }
    }

    fn apply_player_fog(&mut self, view: &NativeRenderWorldView<'_>,
        counts: &mut NativeRenderCounts,
    ) {
        if !self.displays_player_fog(view) { return; }
        // Minimap visibility reuses this buffer after the main viewport,
        // including when one mask covers everything or none remains.
        self.fog_coverage.resize(self.pixels.len(), 0);
        counts.fog_sources = self.fog_sight.live_count();
        counts.fog_fading_sources = self.fog_sight.fading_count();
        let full_viewport = self.fog_sight.circles(view.tick, view.fixed_step_seconds)
            .any(|(position, radius)| self.fog_covers_viewport(position, radius));
        if full_viewport {
            // Nothing is obscured; skip the O(screen pixels) fill, raster,
            // and masking pass entirely. Minimap visibility is still
            // computed from actual source discs.
            counts.fog_full_viewport_skips = 1;
            return;
        }
        if counts.fog_sources == 0 && counts.fog_fading_sources == 0 {
            // An empty player fleet has no sight. Clearing the final image
            // directly avoids two full-resolution stencil passes.
            let (textured, obscured) = obscure_fog_pixels(
                &mut self.pixels, None, self.width, self.width, self.height,
                self.camera, self.map_background,
            );
            counts.fog_source_texture_pixels = textured;
            counts.fog_occluded_pixels = obscured;
            counts.fog_empty_viewport_fills = 1;
            return;
        }

        self.fog_coverage.fill(0);
        let stencil = &mut self.fog_coverage;
        let camera = self.camera;
        let width = self.width;
        let height = self.height;
        for (position, radius) in self.fog_sight.circles(view.tick, view.fixed_step_seconds) {
            Self::reveal_fog_circle(stencil, camera, width, height, position, radius);
        }
        let (textured, obscured) = obscure_fog_pixels(
            &mut self.pixels, Some(stencil), self.width, self.width, self.height,
            self.camera, self.map_background,
        );
        counts.fog_source_texture_pixels = textured;
        counts.fog_occluded_pixels = obscured;
    }

    /// Use the authoritative hull and healing-zone colliders for clicks,
    /// retaining screen-space tolerance for small ships. Large hull edges
    /// must remain selectable even when their centers are offscreen.
    /// This read-only UI query never changes gameplay collision state.
    pub fn pick_ship(&self, view: &NativeRenderWorldView<'_>, x: f32, y: f32) -> Option<i64> {
        if !x.is_finite() || !y.is_finite() { return None; }
        let point = self.camera.screen_to_world(x, y, self.width, self.height);
        if !self.fog_visible_at(view, point) { return None; }
        let radius = tactical_hud::INSPECT_SHIP_TOLERANCE_PIXELS / self.camera.pixels_per_unit;
        view.combat.render_ships()
            .filter_map(|(ship, body)| {
                let hit = body.input_hit(point, radius)?;
                if !self.pointer_ship_visible(view, ship.entity_id, body.motion.position) { return None; }
                let distance = (body.motion.position - point).length_squared();
                Some((hit, distance, ship.entity_id))
            })
            .min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)))
            .map(|(_, _, id)| id)
    }

    /// Command selection uses exact hulls first and the source five-unit
    /// friendly centre fallback. Inspection keeps its separate pixel tolerance.
    pub(crate) fn pick_selection_ship(
        &self, view: &NativeRenderWorldView<'_>, point: Vec2,
    ) -> Option<(i64, bool)> {
        if !point.is_finite() || !self.fog_visible_at(view, point) { return None; }
        let mut direct_hit = None;
        let mut nearby_friendly = None;
        for (ship, body) in view.combat.render_ships() {
            let position = body.motion.position;
            let distance = (position - point).length_squared();
            let hit = body.input_hit(point, 0.0);
            if !self.pointer_ship_visible(view, ship.entity_id, position) {
                continue;
            }
            if hit.is_some() {
                // Unity's RaycastAll pass runs before the five-unit squad
                // fallback; the last directly hit ship in source order wins.
                direct_hit = Some(ship.entity_id);
            } else if distance <= tactical_hud::SQUAD_SELECTION_RADIUS_SQUARED &&
                view.roster.owning_squad(ship.entity_id)
                    .is_some_and(|owner| view.is_local_player_squad(owner))
            {
                // CheckForSelectingSquad scans the user's ships and keeps
                // the last squad whose center is within five world units.
                nearby_friendly = Some(ship.entity_id);
            }
        }
        direct_hit.map(|id| (id, true))
            .or_else(|| nearby_friendly.map(|id| (id, false)))
    }

    fn pointer_ship_visible(&self, view: &NativeRenderWorldView<'_>, ship_id: i64, position: Vec2) -> bool {
        view.roster.owning_squad(ship_id).is_some_and(|owner| view.is_local_player_squad(owner)) ||
            self.fog_visible_at(view, position)
    }

    /// Unity tracks MapObjects through friendly weapon range trigger
    /// contacts, independently of the ship fog stencil. Keep local
    /// targeting and rendering on the same authoritative identity set.
    fn player_visible_map_objects<'a>(
        &self, view: &'a NativeRenderWorldView<'_>, side: i32,
    ) -> Option<&'a HashSet<i64>> {
        if !self.fog_override_off && view.player_authority.player_fog_of_war_enabled() {
            view.combat.range_visible_map_objects_for_side(side)
        } else {
            Some(view.combat.range_visible_map_object_ids())
        }
    }

    /// Target selection uses cached authored hull overlap, with a small screen
    /// tolerance. This emits only identities; the host revalidates every action.
    pub fn pick_support_action(&self, view: &NativeRenderWorldView<'_>,
        mode: super::NativeSupportMode, point: Vec2, patrol_start: Option<Vec2>,
    ) -> Option<bees_gameplay::player_inputs::NativePlayerSupportAction> {
        use super::NativeSupportMode as Mode;
        use bees_gameplay::player_inputs::NativePlayerSupportAction as Action;
        if !point.is_finite() { return None; }
        if mode == Mode::Patrol {
            let start = patrol_start.filter(|start| start.is_finite())?;
            return Some(Action::Patrol {
                top_left: Vec2::new(start.x.min(point.x), start.y.max(point.y)),
                bottom_right: Vec2::new(start.x.max(point.x), start.y.min(point.y)),
            });
        }
        if mode != Mode::Mining && !self.fog_visible_at(view, point) { return None; }
        if mode == Mode::Mining {
            let radius = tactical_hud::OBSTACLE_TARGET_TOLERANCE_PIXELS / self.camera.pixels_per_unit;
            return Some(Action::Mining { asteroid_id:
                self.pick_mining_asteroid(view, point, radius)? });
        }
        let radius = if mode == Mode::Guard { 0.0 }
            else { tactical_hud::SUPPORT_SHIP_TOLERANCE_PIXELS / self.camera.pixels_per_unit };
        let selected_side = self.selection.squads().first()
            .and_then(|owner| view.roster.get(*owner)).map(|squad| squad.side);
        if matches!(mode, Mode::Heal | Mode::FullRetreat) {
            let side = selected_side?;
            let human_side = view.player_authority.player_human_side()?;
            if (mode == Mode::Heal && side == human_side) ||
                (mode == Mode::FullRetreat && side != human_side) {
                return None;
            }
        }
        let id = view.combat.render_ships()
            .filter_map(|(ship, body)| {
                if selected_side.is_none() ||
                    selected_side.is_some_and(|side|
                        if matches!(mode, Mode::Attack | Mode::Circle | Mode::RightSwipe |
                            Mode::LeftSwipe | Mode::InAndOut) {
                            ship.side == side
                        } else {
                            ship.side != side
                        }) ||
                    (mode == Mode::Guard && !view.roster.owning_squad(ship.entity_id)
                        .is_some_and(|owner| view.is_local_player_squad(owner))) ||
                    (mode == Mode::Heal && ship.ship_type != bees_sim::combat_world::BEEHIVE_TYPE) ||
                    (mode == Mode::FullRetreat && ship.ship_type != bees_sim::combat_world::WARP_GATE_TYPE) {
                    return None;
                }
                let hit = body.input_hit(point, radius)?;
                if !self.pointer_ship_visible(view, ship.entity_id, body.motion.position) { return None; }
                Some((hit, (body.motion.position - point).length_squared(), ship.entity_id))
            }).min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)))?.2;
        match mode {
            Mode::Attack => Some(Action::Attack { target: view.roster.owning_squad(id)? }),
            Mode::Circle => Some(Action::Circle { target: view.roster.owning_squad(id)? }),
            Mode::RightSwipe => Some(Action::RightSwipe { target: view.roster.owning_squad(id)? }),
            Mode::LeftSwipe => Some(Action::LeftSwipe { target: view.roster.owning_squad(id)? }),
            Mode::InAndOut => Some(Action::InAndOut { target: view.roster.owning_squad(id)? }),
            Mode::Guard => Some(Action::Guard { target: view.roster.owning_squad(id)? }),
            // The host expands the clicked live Beehive to its canonical
            // squad's eligible members, in source GetShips order.
            Mode::Heal => Some(Action::Heal { beehive_ids: vec![id] }),
            Mode::FullRetreat => Some(Action::FullRetreat { warp_gate_id: id }),
            _ => None,
        }
    }

    fn pick_mining_asteroid(&self, view: &NativeRenderWorldView<'_>, point: Vec2, radius: f32) -> Option<i64> {
        use bees_sim::obstacle::ObstacleKind;

        view.combat.render_obstacles().filter_map(|(obstacle, body)| {
            if obstacle.kind != ObstacleKind::MiningAsteroid { return None; }
            let exact = body.primary_overlaps_circle(point, 0.0);
            if !exact && (radius <= 0.0 || !body.primary_overlaps_circle(point, radius)) { return None; }
            let position = view.combat.mining_asteroid_position(obstacle.entity_id)?;
            // MiningAsteroid colliders remain active beneath the source fog
            // overlay, and Unity's right-click Physics2D raycast can select
            // them there. Fog still gates ship selection at each ship hull.
            Some((!exact, (position - point).length_squared(), obstacle.entity_id))
        }).min_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)))
            .map(|(_, _, id)| id)
    }

    /// A demolition objective is a real, destructible MapObject. Interpret
    /// a right-click on its collider as a direct-fire order instead of
    /// ordering selected attackers to drive into its hitbox. Mission
    /// demolition authorization remains tied to its authored attacker.
    pub fn pick_map_object_fire_target(
        &self, view: &NativeRenderWorldView<'_>, point: Vec2,
    ) -> Option<i64> {
        if !point.is_finite() || self.camera.pixels_per_unit <= 0.0 ||
            self.selection.squads().is_empty()
        {
            return None;
        }
        let selected_side = view.roster.get(*self.selection.squads().first()?)?.side;
        if self.selection.squads().iter().any(|&owner|
            view.roster.get(owner).is_none_or(|squad| squad.side != selected_side)) {
            return None;
        }
        let visible_objects = self.player_visible_map_objects(view, selected_side)?;
        let tolerance = tactical_hud::OBSTACLE_TARGET_TOLERANCE_PIXELS /
            self.camera.pixels_per_unit;
        let mut nearest = None;
        for (obstacle, body) in view.combat.render_obstacles() {
            if obstacle.kind != bees_sim::obstacle::ObstacleKind::MapObject ||
                !body.active || !body.primary_overlaps_circle(point, tolerance) ||
                !visible_objects.contains(&obstacle.entity_id) {
                continue;
            }
            let Some(object) = view.combat.map_object(obstacle.entity_id)
                .filter(|object| object.health > 0) else { continue; };
            // Keep mission-object fire exclusive to its authored attacker;
            // other live objects remain selectable by either commander.
            if view.demolition.is_some_and(|objective|
                objective.target_map_object_id == object.entity_id &&
                objective.attacking_side != selected_side) {
                continue;
            }
            let candidate = ((body.pose.position - point).length_squared(), object.entity_id);
            if nearest.is_none_or(|best| candidate < best) { nearest = Some(candidate); }
        }
        nearest.map(|(_, entity_id)| entity_id)
    }

    /// Source context clicks resolve the physical ship first. A miss can
    /// still attack a nearby enemy, then fall through to mining or ground.
    pub fn pick_right_click_action(
        &self, view: &NativeRenderWorldView<'_>, point: Vec2,
    ) -> Option<bees_gameplay::player_inputs::NativePlayerSupportAction> {
        use bees_gameplay::player_inputs::NativePlayerSupportAction as Action;
        use bees_sim::combat_world::{BEEHIVE_TYPE, WARP_GATE_TYPE};

        if !point.is_finite() { return None; }
        let side = view.roster.get(*self.selection.squads().first()?)?.side;
        let mut direct = None;
        let mut nearby_enemy = None;
        for (ship, body) in view.combat.render_ships() {
            let position = body.motion.position;
            let distance = (position - point).length_squared();
            let enemy = ship.side != side;
            let nearby = enemy && distance <= tactical_hud::CONTEXT_ATTACK_RADIUS_SQUARED;
            let hit = body.input_hit(point, 0.0);
            if hit.is_none() && !nearby { continue; }
            // Unity's right-click path raycasts physical Ship colliders and
            // checks nearby AI ships from Level.State, even under the visual
            // fog overlay. Keep fog restrictions on inspection/selection;
            // this context command follows the original physical query.

            let key = (distance, ship.entity_id);
            if let Some(hit) = hit {
                let direct_key = (hit, key);
                if direct.as_ref().is_none_or(|(best, _)| direct_key < *best) {
                    direct = Some((direct_key, ship));
                }
            }
            // Source CheckForAttackAISquad walks Level.State.GetShips and
            // keeps replacing its candidate; the last in-range ship wins.
            // render_ships preserves physical registration order, so retain
            // that source ordering instead of re-ranking by distance/ID.
            if nearby {
                nearby_enemy = Some(key);
            }
        }
        if let Some((_, ship)) = direct {
            match (ship.side == side, ship.ship_type) {
                (false, _) => return Some(Action::Attack {
                    target: view.roster.owning_squad(ship.entity_id)?,
                }),
                (true, WARP_GATE_TYPE) if
                    view.player_authority.player_human_side() == Some(side) =>
                    return Some(Action::FullRetreat { warp_gate_id: ship.entity_id }),
                (true, BEEHIVE_TYPE) if
                    view.player_authority.player_human_side()
                        .is_some_and(|human_side| human_side != side) => {
                    let owner = view.roster.owning_squad(ship.entity_id)?;
                    let beehive_ids = view.roster.get(owner)?.members.iter()
                        .copied()
                        .filter(|&id| view.combat.ship(id).is_some_and(|member|
                            member.ship_type == BEEHIVE_TYPE && !member.vitals.is_dead()))
                        .collect();
                    return Some(Action::Heal { beehive_ids });
                }
                _ => {}
            }
        } else if let Some((_, id)) = nearby_enemy {
            return Some(Action::Attack { target: view.roster.owning_squad(id)? });
        }

        self.pick_mining_asteroid(view, point, 0.0)
            .map(|asteroid_id| Action::Mining { asteroid_id })
    }

    /// Multiplayer's host-filtered projection uses exactly the same
    /// authored map fog texture as local play, with its own authenticated
    /// visibility stencil. No enemy pixels can pass a translucent texel.
    #[cfg(feature = "client")]
    pub(super) fn mask_remote_fog(
        &self, pixels: &mut [u32], coverage: &[u8],
        pitch: usize, field_width: usize, field_height: usize,
    ) -> (usize, usize) {
        obscure_fog_pixels(pixels, Some(coverage), pitch, field_width,
            field_height, self.camera, self.map_background)
    }

    pub fn set_map_background(&mut self, background: Option<NativeMapBackdrop>) {
        self.map_background = background;
    }

    /// Unity Map.SpriteRenderer stretches its imported PNG over its actual
    /// centered 512- or 1024-unit prefab square, independent of Level bounds.
    /// Clamp the scan to on-screen texels and draw only in the native client.
    fn draw_map_background(&mut self, clock: VisualClock) -> (usize, usize, usize, usize) {
        let Some(background) = self.map_background else {
            self.pixels.fill(0x080e19);
            return (0, 0, 0, 0);
        };
        let Some(atlas) = source_map_backgrounds() else {
            self.pixels.fill(0x080e19);
            return (0, 0, 0, 0);
        };
        let (index, half) = match background {
            NativeMapBackdrop::Pluto => (0, 256.0_f32),
            NativeMapBackdrop::Neptune => (1, 512.0),
            NativeMapBackdrop::Titania => (2, 256.0),
            NativeMapBackdrop::Uranus => (3, 512.0),
        };
        let Some(art) = atlas.sprites.get(index).and_then(Option::as_ref)
            else {
                self.pixels.fill(0x080e19);
                return (0, atlas.loaded, 0, 0);
            };
        let sprite = &art.sprite;
        let camera = self.camera;
        let ppu = camera.pixels_per_unit;
        if !ppu.is_finite() || ppu <= 0.0 {
            self.pixels.fill(0x080e19);
            return (0, atlas.loaded, 0, 0);
        }
        let ring_phase = if matches!(background, NativeMapBackdrop::Uranus) {
            ((clock.seconds() * 5.0 + 1.0e-6)
                .floor().max(0.0) as u64 % 300) as u16
        } else { 0 };
        let key = (background, self.width, self.height,
            camera.center.x.to_bits(), camera.center.y.to_bits(),
            ppu.to_bits(), ring_phase);
        if self.cached_map_key == Some(key) &&
            self.cached_map_background.len() == self.pixels.len()
        {
            self.pixels.copy_from_slice(&self.cached_map_background);
            return (0, atlas.loaded, 0, self.pixels.len());
        }
        self.pixels.fill(0x080e19);
        // Uranus.prefab has a Ring Sparkle child at (-195,-125) with
        // m_SortingOrder -1, behind its main sliced SpriteRenderer. Its
        // ImageSpinner advances at 5 Hz by 6 deg/second, using the same
        // authoritative fixed elapsed time as the displayed World.
        let ring_drawn = if matches!(background, NativeMapBackdrop::Uranus) {
            if let Some(ring) = atlas.sprites.get(4).and_then(Option::as_ref) {
                let angle = (ring_phase as f32 * 1.2).to_radians();
                usize::from(self.draw_sprite(
                    &ring.sprite, Vec2::new(-195.0, -125.0), angle,
                    ppu * 1024.0 / ring.sprite.width as f32, 1.0,
                ))
            } else { 0 }
        } else { 0 };
        let left = ((-half - camera.center.x) * ppu +
            self.width as f32 * 0.5).floor().max(0.0) as usize;
        let right = ((half - camera.center.x) * ppu +
            self.width as f32 * 0.5).ceil().min(self.width as f32) as usize;
        let top = ((camera.center.y - half) * ppu +
            self.height as f32 * 0.5).floor().max(0.0) as usize;
        let bottom = ((camera.center.y + half) * ppu +
            self.height as f32 * 0.5).ceil().min(self.height as f32) as usize;
        if left >= right || top >= bottom {
            return (0, atlas.loaded, ring_drawn, 0);
        }
        let inverse = ppu.recip();
        let u_factor = sprite.width as f32 / (half * 2.0);
        let v_factor = sprite.height as f32 / (half * 2.0);
        let u_start = (camera.center.x +
            (left as f32 + 0.5 - self.width as f32 * 0.5) * inverse +
            half) * u_factor;
        let du = inverse * u_factor;
        let mut samples = 0usize;
        for y in top..bottom {
            let v = (half - camera.center.y +
                (y as f32 + 0.5 - self.height as f32 * 0.5) * inverse)
                * v_factor;
            if v < 0.0 || v >= sprite.height as f32 { continue; }
            let source_row = v as usize * sprite.width;
            let dest_row = y * self.width;
            for x in left..right {
                let u = u_start + (x - left) as f32 * du;
                if u < 0.0 || u >= sprite.width as f32 { continue; }
                let at = (source_row + u as usize) * 4;
                let rgba = &sprite.pixels[at..at + 4];
                let opacity = u32::from(rgba[3]);
                if opacity == 0 { continue; }
                let dest = &mut self.pixels[dest_row + x];
                *dest = if opacity == 255 {
                    u32::from(rgba[0]) << 16 |
                    u32::from(rgba[1]) << 8 | u32::from(rgba[2])
                } else {
                    text::blend(*dest, [rgba[0], rgba[1], rgba[2]], opacity)
                };
                samples += 1;
            }
        }
        // On a first camera/phase sample, skip cache population rather
        // than copying all pixels on a camera that is moving each frame.
        // A repeated phase pays one cached-frame write, then future frames
        // use one memcpy until the camera or original 5 Hz ring changes.
        if self.last_drawn_map_key == Some(key) {
            self.cached_map_background.clear();
            self.cached_map_background.extend_from_slice(&self.pixels);
            self.cached_map_key = Some(key);
        }
        self.last_drawn_map_key = Some(key);
        (samples, atlas.loaded, ring_drawn, 0)
    }

    pub fn sync_opening_hud(&mut self, view: &NativeRenderWorldView<'_>) {
        self.opening_hud_locked = view.player_authority.player_viewer_side()
            .is_some_and(|side| view.campaign_opening_hud_locked_for(side));
    }

    fn ensure_beacon_alerts(
        &mut self, view: &NativeRenderWorldView<'_>,
    ) -> Option<(usize, usize, usize, usize)> {
        let frame = (view.world_id, view.episode_revision, view.tick,
            view.combat.events().len(), view.player_authority.player_viewer_side());
        if self.beacon_alert_frame == Some(frame) { return None; }
        self.beacon_alert_frame = Some(frame);
        let ships: Vec<_> = view.combat.render_ships().collect();
        let ids = ships.iter().filter_map(|(ship, _)| {
            (ship.ship_type == bees_sim::ship_assets::BEACON_TYPE &&
                view.roster.owning_squad(ship.entity_id)
                    .is_some_and(|owner| view.is_local_player_squad(owner)))
                .then_some(ship.entity_id)
        });
        let measurements = beacon_alerts_for(
            view, &ships, ids, &mut self.beacon_alert_workspace,
        );
        Some(measurements)
    }

    pub fn render(&mut self, view: &NativeRenderWorldView<'_>, bounds: Aabb) -> NativeRenderCounts {
        // Presentation state can change while a paused World remains at the
        // same authoritative tick. Cache alerts only within this render call.
        self.beacon_alert_frame = None;
        let fog_frame = FogVisibilityFrame::for_view(view);
        self.advance_fog_sight(fog_frame, view.fixed_step_seconds, view.combat,
            view.roster, view.player_authority);
        self.sync_opening_hud(view);
        self.selection.synchronize(view);
        let gunship_attack_prompt = view.player_authority.player_viewer_side()
            .and_then(|side| view.campaign_gunship_attack_prompt_for(side))
            .map(|ship| view.roster.owning_squad(ship)
                .is_some_and(|owner| self.selection.squads().contains(&owner)));
        // Selected squad count can approach ship count in large battles.
        // Keep 1v1 allocation-free and reuse the large-selection lookup
        // rather than allocating a new hash table every rendered frame.
        let many_selected = self.selection.squads().len() > 8;
        self.selected_squad_lookup.clear();
        if many_selected {
            self.selected_squad_lookup.extend(self.selection.squads().iter().copied());
        }
        // The fixed software viewport is axis-aligned in world space.
        // Margin preserves center markers, health and selected-ship UI at
        // its edges. Cached physical hull bounds stay authoritative.
        let pad = Vec2::new(24.0, 24.0) * (1.0 / self.camera.pixels_per_unit);
        let viewport = Aabb {
            min: self.camera.screen_to_world(
                0.0, self.height as f32, self.width, self.height,
            ) - pad,
            max: self.camera.screen_to_world(
                self.width as f32, 0.0, self.width, self.height,
            ) + pad,
        };
        self.sprite_raster_candidate_pixels = 0;
        self.sprite_axis_aligned_fast_draws = 0;
        self.sprite_raster_opaque_pixels = 0;
        self.sprite_raster_blended_pixels = 0;
        let (background_pixels, background_types, map_ring_layers, cached_pixels) =
            self.draw_map_background(VisualClock::at_tick(view.tick, view.fixed_step_seconds));
        if self.death_owner != Some((view.world_id, view.episode_revision)) {
            self.pending_visual_event_counts = NativeRenderCounts::default();
        }
        let mut counts = std::mem::take(&mut self.pending_visual_event_counts);
        counts.map_background_pixels = background_pixels;
        counts.map_background_cached_pixels = cached_pixels;
        counts.map_background_art_loaded = background_types;
        counts.map_ring_layer_draws = map_ring_layers;
        self.shape(&ShipShape::Box { offset: (bounds.min + bounds.max) * 0.5,
            half_extents: (bounds.max - bounds.min) * 0.5 },
            Pose { position: Vec2::ZERO, rotation_degrees: 0.0 }, 0x33455e);
        if let Some((_, zone, _)) = view.visible_extraction_objective() {
            self.shape(&ShipShape::Box { offset: (zone.min + zone.max) * 0.5,
                half_extents: (zone.max - zone.min) * 0.5 },
                Pose { position: Vec2::ZERO, rotation_degrees: 0.0 }, 0x75dbab);
        }
        let asteroid_art = source_asteroid_art();
        let cracked_asteroid_art = source_cracked_asteroid_art();
        counts.asteroid_art_types_loaded = asteroid_art.map_or(0, |art| art.loaded);
        counts.cracked_asteroid_art_types_loaded = cracked_asteroid_art.map_or(0, |art| art.loaded);
        for (obstacle, body) in view.combat.render_obstacles() {
            counts.obstacles += 1;
            // Composite terrain children can extend beyond their collider.
            // Let the individual sprite rasterizer clip those layers.
            if body.source_terrain_visual.is_none() &&
                body.primary_bounds().is_some_and(|hull| !hull.overlaps(viewport)) {
                counts.culled_obstacles += 1;
                continue;
            }
            let object = if obstacle.kind == bees_sim::obstacle::ObstacleKind::MapObject {
                view.combat.map_object(obstacle.entity_id)
            } else { None };
            let visible = if !self.fog_override_off &&
                view.player_authority.player_fog_of_war_enabled() {
                // A fog-enabled local commander shares the same physical
                // faction visibility as authenticated remote commanders.
                // Opposing squads' range triggers cannot reveal a hidden
                // map-object health bar or objective marker.
                view.player_authority.player_viewer_side()
                    .and_then(|side| view.combat.range_visible_map_objects_for_side(side))
                    .is_some_and(|ids| ids.contains(&obstacle.entity_id))
            } else {
                // Preserve source GameState's global union in no-fog modes.
                view.combat.range_visible_map_object_ids().contains(&obstacle.entity_id)
            };
            let is_fire_tank = object.is_some_and(|object| object.kind == bees_sim::map_object::MapObjectKind::FireTank);
            let cracked = obstacle.kind == bees_sim::obstacle::ObstacleKind::CollisionAsteroid &&
                obstacle.vitals.is_some_and(|vitals|
                    (vitals.health as f32 / vitals.effective_max_health as f32) < 0.5);
            if let Some(draws) = body.source_terrain_visual
                .and_then(|visual| self.draw_terrain_art(visual, body.pose)) {
                counts.terrain_sprite_draws += draws;
            } else if let Some(tank) = object.filter(|_| is_fire_tank) {
                self.draw_fire_tank(tank.entity_id, tank.health, tank.max_health,
                    body.pose, tank.fire_tank_sprite_variant,
                    tank.fire_tank_smoke_positions,
                    tank.fire_tank_smoke_frames_per_second,
                    tank.fire_tank_has_smoke,
                    tank.fire_tank_smoke_elapsed_seconds,
                    view.tick as f32 * view.fixed_step_seconds);
            } else if let Some(visual) = body.source_visual.as_ref() {
                self.fill_shape(&visual.shape, body.pose, visual.color, visual.alpha);
                counts.terrain_sprite_draws += 1;
            } else if obstacle.kind == bees_sim::obstacle::ObstacleKind::MiningAsteroid &&
                body.source_mining_prefab_number.is_some_and(|prefab|
                    self.draw_mining_asteroid_art(prefab, body.pose.position, body.pose.rotation_degrees)) {
                counts.mining_asteroid_sprite_draws += 1;
            } else if let Some(art) = body.source_asteroid_prefab_number
                .filter(|_| obstacle.kind == bees_sim::obstacle::ObstacleKind::CollisionAsteroid)
                .and_then(|prefab| {
                    (if cracked { asteroid_sprite(cracked_asteroid_art, prefab) }
                        else { None }).or_else(|| asteroid_sprite(asteroid_art, prefab))
                })
            {
                if self.draw_sprite(&art.sprite, body.pose.position,
                    body.pose.rotation_degrees.to_radians(),
                    self.camera.pixels_per_unit / art.pixels_per_unit, 1.0) {
                    counts.asteroid_sprite_draws += 1;
                    if cracked && body.source_asteroid_prefab_number
                        .is_some_and(|prefab| asteroid_sprite(cracked_asteroid_art, prefab).is_some()) {
                        counts.cracked_asteroid_sprite_draws += 1;
                    }
                } else {
                    counts.asteroid_fallback_hulls += 1;
                    self.shape(body.shape(), body.pose, 0x758496);
                }
            } else {
                if obstacle.kind == bees_sim::obstacle::ObstacleKind::CollisionAsteroid {
                    counts.asteroid_fallback_hulls += 1;
                }
                // Unity's source _Obstacle sprite is a white square tinted
                // (180, 128, 128). These root SpriteRenderers are separate
                // from the collider and are not included in asteroid art.
                // Use the separately imported SpriteRenderer quad when the
                // live Unity scene supplied one; the collider remains the
                // sole source for collision and navigation.
                let source_tint = match obstacle.kind {
                    bees_sim::obstacle::ObstacleKind::StaticObstacle =>
                        Some((super::SOURCE_STATIC_OBSTACLE_TINT, 255)),
                    // Top Border.prefab uses the same white square with its
                    // authored coral tint and 0.823529 alpha.
                    bees_sim::obstacle::ObstacleKind::MapBorder => Some((
                        super::SOURCE_MAP_BORDER_TINT,
                        super::SOURCE_MAP_BORDER_ALPHA,
                    )),
                    _ => None,
                };
                let source_visual = body.source_visual.as_ref();
                let color = source_visual.map_or_else(|| source_tint.map_or_else(
                    || if visible { 0x9bd2ae } else { 0x758496 }, |(color, _)| color,
                ), |visual| visual.color);
                if let Some(visual) = source_visual {
                    self.fill_shape(&visual.shape, body.pose, visual.color, visual.alpha);
                    counts.terrain_sprite_draws += 1;
                } else if let Some((_, alpha)) = source_tint {
                    self.fill_shape(body.shape(), body.pose, color, alpha);
                    counts.terrain_sprite_draws += 1;
                }
                if source_visual.is_none() {
                    self.shape(body.shape(), body.pose, color);
                }
            }
            if let Some(object) = object.filter(|_| visible) {
                let color = if is_fire_tank { 0xe1a34b } else { 0x9bd2ae };
                let (x, y) = self.project(body.pose.position);
                let health = (object.health as f32 / object.max_health as f32).clamp(0.0, 1.0);
                self.line(x - 10.0, y - 12.0, x + 10.0, y - 12.0, 0x3c2837);
                self.line(x - 10.0, y - 12.0, x - 10.0 + 20.0 * health, y - 12.0, color);
                if view.demolition.is_some_and(|objective|
                    objective.target_map_object_id == object.entity_id
                ) {
                    // Use the source's discovered MapObject visibility; no
                    // objective overlay can leak a fog-hidden collider.
                    let marker = 0xffd57a;
                    self.line(x - 16.0, y - 18.0, x - 5.0, y - 18.0, marker);
                    self.line(x + 5.0, y - 18.0, x + 16.0, y - 18.0, marker);
                    self.line(x - 16.0, y - 18.0, x - 16.0, y + 9.0, marker);
                    self.line(x + 16.0, y - 18.0, x + 16.0, y + 9.0, marker);
                }
            }
        }
        counts.mining_asteroid_art_types_loaded = loaded_mining_asteroid_art_classes();
        for piece in view.combat.render_asteroid_pieces() {
            counts.pieces += 1;
            let position = piece.pose.position;
            let radius = Self::asteroid_piece_radius(piece.prototype.prefab_number);
            if position.x + radius < viewport.min.x || position.x - radius > viewport.max.x ||
                position.y + radius < viewport.min.y || position.y - radius > viewport.max.y
            {
                counts.culled_pieces += 1;
                continue;
            }
            if self.draw_asteroid_piece(piece.prototype.prefab_number, piece.pose,
                piece.sprite_opacity()) {
                counts.asteroid_piece_sprite_draws += 1;
            }
        }
        self.render_obstacle_debris(view, &mut counts);
        let ship_art = source_ship_art();
        let ship_animations = source_ship_animation_art();
        counts.ship_art_types_loaded = ship_art.map_or(0, |atlas| atlas.loaded);
        counts.ship_animation_clips_loaded =
            ship_animations.map_or(0, |atlas| atlas.loaded);
        let attack_marker_side = view.player_authority.player_viewer_side()
            .filter(|_| !view.player_attack_markers.is_empty());
        let finale_staging = view.player_authority.player_viewer_side()
            .is_some_and(|side| view.pluto_finale_focus_for(side).is_some());
        for (ship, body) in view.combat.render_ships() {
            counts.ships += 1;
            let selected_ship = view.roster.owning_squad(ship.entity_id).is_some_and(|owner|
                if many_selected { self.selected_squad_lookup.contains(&owner) }
                else { self.selection.squads().contains(&owner) }
            );
            let position = if finale_staging {
                view.player_authority.pluto_finale_ship_position(ship.entity_id)
                    .unwrap_or(body.motion.position)
            } else { body.motion.position };
            let offset = position - body.motion.position;
            let center_visible = position.x >= viewport.min.x &&
                position.x <= viewport.max.x &&
                position.y >= viewport.min.y &&
                position.y <= viewport.max.y;
            // Selected offscreen ships still draw their movement and target
            // lines, which may cross the camera. Never cull those commands.
            if !selected_ship && !center_visible &&
                body.primary_bounds().is_some_and(|hull| {
                    let drawn_bounds = Aabb { min: hull.min + offset, max: hull.max + offset };
                    !drawn_bounds.overlaps(viewport)
                })
            {
                counts.culled_ships += 1;
                continue;
            }
            let color = side_color(ship.side);
            let pose = Pose { position, rotation_degrees: body.motion.rotation_degrees };
            // Only presentation pixels change: the exact ship collider is
            // still used for collision, selection, range and fog. The
            // source PNG's own Unity PPU controls its rendered world size.
            let owner = view.roster.owning_squad(ship.entity_id);
            // Mining sprites begin only after the source MiningRun
            // registered this ship's true asteroid collider contact.
            // WarpGate sprites use the source opening/readiness clock;
            // no renderer timer can cause a ship to warp.
            let animated = view.ship_animation_phase(ship.ship_type, ship.entity_id)
                .and_then(|phase| source_ship_animation_frame(ship.ship_type, phase));
            let local_beacon = ship.ship_type == bees_sim::ship_assets::BEACON_TYPE &&
                owner.is_some_and(|squad| view.is_local_player_squad(squad));
            let beacon_alert = if local_beacon {
                if let Some((candidates, hull_tests, cells, reused)) = self.ensure_beacon_alerts(view) {
                    counts.beacon_alert_grid_candidates += candidates;
                    counts.beacon_alert_hull_tests += hull_tests;
                    counts.beacon_alert_grid_cells_indexed += cells;
                    counts.beacon_alert_grid_buckets_reused += reused;
                }
                self.beacon_alert_workspace.alerts.contains(&ship.entity_id)
            } else { false };
            let art = animated
                .map(|(clip, _, frame)| &clip.frames[frame])
                .or_else(|| beacon_alert.then(source_beacon_enemy_art)
                    .flatten()
                    .and_then(|atlas| atlas.sprites.first())
                    .and_then(Option::as_ref))
                .or_else(|| ship_art
                    .and_then(|atlas| atlas.sprites.get(usize::from(ship.ship_type)))
                    .and_then(Option::as_ref));
            // Each live squad retains its genuine custom color. Animated
            // frames use the same prepared source mask as the static atlas.
            let custom_rgb = owner
                .and_then(|owner| view.player_authority.player_squad_color_rgb(owner));
            let tinted = art.and_then(|art| art.recolor_mask.as_ref()
                .and_then(|_| custom_rgb.map(|rgb| (art, rgb))))
                .map(|(art, rgb)| {
                    if let Some((_, variant, frame)) = animated {
                        let key = (ship.ship_type, variant, frame, rgb);
                        if !self.animated_ship_art.contains_key(&key) {
                            if self.animated_ship_art.len() >= 512 {
                                self.animated_ship_art.clear();
                            }
                            self.animated_ship_art.insert(
                                key, Arc::new(art.recolored(rgb)),
                            );
                            counts.ship_color_cache_misses += 1;
                        }
                        Arc::clone(self.animated_ship_art.get(&key)
                            .expect("just inserted animated source recolor"))
                    } else {
                        // The active warning sprite is not the ordinary
                        // Beacon base; its recolored pixels need a distinct
                        // cache key while still sharing the source palette.
                        let key = (ship.ship_type + if beacon_alert { 64 } else { 0 }, rgb);
                        if !self.custom_ship_art.contains_key(&key) {
                            if self.custom_ship_art.len() >= 96 {
                                self.custom_ship_art.clear();
                            }
                            self.custom_ship_art.insert(
                                key, Arc::new(art.recolored(rgb)),
                            );
                            counts.ship_color_cache_misses += 1;
                        }
                        Arc::clone(self.custom_ship_art.get(&key)
                            .expect("just inserted static source recolor"))
                    }
                });
            let barge_charge = (ship.ship_type == 0)
                .then(|| view.combat.barge_charge_visual_phase(ship.entity_id)).flatten();
            let rocket_flares = (art.is_some() && has_rocket_flare_art(ship.ship_type) &&
                !barge_charge.is_some_and(|(phase, _)| phase == 2))
                .then(|| view.combat.ship_rocket_flare_bank(ship.entity_id, &body.motion))
                .flatten().map(|bank| (bank, view.tick as f32 * view.fixed_step_seconds));
            let radians = pose.rotation_degrees.to_radians();
            counts.rocket_flare_draws += self.draw_rocket_flares(
                ship.ship_type, rocket_flares, pose.position, radians, false,
            );
            let weapon_charge = view.combat.ship_weapon_charge_seconds(ship.entity_id, ship.ship_type);
            counts.weapon_charge_sprite_draws += usize::from(self.draw_weapon_charge_art(
                ship.ship_type, weapon_charge, pose.position, radians, false,
            ));
            let mounts = weapon_mount_poses(view.combat, ship.entity_id, ship.ship_type);
            let aiming_eyes = if matches!(ship.ship_type, 15 | 17 | 21) {
                view.combat.weapon_eye_aiming_mask(ship.entity_id)
            } else { 0 };
            let seconds = view.tick as f32 * view.fixed_step_seconds;
            counts.weapon_mount_sprite_draws += self.draw_weapon_mount_art(
                ship.ship_type, mounts, pose, custom_rgb, seconds, false, aiming_eyes,
            );
            let striker_loaded = (ship.ship_type == 19).then(|| {
                view.combat.game_striker_bomb_ready(ship.entity_id)
                    .or_else(|| view.combat.policy_striker_bomb_ready(ship.entity_id))
            }).flatten();
            if striker_loaded == Some(true) {
                counts.striker_carried_bomb_draws += usize::from(self.draw_striker_carried_bomb(pose));
            }
            let drew_art = art.is_some_and(|art| {
                let sprite = tinted.as_deref().unwrap_or(&art.sprite);
                self.draw_sprite(sprite, pose.position, radians,
                    self.camera.pixels_per_unit / art.pixels_per_unit, 1.0)
            });
            counts.rocket_flare_draws += self.draw_rocket_flares(
                ship.ship_type, rocket_flares, pose.position, radians, true,
            );
            counts.weapon_charge_sprite_draws += usize::from(self.draw_weapon_charge_art(
                ship.ship_type, weapon_charge, pose.position, radians, true,
            ));
            counts.weapon_mount_sprite_draws += self.draw_weapon_mount_art(
                ship.ship_type, mounts, pose, custom_rgb, seconds, true, aiming_eyes,
            );
            if drew_art {
                counts.ship_sprite_draws += 1;
                counts.ship_animated_sprite_draws += usize::from(animated.is_some());
                counts.custom_ship_color_draws += usize::from(tinted.is_some());
                if ship.ship_type == 5 &&
                    self.draw_carrier_deck(
                        custom_rgb, pose.position, pose.rotation_degrees.to_radians(),
                    ) {
                    counts.carrier_deck_overlay_draws += 1;
                }
                if ship.ship_type == 0 {
                    counts.barge_charge_effect_draws += self.draw_barge_charge_effect(
                        barge_charge,
                        custom_rgb, pose.position, pose.rotation_degrees.to_radians(),
                    );
                }
            } else {
                counts.ship_fallback_hulls += 1;
            }
            if ship.ship_type == 17 {
                counts.queen_part_sprite_draws += self.draw_queen_parts(pose, mounts, aiming_eyes);
            }
            // Keep geometry visible for selected ships and when artwork
            // is absent; do not redraw outlines over every rendered sprite.
            if !drew_art || selected_ship {
                self.shape(body.shape(), pose, color);
                self.cross(position, 1.5, color);
            }
            let (x, y) = self.project(position);
            if view.survival.is_some_and(|survival| survival.protected_ship_id == ship.entity_id) {
                let marker = 0xffd873;
                self.line(x - 5.0, y - 21.0, x, y - 16.0, marker);
                self.line(x, y - 16.0, x + 5.0, y - 21.0, marker);
                self.line(x + 5.0, y - 21.0, x, y - 26.0, marker);
                self.line(x, y - 26.0, x - 5.0, y - 21.0, marker);
            }
            if let Some(age) = attack_marker_side.and_then(|side| view.attack_marker_age(side, ship.entity_id)) {
                counts.command_target_markers += usize::from(self.draw_attack_target_marker(pose, age));
            }
            // Source Striker.LoadedIndicator follows its persistent
            // ship-owned Bomb readiness, not the current command or
            // selection. The same post-pass fog mask hides enemy markers
            // outside the local player's authentic vision.
            if let Some(loaded) = striker_loaded {
                self.line(x + 12.0, y - 9.0, x + 17.0, y - 9.0,
                    if loaded { 0x87dfad } else { 0x987d7d });
                counts.striker_bomb_indicators += 1;
            }
            if ship.ship_type == bees_sim::combat_world::SCOUT_TYPE &&
                owner.is_some_and(|squad| view.is_local_player_squad(squad))
            {
                if let Some(charge) = view.combat.game_scout_beacon_charge_percent(ship.entity_id) {
                    counts.scout_beacon_charge_bars += usize::from(
                        tactical_hud::draw_scout_beacon_charge(
                            &mut self.pixels, self.width, self.width,
                            (x.round() as i32, y.round() as i32), charge,
                        ),
                    );
                }
            }
            counts.ship_health_bar_draws += usize::from(self.draw_ship_health_bar(
                ship.ship_type, pose, ship.vitals.health() as f32, ship.vitals.max_health() as f32,
            ));
            if selected_ship {
                self.line(x - 14.0, y - 17.0, x + 14.0, y - 17.0, 0xffffff);
                self.line(x - 14.0, y + 14.0, x + 14.0, y + 14.0, 0xffffff);
                for slot in 0..5 {
                    if let Ok(Some(charge)) = view.combat.weapon_charge(ship.entity_id, slot) {
                        let progress = (charge.elapsed_seconds / charge.event_seconds).clamp(0.0, 1.0);
                        let cy = y + 18.0 + slot as f32 * 3.0;
                        self.line(x - 10.0, cy, x + 10.0, cy, 0x34435a);
                        self.line(x - 10.0, cy, x - 10.0 + 20.0 * progress, cy,
                            if charge.paused { 0xe1a34b } else { 0x62b9ff });
                    }
                }
                if self.show_weapon_ranges {
                    for slot in 0..5 {
                        let range = match view.combat.weapon_range(ship.entity_id, slot) {
                            Ok(Some(range)) => range,
                            Ok(None) => continue,
                            Err(_) => { counts.missing_range_data += 1; continue; },
                        };
                        if let Ok(Some(automatic)) = view.combat.weapon_automatic_status(ship.entity_id, slot) {
                            counts.automatic_targets += usize::from(
                                automatic.target_ship.is_some() || automatic.asteroid_aim_point.is_some(),
                            );
                            if let Some(point) = automatic.asteroid_aim_point {
                                self.cross(point, 2.5, 0xf6df85);
                                counts.aim_points += 1;
                            }
                        }
                        // The same post-physics RangeCollider contact list
                        // used by automatic firing is already indexed by
                        // weapon. Do not scan the whole fleet again for each
                        // selected turret merely to render its range overlay.
                        let contacts = match view.combat.weapon_range_contacts(ship.entity_id, slot) {
                            Ok(Some(contacts)) => contacts,
                            _ => { counts.missing_range_data += 1; continue; },
                        };
                        counts.range_contacts += contacts.ship_ids.len();
                        self.shape(&ShipShape::Circle { offset: Vec2::ZERO, radius: range.radius },
                            Pose { position: range.center, rotation_degrees: 0.0 },
                            if range.enabled { 0x355b80 } else { 0x555555 });
                        let Some(has_obstacles) = view.player_authority.weapon_obstacles_enabled()
                            else { counts.missing_range_data += 1; continue; };
                        // An inactive range cannot draw a valid contact.
                        if !range.enabled { continue; }
                        let enemies = view.combat.total_living_ships()
                            .saturating_sub(view.combat.living_ships_on_side(ship.side));
                        counts.range_candidates_culled +=
                            enemies.saturating_sub(contacts.ship_ids.len());
                        for &target_id in contacts.ship_ids {
                            counts.range_queries += 1;
                            match view.combat.query_weapon_target_geometry(ship.entity_id, slot,
                                target_id, view.collision_matrix, has_obstacles) {
                                Ok(Some(geometry)) if geometry.enemy_hull_overlaps_range => {
                                    counts.range_overlaps += 1;
                                    match view.combat.weapon_target_point(ship.entity_id, slot, target_id) {
                                        Ok(point) => { self.cross(point, 2.5, 0xf6df85); counts.aim_points += 1; },
                                        Err(_) => counts.missing_aim_data += 1,
                                    }
                                    counts.obstructed_ranges += usize::from(geometry.line_obstructed);
                                    let (ox, oy) = self.project(range.origin);
                                    let (tx, ty) = self.project(geometry.closest_hull_point);
                                    self.line(ox, oy, tx, ty,
                                        if geometry.line_obstructed { 0xe1a34b } else { 0x62b9ff });
                                },
                                Ok(_) => (),
                                Err(_) => counts.missing_range_data += 1,
                            }
                        }
                    }
                }
                if let Some(destination) = view.combat.ship_game_destination(ship.entity_id) {
                    let (tx, ty) = self.project(destination);
                    self.line(x, y, tx, ty, 0x526a8a);
                }
            }
        }
        self.observe_combat_events(
            view.world_id, view.episode_revision, view.tick,
            view.combat, view.roster, view.player_authority, &mut counts,
        );
        let projectile_art = source_projectile_art();
        counts.projectile_art_types_loaded = projectile_art.map_or(0, |atlas| atlas.loaded);
        let artwork_world = (view.world_id, view.episode_revision);
        if self.projectile_art_owner != Some(artwork_world) {
            self.projectile_art_owner = Some(artwork_world);
            self.projectile_art_ticks.clear();
        }
        for (projectile, body) in view.combat.render_projectiles() {
            let Some(pose) = view.combat.projectile_display_pose(projectile, body)
                else { continue };
            let position = pose.position;
            counts.projectiles += 1;
            let center_visible = position.x >= viewport.min.x &&
                position.x <= viewport.max.x &&
                position.y >= viewport.min.y &&
                position.y <= viewport.max.y;
            let outside_hull = match body.shape() {
                None => true,
                Some(_) => body.primary_bounds()
                    .is_some_and(|hull| !hull.overlaps(viewport)),
            };
            // The script-entity center marker is real UI even when its
            // collider is displaced, so require both to be offscreen.
            if !center_visible && outside_hull {
                counts.culled_projectiles += 1;
                continue;
            }
            let art = projectile_art
                .and_then(|atlas| atlas.sprites.get(usize::from(projectile.projectile_type)))
                .and_then(Option::as_ref);
            let beam_color = (projectile.projectile_type == 8)
                .then(|| view.beam_color(projectile.owner.shooter_id)).flatten();
            let drew_art = if let Some(art) = art {
                let age = projectile.artwork_elapsed_seconds(body, view.fixed_step_seconds)
                    .unwrap_or_else(|| {
                        let (born, seen) = self.projectile_art_ticks
                            .entry(projectile.entity_id)
                            .or_insert((view.tick, view.tick));
                        *seen = view.tick;
                        view.tick.saturating_sub(*born) as f32 * view.fixed_step_seconds
                    });
                let beam_half_extents = match body.shape() {
                    Some(ShipShape::Box { half_extents, .. }) => Some(*half_extents),
                    _ => None,
                };
                self.draw_projectile_sprite(art, projectile.projectile_type, position,
                    pose.rotation_degrees, age, beam_half_extents, beam_color)
            } else { false };
            if drew_art {
                counts.projectile_sprite_draws += 1;
                counts.tinted_beam_draws += usize::from(beam_color.is_some_and(|rgb| rgb != [255, 255, 255]));
                if matches!(projectile.projectile_type, 13..=15) {
                    counts.projectile_explosion_sprite_draws += 1;
                }
            } else {
                counts.projectile_fallback_hulls += 1;
                if let Some(shape) = body.shape() {
                    self.shape(shape, pose, 0xffd580);
                }
                // Collider-less script entities remain inspectable.
                self.cross(position, 1.0, 0xffd580);
            }
        }
        // Reclaim expired cosmetic records when projectiles die or leave
        // view; retained battles with millions of shots cannot accumulate
        // stale animation state over time.
        self.projectile_art_ticks.retain(|_, &mut (_, seen)| seen == view.tick);
        let clock = VisualClock::at_tick(view.tick, view.fixed_step_seconds);
        let (remains, explosions, source_frames, queen_layers,
            beehive_shrinking, beehive_blasts) =
            self.draw_ship_death_visuals(clock);
        counts.ship_remains_draws = remains;
        counts.ship_explosion_visual_draws = explosions;
        counts.ship_remains_source_frame_draws = source_frames;
        counts.queen_explosion_layer_draws = queen_layers;
        counts.beehive_shrinking_frame_draws = beehive_shrinking;
        counts.beehive_final_blast_draws = beehive_blasts;
        counts.ship_remains_art_classes_loaded =
            loaded_ship_remains_art_classes();
        counts.ship_remains_color_cache_variants = self.colored_ship_remains.len();
        counts.combat_impact_visual_draws =
            self.draw_combat_impact_visuals(clock, |id| {
                let body = view.combat.ship_body(id).filter(|body| body.active)?;
                Some(Pose {
                    position: body.motion.position, rotation_degrees: body.motion.rotation_degrees,
                })
            });
        counts.asteroid_plume_draws = self.draw_asteroid_plumes(clock);
        counts.healing_crosses_drawn =
            self.draw_healing_cross_visuals(clock);
        // Overlay the selected weapons after all battle sprites and before fog.
        for index in 0..self.selection.squads().len() {
            let owner = self.selection.squads()[index];
            let Some(squad) = view.roster.get(owner) else { continue; };
            for &ship_id in &squad.members {
                if view.combat.ship_body(ship_id).is_none_or(|body| !body.active) { continue; }
                for slot in 0..5 {
                    if let Some(point) = view.combat.weapon_targeting_marker(ship_id, slot) {
                        counts.weapon_targeting_marker_draws += usize::from(self.draw_weapon_targeting_marker(point));
                    }
                }
            }
        }
        counts.sprite_raster_candidate_pixels = self.sprite_raster_candidate_pixels;
        counts.sprite_axis_aligned_fast_draws = self.sprite_axis_aligned_fast_draws;
        counts.sprite_raster_opaque_pixels = self.sprite_raster_opaque_pixels;
        counts.sprite_raster_blended_pixels = self.sprite_raster_blended_pixels;
        counts.ship_color_cache_variants = self.custom_ship_art.len();
        // Only presentation pixels are masked. Commands, physics, learning
        // and the source-owned visibility caches remain unchanged.
        self.apply_player_fog(view, &mut counts);
        counts.destination_markers = self.draw_selected_destinations(view);
        counts.point_fire_markers = self.draw_selected_fire_orders(view);
        if view.campaign_scout_alarm {
            if let Some((_, scout)) = view.player_authority.player_viewer_side()
                .and_then(|side| view.campaign_camera_subject_for(side))
            {
                let (x, y) = self.project(scout);
                counts.scout_alarm_markers = usize::from(tactical_hud::draw_scout_alarm(
                    &mut self.pixels, self.width, self.width, x.round() as i32, y.round() as i32,
                ));
            }
        }
        self.observe_codex_discoveries(view);
        if let Some(bounds) = self.selection_box {
            self.shape(&ShipShape::Box { offset: (bounds.min + bounds.max) * 0.5,
                half_extents: (bounds.max - bounds.min) * 0.5 },
                Pose { position: Vec2::ZERO, rotation_degrees: 0.0 }, 0xddeaff);
        }
        if let Some(result) = view.terminal_result {
            if !self.hide_terminal_banner {
                self.draw_battle_result(view, result);
            }
        } else if let Some(survival) = view.survival {
            let seconds = survival.seconds_remaining.ceil() as u64;
            let evacuation = view.campaign_objective == Some(
                bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoEvacuation);
            let titania = view.campaign_objective == Some(
                bees_gameplay::campaign_dialogue::CampaignObjectiveKind::TitaniaBeenoculars);
            let label = if titania {
                let defending = view.player_authority.player_viewer_side()
                    == view.campaign_dialogue_side;
                let percent = (100.0 * survival.elapsed_seconds /
                    survival.duration_seconds).floor().clamp(0.0, 100.0) as u32;
                if defending {
                    let shield = view.combat.ship(survival.protected_ship_id);
                    let status = shield.map_or_else(
                        || "Base lost".to_owned(),
                        |ship| format!("Shield {}/{} HP",
                            ship.vitals.health(), ship.vitals.max_health()));
                    format!("Defend Titania  |  {status}  |  A.M.I. {percent}%  |  {:02}:{:02}",
                        seconds / 60, seconds % 60)
                } else {
                    format!("Destroy Titania's defenses  |  {:02}:{:02}",
                        seconds / 60, seconds % 60)
                }
            } else if evacuation {
                // Civilian evacuation progress and casualties belong to the
                // campaign commander, never to a hotseat opponent viewing
                // the same physical World with different permissions.
                if view.player_authority.player_viewer_side() ==
                    view.campaign_dialogue_side
                {
                    let saved = (survival.elapsed_seconds / 5.0).floor()
                        .clamp(0.0, 60.0) as u32;
                    let shield = view.combat.ship(survival.protected_ship_id);
                    let lost = shield.map_or(15, |target|
                        (target.vitals.max_health() - target.vitals.health())
                            .max(0) / 200);
                    let _ = shield.map(|target|
                        tactical_hud::draw_pluto_shield_bar(
                            &mut self.pixels, self.width, self.width,
                            self.height, target.vitals.health(),
                            target.vitals.max_health(),
                        )
                    );
                    format!(
                        "Evacuated {saved}/60  |  Lost {lost}/15  |  Defend {:02}:{:02}",
                        seconds / 60, seconds % 60,
                    )
                } else {
                    format!("Stop the evacuation  |  {:02}:{:02}",
                        seconds / 60, seconds % 60)
                }
            } else {
                match view.combat.ship(survival.protected_ship_id) {
                    Some(target) => format!(
                        "{}  {}/{} HP  |  Defend {:02}:{:02}",
                        if target.ship_type == bees_sim::ship_assets::HUMAN_TARGET_TYPE {
                            "Planetary Shield"
                        } else { "Protected ship" },
                        target.vitals.health(), target.vitals.max_health(),
                        seconds / 60, seconds % 60,
                    ),
                    None => format!(
                        "Protected target lost  |  {:02}:{:02}",
                        seconds / 60, seconds % 60,
                    ),
                }
            };
            text::draw_centered(&mut self.pixels, self.width, 8, &label, 1, [239, 247, 255]);
        } else if let Some(escort) = view.escort {
            let remaining = escort.seconds_remaining.ceil() as u64;
            let health = view.combat.ship(escort.escorted_ship_id).map_or(
                "  Lost".to_owned(), |ship|
                    format!("  {}/{} HP", ship.vitals.health(), ship.vitals.max_health()),
            );
            let label = format!(
                "Escort ship #{} to extraction{}  |  {:02}:{:02}",
                escort.escorted_ship_id, health, remaining / 60, remaining % 60,
            );
            text::draw_centered(&mut self.pixels, self.width, 8, &label, 1, [239, 247, 255]);
        } else if let Some(demolition) = view.demolition {
            let seconds = demolition.seconds_remaining.ceil() as u64;
            let target = view.combat.map_object(demolition.target_map_object_id);
            let is_defender = view.player_authority.player_viewer_side()
                .is_some_and(|side| side != demolition.attacking_side);
            let objective = target.map_or("Target destroyed", |object|
                match (is_defender, object.kind) {
                    (true, bees_sim::map_object::MapObjectKind::FireTank) => "Protect Fire Tank",
                    (true, _) => "Protect MapObject",
                    (false, bees_sim::map_object::MapObjectKind::FireTank) => "Destroy Fire Tank",
                    (false, _) => "Destroy MapObject",
                }
            );
            // Objective identity and deadline are public, but an unseen
            // object's live health is not part of the LAN player's view.
            let visible = view.combat.obstacle_body(demolition.target_map_object_id)
                .is_some_and(|body| self.fog_visible_at(view, body.pose.position));
            let health = target.filter(|_| visible).map_or(String::new(), |object|
                format!("  {}/{} HP", object.health, object.max_health)
            );
            let label = format!(
                "{} #{}{}  |  Deadline {:02}:{:02}",
                objective, demolition.target_map_object_id, health,
                seconds / 60, seconds % 60,
            );
            text::draw_centered(&mut self.pixels, self.width, 8, &label, 1, [239, 247, 255]);
        } else if let Some(retreat_side) = view.combat.pending_player_retreat_side() {
            let label = if view.player_authority.player_viewer_side() == Some(retreat_side) {
                "Mine and defend until you are ready to withdraw"
            } else {
                "Stop the enemy fleet before it can open a retreat corridor"
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                label, 1, [239, 247, 255]);
        } else if let Some((exiting_side, _, escort)) = view.combat.extraction_objective() {
            if !escort {
                let withdrawing = view.combat.extraction_is_withdrawal();
                let own_side = view.player_authority.player_viewer_side()
                    == Some(exiting_side);
                let label = match (own_side, withdrawing) {
                    (true, true) if matches!(view.campaign_objective,
                        Some(bees_gameplay::campaign_dialogue::CampaignObjectiveKind::UranusDefensive |
                             bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptuneProduction)
                    ) => "Survive and mine minerals  |  Retreat through the marked zone",
                    (true, true) => "Withdraw surviving fleet through the marked retreat zone",
                    (false, true) => "Intercept enemy fleet before it withdraws",
                    (true, false) if view.campaign_objective == Some(bees_gameplay::campaign_dialogue::CampaignObjectiveKind::TitaniaMinesweeper) =>
                        "Reach Titania's center or clear the Bees",
                    (false, false) if view.campaign_objective == Some(bees_gameplay::campaign_dialogue::CampaignObjectiveKind::TitaniaMinesweeper) =>
                        "Stop the opposing fleet from reaching Titania",
                    (true, false) => "Extract your mobile fleet to the marked exit",
                    (false, false) => "Intercept enemy fleet before it extracts",
                };
                text::draw_centered(&mut self.pixels, self.width, 8, label, 1, [239, 247, 255]);
            }
        } else if let Some(barges) = view.rescue_barges {
            let surviving = barges.iter().filter(|id| view.combat.ship(**id)
                .is_some_and(|ship| !ship.vitals.is_dead())).count();
            let viewer = view.player_authority.player_viewer_side();
            let label = if viewer == view.campaign_dialogue_side {
                format!("Rescue the Barges  {surviving}/3 alive  |  Destroy all Bees")
            } else {
                "Prevent the Barge rescue  |  Destroy the opposing fleet".to_owned()
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                &label, 1, [239, 247, 255]);
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoReinforcements,
        ) {
            let text = if view.player_authority.player_viewer_side()
                != view.campaign_dialogue_side {
                "Defend the approaching Bee fleet"
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsCombatReady))
            {
                "Find and destroy the enemy ships!"
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoReinforcementsScoutSelected))
            {
                "Learn your squad controls before the enemy arrives"
            } else { "Use the Scout" };
            text::draw_centered(&mut self.pixels, self.width, 8,
                text, 1, [239, 247, 255]);
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoAnomaly,
        ) {
            let label = if view.player_authority.player_viewer_side()
                != view.campaign_dialogue_side {
                "Defend the unidentified vessel near Pluto"
            } else if let Some(selected) = gunship_attack_prompt {
                super::campaign_dialogue::gunship_attack_prompt(selected, self.show_campaign_tooltips)
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeDestroyed
                ))
            {
                "First Honeybee destroyed  |  Monitor incoming enemy signals"
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipBriefingComplete
                ))
            {
                "Lieutenant Tom is engaging the unidentified Honeybee"
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipApproaching
                ))
            {
                "Tom's Gunship is approaching the unidentified vessel"
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipArrived |
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyGunshipContact
                ))
            {
                "Gunship arrived  |  Listen to Lieutenant Tom's briefing"
            } else if view.campaign_dialogue.is_some_and(|(_, cue)|
                matches!(cue,
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyHoneybeeSpotted |
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyScoutWithdrawing |
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyScoutReport |
                    bees_gameplay::campaign_dialogue::CampaignCue::PlutoAnomalyScoutReportComplete
                ))
            {
                "Unidentified vessel located  |  Stand by for Lieutenant Tom"
            } else {
                "Scout and explore around Pluto"
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                label, 1, [239, 247, 255]);
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::PlutoPushback,
        ) {
            let label = if view.player_authority.player_viewer_side()
                == view.campaign_dialogue_side
            {
                "Push back the enemy!"
            } else {
                "Defend the Bee fleet from the attacking human ships"
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                label, 1, [239, 247, 255]);
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptuneSeizeMeans,
        ) {
            let objective = if view.player_authority.player_viewer_side()
                == view.campaign_dialogue_side {
                "Seize Neptune's production facilities  |  Defeat the Bees"
            } else {
                "Defend Neptune's production facilities"
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                objective, 1, [239, 247, 255]);
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::NeptunePressingForward,
        ) {
            let objective = if view.player_authority.player_viewer_side()
                == view.campaign_dialogue_side {
                "Press forward  |  Defeat the Bee fleet"
            } else {
                "Repel the advancing human fleet"
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                objective, 1, [239, 247, 255]);
        } else if view.campaign_objective == Some(
            bees_gameplay::campaign_dialogue::CampaignObjectiveKind::UranusOffensive,
        ) {
            let objective = if view.player_authority.player_viewer_side()
                == view.campaign_dialogue_side {
                "Find and destroy all the Bees"
            } else {
                "Defend the Bee fleet from the human attackers"
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                objective, 1, [239, 247, 255]);
        } else if let Some(target) = view.target_ship {
            // Only the named source ship matters. An entire surviving
            // enemy faction is not the win condition of this mission.
            let defender = view.player_authority.player_viewer_side()
                .is_some_and(|side| side != target.attacking_side);
            let label = if defender {
                "Protect the mission target from the opposing fleet".to_owned()
            } else {
                format!("Eliminate target ship #{}", target.target_ship_id)
            };
            text::draw_centered(&mut self.pixels, self.width, 8,
                &label, 1, [239, 247, 255]);
        }
        // The durable Level notification records arrivals exactly once.
        // A short visual acknowledgement survives an outbox ACK, but
        // vanishes naturally with the canonical simulation clock; paused
        // games do not consume its time and no frame timer is allocated.
        if view.terminal_result.is_none() {
            let y = if view.survival.is_some() || view.demolition.is_some() ||
                view.target_ship.is_some() || view.escort.is_some() ||
                view.combat.extraction_objective().is_some() ||
                view.rescue_barges.is_some() ||
                view.campaign_objective.is_some() {
                8 + text::HEIGHT + 4
            } else { 8 };
            let recently_arrived = view.last_reinforcement_tick
                .is_some_and(|tick| view.tick >= tick &&
                    (view.tick - tick) as f64 *
                        f64::from(view.fixed_step_seconds) < 3.0);
            if recently_arrived {
                text::draw_centered(&mut self.pixels, self.width, y,
                    "Reinforcements arrived", 1, [239, 196, 129]);
            } else if let Some(next_tick) = view.next_reinforcement_tick {
                let remaining_ticks = next_tick.saturating_sub(view.tick);
                let seconds = ((remaining_ticks as f64) *
                    f64::from(view.fixed_step_seconds)).ceil() as u64;
                let label = format!(
                    "Reinforcements: {} wave{}  |  Next {:02}:{:02}",
                    view.reinforcement_waves_pending,
                    if view.reinforcement_waves_pending == 1 { "" } else { "s" },
                    seconds / 60, seconds % 60,
                );
                text::draw_centered(&mut self.pixels, self.width, y,
                    &label, 1, [239, 196, 129]);
            } else if view.reinforcement_waves_pending > 0 {
                // Event-gated waves have no invented countdown. The
                // original ship-death/campaign trigger alone controls
                // their physical arrival, including during a pause.
                let label = format!(
                    "Reinforcements: {} wave{}  |  Awaiting mission event",
                    view.reinforcement_waves_pending,
                    if view.reinforcement_waves_pending == 1 { "" } else { "s" },
                );
                text::draw_centered(&mut self.pixels, self.width, y,
                    &label, 1, [239, 196, 129]);
            }
        }
        let mining_progress = view.player_authority.player_viewer_side()
            .and_then(|side| view.campaign_mining_progress_for_side(side));
        // The player may inspect their current original campaign score
        // without waiting for the terminal summary. A LAN opponent or
        // spectator cannot inherit the campaign owner's private HUD.
        if view.terminal_result.is_none() {
            if let Some((score, _)) = view.player_authority.player_viewer_side()
                .and_then(|side| view.player_match_for_side(side))
            {
                    let mined = view.player_authority.player_viewer_side()
                        .and_then(|side| view.minerals_mined_for_side(side))
                        .filter(|&mined| mined > 0 && mining_progress.is_none())
                        .map_or(String::new(), |mined| format!(" | Mined {mined} TSV"));
                    let label = format!("Mission score {score:+}{mined}");
                    let y = if view.survival.is_some() || view.demolition.is_some() ||
                        view.escort.is_some() || view.combat.extraction_objective().is_some() ||
                        view.rescue_barges.is_some() || view.campaign_objective.is_some() ||
                        view.reinforcement_waves_pending > 0
                    { 8 + 2 * (text::HEIGHT + 4) } else { 8 };
                    text::draw_centered(&mut self.pixels, self.width, y,
                        &label, 1, [198, 231, 248]);
            }
        }
        if let Some((mined, capacity)) = mining_progress {
            counts.campaign_mining_progress_bars = usize::from(
                tactical_hud::draw_campaign_mining_progress(
                    &mut self.pixels, self.width, self.width, 8 + 3 * (text::HEIGHT + 4),
                    mined, capacity,
                ));
        }
        if !self.opening_hud_locked {
            if self.show_minimap { self.draw_minimap(view, bounds, &mut counts); }
            if let Some(layout) = MiniMapLayout::new(self.width, self.height, bounds) {
                layout.draw_toggle(&mut self.pixels, self.width, self.show_minimap,
                    self.minimap_toggle_hovered);
            }
        }
        counts.numbered_squad_rows =
            self.draw_squad_shortcuts(view, &mut counts.pluto_tutorial_control_highlights);
        counts.special_ready_ships = self.draw_special_readiness(view);
        self.chasing_selection_all = !self.selection.squads().is_empty() &&
            self.selection.squads().iter().all(|&owner|
                view.player_authority.player_should_chase(owner));
        self.matched_speed_selection_all = !self.selection.squads().is_empty() &&
            self.selection.squads().iter().all(|&owner|
                view.player_authority.player_matched_speed(owner).is_some());
        self.ceasefire_selection_all = !self.selection.squads().is_empty() &&
            self.selection.squads().iter().all(|&owner|
                view.player_authority.player_cease_fire(owner) == Some(true));
        self.attack_on_sight_selection_all = !self.selection.squads().is_empty() &&
            self.selection.squads().iter().all(|&owner|
                view.player_authority.player_cease_fire(owner) == Some(false));
        self.locked_selection_all = !self.selection.squads().is_empty() &&
            self.selection.squads().iter().all(|&owner|
                view.player_authority.player_permissions(owner)
                    .is_some_and(|permission| permission.locked_on));
        if !self.opening_hud_locked && !self.spectator_mode {
            if self.squad_action_box_enabled_for(view) {
                let show_beacon = self.selection_has_beacon_enabled_scout(view);
                counts.tactical_buttons_drawn = self.draw_tactical_bar(
                    self.show_campaign_tooltips && gunship_attack_prompt == Some(true), show_beacon,
                    &mut counts.pluto_tutorial_control_highlights,
                );
            }
            counts.selected_command_rows = self.draw_selected_command_status(view);
            self.draw_selected_priority(view);
            if self.show_shooting_menu { self.draw_shooting_menu(view); }
        }
        counts
    }

    /// A player's own movement markers use an unmasked source sprite.
    /// Visit selected members directly so an offscreen ship can still
    /// show the installed destination within the viewport.
    fn draw_selected_destinations(&mut self, view: &NativeRenderWorldView<'_>) -> usize {
        let human_side = view.player_authority.player_human_side();
        let mut drawn = 0;
        for index in 0..self.selection.squads().len() {
            let owner = self.selection.squads()[index];
            if !view.is_local_player_squad(owner) { continue; }
            let Some(squad) = view.roster.get(owner) else { continue };
            let rgb = view.player_authority.player_squad_color_rgb(owner);
            let color = tactical_hud::battle_marker_color(rgb, squad.side, human_side, 0xddeaff);
            for &id in &squad.members {
                if !view.combat.ship_body(id).is_some_and(|body|
                    body.active && body.motion.mobile && body.motion.has_target_coordinates)
                {
                    continue;
                }
                let Some(destination) = view.combat.ship_game_destination(id) else { continue };
                if let Some(rendered) = draw_movement_marker(
                    &mut self.pixels, self.width, (self.width, self.height), self.camera,
                    destination, color,
                ) {
                    drawn += usize::from(rendered);
                    continue;
                }
                let (x, y) = self.project(destination);
                if !(0.0..self.width as f32).contains(&x) ||
                    !(0.0..self.height as f32).contains(&y)
                { continue; }
                let radius = tactical_hud::DESTINATION_MARKER_RADIUS_PIXELS as f32;
                self.line(x - radius, y, x + radius, y, color);
                self.line(x, y - radius, x, y + radius, color);
                drawn += 1;
            }
        }
        drawn
    }

    fn draw_selected_fire_orders(&mut self, view: &NativeRenderWorldView<'_>) -> usize {
        if view.point_fire_ships.is_empty() { return 0; }
        let mut shown = HashSet::new();
        let mut drawn = 0;
        for &owner in self.selection.squads() {
            if !view.is_local_player_squad(owner) { continue; }
            let Some(squad) = view.roster.get(owner) else { continue };
            for aim in squad.members.iter().filter_map(|&id| view.point_fire_aim(id)) {
                let demolition = aim.object.is_some();
                if !shown.insert(super::fire_marker_key(aim.point, demolition)) ||
                    !aim.visible(|point| self.fog_visible_at(view, point))
                { continue; }
                let (x, y) = self.project(aim.point);
                drawn += usize::from(tactical_hud::draw_fire_order_marker(
                    &mut self.pixels, self.width, self.width,
                    (x.round() as i32, y.round() as i32), demolition,
                ));
            }
        }
        drawn
    }

    /// Stamp one vision disc into the already allocated main-screen fog
    /// buffer, restricted to the small fixed minimap plot. This avoids
    /// O(player ships x enemy ships) queries for marker visibility, and
    /// allocates no second minimap visibility state.
    fn stamp_minimap_fog(coverage: &mut [u8], viewport_width: usize, layout: MiniMapLayout,
        position: Vec2, source_radius: f32,
    ) {
        if !position.is_finite() || source_radius <= 0.0 { return; }
        let (cx, cy) = layout.project_unbounded(position);
        let radius = source_radius * layout.scale;
        if !radius.is_finite() || radius <= 0.0 || !cx.is_finite() || !cy.is_finite() {
            return;
        }
        if cx + radius < layout.plot_left || cx - radius > layout.plot_right ||
            cy + radius < layout.plot_top || cy - radius > layout.plot_bottom {
            return;
        }
        let top = (cy - radius).ceil().max(layout.plot_top.ceil()) as usize;
        let bottom = (cy + radius).floor()
            .min(layout.plot_bottom.floor()) as usize;
        if top > bottom { return; }
        let radius_sq = radius * radius;
        for y in top..=bottom {
            let dy = y as f32 - cy;
            if dy.abs() > radius { continue; }
            let width = (radius_sq - dy * dy).max(0.0).sqrt();
            if cx + width < layout.plot_left || cx - width > layout.plot_right {
                continue;
            }
            let left = (cx - width).ceil().max(layout.plot_left.ceil()) as usize;
            let right = (cx + width).floor()
                .min(layout.plot_right.floor()) as usize;
            if left <= right {
                let row = y * viewport_width;
                coverage[row + left..=row + right].fill(1);
            }
        }
    }

    /// The physical minimap draws live player ships and currently visible
    /// opponents, rather than silently hiding every enemy. Source fog
    /// limits enemy markers using the same live player masks and fading
    /// vision used by the main viewport. When source fog is OFF, all live
    /// ships are visible as in the unmasked tactical battlefield.
    fn draw_minimap(
        &mut self, view: &NativeRenderWorldView<'_>, bounds: Aabb,
        counts: &mut NativeRenderCounts,
    ) {
        let Some(layout) = MiniMapLayout::new(self.width, self.height, bounds)
            else { return };
        for y in layout.top..layout.bottom {
            self.pixels[y * self.width + layout.left
                ..y * self.width + layout.right].fill(0x101c2e);
        }
        let edge = 0x6e829e;
        let x0 = layout.plot_left;
        let y0 = layout.plot_top;
        let x1 = layout.plot_right;
        let y1 = layout.plot_bottom;
        self.line(x0, y0, x1, y0, edge);
        self.line(x1, y0, x1, y1, edge);
        self.line(x1, y1, x0, y1, edge);
        self.line(x0, y1, x0, y0, edge);

        // FreePlay's presentation-only fog switch must control both the
        // main battlefield and this minimap. Otherwise the minimap could
        // reveal nothing after a resize because the hidden fog stencil was
        // no longer allocated when the override disabled the main mask.
        let fog = self.displays_player_fog(view);
        if fog {
            // The same allocation already holds the main-view fog stencil.
            // It has already been used for that viewport's pixel mask; only
            // its minimap panel region needs resetting here.
            for y in layout.top..layout.bottom {
                let row = y * self.width;
                self.fog_coverage[row + layout.left..row + layout.right].fill(0);
            }
            for (position, radius) in self.fog_sight.circles(view.tick, view.fixed_step_seconds) {
                Self::stamp_minimap_fog(&mut self.fog_coverage, self.width, layout, position, radius);
            }
        }

        for (obstacle, body) in view.combat.render_obstacles() {
            let Some((x, y)) = layout.project(body.pose.position) else { continue };
            let index = y.round() as usize * self.width + x.round() as usize;
            if fog && self.fog_coverage[index] == 0 { continue; }
            let mining = obstacle.kind == bees_sim::obstacle::ObstacleKind::MiningAsteroid;
            let color = super::minimap::terrain_color(mining);
            if let Some((left, top, right, bottom)) = body.primary_bounds()
                .and_then(|hull| layout.terrain_outline(hull))
            {
                let (left, top, right, bottom) =
                    (left as f32, top as f32, right as f32, bottom as f32);
                self.line(left, top, right, top, color);
                self.line(right, top, right, bottom, color);
                self.line(right, bottom, left, bottom, color);
                self.line(left, bottom, left, top, color);
            } else {
                if self.pixels[index] == color { continue; }
                self.pixels[index] = color;
            }
            counts.minimap_terrain_markers += 1;
        }

        // Mark only source-authored objectives that are actually visible
        // through the same fog filter as ordinary ship markers. The three
        // rescue Barge identities are private to the campaign commander.
        let objective_ship = view.survival.map(|value| value.protected_ship_id)
            .or_else(|| view.escort.map(|value| value.escorted_ship_id))
            .or_else(|| view.target_ship.map(|value| value.target_ship_id));
        let rescue_barges = view.rescue_barges.filter(|_|
            view.player_authority.player_viewer_side().is_some() &&
            view.player_authority.player_viewer_side() == view.campaign_dialogue_side);
        let human_side = view.player_authority.player_human_side();
        let finale_staging = view.player_authority.player_viewer_side()
            .is_some_and(|side| view.pluto_finale_focus_for(side).is_some());
        for (ship, body) in view.combat.render_ships() {
            let owner = view.roster.owning_squad(ship.entity_id);
            let controlled = owner.is_some_and(|id| view.is_local_player_squad(id));
            let position = if finale_staging {
                view.player_authority.pluto_finale_ship_position(ship.entity_id)
                    .unwrap_or(body.motion.position)
            } else { body.motion.position };
            let Some((x, y)) = layout.project(position)
                else { continue };
            let px = x.round() as i32;
            let py = y.round() as i32;
            if !controlled && fog &&
                self.fog_coverage.get(py as usize * self.width + px as usize) != Some(&1) {
                // Never reveal the position of a concealed enemy or an
                // unrelated player's units in a masked local viewport.
                continue;
            }
            counts.minimap_ship_markers += 1;
            // Non-commandable same-side escorts remain friendly; only
            // opposite-side units count as tactical enemy sightings.
            if view.player_authority.player_viewer_side()
                .is_some_and(|side| ship.side != side) {
                counts.minimap_visible_enemy_markers += 1;
            }
            let selected = controlled && owner.is_some_and(|owner|
                if self.selection.squads().len() > 8 {
                    self.selected_squad_lookup.contains(&owner)
                } else {
                    self.selection.squads().contains(&owner)
                }
            );
            let objective = objective_ship == Some(ship.entity_id) ||
                rescue_barges.is_some_and(|ids| ids.contains(&ship.entity_id));
            let color = if objective { 0xffd57a }
                else if selected { 0xffffff }
                else {
                    let rgb = owner.and_then(|owner|
                        view.player_authority.player_squad_color_rgb(owner));
                    tactical_hud::battle_marker_color(rgb, ship.side, human_side, side_color(ship.side))
                };
            let radius = if objective { 4 } else if selected { 3 } else { 1 };
            for yy in (py - radius)..=(py + radius) {
                for xx in (px - radius)..=(px + radius) {
                    if xx >= layout.plot_left.floor() as i32 &&
                        xx <= layout.plot_right.ceil() as i32 &&
                        yy >= layout.plot_top.floor() as i32 &&
                        yy <= layout.plot_bottom.ceil() as i32 &&
                        xx >= 0 && yy >= 0 &&
                        (xx as usize) < self.width && (yy as usize) < self.height
                    {
                        self.pixels[yy as usize * self.width + xx as usize] = color;
                    }
                }
            }
        }
        // The demolition objective is an actual map collider, not a
        // separately stored waypoint. Draw it only after the same native
        // fog stencil used for enemy ship markers has been evaluated.
        if let Some(demolition) = view.demolition {
            for (obstacle, body) in view.combat.render_obstacles() {
                if obstacle.entity_id != demolition.target_map_object_id ||
                    obstacle.kind != bees_sim::obstacle::ObstacleKind::MapObject
                {
                    continue;
                }
                if let Some((x, y)) = layout.project(body.pose.position) {
                    let px = x.round() as usize;
                    let py = y.round() as usize;
                    if !fog || self.fog_coverage.get(py * self.width + px) == Some(&1) {
                        let radius = 4.0;
                        let color = 0xffd57a;
                        self.line(x - radius, y - radius, x + radius, y - radius, color);
                        self.line(x + radius, y - radius, x + radius, y + radius, color);
                        self.line(x + radius, y + radius, x - radius, y + radius, color);
                        self.line(x - radius, y + radius, x - radius, y - radius, color);
                    }
                }
                break;
            }
        }
        // The exit is a known authored mission destination, not a
        // hidden enemy unit. Show it before physics activates its trigger
        // so the player can actually command the convoy across the map.
        if let Some((_, exit, _)) = view.visible_extraction_objective() {
            if let Some((left, top, right, bottom)) = layout.project_rect(exit.min, exit.max) {
                let color = 0x75dbab;
                self.line(left, top, right, top, color);
                self.line(right, top, right, bottom, color);
                self.line(right, bottom, left, bottom, color);
                self.line(left, bottom, left, top, color);
                counts.minimap_extraction_exit_markers += 1;
            }
        }
        if let Some(side) = view.player_authority.player_viewer_side() {
            for site in view.briefing_mining_sites(side) {
                if layout.draw_briefing_mining_marker(&mut self.pixels, self.width, site) {
                    counts.minimap_briefing_mining_markers += 1;
                }
            }
        }
        let bottom_left = self.camera.screen_to_world(
            0.0, self.height as f32, self.width, self.height);
        let top_right = self.camera.screen_to_world(
            self.width as f32, 0.0, self.width, self.height);
        if let Some((x0, y0, x1, y1)) = layout.project_rect(bottom_left, top_right) {
            let color = 0xe2c473;
            self.line(x0, y0, x1, y0, color);
            self.line(x1, y0, x1, y1, color);
            self.line(x1, y1, x0, y1, color);
            self.line(x0, y1, x0, y0, color);
        }
    }

    /// A lightweight source-squad tab strip. Shortcut numbers come from the
    /// actual schema-29 Unity export, not an index assigned by the renderer.
    /// It is omitted for legacy scenes lacking authoritative squad numbers.
    /// Only user-controlled ships are listed; enemy roster data stays private.
    fn draw_squad_shortcuts(
        &mut self, view: &NativeRenderWorldView<'_>, tutorial_highlights: &mut usize,
    ) -> usize {
        if self.width < 560 || self.height < 360 { return 0; }
        let visible = self.squad_tab_capacity();
        let maximum = self.squad_tab_count(view).saturating_sub(visible);
        self.squad_tab_offset = self.squad_tab_offset.min(maximum);
        let mut row = 0usize;
        let mut skipped = 0usize;
        for &owner in view.roster.source_order() {
            let Some(squad) = view.roster.get(owner) else { continue };
            let Some(number) = squad.source_hotkey_number else { continue };
            if !view.is_local_player_squad(owner) {
                continue;
            }
            let Some(&ship_id) = squad.members.first() else { continue };
            let Some(ship) = view.combat.ship(ship_id) else { continue };
            if skipped < self.squad_tab_offset {
                skipped += 1;
                continue;
            }
            let selected = if self.selection.squads().len() > 8 {
                self.selected_squad_lookup.contains(&owner)
            } else {
                self.selection.squads().contains(&owner)
            };
            let label = Self::squad_tab_label(
                number, ship.ship_type, squad.members.len(),
                squad.source_name.as_deref());
            let Some(rect) = tactical_hud::squad_tab_rect(
                self.width, self.height, row, text::HEIGHT,
                text::width(&label, 1)) else { break };
            for scanline in rect.top..rect.bottom {
                let start = scanline * self.width + rect.left;
                self.pixels[start..start + rect.right - rect.left].fill(
                    if selected { 0x35465d } else { 0x142338 });
            }
            text::draw_at(&mut self.pixels, self.width, 14,
                rect.top + 2,
                &label, 1, if selected { [255, 241, 194] }
                    else { [182, 211, 239] });
            if self.pluto_control_tip_focus == Some(super::campaign_dialogue::PlutoControlTipFocus::Squads) &&
                view.player_authority.player_permissions(owner).is_some_and(|permission| permission.can_accept_input)
            {
                tactical_hud::draw_tutorial_highlight(&mut self.pixels, self.width, rect);
                *tutorial_highlights += 1;
            }
            row += 1;
            if row == visible { break; }
        }
        row
    }

    /// Inspect only selected, currently authorized squads. The availability
    /// indicators are sourced from the same combat capability state and
    /// fleet Bomb registration consumed by the player input plan.
    fn draw_special_readiness(&mut self, view: &NativeRenderWorldView<'_>) -> usize {
        if self.width < 560 || self.height < 320 ||
            self.selection.squads().is_empty() { return 0; }
        let mut scouts = 0usize;
        let mut scouts_ready = 0usize;
        // Striker.LoadedIndicator is a live read-only status, not an
        // executable special: show it for selected local Carrier children.
        let mut strikers = 0usize;
        let mut strikers_ready = 0usize;
        let mut barges = 0usize;
        let mut barges_ready = 0usize;
        let mut charge_barges = 0usize;
        let mut charges_ready = 0usize;
        let mut charges_queued = 0usize;
        for &owner in self.selection.squads() {
            if !view.is_local_player_squad(owner) { continue; }
            let can_issue = view.player_authority.player_permissions(owner)
                .is_some_and(|permission|
                    permission.can_accept_input);
            let Some(squad) = view.roster.get(owner) else { continue };
            for &ship_id in &squad.members {
                let Some(ship) = view.combat.ship(ship_id) else { continue };
                let Some(body) = view.combat.ship_body(ship_id) else { continue };
                if ship.vitals.is_dead() || !body.active ||
                    body.motion.is_policy_controlled ||
                    view.combat.policy_frame(ship_id).is_some() { continue; }
                match ship.ship_type {
                    19 => {
                        if let Some(ready) = view.combat.game_striker_bomb_ready(ship_id)
                            .or_else(|| view.combat.policy_striker_bomb_ready(ship_id)) {
                            strikers += 1;
                            strikers_ready += usize::from(ready);
                        }
                    }
                    bees_sim::combat_world::SCOUT_TYPE if can_issue &&
                        view.combat.game_scout_beacon_charge_percent(ship_id).is_some() => {
                        scouts += 1;
                        scouts_ready += usize::from(
                            view.combat.player_scout_beacon_ready(ship_id));
                    }
                    10 if can_issue && view.combat.configured_fire_barge_bomb_power(ship_id)
                        .is_some() => {
                        barges += 1;
                        barges_ready += usize::from(
                            view.combat.player_fire_barge_detonation_ready(ship_id));
                    }
                    0 if can_issue => {
                        // A player Charge appears only after scene startup
                        // has installed its exact native world configuration.
                        if view.combat.player_game_barge_configured(ship_id) {
                            charge_barges += 1;
                            charges_ready += usize::from(
                                view.combat.player_game_barge_charge_ready(ship_id));
                            charges_queued += usize::from(
                                view.combat.player_game_barge_charge_queued(ship_id));
                        }
                    }
                    _ => {}
                }
            }
        }
        let rows = usize::from(scouts > 0) + usize::from(barges > 0) +
            usize::from(charge_barges > 0) + usize::from(strikers > 0);
        if rows == 0 { return 0; }
        let x = self.width - 268;
        let line_height = text::HEIGHT + 9;
        let panel_height = rows * line_height + 12;
        let y = self.height.saturating_sub(panel_height + 5);
        for scanline in y.saturating_sub(5)..(y + panel_height).min(self.height) {
            self.pixels[scanline * self.width + x - 7
                ..scanline * self.width + x + 256].fill(0x15243a);
        }
        // Only draw capabilities actually present in the selection, and
        // calculate the panel height from the same rows. A Striker-only
        // squad must not reserve three empty special-action lines.
        let mut row = 0;
        if scouts > 0 {
            let label = format!("K: Beacons ready {scouts_ready}/{scouts}");
            text::draw_at(&mut self.pixels, self.width, x, y + row * line_height,
                &label, 1, if scouts_ready > 0 { [178, 230, 188] }
                else { [136, 151, 172] });
            row += 1;
        }
        if barges > 0 {
            let label = format!("D: Fire Barges ready {barges_ready}/{barges}");
            text::draw_at(&mut self.pixels, self.width, x, y + row * line_height,
                &label, 1, if barges_ready > 0 { [255, 202, 148] }
                else { [136, 151, 172] });
            row += 1;
        }
        if charge_barges > 0 {
            let label = format!(
                "Q: Charge {charges_ready}/{charge_barges} available, {charges_queued} queued"
            );
            text::draw_at(&mut self.pixels, self.width, x, y + row * line_height,
                &label, 1, if charges_ready > 0 { [244, 211, 142] }
                else { [136, 151, 172] });
            row += 1;
        }
        if strikers > 0 {
            let label = format!("Strikers loaded {strikers_ready}/{strikers}");
            text::draw_at(&mut self.pixels, self.width, x, y + row * line_height,
                &label, 1, if strikers_ready > 0 { [178, 230, 188] }
                else { [136, 151, 172] });
        }
        scouts_ready + barges_ready + charges_ready + strikers_ready
    }

    fn draw_tactical_bar(
        &mut self, prompt_attack_on_sight: bool, show_beacon: bool, tutorial_highlights: &mut usize,
    ) -> usize {
        let has_selection = !self.selection.squads().is_empty();
        let mut drawn = 0usize;
        for (index, action) in tactical_hud::ACTIONS.iter().copied().enumerate() {
            if action == super::HudAction::Beacon && !show_beacon { continue; }
            let Some(rect) = tactical_hud::action_rect(self.width, self.height, index)
                else { return drawn };
            let background = if !has_selection &&
                action != tactical_hud::HudAction::SelectAll {
                0x172334
            } else if prompt_attack_on_sight && action == tactical_hud::HudAction::AttackOnSight {
                0x923e39
            } else if self.show_shooting_menu && action == tactical_hud::HudAction::Shooting {
                0x456c78
            } else if action == tactical_hud::HudAction::CeaseFire &&
                self.ceasefire_selection_all {
                0x456c78
            } else if action == tactical_hud::HudAction::AttackOnSight &&
                self.attack_on_sight_selection_all {
                0x456c78
            } else if action == tactical_hud::HudAction::MatchSpeed &&
                self.matched_speed_selection_all {
                0x456c78
            } else if action == tactical_hud::HudAction::FreeSpeed &&
                !has_selection {
                0x172334
            } else if action == tactical_hud::HudAction::Chase &&
                self.chasing_selection_all {
                0x456c78
            } else if action == tactical_hud::HudAction::LockOn &&
                !self.selection.squads().is_empty() &&
                self.locked_selection_all {
                0x456c78
            } else if self.active_tactical_action == Some(action) {
                0x456c78
            } else if self.hovered_tactical_action == Some(action) {
                0x394e65
            } else if matches!(action,
                tactical_hud::HudAction::Detonate |
                tactical_hud::HudAction::StopFire
            ) { 0x503a38 } else { 0x23334a };
            for y in rect.top..rect.bottom {
                self.pixels[y * self.width + rect.left
                    ..y * self.width + rect.right].fill(background);
            }
            let label = action.label();
            let x = rect.left + (rect.right - rect.left)
                .saturating_sub(text::width(label, 1)) / 2;
            let y = rect.top + (rect.bottom - rect.top)
                .saturating_sub(text::HEIGHT) / 2;
            let tone = if has_selection ||
                action == tactical_hud::HudAction::SelectAll {
                [232, 241, 251]
            } else { [101, 114, 132] };
            text::draw_at(&mut self.pixels, self.width, x, y,
                label, 1, tone);
            if has_selection &&
                self.pluto_control_tip_focus == Some(super::campaign_dialogue::PlutoControlTipFocus::Tactics) &&
                matches!(action, super::HudAction::Circle | super::HudAction::Shooting)
            {
                tactical_hud::draw_tutorial_highlight(&mut self.pixels, self.width, rect);
                *tutorial_highlights += 1;
            }
            drawn += 1;
        }
        drawn
    }

    /// Selected-squad command status is borrowed from the same canonical
    /// director as timed AI command execution, weapon strategy selection
    /// and durable outcome settlement. Avoid a second UI status machine.
    fn draw_selected_command_status(&mut self, view: &NativeRenderWorldView<'_>) -> usize {
        if self.selection.squads().is_empty() ||
            self.width < 750 || self.height < 400 {
            return 0;
        }
        let left = self.width - 318;
        let mut row = 0usize;
        for &owner in self.selection.squads() {
            let Some(squad) = view.roster.get(owner) else { continue };
            if !view.is_local_player_squad(owner) { continue; }
            let mut label = squad.source_hotkey_number
                .map_or_else(|| "Squad".to_owned(),
                    |number| format!("Squad {number}"));
            if let Some(name) = squad.source_name.as_deref()
                .filter(|name| !name.trim().is_empty())
            {
                label.push_str(": ");
                label.push_str(name);
            }
            if let Some(parent) = view.carrier_squad_parent(owner) {
                match parent {
                    Some(id) if view.combat.ship(id).is_some_and(|ship|
                        !ship.vitals.is_dead()) =>
                        label.push_str(&format!(" C:{id}")),
                    Some(_) => label.push_str(" C:dead"),
                    None => label.push_str(" C:orphan"),
                }
            }
            let command = view.commands.current_kind(owner)
                .map_or_else(|| "Idle".to_owned(), |kind| format!("{kind:?}"));
            let status = if let Some(enemy) = view.commands.selected_enemy(owner)
                .and_then(|enemy| view.roster.get(enemy))
            {
                format!("{label}: {command} (enemy side {})", enemy.side)
            } else {
                format!("{label}: {command}")
            };
            let y = 16 + row * (text::HEIGHT + 9);
            if y + text::HEIGHT + 10 >= self.height / 2 { break; }
            for pixel_y in (y - 3)..(y + text::HEIGHT + 6) {
                self.pixels[pixel_y * self.width + left
                    ..pixel_y * self.width + left + 306].fill(0x17283e);
            }
            let status = text::fit(&status, 290);
            text::draw_at(&mut self.pixels, self.width,
                left + 8, y, status, 1, [221, 236, 249]);
            row += 1;
            if row == 8 { break; }
        }
        row
    }

    /// The live source Squad.GetShootingStrategy, including user changes
    /// since export. The corresponding weapon targeting is read from this
    /// metadata whenever the squad has no active command.
    fn draw_selected_priority(&mut self, view: &NativeRenderWorldView<'_>) {
        if self.selection.squads().is_empty() || self.width < 520 ||
            self.height < 430 { return; }
        let first = self.selection.squads().first().and_then(|&owner|
            view.player_authority.player_shooting_strategy(owner));
        let label = match first {
            Some(shooting) if self.selection.squads().iter().all(|&owner|
                view.player_authority.player_shooting_strategy(owner) == Some(shooting)
            ) => format!("Shooting priority: {} (S to choose)", shooting.name),
            Some(_) => "Shooting priority: mixed (S to choose)".to_owned(),
            None => "Shooting priority unavailable".to_owned(),
        };
        // Unlike the client-only hover feedback, this renderer method
        // also builds in headless-only configurations. The glyph renderer
        // already clips to the framebuffer without client-only text::fit.
        let w = text::width(&label, 1);
        let x = self.width.saturating_sub(w) / 2;
        text::draw_at(&mut self.pixels, self.width, x,
            self.height - 190, &label, 1, [175, 207, 227]);
        let mut count = 0usize;
        let mut first_speed = None;
        let mut same_speed = true;
        for &owner in self.selection.squads() {
            if let Some(speed) = view.player_authority.player_matched_speed(owner) {
                count += 1;
                if let Some(first) = first_speed {
                    same_speed &= speed == first;
                } else {
                    first_speed = Some(speed);
                }
            }
        }
        if let Some(speed) = first_speed {
            let value = if count == self.selection.squads().len() && same_speed {
                format!("Matched speed: {speed:.2}")
            } else {
                format!("{count}/{} squads have matched speed",
                    self.selection.squads().len())
            };
            let x = self.width.saturating_sub(text::width(&value, 1)) / 2;
            text::draw_at(&mut self.pixels, self.width,
                x, self.height - 216, &value, 1, [188, 217, 255]);
        }
        let cease_count = self.selection.squads().iter().filter(|&&owner|
            view.player_authority.player_cease_fire(owner) == Some(true)).count();
        if cease_count > 0 {
            let label = format!("{cease_count}/{} squads set to Cease Fire",
                self.selection.squads().len());
            let x = self.width.saturating_sub(text::width(&label, 1)) / 2;
            text::draw_at(&mut self.pixels, self.width,
                x, self.height - 229, &label, 1, [255, 201, 182]);
        }
        let chase_count = self.selection.squads().iter().filter(|&&owner|
            view.player_authority.player_should_chase(owner)).count();
        if chase_count > 0 {
            let label = format!("{chase_count}/{} squads chasing (E to enable, C to hold)",
                self.selection.squads().len());
            let x = self.width.saturating_sub(text::width(&label, 1)) / 2;
            text::draw_at(&mut self.pixels, self.width,
                x, self.height - 203, &label, 1, [197, 222, 165]);
        }
        let locked_count = self.selection.squads().iter().filter(|&&owner|
            view.player_authority.player_permissions(owner)
                .is_some_and(|permission| permission.locked_on)
        ).count();
        if locked_count > 0 {
            let label = format!("{locked_count}/{} squads locked on (O to toggle)",
                self.selection.squads().len());
            let x = self.width.saturating_sub(text::width(&label, 1)) / 2;
            text::draw_at(&mut self.pixels, self.width,
                x, self.height - 176, &label, 1, [255, 205, 132]);
        }
    }

    /// Present the canonical 40-entry source registry. Current selection
    /// is read from the SAME live metadata used by automatic weapon inputs;
    /// different selected strategies produce no misleading highlighted value.
    fn draw_shooting_menu(&mut self, view: &NativeRenderWorldView<'_>) {
        // Cover the battlefield under the modal without creating another
        // surface, renderer or dynamically allocated panel bitmap.
        let Some(first) = tactical_hud::shooting_rect(self.width, self.height, 0)
            else { return };
        let Some(last) = tactical_hud::shooting_rect(self.width, self.height, 39)
            else { return };
        let left = first.left.saturating_sub(12);
        let right = (last.right + 12).min(self.width);
        let top = first.top.saturating_sub(27);
        let bottom = (last.bottom + 12).min(self.height);
        for y in top..bottom {
            self.pixels[y * self.width + left
                ..y * self.width + right].fill(0x101d2e);
        }
        text::draw_at(&mut self.pixels, self.width, left + 12,
            top + 6, "SHOOTING PRIORITY - arrows + Enter or click / S or Esc cancels",
            1, [225, 235, 250]);
        let selected = self.selection.squads().iter()
            .filter_map(|&owner| view.player_authority.player_shooting_strategy(owner))
            .map(|value| value.id)
            .fold(None, |current, value| match current {
                None => Some(value),
                Some(other) if other == value => Some(value),
                _ => Some(0),
            });
        for (index, &name) in bees_hivemind::protocol::SHOOTING_STRATEGIES.iter().enumerate() {
            let Some(rect) = tactical_hud::shooting_rect(self.width, self.height, index)
                else { return };
            let active = selected == Some((index + 1) as u8);
            let focused = self.focused_shooting_strategy == (index + 1) as u8;
            for y in rect.top..rect.bottom {
                self.pixels[y * self.width + rect.left
                    ..y * self.width + rect.right].fill(
                        if focused { 0x546d83 }
                        else if active { 0x476b70 } else { 0x23344d });
            }
            let label = format!("{:>2}: {name}", index + 1);
            text::draw_at(&mut self.pixels, self.width,
                rect.left + 8, rect.top + 5, &label, 1,
                if active { [247, 255, 204] }
                else if focused { [255, 255, 255] }
                else { [227, 239, 252] });
        }
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_pluto_reinforcements_scout(
        &mut self, view: &NativeRenderWorldView<'_>, scout: i64, show_instruction: bool,
    ) -> bool {
        let Some(hull) = view.combat.ship_body(scout).and_then(|body| body.primary_bounds())
        else { return false; };
        super::campaign_dialogue::draw_pluto_scout_selection(
            &mut self.pixels, self.width, self.width, self.camera, hull, show_instruction,
        )
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_pluto_scout_hint(&mut self, hint: &str) {
        super::campaign_dialogue::PlutoScoutTutorial::draw(
            &mut self.pixels, self.width, self.width, hint,
        );
    }

    /// Display the current command prompt or hovered action in the framebuffer.
    #[cfg(feature = "client")]
    pub fn draw_tactical_feedback(&mut self, feedback: &str) {
        if self.width < 520 || self.height < 250 ||
            self.show_shooting_menu { return; }
        let hint = self.hovered_tactical_action
            .map(tactical_hud::HudAction::hint)
            .unwrap_or(feedback);
        if hint.is_empty() { return; }
        let message = text::fit(hint, self.width.saturating_sub(72).min(760));
        let w = (text::width(message, 1) + 20).min(self.width);
        let left = (self.width - w) / 2;
        // The 24-action strip now occupies five rows starting at
        // height-164; place the transient feedback ABOVE the entire panel,
        // not across its first row where it blocks tactical button labels.
        let top = if self.height >= 430 { self.height - 196 }
            else { self.height - 42 };
        for y in top..(top + text::HEIGHT + 12).min(self.height) {
            self.pixels[y * self.width + left
                ..y * self.width + left + w].fill(0x16263a);
        }
        text::draw_at(&mut self.pixels, self.width,
            left + 10, top + 6, message, 1, [231, 237, 248]);
    }

    /// Source HUD and LAN clients share this pixel-only help presentation.
    /// Caller provides the controls actually available for its authenticated
    /// command surface; neither copy of the UI owns a gameplay command.
    #[cfg(feature = "client")]
    pub(super) fn draw_help_panel(
        pixels: &mut [u32], width: usize, height: usize,
        lines: &[&str], sections: &[usize],
    ) {
        Self::draw_help_panel_with_highlight(pixels, width, height, lines, sections, None);
    }

    #[cfg(feature = "client")]
    fn help_panel_bounds(width: usize, height: usize, rows: usize)
        -> Option<(usize, usize, usize, usize)>
    {
        if width < 490 || height < 400 { return None; }
        let panel_height = (rows * (text::HEIGHT + 5) + 28).min(height);
        let panel_width = (width - 40).min(875);
        Some(((width - panel_width) / 2, (height - panel_height) / 2,
            panel_width, panel_height))
    }

    #[cfg(feature = "client")]
    fn draw_help_panel_with_highlight(
        pixels: &mut [u32], width: usize, height: usize,
        lines: &[&str], sections: &[usize], highlighted: Option<usize>,
    ) {
        if pixels.len() != width * height { return; }
        let Some((left, top, panel_width, panel_height)) =
            Self::help_panel_bounds(width, height, lines.len()) else { return; };
        let line_height = text::HEIGHT + 5;
        for y in top..top + panel_height {
            pixels[y * width + left..y * width + left + panel_width]
                .fill(if y < top + 3 { 0x5985aa } else { 0x101c2b });
        }
        for (index, line) in lines.iter().enumerate() {
            let y = top + 12 + index * line_height;
            if y + text::HEIGHT > top + panel_height { break; }
            let color = if highlighted == Some(index) {
                for row in y.saturating_sub(2)..(y + text::HEIGHT + 3).min(top + panel_height) {
                    pixels[row * width + left + 12..row * width + left + panel_width - 12]
                        .fill(0x294763);
                }
                [255, 255, 255]
            } else if index == 0 { [239, 247, 255] }
                else if sections.contains(&index) { [137, 195, 235] }
                else { [209, 220, 233] };
            let label = text::fit(line, panel_width.saturating_sub(32));
            text::draw_at(pixels, width, left + 16, y, label, 1, color);
        }
    }

    /// Original GameMenus.ShowLevelSummary adapted to the native
    /// authoritative match receipt. The window prepares cached strings
    /// only when the result/owner changes; this renderer merely rasterizes
    /// the already committed, read-only physical score counters.
    #[cfg(feature = "client")]
    pub fn draw_match_summary(&mut self, lines: &[&str], highlighted: Option<usize>) {
        Self::draw_help_panel_with_highlight(
            &mut self.pixels, self.width, self.height, lines, &[0, 1], highlighted,
        );
    }

    #[cfg(feature = "client")]
    pub fn help_panel_row_at(&self, x: f32, y: f32, rows: usize) -> Option<usize> {
        let (left, top, width, height) = Self::help_panel_bounds(self.width, self.height, rows)?;
        let start = top + 12;
        if !((left + 12) as f32..(left + width - 12) as f32).contains(&x) ||
            !(start as f32..(top + height) as f32).contains(&y)
        {
            return None;
        }
        let row = (y as usize - start) / (text::HEIGHT + 5);
        (row < rows).then_some(row)
    }

    /// Local settings draw into the existing window framebuffer. Gameplay
    /// input is suspended by the client modal; this never touches CombatWorld.
    #[cfg(feature = "client")]
    pub fn draw_control_settings(
        &mut self, controls: &super::NativeControls,
    ) {
        controls.draw(&mut self.pixels,self.width,self.height);
    }

    /// F1 help uses the same static source-control wording on every world,
    /// without building a string or allocating a second framebuffer.
    #[cfg(feature = "client")]
    /// The in-battle menu shares the ordinary input-free help-panel raster.
    /// Rows are actionable only through the local window's edge-triggered
    /// input handler, never through a physical game event or remote session.
    #[cfg(feature = "client")]
    pub fn draw_battle_menu(
        &mut self,was_paused:bool,can_surrender:bool,can_restart:bool,
        can_save_level:bool,can_choose_squads:bool,can_switch_sides:bool,squad_practice:bool,
    ) {
        let surrender=if squad_practice {
            "S: leave practice and return to squad editor"
        } else if can_surrender {
            "S: surrender this battle (confirmation required)"
        } else {"S: surrender unavailable for this World"};
        let status=if was_paused {"Battle was already paused"}
            else {"Battle paused while menu is open"};
        // Keep the keyboard actions and clickable rows in one stable
        // order. Only FreePlay's fleet-owned session adds the source
        // "Choose New Squads" return to Squad Maker.
        let mut lines=[
            "BEES NATIVE  /  BATTLE MENU",
            "Esc or R: resume the battle",
            "H or F1: open controls and shortcuts",
            "C or F2: inspect the Fleet Codex",
            surrender,
            "Q: exit battle (return to library when launched there)",
            "", "", "", "", "", "",
        ];
        let mut count=6;
        if can_restart {
            lines[count]="N: restart this FreePlay battle (original fleet and map)";
            count+=1;
        }
        if can_save_level {
            lines[count]="L: save this authored setup as a named FreePlay Level";
            count+=1;
        }
        if can_choose_squads {
            lines[count]="B: choose new squads";
            count+=1;
        }
        if can_switch_sides {
            lines[count]="Z: switch factions for a new battle";
            count+=1;
        }
        lines[count]=status;
        count+=1;
        Self::draw_help_panel(&mut self.pixels,self.width,self.height,
            &lines[..count],&[0,count-1]);
    }

    /// Hit exactly the same centered action rows that the menu draws.
    /// Resume, Help, Codex, Surrender, Exit, FreePlay Restart and Save.
    #[cfg(feature = "client")]
    pub fn battle_menu_at(
        &self,x:f32,y:f32,can_restart:bool,can_save_level:bool,
        can_choose_squads:bool,can_switch_sides:bool,
    ) -> Option<usize> {
        let actions = [
            Some(0), Some(1), Some(2), Some(3), Some(4),
            can_restart.then_some(5), can_save_level.then_some(6),
            can_choose_squads.then_some(7), can_switch_sides.then_some(8),
        ];
        let row = Self::battle_menu_hit(self.width, self.height, x, y,
            actions.iter().flatten().count())?;
        actions.into_iter().flatten().nth(row)
    }

    #[cfg(feature = "client")]
    pub(super) fn battle_menu_hit(
        width: usize,height:usize,x:f32,y:f32,actions:usize,
    ) -> Option<usize> {

        if width < 490 || height < 400 ||
            !x.is_finite() || !y.is_finite() { return None; }
        let row_height = text::HEIGHT + 5;
        let panel_height = ((actions+2)*row_height + 28).min(height);
        let panel_width = width.saturating_sub(40).min(875);
        let left = (width - panel_width) / 2;
        let top = (height - panel_height) / 2;
        if x < (left + 16) as f32 ||
            x >= (left + panel_width - 16) as f32 { return None; }
        // Reject out-of-panel coordinates before converting floats to
        // indices. This also prevents malformed OS pointer positions from
        // producing overflowing row arithmetic in debug/native builds.
        if y < (top + 12 + row_height) as f32 ||
            y >= (top + 12 + (actions+1) * row_height) as f32 {
            return None;
        }
        let row = ((y - (top + 12) as f32) /
            row_height as f32) as usize;
        (1..=actions).contains(&row).then_some(row - 1)
    }

    /// Name an original authored FreePlay setup without stepping the World.
    /// The resulting manifest is committed by the host, not the renderer.
    #[cfg(feature = "client")]
    pub fn draw_save_level_form(
        &mut self, name: &str, supply: Option<(&str, u64)>, editing_supply: bool, invalid: bool,
    ) {
        let name = format!("Level name: {name}");
        let capacity = supply.map(|(text, minimum)|
            format!("Supply cap: {text} TSV  (starting fleet: {minimum} TSV)"));
        let mut lines = vec!["SAVE FREEPLAY LEVEL", name.as_str()];
        if let Some(capacity) = &capacity {
            lines.push(capacity);
            lines.push("Tab: switch fields");
        }
        lines.push("Enter: save   Esc: cancel   Ctrl+A: clear field");
        if invalid {
            lines.push("Enter a name and keep the supply cap at or above the starting fleet.");
        }
        Self::draw_help_panel_with_highlight(
            &mut self.pixels, self.width, self.height, &lines, &[0],
            Some(if editing_supply { 2 } else { 1 }),
        );
    }

    pub fn draw_controls_help(&mut self, wasd_camera: bool, spectator: bool, squad_practice: bool) {
        if spectator {
            let lines = &[
                "FISH TANK CONTROLS",
                "Left click a ship to follow it. Click empty space or pan to release.",
                if wasd_camera { "WASD / arrows / middle-drag: pan" }
                else { "Arrows / middle-drag: pan" },
                "Wheel or =/-: zoom   F: fit map   I: minimap   F6: edge pan",
                "Space: pause   N: single step   F12: game speed",
                "F1 or Escape: close controls",
            ];
            Self::draw_help_panel(&mut self.pixels, self.width, self.height, lines, &[0]);
            return;
        }
        let lines = &[
            "BEES NATIVE  /  CONTROLS",
            "F1/Esc: close   F2: Fleet Codex   F5: editable hotkeys",
            "SELECTION",
            "Left click: select ship   Drag: box select   Double click: ship type",
            "Ctrl/Shift+click: add/remove   Ctrl+A: all   1-0: squads",
            "PgUp / PgDn: cycle squads   Tab: next world",
            "CAMERA / GAME",
            if wasd_camera { "WASD / arrows / middle-drag: pan   Wheel or =/-: zoom" }
            else { "Right: move / attack   Middle-drag or arrows: pan   Wheel or =/-: zoom" },
            "F: fit map   I: minimap   Hold B: weapon ranges   F6: edge pan",
            if squad_practice { "Space: pause   N: single step   F12: game speed   F4: leave practice" }
            else { "Space: pause   N: single step   F12: game speed 1x/1.5x/2x   F4: surrender" },
            "COMMANDS",
            "C: hold   Shift+W: attack on sight   V: cease fire   E: chase",
            "G: guard   P: patrol   M: mine   H: heal   R: retreat",
            if wasd_camera {
                "Alt+S: shooting picker   Alt+A/S/D/W: conflicting native shortcuts"
            } else { "S: shooting priority   O: lock on   Y: match speed   U: free speed" },
            "K: beacon   Shift+I: detonate   Q: charge",
            "T: point fire   Hold J: fire   J+B: range+fire   X: stop",
            "Backspace: cancel target   F9: change local commander",
            "AUDIO / PERFORMANCE",
            if squad_practice { "F7: mute   F10/F11: effect level" }
            else { "F7: mute   Shift+F7: FreePlay fog   F10/F11: effect level" },
            "F8: performance   Shift+letters: shooting 1-16 and source tactics",
        ];
        Self::draw_help_panel(&mut self.pixels, self.width, self.height,
            lines, &[2, 6, 10, 17]);
    }

    /// Source FogOfWarVision is already sampled by the renderer. Refresh
    /// this small bitset at most once per simulation second, only for a
    /// real local player; no additional work runs in the headless learner.
    /// The original game keeps discovered classes for the player's Codex,
    /// even after an observed ship has died or left the visible viewport.
    fn observe_codex_discoveries(&mut self, view: &NativeRenderWorldView<'_>) {
        let Some(player_side) = view.player_authority.player_viewer_side()
            else { return };
        let owner = (view.world_id, view.episode_revision, player_side);
        if self.codex_owner != Some(owner) {
            self.codex_owner = Some(owner);
            self.codex_seen.fill(false);
            self.codex_scan_tick = None;
        }
        // Original campaigns unlock knowledge at authored mission endings.
        // A sighting cannot unlock later-story classes; non-campaign
        // skirmishes retain observed-hull discovery instead.
        if let Some((side, allowed)) = view.campaign_codex {
            self.codex_seen = if side == player_side {
                *allowed
            } else {
                [false; bees_sim::ship_assets::SHIP_TYPE_COUNT]
            };
            return;
        }
        let stride = (1.0 / f64::from(view.fixed_step_seconds))
            .round().max(1.0) as u64;
        if self.codex_scan_tick.is_some_and(|tick|
            tick == view.tick || view.tick.saturating_sub(tick) < stride
        ) {
            return;
        }
        self.codex_scan_tick = Some(view.tick);
        for (ship, body) in view.combat.render_ships() {
            let kind = usize::from(ship.ship_type);
            if kind < self.codex_seen.len() && !self.codex_seen[kind] &&
                self.fog_visible_at(view, body.motion.position)
            {
                self.codex_seen[kind] = true;
            }
        }
    }

    #[cfg(feature = "client")]
    pub fn codex_seen_types(&self)
        -> &[bool; bees_sim::ship_assets::SHIP_TYPE_COUNT]
    {
        &self.codex_seen
    }

    /// Gameplay Codex: class names use the *same* frozen native ship asset
    /// catalog as collision/rendering, while live health and capacity
    /// are read from CombatWorld. Never label a sampled damaged hull's
    /// stats as permanent class upgrades or estimate an unseen enemy.
    #[cfg(feature = "client")]
    pub fn draw_fleet_codex(
        &mut self, view: &NativeRenderWorldView<'_>, selected: u8,
    ) {
        let catalog = Self::source_ship_catalog();
        if self.width < 600 || self.height < 390 { return; }
        let panel_width = self.width.saturating_sub(36).min(860);
        let panel_height = self.height.saturating_sub(36).min(620);
        let left = (self.width - panel_width) / 2;
        let top = (self.height - panel_height) / 2;
        for y in top..top + panel_height {
            self.pixels[y * self.width + left..y * self.width + left + panel_width]
                .fill(if y < top + 3 { 0x5985aa } else { 0x101c2b });
        }
        text::draw_centered(&mut self.pixels, self.width, top + 18,
            "UNITED FLEET CODEX", 2, [232, 240, 250]);
        text::draw_centered(&mut self.pixels, self.width, top + 52,
            "F2 / Esc close   Up / Down browse   Source ship classes encountered", 1,
            [155, 178, 206]);

        let mut entries = self.codex_seen.iter().enumerate().filter(|(kind, seen)|
            **seen && *kind != usize::from(bees_sim::ship_assets::HUMAN_TARGET_TYPE)
        ).map(|(kind, _)| kind as u8).collect::<Vec<_>>();
        entries.sort_unstable();
        if entries.is_empty() {
            text::draw_centered(&mut self.pixels, self.width, top + 155,
                "No source ship classes discovered yet", 1, [232, 240, 250]);
            return;
        }
        // Two short columns hold the complete 23-class original roster at
        // ordinary desktop sizes; smaller windows page around the selection.
        let rows_per_col = 12_usize.min((panel_height.saturating_sub(174) /
            (text::HEIGHT + 12)).max(1));
        let page = rows_per_col * 2;
        let focus = entries.iter().position(|&kind| kind == selected).unwrap_or(0);
        let start = (focus / page) * page;
        for (offset, &kind) in entries.iter().skip(start).take(page).enumerate() {
            let col = offset / rows_per_col;
            let row = offset % rows_per_col;
            let x = left + 20 + col * (panel_width / 2);
            let y = top + 87 + row * (text::HEIGHT + 12);
            let name = catalog.by_type(kind).map(|item| item.name.as_str())
                .unwrap_or("Unknown ship");
            let line = format!("{}  {}", if kind == selected { ">" } else { " " }, name);
            text::draw_at(&mut self.pixels, self.width, x, y,
                &text::fit(&line, panel_width / 2 - 24), 1,
                if kind == selected { [255, 211, 130] } else { [198, 218, 233] });
        }
        let name = catalog.by_type(selected).map(|item| item.name.as_str())
            .unwrap_or("Unknown ship");
        let footer = view.combat.ships().iter().find(|ship|
            ship.ship_type == selected && !ship.vitals.is_dead() &&
            view.combat.ship_body(ship.entity_id)
                .is_some_and(|body| self.fog_visible_at(view, body.motion.position))
        ).map(|ship| format!(
            "Live {}: Health {}/{}  |  TSV {} / {}",
            name, ship.vitals.health(), ship.vitals.max_health(),
            ship.vitals.tsv(), ship.vitals.max_tsv(),
        )).unwrap_or_else(|| format!(
            "{}  |  No currently visible physical hull", name,
        ));
        text::draw_centered(&mut self.pixels, self.width,
            top + panel_height - 62, &text::fit(&footer, panel_width - 28),
            1, [255, 211, 130]);
        text::draw_centered(&mut self.pixels, self.width,
            top + panel_height - 32,
            &format!("{} of {} discovered classes",
                focus + 1, entries.len()), 1, [155, 178, 206]);
    }

    /// Original Ship.ShowShipStats reads an existing physical hull after
    /// a one-second hover. The live HUD presents the same authoritative
    /// health/TSV and faction, without adding a second ship data model.
    /// Enemy fog is checked AGAIN at draw time so a stale hover cannot
    /// reveal an obscured or destroyed hull.
    #[cfg(feature = "client")]
    pub fn draw_ship_inspection(
        &mut self, view: &NativeRenderWorldView<'_>, ship_id: i64,
        career: Option<&crate::fleet_inventory::NativeFleetCareerStats>,
    ) -> bool {
        if self.width < 440 || self.height < 300 { return false; }
        let Some(ship) = view.combat.ship(ship_id)
            .filter(|ship| !ship.vitals.is_dead()) else { return false };
        let Some(body) = view.combat.ship_body(ship_id)
            .filter(|body| body.active && self.fog_visible_at(view, body.motion.position))
            else { return false };
        let name = Self::source_ship_catalog().by_type(ship.ship_type)
            .map(|class| class.name.as_str()).unwrap_or("Unknown ship");
        let human_side = view.player_authority.player_human_side().unwrap_or(2);
        let faction = if ship.side == human_side { "Humans" }
            else if ship.side == 3 - human_side { "Bees" } else { "Neutral" };
        let banner = format!("{name}  |  {faction}");
        let life = format!("Health: {} / {}", ship.vitals.health(),
            ship.vitals.max_health());
        if self.spectator_mode {
            let identity = format!("Physical ship: {ship_id}");
            Self::draw_ship_inspection_panel(
                &mut self.pixels, self.width, self.height, &[&banner, &life, &identity],
            );
            return true;
        }
        let resources = format!("TSV: {} / {}", ship.vitals.tsv(),
            ship.vitals.max_tsv());
        let state = view.combat.ship_cease_fire(ship_id)
            .map(|stopped| if stopped { "Weapons: Cease fire" }
                else { "Weapons: Attack on sight" })
            .unwrap_or("Weapons: Current orders unavailable");
        let carrier = view.combat.game_striker_carrier(ship_id)
            .or_else(|| view.combat.policy_striker_carrier(ship_id))
            .or_else(|| view.combat.drone_carrier(ship_id));
        let formation = match carrier {
            Some(Some(parent)) if view.combat.ship(parent)
                .is_some_and(|carrier| !carrier.vitals.is_dead()) =>
                format!("Carrier: {parent}"),
            Some(Some(parent)) => format!("Carrier: {parent} (destroyed)"),
            Some(None) => "Carrier: Unassigned".to_owned(),
            None => format!("Physical ship: {ship_id}"),
        };
        let mut lines = vec![banner, life, resources, formation, state.to_owned()];
        // Hide private career information about enemy ships even when their
        // physical hull is currently visible through fog.
        if view.player_authority.player_viewer_side() == Some(ship.side) {
            if view.roster.owning_squad(ship_id).is_some_and(|owner|
                view.player_authority.player_owns_squad(owner, ship.side))
            {
                if let Some(career) = career {
                    append_fleet_career(&mut lines, career, ship.ship_type,
                        matches!(ship.ship_type, 4 | 9));
                } else {
                    lines.push("Permanent FleetShip career unavailable".to_owned());
                }
            }
            if let Some(in_combat) = view.combat.ship_in_combat(ship_id) {
                lines.push(format!("Combat activity: {}",
                    if in_combat { "Engaged" } else { "Idle" }));
            }
            if let Some(stats) = view.player_authority.player_ship_battle_statistics(ship_id) {
                let kills = stats.source_kills.map(|value| value.to_string())
                    .unwrap_or_else(|| "unavailable".to_owned());
                lines.push(format!("This battle: {} shots | {kills} kills",
                    stats.observed_turret_shots));
                lines.push(format!("Damage: {} dealt | {} received (TSV)",
                    stats.enemy_tsv_damage_done, stats.tsv_damage_received));
                if matches!(ship.ship_type, 4 | 9) {
                    if let Some(minerals) = stats.minerals_mined_this_level {
                        lines.push(format!("Minerals mined this battle: {minerals}"));
                    }
                }
                if stats.special_actions_recorded {
                    let special = match ship.ship_type {
                        0 => Some(("Charges started", stats.barge_charges_started)),
                        10 => Some(("Explosions", stats.fire_barge_explosions)),
                        17 => Some(("Minions spawned", stats.queen_minions_spawned)),
                        18 => Some(("Beacons deployed", stats.scout_beacons_deployed)),
                        19 => Some(("Bombs dropped", stats.striker_bombs_dropped)),
                        22 => Some(("Detonations", stats.yellow_jacket_detonations)),
                        _ => None,
                    };
                    if let Some((name, count)) = special {
                        lines.push(format!("{name} this battle: {count}"));
                    }
                } else if matches!(ship.ship_type, 0 | 10 | 17 | 18 | 19 | 22) {
                    lines.push("This battle's special action history unavailable".to_owned());
                }
            } else {
                lines.push("This battle's activity is unavailable".to_owned());
            }
        }
        let displayed = lines.iter().map(String::as_str).collect::<Vec<_>>();
        Self::draw_ship_inspection_panel(
            &mut self.pixels, self.width, self.height, &displayed,
        );
        true
    }

    /// Identical original ship-stat panel for local and authenticated LAN
    /// views. Caller supplies only data already authorized for this viewer.
    /// In particular, LAN must not infer an enemy FleetShip's private TSV.
    #[cfg(feature = "client")]
    pub(super) fn draw_ship_inspection_panel(
        pixels: &mut [u32], width: usize, height: usize,
        lines: &[&str],
    ) {
        if width < 440 || height < 300 || pixels.len() != width * height {
            return;
        }
        let panel_width = (lines.iter().map(|line| text::width(line, 1))
            .max().unwrap_or(0) + 26).min(width.saturating_sub(28));
        let left = 14;
        let top = 65;
        let bottom = (top + lines.len() * (text::HEIGHT + 7) + 18).min(height);
        for y in top..bottom {
            pixels[y * width + left..y * width + left + panel_width]
                .fill(if y < top + 3 { 0x5985aa } else { 0x101c2b });
        }
        for (index, line) in lines.iter().enumerate() {
            let label = text::fit(line, panel_width.saturating_sub(20));
            text::draw_at(pixels, width,
                left + 10, top + 11 + index * (text::HEIGHT + 7), label,
                1, if index == 0 { [237, 245, 254] } else { [203, 223, 237] });
        }
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_fish_tank_score(
        &mut self, episode: u64, total: u64, finished: u64, score: super::FishTankScore,
        history: Option<super::FishTankScore>,
    ) {
        super::draw_fish_tank_score(&mut self.pixels, self.width, self.width,
            episode, total, finished, score, history);
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_spectator_camera_status(
        &mut self, view: &NativeRenderWorldView<'_>, follow: Option<i64>,
    ) {
        let target = follow.and_then(|id| view.combat.ship(id)).map(|ship| {
            let name = Self::source_ship_catalog().by_type(ship.ship_type)
                .map_or("Unknown ship", |class| class.name.as_str());
            (name, ship.vitals.health(), ship.vitals.max_health())
        });
        super::draw_spectator_camera_status(&mut self.pixels, self.width, self.width, target);
    }

    /// F8 toggles measurements on the actual player window. Keep a small,
    /// fixed top-right readout separate from the authoritative combat world,
    /// its simulation RNG and recorded player actions. The HUD consumes only
    /// completed tick and finished framebuffer timings, never a target FPS.
    #[cfg(feature = "client")]
    pub fn draw_live_performance(&mut self, label: &str) {
        if self.width < 460 || self.height < 200 { return; }
        let label = text::fit(label, self.width.saturating_sub(36));
        let width = text::width(label, 1) + 16;
        let left = self.width.saturating_sub(width + 12);
        let top = 12_usize;
        let bottom = (top + text::HEIGHT + 12).min(self.height);
        for y in top..bottom {
            self.pixels[y * self.width + left
                ..y * self.width + left + width].fill(0x16263a);
        }
        text::draw_at(&mut self.pixels, self.width,
            left + 8, top + 6, label, 1, [235, 244, 252]);
    }

    fn draw_battle_result(
        &mut self, view: &NativeRenderWorldView<'_>, result: bees_sim::episode_terminal::EpisodeTerminalResult,
    ) {
        let title = battle_outcome_label(result);
        let reason = battle_outcome_reason(view, result);
        let detail = format!("{reason}  /  {:.2} s", result.duration_seconds);
        let context = format!("World {}  /  Episode {}", view.world_id.0, view.episode_revision + 1);
        let player_summary = view.player_authority.player_viewer_side()
            .and_then(|side| view.player_match_for_side(side))
            .map(|(score, counts)| match counts {
                Some((lost, returned, kills)) =>
                    format!("Score {score:+}  |  Lost {lost}  Returned {returned}  Kills {kills}"),
                // An older career checkpoint can contain a valid score
                // without a complete per-match counter history. Missing
                // counts are unknown, not measured zeros.
                None => format!("Score {score:+}"),
            });
        let mined_total = view.player_authority.player_viewer_side()
            .and_then(|side| view.minerals_mined_for_side(side));
        // Present all authentic FleetShip casualties, rather than fitting
        // the entire roster to one line and silently dropping later classes.
        // This cold-path allocation is limited to the terminal result UI.
        let available_width = self.width.saturating_sub(40).max(1);
        let mut loss_rows = Vec::<String>::new();
        if let Some(losses) = view.player_authority.player_viewer_side()
            .and_then(|side| view.loss_types_for_side(side)) {
            let catalog = Self::source_ship_catalog();
            let mut line = String::from("Lost by class:");
            let mut has_losses = false;
            for (type_id, amount) in losses.iter().enumerate() {
                if *amount == 0 { continue; }
                has_losses = true;
                let name = catalog.by_type(type_id as u8)
                    .map_or("Unknown", |ship| ship.name.as_str());
                let entry = format!("{name}:{amount}");
                let next = format!("{line}  {entry}");
                if line != "Lost by class:" &&
                    text::width(&next, 1) > available_width {
                    loss_rows.push(line);
                    line = format!("  {entry}");
                } else {
                    line = next;
                }
            }
            if has_losses { loss_rows.push(line); }
        }
        let title_scale = if self.width >= 400 && self.height >= 176 { 2 } else { 1 };
        let top = if self.height >= 200 { 20 } else { 0 };
        let width = (text::width(&title, title_scale).max(text::width(&detail, 1))
            .max(text::width(&context, 1))
            .max(player_summary.as_deref().map_or(0, |row| text::width(row, 1)))
            .max(loss_rows.iter().map(|row| text::width(row, 1))
                .max().unwrap_or(0)) +
            40).min(self.width);
        let left = (self.width - width) / 2;
        let panel_height = (title_scale + 2) * text::HEIGHT + 20 +
            usize::from(player_summary.is_some()) * (text::HEIGHT + 4) +
            loss_rows.len() * (text::HEIGHT + 4) +
            usize::from(mined_total.is_some_and(|amount| amount > 0)) *
                (text::HEIGHT + 4);
        for y in top..(top + panel_height).min(self.height) {
            let start = y * self.width + left;
            self.pixels[start..start + width].fill(if y < top + 2 { 0xe1a34b } else { 0x152133 });
        }
        text::draw_centered(&mut self.pixels, self.width, top + 8, &context, 1, [155, 178, 206]);
        let title_top = top + 8 + text::HEIGHT;
        text::draw_centered(&mut self.pixels, self.width, title_top, &title, title_scale, [239, 247, 255]);
        text::draw_centered(&mut self.pixels, self.width, title_top + title_scale * text::HEIGHT,
            &detail, 1, [194, 211, 230]);
        if let Some(summary) = player_summary {
            text::draw_centered(&mut self.pixels, self.width,
                title_top + (title_scale + 1) * text::HEIGHT + 4,
                &summary, 1, [198, 231, 248]);
        }
        for (index, row) in loss_rows.iter().enumerate() {
            text::draw_centered(&mut self.pixels, self.width,
                title_top + (title_scale + 2) * text::HEIGHT + 8 +
                    index * (text::HEIGHT + 4),
                &text::fit(row, width.saturating_sub(12)),
                1, [198, 231, 248]);
        }
        if let Some(mined) = mined_total.filter(|&value| value > 0) {
            text::draw_centered(&mut self.pixels, self.width,
                title_top + (title_scale + 2) * text::HEIGHT + 8 +
                    loss_rows.len() * (text::HEIGHT + 4),
                &format!("Mined by player: {mined} TSV"), 1, [198, 231, 248]);
        }
    }

    #[cfg(feature = "client")]
    fn fish_tank_offer_layout(&self) -> Option<(tactical_hud::HudRect, [tactical_hud::HudRect; 2])> {
        let width = self.width.saturating_sub(20).min(470);
        let height = 125;
        if width < 220 || self.height < height + 20 { return None; }
        let left = (self.width - width) / 2;
        let top = (self.height - height) / 2;
        let panel = tactical_hud::HudRect { left, top, right: left + width, bottom: top + height };
        let button = |left, right| tactical_hud::HudRect {
            left, right, top: top + 83, bottom: top + 111,
        };
        let middle = left + width / 2;
        Some((panel, [button(left + 12, middle - 4), button(middle + 4, left + width - 12)]))
    }

    #[cfg(feature = "client")]
    pub(crate) fn fish_tank_offer_hit(&self, x: f32, y: f32) -> Option<bool> {
        let (_, [open, stay]) = self.fish_tank_offer_layout()?;
        if open.contains(x, y) { Some(true) }
        else if stay.contains(x, y) { Some(false) }
        else { None }
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_fish_tank_offer(&mut self, hovered: Option<bool>) {
        let Some((panel, buttons)) = self.fish_tank_offer_layout() else { return; };
        let mut fill = |rect: tactical_hud::HudRect, color| {
            for y in rect.top..rect.bottom {
                let start = y * self.width;
                self.pixels[start + rect.left..start + rect.right].fill(color);
            }
        };
        fill(panel, 0x101c2b);
        for (index, button) in buttons.into_iter().enumerate() {
            fill(button, if hovered == Some(index == 0) { 0x456c78 } else { 0x263e57 });
        }
        let lines = [
            ("Fish Tank unlocked", 12),
            ("Open Fish Tank and leave this battle?", 34),
            ("You can also open it from the game library.", 54),
        ];
        let max_width = panel.right - panel.left - 24;
        for (line, offset) in lines {
            text::draw_at(&mut self.pixels, self.width, panel.left + 12, panel.top + offset,
                text::fit(line, max_width), 1, [235, 244, 252]);
        }
        for (button, label) in buttons.into_iter().zip(["Open Fish Tank (Y)", "Keep playing (N)"]) {
            text::draw_at(&mut self.pixels, self.width, button.left + 6, button.top + 8,
                text::fit(label, button.right - button.left - 12), 1, [235, 244, 252]);
        }
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_surrender_confirmation(&mut self) {
        Self::draw_surrender_panel(&mut self.pixels, self.width, self.height);
    }

    #[cfg(feature = "client")]
    pub(super) fn draw_surrender_panel(pixels: &mut [u32], width: usize, height: usize) {
        Self::draw_help_panel(pixels, width, height, &[
            "SURRENDER THIS BATTLE?",
            "All your deployed ships will be permanently destroyed.",
            "This ends the battle in defeat.",
            "Y: surrender   N or Esc: cancel",
        ], &[3]);
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_campaign_tooltip(&mut self, message: &str, index: usize, end: usize) {
        super::campaign_dialogue::draw_campaign_tooltip(
            &mut self.pixels, self.width, self.width, message, index, end,
        );
    }

    #[cfg(feature = "client")]
    pub(crate) fn draw_campaign_dialogue(
        &mut self, speaker: &str, message: &str, elapsed_seconds: f32,
    ) {
        let panel_width = self.width.min(680);
        let portrait_box = if panel_width >= 360 && self.height >= 160 { 82 } else { 0 };
        let text_left_offset = 14 + if portrait_box > 0 { portrait_box + 12 } else { 0 };
        let text_width = panel_width.saturating_sub(text_left_offset + 14).max(1);
        let (visible_message, speaking_frame) =
            super::campaign_dialogue::revealed_dialogue_text(message, elapsed_seconds);
        // Measure the COMPLETE authored message once per draw, so the
        // panel and portrait never jump while the text is being typed.
        let mut rest = message;
        let mut lines = Vec::new();
        while !rest.is_empty() {
            let prefix = text::fit(rest, text_width);
            if prefix.is_empty() { break; }
            let length = if prefix.len() == rest.len() { prefix.len() }
                else { prefix.rfind(' ').filter(|&index| index != 0).unwrap_or(prefix.len()) };
            lines.push(&rest[..length]);
            rest = rest[length..].trim_start();
        }
        let panel_height = ((lines.len() + 2) * text::HEIGHT + 22)
            .max(portrait_box + 24).min(self.height);
        let top = self.height - panel_height;
        let left = (self.width - panel_width) / 2;
        for y in top..self.height {
            let color = if y == top { 0x75dbab } else { 0x111e2e };
            self.pixels[y * self.width + left..y * self.width + left + panel_width].fill(color);
        }
        if portrait_box != 0 {
            draw_dialogue_portrait(
                &mut self.pixels, self.width, self.width, self.height,
                speaker, left + 10, top + 12, portrait_box, speaking_frame,
            );
        }
        let text_left = left + text_left_offset;
        text::draw_at(&mut self.pixels, self.width, text_left, top + 6,
            speaker, 1, [117, 219, 171]);
        let mut y = top + 9 + text::HEIGHT;
        let mut remaining = visible_message.chars().count();
        for line in lines {
            let count = line.chars().count();
            let drawn = if remaining >= count { line } else {
                let end = line.char_indices().nth(remaining)
                    .map_or(line.len(), |(offset, _)| offset);
                &line[..end]
            };
            if !drawn.is_empty() {
                text::draw_at(&mut self.pixels, self.width, text_left, y,
                    drawn, 1, [239, 247, 255]);
            }
            remaining = remaining.saturating_sub(count + 1);
            y += text::HEIGHT;
        }
        text::draw_at(&mut self.pixels, self.width, text_left, y + 4,
            "L reveal/next  /  K dismiss", 1, [155, 178, 206]);
    }

    fn render_obstacle_debris(
        &mut self, view: &NativeRenderWorldView<'_>, counts: &mut NativeRenderCounts,
    ) {
        use bees_sim::combat_world::CombatEvent;
        if self.begin_obstacle_debris_frame(view.world_id, view.episode_revision, view.tick) {
            for event in view.combat.events() {
                if let CombatEvent::FireTankObstacleBrokenApart {
                    obstacle_id, origin, bounds, debris, ..
                } = *event {
                    self.record_obstacle_debris(view.tick, obstacle_id, origin, bounds, debris);
                }
            }
        }
        let (pieces, culled) = self.draw_obstacle_debris(
            VisualClock::at_tick(view.tick, view.fixed_step_seconds),
        );
        counts.pieces += pieces;
        counts.culled_pieces += culled;
    }

    /// Once per source frame, not once per rendered/interpolated frame.
    pub(super) fn begin_obstacle_debris_frame(&mut self, world: WorldId,
        revision: u64, tick: u64) -> bool {
        let frame = (world, revision, tick);
        if self.debris_frame == Some(frame) { return false; }
        if self.debris_frame.is_some_and(|previous| (previous.0, previous.1) != (world, revision)) {
            self.obstacle_debris.clear();
        }
        self.debris_frame = Some(frame);
        true
    }

    pub(super) fn record_obstacle_debris(&mut self, born: u64, obstacle_id: i64,
        origin: Vec2, bounds: Aabb, config: Option<bees_sim::map_object::FireTankDebrisConfig>) {
        if !origin.is_finite() || !bounds.min.is_finite() || !bounds.max.is_finite() ||
            bounds.min.x > bounds.max.x || bounds.min.y > bounds.max.y { return; }
        let config = config.unwrap_or_default();
        if !config.valid() { return; }
        // Obstacle.BreakApart uses the original Unity/Mono System.Random
        // sequence. Keep this isolated from all authoritative gameplay RNG.
        let float_hash = |value: f32| if value == 0.0 { 0 } else { value.to_bits() as i32 };
        let seed = (obstacle_id as i32).wrapping_mul(397) ^
            float_hash(origin.x) ^ float_hash(origin.y);
        let mut random = DotNetRandom::new(seed);
        let sprite_count = fire_tank_debris_atlas().sprites.len();
        for _ in 0..config.count {
            let sprite = random.next(sprite_count as u32) as usize;
            let position = bounds.min + Vec2::new(
                (bounds.max.x - bounds.min.x) * next_source_random_float(&mut random),
                (bounds.max.y - bounds.min.y) * next_source_random_float(&mut random),
            );
            let radial = position - origin;
            let direction = if radial.length_squared() < 0.01 {
                let angle = next_source_random_float(&mut random) * std::f32::consts::TAU;
                Vec2::new(angle.cos(), angle.sin())
            } else {
                radial * radial.length_squared().sqrt().recip()
            };
            let spread = Vec2::new(
                next_source_random_float(&mut random) * 2.0 - 1.0,
                next_source_random_float(&mut random) * 2.0 - 1.0,
            ) * 0.35;
            let direction = direction + spread;
            let direction = direction * direction.length_squared().sqrt().recip();
            let speed = config.min_speed + (config.max_speed - config.min_speed) *
                next_source_random_float(&mut random);
            let velocity = direction * speed;
            let spin = -config.max_spin + (config.max_spin - -config.max_spin) *
                next_source_random_float(&mut random);
            // ObstacleDebrisPiece.Setup clamps the randomized duration to
            // 0.01 seconds before its first Update.
            let lifetime = (config.lifetime * (0.8 + (1.2 - 0.8) *
                next_source_random_float(&mut random))).max(0.01);
            let scale = config.min_scale + (config.max_scale - config.min_scale) *
                next_source_random_float(&mut random);
            // Obstacle.BreakApart samples the piece rotation in Setup only
            // after speed, spin, lifetime and scale have been selected.
            let rotation = next_source_random_float(&mut random) * 360.0;
            self.obstacle_debris.push(ObstacleDebris {
                born, position, velocity, rotation, spin, lifetime,
                damping: config.damping, scale,
                sprite,
            });
        }
    }

    pub(super) fn draw_obstacle_debris(&mut self, clock: VisualClock) -> (usize, usize) {
        let age = |born| clock.age(born).unwrap_or(0.0);
        self.obstacle_debris.retain(|piece| age(piece.born) < piece.lifetime);
        let mut culled = 0;
        for index in 0..self.obstacle_debris.len() {
            let piece = &self.obstacle_debris[index];
            let seconds = age(piece.born);
            let damping_distance = if piece.damping == 0.0 { seconds }
                else { -(-piece.damping * seconds).exp_m1() / piece.damping };
            let position = piece.position + piece.velocity * damping_distance;
            let alpha = ((1.0 - seconds / piece.lifetime) / 0.4).min(1.0);
            let angle = (piece.rotation + piece.spin * seconds).to_radians();
            let atlas = fire_tank_debris_atlas();
            let scale = piece.scale * self.camera.pixels_per_unit / atlas.pixels_per_unit;
            if !self.draw_sprite(&atlas.sprites[piece.sprite], position, angle, scale, alpha) {
                culled += 1;
            }
        }
        (self.obstacle_debris.len(), culled)
    }

    /// Presentation uses only the visible damage state; no FireTankConfig
    /// or replica of the authoritative MapObject is needed on a LAN peer.
    pub(super) fn draw_fire_tank(&mut self, entity_id: i64, health: i32,
        max_health: i32, pose: Pose, variant: Option<u8>,
        smoke_positions: Option<[Vec2; 3]>, smoke_fps: Option<f32>,
        has_smoke: Option<bool>,
        smoke_elapsed_seconds: Option<f32>,
        seconds: f32) -> bool {
        let Some(stage) = super::fire_tank_sprite_stage(health, max_health) else {
            return false;
        };
        self.draw_fire_tank_stage(entity_id, stage, pose, variant,
            smoke_positions, smoke_fps, has_smoke,
            smoke_elapsed_seconds.unwrap_or(seconds))
    }

    /// A visible damage sprite does not require knowing the physical
    /// MapObject's exact health. Use the identical artwork in both clients.
    pub(super) fn draw_fire_tank_stage(&mut self, entity_id: i64, stage: u8,
        pose: Pose, source_variant: Option<u8>,
        smoke_positions: Option<[Vec2; 3]>, smoke_fps: Option<f32>,
        has_smoke: Option<bool>, smoke_elapsed_seconds: f32) -> bool {
        if entity_id <= 0 || stage > 3 || !pose.position.is_finite() ||
            !pose.rotation_degrees.is_finite() || !smoke_elapsed_seconds.is_finite() ||
            smoke_fps.is_some_and(|fps| !fps.is_finite()) ||
            smoke_positions.is_some_and(|points| points.iter().any(|point| !point.is_finite())) { return false; }
        static BODY: OnceLock<SpriteAtlas> = OnceLock::new();
        static SMOKE: OnceLock<SpriteAtlas> = OnceLock::new();
        let body = BODY.get_or_init(|| SpriteAtlas::decode(include_bytes!("../../../../assets/fire-tank-body.rgba")));
        const STAGES: usize = 4;
        let stage = usize::from(stage);
        // Stable cosmetic variation across frames, independent of gameplay RNG.
        let variant_count = body.sprites.len() / STAGES;
        if variant_count == 0 { return false; }
        let variant = source_variant.map(usize::from)
            .unwrap_or_else(|| entity_id as usize % variant_count);
        if variant >= variant_count { return false; }
        let angle = pose.rotation_degrees.to_radians();
        let drawn = self.draw_sprite(&body.sprites[variant * STAGES + stage], pose.position, angle,
            self.camera.pixels_per_unit / body.pixels_per_unit, 1.0);
        if stage == 0 || has_smoke == Some(false) { return drawn; }

        let smoke = SMOKE.get_or_init(|| SpriteAtlas::decode(include_bytes!("../../../../assets/fire-tank-smoke.rgba")));
        let frame_count = smoke.sprites.len();
        if frame_count == 0 { return drawn; }
        // Reduce the frame before adding each plume's offset. A very long
        // running Level can saturate a float-to-usize cast; adding the plume
        // first would then overflow in debug builds.
        let fps = smoke_fps.unwrap_or(5.0);
        let frame = if fps > 0.0 {
            ((smoke_elapsed_seconds * fps) as usize) % frame_count
        } else { 0 };
        // CanisterBomb.SmokePositions, in prefab-local coordinates.
        let offsets = smoke_positions.unwrap_or([
            Vec2::new(2.25, -1.2), Vec2::new(-2.65, 1.4), Vec2::new(-5.1, -0.2),
        ]);
        for (plume, &offset) in offsets[..stage].iter().enumerate() {
            self.draw_sprite(&smoke.sprites[(frame + plume) % frame_count],
                pose.transform_point(offset), angle, self.camera.pixels_per_unit / smoke.pixels_per_unit, 1.0);
        }
        drawn
    }

    fn draw_sprite(&mut self, sprite: &NativeSprite, position: Vec2, angle: f32, scale: f32, alpha: f32) -> bool {
        self.draw_scaled_sprite(sprite, position, angle, scale, scale, alpha)
    }

    fn draw_scaled_sprite(
        &mut self, sprite: &NativeSprite, position: Vec2, angle: f32,
        scale_x: f32, scale_y: f32, alpha: f32,
    ) -> bool {
        let (center_x, center_y) = self.project(position);
        // Preserve negative zero's exact signed-zero transform. Only the
        // canonical positive-zero pose takes the arithmetic-shortened path.
        let axis_aligned = angle.to_bits() == 0;
        let (sin, cos) = if axis_aligned { (0.0, 1.0) } else { angle.sin_cos() };
        let Some((px0, py0, px1, py1)) = sprite.painted_bounds else {
            return false;
        };
        let half_w = sprite.width as f32 * 0.5;
        let half_h = sprite.height as f32 * 0.5;
        // Rotate the NONTRANSPARENT source bounds using the same
        // transformation as the unchanged inverse texture sampler below.
        // The sprite's original center/pivot is preserved even if almost
        // its entire bitmap is transparent padding.
        let alpha_cx = (px0 + px1) as f32 * 0.5 - half_w;
        let alpha_cy = (py0 + py1) as f32 * 0.5 - half_h;
        let half_alpha_w = (px1 - px0) as f32 * 0.5;
        let half_alpha_h = (py1 - py0) as f32 * 0.5;
        let bounds_x = center_x + alpha_cx * scale_x * cos + alpha_cy * scale_y * sin;
        let bounds_y = center_y - alpha_cx * scale_x * sin + alpha_cy * scale_y * cos;
        let extent_x = half_alpha_w * scale_x * cos.abs() + half_alpha_h * scale_y * sin.abs();
        let extent_y = half_alpha_w * scale_x * sin.abs() + half_alpha_h * scale_y * cos.abs();
        let left = (bounds_x - extent_x).floor().clamp(0.0, self.width as f32) as usize;
        let right = (bounds_x + extent_x).ceil().clamp(0.0, self.width as f32) as usize;
        let top = (bounds_y - extent_y).floor().clamp(0.0, self.height as f32) as usize;
        let bottom = (bounds_y + extent_y).ceil().clamp(0.0, self.height as f32) as usize;
        if left >= right || top >= bottom { return false; }
        self.sprite_raster_candidate_pixels = self.sprite_raster_candidate_pixels
            .saturating_add(((right - left) as u64).saturating_mul((bottom - top) as u64));
        // Affine inverse transform: evaluate row origins once, then one
        // scaled horizontal offset per pixel. The old raster path divided
        // by scale for EVERY pixel, even for large transparent sprite areas.
        // Compute offsets from the row origin (not accumulated additions)
        // to avoid growing rounding error across wide source sprites.
        let dx_left = left as f32 + 0.5 - center_x;
        let du = cos / scale_x;
        let dv = sin / scale_y;
        let dy_u = sin / scale_x;
        let dy_v = cos / scale_y;
        if axis_aligned {
            self.sprite_axis_aligned_fast_draws =
                self.sprite_axis_aligned_fast_draws.saturating_add(1);
            for y in top..bottom {
                let dy = y as f32 + 0.5 - center_y;
                let v = (dy * dy_v + half_h).floor() as isize;
                if v < 0 || v as usize >= sprite.height { continue; }
                let source_row = v as usize * sprite.width;
                let row = y * self.width;
                for x in left..right {
                    let delta = (x - left) as f32;
                    let u = (dx_left * du + half_w + delta * du).floor() as isize;
                    if u < 0 || u as usize >= sprite.width { continue; }
                    let offset = (source_row + u as usize) * 4;
                    let rgba = &sprite.pixels[offset..offset + 4];
                    let opacity = (f32::from(rgba[3]) * alpha).round() as u32;
                    if opacity == 0 { continue; }
                    let pixel = &mut self.pixels[row + x];
                    *pixel = if opacity == 255 {
                        self.sprite_raster_opaque_pixels += 1;
                        (u32::from(rgba[0]) << 16) |
                        (u32::from(rgba[1]) << 8) |
                        u32::from(rgba[2])
                    } else {
                        self.sprite_raster_blended_pixels += 1;
                        text::blend(*pixel, [rgba[0], rgba[1], rgba[2]], opacity)
                    };
                }
            }
            return true;
        }
        for y in top..bottom {
            let dy = y as f32 + 0.5 - center_y;
            let u_left = dx_left * du - dy * dy_u + half_w;
            let v_left = dx_left * dv + dy * dy_v + half_h;
            let row = y * self.width;
            for x in left..right {
                let delta = (x - left) as f32;
                let u = (u_left + delta * du).floor() as isize;
                let v = (v_left + delta * dv).floor() as isize;
                if u < 0 || v < 0 || u as usize >= sprite.width || v as usize >= sprite.height { continue; }
                let offset = (v as usize * sprite.width + u as usize) * 4;
                let rgba = &sprite.pixels[offset..offset + 4];
                let opacity = (f32::from(rgba[3]) * alpha).round() as u32;
                if opacity == 0 { continue; }
                let pixel = &mut self.pixels[row + x];
                // Most interior ship pixels are fully opaque. They should
                // not pay three divide-by-255 blends per sprite layer.
                *pixel = if opacity == 255 {
                    self.sprite_raster_opaque_pixels += 1;
                    (u32::from(rgba[0]) << 16) |
                    (u32::from(rgba[1]) << 8) |
                    u32::from(rgba[2])
                } else {
                    self.sprite_raster_blended_pixels += 1;
                    text::blend(*pixel, [rgba[0], rgba[1], rgba[2]], opacity)
                };
            }
        }
        true
    }

    /// Portable capture for diagnostics, using exactly the window's pixel buffer.
    pub fn write_ppm(&self, mut writer: impl Write) -> io::Result<()> {
        write!(writer, "P6\n{} {}\n255\n", self.width, self.height)?;
        let mut row = Vec::with_capacity(self.width * 3);
        for pixels in self.pixels.chunks(self.width) {
            row.clear();
            for &p in pixels { row.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]); }
            writer.write_all(&row)?;
        }
        Ok(())
    }

    fn project(&self, point: Vec2) -> (f32, f32) {
        ((point.x - self.camera.center.x) * self.camera.pixels_per_unit + self.width as f32 * 0.5,
         (self.camera.center.y - point.y) * self.camera.pixels_per_unit + self.height as f32 * 0.5)
    }

    fn cross(&mut self, point: Vec2, radius: f32, color: u32) {
        let (x, y) = self.project(point);
        self.line(x - radius, y, x + radius, y, color);
        self.line(x, y - radius, x, y + radius, color);
    }

    fn shape(&mut self, shape: &ShipShape, pose: Pose, color: u32) {
        // Match Pose::transform_point exactly, but compute the rotation
        // once per shape instead of twice per edge. Large authored polygon
        // hulls and weapon-range circles can have dozens of segments.
        let (sin, cos) = pose.rotation_degrees.to_radians().sin_cos();
        let world_point = |point: Vec2| Vec2::new(
            pose.position.x + point.x * cos - point.y * sin,
            pose.position.y + point.x * sin + point.y * cos,
        );
        let mut edge = |a, b| {
            let (x0, y0) = self.project(world_point(a));
            let (x1, y1) = self.project(world_point(b));
            self.line(x0, y0, x1, y1, color);
        };
        match shape {
            ShipShape::Polygon(vertices) => {
                if let Some(&last) = vertices.last() {
                    let mut previous = last;
                    for &point in vertices.iter() { edge(previous, point); previous = point; }
                }
            }
            ShipShape::CompoundPolygon(paths) => {
                for vertices in paths.iter() {
                    if let Some(&last) = vertices.last() {
                        let mut previous = last;
                        for &point in vertices.iter() { edge(previous, point); previous = point; }
                    }
                }
            }
            ShipShape::Box { offset: o, half_extents: h } => {
                let corners = [*o + Vec2::new(-h.x, -h.y), *o + Vec2::new(h.x, -h.y),
                    *o + Vec2::new(h.x, h.y), *o + Vec2::new(-h.x, h.y)];
                for i in 0..4 { edge(corners[i], corners[(i + 1) % 4]); }
            }
            ShipShape::Circle { offset, radius } => {
                // All circles use the identical 32-segment tactical outline.
                // Calculate unit vectors once, not 32 trigonometric calls for
                // every projectile, ship and inspection range in every frame.
                const SEGMENTS: usize = 32;
                static UNIT_CIRCLE: OnceLock<[Vec2; SEGMENTS + 1]> = OnceLock::new();
                let vertices = UNIT_CIRCLE.get_or_init(|| std::array::from_fn(|i| {
                    let (sin, cos) = (std::f32::consts::TAU * i as f32
                        / SEGMENTS as f32).sin_cos();
                    Vec2::new(cos, sin)
                }));
                for pair in vertices.windows(2) {
                    edge(*offset + pair[0] * *radius,
                         *offset + pair[1] * *radius);
                }
            }
        }
    }

    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: u32) {
        // Liang-Barsky clipping bounds raster work even for far-off-map geometry.
        if ![x0, y0, x1, y1].iter().all(|x| x.is_finite()) { return; }
        let dx = x1 - x0;
        let dy = y1 - y0;
        let mut lo = 0.0_f32;
        let mut hi = 1.0_f32;
        for (p, q) in [(-dx, x0), (dx, self.width as f32 - 1.0 - x0),
            (-dy, y0), (dy, self.height as f32 - 1.0 - y0)] {
            if p == 0.0 { if q < 0.0 { return; } }
            else if p < 0.0 { lo = lo.max(q / p); }
            else { hi = hi.min(q / p); }
        }
        if lo > hi { return; }
        // Clip in world-to-screen float space once. The source path
        // divided and interpolated two floats for *every pixel* along
        // every ship hull, projectile, circle and tactical command line.
        // Integer Bresenham gives contiguous clipped outlines with only
        // additions and comparisons in the inner loop; it is independent
        // of simulation timing, physics and neural inference.
        let max_x = self.width as i32 - 1;
        let max_y = self.height as i32 - 1;
        let mut x = (x0 + dx * lo).round() as i32;
        let mut y = (y0 + dy * lo).round() as i32;
        let x_end = ((x0 + dx * hi).round() as i32).clamp(0, max_x);
        let y_end = ((y0 + dy * hi).round() as i32).clamp(0, max_y);
        x = x.clamp(0, max_x);
        y = y.clamp(0, max_y);
        let delta_x = (x_end - x).abs();
        let delta_y = -(y_end - y).abs();
        let step_x = if x < x_end { 1 } else { -1 };
        let step_y = if y < y_end { 1 } else { -1 };
        let mut error = delta_x + delta_y;
        loop {
            self.pixels[y as usize * self.width + x as usize] = color;
            if x == x_end && y == y_end { break; }
            let doubled = error * 2;
            if doubled >= delta_y { error += delta_y; x += step_x; }
            if doubled <= delta_x { error += delta_x; y += step_y; }
        }
    }

    fn fill_shape(&mut self, shape: &ShipShape, pose: Pose, color: u32, alpha: u8) {
        let to_screen = |point: Vec2| {
            let point = pose.transform_point(point);
            let (x, y) = self.project(point);
            Vec2::new(x, y)
        };
        match shape {
            ShipShape::Box { offset, half_extents } => {
                let corners = [*offset + Vec2::new(-half_extents.x, -half_extents.y),
                    *offset + Vec2::new(half_extents.x, -half_extents.y),
                    *offset + Vec2::new(half_extents.x, half_extents.y),
                    *offset + Vec2::new(-half_extents.x, half_extents.y)];
                let screen = corners.map(to_screen);
                self.fill_screen_polygon(&screen, color, alpha);
            }
            ShipShape::Polygon(vertices) => {
                let screen = vertices.iter().copied().map(to_screen).collect::<Vec<_>>();
                self.fill_screen_polygon(&screen, color, alpha);
            }
            ShipShape::CompoundPolygon(paths) => {
                for vertices in paths.iter() {
                    let screen = vertices.iter().copied().map(to_screen).collect::<Vec<_>>();
                    self.fill_screen_polygon(&screen, color, alpha);
                }
            }
            ShipShape::Circle { .. } => {}
        }
    }

    fn fill_screen_polygon(&mut self, vertices: &[Vec2], color: u32, alpha: u8) {
        if vertices.len() < 3 || vertices.len() > 64 ||
            vertices.iter().any(|point| !point.is_finite()) { return; }
        let min_y = vertices.iter().map(|point| point.y).fold(f32::INFINITY, f32::min)
            .floor().max(0.0) as usize;
        let max_y = vertices.iter().map(|point| point.y).fold(f32::NEG_INFINITY, f32::max)
            .ceil().min(self.height as f32) as usize;
        if min_y >= max_y { return; }
        let mut intersections = [0.0f32; 64];
        for y in min_y..max_y {
            let scan_y = y as f32 + 0.5;
            let mut count = 0;
            let mut previous = *vertices.last().expect("validated polygon");
            for &current in vertices {
                if (previous.y <= scan_y && current.y > scan_y) ||
                    (current.y <= scan_y && previous.y > scan_y)
                {
                    if count == intersections.len() { return; }
                    intersections[count] = previous.x +
                        (scan_y - previous.y) * (current.x - previous.x) /
                            (current.y - previous.y);
                    count += 1;
                }
                previous = current;
            }
            intersections[..count].sort_by(f32::total_cmp);
            for pair in intersections[..count].chunks_exact(2) {
                let start = (pair[0] - 0.5).ceil().max(0.0) as usize;
                let end = (pair[1] - 0.5).ceil().min(self.width as f32) as usize;
                if start < end {
                    let pixels = &mut self.pixels[y * self.width + start..y * self.width + end];
                    if alpha == u8::MAX {
                        pixels.fill(color);
                    } else {
                        let source = [(color >> 16) & 255, (color >> 8) & 255, color & 255];
                        let foreground = u32::from(alpha);
                        let background = 255 - foreground;
                        for pixel in pixels {
                            let red = (source[0] * foreground + ((*pixel >> 16) & 255) * background + 127) / 255;
                            let green = (source[1] * foreground + ((*pixel >> 8) & 255) * background + 127) / 255;
                            let blue = (source[2] * foreground + (*pixel & 255) * background + 127) / 255;
                            *pixel = (red << 16) | (green << 8) | blue;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "client")]
pub(super) fn append_fleet_career(
    lines: &mut Vec<String>, career: &crate::fleet_inventory::NativeFleetCareerStats,
    ship_type: u8, miner: bool,
) {
    use crate::fleet_inventory::NativeFleetRankMetric as Metric;
    let rank = |metric| career.rank(metric).map_or_else(String::new, |rank| format!(" (#{rank})"));
    lines.push(career.name.as_ref().map_or_else(
        || format!("FleetShip #{}", career.fleet_ship_id),
        |name| format!("{name}  |  FleetShip #{}", career.fleet_ship_id),
    ));
    if let (Some(fought), Some(won)) = (career.battles_fought, career.battles_won) {
        lines.push(format!("Career: {fought} battles | {won} wins{}", rank(Metric::Record)));
    }
    if let Some(combat) = &career.combat {
        let kills = combat.source_kills.map_or_else(|| "unavailable".to_owned(), |count| count.to_string());
        lines.push(format!("Career: {} shots{} | {kills} kills{}",
            combat.observed_turret_shots, rank(Metric::Shots), rank(Metric::Kills)));
        lines.push(format!("Career damage: {} dealt{} | {} received{} (TSV)",
            combat.enemy_tsv_damage_done, rank(Metric::DamageDone),
            combat.tsv_damage_received, rank(Metric::DamageReceived)));
        let special = match ship_type {
            0 => Some(("Career charges started", combat.barge_charges_started)),
            10 => Some(("Career explosions", combat.fire_barge_explosions)),
            17 => Some(("Career minions spawned", combat.queen_minions_spawned)),
            18 => Some(("Career beacons deployed", combat.scout_beacons_deployed)),
            19 => Some(("Career bombs dropped", combat.striker_bombs_dropped)),
            22 => Some(("Career detonations", combat.yellow_jacket_detonations)),
            _ => None,
        };
        if let Some((label, count)) = special {
            lines.push(if combat.special_actions_recorded {
                format!("{label}: {count}")
            } else {
                format!("{label}: unavailable (older history)")
            });
        }
    } else {
        lines.push("Career combat history incomplete".to_owned());
    }
    if miner {
        if let Some(minerals) = career.minerals_mined {
            lines.push(format!("Career minerals mined: {minerals}{}", rank(Metric::Minerals)));
        }
    }
}

fn side_color(side: i32) -> u32 {
    const COLORS: [u32; 6] = [0x62d6ff, 0xff778e, 0x8ee6a1, 0xd3a0ff, 0xffd166, 0xe4ecfa];
    COLORS[side.rem_euclid(COLORS.len() as i32) as usize]
}
