//! Scenario selection using the same window and bitmap font as play.

use minifb::{Key, KeyRepeat, MouseButton, ScaleMode, Window, WindowOptions};
use std::collections::HashMap;
use std::time::Instant;
use std::path::Path;
use std::sync::Arc;

use crate::game_audio::NativeGameAudio;

use super::{text, NativeCampaignEndingAwards, codex::{native_codex, codex_lines, NativeCodexShip}, software::draw_formation_hull};
use crate::unity_scene_snapshot::{NativeSquadColorSetting, NativeSavedSquadFormation,
    NativeSavedShipPlacement, NativeSavedSquadTactics, NativeSquadFormationKind};
use crate::fleet_inventory::NativePlayerMatchCounts;

/// The on-screen palette is a convenience; the CLI accepts any RGB.
/// Presets affect artwork only, never ship ownership or physics.
pub const SQUAD_COLORS: [[u8; 3]; 6] = [
    [0x75, 0xdb, 0xab], [0x62, 0xb9, 0xff], [0xe1, 0xa3, 0x4b],
    [0xc2, 0x9b, 0xe8], [0xeb, 0x78, 0x85], [0xed, 0xe1, 0x94],
];

pub(crate) fn squad_name_key(key: Key, shift: bool) -> Option<char> {
    let letters = [
        Key::A, Key::B, Key::C, Key::D, Key::E, Key::F, Key::G,
        Key::H, Key::I, Key::J, Key::K, Key::L, Key::M, Key::N,
        Key::O, Key::P, Key::Q, Key::R, Key::S, Key::T, Key::U,
        Key::V, Key::W, Key::X, Key::Y, Key::Z,
    ];
    if let Some(index) = letters.iter().position(|&entry| entry == key) {
        let ascii = if shift { b'A' } else { b'a' };
        return Some((ascii + index as u8) as char);
    }
    match key {
        Key::Key0 => Some('0'), Key::Key1 => Some('1'), Key::Key2 => Some('2'),
        Key::Key3 => Some('3'), Key::Key4 => Some('4'), Key::Key5 => Some('5'),
        Key::Key6 => Some('6'), Key::Key7 => Some('7'), Key::Key8 => Some('8'),
        Key::Key9 => Some('9'),
        Key::Space => Some(' '), Key::Minus => Some(if shift { '_' } else { '-' }),
        _ => None,
    }
}

/// Accept all authored squad RGB colors, including the thirteen original
/// Carrier deck variants, without constraining them to UI swatches.
fn hex_rgb_key(key: Key) -> Option<char> {
    match key {
        Key::Key0 => Some('0'), Key::Key1 => Some('1'),
        Key::Key2 => Some('2'), Key::Key3 => Some('3'),
        Key::Key4 => Some('4'), Key::Key5 => Some('5'),
        Key::Key6 => Some('6'), Key::Key7 => Some('7'),
        Key::Key8 => Some('8'), Key::Key9 => Some('9'),
        Key::A => Some('A'), Key::B => Some('B'), Key::C => Some('C'),
        Key::D => Some('D'), Key::E => Some('E'), Key::F => Some('F'),
        _ => None,
    }
}

fn parse_squad_rgb(hex: &str) -> Option<[u8; 3]> {
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some([(value >> 16) as u8, (value >> 8) as u8, value as u8])
}

fn cycle_squad_color(value: NativeSquadColorSetting) -> NativeSquadColorSetting {
    match value {
        NativeSquadColorSetting::Inherit => NativeSquadColorSetting::Clear,
        NativeSquadColorSetting::Clear =>
            NativeSquadColorSetting::Custom(SQUAD_COLORS[0]),
        NativeSquadColorSetting::Custom(rgb) =>
            match SQUAD_COLORS.iter().position(|&item| item == rgb) {
                Some(index) if index + 1 == SQUAD_COLORS.len() =>
                    NativeSquadColorSetting::Inherit,
                Some(index) => NativeSquadColorSetting::Custom(SQUAD_COLORS[index + 1]),
                None => NativeSquadColorSetting::Inherit,
            },
    }
}


const WIDTH: usize = 800;
const HEIGHT: usize = 496;
const LIST_TOP: usize = 118;
const ROW_HEIGHT: usize = 42;
const PAGE_SIZE: usize = 7;
const TACTICS_PREVIEW_X: std::ops::Range<usize> = 545..765;
const TACTICS_PREVIEW_Y: std::ops::Range<usize> = 49..109;
const FLEET_RANK_CATEGORIES: [&str; 6] = [
    "Shots fired", "Enemy damage", "Damage received",
    "Kills", "Battle record", "Minerals mined",
];
const SQUAD_RANK_CATEGORIES: [&str; 5] = [
    "Damage done", "Damage received", "Kills",
    "Ships lost", "Battle record",
];
const TEXT: [u8; 3] = [232, 240, 250];
const MUTED: [u8; 3] = [155, 178, 206];

/// One list-navigation contract for mission selection, shop, squad management,
/// and career history. Keep the selected row visible even for very large
/// authored campaigns, without allocating a second UI model.
fn navigate_rows(window: &Window, selected: &mut usize, first: &mut usize, count: usize) {
    if count == 0 {
        *selected = 0;
        *first = 0;
        return;
    }
    *selected = (*selected).min(count - 1);
    if window.is_key_pressed(Key::Home, KeyRepeat::No) {
        *selected = 0;
    } else if window.is_key_pressed(Key::End, KeyRepeat::No) {
        *selected = count - 1;
    } else if window.is_key_pressed(Key::PageUp, KeyRepeat::Yes) {
        *selected = selected.saturating_sub(PAGE_SIZE);
    } else if window.is_key_pressed(Key::PageDown, KeyRepeat::Yes) {
        *selected = selected.saturating_add(PAGE_SIZE).min(count - 1);
    } else if !window.is_key_down(Key::LeftShift) &&
        !window.is_key_down(Key::RightShift) &&
        window.is_key_pressed(Key::Up, KeyRepeat::Yes) {
        *selected = selected.saturating_sub(1);
    } else if !window.is_key_down(Key::LeftShift) &&
        !window.is_key_down(Key::RightShift) &&
        window.is_key_pressed(Key::Down, KeyRepeat::Yes) {
        *selected = selected.saturating_add(1).min(count - 1);
    }
    if let Some((_, vertical)) = window.get_scroll_wheel() {
        // Wheel direction follows native window conventions: positive is up.
        // Fractional high-resolution wheel movement still advances one row.
        let rows = vertical.abs().ceil() as usize;
        if vertical > 0.0 {
            *selected = selected.saturating_sub(rows);
        } else if vertical < 0.0 {
            *selected = selected.saturating_add(rows).min(count - 1);
        }
    }
    if *selected < *first {
        *first = *selected;
    } else if *selected >= first.saturating_add(PAGE_SIZE) {
        *first = *selected + 1 - PAGE_SIZE;
    }
}

/// Renaming consumes its own key stream so ordinary typing never activates
/// mission shortcuts; it uses the same row paging bounds as other menus.
fn renamed_row_index(index: usize, count: usize, key: Key) -> usize {
    if count == 0 { return 0; }
    match key {
        Key::Up => index.saturating_sub(1),
        Key::Down => index.saturating_add(1).min(count - 1),
        Key::PageUp => index.saturating_sub(PAGE_SIZE),
        Key::PageDown => index.saturating_add(PAGE_SIZE).min(count - 1),
        Key::Home => 0,
        Key::End => count - 1,
        _ => index,
    }
}

pub struct BattleMenuRow<'a> {
    pub title: &'a str,
    pub status: &'a str,
    pub unlocked: bool,
}

/// The shop has no independent save file or game state. The caller
/// derives rows from the same catalog and verified campaign ledger.
pub struct NativeShopMenuRow {
    pub class_name: String,
    pub destination: String,
    pub unavailable_reason: Option<&'static str>,
    pub side: i32,
    pub ship_type: u8,
    pub saved_squad_id: i64,
    pub unit_price_tsv: u64,
}

impl NativeShopMenuRow {
    fn purchase_error(&self, quantity: u32, budget: u64) -> Option<&'static str> {
        self.unavailable_reason.or_else(||
            self.unit_price_tsv.checked_mul(u64::from(quantity))
                .is_none_or(|price| price > budget).then_some("Insufficient TSV"))
    }

    fn cart_error(&self, quantity: u32, bank: u64, cart_side: Option<i32>, ships: u32, spent: u64)
        -> Option<&'static str>
    {
        self.purchase_error(quantity, bank.saturating_sub(spent)).or_else(|| {
            if cart_side.is_some_and(|side| side != self.side) { Some("Other faction in cart") }
            else if ships.checked_add(quantity).is_none_or(|total| total > 256) {
                Some("Cart is full")
            }
            else { None }
        })
    }
}

pub struct NativeShipyardDraft {
    pub side: i32,
    pub requisition: Vec<(u8, i64, u32)>,
    pub error: String,
}

struct ShipyardCartLine {
    side: i32,
    ship_type: u8,
    destination: i64,
    quantity: u32,
    catalog_row: Option<usize>,
}

impl ShipyardCartLine {
    fn cost(&self, rows: &[NativeShopMenuRow]) -> Option<u64> {
        let row = rows.get(self.catalog_row?)?;
        if row.side != self.side || row.ship_type != self.ship_type ||
            row.saved_squad_id != self.destination || self.quantity == 0 {
            return None;
        }
        row.unit_price_tsv.checked_mul(u64::from(self.quantity))
    }
}

fn shipyard_cart_total(cart: &[ShipyardCartLine], rows: &[NativeShopMenuRow]) -> (u32, Option<u64>) {
    cart.iter().try_fold((0u32, 0u64), |(ships, cost), line| Some((
        ships.checked_add(line.quantity)?,
        cost.checked_add(line.cost(rows)?)?,
    ))).map_or((u32::MAX, None), |(ships, cost)| (ships, Some(cost)))
}

fn shipyard_checkout_error(
    cart: &[ShipyardCartLine], rows: &[NativeShopMenuRow],
    bank: u64, ships: u32, cost: Option<u64>,
) -> Option<&'static str> {
    if cart.is_empty() { return Some("Cart is empty"); }
    for line in cart {
        let Some(row) = line.catalog_row.and_then(|index| rows.get(index)) else {
            return Some("A cart item is no longer listed");
        };
        if row.side != line.side || row.ship_type != line.ship_type ||
            row.saved_squad_id != line.destination || line.quantity == 0 {
            return Some("A cart item is no longer listed");
        }
        if let Some(reason) = row.unavailable_reason { return Some(reason); }
    }
    if ships > 256 { return Some("An order can contain up to 256 ships"); }
    cost.is_none_or(|total| total > bank).then_some("Insufficient TSV for this order")
}

#[derive(Clone, Copy)]
struct ShipyardButton {
    left: usize,
    right: usize,
    top: usize,
    label: &'static str,
}

impl ShipyardButton {
    const HEIGHT: usize = 30;

    const fn new(left: usize, right: usize, top: usize, label: &'static str) -> Self {
        Self { left, right, top, label }
    }

    fn hit(self, pointer: Option<(f32, f32)>) -> bool {
        pointer.is_some_and(|(x, y)|
            (self.left as f32..self.right as f32).contains(&x) &&
            (self.top as f32..(self.top + Self::HEIGHT) as f32).contains(&y))
    }

    fn draw(self, pixels: &mut [u32], pointer: Option<(f32, f32)>, enabled: bool) {
        let background = if !enabled { 0x142235 }
            else if self.hit(pointer) { 0x38698c }
            else { 0x294a66 };
        for y in self.top..self.top + Self::HEIGHT {
            pixels[y * WIDTH + self.left..y * WIDTH + self.right].fill(background);
        }
        let x = (self.left + self.right - text::width(self.label, 1)) / 2;
        let y = self.top + (Self::HEIGHT - text::HEIGHT) / 2;
        text::draw_at(pixels, WIDTH, x, y, self.label, 1,
            if enabled { TEXT } else { MUTED });
    }
}

const OPEN_SHIPYARD: ShipyardButton = ShipyardButton::new(566, 700, 24, "Shipyard (B)");
const NEW_SHIPYARD: ShipyardButton = ShipyardButton::new(566, 700, 24, "NEW Shipyard (B)");
const SHIPYARD_BACK: ShipyardButton = ShipyardButton::new(100, 180, 452, "Back");
const SHIPYARD_LESS: ShipyardButton = ShipyardButton::new(196, 260, 452, "- Qty");
const SHIPYARD_MORE: ShipyardButton = ShipyardButton::new(272, 336, 452, "+ Qty");
const SHIPYARD_ADD: ShipyardButton = ShipyardButton::new(352, 500, 452, "Add to cart (Space)");
const SHIPYARD_REMOVE: ShipyardButton = ShipyardButton::new(352, 492, 452, "Remove line (Del)");
const SHIPYARD_REVIEW: ShipyardButton = ShipyardButton::new(540, 700, 452, "Review order (Tab)");
const SHIPYARD_BUY: ShipyardButton = ShipyardButton::new(500, 700, 452, "Confirm purchase (Enter)");

fn draw_shipyard_review(
    pixels: &mut [u32], cart: &[ShipyardCartLine], rows: &[NativeShopMenuRow],
    selected: usize, first: usize, bank: u64, ships: u32, price: Option<u64>,
    message: Option<&str>, can_purchase: bool, pointer: Option<(f32, f32)>,
) {
    pixels.fill(0x080e19);
    text::draw_centered(pixels, WIDTH, 24, "Review Shipyard order", 2, TEXT);
    let price = price.map_or_else(|| "price unavailable".to_owned(), |cost| format!("{cost} TSV"));
    text::draw_centered(pixels, WIDTH, 62,
        &format!("Balance {bank} TSV  |  {ships} ships  |  Total {price}"), 1, TEXT);
    for (x, heading) in [(140, "Ship class"), (285, "Destination"), (467, "Qty"), (545, "Line total")] {
        text::draw_at(pixels, WIDTH, x, 101, heading, 1, MUTED);
    }
    for (index, line) in cart.iter().enumerate().skip(first).take(PAGE_SIZE) {
        let top = LIST_TOP + (index - first) * ROW_HEIGHT;
        for y in top..top + ROW_HEIGHT - 4 {
            pixels[y * WIDTH + 100..y * WIDTH + 700].fill(
                if index == selected { 0x294a66 } else { 0x142235 });
        }
        let row = line.catalog_row.and_then(|index| rows.get(index));
        draw_formation_hull(
            pixels, WIDTH, HEIGHT, line.ship_type,
            [106, top + 3, 134, top + ROW_HEIGHT - 3],
        );
        let fallback_class = format!("Ship {}", line.ship_type);
        let fallback_destination = format!("Squad #{}", line.destination);
        let quantity = line.quantity.to_string();
        let cost = line.cost(rows).map_or_else(|| "Unavailable".to_owned(), |cost| format!("{cost} TSV"));
        for (x, width, label) in [
            (140, 136, row.map_or(fallback_class.as_str(), |row| row.class_name.as_str())),
            (285, 173, row.map_or(fallback_destination.as_str(), |row| row.destination.as_str())),
            (467, 68, quantity.as_str()),
            (545, 145, cost.as_str()),
        ] {
            text::draw_at(pixels, WIDTH, x, top + 8, text::fit(label, width), 1, TEXT);
        }
    }
    if let Some(message) = message {
        text::draw_centered(pixels, WIDTH, 417,
            text::fit(message.lines().next().unwrap_or(message), 714), 1, [254, 170, 150]);
    }
    let selected = cart.get(selected);
    SHIPYARD_BACK.draw(pixels, pointer, true);
    SHIPYARD_LESS.draw(pixels, pointer, selected.is_some_and(|line| line.quantity > 1));
    SHIPYARD_MORE.draw(pixels, pointer, selected.is_some() && ships < 256);
    SHIPYARD_REMOVE.draw(pixels, pointer, selected.is_some());
    SHIPYARD_BUY.draw(pixels, pointer, can_purchase);
}

fn draw_shipyard_details(
    pixels: &mut [u32], ship: &NativeCodexShip, description: &[String], scroll: usize,
) {
    for row in 112..408 {
        pixels[row * WIDTH + 440..row * WIDTH + 770].fill(0x101b2a);
    }
    text::draw_at(pixels, WIDTH, 450, 120,
        &text::fit(&ship.name, 300), 2, TEXT);
    draw_formation_hull(pixels, WIDTH, HEIGHT, ship.ship_type, [514, 154, 692, 226]);
    let capacity = if matches!(ship.ship_type, 1 | 8 | 19) {
        "N/A".to_owned()
    } else {
        format!("{} TSV", ship.tsv)
    };
    let stats = [
        format!("Health {:>5}     Vision {:>3}", ship.health, ship.sight),
        format!("Speed {}", ship.speed),
        format!("Range {}     Power {}", ship.range, ship.power),
        format!("Rate of fire {}", ship.rate_of_fire),
        format!("Capacity {capacity}"),
    ];
    for (index, line) in stats.iter().enumerate() {
        text::draw_at(pixels, WIDTH, 454, 232 + index * 15,
            &text::fit(line, 300), 1, if index == 4 { [255, 211, 130] } else { MUTED });
    }
    for (index, line) in description.iter().skip(scroll).take(6).enumerate() {
        text::draw_at(pixels, WIDTH, 454, 313 + index * 13,
            &text::fit(line, 300), 1, TEXT);
    }
}

/// Read-only projection from the committed source campaign ledger. No
/// presentation-side match archive or independent score ownership.
pub struct NativeCampaignMenuStats {
    pub score: i64,
    pub score_complete: bool,
    pub ships_lost: u64,
    pub ships_returned: u64,
    pub credited_kills: u64,
    pub total_mined_tsv: Option<u64>,
    pub match_history_complete: bool,
}

pub struct NativeTransferMenuRow {
    pub title: String,
    pub fleet_ship_id: i64,
    pub to_saved_squad_id: i64,
    /// Faction and source squad of an individual original hull.
    pub authored_from: Option<(i32, i64)>,
    /// Faction, source squad and fleet IDs for a group move.
    pub batch: Option<(i32, i64, Vec<i64>)>,
}

pub struct NativeCreateSquadMenuRow {
    pub title: String,
    pub side: i32,
    pub template_saved_squad_id: i64,
    pub reserve_ships: Arc<[(i64, String)]>,
    pub squad_capacity: usize,
}

struct ReserveSquadDraft {
    template: usize,
    selected: usize,
    first: usize,
    ships: Vec<i64>,
}

/// Only generated SavedSquads can be retired. Their FleetShips return
/// to reserve through the ordinary persistent career transfer ledger.
pub struct NativeDeleteSquadMenuRow {
    pub title: String,
    pub side: i32,
    pub saved_squad_id: i64,
}

/// Same editor and validation key surface for original SavedSquad and
/// FleetShip identities; no separate menu or simulated squad state.
#[derive(Clone, Copy)]
pub enum NativeNameTarget {
    SavedSquad(i64),
    FleetShip(i64),
}

pub struct NativeNameMenuRow {
    pub title: String,
    pub side: i32,
    pub target: NativeNameTarget,
    pub name: String,
}

pub struct NativeTacticsMenuRow {
    pub title: String,
    pub side: i32,
    pub saved_squad_id: i64,
    pub shooting_strategy_id: u8,
    pub should_chase: Option<bool>,
    pub cease_fire: bool,
    pub match_speed: bool,
    pub color_setting: NativeSquadColorSetting,
    pub formation: NativeSavedSquadFormation,
    pub fleet_ships: Vec<i64>,
    pub placements: Vec<NativeSavedShipPlacement>,
}

pub struct NativeTacticsFormationPreview {
    pub member_count: usize,
    pub ships: Vec<NativeTacticsFormationShip>,
}

pub struct NativeTacticsFormationShip {
    pub fleet_ship_id: i64,
    pub member_index: usize,
    pub slot: FreeplayFormationSlot,
}

impl NativeTacticsFormationPreview {
    fn slots(&self, formation: NativeSavedSquadFormation, placements: &[NativeSavedShipPlacement])
        -> Option<Vec<FreeplayFormationSlot>>
    {
        let preset = if formation.kind == NativeSquadFormationKind::Authored { None } else {
            let mut slots = formation.preview_slots(self.member_count)?;
            let center = slots.iter().copied()
                .fold(bees_sim::geometry::Vec2::ZERO, |sum, slot| sum + slot) *
                (slots.len() as f32).recip();
            slots.iter_mut().for_each(|slot| *slot = *slot - center);
            Some(slots)
        };
        Some(self.ships.iter().map(|ship| {
            let mut slot = ship.slot.clone();
            if let Some(preset) = &preset {
                let offset = preset[ship.member_index];
                slot.offset = [offset.x, offset.y];
            }
            if let Some(place) = placements.iter().find(|place| place.fleet_ship_id == ship.fleet_ship_id) {
                if place.absolute_slot { slot.offset = place.offset; }
                else {
                    slot.offset[0] += place.offset[0];
                    slot.offset[1] += place.offset[1];
                }
            }
            slot
        }).collect())
    }
}

fn over_tactics_preview((x, y): (f32, f32)) -> bool {
    TACTICS_PREVIEW_X.contains(&(x as usize)) && TACTICS_PREVIEW_Y.contains(&(y as usize))
}

fn edit_campaign_formation(
    window: &mut Window, pixels: &mut [u32], title: &str,
    preview: &NativeTacticsFormationPreview, formation: NativeSavedSquadFormation,
    placements: &mut Vec<NativeSavedShipPlacement>,
) -> Result<bool, minifb::Error> {
    let Some(mut slots) = preview.slots(formation, placements) else { return Ok(false) };
    let originals = slots.iter().map(|slot| slot.offset).collect::<Vec<_>>();
    if show_formation(window, pixels, title, &mut slots, true, false)? {
        for ((ship, slot), before) in preview.ships.iter().zip(slots).zip(originals) {
            let id = ship.fleet_ship_id;
            let delta = [slot.offset[0] - before[0], slot.offset[1] - before[1]];
            if delta == [0.0, 0.0] { continue; }
            if let Some(place) = placements.iter_mut().find(|place| place.fleet_ship_id == id) {
                if place.absolute_slot {
                    place.offset = slot.offset;
                } else {
                    for (axis, shift) in delta.into_iter().enumerate() {
                        place.offset[axis] = (place.offset[axis] + shift).clamp(-4096.0, 4096.0);
                    }
                }
            } else {
                placements.push(NativeSavedShipPlacement {
                    fleet_ship_id: id, offset: slot.offset, absolute_slot: true,
                });
            }
        }
    }
    Ok(true)
}

pub enum NativeBattleMenuAction {
    Play(usize),
    Practice(usize),
    CreateSquad { side: i32, template_saved_squad_id: i64 },
    DuplicateSquad { side: i32, template_saved_squad_id: i64 },
    FormSquad { side: i32, template_saved_squad_id: i64, fleet_ship_ids: Vec<i64> },
    DeleteSquad { side: i32, saved_squad_id: i64 },
    NameSquad { side: i32, saved_squad_id: i64, name: String },
    NameFleetShip { side: i32, fleet_ship_id: i64, name: String },
    Tactics { side: i32, saved_squad_id: i64,
        shooting_strategy_id: u8, should_chase: Option<bool>, cease_fire: bool,
        match_speed: bool, color_setting: NativeSquadColorSetting,
        formation: NativeSavedSquadFormation,
        placements: Vec<NativeSavedShipPlacement> },
    BuyFleet { side: i32, requisition: Vec<(u8, i64, u32)> },
    Transfer { fleet_ship_id: i64, to_saved_squad_id: i64 },
    MoveSquadShips { side: i32, fleet_ship_ids: Vec<i64>,
        from_saved_squad_id: i64, to_saved_squad_id: i64 },
    Reassign { side: i32, fleet_ship_id: i64,
        from_saved_squad_id: i64, to_saved_squad_id: i64 },
}

/// One read-only presentation of an immutable completed battle receipt.
pub struct NativeCampaignDebrief<'a> {
    pub title: &'a str,
    pub victory: bool,
    pub battle_score: Option<i64>,
    pub score_change: Option<i64>,
    pub career_score: i64,
    pub score_history_complete: bool,
    pub match_counts: Option<NativePlayerMatchCounts>,
    pub awards: NativeCampaignEndingAwards,
}

/// Source LevelEndedDialogue shows the completed Level's summary before
/// returning the player to fleet preparation. This native equivalent reads
/// only committed career facts; it never steps or modifies CombatWorld.
pub fn show_campaign_debrief(
    result: NativeCampaignDebrief<'_>,
) -> Result<(), minifb::Error> {
    let mut window = Window::new("Bees | Mission result",
        WIDTH, HEIGHT, WindowOptions {
            resize: true, scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let heading = if result.victory { "Mission victory" } else { "Mission ended" };
    let display_score = |score: Option<i64>| {
        score.map_or_else(|| "Unknown".to_owned(), |value| format!("{value:+}"))
    };
    let mut rows = vec![
        format!("Battle score: {}", display_score(result.battle_score)),
        format!("Career score change: {}", display_score(result.score_change)),
        format!("Career score: {:+}{}", result.career_score,
            if result.score_history_complete { "" } else { " (partial history)" }),
    ];
    if let Some(counts) = result.match_counts {
        rows.extend([
            format!("Enemy ships destroyed: {}", counts.ships_destroyed_by_player),
            format!("Player ships lost: {}   Returned: {}", counts.ships_lost, counts.ships_returned),
            format!("Minerals mined during battle: {}", counts.player_minerals_mined
                .map_or_else(|| "Unknown".to_owned(), |amount| amount.to_string())),
        ]);
    } else {
        rows.push("Per-match fleet statistics unavailable".to_owned());
    }
    rows.extend(result.awards.summary_rows());
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) ||
            window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Space, KeyRepeat::No) ||
            window.get_mouse_down(MouseButton::Left) {
            break;
        }
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 31, heading, 2,
            if result.victory { [117, 219, 171] } else { [235, 120, 133] });
        text::draw_centered(&mut pixels, WIDTH, 79,
            text::fit(result.title, WIDTH - 90), 1, TEXT);
        let row_height = 23;
        for y in 115..(139 + rows.len() * row_height) {
            pixels[y * WIDTH + 75..y * WIDTH + WIDTH - 75].fill(0x142235);
        }
        for (index, row) in rows.iter().enumerate() {
            text::draw_at(&mut pixels, WIDTH, 100, 128 + index * row_height, row, 1, TEXT);
        }
        text::draw_centered(&mut pixels, WIDTH, 443,
            "Enter / Space / Click: return to fleet preparation", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(())
}

/// Returns a playable battle or purchase request, never applies
/// gameplay/economic changes inside the presentation layer.
pub fn show_campaign_intermission(
    intermissions: &[super::campaign_dialogue::NativeCampaignIntermission],
    audio_settings: &Path,
) -> Result<bool, minifb::Error> {
    // A travel intermission owns presentation only: no physical World,
    // mission receipt, or fleet changes are created until battle launch.
    let commander_name = super::campaign_dialogue::load_commander_name(audio_settings.parent());
    let commander_name = commander_name.as_deref();
    let lines = intermissions.iter().copied().flat_map(|intermission|
        intermission.lines().enumerate().map(move |(index, (speaker, message))| {
            let message = if intermission ==
                super::campaign_dialogue::NativeCampaignIntermission::ChallengeStarted && index == 3
            {
                commander_name.map_or_else(|| message.to_owned(), |name|
                    format!("The goal is to make it as far as possible before you run out of ships. As the name implies, Challenge Mode will challenge your strategic and leadership skills, so use this opportunity to sharpen your abilities. Good luck Commander {name}!"))
            } else { message.to_owned() };
            (intermission.title(), speaker, message)
        })
    ).collect::<Vec<_>>();
    if lines.is_empty() { return Ok(true); }
    let mut window = Window::new("Bees | Campaign intermission",
        WIDTH, HEIGHT, WindowOptions {
            resize: true, scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        })?;
    window.set_target_fps(30);
    let mut audio = NativeGameAudio::new();
    audio.load_preferences(audio_settings.to_path_buf());
    let mut active_transmission: Option<&str> = None;
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut page = 0_usize;
    let mut displayed_page = usize::MAX;
    let mut page_started = Instant::now();
    let mut show_complete_line = false;
    let mut mouse_down = false;
    while window.is_open() {
        if page != displayed_page {
            displayed_page = page;
            page_started = Instant::now();
            show_complete_line = false;
            let title = lines[page].0;
            if active_transmission != Some(title) {
                audio.campaign_dialogue_presented();
                active_transmission = Some(title);
            }
        }
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) {
            return Ok(false);
        }
        if window.is_key_pressed(Key::S, KeyRepeat::No) {
            // Skip the current travel dialogue, but still show the next
            // original mission briefing when the sequence has one.
            let title = lines[page].0;
            while page < lines.len() && lines[page].0 == title {
                page += 1;
            }
            if page == lines.len() { return Ok(true); }
        }
        if window.is_key_pressed(Key::Left, KeyRepeat::No) {
            page = page.saturating_sub(1);
        }
        let click = window.get_mouse_down(MouseButton::Left);
        let next = window.is_key_pressed(Key::Space, KeyRepeat::No) ||
            window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Right, KeyRepeat::No) ||
            (click && !mouse_down && super::virtual_window_mouse(&window, WIDTH, HEIGHT)
                .is_some_and(|(_, y)| y >= 400.0));
        mouse_down = click;
        if next {
            let message = &lines[page].2;
            let incomplete = !show_complete_line &&
                page_started.elapsed().as_secs_f32() * 50.0 <
                    message.chars().count() as f32;
            if incomplete {
                show_complete_line = true;
            } else {
                page += 1;
                if page == lines.len() { return Ok(true); }
            }
        }
        if displayed_page != page {
            displayed_page = page;
            page_started = Instant::now();
            show_complete_line = false;
            let title = lines[page].0;
            if active_transmission != Some(title) {
                audio.campaign_dialogue_presented();
                active_transmission = Some(title);
            }
        }
        let title = lines[page].0;
        let speaker = lines[page].1;
        let message = lines[page].2.as_str();
        let elapsed = if show_complete_line { 1_000_000.0 } else {
            page_started.elapsed().as_secs_f32()
        };
        let (visible, speaking_frame) =
            super::campaign_dialogue::revealed_dialogue_text(message, elapsed);
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 35,
            title, 2, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 90,
            &format!("Transmission {} / {}", page + 1, lines.len()), 1, MUTED);
        for y in 130..380 {
            pixels[y * WIDTH + 40..y * WIDTH + WIDTH - 40].fill(0x111e2e);
        }
        // Reuse the SAME original 14-speaker, two-frame source art
        // already presented inside the battle and authenticated LAN.
        // The travel scene has no CombatWorld and does not alter careers.
        super::software::draw_dialogue_portrait(
            &mut pixels, WIDTH, WIDTH, HEIGHT, speaker,
            64, 180, 132, speaking_frame,
        );
        text::draw_at(&mut pixels, WIDTH, 220, 150,
            speaker, 2, [117, 219, 171]);
        let mut rest = message;
        let mut remaining = visible.chars().count();
        let mut y = 205;
        while !rest.is_empty() {
            let prefix = text::fit(rest, WIDTH - 300);
            if prefix.is_empty() { break; }
            let length = if prefix.len() == rest.len() { prefix.len() }
                else { prefix.rfind(' ').filter(|&i| i != 0).unwrap_or(prefix.len()) };
            let line = &rest[..length];
            let chars = line.chars().count();
            let drawn = if remaining >= chars { line } else {
                let end = line.char_indices().nth(remaining)
                    .map_or(line.len(), |(offset, _)| offset);
                &line[..end]
            };
            if !drawn.is_empty() {
                text::draw_at(&mut pixels, WIDTH, 220, y, drawn, 1, TEXT);
            }
            remaining = remaining.saturating_sub(chars + 1);
            y += text::HEIGHT + 8;
            rest = rest[length..].trim_start();
        }
        text::draw_centered(&mut pixels, WIDTH, 415,
            if page + 1 == lines.len() { "Continue to fleet preparation" }
                else { "Continue dialogue" }, 2, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 458,
            "Space / Enter / Click reveal/next   Left previous   S skip   Esc back", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(false)
}

/// Show a selected level's environment and enemy roster before fleet setup.
pub fn show_level_details(
    mission: &str,
    details: &str,
) -> Result<bool, minifb::Error> {
    let mut lines = Vec::new();
    for source_line in details.lines() {
        if source_line.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut rest = source_line;
        while !rest.is_empty() {
            let prefix = text::fit(rest, WIDTH - 110);
            if prefix.is_empty() { break; }
            let length = if prefix.len() == rest.len() { prefix.len() }
                else { prefix.rfind(' ').filter(|&index| index != 0).unwrap_or(prefix.len()) };
            lines.push(rest[..length].to_owned());
            rest = rest[length..].trim_start();
        }
    }
    let line_height = text::HEIGHT + 6;
    let visible_lines = (370 - 138) / line_height;
    let mut window = Window::new("Bees | Level details",
        WIDTH, HEIGHT, WindowOptions {
            resize: true, scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut mouse_down = false;
    let mut first_line = 0;
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) { return Ok(false); }
        if window.is_key_pressed(Key::Home, KeyRepeat::No) {
            first_line = 0;
        } else if window.is_key_pressed(Key::End, KeyRepeat::No) {
            first_line = lines.len().saturating_sub(visible_lines);
        } else if window.is_key_pressed(Key::PageUp, KeyRepeat::Yes) {
            first_line = first_line.saturating_sub(visible_lines);
        } else if window.is_key_pressed(Key::PageDown, KeyRepeat::Yes) {
            first_line = first_line.saturating_add(visible_lines)
                .min(lines.len().saturating_sub(visible_lines));
        } else if window.is_key_pressed(Key::Up, KeyRepeat::Yes) {
            first_line = first_line.saturating_sub(1);
        } else if window.is_key_pressed(Key::Down, KeyRepeat::Yes) {
            first_line = first_line.saturating_add(1)
                .min(lines.len().saturating_sub(visible_lines));
        }
        let click = window.get_mouse_down(MouseButton::Left);
        let advance = window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Space, KeyRepeat::No) ||
            (click && !mouse_down && super::virtual_window_mouse(&window, WIDTH, HEIGHT)
                .is_some_and(|(_, y)| y >= 400.0));
        mouse_down = click;
        if advance { return Ok(true); }
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 40, mission, 2, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 82, "Level details", 1, MUTED);
        for y in 118..385 { pixels[y * WIDTH + 42..y * WIDTH + WIDTH - 42].fill(0x111e2e); }
        let mut y = 138;
        for line in lines.iter().skip(first_line).take(visible_lines) {
            if !line.is_empty() {
                text::draw_at(&mut pixels, WIDTH, 60, y, line, 1, TEXT);
            }
            y += line_height;
        }
        if lines.len() > visible_lines {
            text::draw_centered(&mut pixels, WIDTH, 390,
                "Up / Down scroll   Page Up / Page Down jump   Home / End", 1, MUTED);
        }
        text::draw_centered(&mut pixels, WIDTH, 420,
            "Enter / Space / Click: continue to fleet preparation", 1, MUTED);
        text::draw_centered(&mut pixels, WIDTH, 458,
            "Esc: go back", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(false)
}

/// Use the same live mixer and preferences as the battle clients.
pub fn show_audio_settings(audio: &mut NativeGameAudio) -> Result<(), minifb::Error> {
    let mut window = Window::new("Bees | Audio Settings", WIDTH, HEIGHT, WindowOptions {
        resize: true,
        scale_mode: ScaleMode::AspectRatioStretch,
        ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut selected = 0usize;
    let mut mouse_down = false;
    const FIRST_ROW: usize = 132;
    const STRIDE: usize = 66;
    const BAR_START: usize = 340;
    const BAR_END: usize = 655;

    while window.is_open() && !window.is_key_pressed(Key::Escape, KeyRepeat::No) {
        if window.is_key_pressed(Key::Up, KeyRepeat::Yes) {
            selected = selected.saturating_sub(1);
        } else if window.is_key_pressed(Key::Down, KeyRepeat::Yes) ||
            window.is_key_pressed(Key::Tab, KeyRepeat::No)
        {
            selected = (selected + 1) % 4;
        }
        let left = window.get_mouse_down(MouseButton::Left);
        let mut activate = window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Space, KeyRepeat::No);
        if left && !mouse_down {
            if let Some((x, y)) = super::virtual_window_mouse(&window, WIDTH, HEIGHT) {
                let y = y as usize;
                if (125.0..675.0).contains(&x) && (FIRST_ROW..FIRST_ROW + STRIDE * 4).contains(&y) {
                    let row = (y - FIRST_ROW) / STRIDE;
                    if (y - FIRST_ROW) % STRIDE < 46 {
                        selected = row;
                        if row >= 2 {
                            activate = true;
                        } else if (BAR_START as f32..=BAR_END as f32).contains(&x) {
                            let ratio = (x - BAR_START as f32) / (BAR_END - BAR_START) as f32;
                            audio.set_level(row == 0, (ratio * 10.0).round() / 10.0);
                            if row == 1 { audio.click_ui(); }
                        }
                    }
                }
            }
        }
        mouse_down = left;
        if selected >= 2 {
            if activate && selected == 2 { audio.toggle_muted(); }
            if activate && selected == 3 { audio.reconnect_output(); }
        } else {
            let delta = if window.is_key_pressed(Key::Left, KeyRepeat::Yes) { -0.1 }
                else if window.is_key_pressed(Key::Right, KeyRepeat::Yes) { 0.1 }
                else { 0.0 };
            if delta != 0.0 {
                audio.adjust_levels(selected == 0, delta);
                if selected == 1 { audio.click_ui(); }
            }
        }

        let settings = audio.measurements();
        let levels = [settings.music_level, settings.effects_level];
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 51, "Audio Settings", 2, TEXT);
        for (row, label) in ["Music", "Sound effects", "Mute all audio", "Reconnect audio output"]
            .iter().enumerate() {
            let y = FIRST_ROW + row * STRIDE;
            for line in y..y + 46 {
                pixels[line * WIDTH + 125..line * WIDTH + 675]
                    .fill(if selected == row { 0x263c59 } else { 0x152234 });
            }
            text::draw_at(&mut pixels, WIDTH, 146, y + 14, label, 1, TEXT);
            if let Some(&level) = levels.get(row) {
                let end = BAR_START + ((BAR_END - BAR_START) as f32 * level) as usize;
                for line in y + 31..y + 36 {
                    pixels[line * WIDTH + BAR_START..line * WIDTH + BAR_END].fill(0x101a2a);
                    pixels[line * WIDTH + BAR_START..line * WIDTH + end].fill(0x69a7d4);
                }
                let percent = format!("{}%", (level * 100.0).round() as u32);
                text::draw_at(&mut pixels, WIDTH, BAR_START, y + 9, &percent, 1, TEXT);
            } else if row == 2 {
                let label = if settings.muted { "On" } else { "Off" };
                text::draw_at(&mut pixels, WIDTH, BAR_START, y + 14, label, 1, TEXT);
            } else {
                let label = if settings.device_available { "Connected" } else { "Unavailable" };
                text::draw_at(&mut pixels, WIDTH, BAR_START, y + 14, label, 1, TEXT);
            }
        }
        text::draw_centered(&mut pixels, WIDTH, 385,
            "Up / Down select   Left / Right adjust   Enter toggle mute   Esc return", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(())
}

pub fn select_battle(
    rows: &[BattleMenuRow<'_>], selected: &mut usize, launch_failed: bool,
    fleet_rows: &[String], squad_rows: &[String],
    ranking_rows: Option<&[Vec<String>; 6]>,
    squad_ranking_rows: Option<&[Vec<String>; 5]>,
    shop_rows: &[NativeShopMenuRow], banked_tsv: u64, shipyard_available: bool,
    transfer_rows: &[NativeTransferMenuRow],
    create_rows: &[NativeCreateSquadMenuRow],
    tactics_rows: &[NativeTacticsMenuRow],
    delete_rows: &[NativeDeleteSquadMenuRow],
    name_rows: &[NativeNameMenuRow],
    codex_types: Option<&[u8]>,
    practice_missions: &[bool],
    career_stats: NativeCampaignMenuStats,
    shipyard_intro_seen: bool,
    mut mark_shipyard_intro_seen: impl FnMut(),
    rejected_tactics: Option<(&NativeSavedSquadTactics, &str)>,
    rejected_purchase: Option<&NativeShipyardDraft>,
    mut load_formations: impl FnMut(i32) -> HashMap<i64, NativeTacticsFormationPreview>,
) -> Result<Option<NativeBattleMenuAction>, minifb::Error> {
    select_battle_inner(rows, selected, launch_failed, fleet_rows, squad_rows,
        ranking_rows, squad_ranking_rows, shop_rows, banked_tsv, shipyard_available,
        shipyard_intro_seen, &mut mark_shipyard_intro_seen,
        transfer_rows, create_rows, tactics_rows,
        delete_rows, name_rows, codex_types, practice_missions, Some(career_stats), None,
        rejected_tactics, rejected_purchase, &mut load_formations)
}

/// The packaged-game launcher uses the same list renderer without exposing
/// campaign-only FleetShip, purchase or SavedSquad tools until a career opens.
pub fn select_library(
    rows: &[BattleMenuRow<'_>], selected: &mut usize, launch_failed: bool,
) -> Result<Option<usize>, minifb::Error> {
    select_library_list("Bees Native", rows, selected, launch_failed)
}

pub fn select_library_list(
    title: &str, rows: &[BattleMenuRow<'_>], selected: &mut usize, launch_failed: bool,
) -> Result<Option<usize>, minifb::Error> {
    match select_battle_inner(rows, selected, launch_failed,
        &[], &[], None, None, &[], 0, false,
        false, &mut || {},
        &[], &[], &[], &[], &[], None, &[], None, Some(title),
        None, None, &mut |_| HashMap::new())? {
        Some(NativeBattleMenuAction::Play(index)) => Ok(Some(index)),
        _ => Ok(None),
    }
}

pub struct FreeplaySquadRow {
    pub item_id: i64,
    pub label: String,
    pub supply: u64,
    pub deployed: bool,
    pub required: bool,
}

/// Select a saved fleet in one window. The caller owns the authoritative
/// preflight and writes the chosen deployment only after it passes.
pub fn choose_freeplay_squads(
    level_name: &str, squads: &mut [FreeplaySquadRow], formations: &[Vec<FreeplayFormationSlot>],
    fixed_supply: u64, cap: Option<u64>,
    preflight: impl FnMut(&[i64]) -> Result<(), String>,
) -> Result<Option<Vec<i64>>, minifb::Error> {
    choose_fleet_items(level_name, squads, fixed_supply, cap, FleetPicker::Freeplay(formations), preflight)
}

pub fn choose_campaign_squads(
    mission: &str, squads: &mut [FreeplaySquadRow], formations: &[Vec<FreeplayFormationSlot>],
    fixed_supply: u64,
    cap: Option<u64>,
    preflight: impl FnMut(&[i64]) -> Result<(), String>,
) -> Result<Option<Vec<i64>>, minifb::Error> {
    choose_fleet_items(
        mission, squads, fixed_supply, cap, FleetPicker::Campaign(formations), preflight,
    )
}

pub fn choose_freeplay_reserve(
    faction: &str, ships: &mut [FreeplaySquadRow], max: usize,
) -> Result<Option<Vec<i64>>, minifb::Error> {
    choose_fleet_items(faction, ships, 0, Some(max as u64), FleetPicker::Reserve, |_| Ok(()))
}

#[derive(Clone, Copy)]
enum FleetPicker<'a> {
    Freeplay(&'a [Vec<FreeplayFormationSlot>]), Campaign(&'a [Vec<FreeplayFormationSlot>]), Reserve,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FleetPickerHit { Toggle(usize), Inspect(usize), Launch }

fn choose_fleet_items(
    subtitle: &str, squads: &mut [FreeplaySquadRow], fixed_supply: u64, cap: Option<u64>,
    picker: FleetPicker<'_>, mut preflight: impl FnMut(&[i64]) -> Result<(), String>,
) -> Result<Option<Vec<i64>>, minifb::Error> {
    if squads.is_empty() { return Ok(None); }
    let formations = match picker {
        FleetPicker::Freeplay(formations) | FleetPicker::Campaign(formations) => formations,
        FleetPicker::Reserve => &[],
    };
    let formation_at = |index: usize| formations.get(index).filter(|items| !items.is_empty());
    let can_inspect = formations.iter().any(|items| !items.is_empty());
    let campaign = matches!(picker, FleetPicker::Campaign(_));
    let can_show_guide = !matches!(picker, FleetPicker::Reserve);
    let allow_fixed_only = campaign && squads.iter().any(|squad| squad.required);
    let (window_title, heading, units, action, selected_label) = match picker {
        FleetPicker::Reserve =>
            ("Bees | Reserve Hulls", "CHOOSE RESERVE HULLS", "hulls", "F: use selected hulls", "SELECTED"),
        FleetPicker::Freeplay(_) =>
            ("Bees | Saved Level Squads", "CHOOSE DEPLOYED SQUADS", "TSV", "F: apply squads", "DEPLOY"),
        FleetPicker::Campaign(_) =>
            ("Bees | Campaign Deployment", "CHOOSE DEPLOYED SQUADS", "TSV", "F: launch mission", "DEPLOY"),
    };
    let mut window = Window::new(window_title, WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut selected = 0;
    let mut first = 0;
    let mut mouse_down = false;
    let mut pressed = None;
    let mut feedback = None;
    const START_TOP: usize = LIST_TOP + ROW_HEIGHT * PAGE_SIZE + 8;
    const INSPECT_COLUMN: std::ops::Range<f32> = 500.0..620.0;
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) { return Ok(None); }
        if can_show_guide && (window.is_key_pressed(Key::F1, KeyRepeat::No) ||
            window.is_key_pressed(Key::H, KeyRepeat::No))
        {
            show_fleet_deployment_guide(&mut window, &mut pixels)?;
            mouse_down = window.get_mouse_down(MouseButton::Left);
            pressed = None;
            continue;
        }
        navigate_rows(&window, &mut selected, &mut first, squads.len());
        let hover = super::virtual_window_mouse(&window, WIDTH, HEIGHT).and_then(|(x, y)| {
            if !(52.0..(WIDTH - 52) as f32).contains(&x) { return None; }
            let y = y as usize;
            if (START_TOP..START_TOP + 32).contains(&y) {
                return Some(FleetPickerHit::Launch);
            }
            if !(LIST_TOP..LIST_TOP + ROW_HEIGHT * PAGE_SIZE).contains(&y) { return None; }
            let index = first + (y - LIST_TOP) / ROW_HEIGHT;
            (index < squads.len()).then(|| {
                if formation_at(index).is_some() && INSPECT_COLUMN.contains(&x) { FleetPickerHit::Inspect(index) }
                else { FleetPickerHit::Toggle(index) }
            })
        });
        let down = window.get_mouse_down(MouseButton::Left);
        let activated = if down && !mouse_down {
            pressed = hover;
            None
        } else if !down && mouse_down {
            pressed.take().filter(|&index| hover == Some(index))
        } else { None };
        mouse_down = down;
        let inspect = match activated {
            Some(FleetPickerHit::Inspect(index)) => Some(index),
            _ => window.is_key_pressed(Key::I, KeyRepeat::No).then_some(selected),
        };
        if let Some(index) = inspect {
            if let Some(formation) = formation_at(index) {
                selected = index;
                let mut preview = formation.to_vec();
                show_formation(&mut window, &mut pixels, &squads[selected].label, &mut preview, false, false)?;
                mouse_down = window.get_mouse_down(MouseButton::Left);
                pressed = None;
                continue;
            }
        }
        let toggle = match activated {
            Some(FleetPickerHit::Toggle(index)) => Some(index),
            _ => (window.is_key_pressed(Key::Space, KeyRepeat::No) ||
                window.is_key_pressed(Key::Enter, KeyRepeat::No)).then_some(selected),
        };
        if let Some(index) = toggle {
            selected = index;
            if squads[index].required {
                feedback = Some("This squad is required for the mission".to_owned());
            } else {
                squads[index].deployed = !squads[index].deployed;
                feedback = None;
            }
        }
        let optional = |squad: &&FreeplaySquadRow| squad.deployed && !squad.required;
        let selected_supply = squads.iter().filter(optional)
            .map(|squad| squad.supply).fold(0_u64, u64::saturating_add);
        let used = fixed_supply.saturating_add(selected_supply);
        let has_selection = if campaign { allow_fixed_only || squads.iter().any(|squad|
            squad.deployed && !squad.required)
        } else { selected_supply > 0 };
        let can_start = has_selection &&
            cap.is_none_or(|cap| used <= cap);
        if can_start && (activated == Some(FleetPickerHit::Launch) || window.is_key_pressed(Key::F, KeyRepeat::No)) {
            let deployment = squads.iter().filter(optional)
                .map(|squad| squad.item_id).collect::<Vec<_>>();
            match preflight(&deployment) {
                Ok(()) => return Ok(Some(deployment)),
                Err(error) => feedback = Some(error),
            }
        }
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 20, heading, 1, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 52, text::fit(subtitle, WIDTH - 120), 1, MUTED);
        let mut supply = cap.map_or_else(|| format!("{used} {units} selected"),
            |cap| format!("{used}/{cap} {units} selected"));
        if campaign && fixed_supply > 0 {
            supply.push_str(&format!("  ({fixed_supply} required)"));
        }
        text::draw_centered(&mut pixels, WIDTH, 83, &supply, 1,
            if can_start { [117, 219, 171] } else { [255, 172, 146] });
        for (offset, squad) in squads.iter().skip(first).take(PAGE_SIZE).enumerate() {
            let index = first + offset;
            let top = LIST_TOP + offset * ROW_HEIGHT;
            let over_inspect = hover == Some(FleetPickerHit::Inspect(index));
            if index == selected || hover == Some(FleetPickerHit::Toggle(index)) || over_inspect {
                for y in top..top + ROW_HEIGHT - 3 {
                    pixels[y * WIDTH + 52..y * WIDTH + WIDTH - 52].fill(0x20354e);
                }
            }
            let label_width = if can_inspect { 425 } else { WIDTH - 250 };
            text::draw_at(&mut pixels, WIDTH, 65, top + 6, text::fit(&squad.label, label_width), 1, TEXT);
            if formation_at(index).is_some() {
                text::draw_at(&mut pixels, WIDTH, 510, top + 6, "Inspect", 1,
                    if over_inspect { TEXT } else { MUTED });
            }
            let state = if squad.required { "REQUIRED" }
                else if squad.deployed { selected_label } else { "RESERVE" };
            text::draw_at(&mut pixels, WIDTH, WIDTH - 160, top + 6, state, 1,
                if squad.deployed { [117, 219, 171] } else { MUTED });
        }
        for y in START_TOP..START_TOP + 32 {
            pixels[y * WIDTH + 52..y * WIDTH + WIDTH - 52].fill(
                if can_start { 0x1a3b40 } else { 0x17212f });
        }
        text::draw_centered(&mut pixels, WIDTH, START_TOP + 3,
            action, 1, if can_start { TEXT } else { MUTED });
        let hint = feedback.as_deref().unwrap_or(if can_inspect {
            "Space: toggle   I: inspect   H / F1: guide   Esc: cancel"
        } else if can_show_guide {
            "Click or press Space to toggle   H / F1: guide   Esc: cancel"
        } else { "Click or press Space to toggle   Esc: cancel" });
        text::draw_centered(&mut pixels, WIDTH, HEIGHT - 32,
            text::fit(hint, WIDTH - 104), 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(None)
}

fn show_fleet_deployment_guide(
    window: &mut Window, pixels: &mut [u32],
) -> Result<(), minifb::Error> {
    const PAGES: [(&str, [&str; 4]); 4] = [
        ("DEPLOY YOUR FLEET", [
            "Select saved squads to bring into this battle.",
            "DEPLOY squads enter the battle; RESERVE squads stay out.",
            "Use Space or click a row to switch its deployment state.",
            "Campaign missions keep required squads selected.",
        ]),
        ("MANAGE SUPPLY", [
            "The counter shows the supply used by required and selected squads.",
            "When a supply cap is shown, optional squads must fit within it.",
            "A red counter means the current deployment exceeds that cap.",
            "Remove an optional squad to free its supply.",
        ]),
        ("INSPECT SQUADS", [
            "Select a row and press I, or click Inspect, to view its formation.",
            "The preview shows the hulls and saved positions in the squad.",
            "Press Escape or Enter to return to this deployment list.",
            "Required squads can be inspected but cannot be removed.",
        ]),
        ("READY TO LAUNCH", [
            "Review the selected squads and supply counter before launch.",
            "Press F or click the launch bar to validate this deployment.",
            "If validation finds a problem, its message appears below the list.",
            "Press Escape at any time to leave without changing the battle.",
        ]),
    ];
    let mut page = 0_usize;
    let mut mouse_down = window.get_mouse_down(MouseButton::Left);
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) ||
            window.is_key_pressed(Key::F1, KeyRepeat::No) ||
            window.is_key_pressed(Key::H, KeyRepeat::No)
        { return Ok(()); }
        if window.is_key_pressed(Key::Left, KeyRepeat::No) ||
            window.is_key_pressed(Key::Backspace, KeyRepeat::No)
        { page = page.saturating_sub(1); }
        if window.is_key_pressed(Key::Right, KeyRepeat::No) ||
            window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Space, KeyRepeat::No)
        {
            if page + 1 == PAGES.len() { return Ok(()); }
            page += 1;
        }
        let mouse = super::virtual_window_mouse(window, WIDTH, HEIGHT);
        let down = window.get_mouse_down(MouseButton::Left);
        if down && !mouse_down && mouse.is_some_and(|(x, y)| y >= 420.0 && y < 458.0 &&
            ((120.0..360.0).contains(&x) || (600.0..840.0).contains(&x)))
        {
            let (x, _) = mouse.expect("guide click has a position");
            if x < 360.0 { page = page.saturating_sub(1); }
            else if page + 1 == PAGES.len() { return Ok(()); }
            else { page += 1; }
        }
        mouse_down = down;

        pixels.fill(0x080e19);
        for y in 58..393 { pixels[y * WIDTH + 70..WIDTH - 70 + y * WIDTH].fill(0x142235); }
        let (title, lines) = PAGES[page];
        text::draw_centered(pixels, WIDTH, 83, title, 2, TEXT);
        for (index, line) in lines.iter().enumerate() {
            text::draw_at(pixels, WIDTH, 112, 163 + index * 42,
                text::fit(line, WIDTH - 224), 1, TEXT);
        }
        text::draw_centered(pixels, WIDTH, 367,
            &format!("{} / {}", page + 1, PAGES.len()), 1, MUTED);
        for (x, label) in [(120, "Back"), (600, "Next / Close")] {
            for y in 420..458 { pixels[y * WIDTH + x..y * WIDTH + x + 240].fill(0x1a3b40); }
            text::draw_centered(pixels, WIDTH, 432, label, 1, TEXT);
        }
        text::draw_centered(pixels, WIDTH, 482,
            "Left / Backspace: previous   Right / Enter / Space: next   Esc: close", 1, MUTED);
        window.update_with_buffer(pixels, WIDTH, HEIGHT)?;
    }
    Ok(())
}

#[derive(Clone)]
pub struct FreeplayFormationSlot {
    pub hull: String,
    pub ship_type: u8,
    pub offset: [f32; 2],
    pub footprint: [f32; 2],
    pub vacant: bool,
}

pub fn edit_freeplay_formation(
    name: &str, slots: &mut [FreeplayFormationSlot],
) -> Result<bool, minifb::Error> {
    if slots.is_empty() { return Ok(false); }
    let mut window = Window::new("Bees | FreePlay Formation", WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    show_formation(&mut window, &mut pixels, name, slots, true, true)
}

fn freeplay_formation_preset(
    kind: NativeSquadFormationKind, slots: &[FreeplayFormationSlot], origin: [f32; 2],
) -> Option<Vec<[f32; 2]>> {
    let template = NativeSavedSquadFormation { kind, ..NativeSavedSquadFormation::authored() };
    let positions = template.preview_slots(slots.len())?;
    let count = positions.len() as f32;
    let [sum_x, sum_y] = positions.iter().fold([0.0, 0.0], |[x, y], slot| [x + slot.x, y + slot.y]);
    // Keep the source spacing for small hulls. Larger hulls need additional
    // room on each axis so adjacent slots can still deploy together.
    let spacing = slots.iter().fold([1.0_f32; 2], |[x, y], slot| [
        x.max(slot.footprint[0] / 15.0), y.max(slot.footprint[1] / 15.0),
    ]);
    let positions = positions.into_iter().map(|slot| [
        origin[0] + (slot.x - sum_x / count) * spacing[0],
        origin[1] + (slot.y - sum_y / count) * spacing[1],
    ]).collect::<Vec<_>>();
    positions.iter().flatten().all(|value| (-4096.0..=4096.0).contains(value)).then_some(positions)
}

fn show_formation(
    window: &mut Window, pixels: &mut [u32], name: &str,
    slots: &mut [FreeplayFormationSlot], editable: bool, enable_presets: bool,
) -> Result<bool, minifb::Error> {
    if slots.is_empty() { return Ok(false); }
    const FIELD_X: usize = 44;
    const FIELD_Y: usize = 84;
    const FIELD_WIDTH: usize = WIDTH - 2 * FIELD_X;
    const FIELD_HEIGHT: usize = 298;
    const CENTER: [f32; 2] = [(WIDTH / 2) as f32, (FIELD_Y + FIELD_HEIGHT / 2) as f32];
    const PRESET_Y: usize = 58;
    const PRESET_HEIGHT: usize = 22;
    const PRESET_WIDTH: usize = FIELD_WIDTH / 6;
    let mut presets = Vec::new();
    if enable_presets {
        use NativeSquadFormationKind::*;
        let count = slots.len() as f32;
        let origin = slots.iter().fold([0.0, 0.0], |[x, y], slot|
            [x + slot.offset[0], y + slot.offset[1]]).map(|sum| sum / count);
        presets.extend([
            ("Line", Line), ("Box", Box), ("Arrow", HollowPyramid),
            ("Rectangle", Rectangle), ("Pyramid", Pyramid),
        ].map(|(label, kind)| (label, freeplay_formation_preset(kind, slots, origin))));
        presets.push(("Restore", Some(slots.iter().map(|slot| slot.offset).collect())));
    }
    let fit = |slots: &[FreeplayFormationSlot]| {
        let extent = slots.iter().fold([1.0_f32; 2], |extent, slot| [
            extent[0].max(slot.offset[0].abs() + slot.footprint[0] / 2.0),
            extent[1].max(slot.offset[1].abs() + slot.footprint[1] / 2.0),
        ]);
        6.0_f32.min((FIELD_WIDTH as f32 / 2.0 - 20.0) / extent[0])
            .min((FIELD_HEIGHT as f32 / 2.0 - 20.0) / extent[1])
    };
    let mut scale = fit(slots);
    let mut selected = 0;
    let mut dragging = None::<[f32; 2]>;
    let mut was_down = window.get_mouse_down(MouseButton::Left);
    let mut apply_pressed = false;

    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) { return Ok(false); }
        if window.is_key_pressed(Key::Enter, KeyRepeat::No) { return Ok(editable); }
        let mouse = super::virtual_window_mouse(window, WIDTH, HEIGHT);
        let down = window.get_mouse_down(MouseButton::Left);
        let hovered_preset = mouse.filter(|&(x, y)|
            (FIELD_X as f32..(FIELD_X + PRESET_WIDTH * presets.len()) as f32).contains(&x) &&
            (PRESET_Y as f32..(PRESET_Y + PRESET_HEIGHT) as f32).contains(&y))
            .map(|(x, _)| (x as usize - FIELD_X) / PRESET_WIDTH);
        if down && !was_down {
            if let Some(offsets) = hovered_preset.and_then(|index| presets[index].1.as_ref()) {
                for (slot, &offset) in slots.iter_mut().zip(offsets) { slot.offset = offset; }
                scale = fit(slots);
            }
        }
        let center = |[x, y]: [f32; 2]| [CENTER[0] + x * scale, CENTER[1] - y * scale];
        let over_apply = mouse.is_some_and(|(x, y)| (310.0..490.0).contains(&x) &&
            (419.0..450.0).contains(&y));
        if down && !was_down {
            apply_pressed = over_apply;
            if let Some((x, y)) = mouse.filter(|&(x, y)|
                (FIELD_X as f32..(FIELD_X + FIELD_WIDTH) as f32).contains(&x) &&
                (FIELD_Y as f32..(FIELD_Y + FIELD_HEIGHT) as f32).contains(&y))
            {
                if let Some(index) = slots.iter().enumerate().rev().find_map(|(index, slot)| {
                    let [cx, cy] = center(slot.offset);
                    ((x - cx).abs() <= (slot.footprint[0] * scale / 2.0).max(4.0) &&
                        (y - cy).abs() <= (slot.footprint[1] * scale / 2.0).max(4.0)).then_some(index)
                }) {
                    selected = index;
                    let [cx, cy] = center(slots[selected].offset);
                    if editable { dragging = Some([x - cx, y - cy]); }
                }
            }
        }
        if !down && was_down {
            if apply_pressed && over_apply { return Ok(editable); }
            apply_pressed = false;
            dragging = None;
        }
        was_down = down;
        if window.is_key_pressed(Key::Tab, KeyRepeat::No) {
            selected = (selected + 1) % slots.len();
            dragging = None;
        }
        if !editable {
            if window.is_key_pressed(Key::Left, KeyRepeat::Yes) {
                selected = (selected + slots.len() - 1) % slots.len();
            } else if window.is_key_pressed(Key::Right, KeyRepeat::Yes) {
                selected = (selected + 1) % slots.len();
            }
        }

        let slot = &mut slots[selected];
        let step = if window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift)
            { 0.25 } else { 1.0 };
        let moves = [
            (Key::Left, 0, -step), (Key::Right, 0, step),
            (Key::Down, 1, -step), (Key::Up, 1, step),
        ];
        let mut offset = slot.offset;
        let mut moved = false;
        if let (Some([dx, dy]), Some((x, y))) = (dragging, mouse) {
            offset = [(x - dx - CENTER[0]) / scale, (CENTER[1] - y + dy) / scale];
            moved = center(slot.offset).iter().zip([x - dx, y - dy])
                .any(|(current, wanted)| (*current - wanted).abs() > 0.01);
        }
        for (key, axis, distance) in moves {
            if editable && window.is_key_pressed(key, KeyRepeat::Yes) {
                offset[axis] += distance;
                moved = true;
            }
        }
        if moved {
            let extents = [FIELD_WIDTH as f32, FIELD_HEIGHT as f32];
            for axis in 0..2 {
                let limit = ((extents[axis] / 2.0 - 4.0) / scale - slot.footprint[axis] / 2.0)
                    .clamp(0.0, 4096.0);
                slot.offset[axis] = offset[axis].clamp(-limit, limit);
            }
        }

        pixels.fill(0x080e19);
        text::draw_centered(pixels, WIDTH, 15,
            if editable { "Squad formation" } else { "Inspect squad" }, 2, TEXT);
        text::draw_centered(pixels, WIDTH, if editable { 44 } else { 53 },
            text::fit(name, WIDTH - 100), 1, MUTED);
        for (index, (label, offsets)) in presets.iter().enumerate() {
            let left = FIELD_X + index * PRESET_WIDTH;
            let background = if offsets.is_some() && hovered_preset == Some(index) { 0x255052 }
                else { 0x1a3145 };
            for y in PRESET_Y..PRESET_Y + PRESET_HEIGHT {
                pixels[y * WIDTH + left..y * WIDTH + left + PRESET_WIDTH - 4].fill(background);
            }
            let color = if offsets.is_some() { TEXT } else { MUTED };
            let x = left + (PRESET_WIDTH - 4 - text::width(label, 1)) / 2;
            text::draw_at(pixels, WIDTH, x, PRESET_Y + 7, label, 1, color);
        }
        for y in FIELD_Y..FIELD_Y + FIELD_HEIGHT {
            let row = &mut pixels[y * WIDTH + FIELD_X..y * WIDTH + FIELD_X + FIELD_WIDTH];
            row.fill(if y == CENTER[1] as usize { 0x20354e } else { 0x101c2d });
            row[FIELD_WIDTH / 2] = 0x20354e;
        }
        for (index, slot) in slots.iter().enumerate() {
            let [cx, cy] = center(slot.offset);
            let [half_width, half_height] = slot.footprint.map(|extent| (extent * scale / 2.0).max(4.0));
            let x0 = ((cx - half_width) as usize).clamp(FIELD_X, FIELD_X + FIELD_WIDTH);
            let x1 = ((cx + half_width) as usize).clamp(FIELD_X, FIELD_X + FIELD_WIDTH);
            let y0 = ((cy - half_height) as usize).clamp(FIELD_Y, FIELD_Y + FIELD_HEIGHT);
            let y1 = ((cy + half_height) as usize).clamp(FIELD_Y, FIELD_Y + FIELD_HEIGHT);
            let color = if index == selected { 0x75dbab } else if slot.vacant { 0x52637b }
                else { 0x4889ae };
            for y in y0..y1 {
                let row = &mut pixels[y * WIDTH + x0..y * WIDTH + x1];
                if y == y0 || y + 1 == y1 { row.fill(color); }
                else if let Some((first, rest)) = row.split_first_mut() {
                    *first = color;
                    if let Some(last) = rest.last_mut() { *last = color; }
                }
            }
            if !slot.vacant {
                super::software::draw_formation_hull(pixels, WIDTH, HEIGHT, slot.ship_type,
                    [x0 + 1, y0 + 1, x1.saturating_sub(1), y1.saturating_sub(1)]);
            }
        }
        let slot = &slots[selected];
        let [x, y] = slot.offset;
        let state = if slot.vacant { "  [Vacant slot]" } else { "" };
        let selected_label = format!("{}{}   X {x:.2}   Y {y:.2}", slot.hull, state);
        text::draw_centered(pixels, WIDTH, 391, text::fit(&selected_label, WIDTH - 96), 1, TEXT);
        for y in 419..450 {
            pixels[y * WIDTH + 310..y * WIDTH + 490].fill(
                if over_apply { 0x255052 } else { 0x1a3b40 });
        }
        text::draw_centered(pixels, WIDTH, 423,
            if enable_presets { "Apply formation" } else if editable { "Keep draft" }
            else { "Back to deployment" }, 1, TEXT);
        text::draw_centered(pixels, WIDTH, 463,
            if editable { "Drag or use arrows   Tab: next hull   Shift: fine movement   Esc: cancel" }
            else { "Click a hull or use Left/Right   Esc: back" },
            1, MUTED);
        window.update_with_buffer(pixels, WIDTH, HEIGHT)?;
    }
    Ok(false)
}

pub fn show_freeplay_record(
    title: &str, details: &[String], can_name: bool,
) -> Result<bool, minifb::Error> {
    show_details(title, details, can_name)
}

pub fn show_library_notice(title: &str, details: &[String]) -> Result<(), minifb::Error> {
    let mut lines = Vec::new();
    for detail in details {
        let mut remaining = detail.trim();
        while !remaining.is_empty() && lines.len() < 10 {
            let fitted = text::fit(remaining, WIDTH - 220);
            let end = if fitted.len() == remaining.len() { fitted.len() }
                else { fitted.rfind(char::is_whitespace).filter(|&index| index > 0).unwrap_or(fitted.len()) };
            if end == 0 { break; }
            lines.push(remaining[..end].to_owned());
            remaining = remaining[end..].trim_start();
        }
        if lines.len() == 10 { break; }
    }
    show_details(title, &lines, false).map(|_| ())
}

pub fn confirm_disable_campaign_tips() -> Result<bool, minifb::Error> {
    let mut window = Window::new("Bees | Campaign tips", WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut mouse_down = false;
    let mut pressed = None;
    while window.is_open() {
        if window.is_key_pressed(Key::Y, KeyRepeat::No) { return Ok(true); }
        if window.is_key_pressed(Key::N, KeyRepeat::No) ||
            window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Escape, KeyRepeat::No)
        {
            return Ok(false);
        }
        let hover = super::virtual_window_mouse(&window, WIDTH, HEIGHT)
            .and_then(|(x, y)| {
                if !(350.0..398.0).contains(&y) { return None; }
                if (145.0..380.0).contains(&x) { Some(true) }
                else if (420.0..655.0).contains(&x) { Some(false) }
                else { None }
            });
        let down = window.get_mouse_down(MouseButton::Left);
        if down && !mouse_down { pressed = hover; }
        if !down && mouse_down {
            if let Some(disable) = pressed.take().filter(|&choice| hover == Some(choice)) {
                return Ok(disable);
            }
        }
        mouse_down = down;
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 92,
            "Returning to the campaign?", 2, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 173,
            "Would you like to turn off campaign tips?", 1, MUTED);
        let (yes_color, no_color) = match hover {
            Some(true) => (0x255052, 0x1a3b40),
            Some(false) => (0x1a3b40, 0x255052),
            None => (0x1a3b40, 0x1a3b40),
        };
        for y in 350..398 {
            pixels[y * WIDTH + 145..y * WIDTH + 380].fill(yes_color);
            pixels[y * WIDTH + 420..y * WIDTH + 655].fill(no_color);
        }
        text::draw_at(&mut pixels, WIDTH, 200, 367, "Yes, turn off tips", 1, TEXT);
        text::draw_at(&mut pixels, WIDTH, 476, 367, "No, keep tips", 1, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 438,
            "Y: disable   N / Enter / Esc: keep tips", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(false)
}

fn show_details(title: &str, details: &[String], can_name: bool) -> Result<bool, minifb::Error> {
    let mut window = Window::new(&format!("Bees | {title}"), WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut pressed = None;
    let mut old_down = false;
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) ||
            window.is_key_pressed(Key::Enter, KeyRepeat::No)
        {
            return Ok(false);
        }
        if can_name && window.is_key_pressed(Key::R, KeyRepeat::No) { return Ok(true); }
        let hover = super::virtual_window_mouse(&window, WIDTH, HEIGHT)
            .and_then(|(x, y)| {
                if !(427.0..465.0).contains(&y) { return None; }
                if (140.0..380.0).contains(&x) { return Some(false); }
                if can_name && (420.0..660.0).contains(&x) { return Some(true); }
                None
            });
        let down = window.get_mouse_down(MouseButton::Left);
        if down && !old_down { pressed = hover; }
        if !down && old_down {
            if let Some(action) = pressed.take().filter(|&action| hover == Some(action)) {
                return Ok(action);
            }
        }
        old_down = down;
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 29, text::fit(title, (WIDTH - 120) / 2), 2, TEXT);
        for y in 88..404 {
            pixels[y * WIDTH + 80..y * WIDTH + WIDTH - 80].fill(0x142235);
        }
        let step = (272 / details.len().max(1)).min(34);
        for (index, detail) in details.iter().enumerate() {
            text::draw_at(&mut pixels, WIDTH, 110, 110 + index * step,
                text::fit(detail, WIDTH - 220), 1, TEXT);
        }
        for (x, rename, label) in [(140, false, "Back"), (420, true, "R: Name hull")] {
            if rename && !can_name { continue; }
            for y in 427..465 {
                pixels[y * WIDTH + x..y * WIDTH + x + 240].fill(
                    if hover == Some(rename) { 0x255052 } else { 0x1a3b40 });
            }
            text::draw_at(&mut pixels, WIDTH, x + (240 - text::width(label, 1)) / 2, 434, label, 1, TEXT);
        }
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(false)
}

pub fn enter_commander_name(initial: &str) -> Result<Option<String>, minifb::Error> {
    enter_squad_text("Commander name", initial, 64, squad_name_key, |value| {
        let name = value.trim();
        (!name.is_empty()).then(|| name.to_owned())
    })
}

pub fn enter_fleet_hull_name(initial: &str) -> Result<Option<String>, minifb::Error> {
    enter_ship_or_squad_name("Fleet hull name", initial)
}

pub fn enter_saved_squad_name(initial: &str) -> Result<Option<String>, minifb::Error> {
    enter_ship_or_squad_name("Saved squad name", initial)
}

fn enter_ship_or_squad_name(heading: &str, initial: &str) -> Result<Option<String>, minifb::Error> {
    enter_squad_text(heading, initial, 32, squad_name_key, |value| {
        let value = value.trim();
        (!value.is_empty() && value.chars().count() <= 32 &&
            value.chars().all(|ch| !ch.is_control())).then(|| value.to_owned())
    })
}

pub fn enter_saved_squad_color(initial: [u8; 3]) -> Result<Option<[u8; 3]>, minifb::Error> {
    let [r, g, b] = initial;
    enter_squad_text("Squad color (RRGGBB)", &format!("{r:02X}{g:02X}{b:02X}"), 6,
        |key, _| hex_rgb_key(key), parse_squad_rgb)
}

pub fn enter_freeplay_level_name(initial: &str) -> Result<Option<String>, minifb::Error> {
    enter_squad_text("Save FreePlay level", initial, 80, squad_name_key, |value| {
        let value = value.trim();
        ((1..=80).contains(&value.chars().count()) &&
            value.chars().any(char::is_alphanumeric)).then(|| value.to_owned())
    })
}

pub fn enter_freeplay_supply(initial: Option<i32>) -> Result<Option<i32>, minifb::Error> {
    let initial = initial.map_or_else(String::new, |cap| cap.to_string());
    enter_squad_text("FreePlay supply limit (TSV)", &initial, 10,
        |key, _| hex_rgb_key(key).filter(char::is_ascii_digit),
        |value| value.parse::<i32>().ok().filter(|&cap| cap > 0))
}

fn enter_squad_text<T>(
    heading: &str, initial: &str, max_chars: usize,
    input_key: impl Fn(Key, bool) -> Option<char>, parse: impl Fn(&str) -> Option<T>,
) -> Result<Option<T>, minifb::Error> {
    let mut window = Window::new(heading, WIDTH, HEIGHT, WindowOptions {
        resize: true, scale_mode: ScaleMode::AspectRatioStretch, ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let mut value = initial.to_owned();
    while window.is_open() {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) { return Ok(None); }
        let shift = window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift);
        for key in window.get_keys_pressed(KeyRepeat::Yes) {
            match key {
                Key::Enter => {
                    if let Some(parsed) = parse(&value) { return Ok(Some(parsed)); }
                }
                Key::Backspace => { value.pop(); }
                key => {
                    if let Some(ch) = input_key(key, shift) {
                        if value.chars().count() < max_chars { value.push(ch); }
                    }
                }
            }
        }
        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 100, heading, 2, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 220, text::fit(&value, WIDTH - 120), 2, TEXT);
        text::draw_centered(&mut pixels, WIDTH, 390, "Enter: save   Esc: cancel", 1, MUTED);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(None)
}

fn select_battle_inner(
    rows: &[BattleMenuRow<'_>], selected: &mut usize, launch_failed: bool,
    fleet_rows: &[String], squad_rows: &[String],
    ranking_rows: Option<&[Vec<String>; 6]>,
    squad_ranking_rows: Option<&[Vec<String>; 5]>,
    shop_rows: &[NativeShopMenuRow], banked_tsv: u64, shipyard_available: bool,
    shipyard_intro_seen: bool, mark_shipyard_intro_seen: &mut dyn FnMut(),
    transfer_rows: &[NativeTransferMenuRow],
    create_rows: &[NativeCreateSquadMenuRow],
    tactics_rows: &[NativeTacticsMenuRow],
    delete_rows: &[NativeDeleteSquadMenuRow],
    name_rows: &[NativeNameMenuRow],
    codex_types: Option<&[u8]>,
    practice_missions: &[bool],
    career_stats: Option<NativeCampaignMenuStats>,
    library_title: Option<&str>,
    rejected_tactics: Option<(&NativeSavedSquadTactics, &str)>,
    rejected_purchase: Option<&NativeShipyardDraft>,
    load_formations: &mut dyn FnMut(i32) -> HashMap<i64, NativeTacticsFormationPreview>,
) -> Result<Option<NativeBattleMenuAction>, minifb::Error> {
    let library_mode = library_title.is_some();
    if rows.is_empty() { return Ok(None); }
    *selected = (*selected).min(rows.len() - 1);
    let window_title = format!("Bees | {}", library_title.unwrap_or("Battles"));
    let mut window = Window::new(&window_title,
        WIDTH, HEIGHT, WindowOptions {
            resize: true, scale_mode: ScaleMode::AspectRatioStretch,
            ..WindowOptions::default()
        })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    let search_input = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    if library_mode {
        window.set_input_callback(Box::new(super::multiplayer_menu::TypedText(
            std::rc::Rc::clone(&search_input),
        )));
    }
    let mut search = String::new();
    let mut search_time: Option<Instant> = None;
    let titles = rows.iter().map(|row| {
        let available = 560_usize.saturating_sub(text::width(row.status, 1));
        format!("{}{}", text::fit(row.title, available), row.status)
    }).collect::<Vec<_>>();
    let mut first = (*selected / PAGE_SIZE) * PAGE_SIZE;
    let mut mouse_down = false;
    // None is mission selection, false is ship careers, true is
    // saved-squad careers. Neither screen owns or mutates game data.
    let mut career_view: Option<bool> = None;
    // Rankings are precomputed from the durable career on menu open.
    let mut ranking_metric: Option<usize> = None;
    let mut show_codex = false;
    let mut codex_selected = 0_usize;
    let mut codex_first = 0_usize;
    let mut codex_rendered_type: Option<u8> = None;
    let mut codex_description_lines = Vec::<String>::new();
    let mut codex_description_scroll = 0_usize;
    let mut show_shop = rejected_purchase.is_some();
    let mut shipyard_intro_seen = shipyard_intro_seen;
    let mut show_shipyard_intro = !shipyard_intro_seen;
    if show_shop && !shipyard_intro_seen {
        // A rejected order can reopen the Shipyard directly on its review
        // screen; count that as the first visit just like keyboard or mouse.
        mark_shipyard_intro_seen();
        shipyard_intro_seen = true;
    }
    let mut show_transfer = false;
    let mut show_create = false;
    let mut reserve_draft: Option<ReserveSquadDraft> = None;
    let mut show_delete = false;
    let rejected_row = rejected_tactics.and_then(|(edit, _)|
        tactics_rows.iter().position(|row| row.side == edit.side && row.saved_squad_id == edit.saved_squad_id));
    let mut tactics_error = rejected_row.and(rejected_tactics.map(|(_, error)| error));
    let mut show_tactics = rejected_row.is_some();
    let mut tactic_edit_index: Option<usize> = None;
    let mut tactic_strategy = 1_u8;
    let mut tactic_chase = None;
    let mut tactic_cease_fire = false;
    let mut tactic_match_speed = false;
    let mut tactic_color = NativeSquadColorSetting::Inherit;
    // Editing happens entirely in the existing tactics view; only a
    // committed Tactics action reaches the saved-squad ledger.
    let mut hex_color_input: Option<String> = None;
    let mut tactic_formation = NativeSavedSquadFormation::authored();
    let mut formation_previews = HashMap::new();
    let mut preview_state = None::<(usize, NativeSavedSquadFormation, Vec<NativeSavedShipPlacement>)>;
    let mut preview_slots = Vec::<FreeplayFormationSlot>::new();
    let mut tactic_placements = Vec::<NativeSavedShipPlacement>::new();
    let mut tactic_ship_index = 0_usize;
    let mut placing_ship = false;
    let mut show_names = false;
    let mut name_selected = 0_usize;
    let mut name_first = 0_usize;
    let mut name_input = String::new();
    let mut shop_selected = rejected_row.unwrap_or(0);
    let mut shop_first = (shop_selected / PAGE_SIZE) * PAGE_SIZE;
    let mut shop_cart = rejected_purchase.map_or_else(Vec::new, |draft|
        draft.requisition.iter().map(|&(ship_type, destination, quantity)| ShipyardCartLine {
            side: draft.side, ship_type, destination, quantity,
            catalog_row: shop_rows.iter().position(|row| row.side == draft.side &&
                row.ship_type == ship_type && row.saved_squad_id == destination),
        }).collect());
    let mut shop_review = rejected_purchase.is_some();
    let mut shop_error = rejected_purchase.map(|draft| draft.error.as_str());
    let mut cart_selected = 0;
    let mut cart_first = 0;
    let mut shop_quantity = 1u32;
    let mut purchase_pressed = false;
    let mut shop_description_scroll = 0_usize;
    let mut shop_description_type = None;
    let ship_details = native_codex().ships.iter().map(|ship|
        codex_lines(&ship.description, 300)
    ).collect::<Vec<_>>();
    let mut fleet_selected = 0_usize;
    let mut fleet_first = 0_usize;
    if let (Some(index), Some((edit, _))) = (rejected_row, rejected_tactics) {
        tactic_edit_index = Some(index);
        tactic_strategy = edit.shooting_strategy_id;
        tactic_chase = edit.should_chase;
        tactic_cease_fire = edit.cease_fire;
        tactic_match_speed = edit.match_speed.unwrap_or(tactics_rows[index].match_speed);
        tactic_color = edit.color_setting.unwrap_or(tactics_rows[index].color_setting);
        tactic_formation = edit.formation.unwrap_or(tactics_rows[index].formation);
        tactic_placements = edit.placements.clone().unwrap_or_default();
    }
    while window.is_open() {
        if let Some(hex) = hex_color_input.as_mut() {
            // Full RGB input is modal: digits/letters must never activate
            // battle, purchase, mission or tactical shortcuts underneath.
            let mut apply = false;
            let mut cancel = false;
            for key in window.get_keys_pressed(KeyRepeat::Yes) {
                match key {
                    Key::Escape | Key::Tab => { cancel = true; break; }
                    Key::Enter => { apply = hex.len() == 6; break; }
                    Key::Backspace => { hex.pop(); }
                    key => {
                        if hex.len() < 6 {
                            if let Some(ch) = hex_rgb_key(key) { hex.push(ch); }
                        }
                    }
                }
            }
            if apply {
                if let Some(rgb) = parse_squad_rgb(hex) {
                    tactic_color = NativeSquadColorSetting::Custom(rgb);
                    hex_color_input = None;
                }
            } else if cancel {
                hex_color_input = None;
            }
            pixels.fill(0x080e19);
            text::draw_centered(&mut pixels, WIDTH, 60, "Custom squad color", 2, TEXT);
            text::draw_centered(&mut pixels, WIDTH, 125,
                "Enter six hexadecimal RGB digits (RRGGBB)", 1, MUTED);
            let current = hex_color_input.as_deref().unwrap_or("");
            let label = format!("#{}{}", current, "_".repeat(6 - current.len()));
            text::draw_centered(&mut pixels, WIDTH, 196, &label, 2, TEXT);
            if let Some(rgb) = parse_squad_rgb(current) {
                for y in 253..306 {
                    pixels[y * WIDTH + 310..y * WIDTH + 490]
                        .fill((u32::from(rgb[0]) << 16) |
                              (u32::from(rgb[1]) << 8) | u32::from(rgb[2]));
                }
            }
            text::draw_centered(&mut pixels, WIDTH, 365,
                "Enter accept color   Backspace delete   Esc cancel", 1, MUTED);
            mouse_down = window.get_mouse_down(MouseButton::Left);
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        // Escape returns to the parent campaign screen. A player browsing
        // ships, changing tactics or renaming a squad should not have to
        // abandon the entire battle launcher to reach mission selection.
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) {
            if shop_review {
                shop_review = false;
            } else if reserve_draft.take().is_some() {
                // The template view remains selected behind the draft.
            } else if show_codex {
                show_codex = false;
            } else if show_names {
                show_names = false;
            } else if show_shop || show_transfer || show_create ||
                show_delete || show_tactics
            {
                if show_shop { show_shipyard_intro = false; }
                show_shop = false;
                show_transfer = false;
                show_create = false;
                show_delete = false;
                show_tactics = false;
                tactic_edit_index = None;
            } else if ranking_metric.is_some() {
                ranking_metric = None;
            } else if career_view.is_some() {
                career_view = None;
            } else {
                break;
            }
            // A pointer release that closes a view must not become a
            // purchase, transfer or battle activation on the parent.
            mouse_down = window.get_mouse_down(MouseButton::Left);
            // Pump a new input frame before checking for another Esc edge.
            // Otherwise one keypress would close the submenu and immediately
            // exit the parent battle launcher on the same stale input state.
            window.update();
            continue;
        }
        if shop_review {
            let pointer = super::virtual_window_mouse(&window, WIDTH, HEIGHT);
            let pressed = window.get_mouse_down(MouseButton::Left);
            let click = if pressed && !mouse_down { pointer } else { None };
            let released = !pressed && mouse_down;
            mouse_down = pressed;
            if window.is_key_pressed(Key::Tab, KeyRepeat::No) || SHIPYARD_BACK.hit(click) {
                shop_review = false;
                window.update();
                continue;
            }
            navigate_rows(&window, &mut cart_selected, &mut cart_first, shop_cart.len());
            if let Some((x, y)) = click {
                let y = y as usize;
                if (100.0..700.0).contains(&x) &&
                    (LIST_TOP..LIST_TOP + PAGE_SIZE * ROW_HEIGHT).contains(&y) {
                    let index = cart_first + (y - LIST_TOP) / ROW_HEIGHT;
                    if index < shop_cart.len() { cart_selected = index; }
                }
            }
            let (ships, _) = shipyard_cart_total(&shop_cart, shop_rows);
            if let Some(line) = shop_cart.get_mut(cart_selected) {
                if window.is_key_pressed(Key::Delete, KeyRepeat::No) ||
                    window.is_key_pressed(Key::Backspace, KeyRepeat::No) || SHIPYARD_REMOVE.hit(click)
                {
                    shop_cart.remove(cart_selected);
                    cart_selected = cart_selected.min(shop_cart.len().saturating_sub(1));
                    cart_first = cart_first.min(cart_selected);
                    shop_error = None;
                } else if line.quantity > 1 &&
                    (window.is_key_pressed(Key::Left, KeyRepeat::Yes) || SHIPYARD_LESS.hit(click))
                {
                    line.quantity -= 1;
                    shop_error = None;
                } else if ships < 256 &&
                    (window.is_key_pressed(Key::Right, KeyRepeat::Yes) || SHIPYARD_MORE.hit(click))
                {
                    line.quantity += 1;
                    shop_error = None;
                }
            }
            let (ships, price) = shipyard_cart_total(&shop_cart, shop_rows);
            let unavailable = shipyard_checkout_error(&shop_cart, shop_rows, banked_tsv, ships, price);
            if click.is_some() {
                purchase_pressed = unavailable.is_none() && SHIPYARD_BUY.hit(click);
            }
            let confirm_click = released && purchase_pressed && SHIPYARD_BUY.hit(pointer);
            if released { purchase_pressed = false; }
            if unavailable.is_none() && (window.is_key_pressed(Key::Enter, KeyRepeat::No) || confirm_click) {
                return Ok(Some(NativeBattleMenuAction::BuyFleet {
                    side: shop_cart[0].side,
                    requisition: shop_cart.iter()
                        .map(|line| (line.ship_type, line.destination, line.quantity)).collect(),
                }));
            }
            draw_shipyard_review(&mut pixels, &shop_cart, shop_rows, cart_selected, cart_first,
                banked_tsv, ships, price, unavailable.or(shop_error), unavailable.is_none(), pointer);
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        if let Some(draft) = &mut reserve_draft {
            let template = &create_rows[draft.template];
            let rows = &template.reserve_ships;
            navigate_rows(&window, &mut draft.selected, &mut draft.first, rows.len());
            let pressed = window.get_mouse_down(MouseButton::Left);
            let clicked = if pressed && !mouse_down {
                super::virtual_window_mouse(&window, WIDTH, HEIGHT).and_then(|(x, y)| {
                    let y = y as usize;
                    if !(100.0..700.0).contains(&x) ||
                        !(LIST_TOP..LIST_TOP + PAGE_SIZE * ROW_HEIGHT).contains(&y)
                    { return None; }
                    let index = draft.first + (y - LIST_TOP) / ROW_HEIGHT;
                    (index < rows.len() && (y - LIST_TOP) % ROW_HEIGHT < ROW_HEIGHT - 4)
                        .then_some(index)
                })
            } else { None };
            mouse_down = pressed;
            if let Some(index) = clicked.or_else(||
                window.is_key_pressed(Key::Space, KeyRepeat::No).then_some(draft.selected))
            {
                draft.selected = index;
                let id = rows[index].0;
                if let Some(index) = draft.ships.iter().position(|&ship| ship == id) {
                    draft.ships.remove(index);
                } else if draft.ships.len() < template.squad_capacity {
                    draft.ships.push(id);
                }
            }
            if !draft.ships.is_empty() && window.is_key_pressed(Key::Enter, KeyRepeat::No) {
                return Ok(Some(NativeBattleMenuAction::FormSquad {
                    side: template.side,
                    template_saved_squad_id: template.template_saved_squad_id,
                    fleet_ship_ids: std::mem::take(&mut draft.ships),
                }));
            }
            pixels.fill(0x080e19);
            text::draw_centered(&mut pixels, WIDTH, 24, "Form squad from reserve", 2, TEXT);
            text::draw_centered(&mut pixels, WIDTH, 63, text::fit(&template.title, 560), 1, MUTED);
            text::draw_centered(&mut pixels, WIDTH, 87,
                &format!("{} / {} ships selected", draft.ships.len(), template.squad_capacity), 1, TEXT);
            for (index, (id, label)) in rows.iter().enumerate().skip(draft.first).take(PAGE_SIZE) {
                let top = LIST_TOP + (index - draft.first) * ROW_HEIGHT;
                let focused = draft.selected == index;
                for y in top..top + ROW_HEIGHT - 4 {
                    pixels[y * WIDTH + 100..y * WIDTH + 700].fill(
                        if focused { 0x294a66 } else { 0x142235 });
                }
                let picked = draft.ships.contains(id);
                text::draw_at(&mut pixels, WIDTH, 118, top + 8,
                    if picked { "[x]" } else { "[ ]" }, 1, TEXT);
                text::draw_at(&mut pixels, WIDTH, 154, top + 8, text::fit(label, 520), 1, TEXT);
            }
            if rows.len() > PAGE_SIZE {
                text::draw_centered(&mut pixels, WIDTH, 417,
                    &format!("{}-{} of {} reserve ships", draft.first + 1,
                        (draft.first + PAGE_SIZE).min(rows.len()), rows.len()), 1, MUTED);
            }
            text::draw_centered(&mut pixels, WIDTH, 441,
                "Up/Down browse   Space or click selects   Enter forms squad   Esc back",
                1, MUTED);
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        if !library_mode && !show_tactics && !show_names &&
            codex_types.is_some() &&
            window.is_key_pressed(Key::F2, KeyRepeat::No)
        {
            show_codex = !show_codex;
            codex_rendered_type = None;
            codex_description_scroll = 0;
            show_shop = false;
            show_transfer = false;
            show_create = false;
            show_delete = false;
            career_view = None;
            mouse_down = window.get_mouse_down(MouseButton::Left);
            window.update();
            continue;
        }
        if show_codex {
            let types = codex_types.unwrap_or(&[]);
            navigate_rows(&window, &mut codex_selected, &mut codex_first, types.len());
            let codex = native_codex();
            let current = types.get(codex_selected)
                .and_then(|&kind| codex.ships.get(usize::from(kind)));
            if let Some(ship) = current {
                if codex_rendered_type != Some(ship.ship_type) {
                    codex_description_lines = codex_lines(&ship.description, 518);
                    codex_description_scroll = 0;
                    codex_rendered_type = Some(ship.ship_type);
                }
            }
            let visible_description_lines = 13_usize;
            let max_scroll = codex_description_lines.len()
                .saturating_sub(visible_description_lines);
            if window.is_key_pressed(Key::Left, KeyRepeat::Yes) {
                codex_description_scroll = codex_description_scroll.saturating_sub(6);
            } else if window.is_key_pressed(Key::Right, KeyRepeat::Yes) {
                codex_description_scroll = codex_description_scroll.saturating_add(6)
                    .min(max_scroll);
            }
            pixels.fill(0x080e19);
            text::draw_centered(&mut pixels, WIDTH, 18, "Fleet Codex", 2, TEXT);
            text::draw_at(&mut pixels, WIDTH, 25, 65,
                "Source campaign ship classes", 1, MUTED);
            for y in 92..445 {
                pixels[y * WIDTH + 230] = 0x35536c;
            }
            if types.is_empty() {
                text::draw_at(&mut pixels, WIDTH, 270, 215,
                    "No Codex ship classes unlocked", 1, MUTED);
            }
            for (row, &kind) in types.iter().skip(codex_first)
                .take(PAGE_SIZE).enumerate()
            {
                let top = 97 + row * ROW_HEIGHT;
                for y in top..top + ROW_HEIGHT - 4 {
                    pixels[y * WIDTH + 16..y * WIDTH + 218].fill(
                        if codex_selected == codex_first + row {
                            0x294a66
                        } else { 0x142235 }
                    );
                }
                let ship = codex.ships.get(usize::from(kind));
                let name = ship.map(|ship| ship.name.as_str()).unwrap_or("Unknown");
                text::draw_at(&mut pixels, WIDTH, 26, top + 10,
                    text::fit(name, 180), 1, TEXT);
            }
            if let Some(ship) = current {
                text::draw_at(&mut pixels, WIDTH, 253, 88,
                    text::fit(&ship.name, 520), 2, TEXT);
                let metadata = [
                    format!("Health: {}    TSV: {}", ship.health, ship.tsv),
                    format!("Vision: {}    Speed: {}", ship.sight, ship.speed),
                    format!("Range: {}", ship.range),
                    format!("Power: {}", ship.power),
                    format!("Rate of fire: {}", ship.rate_of_fire),
                ];
                for (index, line) in metadata.iter().enumerate() {
                    text::draw_at(&mut pixels, WIDTH, 256, 130 + index * 19,
                        text::fit(line, 514), 1, TEXT);
                }
                for (row, line) in codex_description_lines.iter()
                    .skip(codex_description_scroll)
                    .take(visible_description_lines).enumerate()
                {
                    text::draw_at(&mut pixels, WIDTH, 256, 234 + row * 15,
                        text::fit(line, 520), 1, MUTED);
                }
                if max_scroll > 0 {
                    text::draw_at(&mut pixels, WIDTH, 256, 438,
                        &format!("Description lines {}-{} of {}",
                            codex_description_scroll + 1,
                            (codex_description_scroll + visible_description_lines)
                                .min(codex_description_lines.len()),
                            codex_description_lines.len()), 1, MUTED);
                }
            }
            text::draw_at(&mut pixels, WIDTH, 21, 440,
                &format!("{} / {}", codex_selected.saturating_add(1).min(types.len()),
                    types.len()), 1, MUTED);
            text::draw_centered(&mut pixels, WIDTH, 469,
                "Up/Down choose ship   Left/Right scroll text   F2/Esc back",
                1, MUTED);
            mouse_down = window.get_mouse_down(MouseButton::Left);
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        if !library_mode && !show_tactics && !show_names &&
            window.is_key_pressed(Key::R, KeyRepeat::No)
        {
            show_names = true;
            show_shop = false;
            show_transfer = false;
            show_create = false;
            show_delete = false;
            show_tactics = false;
            career_view = None;
            name_selected = 0;
            name_first = 0;
            name_input = name_rows.first().map_or(String::new(), |row| row.name.clone());
            // The opening R must not itself insert a literal 'r'.
            pixels.fill(0x080e19);
            text::draw_centered(&mut pixels, WIDTH, 40,
                "Name saved squads and FleetShips", 2, TEXT);
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        if show_names {
            for key in window.get_keys_pressed(KeyRepeat::Yes) {
                match key {
                    Key::Tab => { show_names = false; break; },
                    Key::Up | Key::Down | Key::PageUp | Key::PageDown |
                    Key::Home | Key::End => {
                        let next = renamed_row_index(name_selected, name_rows.len(), key);
                        if next != name_selected {
                            name_selected = next;
                            name_input = name_rows.get(next)
                                .map_or(String::new(), |row| row.name.clone());
                        }
                    }
                    Key::Enter => {
                        if let Some(row) = name_rows.get(name_selected) {
                            let name = name_input.trim().to_owned();
                            if !name.is_empty() && name.len() <= 32 &&
                                name != row.name
                            {
                                return Ok(Some(match row.target {
                                    NativeNameTarget::SavedSquad(saved_squad_id) =>
                                        NativeBattleMenuAction::NameSquad {
                                            side: row.side, saved_squad_id, name,
                                        },
                                    NativeNameTarget::FleetShip(fleet_ship_id) =>
                                        NativeBattleMenuAction::NameFleetShip {
                                            side: row.side, fleet_ship_id, name,
                                        },
                                }));
                            }
                        }
                    }
                    Key::Backspace => { name_input.pop(); },
                    key => {
                        let shift = window.is_key_down(Key::LeftShift) ||
                            window.is_key_down(Key::RightShift);
                        if let Some(ch) = squad_name_key(key, shift) {
                            if name_input.len() < 32 { name_input.push(ch); }
                        }
                    }
                }
            }
            if show_names {
                if let Some((_, vertical)) = window.get_scroll_wheel() {
                    let rows = vertical.abs().ceil() as usize;
                    let next = if vertical > 0.0 {
                        name_selected.saturating_sub(rows)
                    } else {
                        name_selected.saturating_add(rows)
                            .min(name_rows.len().saturating_sub(1))
                    };
                    if next != name_selected {
                        name_selected = next;
                        name_input = name_rows.get(next)
                            .map_or(String::new(), |row| row.name.clone());
                    }
                }
                if name_selected < name_first { name_first = name_selected; }
                if name_selected >= name_first + PAGE_SIZE {
                    name_first = name_selected + 1 - PAGE_SIZE;
                }
                pixels.fill(0x080e19);
                text::draw_centered(&mut pixels, WIDTH, 24,
                    "Name saved squads and FleetShips", 2, TEXT);
                text::draw_centered(&mut pixels, WIDTH, 73,
                    "Type a name (32 chars max). Enter save, Tab return to missions",
                    1, MUTED);
                text::draw_centered(&mut pixels, WIDTH, 96,
                    &format!("Current name: {}", if name_input.is_empty() {
                        "(unnamed)"
                    } else { name_input.as_str() }), 1, TEXT);
                if name_rows.is_empty() {
                    text::draw_centered(&mut pixels, WIDTH, 220,
                        "No player SavedSquads or FleetShips available to name", 1, MUTED);
                }
                for index in name_first..(name_first + PAGE_SIZE).min(name_rows.len()) {
                    let y = LIST_TOP + (index - name_first) * ROW_HEIGHT;
                    let background = if index == name_selected { 0x294a66 }
                        else { 0x142235 };
                    for line in y..y + ROW_HEIGHT - 4 {
                        pixels[line * WIDTH + 100..line * WIDTH + 700].fill(background);
                    }
                    let row = &name_rows[index];
                    let label = format!("{}  [{}]", row.title,
                        if row.name.is_empty() { "Unnamed" } else { &row.name });
                    text::draw_centered(&mut pixels, WIDTH, y + 8,
                        &text::fit(&label, 560), 1, TEXT);
                }
                text::draw_centered(&mut pixels, WIDTH, 441,
                    "Arrows/scroll choose | Letters/numbers/space/-/_ | Backspace erase | Tab back",
                    1, MUTED);
                window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
                continue;
            }
        }
        if !library_mode && !show_tactics && !show_create &&
            window.is_key_pressed(Key::F, KeyRepeat::No) {
            ranking_metric = None;
            career_view = if career_view == Some(false) && !show_shop && !show_transfer && !show_create {
                None
            } else { Some(false) };
            show_shop = false;
            show_transfer = false;
            show_create = false;
            show_tactics = false;
            show_delete = false;
        }
        if !library_mode && window.is_key_pressed(Key::S, KeyRepeat::No) {
            ranking_metric = None;
            career_view = if career_view == Some(true) && !show_shop && !show_transfer && !show_create {
                None
            } else { Some(true) };
            show_shop = false;
            show_transfer = false;
            show_create = false;
            show_tactics = false;
            show_delete = false;
        }
        if !library_mode && shipyard_available && window.is_key_pressed(Key::B, KeyRepeat::No) {
            show_shop = !show_shop;
            if show_shop && !shipyard_intro_seen {
                mark_shipyard_intro_seen();
                shipyard_intro_seen = true;
            } else if !show_shop {
                show_shipyard_intro = false;
            }
            show_transfer = false;
            show_create = false;
            show_tactics = false;
            show_delete = false;
            career_view = None;
        }
        if !library_mode && window.is_key_pressed(Key::T, KeyRepeat::No) {
            show_transfer = !show_transfer;
            show_shop = false;
            show_create = false;
            show_tactics = false;
            show_delete = false;
            career_view = None;
        }
        if !library_mode && window.is_key_pressed(Key::N, KeyRepeat::No) {
            show_create = !show_create;
            show_shop = false;
            show_transfer = false;
            show_tactics = false;
            show_delete = false;
            career_view = None;
        }
        if !library_mode && window.is_key_pressed(Key::P, KeyRepeat::No) {
            show_tactics = !show_tactics;
            show_shop = false;
            show_transfer = false;
            show_create = false;
            show_delete = false;
            tactic_edit_index = None;
            career_view = None;
        }
        if !library_mode && !show_create && window.is_key_pressed(Key::D, KeyRepeat::No) {
            show_delete = !show_delete;
            show_shop = false;
            show_transfer = false;
            show_create = false;
            show_tactics = false;
            career_view = None;
        }
        // Do not let a hidden ranking tab capture Left/Right input in
        // fleet tactics, shops or ordinary battle selection.
        if career_view.is_none() { ranking_metric = None; }
        if career_view.is_some() &&
            window.is_key_pressed(Key::K, KeyRepeat::No)
        {
            ranking_metric = if ranking_metric.is_some() {
                None
            } else { Some(0) };
            fleet_selected = 0;
            fleet_first = 0;
        }
        if let Some(metric) = ranking_metric {
            let category_count = if career_view == Some(true) {
                SQUAD_RANK_CATEGORIES.len()
            } else { FLEET_RANK_CATEGORIES.len() };
            let next = if window.is_key_pressed(Key::Right, KeyRepeat::No) {
                Some((metric + 1) % category_count)
            } else if window.is_key_pressed(Key::Left, KeyRepeat::No) {
                Some((metric + category_count - 1) % category_count)
            } else { None };
            if let Some(metric) = next {
                ranking_metric = Some(metric);
                fleet_selected = 0;
                fleet_first = 0;
            }
        }
        if !show_shop {
            // Switching launcher panels suspends this unsent order. Keep the
            // cart and its selection so browsing another panel cannot erase
            // a draft before the player returns to checkout.
            shop_error = None;
        }
        if show_shop || show_transfer || show_create || show_tactics || show_delete {
            let pressed = window.get_mouse_down(MouseButton::Left);
            let pointer = super::virtual_window_mouse(&window, WIDTH, HEIGHT);
            let click = if pressed && !mouse_down { pointer } else { None };
            mouse_down = pressed;
            if show_shop {
                if SHIPYARD_BACK.hit(click) {
                    show_shop = false;
                    show_shipyard_intro = false;
                    window.update();
                    continue;
                }
                if window.is_key_pressed(Key::Left, KeyRepeat::No) || SHIPYARD_LESS.hit(click) {
                    shop_quantity = match shop_quantity {
                        1 => 10, 2 => 1, 5 => 2, _ => 5,
                    };
                } else if window.is_key_pressed(Key::Right, KeyRepeat::No) || SHIPYARD_MORE.hit(click) {
                    shop_quantity = match shop_quantity {
                        1 => 2, 2 => 5, 5 => 10, _ => 1,
                    };
                }
            }
            let count = if show_transfer { transfer_rows.len() }
                else if show_create { create_rows.len() }
                else if show_delete { delete_rows.len() }
                else if show_tactics { tactics_rows.len() }
                else { shop_rows.len() };
            let choose = |index: usize, edit_index: Option<usize>,
                          strategy: u8, chase: Option<bool>, cease_fire: bool,
                          match_speed: bool, color_setting: NativeSquadColorSetting,
                          formation: NativeSavedSquadFormation,
                          placements: &[NativeSavedShipPlacement]| {
                if show_transfer {
                    transfer_rows.get(index).map(|row| match (&row.batch, row.authored_from) {
                        (Some((side, from, ids)), _) =>
                            NativeBattleMenuAction::MoveSquadShips {
                                side: *side,
                                fleet_ship_ids: ids.clone(),
                                from_saved_squad_id: *from,
                                to_saved_squad_id: row.to_saved_squad_id,
                            },
                        (None, Some((side, from_saved_squad_id))) => NativeBattleMenuAction::Reassign {
                            side,
                            fleet_ship_id: row.fleet_ship_id,
                            from_saved_squad_id,
                            to_saved_squad_id: row.to_saved_squad_id,
                        },
                        (None, None) => NativeBattleMenuAction::Transfer {
                            fleet_ship_id: row.fleet_ship_id,
                            to_saved_squad_id: row.to_saved_squad_id,
                        },
                    })
                } else if show_create {
                    create_rows.get(index).map(|row| NativeBattleMenuAction::CreateSquad {
                        side: row.side,
                        template_saved_squad_id: row.template_saved_squad_id,
                    })
                } else if show_delete {
                    delete_rows.get(index).map(|row| NativeBattleMenuAction::DeleteSquad {
                        side: row.side, saved_squad_id: row.saved_squad_id,
                    })
                } else if show_tactics {
                    tactics_rows.get(index).map(|row| NativeBattleMenuAction::Tactics {
                        side: row.side,
                        saved_squad_id: row.saved_squad_id,
                        shooting_strategy_id: if edit_index == Some(index) {
                            strategy
                        } else { row.shooting_strategy_id },
                        should_chase: if edit_index == Some(index) {
                            chase
                        } else { row.should_chase },
                        cease_fire: if edit_index == Some(index) {
                            cease_fire
                        } else { row.cease_fire },
                        match_speed: if edit_index == Some(index) {
                            match_speed
                        } else { row.match_speed },
                        color_setting: if edit_index == Some(index) {
                            color_setting
                        } else { row.color_setting },
                        formation: if edit_index == Some(index) {
                            formation
                        } else { row.formation },
                        placements: if edit_index == Some(index) {
                            placements.to_vec()
                        } else { row.placements.clone() },
                    })
                } else {
                    None
                }
            };
            let shift = window.is_key_down(Key::LeftShift) || window.is_key_down(Key::RightShift);
            let scroll_description_up = show_shop && shift &&
                window.is_key_pressed(Key::PageUp, KeyRepeat::No);
            let scroll_description_down = show_shop && shift &&
                window.is_key_pressed(Key::PageDown, KeyRepeat::No);
            if scroll_description_up {
                shop_description_scroll = shop_description_scroll.saturating_sub(4);
            } else if scroll_description_down {
                shop_description_scroll = shop_description_scroll.saturating_add(4);
            } else if !show_tactics || !placing_ship {
                navigate_rows(&window, &mut shop_selected, &mut shop_first, count);
            }
            if show_tactics {
                if let Some(row) = tactics_rows.get(shop_selected) {
                    if tactic_edit_index != Some(shop_selected) {
                        tactics_error = None;
                        tactic_edit_index = Some(shop_selected);
                        tactic_strategy = row.shooting_strategy_id;
                        tactic_chase = row.should_chase;
                        tactic_cease_fire = row.cease_fire;
                        tactic_match_speed = row.match_speed;
                        tactic_color = row.color_setting;
                        tactic_formation = row.formation;
                        tactic_placements = row.placements.clone();
                        tactic_ship_index = 0;
                        placing_ship = false;
                    }
                    let previews = formation_previews.entry(row.side)
                        .or_insert_with(|| load_formations(row.side));
                    let edit_formation = window.is_key_pressed(Key::G, KeyRepeat::No) ||
                        click.is_some_and(over_tactics_preview);
                    if let Some(preview) = previews.get(&row.saved_squad_id).filter(|_| edit_formation) {
                        if edit_campaign_formation(&mut window, &mut pixels, &row.title,
                            preview, tactic_formation, &mut tactic_placements)?
                        {
                            mouse_down = window.get_mouse_down(MouseButton::Left);
                            window.update();
                            continue;
                        }
                    }
                    if window.is_key_pressed(Key::J, KeyRepeat::No) &&
                        !row.fleet_ships.is_empty() {
                        placing_ship = !placing_ship;
                    }
                    if placing_ship && !row.fleet_ships.is_empty() {
                        tactic_ship_index = tactic_ship_index.min(row.fleet_ships.len() - 1);
                        if window.is_key_pressed(Key::PageUp, KeyRepeat::No) {
                            tactic_ship_index = (tactic_ship_index + row.fleet_ships.len() - 1)
                                % row.fleet_ships.len();
                        } else if window.is_key_pressed(Key::PageDown, KeyRepeat::No) {
                            tactic_ship_index = (tactic_ship_index + 1) % row.fleet_ships.len();
                        }
                        let id = row.fleet_ships[tactic_ship_index];
                        if window.is_key_pressed(Key::Delete, KeyRepeat::No) {
                            tactic_placements.retain(|place| place.fleet_ship_id != id);
                        }
                        let fine = window.is_key_down(Key::LeftShift) ||
                            window.is_key_down(Key::RightShift);
                        let step = if fine { 0.25_f32 } else { 8.0_f32 };
                        let dx = if window.is_key_pressed(Key::Left, KeyRepeat::Yes) { -step }
                            else if window.is_key_pressed(Key::Right, KeyRepeat::Yes) { step }
                            else { 0.0 };
                        let dy = if window.is_key_pressed(Key::Up, KeyRepeat::Yes) { step }
                            else if window.is_key_pressed(Key::Down, KeyRepeat::Yes) { -step }
                            else { 0.0 };
                        if dx != 0.0 || dy != 0.0 {
                            let place = if let Some(index) = tactic_placements.iter()
                                .position(|place| place.fleet_ship_id == id) {
                                &mut tactic_placements[index]
                            } else {
                                tactic_placements.push(NativeSavedShipPlacement {
                                    fleet_ship_id: id, offset: [0.0, 0.0], absolute_slot: false,
                                });
                                tactic_placements.last_mut().expect("position appended")
                            };
                            place.offset[0] = (place.offset[0] + dx)
                                .clamp(-4096.0, 4096.0);
                            place.offset[1] = (place.offset[1] + dy)
                                .clamp(-4096.0, 4096.0);
                        }
                    }
                    let shift = window.is_key_down(Key::LeftShift) ||
                        window.is_key_down(Key::RightShift);
                    if placing_ship {
                        // Arrows edit this FleetShip, never the whole squad.
                    } else if shift {
                        // Original formation editing moves the full squad;
                        // this changes no live battle or persistent account
                        // until the existing Tactics transaction is saved.
                        let step = 16;
                        let dx = if window.is_key_pressed(Key::Left, KeyRepeat::Yes) {
                            -step
                        } else if window.is_key_pressed(Key::Right, KeyRepeat::Yes) {
                            step
                        } else { 0 };
                        let dy = if window.is_key_pressed(Key::Up, KeyRepeat::Yes) {
                            step
                        } else if window.is_key_pressed(Key::Down, KeyRepeat::Yes) {
                            -step
                        } else { 0 };
                        if dx != 0 || dy != 0 {
                            tactic_formation = tactic_formation.move_deployment(dx, dy);
                        }
                    } else {
                        if window.is_key_pressed(Key::Left, KeyRepeat::Yes) {
                            tactic_strategy = if tactic_strategy == 1 { 40 }
                                else { tactic_strategy - 1 };
                        }
                        if window.is_key_pressed(Key::Right, KeyRepeat::Yes) {
                            tactic_strategy = if tactic_strategy == 40 { 1 }
                                else { tactic_strategy + 1 };
                        }
                    }
                    if !placing_ship && window.is_key_pressed(Key::C, KeyRepeat::No) {
                        tactic_chase = match tactic_chase {
                            None => Some(true),
                            Some(true) => Some(false),
                            Some(false) => None,
                        };
                    }
                    if !placing_ship && window.is_key_pressed(Key::V, KeyRepeat::No) {
                        tactic_cease_fire = !tactic_cease_fire;
                    }
                    if !placing_ship && window.is_key_pressed(Key::M, KeyRepeat::No) {
                        tactic_match_speed = !tactic_match_speed;
                    }
                    if !placing_ship && window.is_key_pressed(Key::R, KeyRepeat::No) {
                        tactic_color = cycle_squad_color(tactic_color);
                    }
                    if !placing_ship && window.is_key_pressed(Key::H, KeyRepeat::No) {
                        hex_color_input = Some(match tactic_color {
                            NativeSquadColorSetting::Custom(rgb) =>
                                format!("{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
                            _ => String::new(),
                        });
                    }
                    if !placing_ship && window.is_key_pressed(Key::F, KeyRepeat::No) {
                        tactic_formation = tactic_formation.cycle_kind();
                    }
                    if !placing_ship && window.is_key_pressed(Key::O, KeyRepeat::No) {
                        tactic_formation = tactic_formation.rotate_clockwise();
                    }
                    if !placing_ship && window.is_key_pressed(Key::X, KeyRepeat::No) {
                        tactic_formation = tactic_formation.mirror();
                    }
                    if !placing_ship && window.is_key_pressed(Key::W, KeyRepeat::No) {
                        tactic_formation.max_width = if tactic_formation.max_width >= 16 {
                            1
                        } else { tactic_formation.max_width + 1 };
                    }
                }
            }
            if show_shop {
                if window.is_key_pressed(Key::Backspace, KeyRepeat::No) {
                    shop_cart.pop();
                    shop_error = None;
                }
                if window.is_key_pressed(Key::Space, KeyRepeat::No) || SHIPYARD_ADD.hit(click) ||
                    (shop_cart.is_empty() && window.is_key_pressed(Key::Enter, KeyRepeat::No))
                {
                    let (ships, spent) = shipyard_cart_total(&shop_cart, shop_rows);
                    if let Some(row) = shop_rows.get(shop_selected).filter(|row|
                        spent.is_some_and(|spent| row.cart_error(shop_quantity, banked_tsv,
                            shop_cart.first().map(|line| line.side), ships, spent).is_none()))
                    {
                        if let Some(line) = shop_cart.iter_mut().find(|line|
                            line.side == row.side && line.ship_type == row.ship_type &&
                                line.destination == row.saved_squad_id)
                        {
                            // Keep repeated additions readable and editable
                            // as one requisition line in the checkout review.
                            line.quantity = line.quantity.checked_add(shop_quantity)
                                .expect("Shipyard cart limit was checked before adding a line");
                        } else {
                            shop_cart.push(ShipyardCartLine {
                                side: row.side, ship_type: row.ship_type,
                                destination: row.saved_squad_id,
                                quantity: shop_quantity, catalog_row: Some(shop_selected),
                            });
                        }
                        shop_error = None;
                    }
                }
            }
            if show_create && window.is_key_pressed(Key::F, KeyRepeat::No) &&
                create_rows.get(shop_selected).is_some_and(|row|
                    row.squad_capacity > 0 && !row.reserve_ships.is_empty())
            {
                reserve_draft = Some(ReserveSquadDraft {
                    template: shop_selected, selected: 0, first: 0, ships: Vec::new(),
                });
                mouse_down = window.get_mouse_down(MouseButton::Left);
                window.update();
                continue;
            }
            if show_create && window.is_key_pressed(Key::D, KeyRepeat::No) {
                if let Some(row) = create_rows.get(shop_selected) {
                    return Ok(Some(NativeBattleMenuAction::DuplicateSquad {
                        side: row.side,
                        template_saved_squad_id: row.template_saved_squad_id,
                    }));
                }
            }
            let enter = window.is_key_pressed(Key::Enter, KeyRepeat::No);
            if show_shop && !shop_cart.is_empty() &&
                (enter || window.is_key_pressed(Key::Tab, KeyRepeat::No) || SHIPYARD_REVIEW.hit(click))
            {
                shop_review = true;
                purchase_pressed = false;
                window.update();
                continue;
            }
            if enter {
                if let Some(action) = choose(shop_selected, tactic_edit_index,
                        tactic_strategy, tactic_chase, tactic_cease_fire,
                        tactic_match_speed, tactic_color, tactic_formation,
                        &tactic_placements) {
                    return Ok(Some(action));
                }
            }
            if let Some((x, y)) = click {
                let y = y as usize;
                if (100.0..700.0).contains(&x) &&
                    (LIST_TOP..LIST_TOP + PAGE_SIZE * ROW_HEIGHT).contains(&y)
                {
                    let index = shop_first + (y - LIST_TOP) / ROW_HEIGHT;
                    if index < count {
                        shop_selected = index;
                        if (y - LIST_TOP) % ROW_HEIGHT < ROW_HEIGHT - 4 {
                            if show_tactics || show_delete || show_shop || show_transfer {
                                // Fleet edits ask for Enter after selection.
                                if show_tactics && tactic_edit_index != Some(index) {
                                    tactic_edit_index = None;
                                }
                            } else if let Some(action) = choose(index, tactic_edit_index,
                                tactic_strategy, tactic_chase, tactic_cease_fire,
                                tactic_match_speed, tactic_color, tactic_formation,
                                &tactic_placements)
                            {
                                return Ok(Some(action));
                            }
                        }
                    }
                }
            }
            pixels.fill(0x080e19);
            text::draw_centered(&mut pixels, WIDTH, 24,
                if show_transfer { "Assign fleet" }
                else if show_create { "Create saved squad" }
                else if show_delete { "Delete saved squad" }
                else if show_tactics { "Saved squad tactics" }
                else { "Shipyard" }, 2, TEXT);
            if show_tactics {
                let position_label = if placing_ship {
                    tactics_rows.get(shop_selected).and_then(|row|
                        row.fleet_ships.get(tactic_ship_index)).map(|&id| {
                        match tactic_placements.iter().find(|p| p.fleet_ship_id == id) {
                            Some(p) => format!("FleetShip #{id} {} {},{}",
                                if p.absolute_slot { "slot" } else { "nudge" }, p.offset[0], p.offset[1]),
                            None => format!("FleetShip #{id} - unchanged slot"),
                        }
                    }).unwrap_or_else(|| "Select a deployed FleetShip".to_owned())
                } else { "Formation and saved ship tactics".to_owned() };
                text::draw_at(&mut pixels, WIDTH, 72, 72,
                    &position_label, 1, MUTED);
                if tactic_edit_index != Some(shop_selected) {
                    preview_slots.clear();
                    preview_state = None;
                } else if preview_state.as_ref().is_none_or(|(index, formation, placements)|
                    *index != shop_selected || *formation != tactic_formation ||
                        placements != &tactic_placements)
                {
                    preview_slots = tactics_rows.get(shop_selected).and_then(|row|
                        formation_previews.get(&row.side)?.get(&row.saved_squad_id)?
                            .slots(tactic_formation, &tactic_placements))
                        .unwrap_or_default();
                    preview_state = Some((shop_selected, tactic_formation, tactic_placements.clone()));
                }
                let available = !preview_slots.is_empty();
                let panel_color = if available && pointer.is_some_and(over_tactics_preview) {
                    0x38698c
                } else { 0x142235 };
                for y in TACTICS_PREVIEW_Y {
                    let start = y * WIDTH;
                    pixels[start + TACTICS_PREVIEW_X.start..start + TACTICS_PREVIEW_X.end]
                        .fill(panel_color);
                }
                text::draw_at(&mut pixels, WIDTH, 556, 53,
                    if available { "Edit formation (G)" }
                    else { "Preview unavailable" }, 1, if available { TEXT } else { MUTED });
                if !preview_slots.is_empty() {
                    let extent = preview_slots.iter().fold([1.0_f32; 2], |[x, y], slot|
                        [x.max(slot.offset[0].abs()), y.max(slot.offset[1].abs())]);
                    let scale = (100.0 / extent[0]).min(12.0 / extent[1]).min(2.0);
                    for slot in &preview_slots {
                        let x = (655.0 + slot.offset[0] * scale).round() as usize;
                        let y = (91.0 - slot.offset[1] * scale).round() as usize;
                        for line in y - 2..y + 3 {
                            pixels[line * WIDTH + x - 2..line * WIDTH + x + 3].fill(0x75dbab);
                        }
                    }
                }
            } else if !show_shop {
                text::draw_centered(&mut pixels, WIDTH, 78,
                    if show_transfer { "Move owned ships between saved squads (no TSV cost)" }
                    else if show_create {
                        if create_rows.get(shop_selected).is_some_and(|row|
                            row.squad_capacity > 0 && !row.reserve_ships.is_empty())
                        { "Enter creates empty   D duplicates   F selects reserve ships" }
                        else { "Enter creates empty   D duplicates" }
                    }
                    else { "Released ships can fill matching vacancies or return to reserve" }, 1, MUTED);
            }
            let (cart_ships, cart_tsv) = shipyard_cart_total(&shop_cart, shop_rows);
            if show_shop {
                let cart_total = cart_tsv.map_or_else(|| "price unavailable".to_owned(),
                    |cost| format!("{cost} TSV"));
                text::draw_centered(&mut pixels, WIDTH, 55,
                    if show_shipyard_intro {
                        "Build unlocked ships with mined TSV; choose a squad or reserve"
                    } else {
                        "Matching reserve ships fill available squad vacancies after an order"
                    }, 1, MUTED);
                text::draw_centered(&mut pixels, WIDTH, 74,
                    &format!("Balance {banked_tsv} TSV   |   Quantity x{shop_quantity}   |   Cart {cart_ships} ships, {cart_total}"),
                    1, TEXT);
                if !shop_rows.is_empty() {
                    for (x, heading) in [(100, "Ship class"), (196, "Squad"), (288, "TSV"), (340, "Status")] {
                        text::draw_at(&mut pixels, WIDTH, x, 101, heading, 1, MUTED);
                    }
                }
            }
            if count == 0 {
                text::draw_centered(&mut pixels, WIDTH, 218,
                    if show_transfer { "No transferable owned ships" }
                    else if show_create { "No native player squad templates" }
                    else if show_delete { "No deletable created SavedSquads" }
                    else if show_tactics { "No editable authored player squads" }
                    else { "No ships for sale" }, 1, MUTED);
            }
            for index in shop_first..(shop_first + PAGE_SIZE).min(count) {
                let top = LIST_TOP + (index - shop_first) * ROW_HEIGHT;
                let background = if shop_selected == index { 0x294a66 }
                    else { 0x142235 };
                for y in top..top + ROW_HEIGHT - 4 {
                    let (left, right) = if show_shop { (55, 425) } else { (100, 700) };
                    pixels[y * WIDTH + left..y * WIDTH + right].fill(background);
                }
                if show_shop {
                    let row = &shop_rows[index];
                    draw_formation_hull(
                        &mut pixels, WIDTH, HEIGHT, row.ship_type,
                        [62, top + 3, 94, top + ROW_HEIGHT - 3],
                    );
                    let status = match cart_tsv {
                        Some(cost) => row.cart_error(shop_quantity, banked_tsv,
                            shop_cart.first().map(|line| line.side), cart_ships, cost),
                        None => Some("Review cart"),
                    };
                    let color = if status.is_none() { TEXT } else { MUTED };
                    let price = row.unit_price_tsv.to_string();
                    for (x, width, label) in [
                        (100, 92, row.class_name.as_str()), (196, 88, row.destination.as_str()),
                        (288, 45, price.as_str()), (340, 80, status.unwrap_or("Available")),
                    ] {
                        text::draw_at(&mut pixels, WIDTH, x, top + 8, text::fit(label, width), 1, color);
                    }
                    continue;
                }
                let label = if show_transfer {
                    transfer_rows[index].title.as_str()
                } else if show_create {
                    create_rows[index].title.as_str()
                } else if show_delete {
                    delete_rows[index].title.as_str()
                } else {
                    tactics_rows[index].title.as_str()
                };
                let tactical_label = if show_tactics {
                    let row = &tactics_rows[index];
                    let (strategy, chase, cease, match_speed, color_setting, formation) =
                        if tactic_edit_index == Some(index) {
                            (tactic_strategy, tactic_chase, tactic_cease_fire,
                                tactic_match_speed, tactic_color, tactic_formation)
                        } else {
                            (row.shooting_strategy_id, row.should_chase,
                                row.cease_fire, row.match_speed, row.color_setting, row.formation)
                        };
                    let name = bees_hivemind::protocol::SHOOTING_STRATEGIES[
                        usize::from(strategy - 1)
                    ];
                    let color = match color_setting {
                        NativeSquadColorSetting::Inherit => "source".to_owned(),
                        NativeSquadColorSetting::Clear => "none".to_owned(),
                        NativeSquadColorSetting::Custom(rgb) =>
                            format!("#{:02X}{:02X}{:02X}", rgb[0], rgb[1], rgb[2]),
                    };
                    format!("Form {}:{} {}deg{} @{},{} | {} | {} | Chase {} | Fire {} | Speed {} | RGB {}",
                        formation.label(), formation.max_width,
                        u16::from(formation.clockwise_quarters) * 90,
                        if formation.mirrored { " mirrored" } else { "" },
                        formation.translation[0], formation.translation[1],
                        row.title, name, match chase {
                            Some(true) => "on",
                            Some(false) => "off",
                            None => "mission default",
                        },
                        if cease { "hold" } else { "auto" },
                        if match_speed { "matched" } else { "normal" }, color)
                } else { String::new() };
                let title = text::fit(if show_tactics { &tactical_label } else { label }, 560);
                text::draw_centered(&mut pixels, WIDTH, top + 8, &title, 1, TEXT);
            }
            if show_shop {
                if let Some(row) = shop_rows.get(shop_selected) {
                    if let Some(ship) = native_codex().ships.get(usize::from(row.ship_type)) {
                        if shop_description_type != Some(row.ship_type) {
                            shop_description_type = Some(row.ship_type);
                            shop_description_scroll = 0;
                        }
                        let description = ship_details.get(usize::from(row.ship_type))
                            .map_or(&[][..], Vec::as_slice);
                        shop_description_scroll = shop_description_scroll.min(description.len().saturating_sub(6));
                        draw_shipyard_details(&mut pixels, ship,
                            description, shop_description_scroll);
                    }
                }
            }
            if let Some(error) = tactics_error.filter(|_| show_tactics) {
                let message = format!("Formation draft: {}", error.lines().next().unwrap_or(error));
                text::draw_centered(&mut pixels, WIDTH, 417, text::fit(&message, 714), 1, [254, 170, 150]);
            } else if count > PAGE_SIZE {
                let page = format!("{}-{} of {} choices", shop_first + 1,
                    (shop_first + PAGE_SIZE).min(count), count);
                text::draw_centered(&mut pixels, WIDTH, 417, &page, 1, MUTED);
            }
            if !show_shop {
                text::draw_centered(&mut pixels, WIDTH, 441,
                    if show_tactics {
                        if placing_ship {
                            "Ship: arrows move 8, Shift+arrows .25 | PgUp/PgDn ship | Del reset | J done"
                        } else {
                            "Arrows strategy | Shift+arrows move squad | G drag | J nudge | F form W width O turn X mirror"
                        }
                    } else if show_delete {
                        "Up/Down select   Enter delete   D close   Esc back"
                    } else if show_transfer {
                        "Up/Down select   Enter move   T close   Esc back"
                    } else {
                        "Enter select   B build   T transfer   N new   D delete   P tactics"
                    }, 1, MUTED);
            }
            if show_tactics {
                text::draw_centered(&mut pixels, WIDTH, 464,
                    "C cycle chase | V fire M speed | R color H RGB | Enter saves", 1, MUTED);
            } else if show_shop {
                text::draw_centered(&mut pixels, WIDTH, 432,
                    "Shift+PageUp/PageDown: scroll ship details", 1, MUTED);
                let can_add = shop_rows.get(shop_selected).is_some_and(|row|
                    cart_tsv.is_some_and(|spent| row.cart_error(shop_quantity, banked_tsv,
                        shop_cart.first().map(|line| line.side), cart_ships, spent).is_none()));
                SHIPYARD_BACK.draw(&mut pixels, pointer, true);
                SHIPYARD_LESS.draw(&mut pixels, pointer, !shop_rows.is_empty());
                SHIPYARD_MORE.draw(&mut pixels, pointer, !shop_rows.is_empty());
                SHIPYARD_ADD.draw(&mut pixels, pointer, can_add);
                SHIPYARD_REVIEW.draw(&mut pixels, pointer, !shop_cart.is_empty());
            }
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        if let Some(show_squads) = career_view {
            let career_rows = if show_squads {
                if let Some(metric) = ranking_metric {
                    squad_ranking_rows.map_or(squad_rows, |sets| &sets[metric][..])
                } else { squad_rows }
            } else if let Some(metric) = ranking_metric {
                ranking_rows.map_or(fleet_rows, |sets| &sets[metric][..])
            } else { fleet_rows };
            // Each screen has a different set of persisted identities.
            // Clamp when switching between long ship lists and short
            // squad lists, rather than rendering an apparently empty page.
            navigate_rows(&window, &mut fleet_selected, &mut fleet_first, career_rows.len());
            pixels.fill(0x080e19);
            let title = if show_squads {
                if let Some(metric) = ranking_metric {
                    format!("Squad rankings: {}", SQUAD_RANK_CATEGORIES[metric])
                } else { "Saved squads".to_owned() }
            } else if let Some(metric) = ranking_metric {
                format!("Fleet rankings: {}", FLEET_RANK_CATEGORIES[metric])
            } else { "Fleet career".to_owned() };
            text::draw_centered(&mut pixels, WIDTH, 24, &title, 2, TEXT);
            text::draw_centered(&mut pixels, WIDTH, 78,
                if ranking_metric.is_some() {
                    "Active career identities ranked separately within each faction"
                } else if show_squads {
                    "Completed campaign battles (saved squads only)"
                } else { "Completed campaign battles (saved FleetShips only)" }, 1, MUTED);
            if career_rows.is_empty() {
                text::draw_centered(&mut pixels, WIDTH, 218,
                    if show_squads { "No recorded saved squad careers yet" }
                        else { "No recorded FleetShip careers yet" }, 1, MUTED);
            }
            for (row, item) in career_rows.iter().skip(fleet_first).take(PAGE_SIZE).enumerate() {
                let top = LIST_TOP + row * ROW_HEIGHT;
                let color = if fleet_first + row == fleet_selected { 0x294a66 }
                    else { 0x142235 };
                for y in top..top + ROW_HEIGHT - 4 {
                    pixels[y * WIDTH + 100..y * WIDTH + 700].fill(color);
                }
                let label = text::fit(item, 560);
                text::draw_centered(&mut pixels, WIDTH, top + 8, &label, 1, TEXT);
            }
            if career_rows.len() > PAGE_SIZE {
                let page = format!("{}-{} of {} {}", fleet_first + 1,
                    (fleet_first + PAGE_SIZE).min(career_rows.len()), career_rows.len(),
                    if show_squads { "squads" } else { "ships" });
                text::draw_centered(&mut pixels, WIDTH, 417, &page, 1, MUTED);
            }
            text::draw_centered(&mut pixels, WIDTH, 441,
                if ranking_metric.is_some() {
                    "K career   Left/Right category   Up/Down browse   Esc back"
                } else if show_squads {
                    "K rankings   F fleet   Wheel / arrows / PageUp / PageDown browse"
                } else {
                    "K rankings   S squads   Wheel / arrows / PageUp / PageDown browse"
                }, 1, MUTED);
            mouse_down = window.get_mouse_down(MouseButton::Left);
            window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
            continue;
        }
        navigate_rows(&window, selected, &mut first, titles.len());
        if library_mode {
            if search_time.is_some_and(|time| time.elapsed().as_secs_f32() > 1.5) {
                search.clear();
                search_time = None;
            }
            let input = std::mem::take(&mut *search_input.borrow_mut());
            let backspace = window.is_key_pressed(Key::Backspace, KeyRepeat::Yes);
            if backspace || !input.is_empty() {
                if backspace { search.pop(); }
                for character in input.chars() {
                    if search.len() + character.len_utf8() <= 128 { search.push(character); }
                }
                search_time = Some(Instant::now());
                if !search.is_empty() {
                    let query = search.to_lowercase();
                    if let Some(index) = (*selected..rows.len()).chain(0..*selected)
                        .find(|&index| rows[index].title.to_lowercase().contains(&query))
                    {
                        *selected = index;
                        first = (index / PAGE_SIZE) * PAGE_SIZE;
                    }
                }
            }
        }
        let practice_available = practice_missions.get(*selected) == Some(&true);
        if practice_available && window.is_key_pressed(Key::F3, KeyRepeat::No) {
            return Ok(Some(NativeBattleMenuAction::Practice(*selected)));
        }
        if window.is_key_pressed(Key::Enter, KeyRepeat::No) && rows[*selected].unlocked {
            return Ok(Some(NativeBattleMenuAction::Play(*selected)));
        }
        let pressed = window.get_mouse_down(MouseButton::Left);
        let pointer = super::virtual_window_mouse(&window, WIDTH, HEIGHT);
        if pressed && !mouse_down {
            if !library_mode && shipyard_available && OPEN_SHIPYARD.hit(pointer) {
                show_shop = true;
                if !shipyard_intro_seen {
                    mark_shipyard_intro_seen();
                    shipyard_intro_seen = true;
                }
                mouse_down = pressed;
                window.update();
                continue;
            }
            if let Some((x, y)) = pointer {
                let y = y as usize;
                if practice_available && (220.0..580.0).contains(&x) && (68..94).contains(&y) {
                    return Ok(Some(NativeBattleMenuAction::Practice(*selected)));
                }
                if (100.0..700.0).contains(&x) && (LIST_TOP..LIST_TOP + PAGE_SIZE * ROW_HEIGHT).contains(&y) {
                    let row = (y - LIST_TOP) / ROW_HEIGHT;
                    if first + row < titles.len() && (y - LIST_TOP) % ROW_HEIGHT < ROW_HEIGHT - 4 {
                        *selected = first + row;
                        if rows[*selected].unlocked {
                            return Ok(Some(NativeBattleMenuAction::Play(*selected)));
                        }
                    }
                }
            }
        }
        mouse_down = pressed;

        pixels.fill(0x080e19);
        text::draw_centered(&mut pixels, WIDTH, 24,
            text::fit(library_title.unwrap_or("Battles"), (WIDTH - 60) / 2), 2, TEXT);
        if !library_mode && shipyard_available {
            if show_shipyard_intro {
                NEW_SHIPYARD.draw(&mut pixels, pointer, true);
            } else {
                OPEN_SHIPYARD.draw(&mut pixels, pointer, true);
            }
        }
        let search_label = (!search.is_empty()).then(|| format!("Search: {search}"));
        let subtitle = if let Some(label) = search_label.as_deref() {
            text::fit(label, WIDTH - 60)
        } else { match library_title {
            Some("Bees Native") => "Campaigns and quick battles",
            Some(_) => "",
            None if practice_available => "F3: practice with squads from the selected mission",
            None => "Choose a battle to play",
        }};
        text::draw_centered(&mut pixels, WIDTH, 78, subtitle, 1, MUTED);
        if let Some(career) = &career_stats {
            let known_mining = career.total_mined_tsv.map_or(
                "unknown".to_owned(), |value| value.to_string(),
            );
            text::draw_centered(&mut pixels, WIDTH, 96, &format!(
                "Score {:+} | Lost {} Returned {} Kills {} | Mined {} TSV{}",
                career.score, career.ships_lost, career.ships_returned,
                career.credited_kills, known_mining,
                if career.score_complete && career.match_history_complete &&
                    career.total_mined_tsv.is_some()
                {
                    ""
                } else { " (partial older history)" },
            ), 1, MUTED);
        }
        for (row, title) in titles.iter().skip(first).take(PAGE_SIZE).enumerate() {
            let top = LIST_TOP + row * ROW_HEIGHT;
            let color = if first + row == *selected { 0x294a66 } else { 0x142235 };
            for y in top..top + ROW_HEIGHT - 4 {
                pixels[y * WIDTH + 100..y * WIDTH + 700].fill(color);
            }
            let text_color = if rows[first + row].unlocked { TEXT } else { MUTED };
            text::draw_centered(&mut pixels, WIDTH, top + 8, title, 1, text_color);
        }
        if titles.len() > PAGE_SIZE {
            let page = format!("{}-{} of {} {}", first + 1,
                (first + PAGE_SIZE).min(titles.len()), titles.len(),
                match library_title {
                    Some("Bees Native") => "games", Some(_) => "items", None => "battles",
                });
            text::draw_centered(&mut pixels, WIDTH, 417, &page, 1, MUTED);
        }
        text::draw_centered(&mut pixels, WIDTH, 441,
            if library_mode { "Type to search   Enter open   Arrows / wheel browse   Esc exit" }
            else { "Enter play  T transfer  N new  D delete  P tactics  R name  F2 codex  F fleet  S squads" },
            1, MUTED);
        if launch_failed {
            text::draw_centered(&mut pixels, WIDTH, 468,
                if library_mode { "Game failed. See the console for details." }
                else { "Battle failed. See the console for details." }, 1, [247, 172, 131]);
        }
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(None)
}
