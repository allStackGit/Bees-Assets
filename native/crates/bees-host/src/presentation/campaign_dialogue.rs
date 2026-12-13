//! Authored dialogue from CutsceneManager.cs and CampaignDialogueOverrides.cs.

use bees_gameplay::campaign_dialogue::{CampaignCue, UploadMilestone};
use std::{fs::File, io::{self, ErrorKind, Read}, path::Path};

fn read_commander_profile_file(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return Err(io::Error::new(ErrorKind::InvalidData,
            "commander profile input must be a bounded regular file"));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    File::open(path)?.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(ErrorKind::InvalidData,
            "commander profile input exceeded its size limit"));
    }
    Ok(bytes)
}

pub(crate) fn load_commander_name(profile_root: Option<&Path>) -> Option<String> {
    let root = profile_root?;
    let valid = |name: String| {
        let count = name.chars().count();
        ((1..=64).contains(&count) && name.trim() == name &&
            name.chars().all(|character| !character.is_control() &&
                character != '\u{2028}' && character != '\u{2029}'))
            .then_some(name)
    };
    let name_file = root.join("commander-name.json");
    if let Ok(bytes) = read_commander_profile_file(&name_file, 1024) {
        if let Ok(name) = serde_json::from_slice::<String>(&bytes) {
            if let Some(name) = valid(name) { return Some(name); }
        }
    }
    let progress_file = root.join("unity-library-progress.json");
    let bytes = read_commander_profile_file(&progress_file, 128 * 1024).ok()?;
    let progress = serde_json::from_slice::<serde_json::Value>(&bytes).ok()?;
    valid(progress.get("commander_name")?.as_str()?.to_owned())
}

/// Source campaign timelines and Level timers delay their opening dialogue.
/// These durations follow the scaled simulation clock, including pause/speed.
pub(crate) fn cutscene_dialogue_delay_seconds(cue: CampaignCue) -> f32 {
    match cue {
        CampaignCue::PlutoAnomalyBriefing => 5.0,
        // Both source retreat buttons close their panel immediately and
        // schedule the matching dialogue line on a one-second ScaledTimer.
        CampaignCue::NeptuneProductionRetreatOpened |
        CampaignCue::UranusDefensiveRetreatOpened => 1.0,
        // These source Level methods start their opening line/section from a
        // 1.5-second ScaledTimer after opening the mission's pause panel.
        CampaignCue::PlutoReinforcementsBriefing |
        CampaignCue::PlutoPushbackBriefing { .. } |
        CampaignCue::PlutoEvacuationBriefing { .. } |
        CampaignCue::NeptuneSeizeBriefing |
        CampaignCue::NeptuneProductionBriefing |
        CampaignCue::UranusOffensiveBriefing |
        CampaignCue::UranusNewThreatBriefing => 1.5,
        _ => 0.0,
    }
}

/// Source CutsceneManager.EasterEggLines, presented outside story Levels.
#[cfg(feature = "client")]
pub(crate) const AMBIENT_DIALOGUE: [(&str, &str); 6] = [
    ("Wesley", "You really should be playing Pikmin 2 instead."),
    ("Marco", "I'm just hoping that this gets Richard Hammond to notice me."),
    ("Fritz", "Jeremy has nothing on Dee when it comes to the social game which is really the crux of the show, but in season four thousand six hundred and twenty, the meta really changed..."),
    ("Samuel", "Have you heard of my new game? It's called The Folk and there's an eclectic assortment of mysteriously transformed animals from all over Montana."),
    ("A.M.I.", "I've never actually played a video game in my life, I just really like Bees."),
    ("Alejandra", "Si este juego no está completamente traducido al español, ahogaré a mi esposo en su propio batido."),
];

// Tom's first sighting begins the source fleet reveal.
pub(crate) const PLUTO_FINALE_REVEAL_LINE: usize = 2;

#[cfg(feature = "client")]
#[derive(Default)]
pub(crate) struct PlutoFinaleCamera {
    elapsed_seconds: f32,
    reached_focus: bool,
}

#[cfg(feature = "client")]
impl PlutoFinaleCamera {
    // The last warning precedes the fleet reaction by one camera move.
    pub(crate) fn waiting_on_camera(&self, line: usize) -> bool {
        line == PLUTO_FINALE_REVEAL_LINE + 1 && !self.reached_focus
    }

    pub(crate) fn advance(
        &mut self, camera: &mut super::NativeCamera, focus: bees_sim::geometry::Vec2,
        bounds: bees_sim::collision::Aabb, viewport: (usize, usize),
        elapsed: f32, skipped: bool,
    ) -> bool {
        if self.reached_focus { return false; }
        let (width, height) = viewport;
        let mut target = *camera;
        target.center = focus;
        target.constrain_to_map(bounds, width, height);

        let before = camera.center;
        let delta = target.center - before;
        self.elapsed_seconds += elapsed;
        if skipped || delta.length_squared() <= 1.0 || self.elapsed_seconds >= 10.0 {
            camera.center = target.center;
            self.reached_focus = true;
        } else {
            // Unity Stage uses a 0.5 * deltaTime interpolation step.
            camera.center += delta * (0.5 * elapsed).clamp(0.0, 1.0);
            camera.constrain_to_map(bounds, width, height);
        }
        camera.center != before
    }
}

#[cfg(feature = "client")]
#[derive(Default)]
pub(crate) struct PlutoScoutTutorial {
    opening: Option<PlutoScoutOpening>,
}

#[cfg(feature = "client")]
struct PlutoScoutOpening {
    scope: (u64, u64),
    started_at: std::time::Instant,
    camera: ScoutCameraLesson,
}

#[cfg(feature = "client")]
enum ScoutCameraLesson {
    WaitingForScout,
    WaitingForCamera(bees_sim::geometry::Vec2),
    Complete,
}

#[cfg(feature = "client")]
impl PlutoScoutTutorial {
    pub(crate) fn update(
        &mut self, scope: (u64, u64), scout_moved: Option<bool>,
        center: bees_sim::geometry::Vec2, now: std::time::Instant,
        wasd_camera: bool, custom_camera_bindings: bool,
    ) -> Option<&'static str> {
        let Some(scout_moved) = scout_moved else {
            self.opening = None;
            return None;
        };
        if self.opening.as_ref().is_none_or(|opening| opening.scope != scope) {
            self.opening = Some(PlutoScoutOpening {
                scope, started_at: now, camera: ScoutCameraLesson::WaitingForScout,
            });
        }
        let opening = self.opening.as_mut()?;
        if scout_moved && matches!(opening.camera, ScoutCameraLesson::WaitingForScout) {
            opening.camera = ScoutCameraLesson::WaitingForCamera(center);
        }
        match opening.camera {
            ScoutCameraLesson::WaitingForScout => {
                (now.saturating_duration_since(opening.started_at).as_secs_f32() > 10.0)
                    .then_some("Left-click the Scout to select it. Right-click in space to move it.")
            }
            ScoutCameraLesson::WaitingForCamera(origin) => {
                if (center - origin).length_squared() > 100.0 {
                    opening.camera = ScoutCameraLesson::Complete;
                    None
                } else {
                    Some(if custom_camera_bindings { "Use your configured keys to move the camera." }
                        else if wasd_camera { "Use WASD to move the camera." }
                        else { "Use the arrow keys to move the camera." })
                }
            }
            ScoutCameraLesson::Complete => None,
        }
    }

    pub(crate) fn draw(pixels: &mut [u32], stride: usize, field_width: usize, hint: &str) {
        use super::text;
        let Some(width) = field_width.checked_sub(32) else { return };
        for row in pixels.chunks_exact_mut(stride).skip(39).take(20) {
            row[12..field_width - 12].fill(0x1c3045);
        }
        text::draw_at(pixels, stride, 16, 45, text::fit(hint, width), 1, [255, 211, 130]);
    }
}

/// The authored selection cue follows the live hull and never intercepts a click.
#[cfg(feature = "client")]
pub(super) fn draw_pluto_scout_selection(
    pixels: &mut [u32], stride: usize, field_width: usize,
    camera: super::NativeCamera, hull: bees_sim::collision::Aabb, show_instruction: bool,
) -> bool {
    if stride == 0 || field_width > stride || field_width < 32 { return false; }
    let height = pixels.len() / stride;
    let center = (hull.min + hull.max) * 0.5 - camera.center;
    let half = (hull.max - hull.min) * (camera.pixels_per_unit * 0.5);
    let x = field_width as f32 * 0.5 + center.x * camera.pixels_per_unit;
    let y = height as f32 * 0.5 - center.y * camera.pixels_per_unit;
    let left = (x - half.x.max(7.0) - 4.0).floor() as isize;
    let right = (x + half.x.max(7.0) + 4.0).ceil() as isize;
    let top = (y - half.y.max(7.0) - 4.0).floor() as isize;
    let bottom = (y + half.y.max(7.0) + 4.0).ceil() as isize;
    let horizontal = left.max(0)..right.min(field_width as isize - 1) + 1;
    let vertical = top.max(0)..bottom.min(height as isize - 1) + 1;
    let visible = !horizontal.is_empty() && !vertical.is_empty();
    const COLOR: u32 = 0xdce25f;
    if visible {
        for row in [top, bottom] {
            if vertical.contains(&row) {
                let offset = row as usize * stride;
                pixels[offset + horizontal.start as usize..offset + horizontal.end as usize]
                    .fill(COLOR);
            }
        }
        for column in [left, right] {
            if horizontal.contains(&column) {
                for row in vertical.clone() {
                    pixels[row as usize * stride + column as usize] = COLOR;
                }
            }
        }
    }
    if show_instruction || !visible {
        let instruction = if visible { "Left-click the highlighted Scout to select it." }
            else { "Find the first Scout or press 1 to select it." };
        PlutoScoutTutorial::draw(pixels, stride, field_width, instruction);
    }
    visible
}

pub(super) fn gunship_attack_prompt(selected: bool, show_tooltips: bool) -> &'static str {
    if !show_tooltips {
        "Lieutenant Tom is awaiting orders"
    } else if selected {
        "Choose Attack on Sight to let Tom fire"
    } else {
        "Select Tom's Gunship, then choose Attack on Sight"
    }
}

pub(crate) fn lines(cue: CampaignCue) -> &'static [(&'static str, &'static str)] {
    const PLUTO_GUNSHIP_DIALOGUE: &[(&str, &str)] = &[
        ("Tom", "This is Gunship P-4 reporting to command. I’m approaching the unidentified vessel now."),
        ("Tom", "Unidentified vessel, you are in United Fleet airspace. Identify yourself immediately."),
        ("Samuel", "Still nothing, even on local communications?"),
        ("Tom", "Negative."),
        ("Samuel", "Strange. It doesn’t seem hostile. What are your orders- oh, we’re getting a call from High Command."),
        ("High Command", "Commander, we have received reports of an alien vessel in Pluto airspace. We cannot allow it to infiltrate our territory. Shoot it down."),
        ("Samuel", "Shoot it down? We don’t even know what it is! Who even reported this?"),
        ("High Command", "Those are your orders, Commander."),
        ("Samuel", "But- oh, they disconnected. Looks like we have to attack, sir."),
        ("Tom", "What are your orders, Commander?"),
        ("Samuel", "In order to attack, he’ll need to be in range of his ship’s guns. Once in range, he can attack the ship."),
    ];
    const PLUTO_ANOMALY_ENDING: &[(&str, &str)] = &[
        ("Tom", "Well, that was hardly a fight."),
        ("Samuel", "I hope it wasn’t an innocent civilian. Why would High Command even order that?"),
        ("Tom", "Uh, Commander? Are you picking this up?"),
        ("Samuel", "You need to get out of there, now!"),
        ("Samuel", "Their fleet is huge! We need to contact High Command immediately!"),
        ("Samuel", ""),
        ("Samuel", "Communications are down. What should we do?"),
        ("Samuel", ""),
        ("Samuel", "Understood. Preparing our fleet to deploy, commander."),
    ];
    match cue {
        // Original PlutoLines_Anomaly is split at physical Scout sighting,
        // Tom's entry and weapon contact, and the first Honeybee kill.
        // The existing campaign cue machine owns the stage boundaries.
        CampaignCue::PlutoAnomalyBriefing => &[
            ("Samuel", "Good morning, Commander! I brought your coffee."),
            ("Samuel", "I agree, it doesn't taste as good as Earth coffee. Or even Mars coffee… But hey, coffee is coffee! And we’ll both get off of Pluto soon enough."),
        ],
        CampaignCue::PlutoAnomalyScoutWithdrawing => &[],
        CampaignCue::PlutoAnomalyHoneybeeSpotted | CampaignCue::PlutoAnomalyScoutReport => &[
            ("Samuel", "Oh, that's odd. A Scout is reporting an unidentified vessel approaching military airspace. What should we do?"),
            ("Samuel", "Right away, sir. Contacting the vessel."),
            ("Samuel", "It isn’t responding, sir."),
            ("Samuel", "Understood, sir. We’ll send Lieutenant Tom out immediately."),
        ],
        // The report's completion releases actual deferred Gunship squads.
        CampaignCue::PlutoAnomalyScoutReportComplete => &[],
        CampaignCue::PlutoAnomalyGunshipArrived => PLUTO_GUNSHIP_DIALOGUE,
        CampaignCue::PlutoAnomalyGunshipApproaching => &PLUTO_GUNSHIP_DIALOGUE[..1],
        CampaignCue::PlutoAnomalyGunshipContact => &PLUTO_GUNSHIP_DIALOGUE[1..],
        CampaignCue::PlutoAnomalyGunshipBriefingComplete => &[],
        CampaignCue::PlutoAnomalyHoneybeeDestroyed => &PLUTO_ANOMALY_ENDING[..4],
        // The named Honeybee objective finalizes the battle on the kill
        // tick. The terminal cue replaces the kill cue in the latest
        // snapshot, so it carries the earlier reactions as well.
        CampaignCue::PlutoAnomalyVictory => PLUTO_ANOMALY_ENDING,
        CampaignCue::PlutoAnomalyDefeat => &[
            ("Samuel", "We've lost contact with our scouting force, commander."),
        ],
        // Pluto II's first two original lines are already given by
        // LevelIntro preparation, outside the playable mission. The live
        // cue begins with the original third line and its Scout objective.
        CampaignCue::PlutoReinforcementsBriefing => &[
            ("Samuel", "Okay, commander, it's up to you to lead us to victory."),
            ("Samuel", "Start with the first Scout. Select it to inspect its squad controls."),
        ],
        // The first five lines are optional tooltips. The last two are
        // Samuel's story dialogue and still gate the host briefing.
        CampaignCue::PlutoReinforcementsScoutSelected => &[
            ("Samuel", "Here are different settings for your ship. You can determine your squad’s flight pattern and shooting strategies here. Take some time to familiarize yourself with these options."),
            ("Samuel", "You can also select squads with the number hotkeys on your keyboard. These are displayed at the top of the screen."),
            ("Samuel", "If you need to select multiple squads, click and drag the mouse over the squads."),
            ("Samuel", "Your ships with weapons will automatically shoot at any enemies in range. You can view your selected ships’ ranges with the Show Ranges control."),
            ("Samuel", "To fire toward your cursor, hold the Manual Fire shortcut with those ships selected."),
            ("Samuel", "I recommend you try to find out where the enemy is with your scouts, then form a plan of attack. I’ll be working on restoring our local communications with the rest of the base."),
            ("Samuel", " . . .Also, Marco wants me to remind you that we are… now at war, so all of our combat vessels are ordered to fire on sight by default."),
        ],
        CampaignCue::PlutoReinforcementsCombatReady => &[],
        CampaignCue::PlutoReinforcementsVictory => &[
            ("Samuel", "Great work, commander. We’ve kept them at bay for now. Local communications are restored, and we have Pluto’s full fleet online. Let’s prepare for the next wave."),
        ],
        CampaignCue::PlutoReinforcementsDefeat => &[
            ("Samuel", "Commander, we may not have won that fight but we've bought enough time for local communications to be restored and more of the fleet to be brought online. Let’s prepare for the next wave."),
        ],
        // Original Neptune_OfProduction sections (source dialogue IDs 2-17).
        CampaignCue::NeptuneProductionRetreatOpened => &[
            ("Samuel", "The commander is calling a retreat. Regroup for our next battle!"),
        ],
        CampaignCue::NeptuneProductionBriefing => &[
            ("Oviya", "The mining asteroids can be found at these locations."),
            ("Wesley", "Our Factory ships should be quite capable of increasing your prof- erm, resources in order to further bolster your fleet. Simply direct them to a mining location."),
            ("Samuel", "Collect these ores as long as you can, commander, but don’t risk too many lives."),
            ("Samuel", "If a Factory goes down, it’ll lose all the resources it collected. It won’t be worth it in the end."),
            ("Wesley", "Be careful with those Factories! They’re not built for combat or maneuverability."),
            ("Oviya", "In that case, you’ll have to plan your retreat carefully."),
            ("", "To mine, first select your Factory ships, then right click on ore-rich asteroids. Once the Factory arrives, it will automatically begin collecting materials."),
            ("", "You can retreat from the mission at any time. Send your ships to the green zone on the left side of the map to reach safety."),
        ],
        CampaignCue::NeptuneProductionWave { line, .. } => match line {
            8 => &[("Oviya", "It looks like there are bee scouting parties approaching. They’ll soon find out their fleet here was destroyed.")],
            9 => &[("Oviya", "More bees are en route. The longer we stay here, the more dangerous it becomes, commander.")],
            10 => &[("Yoshiko", "Incoming ships! Get ready for a fight!")],
            11 => &[("Marco", "More bees. Hope you know what you’re doing, commander.")],
            12 => &[("Joey", "Gracious, how many more bees are there?")],
            13 => &[("Oviya", "Scouts are reporting even more bees than before. Brace yourselves.")],
            14 => &[("Samuel", "Commander, get ready for another fight. We have bees incoming.")],
            _ => &[],
        },
        CampaignCue::NeptuneProductionEnding { last_ship_retreated: true, .. } |
        CampaignCue::NeptuneProductionEnding { player_victory: true, .. } => &[
            ("Samuel", "That's everyone commander, we made it out."),
        ],
        CampaignCue::NeptuneProductionEnding { .. } => &[
            ("Samuel", "We've lost the last ships we sent out, commander. It’s time to regroup."),
        ],
        // Original Pluto III line 0 is shown by LevelIntro, while
        // this battle's gated dialogue starts at source index 1.
        // victory 13..22, defeat 22..31. Source one-second pauses
        // remain empty, non-speaking dialogue lines.
        CampaignCue::PlutoPushbackCombatReady => &[],
        CampaignCue::PlutoPushbackBriefing { .. } => &[
            ("Samuel", "Alright, commander, we have all of our Lieutenants online. They’ll be giving orders for each of your vessels as you direct the entire fleet."),
            ("Oviya", "I'm Oviya, your scout lieutenant. Use the scout to… well, scout the battlefield. They get around fast, so as long as you keep giving orders they probably won't get hit by enemy fire. They don’t have any guns, though, so please don’t leave them out to dry when they can’t fight back."),
            ("Oviya", "Oh! Right, I almost forgot: Scouts also come loaded up with five beacons! You can drop them anywhere and they'll detect enemies that enter their field of vision."),
            ("Joey", "Alrighty, Commander, I'm commanding yer frigates. They're yer explosives experts. They can't shoot far, but they sure pack a wallop."),
            ("Joey", "Those rockets will do some serious damage, and they can even hit multiple targets inside their blast radius."),
            ("Joey", "Use ‘em against those ships that like to group up like moths to a flame and you’ll find them quite effective."),
            ("Marco", "I'll be commanding your gunships. They're fast-flying, dogfighting specialists. Use their speed to your advantage when you can."),
            ("Marco", "Even if these newer recruits can't fly as well as me, they'll still be good at dodging fire. As long as you’re competent."),
            ("Yoshiko", "Alright! It's been a while since we've had a good fight. I'm your dreadnought lieutenant. These babies are made to brawl. They can take a lotta hits and dish it right back. Keep ‘em out front and watch ‘em tear it up!"),
            ("Samuel", "And that’s everyone. Use all of our fleet’s strengths to win this battle, commander."),
            ("Samuel", "If you ever need a reminder on what any of our ships do or what we’ve discovered about the enemy’s fleet, you can always pause and view the United Fleet Codex."),
            ("Samuel", "I’ll be keeping it updated for you. I believe in you!"),
        ],
        CampaignCue::PlutoPushbackVictory => &[
            ("Samuel", "Great work, commander! This might not be so b-"),
            ("Oviya", "Commander, I’ve had my team scouting further ahead during the battle, and… it’s not looking good. There’s… more than we can count."),
            ("Yoshiko", "Good, we didn’t get to have much of a fight yet!"),
            ("Oviya", "No, Yoshiko, it’s far too many for us to defeat here and now."),
            ("Marco", "Commander, I recommend an emergency retreat. We need to regroup and assess this threat before going fully to war with it."),
            ("Oviya", "I agree."),
            ("Samuel", "Commander?"),
            ("Samuel", ""),
            ("Samuel", "Then it’s settled. I’ll issue the evacuation alert, and you’ll prepare the fleet to defend Pluto until we can get our people off the surface."),
        ],
        CampaignCue::PlutoPushbackDefeat => &[
            ("Samuel", "These aliens are much tougher than I thought…"),
            ("Oviya", "Commander, I’ve had my team scouting further ahead during the battle, and… it’s not looking good. There’s… more than we can count."),
            ("Yoshiko", "Good, let’s win the next fight then!"),
            ("Oviya", "No, Yoshiko, it’s far too many for us to defeat here and now. Especially if that first wave was too much for us."),
            ("Marco", "Commander, I recommend an emergency retreat. We need to regroup and assess this threat before going fully to war with it."),
            ("Oviya", "I agree."),
            ("Samuel", "Commander?"),
            ("Samuel", ""),
            ("Samuel", "Then it’s settled. I’ll issue the evacuation alert, and you’ll prepare the fleet to defend Pluto until we can get our people off the surface."),
        ],
        CampaignCue::UranusNewThreatBriefing => &[
            ("Marge", "Is this dang thing working? Hello! Any humans left? Hang in there, team, we’re gonna get through this, okay?"),
            ("Barge Pilot", "It’s not looking good, Marge…"),
            ("Marge", "I'll get you through, okay?"),
            ("Samuel", "Hello? Identify yourself."),
            ("Marge", "Oh, thank the stars! Are you UF? Come help us, quick! We’re surrounded over here!"),
        ],
        CampaignCue::UranusNewThreatBargeLost |
        CampaignCue::UranusNewThreatBargeLostObject { .. } => &[
            ("Marge", "No!!! They’re gonna pay for that!"),
        ],
        CampaignCue::UranusNewThreatBargeCharged |
        CampaignCue::UranusNewThreatBargeChargedObject { .. } => &[
            ("Marge", "Just cuz I don’t have guns don't mean I can’t fight! Take this!"),
        ],
        CampaignCue::UranusNewThreatReinforcements => &[
            ("Marge", "There’s more coming! "),
            ("Yoshiko", "Those are Yellow Jackets! Don’t let them hit those Barges!"),
        ],
        CampaignCue::UranusNewThreatEnding { barges_survived: false, .. } => &[
            ("Samuel", "We couldn’t save them…"),
            ("Marco", "Sometimes that’s life, kid. We’ll avenge them."),
            ("Oviya", "It looks like they were coming from Saturn."),
            ("Yoshiko", "Bees included. This is bad."),
            ("Emilia", "Why’s that? Well obviously it’s bad because the bees attacked there."),
            ("Joey", "Saturn’s the biggest UF station this side of the asteroid belt."),
            ("Alejandra", "And its largest off-Earth manufacturing site."),
            ("Joey", "They’re mighty fine facilities."),
            ("Marco", "If they’re smart, they’re using those facilities."),
            ("Emilia", "You think they can make more bees? They can probably make more bees."),
            ("Oviya", "Let’s get within scouting distance. If it’s as bad as we think, we need to stop this as soon as possible."),
            ("Yoshiko", "Oh, this is gonna be a big fight. I can tell!"),
        ],
        CampaignCue::UranusNewThreatEnding { barges_survived: true, has_cruiser: false } => &[
            ("Marge", "I thought we were goners. I can’t thank you enough for risking yourselves."),
            ("Marco", "We're getting pretty used to these rescue missions, don’t sweat it."),
            ("Marge", "…right."),
            ("Samuel", "How’d you end up here?"),
            ("Marge", "Well, we were on a transport line from Saturn. Those… things-"),
            ("Emilia", "Bees!"),
            ("Marge", "They do look like that, huh? Wait- you all don’t think they’re really bees, right?"),
            ("Alejandra", "Of course not, that’s preposterous."),
            ("Marge", "Right. Glad most of us have our heads screwed on straight! Either way, they chased behind us during our trip over."),
            ("Oviya", "And they chased you from Saturn. This is bad."),
            ("Emilia", "Why’s that? Well obviously it’s bad because the bees attacked there."),
            ("Joey", "Saturn’s the biggest UF station this side of the asteroid belt."),
            ("Alejandra", "And its largest off-Earth manufacturing site."),
            ("Joey", "They’re mighty fine facilities."),
            ("Marco", "If they’re smart, they’re using those facilities."),
            ("Emilia", "You think they can make more bees? They can probably make more bees."),
            ("Oviya", "Let’s get within scouting distance as soon as possible. If it’s as bad as we think, we need to stop this as soon as possible."),
            ("Yoshiko", "Oh, this is gonna be a big fight. I can tell!"),
        ],
        CampaignCue::UranusNewThreatEnding { barges_survived: true, has_cruiser: true } => &[
            ("Marge", "I thought we were goners. I can’t thank you enough for risking yourselves."),
            ("Marco", "We're getting pretty used to these rescue missions, don’t sweat it."),
            ("Fritz", "And we get to explode stuff! Win win!"),
            ("Marge", "…right."),
            ("Samuel", "How’d you end up here?"),
            ("Marge", "Well, we were on a transport line from Saturn. Those… things-"),
            ("Emilia", "Bees!"),
            ("Marge", "They do look like that, huh? Wait- you all don’t think they’re really bees, right?"),
            ("Alejandra", "Of course not, that’s preposterous."),
            ("Fritz", "…really?! Jeremy lied to me…"),
            ("Marge", "Right. Glad most of us have our heads screwed on straight! Either way, they chased behind us during our trip over."),
            ("Oviya", "And they chased you from Saturn. This is bad."),
            ("Emilia", "Why’s that? Well obviously it’s bad because the bees attacked there."),
            ("Joey", "Saturn’s the biggest UF station this side of the asteroid belt."),
            ("Alejandra", "And its largest off-Earth manufacturing site."),
            ("Joey", "They’re mighty fine facilities."),
            ("Marco", "If they’re smart, they’re using those facilities."),
            ("Emilia", "You think they can make more bees? They can probably make more bees."),
            ("Oviya", "Let’s get within scouting distance as soon as possible. If it’s as bad as we think, we need to stop this as soon as possible."),
            ("Yoshiko", "Oh, this is gonna be a big fight. I can tell!"),
        ],
        CampaignCue::UranusOffensiveBriefing => &[
            ("Oviya", "Bee presence around Uranus is heavy, but not insurmountable. We’re far enough from the blockade that we aren’t expecting reinforcements now."),
            ("Oviya", "Victory should ensure us time to collect more resources for the fleet."),
            ("Samuel", "We aren’t receiving any human signals, but it does look like there’s fighting ahead."),
            ("Yoshiko", "Let’s get in there! And fast!"),
        ],
        CampaignCue::UranusOffensiveBumblebeeSpotted |
        CampaignCue::UranusOffensiveBumblebeeSpottedObject { .. } => &[
            ("Oviya", "Commander! This is a bee ship we haven’t seen before. Be careful; we don’t know what it can do."),
        ],
        CampaignCue::UranusOffensiveBumblebeeHit |
        CampaignCue::UranusOffensiveBumblebeeHitObject { .. } => &[
            ("Samuel", "We just took massive damage from the unknown ship, commander!"),
            ("Yoshiko", "Find a way to take it out!"),
            ("Joey", "That’s not gonna be so easy. Its weapon has a huge range from what I can tell."),
        ],
        CampaignCue::UranusOffensiveBumblebeeDestroyed |
        CampaignCue::UranusOffensiveBumblebeeDestroyedObject { .. } => &[
            ("Samuel", "Good work, commander. That was scary."),
            ("Marco", "I’m sure there will be more later…"),
        ],
        CampaignCue::UranusOffensiveEnding { player_victory: true, has_factory: true } => &[
            ("Wesley", "Your mining vessels are ready for the asteroids, commander. I recommend initiating operations quickly, before more of these bees arrive."),
            ("Alejandra", "I like the way you think! I’m glad somebody else here cares about efficiency."),
            ("Wesley", "Efficiency creates profit, ma’am."),
        ],
        CampaignCue::UranusOffensiveEnding { player_victory: true, has_factory: false } => &[],
        CampaignCue::UranusOffensiveEnding { player_victory: false, .. } => &[
            ("Samuel", "All of our fleet we sent out is down, commander."),
            ("Yoshiko", "We can still take ‘em!"),
            ("Marco", "We can’t risk further casualties, Yoshiko. Keep your head on straight."),
            ("Oviya", "Hold on, we have more bees on our radar! They’re… not coming towards us?"),
            ("Marco", "No rest for the weary…"),
            ("Samuel", "Alright, commander, gather your squads and let's investigate."),
        ],
        CampaignCue::UranusDefensiveBriefing => &[
            ("Samuel", "Our success has bought us some time to collect resources around Uranus. There will likely be reinforcements called on from the bees we just fought, though. Take care."),
        ],
        CampaignCue::UranusDefensiveRetreatOpened => &[
            ("Samuel", "Fleet, it's time to regroup and head out! Return to the commander's position immediately."),
        ],
        CampaignCue::UranusDefensiveWave { line, .. } => match line {
            1 => &[("Oviya", "Reinforcements from the remnants of the blockade are incoming.")],
            2 => &[("Yoshiko", "More bees! Let’s give ‘em hell!")],
            3 => &[("Marco", "Even more ships. Commander, I trust you’ll know when to exit.")],
            4 => &[("Joey", "More bees? What in tarnation? Where are they coming from?")],
            5 => &[("Oviya", "We've found more bee ships, inbound to our location.")],
            6 => &[("Samuel", "Another wave of ships!")],
            7 => &[("Wesley", "More of those… bees? Don’t risk our profit margins. You’ll receive a bill from Jensen if you lose any Factories.")],
            8 => &[("Oviya", "We're seeing more reinforcements from a different direction, now. It could be their main fleet. Things are going to get tough from here.")],
            9 => &[("Fritz", "Ahaha! We have more bees come to meet the light! That’s right, Dee, this one’s for you!")],
            10 => &[("Alejandra", "More wrinkles in our plans approaching. I trust you can sort them out, commander.")],
            11 => &[("Emilia", "Oh! Uh- is this thing on? Commander! There’s more bees! Get 'em!")],
            _ => &[],
        },
        CampaignCue::UranusDefensiveEnding { last_ship_retreated, player_victory } => {
            const RETREATED: &[(&str, &str)] = &[
                ("Samuel", "That was close! Let's get out of here."),
                ("Oviya", "Hold on, we have more bees on our radar! They’re… not coming towards us?"),
                ("Marco", "No rest for the weary…"),
                ("Samuel", "Alright, commander, gather your squads and let's investigate."),
            ];
            const DEFEATED: &[(&str, &str)] = &[
                ("Samuel", "We've lost the last ship we sent out, commander. It’s time to regroup."),
                ("Oviya", "Hold on, we have more bees on our radar! They’re… not coming towards us?"),
                ("Marco", "No rest for the weary…"),
                ("Samuel", "Alright, commander, gather your squads and let's investigate."),
            ];
            if player_victory { RETREATED } else if last_ship_retreated { RETREATED }
            else { DEFEATED }
        },
        CampaignCue::MinesweeperBriefing => &[
            ("Samuel", "We need to clear out the debris surrounding Titania to give our new friends an exit path. Bee patrols have also been spotted around the area, trying to make sure nothing gets in or out."),
        ],
        CampaignCue::FireTankSpotted { .. } => &[
            ("Alejandra", "Commander, that's one of the explosives."),
            ("Emilia", "You can tell it's a bomb cuz we put a big blinky light on it!"),
            ("Marco", "Can we please remove her from this frequency?"),
            ("Alejandra", "No. As I was saying, Commander, that's one of the bombs."),
            ("Joey", "If we detonate it, it should be able to clear out the debris and cut a path straight to the surface."),
            ("Oviya", "It will also alert the bee patrols."),
            ("Alejandra", "Your fleet's automatic targeting systems won't see it, so you'll have to fire manually and precisely. Once the debris has been jettisoned, we can begin evacuating the base."),
            ("Joey", "Should we be worried about stray debris hitting your base?"),
            ("Alejandra", "The explosives should be powerful enough to disintegrate any debris. Ah. Yes, don't fly too closely."),
            ("Marco", "They're powerful enough to what?"),
            ("Emilia", "She said they were experimental!"),
        ],
        CampaignCue::FireTankDestroyed { .. } => &[
            ("Yoshiko", "Woohoo! Now this is fun!"),
            ("Emilia", "Aww man, I wish I could see."),
            ("Marco", "Stay focused. We're still fighting out here."),
            ("Alejandra", "If the bees weren't alerted to your presence already, they will be now. Stay vigilant."),
        ],
        CampaignCue::MinesweeperVictory => &[
            ("Alejandra", "Excellent work, Commander. We'll begin the evacuation process immediately."),
            ("Oviya", "This fight alerted the bees on Uranus's surface."),
            ("Marco", "Fantastic..."),
            ("Samuel", "Looks like we need to cover their exit, commander."),
            ("Yoshiko", "Stay frosty, everyone!"),
        ],
        CampaignCue::MinesweeperDefeat => &[
            ("Samuel", "We can't clear the bees out, commander."),
            ("Oviya", "More from Uranus's surface have been alerted to our presence as well."),
            ("Alejandra", "What do you propose we do, then?"),
            ("Emilia", "We're gonna die..."),
            ("Alejandra", "None of that, Emilia."),
            ("Yoshiko", "We can still attempt an evacuation, but it'll be risky."),
            ("Marco", "Too risky."),
            ("Samuel", "Don't worry, ma'am, we will get you out."),
            ("Marco", "...Don't make promises you can't keep, son."),
            ("Samuel", "Lives are at stake! Commander, what do we do?"),
        ],
        CampaignCue::BeenocularsBriefing { under_heavy_fire } => {
            const BRIEFING: &[(&str, &str)] = &[
            ("Samuel", "Commander, we have to defend Titania's base long enough for all of their personnel to escape the surface."),
            ("Alejandra", "Our personnel are preparing for evacuation. Rebooting base systems now."),
            ("Emilia", "I'm gonna get A.M.I.!"),
            ("Alejandra", "Em- ugh, she's already run off."),
            ("Yoshiko", "Amy?"),
            ("Alejandra", "A.M.I. She's a strategy AI our team was developing for military applications."),
            ("Joey", "Sounds mighty helpful. Is there a problem with that?"),
            ("Alejandra", "It will consume a considerable amount of time to transfer her to a portable device. Time that I don't surmise we have."),
            ("Samuel", "We'll do our best, ma'am."),
            ("Marco", "If this goes sideways, make damn sure that child is ready to leave on our orders."),
            ("Alejandra", "Affirmative. Good luck, commander."),
            ("Alejandra", "We're already under heavy fire. You have your work cut out for you, but we'll focus our efforts on an expedient evacuation."),
            ];
            let count = BRIEFING.len() - usize::from(!under_heavy_fire);
            &BRIEFING[..count]
        },
        CampaignCue::BeenocularsUpload(UploadMilestone::Ten) => &[
            ("Alejandra", "Upload is at ten percent, commander."),
            ("Oviya", "The bees are definitely starting to take notice!"),
            ("Marco", "Keep your wits about you, team."),
        ],
        CampaignCue::BeenocularsUpload(UploadMilestone::TwentyFour) => &[
            ("Emilia", "Upload's at twenty four percent!"),
            ("Alejandra", "Why would you not wait until twenty five? It's a good fraction of one hundred."),
            ("Yoshiko", "It's turning into a real fight out here!"),
        ],
        CampaignCue::BeenocularsUpload(UploadMilestone::Fifty) => &[
            ("Alejandra", "Fifty percent, now, commander."),
            ("Emilia", "You're doing awesome! Keep it up!"),
            ("Marco", "Don't get too comfortable now."),
        ],
        CampaignCue::BeenocularsUpload(UploadMilestone::SeventyFive) => &[
            ("Emilia", "Seventy fo-"),
            ("Alejandra", "Seventy five percent."),
            ("Marco", "Things are getting dicey out here. That AI better be worth the trouble."),
        ],
        CampaignCue::BeenocularsUpload(UploadMilestone::Ninety) => &[
            ("Alejandra", "Upload is at ninety percent, commander. You are doing an excellent job out there."),
            ("Joey", "Just another day, ma'am."),
        ],
        CampaignCue::BeenocularsVictory => &[
            ("Alejandra", "A.M.I. is fully uploaded, commander. We are engaging the ship's liftoff now."),
            ("Emilia", "Let's go! You guys are the real deal!"),
        ],
        CampaignCue::BeenocularsDefeat => &[
            ("Samuel", "Commander is calling a retreat!"),
            ("Emilia", "But-"),
            ("Alejandra", "Emilia, no. We are leaving now."),
            ("Emilia", "Sorry..."),
            ("Alejandra", "We'll join your formation shortly, commander."),
        ],
        // Source Pluto4BluerPastures[1..13] introduces the first actual
        // civilian-defense mission. Keep its casualty/fleet survival guidance
        // with the real five-minute HumanTarget and reinforcement schedule;
        // no separate tutorial simulation, timer or staged enemy is created.
        CampaignCue::PlutoEvacuationBriefing { .. } => &[
            // Original line 0 was spoken in the prior mission's travel
            // preparation, not repeated inside Pluto4BluerPastures.
            ("Samuel", "Commander, these… What do we call the mysterious alien fleet, anyway?"),
            ("Oviya", "They do look like Bees. We can call them that."),
            ("Joey", "Let’s just call ‘em that. It’s easier than U.F.O.s. or ‘mysterious alien fleet.’"),
            ("Samuel", "Um, right, whatever they are, they’re still coming. In order to evacuate the Pluto base, we have to keep the Bees from reaching the surface."),
            ("Samuel", "If they get to that point, we’re going to start losing people and ships before they can lift off."),
            ("Samuel", "This is a full emergency order, so personnel have to be on space-ready vessels within 5 minutes. As soon as we have the fleet ready to leave, we’ll evacuate out of here at full speed."),
            ("Yoshiko", "We’ve got this, commander! Dreadnoughts standing by."),
            ("Marco", "Gunships at the ready."),
            ("Joey", "Frigates ready to go!"),
            ("Oviya", "I’ve got the Scouts mapping an escape route."),
            ("Yoshiko", "Let's take out as many as we can on our way out! That’ll show 'em!"),
            ("Marco", "Don’t be risky with our fleet’s lives, Yoshiko. Destroy enemy ships where we can safely. That’s the only way we’ll get through this."),
            // The source's optional pre-battle tips stay in the same cue
            // so the local campaign-tip preference can skip them without
            // changing the story dialogue or host briefing sequence.
            ("Samuel", "Ships lost in a campaign battle are permanently lost. Your surviving fleet will carry on, but if your entire fleet is destroyed, the campaign will end."),
            ("Samuel", "The Bees have finite resources, too. Every enemy ship you destroy reduces the invasion forces available later, while ships left alive can return in a later mission."),
            ("Samuel", "For this evacuation, each group of personnel saved strengthens your future fleet. Preserve your ships, defend the surface, and thin the invasion as much as you can."),
        ],
        // Original PlutoLines_BluerPastures[14..18]. Each is released
        // only by its corresponding live physical weapon/contact event.
        CampaignCue::PlutoEvacuationSplitterShot |
        CampaignCue::PlutoEvacuationSplitterShotBy { .. } => &[
            ("Joey", "That ship's blasts are splitting up on impact. Don't group yer ships up near it."),
        ],
        CampaignCue::PlutoEvacuationYellowJacketHit |
        CampaignCue::PlutoEvacuationYellowJacketHitBy { .. } => &[
            ("Yoshiko", "So those are suicide ships! Don't let them near any of our ships."),
            ("Samuel", "I hope they aren't manned…"),
            ("Marco", "This is a war, boy, worry about it later."),
        ],
        CampaignCue::PlutoEvacuationComplete { shield_health: 0, .. } => &[
            ("Samuel", "Comms with the surface went down, commander."),
            ("Marco", "They're a lost cause. Get out of here, now."),
            ("Samuel", "But-"),
            ("Yoshiko", "He's right, Sam. We can't lose everyone."),
        ],
        CampaignCue::PlutoEvacuationComplete { shield_health, shield_max, .. }
            if shield_health == shield_max => &[
            ("Samuel", "Incredible work, commander! We didn't lose anyone in the evacuation."),
            ("Marco", "Impressive."),
        ],
        CampaignCue::PlutoEvacuationComplete { personnel_saved, .. }
            if personnel_saved > 0 => &[
            ("Samuel", "All personnel are ready to leave."),
            ("Oviya", "Go quickly! They're closing in on our escape route!"),
            ("Samuel", "Right!"),
            ("Marco", "Get moving, people!"),
        ],
        CampaignCue::PlutoEvacuationComplete { .. } => &[
            ("Samuel", "Comms with the surface went down, commander."),
            ("Marco", "They're a lost cause. Get out of here, now."),
        ],
        // Source Neptune1SeizeTheMeans: the first six lines are the
        // post-arrival briefing, followed by actual battle outcome lines.
        // Successful rescue then opens the authentic 31-line Factory story;
        // defeat bypasses the mining chapter entirely.
        CampaignCue::NeptuneSeizeBriefing => &[
            ("Samuel", "Commander, we’re getting an emergency signal from somewhere on Neptune."),
            ("???", "-day, Mayd- this is an emerg- enem- facility dest- need evac-"),
            ("Samuel", "It’s very faint, but it’s clear we need to go help."),
            ("Oviya", "It looks like the bees are gathered around ore-rich asteroids around the planet. Scouts are reporting the mining facility on the surface is flattened."),
            ("Joey", "There’s an underground bunker beneath the facility. I’m darn sure that’s where your signal’s coming from."),
            ("Marco", "Let’s clear out those bees so we can land safely."),
        ],
        CampaignCue::NeptuneSeizeVictory => &[
            ("Samuel", "Great work, commander. We can check the facility now."),
            ("Samuel", "Commander, we’ve rescued the mining personnel from their bunker. Their leader has come to speak with you."),
            ("Wesley", "I’m no leader. That would be my manager, Derek. I’m simply the regional head of the accounting department for Jensen Industries."),
            ("Joey", "Same as always."),
            ("Wesley", "Ah, greetings, Joey."),
            ("Joey", "Howdy. Where’s Derek, then?"),
            ("Wesley", "Derek is no longer with us. He didn’t make it to the bunker in time. I’ve been the de facto leader for the remaining Jensen personnel."),
            ("Samuel", "Then why did you say-"),
            ("Joey", "Don’t bother. Wesley, tell us what we need to know for this war against the Bees."),
            ("Wesley", "Bees? Is that what’s attacking us? I was not aware they had the biology to survive in space. They’re hardly surviving on Earth any longer, due to-"),
            ("Marco", "They’re not bees."),
            ("Joey", "They just look like ‘em. Easier to call ‘em that."),
            ("Wesley", "Ah. Right. Of course. Well, these… bees quickly disposed of our contracted defense team and started bombing the surface."),
            ("Wesley", "The emergency code was sent, and we all attempted to secure ourselves in the underground bunker. Not everyone made it."),
            ("Marco", "Great. So we have an accountant-"),
            ("Wesley", "Regional head of the accounting department."),
            ("Marco", "..."),
            ("Marco", "We have that and a bunch of miners, then? This isn’t really helping our chances."),
            ("Wesley", "Well, um, we do have a line of prototype Factory ships, capable of mining ore-rich asteroids, as well as personnel trained to man them."),
            ("Joey", "And plenty of those asteroids nearby. Well, I’ll be, Wesley, this really is helpful."),
            ("Wesley", "They are property of Jensen Corporation, and all personnel including myself are on their payroll. I’m sure we can reach some sort of agreement for their use, perhaps a loan."),
            ("Wesley", "But of course, these ships are the intellectual property of Jensen, so I can’t have any of you stealing these plans."),
            ("Samuel", "We don’t have any way to contact Jensen Corporation, Wesley."),
            ("Wesley", "Well, that is unfortunate. I do need approval from a home office manager before I-"),
            ("Yoshiko", "How many punches does it take to get him to shut up?"),
            ("Joey", "I dunno, you’ll have to just try until he quiets down."),
            ("Wesley", "N-nw, now, I’m sure w-we don’t have to resort to such… b-barbaric means! We’re all adults here!"),
            ("Yoshiko", "I'm thinking at least a dozen. Six to the nose and six to the stomach."),
            ("Wesley", "Ahh! Please don’t engage in a physical altercation, it’s far from necessary! Please, use the Factories however you please! We can negotiate fair compensation once we’ve made contact with my superiors."),
            ("Joey", "There ya go, commander. Factory ships at your disposal."),
            ("Samuel", "Thank you, Wesley."),
            ("Wesley", "Yes, of course, just leave my nose intact, please. It’s my best feature."),
        ],
        CampaignCue::NeptuneSeizeDefeat => &[
            ("Samuel", "We’ve lost all the squads we sent out, commander. There’s no safe way onto Neptune."),
            ("Marco", "There’s not much time to hang around here. The closest United Fleet base is on Uranus."),
            ("Marco", "We can find help there. Those people in the mining facility will just have to hang on a bit longer until others can come back."),
            ("Oviya", "Scouts are reporting a bee blockade between here and Uranus. We’ll have to break it."),
        ],
        CampaignCue::NeptunePressingForwardBriefing => &[
            ("Samuel", "It's time to break through this blockade, commander. Use everything at your disposal."),
        ],
        CampaignCue::NeptunePressingForwardVictory => &[
            ("Samuel", "Great work, commander! We're free to travel to Uranus."),
            ("Marco", "That was a tough fight, commander, you did well."),
            ("Yoshiko", "We showed those bee losers who the real fighters are!"),
            ("Oviya", "Don't get too cocky now, Yoshiko. Let's focus on what's next."),
        ],
        CampaignCue::NeptunePressingForwardDefeat { has_factory: false } => &[
            ("Samuel", "Commander, we've lost contact with all our forces. What do we do now? The bees from Pluto are catching up."),
            ("Oviya", "The fight diverted forces from elsewhere in the blockade. We can escape if we move quickly!"),
            ("Samuel", "Full speed ahead!"),
        ],
        CampaignCue::NeptunePressingForwardDefeat { has_factory: true } => &[
            ("Samuel", "Commander, we've lost contact with all our forces. What do we do now? The bees from Pluto are catching up."),
            ("Oviya", "The fight diverted forces from elsewhere in the blockade. We can escape if we move quickly!"),
            ("Marco", "Those Factories are slow and defenseless. Leave them behind."),
            ("Wesley", "Now hold on a second! Those ships have already proven lots of shareholder val-"),
            ("Yoshiko", "He's right, Wes, if they can't fight and they can't move they won't make it!"),
            ("Oviya", "Agreed. Now move!"),
            ("Samuel", "Full speed ahead!"),
        ],
    }
}

/// Filter the original Pluto III lieutenant introduction by the real
/// surviving player FleetShip classes after career restoration. Presentation
/// never copies or mutates the campaign mission owner.
pub(crate) fn displayed_lines(cue: CampaignCue) ->
    impl Iterator<Item = (&'static str, &'static str)>
{
    lines(cue).iter().copied().filter(move |(speaker, line)| match cue {
        CampaignCue::PlutoPushbackBriefing { speaker_mask } => {
            let bit = match *speaker {
                "Oviya" => 0,
                "Joey" => 1,
                "Marco" => 2,
                "Yoshiko" => 3,
                _ => return true,
            };
            (speaker_mask & (1_u8 << bit)) != 0
        }
        CampaignCue::PlutoEvacuationBriefing { speaker_mask } => {
            // Only original Pluto4BluerPastures lines 7..10 depend on
            // available classes. The other lines from these same officers
            // are unconditional; filtering an entire speaker would drop
            // the original encounter and safety briefing.
            let bit = match *speaker {
                "Yoshiko" if *line == "We’ve got this, commander! Dreadnoughts standing by." => 3,
                "Marco" if *line == "Gunships at the ready." => 2,
                "Joey" if *line == "Frigates ready to go!" => 1,
                "Oviya" if *line == "I’ve got the Scouts mapping an escape route." => 0,
                _ => return true,
            };
            (speaker_mask & (1_u8 << bit)) != 0
        }
        _ => true,
    })
}

pub(crate) fn line_count(cue: CampaignCue) -> usize {
    displayed_lines(cue).count()
}

/// Pluto II offers Scout selection as soon as Samuel finishes speaking.
pub(crate) fn briefing_line_count(cue: CampaignCue) -> usize {
    match cue {
        CampaignCue::PlutoReinforcementsBriefing => 1,
        cue if cue.is_briefing() => line_count(cue),
        _ => 0,
    }
}

pub(crate) fn supports_carrier_tutorial(cue: CampaignCue) -> bool {
    matches!(cue, CampaignCue::UranusOffensiveBriefing |
        CampaignCue::UranusDefensiveBriefing | CampaignCue::UranusNewThreatBriefing)
}

#[cfg(feature = "client")]
const CARRIER_TUTORIAL_LINES: &[(&str, &str)] = &[
    ("Emilia", "Alright, commander, you need to know how the carrier works!"),
    ("Alejandra", "Yes, it is a complex vessel. The Carrier itself cannot engage in combat."),
    ("Emilia", "But the Drone shoots stuff! And the Striker explodes stuff!"),
    ("Alejandra", "More or less. Drones will operate much like the other fleet types you’re used to. Strikers function a bit differently. If you- Emilia, wake up."),
    ("Emilia", "Ah! Right, so the strikers have to drop their bombs! Don’t worry about it being space, they’re magnetic. But the magnets only engage once they release the bombs. The mechanism behind that is really neat, because it-"),
    ("Alejandra", "Emilia, stay on task."),
    ("Emilia", "Right, right. Anyway, your strikers will have to get to their target to drop off their payload, so keep in mind that they need a target. It’s a very simple program, so they won’t automatically attack anything."),
    ("Alejandra", "Their effective range is nonexistent."),
    ("Emilia", "And then after that, they can’t attack anything else until they get a new payload at the Carrier."),
    ("Alejandra", "The Carrier will always be ready to restock your Strikers, and they will seek a reload after dropping their payload automatically."),
    ("Emilia", "Now go get ‘em!"),
    ("", "To use the Strikers, simply right click on a target squad. The Strikers will fly towards their targets, drop their bombs, and return to the Carrier to reload. Right click anywhere else to move them and cancel the bombing run."),
];

#[cfg(feature = "client")]
#[derive(Clone, Copy)]
pub(crate) struct CampaignPages {
    pub cue: CampaignCue,
    pub carrier_tutorial: bool,
}

#[cfg(feature = "client")]
impl CampaignPages {
    pub fn count(self) -> usize {
        line_count(self.cue) + self.carrier_count()
    }

    pub fn carrier_count(self) -> usize {
        if self.carrier_tutorial { CARRIER_TUTORIAL_LINES.len() } else { 0 }
    }

    pub fn carrier_start(self) -> usize { line_count(self.cue) }

    pub fn line(self, index: usize, commander_name: Option<&str>) ->
        Option<(&'static str, std::borrow::Cow<'static, str>)>
    {
        if self.carrier_tutorial && index >= self.carrier_start() {
            return CARRIER_TUTORIAL_LINES.get(index - self.carrier_start())
                .copied().map(|(speaker, line)| (speaker, line.into()));
        }
        let (speaker, line) = visible_line(self.cue, index)?;
        // Unity interpolates ConfigData.UserProgressData.PlayerName into
        // PlutoLines_Anomaly and its later High Command order. Keep the
        // authored fallback for profiles without a saved commander name.
        if let Some(name) = commander_name.filter(|name| !name.is_empty()) {
            use bees_gameplay::campaign_dialogue::CampaignCue as Cue;
            let personalized = match (self.cue, index) {
                (Cue::PlutoAnomalyBriefing, 0)
                    if line == "Good morning, Commander! I brought your coffee." =>
                    Some(format!("Good morning, Commander {name}! I brought your coffee.")),
                (Cue::PlutoAnomalyGunshipContact, 4) |
                (Cue::PlutoAnomalyGunshipArrived, 5)
                    if line == "Commander, we have received reports of an alien vessel in Pluto airspace. We cannot allow it to infiltrate our territory. Shoot it down." =>
                    Some(format!("Commander {name}, we have received reports of an alien vessel in Pluto airspace. We cannot allow it to infiltrate our territory. Shoot it down.")),
                _ => None,
            };
            if let Some(line) = personalized { return Some((speaker, line.into())); }
        }
        Some((speaker, line.into()))
    }

    pub fn tooltip_end(self, index: usize) -> Option<usize> {
        if self.carrier_tutorial && index == self.count() - 1 {
            return Some(self.count());
        }
        campaign_tooltip_end(self.cue, index)
    }

    pub fn skip(self, index: usize) -> usize {
        self.tooltip_end(index).unwrap_or_else(|| {
            if !self.carrier_tutorial || index >= self.count() - 1 { self.count() }
            else if index < self.carrier_start() { self.carrier_start() }
            else { self.count() - 1 }
        })
    }
}

#[cfg(feature = "client")]
pub(crate) fn fleet_practice_cursor(
    phase: Option<bees_gameplay::campaign_dialogue::PlutoFleetPractice>, cursor: usize,
) -> usize {
    use bees_gameplay::campaign_dialogue::PlutoFleetPractice;
    match phase {
        Some(PlutoFleetPractice::Active) => cursor.clamp(1, 4),
        Some(PlutoFleetPractice::Complete) => cursor.max(5),
        _ => cursor,
    }
}

#[cfg(feature = "client")]
pub(crate) fn fleet_practice_transition(
    phase: Option<bees_gameplay::campaign_dialogue::PlutoFleetPractice>,
    cursor: usize, advance: bool, close: bool, show_tooltips: bool,
) -> Option<bees_gameplay::campaign_dialogue::PlutoFleetPractice> {
    use bees_gameplay::campaign_dialogue::PlutoFleetPractice;
    match phase {
        Some(PlutoFleetPractice::Pending) if cursor == 0 && show_tooltips && advance && !close =>
            Some(PlutoFleetPractice::Active),
        Some(PlutoFleetPractice::Active) if close || !show_tooltips || (cursor == 4 && advance) =>
            Some(PlutoFleetPractice::Complete),
        _ => None,
    }
}

/// Keep the canonical cursor and cue acknowledgment intact when hiding
/// optional instructional lines embedded in a story section.
#[cfg(feature = "client")]
pub(crate) fn skip_disabled_tooltip_lines(
    cue: CampaignCue, index: usize, show_tooltips: bool,
) -> usize {
    if show_tooltips { index } else { campaign_tooltip_end(cue, index).unwrap_or(index) }
}

/// The exclusive end of the optional pages at this cursor. Both
/// clients keep the authored story cursor and play its dialogue afterward.
#[cfg(feature = "client")]
pub(crate) fn campaign_tooltip_end(cue: CampaignCue, index: usize) -> Option<usize> {
    match cue {
        CampaignCue::PlutoReinforcementsBriefing if index == 1 => Some(2),
        CampaignCue::PlutoReinforcementsScoutSelected if index < 5 => Some(5),
        // Pluto IV appends the three fleet/casualty tips after its story
        // briefing. Keep them in the authored cue when tips are enabled,
        // and skip their whole tail when the player's setting is off.
        CampaignCue::PlutoEvacuationBriefing { .. }
            if index >= line_count(cue).saturating_sub(3) => Some(line_count(cue)),
        // Neptune II's source creates its mining and withdrawal tooltips
        // before releasing player control and starting the 120-second wave clock.
        CampaignCue::NeptuneProductionBriefing if index >= line_count(cue) - 2 =>
            Some(index + 1),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlutoControlTipFocus {
    Tactics,
    Squads,
}

#[cfg(feature = "client")]
pub(crate) fn pluto_control_tip_focus(cue: CampaignCue, index: usize) -> Option<PlutoControlTipFocus> {
    match (cue, index) {
        (CampaignCue::PlutoReinforcementsScoutSelected, 0) => Some(PlutoControlTipFocus::Tactics),
        (CampaignCue::PlutoReinforcementsScoutSelected, 1..=4) => Some(PlutoControlTipFocus::Squads),
        _ => None,
    }
}

#[cfg(feature = "client")]
pub(super) fn draw_campaign_tooltip(
    pixels: &mut [u32], stride: usize, field_width: usize,
    message: &str, index: usize, end: usize,
) {
    use super::text;
    if stride == 0 || field_width > stride || field_width < 100 { return; }
    let height = pixels.len() / stride;
    let bottom = height.saturating_sub(173);
    let panel_width = field_width.saturating_sub(32).min(470);
    let left = (field_width - panel_width) / 2;
    let line_height = text::HEIGHT + 4;
    let mut lines = [""; 5];
    let mut count = 0;
    let mut rest = message;
    for line in &mut lines {
        if rest.is_empty() { break; }
        let fit = text::fit(rest, panel_width - 24);
        if fit.is_empty() { break; }
        let take = if fit.len() == rest.len() { fit.len() }
            else { fit.rfind(' ').filter(|&offset| offset != 0).unwrap_or(fit.len()) };
        *line = &rest[..take];
        rest = rest[take..].trim_start();
        count += 1;
    }
    let panel_height = (count + 2) * line_height + 16;
    let Some(top) = bottom.checked_sub(panel_height) else { return; };
    for y in top..bottom {
        pixels[y * stride + left..y * stride + left + panel_width]
            .fill(if y < top + 2 { 0xdce25f } else { 0x172b3b });
    }
    let heading = if end == 2 { "SELECT THE SCOUT".to_owned() }
        else { format!("SQUAD CONTROLS  {}/{}", index + 1, end) };
    text::draw_at(pixels, stride, left + 12, top + 7, &heading, 1, [220, 226, 95]);
    for (row, line) in lines[..count].iter().enumerate() {
        text::draw_at(pixels, stride, left + 12, top + 7 + (row + 1) * line_height,
            line, 1, [239, 247, 255]);
    }
    let footer = if index + 1 < end { "L next tip   K close tips" } else { "L or K close tip" };
    text::draw_at(pixels, stride, left + 12, top + 9 + (count + 1) * line_height,
        footer, 1, [155, 178, 206]);
}

/// DialogueManager.TypeLine reveals one visible character per 0.02
/// presentation seconds and alternates the source chat portrait every
/// six visible characters. This is UI-only; campaign cue progress,
/// simulation, and remote player decisions use their existing clocks.
pub(crate) fn revealed_dialogue_text(
    message: &str, elapsed_seconds: f32,
) -> (&str, bool) {
    let count = (elapsed_seconds.max(0.0) * 50.0)
        .floor().max(0.0) as usize;
    let byte_end = message.char_indices().nth(count)
        .map_or(message.len(), |(offset, _)| offset);
    let talking = byte_end < message.len() && (count / 6) % 2 == 1;
    (&message[..byte_end], talking)
}

pub(crate) fn visible_line(cue: CampaignCue, index: usize) ->
    Option<(&'static str, &'static str)>
{
    displayed_lines(cue).nth(index)
}

/// Hold the source's non-speaking Pluto closing lines on the existing
/// presentation clock without advancing the physical Level.
pub(crate) fn pause_seconds(cue: CampaignCue, visible_index: usize) -> Option<f32> {
    match (cue, visible_index) {
        (CampaignCue::PlutoAnomalyVictory, 5) => Some(2.0),
        (CampaignCue::PlutoAnomalyVictory | CampaignCue::PlutoPushbackVictory |
            CampaignCue::PlutoPushbackDefeat, 7) => Some(1.0),
        _ => None,
    }
}

// Original LevelIntro travel dialogue, separate from in-battle cues.
// The authored Titania-to-Uranus middle exchange exists only if A.M.I.
// survived the committed Beenoculars outcome.
/// The source LevelIntro mission briefing, shown before fleet preparation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
pub enum NativeCampaignPreparation {
    #[serde(rename = "pluto_reinforcements")]
    PlutoReinforcements,
    #[serde(rename = "pluto_pushback")]
    PlutoPushback,
    #[serde(rename = "pluto_bluer_pastures")]
    PlutoBluerPastures,
    #[serde(rename = "neptune_seize_means")]
    NeptuneSeizeMeans,
    #[serde(rename = "neptune_of_production")]
    NeptuneProduction,
    #[serde(rename = "neptune_pressing_forward")]
    NeptunePressingForward,
    #[serde(rename = "titania_minesweeper")]
    TitaniaMinesweeper,
    #[serde(rename = "titania_beenoculars")]
    TitaniaBeenoculars,
    #[serde(rename = "uranus_on_the_offensive")]
    UranusOffensive,
    #[serde(rename = "uranus_on_the_defensive")]
    UranusDefensive,
    #[serde(rename = "uranus_new_threat")]
    UranusNewThreat,
}

impl NativeCampaignPreparation {
    fn title(self) -> &'static str {
        match self {
            Self::PlutoReinforcements => "Reinforcements",
            Self::PlutoPushback => "Pushback",
            Self::PlutoBluerPastures => "Bluer Pastures",
            Self::NeptuneSeizeMeans => "Seize the Means",
            Self::NeptuneProduction => "Of Production",
            Self::NeptunePressingForward => "Pressing Forward",
            Self::TitaniaMinesweeper => "Minesweeper",
            Self::TitaniaBeenoculars => "Beenoculars",
            Self::UranusOffensive => "On the Offensive",
            Self::UranusDefensive => "On the Defensive",
            Self::UranusNewThreat => "A New Threat",
        }
    }

    fn lines(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::PlutoReinforcements => &[
                ("Samuel", "We've been caught off guard by the strange alien fleet cutting our communications. Only our patrol ships are ready for combat for the moment, but we have sent orders to the rest."),
                ("Samuel", "Commander, you need to engage in this fight with the patrol ships and buy time for the rest of the fleet to mobilize."),
            ],
            Self::PlutoPushback => &[
                ("Samuel", "With the full force of Pluto's fleet and the cover of some floating space junk coming our way, we're going to try and push back the assault from these aliens."),
            ],
            Self::PlutoBluerPastures => &[
                ("Samuel", "Scouts are reporting overwhelming reinforcements from the enemy. We can't defeat them, but we have to try and buy enough time for those on the planet to evacuate."),
            ],
            Self::NeptuneSeizeMeans => &[
                ("Samuel", "We're approaching Neptune to see if we can gather any allies there."),
                ("Samuel", "The scout team has reported movement, but were unable to determine if it's friendly or not. We'll just have to find out."),
            ],
            Self::NeptuneProduction => &[
                ("Samuel", "Scouts are reporting the bee forces on all sides. Their fleet from Pluto is catching up, and they've already established a blockade between here and Uranus."),
                ("Samuel", "Now that we have Factories, we can gather resources from the same asteroids the bees were defending. That'll give us a fighting chance against the blockade, but we need to be quick."),
            ],
            Self::NeptunePressingForward => &[
                ("Samuel", "It's time to break through this blockade, commander. Use everything at your disposal."),
            ],
            Self::TitaniaMinesweeper => &[
                ("Samuel", "We need to clear out the debris surrounding Titania to give our new friends an exit path. Bee patrols have also been spotted around the area, trying to make sure nothing gets in or out."),
            ],
            Self::TitaniaBeenoculars => &[
                ("Samuel", "Commander, we have to defend Titania's base long enough for all of their personnel to escape the surface."),
            ],
            Self::UranusOffensive => &[
                ("Samuel", "There is still fighting around Uranus, another resource-rich area. If we take the bees down, we can bolster our own fleet with resources and personnel."),
                ("Samuel", "Radars are jammed in the area, so we'll need to rely on our Scouts for vision."),
            ],
            Self::UranusDefensive => &[
                ("Samuel", "Our success has bought us some time to collect resources around Uranus. There will likely be reinforcements called on from the bees we just fought, though. Take care."),
            ],
            Self::UranusNewThreat => &[
                ("Samuel", "We need to check out a grouping of bees further out from Uranus. They're moving... very slowly."),
            ],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeCampaignIntermission {
    ChallengeStarted,
    ChallengeCompleted,
    LostCampaign,
    PlutoToNeptune,
    NeptuneToTitania,
    TitaniaToUranus { ami_survived: bool },
    Preparation(NativeCampaignPreparation),
}

const CHALLENGE_COMPLETED: &[(&str, &str)] = &[
    ("Challenge", "Congratulations! You've finished the Challenge Mode!"),
];

const STARTED_CHALLENGE_MODE: &[(&str, &str)] = &[
    ("A.M.I.", "Welcome to Challenge Mode, Commander!"),
    ("A.M.I.", "This simulation works a little differently from Campaign Mode. First of all, you start out with a set amount of ships that decreases as you lose them. You won’t be able to construct additional ships for your fleet."),
    ("A.M.I.", "Secondly, you only advance onto the next level when you beat the current level. If you fail, you lose your ships, but the Bees are as strong as before."),
    ("A.M.I.", "The goal is to make it as far as possible before you run out of ships. As the name implies, Challenge Mode will challenge your strategic and leadership skills, so use this opportunity to sharpen your abilities. Good luck Commander!"),
];

const LOST_CAMPAIGN: &[(&str, &str)] = &[
    ("Samuel", "Commander! We have no ships left that can fight!"),
];

const PLUTO_TO_NEPTUNE: &[(&str, &str)] = &[
    ("Samuel", "What do we do now? Those... bees outnumber us."),
    ("Marco", "Heavily."),
    ("Yoshiko", "That doesn't mean we lose!"),
    ("Joey", "But it's a heck of a lot harder."),
    ("Marco", "And I'm not going into a fight like that unless I absolutely have to."),
    ("Oviya", "What we need is allies."),
    ("Samuel", "Just because interplanetary comms are cut off doesn't mean others aren't still out there... right?"),
    ("Yoshiko", "They couldn't have destroyed all the United Fleet. It's the finest military presence in the solar system!"),
    ("Marco", "The only military presence in the solar system. Until now. And we don't know how many more bees there are."),
    ("Samuel", "There's no way they could take Mars... or even Earth."),
    ("Marco", "No way to know."),
    ("Oviya", "The next closest human settlement is Neptune. Commander, I recommend we go there."),
    ("Samuel", "There might be survivors!"),
    ("Joey", "It's just a Jensen mining facility, so we won't find any more United Fleet help. But we can help anyone that's sticking it out."),
    ("Samuel", "And they could have a way to make more ships for our fleet!"),
    ("Joey", "If there's still anything left there."),
    ("Oviya", "It's our best option right now. If Neptune is wiped out, then we move on."),
    ("Joey", "And if it's not, we have to deal with Wesley..."),
];

const NEPTUNE_TO_TITANIA: &[(&str, &str)] = &[
    ("Samuel", "Commander, I've been reviewing the colonies and bases throughout the solar system. While there is a small UF outpost on Uranus proper, there's also a research and engineering base on one of its moons, Titania. We should be able to find allies here."),
    ("Marco", "If there's anyone left."),
    ("Samuel", "If- yeah, if... I'm just trying to think through our options."),
    ("Oviya", "Titania is en route to Uranus. I'll have some scouts look ahead and see if there's anything worth stopping for."),
    ("Yoshiko", "You think the nerds on Titania might have cool new weapons we can use?"),
    ("Samuel", "Nerds?"),
    ("Yoshiko", "Yeah, you said it's a research and... whatever base. I love those nerds."),
    ("Joey", "Ha! We could probably use some more nerds on our side. Even one other person who understands how explosives work."),
    ("Yoshiko", "Just cuz I blew up one frigate-"),
    ("Marco", "Can we focus, please?"),
    ("Oviya", "Scouts are reporting Titania base looks evacuated. No damage, but no signals either. And lots of bee patrols."),
    ("Samuel", "Wait a minute, we're getting a request right now! Let me put them on..."),
    ("Alejandra", "Hello? Do you read me?"),
    ("Samuel", "Loud and clear, ma'am."),
    ("Alejandra", "Ah, good. This is Alejandra Vasquez, research and engineering wing, regional commander and research lead for United Fleet Titania."),
    ("Emilia", "Ohhhh, who are they?"),
    ("Alejandra", "Emilia, please. We saw other United Fleet vessels around our base. I presume those belong to your contingent?"),
    ("Oviya", "Yes, that was my scout team. We thought your base was abandoned, though."),
    ("Emilia", "We need help!"),
    ("Alejandra", "I was getting there, Emilia."),
    ("Emilia", "We can't get off the base right now!"),
    ("Alejandra", "That is correct. The initial assault of these unidentified aliens targeted the surface of Uranus, primarily. They were swiftly dismantled. We sent a signal on the emergency frequency, as is protocol, but they detected us. Their attack was more than we could handle, and we had no response from the fleet. We're only alive because of Emilia's father."),
    ("Samuel", "What did he do?"),
    ("Alejandra", "I... don't wish to discuss it in current company."),
    ("Emilia", "He blew up the weapons bay to surround the base in junk and experimental explosives."),
    ("Samuel", "What's so bad about saying that?"),
    ("Alejandra", "Philip is... No longer with us."),
    ("Samuel", "Oh- oh, I'm so sorry...."),
    ("Emilia", "It's fine... he's... he saved us."),
    ("Alejandra", "Precisely. His selfless act is the only reason we're alive. If it weren't for that, the bee patrols around us would have decimated us days ago. But ironically, it is now the reason we are stuck."),
    ("Emilia", "You can help us! You have fighting ships! And we have a carrier to help too!"),
    ("Yoshiko", "Oh, what's a carrier?"),
    ("Emilia", "It's this awesome ship my dad designed. It has a bunch of little robot controlled ships. We call 'em drones and strikers, and they can-"),
    ("Alejandra", "Please, Emilia, I'd love to discuss the details of Philip's designs, but we don't have the time right now. To abbreviate this conversation, would your fleet be able to assist in our attempt to extricate our staff and their families from this moon? The prototypal carrier is our only military vessel at the moment."),
    ("Emilia", "Right! We're running out of food and batteries!"),
    ("Samuel", "Of course we can help. We're already pretty experienced bee fighters."),
    ("Alejandra", "Bees?"),
    ("Samuel", "Erm... yes, that's what we're calling the aliens."),
    ("Alejandra", "Yes, I do suppose they bear some resemblance to the endangered species. Fascinating observation."),
    ("Emilia", "I like that name! Stupid bees! Yeah, it feels good to say."),
    ("Marco", "Quit wasting time."),
    ("Samuel", "Right. Commander, what are your orders?"),
];

const TITANIA_TO_URANUS_START: &[(&str, &str)] = &[
    ("Alejandra", "Commander, my thanks again for your assistance in our predicament. I hope we can prove our value to your fleet shortly."),
    ("Emilia", "We've got a carrier!"),
];

const TITANIA_TO_URANUS_AMI: &[(&str, &str)] = &[
    ("AMI", "And you will have whatever assistance I can offer in your upcoming battles."),
    ("Yoshiko", "Oh, hey red lady. What, uh.. Exactly is your assistance?"),
    ("AMI", "I can make improvements to your codex with strategy suggestions based on our observations and battles with the various bee vessels. Additionally, my predictive routines should assist in knowing what enemy vessels to expect in your battles as you are preparing."),
    ("Yoshiko", "That's... insanely cool!"),
    ("AMI", "Why thank you. If I could blush, I assure you I would be."),
    ("Emilia", "My dad and Alejandra both worked a lot on her. I think she's awesome!"),
    ("Joey", "She's impressive. Looks like we've got ourselves a mighty fine pair of Bee-noculars."),
    ("AMI", "Ha! That is quite clever."),
    ("Emilia", "Wow, Marco, I didn't know eyes could roll that far."),
    ("Marco", "I've got lots of practice..."),
];

const TITANIA_TO_URANUS_END: &[(&str, &str)] = &[
    ("Alejandra", "Furthermore, if you have the means of production, we also have the blueprints for the carrier. Producing more should help alleviate the pressures on your manpower."),
    ("Emilia", "Yeah, it's all robots driving the little ships!"),
    ("Alejandra", "And perhaps I can help some with organizing your efforts, as well. I've noticed a distinct lack of organization amongst you. For example, your command ship isn't even in proper formation with the rest-"),
    ("Marco", "That's not what we need help with. Maybe use your smarts for some battle tactics and weapons."),
    ("Emilia", "Yeah! Let's take those stupid bees down! Uranus is under new management! Er- well, I guess old management. We're taking the new management down. Yeah!"),
    ("Samuel", "The first way sounds cooler, though."),
    ("Emilia", "Yeah!"),
    ("Marco", "Are we sure this is an improvement?"),
    ("Oviya", "Commander, we need to keep moving. My scouts are reporting there may be some United Fleet stragglers around Uranus that need our help."),
    ("Samuel", "Let's go, then!"),
];

impl NativeCampaignIntermission {
    pub fn title(self) -> &'static str {
        match self {
            Self::ChallengeStarted => "Challenge Mode",
            Self::ChallengeCompleted => "Challenge Mode Completed!",
            Self::LostCampaign => "Campaign Lost",
            Self::PlutoToNeptune => "Pluto to Neptune",
            Self::NeptuneToTitania => "Neptune to Titania",
            Self::TitaniaToUranus { .. } => "Titania to Uranus",
            Self::Preparation(preparation) => preparation.title(),
        }
    }

    pub(crate) fn lines(self) -> impl Iterator<Item = (&'static str, &'static str)> {
        let (first, middle, last) = match self {
            Self::ChallengeStarted => (STARTED_CHALLENGE_MODE, &[][..], &[][..]),
            Self::ChallengeCompleted => (CHALLENGE_COMPLETED, &[][..], &[][..]),
            Self::LostCampaign => (LOST_CAMPAIGN, &[][..], &[][..]),
            Self::PlutoToNeptune => (PLUTO_TO_NEPTUNE, &[][..], &[][..]),
            Self::NeptuneToTitania => (NEPTUNE_TO_TITANIA, &[][..], &[][..]),
            Self::Preparation(preparation) => (preparation.lines(), &[][..], &[][..]),
            Self::TitaniaToUranus { ami_survived } => (
                TITANIA_TO_URANUS_START,
                if ami_survived { TITANIA_TO_URANUS_AMI } else { &[][..] },
                TITANIA_TO_URANUS_END,
            ),
        };
        first.iter().chain(middle).chain(last).copied()
    }
}
