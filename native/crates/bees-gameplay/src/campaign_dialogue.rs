//! Authored campaign dialogue driven by the shared Level state.

use bees_sim::{
    combat_world::CombatWorld,
    episode_terminal::SurvivalStatus,
    map_object::MapObjectKind,
    geometry::Vec2,
};
use serde::{Deserialize, Serialize};

/// Titania II's authored defended base, player deployment focus, and camera.
pub const TITANIA_II_CENTER: Vec2 = Vec2::new(-32.0, 55.0);

fn is_false(value: &bool) -> bool { !value }

fn factory_available(
    authored_at_start: bool, reserve: Option<bool>, player_side: i32,
    world: &CombatWorld,
) -> bool {
    let Some(has_reserve) = reserve else { return authored_at_start };
    has_reserve || world.ships().iter().any(|ship|
        ship.side == player_side &&
        ship.ship_type == bees_sim::combat_world::MINING_FACTORY_TYPE &&
        world.ship_fleet_identity(ship.entity_id).is_some_and(|id| id > 0) &&
        !ship.vitals.is_dead()
    )
}

fn cruiser_available(
    authored_at_start: bool, reserve: Option<bool>, player_side: i32,
    world: &CombatWorld,
) -> bool {
    let Some(has_reserve) = reserve else { return authored_at_start };
    has_reserve || world.ships().iter().any(|ship|
        ship.side == player_side && ship.ship_type == 6 &&
        world.ship_fleet_identity(ship.entity_id).is_some_and(|id| id > 0) &&
        !ship.vitals.is_dead()
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CampaignDialogueSpec {
    /// Pluto I's real scout notices the authored Honeybee through the
    /// original 60-unit temporary ProximityCollider, not a map timer.
    PlutoAnomaly {
        player_side: i32, scout_id: i64, honeybee_id: i64,
        gunship_id: i64,
        #[serde(default, skip_serializing_if = "is_false")]
        withdrawal_before_report: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        gunship_briefing_after_entry: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        gunship_contact_briefing: bool,
    },
    /// Original Pluto II: the first real Scout must be selected before
    /// the campaign permits the rest of the fleet and the Bee encounter.
    PlutoReinforcements { player_side: i32, scout_id: i64 },
    TitaniaMinesweeper { player_side: i32 },
    TitaniaBeenoculars {
        player_side: i32,
        #[serde(default)]
        under_heavy_fire: bool,
    },
    /// Pluto III's introduction includes only officers whose real
    /// player-side ship classes are present after career fleet restoration.
    /// Bits: Scout, Frigate, Gunship, Dreadnought.
    PlutoPushback { player_side: i32, speaker_mask: u8 },
    /// Source Neptune 3 ending branches on Factory ownership after combat,
    /// including owned reserves outside the deployed roster.
    NeptunePressingForward {
        player_side: i32, has_factory: bool,
        /// Whether an owned Factory is held in reserve outside this battle.
        /// None preserves the source-ownership snapshot for older run files.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_factory_reserve: Option<bool>,
    },
    /// Source Neptune I awards five unassigned Factory fleet hulls on a
    /// real military victory; the native career ledger owns those grants.
    NeptuneSeizeMeans { player_side: i32 },
    /// Neptune II's real mining withdrawal and escalating source waves.
    NeptuneProduction {
        player_side: i32,
        #[serde(default, skip_serializing_if = "is_false")]
        automatic_withdrawal: bool,
    },
    PlutoEvacuation {
        player_side: i32, protected_ship_id: i64,
        /// The source Pluto IV officer roll call depends on actually
        /// deployed surviving Scouts/Frigates/Gunships/Dreadnoughts.
        #[serde(default)]
        speaker_mask: u8,
    },
    /// Source Uranus III protects exactly three real Barge hulls.
    UranusNewThreat {
        player_side: i32, barges: [i64; 3], has_cruiser: bool,
        /// Source Uranus III checks CurrentShips when the ending plays.
        /// This tracks owned reserves separately from deployed hulls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_cruiser_reserve: Option<bool>,
    },
    /// Source Uranus II: survive six timed Bee waves, mine and withdraw
    /// the fleet at any point using the genuine physical retreat zone.
    UranusDefensive {
        player_side: i32, has_cruiser: bool, met_scientists: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        automatic_withdrawal: bool,
    },
    /// Uranus I source encounter: only the named Bumblebee can trigger
    /// discovery, damage warning and follow-up casualty dialogue.
    UranusOffensive {
        player_side: i32, bumblebee_id: i64, has_factory: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_factory_reserve: Option<bool>,
    },
}

impl CampaignDialogueSpec {
    /// Stable authored objective identity for campaign progression and
    /// presentation. Consumers must not infer this from a scene name.
    pub fn objective_kind(self) -> CampaignObjectiveKind {
        match self {
            Self::PlutoAnomaly { .. } => CampaignObjectiveKind::PlutoAnomaly,
            Self::PlutoReinforcements { .. } => CampaignObjectiveKind::PlutoReinforcements,
            Self::TitaniaMinesweeper { .. } => CampaignObjectiveKind::TitaniaMinesweeper,
            Self::TitaniaBeenoculars { .. } => CampaignObjectiveKind::TitaniaBeenoculars,
            Self::PlutoPushback { .. } => CampaignObjectiveKind::PlutoPushback,
            Self::NeptunePressingForward { .. } => CampaignObjectiveKind::NeptunePressingForward,
            Self::NeptuneSeizeMeans { .. } => CampaignObjectiveKind::NeptuneSeizeMeans,
            Self::NeptuneProduction { .. } => CampaignObjectiveKind::NeptuneProduction,
            Self::PlutoEvacuation { .. } => CampaignObjectiveKind::PlutoEvacuation,
            Self::UranusNewThreat { .. } => CampaignObjectiveKind::UranusNewThreat,
            Self::UranusDefensive { .. } => CampaignObjectiveKind::UranusDefensive,
            Self::UranusOffensive { .. } => CampaignObjectiveKind::UranusOffensive,
        }
    }

    /// Older native runs record an explicit retreat order. Keep those
    /// runs replayable while matching the briefing-created source zones
    /// for newly authored Neptune II and Uranus II campaigns.
    pub fn withdrawal_requires_player_activation(self) -> Option<bool> {
        match self {
            Self::NeptuneProduction { automatic_withdrawal, .. } |
            Self::UranusDefensive { automatic_withdrawal, .. } => Some(!automatic_withdrawal),
            _ => None,
        }
    }

    pub fn player_side(self) -> i32 {
        match self {
            Self::PlutoAnomaly { player_side, .. } |
            Self::PlutoReinforcements { player_side, .. } |
            Self::TitaniaMinesweeper { player_side } |
            Self::TitaniaBeenoculars { player_side, .. } |
            Self::PlutoPushback { player_side, .. } |
            Self::NeptunePressingForward { player_side, .. } |
            Self::NeptuneSeizeMeans { player_side } |
            Self::NeptuneProduction { player_side, .. } |
            Self::PlutoEvacuation { player_side, .. } |
            Self::UranusNewThreat { player_side, .. } |
            Self::UranusDefensive { player_side, .. } |
            Self::UranusOffensive { player_side, .. } => player_side,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UploadMilestone {
    Ten,
    TwentyFour,
    Fifty,
    SeventyFive,
    Ninety,
}

impl UploadMilestone {
    const ORDERED: [Self; 5] = [Self::Ten, Self::TwentyFour, Self::Fifty, Self::SeventyFive, Self::Ninety];

    pub fn percent(self) -> u8 {
        match self {
            Self::Ten => 10,
            Self::TwentyFour => 24,
            Self::Fifty => 50,
            Self::SeventyFive => 75,
            Self::Ninety => 90,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CampaignCue {
    PlutoAnomalyBriefing,
    PlutoAnomalyHoneybeeSpotted,
    PlutoAnomalyScoutWithdrawing,
    PlutoAnomalyScoutReport,
    /// The player completed the Scout report; existing source-authored
    /// deferred Gunship squads may now enter the same physical World.
    PlutoAnomalyScoutReportComplete,
    PlutoAnomalyGunshipArrived,
    PlutoAnomalyGunshipApproaching,
    PlutoAnomalyGunshipContact,
    PlutoAnomalyGunshipBriefingComplete,
    PlutoAnomalyHoneybeeDestroyed,
    PlutoAnomalyVictory,
    PlutoAnomalyDefeat,
    PlutoReinforcementsBriefing,
    PlutoReinforcementsScoutSelected,
    PlutoReinforcementsCombatReady,
    PlutoReinforcementsVictory,
    PlutoReinforcementsDefeat,
    MinesweeperBriefing,
    FireTankSpotted { object_id: i64 },
    FireTankDestroyed { object_id: i64 },
    MinesweeperVictory,
    MinesweeperDefeat,
    BeenocularsBriefing { under_heavy_fire: bool },
    BeenocularsUpload(UploadMilestone),
    BeenocularsVictory,
    BeenocularsDefeat,
    PlutoPushbackBriefing { speaker_mask: u8 },
    PlutoPushbackCombatReady,
    PlutoPushbackVictory,
    PlutoPushbackDefeat,
    NeptunePressingForwardBriefing,
    NeptunePressingForwardVictory,
    NeptunePressingForwardDefeat { has_factory: bool },
    NeptuneSeizeBriefing,
    NeptuneSeizeVictory,
    NeptuneSeizeDefeat,
    NeptuneProductionBriefing,
    NeptuneProductionRetreatOpened,
    NeptuneProductionWave { number: u32, line: u8 },
    NeptuneProductionEnding { last_ship_retreated: bool, player_victory: bool },
    PlutoEvacuationBriefing { speaker_mask: u8 },
    /// Original Pluto IV combat callouts come from actual Leafcutter
    /// SplitterShot creation and YellowJacket ship contact, respectively.
    PlutoEvacuationSplitterShot,
    PlutoEvacuationSplitterShotBy { ship_id: i64, slot: u8, projectile_id: i64 },
    PlutoEvacuationYellowJacketHit,
    PlutoEvacuationYellowJacketHitBy { ship_id: i64, target_id: i64 },
    PlutoEvacuationComplete { personnel_saved: u32, shield_health: i32, shield_max: i32 },
    UranusNewThreatBriefing,
    UranusNewThreatBargeLost,
    UranusNewThreatBargeCharged,
    UranusNewThreatBargeLostObject { object_id: i64 },
    UranusNewThreatBargeChargedObject { object_id: i64 },
    UranusNewThreatReinforcements,
    UranusNewThreatEnding { barges_survived: bool, has_cruiser: bool },
    UranusDefensiveBriefing,
    UranusDefensiveRetreatOpened,
    /// Source six physical reinforcement announcements, in arrival order.
    UranusDefensiveWave { number: u8, line: u8 },
    UranusDefensiveEnding { last_ship_retreated: bool, player_victory: bool },
    UranusOffensiveBriefing,
    UranusOffensiveBumblebeeSpotted,
    UranusOffensiveBumblebeeHit,
    UranusOffensiveBumblebeeDestroyed,
    /// Identity-bearing Uranus I encounter cues. The legacy unit variants
    /// remain readable for existing checkpoints and older authored runs.
    UranusOffensiveBumblebeeSpottedObject { object_id: i64 },
    UranusOffensiveBumblebeeHitObject { object_id: i64 },
    UranusOffensiveBumblebeeDestroyedObject { object_id: i64 },
    UranusOffensiveEnding { has_factory: bool, player_victory: bool },
}

impl CampaignCue {
    pub fn is_level_intro(self) -> bool {
        matches!(self, Self::PlutoAnomalyBriefing |
            Self::PlutoReinforcementsBriefing |
            Self::MinesweeperBriefing | Self::BeenocularsBriefing { .. } |
            Self::PlutoPushbackBriefing { .. } |
            Self::NeptunePressingForwardBriefing | Self::NeptuneSeizeBriefing |
            Self::PlutoEvacuationBriefing { .. } | Self::NeptuneProductionBriefing |
            Self::UranusNewThreatBriefing | Self::UranusDefensiveBriefing |
            Self::UranusOffensiveBriefing)
    }

    pub fn is_briefing(self) -> bool {
        self.is_level_intro() || matches!(self, Self::PlutoAnomalyHoneybeeSpotted |
            Self::PlutoAnomalyScoutReport | Self::PlutoAnomalyGunshipArrived |
            Self::PlutoAnomalyGunshipContact | Self::PlutoReinforcementsScoutSelected)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlutoFleetPractice {
    #[default]
    Pending,
    Active,
    Complete,
}

impl PlutoFleetPractice {
    fn is_pending(&self) -> bool { *self == Self::Pending }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum DialogueMode {
    PlutoAnomaly {
        scout_id: i64, honeybee_id: i64, gunship_id: i64,
        spotted: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        scout_moved_from_start: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        withdrawal_before_report: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        gunship_briefing_after_entry: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        gunship_contact_briefing: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        scout_report_started: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        scout_withdrawal_arrived: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scout_alarm_until_tick: Option<u64>,
        #[serde(default)]
        report_completed: bool,
        #[serde(default)]
        gunship_arrived: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        gunship_contact_reached: bool,
        #[serde(default)]
        gunship_briefed: bool,
        honeybee_destroyed: bool,
    },
    PlutoReinforcements {
        scout_id: i64,
        scout_selected: bool,
        selection_reported: bool,
        combat_released: bool,
        #[serde(default, skip_serializing_if = "PlutoFleetPractice::is_pending")]
        fleet_practice: PlutoFleetPractice,
    },
    Minesweeper { tracked_tank: Option<i64> },
    Beenoculars { under_heavy_fire: bool, next_milestone: usize },
    PlutoPushback {
        speaker_mask: u8,
        #[serde(default)]
        combat_released: bool,
    },
    NeptunePressingForward {
        has_factory: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_factory_reserve: Option<bool>,
    },
    NeptuneSeizeMeans,
    NeptuneProduction {
        waves_reported: u32,
        #[serde(default)] retreat_reported: bool,
    },
    PlutoEvacuation {
        protected_ship_id: i64,
        #[serde(default)] speaker_mask: u8,
        #[serde(default)] splitter_seen: bool,
        #[serde(default)] splitter_reported: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        splitter_projectile: Option<(i64, u8, i64)>,
        #[serde(default)] yellow_jacket_contact_seen: bool,
        #[serde(default)] yellow_jacket_contact_reported: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        yellow_jacket_contact: Option<(i64, i64)>,
    },
    UranusNewThreat {
        barges: [i64; 3], has_cruiser: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_cruiser_reserve: Option<bool>,
        loss_reported: bool, charge_observed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lost_barge_id: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        charge_object_id: Option<i64>,
        charge_reported: bool,
        reinforcement_reported: bool,
    },
    UranusDefensive {
        has_cruiser: bool, met_scientists: bool,
        waves_reported: u8,
        #[serde(default)] retreat_reported: bool,
    },
    UranusOffensive {
        bumblebee_id: i64, has_factory: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        has_factory_reserve: Option<bool>,
        discovered: bool, hit_seen: bool, hit_reported: bool, destroyed_reported: bool,
    },
}

/// Exact authored campaign progress at the shared fixed-step recovery
/// boundary. The outbox delivering cues is owned by the Level event
/// processor; recovering this state alone must not re-emit old cues.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignDialogueCheckpoint {
    schema_version: u32,
    player_side: i32,
    mode: DialogueMode,
    cue: CampaignCue,
    sequence: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CampaignDialogueRestoreError {
    InvalidVersion,
    WrongStory,
    InvalidProgress,
}

pub struct CampaignDialogue {
    player_side: i32,
    mode: DialogueMode,
    cue: CampaignCue,
    sequence: u32,
}

/// Read-only public mission identity, derived from the one campaign
/// state machine. This is not another objective/lifecycle owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignObjectiveKind {
    PlutoAnomaly,
    PlutoReinforcements,
    PlutoPushback,
    PlutoEvacuation,
    NeptuneSeizeMeans,
    NeptuneProduction,
    NeptunePressingForward,
    TitaniaMinesweeper,
    TitaniaBeenoculars,
    UranusOffensive,
    UranusDefensive,
    UranusNewThreat,
}

impl CampaignDialogue {
    /// Source Pluto I turns the tactical panel on after Tom's gunship
    /// briefing. Keep the authored transition in checkpointed campaign
    /// state so a save/load and later mission cues preserve it.
    pub fn tactical_panel_unlocked(&self) -> bool {
        matches!(self.mode, DialogueMode::PlutoAnomaly { gunship_briefed: true, .. })
    }

    pub fn objective_kind(&self) -> Option<CampaignObjectiveKind> {
        // Every authored campaign mode has a public mission identity.
        // The single dialogue state machine remains the owner of that
        // identity; client/host presentation must not infer it from the
        // scene, the current cue, or a duplicate mission registry.
        Some(match self.mode {
            DialogueMode::PlutoAnomaly { .. } => CampaignObjectiveKind::PlutoAnomaly,
            DialogueMode::PlutoReinforcements { .. } => CampaignObjectiveKind::PlutoReinforcements,
            DialogueMode::PlutoPushback { .. } => CampaignObjectiveKind::PlutoPushback,
            DialogueMode::PlutoEvacuation { .. } => CampaignObjectiveKind::PlutoEvacuation,
            DialogueMode::NeptuneSeizeMeans => CampaignObjectiveKind::NeptuneSeizeMeans,
            DialogueMode::NeptuneProduction { .. } => CampaignObjectiveKind::NeptuneProduction,
            DialogueMode::NeptunePressingForward { .. } => CampaignObjectiveKind::NeptunePressingForward,
            DialogueMode::Minesweeper { .. } => CampaignObjectiveKind::TitaniaMinesweeper,
            DialogueMode::Beenoculars { .. } => CampaignObjectiveKind::TitaniaBeenoculars,
            DialogueMode::UranusOffensive { .. } => CampaignObjectiveKind::UranusOffensive,
            DialogueMode::UranusDefensive { .. } => CampaignObjectiveKind::UranusDefensive,
            DialogueMode::UranusNewThreat { .. } => CampaignObjectiveKind::UranusNewThreat,
        })
    }

    pub fn new(spec: CampaignDialogueSpec) -> Self {
        let (mode, cue) = match spec {
            CampaignDialogueSpec::PlutoAnomaly {
                scout_id, honeybee_id, gunship_id, withdrawal_before_report,
                gunship_briefing_after_entry, gunship_contact_briefing, ..
            } => (
                DialogueMode::PlutoAnomaly {
                    scout_id, honeybee_id, gunship_id, withdrawal_before_report,
                    gunship_briefing_after_entry, gunship_contact_briefing,
                    spotted: false, scout_moved_from_start: false,
                    scout_report_started: false, scout_withdrawal_arrived: false,
                    scout_alarm_until_tick: None, report_completed: false, gunship_arrived: false, gunship_contact_reached: false,
                    gunship_briefed: false,
                    honeybee_destroyed: false,
                },
                CampaignCue::PlutoAnomalyBriefing,
            ),
            CampaignDialogueSpec::PlutoReinforcements { scout_id, .. } => (
                DialogueMode::PlutoReinforcements {
                    scout_id, scout_selected: false,
                    selection_reported: false, combat_released: false,
                    fleet_practice: PlutoFleetPractice::Pending,
                },
                CampaignCue::PlutoReinforcementsBriefing,
            ),
            CampaignDialogueSpec::TitaniaMinesweeper { .. } => (
                DialogueMode::Minesweeper { tracked_tank: None },
                CampaignCue::MinesweeperBriefing,
            ),
            CampaignDialogueSpec::TitaniaBeenoculars { under_heavy_fire, .. } => (
                DialogueMode::Beenoculars { under_heavy_fire, next_milestone: 0 },
                CampaignCue::BeenocularsBriefing { under_heavy_fire },
            ),
            CampaignDialogueSpec::PlutoPushback { speaker_mask, .. } => (
                DialogueMode::PlutoPushback { speaker_mask, combat_released: false },
                CampaignCue::PlutoPushbackBriefing { speaker_mask },
            ),
            CampaignDialogueSpec::NeptunePressingForward {
                has_factory, has_factory_reserve, ..
            } => (
                DialogueMode::NeptunePressingForward { has_factory, has_factory_reserve },
                CampaignCue::NeptunePressingForwardBriefing,
            ),
            CampaignDialogueSpec::NeptuneSeizeMeans { .. } => (
                DialogueMode::NeptuneSeizeMeans,
                CampaignCue::NeptuneSeizeBriefing,
            ),
            CampaignDialogueSpec::NeptuneProduction { .. } => (
                DialogueMode::NeptuneProduction {
                    waves_reported: 0, retreat_reported: false,
                },
                CampaignCue::NeptuneProductionBriefing,
            ),
            CampaignDialogueSpec::PlutoEvacuation {
                protected_ship_id, speaker_mask, ..
            } => (
                DialogueMode::PlutoEvacuation {
                    protected_ship_id, speaker_mask,
                    splitter_seen: false, splitter_reported: false,
                    splitter_projectile: None,
                    yellow_jacket_contact_seen: false, yellow_jacket_contact_reported: false,
                    yellow_jacket_contact: None,
                },
                CampaignCue::PlutoEvacuationBriefing { speaker_mask },
            ),
            CampaignDialogueSpec::UranusNewThreat {
                barges, has_cruiser, has_cruiser_reserve, ..
            } => (
                DialogueMode::UranusNewThreat {
                    barges, has_cruiser, has_cruiser_reserve, loss_reported: false,
                    charge_observed: false, lost_barge_id: None,
                    charge_object_id: None,
                    charge_reported: false,
                    reinforcement_reported: false,
                },
                CampaignCue::UranusNewThreatBriefing,
            ),
            CampaignDialogueSpec::UranusDefensive {
                has_cruiser, met_scientists, ..
            } => (
                DialogueMode::UranusDefensive {
                    has_cruiser, met_scientists, waves_reported: 0,
                    retreat_reported: false,
                },
                CampaignCue::UranusDefensiveBriefing,
            ),
            CampaignDialogueSpec::UranusOffensive {
                bumblebee_id, has_factory, has_factory_reserve, ..
            } => (
                DialogueMode::UranusOffensive {
                    bumblebee_id, has_factory, has_factory_reserve, discovered: false,
                    hit_seen: false, hit_reported: false, destroyed_reported: false,
                },
                CampaignCue::UranusOffensiveBriefing,
            ),
        };
        Self { player_side: spec.player_side(), mode, cue, sequence: 0 }
    }

    pub fn current(&self) -> (u32, CampaignCue) { (self.sequence, self.cue) }

    /// Pluto I's camera tracks the live Scout during the sighting and
    /// Tom during his Gunship briefing. The next story cue releases it.
    pub fn camera_subject(&self) -> Option<i64> {
        match (self.mode, self.cue) {
            (DialogueMode::PlutoAnomaly { gunship_id, gunship_briefing_after_entry: true, .. },
                CampaignCue::PlutoAnomalyScoutReportComplete) => Some(gunship_id),
            (DialogueMode::PlutoAnomaly { scout_id, .. },
                CampaignCue::PlutoAnomalyHoneybeeSpotted | CampaignCue::PlutoAnomalyScoutWithdrawing |
                CampaignCue::PlutoAnomalyScoutReportComplete) =>
                Some(scout_id),
            (DialogueMode::PlutoAnomaly { gunship_id, .. },
                CampaignCue::PlutoAnomalyGunshipArrived | CampaignCue::PlutoAnomalyGunshipApproaching |
                CampaignCue::PlutoAnomalyGunshipContact) =>
                Some(gunship_id),
            _ => None,
        }
    }

    pub fn allows_surrender(&self) -> bool {
        // Both authored Pluto openings hide surrender for the entire mission.
        !matches!(self.mode,
            DialogueMode::PlutoAnomaly { .. } | DialogueMode::PlutoReinforcements { .. })
    }

    pub fn checkpoint(&self) -> CampaignDialogueCheckpoint {
        CampaignDialogueCheckpoint {
            schema_version: 1,
            player_side: self.player_side,
            mode: self.mode,
            cue: self.cue,
            sequence: self.sequence,
        }
    }

    /// Preflight a complete dialogue restore without changing the running
    /// story. The caller commits it only after every other Level owner has
    /// accepted the same checkpoint. Already-delivered cues stay delivered.
    pub fn prepare_restore(
        &self, checkpoint: CampaignDialogueCheckpoint,
    ) -> Result<Self, CampaignDialogueRestoreError> {
        let CampaignDialogueCheckpoint {
            schema_version, player_side, mut mode, cue, sequence,
        } = checkpoint;
        if schema_version != 1 {
            return Err(CampaignDialogueRestoreError::InvalidVersion);
        }
        let same_authored_story = match (&mode, &self.mode) {
            (DialogueMode::PlutoAnomaly {
                scout_id: a, honeybee_id: b, gunship_id: e, withdrawal_before_report: saved,
                gunship_briefing_after_entry: saved_gunship, gunship_contact_briefing: saved_contact, ..
            }, DialogueMode::PlutoAnomaly {
                scout_id: c, honeybee_id: d, gunship_id: f, withdrawal_before_report: authored,
                gunship_briefing_after_entry: authored_gunship,
                gunship_contact_briefing: authored_contact, ..
            }) => a == c && b == d && e == f && saved == authored &&
                saved_gunship == authored_gunship && saved_contact == authored_contact,
            (DialogueMode::PlutoReinforcements { scout_id: a, .. },
                DialogueMode::PlutoReinforcements { scout_id: b, .. }) => a == b,
            (DialogueMode::Minesweeper { .. }, DialogueMode::Minesweeper { .. }) =>
                true,
            (DialogueMode::Beenoculars { under_heavy_fire: saved, .. },
                DialogueMode::Beenoculars { under_heavy_fire: authored, .. }) =>
                saved == authored,
            (DialogueMode::PlutoPushback { speaker_mask: saved, .. },
                DialogueMode::PlutoPushback { speaker_mask: authored, .. }) =>
                saved == authored,
            (DialogueMode::NeptunePressingForward {
                has_factory: saved, has_factory_reserve: saved_reserve,
            }, DialogueMode::NeptunePressingForward {
                has_factory: authored, has_factory_reserve: authored_reserve,
            }) => saved == authored &&
                (saved_reserve.is_none() || saved_reserve == authored_reserve),
            (DialogueMode::NeptuneSeizeMeans, DialogueMode::NeptuneSeizeMeans) =>
                true,
            (DialogueMode::NeptuneProduction { .. },
                DialogueMode::NeptuneProduction { .. }) => true,
            (DialogueMode::PlutoEvacuation {
                protected_ship_id: saved, speaker_mask: saved_mask, ..
            }, DialogueMode::PlutoEvacuation {
                protected_ship_id: authored, speaker_mask: authored_mask, ..
            }) => saved == authored && saved_mask == authored_mask,
            (DialogueMode::UranusNewThreat {
                barges: saved, has_cruiser: saved_cruiser,
                has_cruiser_reserve: saved_reserve, ..
            }, DialogueMode::UranusNewThreat {
                barges: authored, has_cruiser: authored_cruiser,
                has_cruiser_reserve: authored_reserve, ..
            }) => saved == authored && saved_cruiser == authored_cruiser &&
                (saved_reserve.is_none() || saved_reserve == authored_reserve),
            (DialogueMode::UranusDefensive {
                has_cruiser: old_cruiser, met_scientists: old_scientists, ..
            }, DialogueMode::UranusDefensive {
                has_cruiser: new_cruiser, met_scientists: new_scientists, ..
            }) => old_cruiser == new_cruiser && old_scientists == new_scientists,
            (DialogueMode::UranusOffensive {
                bumblebee_id: saved, has_factory: old,
                has_factory_reserve: old_reserve, ..
            }, DialogueMode::UranusOffensive {
                bumblebee_id: authored, has_factory: new,
                has_factory_reserve: new_reserve, ..
            }) => saved == authored && old == new &&
                (old_reserve.is_none() || old_reserve == new_reserve),
            _ => false,
        };
        if player_side != self.player_side || !same_authored_story {
            return Err(CampaignDialogueRestoreError::WrongStory);
        }
        // Older live checkpoints stored only the pre-battle Factory flag.
        // Upgrade them from the exact career projection already used to
        // validate this restored mission, so a later ending sees casualties.
        match (&mut mode, &self.mode) {
            (DialogueMode::NeptunePressingForward { has_factory_reserve: saved, .. },
                DialogueMode::NeptunePressingForward { has_factory_reserve: Some(current), .. })
            | (DialogueMode::UranusOffensive { has_factory_reserve: saved, .. },
                DialogueMode::UranusOffensive { has_factory_reserve: Some(current), .. })
                if saved.is_none() => *saved = Some(*current),
            (DialogueMode::UranusNewThreat { has_cruiser_reserve: saved, .. },
                DialogueMode::UranusNewThreat { has_cruiser_reserve: Some(current), .. })
                if saved.is_none() => *saved = Some(*current),
            _ => {},
        }
        if matches!(mode, DialogueMode::PlutoAnomaly {
            scout_withdrawal_arrived: true, ..
        }) && !matches!(mode, DialogueMode::PlutoAnomaly {
            withdrawal_before_report: true, spotted: true, ..
        }) {
            return Err(CampaignDialogueRestoreError::InvalidProgress);
        }
        if matches!(mode, DialogueMode::PlutoAnomaly { scout_alarm_until_tick: Some(_), .. }) &&
            cue != CampaignCue::PlutoAnomalyScoutWithdrawing
        {
            return Err(CampaignDialogueRestoreError::InvalidProgress);
        }
        if matches!(mode, DialogueMode::PlutoAnomaly { gunship_contact_reached: true, .. }) &&
            !matches!(mode, DialogueMode::PlutoAnomaly {
                gunship_contact_briefing: true, gunship_arrived: true, ..
            })
        {
            return Err(CampaignDialogueRestoreError::InvalidProgress);
        }
        if let DialogueMode::UranusNewThreat {
            barges, loss_reported, lost_barge_id, charge_observed,
            charge_object_id, ..
        } = &mode {
            if lost_barge_id.is_some_and(|id| !barges.contains(&id)) ||
                (lost_barge_id.is_some() && !loss_reported) ||
                charge_object_id.is_some_and(|id| !barges.contains(&id)) ||
                (charge_object_id.is_some() && !charge_observed) {
                return Err(CampaignDialogueRestoreError::InvalidProgress);
            }
        }
        if let DialogueMode::PlutoEvacuation {
            yellow_jacket_contact_seen, yellow_jacket_contact, ..
        } = &mode {
            if yellow_jacket_contact.is_some_and(|(ship_id, target_id)|
                ship_id <= 0 || target_id <= 0 || ship_id == target_id) ||
                (yellow_jacket_contact.is_some() && !yellow_jacket_contact_seen) {
                return Err(CampaignDialogueRestoreError::InvalidProgress);
            }
        }
        if let DialogueMode::PlutoEvacuation {
            splitter_seen, splitter_projectile, ..
        } = &mode {
            if splitter_projectile.is_some_and(|(ship_id, slot, projectile_id)|
                ship_id <= 0 || slot >= 5 || projectile_id <= 0) ||
                (splitter_projectile.is_some() && !splitter_seen) {
                return Err(CampaignDialogueRestoreError::InvalidProgress);
            }
        }
        let valid = match (&mode, cue) {
            (DialogueMode::PlutoAnomaly {
                scout_id, honeybee_id, gunship_id,
                spotted: false, report_completed: false,
                gunship_arrived: false, gunship_briefed: false,
                honeybee_destroyed: false, scout_report_started: false, ..
            }, CampaignCue::PlutoAnomalyBriefing) =>
                *scout_id > 0 && *honeybee_id > 0 && *gunship_id > 0 &&
                scout_id != honeybee_id && scout_id != gunship_id &&
                honeybee_id != gunship_id && sequence == 0,
            (DialogueMode::PlutoAnomaly {
                spotted: true, report_completed: false,
                gunship_arrived: false, gunship_briefed: false,
                honeybee_destroyed: false, withdrawal_before_report, scout_report_started, ..
            }, CampaignCue::PlutoAnomalyHoneybeeSpotted |
                CampaignCue::PlutoAnomalyScoutWithdrawing | CampaignCue::PlutoAnomalyScoutReport) =>
                match cue {
                    CampaignCue::PlutoAnomalyHoneybeeSpotted =>
                        !*withdrawal_before_report && !*scout_report_started && sequence == 1,
                    CampaignCue::PlutoAnomalyScoutWithdrawing =>
                        *withdrawal_before_report && !*scout_report_started && sequence == 1,
                    CampaignCue::PlutoAnomalyScoutReport =>
                        *withdrawal_before_report && *scout_report_started && sequence == 2,
                    _ => false,
                },
            (DialogueMode::PlutoAnomaly {
                spotted: true, report_completed: true,
                gunship_arrived: false, gunship_briefed: false,
                honeybee_destroyed: false, withdrawal_before_report, scout_report_started, ..
            }, CampaignCue::PlutoAnomalyScoutReportComplete) =>
                scout_report_started == withdrawal_before_report &&
                sequence == 2 + u32::from(*scout_report_started),
            (DialogueMode::PlutoAnomaly {
                spotted: true, report_completed: true,
                gunship_arrived: true, gunship_briefed: false,
                honeybee_destroyed: false, withdrawal_before_report, scout_report_started,
                gunship_contact_briefing, gunship_contact_reached, ..
            }, CampaignCue::PlutoAnomalyGunshipArrived | CampaignCue::PlutoAnomalyGunshipApproaching |
                CampaignCue::PlutoAnomalyGunshipContact) =>
                scout_report_started == withdrawal_before_report &&
                match cue {
                    CampaignCue::PlutoAnomalyGunshipArrived =>
                        !*gunship_contact_briefing && !*gunship_contact_reached &&
                        sequence == 3 + u32::from(*scout_report_started),
                    CampaignCue::PlutoAnomalyGunshipApproaching =>
                        *gunship_contact_briefing && !*gunship_contact_reached &&
                        sequence == 3 + u32::from(*scout_report_started),
                    CampaignCue::PlutoAnomalyGunshipContact =>
                        *gunship_contact_briefing && *gunship_contact_reached &&
                        sequence == 4 + u32::from(*scout_report_started),
                    _ => false,
                },
            (DialogueMode::PlutoAnomaly {
                spotted: true, report_completed: true,
                gunship_arrived: true, gunship_briefed: true,
                honeybee_destroyed: false, withdrawal_before_report, scout_report_started, gunship_contact_briefing, gunship_contact_reached, ..
            }, CampaignCue::PlutoAnomalyGunshipBriefingComplete) =>
                scout_report_started == withdrawal_before_report &&
                gunship_contact_reached == gunship_contact_briefing &&
                sequence == 4 + u32::from(*scout_report_started) + u32::from(*gunship_contact_reached),
            (DialogueMode::PlutoAnomaly {
                spotted: true, report_completed: true,
                gunship_arrived: true, gunship_briefed: true,
                honeybee_destroyed: true, withdrawal_before_report, scout_report_started, gunship_contact_briefing, gunship_contact_reached, ..
            }, CampaignCue::PlutoAnomalyHoneybeeDestroyed) =>
                scout_report_started == withdrawal_before_report &&
                gunship_contact_reached == gunship_contact_briefing &&
                sequence == 5 + u32::from(*scout_report_started) + u32::from(*gunship_contact_reached),
            (DialogueMode::PlutoAnomaly {
                scout_id, honeybee_id, gunship_id,
                spotted, report_completed, gunship_arrived,
                gunship_briefed, honeybee_destroyed, withdrawal_before_report,
                scout_report_started, gunship_contact_briefing, gunship_contact_reached, ..
            }, CampaignCue::PlutoAnomalyVictory | CampaignCue::PlutoAnomalyDefeat) =>
                *scout_id > 0 && *honeybee_id > 0 && *gunship_id > 0 &&
                scout_id != honeybee_id && scout_id != gunship_id &&
                honeybee_id != gunship_id &&
                (!*scout_report_started || (*withdrawal_before_report && *spotted)) &&
                (!*report_completed || (*spotted && (!*withdrawal_before_report || *scout_report_started))) &&
                (!*gunship_arrived || *report_completed) &&
                (!*gunship_briefed || (*gunship_arrived &&
                    (!*gunship_contact_briefing || *gunship_contact_reached))) &&
                (!*honeybee_destroyed || *gunship_briefed) &&
                sequence == 1 + u32::from(*spotted) +
                    u32::from(*scout_report_started) + u32::from(*report_completed) +
                    u32::from(*gunship_arrived) + u32::from(*gunship_contact_reached) +
                    u32::from(*gunship_briefed) +
                    u32::from(*honeybee_destroyed),
            (DialogueMode::PlutoReinforcements {
                scout_id, selection_reported: false,
                combat_released: false, fleet_practice: PlutoFleetPractice::Pending, ..
            }, CampaignCue::PlutoReinforcementsBriefing) =>
                *scout_id > 0 && sequence == 0,
            (DialogueMode::PlutoReinforcements {
                scout_id, scout_selected: true,
                selection_reported: true, combat_released: false, ..
            }, CampaignCue::PlutoReinforcementsScoutSelected) =>
                *scout_id > 0 && sequence == 1,
            (DialogueMode::PlutoReinforcements {
                scout_id, scout_selected: true,
                selection_reported: true, combat_released: true, fleet_practice,
            }, CampaignCue::PlutoReinforcementsCombatReady) =>
                *scout_id > 0 && sequence == 2 && *fleet_practice != PlutoFleetPractice::Active,
            (DialogueMode::PlutoReinforcements {
                scout_id, scout_selected, selection_reported, combat_released, fleet_practice,
            }, CampaignCue::PlutoReinforcementsVictory |
                CampaignCue::PlutoReinforcementsDefeat) =>
                *scout_id > 0 &&
                (!*selection_reported || *scout_selected) &&
                (!*combat_released || *selection_reported) &&
                (fleet_practice.is_pending() || *selection_reported) &&
                (!*combat_released || *fleet_practice != PlutoFleetPractice::Active) &&
                sequence == 1 + u32::from(*selection_reported) +
                    u32::from(*combat_released),
            (DialogueMode::Minesweeper { tracked_tank: None },
                CampaignCue::MinesweeperBriefing) => sequence == 0,
            (DialogueMode::Minesweeper { tracked_tank: None },
                CampaignCue::MinesweeperVictory | CampaignCue::MinesweeperDefeat) =>
                sequence == 1,
            (DialogueMode::Minesweeper { tracked_tank: Some(id) },
                CampaignCue::FireTankSpotted { object_id }) =>
                *id > 0 && *id == object_id && sequence == 1,
            (DialogueMode::Minesweeper { tracked_tank: Some(id) },
                CampaignCue::FireTankDestroyed { object_id }) =>
                *id > 0 && *id == object_id && sequence == 2,
            (DialogueMode::Minesweeper { tracked_tank: Some(id) },
                CampaignCue::MinesweeperVictory | CampaignCue::MinesweeperDefeat) =>
                *id > 0 && (2..=3).contains(&sequence),
            (DialogueMode::Beenoculars {
                under_heavy_fire: authored, next_milestone: 0,
            }, CampaignCue::BeenocularsBriefing { under_heavy_fire }) =>
                sequence == 0 && *authored == under_heavy_fire,
            (DialogueMode::Beenoculars { next_milestone, .. },
                CampaignCue::BeenocularsUpload(milestone)) =>
                *next_milestone > 0 &&
                UploadMilestone::ORDERED.get(*next_milestone - 1) == Some(&milestone) &&
                sequence as usize == *next_milestone,
            (DialogueMode::Beenoculars { next_milestone, .. },
                CampaignCue::BeenocularsVictory | CampaignCue::BeenocularsDefeat) =>
                *next_milestone <= UploadMilestone::ORDERED.len() &&
                sequence as usize == *next_milestone + 1,
            (DialogueMode::PlutoPushback { speaker_mask: authored, combat_released: false },
                CampaignCue::PlutoPushbackBriefing { speaker_mask }) =>
                sequence == 0 && *authored == speaker_mask && speaker_mask <= 0b1111,
            (DialogueMode::PlutoPushback { speaker_mask: authored, combat_released: true },
                CampaignCue::PlutoPushbackCombatReady) =>
                sequence == 1 && *authored <= 0b1111,
            (DialogueMode::PlutoPushback { speaker_mask, combat_released: true },
                CampaignCue::PlutoPushbackVictory | CampaignCue::PlutoPushbackDefeat) =>
                sequence == 2 && *speaker_mask <= 0b1111,
            (DialogueMode::NeptuneProduction {
                waves_reported: 0, retreat_reported: false,
            }, CampaignCue::NeptuneProductionBriefing) => sequence == 0,
            (DialogueMode::NeptuneProduction {
                waves_reported, retreat_reported: true,
            }, CampaignCue::NeptuneProductionRetreatOpened) =>
                sequence == *waves_reported + 1,
            (DialogueMode::NeptuneProduction { waves_reported, retreat_reported },
                CampaignCue::NeptuneProductionWave { number, line }) =>
                number > 0 && number == *waves_reported &&
                sequence == number + u32::from(*retreat_reported) && match number {
                    1 => line == 8,
                    3 => line == 9,
                    _ => (10..=14).contains(&line),
                },
            (DialogueMode::NeptuneProduction { waves_reported, retreat_reported },
                CampaignCue::NeptuneProductionEnding { .. }) =>
                sequence == *waves_reported + u32::from(*retreat_reported) + 1,
            (DialogueMode::NeptuneSeizeMeans, CampaignCue::NeptuneSeizeBriefing) =>
                sequence == 0,
            (DialogueMode::NeptuneSeizeMeans,
                CampaignCue::NeptuneSeizeVictory | CampaignCue::NeptuneSeizeDefeat) =>
                sequence == 1,
            (DialogueMode::NeptunePressingForward { .. },
                CampaignCue::NeptunePressingForwardBriefing) => sequence == 0,
            (DialogueMode::NeptunePressingForward { .. },
                CampaignCue::NeptunePressingForwardVictory) => sequence == 1,
            (DialogueMode::NeptunePressingForward {
                has_factory: authored, has_factory_reserve,
            },
                CampaignCue::NeptunePressingForwardDefeat { has_factory }) =>
                sequence == 1 && match has_factory_reserve {
                    Some(true) => has_factory,
                    Some(false) => true,
                    None => *authored == has_factory,
                },
            (DialogueMode::PlutoEvacuation {
                speaker_mask: authored,
                splitter_reported: false, yellow_jacket_contact_reported: false,
                ..
            }, CampaignCue::PlutoEvacuationBriefing { speaker_mask }) =>
                sequence == 0 && *authored == speaker_mask &&
                speaker_mask <= 0b1111,
            (DialogueMode::PlutoEvacuation {
                splitter_seen: true, splitter_reported: true,
                splitter_projectile: Some((expected_ship, expected_slot, expected_projectile)),
                yellow_jacket_contact_reported, ..
            }, CampaignCue::PlutoEvacuationSplitterShotBy { ship_id, slot, projectile_id }) =>
                ship_id == *expected_ship && slot == *expected_slot &&
                    projectile_id == *expected_projectile &&
                    sequence == 1 + u32::from(*yellow_jacket_contact_reported),
            (DialogueMode::PlutoEvacuation {
                splitter_seen: true, splitter_reported: true,
                yellow_jacket_contact_reported, ..
            }, CampaignCue::PlutoEvacuationSplitterShot) =>
                sequence == 1 + u32::from(*yellow_jacket_contact_reported),
            (DialogueMode::PlutoEvacuation {
                yellow_jacket_contact_seen: true,
                yellow_jacket_contact_reported: true,
                yellow_jacket_contact: Some((expected_ship, expected_target)),
                splitter_reported, ..
            }, CampaignCue::PlutoEvacuationYellowJacketHitBy { ship_id, target_id }) =>
                ship_id == *expected_ship && target_id == *expected_target &&
                    sequence == 1 + u32::from(*splitter_reported),
            (DialogueMode::PlutoEvacuation {
                yellow_jacket_contact_seen: true,
                yellow_jacket_contact_reported: true,
                splitter_reported, ..
            }, CampaignCue::PlutoEvacuationYellowJacketHit) =>
                sequence == 1 + u32::from(*splitter_reported),
            (DialogueMode::PlutoEvacuation {
                splitter_seen, splitter_reported,
                yellow_jacket_contact_seen, yellow_jacket_contact_reported, ..
            }, CampaignCue::PlutoEvacuationComplete {
                personnel_saved, shield_health, shield_max,
            }) => sequence == 1 + u32::from(*splitter_reported) +
                    u32::from(*yellow_jacket_contact_reported) &&
                (!*splitter_reported || *splitter_seen) &&
                (!*yellow_jacket_contact_reported || *yellow_jacket_contact_seen) &&
                personnel_saved <= 60 &&
                shield_max > 0 && (0..=shield_max).contains(&shield_health),
            (DialogueMode::UranusOffensive {
                discovered: false, hit_seen: false,
                hit_reported: false, destroyed_reported: false, ..
            }, CampaignCue::UranusOffensiveBriefing) => sequence == 0,
            (DialogueMode::UranusOffensive { discovered: true, hit_reported: false,
                destroyed_reported: false, bumblebee_id, .. },
                CampaignCue::UranusOffensiveBumblebeeSpottedObject { object_id }) =>
                object_id == *bumblebee_id && sequence == 1,
            (DialogueMode::UranusOffensive { discovered: true, hit_reported: false,
                destroyed_reported: false, .. },
                CampaignCue::UranusOffensiveBumblebeeSpotted) => sequence == 1,
            (DialogueMode::UranusOffensive { discovered: true, hit_seen: true,
                hit_reported: true, destroyed_reported, bumblebee_id, .. },
                CampaignCue::UranusOffensiveBumblebeeHitObject { object_id }) =>
                object_id == *bumblebee_id &&
                    sequence == 2 + u32::from(*destroyed_reported),
            (DialogueMode::UranusOffensive { discovered: true, hit_seen: true,
                hit_reported: true, destroyed_reported, .. },
                CampaignCue::UranusOffensiveBumblebeeHit) =>
                sequence == 2 + u32::from(*destroyed_reported),
            (DialogueMode::UranusOffensive { discovered: true, hit_reported,
                destroyed_reported: true, bumblebee_id, .. },
                CampaignCue::UranusOffensiveBumblebeeDestroyedObject { object_id }) =>
                object_id == *bumblebee_id &&
                    sequence == 2 + u32::from(*hit_reported),
            (DialogueMode::UranusOffensive { discovered: true, hit_reported,
                destroyed_reported: true, .. },
                CampaignCue::UranusOffensiveBumblebeeDestroyed) =>
                sequence == 2 + u32::from(*hit_reported),
            (DialogueMode::UranusOffensive { discovered, hit_reported,
                destroyed_reported, has_factory: original, has_factory_reserve, .. },
                CampaignCue::UranusOffensiveEnding { has_factory, .. }) =>
                (match has_factory_reserve {
                    Some(true) => has_factory,
                    Some(false) => true,
                    None => *original == has_factory,
                }) && sequence ==
                    1 + u32::from(*discovered) + u32::from(*hit_reported) +
                        u32::from(*destroyed_reported),
            (DialogueMode::UranusDefensive {
                waves_reported: 0, retreat_reported: false, ..
            }, CampaignCue::UranusDefensiveBriefing) => sequence == 0,
            (DialogueMode::UranusDefensive {
                waves_reported, retreat_reported: true, ..
            }, CampaignCue::UranusDefensiveRetreatOpened) =>
                sequence == u32::from(*waves_reported) + 1,
            (DialogueMode::UranusDefensive {
                has_cruiser, met_scientists, waves_reported, retreat_reported,
            }, CampaignCue::UranusDefensiveWave { number, line }) =>
                number > 0 && number <= 6 && number == *waves_reported &&
                sequence == u32::from(number) + u32::from(*retreat_reported) &&
                Self::uranus_defensive_line_valid(number, line, *has_cruiser, *met_scientists),
            (DialogueMode::UranusDefensive { waves_reported, retreat_reported, .. },
                CampaignCue::UranusDefensiveEnding { .. }) =>
                *waves_reported <= 6 &&
                sequence == u32::from(*waves_reported) +
                    u32::from(*retreat_reported) + 1,
            (DialogueMode::UranusNewThreat {
                loss_reported: false, charge_observed: false,
                charge_reported: false, reinforcement_reported: false, ..
            }, CampaignCue::UranusNewThreatBriefing) => sequence == 0,
            (DialogueMode::UranusNewThreat {
                lost_barge_id: Some(expected), loss_reported: true,
                charge_reported, reinforcement_reported, ..
            }, CampaignCue::UranusNewThreatBargeLostObject { object_id }) =>
                object_id == *expected &&
                    sequence == 1 + u32::from(*charge_reported) +
                        u32::from(*reinforcement_reported),
            (DialogueMode::UranusNewThreat {
                loss_reported: true, charge_reported, reinforcement_reported, ..
            }, CampaignCue::UranusNewThreatBargeLost) =>
                sequence == 1 + u32::from(*charge_reported) +
                    u32::from(*reinforcement_reported),
            (DialogueMode::UranusNewThreat {
                charge_observed: true, charge_object_id: Some(expected),
                charge_reported: true, loss_reported, reinforcement_reported, ..
            }, CampaignCue::UranusNewThreatBargeChargedObject { object_id }) =>
                object_id == *expected && sequence == 1 + u32::from(*loss_reported) +
                    u32::from(*reinforcement_reported),
            (DialogueMode::UranusNewThreat {
                loss_reported, charge_observed: true, charge_reported: true,
                reinforcement_reported, ..
            }, CampaignCue::UranusNewThreatBargeCharged) =>
                sequence == 1 + u32::from(*loss_reported) +
                    u32::from(*reinforcement_reported),
            (DialogueMode::UranusNewThreat {
                loss_reported, charge_reported, reinforcement_reported: true, ..
            }, CampaignCue::UranusNewThreatReinforcements) =>
                sequence == 1 + u32::from(*loss_reported) +
                    u32::from(*charge_reported),
            (DialogueMode::UranusNewThreat {
                loss_reported, charge_observed, charge_reported,
                reinforcement_reported, has_cruiser: authored,
                has_cruiser_reserve, ..
            }, CampaignCue::UranusNewThreatEnding { has_cruiser, .. }) =>
                (match has_cruiser_reserve {
                    Some(true) => has_cruiser,
                    Some(false) => true,
                    None => *authored == has_cruiser,
                }) &&
                (!*charge_reported || *charge_observed) &&
                sequence == 1 + u32::from(*loss_reported) +
                    u32::from(*charge_reported) + u32::from(*reinforcement_reported),
            _ => false,
        };
        if !valid {
            return Err(CampaignDialogueRestoreError::InvalidProgress);
        }
        Ok(Self { player_side, mode, cue, sequence })
    }

    /// Authored story owner, independent of the current local viewer or
    /// any authenticated remote commander's temporary input scope.
    pub fn player_side(&self) -> i32 { self.player_side }

    /// Read-only objective identity for local and authenticated LAN HUDs.
    /// The three source FleetShip hulls are still owned by CombatWorld.
    /// The first source Pluto encounter remains active until the actual
    /// Scout ProximityCollider overlaps its specific Honeybee.
    /// Capture the actual authorized selected SquadLifetime's live
    /// member identities, not a UI guessed click or a random timer.
    /// The next physical fixed tick publishes the source tutorial cue.
    pub fn observe_player_selection(&mut self, members: &[i64]) {
        if let DialogueMode::PlutoReinforcements {
            scout_id, scout_selected, ..
        } = &mut self.mode {
            if members.contains(scout_id) {
                *scout_selected = true;
            }
        }
    }

    pub fn unselected_pluto_reinforcements_scout(&self) -> Option<i64> {
        match self.mode {
            DialogueMode::PlutoReinforcements { scout_id, scout_selected: false, .. } =>
                Some(scout_id),
            _ => None,
        }
    }

    pub fn pluto_fleet_practice(&self) -> Option<PlutoFleetPractice> {
        match (self.cue, self.mode) {
            (CampaignCue::PlutoReinforcementsScoutSelected,
                DialogueMode::PlutoReinforcements { fleet_practice, .. }) => Some(fleet_practice),
            _ => None,
        }
    }

    pub fn set_pluto_fleet_practice(&mut self, sequence: u32, next: PlutoFleetPractice) -> bool {
        if self.sequence != sequence || !matches!((self.pluto_fleet_practice(), next),
            (Some(PlutoFleetPractice::Pending), PlutoFleetPractice::Active) |
            (Some(PlutoFleetPractice::Active), PlutoFleetPractice::Complete))
        {
            return false;
        }
        if let DialogueMode::PlutoReinforcements { fleet_practice, .. } = &mut self.mode {
            *fleet_practice = next;
            return true;
        }
        false
    }

    /// Source Pluto III releases its Bee fleet after the final introduction
    /// line. The campaign owner sends this versioned one-shot transition;
    /// the normal reinforcement event then admits the physical source hulls.
    pub fn set_pluto_pushback_combat_ready(&mut self, sequence: u32) -> bool {
        if self.sequence != sequence ||
            !matches!(self.cue, CampaignCue::PlutoPushbackBriefing { .. }) {
            return false;
        }
        let DialogueMode::PlutoPushback { combat_released, .. } = &mut self.mode
            else { return false };
        if *combat_released { return false; }
        *combat_released = true;
        self.set_cue(CampaignCue::PlutoPushbackCombatReady);
        true
    }

    pub fn pluto_reinforcements_progress(&self) -> Option<(bool, bool)> {
        match self.mode {
            DialogueMode::PlutoReinforcements {
                scout_selected, combat_released, ..
            } => Some((scout_selected, combat_released)),
            _ => None,
        }
    }

    /// Source Anomaly control transitions for the two authored ships.
    /// Reflect current story state so a restored campaign gets the same
    /// permissions even when the triggering cue has already passed.
    pub fn pluto_anomaly_input_permissions(&self) -> [Option<(i64, bool)>; 2] {
        match self.mode {
            DialogueMode::PlutoAnomaly {
                scout_id, gunship_id, spotted, report_completed, gunship_arrived,
                gunship_briefed, gunship_briefing_after_entry, ..
            } => [
                spotted.then_some((scout_id, false)),
                (gunship_arrived || (gunship_briefing_after_entry && report_completed))
                    .then_some((gunship_id, gunship_briefed)),
            ],
            _ => [None, None],
        }
    }

    pub fn pluto_gunship_command_handoff(&self) -> Option<i64> {
        match self.mode {
            DialogueMode::PlutoAnomaly {
                gunship_id, gunship_briefing_after_entry: true, gunship_briefed: true, ..
            } => Some(gunship_id),
            _ => None,
        }
    }

    pub fn pluto_gunship_under_briefing(&self) -> Option<i64> {
        match self.mode {
            DialogueMode::PlutoAnomaly {
                gunship_id, gunship_briefing_after_entry: true, report_completed: true,
                gunship_briefed: false, ..
            } => Some(gunship_id),
            _ => None,
        }
    }

    pub(crate) fn withdrawing_pluto_scout(&self) -> Option<i64> {
        match (self.mode, self.cue) {
            (DialogueMode::PlutoAnomaly { scout_id, .. }, CampaignCue::PlutoAnomalyScoutWithdrawing) =>
                Some(scout_id),
            _ => None,
        }
    }

    pub(crate) fn start_pluto_scout_alarm(&mut self, tick: u64, dt_seconds: f32) {
        if let DialogueMode::PlutoAnomaly { scout_alarm_until_tick, .. } = &mut self.mode {
            let duration_ticks = (1.5 / dt_seconds).ceil() as u64;
            *scout_alarm_until_tick = Some(tick.saturating_add(duration_ticks));
        }
    }

    pub fn pluto_scout_alarm_active(&self, tick: u64) -> bool {
        matches!(self.mode, DialogueMode::PlutoAnomaly { scout_alarm_until_tick: Some(until), .. }
            if tick < until)
    }

    pub(crate) fn record_pluto_scout_arrival(&mut self) {
        if let DialogueMode::PlutoAnomaly { scout_withdrawal_arrived, .. } = &mut self.mode {
            *scout_withdrawal_arrived = true;
        }
    }

    pub(crate) fn pluto_scout_ready_to_depart(&self) -> Option<i64> {
        match self.mode {
            DialogueMode::PlutoAnomaly { scout_withdrawal_arrived: true, .. } =>
                self.withdrawing_pluto_scout(),
            _ => None,
        }
    }

    pub(crate) fn begin_pluto_scout_report(&mut self) -> CampaignCue {
        let DialogueMode::PlutoAnomaly { scout_report_started, .. } = &mut self.mode
            else { unreachable!("Scout report requires the Pluto opening encounter") };
        *scout_report_started = true;
        CampaignCue::PlutoAnomalyScoutReport
    }

    pub fn pluto_anomaly_spotted(&self) -> Option<bool> {
        match self.mode {
            DialogueMode::PlutoAnomaly { spotted, .. } => Some(spotted),
            _ => None,
        }
    }

    pub fn pluto_anomaly_target(&self) -> Option<(i64, i64)> {
        match self.mode {
            DialogueMode::PlutoAnomaly { scout_id, honeybee_id, spotted: false, .. } =>
                Some((scout_id, honeybee_id)),
            _ => None,
        }
    }

    pub fn pluto_scout_tutorial(&self) -> Option<(i64, bool)> {
        match self.mode {
            DialogueMode::PlutoAnomaly { scout_id, spotted: false, scout_moved_from_start, .. } =>
                Some((scout_id, scout_moved_from_start)),
            _ => None,
        }
    }

    pub fn record_pluto_scout_movement(&mut self) {
        if let DialogueMode::PlutoAnomaly { scout_moved_from_start, .. } = &mut self.mode {
            *scout_moved_from_start = true;
        }
    }

    pub fn uranus_offensive_target(&self) -> Option<i64> {
        if let DialogueMode::UranusOffensive { bumblebee_id, discovered: false, .. } =
            self.mode {
            Some(bumblebee_id)
        } else {
            None
        }
    }

    pub fn rescue_barges(&self) -> Option<[i64; 3]> {
        if let DialogueMode::UranusNewThreat { barges, .. } = self.mode {
            Some(barges)
        } else {
            None
        }
    }

    pub(crate) fn set_cue(&mut self, cue: CampaignCue) {
        if cue != CampaignCue::PlutoAnomalyScoutWithdrawing {
            if let DialogueMode::PlutoAnomaly { scout_alarm_until_tick, .. } = &mut self.mode {
                *scout_alarm_until_tick = None;
            }
        }
        // Long source survival battles can legitimately announce hundreds
        // of physical reinforcement arrivals. u32 keeps the same on-wire
        // integer and old JSON checkpoints readable without wrapping
        // the cue revision and causing replay/multiplayer duplicates.
        self.sequence += 1;
        self.cue = cue;
    }

    pub(crate) fn outcome(
        &self, winner_side: i32, world: &CombatWorld,
        survival: Option<SurvivalStatus>,
    ) -> CampaignCue {
        match (&self.mode, winner_side == self.player_side) {
            (DialogueMode::PlutoAnomaly { .. }, true) => CampaignCue::PlutoAnomalyVictory,
            (DialogueMode::PlutoAnomaly { .. }, false) => CampaignCue::PlutoAnomalyDefeat,
            (DialogueMode::PlutoReinforcements { .. }, true) =>
                CampaignCue::PlutoReinforcementsVictory,
            (DialogueMode::PlutoReinforcements { .. }, false) =>
                CampaignCue::PlutoReinforcementsDefeat,
            (DialogueMode::Minesweeper { .. }, true) => CampaignCue::MinesweeperVictory,
            (DialogueMode::Minesweeper { .. }, false) => CampaignCue::MinesweeperDefeat,
            (DialogueMode::Beenoculars { .. }, true) => CampaignCue::BeenocularsVictory,
            (DialogueMode::Beenoculars { .. }, false) => CampaignCue::BeenocularsDefeat,
            (DialogueMode::PlutoPushback { .. }, true) =>
                CampaignCue::PlutoPushbackVictory,
            (DialogueMode::PlutoPushback { .. }, false) =>
                CampaignCue::PlutoPushbackDefeat,
            (DialogueMode::NeptuneProduction { .. }, player_victory) =>
                CampaignCue::NeptuneProductionEnding {
                    last_ship_retreated: world.extraction_retreat_completed(),
                    player_victory,
                },
            (DialogueMode::NeptuneSeizeMeans, true) =>
                CampaignCue::NeptuneSeizeVictory,
            (DialogueMode::NeptuneSeizeMeans, false) =>
                CampaignCue::NeptuneSeizeDefeat,
            (DialogueMode::NeptunePressingForward { .. }, true) =>
                CampaignCue::NeptunePressingForwardVictory,
            (DialogueMode::NeptunePressingForward {
                has_factory, has_factory_reserve,
            }, false) =>
                CampaignCue::NeptunePressingForwardDefeat {
                    has_factory: factory_available(*has_factory, *has_factory_reserve,
                        self.player_side, world),
                },
            (DialogueMode::UranusOffensive {
                has_factory, has_factory_reserve, ..
            }, player_victory) =>
                CampaignCue::UranusOffensiveEnding {
                    has_factory: factory_available(*has_factory, *has_factory_reserve,
                        self.player_side, world),
                    player_victory,
                },
            (DialogueMode::UranusDefensive { .. }, player_victory) =>
                CampaignCue::UranusDefensiveEnding {
                    last_ship_retreated: world.extraction_retreat_completed(),
                    player_victory,
                },
            (DialogueMode::UranusNewThreat {
                barges, has_cruiser, has_cruiser_reserve, ..
            }, _) =>
                CampaignCue::UranusNewThreatEnding {
                    barges_survived: barges.iter().any(|id|
                        world.ship(*id).is_some_and(|ship| !ship.vitals.is_dead())),
                    has_cruiser: cruiser_available(*has_cruiser,
                        *has_cruiser_reserve, self.player_side, world),
                },
            (DialogueMode::PlutoEvacuation { protected_ship_id, .. }, _) => {
                let status = survival.expect("Pluto evacuation requires survival");
                // The protected hull may already have been retired from
                // the active World when its lethal terminal event closed
                // the mission. That is a destroyed shield, not a story
                // checkpoint failure or a reason to fabricate a victory.
                let (shield_health, shield_max) = world.ship(*protected_ship_id)
                    .map(|ship| (ship.vitals.health().max(0),
                        ship.vitals.max_health()))
                    .unwrap_or((0, 3000));
                CampaignCue::PlutoEvacuationComplete {
                    personnel_saved: (status.elapsed_seconds / 5.0)
                        .floor().clamp(0.0, 60.0) as u32,
                    shield_health,
                    shield_max,
                }
            },
        }
    }

    pub(crate) fn take_upload_cue(&mut self, survival: SurvivalStatus) -> Option<CampaignCue> {
        let DialogueMode::Beenoculars { next_milestone, .. } = &mut self.mode else { return None };
        let milestone = *UploadMilestone::ORDERED.get(*next_milestone)?;
        // Unity samples upload progress on each whole second of the defense.
        let due_seconds = (f64::from(survival.duration_seconds) * f64::from(milestone.percent()) / 100.0).ceil();
        if f64::from(survival.elapsed_seconds) < due_seconds {
            return None;
        }
        *next_milestone += 1;
        Some(CampaignCue::BeenocularsUpload(milestone))
    }

    fn uranus_defensive_line_valid(
        wave: u8, line: u8, has_cruiser: bool, met_scientists: bool,
    ) -> bool {
        match wave {
            1 => line == 1,
            4 => line == 8,
            2 | 3 | 5 | 6 => (2..=7).contains(&line) ||
                (has_cruiser && line == 9) ||
                (met_scientists && matches!(line, 10 | 11)),
            _ => false,
        }
    }

    /// Caller consumes the shared World RNG only for the source waves
    /// which actually choose dialogue. Fixed waves need no random draw.
    pub(crate) fn reinforcement_choice_count(&self, elapsed_seconds: f64) -> Option<u64> {
        if let DialogueMode::NeptuneProduction { waves_reported, .. } = self.mode {
            let due = if waves_reported < 4 {
                f64::from(waves_reported + 1) * 120.0
            } else {
                480.0 + f64::from(waves_reported - 3) * 60.0
            };
            if elapsed_seconds + 0.0001 < due ||
                matches!(waves_reported, 0 | 2) {
                return None;
            }
            // The first and third Neptune II wave lines are fixed.
            // Every other arrival uses Utilities.RandomInt(5) + 10.
            return Some(5);
        }
        let DialogueMode::UranusDefensive {
            has_cruiser, met_scientists, waves_reported, ..
        } = self.mode else { return None };
        let next = usize::from(waves_reported);
        let due = [120.0, 240.0, 360.0, 480.0, 540.0, 600.0];
        if next >= due.len() || elapsed_seconds + 0.0001 < due[next] ||
            matches!(next, 0 | 3) {
            return None;
        }
        Some(6 + u64::from(has_cruiser) + 2 * u64::from(met_scientists))
    }

    /// Source Uranus III announces the timed follow-up wave when its
    /// physical squads actually arrive, not merely when the timer elapses.
    /// The shared Level event owner provides the arrival receipt exactly
    /// once, even for multiple squads admitted in the same fixed tick.
    pub(crate) fn reinforcement_arrived(
        &mut self, elapsed_seconds: f64, random_choice: Option<u64>,
    ) -> Option<CampaignCue> {
        if let DialogueMode::NeptuneProduction { waves_reported, .. } = &mut self.mode {
            let due = if *waves_reported < 4 {
                f64::from(*waves_reported + 1) * 120.0
            } else {
                480.0 + f64::from(*waves_reported - 3) * 60.0
            };
            if elapsed_seconds + 0.0001 < due {
                return None;
            }
            let number = waves_reported.checked_add(1)?;
            let line = match number {
                1 => 8,
                3 => 9,
                _ => {
                    let choice = random_choice?;
                    if choice >= 5 { return None; }
                    10 + choice as u8
                }
            };
            *waves_reported = number;
            return Some(CampaignCue::NeptuneProductionWave { number, line });
        }
        if let DialogueMode::UranusDefensive {
            has_cruiser, met_scientists, waves_reported, ..
        } = &mut self.mode {
            const DUE: [f64; 6] = [120.0, 240.0, 360.0, 480.0, 540.0, 600.0];
            let next = usize::from(*waves_reported);
            if next >= DUE.len() || elapsed_seconds + 0.0001 < DUE[next] {
                return None;
            }
            let number = *waves_reported + 1;
            // Unity Utilities.RandomInt(dialogueLines.Count) samples only
            // waves 2, 3, 5 and 6. Optional Cruiser/scientist lines expand
            // the source pool without changing the default six messages.
            let line = match number {
                1 => 1,
                4 => 8,
                _ => {
                    let choice = random_choice?;
                    let available = 6 + u64::from(*has_cruiser) +
                        2 * u64::from(*met_scientists);
                    if choice >= available { return None; }
                    if choice < 6 { 2 + choice as u8 }
                    else if *has_cruiser && choice == 6 { 9 }
                    else { 10 + (choice - 6 - u64::from(*has_cruiser)) as u8 }
                }
            };
            *waves_reported = number;
            return Some(CampaignCue::UranusDefensiveWave { number, line });
        }
        let DialogueMode::UranusNewThreat { reinforcement_reported, .. } =
            &mut self.mode else { return None };
        // The original mission plays this cue for the 60-second follow-up
        // wave, not initial deployments or an unrelated scripted arrival.
        if *reinforcement_reported || elapsed_seconds + 0.0001 < 60.0 {
            return None;
        }
        *reinforcement_reported = true;
        Some(CampaignCue::UranusNewThreatReinforcements)
    }

    pub(crate) fn observe_combat(
        &mut self, world: &CombatWorld, source_bumblebee_spotted: bool,
        source_pluto_honeybee_spotted: bool,
    ) -> Option<CampaignCue> {
        // Source campaign retreat dialogue belongs to the same physical
        // player button used to create the actual withdrawal collider.
        // Neither the uncreated exit's coordinates nor a game timer may
        // deliver these lines, and the one-shot receipt survives recovery.
        if let DialogueMode::NeptuneProduction { retreat_reported, .. } =
            &mut self.mode
        {
            if !*retreat_reported && world.player_retreat_activated(self.player_side) {
                *retreat_reported = true;
                return Some(CampaignCue::NeptuneProductionRetreatOpened);
            }
        }
        if let DialogueMode::UranusDefensive { retreat_reported, .. } =
            &mut self.mode
        {
            if !*retreat_reported && world.player_retreat_activated(self.player_side) {
                *retreat_reported = true;
                return Some(CampaignCue::UranusDefensiveRetreatOpened);
            }
        }
        if let DialogueMode::PlutoReinforcements {
            scout_selected, selection_reported, combat_released, fleet_practice, ..
        } = &mut self.mode {
            if *scout_selected && !*selection_reported {
                *selection_reported = true;
                return Some(CampaignCue::PlutoReinforcementsScoutSelected);
            }
            if *selection_reported && !*combat_released &&
                *fleet_practice != PlutoFleetPractice::Active
            {
                // Clients hold the final spoken briefing. Older recordings
                // take the Pending path, which retains their original ticks.
                *combat_released = true;
                return Some(CampaignCue::PlutoReinforcementsCombatReady);
            }
            return None;
        }
        if let DialogueMode::PlutoAnomaly {
            scout_id, honeybee_id, gunship_id, spotted, withdrawal_before_report,
            scout_report_started, report_completed, gunship_arrived, gunship_briefed,
            gunship_briefing_after_entry, gunship_contact_briefing, gunship_contact_reached,
            honeybee_destroyed, ..
        } = &mut self.mode {
            if !*spotted && source_pluto_honeybee_spotted {
                *spotted = true;
                return Some(if *withdrawal_before_report {
                    CampaignCue::PlutoAnomalyScoutWithdrawing
                } else {
                    CampaignCue::PlutoAnomalyHoneybeeSpotted
                });
            }
            if *spotted && *withdrawal_before_report && !*scout_report_started {
                if world.ship(*scout_id).is_none_or(|ship| ship.vitals.is_dead()) {
                    *scout_report_started = true;
                    return Some(CampaignCue::PlutoAnomalyScoutReport);
                }
                return None;
            }
            // Local play withholds the next physical tick while this
            // briefing is visible. Dedicated LAN hosts wait on their
            // existing authenticated briefing_ready receipt. Therefore
            // the next fixed tick is the authoritative dialogue break,
            // with no wall-time timer or separate input/gameplay stream.
            if *spotted && !*report_completed {
                *report_completed = true;
                return Some(CampaignCue::PlutoAnomalyScoutReportComplete);
            }
            if *report_completed && !*gunship_arrived &&
                world.ship(*gunship_id).is_some_and(|ship| !ship.vitals.is_dead()) &&
                world.ship_body(*gunship_id).is_some_and(|body| body.active) &&
                (!*gunship_briefing_after_entry || !world.ship_has_pending_game_movement(*gunship_id))
            {
                *gunship_arrived = true;
                return Some(if *gunship_contact_briefing {
                    CampaignCue::PlutoAnomalyGunshipApproaching
                } else {
                    CampaignCue::PlutoAnomalyGunshipArrived
                });
            }
            if *gunship_arrived && !*gunship_briefed {
                if *gunship_contact_briefing && !*gunship_contact_reached {
                    if !world.first_weapon_has_enemy_contact(*gunship_id) {
                        return None;
                    }
                    *gunship_contact_reached = true;
                    return Some(CampaignCue::PlutoAnomalyGunshipContact);
                }
                // The host advances past the dialogue only after the
                // commander has acknowledged its blocking briefing.
                *gunship_briefed = true;
                return Some(CampaignCue::PlutoAnomalyGunshipBriefingComplete);
            }
            if *gunship_briefed && !*honeybee_destroyed && world.ship(*honeybee_id)
                .is_none_or(|ship| ship.vitals.is_dead())
            {
                *honeybee_destroyed = true;
                return Some(CampaignCue::PlutoAnomalyHoneybeeDestroyed);
            }
            return None;
        }
        let player_side = self.player_side;
        if let DialogueMode::PlutoEvacuation {
            splitter_seen, splitter_reported,
            splitter_projectile,
            yellow_jacket_contact_seen, yellow_jacket_contact_reported,
            yellow_jacket_contact, ..
        } = &mut self.mode {
            // Source Pluto4BluerPastures watches the first REAL
            // SplitShotProjectile pool creation and the first
            // YellowJacket.ContactedShip. Record both physical events
            // before publishing either cue, so two triggers in one
            // fixed step are delivered exactly once across subsequent
            // steps and durable campaign recovery.
            if !*splitter_seen {
                *splitter_projectile = world.events().iter().find_map(|event|
                    match event {
                        bees_sim::combat_world::CombatEvent::GameWeaponFired {
                            ship_id, slot, projectile_id,
                        } |
                        bees_sim::combat_world::CombatEvent::PolicyWeaponFired {
                            ship_id, slot, projectile_id,
                        } if world.weapon_projectile_type(*ship_id, *slot) == Some(9) =>
                            Some((*ship_id, *slot, *projectile_id)),
                        _ => None,
                    });
                *splitter_seen = splitter_projectile.is_some();
            }
            if !*yellow_jacket_contact_seen {
                *yellow_jacket_contact = world.events().iter().find_map(|event|
                    match event {
                        bees_sim::combat_world::CombatEvent::YellowJacketDetonated {
                            ship_id, target_id,
                        } if world.ship(*ship_id).is_some_and(|ship|
                            ship.ship_type == 22 && ship.side > 0 &&
                                ship.side != player_side) &&
                            world.ship(*target_id).is_some_and(|ship|
                                ship.side == player_side) =>
                            Some((*ship_id, *target_id)),
                        _ => None,
                    });
                *yellow_jacket_contact_seen = yellow_jacket_contact.is_some();
            }
            if *splitter_seen && !*splitter_reported {
                *splitter_reported = true;
                return Some((*splitter_projectile).map_or(
                    CampaignCue::PlutoEvacuationSplitterShot,
                    |(ship_id, slot, projectile_id)|
                        CampaignCue::PlutoEvacuationSplitterShotBy {
                            ship_id, slot, projectile_id,
                        },
                ));
            }
            if *yellow_jacket_contact_seen && !*yellow_jacket_contact_reported {
                *yellow_jacket_contact_reported = true;
                return Some((*yellow_jacket_contact).map_or(
                    CampaignCue::PlutoEvacuationYellowJacketHit,
                    |(ship_id, target_id)|
                        CampaignCue::PlutoEvacuationYellowJacketHitBy { ship_id, target_id },
                ));
            }
            return None;
        }
        if let DialogueMode::UranusOffensive {
            bumblebee_id, discovered, hit_seen, hit_reported,
            destroyed_reported, ..
        } = &mut self.mode {
            // The source creates its attack/death triggers only after the
            // Bumblebee has actually been discovered. A pre-discovery shot
            // must not count as the later "ShipsHit" callback.
            if !*discovered && source_bumblebee_spotted {
                *discovered = true;
                return Some(CampaignCue::UranusOffensiveBumblebeeSpottedObject {
                    object_id: *bumblebee_id,
                });
            }
            let both_sides_fighting = [self.player_side, 3 - self.player_side]
                .into_iter().all(|side|
                    world.living_mobile_ships_on_side(side) > 0 ||
                    world.has_reserved_future_ships_on_side(side));
            if !*discovered || !both_sides_fighting {
                return None;
            }
            // Unity Ship.ApplyDamage adds the living target to
            // attacker.ShipsHit *before* subtracting health, even when
            // MakeShotsHarmless reduces the applied power to zero. The
            // Bumblebee's encounter trigger reads ShipsHit.Count > 0,
            // not accumulated damage or the victim's faction.
            *hit_seen |= world.events().iter().any(|event| matches!(event,
                bees_sim::combat_world::CombatEvent::Hit(hit)
                    if hit.attacker_id == *bumblebee_id
            ));
            if *hit_seen && !*hit_reported {
                *hit_reported = true;
                return Some(CampaignCue::UranusOffensiveBumblebeeHitObject {
                    object_id: *bumblebee_id,
                });
            }
            if !*destroyed_reported && world.ship(*bumblebee_id)
                .is_some_and(|ship| ship.vitals.is_dead()) {
                *destroyed_reported = true;
                return Some(CampaignCue::UranusOffensiveBumblebeeDestroyedObject {
                    object_id: *bumblebee_id,
                });
            }
            return None;
        }
        if let DialogueMode::UranusNewThreat {
            barges, loss_reported, lost_barge_id, charge_observed, charge_object_id,
            charge_reported, ..
        } = &mut self.mode {
            // Observe simultaneous true physical loss and first charge.
            // Deliver one dialogue cue per fixed step without discarding
            // the other when both happen in the same physics tick.
            if !*charge_observed {
                *charge_object_id = world.events().iter().find_map(|event|
                    match event {
                        bees_sim::combat_world::CombatEvent::BargeChargeActivated { ship_id }
                            if barges.contains(ship_id) => Some(*ship_id),
                        _ => None,
                    });
                *charge_observed = charge_object_id.is_some();
            }
            let side_alive = |side| world.living_mobile_ships_on_side(side) > 0 ||
                world.has_reserved_future_ships_on_side(side);
            let lost_barge = barges.iter().copied().find(|id|
                world.ship(*id).is_some_and(|ship| ship.vitals.is_dead()));
            if !*loss_reported && lost_barge.is_some() &&
                side_alive(self.player_side) && side_alive(3 - self.player_side) {
                *loss_reported = true;
                *lost_barge_id = lost_barge;
                return Some(CampaignCue::UranusNewThreatBargeLostObject {
                    object_id: lost_barge.expect("checked lost Barge"),
                });
            }
            if *charge_observed && !*charge_reported &&
                side_alive(self.player_side) && side_alive(3 - self.player_side) {
                *charge_reported = true;
                return Some((*charge_object_id).map_or(
                    CampaignCue::UranusNewThreatBargeCharged,
                    |object_id| CampaignCue::UranusNewThreatBargeChargedObject { object_id },
                ));
            }
            return None;
        }
        let DialogueMode::Minesweeper { tracked_tank } = &mut self.mode else { return None };
        if let Some(object_id) = *tracked_tank {
            // Titania I tests the saved MapObject's persistent IsDead state,
            // not whether its destruction event happened on this exact tick.
            // The shared world retires the real object on death and never
            // reuses its entity ID; this also covers owner-driven teardown.
            return (matches!(self.cue, CampaignCue::FireTankSpotted { .. }) &&
                world.map_object(object_id).is_none())
                .then_some(CampaignCue::FireTankDestroyed { object_id });
        }
        // Resolve simultaneous discovery by source object ID for deterministic playback.
        // Unity's Titania I cue listens to State.PlayerVisibleMapObjects,
        // not a union of Bee and human turret detections. Enemy-triggered
        // map contacts must never reveal a Fire Tank to the commander.
        let object_id = world.range_visible_map_objects_for_side(self.player_side)?
            .iter().copied().filter(|&id|
                world.map_object(id).is_some_and(|object|
                    object.kind == MapObjectKind::FireTank)).min()?;
        *tracked_tank = Some(object_id);
        Some(CampaignCue::FireTankSpotted { object_id })
    }
}
