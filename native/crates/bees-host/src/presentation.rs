//! Zero-copy presentation bridge for the ONE shared native CombatWorld.
//! Rendering is optional and receives borrowed live bodies. Headless PPO
//! never pays to serialize, clone, queue or rebuild presentation state.
//! The renderer owns sprites, cameras and UI; the world owns all collision
//! geometry, health, active projectiles, movement, obstacles and fade timers.

use bees_gameplay::level_events::NativeLevelNotification;
use bees_gameplay::{squads::NativeSquadRoster,
    commands::NativeSquadCommandDirector,
    player_inputs::NativePlayerAuthority};
use bees_sim::collision::Aabb;
use bees_sim::combat_world::{CombatShip, CombatWorld};
use bees_sim::physics::ShipBody;
use bees_sim::simulation::WorldId;
use bees_sim::geometry::Vec2;
use bees_hivemind::session::SquadLifetime;
use std::collections::{HashMap, HashSet};

const SOURCE_STATIC_OBSTACLE_TINT: u32 = 0xb48080;
const SOURCE_MAP_BORDER_TINT: u32 = 0xff8d75;
const SOURCE_MAP_BORDER_ALPHA: u8 = 210;
const MAX_BEACON_GRID_CACHED_BUCKETS: usize = 256;
const MAX_BEACON_GRID_CACHED_INDICES: usize = 65_536;

#[derive(Default)]
pub(crate) struct BeaconAlertWorkspace {
    pub alerts: HashSet<i64>,
    beacon_ids: HashSet<i64>,
    beacons: Vec<(usize, i64, i32, Vec2, f32)>,
    grid: HashMap<(i32, i32), Vec<usize>>,
    grid_free: Vec<Vec<usize>>,
    grid_free_indices_capacity: usize,
    overflow: Vec<usize>,
    candidates: Vec<usize>,
}

fn insert_beacon_grid_index(
    grid: &mut HashMap<(i32, i32), Vec<usize>>,
    free: &mut Vec<Vec<usize>>,
    free_indices_capacity: &mut usize,
    key: (i32, i32), ship_index: usize,
) -> bool {
    if let Some(indices) = grid.get_mut(&key) {
        indices.push(ship_index);
        return false;
    }
    let reused = !free.is_empty();
    let mut indices = free.pop().unwrap_or_default();
    *free_indices_capacity = (*free_indices_capacity).saturating_sub(indices.capacity());
    indices.push(ship_index);
    grid.insert(key, indices);
    reused
}

/// Source Beacon.SetBeaconStatus reads ProximityCollider.NearbyEnemyShips:
/// a circle with this Level's authored vision radius against current primary
/// hulls. Use a bounds grid for multiple Beacons, with exact hull narrowphase.
/// Callers supply only the Beacons whose warning is authorized.
pub(crate) fn beacon_alerts_for(
    view: &NativeRenderWorldView<'_>,
    ships: &[(&CombatShip, &ShipBody)], beacon_ids: impl IntoIterator<Item = i64>,
    workspace: &mut BeaconAlertWorkspace,
) -> (usize, usize, usize, usize) {
    workspace.alerts.clear();
    workspace.beacon_ids.clear();
    workspace.beacon_ids.extend(beacon_ids);
    if workspace.beacon_ids.is_empty() { return (0, 0, 0, 0); }
    if workspace.beacon_ids.len() == 1 {
        let id = *workspace.beacon_ids.iter().next().expect("one Beacon ID");
        let mut candidates = 0;
        let mut hull_tests = 0;
        let Some((beacon, beacon_body)) = ships.iter().find(|(ship, _)| ship.entity_id == id)
            .copied().filter(|(ship, body)|
                ship.ship_type == bees_sim::ship_assets::BEACON_TYPE &&
                !ship.vitals.is_dead() && body.active)
        else { return (0, 0, 0, 0); };
        let side = beacon.side;
        let origin = beacon_body.motion.position;
        let Some(radius) = view.player_authority.player_fog_vision_radius(id)
            .filter(|radius| radius.is_finite() && *radius > 0.0)
        else { return (0, 0, 0, 0); };
        let radius_squared = radius * radius;
        for &(enemy, body) in ships {
            candidates += 1;
            if enemy.side == side { continue; }
            hull_tests += 1;
            if (body.primary_closest_point_readonly(origin) - origin)
                .length_squared() <= radius_squared {
                workspace.alerts.insert(id);
                break;
            }
        }
        return (candidates, hull_tests, 0, 0);
    }
    workspace.beacons.clear();
    let beacon_ids = &workspace.beacon_ids;
    let beacons = &mut workspace.beacons;
    beacons.extend(ships.iter().enumerate().filter_map(|(index, (ship, body))| {
        let id = ship.entity_id;
        if !beacon_ids.contains(&id) ||
            ship.ship_type != bees_sim::ship_assets::BEACON_TYPE { return None; }
        let radius = view.player_authority.player_fog_vision_radius(id)?;
        (radius.is_finite() && radius > 0.0)
            .then_some((index, id, ship.side, body.motion.position, radius))
    }));
    if workspace.beacons.is_empty() { return (0, 0, 0, 0); }

    const CELL: f32 = 128.0;
    const MAX_BODY_CELLS: i64 = 64;
    const MAX_QUERY_CELLS: i64 = 512;
    let cell = |value: f32| -> Option<i32> {
        if !value.is_finite() { return None; }
        let value = (value / CELL).floor();
        (value >= i32::MIN as f32 && value <= i32::MAX as f32)
            .then_some(value as i32)
    };
    workspace.grid.values_mut().for_each(Vec::clear);
    workspace.overflow.clear();
    workspace.candidates.clear();
    let mut indexed_cells = 0;
    let mut reused_grid_buckets = 0;
    if workspace.beacons.len() > 1 {
        for (index, (_, body)) in ships.iter().enumerate() {
            let Some(bounds) = body.primary_bounds() else {
                workspace.overflow.push(index);
                continue;
            };
            let cells = (cell(bounds.min.x), cell(bounds.min.y),
                cell(bounds.max.x), cell(bounds.max.y));
            let (Some(min_x), Some(min_y), Some(max_x), Some(max_y)) = cells else {
                workspace.overflow.push(index);
                continue;
            };
            let width = i64::from(max_x) - i64::from(min_x) + 1;
            let height = i64::from(max_y) - i64::from(min_y) + 1;
            if width <= 0 || height <= 0 ||
                width.checked_mul(height).unwrap_or(i64::MAX) > MAX_BODY_CELLS {
                workspace.overflow.push(index);
                continue;
            }
            for x in min_x..=max_x {
                for y in min_y..=max_y {
                    reused_grid_buckets += usize::from(insert_beacon_grid_index(
                        &mut workspace.grid, &mut workspace.grid_free,
                        &mut workspace.grid_free_indices_capacity,
                        (x, y), index,
                    ));
                    indexed_cells += 1;
                }
            }
        }
        // Moving fleets leave old cell keys empty after the workspace clear.
        // Recycle a bounded number of their buckets before evicting the keys,
        // so movement reuses index storage without retaining every traversed cell.
        let free = &mut workspace.grid_free;
        let free_capacity = &mut workspace.grid_free_indices_capacity;
        workspace.grid.retain(|_, indices| {
            if !indices.is_empty() { return true; }
            let capacity = indices.capacity();
            if free.len() < MAX_BEACON_GRID_CACHED_BUCKETS &&
                (*free_capacity).checked_add(capacity)
                    .is_some_and(|total| total <= MAX_BEACON_GRID_CACHED_INDICES)
            {
                *free_capacity += capacity;
                free.push(std::mem::take(indices));
            }
            false
        });
    }

    let mut candidate_count = 0;
    let mut hull_tests = 0;
    for beacon_index in 0..workspace.beacons.len() {
        let (ship_index, beacon_id, side, origin, radius) = workspace.beacons[beacon_index];
        let indices: &[usize] = if workspace.beacons.len() == 1 {
            workspace.candidates.clear();
            workspace.candidates.extend(0..ships.len());
            &workspace.candidates
        } else {
            workspace.candidates.clear();
            let cells = (cell(origin.x - radius), cell(origin.y - radius),
                cell(origin.x + radius), cell(origin.y + radius));
            let query = if let (Some(min_x), Some(min_y), Some(max_x), Some(max_y)) = cells {
                let width = i64::from(max_x) - i64::from(min_x) + 1;
                let height = i64::from(max_y) - i64::from(min_y) + 1;
                (width > 0 && height > 0 &&
                    width.checked_mul(height).unwrap_or(i64::MAX) <= MAX_QUERY_CELLS)
                    .then_some((min_x, min_y, max_x, max_y))
            } else { None };
            if let Some((min_x, min_y, max_x, max_y)) = query {
                for x in min_x..=max_x {
                    for y in min_y..=max_y {
                        if let Some(found) = workspace.grid.get(&(x, y)) {
                            workspace.candidates.extend_from_slice(found);
                        }
                    }
                }
                workspace.candidates.extend_from_slice(&workspace.overflow);
                workspace.candidates.sort_unstable();
                workspace.candidates.dedup();
            } else {
                workspace.candidates.extend(0..ships.len());
            }
            &workspace.candidates
        };
        candidate_count += indices.len();
        let radius_squared = radius * radius;
        for &index in indices {
            if index == ship_index { continue; }
            let (enemy, body) = ships[index];
            if enemy.side == side { continue; }
            hull_tests += 1;
            if (body.primary_closest_point_readonly(origin) - origin)
                .length_squared() <= radius_squared {
                workspace.alerts.insert(beacon_id);
                break;
            }
        }
    }
    (candidate_count, hull_tests, indexed_cells, reused_grid_buckets)
}

mod software;
pub(crate) mod fog_visibility;
pub(crate) use software::{has_rocket_flare_art, weapon_mount_poses};
mod selection;
mod minimap;
mod tactical_hud;
mod text;
// Authored mission dialogue also belongs to the headless remote host;
// it contains no window or audio dependency.
pub(crate) mod campaign_dialogue;
pub(crate) const BEEHIVE_FINAL_BLAST_SECONDS: f32 = 1.4;
pub use campaign_dialogue::{NativeCampaignIntermission, NativeCampaignPreparation};
#[cfg(feature = "client")]
mod controls;
#[cfg(feature = "client")]
pub(crate) use controls::{battlefield_selection_dragged, BattlefieldRightPress};
#[cfg(feature = "client")]
pub use controls::{import_unity_controls, import_unity_controls_for_profile,
    show_control_settings, show_control_settings_for_profile};
#[cfg(feature = "client")]
pub use controls::NativeControls;
#[cfg(feature = "client")]
mod codex;
#[cfg(feature = "client")]
mod battle_menu;
#[cfg(feature = "client")]
mod multiplayer_menu;
#[cfg(feature = "client")]
mod text_edit;
#[cfg(feature = "client")]
pub use multiplayer_menu::{choose_multiplayer_host, choose_multiplayer_join, MultiplayerJoin};
#[cfg(feature = "client")]
mod import_menu;
#[cfg(feature = "client")]
pub use import_menu::{choose_unity_save_folder, enter_profile_path};
#[cfg(feature = "client")]
mod remote_window;
#[cfg(feature = "client")]
pub use remote_window::{connect_remote, connect_remote_with_trust};
#[cfg(feature = "client")]
pub(crate) use battle_menu::squad_name_key;
#[cfg(feature = "client")]
pub use battle_menu::{
    SQUAD_COLORS, BattleMenuRow, NativeBattleMenuAction, NativeShopMenuRow, NativeShipyardDraft,
    NativeTransferMenuRow, NativeCreateSquadMenuRow, NativeDeleteSquadMenuRow,
    NativeTacticsMenuRow, NativeTacticsFormationPreview, NativeTacticsFormationShip,
    NativeNameMenuRow, NativeNameTarget,
    NativeCampaignMenuStats, NativeCampaignDebrief, select_battle, select_library,
    show_audio_settings, show_campaign_intermission, show_level_details,
    show_campaign_debrief, show_library_notice,
    confirm_disable_campaign_tips,
    choose_freeplay_squads, choose_campaign_squads, choose_freeplay_reserve,
    enter_saved_squad_name, enter_saved_squad_color,
    select_library_list, FreeplaySquadRow, edit_freeplay_formation, FreeplayFormationSlot,
    show_freeplay_record, enter_fleet_hull_name, enter_freeplay_supply, enter_freeplay_level_name,
    enter_commander_name,
};
pub use software::{NativeCamera, NativeSoftwareRenderer, NativeRenderCounts};
pub(crate) use software::{asteroid_plume_cue, AsteroidPlumeCue, projectile_splash};
pub use selection::{NativeSquadSelection, NativeSupportMode};
pub use tactical_hud::HudAction;
#[cfg(feature = "client")]
pub(crate) use tactical_hud::{hud_button_clicked, retreat_button_rect, speed_button_rect};

pub(crate) fn shooting_menu_available(width: usize, height: usize) -> bool {
    tactical_hud::shooting_rect(width, height, 0).is_some()
}

pub(crate) const BATTLE_SPEEDS: [f32; 3] = [1.0, 1.5, 2.0];

pub(crate) fn next_battle_speed(current: f32) -> u8 {
    match current {
        1.0 => 1,
        1.5 => 2,
        _ => 0,
    }
}

/// Summary of the committed campaign actions attached to one battle.
#[derive(Clone, Copy, Default)]
pub struct NativeCampaignEndingAwards {
    pub ships_received: u32,
    pub minerals_received: Option<u64>,
    pub squads_received: usize,
    pub enemy_salvage_ships: usize,
    pub retired_fleet_ships: usize,
    pub evacuated_personnel: Option<u32>,
}

#[cfg(feature = "client")]
impl NativeCampaignEndingAwards {
    pub(crate) fn summary_rows(self) -> Vec<String> {
        let mut rows = vec![
            format!("FleetShips received: {}", self.ships_received),
            format!("Minerals banked: {}", self.minerals_received
                .map_or_else(|| "Not recorded".to_owned(), |amount| amount.to_string())),
        ];
        if self.squads_received > 0 {
            rows.push(format!("SavedSquads received: {}", self.squads_received));
        }
        if let Some(evacuated) = self.evacuated_personnel {
            rows.push(format!("Personnel evacuated: {evacuated}/60"));
        }
        if self.enemy_salvage_ships > 0 {
            rows.push(format!("Bee reserve hulls salvaged: {}", self.enemy_salvage_ships));
        }
        if self.retired_fleet_ships > 0 {
            rows.push(format!("FleetShips permanently retired: {}", self.retired_fleet_ships));
        }
        rows
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FishTankScore {
    pub bees: u64,
    pub humans: u64,
    pub draws: u64,
}

impl FishTankScore {
    pub fn from_ledger(ledger: &crate::notification_file::NativeDiagnosticMeasurements, sides: [i32; 2]) -> Self {
        let [bees, humans] = sides;
        Self {
            bees: ledger.victories_by_side.get(&bees).copied().unwrap_or(0),
            humans: ledger.victories_by_side.get(&humans).copied().unwrap_or(0),
            draws: ledger.draws,
        }
    }

    pub fn with_series(self, series: Self) -> Self {
        Self {
            bees: self.bees.saturating_add(series.bees),
            humans: self.humans.saturating_add(series.humans),
            draws: self.draws.saturating_add(series.draws),
        }
    }
}

#[cfg(feature = "client")]
fn draw_spectator_camera_status(
    pixels: &mut [u32], stride: usize, field_width: usize,
    target: Option<(&str, i32, i32)>,
) {
    let label = target.map_or_else(|| "Click a ship to follow it".to_owned(),
        |(name, health, max_health)| format!("Following {name}  |  HP {health}/{max_health}"));
    text::draw_at(pixels, stride, 12, 53,
        text::fit(&label, field_width.saturating_sub(24)), 1, [198, 231, 248]);
}

#[cfg(feature = "client")]
fn draw_fish_tank_score(
    pixels: &mut [u32], stride: usize, field_width: usize,
    episode: u64, total: u64, finished: u64, score: FishTankScore,
    history: Option<FishTankScore>,
) {
    if stride == 0 || field_width > stride || field_width < 220 { return; }
    let FishTankScore { bees, humans, draws } = score;
    let heading = format!("Fish Tank  |  Battle {episode}/{total}  |  Finished {finished}");
    let score = format!("Series    Bees {bees}   Humans {humans}   Draws {draws}");
    let lifetime = history.map(|FishTankScore { bees, humans, draws }|
        format!("All runs  Bees {bees}   Humans {humans}   Draws {draws}"));
    let labels = [Some(heading.as_str()), Some(score.as_str()), lifetime.as_deref()];
    let left = 12;
    let top = 71;
    let width = (labels.iter().flatten().map(|line| text::width(line, 1)).max().unwrap_or(0) + 16)
        .min(field_width - left * 2);
    let row_height = text::HEIGHT + 4;
    for row in pixels.chunks_exact_mut(stride)
        .skip(top).take(row_height * labels.iter().flatten().count() + 10)
    {
        row[left..left + width].fill(0x16263b);
    }
    for (row, line) in labels.into_iter().flatten().enumerate() {
        text::draw_at(pixels, stride, left + 8, top + 5 + row * row_height,
            text::fit(line, width - 16), 1, [239, 247, 255]);
    }
}

/// Recognize the released layout independently of the process working directory.
pub(crate) fn packaged_asset_root() -> Option<std::path::PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let directory = executable.parent()?;
    directory.join("examples/native-library.json").is_file()
        .then(|| directory.join("assets"))
}

/// Inverse of the minifb aspect-preserving viewport transform. Share this
/// between native menu and remote-game windows so pointer targeting remains
/// aligned with the existing virtual framebuffer at every desktop size.
#[cfg(feature = "client")]
pub(crate) fn virtual_window_mouse(
    window: &minifb::Window, width: usize, height: usize,
) -> Option<(f32, f32)> {
    use minifb::MouseMode;
    let (actual_width, actual_height) = window.get_size();
    if actual_width == 0 || actual_height == 0 || width == 0 || height == 0 {
        return None;
    }
    let scale = (actual_width as f32 / width as f32)
        .min(actual_height as f32 / height as f32);
    if !scale.is_finite() || scale <= 0.0 { return None; }
    let offset_x = (actual_width as f32 - width as f32 * scale) * 0.5;
    let offset_y = (actual_height as f32 - height as f32 * scale) * 0.5;
    let (x, y) = window.get_mouse_pos(MouseMode::Discard)?;
    let x = (x - offset_x) / scale;
    let y = (y - offset_y) / scale;
    (x >= 0.0 && x < width as f32 && y >= 0.0 && y < height as f32)
        .then_some((x, y))
}

/// Exact original four-stage FireTank sprite selection. Remote players may
/// see the visible smoke/damage stage without receiving undiscovered HP.
pub(crate) fn fire_tank_sprite_stage(health: i32, max_health: i32) -> Option<u8> {
    if max_health <= 0 { return None; }
    let lost = i64::from(max_health) - i64::from(health.max(0));
    Some(((lost * 4) / i64::from(max_health)).clamp(0, 3) as u8)
}


/// Source Prefabs.LoadConversions maps each ship type to one explosion
/// prefab. The prefab AudioSource clips (or lack thereof for Queen) are
/// presentation-only; neither headless simulation nor training infers
/// ship explosions from size or network ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NativeShipExplosionSound {
    Tiny, Small, Medium, Large, Nuclear, Silent,
}

impl NativeShipExplosionSound {
    pub(crate) fn for_ship_type(kind: u8) -> Self {
        match kind {
            // Tiny Ship Explosion.prefab -> Ship Explosion.mp3
            1 | 8 | 14 | 15 | 18 | 19 | 22 => Self::Tiny,
            // Small Explosion.prefab -> Smaller Explosion.mp3
            12 | 13 | 21 => Self::Small,
            // Medium Explosion.prefab -> Medium Explosion.mp3
            2 | 6 | 7 | 16 => Self::Medium,
            // Large and Huge Explosion.prefabs -> Larger Explosion.mp3
            0 | 3 | 4 | 5 | 9 | 11 | 20 | 23 => Self::Large,
            // Fire Barge Explosion.prefab -> Largest Explosion.mp3
            10 => Self::Nuclear,
            // Queen Explosion.prefab has no AudioSource.
            17 => Self::Silent,
            _ => Self::Silent,
        }
    }

    pub(crate) fn wire_name(self) -> &'static str {
        match self {
            Self::Tiny => "explosion",
            Self::Small => "small_explosion",
            Self::Medium => "medium_explosion",
            Self::Large => "large_explosion",
            Self::Nuclear => "huge_explosion",
            Self::Silent => "silent_explosion",
        }
    }
}

/// Source Weapon.Create chooses one clip from each two-sample weapon
/// family ONCE for the mounted weapon, never on every fired projectile.
/// Native clients make that presentation-only choice reproducibly from
/// immutable world/mount identity, without consuming CombatWorld RNG.
/// LAN hosts send only the selected sample bit, never an unseen shooter ID.
#[inline]
pub(crate) fn mounted_weapon_clip_variant(
    ship_id: i64, slot: u8, world: u64, revision: u64,
) -> bool {
    let mut seed = (ship_id as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ (u64::from(slot) + 1).wrapping_mul(0xbf58_476d_1ce4_e5b9)
        ^ world.rotate_left(17) ^ revision.rotate_left(41);
    seed ^= seed >> 30;
    seed = seed.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    seed >> 63 != 0
}

pub(crate) fn battle_outcome_label(result: bees_sim::episode_terminal::EpisodeTerminalResult) -> String {
    if result.winner_side == 0 { "Draw".to_owned() }
    else if result.extraction_victory { format!("Side {} extracted", result.winner_side) }
    else { format!("Side {} wins", result.winner_side) }
}

/// Result causes are derived from the same authored native Level status
/// for local rendering and the authenticated multiplayer wire. No client
/// infers mission completion from hull counts, map visibility or its own clock.
pub(crate) fn battle_outcome_reason(
    view: &NativeRenderWorldView<'_>,
    result: bees_sim::episode_terminal::EpisodeTerminalResult,
) -> &'static str {
    if view.escort.is_some() {
        if result.extraction_victory { "Convoy delivered" } else { "Convoy lost" }
    } else if result.extraction_victory {
        "Extraction"
    } else if view.combat.extraction_retreat_completed() {
        "Fleet withdrew"
    } else if let Some(objective) = view.survival {
        if result.winner_side == objective.defending_side {
            "Defense held"
        } else {
            "Defense failed"
        }
    } else if let Some(objective) = view.target_ship {
        // The named target, not elimination of every enemy unit, is the
        // actual campaign result condition. Use the same authoritative
        // terminal outcome in the local window and LAN receipts.
        if result.winner_side == objective.attacking_side {
            "Mission target destroyed"
        } else {
            "Mission target defended"
        }
    } else if let Some(objective) = view.demolition {
        if result.winner_side == objective.attacking_side {
            "Demolition"
        } else { "Objective defended" }
    } else if result.timed_out {
        "Time limit"
    } else { "Elimination" }
}

/// This view is valid only between fixed steps, and cannot outlive the
/// NativeHostRuntime's immutable borrow. Presentation event effects are
/// acknowledged separately through NativeLevelNotificationSink, not here.
pub struct NativeRenderWorldView<'a> {
    pub world_id: WorldId,
    pub episode_revision: u64,
    pub tick: u64,
    pub fixed_step_seconds: f32,
    pub terminal_result: Option<bees_sim::episode_terminal::EpisodeTerminalResult>,
    #[cfg(feature = "client")]
    pub(crate) local_held_fire_active: bool,
    pub campaign_allows_surrender: bool,
    pub campaign_dialogue: Option<(u32, bees_gameplay::campaign_dialogue::CampaignCue)>,
    pub campaign_tactical_panel_unlocked: bool,
    /// The original CampaignDialogue player's side, not a mutable local
    /// viewer. Dedicated multiplayer hosts can have no local viewer.
    pub campaign_dialogue_side: Option<i32>,
    pub campaign_camera_ship: Option<i64>,
    pub campaign_scout_alarm: bool,
    pub pluto_scout_tutorial: Option<(i64, bool)>,
    pub pluto_reinforcements_scout: Option<i64>,
    pub pluto_fleet_practice: Option<bees_gameplay::campaign_dialogue::PlutoFleetPractice>,
    pub campaign_gunship_handoff: Option<i64>,
    /// Current source GameState.PlayerScore, read from the same checkpointed
    /// physical death ledger as the terminal campaign result.
    pub campaign_score: Option<(i32, i64)>,
    /// Original progression rights, borrowed from the live source Level.
    pub campaign_codex: Option<(i32, &'a [bool; bees_sim::ship_assets::SHIP_TYPE_COUNT])>,
    pub(crate) fleet_careers: Option<&'a crate::fleet_inventory::NativeFleetStandings>,
    /// Source GameState summary (ships lost, safely returned, credited
    /// kills); owned by the same checkpoint as live physical combat.
    pub player_match_counts: Option<(u64, u64, u64)>,
    pub player_loss_types: Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>,
    pub player_minerals_mined: Option<u64>,
    pub campaign_mining_capacity: Option<u64>,
    /// Independent score of the second genuinely player-controlled side,
    /// never an AI surrogate or a disclosure to the other player.
    pub opponent_score: Option<(i32, i64)>,
    pub opponent_match_counts: Option<(u64, u64, u64)>,
    pub opponent_loss_types: Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>,
    pub opponent_minerals_mined: Option<u64>,
    pub campaign_objective: Option<bees_gameplay::campaign_dialogue::CampaignObjectiveKind>,
    /// Source Uranus III rescue identity; never a second ship lifecycle.
    pub rescue_barges: Option<[i64; 3]>,
    pub survival: Option<bees_sim::episode_terminal::SurvivalStatus>,
    pub demolition: Option<bees_sim::episode_terminal::DemolitionStatus>,
    pub target_ship: Option<bees_sim::episode_terminal::TargetShipObjective>,
    pub escort: Option<bees_sim::episode_terminal::EscortStatus>,
    /// Status only: these are read from the Level's source wave queue.
    /// The renderer never schedules, mutates, or owns reinforcements.
    pub reinforcement_waves_pending: usize,
    pub next_reinforcement_tick: Option<u64>,
    /// One authoritative, successfully published arrival. Acknowledging
    /// the durable notification must not extinguish the gameplay banner.
    pub last_reinforcement_tick: Option<u64>,
    pub combat: &'a CombatWorld,
    pub collision_matrix: &'a bees_sim::physics::CollisionMatrix,
    pub roster: &'a NativeSquadRoster,
    /// Same live director as combat weapon targeting and gameplay timers.
    pub commands: &'a NativeSquadCommandDirector,
    pub player_authority: &'a dyn NativePlayerAuthority,
    pub pending_notifications: &'a [NativeLevelNotification],
    pub player_attack_markers: &'a std::collections::BTreeMap<(i32, i64), u64>,
    pub(crate) point_fire_ships: &'a std::collections::BTreeSet<i64>,
}

pub(crate) struct PointFireAim {
    pub point: Vec2,
    pub object: Option<(i64, Vec2)>,
}

impl PointFireAim {
    pub fn visible(&self, mut covers: impl FnMut(Vec2) -> bool) -> bool {
        // Fixed points came from the player. A live moving object can
        // reveal new information, so check both the hull and its aim point.
        self.object.is_none_or(|(_, center)| covers(center) && covers(self.point))
    }
}

pub(crate) fn fire_marker_key(point: Vec2, demolition: bool) -> (u32, u32, bool) {
    ((point.x + 0.0).to_bits(), (point.y + 0.0).to_bits(), demolition)
}

impl<'a> NativeRenderWorldView<'a> {
    pub(crate) fn point_fire_aim(&self, ship_id: i64) -> Option<PointFireAim> {
        if self.terminal_result.is_some() || !self.point_fire_ships.contains(&ship_id) { return None; }
        if let Some(target) = self.combat.game_map_object_fire_target(ship_id) {
            Some(PointFireAim {
                point: self.combat.map_object_aim_point(target)?,
                object: Some((target, self.combat.obstacle_body(target)?.pose.position)),
            })
        } else {
            self.combat.game_manual_fire_point(ship_id).map(|point|
                PointFireAim { point, object: None })
        }
    }

    pub(crate) fn ship_animation_phase(&self, ship_type: u8, ship_id: i64) -> Option<(u8, f32)> {
        match ship_type {
            4 | 9 => self.commands.ship_mining_animation_elapsed(self.roster.owning_squad(ship_id)?, ship_id)
                .map(|elapsed| (0, elapsed)),
            20 => self.combat.game_warp_gate_animation_phase(ship_id),
            _ => None,
        }
    }

    pub(crate) fn inspect_fleet_ship_career(
        &self, side: i32, ship_id: i64,
    ) -> Option<crate::fleet_inventory::NativeFleetCareerStats> {
        self.fleet_careers?.inspect(side, ship_id, self.player_authority)
    }

    pub(crate) fn beam_color(&self, shooter_id: i64) -> Option<[u8; 3]> {
        let owner = self.roster.owning_squad(shooter_id)?;
        self.player_authority.player_squad_color_rgb(owner)
    }

    pub(crate) fn attack_marker_age(&self, side: i32, ship_id: i64) -> Option<f32> {
        if self.terminal_result.is_some() { return None; }
        let tick = *self.player_attack_markers.get(&(side, ship_id))?;
        let age = self.tick.checked_sub(tick)? as f32 * self.fixed_step_seconds;
        (age < bees_gameplay::level_events::PLAYER_ATTACK_MARKER_SECONDS).then_some(age)
    }

    pub fn active_campaign_briefing(&self) -> Option<(i32, u32)> {
        if self.terminal_result.is_some() { return None; }
        let (sequence, cue) = self.campaign_dialogue?;
        let owner = self.campaign_dialogue_side?;
        (cue.is_briefing() && self.pluto_fleet_practice !=
            Some(bees_gameplay::campaign_dialogue::PlutoFleetPractice::Active))
            .then_some((owner, sequence))
    }

    pub(crate) fn offers_carrier_tutorial(&self, side: i32) -> bool {
        self.tick == 0 && self.campaign_dialogue_side == Some(side) &&
            self.terminal_result.is_none() &&
            self.campaign_dialogue.is_some_and(|(_, cue)|
                campaign_dialogue::supports_carrier_tutorial(cue)) &&
            self.combat.ships().iter().any(|ship|
                ship.side == side && ship.ship_type == 5 && !ship.vitals.is_dead() &&
                self.combat.ship_body(ship.entity_id).is_some_and(|body| body.active))
    }

    pub(crate) fn campaign_camera_subject_for(&self, viewer_side: i32) -> Option<(i64, Vec2)> {
        if self.campaign_dialogue_side != Some(viewer_side) || self.terminal_result.is_some() {
            return None;
        }
        let id = self.campaign_camera_ship?;
        let ship = self.combat.ship(id)?;
        let body = self.combat.ship_body(id)?;
        (ship.side == viewer_side && !ship.vitals.is_dead() && body.active &&
            body.motion.position.is_finite()).then_some((id, body.motion.position))
    }

    /// The source ending reveals the actual battle to its commander
    /// after victory and aims the camera at the authored Bee deployment.
    pub(crate) fn pluto_finale_focus_for(&self, viewer_side: i32) -> Option<Vec2> {
        use bees_gameplay::campaign_dialogue::CampaignCue;

        if !matches!(viewer_side, 1 | 2) || self.campaign_dialogue_side != Some(viewer_side) ||
            !self.terminal_result.is_some_and(|result| result.winner_side == viewer_side) ||
            !self.campaign_dialogue.is_some_and(|(_, cue)| cue == CampaignCue::PlutoAnomalyVictory)
        {
            return None;
        }
        self.player_authority.source_faction_start(3 - viewer_side)
            .filter(|point| point.is_finite())
    }

    pub(crate) fn pluto_scout_tutorial_for(&self, viewer_side: i32) -> Option<bool> {
        if self.campaign_dialogue_side != Some(viewer_side) || self.terminal_result.is_some() {
            return None;
        }
        let (scout, moved) = self.pluto_scout_tutorial?;
        self.combat.ship_body(scout).filter(|body| body.active)?;
        Some(moved)
    }

    pub(crate) fn pluto_reinforcements_scout_for(&self, side: i32) -> Option<i64> {
        if self.campaign_dialogue_side != Some(side) || self.terminal_result.is_some() {
            return None;
        }
        let id = self.pluto_reinforcements_scout?;
        let ship = self.combat.ship(id)?;
        let owner = self.roster.owning_squad(id)?;
        let permissions = self.player_authority.player_permissions(owner)?;
        (ship.side == side && !ship.vitals.is_dead() && permissions.user_controlled &&
            permissions.can_accept_input && self.combat.ship_body(id)?.active).then_some(id)
    }

    pub(crate) fn campaign_gunship_attack_prompt_for(&self, viewer_side: i32) -> Option<i64> {
        use bees_gameplay::campaign_dialogue::CampaignCue;

        if self.campaign_dialogue_side != Some(viewer_side) || self.terminal_result.is_some() ||
            !self.campaign_dialogue.is_some_and(|(_, cue)|
                cue == CampaignCue::PlutoAnomalyGunshipBriefingComplete)
        {
            return None;
        }
        let id = self.campaign_gunship_handoff?;
        (self.combat.ship_body(id).is_some_and(|body| body.active) &&
            self.combat.ship_cease_fire(id) == Some(true)).then_some(id)
    }

    /// The commander receives the tactical panel after Tom's briefing.
    pub(crate) fn campaign_opening_hud_locked_for(&self, viewer_side: i32) -> bool {
        use bees_gameplay::campaign_dialogue::CampaignCue;

        self.campaign_dialogue_side == Some(viewer_side) && self.terminal_result.is_none() &&
            self.campaign_dialogue.is_some_and(|(_, cue)| matches!(cue,
                CampaignCue::PlutoAnomalyBriefing | CampaignCue::PlutoAnomalyHoneybeeSpotted |
                CampaignCue::PlutoAnomalyScoutWithdrawing | CampaignCue::PlutoAnomalyScoutReport |
                CampaignCue::PlutoAnomalyScoutReportComplete | CampaignCue::PlutoAnomalyGunshipArrived |
                CampaignCue::PlutoAnomalyGunshipApproaching | CampaignCue::PlutoAnomalyGunshipContact))
    }

    fn neptune_mining_briefing(&self) -> bool {
        use bees_gameplay::campaign_dialogue::CampaignCue;

        // The latest story cue is retained until another is published.
        // The first physical tick marks the end of the opening briefing
        // in both local play and the authenticated LAN host.
        self.tick == 0 &&
            matches!(self.campaign_dialogue, Some((_, CampaignCue::NeptuneProductionBriefing)))
    }

    pub(crate) fn visible_extraction_objective(&self) -> Option<(i32, Aabb, bool)> {
        use bees_gameplay::campaign_dialogue::CampaignObjectiveKind;

        if self.neptune_mining_briefing() ||
            (self.campaign_objective == Some(CampaignObjectiveKind::TitaniaMinesweeper) &&
                self.combat.active_extraction_bounds().is_none())
        {
            return None;
        }
        self.combat.extraction_objective()
    }

    /// Neptune's briefing explicitly reveals its five mine sites to the
    /// campaign commander. Use their physical positions for the duration
    /// of the cue, including when reopening a checkpoint in the briefing.
    pub(crate) fn briefing_mining_sites(&self, viewer_side: i32)
        -> impl Iterator<Item = Vec2> + '_
    {
        use bees_sim::obstacle::ObstacleKind;

        let visible = self.campaign_dialogue_side == Some(viewer_side) &&
            self.neptune_mining_briefing();
        visible.then_some(()).into_iter()
            .flat_map(move |()| self.combat.render_obstacles())
            .filter_map(|(obstacle, body)| (obstacle.kind == ObstacleKind::MiningAsteroid)
                .then_some(body.pose.position))
    }

    /// Source Beacon.SetBeaconStatus reads ProximityCollider.NearbyEnemyShips.
    /// The trigger is a circle of radius Sight (MaxRange if Sight == 0),
    /// identical to this Level's authored fog vision radius. Check it
    /// against actual current primary hulls, never a separate unit map
    /// or the viewer's possibly hidden ship projection.
    pub fn beacon_has_nearby_enemy(&self, beacon_id: i64) -> bool {
        let mut workspace = BeaconAlertWorkspace::default();
        let ships: Vec<_> = self.combat.render_ships().collect();
        beacon_alerts_for(self, &ships, [beacon_id], &mut workspace);
        workspace.alerts.contains(&beacon_id)
    }

    /// Read only the scoreboard authorized for the requested faction.
    /// Live LAN result receipts call this per authenticated peer.
    pub fn player_match_for_side(&self, side: i32)
        -> Option<(i64, Option<(u64, u64, u64)>)>
    {
        if let Some((owner, score)) = self.campaign_score {
            if owner == side {
                return Some((score, self.player_match_counts));
            }
        }
        self.opponent_score.filter(|(owner, _)| *owner == side)
            .map(|(_, score)| (score, self.opponent_match_counts))
    }

    pub fn minerals_mined_for_side(&self, side: i32) -> Option<u64> {
        if self.campaign_score.is_some_and(|(owner, _)| owner == side) {
            return self.player_minerals_mined;
        }
        self.opponent_score.filter(|(owner, _)| *owner == side)?;
        self.opponent_minerals_mined
    }

    pub fn campaign_mining_progress_for_side(&self, side: i32) -> Option<(u64, u64)> {
        if self.terminal_result.is_some() || self.campaign_dialogue_side != Some(side) {
            return None;
        }
        self.minerals_mined_for_side(side).zip(self.campaign_mining_capacity)
    }

    pub fn loss_types_for_side(&self, side: i32)
        -> Option<[u64; bees_sim::ship_assets::SHIP_TYPE_COUNT]>
    {
        if self.campaign_score.is_some_and(|(owner, _)| owner == side) {
            return self.player_loss_types;
        }
        self.opponent_score.filter(|(owner, _)| *owner == side)?;
        self.opponent_loss_types
    }

    /// One source-scoped player ownership predicate for selection, squad
    /// shortcuts, fog and the minimap. A different side's ships cannot
    /// inherit this viewer's UI access just because another controller
    /// marked its squads user-controlled in the shared Level.
    pub fn can_surrender(&self, side: i32) -> bool {
        self.campaign_allows_surrender && self.terminal_result.is_none() &&
            self.combat.surrendered_side().is_none() &&
            self.roster.active_lifetimes().any(|owner|
                self.roster.get(owner).is_some_and(|squad| squad.side == side &&
                    self.player_authority.player_permissions(owner)
                        .is_some_and(|p| p.user_controlled && p.can_accept_input)))
    }

    pub(crate) fn can_activate_retreat(&self, side: i32) -> bool {
        self.terminal_result.is_none() && self.combat.retreat_activation_available(side) &&
            self.roster.active_lifetimes().any(|owner|
                self.roster.get(owner).is_some_and(|squad| squad.side == side &&
                    self.player_authority.player_permissions(owner)
                        .is_some_and(|permission| permission.user_controlled && permission.can_accept_input)))
    }

    pub fn is_local_player_squad(&self, owner: SquadLifetime) -> bool {
        let Some(squad) = self.roster.get(owner) else { return false };
        self.player_authority.player_owns_squad(owner, squad.side)
    }

    pub(crate) fn squad_has_beacon_enabled_scout(&self, owner: SquadLifetime) -> bool {
        if !self.player_authority.player_permissions(owner)
            .is_some_and(|permissions| permissions.can_accept_input)
        {
            return false;
        }
        self.roster.get(owner).is_some_and(|squad| squad.members.iter().any(|&id|
            self.combat.game_scout_beacon_charge_percent(id).is_some() &&
            self.combat.ship_body(id).is_some_and(|body| body.active)))
    }

    /// Read-only source CarrierShip.Carrier for a real CarrierSquad.
    /// A dead parent is preserved when Unity would retain that object
    /// reference; presentation can distinguish it from an orphan.
    pub fn carrier_squad_parent(&self, owner: SquadLifetime) -> Option<Option<i64>> {
        if self.player_authority.player_carrier_squad(owner) != Some(true) {
            return None;
        }
        let squad = self.roster.get(owner)?;
        let mut shared = None;
        for &id in &squad.members {
            let ship = self.combat.ship(id)?;
            let parent = match ship.ship_type {
                8 => self.combat.drone_carrier(id)?,
                19 => self.combat.game_striker_carrier(id)
                    .map(|carrier| carrier.carrier_id)
                    .or_else(|| self.combat.policy_striker_carrier(id))?,
                _ => return None,
            };
            if let Some(existing) = shared {
                if existing != parent { return None; }
            } else {
                shared = Some(parent);
            }
        }
        shared
    }

    /// Iterate directly over the canonical live bodies. Projectiles,
    /// asteroids and ships all retain their authored collider/gameplay
    /// types; no display-only positional cache or fake interpolator.
    pub fn has_live_ships(&self) -> bool {
        self.combat.render_ships().next().is_some()
    }

    pub fn live_ship_count(&self) -> usize {
        self.combat.total_living_ships()
    }
}
