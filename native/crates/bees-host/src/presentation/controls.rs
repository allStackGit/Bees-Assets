//! Portable user-editable native gameplay hotkeys, shared by the local
//! playable client and the authenticated multiplayer window. Only UI keys
//! are rebound: the single authoritative player-input action vocabulary,
 //! physics, replay and RL all remain unchanged.
 
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use bees_sim::geometry::Vec2;
use minifb::{Key, KeyRepeat, MouseButton, ScaleMode, Window, WindowOptions};
use serde::{Deserialize, Serialize};
use super::NativeSoftwareRenderer;

pub(crate) fn battlefield_selection_dragged(start: Vec2, end: Vec2) -> bool {
    (end - start).length_squared() > 16.0
}

/// Capture the action at press time so a cancelled tool cannot become a move.
pub(crate) enum BattlefieldRightPress {
    Move(WorldMoveDrag),
    GuardTarget,
}

impl BattlefieldRightPress {
    pub(crate) fn move_from(now: Instant, origin: Vec2) -> Self {
        Self::Move(WorldMoveDrag::new(now, origin))
    }

    pub(crate) fn should_move(&mut self, now: Instant, destination: Vec2) -> bool {
        match self {
            Self::Move(drag) => drag.should_move(now, destination),
            Self::GuardTarget => false,
        }
    }
}

/// Battlefield right-drag orders use the source world-distance and cadence.
pub(crate) struct WorldMoveDrag {
    next_move_at: Instant,
    last_destination: Vec2,
}

impl WorldMoveDrag {
    const INTERVAL: Duration = Duration::from_millis(250);

    pub(crate) fn new(now: Instant, origin: Vec2) -> Self {
        Self { next_move_at: now + Self::INTERVAL, last_destination: origin }
    }

    pub(crate) fn should_move(&mut self, now: Instant, destination: Vec2) -> bool {
        if now < self.next_move_at || (destination - self.last_destination).length_squared() <= 25.0 {
            return false;
        }
        self.last_destination = destination;
        self.next_move_at = now + Self::INTERVAL;
        true
    }
}

const DEFAULTS: &[(&str, Key)] = &[
    ("Attack on Sight", Key::A),
    // Preserve the source UserSettingsData defaults for the core tools.
    ("Show Ranges", Key::R),
    ("Hold", Key::C),
    ("Detonate", Key::D),
    ("Chase", Key::E),
    ("Fit Camera", Key::Z),
    ("Guard", Key::G),
    ("Heal", Key::H),
    ("Mini Map", Key::M),
    ("Manual Fire", Key::F),
    ("Beacon", Key::K),
    ("Mine", Key::L),
    ("Lock On", Key::O),
    ("Patrol", Key::P),
    ("Charge", Key::Q),
    ("Retreat", Key::N),
    ("Shooting Priority", Key::S),
    ("Point Fire", Key::T),
    ("Free Speed", Key::U),
    ("Cease Fire", Key::V),
    ("Stop Fire", Key::X),
    ("Match Speed", Key::Y),
    // Source combined tool: holding one key enables the existing range
    // overlay and the same manual-fire gesture, never a new weapon command.
    ("Show Ranges + Manual Fire", Key::W),
];
// Unity UserSettingsData.DefaultHotKeys supplies the 16 source shooting
// priorities directly. Their IDs are the FIRST 16 entries of the existing
// BeesServer SHOOTING_STRATEGIES registry; Type A-X stay in the full picker.
const SHIFTED: &[(&str, Key)] = &[
    ("Shooting: First Seen", Key::A),
    ("Shooting: Random", Key::S),
    ("Shooting: Revenge", Key::D),
    ("Shooting: Most Dangerous", Key::F),
    ("Shooting: Most Health", Key::G),
    ("Shooting: Least Health", Key::H),
    ("Shooting: Most Powerful", Key::J),
    ("Shooting: Least Powerful", Key::K),
    ("Shooting: Closest", Key::Z),
    ("Shooting: Furthest", Key::X),
    ("Shooting: Most Range", Key::C),
    ("Shooting: Least Range", Key::V),
    ("Shooting: Fastest", Key::B),
    ("Shooting: Slowest", Key::N),
    ("Shooting: Most Valuable", Key::M),
    ("Shooting: Least Valuable", Key::Comma),
];

// Unity UserSettingsData's source tactical actions are independent from
// both unmodified native controls and the sixteen direct shooting keys.
// Keep one shared config and one unique Shift-key assignment namespace.
const TACTICAL_SHIFTED: &[(&str,Key)] = &[
    ("Tactic: Match Speed", Key::Q),
    ("Tactic: Attack on Sight", Key::W),
    ("Tactic: Cease Fire", Key::E),
    ("Tactic: Patrol", Key::R),
    ("Tactic: Guard", Key::T),
    ("Tactic: Chase", Key::Y),
    ("Tactic: Hold", Key::U),
    ("Tactic: Detonate", Key::I),
    ("Tactic: Charge", Key::O),
    ("Tactic: Beacon", Key::P),
];

// Unity defaults direct shortcuts for the first sixteen strategies. Keep
// the remaining ship-type priorities editable through source-compatible
// chords without inventing colliding native Shift-key defaults.
const EXTRA_SHOOTING_ACTIONS: &[&str] = &[
    "Shooting: Type A", "Shooting: Type B", "Shooting: Type C", "Shooting: Type D",
    "Shooting: Type E", "Shooting: Type F", "Shooting: Type G", "Shooting: Type H",
    "Shooting: Type I", "Shooting: Type J", "Shooting: Type K", "Shooting: Type L",
    "Shooting: Type M", "Shooting: Type N", "Shooting: Type O", "Shooting: Type P",
    "Shooting: Type Q", "Shooting: Type R", "Shooting: Type S", "Shooting: Type T",
    "Shooting: Type U", "Shooting: Type V", "Shooting: Type W", "Shooting: Type X",
];

const LETTERS: &[Key] = &[
    Key::A, Key::B, Key::C, Key::D, Key::E, Key::F, Key::G,
    Key::H, Key::I, Key::J, Key::K, Key::L, Key::M, Key::N,
    Key::O, Key::P, Key::Q, Key::R, Key::S, Key::T, Key::U,
    Key::V, Key::W, Key::X, Key::Y, Key::Z,
];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredBindings {
    schema_version: u32,
    bindings: BTreeMap<String,String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unity_hotkeys: BTreeMap<String, Vec<u16>>,
}

const NUMBER_KEYS: [Key; 10] = [Key::Key0, Key::Key1, Key::Key2, Key::Key3, Key::Key4,
    Key::Key5, Key::Key6, Key::Key7, Key::Key8, Key::Key9];
const NUMPAD_KEYS: [Key; 10] = [Key::NumPad0, Key::NumPad1, Key::NumPad2, Key::NumPad3,
    Key::NumPad4, Key::NumPad5, Key::NumPad6, Key::NumPad7, Key::NumPad8, Key::NumPad9];
const CAMERA_ACTIONS: [&str; 4] = [
    "Move Camera Right", "Move Camera Left", "Move Camera Up", "Move Camera Down",
];
const STORED_BINDINGS_SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Default)]
struct UnityHotkeys {
    codes: BTreeMap<String, Vec<u16>>,
    chords: BTreeMap<String, UnityChord>,
    unsupported: HashSet<String>,
    down_inputs: Vec<UnityInput>,
    claimed: bool,
    window_was_inactive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnityInput {
    Key(Key),
    EitherShift,
    Mouse(MouseButton),
}

impl UnityInput {
    fn source_code(self) -> u16 {
        match self {
            Self::Key(_) => (0..=319).find(|&code| unity_key(code) == Some(self))
                .expect("supported Unity key must have a source key code"),
            Self::EitherShift => 304,
            Self::Mouse(MouseButton::Left) => 323,
            Self::Mouse(MouseButton::Right) => 324,
            Self::Mouse(MouseButton::Middle) => 325,
            Self::Mouse(MouseButton::Back) => 326,
            Self::Mouse(MouseButton::Forward) => 327,
        }
    }
}

fn unity_inputs_down(window: &Window) -> Vec<UnityInput> {
    let mut down = window.get_keys().into_iter()
        .map(UnityInput::Key).collect::<Vec<_>>();
    down.extend([MouseButton::Left, MouseButton::Right, MouseButton::Middle,
        MouseButton::Back, MouseButton::Forward]
        .into_iter().filter(|&button| window.get_mouse_down(button))
        .map(UnityInput::Mouse));
    down
}

fn unity_input_is_down(input: UnityInput, down: &[UnityInput]) -> bool {
    match input {
        UnityInput::EitherShift => down.contains(&UnityInput::Key(Key::LeftShift)) ||
            down.contains(&UnityInput::Key(Key::RightShift)),
        _ => down.contains(&input),
    }
}

#[derive(Clone, Default)]
struct UnityChord {
    keys: Vec<UnityInput>,
    event_keys: Vec<Key>,
    latched: bool,
    blocked_until_release: bool,
    pressed: bool,
    held_exactly: bool,
}

fn unity_key(code: u16) -> Option<UnityInput> {
    const FUNCTION: [Key; 15] = [Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6,
        Key::F7, Key::F8, Key::F9, Key::F10, Key::F11, Key::F12, Key::F13, Key::F14,
        Key::F15];
    Some(match code {
        97..=122 => UnityInput::Key(LETTERS[usize::from(code - 97)]),
        48..=57 => UnityInput::Key(NUMBER_KEYS[usize::from(code - 48)]),
        256..=265 => UnityInput::Key(NUMPAD_KEYS[usize::from(code - 256)]),
        282..=296 => UnityInput::Key(FUNCTION[usize::from(code - 282)]),
        8 => UnityInput::Key(Key::Backspace), 9 => UnityInput::Key(Key::Tab),
        // Unity's Clear key is the center key on the numeric keypad.
        // minifb exposes that physical key as NumPad5.
        12 => UnityInput::Key(Key::NumPad5),
        13 => UnityInput::Key(Key::Enter), 27 => UnityInput::Key(Key::Escape),
        19 => UnityInput::Key(Key::Pause),
        32 => UnityInput::Key(Key::Space), 39 => UnityInput::Key(Key::Apostrophe),
        44 => UnityInput::Key(Key::Comma), 45 => UnityInput::Key(Key::Minus),
        46 => UnityInput::Key(Key::Period), 47 => UnityInput::Key(Key::Slash),
        59 => UnityInput::Key(Key::Semicolon), 61 => UnityInput::Key(Key::Equal),
        91 => UnityInput::Key(Key::LeftBracket), 92 => UnityInput::Key(Key::Backslash),
        93 => UnityInput::Key(Key::RightBracket), 96 => UnityInput::Key(Key::Backquote),
        127 => UnityInput::Key(Key::Delete),
        // minifb has no separate keypad-equals event; its Equals key is the
        // closest backend event and keeps the imported binding usable.
        272 => UnityInput::Key(Key::Equal),
        266 => UnityInput::Key(Key::NumPadDot), 267 => UnityInput::Key(Key::NumPadSlash),
        268 => UnityInput::Key(Key::NumPadAsterisk), 269 => UnityInput::Key(Key::NumPadMinus),
        270 => UnityInput::Key(Key::NumPadPlus), 271 => UnityInput::Key(Key::NumPadEnter),
        273 => UnityInput::Key(Key::Up), 274 => UnityInput::Key(Key::Down),
        275 => UnityInput::Key(Key::Right), 276 => UnityInput::Key(Key::Left),
        277 => UnityInput::Key(Key::Insert), 278 => UnityInput::Key(Key::Home),
        279 => UnityInput::Key(Key::End), 280 => UnityInput::Key(Key::PageUp),
        281 => UnityInput::Key(Key::PageDown),
        300 => UnityInput::Key(Key::NumLock), 301 => UnityInput::Key(Key::CapsLock),
        302 => UnityInput::Key(Key::ScrollLock),
        303 => UnityInput::Key(Key::RightShift), 304 => UnityInput::Key(Key::LeftShift),
        305 => UnityInput::Key(Key::RightCtrl), 306 => UnityInput::Key(Key::LeftCtrl),
        307 => UnityInput::Key(Key::RightAlt), 308 => UnityInput::Key(Key::LeftAlt),
        // Legacy Unity exposes AltGr separately; minifb reports the same
        // physical modifier as RightAlt on supported desktop backends.
        315 => UnityInput::Key(Key::RightAlt),
        // Unity: RightCommand=309, LeftCommand=310, LeftApple=311,
        // RightApple=312, LeftWindows=313, RightWindows=314. The native
        // client exposes these as Super modifiers; preserve their side.
        310 | 311 | 313 => UnityInput::Key(Key::LeftSuper),
        309 | 312 | 314 => UnityInput::Key(Key::RightSuper),
        319 => UnityInput::Key(Key::Menu),
        323 => UnityInput::Mouse(MouseButton::Left),
        324 => UnityInput::Mouse(MouseButton::Right),
        325 => UnityInput::Mouse(MouseButton::Middle),
        326 => UnityInput::Mouse(MouseButton::Back),
        327 => UnityInput::Mouse(MouseButton::Forward),
        _ => return None,
    })
}

/// Unity also serializes many shifted punctuation characters as distinct
/// KeyCodes. minifb reports the underlying key plus the physical Shift key,
/// so expand those source codes into the equivalent native chord.
fn unity_shifted_symbol(code: u16, shift: Option<Key>) -> Option<[UnityInput; 2]> {
    let key = match code {
        33 => Key::Key1,            // Exclaim
        34 => Key::Apostrophe,      // DoubleQuote
        35 => Key::Key3,            // Hash
        36 => Key::Key4,            // Dollar
        37 => Key::Key5,            // Percent
        38 => Key::Key7,            // Ampersand
        40 => Key::Key9,            // LeftParen
        41 => Key::Key0,            // RightParen
        42 => Key::Key8,            // Asterisk
        43 => Key::Equal,           // Plus
        58 => Key::Semicolon,       // Colon
        60 => Key::Comma,           // Less
        62 => Key::Period,          // Greater
        63 => Key::Slash,           // Question
        64 => Key::Key2,            // At
        94 => Key::Key6,            // Caret
        95 => Key::Minus,           // Underscore
        123 => Key::LeftBracket,    // LeftCurlyBracket
        124 => Key::Backslash,      // Pipe
        125 => Key::RightBracket,   // RightCurlyBracket
        126 => Key::Backquote,      // Tilde
        _ => return None,
    };
    Some([shift.map_or(UnityInput::EitherShift, UnityInput::Key), UnityInput::Key(key)])
}

fn unity_action(name: &str) -> &str {
    match name {
        "Beacon" | "Tactic: Beacon" => "Drop Beacon",
        "Mini Map" => "Toggle Mini Map",
        _ => name.strip_prefix("Tactic: ").or_else(|| name.strip_prefix("Shooting: "))
            .unwrap_or(name),
    }
}

fn squad_action(number: u8) -> &'static str {
    const NAMES: [&str; 10] = ["Select Squad #0", "Select Squad #1", "Select Squad #2",
        "Select Squad #3", "Select Squad #4", "Select Squad #5", "Select Squad #6",
        "Select Squad #7", "Select Squad #8", "Select Squad #9"];
    NAMES[usize::from(number)]
}

impl UnityHotkeys {
    fn parse(codes: BTreeMap<String, Vec<u16>>) -> io::Result<Self> {
        let mut chords = BTreeMap::new();
        let mut unsupported = HashSet::new();
        for (action, values) in &codes {
            if values.len() > 8 {
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    format!("Unity hotkey is too large for {action}")));
            }
            let keys = Self::decode(values).unwrap_or_else(|| {
                // Preserve source codes without letting an unrepresentable
                // binding fall through to a native default. The settings
                // panel exposes it as unsupported and the user can rebind it.
                unsupported.insert(action.clone());
                Vec::new()
            });
            chords.insert(action.clone(), UnityChord { keys, ..UnityChord::default() });
        }
        Ok(Self { codes, chords, unsupported, ..Self::default() })
    }

    fn decode(codes: &[u16]) -> Option<Vec<UnityInput>> {
        if codes.len() > 8 { return None; }
        // Unity serializes an intentionally unbound action as KeyCode.None.
        // Keep it distinct from an unsupported key so importing controls
        // cannot silently re-enable a default action the player disabled.
        if codes.contains(&0) { return Some(Vec::new()); }
        let shift = codes.iter().find_map(|&code| match code {
            303 => Some(Key::RightShift),
            304 => Some(Key::LeftShift),
            _ => None,
        });
        let has_shifted_symbol = codes.iter()
            .any(|&code| unity_shifted_symbol(code, shift).is_some());
        let mut keys = Vec::new();
        for &code in codes {
            let expanded = if let Some(chord) = unity_shifted_symbol(code, shift) {
                chord.to_vec()
            } else {
                vec![unity_key(code)?]
            };
            for key in expanded {
                if keys.contains(&key) {
                    // A shifted-symbol KeyCode may be serialized alongside
                    // the physical Shift KeyCode that produced it.
                    if has_shifted_symbol && shift.is_some_and(|shift|
                        key == UnityInput::Key(shift)) { continue; }
                    return None;
                }
                keys.push(key);
                if keys.len() > 8 { return None; }
            }
        }
        Some(keys)
    }

    fn defaults() -> BTreeMap<String, Vec<u16>> {
        let mut result = BTreeMap::new();
        for &(action, key) in SHIFTED.iter().chain(TACTICAL_SHIFTED) {
            let code = if key == Key::Comma { 44 } else {
                97 + LETTERS.iter().position(|&item| item == key)
                    .expect("source defaults use letters") as u16
            };
            result.insert(unity_action(action).to_owned(), vec![304, code]);
        }
        for (action, codes) in [
            ("Open Menu", &[27][..]), ("Show Ranges", &[114]), ("Manual Fire", &[102]),
            ("Show Ranges + Manual Fire", &[102, 114]), ("Toggle Mini Map", &[109]),
            (CAMERA_ACTIONS[0], &[100]), (CAMERA_ACTIONS[1], &[97]),
            (CAMERA_ACTIONS[2], &[119]), (CAMERA_ACTIONS[3], &[115]),
        ] {
            result.insert(action.to_owned(), codes.to_vec());
        }
        for number in 0..10 {
            result.insert(squad_action(number).to_owned(), vec![48 + u16::from(number)]);
        }
        result
    }

    fn chord(&self, action: &str) -> Option<&UnityChord> {
        self.chords.get(unity_action(action))
    }

    fn binding(&self, action: &str) -> Option<&[UnityInput]> {
        self.chord(action).map(|chord| chord.keys.as_slice())
    }

    fn sample(&mut self, window: &Window, captured: bool) {
        self.claimed = false;
        if self.chords.is_empty() { return; }
        let active = window.is_active();
        let block = captured || !active || self.window_was_inactive;
        self.window_was_inactive = !active;
        self.down_inputs.clear();
        self.down_inputs.extend(window.get_keys().into_iter().map(UnityInput::Key));
        self.down_inputs.extend([MouseButton::Left, MouseButton::Right,
            MouseButton::Middle, MouseButton::Back, MouseButton::Forward]
            .into_iter().filter(|&button| window.get_mouse_down(button))
            .map(UnityInput::Mouse));
        let down = &self.down_inputs;
        for chord in self.chords.values_mut() {
            chord.event_keys.clear();
            let held_count = chord.keys.iter()
                .filter(|&&input| unity_input_is_down(input, &down)).count();
            let all_held = held_count != 0 && held_count == chord.keys.len();
            let exact = all_held && held_count == down.len();

            if held_count == 0 {
                chord.blocked_until_release = false;
            } else if block {
                chord.blocked_until_release = true;
            }
            if !all_held || chord.blocked_until_release {
                chord.latched = false;
            }
            self.claimed |= active && exact;
            chord.held_exactly = exact && !block && !chord.blocked_until_release;
            chord.pressed = chord.held_exactly && !chord.latched;
            if chord.pressed {
                chord.latched = true;
                // Dispatch one key pressed this frame that completes the
                // exact chord. Held-key ordering is platform-dependent and
                // cannot stand in for key-down order.
                // When multiple non-modifier keys arrive in one frame,
                // minifb's event list order is backend-dependent. Use the
                // persisted Unity chord order so Windows and Linux dispatch
                // the same action key for that exact chord.
                let pressed_key = |input: &UnityInput| match input {
                    UnityInput::Key(key) if window.is_key_pressed(*key, KeyRepeat::No) => Some(*key),
                    _ => None,
                };
                let action_key = chord.keys.iter().filter_map(pressed_key).find(|key|
                    !matches!(*key, Key::LeftShift | Key::RightShift |
                        Key::LeftCtrl | Key::RightCtrl | Key::LeftAlt |
                        Key::RightAlt | Key::LeftSuper | Key::RightSuper))
                    .or_else(|| chord.keys.iter().filter_map(pressed_key).next());
                if let Some(key) = action_key {
                    chord.event_keys.push(key);
                }
            }
        }
    }

    fn event(&self, key: Key, action: &str) -> Option<bool> {
        self.chord(action).map(|chord| chord.pressed && (
            chord.event_keys.contains(&key) || chord.event_keys.is_empty() &&
                chord.keys.iter().any(|input| matches!(input, UnityInput::Mouse(_)))
        ))
    }

    fn pressed(&self, action: &str) -> Option<bool> {
        self.chord(action).map(|chord| chord.pressed)
    }

    fn down(&self, action: &str) -> Option<bool> {
        self.chord(action).map(|chord| chord.held_exactly)
    }

    // The source releases a weapon gesture when a required key goes up.
    // Holding an extra key must not release an already active gesture.
    fn held_action(&self, action: &str) -> Option<bool> {
        self.chord(action).map(|chord| chord.latched)
    }

    fn remove(&mut self, action: &str) {
        let name = unity_action(action);
        self.codes.remove(name);
        self.chords.remove(name);
        self.unsupported.remove(name);
    }
}

pub fn import_unity_controls(path: &Path) -> io::Result<()> {
    import_unity_controls_for_profile(path, None).map(|_| ())
}

pub fn import_unity_controls_for_profile(path: &Path, profile_root: Option<&Path>) -> io::Result<usize> {
    #[derive(Deserialize)]
    struct Source {
        #[serde(rename = "HotKeys")]
        hotkeys: Vec<BTreeMap<String, Vec<u16>>>,
    }
    const LIMIT: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    fs::File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Unity controls file is too large"));
    }
    let json = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes);
    let source: Source = serde_json::from_slice(json).map_err(io::Error::other)?;
    let mut codes = UnityHotkeys::defaults();
    let mut seen = HashSet::new();
    let mut unavailable = Vec::new();
    let mut skipped = Vec::new();
    for (action, keys) in source.hotkeys.into_iter().flatten() {
        if !seen.insert(action.clone()) {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                format!("duplicate Unity hotkey for {action}")));
        }
        if !codes.contains_key(&action) || keys.len() > 8 {
            skipped.push((action, keys));
            continue;
        }
        if UnityHotkeys::decode(&keys).is_none() {
            unavailable.push((action.clone(), keys.clone()));
        }
        codes.insert(action, keys);
    }
    let mut controls = NativeControls::load_for_profile(profile_root)?;
    if controls.settings_unreadable {
        return Err(io::Error::new(io::ErrorKind::InvalidData,
            "existing native controls must be readable before importing"));
    }
    controls.unity = UnityHotkeys::parse(codes)?;
    controls.save()?;
    println!("Imported Unity controls into {}", controls.path.display());
    for (action, keys) in &unavailable {
        eprintln!("Preserved unavailable Unity binding {action}: key codes {keys:?}");
    }
    for (action, keys) in &skipped {
        eprintln!("Ignored unsupported Unity action or oversized binding {action}: key codes {keys:?}");
    }
    Ok(unavailable.len())
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct BattleViewPreferences {
    edge_scrolling: Option<bool>,
    wasd_camera: Option<bool>,
    campaign_tooltips: Option<bool>,
    has_played_before: bool,
    has_seen_carrier_intro: bool,
    has_seen_build_interface: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build_interface_intro_override: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    human_campaign_started_override: Option<bool>,
    /// Render pacing only; deterministic physics and PPO step cadence are
    /// independent of the user's presentation frame rate.
    render_fps: Option<u32>,
}

impl BattleViewPreferences {
    fn load(path: &std::path::Path) -> Self {
        let loaded = (|| -> io::Result<Self> {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.file_type().is_file() || metadata.len() > 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid native camera settings"));
            }
            let mut bytes = Vec::new();
            fs::File::open(path)?.take(1025).read_to_end(&mut bytes)?;
            if bytes.len() > 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid native camera settings"));
            }
            serde_json::from_slice(&bytes).map_err(io::Error::other)
        })();
        match loaded {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("Using the level's native camera settings: {error}");
                Self::default()
            }
        }
    }
}

#[derive(Default, Deserialize)]
struct ImportedViewPreferences {
    schema_version: u8,
    campaign_tooltips: Option<bool>,
    mouse_edge_scrolling: Option<bool>,
    #[serde(default)]
    has_played_before: bool,
    #[serde(default)]
    has_seen_carrier_intro: bool,
    #[serde(default)]
    has_seen_build_interface: bool,
    #[serde(default)]
    has_started_human_campaign: Option<bool>,
}

impl ImportedViewPreferences {
    fn load(profile_root: &Path) -> Self {
        let path = profile_root.join("unity-library-progress.json");
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file() && meta.len() <= 4096) {
            let loaded = fs::File::open(&path).ok().and_then(|file| {
                let mut bytes = Vec::new();
                file.take(4097).read_to_end(&mut bytes).ok()?;
                if bytes.len() > 4096 { return None; }
                serde_json::from_slice::<Self>(&bytes).ok()
            });
            if let Some(preferences) = loaded.filter(|value| value.schema_version == 1) {
                return preferences;
            }
        }
        Self::default()
    }
}

const BINDINGS_PER_PAGE: usize = 13;

pub fn show_control_settings() -> Result<(), Box<dyn std::error::Error>> {
    show_control_settings_for_profile(None)
}

pub fn show_control_settings_for_profile(profile_root: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    const WIDTH: usize = 800;
    const HEIGHT: usize = 496;
    let mut controls = NativeControls::load_for_profile(profile_root)?;
    let mut window = Window::new("Bees | Controls", WIDTH, HEIGHT, WindowOptions {
        resize: true,
        scale_mode: ScaleMode::AspectRatioStretch,
        ..WindowOptions::default()
    })?;
    window.set_target_fps(30);
    let mut pixels = vec![0; WIDTH * HEIGHT];
    while window.is_open() {
        if !controls.editing_binding() && (window.is_key_pressed(Key::F5, KeyRepeat::No) ||
            window.is_key_pressed(Key::Escape, KeyRepeat::No))
        {
            break;
        }
        controls.edit(&window);
        pixels.fill(0x080e19);
        controls.draw(&mut pixels, WIDTH, HEIGHT);
        window.update_with_buffer(&pixels, WIDTH, HEIGHT)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditMode {
    Navigate,
    Capture,
    CaptureChord,
    ConfirmReset,
}

pub(crate) struct NativeControls {
    path: PathBuf,
    view_preferences_path: PathBuf,
    camera: BattleViewPreferences,
    imported_view: ImportedViewPreferences,
    keys: Vec<Key>,
    unity: UnityHotkeys,
    selected: usize,
    mode: EditMode,
    chord_capture: Vec<UnityInput>,
    settings_unreadable: bool,
    notice: String,
}

fn inherited_settings_path<'a>(profile: &'a Path, legacy: Option<&'a Path>) -> &'a Path {
    if let Some(legacy) = legacy {
        if fs::symlink_metadata(profile).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            return legacy;
        }
    }
    profile
}

impl NativeControls {
    pub(crate) fn load_for_profile(profile_root: Option<&Path>) -> io::Result<Self> {
        let controls_override = std::env::var_os("BEES_NATIVE_CONTROLS");
        let legacy_path = controls_override.as_ref().map(PathBuf::from).or_else(|| {
            let config_root = if cfg!(windows) {
                std::env::var_os("APPDATA").map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                        .map(|profile| profile.join("AppData").join("Roaming")))
            } else {
                std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .or_else(|| std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                        .map(|home| home.join(".config")))
            };
            config_root.map(|root| root.join("bees-native").join("controls.json"))
        });
        let scope = profile_root.filter(|_| controls_override.is_none());
        let path = scope.map(|root| root.join("controls.json")).or_else(|| legacy_path.clone())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound,
                "no profile folder or platform config directory for native controls"))?;
        let load_keys_path = inherited_settings_path(&path, legacy_path.as_deref());
        let (keys, unity, notice, settings_unreadable) = match Self::load_keys(load_keys_path) {
            Ok((keys, unity)) => {
                let notice = if unity.chords.is_empty() {
                    "Select an action, press Enter, then press a letter"
                } else { "Unity shortcuts loaded. Enter edits, Backspace restores the native shortcut." };
                (keys, unity, notice.into(), false)
            }
            Err(error) => {
                eprintln!("Using default native controls: {error}");
                let owned_file_unreadable = load_keys_path == path.as_path();
                let notice = if owned_file_unreadable {
                    "Saved controls could not be read. Delete restores defaults."
                } else {
                    "Previous controls could not be read. Using defaults."
                };
                (Self::default_keys(), UnityHotkeys::default(), notice.into(), owned_file_unreadable)
            }
        };
        let legacy_view_path = legacy_path.as_ref().map(|path| path.with_extension("camera.json"));
        let view_preferences_path = scope.map(|root| root.join("battle-view-settings.json"))
            .unwrap_or_else(|| path.with_extension("camera.json"));
        let load_view_path = inherited_settings_path(&view_preferences_path, legacy_view_path.as_deref());
        let mut camera = BattleViewPreferences::load(load_view_path);
        if camera.render_fps.is_some_and(|fps| !matches!(fps, 30 | 60 | 120)) {
            eprintln!("Invalid native render cap; using the original game default");
            camera.render_fps = None;
        }
        Ok(Self {
            path, view_preferences_path, camera, keys, unity, selected: 0, mode: EditMode::Navigate,
            imported_view: profile_root.map(ImportedViewPreferences::load).unwrap_or_default(),
            chord_capture: Vec::new(), notice, settings_unreadable,
        })
    }

    fn default_keys() -> Vec<Key> {
        DEFAULTS.iter().chain(SHIFTED.iter()).chain(TACTICAL_SHIFTED.iter())
            .map(|&(_, key)| key).collect()
    }

    fn load_keys(path: &Path) -> io::Result<(Vec<Key>, UnityHotkeys)> {
        const LIMIT: u64 = 16 * 1024;
        let mut keys = Self::default_keys();
        let mut unity = UnityHotkeys::default();
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() =>
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    "native control settings must be a regular file")),
            Ok(_) => {
                let mut bytes = Vec::new();
                fs::File::open(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 > LIMIT {
                    return Err(io::Error::new(io::ErrorKind::InvalidData,
                        "native control settings exceed the supported size"));
                }
                let stored: StoredBindings = serde_json::from_slice(&bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                if !matches!(stored.schema_version, 1 | STORED_BINDINGS_SCHEMA_VERSION) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData,
                        "unsupported native control settings schema"));
                }
                let migrate_source_defaults = stored.schema_version == 1;
                unity = UnityHotkeys::parse(stored.unity_hotkeys)?;
                // Existing source hotkey settings predate tactical
                // Shift aliases. Never invalidate a user's chosen direct
                // shooting bindings simply because a newly supplied
                // default happens to occupy that key.
                let has_tactical=stored.bindings.keys().any(|name|
                    name.starts_with("Tactic: "));
                let has_combined=stored.bindings.contains_key(
                    "Show Ranges + Manual Fire");
                for (action, letter) in &stored.bindings {
                    let index=DEFAULTS.iter().chain(SHIFTED.iter())
                        .chain(TACTICAL_SHIFTED.iter())
                        .position(|&(name,_)|name==action)
                        .ok_or_else(||io::Error::new(io::ErrorKind::InvalidData,
                            format!("unknown native hotkey action: {action}")))?;
                    let Some(key) = LETTERS.iter().copied()
                        .chain(std::iter::once(Key::Comma))
                        .find(|key|
                            (index>=DEFAULTS.len() || *key!=Key::Comma) &&
                            format!("{key:?}")==letter.as_str())
                    else { return Err(io::Error::new(io::ErrorKind::InvalidData,
                        format!("invalid native hotkey for {action}: {letter}"))) };
                    keys[index]=key;
                }
                if migrate_source_defaults {
                    // Upgrade only values that still equal the previous
                    // built-in defaults. Any different value is a user's
                    // deliberate binding and remains unchanged.
                    const SOURCE_DEFAULT_MIGRATIONS: &[(&str, Key, Key)] = &[
                        ("Show Ranges", Key::B, Key::R),
                        ("Fit Camera", Key::F, Key::Z),
                        ("Mini Map", Key::I, Key::M),
                        ("Manual Fire", Key::J, Key::F),
                        ("Mine", Key::M, Key::L),
                        ("Retreat", Key::R, Key::N),
                    ];
                    for &(action, previous, source_default) in SOURCE_DEFAULT_MIGRATIONS {
                        let Some(index) = DEFAULTS.iter().position(|&(name, _)| name == action)
                            else { continue };
                        if stored.bindings.get(action).is_some_and(|key|
                            key == &format!("{previous:?}"))
                        {
                            keys[index] = source_default;
                        }
                    }
                }
                if !has_combined {
                    // Existing customized layouts may have reassigned W.
                    // Extend the old layout without losing any user key.
                    let combined=DEFAULTS.len()-1;
                    if keys[..combined].contains(&keys[combined]) {
                        keys[combined]=LETTERS.iter().copied()
                            .find(|key| !keys[..combined].contains(key))
                            .ok_or_else(||io::Error::new(io::ErrorKind::InvalidData,
                                "no free combined range/fire shortcut"))?;
                    }
                }
                if !has_tactical {
                    // Legacy files have only the original non-shifted
                    // commands and 16 shooting preferences. Validate that
                    // original layout first; conflicting saved user keys
                    // were invalid even before the new source shortcuts.
                    let previous=DEFAULTS.len()+SHIFTED.len();
                    if keys[..previous].iter().enumerate().map(|(i,&key)|
                        (i>=DEFAULTS.len(),key)).collect::<HashSet<_>>()
                            .len()!=previous
                    {
                        return Err(io::Error::new(io::ErrorKind::InvalidData,
                            "legacy native hotkeys contain duplicate assignments"));
                    }
                    // Extend, rather than replace, those saved choices.
                    // There are 26 shifted commands and 27 supported
                    // shifted keys, so a free slot exists whenever a
                    // newly added tactical default overlaps an old binding.
                    for index in previous..keys.len() {
                        if keys[DEFAULTS.len()..index].contains(&keys[index]) {
                            let replacement=LETTERS.iter().copied()
                                .chain(std::iter::once(Key::Comma))
                                .find(|key|!keys[DEFAULTS.len()..index].contains(key) &&
                                    !keys[index+1..].contains(key))
                                .ok_or_else(||io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "no free source tactical shortcut"))?;
                            keys[index]=replacement;
                        }
                    }
                }
            },
            Err(err) if err.kind()==io::ErrorKind::NotFound => {},
            Err(err) => return Err(err),
        }
        if keys.iter().enumerate().map(|(index,&key)|
            (index>=DEFAULTS.len(),key)).collect::<HashSet<_>>().len()!=keys.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                "native gameplay hotkeys must be unique"));
        }
        Ok((keys, unity))
    }

    pub(crate) fn edge_scrolling(&self, level_default: bool) -> bool {
        self.camera.edge_scrolling.unwrap_or_else(||
            level_default || self.imported_view.mouse_edge_scrolling.unwrap_or(false))
    }

    fn save_edge_scrolling(&mut self, enabled: Option<bool>) -> io::Result<()> {
        // Camera settings have their own file, so changing them from a
        // battle never republishes stale key bindings from that window.
        self.camera.edge_scrolling = enabled;
        self.save_view_preferences()
    }

    fn save_view_preferences(&self) -> io::Result<()> {
        let path = &self.view_preferences_path;
        match fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() =>
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid native camera settings path")),
            Ok(_) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error),
        }
        let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        fs::create_dir_all(parent)?;
        crate::checkpoint_file::persist_atomic_json(path, &self.camera)
            .map_err(|error| io::Error::other(format!("{error:?}")))
    }

    pub(crate) fn toggle_edge_scrolling(&mut self, level_default: bool) -> &'static str {
        let enabled = !self.edge_scrolling(level_default);
        if let Err(error) = self.save_edge_scrolling(Some(enabled)) {
            eprintln!("Could not save native edge scrolling: {error}");
            "Mouse-edge scrolling changed for this battle only"
        } else if enabled {
            "Mouse-edge scrolling enabled"
        } else {
            "Mouse-edge scrolling disabled"
        }
    }

    pub(crate) fn wasd_camera(&self) -> bool {
        self.camera.wasd_camera.unwrap_or(true)
    }

    pub(crate) fn has_custom_camera_bindings(&self) -> bool {
        CAMERA_ACTIONS.iter().any(|action| self.unity.binding(action).is_some())
    }

    pub(crate) fn show_campaign_tooltips(&self) -> bool {
        self.camera.campaign_tooltips.or(self.imported_view.campaign_tooltips).unwrap_or(true)
    }

    pub(crate) fn has_played_before(&self) -> bool {
        self.camera.has_played_before || self.imported_view.has_played_before
    }

    pub(crate) fn mark_played_before(&mut self) {
        if self.has_played_before() { return; }
        self.camera.has_played_before = true;
        if let Err(error) = self.save_view_preferences() {
            self.camera.has_played_before = false;
            eprintln!("Could not save native play history: {error}");
        }
    }

    pub(crate) fn disable_campaign_tooltips(&mut self) -> io::Result<()> {
        let previous = self.camera.campaign_tooltips;
        self.camera.campaign_tooltips = Some(false);
        if let Err(error) = self.save_view_preferences() {
            self.camera.campaign_tooltips = previous;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn has_seen_carrier_intro(&self) -> bool {
        self.camera.has_seen_carrier_intro || self.imported_view.has_seen_carrier_intro
    }

    pub(crate) fn has_seen_build_interface(&self) -> bool {
        self.camera.build_interface_intro_override.unwrap_or(
            self.camera.has_seen_build_interface || self.imported_view.has_seen_build_interface,
        )
    }

    pub(crate) fn has_started_human_campaign(&self) -> bool {
        self.camera.human_campaign_started_override.unwrap_or_else(||
            self.imported_view.has_started_human_campaign.unwrap_or(false))
    }

    pub(crate) fn mark_human_campaign_started(&mut self) {
        if self.has_started_human_campaign() { return; }
        self.set_human_campaign_started(Some(true));
    }

    pub(crate) fn reset_human_campaign_started(&mut self) {
        self.set_human_campaign_started(Some(false));
    }

    fn set_human_campaign_started(&mut self, value: Option<bool>) {
        let previous = self.camera.human_campaign_started_override;
        self.camera.human_campaign_started_override = value;
        if let Err(error) = self.save_view_preferences() {
            self.camera.human_campaign_started_override = previous;
            eprintln!("Could not save Human campaign start progress: {error}");
        }
    }

    pub(crate) fn complete_build_interface_intro(&mut self) {
        if self.has_seen_build_interface() { return; }
        let previous_override = self.camera.build_interface_intro_override;
        self.camera.has_seen_build_interface = true;
        self.camera.build_interface_intro_override = Some(true);
        if let Err(error) = self.save_view_preferences() {
            self.camera.has_seen_build_interface = false;
            self.camera.build_interface_intro_override = previous_override;
            eprintln!("Could not save Shipyard introduction progress: {error}");
        }
    }

    pub(crate) fn reset_build_interface_intro(&mut self) {
        let previous_seen = self.camera.has_seen_build_interface;
        let previous_override = self.camera.build_interface_intro_override;
        self.camera.has_seen_build_interface = false;
        self.camera.build_interface_intro_override = Some(false);
        if let Err(error) = self.save_view_preferences() {
            self.camera.has_seen_build_interface = previous_seen;
            self.camera.build_interface_intro_override = previous_override;
            eprintln!("Could not reset Shipyard introduction progress: {error}");
        }
    }

    pub(crate) fn complete_carrier_intro(&mut self) {
        if self.has_seen_carrier_intro() { return; }
        self.camera.has_seen_carrier_intro = true;
        if let Err(error) = self.save_view_preferences() {
            eprintln!("Could not save Carrier introduction progress: {error}");
        }
    }

    /// The frame cap affects only the client's window event/render loop.
    /// The fixed timestep remains owned by the one native Level.
    pub(crate) fn render_fps(&self, default: usize) -> usize {
        self.camera.render_fps.map_or(default, |fps| fps as usize)
    }

    fn uses_camera_letter(&self, key: Key) -> bool {
        [Key::D, Key::A, Key::W, Key::S].into_iter().zip(CAMERA_ACTIONS)
            .any(|(letter, action)| key == letter && match self.unity.binding(action) {
                Some(chord) => chord == [UnityInput::Key(letter)],
                None => self.wasd_camera(),
            })
    }

    fn control_held(window: &Window) -> bool {
        window.is_key_down(Key::LeftCtrl) || window.is_key_down(Key::RightCtrl)
    }

    fn alt_held(window: &Window) -> bool {
        window.is_key_down(Key::LeftAlt) || window.is_key_down(Key::RightAlt)
    }

    /// Bare WASD pans. Conflicting native bindings retain their saved
    /// letters and have an Alt chord in this camera layout.
    pub(crate) fn base_binding_matches(&self, window: &Window, key: Key) -> bool {
        !self.unity.claimed && !Self::shift_held(window) && (!self.uses_camera_letter(key) ||
            (Self::alt_held(window) && !Self::control_held(window)))
    }

    pub(crate) fn camera_direction(&self, window: &Window) -> Vec2 {
        if !window.is_active() { return Vec2::ZERO; }
        let use_letters = self.wasd_camera() && !self.unity.claimed && !Self::shift_held(window) &&
            !Self::alt_held(window) && !Self::control_held(window);
        let down = |arrow, letter, action| {
            let native_arrow = window.is_key_down(arrow) && !self.unity.claimed;
            let bound_camera_key = self.unity.down(action)
                .unwrap_or_else(|| use_letters && window.is_key_down(letter));
            native_arrow || bound_camera_key
        };
        let axis = |positive, negative| f32::from(u8::from(positive)) - f32::from(u8::from(negative));
        Vec2::new(
            axis(down(Key::Right, Key::D, CAMERA_ACTIONS[0]), down(Key::Left, Key::A, CAMERA_ACTIONS[1])),
            axis(down(Key::Up, Key::W, CAMERA_ACTIONS[2]), down(Key::Down, Key::S, CAMERA_ACTIONS[3])),
        )
    }

    pub(crate) fn keyboard_zoom_direction(&self, window: &Window) -> f32 {
        if !window.is_active() || self.unity.claimed || Self::control_held(window) ||
            Self::alt_held(window)
        {
            return 0.0;
        }
        f32::from(u8::from(window.is_key_down(Key::Equal))) -
            f32::from(u8::from(window.is_key_down(Key::Minus)))
    }

    pub(crate) fn key(&self, action: &str) -> Key {
        let index = DEFAULTS.iter().position(|&(name,_)|name==action)
            .expect("code uses a declared native hotkey action");
        self.keys[index]
    }

    fn shift_held(window: &Window) -> bool {
        window.is_key_down(Key::LeftShift) ||
            window.is_key_down(Key::RightShift)
    }

    pub(crate) fn pressed(
        &self, window: &Window, action: &str, repeat: KeyRepeat,
    ) -> bool {
        self.unity.pressed(action).unwrap_or_else(|| {
            let key = self.key(action);
            window.is_key_pressed(key, repeat) && self.base_binding_matches(window, key)
        })
    }

    pub(crate) fn down(&self, window: &Window, action: &str) -> bool {
        self.unity.held_action(action).unwrap_or_else(|| {
            let key = self.key(action);
            window.is_key_down(key) && self.base_binding_matches(window, key)
        })
    }

    /// Source UserSettingsData binds Show Ranges + Manual Fire as a chord
    /// of its separate range and firing keys. Existing native installations
    /// also have a distinct editable combination key. Both routes enter the
    /// one existing held-fire action; neither changes World weapon rules.
    pub(crate) fn combined_range_fire_down(&self, window: &Window) -> bool {
        self.down(window, "Show Ranges + Manual Fire") ||
            (self.down(window, "Show Ranges") &&
             self.down(window, "Manual Fire"))
    }

    pub(crate) fn combined_range_fire_started(&self, window: &Window) -> bool {
        self.pressed(window, "Show Ranges + Manual Fire", KeyRepeat::No) ||
            (self.down(window, "Show Ranges") &&
             self.pressed(window, "Manual Fire", KeyRepeat::No)) ||
            (self.down(window, "Manual Fire") &&
             self.pressed(window, "Show Ranges", KeyRepeat::No))
    }

    pub(crate) fn manual_fire_down(&self, window: &Window) -> bool {
        self.down(window, "Manual Fire") || self.combined_range_fire_down(window)
    }

    pub(crate) fn weapon_ranges_down(&self, window: &Window) -> bool {
        self.down(window, "Show Ranges") || self.down(window, "Show Ranges + Manual Fire")
    }

    pub(crate) fn manual_fire_started(&self, window: &Window) -> bool {
        self.pressed(window, "Manual Fire", KeyRepeat::No) ||
            self.combined_range_fire_started(window)
    }

    /// Send any of the forty source shooting priorities through the existing
    /// authoritative action. Only the first sixteen have built-in key chords;
    /// the remaining priorities require an imported or user-authored chord.
    pub(crate) fn shooting_for_key(&self, window: &Window, key: Key) -> Option<u8> {
        (0..bees_hivemind::protocol::SHOOTING_STRATEGIES.len()).find_map(|index| {
            let action = shooting_action(index);
            let active = self.unity.event(key, action).unwrap_or_else(|| {
                index < SHIFTED.len() && Self::shift_held(window) &&
                    !Self::control_held(window) &&
                    self.keys[DEFAULTS.len() + index] == key && !self.unity.claimed
            });
            active.then_some((index + 1) as u8)
        })
    }

    pub(crate) fn shooting_pressed(&self, window: &Window) -> Option<u8> {
        (0..bees_hivemind::protocol::SHOOTING_STRATEGIES.len()).find_map(|index| {
            let action = shooting_action(index);
            let active = self.unity.pressed(action).unwrap_or_else(|| {
                index < SHIFTED.len() && Self::shift_held(window) &&
                    !Self::control_held(window) &&
                    window.is_key_pressed(self.keys[DEFAULTS.len() + index], KeyRepeat::No) &&
                    !self.unity.claimed
            });
            active.then_some((index + 1) as u8)
        })
    }

    fn native_shifted(&self, window: &Window, key: Key, action: &str) -> bool {
        let start = DEFAULTS.len() + SHIFTED.len();
        Self::shift_held(window) && !Self::control_held(window) && !self.unity.claimed &&
            TACTICAL_SHIFTED.iter().enumerate().any(|(i, &(label, _))|
                label.strip_prefix("Tactic: ") == Some(action) && self.keys[start + i] == key)
    }

    pub(crate) fn command_for_key(&self, window: &Window, key: Key, action: &str) -> bool {
        self.unity.event(key, action).unwrap_or_else(||
            self.native_shifted(window, key, action) ||
            (self.base_binding_matches(window, key) && self.key(action) == key))
    }

    pub(crate) fn command_pressed(&self, window: &Window, action: &str, repeat: KeyRepeat) -> bool {
        self.unity.pressed(action).unwrap_or_else(|| {
            !Self::control_held(window) &&
                (self.pressed(window, action, repeat) ||
                 window.get_keys_pressed(repeat).into_iter()
                    .any(|key| self.native_shifted(window, key, action)))
        })
    }

    pub(crate) fn has_native_tactical_chord(&self, window: &Window, key: Key) -> bool {
        let start = DEFAULTS.len() + SHIFTED.len();
        Self::shift_held(window) && !Self::control_held(window) &&
            self.keys[start..].contains(&key) && !self.unity.claimed
    }

    pub(crate) fn sample_shortcuts(&mut self, window: &Window, captured: bool) -> bool {
        self.unity.sample(window, captured);
        self.unity.claimed
    }

    pub(crate) fn battle_keys_pressed(&self, window: &Window) -> Vec<Key> {
        if self.unity.claimed {
            let mut keys = Vec::new();
            for chord in self.unity.chords.values().filter(|chord| chord.pressed) {
                for &key in &chord.event_keys {
                    if !keys.contains(&key) { keys.push(key); }
                }
            }
            if keys.is_empty() && self.unity.chords.values().any(|chord| chord.pressed &&
                chord.keys.iter().any(|input| matches!(input, UnityInput::Mouse(_))))
            {
                // Reuse the existing key-action dispatch path for mouse-only
                // chords; event() recognizes this only for pressed mouse chords.
                keys.push(Key::F15);
            }
            keys
        } else {
            window.get_keys_pressed(KeyRepeat::No)
        }
    }

    pub(crate) fn menu_pressed(&self, window: &Window, allow_escape: bool) -> bool {
        (allow_escape && self.unity.binding("Open Menu").is_none() &&
            window.is_key_pressed(Key::Escape, KeyRepeat::No)) ||
            self.unity.pressed("Open Menu") == Some(true)
    }

    pub(crate) fn editing_binding(&self) -> bool {
        self.mode != EditMode::Navigate
    }

    pub(crate) fn squad_number_for_key(&self, key: Key) -> Option<u8> {
        (0..10).find(|&number| self.unity.event(key, squad_action(number))
            .unwrap_or_else(|| NUMBER_KEYS[usize::from(number)] == key &&
                !self.unity.claimed))
    }

    fn is_shifted(index:usize)->bool {index>=DEFAULTS.len()}

    fn source_only_actions() -> impl Iterator<Item = &'static str> {
        std::iter::once("Open Menu").chain(CAMERA_ACTIONS).chain((0..10).map(squad_action))
            .chain(EXTRA_SHOOTING_ACTIONS.iter().copied())
    }

    fn binding_count(&self) -> usize {
        self.keys.len() + Self::source_only_actions().count()
    }

    fn name(index: usize) -> &'static str {
        DEFAULTS.iter().chain(SHIFTED.iter()).chain(TACTICAL_SHIFTED.iter())
            .map(|&(name, _)| name).chain(Self::source_only_actions()).nth(index)
            .expect("settings selection must be within the authored list")
    }

    fn display_key(&self, index: usize) -> String {
        let action = Self::name(index);
        if self.unity.unsupported.contains(unity_action(action)) {
            return "Unsupported".to_owned();
        }
        if let Some(chord) = self.unity.binding(action) {
            if chord.is_empty() { return "Unbound".to_owned(); }
            return chord.iter().map(|key| match key {
                UnityInput::EitherShift => "Shift".to_owned(),
                _ => format!("{key:?}"),
            }).collect::<Vec<_>>().join("+");
        }
        let Some(&key) = self.keys.get(index) else {
            if EXTRA_SHOOTING_ACTIONS.contains(&action) { return "Unbound".to_owned(); }
            return match action {
                "Open Menu" => "Escape".into(),
                "Move Camera Right" => "D / Right".into(),
                "Move Camera Left" => "A / Left".into(),
                "Move Camera Up" => "W / Up".into(),
                "Move Camera Down" => "S / Down".into(),
                _ => action.chars().last().map_or_else(String::new, |digit| digit.to_string()),
            };
        };
        if Self::is_shifted(index) { format!("Shift+{key:?}") }
        else if self.uses_camera_letter(key) { format!("Alt+{key:?}") }
        else { format!("{key:?}") }
    }

    fn save_chord(&mut self, replacement: UnityHotkeys, message: String) {
        let previous = std::mem::replace(&mut self.unity, replacement);
        self.notice = match self.save() {
            Ok(()) => message,
            Err(error) => {
                self.unity = previous;
                format!("Could not save binding: {error}")
            }
        };
    }

    fn capture_chord(&mut self, window: &Window) {
        if window.is_key_pressed(Key::Escape, KeyRepeat::No) &&
            window.is_key_down(Key::F5)
        {
            self.chord_capture.clear();
            self.mode = EditMode::Navigate;
            self.notice = "Key change cancelled".into();
            return;
        }
        let down = unity_inputs_down(window);
        if down.len() == 1 && down[0] == UnityInput::Key(Key::Backspace) &&
            window.is_key_pressed(Key::Backspace, KeyRepeat::No)
        {
            let action = Self::name(self.selected);
            let mut codes = self.unity.codes.clone();
            codes.insert(unity_action(action).to_owned(), Vec::new());
            match UnityHotkeys::parse(codes) {
                Ok(bindings) => self.save_chord(bindings,
                    format!("Shortcut cleared for {action}; Backspace restores the native shortcut")),
                Err(error) => self.notice = error.to_string(),
            }
            self.chord_capture.clear();
            self.mode = EditMode::Navigate;
            return;
        }
        if !self.chord_capture.is_empty() &&
            self.chord_capture.iter().any(|key| !down.contains(key))
        {
            let action = Self::name(self.selected);
            let mut chord = std::mem::take(&mut self.chord_capture);
            let mut codes = self.unity.codes.clone();
            let mut encoded = chord.drain(..)
                .map(UnityInput::source_code).collect::<Vec<_>>();
            encoded.sort_unstable_by_key(|&code| (code < 303, code));
            codes.insert(unity_action(action).to_owned(), encoded);
            match UnityHotkeys::parse(codes) {
                Ok(bindings) => self.save_chord(bindings, format!("Shortcut saved for {action}")),
                Err(error) => self.notice = error.to_string(),
            }
            self.mode = EditMode::Navigate;
        } else if !window.get_keys_pressed(KeyRepeat::No).is_empty() ||
            down.iter().any(|input| matches!(input, UnityInput::Mouse(_))) {
            self.chord_capture = down;
        }
    }

    fn save(&self) -> io::Result<()> {
        match fs::symlink_metadata(&self.path) {
            Ok(metadata) if !metadata.file_type().is_file() =>
                return Err(io::Error::new(io::ErrorKind::InvalidData,
                    "native control settings must be a regular file")),
            Ok(_) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error),
        }
        let mut bindings=BTreeMap::new();
        for ((name,_), key) in DEFAULTS.iter().chain(SHIFTED.iter())
            .chain(TACTICAL_SHIFTED.iter()).zip(&self.keys) {
            bindings.insert((*name).to_string(),format!("{key:?}"));
        }
        let record=StoredBindings {
            schema_version: STORED_BINDINGS_SCHEMA_VERSION,
            bindings, unity_hotkeys: self.unity.codes.clone(),
        };
        let parent=self.path.parent().ok_or_else(||io::Error::new(
            io::ErrorKind::InvalidInput,"native controls require a filename"))?;
        fs::create_dir_all(parent)?;
        // Reuse the original host's cross-platform atomic JSON writer,
        // not a second app-specific temporary-file/rename implementation.
        crate::checkpoint_file::persist_atomic_json(&self.path,&record)
            .map_err(|err| io::Error::other(format!("{err:?}")))
    }

    /// Up/Down select; Enter captures a key, and F5+Esc cancels chord capture.
    /// Each assignment is validated and persisted before it takes effect.
    /// A failed disk commit leaves the live layout unchanged.
    pub(crate) fn edit(&mut self,window:&Window) {
        if self.mode == EditMode::ConfirmReset {
            if window.is_key_pressed(Key::Escape, KeyRepeat::No) {
                self.mode = EditMode::Navigate;
                self.notice = "Restore defaults cancelled".into();
            } else if window.is_key_pressed(Key::Enter, KeyRepeat::No) {
                let previous = std::mem::replace(&mut self.keys, Self::default_keys());
                let previous_unity = std::mem::take(&mut self.unity);
                match self.save() {
                    Ok(()) => {
                        self.settings_unreadable = false;
                        self.notice = "Default controls restored".into();
                    }
                    Err(error) => {
                        self.keys = previous;
                        self.unity = previous_unity;
                        self.notice = format!("Could not restore default controls: {error}");
                    }
                }
                self.mode = EditMode::Navigate;
            }
            return;
        }
        if self.mode == EditMode::CaptureChord {
            self.capture_chord(window);
            return;
        }
        if self.mode == EditMode::Capture {
            if window.is_key_pressed(Key::Escape,KeyRepeat::No) {
                self.mode = EditMode::Navigate;
                self.notice="Key change cancelled".into();
                return;
            }
            for key in window.get_keys_pressed(KeyRepeat::No) {
                if !LETTERS.contains(&key) &&
                    !(key==Key::Comma && Self::is_shifted(self.selected)) {
                    continue;
                }
                // Preserve one-to-one bindings. A new key already held
                // by another action swaps the old assignment atomically,
                // so users need no temporary spare key to customize.
                let old=self.keys[self.selected];
                let swap=self.keys.iter().enumerate().find_map(|(i,&used)|
                    (i!=self.selected && used==key &&
                        Self::is_shifted(i)==Self::is_shifted(self.selected))
                        .then_some(i));
                if let Some(other)=swap { self.keys[other]=old; }
                self.keys[self.selected]=key;
                match self.save() {
                    Ok(())=> self.notice=format!(
                        "{} mapped to {key:?}{}",
                        Self::name(self.selected),
                        if swap.is_some() {" (previous action swapped)"} else {""}),
                    Err(error)=>{
                        self.keys[self.selected]=old;
                        if let Some(other)=swap {self.keys[other]=key;}
                        self.notice=format!("Could not save binding: {error}");
                    }
                }
                self.mode = EditMode::Navigate;
                return;
            }
        } else if window.is_key_pressed(Key::Insert, KeyRepeat::No) {
            let next = match self.camera.edge_scrolling {
                None => Some(true),
                Some(true) => Some(false),
                Some(false) => None,
            };
            self.notice = match self.save_edge_scrolling(next) {
                Ok(()) => "Camera preference saved".into(),
                Err(error) => format!("Could not save camera preference: {error}"),
            };
        } else if window.is_key_pressed(Key::F7, KeyRepeat::No) {
            let prior = self.camera.wasd_camera;
            self.camera.wasd_camera = Some(!self.wasd_camera());
            self.notice = match self.save_view_preferences() {
                Ok(()) if self.wasd_camera() => "Camera uses WASD and arrows".into(),
                Ok(()) => "Camera uses arrow keys".into(),
                Err(error) => {
                    self.camera.wasd_camera = prior;
                    format!("Could not save camera keys: {error}")
                }
            };
        } else if window.is_key_pressed(Key::F8, KeyRepeat::No) {
            let prior = self.camera.campaign_tooltips;
            self.camera.campaign_tooltips = Some(!self.show_campaign_tooltips());
            self.notice = match self.save_view_preferences() {
                Ok(()) if self.show_campaign_tooltips() => "Campaign tips enabled".into(),
                Ok(()) => "Campaign tips disabled".into(),
                Err(error) => {
                    self.camera.campaign_tooltips = prior;
                    format!("Could not save campaign tips: {error}")
                }
            };
        } else if window.is_key_pressed(Key::F9, KeyRepeat::No) {
            let previous = self.camera.render_fps;
            self.camera.render_fps = match previous {
                None => Some(30),
                Some(30) => Some(60),
                Some(60) => Some(120),
                Some(_) => None,
            };
            self.notice = match self.save_view_preferences() {
                Ok(()) => format!("Native render cap: {}",
                    self.camera.render_fps.map_or_else(
                        || "Game default".to_owned(),
                        |fps| format!("{fps} FPS"),
                    )),
                Err(error) => {
                    self.camera.render_fps = previous;
                    format!("Could not save native render cap: {error}")
                }
            };
        } else if window.is_key_pressed(Key::Delete, KeyRepeat::No) {
            self.mode = EditMode::ConfirmReset;
            self.notice = "Replace saved bindings with defaults? Enter confirms, Esc cancels.".into();
        } else if window.is_key_pressed(Key::Home, KeyRepeat::No) {
            self.selected = 0;
        } else if window.is_key_pressed(Key::End, KeyRepeat::No) {
            self.selected = self.binding_count() - 1;
        } else if window.is_key_pressed(Key::PageUp, KeyRepeat::Yes) {
            self.selected = self.selected.saturating_sub(BINDINGS_PER_PAGE);
        } else if window.is_key_pressed(Key::PageDown, KeyRepeat::Yes) {
            self.selected = (self.selected + BINDINGS_PER_PAGE).min(self.binding_count() - 1);
        } else if window.is_key_pressed(Key::Up,KeyRepeat::Yes) {
            self.selected=self.selected.saturating_sub(1);
        } else if window.is_key_pressed(Key::Down,KeyRepeat::Yes) {
            self.selected=(self.selected+1).min(self.binding_count() - 1);
        } else if window.is_key_pressed(Key::Backspace, KeyRepeat::No) {
            let action = Self::name(self.selected);
            if self.unity.binding(action).is_some() {
                let mut replacement = self.unity.clone();
                replacement.remove(action);
                self.save_chord(replacement, format!("Native shortcut restored for {action}"));
            }
        } else if window.is_key_pressed(Key::Enter, KeyRepeat::No) ||
            window.is_key_pressed(Key::Space, KeyRepeat::No)
        {
            if self.settings_unreadable {
                self.notice = "Restore defaults with Delete before replacing unreadable settings".into();
                return;
            }
            let action = Self::name(self.selected);
            let use_chord = self.selected >= self.keys.len() || self.unity.binding(action).is_some() ||
                window.is_key_pressed(Key::Space, KeyRepeat::No);
            if use_chord {
                self.chord_capture.clear();
                self.mode = EditMode::CaptureChord;
                self.notice = format!("{action}: press keys or mouse buttons, then release; Backspace alone clears; F5+Esc cancels");
            } else {
                self.mode = EditMode::Capture;
                self.notice = format!("Choose a letter for {action}{}",
                    if Self::is_shifted(self.selected) { " (Shift is automatic)" } else { "" });
            }
        }
    }

    pub(crate) fn draw(&self,pixels:&mut [u32],width:usize,height:usize) {
        let start = (self.selected / BINDINGS_PER_PAGE) * BINDINGS_PER_PAGE;
        let mut lines=vec![
            "NATIVE GAMEPLAY HOTKEY SETTINGS".to_owned(),
            "Up/Down: choose   Enter: rebind   Delete: defaults   F5: close".to_owned(),
            "Space: set key combination   Backspace: restore native shortcut".to_owned(),
            format!("Insert: mouse-edge scrolling [{}]", match self.camera.edge_scrolling {
                None if self.imported_view.mouse_edge_scrolling == Some(true) => "On (Unity profile)",
                None => "Level default",
                Some(true) => "On",
                Some(false) => "Off",
            }),
            format!("F7: camera keys [{}]   F8: campaign tips [{}]",
                if self.has_custom_camera_bindings() { "Custom shortcuts + arrows" }
                else if !self.wasd_camera() { "Arrows" }
                else { "WASD + arrows" },
                if self.show_campaign_tooltips() { "On" } else { "Off" }),
            format!("F9: native rendering [{}] (30 / 60 / 120 FPS)",
                self.camera.render_fps.map_or_else(
                    || "Game default".to_owned(), |fps| format!("{fps} FPS")
                )),
        ];
        for i in start..(start + BINDINGS_PER_PAGE).min(self.binding_count()) {
            lines.push(format!("{} {:<23} : {}",
                if i==self.selected {">"} else {" "},
                Self::name(i), self.display_key(i)));
        }
        lines.push(" ".to_owned());
        lines.push(self.notice.clone());
        let borrowed=lines.iter().map(String::as_str).collect::<Vec<_>>();
        NativeSoftwareRenderer::draw_help_panel(
            pixels,width,height,&borrowed,&[0,1,2],
        );
    }
}

fn shooting_action(index: usize) -> &'static str {
    SHIFTED.get(index).map(|(action, _)| *action)
        .or_else(|| EXTRA_SHOOTING_ACTIONS.get(index.saturating_sub(SHIFTED.len())).copied())
        .expect("native shooting strategy registry and shortcut list must stay aligned")
}
