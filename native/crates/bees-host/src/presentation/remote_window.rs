//! Native remote battle window using the same read-only authoritative wire
//! projection as the terminal client. No gameplay/physics or model state lives
//! here. All orders use the host's existing NativePlayerInput serializer and
//! player-side permissions; the host validates them again at tick boundaries.

use std::cell::{Cell, OnceCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::sync::{Arc, OnceLock};
use rustls::ClientConfig;

use bees_gameplay::campaign_dialogue::{CampaignCue, PlutoFleetPractice};
use bees_sim::collision::{Aabb, Pose, circle_overlaps_polygon, circles_overlap, polygons_overlap};
use bees_sim::geometry::Vec2;
use bees_sim::physics::ShipInputHit;
use bees_sim::simulation::WorldId;
use minifb::{Key, KeyRepeat, MouseButton, ScaleMode, Window, WindowOptions};
use serde_json::{json, Value};

use super::{battlefield_selection_dragged, BattlefieldRightPress, NativeCamera, NativeSoftwareRenderer,
    NativeControls, text};
use super::codex::{native_codex, codex_lines};
use super::fog_visibility::FogVisibility;
use super::minimap::MiniMapLayout;
use super::software::{append_fleet_career, draw_manual_fire_cursor, draw_movement_marker, RemoteShipArt, VisualClock};
use super::tactical_hud::{hud_button_clicked, retreat_button_rect, draw_retreat_button, speed_button_rect,
    draw_speed_button, HudAction, HudRect, ACTIONS, CONTEXT_ATTACK_RADIUS_SQUARED,
    DESTINATION_MARKER_RADIUS_PIXELS, INSPECT_SHIP_TOLERANCE_PIXELS, OBSTACLE_TARGET_TOLERANCE_PIXELS,
    SQUAD_SELECTION_RADIUS_SQUARED, SUPPORT_SHIP_TOLERANCE_PIXELS, battle_marker_color,
    shooting_hit, shooting_rect};
use bees_hivemind::{protocol::SHOOTING_STRATEGIES, session::SquadLifetime};
use crate::game_audio::NativeGameAudio;
use crate::remote_tls::{client_tls_from_environment, client_tls_from_file, RemoteSocket};
use crate::unity_scene_snapshot::{NativeCameraMotion, NativeMusicLocation, NativeMapBackdrop};

fn source_ship_catalog() -> &'static bees_sim::ship_assets::ShipAssetCatalog {
    static SHIPS: OnceLock<bees_sim::ship_assets::ShipAssetCatalog> = OnceLock::new();
    SHIPS.get_or_init(|| bees_sim::ship_assets::ShipAssetCatalog::embedded()
        .expect("native ship catalog validated by game startup"))
}

const WIDTH: usize = 1180;
const HEIGHT: usize = 720;
const FIELD: usize = 914;
const MAX_INCOMING: usize = 4 * 1024 * 1024;
const MAX_OUTGOING: usize = 128 * 1024;
const READ_BUDGET: usize = 256 * 1024;

#[derive(Clone, Copy)]
struct FishTankScoreboard {
    episode: u64,
    total: u64,
    finished: u64,
    score: super::FishTankScore,
    history: Option<super::FishTankScore>,
}

impl FishTankScoreboard {
    fn from_wire(series: &Value) -> Option<Self> {
        let read_score = |value: &Value| Some(super::FishTankScore {
            bees: value["bees_wins"].as_u64()?,
            humans: value["human_wins"].as_u64()?,
            draws: value["draws"].as_u64()?,
        });
        let episode = series["episode"].as_u64()?;
        let total = series["total"].as_u64()?;
        let finished = series["completed"].as_u64()?;
        let score = read_score(series)?;
        if !(1..=64).contains(&total) || !(1..=total).contains(&episode) ||
            finished > episode || score.bees.checked_add(score.humans)?.checked_add(score.draws)? != finished
        {
            return None;
        }
        Some(Self {
            episode, total, finished, score, history: read_score(&series["all_runs"]),
        })
    }
}
const TEXT: [u8; 3] = [231, 240, 250];
const MUTED: [u8; 3] = [161, 181, 201];
const GREEN: u32 = 0x69d2a1;
const RED: u32 = 0xed7e85;
const GOLD: u32 = 0xe7be69;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetMode {
    Fire, Attack, Circle, RightSwipe, LeftSwipe, InAndOut,
    Guard, Mine, Heal, Retreat, Patrol,
}

#[derive(Default)]
struct RemoteTargetPicker {
    mode: Option<TargetMode>,
    pending_request: Option<u64>,
}

impl RemoteTargetPicker {
    fn set(&mut self, mode: Option<TargetMode>) {
        self.mode = mode;
        self.pending_request = None;
    }

    fn submit(
        &mut self, peer: &mut PeerClient,
        send: impl FnOnce(&mut PeerClient) -> Result<(), Box<dyn Error>>,
    ) -> Result<(), Box<dyn Error>> {
        if self.pending_request.is_some() { return Ok(()); }
        let request = peer.next_request;
        send(peer)?;
        if peer.next_request != request {
            self.pending_request = Some(request);
        }
        Ok(())
    }

    fn finish(&mut self, request: u64, accepted: bool) -> bool {
        if self.pending_request != Some(request) { return false; }
        self.pending_request = None;
        if accepted { self.mode = None; }
        true
    }
}

const MAX_PENDING_ORDER_TIMINGS: usize = 4096;
const MAX_COMBAT_CUES_PER_RENDER: usize = 128;

#[derive(Default)]
struct WireCounts {
    bytes_received: u64,
    /// Codec work is separate from socket polling and raster presentation.
    compressed_snapshots: u64,
    compressed_snapshot_wire_bytes: u64,
    compressed_snapshot_uncompressed_bytes: u64,
    decompress_wall_seconds: f64,
    snapshots: u64,
    coalesced_combat_cues_retained: u64,
    coalesced_combat_cues_dropped: u64,
    frames_rendered: u64,
    orders_sent: u64,
    acknowledgments: u64,
    briefing_requests_sent: u64,
    briefing_receipts: u64,
    briefing_rejections: u64,
    lobby_ready_requests_sent: u64,
    lobby_ready_receipts: u64,
    lobby_ready_rejections: u64,
    lobby_wait_frames: u64,
    reconnect_wait_frames: u64,
    forfeit_claim_requests: u64,
    forfeit_claim_receipts: u64,
    forfeit_claim_rejections: u64,
    speed_requests_sent: u64,
    speed_receipts: u64,
    orders_accepted: u64,
    latest_selection_receipts_accepted: u64,
    latest_selection_receipts_rejected: u64,
    target_picker_orders_accepted: u64,
    target_picker_orders_rejected: u64,
    selection_retries_sent: u64,
    orders_rejected: u64,
    inspection_requests_sent: u64,
    inspection_receipts: u64,
    /// Client wall time from submission through authoritative host receipt,
    /// not an estimate from snapshot cadence or local frame rendering.
    order_ack_latency_samples: u64,
    order_ack_latency_sum_seconds: f64,
    order_ack_latency_max_seconds: f64,
    /// INPUT receipts without a retained start timestamp, including FIFO evictions.
    order_latency_samples_lost: u64,
    pending_order_timings_peak: usize,
    /// Client-only render costs, separately measured from network polling.
    artwork_seconds: f64,
    artwork_max_seconds: f64,
    hud_seconds: f64,
    hud_max_seconds: f64,
    present_seconds: f64,
    present_max_seconds: f64,
    /// Complete nonblocking socket polling and authoritative message processing.
    network_poll_seconds: f64,
    network_poll_max_seconds: f64,
    network_poll_samples: u64,
    /// Host snapshots accepted (bytes exclude the framing newline).
    world_snapshot_bytes: u64,
    world_snapshot_max_bytes: usize,
    campaign_receipts: u64,
    battle_result_receipts: u64,
    interrupted_battle_notices: u64,
    reconnect_attempts: u64,
    reconnect_transports_opened: u64,
    heartbeat_pings_sent: u64,
    heartbeat_pongs_received: u64,
    /// Client monotonic RTT from authenticated ping submission through
    /// matching pong. Unlike input acknowledgments this excludes gameplay
    /// validation and durable input checkpoint latency.
    heartbeat_rtt_samples: u64,
    heartbeat_rtt_sum_seconds: f64,
    heartbeat_rtt_max_seconds: f64,
    /// Absolute change between consecutive completed RTT measurements.
    heartbeat_rtt_jitter_sum_seconds: f64,
    heartbeat_rtt_jitter_samples: u64,
    heartbeat_timeouts: u64,
    handshake_timeouts: u64,
    /// Render-only smoothing; no simulation or network side-effects.
    snapshot_pairs_interpolated: u64,
    interpolated_draw_frames: u64,
    ship_sprite_draws: u64,
    ship_animated_sprite_draws: u64,
    map_background_pixels_drawn: u64,
    map_background_cached_pixels: u64,
    map_ring_layer_draws: u64,
    carrier_deck_overlay_draws: u64,
    barge_charge_effect_draws: u64,
    rocket_flare_draws: u64,
    weapon_charge_sprite_draws: u64,
    weapon_mount_sprite_draws: u64,
    weapon_targeting_marker_draws: u64,
    ship_health_bar_draws: u64,
    manual_fire_cursor_frames: u64,
    striker_carried_bomb_draws: u64,
    queen_part_sprite_draws: u64,
    projectile_sprite_draws: u64,
    attached_bomb_draws: u64,
    tinted_beam_draws: u64,
    asteroid_sprite_draws: u64,
    cracked_asteroid_sprite_draws: u64,
    mining_asteroid_sprite_draws: u64,
    terrain_sprite_draws: u64,
    asteroid_piece_sprite_draws: u64,
    asteroid_piece_fallback_draws: u64,
    asteroid_pieces_viewport_culled: u64,
    fire_tank_sprite_draws: u64,
    obstacle_debris_events_received: u64,
    obstacle_debris_sprite_draws: u64,
    obstacle_debris_culled: u64,
    map_object_health_bars: u64,
    sprite_candidate_pixels: u64,
    sprite_axis_aligned_fast_draws: u64,
    sprite_opaque_pixels: u64,
    sprite_blended_pixels: u64,
    recolor_cache_peak: usize,
    ship_deaths_received: u64,
    combat_impacts_received: u64,
    combat_impact_visual_draws: u64,
    asteroid_plumes_received: u64,
    asteroid_plume_draws: u64,
    asteroid_plumes_dropped: u64,
    healing_crosses_received: u64,
    healing_crosses_drawn: u64,
    healing_crosses_dropped: u64,
    combat_impact_visuals_dropped: u64,
    ship_remains_draws: u64,
    ship_remains_source_frame_draws: u64,
    ship_explosion_visual_draws: u64,
    queen_explosion_layer_draws: u64,
    beehive_shrinking_frame_draws: u64,
    beehive_final_blast_draws: u64,
    obstacle_hull_draws: u64,
    minimap_ship_markers: u64,
    minimap_terrain_markers: u64,
    minimap_objective_markers: u64,
    minimap_camera_moves: u64,
    minimap_toggle_clicks: u64,
    retreat_button_clicks: u64,
    speed_button_clicks: u64,
    held_fire_release_requests: u64,
    /// Frames in which the actual window edge moved the presentation camera.
    camera_edge_pan_frames: u64,
    keyboard_camera_pan_frames: u64,
    keyboard_camera_zoom_frames: u64,
    keyboard_camera_zoom_clamps: u64,
    camera_wheel_pans: u64,
    camera_wheel_zoom_clamps: u64,
    spectator_follow_frames: u64,
    campaign_camera_follow_frames: u64,
    pluto_finale_camera_frames: u64,
    scout_alarm_frames: u64,
    pluto_scout_hint_frames: u64,
    pluto_scout_selection_marker_frames: u64,
    pluto_tutorial_control_highlights: u64,
    campaign_mining_progress_draws: u64,
    ship_type_multiselections: u64,
    selection_drag_preview_frames: u64,
    weapon_range_draws: u64,
    weapon_charge_draws: u64,
    weapon_aim_draws: u64,
    weapon_contact_draws: u64,
    weapon_obstructed_contact_draws: u64,
    command_target_draws: u64,
    destination_marker_draws: u64,
    point_fire_marker_draws: u64,
    striker_bomb_indicator_draws: u64,
    scout_beacon_charge_bar_draws: u64,
    tactical_button_clicks: u64,
    squad_tab_clicks: u64,
    shooting_strategy_choices: u64,
    minimap_move_orders_submitted: u64,
    right_drag_move_orders_submitted: u64,
    /// Local and LAN share the exact fog circle raster; pixels outside the
    /// host-authenticated current/decaying vision are not presented.
    fog_circle_stamps: u64,
    fog_masked_pixels: u64,
    fog_source_texture_pixels: u64,
}

struct DisplayedProjectile {
    pose: Pose,
    attached: bool,
    beam_half_extents: Option<Vec2>,
}

/// Source artwork and attachment poses for the authenticated remote view.
struct RemoteArtwork {
    raster: NativeSoftwareRenderer,
    ships: HashSet<i64>,
    selected_ships: HashSet<i64>,
    attack_markers: Vec<(Pose, f32)>,
    projectiles: HashSet<i64>,
    asteroids: HashSet<i64>,
    fire_tanks: HashSet<i64>,
    shot_first_seen: HashMap<i64, (u64, u64)>,
    attachment_ship_poses: HashMap<i64, Pose>,
    episode: Option<(u64, u64)>,
    fog_enabled: bool,
    fog_coverage: Vec<u8>,
}

impl RemoteArtwork {
    fn new() -> io::Result<Self> {
        let map = Aabb {
            min: Vec2::new(-1.0, -1.0),
            max: Vec2::new(1.0, 1.0),
        };
        Ok(Self {
            raster: NativeSoftwareRenderer::new(FIELD, HEIGHT, map)?,
            ships: HashSet::new(), selected_ships: HashSet::new(), attack_markers: Vec::new(),
            projectiles: HashSet::new(),
            asteroids: HashSet::new(), fire_tanks: HashSet::new(),
            shot_first_seen: HashMap::new(),
            attachment_ship_poses: HashMap::new(),
            episode: None, fog_enabled: false,
            fog_coverage: vec![0; FIELD * HEIGHT],
        })
    }

    fn collect_attachment_ship_poses(&mut self, state: &Value, visual: &RemoteVisual, fraction: f32) {
        self.attachment_ship_poses.extend(state["ships"].as_array().into_iter().flatten()
            .filter_map(|ship| Some((ship["id"].as_i64()?, Pose {
                position: visual.position(ship, 0, fraction)?,
                rotation_degrees: visual.heading(ship, fraction),
            }))));
    }

    fn projectile_pose(&self, shot: &Value, visual: &RemoteVisual, fraction: f32) -> Option<DisplayedProjectile> {
        if let Some(beam) = visual.beam_geometry(shot, fraction) {
            return Some(DisplayedProjectile {
                pose: beam.pose(), attached: false, beam_half_extents: Some(beam.half_extents),
            });
        }
        let rotation = visual.heading_for(shot, 1, fraction);
        if let Some(attachment) = shot.get("bomb_attachment") {
            let attached = attachment["ship_id"].as_i64()
                .and_then(|id| self.attachment_ship_poses.get(&id))
                .zip(point_from_wire(&attachment["offset"]));
            if let Some((target, offset)) = attached {
                let position = target.transform_point(offset);
                if position.is_finite() {
                    let rotation_degrees = attachment["rotation"].as_f64()
                        .map(|local| target.rotation_degrees + local as f32)
                        .filter(|value| value.is_finite()).unwrap_or(rotation);
                    return Some(DisplayedProjectile {
                        pose: Pose { position, rotation_degrees }, attached: true, beam_half_extents: None,
                    });
                }
            }
        }
        Some(DisplayedProjectile {
            pose: Pose { position: visual.position(shot, 1, fraction)?, rotation_degrees: rotation },
            attached: false,
            beam_half_extents: None,
        })
    }

    /// One draw pass over currently authenticated, fog-filtered entities.
    /// IDs from a previous world or episode are never rendered or reused
    /// for projectile animation. All sprite scaling/pivots/frames use
    /// the same native source artwork already loaded for local play.
    fn paint(&mut self, state: &Value, camera: NativeCamera,
             visual: &RemoteVisual, fraction: f32, stats: &mut WireCounts,
             show_art: bool, finale_reveal: bool, selected: &[i64]) {
        self.ships.clear();
        self.selected_ships.clear();
        self.attack_markers.clear();
        self.selected_ships.extend(state["squads"].as_array().into_iter().flatten()
            .filter(|squad| squad["controllable"] == true &&
                squad["owner"]["squad_id"].as_i64().is_some_and(|id| selected.contains(&id)))
            .flat_map(|squad| squad["members"].as_array().into_iter().flatten())
            .filter_map(Value::as_i64));
        self.projectiles.clear();
        self.asteroids.clear();
        self.fire_tanks.clear();
        let fog = visual.fog_for(state, finale_reveal);
        self.fog_enabled = fog.is_some();
        if let Some(fog) = fog {
            self.fog_coverage.fill(0);
            for &(point, radius) in fog.circles() {
                NativeSoftwareRenderer::reveal_fog_circle(
                    &mut self.fog_coverage, camera, FIELD, HEIGHT, point, radius,
                );
                stats.fog_circle_stamps += 1;
            }
        }
        self.attachment_ship_poses.clear();
        if state["has_bomb_attachments"] == true {
            self.collect_attachment_ship_poses(state, visual, fraction);
        }
        if !show_art {
            // F6 skips the entire texture renderer (and framebuffer
            // clear/copy), retaining only the existing geometric UI.
            self.shot_first_seen.clear();
            return;
        }
        let background: Option<NativeMapBackdrop> =
            serde_json::from_value(state["map_background"].clone())
                .ok().flatten();
        self.raster.set_map_background(background);
        let tick = state["tick"].as_u64().unwrap_or(0);
        let dt = state["fixed_step_seconds"].as_f64().unwrap_or(0.0) as f32;
        let clock = visual.clock(tick, dt, fraction);
        let visual_seconds = clock.seconds() as f32;
        let (background_pixels, _, rings, cached_pixels) =
            self.raster.begin_remote_art(camera, clock);
        stats.map_background_pixels_drawn += background_pixels as u64;
        stats.map_background_cached_pixels += cached_pixels as u64;
        stats.map_ring_layer_draws += rings as u64;
        let episode = (
            state["world_id"].as_u64().unwrap_or(0),
            state["episode_revision"].as_u64().unwrap_or(0),
        );
        if self.episode != Some(episode) {
            self.shot_first_seen.clear();
            self.episode = Some(episode);
        }
        for obstacle in state["obstacles"].as_array().into_iter().flatten() {
            let (Some(id), Some(point)) = (
                obstacle["id"].as_i64(), visual.position(obstacle, 2, fraction),
            ) else { continue };
            let angle = visual.heading_for(obstacle, 2, fraction);
            if let Some(visual) = obstacle["terrain_visual"].as_u64()
                .and_then(|value| u8::try_from(value).ok()) {
                if let Some(draws) = self.raster.draw_terrain_art(visual,
                    Pose { position: point, rotation_degrees: angle }) {
                    self.asteroids.insert(id);
                    stats.terrain_sprite_draws += draws as u64;
                }
            } else if obstacle["map_object_kind"].as_u64() ==
                Some(bees_sim::map_object::MapObjectKind::FireTank as u64)
            {
                // New hosts disclose only the source sprite's four-stage
                // smoke state until weapon-range discovery. Old recordings
                // can still provide raw HP for the identical stage formula.
                let stage = obstacle["fire_tank_stage"].as_u64()
                    .and_then(|stage| u8::try_from(stage).ok())
                    .or_else(|| super::fire_tank_sprite_stage(
                        i32::try_from(obstacle["health"].as_i64()?).ok()?,
                        i32::try_from(obstacle["max_health"].as_i64()?).ok()?,
                    ));
                let Some(stage) = stage else { continue };
                let smoke_elapsed = obstacle["fire_tank_smoke_elapsed_seconds"]
                    .as_f64().map(|seconds| seconds as f32)
                    .unwrap_or(visual_seconds);
                let variant = obstacle["fire_tank_sprite_variant"].as_u64()
                    .and_then(|value| u8::try_from(value).ok());
                let smoke_positions = serde_json::from_value::<[Vec2; 3]>(
                    obstacle["fire_tank_smoke_positions"].clone()).ok();
                let smoke_fps = obstacle["fire_tank_smoke_frames_per_second"]
                    .as_f64().map(|value| value as f32);
                let has_smoke = obstacle["fire_tank_has_smoke"].as_bool();
                if self.raster.draw_fire_tank_stage(id, stage,
                    Pose { position: point, rotation_degrees: angle }, variant,
                    smoke_positions, smoke_fps, has_smoke, smoke_elapsed) {
                    self.fire_tanks.insert(id);
                    stats.fire_tank_sprite_draws += 1;
                }
            } else if let Some(prefab) = obstacle["mining_prefab"].as_u64()
                .and_then(|value| u8::try_from(value).ok()) {
                if self.raster.draw_mining_asteroid_art(prefab, point, angle) {
                    self.asteroids.insert(id);
                    stats.mining_asteroid_sprite_draws += 1;
                }
            } else if let Some(prefab) = obstacle["asteroid_prefab"].as_u64()
                .and_then(|id| u8::try_from(id).ok()) {
                if self.raster.draw_asteroid_art(prefab, point, angle, 1.0,
                    obstacle["asteroid_cracked"].as_bool() == Some(true)) {
                    self.asteroids.insert(id);
                    stats.asteroid_sprite_draws += 1;
                    if obstacle["asteroid_cracked"].as_bool() == Some(true) {
                        stats.cracked_asteroid_sprite_draws += 1;
                    }
                }
            }
        }
        for piece in state["asteroid_pieces"].as_array().into_iter().flatten() {
            let (Some(prefab), Some(point), Some(opacity)) = (
                piece["prefab"].as_u64().and_then(|v| u8::try_from(v).ok()),
                visual.position(piece, 3, fraction),
                piece["opacity"].as_f64().map(|v| v as f32)
                    .filter(|v| v.is_finite() && *v > 0.0),
            ) else { continue };
            let (x,y)=screen(camera,point);
            let radius = (NativeSoftwareRenderer::asteroid_piece_radius(prefab) *
                camera.pixels_per_unit).ceil();
            if (x as f32) + radius < 0.0 || (x as f32) - radius >= FIELD as f32 ||
                (y as f32) + radius < 0.0 || (y as f32) - radius >= HEIGHT as f32 {
                stats.asteroid_pieces_viewport_culled += 1;
                continue;
            }
            if self.raster.draw_asteroid_piece(prefab, Pose {
                position: point, rotation_degrees: visual.heading_for(piece, 3, fraction),
            }, opacity) {
                stats.asteroid_piece_sprite_draws += 1;
            } else {
                stats.asteroid_piece_fallback_draws += 1;
            }
        }
        if self.raster.begin_obstacle_debris_frame(WorldId(episode.0), episode.1, tick) {
            for cue in state["audio_events"].as_array().into_iter().flatten() {
                let debris = &cue["obstacle_debris"];
                let (Some(id), Some(origin), Some(bounds), Some(born)) = (
                    debris["id"].as_i64(), point_from_wire(&debris["origin"]),
                    debris["bounds"].as_array().filter(|v| v.len()==2),
                    cue["tick"].as_u64(),
                ) else { continue };
                let (Some(min), Some(max)) =
                    (point_from_wire(&bounds[0]), point_from_wire(&bounds[1]))
                    else { continue };
                let settings = serde_json::from_value::<bees_sim::map_object::FireTankDebrisConfig>(
                    debris["settings"].clone()).ok();
                if born<=tick && tick.saturating_sub(born) as f32 * dt < 1.8 {
                    self.raster.record_obstacle_debris(
                        born, id, origin, Aabb { min, max }, settings,
                    );
                    stats.obstacle_debris_events_received += 1;
                }
            }
        }
        let (pieces, culled) = self.raster.draw_obstacle_debris(clock);
        stats.obstacle_debris_sprite_draws += pieces.saturating_sub(culled) as u64;
        stats.obstacle_debris_culled += culled as u64;
        for shot in state["projectiles"].as_array().into_iter().flatten() {
            let (Some(id), Some(kind), Some(displayed)) = (
                shot["id"].as_i64(),
                shot["type"].as_u64().and_then(|kind| u8::try_from(kind).ok()),
                self.projectile_pose(shot, visual, fraction),
            ) else { continue };
            let [phase, ..] = visual.clip_phases(shot, 1, id, fraction);
            let age = phase.map(|(_, seconds)| seconds).unwrap_or_else(|| {
                // Older hosts omit the field. Use the first authenticated
                // sighting to anchor their artwork to the display clock.
                let (first, last) = self.shot_first_seen.entry(id).or_insert((tick, tick));
                *last = tick;
                let age = tick.saturating_sub(*first) as f32 * dt.max(0.0);
                clock.sample_age(age).unwrap_or(age)
            });
            let beam_color = (kind == 8).then(|| rgb_from_wire(&shot["beam_color_rgb"])).flatten();
            if self.raster.remote_projectile_art(kind, displayed.pose.position, displayed.pose.rotation_degrees,
                age, displayed.beam_half_extents, beam_color) {
                self.projectiles.insert(id);
                stats.projectile_sprite_draws += 1;
                stats.attached_bomb_draws += u64::from(displayed.attached);
                stats.tinted_beam_draws += u64::from(beam_color.is_some_and(|rgb| rgb != [255, 255, 255]));
            }
        }
        self.shot_first_seen.retain(|_, &mut (_, last)| last == tick);
        for ship in state["ships"].as_array().into_iter().flatten() {
            let (Some(id), Some(kind), Some(point)) = (
                ship["id"].as_i64(),
                ship["ship_type"].as_u64().and_then(|kind| u8::try_from(kind).ok()),
                visual.position(ship, 0, fraction),
            ) else { continue };
            let color_rgb = rgb_from_wire(&ship["color_rgb"]);
            let [animation, barge_charge, weapon_charge] = visual.clip_phases(ship, 0, id, fraction);
            let weapon_charge = weapon_charge.map(|(_, seconds)| seconds);
            let rocket_flares = ship["rocket_flare_bank"].as_u64()
                .filter(|&bank| bank <= 2).map(|bank| (bank as u8, visual_seconds));
            let mounts = ship["weapon_mount_poses"].as_array().filter(|values| values.len() <= 5)
                .map(|values| std::array::from_fn(|slot| {
                    let pose = values.get(slot)?.as_array().filter(|pose| pose.len() == 3)?;
                    Some([pose[0].as_f64()? as f32, pose[1].as_f64()? as f32, pose[2].as_f64()? as f32])
                }));
            let aiming_eyes = ship["weapon_eye_aiming_mask"].as_u64()
                .and_then(|mask| u8::try_from(mask).ok()).unwrap_or(0);
            let pose = Pose { position: point, rotation_degrees: visual.heading(ship, fraction) };
            if let Some(age) = attack_marker_age(ship, clock) {
                self.attack_markers.push((pose, age));
            }
            if let Some(draws) = self.raster.remote_ship_art(RemoteShipArt {
                ship_type: kind,
                pose,
                color_rgb,
                animation,
                barge_charge,
                beacon_alert: ship["beacon_alert"].as_bool().unwrap_or(false),
                rocket_flares,
                weapon_charge,
                mounts,
                seconds: visual_seconds,
                striker_loaded: ship["striker_bomb_ready"].as_bool().unwrap_or(false),
                aiming_eyes,
            }) {
                if draws.hull { self.ships.insert(id); }
                stats.ship_sprite_draws += u64::from(draws.hull);
                stats.ship_animated_sprite_draws += u64::from(draws.animated_hull);
                stats.carrier_deck_overlay_draws += u64::from(draws.carrier_deck);
                stats.barge_charge_effect_draws += draws.barge_charge as u64;
                stats.rocket_flare_draws += draws.rocket_flares as u64;
                stats.striker_carried_bomb_draws += u64::from(draws.striker_carried_bomb);
                stats.weapon_mount_sprite_draws += draws.weapon_mounts as u64;
                stats.weapon_charge_sprite_draws += u64::from(draws.weapon_charge);
                stats.queen_part_sprite_draws += draws.queen_parts as u64;
            }
            if let (Some(health), Some(maximum)) = (ship["health"].as_f64(), ship["max_health"].as_f64()) {
                stats.ship_health_bar_draws += u64::from(self.raster.draw_ship_health_bar(
                    kind, pose, health as f32, maximum as f32,
                ));
            }
        }
        self.raster.begin_death_scene(WorldId(episode.0), episode.1);
        let cues = state["audio_events"].as_array().filter(|cues|
            !cues.is_empty() &&
            self.raster.begin_combat_visual_event_batch(WorldId(episode.0), episode.1, tick));
        for cue in cues.into_iter().flatten() {
            if let Some(id) = cue["healing_cross_retired"]["beehive_id"].as_i64() {
                self.raster.retire_beehive_healing_crosses(id);
            }
            if let (Some(beehive_id), Some(source_ship_id), Some(x), Some(y), Some(born_tick)) = (
                cue["healing_cross"]["beehive_id"].as_i64(),
                cue["healing_cross"]["source_ship_id"].as_i64(),
                cue["x"].as_f64().map(|value| value as f32),
                cue["y"].as_f64().map(|value| value as f32),
                cue["tick"].as_u64(),
            ) {
                let (admitted, dropped) = self.raster.record_healing_cross(
                    born_tick, beehive_id, source_ship_id, Vec2::new(x, y),
                );
                stats.healing_crosses_received += u64::from(admitted);
                stats.healing_crosses_dropped += u64::from(dropped);
            }
            let impact = &cue["combat_impact"];
            if let (Some(projectile), Some(target), Some(fatal),
                    Some(x), Some(y), Some(born_tick)) = (
                impact["projectile_id"].as_i64(),
                impact["target_id"].as_i64(),
                impact["fatal"].as_bool(),
                cue["x"].as_f64().map(|v| v as f32),
                cue["y"].as_f64().map(|v| v as f32),
                cue["tick"].as_u64(),
            ) {
                let (admitted, dropped) = self.raster.record_combat_impact(
                    born_tick, projectile, target,
                    point_from_wire(&impact["position"]).unwrap_or(Vec2::new(x, y)), fatal,
                    impact["projectile_type"].as_u64().and_then(|kind| u8::try_from(kind).ok()),
                    point_from_wire(&impact["target_local_offset"]),
                );
                stats.combat_impacts_received += u64::from(admitted);
                stats.combat_impact_visuals_dropped += u64::from(dropped);
            }
            let plume = &cue["asteroid_plume"];
            if let (Some(id), Some(clip), Some(delay), Some(x), Some(y), Some(born_tick)) = (
                plume["id"].as_i64(),
                plume["clip"].as_u64().and_then(|value| u8::try_from(value).ok()),
                plume["delay_seconds"].as_f64().map(|value| value as f32),
                cue["x"].as_f64().map(|value| value as f32),
                cue["y"].as_f64().map(|value| value as f32),
                cue["tick"].as_u64(),
            ) {
                let (admitted, dropped) = self.raster.record_asteroid_plume(
                    id, born_tick, Vec2::new(x, y), clip, delay,
                );
                stats.asteroid_plumes_received += u64::from(admitted);
                stats.asteroid_plumes_dropped += u64::from(dropped);
            }
            let death = &cue["ship_death"];
            let (Some(id), Some(kind), Some(side), Some(x), Some(y),
                 Some(rotation), Some(radius), Some(born_tick)) = (
                death["id"].as_i64(),
                death["type"].as_u64().and_then(|v| u8::try_from(v).ok()),
                death["side"].as_i64().and_then(|v| i32::try_from(v).ok()),
                death["x"].as_f64().map(|v| v as f32),
                death["y"].as_f64().map(|v| v as f32),
                death["rotation"].as_f64().map(|v| v as f32),
                death["radius"].as_f64().map(|v| v as f32),
                cue["tick"].as_u64(),
            ) else { continue };
            let color = rgb_from_wire(&death["color_rgb"]);
            if kind == bees_sim::combat_world::BEEHIVE_TYPE {
                self.raster.retire_beehive_healing_crosses(id);
            }
            let (admitted, _) = self.raster.record_ship_death(
                id, born_tick, kind, side, Vec2::new(x, y),
                rotation, radius, color,
            );
            stats.ship_deaths_received += u64::from(admitted);
        }
        let (remains, flashes, source_frames, queen_layers,
            beehive_shrinking, beehive_blasts) =
            self.raster.draw_ship_death_visuals(clock);
        stats.ship_remains_draws += remains as u64;
        stats.ship_remains_source_frame_draws += source_frames as u64;
        stats.ship_explosion_visual_draws += flashes as u64;
        stats.queen_explosion_layer_draws += queen_layers as u64;
        stats.beehive_shrinking_frame_draws += beehive_shrinking as u64;
        stats.beehive_final_blast_draws += beehive_blasts as u64;
        if self.attachment_ship_poses.is_empty() && self.raster.has_attached_combat_impacts() {
            self.collect_attachment_ship_poses(state, visual, fraction);
        }
        let attachment_ship_poses = &self.attachment_ship_poses;
        stats.combat_impact_visual_draws += self.raster.draw_combat_impact_visuals(clock,
            |id| attachment_ship_poses.get(&id).copied()) as u64;
        stats.asteroid_plume_draws += self.raster.draw_asteroid_plumes(clock) as u64;
        stats.healing_crosses_drawn +=
            self.raster.draw_healing_cross_visuals(clock) as u64;
        if !self.selected_ships.is_empty() {
            for ship in state["ships"].as_array().into_iter().flatten().filter(|ship|
                ship["owned"] == true &&
                    ship["id"].as_i64().is_some_and(|id| self.selected_ships.contains(&id)))
            {
                for point in ship["weapons"].as_array().into_iter().flatten()
                    .filter_map(|weapon| point_from_wire(&weapon["marker"]))
                {
                    stats.weapon_targeting_marker_draws += u64::from(self.raster.draw_weapon_targeting_marker(point));
                }
            }
        }
        for &(pose, age) in &self.attack_markers {
            stats.command_target_draws += u64::from(self.raster.draw_attack_target_marker(pose, age));
        }
        let (candidates, axis_aligned, opaque, blended) = self.raster.remote_raster_counts();
        stats.sprite_candidate_pixels += candidates;
        stats.sprite_axis_aligned_fast_draws += axis_aligned;
        stats.sprite_opaque_pixels += opaque;
        stats.sprite_blended_pixels += blended;
        stats.recolor_cache_peak = stats.recolor_cache_peak
            .max(self.raster.remote_ship_recolor_cache_size());
    }

    fn mask_field(&self, pixels: &mut [u32]) -> (u64, u64) {
        if !self.fog_enabled { return (0, 0); }
        let (textured, masked) = self.raster.mask_remote_fog(
            pixels, &self.fog_coverage, WIDTH, FIELD, HEIGHT,
        );
        (masked as u64, textured as u64)
    }
}

/// Presentation-only interpolation between two authenticated snapshots.
/// Old poses never create ships or reveal previously visible enemies outside
/// the latest host packet. Gameplay authority never leaves the host.
#[derive(Clone, Copy)]
struct RemotePose {
    position: Vec2,
    rotation: Option<f32>,
}

#[derive(Clone, Copy)]
struct RemoteBeamGeometry {
    origin: Vec2,
    rotation_degrees: f32,
    half_extents: Vec2,
}

impl RemoteBeamGeometry {
    fn from_wire(shot: &Value) -> Option<Self> {
        if shot["type"].as_u64() != Some(8) || shot["collider"]["kind"] != "box" { return None; }
        let collider = &shot["collider"];
        let half_extents = point_from_wire(&collider["half_extents"])?;
        if half_extents.x <= 0.0 || half_extents.y <= 0.0 { return None; }
        let rotation_degrees = shot["rotation"].as_f64()? as f32;
        if !rotation_degrees.is_finite() { return None; }
        let pose = Pose { position: position(shot)?, rotation_degrees };
        let offset = point_from_wire(&collider["offset"]).unwrap_or(Vec2::ZERO);
        let origin = pose.transform_point(offset - Vec2::new(half_extents.x, 0.0));
        origin.is_finite().then_some(Self { origin, rotation_degrees, half_extents })
    }

    fn pose(self) -> Pose {
        let anchored = Pose { position: self.origin, rotation_degrees: self.rotation_degrees };
        Pose { position: anchored.transform_point(Vec2::new(self.half_extents.x, 0.0)), ..anchored }
    }

    fn from_previous(self, previous: Self, fraction: f32) -> Self {
        Self {
            origin: previous.origin + (self.origin - previous.origin) * fraction,
            rotation_degrees: blend_heading(previous.rotation_degrees, self.rotation_degrees, fraction),
            half_extents: previous.half_extents + (self.half_extents - previous.half_extents) * fraction,
        }
    }
}

type ClipPhase = (u8, f32);
type ClipPhases = [Option<ClipPhase>; 3];

fn wire_clip_phases(item: &Value, kind: u8) -> ClipPhases {
    let phase = |variant: u8, value: &Value| {
        let seconds = value.as_f64()? as f32;
        (seconds.is_finite() && seconds >= 0.0).then_some((variant, seconds))
    };
    match kind {
        0 => {
            let hull = item["animation_variant"].as_u64()
                .filter(|&variant| variant <= 1)
                .and_then(|variant| phase(variant as u8, &item["animation_seconds"]));
            let barge = item["barge_charge"].as_array().filter(|values| values.len() == 2)
                .and_then(|values| {
                    let variant = values[0].as_u64().filter(|variant| matches!(*variant, 1 | 2))?;
                    phase(variant as u8, &values[1])
                });
            [hull, barge, phase(0, &item["weapon_charge_seconds"])]
        }
        1 => [phase(0, &item["artwork_age_seconds"]), None, None],
        _ => [None; 3],
    }
}

#[derive(Clone, Copy)]
struct ClipAnchor {
    variant: u8,
    authoritative: f32,
    displayed: f32,
}

impl ClipAnchor {
    fn sample(self, current: ClipPhase, fraction: f32) -> ClipPhase {
        let (variant, seconds) = current;
        // Phase changes and timer resets take effect with the host packet.
        if variant != self.variant || seconds < self.authoritative || fraction >= 1.0 {
            return current;
        }
        (variant, self.displayed + (seconds - self.displayed) * fraction)
    }
}

fn blend_heading(previous: f32, current: f32, fraction: f32) -> f32 {
    let delta = (current - previous + 180.0).rem_euclid(360.0) - 180.0;
    previous + delta * fraction
}

#[derive(Default)]
struct RemoteVisual {
    previous: HashMap<(u8, i64), RemotePose>,
    next_previous: HashMap<(u8, i64), RemotePose>,
    previous_beams: HashMap<i64, RemoteBeamGeometry>,
    next_previous_beams: HashMap<i64, RemoteBeamGeometry>,
    previous_clips: HashMap<(u8, i64), [Option<ClipAnchor>; 3]>,
    next_previous_clips: HashMap<(u8, i64), [Option<ClipAnchor>; 3]>,
    began: Option<Instant>,
    duration: Duration,
    start_lag_ticks: f32,
    same_tick_snapshots: u64,
    interpolation_rebases: u64,
    beam_geometry_rebases: u64,
    fog: OnceCell<FogVisibility>,
    fog_pointer_queries: Cell<u64>,
    fog_pointer_blocked: Cell<u64>,
    fog_pointer_candidate_checks: Cell<u64>,
}

impl RemoteVisual {
    fn snapshot(&mut self, previous: Option<&Value>, next: &Value) -> bool {
        self.fog.take();
        let same_episode = previous.filter(|state| state["world_id"] == next["world_id"] &&
            state["episode_revision"] == next["episode_revision"]);
        let pair = same_episode.and_then(|state| {
            let delta = next["tick"].as_u64()?.checked_sub(state["tick"].as_u64()?)?;
            (delta <= 60).then_some((state, delta))
        });
        let Some((previous, delta)) = pair else {
            self.previous.clear();
            self.previous_beams.clear();
            self.previous_clips.clear();
            self.began = None;
            return false;
        };
        if delta == 0 {
            // Command and pause updates replace the displayed state but
            // do not create a new physical interval or snap its poses.
            self.same_tick_snapshots += 1;
            return false;
        }
        let Some(dt) = next["fixed_step_seconds"].as_f64()
            .filter(|dt| dt.is_finite() && *dt > 0.0) else {
                self.previous.clear();
                self.previous_beams.clear();
                self.previous_clips.clear();
                self.began = None;
                return false;
            };
        let speed = next["game_speed"].as_f64()
            .filter(|speed| speed.is_finite() && *speed > 0.0).unwrap_or(1.0);
        let began = Instant::now();
        let fraction = self.fraction_at(began);
        self.interpolation_rebases += u64::from(fraction < 1.0);
        // Preserve the sampled tick when a new packet interrupts a blend,
        // with the same lag bound used to reject stale snapshot pairs.
        self.start_lag_ticks = (delta as f32 + self.lag_ticks_at(fraction)).min(60.0);
        for (kind, field) in [(0, "ships"), (1, "projectiles"), (2, "obstacles"),
            (3, "asteroid_pieces")] {
            for item in previous[field].as_array().into_iter().flatten() {
                if let (Some(id), Some(position)) =
                    (item["id"].as_i64(), self.position(item, kind, fraction)) {
                    let rotation = item["rotation"].as_f64().filter(|value| value.is_finite())
                        .map(|_| self.heading_for(item, kind, fraction))
                        .filter(|value| value.is_finite());
                    self.next_previous.insert((kind, id), RemotePose {
                        position,
                        rotation,
                    });
                    if kind <= 1 {
                        let phases = wire_clip_phases(item, kind);
                        if phases.iter().any(Option::is_some) {
                            let anchors = self.previous_clips.get(&(kind, id));
                            let next = std::array::from_fn(|slot| {
                                let phase = phases[slot]?;
                                let displayed = anchors.and_then(|slots| slots[slot])
                                    .map_or(phase.1, |anchor| anchor.sample(phase, fraction).1);
                                Some(ClipAnchor {
                                    variant: phase.0,
                                    authoritative: phase.1,
                                    displayed,
                                })
                            });
                            self.next_previous_clips.insert((kind, id), next);
                        }
                    }
                    if kind == 1 {
                        if let Some(beam) = self.beam_geometry(item, fraction) {
                            self.beam_geometry_rebases += u64::from(
                                fraction < 1.0 && self.previous_beams.contains_key(&id),
                            );
                            self.next_previous_beams.insert(id, beam);
                        }
                    }
                }
            }
        }
        std::mem::swap(&mut self.previous, &mut self.next_previous);
        self.next_previous.clear();
        std::mem::swap(&mut self.previous_beams, &mut self.next_previous_beams);
        self.next_previous_beams.clear();
        std::mem::swap(&mut self.previous_clips, &mut self.next_previous_clips);
        self.next_previous_clips.clear();
        self.duration = Duration::from_secs_f64((delta as f64 * dt / speed).clamp(0.005, 0.30));
        self.began = Some(began);
        true
    }

    fn fog_for(&self, state: &Value, finale_reveal: bool) -> Option<&FogVisibility> {
        if state["fog_enabled"] != true || finale_reveal { return None; }
        Some(self.fog.get_or_init(|| {
            let circles = state["fog_sources"].as_array().into_iter().flatten().filter_map(|source| {
                let point = position(source)?;
                let radius = source["radius"].as_f64()? as f32;
                (radius.is_finite() && radius > 0.0).then_some((point, radius))
            }).collect();
            FogVisibility::new(circles)
        }))
    }

    fn pointer_visible(&self, state: &Value, cursor: Vec2, finale_reveal: bool) -> bool {
        let Some(fog) = self.fog_for(state, finale_reveal) else { return true };
        let probe = fog.probe(cursor);
        self.fog_pointer_queries.set(self.fog_pointer_queries.get() + 1);
        self.fog_pointer_blocked.set(self.fog_pointer_blocked.get() + u64::from(!probe.covered));
        self.fog_pointer_candidate_checks.set(
            self.fog_pointer_candidate_checks.get() + probe.candidates,
        );
        probe.covered
    }

    fn fraction(&self) -> f32 {
        self.fraction_at(Instant::now())
    }

    fn fraction_at(&self, now: Instant) -> f32 {
        let Some(began) = self.began else { return 1.0 };
        (now.saturating_duration_since(began).as_secs_f32() / self.duration.as_secs_f32())
            .clamp(0.0, 1.0)
    }

    fn clock(&self, tick: u64, dt: f32, fraction: f32) -> VisualClock {
        VisualClock::new(tick, dt, self.lag_ticks_at(fraction))
    }

    fn lag_ticks_at(&self, fraction: f32) -> f32 {
        self.start_lag_ticks * (1.0 - fraction)
    }

    fn clip_phases(&self, item: &Value, kind: u8, id: i64, fraction: f32) -> ClipPhases {
        let mut phases = wire_clip_phases(item, kind);
        if fraction < 1.0 && phases.iter().any(Option::is_some) {
            if let Some(previous) = self.previous_clips.get(&(kind, id)) {
                for (phase, anchor) in phases.iter_mut().zip(previous) {
                    if let (Some(current), Some(anchor)) = (*phase, anchor) {
                        *phase = Some(anchor.sample(current, fraction));
                    }
                }
            }
        }
        phases
    }

    fn position(&self, item: &Value, kind: u8, fraction: f32) -> Option<Vec2> {
        let current = position(item)?;
        let Some(previous) = item["id"].as_i64().and_then(|id|
            self.previous.get(&(kind, id))) else { return Some(current) };
        Some(previous.position + (current - previous.position) * fraction)
    }

    fn heading_for(&self, item: &Value, kind: u8, fraction: f32) -> f32 {
        let now = item["rotation"].as_f64().unwrap_or(0.0) as f32;
        let Some(before) = item["id"].as_i64().and_then(|id|
            self.previous.get(&(kind, id))).and_then(|pose| pose.rotation)
        else { return now };
        // Shortest signed turn across 0/360, with no client steering.
        // Ships, projectiles and moving asteroid colliders all follow
        // authoritative consecutive host snapshot rotations.
        blend_heading(before, now, fraction)
    }

    fn beam_geometry(&self, shot: &Value, fraction: f32) -> Option<RemoteBeamGeometry> {
        let current = RemoteBeamGeometry::from_wire(shot)?;
        let Some(previous) = shot["id"].as_i64().and_then(|id| self.previous_beams.get(&id))
        else { return Some(current) };
        if fraction >= 1.0 { return Some(current); }
        let displayed = current.from_previous(*previous, fraction);
        (displayed.origin.is_finite() && displayed.half_extents.is_finite() &&
            displayed.rotation_degrees.is_finite()).then_some(displayed)
    }

    fn heading(&self, item: &Value, fraction: f32) -> f32 {
        self.heading_for(item, 0, fraction)
    }
}

struct ShipInspectionResult {
    target: (u64, u64, i64),
    stats: Option<Value>,
    career: Option<crate::fleet_inventory::NativeFleetCareerStats>,
    minerals: Option<i64>,
    sample_tick: u64,
    in_combat: Option<bool>,
}

#[derive(PartialEq, Eq, serde::Serialize)]
struct RemoteSelection {
    world_id: u64,
    episode_revision: u64,
    squads: Vec<SquadLifetime>,
}

#[derive(Default)]
enum SelectionDelivery {
    #[default]
    Idle,
    Pending { request: u64, selection: RemoteSelection, retry: bool },
    Confirmed(RemoteSelection),
    Rejected { selection: RemoteSelection, after_snapshot: u64, retried: bool },
}

struct PeerClient {
    socket: RemoteSocket,
    incoming: Vec<u8>,
    queued: VecDeque<Vec<u8>>,
    written: usize,
    queued_bytes: usize,
    next_request: u64,
    last_response_request: u64,
    connected_at: Instant,
    last_heartbeat_sent: Instant,
    next_heartbeat_nonce: u64,
    heartbeat_pending: Option<(u64, Instant)>,
    last_heartbeat_rtt: Option<f64>,
    /// Only pending INPUT order IDs are timed. A FIFO permits amortized
    /// constant-time reconciliation with host's ordered response sequence.
    pending_order_times: VecDeque<(u64, Instant)>,
    selection_delivery: SelectionDelivery,
    /// Confirmed by the same authenticated input-result request stream.
    /// Never restored when the TCP connection or host identity changes.
    briefing_pending: Option<(u64,u64,u32,u64)>,
    fleet_practice_pending: Option<(u64, PlutoFleetPractice)>,
    briefing_approved: Option<(u64,u64,u32)>,
    /// A denied cue is not resent every display frame. A new World or
    /// source cue can still request its own acknowledgment.
    briefing_rejected: Option<(u64,u64,u32)>,
    /// Transport-only two-commander lobby admission for this exact World.
    /// Never carry a ready vote across reconnect or episode turnover.
    lobby_ready_pending: Option<(u64,u64,u64)>,
    lobby_ready_approved: Option<(u64,u64)>,
    lobby_ready_rejected: Option<(u64,u64)>,
    /// Exact request ID for one pending server-adjudicated opponent absence.
    /// Never persist or replay a client-side claimed winner.
    forfeit_pending: Option<u64>,
    /// This commander's own time-control vote, not the shared pause state.
    /// It is cleared on reconnect and World turnover.
    pause_owned: bool,
    /// Authenticated welcome grants time control to commanders in normal
    /// matches or view-only seats in a genuine AI-only Fish Tank.
    time_control_authorized: bool,
    pause_pending: Option<(u64,bool)>,
    step_pending: Option<u64>,
    speed_pending: Option<u64>,
    /// At most one outstanding UI-only inspection on this authenticated
    /// socket. The full fleet never enters the projected world snapshot.
    inspection_pending: Option<(u64,u64,i64,u64)>,
    inspection_result: Option<ShipInspectionResult>,
    pause_episode: Option<(u64,u64)>,
    authenticated: bool,
    connected: bool,
    /// The host proves this authority class in its signed-in welcome,
    /// while separate observer credentials are never promoted to command
    /// seats by locally selecting ships or changing a UI setting.
    spectator: bool,
    /// UI-only control gate, computed from the authoritative story cue
    /// and terminal result; no independent battle simulation.
    input_suppressed: bool,
    side: i32,
    host_session_id: Option<String>,
    expected_host_session_id: Option<String>,
    state: Option<Value>,
    visual: RemoteVisual,
    notice: String,
    held_fire_begin_request: Option<u64>,
    held_fire_rejected: bool,
    campaign_receipt: Option<String>,
    // Immutable per-FleetShip awards and retirements from the side-owned,
    // durably committed campaign receipt; never a client-side career ledger.
    campaign_reward_details: Vec<String>,
    battle_result_receipt: Option<String>,
    fish_tank_result: Option<((u64, u64), FishTankScoreboard)>,
    battle_loss_breakdown: Vec<String>,
    metrics: WireCounts,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, message)
}

fn link_disconnected(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::ConnectionReset |
        ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe |
        ErrorKind::NotConnected | ErrorKind::UnexpectedEof)
}

impl PeerClient {
    fn connect(address: &str, token: &str, side: i32,
        resume_session_id: Option<&str>, spectator: bool,
        tls_config: Option<Arc<ClientConfig>>,
    ) -> Result<Self, Box<dyn Error>> {
        // TLS trust is pinned once by connect_remote before opening the
        // first socket. Every reconnect reuses that exact verified root
        // store rather than silently trusting a changed certificate file.
        let tls_endpoint = address.strip_prefix("tls://");
        if tls_endpoint.is_some() != tls_config.is_some() {
            return Err(invalid("native TLS endpoint and verified CA configuration disagree").into());
        }
        let endpoint = tls_endpoint.unwrap_or(address);
        let mut connection = None;
        for candidate in endpoint.to_socket_addrs()? {
            match TcpStream::connect_timeout(&candidate, Duration::from_secs(5)) {
                Ok(socket) => { connection = Some(socket); break; }
                Err(_) => continue,
            }
        }
        let tcp = connection.ok_or_else(|| invalid("native multiplayer server unreachable"))?;
        tcp.set_nodelay(true)?;
        let mut socket = if tls_endpoint.is_some() {
            let authority = endpoint.rsplit_once(':')
                .map(|(host, _)| host.trim_start_matches('[').trim_end_matches(']'))
                .filter(|hostname| !hostname.is_empty())
                .ok_or_else(|| invalid("TLS endpoint must include a valid host:port"))?;
            // TLS authentication completes in the existing network worker,
            // never on the minifb rendering thread. Use bounded socket
            // timeouts for a stalled or malicious TLS server.
            tcp.set_read_timeout(Some(Duration::from_secs(5)))?;
            tcp.set_write_timeout(Some(Duration::from_secs(5)))?;
            let mut secured = RemoteSocket::client(
                tcp, tls_config.expect("TLS endpoint requires verified trust"), authority,
            )?;
            secured.handshake_blocking()?;
            secured
        } else {
            RemoteSocket::plain(tcp)
        };
        let mut hello = serde_json::to_vec(&json!({
            "kind": "hello", "token": token,
            "resume_session_id": resume_session_id, "spectator": spectator,
        }))?;
        hello.push(b'\n');
        socket.write_all(&hello)?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket, incoming: Vec::new(), queued: VecDeque::new(),
            written: 0, queued_bytes: 0, next_request: 1,
            last_response_request: 0,
            connected_at: Instant::now(),
            last_heartbeat_sent: Instant::now(),
            next_heartbeat_nonce: 0, heartbeat_pending: None,
            last_heartbeat_rtt: None,
            pending_order_times: VecDeque::new(),
            selection_delivery: SelectionDelivery::Idle,
            briefing_pending: None, briefing_approved: None, fleet_practice_pending: None,
            briefing_rejected: None,
            lobby_ready_pending: None, lobby_ready_approved: None,
            lobby_ready_rejected: None,
            forfeit_pending: None,
            pause_owned: false, time_control_authorized: false,
            pause_pending: None, step_pending: None,
            speed_pending: None, inspection_pending: None,
            inspection_result: None, pause_episode: None,
            authenticated: false, connected: true,
            input_suppressed: spectator, spectator, side,
            host_session_id: None,
            expected_host_session_id: resume_session_id.map(str::to_owned),
            state: None, visual: RemoteVisual::default(),
            notice: "Authenticating with native host".to_owned(),
            held_fire_begin_request: None, held_fire_rejected: false,
            campaign_receipt: None, campaign_reward_details: Vec::new(),
            battle_result_receipt: None, fish_tank_result: None,
            battle_loss_breakdown: Vec::new(),
            metrics: WireCounts::default(),
        })
    }

    fn poll(&mut self, targeting: &mut RemoteTargetPicker) -> Result<(), Box<dyn Error>> {
        let mut buffer = [0_u8; 32768];
        let mut read = 0_usize;
        while read < READ_BUDGET && self.connected {
            let limit = buffer.len().min(READ_BUDGET - read);
            match self.socket.read(&mut buffer[..limit]) {
                Ok(0) => {
                    self.connected = false;
                    self.notice = self.battle_result_receipt.clone()
                        .unwrap_or_else(|| "Host disconnected".into());
                    break;
                }
                Ok(n) => {
                    read += n;
                    self.metrics.bytes_received += n as u64;
                    if self.incoming.len() + n > MAX_INCOMING {
                        return Err(invalid("remote world snapshot exceeds client memory limit").into());
                    }
                    self.incoming.extend_from_slice(&buffer[..n]);
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if link_disconnected(&error) => {
                    self.connected = false;
                    self.notice = self.battle_result_receipt.clone()
                        .unwrap_or_else(|| "Host disconnected".into());
                    break;
                },
                Err(error) => return Err(error.into()),
            }
        }
        // Coalescing is already performed by the authoritative host. Process
        // only complete JSON lines; never render or apply half a message.
        let mut start = 0;
        let mut accepted_state_this_poll = false;
        let mut retained_combat_cues = 0;
        for index in 0..self.incoming.len() {
            if self.incoming[index] != b'\n' { continue; }
            let mut message: Value = serde_json::from_slice(&self.incoming[start..index])?;
            let message_bytes=index-start;
            start = index + 1;
            if message["kind"] == "world_state_lz4" {
                if !self.authenticated {
                    return Err(invalid("unauthenticated native host sent compressed world state").into());
                }
                let started = Instant::now();
                let (decoded, original_bytes) =
                    crate::remote_state_codec::decompress_world_state(&message)?;
                self.metrics.decompress_wall_seconds += started.elapsed().as_secs_f64();
                self.metrics.compressed_snapshots += 1;
                self.metrics.compressed_snapshot_wire_bytes += message_bytes as u64;
                self.metrics.compressed_snapshot_uncompressed_bytes += original_bytes as u64;
                message = decoded;
            }
            match message["kind"].as_str() {
                Some("welcome") => {
                    if self.authenticated {
                        return Err(invalid("native multiplayer socket reauthenticated after its session was established").into());
                    }
                    if message["protocol"].as_u64() != Some(1) ||
                        message["side"].as_i64() != Some(i64::from(self.side)) ||
                        message["spectator"].as_bool() != Some(self.spectator) {
                        return Err(invalid("native host authenticated the wrong player side or protocol").into());
                    }
                    let host_id = message["host_session_id"].as_str()
                        .filter(|id| id.len() == 32 && id.bytes().all(|byte|
                            byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
                        .ok_or_else(|| invalid("native host omitted its stable session identity"))?;
                    if self.expected_host_session_id.as_deref()
                        .is_some_and(|original| original != host_id)
                    {
                        // This is a fresh authoritative process, NOT a
                        // resumed game. Leave all old command and physical
                        // ownership behind rather than accept a substituted
                        // battle under the same side token.
                        self.connected = false;
                        self.notice = "Host restarted: original battle cannot be resumed".into();
                        let _ = self.socket.shutdown(std::net::Shutdown::Both);
                        break;
                    }
                    self.host_session_id = Some(host_id.to_owned());
                    self.time_control_authorized = message["hosted_time_control"]
                        .as_bool().unwrap_or(!self.spectator);
                    self.authenticated = true;
                    self.notice = if self.spectator {
                        format!("Watching side {} (read only, source fog)", self.side)
                    } else if message["recovered_host"] == true {
                        format!("Recovered original battle as player side {}. Unacknowledged commands were not resent.", self.side)
                    } else {
                        format!("Connected as player side {}", self.side)
                    };
                    // The initial Hello is intentionally unchanged so new
                    // clients still join older protocol-1 dedicated hosts.
                    // Only a server that advertised the codec receives an
                    // opt-in, and only after authenticating the chosen side.
                    if message["state_codecs"].as_array().is_some_and(|codecs|
                        codecs.iter().any(|codec| codec.as_str() == Some("lz4"))
                    ) {
                        self.enqueue_transport(json!({
                            "kind": "state_compression", "codec": "lz4",
                        }))?;
                    }
                }
                Some("pong") => {
                    if !self.authenticated ||
                        message["nonce"].as_u64() !=
                            self.heartbeat_pending.map(|(nonce,_)|nonce)
                    {
                        return Err(invalid("unexpected native host heartbeat").into());
                    }
                    let (_, sent_at) = self.heartbeat_pending.take()
                        .expect("authenticated pong has matched outstanding nonce");
                    let rtt = sent_at.elapsed().as_secs_f64();
                    self.metrics.heartbeat_rtt_samples += 1;
                    self.metrics.heartbeat_rtt_sum_seconds += rtt;
                    self.metrics.heartbeat_rtt_max_seconds =
                        self.metrics.heartbeat_rtt_max_seconds.max(rtt);
                    if let Some(previous) = self.last_heartbeat_rtt {
                        self.metrics.heartbeat_rtt_jitter_samples += 1;
                        self.metrics.heartbeat_rtt_jitter_sum_seconds += (rtt - previous).abs();
                    }
                    self.last_heartbeat_rtt = Some(rtt);
                    self.metrics.heartbeat_pongs_received+=1;
                }
                Some("world_state") => {
                    if !self.authenticated || message["protocol"].as_u64() != Some(1) ||
                        message["viewer_side"].as_i64() != Some(i64::from(self.side)) {
                        return Err(invalid("native host snapshot has the wrong player side").into());
                    }
                    // World and episode identity are mandatory on the
                    // authoritative wire. Missing values must not silently
                    // reset UI state or release an active result gate.
                    let world_id = message["world_id"].as_u64()
                        .ok_or_else(|| invalid("native host snapshot has no world ID"))?;
                    let revision = message["episode_revision"].as_u64()
                        .ok_or_else(|| invalid("native host snapshot has no episode revision"))?;
                    let tick = message["tick"].as_u64()
                        .ok_or_else(|| invalid("native host snapshot has no tick"))?;
                    if !message["fixed_step_seconds"].as_f64()
                        .is_some_and(|dt| dt.is_finite() && dt > 0.0) {
                        return Err(invalid("native host snapshot has an invalid fixed step").into());
                    }
                    if let Some(previous) = &self.state {
                        if previous["world_id"].as_u64() == Some(world_id) {
                            let old_revision = previous["episode_revision"].as_u64()
                                .expect("accepted snapshots have an episode revision");
                            if revision < old_revision ||
                                (revision == old_revision &&
                                    tick < previous["tick"].as_u64()
                                        .expect("accepted snapshots have a tick")) {
                                return Err(invalid("out-of-order authoritative world snapshot").into());
                            }
                        }
                    }
                    // A completed battle's reliable receipt must not keep
                    // suppressing orders when the host publishes a new
                    // authoritative world or advances its episode revision.
                    // Do this at the same accepted snapshot boundary used
                    // by interpolation and squad-selection ownership.
                    let new_episode = self.state.as_ref().is_some_and(|previous|
                        previous["world_id"] != message["world_id"] ||
                        previous["episode_revision"] != message["episode_revision"]);
                    if self.pause_episode != Some((world_id,revision)) {
                        self.lobby_ready_pending = None;
                        self.lobby_ready_approved = None;
                        self.lobby_ready_rejected = None;
                        self.forfeit_pending = None;
                        self.pause_owned = false;
                        self.pause_pending = None;
                        self.step_pending = None;
                        self.pause_episode = Some((world_id,revision));
                    }
                    if new_episode {
                        retained_combat_cues = 0;
                        self.inspection_result = None;
                        let newer_receipt = self.fish_tank_result.as_ref().is_some_and(
                            |((receipt_world, receipt_revision), _)| *receipt_world == world_id &&
                                *receipt_revision >= revision,
                        );
                        if !newer_receipt {
                            self.battle_result_receipt = None;
                            self.fish_tank_result = None;
                        }
                        self.battle_loss_breakdown.clear();
                        self.campaign_receipt = None;
                        self.campaign_reward_details.clear();
                        if !newer_receipt {
                            self.notice = FishTankScoreboard::from_wire(&message["fish_tank_series"])
                                .map_or_else(|| "New battle started".into(), |score|
                                    format!("Fish Tank battle {} of {}", score.episode, score.total));
                        }
                    }
                    if self.visual.snapshot(self.state.as_ref(), &message) {
                        self.metrics.snapshot_pairs_interpolated += 1;
                    }
                    self.metrics.world_snapshot_bytes+=message_bytes as u64;
                    self.metrics.world_snapshot_max_bytes=self.metrics.world_snapshot_max_bytes.max(message_bytes);
                    if new_episode || self.fleet_practice_pending.is_some_and(|(_, expected)|
                        wire_fleet_practice(&message).is_none_or(|phase| phase == expected))
                    {
                        self.fleet_practice_pending = None;
                    }
                    // Several complete snapshots can arrive between renders.
                    // Keep the latest physical view and carry forward the
                    // earlier, still-unpresented cues for the same episode.
                    if accepted_state_this_poll && !new_episode {
                        if let Some(Value::Array(mut cues)) = self.state.as_mut()
                            .and_then(|prior| prior.get_mut("audio_events")).map(Value::take)
                        {
                            let earlier = cues.len();
                            if let Value::Array(later) = message["audio_events"].take() {
                                cues.extend(later);
                            }
                            let dropped = cues.len().saturating_sub(MAX_COMBAT_CUES_PER_RENDER);
                            cues.drain(..dropped);
                            retained_combat_cues = earlier.saturating_sub(dropped) as u64;
                            self.metrics.coalesced_combat_cues_dropped += dropped as u64;
                            message["audio_events"] = Value::Array(cues);
                        }
                    }
                    self.state = Some(message);
                    accepted_state_this_poll = true;
                    self.metrics.snapshots += 1;
                }
                Some("held_fire_released") => {
                    if message["reason"] != "no_live_weapons" {
                        return Err(invalid("unknown authoritative held-fire release reason").into());
                    }
                    self.held_fire_begin_request = None;
                    self.held_fire_rejected = true;
                    self.notice = "Manual fire ended: no surviving held weapons".into();
                }
                Some("campaign_receipt") => {
                    if !self.authenticated ||
                        message["campaign_outcome"]["player_side"].as_i64() !=
                            Some(i64::from(self.side)) {
                        return Err(invalid("campaign receipt belongs to another player").into());
                    }
                    let outcome = &message["campaign_outcome"];
                    let mission = outcome["mission_id"].as_str()
                        .filter(|mission| !mission.is_empty())
                        .ok_or_else(|| invalid("invalid campaign receipt mission"))?;
                    let success = outcome["mission_success"].as_bool()
                        .unwrap_or_else(|| outcome["winner_side"] == outcome["player_side"]);
                    let awarded_ships = outcome["awarded_ships"].as_array().map_or(0, Vec::len);
                    let awarded_squads = outcome["awarded_squads"].as_array().map_or(0, Vec::len);
                    let banked = message["banked_minerals"].as_u64()
                        .map(|amount| format!("; {amount} minerals banked"))
                        .unwrap_or_default();
                    let evacuated = outcome["evacuated_personnel"].as_u64()
                        .map(|count| format!("; {count}/60 evacuated"))
                        .unwrap_or_default();
                    let score = message["campaign_score_delta"].as_i64()
                        .map(|delta| format!("; score {delta:+}"))
                        .unwrap_or_default();
                    let salvage = outcome["defeat_salvage_ships"].as_array()
                        .filter(|ships| !ships.is_empty())
                        .map(|ships|format!("; {} Bee reserve hulls salvaged",ships.len()))
                        .unwrap_or_default();
                    let receipt = format!(
                        "Campaign saved: {mission} ({}{score}); {awarded_ships} ships, {awarded_squads} squads awarded{salvage}{evacuated}{banked}",
                        if success { "victory" } else { "defeat" },
                    );
                    let details=&mut self.campaign_reward_details;
                    details.clear();
                    details.push(format!(
                        "{} — {}",mission,if success {"Mission succeeded"}
                        else {"Mission failed"},
                    ));
                    if let Some(delta)=message["campaign_score_delta"].as_i64() {
                        details.push(format!("Committed score change: {delta:+}"));
                    }
                    if let Some(minerals)=message["banked_minerals"].as_u64() {
                        details.push(format!("Minerals banked: {minerals}"));
                    }
                    if let Some(people)=outcome["evacuated_personnel"].as_u64() {
                        details.push(format!("Personnel evacuated: {people}"));
                    }
                    if let Some(ships)=outcome["awarded_ships"].as_array() {
                        details.push(format!("FleetShips awarded: {}",ships.len()));
                        let catalog=source_ship_catalog();
                        for ship in ships {
                            let kind=ship["ship_type"].as_u64()
                                .and_then(|value|u8::try_from(value).ok());
                            let name=kind.and_then(|kind|catalog.by_type(kind))
                                .map_or("Unknown class",|asset|asset.name.as_str());
                            let id=ship["fleet_ship_id"].as_i64().unwrap_or(0);
                            let squad=ship["saved_squad_id"].as_i64().unwrap_or(0);
                            details.push(format!("  FleetShip #{id}: {name}  Squad #{squad}"));
                        }
                    }
                    // Neptune I's defeat conversion is a committed
                    // original source reward to the Bee reserves, not an
                    // ordinary player-purchased or spawned FleetShip. It
                    // must remain visible even on a lost mission so the
                    // human player knows exactly what was saved.
                    if let Some(ships)=outcome["defeat_salvage_ships"].as_array() {
                        if !ships.is_empty() {
                            details.push(format!(
                                "Bee reserve salvage from mined TSV: {} hulls", ships.len()
                            ));
                            let catalog=source_ship_catalog();
                            let mut by_type=std::collections::BTreeMap::<u8,usize>::new();
                            for ship in ships {
                                if let Some(kind)=ship["ship_type"].as_u64()
                                    .and_then(|kind|u8::try_from(kind).ok())
                                {
                                    *by_type.entry(kind).or_default() += 1;
                                }
                            }
                            for (kind,count) in by_type {
                                let name=catalog.by_type(kind)
                                    .map_or("Unknown class",|asset|asset.name.as_str());
                                details.push(format!("  {count} x {name} (unassigned reserve)"));
                            }
                        }
                    }
                    if let Some(squads)=outcome["awarded_squads"].as_array() {
                        details.push(format!("SavedSquads awarded: {}",squads.len()));
                        for squad in squads {
                            let id=squad["saved_squad_id"].as_i64().unwrap_or(0);
                            let template=squad["template_saved_squad_id"].as_i64().unwrap_or(0);
                            details.push(format!("  Squad #{id}  Template #{template}"));
                        }
                    }
                    if let Some(retired)=outcome["retired_fleet_ids"].as_array() {
                        if !retired.is_empty() {
                            details.push(format!("Permanently retired: {} FleetShips",retired.len()));
                            for ids in retired.chunks(8) {
                                let labels=ids.iter().filter_map(Value::as_i64)
                                    .map(|id|format!("#{id}")).collect::<Vec<_>>();
                                details.push(format!("  {}",labels.join("  ")));
                            }
                        }
                    }
                    self.campaign_receipt = Some(receipt.clone());
                    self.notice = receipt;
                    self.metrics.campaign_receipts += 1;
                }
                Some("battle_interrupted") => {
                    if !self.authenticated || message["protocol"].as_u64() != Some(1) ||
                        message["viewer_side"].as_i64() != Some(i64::from(self.side)) ||
                        message["reason"] != "Host ended before an authoritative battle result"
                    {
                        return Err(invalid("invalid authoritative battle interruption notice").into());
                    }
                    let notice = "Battle interrupted: no completed result".to_owned();
                    self.battle_result_receipt = Some(notice.clone());
                    self.notice = notice;
                    self.metrics.interrupted_battle_notices += 1;
                }
                Some("battle_result") => {
                    if !self.authenticated || message["protocol"].as_u64() != Some(1) ||
                        message["viewer_side"].as_i64() != Some(i64::from(self.side)) ||
                        message["world_id"].as_u64().is_none() ||
                        message["episode_revision"].as_u64().is_none() ||
                        !message.get("winner_side").is_some_and(|winner|
                            winner.is_null()||winner.as_i64().is_some())
                    {
                        return Err(invalid("native battle result belongs to another session or side").into());
                    }
                    // Terminal receipts are reliable but belong to exactly
                    // one World episode. Never apply a late result for a
                    // previous battle to the current input and HUD gates.
                    let world = message["world_id"].as_u64().expect("validated world");
                    let revision = message["episode_revision"].as_u64().expect("validated revision");
                    let fish_tank_score = FishTankScoreboard::from_wire(&message["fish_tank_series"])
                        .filter(|score| self.spectator && score.finished == score.episode &&
                            revision.checked_add(1) == Some(score.episode));
                    if self.state.as_ref().is_some_and(|state| {
                        state["world_id"] != message["world_id"] ||
                            (state["episode_revision"] != message["episode_revision"] &&
                                !(fish_tank_score.is_some() &&
                                  state["episode_revision"].as_u64().is_some_and(|prior| prior < revision)))
                    }) {
                        return Err(invalid("battle result does not match current world episode").into());
                    }
                    self.fish_tank_result = fish_tank_score.map(|score| ((world, revision), score));
                    let label = message["label"].as_str()
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| invalid("missing authoritative battle result label"))?;
                    let reason = message["reason"].as_str()
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| invalid("missing authoritative battle result reason"))?;
                    // Winnerless timeouts/draws are still real completed
                    // native battles; the source terminal receipt does not
                    // manufacture a winner merely to satisfy the client.
                    // The server attaches score only for its authenticated
                    // owner. No display-side guess about the opposing side.
                    let score = message["player_score"].as_i64().map(|value| {
                        let counts = &message["player_match_counts"];
                        if let (Some(lost), Some(returned), Some(kills)) = (
                            counts["ships_lost"].as_u64(),
                            counts["ships_returned"].as_u64(),
                            counts["ships_destroyed_by_player"].as_u64(),
                        ) {
                            format!(" | Score {value:+}  Lost {lost} Returned {returned} Kills {kills}")
                        } else {
                            format!(" | Score {value:+}")
                        }
                    }).unwrap_or_default();
                    let mined = message["player_match_counts"]["player_minerals_mined"]
                        .as_u64().filter(|&amount| amount != 0)
                        .map_or(String::new(), |amount| format!("  Mined {amount} TSV"));
                    // Present the original GameState per-type casualty ledger
                    // only after the authoritative result, never inferred
                    // from the client's incomplete, fog-filtered ship list.
                    self.battle_loss_breakdown.clear();
                    if let Some(losses) = message["player_match_counts"]["ships_lost_by_type"].as_array() {
                        let catalog = bees_sim::ship_assets::ShipAssetCatalog::embedded().ok();
                        let entries: Vec<String> = losses.iter().enumerate()
                            .filter_map(|(kind, count)| {
                                let amount = count.as_u64().filter(|&amount| amount > 0)?;
                                let name = catalog.as_ref()
                                    .and_then(|catalog| catalog.by_type(u8::try_from(kind).ok()?))
                                    .map_or_else(|| format!("Type {kind}"), |ship| ship.name.clone());
                                Some(format!("{name} {amount}"))
                            }).collect();
                        for chunk in entries.chunks(5) {
                            self.battle_loss_breakdown.push(format!("Losses: {}", chunk.join("  |  ")));
                        }
                    }
                    let text = format!("{label}{score}{mined}: {reason}");
                    self.battle_result_receipt = Some(text.clone());
                    self.notice = text;
                    self.metrics.battle_result_receipts += 1;
                }
                Some("briefing_result") => {
                    if !self.authenticated {
                        return Err(invalid("unauthenticated campaign briefing receipt").into());
                    }
                    let request=message["request_id"].as_u64()
                        .ok_or_else(||invalid("campaign briefing receipt has no request ID"))?;
                    let processed=message["processed"].as_bool()
                        .ok_or_else(||invalid("campaign briefing receipt has no result"))?;
                    let feedback=message["feedback"].as_str()
                        .filter(|text|!text.is_empty())
                        .ok_or_else(||invalid("campaign briefing receipt has no feedback"))?;
                    let Some((world,revision,sequence,id))=self.briefing_pending
                    else {return Err(invalid("unsolicited campaign briefing receipt").into())};
                    if request!=id {
                        return Err(invalid("campaign briefing receipt does not match its request").into());
                    }
                    self.briefing_pending=None;
                    if processed {
                        self.briefing_approved=Some((world,revision,sequence));
                        self.briefing_rejected=None;
                    } else {
                        // A rejection is authoritative for this exact cue.
                        // Retrying the same stale request every rendered frame
                        // cannot release the Level and only floods its socket.
                        self.briefing_rejected=Some((world,revision,sequence));
                        self.metrics.briefing_rejections+=1;
                    }
                    self.metrics.briefing_receipts+=1;
                    self.notice=format!("Story {request}: {feedback}");
                }
                Some("lobby_ready_result") => {
                    if !self.authenticated || self.spectator {
                        return Err(invalid("unauthorized native lobby receipt").into());
                    }
                    let id=message["request_id"].as_u64()
                        .ok_or_else(||invalid("native lobby receipt lacks request ID"))?;
                    let processed=message["processed"].as_bool()
                        .ok_or_else(||invalid("native lobby receipt lacks result"))?;
                    let feedback=message["feedback"].as_str()
                        .filter(|value|!value.is_empty())
                        .ok_or_else(||invalid("native lobby receipt lacks feedback"))?;
                    let Some((world,revision,pending_id))=self.lobby_ready_pending
                    else { return Err(invalid("unsolicited native lobby receipt").into()) };
                    if id!=pending_id {
                        return Err(invalid("native lobby receipt mismatches request").into());
                    }
                    self.lobby_ready_pending=None;
                    if self.pause_episode==Some((world,revision)) {
                        if processed {
                            self.lobby_ready_approved=Some((world,revision));
                            self.lobby_ready_rejected=None;
                        } else {
                            self.lobby_ready_rejected=Some((world,revision));
                            self.metrics.lobby_ready_rejections+=1;
                        }
                    }
                    self.metrics.lobby_ready_receipts+=1;
                    self.notice=format!("Lobby: {feedback}");
                }
                Some("pause_result") => {
                    if !self.authenticated || !self.time_control_authorized {
                        return Err(invalid("unauthorized host pause receipt").into());
                    }
                    let request = message["request_id"].as_u64()
                        .ok_or_else(|| invalid("host pause receipt lacks request ID"))?;
                    let processed = message["processed"].as_bool()
                        .ok_or_else(|| invalid("host pause receipt lacks decision"))?;
                    let owned = message["owned"].as_bool()
                        .ok_or_else(|| invalid("host pause receipt lacks vote ownership"))?;
                    let paused = message["paused"].as_bool()
                        .ok_or_else(|| invalid("host pause receipt lacks global state"))?;
                    let Some((pending,_)) = self.pause_pending else {
                        return Err(invalid("unsolicited native pause receipt").into());
                    };
                    if request != pending {
                        return Err(invalid("host pause receipt mismatches request").into());
                    }
                    self.pause_pending = None;
                    if processed { self.pause_owned = owned; }
                    self.notice = if !processed {
                        "Host rejected stale or unauthorized pause".into()
                    } else if paused {
                        "Authoritative battle paused".into()
                    } else {
                        "Authoritative battle resumed".into()
                    };
                }
                Some("step_result") => {
                    if !self.authenticated || !self.time_control_authorized {
                        return Err(invalid("unauthorized fixed-step receipt").into());
                    }
                    let request = message["request_id"].as_u64()
                        .ok_or_else(|| invalid("fixed-step receipt lacks request ID"))?;
                    let processed = message["processed"].as_bool()
                        .ok_or_else(|| invalid("fixed-step receipt lacks admission result"))?;
                    let feedback = message["feedback"].as_str()
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| invalid("fixed-step receipt lacks feedback"))?;
                    if self.step_pending != Some(request) {
                        return Err(invalid("fixed-step receipt does not match request").into());
                    }
                    self.step_pending = None;
                    self.notice = if processed {
                        "Advanced one authoritative physical tick".into()
                    } else { feedback.to_owned() };
                }
                Some("speed_result") => {
                    if !self.authenticated || !self.time_control_authorized {
                        return Err(invalid("unauthorized host speed receipt").into());
                    }
                    let request = message["request_id"].as_u64()
                        .ok_or_else(|| invalid("host speed receipt lacks request ID"))?;
                    let processed = message["processed"].as_bool()
                        .ok_or_else(|| invalid("host speed receipt lacks acceptance"))?;
                    let speed = message["speed"].as_f64()
                        .filter(|scale| scale.is_finite() && *scale > 0.0)
                        .ok_or_else(|| invalid("host speed receipt lacks valid scale"))?;
                    if self.speed_pending != Some(request) {
                        return Err(invalid("host speed receipt mismatches request").into());
                    }
                    self.speed_pending = None;
                    self.metrics.speed_receipts += 1;
                    self.notice = if processed {
                        format!("Authoritative game speed {speed}x")
                    } else {
                        "Host rejected game speed request".into()
                    };
                }
                Some("ship_inspection_result") => {
                    if !self.authenticated || self.spectator {
                        return Err(invalid("untrusted native ship inspection receipt").into());
                    }
                    let id=message["request_id"].as_u64()
                        .ok_or_else(||invalid("inspection receipt lacks request identity"))?;
                    let world=message["world_id"].as_u64()
                        .ok_or_else(||invalid("inspection receipt lacks World"))?;
                    let revision=message["episode_revision"].as_u64()
                        .ok_or_else(||invalid("inspection receipt lacks revision"))?;
                    let ship=message["ship_id"].as_i64()
                        .ok_or_else(||invalid("inspection receipt lacks ship identity"))?;
                    if self.inspection_pending != Some((world,revision,ship,id)) {
                        return Err(invalid("unsolicited or mismatched ship inspection receipt").into());
                    }
                    let processed=message["processed"].as_bool()
                        .ok_or_else(||invalid("inspection receipt lacks authorization decision"))?;
                    let stats=if processed && !message["stats"].is_null() {
                        let value=&message["stats"];
                        if !value.is_object() || [
                            "observed_turret_shots", "enemy_tsv_damage_done",
                            "tsv_damage_received", "striker_bombs_dropped",
                            "fire_barge_explosions", "yellow_jacket_detonations",
                            "barge_charges_started", "scout_beacons_deployed",
                            "queen_minions_spawned",
                        ].iter().any(|name|value[*name].as_u64().is_none()) ||
                            value["special_actions_recorded"].as_bool().is_none() ||
                            (!value["source_kills"].is_null() &&
                                value["source_kills"].as_u64().is_none()) {
                            return Err(invalid("invalid authenticated FleetShip statistics").into());
                        }
                        Some(value.clone())
                    } else { None };
                    let minerals=message["minerals_mined_this_level"].as_i64();
                    let career = if processed && !message["career"].is_null() {
                        let career: crate::fleet_inventory::NativeFleetCareerStats =
                            serde_json::from_value(message["career"].clone())?;
                        if career.ranks.contains(&Some(0)) ||
                            career.battles_won.zip(career.battles_fought)
                                .is_some_and(|(won, fought)| won > fought)
                        {
                            return Err(invalid("invalid authenticated FleetShip career").into());
                        }
                        Some(career)
                    } else { None };
                    let in_combat=if processed {
                        if !message["in_combat"].is_null() &&
                            message["in_combat"].as_bool().is_none()
                        {
                            return Err(invalid("invalid authenticated combat activity").into());
                        }
                        message["in_combat"].as_bool()
                    } else { None };
                    let sample_tick=if processed {
                        message["tick"].as_u64().ok_or_else(||
                            invalid("authenticated ship inspection lacks a simulation tick"))?
                    } else { 0 };
                    self.inspection_pending=None;
                    self.inspection_result = Some(ShipInspectionResult {
                        target: (world, revision, ship), stats, career, minerals, sample_tick, in_combat,
                    });
                    self.metrics.inspection_receipts+=1;
                }
                Some("input_result") => {
                    if !self.authenticated {
                        return Err(invalid("native host acknowledged an unauthenticated order").into());
                    }
                    let request=message["request_id"].as_u64()
                        .ok_or_else(||invalid("native host acknowledgment has no request ID"))?;
                    let processed=message["processed"].as_bool()
                        .ok_or_else(||invalid("native host acknowledgment has no result"))?;
                    let feedback=message["feedback"].as_str()
                        .filter(|text|!text.is_empty())
                        .ok_or_else(||invalid("native host acknowledgment has no feedback"))?;
                    // Replies for this one TCP peer are serialized at
                    // authoritative input-tick boundaries. They must not
                    // acknowledge a future or already settled request.
                    if request<=self.last_response_request ||
                        request>=self.next_request {
                        return Err(invalid("out-of-order native host command acknowledgment").into());
                    }
                    self.last_response_request=request;
                    // Never retain input timings indefinitely if a network
                    // response was skipped or an old pending entry expired.
                    while self.pending_order_times.front()
                        .is_some_and(|(id,_)| *id < request)
                    {
                        self.pending_order_times.pop_front();
                        self.metrics.order_latency_samples_lost+=1;
                    }
                    if self.pending_order_times.front()
                        .is_some_and(|(id,_)| *id == request)
                    {
                        if let Some((_,submitted))=self.pending_order_times.pop_front() {
                            let elapsed=submitted.elapsed().as_secs_f64();
                            self.metrics.order_ack_latency_samples+=1;
                            self.metrics.order_ack_latency_sum_seconds+=elapsed;
                            self.metrics.order_ack_latency_max_seconds=
                                self.metrics.order_ack_latency_max_seconds.max(elapsed);
                        }
                    }
                    self.metrics.acknowledgments+=1;
                    self.finish_selection(request, processed);
                    if targeting.finish(request, processed) {
                        self.metrics.target_picker_orders_accepted += u64::from(processed);
                        self.metrics.target_picker_orders_rejected += u64::from(!processed);
                    }
                    if !processed && self.fleet_practice_pending.is_some_and(|(id, _)| id == request) {
                        self.fleet_practice_pending = None;
                    }
                    if self.forfeit_pending == Some(request) {
                        self.forfeit_pending = None;
                        self.metrics.forfeit_claim_receipts += 1;
                        if !processed { self.metrics.forfeit_claim_rejections += 1; }
                    }
                    if processed {self.metrics.orders_accepted+=1;}
                    else {self.metrics.orders_rejected+=1;}
                    if self.held_fire_begin_request == Some(request) {
                        self.held_fire_begin_request = None;
                        // A rejected Begin must not cause 30 new attempts
                        // per second while the player holds J. Require one
                        // release before requesting a different gesture.
                        if !processed ||
                            feedback == "No selected weapons accepted held fire" {
                            self.held_fire_rejected = true;
                        }
                    }
                    self.notice=format!("Order {request}: {feedback}");
                }
                _ => return Err(invalid("unexpected native multiplayer protocol message").into()),
            }
        }
        self.metrics.coalesced_combat_cues_retained += retained_combat_cues;
        if start > 0 { self.incoming.drain(..start); }
        // A rejected host session must not send previously queued player
        // commands to a different battle, or overwrite the reconnect
        // identity warning with a generic broken-pipe status.
        if !self.connected { return Ok(()); }
        if let Err(error) = self.flush() {
            if link_disconnected(&error) {
                self.connected = false;
                self.notice = "Host disconnected".into();
            } else { return Err(error.into()); }
        }
        Ok(())
    }

    /// Detect half-open TCP connections without relying on a World snapshot:
    /// during source dialogue or a multiplayer pause the real simulation
    /// clock deliberately does not advance. Heartbeats are transport-only,
    /// bounded, and never acquire gameplay request IDs or player authority.
    fn poll_heartbeat(&mut self) -> Result<(), Box<dyn Error>> {
        if !self.connected { return Ok(()); }
        let now=Instant::now();
        if !self.authenticated {
            if now.duration_since(self.connected_at)>=Duration::from_secs(15) {
                self.connected=false;
                self.metrics.handshake_timeouts+=1;
                self.notice="Native host handshake timed out".into();
                let _=self.socket.shutdown(std::net::Shutdown::Both);
            }
            return Ok(());
        }
        if let Some((_,sent_at))=self.heartbeat_pending {
            if now.duration_since(sent_at)>=Duration::from_secs(30) {
                self.connected=false;
                self.metrics.heartbeat_timeouts+=1;
                self.notice="Native host stopped responding".into();
                let _=self.socket.shutdown(std::net::Shutdown::Both);
            }
            return Ok(());
        }
        if now.duration_since(self.last_heartbeat_sent)<Duration::from_secs(5) {
            return Ok(());
        }
        let nonce=self.next_heartbeat_nonce.checked_add(1)
            .ok_or_else(||invalid("native heartbeat nonce exhausted"))?;
        let mut packet=serde_json::to_vec(&json!({"kind":"ping","nonce":nonce}))?;
        packet.push(b'\n');
        if self.queued_bytes+packet.len()>MAX_OUTGOING {
            // An already congested socket cannot safely accept more data.
            // The next render poll can retry without growing its queue.
            return Ok(());
        }
        self.queued_bytes+=packet.len();
        self.queued.push_back(packet);
        self.next_heartbeat_nonce=nonce;
        self.last_heartbeat_sent=now;
        self.heartbeat_pending=Some((nonce,now));
        self.metrics.heartbeat_pings_sent+=1;
        if let Err(error)=self.flush() {
            if link_disconnected(&error) {
                self.connected=false;
                self.notice="Host disconnected".into();
            } else { return Err(error.into()); }
        }
        Ok(())
    }

    fn send_action(&mut self, action: Value, notice: String) -> Result<(), Box<dyn Error>> {
        if !self.authenticated || !self.connected {
            return Err(invalid("not connected to native host").into());
        }
        if self.spectator {
            return Err(invalid("native spectator seat has no gameplay command authority").into());
        }
        // The local native window withholds player commands while its
        // authored campaign briefing is visible and after a terminal
        // outcome. The LAN window must obey the same presentation rule.
        // End is still allowed to release a live held-fire gesture.
        if self.input_suppressed && action["kind"] != "pluto_fleet_practice" &&
            action["kind"] != "pluto_pushback_combat_ready" &&
            !(action["kind"]=="held_fire" && action["input"]["action"]=="End") &&
            !(action["kind"]=="surrender" &&
                self.state.as_ref().is_some_and(|state|
                    state["waiting_for_player_reconnect"]==true))
        {
            return Err(invalid("orders unavailable during briefing or while the match is held").into());
        }
        let request=self.next_request;
        let submitted=Instant::now();
        self.enqueue_request(json!({"kind":"input","action":action}),notice)?;
        if self.pending_order_times.len()==MAX_PENDING_ORDER_TIMINGS {
            self.pending_order_times.pop_front();
            self.metrics.order_latency_samples_lost+=1;
        }
        self.pending_order_times.push_back((request,submitted));
        self.metrics.pending_order_timings_peak=self.metrics.pending_order_timings_peak
            .max(self.pending_order_times.len());
        self.metrics.orders_sent+=1;
        Ok(())
    }

    /// Presentation-only, per-cue acknowledgment. It never impersonates a
    /// gameplay command, advances a private clock, or changes a roster.
    fn briefing_ready(&mut self, world:u64, revision:u64, sequence:u32)
        -> Result<(),Box<dyn Error>>
    {
        if !self.authenticated || !self.connected || self.spectator {
            return Err(invalid("only an authenticated player can acknowledge a briefing").into());
        }
        let id=self.next_request;
        self.enqueue_request(json!({"kind":"briefing_ready",
            "world_id":world,"episode_revision":revision,
            "sequence":sequence}),"Campaign briefing ready".into())?;
        self.briefing_pending=Some((world,revision,sequence,id));
        self.metrics.briefing_requests_sent+=1;
        Ok(())
    }

    /// Ready the original two-faction dedicated match, without issuing
    /// any gameplay input or modifying the physical world. Reconnects
    /// use fresh peer IDs, so the server deliberately discards old votes.
    fn ready_lobby(&mut self, world:u64, revision:u64)
        -> Result<(), Box<dyn Error>>
    {
        if !self.authenticated || !self.connected || self.spectator ||
            self.lobby_ready_pending.is_some() ||
            self.lobby_ready_approved==Some((world,revision)) ||
            self.lobby_ready_rejected==Some((world,revision)) ||
            !self.state.as_ref().is_some_and(|state|
                state["world_id"].as_u64()==Some(world) &&
                state["episode_revision"].as_u64()==Some(revision) &&
                state["lobby"]["waiting"]==true)
        {
            return Err(invalid("two-player native lobby is unavailable or already ready").into());
        }
        let id=self.next_request;
        self.enqueue_request(json!({
            "kind":"lobby_ready", "world_id":world,
            "episode_revision":revision,
        }), "Ready for the authoritative match; waiting for other side".into())?;
        self.lobby_ready_pending=Some((world,revision,id));
        self.metrics.lobby_ready_requests_sent+=1;
        Ok(())
    }

    /// Ask the original authoritative host to decide whether the missing
    /// opponent has exceeded its grace. No client-provided timeout or side.
    fn request_forfeit(&mut self) -> Result<(), Box<dyn Error>> {
        if !self.authenticated || !self.connected || self.spectator ||
            self.forfeit_pending.is_some() {
            return Err(invalid("forfeit requires an idle authenticated player").into());
        }
        let (world,revision)=self.state.as_ref().and_then(|state| {
            if state["forfeit_claim_available"] != true { return None; }
            Some((state["world_id"].as_u64()?,
                  state["episode_revision"].as_u64()?))
        }).ok_or_else(||invalid("opponent forfeit is not available"))?;
        let request=self.next_request;
        self.enqueue_request(json!({
            "kind":"claim_forfeit", "world_id":world,
            "episode_revision":revision,
        }),"Requesting server adjudication of absent opponent".into())?;
        self.forfeit_pending=Some(request);
        self.metrics.forfeit_claim_requests += 1;
        Ok(())
    }

    /// Time-control is a server-owned vote. Do not conflate it with local
    /// soundtrack mute or an ordinary replayed physical player command.
    fn request_pause(&mut self, world:u64, revision:u64, paused:bool)
        -> Result<(), Box<dyn Error>>
    {
        if !self.authenticated || !self.connected || !self.time_control_authorized ||
            self.pause_pending.is_some() {
            return Err(invalid("pause request requires an idle authenticated player seat").into());
        }
        let id=self.next_request;
        self.enqueue_request(json!({
            "kind":"pause","world_id":world,
            "episode_revision":revision,"paused":paused
        }), if paused { "Requesting battle pause" } else { "Resuming battle" }.into())?;
        self.pause_pending=Some((id,paused));
        Ok(())
    }

    fn request_step(&mut self, world:u64, revision:u64)
        -> Result<(), Box<dyn Error>>
    {
        if !self.authenticated || !self.connected || !self.time_control_authorized ||
            !self.pause_owned || self.pause_pending.is_some() ||
            self.step_pending.is_some() {
            return Err(invalid("single-step requires your active pause and no pending requests").into());
        }
        let id=self.next_request;
        self.enqueue_request(json!({
            "kind":"step","world_id":world,"episode_revision":revision,
        }),"Advancing one physical tick".into())?;
        self.step_pending=Some(id);
        Ok(())
    }

    fn request_cycle_speed(&mut self, world:u64, revision:u64)
        -> Result<(), Box<dyn Error>>
    {
        if !self.authenticated || !self.connected || !self.time_control_authorized ||
            self.speed_pending.is_some() {
            return Err(invalid("game-speed control requires an idle authenticated player seat").into());
        }
        let request=self.next_request;
        self.enqueue_request(json!({
            "kind":"cycle_speed","world_id":world,
            "episode_revision":revision,
        }),"Changing shared battle speed".into())?;
        self.speed_pending=Some(request);
        self.metrics.speed_requests_sent+=1;
        Ok(())
    }

    fn enqueue_request(&mut self, mut frame:Value, notice:String)
        -> Result<(),Box<dyn Error>>
    {
        let next=self.next_request.checked_add(1)
            .ok_or_else(|| invalid("native multiplayer request ID exhausted"))?;
        frame["request_id"]=json!(self.next_request);
        self.enqueue_transport(frame)?;
        self.next_request = next;
        self.notice = notice;
        Ok(())
    }

    /// Bounded transport writes shared by gameplay requests and capability
    /// negotiation. A codec opt-in never consumes an input request ID.
    fn enqueue_transport(&mut self, frame: Value) -> Result<(), Box<dyn Error>> {
        let mut packet = serde_json::to_vec(&frame)?;
        packet.push(b'\n');
        if self.queued_bytes + packet.len() > MAX_OUTGOING {
            return Err(invalid("outgoing native messages exceed pending network budget").into());
        }
        self.queued_bytes += packet.len();
        self.queued.push_back(packet);
        self.flush()?;
        Ok(())
    }

    fn selected_owners(state: &Value, selected: &[i64]) -> Vec<SquadLifetime> {
        if selected.is_empty() { return Vec::new(); }
        // The vector carries the order in which squads were selected,
        // which is distinct from the roster's authored display order.
        let position: HashMap<_, _> = selected.iter().copied().enumerate().rev()
            .map(|(index, id)| (id, index)).collect();
        let mut owners = vec![None; selected.len()];
        for squad in state["squads"].as_array().into_iter().flatten() {
            if squad["owned"] != true || squad["controllable"] != true { continue; }
            let Some(id) = squad["owner"]["squad_id"].as_i64() else { continue };
            if let Some(&index) = position.get(&id) {
                owners[index] = wire_squad_owner(squad);
            }
        }
        owners.into_iter().flatten().collect()
    }

    fn finish_selection(&mut self, request: u64, processed: bool) {
        self.selection_delivery = match std::mem::take(&mut self.selection_delivery) {
            SelectionDelivery::Pending { request: sent, selection, retry } if sent == request => {
                if processed {
                    self.metrics.latest_selection_receipts_accepted += 1;
                    SelectionDelivery::Confirmed(selection)
                } else {
                    self.metrics.latest_selection_receipts_rejected += 1;
                    SelectionDelivery::Rejected {
                        selection, after_snapshot: self.metrics.snapshots, retried: retry,
                    }
                }
            }
            current => current,
        };
    }

    fn publish_selection(&mut self, selected: &[i64]) -> Result<(), Box<dyn Error>> {
        if self.input_suppressed || !self.connected || !self.authenticated {
            return Ok(());
        }
        let Some(state) = self.state.as_ref() else { return Ok(()); };
        let selection = RemoteSelection {
            world_id: state["world_id"].as_u64().ok_or_else(|| invalid("selection has no World"))?,
            episode_revision: state["episode_revision"].as_u64()
                .ok_or_else(|| invalid("selection has no episode revision"))?,
            squads: Self::selected_owners(state, selected),
        };
        let retry = match &self.selection_delivery {
            SelectionDelivery::Idle if selection.squads.is_empty() => {
                self.selection_delivery = SelectionDelivery::Confirmed(selection);
                return Ok(());
            }
            SelectionDelivery::Pending { selection: prior, .. } |
            SelectionDelivery::Confirmed(prior) if *prior == selection => return Ok(()),
            SelectionDelivery::Rejected { selection: prior, after_snapshot, retried }
                if *prior == selection =>
            {
                // A stale authority snapshot can reject a valid gesture.
                // Recheck the live lifetimes against a later projection
                // once before leaving a persistent denial with the player.
                if *retried || self.metrics.snapshots <= *after_snapshot { return Ok(()); }
                true
            }
            _ => false,
        };
        // A new selection can be meaningful to the Level even if the
        // previous receipt has yet to arrive. Only its own receipt can
        // confirm or reject this newer selection.
        let request = self.next_request;
        self.send_action(json!({"kind": "select", "input": &selection}), "Squad selection submitted".into())?;
        self.selection_delivery = SelectionDelivery::Pending { request, selection, retry };
        if retry { self.metrics.selection_retries_sent += 1; }
        Ok(())
    }

    fn order(&mut self, selected: &[i64], kind: &str, fields: Value) -> Result<(), Box<dyn Error>> {
        let state = self.state.as_ref().ok_or_else(||
            invalid("native battle has no snapshot"))?;
        let owners = Self::selected_owners(state, selected);
        if owners.is_empty() {
            return Err(invalid("select a live controllable friendly squad").into());
        }
        let count = owners.len();
        let mut input = json!({
            "world_id": state["world_id"],
            "episode_revision": state["episode_revision"],
            "squads": owners,
        });
        let object = fields.as_object().ok_or_else(|| invalid("invalid native action fields"))?;
        for (key, value) in object { input[key] = value.clone(); }
        self.send_action(json!({"kind": kind, "input": input}),
            format!("Sent {kind} for {count} selected squads"))
    }

    /// Only the Begin packet contains the original squad lifetimes.
    /// The server subsequently owns that gesture until End or disconnect;
    /// Aim never retransmits a new selection into the shared CombatWorld.
    fn held_fire(&mut self, selected: &[i64], event: &str, target: Option<Vec2>)
        -> Result<(), Box<dyn Error>>
    {
        let state = self.state.as_ref().ok_or_else(||
            invalid("native battle has no snapshot"))?;
        let action = match event {
            "Begin" => {
                let owners = Self::selected_owners(state, selected);
                if owners.is_empty() {
                    return Err(invalid("select a controllable squad to begin held fire").into());
                }
                let point = target.ok_or_else(|| invalid("held fire requires a target"))?;
                json!({"Begin": {"squads": owners, "target": {"x": point.x, "y": point.y}}})
            },
            "Aim" => {
                let point = target.ok_or_else(|| invalid("held fire requires a target"))?;
                json!({"Aim": {"target": {"x": point.x, "y": point.y}}})
            },
            "End" => json!("End"),
            _ => return Err(invalid("unknown held-fire gesture").into()),
        };
        let input = json!({
            "world_id": state["world_id"],
            "episode_revision": state["episode_revision"],
            "action": action,
        });
        let begin_request = (event == "Begin").then_some(self.next_request);
        self.send_action(json!({"kind": "held_fire", "input": input}),
            format!("Manual fire: {event}"))?;
        if let Some(request) = begin_request {
            self.held_fire_begin_request = Some(request);
        }
        Ok(())
    }

    fn release_held_fire(&mut self) -> Result<(), Box<dyn Error>> {
        if let Err(error) = self.held_fire(&[], "End", None) {
            // The host's disconnect cleanup is the fallback when a bounded
            // outgoing queue cannot accept the release.
            let _ = self.socket.shutdown(std::net::Shutdown::Both);
            self.connected = false;
            return Err(error);
        }
        self.metrics.held_fire_release_requests += 1;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut budget = 64 * 1024;
        while budget > 0 && self.connected {
            let Some(front) = self.queued.front() else { break };
            let end = (self.written + budget).min(front.len());
            match self.socket.write(&front[self.written..end]) {
                Ok(0) => {
                    // A closed transport is not a successfully submitted
                    // command. Surface failure to the original sender and
                    // let the next frame reset the disconnected seat.
                    self.connected=false;
                    self.notice="Host disconnected".into();
                    return Err(io::Error::new(ErrorKind::BrokenPipe,
                        "native multiplayer host closed during command delivery"));
                }
                Ok(n) => {
                    budget -= n;
                    self.written += n;
                    if self.written == front.len() {
                        self.queued_bytes -= front.len();
                        self.queued.pop_front();
                        self.written = 0;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn position(value: &Value) -> Option<Vec2> {
    let x = value["x"].as_f64()? as f32;
    let y = value["y"].as_f64()? as f32;
    (x.is_finite() && y.is_finite()).then_some(Vec2::new(x, y))
}

/// Optional source camera half-height limits from the host's validated
/// Level export. An older wire frame may omit them; it cannot authorize a
/// different zoom contract than the local native game.
fn camera_zoom_limits(state: &Value) -> Option<(f32, f32)> {
    let pair = state["camera_zoom"].as_array().filter(|values| values.len() == 2)?;
    let min = pair[0].as_f64()? as f32;
    let max = pair[1].as_f64()? as f32;
    (min.is_finite() && max.is_finite() && min > 0.0 && max >= min)
        .then_some((min, max))
}

fn camera_motion(state: &Value) -> Option<NativeCameraMotion> {
    let motion = state.get("camera_motion")?;
    let point = |field: &str| {
        let [x, y] = motion[field].as_array()?.as_slice() else { return None; };
        Some([x.as_f64()? as f32, y.as_f64()? as f32])
    };
    Some(NativeCameraMotion {
        scroll_step: i32::try_from(motion["scroll_step"].as_i64()?).ok()?,
        zoom_step: i32::try_from(motion["zoom_step"].as_i64()?).ok()?,
        initial_half_height: motion["initial_half_height"].as_i64()
            .and_then(|height| i32::try_from(height).ok()),
        initial_center: point("initial_center"),
        mouse_edge_distance: point("mouse_edge_distance"),
        unlocked: motion["unlocked"].as_bool().unwrap_or(false),
    })
}

fn bounds(state: &Value) -> Option<Aabb> {
    let points = state["map_bounds"].as_array()?;
    if points.len() != 2 { return None; }
    let point = |p: &Value| -> Option<Vec2> {
        let coordinates = p.as_array()?;
        if coordinates.len() != 2 { return None; }
        let x = coordinates[0].as_f64()? as f32;
        let y = coordinates[1].as_f64()? as f32;
        (x.is_finite() && y.is_finite()).then_some(Vec2::new(x, y))
    };
    let min = point(&points[0])?;
    let max = point(&points[1])?;
    (min.x < max.x && min.y < max.y).then_some(Aabb {min, max})
}

fn screen(camera: NativeCamera, point: Vec2) -> (i32, i32) {
    let x = FIELD as f32 * 0.5 + (point.x - camera.center.x) * camera.pixels_per_unit;
    let y = HEIGHT as f32 * 0.5 - (point.y - camera.center.y) * camera.pixels_per_unit;
    // Keep hostile or corrupted positional data from causing unbounded draw
    // loops before the actual pixel plotter clips the viewport.
    (x.clamp(-2000.0, 2000.0) as i32, y.clamp(-2000.0, 2000.0) as i32)
}

fn plot(pixels: &mut [u32], x: i32, y: i32, color: u32) {
    if x >= 0 && x < FIELD as i32 && y >= 0 && y < HEIGHT as i32 {
        pixels[y as usize * WIDTH + x as usize] = color;
    }
}
fn line(pixels: &mut [u32], from: (i32,i32), to: (i32,i32), color: u32) {
    let (mut x, mut y) = from;
    let (end_x, end_y) = to;
    let dx = (end_x - x).abs();
    let dy = -(end_y - y).abs();
    let step_x = if x < end_x {1} else {-1};
    let step_y = if y < end_y {1} else {-1};
    let mut error = dx + dy;
    for _ in 0..8002 {
        plot(pixels, x, y, color);
        if x == end_x && y == end_y { break; }
        let doubled = error * 2;
        if doubled >= dy { error += dy; x += step_x; }
        if doubled <= dx { error += dx; y += step_y; }
    }
}
fn circle(pixels: &mut [u32], (x,y): (i32,i32), radius: i32, color: u32) {
    for dy in -radius..=radius {
        for dx in -radius..=radius {
            if dx*dx + dy*dy <= radius*radius { plot(pixels,x+dx,y+dy,color); }
        }
    }
}
fn outline(pixels: &mut [u32], x: i32,y: i32, w: i32,h: i32,color: u32) {
    line(pixels,(x,y),(x+w,y),color);
    line(pixels,(x+w,y),(x+w,y+h),color);
    line(pixels,(x+w,y+h),(x,y+h),color);
    line(pixels,(x,y+h),(x,y),color);
}

fn rgb_from_wire(value: &Value) -> Option<[u8; 3]> {
    let rgb = value.as_array().filter(|rgb| rgb.len() == 3)?;
    Some([
        u8::try_from(rgb[0].as_u64()?).ok()?,
        u8::try_from(rgb[1].as_u64()?).ok()?,
        u8::try_from(rgb[2].as_u64()?).ok()?,
    ])
}

fn wire_battle_marker_color(ship: &Value, human_side: Option<i32>, fallback: u32) -> u32 {
    let side = ship["side"].as_i64().and_then(|side| i32::try_from(side).ok()).unwrap_or(0);
    battle_marker_color(rgb_from_wire(&ship["color_rgb"]), side, human_side, fallback)
}

/// Read a finite coordinate from the host's authoritative snapshot.
fn point_from_wire(value: &Value) -> Option<Vec2> {
    let coordinates = value.as_array()?;
    if coordinates.len() != 2 { return None; }
    let x = coordinates[0].as_f64()? as f32;
    let y = coordinates[1].as_f64()? as f32;
    (x.is_finite() && y.is_finite()).then_some(Vec2::new(x, y))
}

/// The host sends the same bounded primary physics collider used for
/// navigation, weapon collision and map interaction. Parse it once for both
/// rendered outlines and cursor targeting. No remote simulation state.
enum RemotePrimaryHull {
    Circle { center: Vec2, radius: f32 },
    Polygon { vertices: [Vec2; 64], len: usize },
    LargePolygon { vertices: Box<[Vec2]> },
    CompoundPolygon {
        vertices: [Vec2; 64],
        ranges: [(usize, usize); 64],
        path_count: usize,
    },
    LargeCompoundPolygon {
        vertices: Box<[Vec2]>,
        ranges: Box<[(usize, usize)]>,
    },
}

impl RemotePrimaryHull {
    fn bounds_center(&self) -> Vec2 {
        if let Self::Circle { center, .. } = self { return *center; }
        let bounds = self.bounds();
        (bounds.min + bounds.max) * 0.5
    }

    fn bounds(&self) -> Aabb {
        match self {
            Self::Circle { center, radius } => {
                let extent = Vec2::new(*radius, *radius);
                Aabb { min: *center - extent, max: *center + extent }
            }
            Self::Polygon { vertices, len } => {
                let mut min = vertices[0];
                let mut max = min;
                for &point in &vertices[1..*len] {
                    min = Vec2::new(min.x.min(point.x), min.y.min(point.y));
                    max = Vec2::new(max.x.max(point.x), max.y.max(point.y));
                }
                Aabb { min, max }
            }
            Self::LargePolygon { vertices } => {
                let mut points = vertices.iter();
                let mut min = *points.next().expect("nonempty validated polygon");
                let mut max = min;
                for &point in points {
                    min = Vec2::new(min.x.min(point.x), min.y.min(point.y));
                    max = Vec2::new(max.x.max(point.x), max.y.max(point.y));
                }
                Aabb { min, max }
            }
            Self::CompoundPolygon { vertices, ranges, path_count } => {
                let mut min = Vec2::new(f32::INFINITY, f32::INFINITY);
                let mut max = Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
                for &(start, len) in &ranges[..*path_count] {
                    for &point in &vertices[start..start + len] {
                        min = Vec2::new(min.x.min(point.x), min.y.min(point.y));
                        max = Vec2::new(max.x.max(point.x), max.y.max(point.y));
                    }
                }
                Aabb { min, max }
            }
            Self::LargeCompoundPolygon { vertices, .. } => {
                let mut points = vertices.iter();
                let mut min = *points.next().expect("nonempty validated compound polygon");
                let mut max = min;
                for &point in points {
                    min = Vec2::new(min.x.min(point.x), min.y.min(point.y));
                    max = Vec2::new(max.x.max(point.x), max.y.max(point.y));
                }
                Aabb { min, max }
            }
        }
    }

    fn overlaps_cursor(&self, point: Vec2, radius: f32) -> bool {
        match self {
            Self::Circle { center, radius: hull_radius } =>
                circles_overlap(point, radius, *center, *hull_radius),
            Self::Polygon { vertices, len } =>
                circle_overlaps_polygon(point, radius, &vertices[..*len]),
            Self::LargePolygon { vertices } =>
                circle_overlaps_polygon(point, radius, vertices),
            Self::CompoundPolygon { vertices, ranges, path_count } =>
                ranges[..*path_count].iter().any(|&(start, len)|
                    circle_overlaps_polygon(point, radius, &vertices[start..start + len])),
            Self::LargeCompoundPolygon { vertices, ranges } =>
                ranges.iter().any(|&(start, len)|
                    circle_overlaps_polygon(point, radius, &vertices[start..start + len])),
        }
    }

    fn overlaps_box(&self, bounds: Aabb) -> bool {
        let rectangle=[
            bounds.min,Vec2::new(bounds.max.x,bounds.min.y),
            bounds.max,Vec2::new(bounds.min.x,bounds.max.y),
        ];
        match self {
            Self::Circle{center,radius} =>
                circle_overlaps_polygon(*center,*radius,&rectangle),
            Self::Polygon{vertices,len} =>
                polygons_overlap(&vertices[..*len],&rectangle),
            Self::LargePolygon { vertices } =>
                polygons_overlap(vertices, &rectangle),
            Self::CompoundPolygon { vertices, ranges, path_count } =>
                ranges[..*path_count].iter().any(|&(start, len)|
                    polygons_overlap(&vertices[start..start + len], &rectangle)),
            Self::LargeCompoundPolygon { vertices, ranges } =>
                ranges.iter().any(|&(start, len)|
                    polygons_overlap(&vertices[start..start + len], &rectangle)),
        }
    }

    fn draw(&self, pixels: &mut [u32], camera: NativeCamera, color: u32) {
        match self {
            Self::Circle { center, radius } => {
                let diameter = *radius * camera.pixels_per_unit * 2.0;
                let segments = ((diameter * 0.2) as usize).clamp(12, 64);
                let mut previous = screen(camera, *center + Vec2::new(*radius, 0.0));
                for index in 1..=segments {
                    let angle = std::f32::consts::TAU * index as f32 / segments as f32;
                    let next = screen(camera, *center +
                        Vec2::new(angle.cos(), angle.sin()) * *radius);
                    line(pixels, previous, next, color);
                    previous = next;
                }
            }
            Self::Polygon { vertices, len } => {
                for index in 0..*len {
                    line(pixels, screen(camera, vertices[index]),
                        screen(camera, vertices[(index + 1) % *len]), color);
                }
            }
            Self::LargePolygon { vertices } => {
                for index in 0..vertices.len() {
                    line(pixels, screen(camera, vertices[index]),
                        screen(camera, vertices[(index + 1) % vertices.len()]), color);
                }
            }
            Self::CompoundPolygon { vertices, ranges, path_count } => {
                for &(start, len) in &ranges[..*path_count] {
                    for index in 0..len {
                        line(pixels, screen(camera, vertices[start + index]),
                            screen(camera, vertices[start + (index + 1) % len]), color);
                    }
                }
            }
            Self::LargeCompoundPolygon { vertices, ranges } => {
                for &(start, len) in ranges.iter() {
                    for index in 0..len {
                        line(pixels, screen(camera, vertices[start + index]),
                            screen(camera, vertices[start + (index + 1) % len]), color);
                    }
                }
            }
        }
    }

    fn fill_source_obstacle(&self, pixels: &mut [u32], camera: NativeCamera,
        color: u32, alpha: u8)
    {
        match self {
            Self::Polygon { vertices, len } =>
                fill_remote_polygon(pixels, &vertices[..*len], camera, color, alpha),
            Self::LargePolygon { vertices } =>
                fill_remote_polygon(pixels, vertices, camera, color, alpha),
            Self::CompoundPolygon { vertices, ranges, path_count } => {
                for &(start, len) in &ranges[..*path_count] {
                    fill_remote_polygon(pixels, &vertices[start..start + len], camera, color, alpha);
                }
            }
            Self::LargeCompoundPolygon { vertices, ranges } => {
                for &(start, len) in ranges.iter() {
                    fill_remote_polygon(pixels, &vertices[start..start + len], camera, color, alpha);
                }
            }
            Self::Circle { .. } => {}
        }
    }
}

fn fill_remote_polygon(pixels: &mut [u32], vertices: &[Vec2],
    camera: NativeCamera, color: u32, alpha: u8)
{
    if vertices.len() < 3 || vertices.len() > 64 { return; }
    let mut screen_vertices = [Vec2::ZERO; 64];
    for (index, &point) in vertices.iter().enumerate() {
        let (x, y) = screen(camera, point);
        screen_vertices[index] = Vec2::new(x as f32, y as f32);
    }
    let screen_vertices = &screen_vertices[..vertices.len()];
    let min_y = screen_vertices.iter().map(|point| point.y)
        .fold(f32::INFINITY, f32::min).floor().max(0.0) as usize;
    let max_y = screen_vertices.iter().map(|point| point.y)
        .fold(f32::NEG_INFINITY, f32::max).ceil().min(HEIGHT as f32) as usize;
    let mut intersections = [0.0f32; 64];
    for y in min_y..max_y {
        let scan_y = y as f32 + 0.5;
        let mut count = 0;
        let mut previous = *screen_vertices.last().expect("validated polygon");
        for &current in screen_vertices {
            if (previous.y <= scan_y && current.y > scan_y) ||
                (current.y <= scan_y && previous.y > scan_y)
            {
                intersections[count] = previous.x + (scan_y - previous.y) *
                    (current.x - previous.x) / (current.y - previous.y);
                count += 1;
            }
            previous = current;
        }
        intersections[..count].sort_by(f32::total_cmp);
        for pair in intersections[..count].chunks_exact(2) {
            let start = (pair[0] - 0.5).ceil().max(0.0) as usize;
            let end = (pair[1] - 0.5).ceil().min(FIELD as f32) as usize;
            if start < end {
                let row = &mut pixels[y * WIDTH + start..y * WIDTH + end];
                if alpha == u8::MAX {
                    row.fill(color);
                } else {
                    let source = [(color >> 16) & 255, (color >> 8) & 255, color & 255];
                    let foreground = u32::from(alpha);
                    let background = 255 - foreground;
                    for pixel in row {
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

fn remote_box_hull(pose: Pose, offset: Vec2, half: Vec2) -> RemotePrimaryHull {
    let mut vertices = [Vec2::ZERO; 64];
    for (index, corner) in [
        Vec2::new(-half.x, -half.y), Vec2::new(half.x, -half.y),
        Vec2::new(half.x, half.y), Vec2::new(-half.x, half.y),
    ].into_iter().enumerate() {
        vertices[index] = pose.transform_point(offset + corner);
    }
    RemotePrimaryHull::Polygon { vertices, len: 4 }
}

fn remote_collider_hull(collider: &Value, center: Vec2,
    rotation_degrees: f32) -> Option<RemotePrimaryHull>
{
    let pose = Pose { position: center, rotation_degrees };
    match collider["kind"].as_str() {
        Some("circle") => {
            let offset = point_from_wire(&collider["offset"])?;
            let radius = collider["radius"].as_f64().map(|r| r as f32)
                .filter(|r| r.is_finite() && *r >= 0.0)?;
            return Some(RemotePrimaryHull::Circle {
                center: pose.transform_point(offset), radius,
            });
        }
        Some("box") => {
            let offset = point_from_wire(&collider["offset"])?;
            let half = point_from_wire(&collider["half_extents"])?;
            if half.x < 0.0 || half.y < 0.0 { return None; }
            return Some(remote_box_hull(pose, offset, half));
        }
        Some("polygon") => {
            let points = collider["vertices"].as_array()
                .filter(|vertices| (3..=8192).contains(&vertices.len()))?;
            if points.len() <= 64 {
                let mut vertices = [Vec2::ZERO; 64];
                for (index, source) in points.iter().enumerate() {
                    vertices[index] = pose.transform_point(point_from_wire(source)?);
                }
                return Some(RemotePrimaryHull::Polygon {
                    vertices, len: points.len(),
                });
            }
            let vertices = points.iter().map(|source|
                point_from_wire(source).map(|point| pose.transform_point(point)))
                .collect::<Option<Vec<_>>>()?;
            return Some(RemotePrimaryHull::LargePolygon {
                vertices: vertices.into_boxed_slice(),
            });
        }
        Some("compound_polygon") => {
            let paths = collider["paths"].as_array()
                .filter(|paths| !paths.is_empty())?;
            let total_vertices = paths.iter().try_fold(0usize, |total, path| {
                let count = path.as_array()?.len();
                if count < 3 { return None; }
                (total.checked_add(count)? <= 8192).then_some(total + count)
            })?;
            if total_vertices <= 64 {
                let mut fixed_vertices = [Vec2::ZERO; 64];
                let mut fixed_ranges = [(0, 0); 64];
                let mut vertex_count = 0;
                for (path_index, path) in paths.iter().enumerate() {
                    let points = path.as_array()?;
                    let start = vertex_count;
                    for source in points {
                        fixed_vertices[vertex_count] = pose.transform_point(point_from_wire(source)?);
                        vertex_count += 1;
                    }
                    fixed_ranges[path_index] = (start, points.len());
                }
                return Some(RemotePrimaryHull::CompoundPolygon {
                    vertices: fixed_vertices, ranges: fixed_ranges,
                    path_count: paths.len(),
                });
            }
            let mut vertices = Vec::with_capacity(total_vertices);
            let mut ranges = Vec::with_capacity(paths.len());
            for path in paths {
                let points = path.as_array()?;
                let start = vertices.len();
                for source in points {
                    vertices.push(pose.transform_point(point_from_wire(source)?));
                }
                ranges.push((start, points.len()));
            }
            return Some(RemotePrimaryHull::LargeCompoundPolygon {
                vertices: vertices.into_boxed_slice(),
                ranges: ranges.into_boxed_slice(),
            });
        }
        _ => {}
    }
    None
}

fn remote_primary_hull(item: &Value, center: Vec2,
    rotation_degrees: f32) -> Option<RemotePrimaryHull>
{
    if let Some(hull) = remote_collider_hull(&item["collider"], center, rotation_degrees) {
        return Some(hull);
    }
    // The authoritative primary AABB is the existing fallback for imported
    // polygon hulls too large to transmit. It is never an invented radius.
    let Aabb { min, max } = remote_primary_bounds(item, center)?;
    let mut vertices = [Vec2::ZERO; 64];
    vertices[..4].copy_from_slice(&[
        Vec2::new(min.x, min.y), Vec2::new(max.x, min.y),
        Vec2::new(max.x, max.y), Vec2::new(min.x, max.y),
    ]);
    Some(RemotePrimaryHull::Polygon { vertices, len: 4 })
}

fn remote_primary_bounds(item: &Value, center: Vec2) -> Option<Aabb> {
    let bounds = item["collider_bounds"].as_array().filter(|b| b.len() == 2)?;
    let offset = center - position(item)?;
    let min = point_from_wire(&bounds[0])? + offset;
    let max = point_from_wire(&bounds[1])? + offset;
    (min.is_finite() && max.is_finite() && min.x <= max.x && min.y <= max.y)
        .then_some(Aabb { min, max })
}

fn displayed_demolition_aim(state: &Value, visual: &RemoteVisual, fraction: f32,
    target_id: i64, point: Vec2, fog_enabled: bool,
) -> Option<Vec2> {
    let object = state["obstacles"].as_array()?.iter().find(|object|
        object["id"].as_i64() == Some(target_id))?;
    let center = visual.position(object, 2, fraction)?;
    let aim = remote_primary_hull(object, center, visual.heading_for(object, 2, fraction))
        .map(|hull| hull.bounds_center())
        .or_else(|| Some(point + (center - position(object)?)))?;
    if fog_enabled && visual.fog_for(state, false).is_some_and(|fog|
        !fog.probe(center).covered || !fog.probe(aim).covered)
    {
        return None;
    }
    aim.is_finite().then_some(aim)
}

/// Draws the same collider the cursor can select. A cheap authoritative AABB
/// cull avoids rasterizing large hulls outside the player's screen.
fn remote_hull_outside_view(bounds: Aabb, camera: NativeCamera) -> bool {
    let top_left = screen(camera, Vec2::new(bounds.min.x, bounds.max.y));
    let bottom_right = screen(camera, Vec2::new(bounds.max.x, bounds.min.y));
    bottom_right.0 < 0 || top_left.0 > FIELD as i32 ||
        bottom_right.1 < 0 || top_left.1 > HEIGHT as i32
}

fn draw_remote_primary_hull_colored(
    pixels: &mut [u32], item: &Value, camera: NativeCamera,
    center: Vec2, rotation_degrees: f32, color: u32,
) -> Option<bool> {
    if remote_primary_bounds(item, center).is_some_and(|bounds| remote_hull_outside_view(bounds, camera)) {
        return Some(false);
    }
    let hull = remote_primary_hull(item, center, rotation_degrees)?;
    hull.draw(pixels, camera, color);
    Some(true)
}

fn draw_remote_primary_hull(
    pixels: &mut [u32], item: &Value, camera: NativeCamera,
    center: Vec2, rotation_degrees: f32,
) -> Option<bool> {
    let color = if item["mining"] == true { GOLD } else { 0x7d92aa };
    draw_remote_primary_hull_colored(
        pixels, item, camera, center, rotation_degrees, color,
    )
}

/// The authenticated world_state is already filtered by the host's
/// canonical faction fog. Never query a second enemy registry, infer
/// hidden objects, or issue commands from presentation-only markers.
fn draw_remote_minimap(
    pixels: &mut [u32], state: &Value, camera: NativeCamera,
    highlighted: &HashSet<i64>, visual: &RemoteVisual, fraction: f32,
) -> (u64, u64, u64) {
    let Some(bounds) = bounds(state) else { return (0, 0, 0) };
    let Some(layout) = MiniMapLayout::top_right(FIELD, HEIGHT, bounds)
        else { return (0, 0, 0) };
    for y in layout.top..layout.bottom {
        pixels[y * WIDTH + layout.left..y * WIDTH + layout.right]
            .fill(0x101c2e);
    }
    let edges = [
        (layout.plot_left, layout.plot_top, layout.plot_right, layout.plot_top),
        (layout.plot_right, layout.plot_top, layout.plot_right, layout.plot_bottom),
        (layout.plot_right, layout.plot_bottom, layout.plot_left, layout.plot_bottom),
        (layout.plot_left, layout.plot_bottom, layout.plot_left, layout.plot_top),
    ];
    for (x0, y0, x1, y1) in edges {
        line(pixels, (x0.round() as i32, y0.round() as i32),
            (x1.round() as i32, y1.round() as i32), 0x6e829e);
    }
    // One physical Level's fog-filtered static objects are authoritative
    // for cover and mining. Outline large collider AABBs; deduplicate
    // subpixel terrain markers in dense asteroid fields. Neither path
    // samples undisclosed objects or constructs a second navigation map.
    let mut terrain_markers = 0_u64;
    let mut cells = HashSet::new();
    for object in state["obstacles"].as_array().into_iter().flatten() {
        let Some(point) = visual.position(object, 2, fraction) else { continue };
        let Some((x,y)) = layout.project(point) else { continue };
        let mining = object["mining"] == true;
        let color = super::minimap::terrain_color(mining);
        let outline_bounds = remote_primary_bounds(object, point)
            .and_then(|bounds| layout.terrain_outline(bounds));
        if let Some((left, top, right, bottom)) = outline_bounds {
            outline(pixels, left, top, right - left, bottom - top, color);
            terrain_markers += 1;
            continue;
        }
        let cell=(x.round() as i32,y.round() as i32,mining);
        if cells.insert(cell) {
            plot(pixels,cell.0,cell.1,color);
            terrain_markers+=1;
        }
    }
    let target = &state["campaign_objective"];
    let objective_ship = target["protected_ship_id"].as_i64()
        .or_else(|| target["escorted_ship_id"].as_i64())
        .or_else(|| target["target_ship_id"].as_i64());
    // An opposing player never receives private rescue identities; a
    // visible enemy target remains highlighted only if it appears in the
    // host's normal side-filtered ship projection.
    let rescue_barges = target["barge_ids"].as_array();
    let objective_object = target["target_map_object_id"].as_i64();
    let mut ship_markers = 0_u64;
    let mut objective_markers = 0_u64;
    let human_side = state["human_side"].as_i64().and_then(|side| i32::try_from(side).ok());
    for ship in state["ships"].as_array().into_iter().flatten() {
        let Some(position) = visual.position(ship, 0, fraction) else { continue };
        let Some((x, y)) = layout.project(position) else { continue };
        let id = ship["id"].as_i64().unwrap_or(-1);
        let objective = objective_ship == Some(id) ||
            rescue_barges.is_some_and(|barges|
                barges.iter().any(|barge| barge.as_i64() == Some(id)));
        let selected = highlighted.contains(&id);
        let center = (x.round() as i32, y.round() as i32);
        let color = if objective { GOLD }
            else if selected { 0xffffff }
            else {
                let fallback = if ship["friendly"] == true { GREEN } else { RED };
                wire_battle_marker_color(ship, human_side, fallback)
            };
        circle(pixels, center, if objective { 4 } else if selected { 3 } else { 1 }, color);
        ship_markers += 1;
        objective_markers += u64::from(objective);
    }
    if let Some(id) = objective_object {
        for object in state["obstacles"].as_array().into_iter().flatten() {
            if object["id"].as_i64() != Some(id) { continue; }
            if let Some(position) = visual.position(object, 2, fraction) {
                if let Some((x, y)) = layout.project(position) {
                    let center = (x.round() as i32, y.round() as i32);
                    outline(pixels, center.0 - 4, center.1 - 4, 8, 8, GOLD);
                    objective_markers += 1;
                }
            }
            break;
        }
    }
    // Public objective destination: never pretend the trigger already
    // activated. The AABB is the same host-authoritative geometry visible
    // in the native local-player battlefield.
    if let Some(points) = state["escort_destination"].as_array()
            .or_else(|| state["extraction_destination"].as_array())
        .filter(|points| points.len() == 2)
    {
        if let (Some(min), Some(max)) =
            (point_from_wire(&points[0]), point_from_wire(&points[1]))
        {
            if let Some((left, top, right, bottom)) = layout.project_rect(min, max) {
                let (left, top, right, bottom) = (
                    left.round() as i32, top.round() as i32,
                    right.round() as i32, bottom.round() as i32,
                );
                outline(pixels, left, top, right - left, bottom - top, GREEN);
                objective_markers += 1;
            }
        }
    }
    for site in state["campaign_dialogue"]["mining_sites"].as_array().into_iter().flatten()
        .filter_map(point_from_wire)
    {
        if layout.draw_briefing_mining_marker(pixels, WIDTH, site) {
            objective_markers += 1;
        }
    }
    let bottom_left = camera.screen_to_world(0.0, HEIGHT as f32, FIELD, HEIGHT);
    let top_right = camera.screen_to_world(FIELD as f32, 0.0, FIELD, HEIGHT);
    if let Some((x0, y0, x1, y1)) = layout.project_rect(bottom_left, top_right) {
        outline(pixels, x0.round() as i32, y0.round() as i32,
            (x1-x0).round() as i32, (y1-y0).round() as i32, 0xe2c473);
    }
    (ship_markers, terrain_markers, objective_markers)
}

fn first_selected<'a>(state: Option<&'a Value>, selected: &[i64]) -> Option<&'a Value> {
    let squads = state?.get("squads")?.as_array()?;
    selected.iter().find_map(|&id| squads.iter().find(|squad|
        squad["owned"] == true && squad["controllable"] == true &&
        squad["owner"]["squad_id"].as_i64() == Some(id)))
}

fn wire_squad_owner(squad: &Value) -> Option<SquadLifetime> {
    let owner = &squad["owner"];
    let lifetime = SquadLifetime {
        level_id: owner["level_id"].as_i64()?,
        squad_id: owner["squad_id"].as_i64()?,
        lifecycle_id: owner["lifecycle_id"].as_u64()?,
    };
    lifetime.valid().then_some(lifetime)
}

/// Numeric squad IDs can be reused after a source lifetime retires.
/// Preserve the full authenticated lifetime across snapshot updates so an
/// old UI selection cannot silently become a command for a replacement.
fn selected_squad_lifetime(state: &Value, id: i64) -> Option<SquadLifetime> {
    let squad = state["squads"].as_array()?.iter().find(|s|
        s["owned"] == true && s["controllable"] == true &&
        s["owner"]["squad_id"].as_i64() == Some(id))?;
    wire_squad_owner(squad)
}

fn squad_for_ship<'a>(state: &'a Value, id: i64, side: i64) -> Option<&'a Value> {
    state["squads"].as_array()?.iter().find(|squad|
        squad["side"].as_i64() == Some(side) &&
        squad["members"].as_array().is_some_and(|members|
            members.iter().any(|member| member.as_i64() == Some(id))))
}
#[derive(Clone, Copy)]
enum HitTolerance { Screen(f32), Exact, CenterProximity(f32) }

fn hit<'a>(state: &'a Value, camera: NativeCamera, x: f32, y: f32,
    visual: &RemoteVisual, fraction: f32, finale_reveal: bool,
    ship_filter: impl Fn(&Value) -> bool, obstacle_filter: impl Fn(&Value) -> bool)
    -> Option<(&'static str, &'a Value)>
{
    let cursor = camera.screen_to_world(x, y, FIELD, HEIGHT);
    if !visual.pointer_visible(state, cursor, finale_reveal) { return None; }
    hit_with_tolerance(state, cursor, camera.pixels_per_unit, visual, fraction,
        HitTolerance::Screen(INSPECT_SHIP_TOLERANCE_PIXELS), ship_filter, obstacle_filter)
}

fn selection_hit<'a>(
    state: &'a Value, visual: &RemoteVisual, camera: NativeCamera, (x, y): (f32, f32),
) -> Option<(&'a Value, bool)> {
    let point = camera.screen_to_world(x, y, FIELD, HEIGHT);
    if !visual.pointer_visible(state, point, false) { return None; }
    let fraction = visual.fraction();
    hit_with_tolerance(state, point, camera.pixels_per_unit, visual, fraction,
        HitTolerance::Exact, |_| true, |_| false)
        .map(|(_, ship)| (ship, true))
        .or_else(|| hit_with_tolerance(state, point, camera.pixels_per_unit, visual, fraction,
            HitTolerance::CenterProximity(SQUAD_SELECTION_RADIUS_SQUARED),
            |ship| ship["owned"] == true, |_| false)
            .map(|(_, ship)| (ship, false)))
}

fn hit_with_tolerance<'a>(state: &'a Value, cursor: Vec2, pixels_per_unit: f32,
    visual: &RemoteVisual, fraction: f32, tolerance: HitTolerance,
    ship_filter: impl Fn(&Value) -> bool, obstacle_filter: impl Fn(&Value) -> bool)
    -> Option<(&'static str, &'a Value)>
{
    let ppu = pixels_per_unit.max(0.001);
    let ship_radius = match tolerance {
        HitTolerance::Screen(pixels) => pixels / ppu,
        _ => 0.0,
    };
    let mut ship_hit = None;
    let mut best_ship = (ShipInputHit::NearHealingZone, f32::INFINITY, i64::MAX);
    for ship in state["ships"].as_array().into_iter().flatten() {
        if !ship_filter(ship) || ship["health"].as_i64().is_some_and(|health| health <= 0) { continue; }
        let Some(point) = visual.position(ship, 0, fraction) else { continue };
        let distance = (point - cursor).length_squared();
        let id = ship["id"].as_i64().unwrap_or(i64::MAX);
        if (ShipInputHit::Hull, distance, id) >= best_ship { continue; }
        let hit = if let HitTolerance::CenterProximity(radius_squared) = tolerance {
            (distance <= radius_squared).then_some(ShipInputHit::Hull)
        } else {
            let heading = visual.heading_for(ship, 0, fraction);
            let hull = remote_primary_hull(ship, point, heading);
            let healing = remote_collider_hull(&ship["input_healing_zone"], point, heading);
            ShipInputHit::resolve(ship_radius,
                |radius| hull.as_ref().is_some_and(|hull| hull.overlaps_cursor(cursor, radius)),
                |radius| healing.as_ref().is_some_and(|hull| hull.overlaps_cursor(cursor, radius)))
        };
        if let Some(hit) = hit {
            let key = (hit, distance, id);
            if key < best_ship {
                best_ship = key;
                ship_hit = Some(("ship", ship));
            }
        }
    }
    if ship_hit.is_some() || matches!(tolerance, HitTolerance::CenterProximity(_)) {
        return ship_hit;
    }

    let pick_radius = if matches!(tolerance, HitTolerance::Exact) { 0.0 }
        else { OBSTACLE_TARGET_TOLERANCE_PIXELS / ppu };
    let mut selected = None;
    let mut nearest = (true, f32::INFINITY, i64::MAX);
    for object in state["obstacles"].as_array().into_iter().flatten() {
        if !obstacle_filter(object) { continue; }
        let Some(point) = visual.position(object, 2, fraction) else { continue };
        let distance = (point - cursor).length_squared();
        let id = object["id"].as_i64().unwrap_or(i64::MAX);
        if (false, distance, id) >= nearest { continue; }
        let hull = remote_primary_hull(object, point, visual.heading_for(object, 2, fraction));
        let exact = hull.as_ref().is_some_and(|hull| hull.overlaps_cursor(cursor, 0.0));
        let overlap = exact || (pick_radius > 0.0 && hull.as_ref().map_or_else(
            || distance < (18.0 / ppu).powi(2), |hull| hull.overlaps_cursor(cursor, pick_radius)));
        let key = (!exact, distance, id);
        if overlap && key < nearest {
            selected = Some(("obstacle", object));
            nearest = key;
        }
    }
    selected
}

// A compact three-column layout uses the existing canonical 24-action
// registry. Drawing and hit-testing share these exact rectangles; none of
// these buttons owns gameplay state.
fn remote_tactical_rect(action: HudAction) -> Option<HudRect> {
    let index=ACTIONS.iter().position(|&entry|entry==action)?;
    let left=FIELD+14+(index%3)*83;
    let top=455+(index/3)*27;
    Some(HudRect {left,top,right:left+77,bottom:top+23})
}

fn remote_tactical_hit(x: f32, y: f32, show_beacon: bool) -> Option<HudAction> {
    ACTIONS.iter().copied().find(|&action| {
        (action != HudAction::Beacon || show_beacon) &&
            remote_tactical_rect(action).is_some_and(|rect| rect.contains(x, y))
    })
}

fn selection_has_beacon_enabled_scout(state: Option<&Value>, selected: &[i64]) -> bool {
    if selected.is_empty() { return false; }
    // Older LAN hosts did not project the capability. Preserve their controls.
    state.and_then(|state| state["squads"].as_array())
        .into_iter().flatten().any(|squad| {
            squad["controllable"] == true &&
                squad["scout_beacon_enabled"].as_bool().unwrap_or(true) &&
                squad["owner"]["squad_id"].as_i64().is_some_and(|id| selected.contains(&id))
        })
}

// Side-panel squad rows are the same authoritative source-order projection
// used to draw names and selection highlights. Noncontrollable squads stay
// visible in the roster but cannot enter a player command through a tab.
fn remote_squad_tab_rect(index: usize) -> HudRect {
    let top = 147 + index * 22;
    HudRect { left: FIELD + 14, top, right: WIDTH - 14, bottom: top + 21 }
}

fn remote_squad_tab_hit(state: &Value,x: f32,y: f32, offset: usize) -> Option<i64> {
    if !x.is_finite()||!y.is_finite()||
        x<(FIELD+14) as f32||x>=(WIDTH-14) as f32 {
        return None;
    }
    state["squads"].as_array()?.iter().filter(|s|s["owned"]==true)
        .skip(offset).take(12).enumerate().find_map(|(index,squad)| {
            (remote_squad_tab_rect(index).contains(x, y) && squad["controllable"]==true)
                .then(||squad["owner"]["squad_id"].as_i64()).flatten()
        })
}

/// Only the current host-authorized and selected physical Fire Barges
/// have a source DetonationClick sound. Resolve their identities at the
/// actual user action, never with per-frame sound-side roster tracking.
fn selected_fire_barges(state: Option<&Value>, selected: &[i64]) -> usize {
    let Some(state) = state else { return 0 };
    let selected_members: HashSet<i64> =
        state["squads"].as_array().into_iter().flatten()
            .filter(|squad| squad["controllable"] == true &&
                squad["owner"]["squad_id"].as_i64()
                    .is_some_and(|id| selected.contains(&id)))
            .flat_map(|squad| squad["members"].as_array().into_iter().flatten())
            .filter_map(Value::as_i64).collect();
    state["ships"].as_array().into_iter().flatten()
        .filter(|ship| ship["owned"] == true &&
            ship["ship_type"].as_u64() == Some(10) &&
            ship["health"].as_i64().is_some_and(|health| health > 0) &&
            ship["id"].as_i64().is_some_and(|id|
                selected_members.contains(&id)))
        .count()
}

/// One dispatcher for LAN keyboard and on-screen tactical commands.
fn remote_tactical_action(
    peer: &mut PeerClient, selected: &mut Vec<i64>,
    targeting: &mut RemoteTargetPicker, patrol_start: &mut Option<Vec2>,
    held_fire_active: &mut bool, held_fire_target: &mut Option<Vec2>,
    shooting_menu: &mut bool, shooting_focus: &mut u8,
    action: HudAction, audio: &mut NativeGameAudio,
) -> Result<(),Box<dyn Error>> {
    // End releases a peer-owned weapon lease, not a command for the
    // currently selected squads. An eliminated squad or new terminal
    // snapshot may clear selection before the player releases J/X.
    if action==HudAction::StopFire && *held_fire_active {
        let released = peer.release_held_fire();
        *held_fire_active=false;
        *held_fire_target=None;
        return released;
    }
    if peer.input_suppressed {
        return Err(invalid("orders unavailable during briefing or after battle").into());
    }
    if *held_fire_active && action != HudAction::Shooting {
        return Err(invalid("release manual fire before issuing another tactical order").into());
    }
    if action==HudAction::SelectAll {
        if let Some(state)=peer.state.as_ref() {
            *selected=state["squads"].as_array().into_iter().flatten()
                .filter(|s|s["controllable"]==true&&s["source_root"]==true)
                .filter_map(|s|s["owner"]["squad_id"].as_i64()).collect();
        }
        targeting.set(None);
        *patrol_start=None;
        return Ok(());
    }
    if selected.is_empty() {
        return Err(invalid("select a live controllable friendly squad").into());
    }
    if action == HudAction::Beacon && !selection_has_beacon_enabled_scout(peer.state.as_ref(), selected) {
        return Ok(());
    }
    let target=match action {
        HudAction::Attack=>Some(TargetMode::Attack),
        HudAction::Circle=>Some(TargetMode::Circle),
        HudAction::RightSwipe=>Some(TargetMode::RightSwipe),
        HudAction::LeftSwipe=>Some(TargetMode::LeftSwipe),
        HudAction::InAndOut=>Some(TargetMode::InAndOut),
        HudAction::Guard=>Some(TargetMode::Guard),
        HudAction::Patrol=>Some(TargetMode::Patrol),
        HudAction::Mine=>Some(TargetMode::Mine),
        HudAction::Heal=>Some(TargetMode::Heal),
        HudAction::Retreat=>Some(TargetMode::Retreat),
        HudAction::PointFire=>Some(TargetMode::Fire),
        _=>None,
    };
    if let Some(target)=target {
        targeting.set(Some(target));
        *patrol_start=None;
        peer.notice=action.hint().to_owned();
        return Ok(());
    }
    targeting.set(None);
    *patrol_start=None;
    match action {
        HudAction::Shooting=>{
            // Do not leave an active hold-to-fire lease behind while the
            // local presentation focuses the strategy picker.
            if *held_fire_active {
                let released = peer.release_held_fire();
                *held_fire_active=false;*held_fire_target=None;
                released?;
            }
            *shooting_focus=first_selected(peer.state.as_ref(),selected)
                .and_then(|s|s["shooting"].as_u64())
                .unwrap_or(1).clamp(1,40) as u8;
            *shooting_menu=!*shooting_menu;
            return Ok(());
        }
        HudAction::StopFire=>peer.order(selected,"fire",json!({"target":null})),
        HudAction::Hold=>peer.order(selected,"support",json!({"action":"Hold"})),
        HudAction::CeaseFire=>peer.order(selected,"cease_fire",json!({"cease_fire":true})),
        HudAction::AttackOnSight=>peer.order(selected,"cease_fire",json!({"cease_fire":false})),
        HudAction::Beacon=>peer.order(selected,"special",json!({"kind":"DropBeacon"})),
        HudAction::Detonate=>{
            let fire_barges = selected_fire_barges(peer.state.as_ref(),selected);
            peer.order(selected,"special",json!({"kind":"Detonate"}))?;
            audio.click_fire_barge_detonation(fire_barges);
            Ok(())
        },
        HudAction::Charge=>peer.order(selected,"special",json!({"kind":"Charge"})),
        HudAction::MatchSpeed=>peer.order(selected,"match_speed",json!({"match_speed":true})),
        HudAction::FreeSpeed=>peer.order(selected,"match_speed",json!({"match_speed":false})),
        HudAction::Chase=>peer.order(selected,"chase",json!({"chasing":true})),
        HudAction::LockOn=>{
            let all_locked=selected.iter().all(|id|
                peer.state.as_ref().is_some_and(|state|
                    state["squads"].as_array().into_iter().flatten().any(|s|
                        s["controllable"]==true&&s["locked_on"]==true&&
                        s["owner"]["squad_id"].as_i64()==Some(*id))));
            peer.order(selected,"lock_on",json!({"locked":!all_locked}))
        }
        _=>return Err(invalid("unrecognized native tactical action").into()),
    }
}

fn source_numbered_squads(state: &Value) -> Vec<(u64, i64)> {
    let mut numbered: Vec<_> = state["squads"].as_array().into_iter().flatten()
        .filter(|squad| squad["controllable"]==true)
        .filter_map(|squad| Some((
            squad["source_number"].as_u64()?,
            squad["owner"]["squad_id"].as_i64()?,
        ))).collect();
    numbered.sort_unstable_by_key(|&(number, _)| number);
    numbered
}

/// Unity numbered shortcuts wrap against the authored original side count
/// when exported. Older snapshots without it target their exact squad number.
fn numbered_squad(state: &Value, key: u64) -> Option<i64> {
    let first=state["squads"].as_array()?.iter()
        .find(|s| s["owned"]==true && s["source_number"].as_u64().is_some())?;
    let count=first["original_squad_count"].as_u64();
    if count==Some(0) {return None;}
    let input=if key==0 {10} else {key};
    let target=count.map_or(input,|count|(input-1)%count+1);
    source_numbered_squads(state).into_iter()
        .find(|&(number,_)|number==target).map(|(_,id)|id)
}

fn cycle_numbered_squad(state: &Value, selected: &[i64], forward: bool) -> Option<i64> {
    let numbered=source_numbered_squads(state);
    if numbered.is_empty(){return None;}
    let current=selected.first().and_then(|id|
        numbered.iter().position(|&(_,candidate)|candidate==*id));
    let next=match (current,forward) {
        (Some(index),true)=>(index+1)%numbered.len(),
        (Some(index),false)=>(index+numbered.len()-1)%numbered.len(),
        (None,true)=>0,
        (None,false)=>numbered.len()-1,
    };
    Some(numbered[next].1)
}

/// Double-click selects every controllable squad containing a surviving
/// ship of this source type, in the host's canonical squad order. The LAN
/// window only projects authenticated roster membership already on the
/// wire; the host validates every later command against those lifetimes.
fn squads_with_ship_type(state: &Value, ship_type: u64) -> Vec<i64> {
    let matching: HashSet<i64> = state["ships"].as_array().into_iter().flatten()
        .filter(|ship|ship["owned"]==true &&
            ship["ship_type"].as_u64()==Some(ship_type))
        .filter_map(|ship|ship["id"].as_i64()).collect();
    state["squads"].as_array().into_iter().flatten()
        .filter(|squad|squad["controllable"]==true &&
            squad["members"].as_array().is_some_and(|members|
                members.iter().any(|id|id.as_i64()
                    .is_some_and(|id|matching.contains(&id)))))
        .filter_map(|squad|squad["owner"]["squad_id"].as_i64()).collect()
}

fn focus_squad(state: &Value, squad_id: i64) -> Option<Vec2> {
    let squad=state["squads"].as_array()?.iter().find(|s|
        s["controllable"]==true && s["owner"]["squad_id"].as_i64()==Some(squad_id))?;
    // Source focus tracks the whole live squad's physical collider
    // envelope, not the first member's sprite centre. Construct this
    // membership index only when a squad hotkey actually requests focus.
    let members:HashSet<i64>=squad["members"].as_array()?.iter()
        .filter_map(Value::as_i64).collect();
    let mut extents:Option<Aabb>=None;
    for ship in state["ships"].as_array().into_iter().flatten() {
        if !ship["id"].as_i64().is_some_and(|id|members.contains(&id)) {continue;}
        let Some(point)=position(ship) else {continue};
        let hull=ship["collider_bounds"].as_array().filter(|bounds|bounds.len()==2)
            .and_then(|bounds|Some((
                point_from_wire(&bounds[0])?,
                point_from_wire(&bounds[1])?,
            )))
            .filter(|(min,max)|min.x<=max.x && min.y<=max.y)
            .map_or(Aabb{min:point,max:point},|(min,max)|Aabb{min,max});
        extents=Some(match extents {
            None=>hull,
            Some(previous)=>Aabb {
                min:Vec2::new(previous.min.x.min(hull.min.x),
                    previous.min.y.min(hull.min.y)),
                max:Vec2::new(previous.max.x.max(hull.max.x),
                    previous.max.y.max(hull.max.y)),
            },
        });
    }
    extents.map(|bounds|(bounds.min+bounds.max)*0.5)
}

fn wire_fleet_practice(state: &Value) -> Option<PlutoFleetPractice> {
    match state["campaign_dialogue"]["pluto_fleet_practice"].as_str()? {
        "pending" => Some(PlutoFleetPractice::Pending),
        "active" => Some(PlutoFleetPractice::Active),
        "complete" => Some(PlutoFleetPractice::Complete),
        _ => None,
    }
}

fn wire_briefing_line_count(state: &Value, carrier_tutorial: bool) -> Option<usize> {
    let dialogue = &state["campaign_dialogue"];
    let count = dialogue["briefing_line_count"].as_u64().or_else(|| dialogue["line_count"].as_u64())?;
    let count = usize::try_from(count).ok()?;
    if !carrier_tutorial { return Some(count); }
    let cue = serde_json::from_value::<CampaignCue>(dialogue["cue"].clone()).ok()?;
    count.checked_add(super::campaign_dialogue::CampaignPages { cue, carrier_tutorial }.carrier_count())
}

/// The remote window presents the host's authored dialogue, never a second
/// mission progression state. Peers choose which line to read locally.
fn draw_campaign_dialogue(
    pixels: &mut [u32], state: &Value, line_index: usize,
    elapsed_seconds: f32, carrier_tutorial: bool, commander_name: Option<&str>,
) {
    let Ok(cue)=serde_json::from_value::<CampaignCue>(
        state["campaign_dialogue"]["cue"].clone(),
    ) else {return;};
    let pages = super::campaign_dialogue::CampaignPages { cue, carrier_tutorial };
    let count = pages.count();
    let Some((speaker,message)) = pages.line(line_index, commander_name) else { return; };
    if let Some(end) = pages.tooltip_end(line_index) {
        super::campaign_dialogue::draw_campaign_tooltip(pixels, WIDTH, FIELD, &message, line_index, end);
        return;
    }
    let (visible, speaking_frame) =
        super::campaign_dialogue::revealed_dialogue_text(&message, elapsed_seconds);
    for scanline in pixels.chunks_exact_mut(WIDTH).skip(HEIGHT-160).take(96) {
        scanline[..FIELD].fill(0x1c3045);
    }
    let portrait_drawn = super::software::draw_dialogue_portrait(
        pixels, WIDTH, WIDTH, HEIGHT, speaker, 15, HEIGHT-149, 78,
        speaking_frame,
    );
    let text_left = if portrait_drawn { 105 } else { 15 };
    let heading=format!("{}   Dialogue {}/{}",
        speaker,line_index+1,count);
    text::draw_at(pixels,WIDTH,text_left,HEIGHT-152,
        text::fit(&heading,FIELD-text_left-15),1,[251,217,146]);
    let mut rest=visible;
    for index in 0..3 {
        if rest.is_empty(){break;}
        let fit=text::fit(rest,FIELD-text_left-24);
        let piece=if fit.len()<rest.len(){
            fit.rsplit_once(' ').map_or(fit,|(head,_)|head)
        }else{fit};
        let piece=if piece.is_empty(){fit}else{piece};
        text::draw_at(pixels,WIDTH,text_left,HEIGHT-127+index*19,piece,1,TEXT);
        rest=rest[piece.len()..].trim_start();
    }
    text::draw_at(pixels,WIDTH,text_left,HEIGHT-72,
        "L reveal/next   K skip   Backspace previous",1,MUTED);
}

fn attack_marker_age(ship: &Value, clock: VisualClock) -> Option<f32> {
    let age = ship["attack_marker_age_seconds"].as_f64()? as f32;
    clock.sample_age(age).filter(|age|
        *age < bees_gameplay::level_events::PLAYER_ATTACK_MARKER_SECONDS)
}

fn draw(pixels: &mut [u32], state: Option<&Value>, camera: Option<NativeCamera>,
    selected: &[i64], squad_list_offset: usize, notice: &str, side: i32, mode: Option<TargetMode>,
    patrol_start: Option<Vec2>, metrics: &WireCounts, dialogue_line: usize,
    dialogue_intro_waiting: bool,
    held_fire_active: bool, shooting_menu: bool, shooting_focus: u8,
    visual: &RemoteVisual, fraction: f32,
    dialogue_elapsed_seconds: f32, show_campaign_tooltips: bool, carrier_tutorial: bool,
    commander_name: Option<&str>,
    artwork: &RemoteArtwork, show_art: bool, show_weapon_ranges: bool,
    show_minimap: bool, spectator: bool,
    combat_hud_draws: &mut [u64; 14], obstacle_hull_draws: &mut u64,
    terrain_sprite_draws: &mut u64,
    map_object_health_bars: &mut u64,
    minimap_ship_markers: &mut u64, minimap_terrain_markers: &mut u64,
    minimap_objective_markers: &mut u64,
    fog_masked_pixels: &mut u64,
    fog_source_texture_pixels: &mut u64) {
    use super::campaign_dialogue::PlutoControlTipFocus;
    let pluto_tip_focus = state.filter(|_| show_campaign_tooltips).and_then(|state| {
        let cue = &state["campaign_dialogue"]["cue"];
        if cue != "PlutoReinforcementsScoutSelected" { return None; }
        super::campaign_dialogue::pluto_control_tip_focus(
            CampaignCue::PlutoReinforcementsScoutSelected, dialogue_line,
        )
    });
    let gunship_attack_prompt = state.and_then(|state| {
        let gunship = state["campaign_dialogue"]["gunship_attack_prompt"].as_i64()?;
        let actor_selected = squad_for_ship(state, gunship, i64::from(side))
            .and_then(|squad| squad["owner"]["squad_id"].as_i64())
            .is_some_and(|squad| selected.contains(&squad));
        Some(actor_selected)
    });
    // F6 avoids allocating or clearing a second per-frame art layer,
    // while normal mode reuses the exact local game sprite raster.
    if show_art {
        for (line, sprites) in pixels.chunks_exact_mut(WIDTH)
            .zip(artwork.raster.pixels().chunks_exact(FIELD)) {
            line[..FIELD].copy_from_slice(sprites);
            line[FIELD..].fill(0x152439);
        }
    } else {
        for line in pixels.chunks_exact_mut(WIDTH) {
            line[..FIELD].fill(0x080f1a);
            line[FIELD..].fill(0x152439);
        }
    }
    text::draw_at(pixels, WIDTH, FIELD + 14, 18, "BEES NATIVE", 2, TEXT);
    text::draw_at(pixels, WIDTH, FIELD + 14, 57,
        &format!("Remote player side {side}"), 1, MUTED);
    text::draw_at(pixels, WIDTH, FIELD + 14, 76,
        "F1: controls and shortcuts", 1, MUTED);
    if let (Some(state), Some(camera)) = (state,camera) {
        let clock = visual.clock(state["tick"].as_u64().unwrap_or(0),
            state["fixed_step_seconds"].as_f64().unwrap_or(0.0) as f32, fraction);
        let human_side = state["human_side"].as_i64().and_then(|side| i32::try_from(side).ok());
        if let Some(map) = bounds(state) {
            let a=screen(camera,map.min);
            let b=screen(camera,map.max);
            outline(pixels,a.0,b.1,b.0-a.0,a.1-b.1,0x395772);
        }
        if let Some(corner)=patrol_start {
            outline(pixels,screen(camera,corner).0-7,
                screen(camera,corner).1-7,14,14,0xf7d68f);
        }
        for obj in state["obstacles"].as_array().into_iter().flatten() {
            if let Some(point)=visual.position(obj, 2, fraction) {
                let id = obj["id"].as_i64().unwrap_or(-1);
                if !artwork.asteroids.contains(&id) && !artwork.fire_tanks.contains(&id) {
                    let source_tint = match obj["kind"].as_u64() {
                        Some(kind) if kind == bees_sim::obstacle::ObstacleKind::StaticObstacle as u64 =>
                            Some((super::SOURCE_STATIC_OBSTACLE_TINT, 255)),
                        Some(kind) if kind == bees_sim::obstacle::ObstacleKind::MapBorder as u64 =>
                            Some((super::SOURCE_MAP_BORDER_TINT, super::SOURCE_MAP_BORDER_ALPHA)),
                        _ => None,
                    };
                    let rotation = visual.heading_for(obj, 2, fraction);
                    let source_visual = obj.get("source_visual").and_then(|source| {
                        let hull = remote_collider_hull(
                            &source["collider"], point, rotation,
                        )?;
                        let color = u32::try_from(source["color"].as_u64()?).ok()?;
                        let alpha = u8::try_from(source["alpha"].as_u64()?).ok()?;
                        Some((hull, color, alpha))
                    });
                    let has_source_visual = source_visual.is_some();
                    let drawn = if let Some((hull, color, alpha)) = source_visual {
                        if remote_hull_outside_view(hull.bounds(), camera) {
                            Some(false)
                        } else {
                            hull.fill_source_obstacle(pixels, camera, color, alpha);
                            Some(true)
                        }
                    } else if let Some((color, alpha)) = source_tint {
                        remote_primary_hull(obj, point, rotation).map(|hull| {
                            if remote_hull_outside_view(hull.bounds(), camera) {
                                return false;
                            }
                            hull.fill_source_obstacle(pixels, camera, color, alpha);
                            hull.draw(pixels, camera, color);
                            true
                        })
                    } else {
                        draw_remote_primary_hull(pixels, obj, camera, point, rotation)
                    };
                    match drawn {
                        Some(true) => {
                            *obstacle_hull_draws += 1;
                            if source_tint.is_some() || has_source_visual {
                                *terrain_sprite_draws += 1;
                            }
                        }
                        Some(false) => {},
                        None => {
                            let coord=screen(camera,point);
                            circle(pixels,coord,5,if obj["mining"]==true {GOLD} else {0x7d92aa});
                        }
                    }
                }
                if obj["range_visible"] == true {
                    if let (Some(hp), Some(max)) =
                        (obj["health"].as_f64(), obj["max_health"].as_f64())
                    {
                        if hp.is_finite() && max.is_finite() && max > 0.0 {
                            let (x,y)=screen(camera,point);
                            if x>=-10 && x<FIELD as i32+10 && y>=12 && y<HEIGHT as i32+12 {
                                let color=if obj["map_object_kind"].as_u64() ==
                                    Some(bees_sim::map_object::MapObjectKind::FireTank as u64)
                                    {0xe1a34b} else {0x9bd2ae};
                                line(pixels,(x-10,y-12),(x+10,y-12),0x3c2837);
                                line(pixels,(x-10,y-12),
                                    (x-10+(20.0*(hp/max).clamp(0.0,1.0)) as i32,y-12),color);
                                *map_object_health_bars+=1;
                            }
                        }
                    }
                }
            }
        }
        if !show_art {
            for piece in state["asteroid_pieces"].as_array().into_iter().flatten() {
                let (Some(point), Some(opacity)) = (visual.position(piece, 3, fraction),
                    piece["opacity"].as_f64().filter(|v| v.is_finite() && *v > 0.0))
                    else { continue };
                let (x,y)=screen(camera,point);
                if x<0 || x>=FIELD as i32 || y<0 || y>=HEIGHT as i32 { continue; }
                let color=(opacity.clamp(0.0,1.0)*160.0) as u32 * 0x010101;
                line(pixels,(x-1,y),(x+1,y),color);
                line(pixels,(x,y-1),(x,y+1),color);
            }
        }
        for shot in state["projectiles"].as_array().into_iter().flatten() {
            if !artwork.projectiles.contains(&shot["id"].as_i64().unwrap_or(-1)) {
                if let Some(displayed)=artwork.projectile_pose(shot, visual, fraction) {
                    let pose = displayed.pose;
                    // Preserve the canonical, mutable projectile shape:
                    // real beams extend, rockets rotate and explosions
                    // grow. Only truly shapeless projectiles get a dot.
                    // Host fog has already removed undisclosed shots.
                    if let Some(half_extents) = displayed.beam_half_extents {
                        let hull = remote_box_hull(pose, Vec2::ZERO, half_extents);
                        if !remote_hull_outside_view(hull.bounds(), camera) {
                            hull.draw(pixels, camera, 0xf8d798);
                        }
                        continue;
                    }
                    let drawn = draw_remote_primary_hull_colored(
                        pixels, shot, camera, pose.position, pose.rotation_degrees, 0xf8d798,
                    ).unwrap_or_else(|| {
                        circle(pixels,screen(camera,pose.position),2,0xf8d798);
                        true
                    });
                    combat_hud_draws[13] += u64::from(drawn && displayed.attached);
                }
            }
        }
        let highlighted = &artwork.selected_ships;
        for ship in state["ships"].as_array().into_iter().flatten() {
            let Some(point)=visual.position(ship, 0, fraction) else { continue };
            let center=screen(camera,point);
            let selected_ship=ship["owned"]==true &&
                highlighted.contains(&ship["id"].as_i64().unwrap_or(-1));
            let visible = ship["collider_bounds"].as_array()
                .filter(|bounds| bounds.len()==2)
                .and_then(|bounds|Some((
                    point_from_wire(&bounds[0])?,
                    point_from_wire(&bounds[1])?,
                )))
                .map_or_else(|| {
                    center.0>=-24 && center.0<=FIELD as i32+24 &&
                    center.1>=-24 && center.1<=HEIGHT as i32+24
                }, |(min,max)| {
                    let a=screen(camera,Vec2::new(min.x,max.y));
                    let b=screen(camera,Vec2::new(max.x,min.y));
                    // Preserve large or irregular ship hulls whose centre
                    // is offscreen but combat geometry still intersects
                    // the camera. Margin covers visual interpolation.
                    b.0>=-24 && a.0<=FIELD as i32+24 &&
                    b.1>=-24 && a.1<=HEIGHT as i32+24
                });
            if !selected_ship && !visible { continue; }
            // Side allegiance and command rights are separate. The host
            // includes AI-controlled friendly ships but never permits a
            // remote peer to select their unowned squad.
            let friendly=ship["friendly"]==true;
            let color=if friendly {GREEN} else {RED};
            let heading=visual.heading(ship, fraction);
            let painted = artwork.ships.contains(&ship["id"].as_i64().unwrap_or(-1));
            // Authentic source artwork takes precedence. If packaged art
            // is missing, the native fallback now draws the same real
            // physics hull as hit-testing rather than a generic triangle.
            // Only malformed/legacy shapeless records retain a tiny marker.
            if !painted && draw_remote_primary_hull_colored(
                pixels,ship,camera,point,heading,color,
            ).is_none() {
                circle(pixels,center,5,color);
            }
            let health=ship["health"].as_f64().unwrap_or(0.0);
            let maximum=ship["max_health"].as_f64().unwrap_or(1.0).max(1.0);
            // F6 deliberately uses the geometry-only view, including its status lines.
            if !show_art && ship["ship_type"] != 23 && health.is_finite() && maximum.is_finite() {
                line(pixels,(center.0-10,center.1+14),(center.0+10,center.1+14),0x4f6377);
                line(pixels,(center.0-10,center.1+14),
                     (center.0-10+(20.0*(health/maximum).clamp(0.0,1.0)) as i32,center.1+14),
                     color);
            }
            if !show_art {
                if let Some(age) = attack_marker_age(ship, clock) {
                    let (x, y) = center;
                    let radius = if (age * 2.0).floor() as usize % 2 == 0 { 11 } else { 9 };
                    let color = 0xffba6d;
                    line(pixels, (x-radius,y), (x,y-radius), color);
                    line(pixels, (x,y-radius), (x+radius,y), color);
                    line(pixels, (x+radius,y), (x,y+radius), color);
                    line(pixels, (x,y+radius), (x-radius,y), color);
                    combat_hud_draws[3] += 1;
                }
            }
            if let Some(loaded)=ship["striker_bomb_ready"].as_bool() {
                line(pixels,(center.0+12,center.1-9),(center.0+17,center.1-9),
                    if loaded {0x87dfad} else {0x987d7d});
                combat_hud_draws[4]+=1;
            }
            if let Some(percent) = ship["scout_beacon_charge_percent"].as_u64().filter(|&v| v <= 100) {
                combat_hud_draws[9] += u64::from(super::tactical_hud::draw_scout_beacon_charge(
                    pixels, WIDTH, FIELD, center, percent as u8,
                ));
            }
            if selected_ship {
                // The original game selects the actual physical ShipBody,
                // including large/rotated flagships and child hulls. The
                // highlight follows the same source shape as picking and
                // collision; old shapeless snapshots retain a small box.
                if let Some(hull)=remote_primary_hull(ship,point,heading) {
                    hull.draw(pixels,camera,0xf9f0a1);
                } else {
                    outline(pixels,center.0-15,center.1-17,30,34,0xf9f0a1);
                }
                for weapon in ship["weapons"].as_array().into_iter().flatten() {
                    let Some(slot)=weapon["slot"].as_u64().filter(|&slot|slot<5) else {continue};
                    if let Some(charge)=weapon["charge"].as_array().filter(|v|v.len()==3) {
                        if let (Some(elapsed),Some(total),Some(paused))=
                            (charge[0].as_f64(),charge[1].as_f64(),charge[2].as_bool())
                        {
                            if total>0.0 && total.is_finite() && elapsed.is_finite() {
                                let y=center.1+18+slot as i32*3;
                                let x=center.0-10;
                                line(pixels,(x,y),(x+20,y),0x34435a);
                                line(pixels,(x,y),(x+(20.0*(elapsed/total).clamp(0.0,1.0)) as i32,y),
                                    if paused {0xe1a34b} else {0x62b9ff});
                                combat_hud_draws[1]+=1;
                            }
                        }
                    }
                    if !show_weapon_ranges {continue;}
                    if let Some(range)=weapon["range"].as_array().filter(|v|v.len()==4) {
                        if let (Some(x),Some(y),Some(radius),Some(enabled))=
                            (range[0].as_f64(),range[1].as_f64(),range[2].as_f64(),range[3].as_bool())
                        {
                            let offset=Vec2::new(x as f32,y as f32);
                            let radius=radius as f32;
                            let range_center=point+offset;
                            if range_center.is_finite() && radius.is_finite() && radius>0.0 {
                                RemotePrimaryHull::Circle {center:range_center,radius}
                                    .draw(pixels,camera,if enabled {0x355b80} else {0x555555});
                                combat_hud_draws[0]+=1;
                            }
                        }
                    }
                    if let Some(origin)=point_from_wire(&weapon["origin"]) {
                        let origin=screen(camera,origin);
                        for contact in weapon["contacts"].as_array().into_iter().flatten() {
                            let Some(fields)=contact.as_array().filter(|fields|fields.len()==4) else {continue};
                            let (Some(x),Some(y),Some(blocked))=
                                (fields[0].as_f64(),fields[1].as_f64(),fields[2].as_bool())
                            else {continue};
                            let endpoint=Vec2::new(x as f32,y as f32);
                            if !endpoint.is_finite() {continue;}
                            line(pixels,origin,screen(camera,endpoint),
                                if blocked {0xe1a34b} else {0x62b9ff});
                            combat_hud_draws[5]+=1;
                            combat_hud_draws[6]+=u64::from(blocked);
                            if let Some(aim)=point_from_wire(&fields[3]) {
                                let (x,y)=screen(camera,aim);
                                line(pixels,(x-4,y),(x+4,y),0xf6df85);
                                line(pixels,(x,y-4),(x,y+4),0xf6df85);
                                combat_hud_draws[2]+=1;
                            }
                        }
                    }
                    if let Some(aim)=point_from_wire(&weapon["aim"]) {
                        let (x,y)=screen(camera,aim);
                        line(pixels,(x-4,y),(x+4,y),0xf6df85);
                        line(pixels,(x,y-4),(x,y+4),0xf6df85);
                        combat_hud_draws[2]+=1;
                    }
                }
                if let Some(destination) = point_from_wire(&ship["destination"]) {
                    line(pixels, center, screen(camera, destination), 0x2d6070);
                }
            }
        }
        // Mask both source artwork and geometric fallbacks using the
        // local native renderer's exact circle raster. In particular,
        // remembered death sprites cannot outlive the authenticated
        // shrinking sight mask. HUD, dialogue and minimap are drawn after.
        let (masked, source_textured) = artwork.mask_field(pixels);
        *fog_masked_pixels += masked;
        // The source texture work is measured separately from circle
        // visibility stamps and actual obscured presentation pixels.
        *fog_source_texture_pixels += source_textured;
        if !selected.is_empty() {
            let mut shown = HashSet::new();
            for squad in state["squads"].as_array().into_iter().flatten().filter(|squad|
                squad["controllable"] == true && squad["owner"]["squad_id"].as_i64()
                    .is_some_and(|id| selected.contains(&id)))
            {
                for order in squad["fire_orders"].as_array().into_iter().flatten() {
                    let (Some(point), Some(demolition)) = (point_from_wire(&order[0]), order[1].as_bool())
                    else { continue };
                    if !shown.insert(super::fire_marker_key(point, demolition)) { continue; }
                    let point = if demolition {
                        match order[2].as_i64() {
                            Some(id) => displayed_demolition_aim(state, visual, fraction, id, point, artwork.fog_enabled),
                            None => Some(point),
                        }
                    } else { Some(point) };
                    let Some(point) = point else { continue };
                    combat_hud_draws[12] += u64::from(super::tactical_hud::draw_fire_order_marker(
                        pixels, WIDTH, FIELD, screen(camera, point), demolition,
                    ));
                }
            }
        }
        let dialogue = &state["campaign_dialogue"];
        if dialogue["scout_alarm"] == true {
            if let Some(id) = dialogue["camera_ship"].as_i64() {
                let subject = state["ships"].as_array().into_iter().flatten()
                    .find(|ship| ship["id"].as_i64() == Some(id) && ship["friendly"] == true);
                if let Some(scout) = subject.and_then(|ship| visual.position(ship, 0, fraction)) {
                    let (x, y) = screen(camera, scout);
                    combat_hud_draws[8] += u64::from(super::tactical_hud::draw_scout_alarm(
                        pixels, WIDTH, FIELD, x, y,
                    ));
                }
            }
        }
        // The host sends destinations only for player-owned ships. Show
        // selected endpoints even where the player's vision has not reached.
        if !highlighted.is_empty() {
            for ship in state["ships"].as_array().into_iter().flatten() {
                let Some(destination) = point_from_wire(&ship["destination"]) else { continue };
                if ship["owned"] != true ||
                    !ship["id"].as_i64().is_some_and(|id| highlighted.contains(&id))
                { continue; }
                let color = wire_battle_marker_color(ship, human_side, 0xddeaff);
                if show_art {
                    if let Some(rendered) = draw_movement_marker(
                        pixels, WIDTH, (FIELD, HEIGHT), camera, destination, color,
                    ) {
                        combat_hud_draws[7] += u64::from(rendered);
                        continue;
                    }
                }
                let (x, y) = screen(camera, destination);
                if !(0..FIELD as i32).contains(&x) || !(0..HEIGHT as i32).contains(&y) {
                    continue;
                }
                let radius = DESTINATION_MARKER_RADIUS_PIXELS;
                line(pixels, (x - radius, y), (x + radius, y), color);
                line(pixels, (x, y - radius), (x, y + radius), color);
                combat_hud_draws[7] += 1;
            }
        }
        // Objective markers use only the host's already-fog-filtered
        // ship/obstacle projection. A remote peer cannot look up a target
        // whose coordinates were withheld by the host.
        if let Some(objective) = state["campaign_objective"].as_object() {
            let kind = objective.get("kind").and_then(Value::as_str)
                .unwrap_or("survival");
            let (key, source) = match kind {
                "survival" => ("protected_ship_id", "ships"),
                "escort" => ("escorted_ship_id", "ships"),
                "demolition" => ("target_map_object_id", "obstacles"),
                _ => ("", ""),
            };
            if let Some(target_id) = objective.get(key).and_then(Value::as_i64) {
                if let Some(target) = state[source].as_array().into_iter().flatten()
                    .find(|item| item["id"].as_i64() == Some(target_id))
                {
                    let category = if source == "ships" { 0 } else { 2 };
                    if let Some(point) = visual.position(target, category, fraction) {
                        let center = screen(camera, point);
                        outline(pixels, center.0 - 20, center.1 - 22,
                            40, 44, GOLD);
                    }
                }
            }
        }
        // A convoy exit is public only to its authenticated commander.
        // Render its exact physical AABB even before host activation,
        // never a locally invented pathfinding or trigger position.
        if let Some(points) = state["escort_destination"].as_array()
            .or_else(|| state["extraction_destination"].as_array())
            .filter(|points| points.len() == 2)
        {
            if let (Some(min), Some(max)) =
                (point_from_wire(&points[0]), point_from_wire(&points[1]))
            {
                if min.x < max.x && min.y < max.y {
                    let a = screen(camera, Vec2::new(min.x, max.y));
                    let b = screen(camera, Vec2::new(max.x, min.y));
                    outline(pixels, a.0, a.1, b.0-a.0, b.1-a.1, GREEN);
                }
            }
        }
        let (ships, terrain, objectives) = if show_minimap {
            draw_remote_minimap(pixels, state, camera, highlighted, visual, fraction)
        } else { (0, 0, 0) };
        *minimap_ship_markers += ships;
        *minimap_terrain_markers += terrain;
        *minimap_objective_markers += objectives;
        text::draw_at(pixels, WIDTH, FIELD+14, 90,
            &format!("World {}  Tick {}",state["world_id"],state["tick"]),1,TEXT);
        let friendly=state["squads"].as_array().into_iter().flatten().filter(|s|s["owned"]==true).count();
        text::draw_at(pixels, WIDTH, FIELD+14, 111,
            &format!("Squads {friendly}   Selected {}  {}/{}",selected.len(),
                if friendly==0 {0} else {squad_list_offset+1},
                friendly),1,MUTED);
        if let Some(score) = state["player_score"].as_i64() {
            let counts = &state["player_match_counts"];
            let label = match (
                counts["ships_destroyed_by_player"].as_u64(),
                counts["ships_lost"].as_u64(),
                counts["ships_returned"].as_u64(),
            ) {
                (Some(kills), Some(lost), Some(returned)) =>
                    format!("Score {score:+} K{kills} L{lost} R{returned}"),
                _ => format!("Score {score:+}"),
            };
            let mined = state["player_minerals_mined"].as_u64()
                .filter(|&amount| amount != 0 && state["campaign_mining_progress"].is_null())
                .map_or(String::new(), |amount| format!("  M{amount}"));
            text::draw_at(pixels, WIDTH, FIELD+14, 131,
                text::fit(&format!("{label}{mined}"), WIDTH-FIELD-24), 1, [198,231,248]);
        }
        let mining = &state["campaign_mining_progress"];
        if let Some((mined, capacity)) = mining["mined"].as_u64().zip(mining["capacity"].as_u64()) {
            combat_hud_draws[11] += u64::from(super::tactical_hud::draw_campaign_mining_progress(
                pixels, WIDTH, FIELD, 36, mined, capacity,
            ));
        }
        for (index,squad) in state["squads"].as_array().into_iter().flatten()
            .filter(|s|s["owned"]==true).skip(squad_list_offset).take(12).enumerate() {
            let id=squad["owner"]["squad_id"].as_i64().unwrap_or(-1);
            let number=squad["source_number"].as_u64()
                .map_or_else(||format!("ID {id}"),|number|format!("#{number}"));
            let class=squad["lead_ship_type"].as_u64()
                .and_then(|kind|u8::try_from(kind).ok())
                .and_then(|kind|source_ship_catalog().by_type(kind))
                .map_or("Unknown",|ship|ship.name.as_str());
            let label_name=squad["source_name"].as_str()
                .filter(|name| !name.trim().is_empty()).unwrap_or(class);
            let label=format!("{} {} {} ({}){}",if selected.contains(&id) {">"} else {" "},
                number,label_name,squad["members"].as_array().map_or(0,Vec::len),
                if squad["controllable"]==true {""} else {" [orders off]"});
            let rect = remote_squad_tab_rect(index);
            if pluto_tip_focus == Some(PlutoControlTipFocus::Squads) &&
                squad["controllable"] == true && squad["source_number"].as_u64().is_some()
            {
                super::tactical_hud::draw_tutorial_highlight(pixels, WIDTH, rect);
                combat_hud_draws[10] += 1;
            }
            text::draw_at(pixels, WIDTH, rect.left + 2, rect.top + 3,
                text::fit(&label, rect.right - rect.left - 4),1,
                if selected.contains(&id){TEXT}else{MUTED});
        }
        // The authoritative host supplies real FleetShip health/TSV and
        // mined cargo only for this player's owned physical hulls. Count
        // selected live ships in one pass; never derive enemy career value
        // from a visible enemy silhouette or estimate missing older fields.
        if !highlighted.is_empty() {
            let mut health=0_i64;
            let mut maximum=0_i64;
            let mut tsv=0_i64;
            let mut base_tsv=0_i64;
            let mut mined=0_i64;
            let mut owned_count=0_usize;
            let mut financials_available=false;
            for ship in state["ships"].as_array().into_iter().flatten() {
                if ship["owned"]!=true || !ship["id"].as_i64()
                    .is_some_and(|id|highlighted.contains(&id)) {continue;}
                owned_count+=1;
                health+=ship["health"].as_i64().unwrap_or(0);
                maximum+=ship["max_health"].as_i64().unwrap_or(0);
                if let (Some(value),Some(base),Some(cargo)) = (
                    ship["tsv"].as_i64(),ship["base_tsv"].as_i64(),
                    ship["mined_cargo"].as_i64(),
                ) {
                    tsv+=value;
                    base_tsv+=base;
                    mined+=cargo;
                    financials_available=true;
                }
            }
            if owned_count>0 {
                let label=if financials_available {
                    format!("HP {health}/{maximum}  TSV {tsv}/{base_tsv}  Mined {mined}")
                } else {
                    format!("{owned_count} selected ships  HP {health}/{maximum}")
                };
                text::draw_at(pixels,WIDTH,FIELD+14,405,
                    text::fit(&label,WIDTH-FIELD-24),1,[198,231,248]);
            }
        }
        if let Some(squad)=first_selected(Some(state),selected) {
            let id=squad["owner"]["squad_id"].as_i64().unwrap_or(0);
            let shooting=squad["shooting"].as_u64().unwrap_or(0);
            let command=squad["command"].as_str().unwrap_or("Idle");
            let number=squad["source_number"].as_u64()
                .map_or_else(||format!("ID {id}"),|number|format!("#{number}"));
            text::draw_at(pixels,WIDTH,FIELD+14,417,
                text::fit(&format!("{number}: {command}  Shooting {shooting}"),
                    WIDTH-FIELD-24),1,TEXT);
            let enabled=|key:&str|if squad[key]==true {"On"} else {"Off"};
            let flags=format!("Chase {} Lock {} Speed {}",
                enabled("chasing"),enabled("locked_on"),enabled("match_speed"));
            text::draw_at(pixels,WIDTH,FIELD+14,435,
                text::fit(&flags,WIDTH-FIELD-24),1,MUTED);
        }
        let outcome=state["terminal_outcome"]["label"].as_str().map(str::to_owned);
        if let Some(outcome)=outcome {
            let dialogue = &state["campaign_dialogue"];
            let playing_pluto_ending = dialogue["cue"] == "PlutoAnomalyVictory" &&
                dialogue["line_count"].as_u64().is_some_and(|count| dialogue_line < count as usize);
            if !playing_pluto_ending {
                let reason = state["terminal_outcome"]["reason"].as_str()
                    .unwrap_or("Battle finished");
                let seconds = state["terminal_outcome"]["duration_seconds"]
                    .as_f64().filter(|duration| duration.is_finite() && *duration >= 0.0)
                    .unwrap_or(0.0);
                let label = format!("Result: {outcome}  /  {reason}  /  {seconds:.1}s");
                text::draw_at(pixels,WIDTH,16,20,
                    text::fit(&label,FIELD-32),2,[255,210,129]);
            }
        } else if let Some(objective)=state["campaign_objective"].as_object() {
            if objective.get("kind").and_then(Value::as_str) == Some("barge_rescue") {
                let rescue = objective.get("rescuer_side").and_then(Value::as_i64)
                    == Some(i64::from(side));
                let text_label = if rescue {
                    objective.get("barges_remaining").and_then(Value::as_u64)
                        .map(|count| format!("Rescue the Barges  {count}/3 alive  |  Destroy all Bees"))
                        .unwrap_or_else(|| "Rescue the Barges  |  Destroy all Bees".to_owned())
                } else {
                    "Prevent the Barge rescue  |  Destroy the opposing fleet".to_owned()
                };
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(&text_label,FIELD-32),1,[255,211,130]);
            }
            if objective.get("kind").and_then(Value::as_str) == Some("pluto_reinforcements") {
                let owner = objective["player_side"].as_i64() == Some(i64::from(side));
                let label = if !owner {
                    "Defend the approaching Bee fleet"
                } else if objective["combat_released"] == true {
                    "Find and destroy the enemy ships!"
                } else if objective["scout_selected"] == true {
                    "Learn your squad controls before the enemy arrives"
                } else { "Use the Scout" };
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(label,FIELD-32),1,[255,211,130]);
            }
            if objective.get("kind").and_then(Value::as_str) == Some("pluto_anomaly") {
                let owner = objective.get("player_side").and_then(Value::as_i64)
                    == Some(i64::from(side));
                let label = if !owner {
                    "Defend the unidentified vessel near Pluto"
                } else if let Some(selected) = gunship_attack_prompt {
                    super::campaign_dialogue::gunship_attack_prompt(selected, show_campaign_tooltips)
                } else if objective["honeybee_destroyed"] == true {
                    "First Honeybee destroyed  |  Monitor incoming enemy signals"
                } else if objective["gunship_briefed"] == true {
                    "Lieutenant Tom is engaging the unidentified Honeybee"
                } else if state["campaign_dialogue"]["cue"] == "PlutoAnomalyGunshipApproaching" {
                    "Tom's Gunship is approaching the unidentified vessel"
                } else if objective["gunship_arrived"] == true {
                    "Gunship arrived  |  Listen to Lieutenant Tom's briefing"
                } else if objective["honeybee_spotted"] == true {
                    "Unidentified vessel located  |  Stand by for Lieutenant Tom"
                } else {
                    "Scout and explore around Pluto"
                };
                text::draw_at(pixels, WIDTH, 16, 23,
                    text::fit(label, FIELD - 32), 1, [255, 211, 130]);
            }
            if objective.get("kind").and_then(Value::as_str) == Some("pluto_pushback") {
                let owner = objective.get("player_side").and_then(Value::as_i64)
                    == Some(i64::from(side));
                let label = if owner {
                    "Push back the enemy!"
                } else {
                    "Defend the Bee fleet from the attacking human ships"
                };
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(label,FIELD-32),1,[255,211,130]);
            }
            if objective.get("kind").and_then(Value::as_str) == Some("target_ship") {
                let attacker = objective.get("attacking_side")
                    .and_then(Value::as_i64) == Some(i64::from(side));
                let label = if attacker {
                    format!("Eliminate target ship #{}",
                        objective["target_ship_id"].as_i64().unwrap_or(0))
                } else {
                    "Protect the mission target from the opposing fleet".to_owned()
                };
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(&label,FIELD-32),1,[255,211,130]);
            }
            if objective.get("kind").and_then(Value::as_str) == Some("campaign_elimination") {
                let attacking = objective.get("attacking_side")
                    .and_then(Value::as_i64) == Some(i64::from(side));
                // All campaign battles use the host's physical victory
                // rules; their authored objective text is presentation
                // only. Never infer mission identity from surviving hulls.
                let label = match (state["campaign_mission"].as_str(), attacking) {
                    (Some("neptune_seize_means"), true) =>
                        "Seize Neptune's production facilities  |  Defeat the Bees",
                    (Some("neptune_seize_means"), false) =>
                        "Defend Neptune's production facilities",
                    (Some("neptune_pressing_forward"), true) =>
                        "Press forward  |  Defeat the Bee fleet",
                    (Some("neptune_pressing_forward"), false) =>
                        "Repel the advancing human fleet",
                    (_, true) => "Find and destroy all the Bees",
                    (_, false) => "Defend the Bee fleet from the human attackers",
                };
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(label,FIELD-32),1,[255,211,130]);
            }
            if objective.get("kind").and_then(Value::as_str) ==
                Some("withdrawal_pending")
            {
                let owner = objective.get("exiting_side")
                    .and_then(Value::as_i64) == Some(i64::from(side));
                let label = if owner {
                    "Mine and defend until you are ready to withdraw"
                } else {
                    "Prevent the enemy fleet from opening its retreat corridor"
                };
                text::draw_at(pixels, WIDTH, 16, 23,
                    text::fit(label, FIELD-32), 1, [255, 211, 130]);
            }
            if objective.get("kind").and_then(Value::as_str) == Some("extraction") {
                let escaping = objective.get("exiting_side")
                    .and_then(Value::as_i64) == Some(i64::from(side));
                let retreat = objective.get("retreat_on_exit")
                    .and_then(Value::as_bool).unwrap_or(false);
                let label = match (escaping, retreat) {
                    (true, true) if objective.get("mine_and_withdraw")
                        .and_then(Value::as_bool) == Some(true) =>
                        "Survive and mine minerals  |  Retreat through the marked zone",
                    (true, true) => "Withdraw surviving fleet through the marked retreat zone",
                    (false, true) => "Intercept enemy fleet before its withdrawal",
                    (true, false) if objective["titania_minesweeper"] == true =>
                        "Reach Titania's center or clear the Bees",
                    (false, false) if objective["titania_minesweeper"] == true =>
                        "Stop the opposing fleet from reaching Titania",
                    (true, false) => "Extract your fleet to the marked exit",
                    (false, false) => "Intercept enemy fleet before extraction",
                };
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(label,FIELD-32),1,[255,211,130]);
            }
            let remaining = objective.get("seconds_remaining")
                .and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0);
            let duration = objective.get("duration_seconds")
                .and_then(Value::as_f64).filter(|v| v.is_finite() && *v > 0.0);
            if let (Some(remaining), Some(duration)) = (remaining, duration) {
                let objective_kind = objective.get("kind").and_then(Value::as_str)
                    .unwrap_or("survival");
                let seconds = remaining.ceil().min(duration.ceil()) as u64;
                let name = match objective_kind {
                    "survival" => {
                        let percent = 100.0 * (1.0 - remaining / duration).clamp(0.0, 1.0);
                        let waves = state["reinforcements"]["pending"].as_u64().unwrap_or(0);
                        let protected = objective.get("protected_ship_id")
                            .and_then(Value::as_i64).unwrap_or(0);
                        let defending = objective.get("defending_side")
                            .and_then(Value::as_i64) == Some(i64::from(side));
                        // The mission identity is public to both sides.
                        // Campaign dialogue is private and may be absent on
                        // opposing peers or after an acknowledged briefing.
                        let evacuation = objective["pluto_evacuation"] == true;
                        if objective["titania_defense"] == true {
                            let shield = state["ships"].as_array().into_iter().flatten()
                                .find(|ship| ship["id"].as_i64() == Some(protected));
                            let health = if defending {
                                shield.and_then(|ship| Some((
                                    ship["health"].as_i64()?,
                                    ship["max_health"].as_i64()?,
                                ))).map(|(hp, max)|
                                    format!("  Shield {hp}/{max} HP"))
                                    .unwrap_or_default()
                            } else { String::new() };
                            if defending {
                                format!("Defend Titania{health}  A.M.I. {:.0}%  {:02}:{:02}",
                                    percent.floor(), seconds / 60, seconds % 60)
                            } else {
                                format!("Destroy Titania's defenses  {:02}:{:02}",
                                    seconds / 60, seconds % 60)
                            }
                        } else if evacuation && defending {
                            let shield = state["ships"].as_array().into_iter().flatten()
                                .find(|ship| ship["id"].as_i64() == Some(protected))
                                .and_then(|ship| Some((
                                    i32::try_from(ship["health"].as_i64()?).ok()?,
                                    i32::try_from(ship["max_health"].as_i64()?).ok()?,
                                )));
                            if let Some((health, maximum)) = shield {
                                super::tactical_hud::draw_pluto_shield_bar(
                                    pixels, WIDTH, FIELD, HEIGHT, health, maximum,
                                );
                            }
                            let elapsed = objective.get("elapsed_seconds")
                                .and_then(Value::as_f64)
                                .filter(|value| value.is_finite() && *value >= 0.0)
                                .unwrap_or(0.0);
                            let saved = (elapsed / 5.0).floor().clamp(0.0, 60.0) as u32;
                            let lost = state["ships"].as_array().into_iter().flatten()
                                .find(|ship| ship["id"].as_i64() == Some(protected))
                                .and_then(|ship| Some((
                                    ship["health"].as_i64()?,
                                    ship["max_health"].as_i64()?,
                                )))
                                .map_or(15, |(health, maximum)|
                                    ((maximum - health).max(0) / 200).min(15));
                            format!("Evacuated {saved}/60  Lost {lost}/15  {:02}:{:02}",
                                seconds / 60, seconds % 60)
                        } else {
                            format!("{} #{} {:02}:{:02}  {:.0}%  Waves {}",
                                if defending { "Protect" } else { "Destroy" },
                                protected, seconds / 60, seconds % 60, percent, waves)
                        }
                    },
                    "demolition" => {
                        let id = objective.get("target_map_object_id")
                            .and_then(Value::as_i64).unwrap_or(0);
                        let attacking = objective.get("attacking_side")
                            .and_then(Value::as_i64) == Some(i64::from(side));
                        let target = state["obstacles"].as_array().into_iter().flatten()
                            .find(|item| item["id"].as_i64() == Some(id));
                        let health = target.and_then(|item|
                            Some((item["health"].as_i64()?, item["max_health"].as_i64()?)))
                            .map(|(hp,max)| format!("  {hp}/{max} HP")).unwrap_or_default();
                        let name = if target.is_some_and(|item| item["map_object_kind"].as_u64()
                            == Some(bees_sim::map_object::MapObjectKind::FireTank as u64)) {
                            "Fire Tank"
                        } else { "object" };
                        format!("{} {name} #{}{}  {:02}:{:02}",
                            if attacking { "Destroy" } else { "Defend" },
                            id, health, seconds / 60, seconds % 60)
                    },
                    "escort" => {
                        let id = objective.get("escorted_ship_id")
                            .and_then(Value::as_i64).unwrap_or(0);
                        let health = state["ships"].as_array().into_iter().flatten()
                            .find(|item| item["id"].as_i64() == Some(id))
                            .and_then(|item| item["health"].as_i64())
                            .map(|hp| format!("  {hp} HP")).unwrap_or_default();
                        let escorting = objective.get("escorting_side")
                            .and_then(Value::as_i64) == Some(i64::from(side));
                        format!("{} ship #{}{}  {:02}:{:02}",
                            if escorting { "Escort" } else { "Intercept" },
                            id, health, seconds / 60, seconds % 60)
                    },
                    _ => String::new(),
                };
                if !name.is_empty() {
                    text::draw_at(pixels,WIDTH,16,23,
                        text::fit(&name,FIELD-32),1,[255,211,130]);
                }
            }
        } else if let Some(waves)=state["reinforcements"].as_object() {
            // Use only the host's side-authorized Level wave state, not
            // locally inferred ship counts or a client-side timer.
            let pending=waves.get("pending").and_then(Value::as_u64).unwrap_or(0);
            let tick=state["tick"].as_u64().unwrap_or(0);
            let dt=state["fixed_step_seconds"].as_f64().unwrap_or(0.0);
            let recent=waves.get("last_arrival_tick").and_then(Value::as_u64)
                .is_some_and(|arrival|tick>=arrival &&
                    dt.is_finite()&&dt>0.0 &&
                    (tick-arrival) as f64*dt<3.0);
            let status=if recent {
                Some("Reinforcements arrived".to_owned())
            }else if pending==0 {
                None
            }else if let Some(next)=waves.get("next_tick").and_then(Value::as_u64) {
                let seconds=((next.saturating_sub(tick) as f64)*dt).max(0.0);
                Some(format!("Reinforcements: {pending} waves  Next {:.0}s",seconds))
            }else {
                Some(format!("Reinforcements: {pending} waves  Awaiting mission event"))
            };
            if let Some(status)=status {
                text::draw_at(pixels,WIDTH,16,23,
                    text::fit(&status,FIELD-32),1,[255,211,130]);
            }
        }
    } else {
        text::draw_at(pixels,WIDTH,30,30,"Waiting for authoritative battle state",2,TEXT);
    }
    if let Some(state)=state {
        if !dialogue_intro_waiting {
            draw_campaign_dialogue(pixels,state,dialogue_line,dialogue_elapsed_seconds,
                carrier_tutorial, commander_name);
        }
        if state["briefing_paused"]==true && !dialogue_intro_waiting {
            let is_owner=state["briefing_requires_ack"]==true;
            let line_count = wire_briefing_line_count(state, carrier_tutorial).unwrap_or(0);
            let message=if is_owner && dialogue_line < line_count {
                "CAMPAIGN BRIEFING - complete dialogue to begin"
            }else if is_owner {
                "CAMPAIGN BRIEFING - waiting for other connected commanders"
            }else {
                "CAMPAIGN BRIEFING - waiting for the mission commander"
            };
            text::draw_at(pixels,WIDTH,16,HEIGHT-44,
                text::fit(message,FIELD-32),1,[255,221,151]);
        }
    }
    if held_fire_active {
        text::draw_at(pixels,WIDTH,15,HEIGHT-44,
            "MANUAL FIRE - release J to stop",1,[255,221,151]);
    }
    let actions: &[HudAction] = if spectator || state.is_some_and(|state|
        state["campaign_dialogue"]["opening_hud_locked"] == true) { &[] } else { &ACTIONS };
    let show_beacon = selection_has_beacon_enabled_scout(state, selected);
    for &action in actions {
        if action == HudAction::Beacon && !show_beacon { continue; }
        let Some(rect)=remote_tactical_rect(action) else{continue};
        let active=match action {
            HudAction::Attack=>mode==Some(TargetMode::Attack),
            HudAction::Guard=>mode==Some(TargetMode::Guard),
            HudAction::Patrol=>mode==Some(TargetMode::Patrol),
            HudAction::Mine=>mode==Some(TargetMode::Mine),
            HudAction::Heal=>mode==Some(TargetMode::Heal),
            HudAction::Retreat=>mode==Some(TargetMode::Retreat),
            HudAction::Circle=>mode==Some(TargetMode::Circle),
            HudAction::RightSwipe=>mode==Some(TargetMode::RightSwipe),
            HudAction::LeftSwipe=>mode==Some(TargetMode::LeftSwipe),
            HudAction::InAndOut=>mode==Some(TargetMode::InAndOut),
            HudAction::PointFire=>mode==Some(TargetMode::Fire),
            _=>false,
        };
        let attack_prompt = show_campaign_tooltips && gunship_attack_prompt == Some(true) &&
            action == HudAction::AttackOnSight;
        let color = if attack_prompt { 0x923e39 } else if active { 0x3d635d } else { 0x244056 };
        for line in pixels.chunks_exact_mut(WIDTH)
            .skip(rect.top).take(rect.bottom-rect.top) {
            line[rect.left..rect.right].fill(color);
        }
        outline(pixels,rect.left as i32,rect.top as i32,
            (rect.right-rect.left) as i32,(rect.bottom-rect.top) as i32,
            if attack_prompt { RED } else if active { GOLD } else { 0x456782 });
        if !selected.is_empty() && pluto_tip_focus == Some(PlutoControlTipFocus::Tactics) &&
            matches!(action, HudAction::Circle | HudAction::Shooting)
        {
            super::tactical_hud::draw_tutorial_highlight(pixels, WIDTH, rect);
            combat_hud_draws[10] += 1;
        }
        text::draw_at(pixels,WIDTH,rect.left+4,rect.top+7,
            action.label(),1,if active || attack_prompt { TEXT } else { MUTED });
    }
    if let Some(mode)=mode {
        text::draw_at(pixels,WIDTH,15,HEIGHT-55,
            match mode {
                TargetMode::Fire=>"Click map to FIRE, Esc cancels",
                TargetMode::Attack=>"Click visible enemy squad to ATTACK",
                TargetMode::Circle=>"Click enemy squad to CIRCLE",
                TargetMode::RightSwipe=>"Click enemy squad for RIGHT SWIPE",
                TargetMode::LeftSwipe=>"Click enemy squad for LEFT SWIPE",
                TargetMode::InAndOut=>"Click enemy squad for IN & OUT",
                TargetMode::Guard=>"Right-click friendly squad to GUARD",
                TargetMode::Mine=>"Click mining asteroid to MINE",
                TargetMode::Heal=>"Click friendly Beehive to HEAL",
                TargetMode::Retreat=>"Click friendly WarpGate to RETREAT",
                TargetMode::Patrol=>"Drag the PATROL area, Esc cancels",
            },1,[255,221,151]);
    }
    if shooting_menu {
        for (index,name) in SHOOTING_STRATEGIES.iter().enumerate() {
            let Some(rect)=shooting_rect(WIDTH,HEIGHT,index) else{continue};
            let focused=index+1==usize::from(shooting_focus);
            for line in pixels.chunks_exact_mut(WIDTH)
                .skip(rect.top).take(rect.bottom-rect.top) {
                line[rect.left..rect.right].fill(if focused{0x45675f}else{0x182c44});
            }
            outline(pixels,rect.left as i32,rect.top as i32,
                (rect.right-rect.left) as i32,(rect.bottom-rect.top) as i32,
                if focused{GOLD}else{0x456782});
            let label=format!("{:02} {}",index+1,name);
            text::draw_at(pixels,WIDTH,rect.left+7,rect.top+7,
                text::fit(&label,rect.right-rect.left-14),1,
                if focused{TEXT}else{MUTED});
        }
    }
    text::draw_at(pixels,WIDTH,10,HEIGHT-25,text::fit(notice,FIELD-20),1,TEXT);
    text::draw_at(pixels,WIDTH,FIELD+14,HEIGHT-24,
        &format!("RX {} KiB  updates {}",metrics.bytes_received/1024,metrics.snapshots),1,MUTED);
}

fn order_at(peer: &mut PeerClient, selected: &[i64], camera: NativeCamera,
    x: f32, y: f32, mode: Option<TargetMode>) -> Result<(),Box<dyn Error>> {
    if !(0.0..FIELD as f32).contains(&x) || !(0.0..HEIGHT as f32).contains(&y) { return Ok(()); }
    let Some(state)=peer.state.as_ref() else{return Ok(())};
    // Explicit tools still filter to eligible targets before picking.
    let fraction = peer.visual.fraction();
    let cursor = camera.screen_to_world(x, y, FIELD, HEIGHT);
    let pixels_per_unit = camera.pixels_per_unit;
    let pick = |target_mode, tolerance| {
        hit_with_tolerance(state, cursor, pixels_per_unit, &peer.visual, fraction, tolerance,
            |ship| match target_mode {
                Some(TargetMode::Attack | TargetMode::Circle | TargetMode::RightSwipe |
                    TargetMode::LeftSwipe | TargetMode::InAndOut) => ship["friendly"] == false,
                Some(TargetMode::Guard) => ship["friendly"] == true && ship["owned"] == true,
                Some(TargetMode::Heal) => ship["friendly"] == true &&
                    ship["ship_type"].as_u64() == Some(u64::from(bees_sim::combat_world::BEEHIVE_TYPE)),
                Some(TargetMode::Retreat) => ship["friendly"] == true &&
                    ship["ship_type"].as_u64() == Some(u64::from(bees_sim::combat_world::WARP_GATE_TYPE)),
                _ => false,
            },
            |object| match target_mode {
                Some(TargetMode::Mine) => object["mining"] == true,
                Some(TargetMode::Fire) | None => object["map_object_kind"].is_number() &&
                    (object["id"] != state["campaign_objective"]["target_map_object_id"] ||
                        state["campaign_objective"]["attacking_side"].as_i64() ==
                            Some(i64::from(peer.side))),
                _ => false,
            })
    };
    let (mode, hit) = if !peer.visual.pointer_visible(state, cursor, false)
    {
        (mode, None)
    } else if mode == Some(TargetMode::Fire) {
        (mode, pick(mode, HitTolerance::Exact))
    } else if mode.is_none() {
        let direct = hit_with_tolerance(state, cursor, pixels_per_unit, &peer.visual, fraction,
            HitTolerance::Exact, |_| true, |_| false);
        let target = if let Some((_, ship)) = direct {
            use bees_sim::combat_world::{BEEHIVE_TYPE, WARP_GATE_TYPE};

            let kind = ship["ship_type"].as_u64().and_then(|id| u8::try_from(id).ok());
            let mode = match (ship["friendly"].as_bool(), kind) {
                (Some(false), _) => Some(TargetMode::Attack),
                (Some(true), Some(WARP_GATE_TYPE)) => Some(TargetMode::Retreat),
                (Some(true), Some(BEEHIVE_TYPE)) => Some(TargetMode::Heal),
                _ => None,
            };
            mode.map(|action| (Some(action), direct))
        } else {
            pick(Some(TargetMode::Attack), HitTolerance::CenterProximity(CONTEXT_ATTACK_RADIUS_SQUARED))
                .map(|enemy| (Some(TargetMode::Attack), Some(enemy)))
        };
        target.or_else(|| pick(Some(TargetMode::Mine), HitTolerance::Exact)
            .map(|rock| (Some(TargetMode::Mine), Some(rock))))
            .unwrap_or_else(|| (None, pick(None, HitTolerance::Screen(0.0))))
    } else {
        let tolerance = if mode == Some(TargetMode::Guard) { HitTolerance::Exact }
            else { HitTolerance::Screen(SUPPORT_SHIP_TOLERANCE_PIXELS) };
        (mode, pick(mode, tolerance))
    };
    let action=match (mode,hit) {
        (Some(TargetMode::Attack | TargetMode::Circle | TargetMode::RightSwipe |
              TargetMode::LeftSwipe | TargetMode::InAndOut),Some(("ship",target))) |
        (None,Some(("ship",target))) if target["friendly"]==false => {
            let Some(squad)=squad_for_ship(state,target["id"].as_i64().unwrap_or(-1),
                target["side"].as_i64().unwrap_or(0)) else {
                return Err(invalid("enemy target has no visible squad").into())
            };
            let target = &squad["owner"];
            let action = match mode {
                Some(TargetMode::Circle) => json!({"Circle":{"target":target}}),
                Some(TargetMode::RightSwipe) => json!({"RightSwipe":{"target":target}}),
                Some(TargetMode::LeftSwipe) => json!({"LeftSwipe":{"target":target}}),
                Some(TargetMode::InAndOut) => json!({"InAndOut":{"target":target}}),
                _ => json!({"Attack":{"target":target}}),
            };
            ("support",json!({"action":action}))
        }
        (Some(TargetMode::Guard),Some(("ship",target))) if target["friendly"]==true => {
            let Some(squad)=squad_for_ship(state,target["id"].as_i64().unwrap_or(-1),
                target["side"].as_i64().unwrap_or(0)) else {
                return Err(invalid("friendly target has no visible squad").into())
            };
            ("support",json!({"action":{"Guard":{"target":squad["owner"]}}}))
        }
        (Some(TargetMode::Mine),Some(("obstacle",target))) |
        (None,Some(("obstacle",target))) if target["mining"]==true => {
            ("support",json!({"action":{"Mining":{"asteroid_id":target["id"]}}}))
        }
        (Some(TargetMode::Fire),Some(("obstacle",target))) |
        (None,Some(("obstacle",target))) if target["map_object_kind"].is_number() &&
            (target["id"] != state["campaign_objective"]["target_map_object_id"] ||
                state["campaign_objective"]["attacking_side"].as_i64() ==
                    Some(i64::from(peer.side))) => {
            if state["targeted_map_object_fire"] == true ||
                state["targeted_demolition_fire"] == true {
                ("fire", json!({"target_map_object_id": target["id"]}))
            } else {
                // Older hosts only accept coordinates. Use the collider
                // bounds supplied with this visible MapObject.
                let points=target["collider_bounds"].as_array()
                    .filter(|points|points.len()==2)
                    .ok_or_else(||invalid("MapObject target lacks verified collider bounds"))?;
                let min=point_from_wire(&points[0])
                    .ok_or_else(||invalid("MapObject target bounds are invalid"))?;
                let max=point_from_wire(&points[1])
                    .ok_or_else(||invalid("MapObject target bounds are invalid"))?;
                let point=(min+max)*0.5;
                ("fire",json!({"target":{"x":point.x,"y":point.y}}))
            }
        }
        (Some(TargetMode::Heal),Some(("ship",target))) if target["friendly"]==true => {
            // Send the clicked identity only. The host owns live squad
            // expansion, source ordering and healing reservations.
            ("support",json!({"action":{"Heal":{"beehive_ids":[target["id"]]}}}))
        }
        (Some(TargetMode::Retreat),Some(("ship",target))) if target["friendly"]==true => {
            ("support",json!({"action":{"FullRetreat":{"warp_gate_id":target["id"]}}}))
        }
        (Some(TargetMode::Attack|TargetMode::Circle|TargetMode::RightSwipe|
              TargetMode::LeftSwipe|TargetMode::InAndOut|TargetMode::Guard|
              TargetMode::Mine|TargetMode::Heal|TargetMode::Retreat|
              TargetMode::Patrol),_) =>
            return Err(invalid("select a matching visible target").into()),
        (Some(TargetMode::Fire),_) => {
            ("fire",json!({"target":{"x":cursor.x,"y":cursor.y}}))
        }
        (None,_) => {
            ("move",json!({"destination":{"x":cursor.x,"y":cursor.y}}))
        }
    };
    peer.order(selected,action.0,action.1)
}

/// The session ID identifies the original authoritative World across
/// transport and client-process restarts. The token remains exclusively
/// in the existing protected credential file.
fn saved_remote_session(
    path: &Path, address: &str, side: i32,
) -> Result<Option<String>, Box<dyn Error>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file() || metadata.len() > 1024 {
        return Err(invalid("saved multiplayer session must be a regular file").into());
    }
    let value: Value = serde_json::from_slice(&fs::read(path)?)?;
    if value["schema_version"] != 1 ||
        value["kind"] != "native_multiplayer_session" ||
        value["address"].as_str().is_none() ||
        value["side"].as_i64().is_none() ||
        value["host_session_id"].as_str().is_none_or(|id|
            id.len() != 32 || !id.bytes().all(|byte|
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        return Err(invalid("invalid saved native multiplayer session identity").into());
    }
    if value["address"].as_str() != Some(address) ||
        value["side"].as_i64() != Some(i64::from(side))
    {
        return Ok(None);
    }
    Ok(value["host_session_id"].as_str().map(str::to_owned))
}

fn persist_remote_session(
    path: &Path, address: &str, side: i32, session_id: &str,
) -> Result<(), Box<dyn Error>> {
    if session_id.len() != 32 || !session_id.bytes().all(|byte|
        byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
        return Err(invalid("invalid native host session identity").into());
    }
    let parent = path.parent().ok_or_else(||
        invalid("saved multiplayer session has no parent"))?;
    fs::create_dir_all(parent)?;
    match fs::symlink_metadata(path) {
        Ok(existing) if !existing.file_type().is_file() =>
            return Err(invalid("saved multiplayer session must be a regular file").into()),
        Ok(_) => {},
        Err(error) if error.kind() == ErrorKind::NotFound => {},
        Err(error) => return Err(error.into()),
    }
    let temporary = parent.join(format!(
        ".multiplayer-session-{}-{session_id}.tmp", std::process::id(),
    ));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
    serde_json::to_writer(&mut file, &json!({
        "schema_version": 1,
        "kind": "native_multiplayer_session",
        "address": address,
        "side": side,
        "host_session_id": session_id,
    }))?;
    file.sync_all()?;
    drop(file);
    crate::checkpoint_file::replace_file_atomically(&temporary, path)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn connect_remote(
    address: &str, token_file: &Path, expected_side: i32,
    session_file: Option<&Path>, audio_preferences: Option<&Path>,
    spectator: bool,
) -> Result<(), Box<dyn Error>> {
    connect_remote_with_trust(
        address, token_file, expected_side, session_file, audio_preferences,
        spectator, None,
    )
}

/// The desktop connection can supply a trusted DER CA directly, without
/// setting a process-wide variable. CLI clients retain the environment
/// interface. Trust is loaded once and reused across transport reconnects.
pub fn connect_remote_with_trust(
    address: &str, token_file: &Path, expected_side: i32,
    session_file: Option<&Path>, audio_preferences: Option<&Path>,
    spectator: bool, trusted_ca: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    if !(1..=2).contains(&expected_side) {
        return Err(invalid("remote player side must be 1 or 2").into());
    }
    let link=fs::symlink_metadata(token_file)?;
    if link.file_type().is_symlink()||!link.is_file()||link.len()>512 {
        return Err(invalid("remote token must be a private regular file").into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if link.permissions().mode() & 0o077 != 0 {
            return Err(invalid("remote player token must have private file permissions").into());
        }
    }
    let secret=fs::read_to_string(token_file)?;
    let token=secret.trim();
    if !(24..=256).contains(&token.len()) ||token.chars().any(char::is_control) {
        return Err(invalid("invalid native multiplayer token").into());
    }
    let tls_config = if address.starts_with("tls://") {
        Some(match trusted_ca {
            Some(path) => client_tls_from_file(path)?,
            None => client_tls_from_environment()?,
        })
    } else {
        // Supplying a CA MUST NOT cause an implicit plaintext downgrade,
        // even if the endpoint was edited after a previous encrypted game.
        if trusted_ca.is_some() ||
            std::env::var_os("BEES_NATIVE_REMOTE_TLS_CA_DER").is_some()
        {
            return Err(invalid(
                "trusted native TLS CA is configured; use a tls://host:port endpoint",
            ).into());
        }
        None
    };
    let saved = session_file.map(|path|
        saved_remote_session(path, address, expected_side)
    ).transpose()?.flatten();
    let original = if let Some(id) = saved {
        // A completed World must remain reachable after the viewer exits.
        // A new match is an explicit separate choice, never an automatic
        // substitution when the original server is unavailable.
        let rows = [
            super::BattleMenuRow {
                title: "Reconnect to previous multiplayer battle",
                status: "  [Original World or committed result]",
                unlocked: true,
            },
            super::BattleMenuRow {
                title: "Join new multiplayer battle",
                status: "  [New host session]",
                unlocked: true,
            },
        ];
        let mut selected = 0;
        match super::select_library(&rows, &mut selected, false)? {
            Some(0) => Some(id),
            Some(1) => None,
            _ => return Ok(()),
        }
    } else { None };
    let mut last_persisted_session = original.clone();
    let mut peer=PeerClient::connect(
        address, token, expected_side, original.as_deref(), spectator,
        tls_config.clone(),
    )?;
    let window_title = if spectator {
        "Bees | Native Spectator (Read Only)"
    } else { "Bees | Native Multiplayer" };
    let mut window=Window::new(window_title,WIDTH,HEIGHT,
        WindowOptions {
            resize: true, scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        })?;
    let mut pixels=vec![0;WIDTH*HEIGHT];
    // Shared local and remote preferences, no alternate game inputs.
    let profile_root = audio_preferences.and_then(Path::parent);
    let mut controls = NativeControls::load_for_profile(profile_root)?;
    let commander_name = super::campaign_dialogue::load_commander_name(profile_root);
    window.set_target_fps(controls.render_fps(30));
    let mut controls_open=false;
    let mut artwork=RemoteArtwork::new()?;
    let mut audio=NativeGameAudio::new();
    if let Some(path) = audio_preferences {
        audio.load_preferences(path.to_path_buf());
    }
    let mut soundtrack_paused=false;
    let mut last_audio_snapshot: Option<((u64, u64, u64), Aabb)> = None;
    let mut camera:Option<NativeCamera>=None;
    let mut current_episode=(0_u64,0_u64);
    let mut selected:Vec<i64>=Vec::new();
    // Presentation-only spectator camera target. Scoped to the exact
    // authenticated World/episode and never sent to the game or host.
    let mut spectator_follow:Option<(u64,u64,i64)>=None;
    let mut spectator_press: Option<(f32, f32)> = None;
    let mut targeting = RemoteTargetPicker::default();
    let mut patrol_start:Option<Vec2>=None;
    let mut last_left=false;
    let mut last_selection_press:Option<Instant>=None;
    let mut double_left_press=false;
    let mut last_right=false;
    let mut right_press: Option<BattlefieldRightPress> = None;
    let mut minimap_dragging=false;
    let mut minimap_toggle_press=false;
    let mut retreat_button_press=false;
    let mut speed_button_press=false;
    // Pure local presentation preference, never sent to the host.
    let mut show_minimap=true;
    // Explicit local override; otherwise use source Stage/user preference.
    let mut drag_start: Option<(Vec2, Vec2)> = None;
    let mut last_middle:Option<(f32,f32)>=None;
    let mut dialogue_key:Option<(u64,u64,u64)>=None;
    let mut dialogue_delay_remaining = 0.0_f32;
    let mut dialogue_line=0usize;
    let mut carrier_tutorial = false;
    let mut dialogue_intercom_played = false;
    let mut pluto_finale_camera = super::campaign_dialogue::PlutoFinaleCamera::default();
    let mut pluto_scout_tutorial = super::campaign_dialogue::PlutoScoutTutorial::default();
    let mut dialogue_pause_started:Option<((u64,u64,u64),usize,Instant)>=None;
    let mut dialogue_reveal_scope:Option<((u64,u64,u64),usize)>=None;
    let mut dialogue_reveal_started=Instant::now();
    let mut dialogue_reveal_forced=false;
    let mut held_fire_active=false;
    let mut manual_fire_cursor_drawn = false;
    let mut held_fire_target:Option<Vec2>=None;
    let mut show_art=true;
    let mut show_diagnostics=false;
    let mut show_controls_help=false;
    // One-second source Ship.ShowShipStats delay on this authenticated
    // visible snapshot, with no extra network subscription or game logic.
    let mut hovered_ship:Option<i64>=None;
    let mut hover_started=Instant::now();
    let mut hover_sampled=hover_started;
    let mut inspection_frames=0_u64;
    let mut show_battle_menu=false;
    let mut battle_menu_press:Option<usize>=None;
    let mut surrender_confirmation: Option<(String,u64,u64)> = None;
    let mut show_codex=false;
    let mut show_campaign_rewards=false;
    let mut campaign_rewards_scroll=0_usize;
    let mut codex_seen=[false;bees_sim::ship_assets::SHIP_TYPE_COUNT];
    let mut codex_selected=18_u8;
    let mut codex_rendered_type:Option<u8>=None;
    let mut codex_description_lines=Vec::<String>::new();
    let mut codex_description_scroll=0_usize;
    // One authenticated host/world/episode owns each discovery set.
    let mut codex_owner:Option<(String,u64,u64)>=None;
    let mut codex_last_tick:Option<u64>=None;
    let mut sent_weapon_overlay: Option<(u64,u64,Vec<SquadLifetime>)>=None;
    let mut shooting_menu=false;
    let mut shooting_focus=1_u8;
    let mut hud_press:Option<HudAction>=None;
    let mut squad_tab_press:Option<i64>=None;
    // Presentation-only viewport into the authoritative ordered squad
    // roster; no extra mutable copy of squad membership or commands.
    let mut squad_list_offset=0_usize;
    let mut shooting_press:Option<u8>=None;
    let started=Instant::now();
    let mut previous_frame=started;
    // A slow DNS lookup or host restart must not freeze the battle window.
    // The worker only opens a TCP transport; gameplay ownership remains on
    // the authoritative host and no unacknowledged order is replayed.
    let mut reconnect_task: Option<Receiver<Result<PeerClient, String>>> = None;
    let mut next_reconnect_at = started;

    while window.is_open() {
        let now=Instant::now();
        let elapsed=now.duration_since(previous_frame).as_secs_f32().min(0.1);
        previous_frame=now;
        let menu_action_consumed=show_battle_menu;
        let source_shortcut =
            controls.sample_shortcuts(&window, controls_open || surrender_confirmation.is_some());
        let mut menu_surrender_requested=false;
        // Shift+F5 opens portable settings without sending player input.
        // The existing help modal suspends commands but not network reads.
        let shift_pressed=window.is_key_down(Key::LeftShift) ||
            window.is_key_down(Key::RightShift);
        let settings_key = shift_pressed && window.is_key_pressed(Key::F5, KeyRepeat::No);
        let close_controls = controls_open && !controls.editing_binding() &&
            (settings_key || window.is_key_pressed(Key::Escape, KeyRepeat::No));
        if !controls_open && !source_shortcut && settings_key &&
            surrender_confirmation.is_none() && !held_fire_active && !show_battle_menu
        {
            controls_open = true;
            show_controls_help = true;
            show_codex=false;show_campaign_rewards=false;
            shooting_menu=false;shooting_press=None;
            targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
            hud_press=None;squad_tab_press=None;minimap_dragging=false;
            last_selection_press=None;double_left_press=false;
            last_left=window.get_mouse_down(MouseButton::Left);
            last_right=window.get_mouse_down(MouseButton::Right);
        }
        if controls_open && !close_controls {
            controls.edit(&window);
            window.set_target_fps(controls.render_fps(30));
        }
        // The host must continue advancing for other commanders. This is
        // only an input-capturing local overlay, never a network pause.
        if show_battle_menu {
            let left=window.get_mouse_down(MouseButton::Left);
            let hover=super::virtual_window_mouse(&window, WIDTH, HEIGHT)
                .and_then(|(x,y)|NativeSoftwareRenderer::battle_menu_hit(
                    WIDTH,HEIGHT,x,y,5));
            if left&&!last_left {battle_menu_press=hover;}
            let clicked=if !left&&last_left {
                battle_menu_press.take().filter(|&start|Some(start)==hover)
            } else {None};
            let choice=if window.is_key_pressed(Key::Escape,KeyRepeat::No)||
                window.is_key_pressed(Key::R,KeyRepeat::No){Some(0)}
            else if window.is_key_pressed(Key::H,KeyRepeat::No)||
                window.is_key_pressed(Key::F1,KeyRepeat::No){Some(1)}
            else if window.is_key_pressed(Key::C,KeyRepeat::No)||
                window.is_key_pressed(Key::F2,KeyRepeat::No){Some(2)}
            else if window.is_key_pressed(Key::S,KeyRepeat::No){Some(3)}
            else if window.is_key_pressed(Key::Q,KeyRepeat::No){Some(4)}
            else{clicked};
            match choice {
                Some(0..=2)=>{
                    show_battle_menu=false;
                    battle_menu_press=None;
                    show_controls_help=choice!=Some(0);
                    show_codex=choice==Some(2);
                    show_campaign_rewards=false;
                },
                Some(3)=>{
                    if !peer.spectator {
                        show_battle_menu=false;
                        battle_menu_press=None;
                        show_controls_help=false;
                        menu_surrender_requested=true;
                    }
                },
                Some(4)=>break,
                _=>{},
            }
        }
        if surrender_confirmation.is_none() && !menu_action_consumed &&
            !controls_open && (!source_shortcut || show_controls_help) &&
            window.is_key_pressed(Key::F1, KeyRepeat::No) && !held_fire_active {
            show_codex=false;
            show_campaign_rewards=false;
            show_controls_help=!show_controls_help;
            if show_controls_help {
                // A modal may not continue an old target gesture or turn
                // a subsequent click into an authenticated player order.
                shooting_menu=false;shooting_press=None;
                targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
                hud_press=None;squad_tab_press=None;minimap_dragging=false;
                last_selection_press=None;double_left_press=false;
            }
            last_left=window.get_mouse_down(MouseButton::Left);
            last_right=window.get_mouse_down(MouseButton::Right);
        }
        if surrender_confirmation.is_none() && !menu_action_consumed &&
            !controls_open && (!source_shortcut || show_controls_help) &&
            window.is_key_pressed(Key::F2, KeyRepeat::No) && !held_fire_active {
            show_codex=!show_codex;
            show_campaign_rewards=false;
            show_controls_help=show_codex;
            if show_codex {
                shooting_menu=false;shooting_press=None;
                targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
                hud_press=None;squad_tab_press=None;minimap_dragging=false;
                last_selection_press=None;double_left_press=false;
            }
            last_left=window.get_mouse_down(MouseButton::Left);
            last_right=window.get_mouse_down(MouseButton::Right);
        }
        if surrender_confirmation.is_none() && !menu_action_consumed &&
            !show_battle_menu && !controls_open && (!source_shortcut || show_campaign_rewards) &&
            window.is_key_pressed(Key::F9,KeyRepeat::No) && !held_fire_active
        {
            if show_campaign_rewards {
                show_campaign_rewards=false;
                show_controls_help=false;
            } else if peer.campaign_reward_details.is_empty() || peer.spectator {
                peer.notice="No committed campaign career receipt for this player".into();
            } else {
                show_campaign_rewards=true;
                show_codex=false;
                show_controls_help=true;
                campaign_rewards_scroll=0;
                targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
                shooting_menu=false;shooting_press=None;
                hud_press=None;squad_tab_press=None;minimap_dragging=false;
                last_selection_press=None;double_left_press=false;
            }
            last_left=window.get_mouse_down(MouseButton::Left);
            last_right=window.get_mouse_down(MouseButton::Right);
        }
        if show_campaign_rewards {
            let last=peer.campaign_reward_details.len().saturating_sub(18);
            if window.is_key_pressed(Key::Up,KeyRepeat::No) {
                campaign_rewards_scroll=campaign_rewards_scroll.saturating_sub(1);
            } else if window.is_key_pressed(Key::Down,KeyRepeat::No) {
                campaign_rewards_scroll=(campaign_rewards_scroll+1).min(last);
            } else if window.is_key_pressed(Key::PageUp,KeyRepeat::No) {
                campaign_rewards_scroll=campaign_rewards_scroll.saturating_sub(18);
            } else if window.is_key_pressed(Key::PageDown,KeyRepeat::No) {
                campaign_rewards_scroll=(campaign_rewards_scroll+18).min(last);
            }
        }
        if show_codex {
            let known=codex_seen.iter().enumerate().filter_map(|(kind, seen)|
                (*seen && kind != usize::from(bees_sim::ship_assets::HUMAN_TARGET_TYPE))
                    .then_some(kind as u8)).collect::<Vec<_>>();
            if !known.is_empty() {
                if !known.contains(&codex_selected) {
                    codex_selected = known[0];
                }
                let focus=known.iter().position(|&kind|kind==codex_selected).unwrap_or(0);
                if window.is_key_pressed(Key::Up,KeyRepeat::No) {
                    codex_selected=known[(focus+known.len()-1)%known.len()];
                } else if window.is_key_pressed(Key::Down,KeyRepeat::No) {
                    codex_selected=known[(focus+1)%known.len()];
                }
                if codex_rendered_type!=Some(codex_selected) {
                    codex_description_lines=native_codex().ships
                        .get(usize::from(codex_selected)).map(|ship|
                            codex_lines(&ship.description,820)).unwrap_or_default();
                    codex_description_scroll=0;
                    codex_rendered_type=Some(codex_selected);
                }
                let limit=codex_description_lines.len().saturating_sub(13);
                if window.is_key_pressed(Key::Left,KeyRepeat::Yes) {
                    codex_description_scroll=codex_description_scroll.saturating_sub(6);
                } else if window.is_key_pressed(Key::Right,KeyRepeat::Yes) {
                    codex_description_scroll=(codex_description_scroll+6).min(limit);
                }
            }
        }
        if !show_controls_help && !source_shortcut && window.is_key_pressed(Key::F6, KeyRepeat::No) {
            if window.is_key_down(Key::LeftShift)||window.is_key_down(Key::RightShift) {
                let authored=peer.state.as_ref().and_then(|s|
                    s["camera_edge_scrolling"].as_bool()).unwrap_or(false);
                peer.notice = controls.toggle_edge_scrolling(authored).into();
            } else {
                show_art=!show_art;
                peer.notice=if show_art {
                    "Native source sprites enabled".into()
                } else {"Fast geometric display enabled".into()};
            }
        }
        let opening_hud_locked = peer.state.as_ref().is_some_and(|state|
            state["campaign_dialogue"]["opening_hud_locked"] == true);
        if opening_hud_locked {
            minimap_dragging = false;
            minimap_toggle_press = false;
            shooting_menu = false;
            shooting_press = None;
        }
        if !opening_hud_locked && !show_controls_help && !show_codex && !show_campaign_rewards &&
            controls.pressed(&window,"Mini Map",KeyRepeat::No)
        {
            show_minimap=!show_minimap;
            minimap_toggle_press=false;
            if !show_minimap {minimap_dragging=false;}
            peer.notice=if show_minimap { "Minimap visible".into() }
                else { "Minimap hidden".into() };
        }
        if !show_controls_help && !source_shortcut && window.is_key_pressed(Key::F8, KeyRepeat::No) {
            show_diagnostics=!show_diagnostics;
        }
        if !controls_open && !source_shortcut && window.is_key_pressed(Key::F7, KeyRepeat::No) {
            peer.notice=if audio.toggle_muted() {
                "Native audio muted".into()
            } else { "Native audio enabled".into() };
        }
        let adjust_audio = !controls_open && !source_shortcut;
        let lower = adjust_audio && window.is_key_pressed(Key::F10, KeyRepeat::No);
        let higher = adjust_audio && window.is_key_pressed(Key::F11, KeyRepeat::No);
        if lower || higher {
            let music = window.is_key_down(Key::LeftShift) ||
                window.is_key_down(Key::RightShift);
            let level = audio.adjust_levels(music, if higher { 0.1 } else { -0.1 });
            peer.notice = format!("{} volume: {}%",
                if music { "Music" } else { "Effects" },
                (level * 100.0).round() as u32);
        }
        // Ready is an explicitly authenticated transport admission, not a
        // movement, strategy, or timer event. Enter is shared with story
        // dialogue; during a lobby it takes priority over line advancement.
        let lobby_waiting=peer.state.as_ref()
            .is_some_and(|state|state["lobby"]["waiting"]==true);
        if lobby_waiting && !show_controls_help && !show_battle_menu &&
            !controls_open && !show_codex && !show_campaign_rewards &&
            surrender_confirmation.is_none() &&
            !peer.spectator && window.is_active() &&
            window.is_key_pressed(Key::Enter,KeyRepeat::No)
        {
            if let Some((world,revision))=peer.state.as_ref().and_then(|state|
                Some((state["world_id"].as_u64()?,
                    state["episode_revision"].as_u64()?)))
            {
                if peer.lobby_ready_approved!=Some((world,revision)) &&
                    peer.lobby_ready_pending.is_none()
                {
                    if let Err(error)=peer.ready_lobby(world,revision) {
                        peer.notice=error.to_string();
                    }
                }
            }
        }
        if !show_controls_help && !source_shortcut && window.is_key_pressed(Key::Space, KeyRepeat::No) {
            if peer.spectator && !peer.time_control_authorized {
                soundtrack_paused=!soundtrack_paused;
                peer.notice=if soundtrack_paused {
                    "Soundtrack paused".into()
                } else { "Soundtrack playing".into() };
            } else if let Some((world,revision))=peer.state.as_ref()
                .and_then(|state|Some((
                    state["world_id"].as_u64()?,
                    state["episode_revision"].as_u64()?,
                )))
            {
                if let Err(error)=peer.request_pause(world,revision,!peer.pause_owned) {
                    peer.notice=error.to_string();
                }
            }
        }
        if !show_controls_help && peer.time_control_authorized && !source_shortcut &&
            !window.is_key_down(Key::LeftShift) &&
            !window.is_key_down(Key::RightShift) &&
            window.is_key_pressed(Key::N, KeyRepeat::No)
        {
            if let Some((world,revision))=peer.state.as_ref()
                .and_then(|state|Some((
                    state["world_id"].as_u64()?,
                    state["episode_revision"].as_u64()?,
                )))
            {
                if let Err(error)=peer.request_step(world,revision) {
                    peer.notice=error.to_string();
                }
            }
        }
        if !show_controls_help && !peer.spectator &&
            !show_battle_menu && surrender_confirmation.is_none() && !source_shortcut &&
            window.is_key_down(Key::LeftShift) &&
            window.is_key_pressed(Key::F4,KeyRepeat::No) {
            if let Err(error)=peer.request_forfeit() {
                peer.notice=error.to_string();
            }
        }
        audio.set_paused(soundtrack_paused || peer.state.as_ref()
            .is_some_and(|state|state["commander_paused"]==true ||
                state["waiting_for_player_reconnect"]==true));
        // Backspace mirrors the local tactical client's cancellation
        // without closing the battle. Escape still exits only when no
        // targeting or shooting UI is active.
        let cancel = (!source_shortcut || shooting_menu || surrender_confirmation.is_some()) &&
            window.is_key_pressed(Key::Backspace, KeyRepeat::No);
        let escape_available = !source_shortcut || show_controls_help ||
            shooting_menu || surrender_confirmation.is_some();
        let escape = controls.menu_pressed(&window, escape_available);
        if surrender_confirmation.is_some() && (escape || cancel) {
            surrender_confirmation=None;
        } else if !controls_open && !menu_action_consumed && escape && show_controls_help {
            show_controls_help=false;
            show_codex=false;
            show_campaign_rewards=false;
            last_left=window.get_mouse_down(MouseButton::Left);
            last_right=window.get_mouse_down(MouseButton::Right);
        } else if !controls_open && !menu_action_consumed && !show_controls_help && (cancel || escape) {
            if shooting_menu {
                shooting_menu=false;shooting_press=None;
            } else if targeting.mode.is_some() {
                targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
            } else if escape {
                if held_fire_active {
                    if let Err(error)=peer.release_held_fire() {
                        peer.notice=error.to_string();
                    }
                    held_fire_active=false;held_fire_target=None;
                }
                show_battle_menu=true;
                show_controls_help=true;
                show_codex=false;show_campaign_rewards=false;
                shooting_menu=false;shooting_press=None;
                targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
                hud_press=None;squad_tab_press=None;minimap_dragging=false;
                battle_menu_press=None;
                last_selection_press=None;double_left_press=false;
                last_left=window.get_mouse_down(MouseButton::Left);
                last_right=window.get_mouse_down(MouseButton::Right);
            }
        }
        // Reconnecting is an explicit new authenticated seat, never a
        // replay of commands or a restoration of unacknowledged gestures.
        // Dropping the previous socket makes the authoritative host release
        // the old peer's held-fire weapons at its next fixed-tick boundary.
        let mut rejoined=false;
        if let Some(receiver) = reconnect_task.as_ref() {
            match receiver.try_recv() {
                Ok(Ok(mut replacement)) => {
                    replacement.metrics=std::mem::take(&mut peer.metrics);
                    replacement.metrics.reconnect_transports_opened+=1;
                    peer=replacement;
                    rejoined=true;
                    reconnect_task=None;
                }
                Ok(Err(error)) => {
                    peer.notice=format!("Reconnect unavailable: {error}");
                    next_reconnect_at=now+Duration::from_secs(5);
                    reconnect_task=None;
                }
                Err(TryRecvError::Disconnected) => {
                    peer.notice="Reconnect transport failed".into();
                    next_reconnect_at=now+Duration::from_secs(5);
                    reconnect_task=None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        // Retry only the previously authenticated physical session. Never
        // join a replacement battle automatically, and never resurrect
        // commands, held fire, selection, or the old World projection.
        let original=peer.host_session_id.as_deref()
            .or(peer.expected_host_session_id.as_deref());
        let auto_reconnect=!peer.connected && original.is_some() &&
            peer.battle_result_receipt.is_none() &&
            peer.notice!="Host restarted: original battle cannot be resumed";
        let requested_reconnect=surrender_confirmation.is_none() &&
            !show_controls_help && (!peer.connected || !source_shortcut) &&
            window.is_key_pressed(Key::F5, KeyRepeat::No);
        if reconnect_task.is_none() &&
            (requested_reconnect || auto_reconnect && now>=next_reconnect_at)
        {
            let original=original.map(str::to_owned);
            let address=address.to_owned();
            let token=token.to_owned();
            let trust = tls_config.clone();
            let (sender,receiver)=mpsc::sync_channel(1);
            thread::spawn(move || {
                let result=PeerClient::connect(
                    &address,&token,expected_side,original.as_deref(),spectator,
                    trust,
                ).map_err(|error|error.to_string());
                let _=sender.send(result);
            });
            reconnect_task=Some(receiver);
            next_reconnect_at=now+Duration::from_secs(5);
            peer.metrics.reconnect_attempts+=1;
            peer.notice="Reconnecting to original native battle".into();
        }
        let was_connected=peer.connected;
        // Snapshot-scoped UI identity. Keep only selected lifetimes, not a
        // duplicate roster or any remote simulation state.
        let previous_snapshot=peer.metrics.snapshots;
        let previously_selected: HashMap<_, _> =
            peer.state.as_ref().map(|state|
                PeerClient::selected_owners(state, &selected).into_iter()
                    .map(|owner| (owner.squad_id, owner)).collect()
            ).unwrap_or_default();
        // Reset the old view BEFORE reading the new connection's first
        // welcome/snapshot. Otherwise a fast host can deliver a valid first
        // state that is immediately discarded as stale by this reset.
        if !rejoined {
            let polled_at=Instant::now();
            peer.poll(&mut targeting)?;
            peer.poll_heartbeat()?;
            let seconds=polled_at.elapsed().as_secs_f64();
            peer.metrics.network_poll_samples+=1;
            peer.metrics.network_poll_seconds+=seconds;
            peer.metrics.network_poll_max_seconds=peer.metrics.network_poll_max_seconds.max(seconds);
        }
        // Codex discovery uses only the already-authorized, fog-filtered
        // network projection. No hidden enemy IDs/classes are requested
        // from the host, and no separate discovery or game engine is run.
        if peer.authenticated {
            if let (Some(session),Some(state)) =
                (peer.host_session_id.as_deref(),peer.state.as_ref())
            {
                if let (Some(world),Some(revision),Some(tick))=(
                    state["world_id"].as_u64(),
                    state["episode_revision"].as_u64(),
                    state["tick"].as_u64(),
                ) {
                    if codex_owner.as_ref().is_none_or(|(previous,id,rev)|
                        previous!=session || *id!=world || *rev!=revision
                    ) {
                        codex_owner=Some((session.to_owned(),world,revision));
                        codex_seen.fill(false);
                        codex_last_tick=None;
                    }
                    if state["campaign_codex_gate"] == true {
                        // Host-authenticated story progression overrides
                        // encounter discovery for campaign battles. A
                        // different faction receives no source-player
                        // Codex classes through its LAN snapshot.
                        codex_seen.fill(false);
                        for item in state["campaign_codex_types"].as_array()
                            .into_iter().flatten()
                        {
                            if let Some(kind) = item.as_u64()
                                .and_then(|kind| usize::try_from(kind).ok())
                                .filter(|&kind| kind < codex_seen.len())
                            {
                                codex_seen[kind] = true;
                            }
                        }
                    } else if codex_last_tick!=Some(tick) {
                        codex_last_tick=Some(tick);
                        for ship in state["ships"].as_array().into_iter().flatten() {
                            if let Some(kind)=ship["ship_type"].as_u64()
                                .and_then(|kind| usize::try_from(kind).ok())
                                .filter(|&kind|kind<codex_seen.len()) {
                                codex_seen[kind]=true;
                            }
                        }
                    }
                }
            }
        }
        // A welcome is the first proof of a real authoritative session.
        // Persist its ID before the viewer can lose the process, so the
        // same game (or its committed terminal receipt) remains reachable.
        if peer.authenticated {
            if let (Some(path), Some(id)) = (session_file, peer.host_session_id.as_deref()) {
                if last_persisted_session.as_deref() != Some(id) {
                    persist_remote_session(path, address, expected_side, id)?;
                    last_persisted_session = Some(id.to_owned());
                }
            }
        }
        if peer.metrics.snapshots!=previous_snapshot {
            if let Some(state)=peer.state.as_ref() {
                selected.retain(|id|
                    previously_selected.get(id).copied().is_some_and(|old|
                        selected_squad_lifetime(state,*id)==Some(old)));
            }
        }
        if rejoined || was_connected && !peer.connected {
            // A new TCP connection has a new peer ID and no retained squad
            // authority. No previous snapshot, camera selection, or
            // manual-fire gesture can cross that authentication boundary.
            peer.state=None;
            sent_weapon_overlay=None;
            peer.visual=RemoteVisual::default();
            selected.clear();
            spectator_follow=None;
            peer.selection_delivery = SelectionDelivery::Idle;
            targeting.set(None);patrol_start=None;drag_start=None;
            last_left=false;last_right=false;
            last_selection_press=None;double_left_press=false;
            right_press=None;
            hud_press=None;squad_tab_press=None;shooting_press=None;
            shooting_menu=false;
            last_middle=None;minimap_dragging=false;minimap_toggle_press=false;
            retreat_button_press=false;
            speed_button_press=false;
            camera=None;
            hovered_ship=None;
            hover_started=now;
            hover_sampled=now;
            current_episode=(0,0);
            squad_list_offset=0;
            dialogue_key=None;dialogue_line=0;dialogue_pause_started=None;
            dialogue_reveal_scope=None;dialogue_reveal_forced=false;
            last_audio_snapshot=None;
            held_fire_active=false;held_fire_target=None;
            peer.held_fire_begin_request=None;
            peer.held_fire_rejected=false;
            // The remote scene renderer caches death/explosion frames keyed
            // by world identity. A new network session cannot inherit even
            // those cosmetic frames from the previous authoritative host.
            artwork=RemoteArtwork::new()?;
            audio.reset_remote_session();
            if !peer.connected && peer.battle_result_receipt.is_none() &&
                peer.notice != "Host restarted: original battle cannot be resumed" {
                peer.notice="Host disconnected; press F5 to reconnect".into();
            }
        }
        if peer.held_fire_rejected {
            held_fire_active = false;
            held_fire_target = None;
        }
        if !controls.manual_fire_down(&window) {
            peer.held_fire_rejected = false;
        }
        // A newly delivered campaign cue resets this presentation-only
        // dialogue cursor BEFORE K's meaning is determined.
        let mut dialogue_skip_key=false;
        let mut level_intro_visible = false;
        let mut dialogue_intro_waiting = false;
        let mut fleet_practice_input = None;
        let mut pushback_ready_input = None;
        let finale_focus = peer.state.as_ref().and_then(|state|
            point_from_wire(&state["campaign_dialogue"]["finale_focus"]));
        if let Some(state)=peer.state.as_ref() {
            let cue=state["campaign_dialogue"]["sequence"].as_u64().map(|sequence|(
                state["world_id"].as_u64().unwrap_or(0),
                state["episode_revision"].as_u64().unwrap_or(0),sequence,
            ));
            let authored_cue = serde_json::from_value::<CampaignCue>(
                state["campaign_dialogue"]["cue"].clone(),
            ).ok();
            if cue!=dialogue_key {
                dialogue_key=cue;dialogue_line=0;dialogue_pause_started=None;
                dialogue_delay_remaining = authored_cue
                    .map_or(0.0, super::campaign_dialogue::cutscene_dialogue_delay_seconds);
                dialogue_reveal_scope = None;
                carrier_tutorial = state["campaign_dialogue"]["carrier_tutorial"] == true &&
                    !controls.has_seen_carrier_intro();
                dialogue_intercom_played = false;
                pluto_finale_camera = Default::default();
            }
            let pages = authored_cue.map(|cue| super::campaign_dialogue::CampaignPages { cue, carrier_tutorial });
            let count = pages.map_or(0, |pages| pages.count());
            let game_speed = if state["commander_paused"] == true {
                0.0
            } else {
                state["game_speed"].as_f64()
                    .map_or(1.0, |speed| (speed as f32).max(0.0))
            };
            dialogue_delay_remaining = (dialogue_delay_remaining - elapsed * game_speed)
                .max(0.0);
            let intro_ready = dialogue_delay_remaining <= 0.0;
            dialogue_intro_waiting = !intro_ready && dialogue_delay_remaining > 0.0;
            let mut select_carrier_squads = false;
            if let Some(pages) = pages.filter(|_| count > 0) {
                let prior_line = dialogue_line;
                let practice = wire_fleet_practice(state);
                let practicing = practice == Some(PlutoFleetPractice::Active);
                dialogue_line = super::campaign_dialogue::fleet_practice_cursor(practice, dialogue_line);
                let dialogue_keys = intro_ready && !show_controls_help && window.is_active();
                let advance = dialogue_keys && (window.is_key_pressed(Key::L, KeyRepeat::No) ||
                    (!lobby_waiting && window.is_key_pressed(Key::Enter, KeyRepeat::No)));
                let close = dialogue_keys && dialogue_line < count &&
                    window.is_key_pressed(Key::K, KeyRepeat::No);
                let practice_target = dialogue_keys.then(|| super::campaign_dialogue::fleet_practice_transition(
                    practice, dialogue_line, advance, close, controls.show_campaign_tooltips(),
                )).flatten();
                if let (Some((world, revision, sequence)), Some(phase)) = (dialogue_key, practice_target) {
                    fleet_practice_input = Some((phase, json!({
                        "kind": "pluto_fleet_practice",
                        "input": {"world_id": world, "episode_revision": revision,
                            "side": expected_side, "sequence": sequence, "phase": phase},
                    })));
                }
                let skip_tooltips = |index| authored_cue.map_or(index, |cue|
                    super::campaign_dialogue::skip_disabled_tooltip_lines(
                        cue, index, controls.show_campaign_tooltips() || practicing,
                    ));
                dialogue_line = skip_tooltips(dialogue_line);
                if intro_ready {
                    if let Some(key) = dialogue_key.filter(|_| dialogue_line < count) {
                        if dialogue_reveal_scope != Some((key, dialogue_line)) {
                            dialogue_reveal_scope = Some((key, dialogue_line));
                            dialogue_reveal_started = now;
                            dialogue_reveal_forced = false;
                        }
                    }
                }
                // Source campaign dialogue uses K to skip and L to advance.
                // A skip must not activate a Beacon in the same frame.
                dialogue_skip_key = close;
                let tooltip_end = pages.tooltip_end(dialogue_line);
                if practice_target.is_none() && dialogue_skip_key {
                    dialogue_line = pages.skip(dialogue_line);
                } else if practice_target.is_none() && advance {
                    let incomplete = tooltip_end.is_none() && !dialogue_reveal_forced &&
                        pages.line(dialogue_line, commander_name.as_deref())
                            .is_some_and(|(_,message)|
                                now.saturating_duration_since(dialogue_reveal_started)
                                    .as_secs_f32() * 50.0 <
                                    message.chars().count() as f32);
                    if incomplete {
                        dialogue_reveal_forced = true;
                    } else if finale_focus.is_none() || !pluto_finale_camera.waiting_on_camera(dialogue_line) {
                        dialogue_line=(dialogue_line+1).min(count);
                    }
                }
                if !show_controls_help &&
                    window.is_key_pressed(Key::Backspace,KeyRepeat::No)
                {
                    dialogue_line=dialogue_line.saturating_sub(1);
                }
                dialogue_line = super::campaign_dialogue::fleet_practice_cursor(
                    practice, skip_tooltips(dialogue_line),
                );
                if matches!(authored_cue, Some(CampaignCue::PlutoPushbackBriefing { .. })) &&
                    prior_line < count && dialogue_line >= count
                {
                    if let Some((world, revision, sequence)) = dialogue_key {
                        pushback_ready_input = Some(json!({
                            "kind": "pluto_pushback_combat_ready",
                            "input": {"world_id": world, "episode_revision": revision,
                                "side": expected_side, "sequence": sequence},
                        }));
                    }
                }
                let pause = authored_cue.and_then(|cue|
                    super::campaign_dialogue::pause_seconds(cue, dialogue_line));
                if let (Some(key),Some(seconds))=(dialogue_key,pause) {
                    match dialogue_pause_started {
                        Some((prior,index,started))
                            if prior==key && index==dialogue_line => {
                            if now.duration_since(started).as_secs_f32()>=seconds {
                                dialogue_line+=1;
                                dialogue_pause_started=None;
                            }
                        }
                        _ => dialogue_pause_started=Some((key,dialogue_line,now)),
                    }
                } else {
                    dialogue_pause_started=None;
                }
                select_carrier_squads = carrier_tutorial && prior_line < pages.carrier_start() &&
                    dialogue_line == pages.carrier_start();
                if select_carrier_squads { dialogue_intercom_played = false; }
                if carrier_tutorial && dialogue_line == count {
                    controls.complete_carrier_intro();
                }
                // The remote viewer hears only the first visible line
                // of a new host-owned dialogue section. No cue leaks to
                // an opposing viewer or plays when the section is skipped.
                if intro_ready && !dialogue_intercom_played && dialogue_line < count &&
                    pages.tooltip_end(dialogue_line).is_none()
                {
                    audio.campaign_dialogue_presented();
                    dialogue_intercom_played = true;
                }
            }
            level_intro_visible = !dialogue_intro_waiting && dialogue_line < count &&
                pages.is_some_and(|pages| pages.cue.is_level_intro() &&
                    pages.tooltip_end(dialogue_line).is_none());
            if let Some(key) = dialogue_key.filter(|_| dialogue_line < count) {
                if dialogue_reveal_scope != Some((key, dialogue_line)) {
                    dialogue_reveal_scope = Some((key, dialogue_line));
                    dialogue_reveal_started = now;
                    dialogue_reveal_forced = false;
                }
            } else {
                dialogue_reveal_scope = None;
                dialogue_reveal_forced = false;
            }
            let episode=(state["world_id"].as_u64().unwrap_or(0),
                         state["episode_revision"].as_u64().unwrap_or(0));
            if let Some(map)=bounds(state) {
                if camera.is_none()||episode !=current_episode {
                    camera = Some(NativeCamera::stage_start(
                        map, (FIELD, HEIGHT), camera_zoom_limits(state), camera_motion(state),
                    ));
                    current_episode=episode;
                    hovered_ship=None;
                    hover_started=now;
                    hover_sampled=now;
                    squad_list_offset=0;
                    selected.clear();
                    peer.selection_delivery = SelectionDelivery::Idle;
                    targeting.set(None);
                    patrol_start=None;
                    drag_start=None;
                    minimap_dragging=false;
                    minimap_toggle_press=false;
                    retreat_button_press=false;
                    speed_button_press=false;
                    right_press=None;
                    last_selection_press=None;double_left_press=false;
                    hud_press=None;squad_tab_press=None;shooting_press=None;
                    shooting_menu=false;
                    // The server forgets this lease at the same authoritative
                    // episode boundary; the client never aims old ships.
                    held_fire_active=false;
                    held_fire_target=None;
                }
            }
            selected.retain(|id|state["squads"].as_array().into_iter().flatten()
                .any(|s|s["controllable"]==true &&
                    s["owner"]["squad_id"].as_i64()==Some(*id)));
            if select_carrier_squads {
                selected.clear();
                selected.extend(state["squads"].as_array().into_iter().flatten()
                    .filter(|squad| squad["controllable"] == true && squad["carrier_squad"] == true)
                    .filter_map(|squad| squad["owner"]["squad_id"].as_i64()));
            }
            let key=(episode.0,episode.1,state["tick"].as_u64().unwrap_or(0));
            if let Some(cam) = camera {
                // Sustained sounds follow the actual viewport even when
                // the camera moves between two authoritative snapshots.
                let visible = Aabb {
                    min: cam.screen_to_world(0.0, HEIGHT as f32, FIELD, HEIGHT),
                    max: cam.screen_to_world(FIELD as f32, 0.0, FIELD, HEIGHT),
                };
                if last_audio_snapshot.map(|(previous, _)| previous) != Some(key) {
                    let location: Option<NativeMusicLocation> =
                        serde_json::from_value(state["music_location"].clone())
                            .ok().flatten();
                    audio.select_location(location);
                }
                if last_audio_snapshot != Some((key, visible)) {
                    audio.observe_remote(state, visible);
                    last_audio_snapshot = Some((key, visible));
                }
            }
        }
        audio.set_level_intro_ambience(level_intro_visible);
        // Keep the roster viewport valid after physical squad losses.
        let friendly_count=peer.state.as_ref().and_then(|state|state["squads"].as_array())
            .map_or(0,|squads|squads.iter().filter(|s|s["owned"]==true).count());
        squad_list_offset=squad_list_offset.min(friendly_count.saturating_sub(12));
        let terminal=peer.battle_result_receipt.is_some() ||
            peer.state.as_ref().is_some_and(|state|
                state["terminal_outcome"].is_object());
        let story_briefing=peer.state.as_ref().and_then(|state| {
            let cue=serde_json::from_value::<CampaignCue>(
                state["campaign_dialogue"]["cue"].clone()).ok()?;
            if !cue.is_briefing() || wire_fleet_practice(state) == Some(PlutoFleetPractice::Active) {
                return None;
            }
            Some((state["world_id"].as_u64()?,
                state["episode_revision"].as_u64()?,
                u32::try_from(state["campaign_dialogue"]["sequence"].as_u64()?).ok()?))
        });
        let briefing = story_briefing.is_some() &&
            peer.state.as_ref().and_then(|state| wire_briefing_line_count(state, carrier_tutorial))
                .is_some_and(|count| dialogue_line < count);
        // Local+LAN hosting already has a local window that paces its
        // authored briefing. Only dedicated hosts request a remote ACK,
        // explicitly marked on the side-filtered authoritative snapshot.
        let ack_required=peer.state.as_ref()
            .is_some_and(|state|state["briefing_requires_ack"]==true) &&
            story_briefing.is_some();
        // A completed K/L dialogue is not an accepted host release until
        // its separate authenticated acknowledgment returns. This prevents
        // gameplay inputs racing the paused server's final briefing tick.
        if ack_required&&!briefing&&!terminal&&!peer.spectator {
            if let Some((world,revision,sequence))=story_briefing {
                let pending=peer.briefing_pending.is_some_and(|(w,r,s,_)|
                    (w,r,s)==(world,revision,sequence));
                if peer.briefing_approved!=story_briefing &&
                    peer.briefing_rejected!=story_briefing && !pending &&
                    peer.connected && peer.authenticated
                {
                    if let Err(error)=peer.briefing_ready(world,revision,sequence) {
                        peer.notice=error.to_string();
                    }
                }
            }
        }
        // The owner and the opposing player remain unable to act until
        // the host has advanced past the same introductory World tick.
        // An acknowledged cue alone does not authorize early commands:
        // its reliable reply may precede the next lossy World snapshot.
        let host_briefing_paused=peer.state.as_ref()
            .is_some_and(|state|state["briefing_paused"]==true);
        let surrender_owner = if !terminal && !briefing && !host_briefing_paused &&
            !peer.spectator && !show_controls_help && !held_fire_active &&
            peer.connected && peer.authenticated {
            peer.state.as_ref().and_then(|state| {
                if state["can_surrender"] != true { return None; }
                Some((peer.host_session_id.clone()?, state["world_id"].as_u64()?,
                    state["episode_revision"].as_u64()?))
            })
        } else { None };
        if menu_surrender_requested {
            surrender_confirmation=surrender_owner.clone();
        }
        // Refresh after network polling: a same-tick authoritative
        // snapshot can change lobby or disconnect admission without
        // advancing simulation. Never trust the earlier UI frame's flag.
        let lobby_waiting=peer.state.as_ref()
            .is_some_and(|state|state["lobby"]["waiting"]==true);
        let reconnect_waiting=peer.state.as_ref()
            .is_some_and(|state|state["waiting_for_player_reconnect"]==true);
        peer.input_suppressed=peer.spectator||terminal||briefing||
            host_briefing_paused||lobby_waiting||reconnect_waiting||
            show_controls_help||menu_action_consumed;
        if !terminal && !lobby_waiting && !reconnect_waiting && !menu_action_consumed &&
            peer.authenticated && peer.connected && !peer.spectator && peer.fleet_practice_pending.is_none()
        {
            if let Some(action) = pushback_ready_input {
                if let Err(error) = peer.send_action(action, "Combat release requested".into()) {
                    peer.notice = error.to_string();
                }
            }
            if let Some((phase, action)) = fleet_practice_input {
                let request = peer.next_request;
                match peer.send_action(action, "Fleet practice transition requested".into()) {
                    Ok(()) => peer.fleet_practice_pending = Some((request, phase)),
                    Err(error) => peer.notice = error.to_string(),
                }
            }
        }
        if lobby_waiting { peer.metrics.lobby_wait_frames+=1; }
        if reconnect_waiting { peer.metrics.reconnect_wait_frames+=1; }
        if let Some(owner) = surrender_confirmation.as_ref() {
            if surrender_owner.as_ref() != Some(owner) ||
                window.is_key_pressed(Key::N,KeyRepeat::No) {
                surrender_confirmation=None;
            } else if window.is_key_pressed(Key::Y,KeyRepeat::No) {
                let (_,world,revision)=owner.clone();
                surrender_confirmation=None;
                let action=json!({"kind":"surrender","input":{
                    "world_id":world,"episode_revision":revision,"side":expected_side
                }});
                if let Err(error)=peer.send_action(action,"Surrender submitted".into()) {
                    peer.notice=error.to_string();
                }
            }
        } else if !menu_action_consumed && window.is_active() && !source_shortcut &&
            window.is_key_pressed(Key::F4,KeyRepeat::No) &&
            !window.is_key_down(Key::LeftShift) &&
            !window.is_key_down(Key::RightShift) {
            surrender_confirmation=surrender_owner;
        }
        peer.input_suppressed |= surrender_confirmation.is_some();
        let speed_scope = if peer.connected && peer.authenticated && peer.time_control_authorized &&
            !terminal && !briefing && !host_briefing_paused && !lobby_waiting && !reconnect_waiting &&
            !show_controls_help && !menu_action_consumed && surrender_confirmation.is_none() &&
            !shooting_menu && !held_fire_active
        {
            peer.state.as_ref().and_then(|state| Some((
                state["world_id"].as_u64()?, state["episode_revision"].as_u64()?,
            )))
        } else { None };
        let speed_button = speed_scope.and_then(|_| speed_button_rect(WIDTH, HEIGHT, 52));
        let pointer_over_speed = speed_button.is_some_and(|rect|
            super::virtual_window_mouse(&window, WIDTH, HEIGHT)
                .is_some_and(|(x, y)| rect.contains(x, y)));
        let speed_ready = window.is_active() && peer.speed_pending.is_none();
        let speed_hovered = speed_ready && pointer_over_speed;
        if speed_button.is_none() || !speed_ready { speed_button_press = false; }
        let speed_clicked = hud_button_clicked(&mut speed_button_press, speed_hovered,
            window.get_mouse_down(MouseButton::Left), last_left);
        if let Some((world, revision)) = speed_scope.filter(|_| speed_ready &&
            (speed_clicked || !source_shortcut && window.is_key_pressed(Key::F12, KeyRepeat::No)))
        {
            speed_button_press = false;
            match peer.request_cycle_speed(world, revision) {
                Ok(()) if speed_clicked => {
                    peer.metrics.speed_button_clicks += 1;
                    audio.click_ui();
                }
                Ok(()) => (),
                Err(error) => peer.notice = error.to_string(),
            }
        }
        let retreat_state = peer.state.as_ref().filter(|state|
            !peer.input_suppressed && !held_fire_active && !shooting_menu &&
            peer.connected && peer.authenticated && state["can_activate_retreat"] == true);
        let retreat_button = retreat_state.and_then(|_| retreat_button_rect(FIELD, HEIGHT, 182));
        let pointer_over_retreat = retreat_button.is_some_and(|rect|
            super::virtual_window_mouse(&window, WIDTH, HEIGHT)
                .is_some_and(|(x, y)| rect.contains(x, y)));
        let retreat_hovered = window.is_active() && pointer_over_retreat;
        if retreat_button.is_none() || !window.is_active() { retreat_button_press = false; }
        let clicked_retreat = hud_button_clicked(&mut retreat_button_press, retreat_hovered,
            window.get_mouse_down(MouseButton::Left), last_left);
        if let Some(state) = retreat_state.filter(|_| window.is_active() &&
            (clicked_retreat || !source_shortcut && window.is_key_pressed(Key::F3, KeyRepeat::No)))
        {
            let action = json!({"kind": "activate_retreat", "input": {
                "world_id": state["world_id"], "episode_revision": state["episode_revision"],
                "side": expected_side,
            }});
            if clicked_retreat {
                peer.metrics.retreat_button_clicks += 1;
                audio.click_ui();
            }
            if let Err(error) = peer.send_action(action, "Retreat activation submitted".into()) {
                peer.notice = error.to_string();
            }
        }
        if peer.input_suppressed {
            // A completed battle has no further physical input boundary,
            // but any other input hold must explicitly release the peer's
            // existing lease before the battle advances again.
            if !terminal && held_fire_active {
                if let Err(error)=peer.release_held_fire() {
                    peer.notice=error.to_string();
                }
            }
            held_fire_active=false;
            held_fire_target=None;
            targeting.set(None);
            patrol_start=None;
            drag_start=None;
            right_press=None;
        }
        if peer.input_suppressed||selected.is_empty() {
            shooting_menu=false;shooting_press=None;
            targeting.set(None);patrol_start=None;drag_start=None;
        }
        if !window.is_active() {
            drag_start=None;patrol_start=None;right_press=None;
            hud_press=None;squad_tab_press=None;shooting_press=None;
            minimap_dragging=false;
        }
        let finale_camera_before_input = camera;
        let mut followed_ship_status = None;
        let mut minimap_toggle_hovered = false;
        let minimap_hud_available = !opening_hud_locked &&
            (finale_focus.is_none() || dialogue_line >= super::campaign_dialogue::PLUTO_FINALE_REVEAL_LINE);
        let minimap_toggle_available = minimap_hud_available && !briefing && !terminal &&
            !show_controls_help && !show_codex && !show_campaign_rewards &&
            surrender_confirmation.is_none();
        if !minimap_toggle_available || !window.is_active() || camera.is_none() {
            minimap_toggle_press = false;
        }
        if !show_controls_help && surrender_confirmation.is_none() {
        if let Some(mut cam)=camera {
            let authored_zoom=peer.state.as_ref().and_then(camera_zoom_limits);
            let camera_motion = peer.state.as_ref().and_then(camera_motion);
            let keys = if shooting_menu {
                if !window.is_key_pressed(Key::Enter, KeyRepeat::No) &&
                    controls.pressed(&window, "Shooting Priority", KeyRepeat::No)
                {
                    shooting_menu = false;
                    shooting_press = None;
                    Vec::new()
                } else {
                    window.get_keys_pressed(KeyRepeat::No)
                }
            } else {
                controls.battle_keys_pressed(&window)
            };
            let shift=window.is_key_down(Key::LeftShift)||
                window.is_key_down(Key::RightShift);
            let control=window.is_key_down(Key::LeftCtrl)||
                window.is_key_down(Key::RightCtrl);
            for key in keys {
                let fit_camera = controls.command_for_key(&window, key, "Fit Camera");
                if peer.spectator && !fit_camera {
                    continue;
                }
                if shooting_menu {
                    let current=usize::from(shooting_focus.saturating_sub(1));
                    let next=match key {
                        Key::Up=>Some(current/10*10+(current%10+9)%10),
                        Key::Down=>Some(current/10*10+(current%10+1)%10),
                        Key::Left=>Some((current+30)%40),
                        Key::Right=>Some((current+10)%40),
                        _=>None,
                    };
                    if let Some(index)=next {shooting_focus=(index+1) as u8;}
                    if key==Key::Enter {
                        match peer.order(&selected,"shooting",
                            json!({"strategy_id":shooting_focus})) {
                            Ok(())=>{
                                shooting_menu=false;shooting_press=None;
                                peer.metrics.shooting_strategy_choices+=1;
                            },
                            Err(error)=>peer.notice=error.to_string(),
                        }
                    } else if key==Key::Backspace {
                        shooting_menu=false;shooting_press=None;
                    }
                    continue;
                }
                // Original Shift shooting priorities 1..16 go directly
                // through the same authenticated "shooting" command as
                // the visible 40-entry picker. This takes priority over
                // earlier native-only Shift+N InAndOut (still on the HUD).
                if !dialogue_skip_key &&
                    !peer.input_suppressed && !selected.is_empty()
                {
                    if let Some(strategy_id)=controls.shooting_for_key(&window, key) {
                        match peer.order(&selected,"shooting",
                            json!({"strategy_id":strategy_id})) {
                            Ok(())=>peer.metrics.shooting_strategy_choices+=1,
                            Err(error)=>peer.notice=error.to_string(),
                        }
                        continue;
                    }
                }
                // The unmodified I key is a display toggle, not a squad
                // command; Shift+I remains the Circle tactical shortcut.
                if controls.command_for_key(&window, key, "Mini Map") { continue; }
                let numbered = controls.squad_number_for_key(key);
                let cycle = !source_shortcut && (key == Key::Tab ||
                    (!shift && matches!(key, Key::PageUp | Key::PageDown)));
                if numbered.is_some() || cycle {
                    if held_fire_active { continue; }
                    if let Some(state)=peer.state.as_ref() {
                        let next=numbered.and_then(|number|numbered_squad(state,u64::from(number)))
                            .or_else(|| cycle.then(|| cycle_numbered_squad(
                                state, &selected, key != Key::PageUp,
                            )).flatten());
                        if let Some(id)=next {
                            selected.clear();selected.push(id);
                            // Numbered and Tab selection can target any
                            // live squad, including those outside the first
                            // twelve rows. Reveal its real roster row without
                            // changing the authoritative selection ordering.
                            if let Some(index)=state["squads"].as_array().into_iter()
                                .flatten().filter(|s|s["owned"]==true)
                                .position(|s|s["owner"]["squad_id"].as_i64()==Some(id)) {
                                if index<squad_list_offset {
                                    squad_list_offset=index;
                                } else if index>=squad_list_offset+12 {
                                    squad_list_offset=index+1-12;
                                }
                            }
                            if let Some(point)=focus_squad(state,id){cam.center=point;}
                            targeting.set(None);patrol_start=None;drag_start=None;
                            peer.notice=format!("Selected source squad {id}");
                        } else {
                            peer.notice="No surviving authored numbered squad for that key".into();
                        }
                    }
                    continue;
                }
                // Keyboard and on-screen buttons share one typed command
                // dispatcher. Source local controls retain their meanings.
                if fit_camera {
                    spectator_follow = None;
                    if let Some(map)=peer.state.as_ref().and_then(bounds) {
                        cam=NativeCamera::fit(map,FIELD,HEIGHT);
                        cam.constrain_source_zoom(authored_zoom,HEIGHT);
                        cam.constrain_stage_pan(map, FIELD, HEIGHT, camera_motion);
                    }
                    continue;
                }
                if shift && !source_shortcut && matches!(key, Key::PageUp | Key::PageDown) {
                    let current=first_selected(peer.state.as_ref(),&selected)
                        .and_then(|s|s["shooting"].as_u64()).unwrap_or(1).clamp(1,40);
                    let next=if key==Key::PageUp{(current+1).min(40)}
                        else{current.saturating_sub(1).max(1)};
                    if let Err(error)=peer.order(&selected,"shooting",
                        json!({"strategy_id":next})) {
                        peer.notice=error.to_string();
                    }
                    continue;
                }
                // Legacy targeting gestures are available when the chord
                // is free in the source shooting and tactical bindings.
                let shifted_action = if shift && !control && !source_shortcut &&
                    !controls.has_native_tactical_chord(&window, key)
                {
                    match key {
                        Key::T=>Some(HudAction::Attack),
                        Key::I=>Some(HudAction::Circle),
                        Key::O=>Some(HudAction::LeftSwipe),
                        Key::U=>Some(HudAction::RightSwipe),
                        Key::N=>Some(HudAction::InAndOut),
                        _=>None,
                    }
                } else { None };
                let action=if key == Key::A && control && !source_shortcut {
                    Some(HudAction::SelectAll)
                } else if shifted_action.is_some() {
                    shifted_action
                } else if key==Key::K && dialogue_skip_key {
                    None
                } else {
                    const ACTIONS: &[(&str,HudAction)] = &[
                        ("Attack on Sight",HudAction::AttackOnSight),
                        ("Cease Fire",HudAction::CeaseFire),
                        ("Point Fire",HudAction::PointFire),
                        ("Guard",HudAction::Guard),
                        ("Mine",HudAction::Mine),
                        ("Heal",HudAction::Heal),
                        ("Retreat",HudAction::Retreat),
                        ("Patrol",HudAction::Patrol),
                        ("Hold",HudAction::Hold),
                        ("Chase",HudAction::Chase),
                        ("Lock On",HudAction::LockOn),
                        ("Match Speed",HudAction::MatchSpeed),
                        ("Free Speed",HudAction::FreeSpeed),
                        ("Beacon",HudAction::Beacon),
                        ("Detonate",HudAction::Detonate),
                        ("Charge",HudAction::Charge),
                        ("Stop Fire",HudAction::StopFire),
                        ("Shooting Priority",HudAction::Shooting),
                    ];
                    ACTIONS.iter().find_map(|&(name,action)|
                        controls.command_for_key(&window, key, name)
                            .then_some(action))
                };
                if let Some(action) = action.filter(|action|
                    !opening_hud_locked || *action != HudAction::Shooting)
                {
                    drag_start=None;patrol_start=None;
                    if let Err(error)=remote_tactical_action(
                        &mut peer,&mut selected,&mut targeting,&mut patrol_start,
                        &mut held_fire_active,&mut held_fire_target,
                        &mut shooting_menu,&mut shooting_focus,action,&mut audio,
                    ) {
                        peer.notice=error.to_string();
                    }
                }
            }
            if !shooting_menu && !show_controls_help && !controls_open && !show_codex &&
                !show_campaign_rewards
            {
                let motion = controls.camera_direction(&window) *
                    cam.pan_distance(elapsed, camera_motion, false);
                if motion != Vec2::ZERO {
                    spectator_follow = None;
                    cam.center += motion;
                    peer.metrics.keyboard_camera_pan_frames += 1;
                }
            }
            let mouse=super::virtual_window_mouse(&window, WIDTH, HEIGHT);
            let map_layout = minimap_hud_available.then(|| peer.state.as_ref().and_then(bounds)
                .and_then(|map| MiniMapLayout::top_right(FIELD, HEIGHT, map))).flatten();
            let pointer_over_map_toggle = minimap_toggle_available && mouse.is_some_and(|(x, y)|
                map_layout.is_some_and(|layout| layout.toggle_rect().contains(x, y)));
            let left = window.get_mouse_down(MouseButton::Left);
            let can_toggle_map = window.is_active() && !shooting_menu && !held_fire_active;
            minimap_toggle_hovered = can_toggle_map && pointer_over_map_toggle;
            let pointer_over_battle_button = pointer_over_map_toggle || pointer_over_retreat || pointer_over_speed;
            if !can_toggle_map { minimap_toggle_press = false; }
            if hud_button_clicked(&mut minimap_toggle_press, minimap_toggle_hovered, left, last_left) {
                show_minimap = !show_minimap;
                minimap_dragging = false;
                peer.metrics.minimap_toggle_clicks += 1;
                audio.click_ui();
            }
            if pointer_over_battle_button && left && !last_left {
                drag_start = None;
                patrol_start = None;
                last_selection_press = None;
                double_left_press = false;
            }
            let minimap = map_layout.filter(|_| show_minimap);
            let authored_edge=peer.state.as_ref().and_then(|state|
                state["camera_edge_scrolling"].as_bool()).unwrap_or(false);
            if controls.edge_scrolling(authored_edge) && window.is_active() && !pointer_over_battle_button &&
                !shooting_menu && !held_fire_active && !show_codex &&
                !show_campaign_rewards
            {
                // Source frame-physical edge panning. Ignore the squad HUD
                // and clickable minimap; neither is part of the battlefield.
                if let Some((x,y))=mouse.filter(|&(x,y)|
                    x>=0.0&&x<FIELD as f32&&y>=0.0&&y<HEIGHT as f32&&
                    !minimap.is_some_and(|layout|layout.world_at(x,y).is_some())) {
                    let pan = cam.edge_pan((x, y), (FIELD, HEIGHT), elapsed, camera_motion);
                    if pan != Vec2::ZERO {
                        spectator_follow = None;
                        cam.center += pan;
                        peer.metrics.camera_edge_pan_frames += 1;
                    }
                }
            }
            // The same camera gestures and authored rates apply to the
            // native desktop and authenticated LAN view.
            if let Some((horizontal,vertical))=window.get_scroll_wheel().filter(|_| !pointer_over_battle_button) {
                // Wheel over the roster scrolls actual squad rows instead
                // of zooming the unrelated battlefield camera.
                if mouse.is_some_and(|(x,y)|
                    x>=FIELD as f32 && x<WIDTH as f32 && y>=145.0 && y<412.0) {
                    if vertical>0.0 {
                        squad_list_offset=squad_list_offset
                            .saturating_sub(vertical.ceil() as usize);
                    } else if vertical<0.0 {
                        squad_list_offset=squad_list_offset
                            .saturating_add((-vertical).ceil() as usize)
                            .min(friendly_count.saturating_sub(12));
                    }
                    squad_tab_press=None;
                } else {
                spectator_follow=None;
                let wheel_pan = cam.wheel_pan((horizontal, vertical), shift, control, camera_motion);
                if !shift && !control && vertical != 0.0 {
                    if let Some((x, y)) = mouse.filter(|&(x, y)|
                        x >= 0.0 && x < FIELD as f32 && y >= 0.0 && y < HEIGHT as f32)
                    {
                        let anchor = if let Some(point) = minimap.and_then(|map| map.world_at(x, y)) {
                            cam.center = point;
                            (FIELD as f32 * 0.5, HEIGHT as f32 * 0.5)
                        } else { (x, y) };
                        if cam.wheel_zoom(vertical, anchor, (FIELD, HEIGHT), authored_zoom, camera_motion) {
                            peer.metrics.camera_wheel_zoom_clamps += 1;
                        }
                    }
                }
                if wheel_pan != Vec2::ZERO {
                    cam.center += wheel_pan;
                    peer.metrics.camera_wheel_pans += 1;
                }
                }
            }
            if !shooting_menu {
                let direction = controls.keyboard_zoom_direction(&window);
                if direction != 0.0 && elapsed > 0.0 {
                    peer.metrics.keyboard_camera_zoom_frames += 1;
                    if cam.keyboard_zoom(direction, elapsed, HEIGHT, authored_zoom) {
                        peer.metrics.keyboard_camera_zoom_clamps += 1;
                    }
                }
            }
            if let Some(state) = peer.state.as_ref() {
                if let Some(id) = state["campaign_dialogue"]["camera_ship"].as_i64() {
                    let subject = state["ships"].as_array().into_iter().flatten()
                        .find(|ship| ship["id"].as_i64() == Some(id) && ship["friendly"] == true);
                    if let Some(position) = subject.and_then(|ship|
                        peer.visual.position(ship, 0, peer.visual.fraction()))
                    {
                        cam.center = position;
                        peer.metrics.campaign_camera_follow_frames += 1;
                    }
                }
                if let Some(map) = bounds(state) {
                    cam.constrain_stage_pan(map, FIELD, HEIGHT, camera_motion);
                }
            }
            if shooting_menu {
                // The shared native 40-strategy grid is a modal. A press
                // must be released over its original strategy before
                // sending the existing authenticated shooting input.
                let left=window.get_mouse_down(MouseButton::Left);
                if left&&!last_left&&window.is_active() {
                    shooting_press=mouse.and_then(|(x,y)|
                        shooting_hit(WIDTH,HEIGHT,x,y));
                    if let Some(id)=shooting_press {shooting_focus=id;}
                }
                if !left&&last_left {
                    let hovered=mouse.and_then(|(x,y)|
                        shooting_hit(WIDTH,HEIGHT,x,y));
                    if let Some(id)=shooting_press.take()
                        .filter(|&id|Some(id)==hovered) {
                        match peer.order(&selected,"shooting",
                            json!({"strategy_id":id})) {
                            Ok(())=>{
                                shooting_menu=false;
                                peer.metrics.shooting_strategy_choices+=1;
                            },
                            Err(error)=>peer.notice=error.to_string(),
                        }
                    }
                }
                // Hover never changes selection: keyboard arrows retain
                // their position until a deliberate mouse press.
                last_left=left;
                last_right=window.get_mouse_down(MouseButton::Right);
                hud_press=None;squad_tab_press=None;
                drag_start=None;right_press=None;
                minimap_dragging=false;
                camera=Some(cam);
            } else {
            let within=mouse.and_then(|(x,y)| {
                (!pointer_over_battle_button && x>=0.0 && x<FIELD as f32 && y>=0.0 && y<HEIGHT as f32 &&
                    !minimap.is_some_and(|layout| layout.world_at(x, y).is_some()))
                    .then_some((x, y))
            });
            // Begin is an edge-triggered gesture, just as on the local
            // native commander. Keeping J held after X cancels fire must
            // not immediately begin another weapon lease in this frame.
            // An already active gesture still sends Aim and End as usual.
            let holding=window.is_active() && controls.manual_fire_down(&window) &&
                !peer.input_suppressed && !peer.held_fire_rejected && within.is_some() &&
                (held_fire_active || (!selected.is_empty() &&
                    controls.manual_fire_started(&window)));
            match (held_fire_active,holding,within) {
                (false,true,Some((x,y))) => {
                    let point=cam.screen_to_world(x,y,FIELD,HEIGHT);
                    match peer.held_fire(&selected,"Begin",Some(point)) {
                        Ok(()) => {
                            held_fire_active=true;held_fire_target=Some(point);
                            targeting.set(None);patrol_start=None;drag_start=None;right_press=None;
                            minimap_dragging=false;
                        },
                        Err(error) => peer.notice=error.to_string(),
                    }
                },
                (true,true,Some((x,y))) => {
                    let point=cam.screen_to_world(x,y,FIELD,HEIGHT);
                    // Camera movement also changes the world aim when the
                    // mouse has not moved. Skip truly unchanged targets.
                    if !held_fire_target.is_some_and(|prior| prior.unity_equal(point)) {
                        match peer.held_fire(&selected,"Aim",Some(point)) {
                            Ok(()) => held_fire_target=Some(point),
                            Err(error) => peer.notice=error.to_string(),
                        }
                    }
                },
                (true,false,_) => {
                    if let Err(error)=peer.release_held_fire() {
                        peer.notice=error.to_string();
                    }
                    held_fire_active=false;held_fire_target=None;
                },
                _ => {},
            }
            let right=window.get_mouse_down(MouseButton::Right);
            let middle=window.get_mouse_down(MouseButton::Middle);
            let minimap_point = mouse.and_then(|(x, y)|
                minimap.and_then(|layout| layout.world_at(x, y)));
            let battlefield_input = window.is_active() && !peer.input_suppressed && !held_fire_active;
            if left && !last_left && window.is_active() {
                drag_start=None;patrol_start=None;
                hud_press = mouse.filter(|_| !peer.spectator && !opening_hud_locked && !pointer_over_battle_button)
                    .and_then(|(x, y)| remote_tactical_hit(
                        x, y, selection_has_beacon_enabled_scout(peer.state.as_ref(), &selected),
                    ));
                squad_tab_press=if hud_press.is_none() && !peer.spectator && !pointer_over_battle_button {
                    peer.state.as_ref().and_then(|state|
                        mouse.and_then(|(x,y)|remote_squad_tab_hit(state,x,y,squad_list_offset)))
                }else{None};
                minimap_dragging=(battlefield_input||peer.spectator)&&
                    targeting.mode.is_none()&&hud_press.is_none()&&
                    squad_tab_press.is_none()&&minimap_point.is_some();
            }
            if !left && last_left {
                let clicked = hud_press.take().filter(|&action| !opening_hud_locked &&
                    mouse.and_then(|(x, y)| remote_tactical_hit(
                        x, y, selection_has_beacon_enabled_scout(peer.state.as_ref(), &selected),
                    )) == Some(action));
                let clicked_tab=squad_tab_press.take().filter(|&id|
                    peer.state.as_ref().and_then(|state|
                        mouse.and_then(|(x,y)|remote_squad_tab_hit(state,x,y,squad_list_offset)))
                        ==Some(id));
                if let Some(id)=clicked_tab.filter(|_| battlefield_input) {
                    peer.metrics.squad_tab_clicks+=1;
                    audio.click_ui();
                    if control {
                        if let Some(index)=selected.iter().position(|&current|current==id) {
                            selected.remove(index);
                        }else{selected.push(id);}
                    }else{
                        selected.clear();selected.push(id);
                        if let Some(state)=peer.state.as_ref() {
                            if let Some(point)=focus_squad(state,id) {cam.center=point;}
                        }
                    }
                    targeting.set(None);patrol_start=None;
                    last_selection_press=None;double_left_press=false;
                }
                if let Some(action)=clicked {
                    peer.metrics.tactical_button_clicks+=1;
                    audio.click_ui();
                    if let Err(error)=remote_tactical_action(
                        &mut peer,&mut selected,&mut targeting,&mut patrol_start,
                        &mut held_fire_active,&mut held_fire_target,
                        &mut shooting_menu,&mut shooting_focus,action,&mut audio,
                    ) {
                        peer.notice=error.to_string();
                    }
                    last_selection_press=None;double_left_press=false;
                }
            }
            if left && minimap_dragging {
                spectator_follow=None;
                if let Some(point) = minimap_point {
                    if !cam.center.unity_equal(point) {
                        cam.center = point;
                        peer.metrics.minimap_camera_moves += 1;
                    }
                    if let Some(map) = peer.state.as_ref().and_then(bounds) {
                        cam.constrain_stage_pan(map, FIELD, HEIGHT, camera_motion);
                    }
                }
            }
            let minimap_release = !left && last_left && minimap_dragging;
            if !left { minimap_dragging = false; }
            if minimap_release { drag_start = None; }
            if middle {
                if let (Some((x,y)),Some((old_x,old_y)))=(mouse,last_middle) {
                    spectator_follow=None;
                    cam.center.x-=(x-old_x)/cam.pixels_per_unit;
                    cam.center.y+=(y-old_y)/cam.pixels_per_unit;
                }
                last_middle=mouse;
            }else{last_middle=None;}
            if !window.is_active() || !peer.spectator || middle || minimap_release || minimap_dragging {
                spectator_press = None;
            } else if left && !last_left {
                spectator_press = within;
            } else if !left && last_left {
                let clicked = spectator_press.take().zip(within).and_then(|((sx, sy), (x, y))|
                    ((sx - x).powi(2) + (sy - y).powi(2) <= 16.0).then_some((x, y)));
                if let (Some((x,y)),Some(state))=(clicked,peer.state.as_ref()) {
                    // Spectators can inspect only ships in the current
                    // host-fog-filtered physical projection. This does
                    // not create a squad selection or player input.
                    let target=hit(state,cam,x,y,&peer.visual,
                        peer.visual.fraction(),false,|_|true,|_|false);
                    spectator_follow=target.and_then(|(kind,ship)|
                        (kind=="ship").then(||Some((
                            state["world_id"].as_u64()?,
                            state["episode_revision"].as_u64()?,
                            ship["id"].as_i64()?,
                        ))).flatten()
                    );
                    peer.notice=if let Some((_,_,id))=spectator_follow {
                        format!("Following visible ship {id}; pan to release")
                    } else {"Spectator camera unlocked".to_owned()};
                }
            }
            if let Some((x,y))=mouse {
                if battlefield_input&&left&&!last_left&&!minimap_dragging&&
                    targeting.pending_request.is_none() &&
                    hud_press.is_none()&&squad_tab_press.is_none()&&within.is_some() {
                    // Source double-click is a second completed selection
                    // press within 250 ms. The release still must be prompt;
                    // a long drag cannot turn into a ship-type selection.
                    double_left_press=targeting.mode.is_none()&&last_selection_press.is_some_and(|previous|
                        now.duration_since(previous)<=Duration::from_millis(250));
                    last_selection_press=targeting.mode.is_none().then_some(now);
                    let origin = cam.screen_to_world(x, y, FIELD, HEIGHT);
                    drag_start = Some((Vec2::new(x, y), origin));
                    if targeting.mode == Some(TargetMode::Patrol) {
                        patrol_start = Some(origin);
                    }
                }
                if battlefield_input&&!left&&last_left&&!minimap_release&&within.is_some() {
                    if targeting.mode.is_some() && drag_start.take().is_some() {
                        if targeting.mode == Some(TargetMode::Patrol) {
                            if let Some(first)=patrol_start.take() {
                                let point=cam.screen_to_world(x,y,FIELD,HEIGHT);
                                let fields=json!({"action":{"Patrol":{
                                    "top_left":{"x":first.x.min(point.x),
                                                "y":first.y.max(point.y)},
                                    "bottom_right":{"x":first.x.max(point.x),
                                                    "y":first.y.min(point.y)}
                                }}});
                                if let Err(error) = targeting.submit(&mut peer, |peer|
                                    peer.order(&selected, "support", fields))
                                {
                                    peer.notice = error.to_string();
                                }
                            }
                        } else if targeting.mode != Some(TargetMode::Guard) {
                            let mode = targeting.mode;
                            if let Err(error) = targeting.submit(&mut peer, |peer|
                                order_at(peer, &selected, cam, x, y, mode))
                            {
                                peer.notice = error.to_string();
                            }
                        }
                    } else if targeting.mode.is_none() {
                        if let Some((start, origin)) = drag_start.take() {
                        if let Some(state)=peer.state.as_ref() {
                            let additive=window.is_key_down(Key::LeftShift)||
                                window.is_key_down(Key::RightShift)||
                                window.is_key_down(Key::LeftCtrl)||
                                window.is_key_down(Key::RightCtrl);
                            let mut additions=Vec::new();
                            let mut replace_selection = !additive;
                            let dragging = battlefield_selection_dragged(start, Vec2::new(x, y));
                            if dragging {
                                last_selection_press=None;
                                double_left_press=false;
                                let end = cam.screen_to_world(x, y, FIELD, HEIGHT);
                                let rectangle = Aabb {
                                    min: Vec2::new(origin.x.min(end.x), origin.y.min(end.y)),
                                    max: Vec2::new(origin.x.max(end.x), origin.y.max(end.y)),
                                };
                                let mut seen = HashSet::new();
                                for ship in state["ships"].as_array().into_iter().flatten().filter(|_|
                                    rectangle.min.x < rectangle.max.x && rectangle.min.y < rectangle.max.y)
                                {
                                    if ship["owned"]!=true {continue;}
                                    let Some(p)=peer.visual.position(
                                        ship,0,peer.visual.fraction(),
                                    ) else {continue;};
                                    if remote_primary_hull(
                                        ship,p,peer.visual.heading_for(
                                            ship,0,peer.visual.fraction()),
                                    ).is_some_and(|hull|hull.overlaps_box(rectangle)) {
                                        if let Some(squad)=squad_for_ship(state,
                                            ship["id"].as_i64().unwrap_or(-1),
                                            ship["side"].as_i64().unwrap_or(0))
                                            .filter(|squad| squad["controllable"]==true) {
                                            if let Some(id)=squad["owner"]["squad_id"].as_i64(){
                                                if seen.insert(id) { additions.push(id); }
                                            }
                                        }
                                    }
                                }
                            } else if let Some((ship, direct)) = selection_hit(
                                state, &peer.visual, cam, (x, y),
                            ) {
                                let select_type = (direct || !additive) && double_left_press &&
                                    last_selection_press.is_some_and(|pressed|
                                        now.duration_since(pressed) <= Duration::from_millis(250));
                                if let Some(ship_type) = ship["ship_type"].as_u64().filter(|_| select_type) {
                                    additions = squads_with_ship_type(state, ship_type);
                                    replace_selection = true;
                                    peer.metrics.ship_type_multiselections += 1;
                                } else {
                                    if ship["owned"] == true {
                                        let squad = ship["id"].as_i64().zip(ship["side"].as_i64())
                                            .and_then(|(id, side)| squad_for_ship(state, id, side))
                                            .filter(|squad| squad["controllable"] == true);
                                        if let Some(id) = squad.and_then(|squad| squad["owner"]["squad_id"].as_i64()) {
                                            additions.push(id);
                                        }
                                    }
                                    replace_selection &= !additions.is_empty();
                                }
                            }
                            double_left_press=false;
                            if replace_selection { selected.clear(); }
                            for id in additions {
                                if !selected.contains(&id){selected.push(id);}
                            }
                        }
                        }
                    }
                }
            }
            // A release outside the captured battlefield (including HUD,
            // minimap or window) never carries a corner into a later drag.
            if !left { drag_start=None;patrol_start=None; }
            if !battlefield_input { right_press=None; }
            // A minimap press sends one move immediately. Only a press
            // that began on the battlefield can become a drag or context click.
            let battlefield_point = mouse.filter(|&(x, y)|
                !pointer_over_battle_button && minimap_point.is_none() && x >= 0.0 && x < FIELD as f32 &&
                y >= 0.0 && y < HEIGHT as f32);
            if battlefield_input && right && !last_right && !pointer_over_battle_button {
                if targeting.mode == Some(TargetMode::Guard) && battlefield_point.is_some() && !selected.is_empty() {
                    if targeting.pending_request.is_none() {
                        right_press = Some(BattlefieldRightPress::GuardTarget);
                    }
                } else if targeting.mode.is_some() {
                    targeting.set(None);
                    patrol_start = None;
                    drag_start = None;
                    right_press = None;
                    peer.notice = "Target selection cancelled".into();
                } else if !selected.is_empty() {
                    if let Some(point) = minimap_point {
                        match peer.order(&selected, "move", json!({
                            "destination": {"x": point.x, "y": point.y}
                        })) {
                            Ok(()) => peer.metrics.minimap_move_orders_submitted += 1,
                            Err(error) => peer.notice = error.to_string(),
                        }
                    } else if let Some((x, y)) = battlefield_point {
                        let point = cam.screen_to_world(x, y, FIELD, HEIGHT);
                        right_press = Some(BattlefieldRightPress::move_from(now, point));
                    }
                }
            }
            if right {
                if let (Some(press), Some((x, y))) = (right_press.as_mut(), battlefield_point) {
                    let point = cam.screen_to_world(x, y, FIELD, HEIGHT);
                    if targeting.mode.is_none() && press.should_move(now, point) {
                        match peer.order(&selected, "move", json!({
                            "destination": {"x": point.x, "y": point.y}
                        })) {
                            Ok(()) => peer.metrics.right_drag_move_orders_submitted += 1,
                            Err(error) => peer.notice = error.to_string(),
                        }
                    }
                }
            } else if last_right {
                if let (Some(press), Some((x, y))) = (right_press.take(), battlefield_point) {
                    match press {
                        BattlefieldRightPress::GuardTarget if targeting.mode == Some(TargetMode::Guard) => {
                            if let Err(error) = targeting.submit(&mut peer, |peer|
                                order_at(peer, &selected, cam, x, y, Some(TargetMode::Guard)))
                            {
                                peer.notice = error.to_string();
                            }
                        }
                        BattlefieldRightPress::Move(_) if targeting.mode.is_none() => {
                            if let Err(error) = order_at(&mut peer, &selected, cam, x, y, None) {
                                peer.notice = error.to_string();
                            }
                        }
                        _ => {}
                    }
                }
            }
            if let Some((world,revision,id))=spectator_follow {
                let current=peer.state.as_ref().filter(|state|
                    state["world_id"].as_u64()==Some(world) &&
                    state["episode_revision"].as_u64()==Some(revision));
                let ship=current.and_then(|state|
                    state["ships"].as_array()?.iter().find(|ship|
                        ship["id"].as_i64()==Some(id)));
                if let Some(point)=ship.and_then(|ship|
                    peer.visual.position(ship,0,peer.visual.fraction())) {
                    cam.center=point;
                    peer.metrics.spectator_follow_frames += 1;
                    followed_ship_status = ship.and_then(|ship| {
                        let name = ship["ship_type"].as_u64()
                            .and_then(|kind| u8::try_from(kind).ok())
                            .and_then(|kind| source_ship_catalog().by_type(kind))
                            .map_or("Unknown ship", |class| class.name.as_str());
                        Some((name, i32::try_from(ship["health"].as_i64()?).ok()?,
                            i32::try_from(ship["max_health"].as_i64()?).ok()?))
                    });
                    if let Some(map)=current.and_then(bounds) {
                        cam.constrain_stage_pan(map, FIELD, HEIGHT, camera_motion);
                    }
                } else {
                    spectator_follow=None;
                }
            }
            last_left=left;last_right=right;
            camera=Some(cam);
            }
        }
        } else {
            // Remember button states but do not interpret any held gesture
            // as a new press when the overlay is dismissed.
            last_left=window.get_mouse_down(MouseButton::Left);
            last_right=window.get_mouse_down(MouseButton::Right);
        }
        // A real selection is checkpointed because Pluto II gates its
        // tutorial on selecting the original Scout. Hover is UI-only.
        if let Err(error) = peer.publish_selection(&selected) {
            peer.notice = error.to_string();
        }
        let range_overlay_active = window.is_active() && !peer.input_suppressed &&
            controls.weapon_ranges_down(&window);
        // Releasing the key withdraws interest, even if the selection and
        // simulation tick have not changed. This is presentation only.
        if peer.connected && peer.authenticated && !peer.spectator {
            if let Some(state)=peer.state.as_ref() {
                let request=(
                    state["world_id"].as_u64().unwrap_or(0),
                    state["episode_revision"].as_u64().unwrap_or(0),
                    if range_overlay_active && !peer.input_suppressed {
                        PeerClient::selected_owners(state,&selected)
                    } else { Vec::new() },
                );
                if sent_weapon_overlay.as_ref()!=Some(&request) {
                    if request.2.is_empty() &&
                        sent_weapon_overlay.as_ref().is_none_or(|previous|previous.2.is_empty())
                    {
                        sent_weapon_overlay=Some(request);
                    } else {
                        let frame=json!({"kind":"weapon_overlay","world_id":request.0,
                            "episode_revision":request.1,"squads":&request.2});
                        let notice=peer.notice.clone();
                        match peer.enqueue_request(frame,notice) {
                            Ok(())=>sent_weapon_overlay=Some(request),
                            Err(error)=>peer.notice=error.to_string(),
                        }
                    }
                }
            }
        }
        let minimap_visible = show_minimap && minimap_hud_available;
        let finale_reveal = finale_focus.is_some() &&
            dialogue_line >= super::campaign_dialogue::PLUTO_FINALE_REVEAL_LINE;
        if let (Some(focus), Some(cam), Some(state)) =
            (finale_focus.filter(|_| finale_reveal), camera.as_mut(), peer.state.as_ref())
        {
            if let Some(map) = bounds(state) {
                let count = state["campaign_dialogue"]["line_count"].as_u64().unwrap_or(0) as usize;
                let skipped = dialogue_line >= count;
                if let Some(prior) = finale_camera_before_input.filter(|_| !skipped) {
                    *cam = prior;
                }
                if pluto_finale_camera.advance(cam, focus, map, (FIELD, HEIGHT), elapsed, skipped) {
                    peer.metrics.pluto_finale_camera_frames += 1;
                }
            }
        } else {
            pluto_finale_camera = Default::default();
        }
        let visual_fraction = peer.visual.fraction();
        if visual_fraction < 1.0 && !peer.visual.previous.is_empty() {
            peer.metrics.interpolated_draw_frames += 1;
        }
        let artwork_started=Instant::now();
        if let (Some(state),Some(cam))=(peer.state.as_ref(),camera) {
            artwork.paint(state,cam,&peer.visual,visual_fraction,
                &mut peer.metrics,show_art,finale_reveal,&selected);
        }
        let artwork_seconds=artwork_started.elapsed().as_secs_f64();
        peer.metrics.artwork_seconds+=artwork_seconds;
        peer.metrics.artwork_max_seconds=peer.metrics.artwork_max_seconds.max(artwork_seconds);
        let mut hulls = 0_u64;
        let mut terrain_sprites = 0_u64;
        let mut map_object_health_bars = 0_u64;
        let mut map_ships = 0_u64;
        let mut map_terrain = 0_u64;
        let mut map_objectives = 0_u64;
        let mut fog_masked = 0_u64;
        let mut fog_textured = 0_u64;
        let mut combat_hud_draws = [0_u64; 14];
        let hud_started=Instant::now();
        draw(&mut pixels,peer.state.as_ref(),camera,&selected,squad_list_offset,&peer.notice,
            expected_side,targeting.mode,patrol_start,&peer.metrics,dialogue_line,
            dialogue_intro_waiting,
            held_fire_active,shooting_menu,shooting_focus,
            &peer.visual,visual_fraction,
            if dialogue_reveal_forced { 1_000_000.0 } else {
                now.saturating_duration_since(dialogue_reveal_started).as_secs_f32()
            },
            controls.show_campaign_tooltips(), carrier_tutorial,
            commander_name.as_deref(), &artwork,show_art,range_overlay_active,
            minimap_visible, peer.spectator,
            &mut combat_hud_draws, &mut hulls, &mut terrain_sprites,
            &mut map_object_health_bars,
            &mut map_ships, &mut map_terrain, &mut map_objectives,
            &mut fog_masked, &mut fog_textured);
        let minimap_toggle = if minimap_toggle_available && !shooting_menu {
            peer.state.as_ref().and_then(bounds)
                .and_then(|map| MiniMapLayout::top_right(FIELD, HEIGHT, map))
        } else { None };
        if let Some(layout) = minimap_toggle {
            layout.draw_toggle(&mut pixels, WIDTH, show_minimap, minimap_toggle_hovered);
        }
        if let Some(rect) = retreat_button.filter(|_| !shooting_menu) {
            draw_retreat_button(&mut pixels, WIDTH, rect, retreat_hovered);
        }
        if let (Some(state), Some(cam)) = (peer.state.as_ref(), camera) {
            let scope = (state["world_id"].as_u64().unwrap_or(0),
                state["episode_revision"].as_u64().unwrap_or(0));
            let dialogue = &state["campaign_dialogue"];
            if !peer.input_suppressed && peer.connected && peer.authenticated &&
                controls.show_campaign_tooltips()
            {
                let hull = dialogue["reinforcements_scout"].as_i64().and_then(|id| {
                    let ship = state["ships"].as_array()?.iter()
                        .find(|ship| ship["id"].as_i64() == Some(id) && ship["owned"] == true)?;
                    let bounds = ship["collider_bounds"].as_array().filter(|b| b.len() == 2)?;
                    let rendered = peer.visual.position(ship, 0, visual_fraction)?;
                    let offset = rendered - position(ship)?;
                    Some(Aabb {
                        min: point_from_wire(&bounds[0])? + offset,
                        max: point_from_wire(&bounds[1])? + offset,
                    })
                });
                if let Some(hull) = hull {
                    let show_instruction = dialogue["line_count"].as_u64()
                        .is_none_or(|count| dialogue_line as u64 >= count);
                    peer.metrics.pluto_scout_selection_marker_frames += u64::from(
                        super::campaign_dialogue::draw_pluto_scout_selection(
                            &mut pixels, WIDTH, FIELD, cam, hull, show_instruction,
                        ),
                    );
                }
            }
            let scout_moved = dialogue["scout_moved_from_start"].as_bool();
            if let Some(hint) = pluto_scout_tutorial
                .update(scope, scout_moved, cam.center, now, controls.wasd_camera(),
                    controls.has_custom_camera_bindings())
                .filter(|_| controls.show_campaign_tooltips() && !briefing &&
                    peer.connected && peer.authenticated && !peer.spectator)
            {
                super::campaign_dialogue::PlutoScoutTutorial::draw(&mut pixels, WIDTH, FIELD, hint);
                peer.metrics.pluto_scout_hint_frames += 1;
            }
        }
        // Remote selection geometry reads only the host's already-filtered
        // visible ships. Do not query private enemies, guess mineral values,
        // or send a new host command just to draw this tooltip.
        let inspect = window.is_active() && peer.connected && !terminal &&
            peer.authenticated && !show_controls_help &&
            !show_battle_menu && surrender_confirmation.is_none() &&
            !shooting_menu && targeting.mode.is_none() && !held_fire_active &&
            !minimap_dragging && drag_start.is_none() &&
            !window.get_mouse_down(MouseButton::Left) &&
            !window.get_mouse_down(MouseButton::Right);
        if !inspect {
            hovered_ship=None;
            hover_started=now;
        } else if now.duration_since(hover_sampled)>=Duration::from_millis(100) {
            hover_sampled=now;
            let candidate=peer.state.as_ref().zip(camera).and_then(|(state,cam)| {
                super::virtual_window_mouse(&window, WIDTH, HEIGHT).and_then(|(x,y)| {
                    if x<0.0||y<0.0||x>=FIELD as f32||y>=HEIGHT as f32 ||
                        minimap_toggle.is_some_and(|layout| layout.toggle_rect().contains(x, y)) ||
                        retreat_button.is_some_and(|rect| rect.contains(x, y)) ||
                        (minimap_visible && bounds(state)
                            .and_then(|map|MiniMapLayout::top_right(FIELD,HEIGHT,map))
                            .is_some_and(|map|map.world_at(x,y).is_some())) {
                        return None;
                    }
                    hit(state,cam,x,y,&peer.visual,visual_fraction,finale_reveal,
                        |_|true, |_|false,
                    ).and_then(|(kind,ship)|
                        (kind=="ship").then(||ship["id"].as_i64()).flatten())
                })
            });
            if candidate!=hovered_ship {
                hovered_ship=candidate;
                hover_started=now;
            }
        }
        // Request one player-owned ship's genuine career counters only
        // after a sustained hover. A remote World snapshot remains shared
        // between cooperative commanders and does not copy the fleet ledger
        // or reveal enemy career information.
        if inspect && !peer.spectator &&
            now.duration_since(hover_started)>=Duration::from_secs(1)
        {
            let target=peer.state.as_ref().and_then(|state| {
                let id=hovered_ship?;
                let owned=state["ships"].as_array()?.iter().any(|ship|
                    ship["id"].as_i64()==Some(id) && ship["owned"]==true);
                if !owned { return None; }
                Some((state["world_id"].as_u64()?,
                    state["episode_revision"].as_u64()?,id))
            });
            if let Some((world,revision,id))=target {
                let current_tick=peer.state.as_ref()
                    .and_then(|state|state["tick"].as_u64()).unwrap_or(0);
                let refresh_after=peer.state.as_ref()
                    .and_then(|state|state["fixed_step_seconds"].as_f64())
                    .filter(|dt|dt.is_finite() && *dt>0.0)
                    .map(|dt|(1.0/dt).ceil().max(1.0) as u64).unwrap_or(50);
                let fresh=peer.inspection_result.as_ref().is_some_and(|value|
                    value.target == (world, revision, id) &&
                    current_tick < value.sample_tick.saturating_add(refresh_after));
                if !fresh && peer.inspection_pending.is_none() {
                    let request=peer.next_request;
                    let frame=json!({
                        "kind":"inspect_ship","world_id":world,
                        "episode_revision":revision,"ship_id":id,
                    });
                    let notice=peer.notice.clone();
                    match peer.enqueue_request(frame,notice) {
                        Ok(())=>{
                            peer.inspection_pending=Some((world,revision,id,request));
                            peer.metrics.inspection_requests_sent+=1;
                        }
                        Err(error)=>peer.notice=error.to_string(),
                    }
                }
            }
        }
        if inspect && now.duration_since(hover_started)>=Duration::from_secs(1) {
            if let Some(ship)=peer.state.as_ref().and_then(|state|
                state["ships"].as_array()).into_iter().flatten().find(|ship|
                    ship["id"].as_i64()==hovered_ship
            ) {
                let ship_type = ship["ship_type"].as_u64()
                    .and_then(|kind| u8::try_from(kind).ok());
                let name=ship_type.and_then(|kind|source_ship_catalog().by_type(kind))
                    .map_or("Unknown ship",|class|class.name.as_str());
                let owner=match ship["side"].as_i64() {
                    Some(1)=>"Bees", Some(2)=>"Humans", _=>"Neutral",
                };
                let title=format!("{name}  |  {owner}");
                let health=format!("Health: {} / {}",
                    ship["health"].as_i64().unwrap_or(0),
                    ship["max_health"].as_i64().unwrap_or(0));
                let tsv=match (ship["tsv"].as_i64(),ship["base_tsv"].as_i64()) {
                    (Some(now),Some(max))=>format!("TSV: {now} / {max}"),
                    _=>"TSV: private enemy fleet data".to_owned(),
                };
                let identity=format!("Physical ship: {}",
                    ship["id"].as_i64().unwrap_or(0));
                let status=if ship["owned"]==true {
                    "Orders: controlled by your fleet"
                } else if ship["friendly"]==true {
                    "Orders: allied fleet"
                } else { "Orders: hostile or neutral" };
                let mut lines=vec![title,health,tsv,identity,status.to_owned()];
                if ship["owned"]==true {
                    if ship["ship_type"].as_u64()==Some(0) {
                        let queued=ship["barge_charge_queued"].as_bool();
                        let available=ship["barge_charge_input_available"].as_bool();
                        let detail=match (queued,available) {
                            (Some(true),_) => "Charge: next activation queued",
                            (_,Some(true)) => "Charge: Q to activate or queue",
                            (_,Some(false)) => "Charge: currently unavailable",
                            _ => "Charge: no source player capability",
                        };
                        lines.push(detail.to_owned());
                    }
                    if let Some(result) = peer.inspection_result.as_ref() {
                        let (world, revision, id) = result.target;
                        let current=peer.state.as_ref().is_some_and(|state|
                            state["world_id"].as_u64()==Some(world) &&
                            state["episode_revision"].as_u64()==Some(revision));
                        if current && ship["id"].as_i64()==Some(id) {
                            let miner = matches!(ship_type, Some(4 | 9));
                            if let Some(career) = &result.career {
                                append_fleet_career(&mut lines, career,
                                    ship_type.unwrap_or(u8::MAX), miner);
                            } else {
                                lines.push("Permanent FleetShip career unavailable".to_owned());
                            }
                            if let Some(in_combat) = result.in_combat {
                                lines.push(format!("Combat activity: {}",
                                    if in_combat { "Engaged" } else { "Idle" }));
                            }
                            if let Some(stats) = &result.stats {
                                let kills=stats["source_kills"].as_u64()
                                    .map(|value|value.to_string())
                                    .unwrap_or_else(||"unavailable".to_owned());
                                lines.push(format!(
                                    "This battle: {} shots | {kills} kills",
                                    stats["observed_turret_shots"].as_u64().unwrap_or(0),
                                ));
                                lines.push(format!(
                                    "Damage: {} dealt | {} received (TSV)",
                                    stats["enemy_tsv_damage_done"].as_u64().unwrap_or(0),
                                    stats["tsv_damage_received"].as_u64().unwrap_or(0),
                                ));
                                if miner {
                                    if let Some(mined) = result.minerals {
                                        lines.push(format!(
                                            "Minerals mined this battle: {mined}",
                                        ));
                                    }
                                }
                                if stats["special_actions_recorded"] == true {
                                    let special=match ship["ship_type"].as_u64() {
                                        Some(0)=>Some(("Charges started","barge_charges_started")),
                                        Some(10)=>Some(("Explosions","fire_barge_explosions")),
                                        Some(17)=>Some(("Minions spawned","queen_minions_spawned")),
                                        Some(18)=>Some(("Beacons deployed","scout_beacons_deployed")),
                                        Some(19)=>Some(("Bombs dropped","striker_bombs_dropped")),
                                        Some(22)=>Some(("Detonations","yellow_jacket_detonations")),
                                        _=>None,
                                    };
                                    if let Some((label,key))=special {
                                        if let Some(count)=stats[key].as_u64() {
                                            lines.push(format!("{label} this battle: {count}"));
                                        }
                                    }
                                } else if matches!(ship_type, Some(0 | 10 | 17 | 18 | 19 | 22)) {
                                    lines.push("This battle's special action history unavailable".to_owned());
                                }
                            } else {
                                lines.push("This battle's activity is unavailable".to_owned());
                            }
                        }
                    }
                }
                let text=lines.iter().map(String::as_str).collect::<Vec<_>>();
                NativeSoftwareRenderer::draw_ship_inspection_panel(
                    &mut pixels,WIDTH,HEIGHT,&text,
                );
                inspection_frames+=1;
            }
        }
        peer.metrics.map_object_health_bars += map_object_health_bars;
        peer.metrics.weapon_range_draws += combat_hud_draws[0];
        peer.metrics.weapon_charge_draws += combat_hud_draws[1];
        peer.metrics.weapon_aim_draws += combat_hud_draws[2];
        peer.metrics.command_target_draws += combat_hud_draws[3];
        peer.metrics.striker_bomb_indicator_draws += combat_hud_draws[4];
        peer.metrics.weapon_contact_draws += combat_hud_draws[5];
        peer.metrics.weapon_obstructed_contact_draws += combat_hud_draws[6];
        peer.metrics.destination_marker_draws += combat_hud_draws[7];
        peer.metrics.point_fire_marker_draws += combat_hud_draws[12];
        peer.metrics.attached_bomb_draws += combat_hud_draws[13];
        peer.metrics.scout_alarm_frames += combat_hud_draws[8];
        peer.metrics.scout_beacon_charge_bar_draws += combat_hud_draws[9];
        peer.metrics.pluto_tutorial_control_highlights += combat_hud_draws[10];
        peer.metrics.campaign_mining_progress_draws += combat_hud_draws[11];
        // The local client shows the selection box while dragging. Draw
        // only the current screen-space intent; the real ship collisions
        // are evaluated from the host-supplied hulls on release.
        if !shooting_menu && (targeting.mode.is_none() || targeting.mode == Some(TargetMode::Patrol)) &&
            !minimap_dragging && window.is_active() && !held_fire_active &&
            window.get_mouse_down(MouseButton::Left)
        {
            if let (Some((start, origin)), Some((mx, my)), Some(cam)) =
                (drag_start, super::virtual_window_mouse(&window, WIDTH, HEIGHT), camera)
            {
                let (x,y)=(mx as i32,my as i32);
                // Match the stored world corner used when the order is
                // released, even if the camera pans during the drag.
                let (sx, sy) = screen(cam, origin);
                if (0.0..FIELD as f32).contains(&mx) && (0.0..HEIGHT as f32).contains(&my) &&
                    battlefield_selection_dragged(start, Vec2::new(mx, my))
                {
                    outline(&mut pixels,sx.min(x),sy.min(y),
                        (sx-x).abs(),(sy-y).abs(),0xe2c473);
                    peer.metrics.selection_drag_preview_frames+=1;
                }
            }
        }
        peer.metrics.fog_masked_pixels += fog_masked;
        peer.metrics.fog_source_texture_pixels += fog_textured;
        peer.metrics.obstacle_hull_draws += hulls;
        peer.metrics.terrain_sprite_draws += terrain_sprites;
        peer.metrics.minimap_ship_markers += map_ships;
        peer.metrics.minimap_terrain_markers += map_terrain;
        peer.metrics.minimap_objective_markers += map_objectives;
        // A terminal outcome is reliable and survives transport closure,
        // even if the replaceable final world_state could not drain.
        if let Some(result) = peer.battle_result_receipt.as_deref() {
            text::draw_at(&mut pixels, WIDTH, 10, HEIGHT-61,
                text::fit(result, FIELD-20), 1, [255, 211, 130]);
            // Up to 24 source ship classes form at most five rows of five.
            // Preserve the complete terminal casualty report above the
            // reliable battle and campaign receipts.
            for (index, line) in peer.battle_loss_breakdown.iter().rev().take(5).enumerate() {
                text::draw_at(&mut pixels, WIDTH, 10, HEIGHT-79-index*18,
                    text::fit(line, FIELD-20), 1, [255, 211, 130]);
            }
        }
        // The authoritative commit receipt outlives the last world frame and
        // socket close. A transport status line cannot hide saved progression.
        if let Some(receipt) = peer.campaign_receipt.as_deref() {
            text::draw_at(&mut pixels, WIDTH, 10, HEIGHT-43,
                text::fit(receipt, FIELD-20), 1, [255, 211, 130]);
        }
        if peer.spectator && peer.connected {
            super::draw_spectator_camera_status(&mut pixels, WIDTH, FIELD, followed_ship_status);
        }
        if let Some(FishTankScoreboard { episode, total, finished, score, history }) =
            peer.fish_tank_result.map(|(_, score)| score).or_else(|| peer.state.as_ref()
                .and_then(|state| FishTankScoreboard::from_wire(&state["fish_tank_series"])))
        {
            super::draw_fish_tank_score(&mut pixels, WIDTH, FIELD, episode, total, finished, score, history);
        }
        if let Some(speed)=peer.state.as_ref()
            .and_then(|state|state["game_speed"].as_f64())
        {
            if let Some(rect) = speed_button.filter(|_| !shooting_menu) {
                draw_speed_button(&mut pixels, WIDTH, rect, speed, speed_hovered);
            } else {
                text::draw_at(&mut pixels,WIDTH,12,20,
                    &format!("Host speed: {speed}x"),1,[198,231,248]);
            }
        }
        if let Some(state)=peer.state.as_ref().filter(|state|
            state["lobby"]["waiting"]==true)
        {
            let sides=state["lobby"]["ready_sides"].as_array()
                .map_or_else(String::new, |items|
                    items.iter().filter_map(|side|side.as_i64())
                        .map(|side|side.to_string()).collect::<Vec<_>>().join(", "));
            let admitted=state["lobby"]["ready_sides"].as_array()
                .map_or(0,Vec::len);
            let required=state["lobby"]["required_sides"].as_array()
                .map_or(0,Vec::len);
            let ready=peer.lobby_ready_approved.is_some();
            let prompt=if peer.spectator { "Waiting for commanders" }
                else if ready { "You are ready" }
                else if peer.lobby_ready_pending.is_some() { "Waiting for ready ACK" }
                else { "Press Enter to ready" };
            text::draw_at(&mut pixels,WIDTH,12,HEIGHT-96,
                text::fit(&format!(
                    "MATCH LOBBY: {admitted}/{required} sides ready ({sides}) - {prompt}"
                ),FIELD-22),1,[255,211,130]);
        }
        if let Some(state)=peer.state.as_ref().filter(|state|
            state["waiting_for_player_reconnect"]==true)
        {
            let connected=state["connected_commander_sides"].as_array()
                .map_or_else(String::new,|sides|
                    sides.iter().filter_map(|side|side.as_i64())
                        .map(|side|side.to_string()).collect::<Vec<_>>().join(", "));
            let hint=if state["forfeit_claim_available"]==true {
                " - Shift+F4: claim forfeit (host adjudicates)"
            } else { " - reconnection grace active" };
            text::draw_at(&mut pixels,WIDTH,12,HEIGHT-96,
                text::fit(&format!(
                    "MATCH PAUSED: waiting for disconnected commander - connected sides: {connected}{hint}"
                ),FIELD-22),1,[255,211,130]);
        }
        if peer.state.as_ref().is_some_and(|state|
            state["commander_paused"] == true)
        {
            text::draw_at(&mut pixels,WIDTH,12,36,
                if peer.pause_owned {
                    "Battle paused - Space to release your pause"
                } else if peer.spectator && peer.time_control_authorized {
                    "Fish Tank paused by another spectator"
                } else if peer.spectator {
                    "Battle paused by a commander"
                } else { "Battle paused by another commander" },
                1,[255,211,130]);
        }
        if controls_open {
            controls.draw(&mut pixels,WIDTH,HEIGHT);
        } else if surrender_confirmation.is_some() {
            NativeSoftwareRenderer::draw_surrender_panel(&mut pixels,WIDTH,HEIGHT);
        } else if show_campaign_rewards && !peer.campaign_reward_details.is_empty() {
            let total=peer.campaign_reward_details.len();
            let start=campaign_rewards_scroll.min(total.saturating_sub(18));
            let end=(start+18).min(total);
            let counter=format!("Committed lines {}–{} of {}",start+1,end,total);
            let mut rows=vec![
                "SAVED CAMPAIGN RESULT / FLEET AWARDS",
                "F9 / Esc close  |  Up/Down/PgUp/PgDn scroll",
                counter.as_str(),
                "",
            ];
            rows.extend(peer.campaign_reward_details[start..end]
                .iter().map(String::as_str));
            NativeSoftwareRenderer::draw_help_panel(
                &mut pixels,WIDTH,HEIGHT,&rows,&[1,2],
            );
        } else if show_battle_menu {
            let rows:&[&str]=&[
                "BEES NATIVE / ONLINE BATTLE MENU",
                "Esc or R: return to the live battle",
                "H or F1: open multiplayer controls",
                "C or F2: inspect the Fleet Codex",
                "S: request surrender (commander only; confirmation required)",
                "Q: disconnect from the host and close this window",
                "Enter: ready match  Shift+F4: claim opponent forfeit after grace",
                if peer.time_control_authorized {
                    "Space: pause/resume authoritative battle"
                } else if peer.spectator {
                    "Space: pause local soundtrack only"
                } else { "Space: pause/resume" },
                if peer.time_control_authorized {
                    "N: single physical tick   F12: speed 1x/1.5x/2x"
                } else { "No shared time control for this observer seat" },
            ];
            NativeSoftwareRenderer::draw_help_panel(
                &mut pixels,WIDTH,HEIGHT,rows,&[0,6],
            );
        } else if show_codex {
            let known=codex_seen.iter().enumerate()
                .filter_map(|(kind,seen)| (*seen &&
                    kind!=usize::from(bees_sim::ship_assets::HUMAN_TARGET_TYPE))
                    .then_some(kind as u8)).collect::<Vec<_>>();
            let focus=known.iter().position(|&kind|kind==codex_selected).unwrap_or(0);
            let mut lines=vec![
                "UNITED FLEET CODEX".to_owned(),
                "F2/Esc back   Up/Down browse classes   Left/Right scroll description".to_owned(),
                format!("Source-identified classes: {}   Current: {} / {}",
                    known.len(),(focus+1).min(known.len()),known.len()),
                " ".to_owned(),
            ];
            if let Some(ship)=known.get(focus)
                .and_then(|&kind|native_codex().ships.get(usize::from(kind)))
            {
                lines.push(format!("{} (type {})",ship.name,ship.ship_type));
                lines.push(format!("Health: {}    TSV: {}    Vision: {}    Speed: {}",
                    ship.health,ship.tsv,ship.sight,ship.speed));
                lines.push(format!("Range: {}    Power: {}    Rate of fire: {}",
                    ship.range,ship.power,ship.rate_of_fire));
                let sample=peer.state.as_ref().and_then(|state|
                    state["ships"].as_array()).and_then(|ships|ships.iter().find(|visible|
                        visible["ship_type"].as_u64()==Some(u64::from(ship.ship_type))
                    )).map(|visible|
                        format!("Current visible hull: {} / {} HP",
                            visible["health"].as_i64().unwrap_or(0),
                            visible["max_health"].as_i64().unwrap_or(0))
                    ).unwrap_or_else(||
                        "No currently visible physical hull of this type".into());
                lines.push(sample);
                lines.push(" ".to_owned());
                lines.extend(codex_description_lines.iter()
                    .skip(codex_description_scroll).take(13).cloned());
                if codex_description_lines.len()>13 {
                    lines.push(format!("Description: {}-{} of {} lines",
                        codex_description_scroll+1,
                        (codex_description_scroll+13).min(codex_description_lines.len()),
                        codex_description_lines.len()));
                }
            } else {
                lines.push("No enemy or friendly ship classes discovered".into());
            }
            let refs=lines.iter().map(String::as_str).collect::<Vec<_>>();
            NativeSoftwareRenderer::draw_help_panel(
                &mut pixels,WIDTH,HEIGHT,&refs,&[1,2,4],
            );
        } else if show_controls_help {
            let lines = &[
                "BEES NATIVE / MULTIPLAYER CONTROLS",
                "F1/Esc: close   F2: Codex   Shift+F5: hotkey settings",
                "F9: inspect the authenticated committed campaign rewards",
                "SELECTION",
                "Left click: ship   Drag: box select   Double click: ship type",
                "Ctrl+click: add/remove   Ctrl+A: all   1-0: numbered squads",
                "Tab / PgUp / PgDn: cycle original squads",
                "CAMERA / DISPLAY",
                if controls.wasd_camera() { "WASD / arrows / middle-drag: pan   Wheel or =/-: zoom" }
                else { "Right: move / attack   Middle-drag or arrows: pan   Wheel or =/-: zoom" },
                "Z: fit   Hold R: ranges   M: map   F6: art   Shift+F6: edge pan",
                "Shift+wheel: horizontal pan   Ctrl+wheel: vertical pan",
                "COMMANDS",
                "C: hold   Shift+W: attack on sight   V: cease fire   E: chase",
                "G: guard   P: patrol   L: mine   H: heal   N: retreat",
                if controls.wasd_camera() { "Alt+S: priority picker   Alt+A/S/D/W: native shortcuts" }
                else { "S: priority picker   Shift+letter: direct source priorities 1-16" },
                "K: beacon   Shift+I: detonate   Q: charge (queues during cooldown)",
                "T: point fire   Hold F: fire   W: range+fire   X: stop",
                "Shift+Q/W/E/R/T/Y/U/I/O/P: source tactical orders",
                "NETWORK / AUDIO",
                "F4: surrender   Shift+F4: claim forfeiture   F5: reconnect",
                "F8: network measurements",
                "F7: mute   F10/F11: effects   Shift+F10/F11: music",
                "Enter: ready two-player match   Space: shared pause",
                "N: single tick   F12: game speed 1x/1.5x/2x",
            ];
            if peer.spectator {
                // The observer may navigate the native camera, artwork,
                // local soundtrack and diagnostics, but no control exists
                // to arm a source command or release a campaign briefing.
                let observer_help = &[
                    if peer.time_control_authorized {
                        "FISH TANK - NO FLEET COMMAND AUTHORITY"
                    } else { "AUTHENTICATED SPECTATOR - READ ONLY" },
                    "Side-filtered battlefield and original fog of war",
                    "CAMERA / DISPLAY",
                    "Click a visible ship: follow it  |  Pan: stop following",
                    "Click or drag minimap: reposition camera",
                    if controls.wasd_camera() { "WASD / arrows: pan   Wheel or =/-: zoom   Z: fit map" }
                    else { "Arrows: pan   Wheel or =/-: zoom   Z: fit map" },
                    "Shift+wheel: horizontal pan   Ctrl+wheel: vertical pan",
                    "Hold R: weapon ranges   F6: source art / fast view",
                    "NETWORK / AUDIO",
                    "F5: reconnect   F8: network measurements",
                    "F7: mute   F10/F11: effects   Shift+F10/F11: music",
                    if peer.time_control_authorized {
                        "Space: battle pause   N: single tick   F12: speed"
                    } else { "Space: pause local soundtrack (not the battle)" },
                    "No fleet orders, surrender or campaign acknowledgments",
                    "Press F1 or Escape to close this panel",
                ];
                NativeSoftwareRenderer::draw_help_panel(
                    &mut pixels, WIDTH, HEIGHT, observer_help, &[2,6,10],
                );
            } else {
                NativeSoftwareRenderer::draw_help_panel(
                    &mut pixels, WIDTH, HEIGHT, lines, &[2, 6, 10, 17],
                );
            }
        }
        if show_diagnostics && !show_controls_help {
            let frames=peer.metrics.frames_rendered.max(1) as f64;
            let polls=peer.metrics.network_poll_samples.max(1) as f64;
            let uptime=started.elapsed().as_secs_f64().max(0.001);
            let latency=if peer.metrics.order_ack_latency_samples>0 {
                format!("{:.1}",peer.metrics.order_ack_latency_sum_seconds*1000.0/
                    peer.metrics.order_ack_latency_samples as f64)
            } else {"n/a".to_owned()};
            let rtt=if peer.metrics.heartbeat_rtt_samples>0 {
                format!("{:.1}",peer.metrics.heartbeat_rtt_sum_seconds*1000.0/
                    peer.metrics.heartbeat_rtt_samples as f64)
            } else {"n/a".to_owned()};
            let jitter=if peer.metrics.heartbeat_rtt_jitter_samples>0 {
                format!("{:.1}",peer.metrics.heartbeat_rtt_jitter_sum_seconds*1000.0/
                    peer.metrics.heartbeat_rtt_jitter_samples as f64)
            } else {"n/a".to_owned()};
            let lines=[
                format!("F8 metrics | {:.1} FPS | {:.1} KiB/s",frames/uptime,
                    peer.metrics.bytes_received as f64/1024.0/uptime),
                format!("Art {:.2} ms | HUD {:.2} ms | present {:.2} ms",
                    peer.metrics.artwork_seconds*1000.0/frames,
                    peer.metrics.hud_seconds*1000.0/frames,
                    peer.metrics.present_seconds*1000.0/frames),
                format!("Network poll {:.2} ms | order ack {} ms | pending {}",
                    peer.metrics.network_poll_seconds*1000.0/polls,latency,
                    peer.pending_order_times.len()),
                format!("Network RTT {} ms | RTT variation {} ms", rtt, jitter),
            ];
            for (index,line) in lines.iter().enumerate() {
                text::draw_at(&mut pixels,WIDTH,12,14+index*16,
                    line,1,TEXT);
            }
        }
        let hud_seconds=hud_started.elapsed().as_secs_f64();
        peer.metrics.hud_seconds+=hud_seconds;
        peer.metrics.hud_max_seconds=peer.metrics.hud_max_seconds.max(hud_seconds);
        let cursor_drawn = held_fire_active && window.is_active() && !peer.input_suppressed &&
            super::virtual_window_mouse(&window, WIDTH, HEIGHT).is_some_and(|(x, y)| {
                x < FIELD as f32 && draw_manual_fire_cursor(&mut pixels, WIDTH, HEIGHT, x, y)
            });
        if manual_fire_cursor_drawn != cursor_drawn {
            window.set_cursor_visibility(!cursor_drawn);
            manual_fire_cursor_drawn = cursor_drawn;
        }
        peer.metrics.manual_fire_cursor_frames += u64::from(cursor_drawn);
        let present_started=Instant::now();
        window.update_with_buffer(&pixels,WIDTH,HEIGHT)?;
        let present_seconds=present_started.elapsed().as_secs_f64();
        peer.metrics.present_seconds+=present_seconds;
        peer.metrics.present_max_seconds=peer.metrics.present_max_seconds.max(present_seconds);
        peer.metrics.frames_rendered += 1;
        if close_controls {
            controls_open = false;
            show_controls_help = false;
        }
    }
    let session_seconds = started.elapsed().as_secs_f64();
    println!("{}",json!({
        "kind":"native_multiplayer_client_final",
        "side":expected_side,
        "session_wall_seconds":session_seconds,
        "bytes_received":peer.metrics.bytes_received,
        "compressed_snapshots":peer.metrics.compressed_snapshots,
        "coalesced_combat_cues_retained":peer.metrics.coalesced_combat_cues_retained,
        "coalesced_combat_cues_dropped":peer.metrics.coalesced_combat_cues_dropped,
        "compressed_snapshot_wire_bytes":peer.metrics.compressed_snapshot_wire_bytes,
        "compressed_snapshot_uncompressed_bytes":peer.metrics.compressed_snapshot_uncompressed_bytes,
        "compressed_snapshot_decompression_wall_seconds":peer.metrics.decompress_wall_seconds,
        "world_snapshot_bytes":peer.metrics.world_snapshot_bytes,
        "world_snapshot_max_bytes":peer.metrics.world_snapshot_max_bytes,
        "network_poll_samples":peer.metrics.network_poll_samples,
        "network_poll_mean_milliseconds":if peer.metrics.network_poll_samples>0 {
            Some(1000.0*peer.metrics.network_poll_seconds/
                peer.metrics.network_poll_samples as f64)
        } else {None},
        "network_poll_max_milliseconds":peer.metrics.network_poll_max_seconds*1000.0,
        "snapshots_rendered":peer.metrics.snapshots,
        "frames_rendered":peer.metrics.frames_rendered,
        "render_fps_cap":controls.render_fps(30),
        "ship_inspection_frames":inspection_frames,
        "ship_inspection_requests_sent":peer.metrics.inspection_requests_sent,
        "ship_inspection_receipts":peer.metrics.inspection_receipts,
        "rendered_fps":if session_seconds > 0.0 {
            peer.metrics.frames_rendered as f64 / session_seconds
        } else { 0.0 },
        "snapshot_pairs_interpolated":peer.metrics.snapshot_pairs_interpolated,
        "same_tick_snapshots":peer.visual.same_tick_snapshots,
        "interpolation_rebases":peer.visual.interpolation_rebases,
        "beam_geometry_rebases":peer.visual.beam_geometry_rebases,
        "interpolated_draw_frames":peer.metrics.interpolated_draw_frames,
        "ship_sprite_draws":peer.metrics.ship_sprite_draws,
        "ship_animated_sprite_draws":peer.metrics.ship_animated_sprite_draws,
        "carrier_deck_overlay_draws":peer.metrics.carrier_deck_overlay_draws,
        "barge_charge_effect_draws":peer.metrics.barge_charge_effect_draws,
        "rocket_flare_draws":peer.metrics.rocket_flare_draws,
        "weapon_charge_sprite_draws":peer.metrics.weapon_charge_sprite_draws,
        "weapon_mount_sprite_draws":peer.metrics.weapon_mount_sprite_draws,
        "weapon_targeting_marker_draws":peer.metrics.weapon_targeting_marker_draws,
        "ship_health_bar_draws":peer.metrics.ship_health_bar_draws,
        "manual_fire_cursor_frames":peer.metrics.manual_fire_cursor_frames,
        "striker_carried_bomb_draws":peer.metrics.striker_carried_bomb_draws,
        "queen_part_sprite_draws":peer.metrics.queen_part_sprite_draws,
        "ship_deaths_received":peer.metrics.ship_deaths_received,
        "combat_impacts_received":peer.metrics.combat_impacts_received,
        "combat_impact_visual_draws":peer.metrics.combat_impact_visual_draws,
        "mining_asteroid_sprite_draws":peer.metrics.mining_asteroid_sprite_draws,
        "terrain_sprite_draws":peer.metrics.terrain_sprite_draws,
        "asteroid_plumes_received":peer.metrics.asteroid_plumes_received,
        "asteroid_plume_draws":peer.metrics.asteroid_plume_draws,
        "asteroid_plumes_dropped":peer.metrics.asteroid_plumes_dropped,
        "healing_crosses_received":peer.metrics.healing_crosses_received,
        "healing_crosses_drawn":peer.metrics.healing_crosses_drawn,
        "healing_crosses_dropped":peer.metrics.healing_crosses_dropped,
        "combat_impact_visuals_dropped":peer.metrics.combat_impact_visuals_dropped,
        "ship_remains_draws":peer.metrics.ship_remains_draws,
        "ship_remains_source_frame_draws":peer.metrics.ship_remains_source_frame_draws,
        "ship_explosion_visual_draws":peer.metrics.ship_explosion_visual_draws,
        "queen_explosion_layer_draws":peer.metrics.queen_explosion_layer_draws,
        "beehive_shrinking_frame_draws":peer.metrics.beehive_shrinking_frame_draws,
        "beehive_final_blast_draws":peer.metrics.beehive_final_blast_draws,
        "projectile_sprite_draws":peer.metrics.projectile_sprite_draws,
        "attached_bomb_draws":peer.metrics.attached_bomb_draws,
        "tinted_beam_draws":peer.metrics.tinted_beam_draws,
        "asteroid_sprite_draws":peer.metrics.asteroid_sprite_draws,
        "cracked_asteroid_sprite_draws":peer.metrics.cracked_asteroid_sprite_draws,
        "asteroid_piece_sprite_draws":peer.metrics.asteroid_piece_sprite_draws,
        "asteroid_piece_fallback_draws":peer.metrics.asteroid_piece_fallback_draws,
        "asteroid_pieces_viewport_culled":peer.metrics.asteroid_pieces_viewport_culled,
        "fire_tank_sprite_draws":peer.metrics.fire_tank_sprite_draws,
        "obstacle_debris_events_received":peer.metrics.obstacle_debris_events_received,
        "obstacle_debris_sprite_draws":peer.metrics.obstacle_debris_sprite_draws,
        "obstacle_debris_culled":peer.metrics.obstacle_debris_culled,
        "map_object_health_bars":peer.metrics.map_object_health_bars,
        "sprite_candidate_pixels":peer.metrics.sprite_candidate_pixels,
        "sprite_axis_aligned_fast_draws":peer.metrics.sprite_axis_aligned_fast_draws,
        "sprite_opaque_pixels":peer.metrics.sprite_opaque_pixels,
        "sprite_blended_pixels":peer.metrics.sprite_blended_pixels,
        "recolor_cache_peak":peer.metrics.recolor_cache_peak,
        "obstacle_hull_draws":peer.metrics.obstacle_hull_draws,
        "minimap_ship_markers":peer.metrics.minimap_ship_markers,
        "minimap_terrain_markers":peer.metrics.minimap_terrain_markers,
        "minimap_objective_markers":peer.metrics.minimap_objective_markers,
        "minimap_camera_moves":peer.metrics.minimap_camera_moves,
        "minimap_toggle_clicks":peer.metrics.minimap_toggle_clicks,
        "retreat_button_clicks":peer.metrics.retreat_button_clicks,
        "speed_button_clicks":peer.metrics.speed_button_clicks,
        "held_fire_release_requests":peer.metrics.held_fire_release_requests,
        "camera_edge_pan_frames":peer.metrics.camera_edge_pan_frames,
        "keyboard_camera_pan_frames":peer.metrics.keyboard_camera_pan_frames,
        "keyboard_camera_zoom_frames":peer.metrics.keyboard_camera_zoom_frames,
        "keyboard_camera_zoom_clamps":peer.metrics.keyboard_camera_zoom_clamps,
        "camera_wheel_pans":peer.metrics.camera_wheel_pans,
        "camera_wheel_zoom_clamps":peer.metrics.camera_wheel_zoom_clamps,
        "spectator_follow_frames":peer.metrics.spectator_follow_frames,
        "campaign_camera_follow_frames":peer.metrics.campaign_camera_follow_frames,
        "pluto_finale_camera_frames":peer.metrics.pluto_finale_camera_frames,
        "scout_alarm_frames":peer.metrics.scout_alarm_frames,
        "pluto_scout_hint_frames":peer.metrics.pluto_scout_hint_frames,
        "pluto_scout_selection_marker_frames":peer.metrics.pluto_scout_selection_marker_frames,
        "pluto_tutorial_control_highlights":peer.metrics.pluto_tutorial_control_highlights,
        "campaign_mining_progress_draws":peer.metrics.campaign_mining_progress_draws,
        "ship_type_multiselections":peer.metrics.ship_type_multiselections,
        "selection_drag_preview_frames":peer.metrics.selection_drag_preview_frames,
        "fog_pointer_queries":peer.visual.fog_pointer_queries.get(),
        "fog_pointer_blocked":peer.visual.fog_pointer_blocked.get(),
        "fog_pointer_candidate_checks":peer.visual.fog_pointer_candidate_checks.get(),
        "weapon_range_draws":peer.metrics.weapon_range_draws,
        "weapon_charge_draws":peer.metrics.weapon_charge_draws,
        "weapon_aim_draws":peer.metrics.weapon_aim_draws,
        "weapon_contact_draws":peer.metrics.weapon_contact_draws,
        "weapon_obstructed_contact_draws":peer.metrics.weapon_obstructed_contact_draws,
        "command_target_draws":peer.metrics.command_target_draws,
        "destination_marker_draws":peer.metrics.destination_marker_draws,
        "point_fire_marker_draws":peer.metrics.point_fire_marker_draws,
        "striker_bomb_indicator_draws":peer.metrics.striker_bomb_indicator_draws,
        "scout_beacon_charge_bar_draws":peer.metrics.scout_beacon_charge_bar_draws,
        "tactical_button_clicks":peer.metrics.tactical_button_clicks,
        "squad_tab_clicks":peer.metrics.squad_tab_clicks,
        "shooting_strategy_choices":peer.metrics.shooting_strategy_choices,
        "minimap_move_orders_submitted":peer.metrics.minimap_move_orders_submitted,
        "right_drag_move_orders_submitted":peer.metrics.right_drag_move_orders_submitted,
        "fog_circle_stamps":peer.metrics.fog_circle_stamps,
        "fog_masked_pixels":peer.metrics.fog_masked_pixels,
        "fog_source_texture_pixels":peer.metrics.fog_source_texture_pixels,
        "map_background_pixels_drawn":peer.metrics.map_background_pixels_drawn,
        "map_background_cached_pixels":peer.metrics.map_background_cached_pixels,
        "map_ring_layer_draws":peer.metrics.map_ring_layer_draws,
        "source_art_enabled":show_art,
        "audio":audio.measurements(),
        "orders_sent":peer.metrics.orders_sent,
        "order_acknowledgments":peer.metrics.acknowledgments,
        "briefing_requests_sent":peer.metrics.briefing_requests_sent,
        "briefing_receipts":peer.metrics.briefing_receipts,
        "briefing_rejections":peer.metrics.briefing_rejections,
        "lobby_ready_requests_sent":peer.metrics.lobby_ready_requests_sent,
        "lobby_ready_receipts":peer.metrics.lobby_ready_receipts,
        "lobby_ready_rejections":peer.metrics.lobby_ready_rejections,
        "lobby_wait_frames":peer.metrics.lobby_wait_frames,
        "reconnect_wait_frames":peer.metrics.reconnect_wait_frames,
        "forfeit_claim_requests":peer.metrics.forfeit_claim_requests,
        "forfeit_claim_receipts":peer.metrics.forfeit_claim_receipts,
        "forfeit_claim_rejections":peer.metrics.forfeit_claim_rejections,
        "orders_accepted":peer.metrics.orders_accepted,
        "latest_selection_receipts_accepted":peer.metrics.latest_selection_receipts_accepted,
        "latest_selection_receipts_rejected":peer.metrics.latest_selection_receipts_rejected,
        "target_picker_orders_accepted":peer.metrics.target_picker_orders_accepted,
        "target_picker_orders_rejected":peer.metrics.target_picker_orders_rejected,
        "selection_retries_sent":peer.metrics.selection_retries_sent,
        "orders_rejected":peer.metrics.orders_rejected,
        "order_ack_latency_samples":peer.metrics.order_ack_latency_samples,
        "order_ack_latency_mean_milliseconds":if peer.metrics.order_ack_latency_samples>0 {
            Some(peer.metrics.order_ack_latency_sum_seconds*1000.0/
                peer.metrics.order_ack_latency_samples as f64)
        } else {None},
        "order_ack_latency_max_milliseconds":if peer.metrics.order_ack_latency_samples>0 {
            Some(peer.metrics.order_ack_latency_max_seconds*1000.0)
        } else {None},
        "order_latency_samples_lost":peer.metrics.order_latency_samples_lost,
        "pending_order_timings_at_exit":peer.pending_order_times.len(),
        "pending_order_timings_peak":peer.metrics.pending_order_timings_peak,
        "artwork_mean_milliseconds_per_frame":if peer.metrics.frames_rendered>0 {
            Some(1000.0*peer.metrics.artwork_seconds/peer.metrics.frames_rendered as f64)
        } else {None},
        "artwork_max_milliseconds":peer.metrics.artwork_max_seconds*1000.0,
        "hud_mean_milliseconds_per_frame":if peer.metrics.frames_rendered>0 {
            Some(1000.0*peer.metrics.hud_seconds/peer.metrics.frames_rendered as f64)
        } else {None},
        "hud_max_milliseconds":peer.metrics.hud_max_seconds*1000.0,
        "present_mean_milliseconds_per_frame":if peer.metrics.frames_rendered>0 {
            Some(1000.0*peer.metrics.present_seconds/peer.metrics.frames_rendered as f64)
        } else {None},
        "present_max_milliseconds":peer.metrics.present_max_seconds*1000.0,
        "campaign_receipts":peer.metrics.campaign_receipts,
        "battle_result_receipts":peer.metrics.battle_result_receipts,
        "interrupted_battle_notices":peer.metrics.interrupted_battle_notices,
        "reconnect_attempts":peer.metrics.reconnect_attempts,
        "reconnect_transports_opened":peer.metrics.reconnect_transports_opened,
        "heartbeat_pings_sent":peer.metrics.heartbeat_pings_sent,
        "heartbeat_pongs_received":peer.metrics.heartbeat_pongs_received,
        "heartbeat_rtt_samples":peer.metrics.heartbeat_rtt_samples,
        "heartbeat_rtt_mean_milliseconds":if peer.metrics.heartbeat_rtt_samples>0 {
            Some(peer.metrics.heartbeat_rtt_sum_seconds*1000.0/
                peer.metrics.heartbeat_rtt_samples as f64)
        } else {None},
        "heartbeat_rtt_max_milliseconds":peer.metrics.heartbeat_rtt_max_seconds*1000.0,
        "heartbeat_rtt_variation_mean_milliseconds":if peer.metrics.heartbeat_rtt_jitter_samples>0 {
            Some(peer.metrics.heartbeat_rtt_jitter_sum_seconds*1000.0/
                peer.metrics.heartbeat_rtt_jitter_samples as f64)
        } else {None},
        "heartbeat_timeouts":peer.metrics.heartbeat_timeouts,
        "handshake_timeouts":peer.metrics.handshake_timeouts,
        "connection_closed":!peer.connected,
    }));
    Ok(())
}
