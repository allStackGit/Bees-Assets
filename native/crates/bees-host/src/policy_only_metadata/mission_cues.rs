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
    PlutoAnomalyHoneybeeSpotted,
    PlutoScoutWithdrawing,
    PlutoScoutReport,
    PlutoScoutReportComplete,
    PlutoGunshipBriefingComplete,
    PlutoGunshipContact,
    PlutoHoneybeeDestroyed,
    PlutoGunshipArrived,
    PlutoGunshipApproaching,
    PlutoGunshipArrivalConfirmed,
    PlutoAnomalyVictory,
    PlutoAnomalyDefeat,
    PlutoReinforcementsBriefing,
    PlutoReinforcementsScoutSelected,
    PlutoReinforcementsCombatReady,
    PlutoReinforcementsVictory,
    PlutoReinforcementsDefeat,
    MinesweeperBriefing,
    MinesweeperVictory,
    MinesweeperDefeat,
    BeenocularsBriefing,
    BeenocularsVictory,
    BeenocularsDefeat,
    PlutoPushbackBriefing,
    PlutoPushbackVictory,
    PlutoPushbackDefeat,
    NeptunePressingForwardBriefing,
    NeptunePressingForwardVictory,
    NeptunePressingForwardDefeat,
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
    PlutoEvacuationSplitterShot,
    PlutoEvacuationYellowJacketHit,
    PlutoEvacuationComplete,
    UranusNewThreatBriefing,
    UranusNewThreatEndingOutcome {
        barges_survived: bool,
        has_cruiser: bool,
    },
    /// The actual wave arrival, not a guessed elapsed-time trigger.
    /// Its selected narrative line remains unrelated to order scheduling.
    NeptuneProductionWave { number: u32 },
    UranusDefensiveWave { number: u8 },
    UranusBumblebeeSpotted,
    UranusBumblebeeHit,
    UranusBumblebeeDestroyed,
    FireTankSpotted,
    /// A particular real discovered Fire Tank, not any member of a field.
    /// Scripts may begin point-fire only after this exact contact.
    FireTankSpottedObject { object_id: i64 },
    FireTankDestroyed,
    FireTankDestroyedObject { object_id: i64 },
    UranusBargeLost,
    UranusBargeCharged,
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
            (Self::UranusDefensiveWave { number: expected },
                CampaignCue::UranusDefensiveWave { number, .. }) => expected == number,
            (Self::FireTankSpottedObject { object_id: expected },
                CampaignCue::FireTankSpotted { object_id }) => expected == object_id,
            (Self::FireTankDestroyedObject { object_id: expected },
                CampaignCue::FireTankDestroyed { object_id }) => expected == object_id,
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
            pair => matches!(pair,
            (Self::PlutoAnomalyBriefing, CampaignCue::PlutoAnomalyBriefing) |
            (Self::PlutoHoneybeeSpotted,
                CampaignCue::PlutoAnomalyHoneybeeSpotted | CampaignCue::PlutoAnomalyScoutWithdrawing) |
            (Self::PlutoAnomalyHoneybeeSpotted, CampaignCue::PlutoAnomalyHoneybeeSpotted) |
            (Self::PlutoScoutWithdrawing, CampaignCue::PlutoAnomalyScoutWithdrawing) |
            (Self::PlutoScoutReportComplete, CampaignCue::PlutoAnomalyScoutReportComplete) |
            (Self::PlutoScoutReport, CampaignCue::PlutoAnomalyScoutReport) |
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
            (Self::PlutoEvacuationSplitterShot, CampaignCue::PlutoEvacuationSplitterShot) |
            (Self::PlutoEvacuationYellowJacketHit, CampaignCue::PlutoEvacuationYellowJacketHit) |
            (Self::PlutoEvacuationComplete, CampaignCue::PlutoEvacuationComplete { .. }) |
            (Self::UranusNewThreatBriefing, CampaignCue::UranusNewThreatBriefing) |
            (Self::UranusBumblebeeSpotted, CampaignCue::UranusOffensiveBumblebeeSpotted) |
            (Self::UranusBumblebeeHit, CampaignCue::UranusOffensiveBumblebeeHit) |
            (Self::UranusBumblebeeDestroyed, CampaignCue::UranusOffensiveBumblebeeDestroyed) |
            (Self::FireTankSpotted, CampaignCue::FireTankSpotted { .. }) |
            (Self::FireTankDestroyed, CampaignCue::FireTankDestroyed { .. }) |
            (Self::UranusBargeLost, CampaignCue::UranusNewThreatBargeLost) |
            (Self::UranusBargeCharged, CampaignCue::UranusNewThreatBargeCharged) |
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

    pub(crate) fn valid_for(self, spec: Option<CampaignDialogueSpec>) -> bool {
        match spec {
            Some(CampaignDialogueSpec::PlutoAnomaly { .. }) =>
                matches!(self, Self::PlutoAnomalyBriefing |
                    Self::PlutoHoneybeeSpotted |
                    Self::PlutoAnomalyHoneybeeSpotted |
                    Self::PlutoScoutWithdrawing |
                    Self::PlutoScoutReport | Self::PlutoScoutReportComplete |
                    Self::PlutoGunshipArrived | Self::PlutoGunshipApproaching |
                    Self::PlutoGunshipArrivalConfirmed |
                    Self::PlutoGunshipContact | Self::PlutoGunshipBriefingComplete |
                    Self::PlutoHoneybeeDestroyed | Self::PlutoAnomalyVictory |
                    Self::PlutoAnomalyDefeat),
            Some(CampaignDialogueSpec::PlutoReinforcements { .. }) =>
                matches!(self, Self::PlutoReinforcementsBriefing |
                    Self::PlutoReinforcementsScoutSelected |
                    Self::PlutoReinforcementsCombatReady |
                    Self::PlutoReinforcementsVictory | Self::PlutoReinforcementsDefeat),
            Some(CampaignDialogueSpec::NeptuneProduction { .. }) =>
                matches!(self, Self::NeptuneProductionBriefing |
                    Self::NeptuneProductionRetreatOpened | Self::NeptuneProductionEnding |
                    Self::NeptuneProductionEndingOutcome { .. }) ||
                matches!(self, Self::NeptuneProductionWave { number } if number > 0),
            Some(CampaignDialogueSpec::UranusDefensive { .. }) =>
                matches!(self, Self::UranusDefensiveBriefing |
                    Self::UranusDefensiveRetreatOpened | Self::UranusDefensiveEnding |
                    Self::UranusDefensiveEndingOutcome { .. }) ||
                matches!(self, Self::UranusDefensiveWave { number } if (1..=6).contains(&number)),
            Some(CampaignDialogueSpec::UranusOffensive { .. }) =>
                matches!(self, Self::UranusBumblebeeSpotted |
                    Self::UranusBumblebeeHit | Self::UranusBumblebeeDestroyed |
                    Self::UranusOffensiveBriefing | Self::UranusOffensiveEnding |
                    Self::UranusOffensiveEndingOutcome { .. }),
            Some(CampaignDialogueSpec::TitaniaMinesweeper { .. }) =>
                matches!(self, Self::MinesweeperBriefing | Self::FireTankSpotted |
                    Self::FireTankDestroyed | Self::MinesweeperVictory |
                    Self::MinesweeperDefeat) ||
                matches!(self,
                    Self::FireTankSpottedObject { object_id } |
                    Self::FireTankDestroyedObject { object_id } if object_id > 0),
            Some(CampaignDialogueSpec::TitaniaBeenoculars { .. }) =>
                matches!(self, Self::BeenocularsBriefing | Self::UploadTen |
                    Self::UploadTwentyFour | Self::UploadFifty |
                    Self::UploadSeventyFive | Self::UploadNinety |
                    Self::BeenocularsVictory | Self::BeenocularsDefeat),
            Some(CampaignDialogueSpec::UranusNewThreat { .. }) =>
                matches!(self, Self::UranusNewThreatBriefing |
                    Self::UranusBargeLost | Self::UranusBargeCharged |
                    Self::UranusReinforcements | Self::UranusNewThreatEnding |
                    Self::UranusNewThreatEndingOutcome { .. }),
            Some(CampaignDialogueSpec::PlutoPushback { .. }) =>
                matches!(self, Self::PlutoPushbackBriefing |
                    Self::PlutoPushbackVictory | Self::PlutoPushbackDefeat),
            Some(CampaignDialogueSpec::NeptuneSeizeMeans { .. }) =>
                matches!(self, Self::NeptuneSeizeBriefing |
                    Self::NeptuneSeizeVictory | Self::NeptuneSeizeDefeat),
            Some(CampaignDialogueSpec::NeptunePressingForward { .. }) =>
                matches!(self, Self::NeptunePressingForwardBriefing |
                    Self::NeptunePressingForwardVictory |
                    Self::NeptunePressingForwardDefeat),
            Some(CampaignDialogueSpec::PlutoEvacuation { .. }) =>
                matches!(self, Self::PlutoEvacuationBriefing |
                    Self::PlutoEvacuationSplitterShot |
                    Self::PlutoEvacuationYellowJacketHit |
                    Self::PlutoEvacuationComplete),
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
        known_ship: impl FnOnce(i64) -> bool,
        known_map_object: impl FnOnce(i64) -> bool,
        known_mining_asteroid: impl FnOnce(i64) -> bool,
    ) -> bool {
        match self {
            Self::CampaignCue(cue) => cue.valid_for(campaign),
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
