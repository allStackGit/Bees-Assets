//! Source-authored campaign signals shared by scripted orders and
//! reinforcement admission. Matching consumes only canonical Level events.

use bees_gameplay::campaign_dialogue::{
    CampaignCue, CampaignDialogueSpec, UploadMilestone,
};
use serde::{Deserialize, Serialize};

/// The actual kind of source campaign event. Fire Tank identity and
/// upload progress are checked by the canonical event emitter; mission
/// queues subscribe to a kind, not a copied object-ID or timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeMissionCue {
    PlutoAnomalyBriefing,
    PlutoHoneybeeSpotted,
    PlutoHoneybeeSpottedObject { object_id: i64 },
    PlutoAnomalyHoneybeeSpotted,
    PlutoAnomalyHoneybeeSpottedObject { object_id: i64 },
    PlutoScoutWithdrawing,
    PlutoScoutWithdrawingObject { object_id: i64 },
    PlutoScoutReport,
    PlutoScoutReportObject { object_id: i64 },
    PlutoScoutReportComplete,
    PlutoScoutReportCompleteObject { object_id: i64 },
    PlutoGunshipBriefingComplete,
    PlutoGunshipBriefingCompleteObject { object_id: i64 },
    PlutoGunshipContact,
    PlutoGunshipContactObject { object_id: i64 },
    PlutoHoneybeeDestroyed,
    PlutoHoneybeeDestroyedObject { object_id: i64 },
    PlutoGunshipArrived,
    PlutoGunshipArrivedObject { object_id: i64 },
    PlutoGunshipApproaching,
    PlutoGunshipApproachingObject { object_id: i64 },
    PlutoGunshipArrivalConfirmed,
    PlutoAnomalyVictory,
    PlutoAnomalyDefeat,
    PlutoReinforcementsBriefing,
    PlutoReinforcementsScoutSelected,
    PlutoReinforcementsScoutSelectedObject { object_id: i64 },
    PlutoReinforcementsCombatReady,
    PlutoReinforcementsVictory,
    PlutoReinforcementsDefeat,
    MinesweeperBriefing,
    MinesweeperVictory,
    MinesweeperDefeat,
    BeenocularsBriefing,
    BeenocularsBriefingFireStatus { under_heavy_fire: bool },
    BeenocularsVictory,
    BeenocularsDefeat,
    PlutoPushbackBriefing,
    PlutoPushbackBriefingSpeakerMask { speaker_mask: u8 },
    PlutoPushbackCombatReady,
    PlutoPushbackVictory,
    PlutoPushbackDefeat,
    NeptunePressingForwardBriefing,
    NeptunePressingForwardVictory,
    NeptunePressingForwardDefeat,
    NeptunePressingForwardDefeatFactoryStatus { has_factory: bool },
    NeptuneSeizeBriefing,
    NeptuneSeizeVictory,
    NeptuneSeizeDefeat,
    NeptuneProductionBriefing,
    NeptuneProductionRetreatOpened,
    NeptuneProductionEnding,
    NeptuneProductionEndingOutcome {
        last_ship_retreated: bool,
        player_victory: bool,
    },
    PlutoEvacuationBriefing,
    PlutoEvacuationBriefingSpeakerMask { speaker_mask: u8 },
    PlutoEvacuationSplitterShot,
    PlutoEvacuationSplitterShotBy { ship_id: i64, slot: u8 },
    PlutoEvacuationYellowJacketHit,
    PlutoEvacuationYellowJacketHitBy { ship_id: i64, target_id: i64 },
    PlutoEvacuationComplete,
    PlutoEvacuationCompleteOutcome {
        personnel_saved: u32,
        shield_health: i32,
        shield_max: i32,
    },
    UranusNewThreatBriefing,
    UranusNewThreatEndingOutcome {
        barges_survived: bool,
        has_cruiser: bool,
    },
    /// The actual wave arrival, not a guessed elapsed-time trigger.
    /// Its selected narrative line remains unrelated to order scheduling.
    NeptuneProductionWave { number: u32 },
    NeptuneProductionWaveLine { number: u32, line: u8 },
    UranusDefensiveWave { number: u8 },
    UranusDefensiveWaveLine { number: u8, line: u8 },
    UranusBumblebeeSpotted,
    UranusBumblebeeHit,
    UranusBumblebeeDestroyed,
    UranusBumblebeeSpottedObject { object_id: i64 },
    UranusBumblebeeHitObject { object_id: i64 },
    UranusBumblebeeDestroyedObject { object_id: i64 },
    FireTankSpotted,
    /// A particular real discovered Fire Tank, not any member of a field.
    /// Scripts may begin point-fire only after this exact contact.
    FireTankSpottedObject { object_id: i64 },
    FireTankDestroyed,
    FireTankDestroyedObject { object_id: i64 },
    UranusBargeLost,
    UranusBargeCharged,
    UranusBargeLostObject { object_id: i64 },
    UranusBargeChargedObject { object_id: i64 },
    UranusReinforcements,
    UranusNewThreatEnding,
    UranusDefensiveBriefing,
    UranusDefensiveRetreatOpened,
    UranusDefensiveEnding,
    UranusDefensiveEndingOutcome {
        last_ship_retreated: bool,
        player_victory: bool,
    },
    UranusOffensiveBriefing,
    UranusOffensiveEnding,
    UranusOffensiveEndingOutcome {
        has_factory: bool,
        player_victory: bool,
    },
    UploadTen,
    UploadTwentyFour,
    UploadFifty,
    UploadSeventyFive,
    UploadNinety,
}

impl NativeMissionCue {
    pub(crate) fn matches(self, cue: CampaignCue) -> bool {
        match (self, cue) {
            (Self::NeptuneProductionWave { number: expected },
                CampaignCue::NeptuneProductionWave { number, .. }) => expected == number,
            (Self::NeptuneProductionWaveLine { number: expected_number, line: expected_line },
                CampaignCue::NeptuneProductionWave { number, line }) =>
                    expected_number == number && expected_line == line,
            (Self::UranusDefensiveWave { number: expected },
                CampaignCue::UranusDefensiveWave { number, .. }) => expected == number,
            (Self::UranusDefensiveWaveLine { number: expected_number, line: expected_line },
                CampaignCue::UranusDefensiveWave { number, line }) =>
                    expected_number == number && expected_line == line,
            (Self::FireTankSpottedObject { object_id: expected },
                CampaignCue::FireTankSpotted { object_id }) => expected == object_id,
            (Self::FireTankDestroyedObject { object_id: expected },
                CampaignCue::FireTankDestroyed { object_id }) => expected == object_id,
            (Self::PlutoHoneybeeSpottedObject { .. },
                CampaignCue::PlutoAnomalyHoneybeeSpotted |
                    CampaignCue::PlutoAnomalyScoutWithdrawing) => true,
            (Self::PlutoAnomalyHoneybeeSpottedObject { .. },
                CampaignCue::PlutoAnomalyHoneybeeSpotted) => true,
            (Self::PlutoScoutWithdrawingObject { .. },
                CampaignCue::PlutoAnomalyScoutWithdrawing) => true,
            (Self::PlutoScoutReportObject { .. },
                CampaignCue::PlutoAnomalyScoutReport) => true,
            (Self::PlutoScoutReportCompleteObject { .. },
                CampaignCue::PlutoAnomalyScoutReportComplete) => true,
            (Self::PlutoGunshipBriefingCompleteObject { .. },
                CampaignCue::PlutoAnomalyGunshipBriefingComplete) => true,
            (Self::PlutoGunshipContactObject { .. },
                CampaignCue::PlutoAnomalyGunshipContact) => true,
            (Self::PlutoHoneybeeDestroyedObject { .. },
                CampaignCue::PlutoAnomalyHoneybeeDestroyed) => true,
            (Self::PlutoGunshipArrivedObject { .. },
                CampaignCue::PlutoAnomalyGunshipArrived) => true,
            (Self::PlutoGunshipApproachingObject { .. },
                CampaignCue::PlutoAnomalyGunshipApproaching) => true,
            (Self::PlutoReinforcementsScoutSelectedObject { .. },
                CampaignCue::PlutoReinforcementsScoutSelected) => true,
            (Self::NeptuneProductionEndingOutcome {
                last_ship_retreated: expected_retreated,
                player_victory: expected_victory,
            }, CampaignCue::NeptuneProductionEnding {
                last_ship_retreated, player_victory,
            }) => expected_retreated == last_ship_retreated &&
                expected_victory == player_victory,
            (Self::UranusNewThreatEndingOutcome {
                barges_survived: expected_barges,
                has_cruiser: expected_cruiser,
            }, CampaignCue::UranusNewThreatEnding {
                barges_survived, has_cruiser,
            }) => expected_barges == barges_survived &&
                expected_cruiser == has_cruiser,
            (Self::UranusDefensiveEndingOutcome {
                last_ship_retreated: expected_retreated,
                player_victory: expected_victory,
            }, CampaignCue::UranusDefensiveEnding {
                last_ship_retreated, player_victory,
            }) => expected_retreated == last_ship_retreated &&
                expected_victory == player_victory,
            (Self::UranusOffensiveEndingOutcome {
                has_factory: expected_factory,
                player_victory: expected_victory,
            }, CampaignCue::UranusOffensiveEnding {
                has_factory, player_victory,
            }) => expected_factory == has_factory &&
                expected_victory == player_victory,
            (Self::UranusBumblebeeSpottedObject { object_id: expected },
                CampaignCue::UranusOffensiveBumblebeeSpottedObject { object_id }) =>
                expected == object_id,
            (Self::UranusBumblebeeHitObject { object_id: expected },
                CampaignCue::UranusOffensiveBumblebeeHitObject { object_id }) =>
                expected == object_id,
            (Self::UranusBumblebeeDestroyedObject { object_id: expected },
                CampaignCue::UranusOffensiveBumblebeeDestroyedObject { object_id }) =>
                expected == object_id,
            (Self::UranusBargeLostObject { object_id: expected },
                CampaignCue::UranusNewThreatBargeLostObject { object_id }) =>
                expected == object_id,
            (Self::UranusBargeChargedObject { object_id: expected },
                CampaignCue::UranusNewThreatBargeChargedObject { object_id }) =>
                expected == object_id,
            (Self::BeenocularsBriefingFireStatus { under_heavy_fire: expected },
                CampaignCue::BeenocularsBriefing { under_heavy_fire }) =>
                    expected == under_heavy_fire,
            (Self::PlutoPushbackBriefingSpeakerMask { speaker_mask: expected },
                CampaignCue::PlutoPushbackBriefing { speaker_mask }) =>
                    expected == speaker_mask,
            (Self::NeptunePressingForwardDefeatFactoryStatus { has_factory: expected },
                CampaignCue::NeptunePressingForwardDefeat { has_factory }) =>
                    expected == has_factory,
            (Self::PlutoEvacuationBriefingSpeakerMask { speaker_mask: expected },
                CampaignCue::PlutoEvacuationBriefing { speaker_mask }) =>
                    expected == speaker_mask,
            (Self::PlutoEvacuationCompleteOutcome {
                personnel_saved: expected_personnel,
                shield_health: expected_health,
                shield_max: expected_max,
            }, CampaignCue::PlutoEvacuationComplete {
                personnel_saved, shield_health, shield_max,
            }) => expected_personnel == personnel_saved &&
                expected_health == shield_health && expected_max == shield_max,
            (Self::PlutoEvacuationYellowJacketHitBy {
                ship_id: expected_ship, target_id: expected_target,
            }, CampaignCue::PlutoEvacuationYellowJacketHitBy { ship_id, target_id }) =>
                expected_ship == ship_id && expected_target == target_id,
            (Self::PlutoEvacuationSplitterShotBy {
                ship_id: expected_ship, slot: expected_slot,
            }, CampaignCue::PlutoEvacuationSplitterShotBy {
                ship_id, slot, ..
            }) => expected_ship == ship_id && expected_slot == slot,
            pair => matches!(pair,
            (Self::PlutoAnomalyBriefing, CampaignCue::PlutoAnomalyBriefing) |
            (Self::PlutoHoneybeeSpotted,
                CampaignCue::PlutoAnomalyHoneybeeSpotted | CampaignCue::PlutoAnomalyScoutWithdrawing) |
            (Self::PlutoAnomalyHoneybeeSpotted, CampaignCue::PlutoAnomalyHoneybeeSpotted) |
            (Self::PlutoScoutWithdrawing, CampaignCue::PlutoAnomalyScoutWithdrawing) |
            (Self::PlutoScoutReport, CampaignCue::PlutoAnomalyScoutReport) |
            (Self::PlutoScoutReportComplete,
                CampaignCue::PlutoAnomalyScoutReportComplete) |
            (Self::PlutoGunshipBriefingComplete, CampaignCue::PlutoAnomalyGunshipBriefingComplete) |
            (Self::PlutoGunshipContact, CampaignCue::PlutoAnomalyGunshipContact) |
            (Self::PlutoHoneybeeDestroyed, CampaignCue::PlutoAnomalyHoneybeeDestroyed) |
            (Self::PlutoGunshipArrived,
                CampaignCue::PlutoAnomalyGunshipArrived | CampaignCue::PlutoAnomalyGunshipApproaching) |
            (Self::PlutoGunshipArrivalConfirmed, CampaignCue::PlutoAnomalyGunshipArrived) |
            (Self::PlutoGunshipApproaching, CampaignCue::PlutoAnomalyGunshipApproaching) |
            (Self::PlutoAnomalyVictory, CampaignCue::PlutoAnomalyVictory) |
            (Self::PlutoAnomalyDefeat, CampaignCue::PlutoAnomalyDefeat) |
            (Self::PlutoReinforcementsBriefing, CampaignCue::PlutoReinforcementsBriefing) |
            (Self::PlutoReinforcementsScoutSelected, CampaignCue::PlutoReinforcementsScoutSelected) |
            (Self::PlutoReinforcementsCombatReady, CampaignCue::PlutoReinforcementsCombatReady) |
            (Self::PlutoReinforcementsVictory, CampaignCue::PlutoReinforcementsVictory) |
            (Self::PlutoReinforcementsDefeat, CampaignCue::PlutoReinforcementsDefeat) |
            (Self::MinesweeperBriefing, CampaignCue::MinesweeperBriefing) |
            (Self::MinesweeperVictory, CampaignCue::MinesweeperVictory) |
            (Self::MinesweeperDefeat, CampaignCue::MinesweeperDefeat) |
            (Self::BeenocularsBriefing, CampaignCue::BeenocularsBriefing { .. }) |
            (Self::BeenocularsVictory, CampaignCue::BeenocularsVictory) |
            (Self::BeenocularsDefeat, CampaignCue::BeenocularsDefeat) |
            (Self::PlutoPushbackBriefing, CampaignCue::PlutoPushbackBriefing { .. }) |
            (Self::PlutoPushbackCombatReady, CampaignCue::PlutoPushbackCombatReady) |
            (Self::PlutoPushbackVictory, CampaignCue::PlutoPushbackVictory) |
            (Self::PlutoPushbackDefeat, CampaignCue::PlutoPushbackDefeat) |
            (Self::NeptunePressingForwardBriefing, CampaignCue::NeptunePressingForwardBriefing) |
            (Self::NeptunePressingForwardVictory, CampaignCue::NeptunePressingForwardVictory) |
            (Self::NeptunePressingForwardDefeat, CampaignCue::NeptunePressingForwardDefeat { .. }) |
            (Self::NeptuneSeizeBriefing, CampaignCue::NeptuneSeizeBriefing) |
            (Self::NeptuneSeizeVictory, CampaignCue::NeptuneSeizeVictory) |
            (Self::NeptuneSeizeDefeat, CampaignCue::NeptuneSeizeDefeat) |
            (Self::NeptuneProductionBriefing, CampaignCue::NeptuneProductionBriefing) |
            (Self::NeptuneProductionRetreatOpened, CampaignCue::NeptuneProductionRetreatOpened) |
            (Self::NeptuneProductionEnding, CampaignCue::NeptuneProductionEnding { .. }) |
            (Self::PlutoEvacuationBriefing, CampaignCue::PlutoEvacuationBriefing { .. }) |
            (Self::PlutoEvacuationSplitterShot,
                CampaignCue::PlutoEvacuationSplitterShot |
                    CampaignCue::PlutoEvacuationSplitterShotBy { .. }) |
            (Self::PlutoEvacuationYellowJacketHit, CampaignCue::PlutoEvacuationYellowJacketHit) |
            (Self::PlutoEvacuationYellowJacketHit,
                CampaignCue::PlutoEvacuationYellowJacketHitBy { .. }) |
            (Self::PlutoEvacuationComplete, CampaignCue::PlutoEvacuationComplete { .. }) |
            (Self::UranusNewThreatBriefing, CampaignCue::UranusNewThreatBriefing) |
            (Self::UranusBumblebeeSpotted,
                CampaignCue::UranusOffensiveBumblebeeSpotted |
                    CampaignCue::UranusOffensiveBumblebeeSpottedObject { .. }) |
            (Self::UranusBumblebeeHit,
                CampaignCue::UranusOffensiveBumblebeeHit |
                    CampaignCue::UranusOffensiveBumblebeeHitObject { .. }) |
            (Self::UranusBumblebeeDestroyed,
                CampaignCue::UranusOffensiveBumblebeeDestroyed |
                    CampaignCue::UranusOffensiveBumblebeeDestroyedObject { .. }) |
            (Self::FireTankSpotted, CampaignCue::FireTankSpotted { .. }) |
            (Self::FireTankDestroyed, CampaignCue::FireTankDestroyed { .. }) |
            (Self::UranusBargeLost,
                CampaignCue::UranusNewThreatBargeLost |
                    CampaignCue::UranusNewThreatBargeLostObject { .. }) |
            (Self::UranusBargeCharged,
                CampaignCue::UranusNewThreatBargeCharged |
                    CampaignCue::UranusNewThreatBargeChargedObject { .. }) |
            (Self::UranusReinforcements, CampaignCue::UranusNewThreatReinforcements) |
            (Self::UranusNewThreatEnding, CampaignCue::UranusNewThreatEnding { .. }) |
            (Self::UranusDefensiveBriefing, CampaignCue::UranusDefensiveBriefing) |
            (Self::UranusDefensiveRetreatOpened, CampaignCue::UranusDefensiveRetreatOpened) |
            (Self::UranusDefensiveEnding, CampaignCue::UranusDefensiveEnding { .. }) |
            (Self::UranusOffensiveBriefing, CampaignCue::UranusOffensiveBriefing) |
            (Self::UploadTen, CampaignCue::BeenocularsUpload(UploadMilestone::Ten)) |
            (Self::UploadTwentyFour, CampaignCue::BeenocularsUpload(UploadMilestone::TwentyFour)) |
            (Self::UploadFifty, CampaignCue::BeenocularsUpload(UploadMilestone::Fifty)) |
            (Self::UploadSeventyFive, CampaignCue::BeenocularsUpload(UploadMilestone::SeventyFive)) |
            (Self::UploadNinety, CampaignCue::BeenocularsUpload(UploadMilestone::Ninety)) |
            (Self::UranusOffensiveEnding, CampaignCue::UranusOffensiveEnding { .. })
            ),
        }
    }

    pub(crate) fn valid_for(
        self, spec: Option<CampaignDialogueSpec>,
        mut known_ship: impl FnMut(i64) -> bool,
        mut known_map_object: impl FnMut(i64) -> bool,
    ) -> bool {
        match spec {
            Some(CampaignDialogueSpec::PlutoAnomaly {
                scout_id, honeybee_id, gunship_id, ..
            }) =>
                matches!(self, Self::PlutoAnomalyBriefing |
                    Self::PlutoHoneybeeSpotted |
                    Self::PlutoAnomalyHoneybeeSpotted |
                    Self::PlutoScoutWithdrawing |
                    Self::PlutoScoutReport | Self::PlutoScoutReportComplete |
                    Self::PlutoGunshipArrived | Self::PlutoGunshipApproaching |
                    Self::PlutoGunshipArrivalConfirmed |
                    Self::PlutoGunshipContact | Self::PlutoGunshipBriefingComplete |
                    Self::PlutoHoneybeeDestroyed | Self::PlutoAnomalyVictory |
                    Self::PlutoAnomalyDefeat) ||
                match self {
                    Self::PlutoHoneybeeSpottedObject { object_id } |
                    Self::PlutoAnomalyHoneybeeSpottedObject { object_id } |
                    Self::PlutoHoneybeeDestroyedObject { object_id } =>
                        object_id > 0 && object_id == honeybee_id && known_ship(object_id),
                    Self::PlutoScoutWithdrawingObject { object_id } |
                    Self::PlutoScoutReportObject { object_id } |
                    Self::PlutoScoutReportCompleteObject { object_id } =>
                        object_id > 0 && object_id == scout_id && known_ship(object_id),
                    Self::PlutoGunshipBriefingCompleteObject { object_id } |
                    Self::PlutoGunshipContactObject { object_id } |
                    Self::PlutoGunshipArrivedObject { object_id } |
                    Self::PlutoGunshipApproachingObject { object_id } =>
                        object_id > 0 && object_id == gunship_id && known_ship(object_id),
                    _ => false,
                },
            Some(CampaignDialogueSpec::PlutoReinforcements { scout_id, .. }) =>
                matches!(self, Self::PlutoReinforcementsBriefing |
                    Self::PlutoReinforcementsScoutSelected |
                    Self::PlutoReinforcementsCombatReady |
                    Self::PlutoReinforcementsVictory | Self::PlutoReinforcementsDefeat) ||
                matches!(self, Self::PlutoReinforcementsScoutSelectedObject { object_id }
                    if object_id > 0 && object_id == scout_id && known_ship(object_id)),
            Some(CampaignDialogueSpec::NeptuneProduction { .. }) =>
                matches!(self, Self::NeptuneProductionBriefing |
                    Self::NeptuneProductionRetreatOpened | Self::NeptuneProductionEnding |
                    Self::NeptuneProductionEndingOutcome { .. }) ||
                matches!(self, Self::NeptuneProductionWave { number } |
                    Self::NeptuneProductionWaveLine { number, .. } if number > 0),
            Some(CampaignDialogueSpec::UranusDefensive { .. }) =>
                matches!(self, Self::UranusDefensiveBriefing |
                    Self::UranusDefensiveRetreatOpened | Self::UranusDefensiveEnding |
                    Self::UranusDefensiveEndingOutcome { .. }) ||
                matches!(self, Self::UranusDefensiveWave { number } |
                    Self::UranusDefensiveWaveLine { number, .. } if (1..=6).contains(&number)),
            Some(CampaignDialogueSpec::UranusOffensive { bumblebee_id, .. }) =>
                matches!(self, Self::UranusBumblebeeSpotted |
                    Self::UranusBumblebeeHit | Self::UranusBumblebeeDestroyed |
                    Self::UranusOffensiveBriefing | Self::UranusOffensiveEnding |
                    Self::UranusOffensiveEndingOutcome { .. }) ||
                match self {
                    Self::UranusBumblebeeSpottedObject { object_id } |
                    Self::UranusBumblebeeHitObject { object_id } |
                    Self::UranusBumblebeeDestroyedObject { object_id } =>
                        object_id > 0 && object_id == bumblebee_id && known_ship(object_id),
                    _ => false,
                },
            Some(CampaignDialogueSpec::TitaniaMinesweeper { .. }) =>
                matches!(self, Self::MinesweeperBriefing | Self::FireTankSpotted |
                    Self::FireTankDestroyed | Self::MinesweeperVictory |
                    Self::MinesweeperDefeat) ||
                matches!(self,
                    Self::FireTankSpottedObject { object_id } |
                    Self::FireTankDestroyedObject { object_id }
                        if object_id > 0 && known_map_object(object_id)),
            Some(CampaignDialogueSpec::TitaniaBeenoculars { .. }) =>
                matches!(self, Self::BeenocularsBriefing |
                    Self::BeenocularsBriefingFireStatus { .. } | Self::UploadTen |
                    Self::UploadTwentyFour | Self::UploadFifty |
                    Self::UploadSeventyFive | Self::UploadNinety |
                    Self::BeenocularsVictory | Self::BeenocularsDefeat),
            Some(CampaignDialogueSpec::UranusNewThreat { barges, .. }) =>
                matches!(self, Self::UranusNewThreatBriefing |
                    Self::UranusBargeLost | Self::UranusBargeCharged |
                    Self::UranusReinforcements | Self::UranusNewThreatEnding |
                    Self::UranusNewThreatEndingOutcome { .. }) ||
                match self {
                    Self::UranusBargeLostObject { object_id } |
                    Self::UranusBargeChargedObject { object_id } =>
                        object_id > 0 && barges.contains(&object_id) && known_ship(object_id),
                    _ => false,
                },
            Some(CampaignDialogueSpec::PlutoPushback { .. }) =>
                matches!(self, Self::PlutoPushbackBriefing |
                    Self::PlutoPushbackBriefingSpeakerMask { .. } |
                    Self::PlutoPushbackCombatReady |
                    Self::PlutoPushbackVictory | Self::PlutoPushbackDefeat),
            Some(CampaignDialogueSpec::NeptuneSeizeMeans { .. }) =>
                matches!(self, Self::NeptuneSeizeBriefing |
                    Self::NeptuneSeizeVictory | Self::NeptuneSeizeDefeat),
            Some(CampaignDialogueSpec::NeptunePressingForward { .. }) =>
                matches!(self, Self::NeptunePressingForwardBriefing |
                    Self::NeptunePressingForwardVictory |
                    Self::NeptunePressingForwardDefeat |
                    Self::NeptunePressingForwardDefeatFactoryStatus { .. }),
            Some(CampaignDialogueSpec::PlutoEvacuation { .. }) =>
                matches!(self, Self::PlutoEvacuationBriefing |
                    Self::PlutoEvacuationBriefingSpeakerMask { .. } |
                    Self::PlutoEvacuationSplitterShot |
                    Self::PlutoEvacuationYellowJacketHit |
                    Self::PlutoEvacuationComplete |
                    Self::PlutoEvacuationCompleteOutcome { .. }) ||
                matches!(self, Self::PlutoEvacuationYellowJacketHitBy { ship_id, target_id }
                    if ship_id > 0 && target_id > 0 && ship_id != target_id &&
                        known_ship(ship_id) && known_ship(target_id)) ||
                matches!(self, Self::PlutoEvacuationSplitterShotBy {
                    ship_id, slot,
                } if ship_id > 0 && slot < 5 && known_ship(ship_id)),
            None => false,
        }
    }
}

/// Every mission event is evaluated against the canonical fixed-tick
/// simulation and its original Level notification stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum NativeMissionEvent {
    CampaignCue(NativeMissionCue),
    ShipDestroyed(i64),
    /// An effective physical hit or collision against this source ship.
    ShipDamaged(i64),
    /// The original map-boundary extraction and WarpGate callbacks are
    /// different source events, each preserving actual FleetShip cargo.
    ShipExtracted(i64),
    ShipWarped(i64),
    /// Only the canonical physical MapObject death event can release this.
    /// Stable Level entity IDs never alias a ship or a replacement collider.
    MapObjectDestroyed(i64),
    /// Real MiningAsteroid.Kill(false), never an inferred ore counter.
    MiningAsteroidDepleted(i64),
}

impl NativeMissionEvent {
    pub(crate) fn valid_for(
        self, campaign: Option<CampaignDialogueSpec>,
        mut known_ship: impl FnMut(i64) -> bool,
        mut known_map_object: impl FnMut(i64) -> bool,
        mut known_mining_asteroid: impl FnMut(i64) -> bool,
    ) -> bool {
        match self {
            Self::CampaignCue(cue) =>
                cue.valid_for(campaign, known_ship, known_map_object),
            Self::ShipDestroyed(id) |
            Self::ShipDamaged(id) |
            Self::ShipExtracted(id) |
            Self::ShipWarped(id) => id > 0 && known_ship(id),
            Self::MapObjectDestroyed(id) => id > 0 && known_map_object(id),
            Self::MiningAsteroidDepleted(id) =>
                id > 0 && known_mining_asteroid(id),
        }
    }

    pub(crate) fn fired(
        self, tick: u64, world: &bees_sim::combat_world::CombatWorld,
        events: &bees_gameplay::level_events::NativeLevelEventProcessor,
    ) -> bool {
        match self {
            Self::CampaignCue(cue) =>
                events.campaign_cue_fired(tick, |current| cue.matches(current)),
            Self::ShipDestroyed(id) => world.events().iter().any(|event|
                matches!(event,
                    bees_sim::combat_world::CombatEvent::ShipDied {
                        victim_id, end_kill: false, ..
                    } if *victim_id == id
                )
            ),
            Self::ShipDamaged(id) => world.events().iter().any(|event| match event {
                bees_sim::combat_world::CombatEvent::Hit(hit) =>
                    hit.target_id == id && hit.delta.applied_damage > 0,
                bees_sim::combat_world::CombatEvent::UnattributedDamage { target_id, delta } =>
                    *target_id == id && delta.applied_damage > 0,
                _ => false,
            }),
            Self::ShipExtracted(id) => world.events().iter().any(|event|
                matches!(event,
                    bees_sim::combat_world::CombatEvent::ShipExtracted { ship_id, .. }
                        if *ship_id == id
                )
            ),
            Self::ShipWarped(id) => world.events().iter().any(|event|
                matches!(event,
                    bees_sim::combat_world::CombatEvent::ShipWarped { ship_id, .. }
                        if *ship_id == id
                )
            ),
            Self::MapObjectDestroyed(id) => world.map_object_destroyed_this_tick(id),
            Self::MiningAsteroidDepleted(id) => world.events().iter().any(|event|
                matches!(event,
                    bees_sim::combat_world::CombatEvent::MiningAsteroidDepleted { obstacle_id }
                        if *obstacle_id == id
                )
            ),
        }
    }

}
