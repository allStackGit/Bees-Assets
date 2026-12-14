//! Authored battle lists and progress derived from completed runs.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use bees_host::unity_scene_snapshot::{NativePurchasedShip, NativeCreatedSquad, NativeSavedSquadTactics};
use serde_json::{json, Value};

use super::{invalid, CampaignOutcome, CampaignFleetShipOutcome};
use bees_host::fleet_inventory::{
    NativeFleetCareerHistory, NativeFleetCombatStats, NativeFleetRankMetric, NativePlayerMatchCounts,
};

/// Exclusive campaign owner for the native menu, headless missions and
/// all fleet edits. A stable OS lock survives as a pathname, but ownership
/// automatically releases when the process dies. Never unlink the lock inode:
/// a second writer could otherwise lock a replacement inode concurrently.
///
/// A legacy PID-file owner is not assumed dead. Its old filename remains a
/// permanent marker, so pre-migration binaries cannot create a parallel
/// campaign writer while the OS-locked native host owns the career ledger.
pub struct CampaignWriterLease {
    _file: fs::File,
}

impl CampaignWriterLease {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        fs::create_dir_all(root)?;
        let lock_path = root.join("campaign-writer.lease");
        match fs::symlink_metadata(&lock_path) {
            Ok(metadata) if !metadata.file_type().is_file() =>
                return Err(invalid("campaign writer lease must be a regular file")),
            Ok(_) => {},
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error),
        }
        let file = fs::OpenOptions::new().read(true).write(true).create(true)
            .open(&lock_path)?;
        match file.try_lock() {
            Ok(()) => {},
            Err(TryLockError::WouldBlock) =>
                return Err(invalid(format!(
                    "native campaign writer is already active: {}", root.display(),
                ))),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        super::career_saves::ensure_writable(root)?;
        let marker_path = root.join("campaign-writer.lock");
        const OWNER: &str = "native-os-campaign-writer-v1\n";
        match fs::symlink_metadata(&marker_path) {
            Ok(metadata) if !metadata.file_type().is_file() =>
                return Err(invalid("campaign writer marker must be a regular file")),
            Ok(_) => {
                let mut marker = String::new();
                fs::File::open(&marker_path)?.take(64).read_to_string(&mut marker)?;
                if marker != OWNER {
                    return Err(invalid(format!(
                        "legacy campaign writer PID marker at {} requires confirmation that its original process has stopped before one-time removal",
                        marker_path.display(),
                    )));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let mut marker = fs::OpenOptions::new().write(true).create_new(true)
                    .open(&marker_path)?;
                marker.write_all(OWNER.as_bytes())?;
                marker.sync_all()?;
                #[cfg(unix)]
                fs::File::open(root)?.sync_all()?;
            }
            Err(error) => return Err(error),
        }
        Ok(Self { _file: file })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BattleEntry {
    pub title: String,
    pub config: PathBuf,
    pub mission: Option<Mission>,
}

impl BattleEntry {
    pub fn configurations(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.config.as_path()).chain(
            self.mission.iter().flat_map(|mission|
                mission.on_victory.iter().chain(mission.on_defeat.iter())
                    .map(|route| route.config.as_path())),
        )
    }

    pub fn config_for(&self, progress: &CampaignProgress<'_>) -> &Path {
        let Some(mission) = &self.mission else { return self.config.as_path() };
        if let Some(route) = mission.on_victory.as_ref()
            .filter(|route| progress.latest_victory(&route.mission)) {
            return route.config.as_path();
        }
        mission.on_defeat.as_ref().filter(|route|
            progress.latest_defeat(&route.mission)
        ).map_or(self.config.as_path(), |route| route.config.as_path())
    }
}

/// The original pre-level travel dialogues reference only committed
/// career outcomes. No parallel story or save ledger is needed.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CampaignIntermission {
    PlutoToNeptune,
    NeptuneToTitania,
    TitaniaToUranus { prior_titania_mission: Option<String> },
}

impl CampaignIntermission {
    pub fn resolve(&self, progress: &CampaignProgress<'_>)
        -> bees_host::presentation::NativeCampaignIntermission
    {
        use bees_host::presentation::NativeCampaignIntermission as Native;
        match self {
            Self::PlutoToNeptune => Native::PlutoToNeptune,
            Self::NeptuneToTitania => Native::NeptuneToTitania,
            Self::TitaniaToUranus { prior_titania_mission } =>
                Native::TitaniaToUranus {
                    ami_survived: prior_titania_mission.as_deref()
                        .is_some_and(|id| progress.latest_victory(id)),
                },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mission {
    pub id: String,
    pub player_side: i32,
    /// Original Unity LevelOptions.HasPreLevelIntro controls only the
    /// mission-specific preparation screen, not interplanetary dialogue.
    #[serde(default)]
    pub has_pre_level_intro: Option<bool>,
    /// Original Unity LevelOptions details shown while preparing a mission.
    #[serde(default)]
    pub level_details: Option<String>,
    /// Original Challenge enemy counts before filtering through the
    /// profile's source VisibleBeeShipTypes list.
    #[serde(default)]
    pub enemy_ship_counts: Vec<EnemyShipCount>,
    /// Source Codex entries awarded at mission ending, independent of
    /// whether this battle advances the campaign or grants FleetShips.
    #[serde(default)]
    pub codex_reveals: Vec<CampaignCodexReveal>,
    /// Permanent source career-mode entitlements granted by this ending.
    #[serde(default)]
    pub mode_unlocks: Vec<CampaignModeUnlock>,
    #[serde(default)]
    freeplay_reveals: Vec<CampaignFreeplayReveal>,
    /// Exactly Unity Stage.RecordStats for this authored mission; a
    /// successful battle must not invent FleetShip career progression
    /// if its source stage deliberately disables stat recording.
    #[serde(default)]
    pub record_fleet_stats: bool,
    /// Unity CollectMinedMineralsForPlayer is a stage ending action,
    /// not a default reward on every completed battle. Only explicitly
    /// designated authored missions credit the player account.
    #[serde(default)]
    pub bank_player_minerals: bool,
    /// Source Neptune Of Production credits all surviving FleetShip mined
    /// TSV even if the last active ship retreats and the encounter ends.
    /// Default banking remains victory-only for existing authored games.
    #[serde(default)]
    pub bank_on_finished: bool,
    /// Source endings that add the physical match score on victory only.
    #[serde(default)]
    pub score_on_victory_only: bool,
    /// Neptune I defeat converts surviving Bee FleetShips' real mining
    /// credit to unassigned Bumblebee, Leafcutter and Hornet reserves.
    /// Prices are the source full-health TSV in that exact greedy order.
    #[serde(default)]
    pub defeat_salvage_prices: Option<[u64; 3]>,
    #[serde(default)]
    pub intermission: Option<CampaignIntermission>,
    #[serde(default)]
    pub preparation: Option<bees_host::presentation::NativeCampaignPreparation>,
    /// Opt-in historical FleetShip deaths on the next authored Level.
    /// Only ships belonging to the player side are removed at setup;
    /// opposing authored forces remain owned by their scenario.
    #[serde(default)]
    pub persist_fleet_losses: bool,
    /// Opt-in original Bee career continuity. Only real source FleetShip
    /// IDs already retired in committed campaign encounters are omitted;
    /// fresh generated reinforcement hulls remain unrelated.
    #[serde(default)]
    pub persist_enemy_fleet_losses: bool,
    /// Source mission-ending action that permanently sacrifices every
    /// currently owned FleetShip of the listed classes on defeat,
    /// including ships in reserve rather than deployed in the last Level.
    #[serde(default)]
    pub retire_on_defeat_types: Vec<u8>,
    /// Derive the campaign's scientist-contact dialogue from one earlier
    /// committed stage, rather than a static scene authoring assumption.
    #[serde(default)]
    pub met_scientists_after: Option<String>,
    /// Alternative earlier stages that can establish source scientist
    /// contact. The dialogue is enabled once any one is committed.
    #[serde(default)]
    pub met_scientists_after_any: Vec<String>,
    #[serde(default)]
    pub requires: Vec<String>,
    /// Optional alternative source campaign routes. Each prerequisite is
    /// a prior committed mission outcome; at least one must match. This
    /// supports original defeat-skip branches without fabricating a win
    /// or marking a skipped Level as played.
    #[serde(default)]
    unlock_if_any: Vec<OutcomePrerequisite>,
    /// One-time physical FleetShip rewards for the first verified victory.
    /// Type/TSV and SavedSquad must be supported by the same authored
    /// native scenes as ordinary purchases. No currency is spent.
    #[serde(default)]
    pub victory_grants: Vec<VictoryShipGrant>,
    /// New persistent SavedSquads earned once on a victorious mission.
    /// The existing native squad installer clones the authored player
    /// command template; these are never live during the awarding battle.
    #[serde(default)]
    pub victory_squads: Vec<VictorySquadGrant>,
    #[serde(default)]
    advance_on: AdvanceOn,
    /// Source campaign endings such as Pluto 3 can award ships after a
    /// completed defeat. The default remains the original victory gate.
    #[serde(default)]
    grant_on: AdvanceOn,
    /// Source Pluto IV evacuation pays a varying subset of its authored
    /// maximum fleet rewards, derived from the *real* survival clock and
    /// the threshold table authored from Unity's ending method.
    #[serde(default)]
    pub evacuation_rewards: bool,
    #[serde(default)]
    evacuation_reward_tiers: Vec<CampaignEvacuationRewardTier>,
    on_victory: Option<MissionRoute>,
    on_defeat: Option<MissionRoute>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnemyShipCount {
    pub ship_type: u8,
    pub count: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CampaignCodexReveal {
    ship_type: u8,
    #[serde(default)]
    on: AdvanceOn,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignModeUnlock {
    HumanFreeplay,
    BeeFreeplay,
    HumanChallenge,
    FishTank,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CampaignEvacuationReward {
    pub(super) ship_type: u8,
    pub(super) count: u32,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CampaignEvacuationRewardTier {
    pub(super) minimum_evacuated: u32,
    pub(super) maximum_evacuated: u32,
    pub(super) ships: Vec<CampaignEvacuationReward>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CampaignFreeplayReveal {
    side: i32,
    ship_type: u8,
    #[serde(default)]
    on: AdvanceOn,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VictoryShipGrant {
    pub ship_type: u8,
    pub count: u32,
    pub saved_squad_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VictorySquadGrant {
    pub saved_squad_id: i64,
    pub template_saved_squad_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MissionRoute {
    mission: String,
    config: PathBuf,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OutcomePrerequisite {
    mission: String,
    result: RequiredOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum RequiredOutcome {
    Finished,
    Victory,
    Defeat,
}

impl OutcomePrerequisite {
    fn satisfied(&self, progress: &CampaignProgress<'_>) -> bool {
        match self.result {
            RequiredOutcome::Finished => progress.completed(&self.mission),
            RequiredOutcome::Victory => progress.latest_victory(&self.mission),
            RequiredOutcome::Defeat => progress.latest_defeat(&self.mission),
        }
    }

    fn permanently_satisfied(&self, progress: &CampaignProgress<'_>) -> bool {
        match self.result {
            RequiredOutcome::Finished => progress.completed(&self.mission),
            RequiredOutcome::Victory => progress.missions.get(self.mission.as_str())
                .is_some_and(|result| result.ever_victorious),
            RequiredOutcome::Defeat => progress.missions.get(self.mission.as_str())
                .is_some_and(|result| result.ever_defeated),
        }
    }
}

pub(super) fn evacuation_reward_count(mission: &Mission, ship_type: u8, evacuated: u32) -> u32 {
    mission.evacuation_reward_tiers.iter()
        .find(|tier| tier.minimum_evacuated <= evacuated &&
            evacuated <= tier.maximum_evacuated)
        .and_then(|tier| tier.ships.iter().find(|reward| reward.ship_type == ship_type))
        .map_or(0, |reward| reward.count)
}

pub(super) fn surviving_fleet_minerals(
    fleet: &[CampaignFleetShipOutcome], side: i32,
) -> io::Result<u64> {
    fleet.iter().filter(|ship| ship.side == side && ship.is_dead == Some(false))
        .try_fold(0_u64, |total, ship| {
            let mined = u64::try_from(ship.minerals_mined_this_level)
                .map_err(|_| invalid("negative FleetShip mineral credit"))?;
            total.checked_add(mined).ok_or_else(|| invalid("FleetShip mineral credit overflow"))
        })
}

impl Mission {
    pub(super) fn evacuation_reward_tiers(&self) -> &[CampaignEvacuationRewardTier] {
        &self.evacuation_reward_tiers
    }

    pub fn grants_mode_unlock(&self, unlock: CampaignModeUnlock) -> bool {
        self.mode_unlocks.contains(&unlock)
    }

    pub fn has_outcome_alternatives(&self) -> bool {
        !self.unlock_if_any.is_empty()
    }

    pub fn grants_on_finished(&self) -> bool {
        matches!(self.grant_on, AdvanceOn::Finished)
    }

    fn evacuation_rewards_valid(&self) -> bool {
        if !self.evacuation_rewards {
            return self.evacuation_reward_tiers.is_empty();
        }
        if self.evacuation_reward_tiers.is_empty() { return false; }
        let mut tiers = self.evacuation_reward_tiers.iter().collect::<Vec<_>>();
        tiers.sort_by_key(|tier| tier.minimum_evacuated);
        if tiers.first().is_none_or(|tier| tier.minimum_evacuated != 0) ||
            tiers.last().is_none_or(|tier| tier.maximum_evacuated != 60) ||
            tiers.iter().any(|tier| tier.minimum_evacuated > tier.maximum_evacuated ||
                tier.ships.is_empty() || {
                    let mut types = HashSet::new();
                    tier.ships.iter().any(|reward| reward.ship_type >= 23 ||
                        reward.count == 0 || !types.insert(reward.ship_type))
                }) ||
            tiers.windows(2).any(|pair|
                pair[0].maximum_evacuated.checked_add(1) !=
                    Some(pair[1].minimum_evacuated))
        {
            return false;
        }
        let maximum = tiers.iter().find(|tier|
            tier.minimum_evacuated <= 60 && tier.maximum_evacuated >= 60
        ).expect("validated evacuation tiers cover 60");
        let mut expected = HashMap::new();
        for reward in &maximum.ships {
            expected.insert(reward.ship_type, reward.count);
        }
        let mut authored = HashMap::new();
        for grant in &self.victory_grants {
            *authored.entry(grant.ship_type).or_insert(0_u32) += grant.count;
        }
        expected == authored
    }

    pub fn advances_on_finished(&self) -> bool {
        matches!(self.advance_on, AdvanceOn::Finished)
    }

    fn completes_with(&self, victory: bool) -> bool {
        victory || self.advances_on_finished()
    }

    pub fn unlocked(&self, progress: &CampaignProgress<'_>) -> bool {
        self.requires.iter().all(|id| progress.completed(id)) &&
            (self.unlock_if_any.is_empty() ||
                self.unlock_if_any.iter().any(|route| route.satisfied(progress)))
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AdvanceOn {
    #[default]
    Victory,
    Finished,
}

impl AdvanceOn {
    fn grants_visibility(self, result: &MissionProgress) -> bool {
        match self {
            Self::Finished => result.attempted,
            Self::Victory => result.ever_victorious,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnityCareerMode {
    Campaign,
    Challenge,
}

#[derive(Debug)]
pub(super) struct MissingUnityOutcome {
    pub(super) level: usize,
    branching: bool,
}

impl std::fmt::Display for MissingUnityOutcome {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let level = if self.branching { "branching level" } else { "level" };
        write!(formatter, "Unity resume needs the saved victory or defeat for {level} {}", self.level)
    }
}

impl std::error::Error for MissingUnityOutcome {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BattleCatalog {
    pub campaign_id: Option<String>,
    pub battles: Vec<BattleEntry>,
    /// Baseline original Codex visibility. An absent source contract keeps
    /// historical custom catalogs' source-sighting behavior unchanged.
    #[serde(default)]
    pub codex_initial: Vec<u8>,
    /// The original new account's FreePlay ship pool for Bees and Humans.
    #[serde(default)]
    pub freeplay_initial: Option<[Vec<u8>; 2]>,
    /// An explicitly authored ship shop. Prices are the source
    /// ConfigData.GetShipInfo(type).Tsv and must match the canonical
    /// full-health ship prototype on every native campaign scene.
    #[serde(default)]
    pub buildable_ships: Vec<BuildableShip>,
    /// Unity Configuration.MaxSquadSize for this authored campaign.
    /// Required for a shop: buying ships must not bypass the saved-squad
    /// capacity limit or change the canonical game roster contract.
    #[serde(default)]
    pub max_squad_ships: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildableShip {
    pub player_side: i32,
    pub ship_type: u8,
    /// Canonical authored MaxTSV, required for every purchased or
    /// awarded FleetShip. A victory grant never debits this price.
    pub price_tsv: u64,
    /// Some source classes can only be earned in a mission. They still
    /// use this same class/scene contract, but never appear in the shop.
    #[serde(default = "default_purchasable")]
    pub purchasable: bool,
    /// Campaign prerequisites for purchasing this class.
    #[serde(default)]
    pub unlocked_after: Vec<String>,
    /// Alternative source mission outcomes that unlock this class.
    #[serde(default)]
    unlocked_if_any: Vec<OutcomePrerequisite>,
}

fn default_purchasable() -> bool { true }

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignPurchase {
    campaign_id: String,
    player_side: i32,
    ship: NativePurchasedShip,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignSquadCreation {
    campaign_id: String,
    squad: NativeCreatedSquad,
}

/// The first atomic fleet edit starts the ordered append-only stream.
/// Older per-kind receipts replay first; subsequent edits are applied
/// in publication order regardless of edit kind.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum CampaignSequencedEdit {
    Duplicate {
        squad: NativeCreatedSquad,
        purchased_ids: Vec<i64>,
        authored: Vec<(i64, u8)>,
        tactics: NativeSavedSquadTactics,
    },
    Purchase(CampaignPurchase),
    BatchPurchase {
        player_side: i32,
        ships: Vec<NativePurchasedShip>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refills: Vec<CampaignCasualtyRefill>,
    },
    Transfer(CampaignTransfer),
    /// Atomic, ordered reserve/fleet reorganization. Each recorded source
    /// is verified before ANY current owner is changed.
    BatchTransfer {
        side: i32,
        transfers: Vec<(i64, i64, i64)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refills: Vec<CampaignCasualtyRefill>,
    },
    BatchAuthoredAssignments {
        side: i32,
        assignments: Vec<CampaignAuthoredAssignment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refills: Vec<CampaignCasualtyRefill>,
    },
    BatchFleetMove {
        side: i32,
        assignments: Vec<CampaignAuthoredAssignment>,
        transfers: Vec<(i64, i64, i64)>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refills: Vec<CampaignCasualtyRefill>,
    },
    ReserveRefills { side: i32, refills: Vec<CampaignCasualtyRefill> },
    AuthoredAssignment(CampaignAuthoredAssignment),
    Tactics(CampaignTacticsEdit),
    SquadName(CampaignSquadNameEdit),
    FleetName(CampaignFleetShipNameEdit),
    Create(CampaignSquadCreation),
    Retire(CampaignSquadRetirementWithReserve),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignSequencedReceipt {
    campaign_id: String,
    edit: CampaignSequencedEdit,
}


/// Tombstone for a user-created SavedSquad with no live fleet assignments.
/// Historical battle receipts and permanent IDs remain intact.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignSquadRetirement {
    campaign_id: String,
    side: i32,
    saved_squad_id: i64,
}

/// A squad deletion and every resulting reserve transfer form one career
/// transaction. Nothing is applied if the receipt is incomplete or forged.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignSquadRetirementWithReserve {
    campaign_id: String,
    side: i32,
    saved_squad_id: i64,
    purchased_fleet_ids: Vec<i64>,
    authored_fleet_ids: Vec<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    refills: Vec<CampaignCasualtyRefill>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CampaignCasualtyRefill {
    pub fleet_ship_id: i64,
    pub casualty_fleet_ship_id: i64,
    pub destination_saved_squad_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formation_offset: Option<[f32; 2]>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub inherit_placement: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reposition_existing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CampaignCasualtySlot {
    pub saved_squad_id: i64,
    pub offset: [f32; 2],
}

fn is_false(value: &bool) -> bool { !*value }

/// Transfer the saved per-ship edit together with the vacancy so the
/// replacement owns it in the editor and can later move or reset it.
pub(super) fn inherit_refill_placements(
    side: i32, tactics: &mut [NativeSavedSquadTactics], refills: &[CampaignCasualtyRefill],
) {
    // Tactics are append-only, so duplicate squad identities resolve to the
    // first row just as `iter().find` did below. Index only rows targeted by
    // this batch, avoiding placement-index allocations for unrelated history.
    let mut requested_squads = refills.iter().filter(|refill| refill.inherit_placement)
        .map(|refill| (side, refill.destination_saved_squad_id))
        .collect::<HashSet<_>>();
    let mut tactic_rows = HashMap::with_capacity(requested_squads.len());
    let mut placements = HashMap::<(usize, i64), VecDeque<usize>>::new();
    for (row_index, row) in tactics.iter().enumerate() {
        let key = (row.side, row.saved_squad_id);
        if !requested_squads.remove(&key) { continue; }
        tactic_rows.insert(key, row_index);
        if let Some(row_placements) = &row.placements {
            for (placement_index, placement) in row_placements.iter().enumerate() {
                placements.entry((row_index, placement.fleet_ship_id))
                    .or_default().push_back(placement_index);
            }
        }
    }
    for refill in refills.iter().filter(|refill| refill.inherit_placement) {
        let Some(&row_index) = tactic_rows.get(&(side, refill.destination_saved_squad_id))
        else { continue };
        let target_key = (row_index, refill.fleet_ship_id);
        if placements.contains_key(&target_key) {
            continue;
        }
        let casualty_key = (row_index, refill.casualty_fleet_ship_id);
        let Some(placement_index) = placements.get_mut(&casualty_key)
            .and_then(VecDeque::pop_front) else { continue };
        if placements.get(&casualty_key).is_some_and(VecDeque::is_empty) {
            placements.remove(&casualty_key);
        }
        let Some(placement) = tactics[row_index].placements.as_mut()
            .and_then(|row| row.get_mut(placement_index)) else { continue };
        placement.fleet_ship_id = refill.fleet_ship_id;
        placements.entry(target_key).or_default().push_back(placement_index);
    }
}

impl CampaignSquadRetirementWithReserve {
    fn refill_destinations(
        &self, progress: &CampaignProgress<'_>, purchased: &HashSet<i64>, authored: &HashSet<i64>,
    ) -> io::Result<HashMap<i64, i64>> {
        if self.refills.len() > purchased.len() + authored.len() {
            return Err(invalid("too many casualty replacements in SavedSquad retirement"));
        }
        let mut destinations = HashMap::with_capacity(self.refills.len());
        let mut slots = HashSet::with_capacity(self.refills.len());
        let foreign_created_squads = progress.foreign_created_squads(self.side);
        for refill in &self.refills {
            let fleet_id = refill.fleet_ship_id;
            let destination = refill.destination_saved_squad_id;
            if !(purchased.contains(&fleet_id) || authored.contains(&fleet_id)) ||
                progress.fleet.get(&fleet_id).is_some_and(|fleet| fleet.is_dead || fleet.side != self.side) ||
                destination == self.saved_squad_id ||
                !progress.valid_casualty_refill(self.side,
                    progress.known_fleet_ship_type(fleet_id), refill, &foreign_created_squads) ||
                !slots.insert(refill.casualty_fleet_ship_id) ||
                destinations.insert(fleet_id, destination).is_some()
            {
                return Err(invalid("SavedSquad retirement has an invalid casualty replacement"));
            }
        }
        Ok(destinations)
    }
}

/// One immutable tactical edit. Later numbered edits supersede earlier
/// preferences without rewriting the receipt for a prior campaign battle.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignTacticsEdit {
    campaign_id: String,
    tactics: NativeSavedSquadTactics,
}

/// Rename the durable squad identity, not the transient Stage SquadLifetime.
/// Career names survive rematches and do not enter the physical game digest.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignSquadNameEdit {
    campaign_id: String,
    side: i32,
    saved_squad_id: i64,
    name: String,
}

/// Player-authored FleetShip identity persists across squad transfers,
/// health loss, mission completion and eventual destruction. Names are
/// presentation-only; immutable combat receipts never gain a mutable label.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignFleetShipNameEdit {
    campaign_id: String,
    side: i32,
    fleet_ship_id: i64,
    name: String,
}

pub fn valid_saved_squad_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) &&
    name.trim() == name &&
    name.bytes().all(|byte|
        byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'-' | b'_'))
}

/// Reassignment changes only who commands a purchased persistent hull.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignTransfer {
    campaign_id: String,
    player_side: i32,
    fleet_ship_id: i64,
    from_saved_squad_id: i64,
    to_saved_squad_id: i64,
}

/// An original authored FleetShip is owned independently of which
/// saved squad currently commands it. Original ownership is recorded
/// once; subsequent transfers replay through the same durable ledger.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CampaignAuthoredAssignment {
    campaign_id: String,
    player_side: i32,
    fleet_ship_id: i64,
    from_saved_squad_id: i64,
    to_saved_squad_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ship_type: Option<u8>,
}

#[derive(Clone, Copy)]
struct AuthoredRosterOwner {
    side: i32,
    initial_saved_squad_id: i64,
    current_saved_squad_id: i64,
    ship_type: Option<u8>,
}

/// Immutable match outcomes projected from committed career battle receipts.
/// Side IDs remain physical side IDs, not an inferred user/AI identity.
#[derive(Clone, Copy, Default)]
pub struct CareerMatchResults {
    pub played: u64,
    pub side_one_wins: u64,
    pub side_two_wins: u64,
}

#[derive(Default)]
pub struct CampaignProgress<'a> {
    missions: HashMap<&'a str, MissionProgress>,
    imported_codex: Vec<u8>,
    imported_unlocked_ships: Vec<u8>,
    imported_visible_ships: Vec<u8>,
    /// The original Titania II ending permanently reveals and unlocks the
    /// Carrier on victory, even when a migrated account already owns one.
    titania_carrier_unlocked: bool,
    /// Uranus III's ending executes after either result and permanently
    /// publishes the source campaign's endgame class and FreePlay access.
    uranus_finale_player_side: Option<i32>,
    fleet: HashMap<i64, FleetProgress>,
    squads: HashMap<i64, SquadProgress>,
    battles_without_fleet_data: u64,
    battles_without_squad_data: u64,
    banked_minerals: u64,
    bank_history_complete: bool,
    /// Exact cumulative source campaign score reconstructed only from
    /// committed terminal battle receipts, including defeated missions.
    campaign_score: i64,
    score_history_complete: bool,
    /// Imported source campaign character-contact baseline. The mission
    /// ledger can establish contact later for native-only career history.
    pub(super) imported_scientists_met: bool,
    match_results: CareerMatchResults,
    imported_match_wins: Option<[u64; 2]>,
    player_match_totals: NativePlayerMatchCounts,
    player_match_history_complete: bool,
    loss_type_history_complete: bool,
    spent_minerals: u64,
    purchases: Vec<(i32, NativePurchasedShip)>,
    purchased_by_id: HashMap<i64, usize>,
    purchased_indices_by_side: HashMap<i32, Vec<usize>>,
    /// Awarded FleetShips share the ordinary deployment/transfer path
    /// with purchases, but never debit the source mineral account.
    awarded_fleet_ids: HashSet<i64>,
    imported_fleet_ids: HashSet<i64>,
    awarded_saved_squad_ids: HashSet<i64>,
    created_squads: Vec<NativeCreatedSquad>,
    retired_squad_ids: HashSet<i64>,
    refilled_casualty_ids: HashSet<i64>,
    pub(super) casualty_refills: Vec<CampaignCasualtyRefill>,
    squad_names: HashMap<i64, String>,
    fleet_names: HashMap<i64, String>,
    tactics: Vec<NativeSavedSquadTactics>,
    tactics_edits: u64,
    transfer_count: u64,
    authored_roster: HashMap<i64, AuthoredRosterOwner>,
    authored_transfer_count: u64,
    sequenced_edit_count: u64,
}

#[derive(Default)]
struct FleetProgress {
    side: i32,
    ship_type: Option<u8>,
    battles_fought: u64,
    battles_won: u64,
    minerals_mined: u64,
    is_dead: bool,
    casualty_slot: Option<CampaignCasualtySlot>,
    imported_casualty_slot: bool,
    loss_history_complete: bool,
    combat: NativeFleetCombatStats,
    combat_history_complete: bool,
    special_history_complete: bool,
    imported_kill_breakdown_missing: bool,
}

enum FleetRanking {
    Incomplete(i32),
    Ranked {
        side: i32,
        id: i64,
        rank: u64,
        score: (u64, u64),
        battles_fought: u64,
    },
}

#[derive(Default)]
struct SquadProgress {
    side: i32,
    battles_fought: u64,
    battles_won: u64,
    ships_lost: u64,
    damage_done: u64,
    damage_received: u64,
    kills: u64,
}

#[derive(Clone, Default)]
struct MissionProgress {
    completed: bool,
    attempted: bool,
    latest_victory: bool,
    ever_defeated: bool,
    imported_ending: bool,
    imported_outcome_unknown: bool,
    ever_victorious: bool,
    grants_claimed: bool,
    latest_score_delta: Option<i64>,
    latest_battle_score: Option<i64>,
    latest_player_match_counts: Option<NativePlayerMatchCounts>,
    latest_awards: bees_host::presentation::NativeCampaignEndingAwards,
}

impl CampaignProgress<'_> {
    fn append_purchase(&mut self, side: i32, ship: NativePurchasedShip) -> io::Result<()> {
        if self.purchased_by_id.contains_key(&ship.fleet_ship_id) {
            return Err(invalid("duplicate purchased FleetShip identity"));
        }
        let index = self.purchases.len();
        self.purchases.push((side, ship));
        self.purchased_by_id.insert(ship.fleet_ship_id, index);
        self.purchased_indices_by_side.entry(side).or_default().push(index);
        Ok(())
    }

    fn purchase_indices_for_side(&self, side: i32) -> impl Iterator<Item = usize> + '_ {
        self.purchased_indices_by_side.get(&side).into_iter()
            .flat_map(|indices| indices.iter().copied())
    }

    pub(super) fn fleet_inspection_history(
        &self, side: i32, source: Option<&[(i32, i64, i64, u8)]>,
    ) -> NativeFleetCareerHistory {
        let mut history = NativeFleetCareerHistory {
            complete: self.battles_without_fleet_data == 0,
            ships: Default::default(),
        };
        for (&id, record) in &self.fleet {
            if record.side != side { continue; }
            let mut career = history.new_ship(id);
            career.name = self.fleet_names.get(&id).cloned();
            career.battles_fought = history.complete.then_some(record.battles_fought);
            career.battles_won = history.complete.then_some(record.battles_won);
            career.minerals_mined = history.complete.then_some(record.minerals_mined);
            if history.complete && record.combat_history_complete {
                let mut combat = record.combat;
                combat.special_actions_recorded = record.special_history_complete;
                career.combat = Some(combat);
            }
            history.ships.insert(id, career);
        }
        // Renaming a fresh source hull can precede its first battle receipt.
        for (&id, name) in &self.fleet_names {
            if self.fleet.contains_key(&id) { continue; }
            let mut career = history.new_ship(id);
            career.name = Some(name.clone());
            history.ships.insert(id, career);
        }
        if let Some(source) = source.filter(|_| history.complete) {
            for (metric, standings) in self.fleet_rankings(source).into_iter().enumerate() {
                for entry in standings {
                    if let FleetRanking::Ranked { side: owner, id, rank, .. } = entry {
                        if owner != side { continue; }
                        let fresh = history.new_ship(id);
                        history.ships.entry(id).or_insert(fresh).ranks[metric] = Some(rank);
                    }
                }
            }
        }
        history
    }

    pub(super) fn seed_unity_fleet(&mut self, baseline: &super::unity_fleet_progress::FleetBaseline)
        -> io::Result<()>
    {
        if let Some(opening) = &baseline.opening {
            self.banked_minerals = opening.balance;
            self.campaign_score = opening.score;
            self.imported_match_wins = Some([opening.bee_wins, opening.human_wins]);
            if opening.next_level != 0 || opening.bee_wins != 0 || opening.human_wins != 0 {
                self.player_match_history_complete = false;
                self.loss_type_history_complete = false;
                self.player_match_totals.player_minerals_mined = None;
            }
        }
        for ship in &baseline.fleet {
            self.fleet.insert(ship.id, FleetProgress {
                side: baseline.side,
                ship_type: Some(ship.ship_type),
                battles_fought: ship.fought,
                battles_won: ship.won,
                minerals_mined: ship.minerals,
                is_dead: ship.dead == 1,
                casualty_slot: baseline.casualty_slots.get(&ship.id).copied(),
                imported_casualty_slot: baseline.casualty_slots.contains_key(&ship.id),
                loss_history_complete: true,
                combat_history_complete: true,
                special_history_complete: ship.fought == 0,
                imported_kill_breakdown_missing: ship.kills != 0,
                combat: NativeFleetCombatStats {
                    observed_turret_shots: ship.shots,
                    enemy_tsv_damage_done: ship.damage_done,
                    tsv_damage_received: ship.damage_received,
                    source_kills: Some(ship.kills),
                    ..NativeFleetCombatStats::default()
                },
            });
            if !ship.name.trim().is_empty() {
                self.fleet_names.insert(ship.id, ship.name.clone());
            }
        }
        self.created_squads.extend(baseline.created_squad_ids.iter().map(|&saved_squad_id|
            NativeCreatedSquad { saved_squad_id, template_saved_squad_id: 0, side: baseline.side }));
        for hull in &baseline.owned_hulls {
            self.append_purchase(baseline.side, NativePurchasedShip {
                fleet_ship_id: hull.fleet_id,
                saved_squad_id: hull.saved_squad_id,
                ship_type: hull.ship_type,
                price_tsv: hull.price_tsv,
            })?;
            self.imported_fleet_ids.insert(hull.fleet_id);
        }
        for assignment in &baseline.assignments {
            self.authored_roster.insert(assignment.fleet_id, AuthoredRosterOwner {
                side: baseline.side,
                initial_saved_squad_id: assignment.source_squad,
                current_saved_squad_id: assignment.target_squad,
                ship_type: self.fleet[&assignment.fleet_id].ship_type,
            });
        }
        for squad in &baseline.squads {
            let stats = &squad.stats;
            self.squads.insert(squad.id, SquadProgress {
                side: baseline.side,
                battles_fought: stats.battles_fought,
                battles_won: stats.battles_won,
                ships_lost: stats.ships_lost,
                damage_done: stats.damage_done,
                damage_received: stats.damage_received,
                kills: stats.kills,
            });
            if !squad.name.trim().is_empty() {
                self.squad_names.insert(squad.id, squad.name.clone());
            }
            if let Some(tactics) = &squad.tactics {
                self.tactics.push(tactics.clone());
            }
        }
        Ok(())
    }


    pub fn completed(&self, id: &str) -> bool {
        self.missions.get(id).is_some_and(|mission| mission.completed)
    }

    pub(super) fn latest_victory(&self, id: &str) -> bool {
        self.missions.get(id).is_some_and(|mission| mission.attempted && mission.latest_victory)
    }

    pub(super) fn latest_defeat(&self, id: &str) -> bool {
        self.missions.get(id).is_some_and(|mission|
            mission.attempted && !mission.imported_outcome_unknown && !mission.latest_victory)
    }

    pub fn attempted(&self, id: &str) -> bool {
        self.missions.get(id).is_some_and(|mission| mission.attempted)
    }

    pub fn grants_claimed(&self, id: &str) -> bool {
        self.missions.get(id).is_some_and(|mission| mission.grants_claimed)
    }

    /// Original FreePlay/Challenge scoreboards count every settled match,
    /// not only the latest mission result. Reconstruct side outcomes from
    /// the same receipt traversal used for the career score and FleetShips.
    pub fn career_match_results(&self) -> CareerMatchResults {
        let mut summary = self.match_results;
        if let Some([bees, humans]) = self.imported_match_wins {
            summary.side_one_wins = summary.side_one_wins.saturating_add(bees);
            summary.side_two_wins = summary.side_two_wins.saturating_add(humans);
        }
        summary
    }

    pub fn campaign_score_summary(&self) -> (i64, bool) {
        (self.campaign_score, self.score_history_complete)
    }

    pub fn latest_mission_score_delta(&self, id: &str) -> Option<i64> {
        self.missions.get(id).and_then(|mission| mission.latest_score_delta)
    }

    pub fn player_match_summary(&self) -> (NativePlayerMatchCounts, bool) {
        (self.player_match_totals, self.player_match_history_complete)
    }

    pub fn latest_mission_match_counts(&self, id: &str) -> Option<NativePlayerMatchCounts> {
        self.missions.get(id).and_then(|mission| mission.latest_player_match_counts)
    }

    pub fn latest_mission_rewards(&self, id: &str) -> Option<(u32, Option<u64>)> {
        self.latest_mission_awards(id)
            .map(|awards| (awards.ships_received, awards.minerals_received))
    }

    pub(super) fn latest_mission_awards(&self, id: &str)
        -> Option<bees_host::presentation::NativeCampaignEndingAwards>
    {
        self.missions.get(id).filter(|mission| mission.attempted && !mission.imported_ending)
            .map(|mission| mission.latest_awards)
    }

    #[cfg(feature = "client")]
    pub(super) fn latest_mission_battle_score(&self, id: &str) -> Option<i64> {
        self.missions.get(id).and_then(|mission| mission.latest_battle_score)
    }

    /// Current native menu presentation of the same durable career record
    /// exposed by the read-only campaign status API.
    pub fn lost_player_fleet_ids(&self, side: i32) -> io::Result<HashSet<i64>> {
        if self.battles_without_fleet_data != 0 ||
            self.fleet.values().any(|ship|
                ship.side == side && !ship.loss_history_complete)
        {
            return Err(invalid(
                "saved campaign contains older fleet receipts without death evidence; cannot safely restore permanent losses",
            ));
        }
        Ok(self.fleet.iter().filter_map(|(&id, ship)|
            (ship.side == side && ship.is_dead).then_some(id)).collect())
    }

    /// Source LevelIntro checks the complete owned FleetShip inventory,
    /// including reserve purchases. Return None when imported/current fleet
    /// identity or loss history is incomplete; never mistake absent history
    /// for a defeated career.
    pub fn has_living_fleet(&self, side: i32) -> Option<bool> {
        if !matches!(side, 1 | 2) || self.battles_without_fleet_data != 0 ||
            self.fleet.values().any(|ship|
                ship.side == side && !ship.loss_history_complete)
        {
            return None;
        }
        let mut owned = self.authored_roster.iter().filter_map(|(&id, owner)|
            (owner.side == side).then_some(id)
        ).collect::<HashSet<_>>();
        owned.extend(self.purchase_indices_for_side(side).map(|index|
            self.purchases[index].1.fleet_ship_id
        ));
        owned.extend(self.fleet.iter().filter_map(|(&id, ship)|
            (ship.side == side).then_some(id)
        ));
        if owned.is_empty() { return None; }
        Some(owned.iter().any(|id|
            !self.fleet.get(id).is_some_and(|ship| ship.is_dead)
        ))
    }

    pub fn unspent_minerals(&self) -> io::Result<u64> {
        self.banked_minerals.checked_sub(self.spent_minerals)
            .ok_or_else(|| invalid("campaign purchases exceed banked minerals"))
    }

    pub fn bank_history_complete(&self) -> bool {
        self.bank_history_complete
    }

    pub fn is_ship_unlocked(
        &self, shop: &BuildableShip,
    ) -> bool {
        let source_unlock = if shop.unlocked_if_any.is_empty() {
            shop.unlocked_after.iter().all(|mission| self.completed(mission)) ||
                (shop.ship_type == 5 && self.titania_carrier_unlocked) ||
                (Some(shop.player_side) == self.uranus_finale_player_side &&
                    matches!(shop.ship_type, 0 | 5 | 10 | 11 | 20))
        } else {
            shop.unlocked_if_any.iter().any(|gate| gate.permanently_satisfied(self))
        };
        shop.purchasable && (self.imported_unlocked_ships.contains(&shop.ship_type) ||
            source_unlock)
    }

    /// Source Titania II checks the persistent visible/unlocked class before
    /// awarding its Carrier. Reconstruct that identity from the same career
    /// sources used by the fleet editor, including migrated and reserve ships.
    pub fn has_ship_class(&self, side: i32, ship_type: u8) -> bool {
        self.imported_unlocked_ships.contains(&ship_type) ||
            self.imported_visible_ships.contains(&ship_type) ||
            (ship_type == 5 && self.titania_carrier_unlocked) ||
            (Some(side) == self.uranus_finale_player_side &&
                matches!(ship_type, 5 | 9 | 10 | 11 | 20)) ||
            self.purchases_for_side(side).iter().any(|ship|
                ship.ship_type == ship_type) ||
            self.fleet.values().any(|ship|
                ship.side == side && ship.ship_type == Some(ship_type)) ||
            self.authored_roster.values().any(|ship|
                ship.side == side && ship.ship_type == Some(ship_type))
    }

    fn owns_living_factory(&self, side: i32) -> bool {
        use bees_sim::combat_world::MINING_FACTORY_TYPE;
        let living = |fleet: &FleetProgress| {
            fleet.side == side && fleet.loss_history_complete && !fleet.is_dead
        };
        self.fleet.values().any(|fleet|
            fleet.ship_type == Some(MINING_FACTORY_TYPE) && living(fleet)) ||
            // One-time rewards have a verified type in their acquisition
            // record before their first deployment, even in reserve.
            self.purchase_indices_for_side(side).any(|index| {
                let ship = self.purchases[index].1;
                ship.ship_type == MINING_FACTORY_TYPE &&
                    self.fleet.get(&ship.fleet_ship_id).is_some_and(living)
            })
    }

    pub fn highest_fleet_id(&self) -> i64 {
        // A ship may have a durable purchase or original-roster identity
        // before any successful battle has created its career statistics.
        // Neither source-authored identities nor reserve purchases may
        // ever be recycled when minting a new FleetShip.
        self.fleet.keys().copied()
            .chain(self.purchases.iter().map(|(_, ship)| ship.fleet_ship_id))
            .chain(self.authored_roster.keys().copied())
            .max().unwrap_or(0)
    }

    pub fn original_fleet_is_editable(&self, side: i32, fleet_id: i64) -> bool {
        // A fresh account has no battle receipts yet; the source scene
        // still owns its original player FleetShips. Never require a
        // fictitious played battle just to enable its fleet editor.
        self.battles_without_fleet_data == 0 &&
        self.authored_roster.get(&fleet_id)
            .is_none_or(|owner| owner.side == side) &&
        self.fleet.get(&fleet_id)
            .is_none_or(|record| record.side == side && !record.is_dead &&
                record.loss_history_complete) &&
        self.purchased_ship(fleet_id).is_none()
    }

    pub fn purchased_ship(&self, fleet_ship_id: i64) -> Option<(i32, NativePurchasedShip)> {
        self.purchases.get(*self.purchased_by_id.get(&fleet_ship_id)?)
            .copied()
    }

    pub fn purchases_for_side(&self, side: i32) -> Vec<NativePurchasedShip> {
        self.purchase_indices_for_side(side)
            .map(|index| self.purchases[index].1).collect()
    }

    fn authored_roster_for_all(&self) -> Vec<Value> {
        let mut ids = self.authored_roster.keys().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        ids.into_iter().map(|id| {
            let owner = &self.authored_roster[&id];
            let mut row = json!({
                "fleet_ship_id": id,
                "player_side": owner.side,
                "initial_saved_squad_id": owner.initial_saved_squad_id,
                "saved_squad_id": owner.current_saved_squad_id,
                "in_reserve": owner.current_saved_squad_id == 0,
            });
            if let Some(kind) = owner.ship_type {
                row["ship_type"] = json!(kind);
            }
            row
        }).collect()
    }

    pub fn authored_roster_for_side(&self, side: i32) -> Vec<(i64, i64, i64)> {
        let mut rows = self.authored_roster.iter().filter_map(|(&fleet_id, owner)|
            (owner.side == side).then_some((
                fleet_id, owner.initial_saved_squad_id, owner.current_saved_squad_id,
            ))).collect::<Vec<_>>();
        rows.sort_unstable_by_key(|row| row.0);
        rows
    }

    pub fn authored_current_squad(&self, fleet_id: i64) -> Option<i64> {
        self.authored_roster.get(&fleet_id).map(|owner| owner.current_saved_squad_id)
    }

    /// Original authored squads cannot be deleted. A generated squad may
    /// be retired after its real owned FleetShips have returned to reserve,
    /// preserving their identities and all historical career statistics.
    pub fn can_retire_saved_squad(&self, side: i32, id: i64) -> bool {
        matches!(side, 1 | 2) && id > 0 &&
        self.created_squads.iter().any(|squad|
            squad.side == side && squad.saved_squad_id == id) &&
        !self.retired_squad_ids.contains(&id) &&
        !self.created_squads.iter().any(|squad|
            squad.template_saved_squad_id == id)
    }

    /// After the shared campaign editor has moved every current FleetShip
    /// into reserve, one tombstone may be committed. Selection eligibility
    /// above remains independent of current squad occupancy because deleting
    /// an occupied created squad first transfers its members to reserve.
    pub fn can_commit_saved_squad_retirement(&self, side: i32, id: i64) -> bool {
        self.can_retire_saved_squad(side, id) &&
        !self.purchases.iter().any(|(_, ship)| ship.saved_squad_id == id) &&
        !self.authored_roster.values().any(|owner|
            owner.current_saved_squad_id == id)
    }

    /// Historical career rows may retain retired SavedSquad identities.
    /// Never accept a newly published physical assignment or preference
    /// for an identity with an immutable retirement tombstone.
    pub fn is_retired_saved_squad(&self, saved_squad_id: i64) -> bool {
        self.retired_squad_ids.contains(&saved_squad_id)
    }

    pub fn has_recorded_squad_battle(&self, side: i32, saved_squad_id: i64) -> bool {
        self.squads.get(&saved_squad_id)
            .is_some_and(|record| record.side == side && record.battles_fought > 0)
    }

    pub fn squad_name(&self, saved_squad_id: i64) -> Option<&str> {
        self.squad_names.get(&saved_squad_id).map(String::as_str)
    }

    /// Physical class established by an actual battle or paid source
    /// purchase, never inferred from a different future mission layout.
    pub fn known_fleet_ship_type(&self, fleet_ship_id: i64) -> Option<u8> {
        self.fleet.get(&fleet_ship_id).and_then(|row| row.ship_type)
            .or_else(|| self.purchased_ship(fleet_ship_id)
                .map(|(_, ship)| ship.ship_type))
            .or_else(|| self.authored_roster.get(&fleet_ship_id)
                .and_then(|owner| owner.ship_type))
    }

    pub(super) fn recorded_casualty_slots(&self, side: i32)
        -> impl Iterator<Item = (i64, u8, CampaignCasualtySlot)> + '_
    {
        self.fleet.iter().filter_map(move |(&id, ship)| {
            if ship.side != side || !ship.is_dead || self.casualty_was_refilled(id) {
                return None;
            }
            let slot = ship.casualty_slot?;
            let current = self.casualty_current_squad(id);
            if current.is_some_and(|squad| squad != slot.saved_squad_id) { return None; }
            Some((id, self.known_fleet_ship_type(id)?, slot))
        })
    }

    pub(super) fn casualty_slot_is_imported(&self, id: i64) -> bool {
        self.fleet.get(&id).is_some_and(|ship| ship.imported_casualty_slot)
    }

    pub(super) fn casualty_current_squad(&self, id: i64) -> Option<i64> {
        // Imported dead acquisitions do not hold a deployable assignment.
        // Their verified SavedSquad membership still identifies the vacancy.
        if let Some(slot) = self.fleet.get(&id).filter(|ship| ship.imported_casualty_slot)
            .and_then(|ship| ship.casualty_slot)
        {
            return Some(slot.saved_squad_id);
        }
        self.authored_current_squad(id)
            .or_else(|| self.purchased_ship(id).map(|(_, ship)| ship.saved_squad_id))
    }

    fn foreign_created_squads(&self, side: i32) -> HashSet<i64> {
        self.created_squads.iter().filter_map(|squad|
            (squad.side != side).then_some(squad.saved_squad_id)
        ).collect()
    }

    fn valid_casualty_refill(
        &self, side: i32, kind: Option<u8>, refill: &CampaignCasualtyRefill,
        foreign_created_squads: &HashSet<i64>,
    ) -> bool {
        let id = refill.casualty_fleet_ship_id;
        let destination = refill.destination_saved_squad_id;
        let current_squad = self.casualty_current_squad(id);
        kind.is_some() && destination > 0 && !self.is_retired_saved_squad(destination) &&
            !self.casualty_was_refilled(id) &&
            self.fleet.get(&id).is_some_and(|fleet| fleet.side == side && fleet.is_dead &&
                self.known_fleet_ship_type(id) == kind &&
                refill.formation_offset.is_none_or(|offset| fleet.casualty_slot ==
                    Some(CampaignCasualtySlot { saved_squad_id: destination, offset }))) &&
            current_squad.is_none_or(|squad| squad == destination) &&
            self.squads.get(&destination).is_none_or(|squad| squad.side == side) &&
            !foreign_created_squads.contains(&destination)
    }

    fn validate_refills(
        &self, side: i32, refills: &[CampaignCasualtyRefill],
        replacements: impl Iterator<Item = (i64, i64, Option<u8>)>,
    ) -> io::Result<()> {
        if refills.is_empty() { return Ok(()); }
        let mut replacements = replacements.map(|(id, squad, kind)| (id, (squad, kind)))
            .collect::<HashMap<_, _>>();
        let mut casualties = HashSet::new();
        let foreign_created_squads = self.foreign_created_squads(side);
        for refill in refills {
            let kind = replacements.remove(&refill.fleet_ship_id)
                .filter(|(squad, _)| *squad == refill.destination_saved_squad_id)
                .and_then(|(_, kind)| kind);
            if !casualties.insert(refill.casualty_fleet_ship_id) ||
                !self.valid_casualty_refill(side, kind, refill, &foreign_created_squads)
            {
                return Err(invalid("fleet edit has an invalid campaign casualty replacement"));
            }
        }
        Ok(())
    }

    fn reserve_replacement_type(&self, side: i32, id: i64) -> Option<u8> {
        let in_reserve = self.authored_roster.get(&id).is_some_and(|owner|
            owner.side == side && owner.current_saved_squad_id == 0) ||
            self.purchased_ship(id).is_some_and(|(owner, ship)|
                owner == side && ship.saved_squad_id == 0);
        in_reserve.then(|| self.known_fleet_ship_type(id)).flatten()
    }

    fn validate_reserve_refills(&self, side: i32, refills: &[CampaignCasualtyRefill]) -> io::Result<()> {
        if !matches!(side, 1 | 2) || refills.is_empty() || refills.len() > 32768 {
            return Err(invalid("invalid automatic reserve refill"));
        }
        self.validate_refills(side, refills, refills.iter().map(|refill| (
            refill.fleet_ship_id, refill.destination_saved_squad_id,
            self.reserve_replacement_type(side, refill.fleet_ship_id),
        )))
    }

    fn validate_acquired_transfers(
        &self, side: i32, transfers: &[(i64, i64, i64)], ids: &mut HashSet<i64>,
    ) -> io::Result<()> {
        if transfers.is_empty() { return Ok(()); }
        let current = self.purchase_indices_for_side(side)
            .map(|index| {
                let (_, ship) = self.purchases[index];
                (ship.fleet_ship_id, (side, ship.saved_squad_id))
            })
            .collect::<HashMap<_, _>>();
        // First validate the complete edit against the current
        // folded career. No partial assignment is ever exposed.
        for &(id, from, to) in transfers {
            if id <= 0 || from < 0 || to < 0 || from == to ||
                !ids.insert(id) ||
                self.is_retired_saved_squad(to) ||
                current.get(&id) != Some(&(side, from)) ||
                self.fleet.get(&id).is_some_and(|fleet|
                    fleet.side != side) ||
                (to > 0 && (
                    self.squads.get(&to).is_some_and(|squad|
                        squad.side != side) ||
                    self.created_squads.iter().any(|squad|
                        squad.saved_squad_id == to && squad.side != side) ||
                    self.tactics.iter().any(|tactics|
                        tactics.saved_squad_id == to && tactics.side != side)))
            {
                return Err(invalid("stale, foreign or unavailable batch FleetShip"));
            }
        }
        Ok(())
    }

    fn apply_acquired_transfers(&mut self, side: i32, transfers: &[(i64, i64, i64)]) -> io::Result<()> {
        if transfers.is_empty() { return Ok(()); }
        let destinations = transfers.iter().map(|&(id, _, to)| (id, to))
            .collect::<HashMap<_, _>>();
        for (owner, ship) in &mut self.purchases {
            if *owner == side {
                if let Some(&new_squad) = destinations.get(&ship.fleet_ship_id) {
                    ship.saved_squad_id = new_squad;
                }
            }
        }
        self.transfer_count = self.transfer_count
            .checked_add(transfers.len() as u64)
            .ok_or_else(|| invalid("native fleet transfer count overflow"))?;
        Ok(())
    }

    fn validate_shipyard_refills(
        &self, side: i32, ships: &[NativePurchasedShip], refills: &[CampaignCasualtyRefill],
    ) -> io::Result<()> {
        if refills.len() > 32768 {
            return Err(invalid("too many Shipyard vacancy assignments"));
        }
        if refills.is_empty() { return Ok(()); }
        let purchased = ships.iter().map(|ship| (ship.fleet_ship_id, ship))
            .collect::<HashMap<_, _>>();
        self.validate_refills(side, refills, refills.iter().map(|refill| {
            let id = refill.fleet_ship_id;
            if let Some(ship) = purchased.get(&id) {
                (id, ship.saved_squad_id, Some(ship.ship_type))
            } else {
                (id, refill.destination_saved_squad_id, self.reserve_replacement_type(side, id))
            }
        }))
    }

    fn assign_reserved_refills(&mut self, refills: &[CampaignCasualtyRefill]) -> io::Result<()> {
        if refills.is_empty() { return Ok(()); }
        let destinations = refills.iter().map(|refill|
            (refill.fleet_ship_id, refill.destination_saved_squad_id)).collect::<HashMap<_, _>>();
        let mut purchased = 0u64;
        let mut authored = 0u64;
        for (_, ship) in &mut self.purchases {
            if let Some(&destination) = destinations.get(&ship.fleet_ship_id) {
                ship.saved_squad_id = destination;
                purchased += 1;
            }
        }
        for (id, ship) in &mut self.authored_roster {
            if let Some(&destination) = destinations.get(id) {
                ship.current_saved_squad_id = destination;
                authored += 1;
            }
        }
        self.transfer_count = self.transfer_count.checked_add(purchased)
            .ok_or_else(|| invalid("reserve transfer count overflow"))?;
        self.authored_transfer_count = self.authored_transfer_count.checked_add(authored)
            .ok_or_else(|| invalid("original reserve transfer count overflow"))?;
        Ok(())
    }

    pub(super) fn apply_reserve_refills(
        &mut self, side: i32, refills: Vec<CampaignCasualtyRefill>,
    ) -> io::Result<()> {
        self.validate_reserve_refills(side, &refills)?;
        self.assign_reserved_refills(&refills)?;
        self.record_casualty_refills(side, refills);
        Ok(())
    }

    fn record_casualty_refills(&mut self, side: i32, refills: Vec<CampaignCasualtyRefill>) {
        inherit_refill_placements(side, &mut self.tactics, &refills);
        self.refilled_casualty_ids.extend(refills.iter().map(|refill| refill.casualty_fleet_ship_id));
        self.casualty_refills.extend(refills);
    }

    pub(super) fn casualty_was_refilled(&self, fleet_ship_id: i64) -> bool {
        self.refilled_casualty_ids.contains(&fleet_ship_id)
    }

    pub fn fleet_ship_name(&self, fleet_ship_id: i64) -> Option<&str> {
        self.fleet_names.get(&fleet_ship_id).map(String::as_str)
    }

    /// Live durable identities which can be named in the career editor.
    /// Include new purchases with no completed battle statistics yet, but
    /// never transient Stage-only ships or retired hulls.
    pub fn nameable_fleet_ships(&self) -> Vec<(i32, i64)> {
        let mut ids = self.fleet.iter()
            .filter_map(|(&id, ship)| (!ship.is_dead).then_some((ship.side, id)))
            .chain(self.purchases.iter().filter_map(|(side, ship)|
                (!self.fleet.get(&ship.fleet_ship_id)
                    .is_some_and(|entry| entry.is_dead))
                    .then_some((*side, ship.fleet_ship_id))))
            .chain(self.authored_roster.iter().filter_map(|(&id, owner)|
                (!self.fleet.get(&id).is_some_and(|entry| entry.is_dead))
                    .then_some((owner.side, id))))
            .filter(|(side, id)| matches!(*side, 1 | 2) && *id > 0)
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn squad_label(&self, saved_squad_id: i64) -> String {
        let label = format!("Squad #{saved_squad_id}");
        match self.squad_name(saved_squad_id) {
            Some(name) => format!("{label} ({name})"),
            None => label,
        }
    }

    pub fn created_squads_for_side(&self, side: i32) -> Vec<NativeCreatedSquad> {
        self.created_squads.iter().copied().filter(|squad|
            squad.side == side).collect()
    }

    /// One effective edit per SavedSquad, in stable source identity order.
    pub fn tactics_for_side(&self, side: i32) -> Vec<NativeSavedSquadTactics> {
        let mut entries = self.tactics.iter().cloned()
            .filter(|entry| entry.side == side).collect::<Vec<_>>();
        entries.sort_unstable_by_key(|entry| entry.saved_squad_id);
        entries
    }

    pub fn tactics_for_squad(&self, side: i32, id: i64) -> Option<NativeSavedSquadTactics> {
        self.tactics.iter().cloned().find(|entry|
            entry.side == side && entry.saved_squad_id == id)
    }

    pub fn highest_saved_squad_id(&self) -> i64 {
        self.squads.keys().copied().chain(
            self.created_squads.iter().map(|squad| squad.saved_squad_id)
        ).chain(self.retired_squad_ids.iter().copied())
            .max().unwrap_or(0)
    }

    pub fn saved_squad_ids_for_side(&self, side: i32) -> Vec<i64> {
        let mut ids = self.squads.iter().filter_map(|(&id, squad)|
            (squad.side == side).then_some(id))
            .chain(self.created_squads.iter().filter_map(|squad|
                (squad.side == side).then_some(squad.saved_squad_id)))
            .collect::<Vec<_>>();
        ids.retain(|id| !self.retired_squad_ids.contains(id));
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Present original player SavedSquads before any battle records their
    /// combat career. Physical ownership comes from the common source-scene
    /// probe; retired and created identities still come from the ledger.
    pub fn squad_rows_with_source(&self, source: &[(i32, i64)]) -> Vec<String> {
        let mut rows = self.squad_rows();
        let mut seen = HashSet::new();
        for &(side, id) in source {
            if !seen.insert(id) || self.squads.contains_key(&id) ||
                self.created_squads.iter().any(|squad|
                    squad.saved_squad_id == id) ||
                self.retired_squad_ids.contains(&id)
            {
                continue;
            }
            rows.push(format!(
                "{} S{side} Original - no completed battles yet",
                self.squad_label(id),
            ));
        }
        rows
    }

    /// Original Ships.GetSquadRanking for living SavedSquad identities.
    /// Deleted created squads remain visible in the career history, but
    /// cannot compete in the current source ranking table. New authored
    /// squads and empty created squads participate with zero statistics.
    pub fn squad_ranking_rows_with_source(
        &self, source: &[(i32, i64)],
    ) -> [Vec<String>; 5] {
        #[derive(Clone, Copy)]
        struct Candidate<'a> {
            id: i64,
            side: i32,
            stats: Option<&'a SquadProgress>,
        }
        let created = self.created_squads.iter().map(|squad|
            (squad.saved_squad_id, squad.side)).collect::<HashMap<_, _>>();
        let imported = source.iter().map(|&(side, id)| (id, side))
            .collect::<HashMap<_, _>>();
        let mut ids = self.squads.keys().copied()
            .chain(created.keys().copied())
            .chain(imported.keys().copied()).collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        let candidates = ids.into_iter().filter_map(|id| {
            if self.retired_squad_ids.contains(&id) { return None; }
            let stats = self.squads.get(&id);
            let side = stats.map(|record| record.side)
                .or_else(|| created.get(&id).copied())
                .or_else(|| imported.get(&id).copied())?;
            matches!(side, 1 | 2).then_some(Candidate { id, side, stats })
        }).collect::<Vec<_>>();
        let score = |entry: &Candidate<'_>, metric: usize| -> (u64, u64) {
            match metric {
                0 => (entry.stats.map_or(0, |row| row.damage_done), 1),
                1 => (entry.stats.map_or(0, |row| row.damage_received), 1),
                2 => (entry.stats.map_or(0, |row| row.kills), 1),
                3 => (entry.stats.map_or(0, |row| row.ships_lost), 1),
                _ => entry.stats.filter(|row| row.battles_fought > 0)
                    .map_or((0, 1), |row| (row.battles_won, row.battles_fought)),
            }
        };
        let cmp = |a: (u64, u64), b: (u64, u64)| {
            (u128::from(a.0) * u128::from(b.1))
                .cmp(&(u128::from(b.0) * u128::from(a.1)))
        };
        std::array::from_fn(|metric| {
            if self.battles_without_squad_data > 0 {
                return vec![
                    "Ranking unavailable: older battles lack squad records".to_owned(),
                ];
            }
            let mut ranked = candidates.clone();
            ranked.sort_unstable_by(|a, b|
                a.side.cmp(&b.side)
                    .then_with(|| cmp(score(b, metric), score(a, metric)))
                    .then_with(|| a.id.cmp(&b.id))
            );
            let mut rows = Vec::with_capacity(ranked.len());
            let mut side = 0;
            let mut previous = (0_u64, 1_u64);
            let mut rank = 0;
            let mut side_count = 0;
            for entry in ranked {
                let value = score(&entry, metric);
                if entry.side != side {
                    rank = 1;
                    side_count = 0;
                } else if cmp(value, previous) != std::cmp::Ordering::Equal {
                    rank = side_count + 1;
                }
                let amount = if metric == 4 {
                    format!("W{}/{} ({:.1}%)", value.0,
                        entry.stats.map_or(0, |row| row.battles_fought),
                        value.0 as f64 / value.1 as f64 * 100.0)
                } else { value.0.to_string() };
                rows.push(format!(
                    "S{}  Rank {}  {}  {}",
                    entry.side, rank, self.squad_label(entry.id), amount,
                ));
                previous = value;
                side = entry.side;
                side_count += 1;
            }
            rows
        })
    }

    pub fn squad_rows(&self) -> Vec<String> {
        let mut ids = self.squads.keys().copied().chain(
            self.created_squads.iter().map(|squad| squad.saved_squad_id)
        ).collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter().map(|id| {
            let label = match self.squad_name(id) {
                Some(name) => format!("Squad #{id} {name}"),
                None => format!("Squad #{id}"),
            };
            if let Some(squad) = self.squads.get(&id) {
                format!(
                    "{label} S{} W{}/{} Lost{} Hit{} Taken{} Kill{}",
                    squad.side, squad.battles_won, squad.battles_fought,
                    squad.ships_lost, squad.damage_done, squad.damage_received,
                    squad.kills,
                ) + if self.retired_squad_ids.contains(&id) {
                    " [Deleted]"
                } else { "" }
            } else {
                let side = self.created_squads.iter().find(|squad|
                    squad.saved_squad_id == id).map_or(0, |squad| squad.side);
                format!("{label} S{side}  Created - no completed battles yet")
            }
        }).collect()
    }

    /// One career projection for both durable-only and source-backed
    /// native menus. Scene identity provides class/initial assignment;
    /// only committed career receipts supply battle and loss statistics.
    pub fn fleet_rows_with_source(&self, source: &[(i32, i64, i64, u8)]) -> Vec<String> {
        let source_by_id = source.iter().map(|&(side, id, squad, kind)|
            (id, (side, squad, kind))).collect::<HashMap<_, _>>();
        let mut ids = self.fleet.keys().copied()
            .chain(self.purchases.iter().map(|(_, ship)| ship.fleet_ship_id))
            .chain(self.authored_roster.keys().copied())
            .chain(source_by_id.keys().copied())
            .collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        ids.into_iter().filter_map(|id| {
            let name = self.fleet_ship_name(id)
                .map_or(String::new(), |name| format!(" ({name})"));
            let purchase = self.purchased_ship(id);
            let authored = self.authored_roster.get(&id);
            let scene = source_by_id.get(&id).copied();
            let assignment = purchase.map(|(_, ship)| ship.saved_squad_id)
                .or_else(|| authored.map(|owner| owner.current_saved_squad_id))
                .or_else(|| scene.map(|(_, squad, _)| squad))
                .map(|squad| if squad == 0 {
                    " Reserve".to_owned()
                } else {
                    format!(" {}", self.squad_label(squad))
                }).unwrap_or_default();
            let type_label = self.known_fleet_ship_type(id)
                .or_else(|| scene.map(|(_, _, kind)| kind))
                .map_or(String::new(), |kind| format!(" Type {kind}"));
            if let Some((side, purchased)) = purchase {
                let unplayed = self.fleet.get(&id)
                    .is_none_or(|ship| ship.battles_fought == 0 && !ship.is_dead);
                if unplayed {
                    let origin = if self.imported_fleet_ids.contains(&id) {
                        "Imported"
                    } else if self.awarded_fleet_ids.contains(&id) {
                        "Awarded"
                    } else { "Purchased" };
                    return Some(format!(
                        "#{id}{name} S{side} Type {} {origin} - no completed battles{assignment}",
                        purchased.ship_type,
                    ));
                }
            }
            if let Some(ship) = self.fleet.get(&id) {
                // Older campaign summaries can predate combat telemetry.
                // Never display partial historical shots or damage as
                // complete zeros in the original FleetShip career view.
                let observed = |value: u64| {
                    if ship.combat_history_complete {
                        value.to_string()
                    } else { "?".to_owned() }
                };
                return Some(format!(
                    "#{id}{name} S{}{type_label} W{}/{} Shots{} Hit{} Taken{} Kill{} M{}{}{}",
                    ship.side, ship.battles_won, ship.battles_fought,
                    observed(ship.combat.observed_turret_shots),
                    observed(ship.combat.enemy_tsv_damage_done),
                    observed(ship.combat.tsv_damage_received),
                    ship.combat.source_kills.map_or("?".to_owned(), |count| count.to_string()),
                    ship.minerals_mined,
                    if ship.is_dead { " LOST" } else { "" }, assignment,
                ));
            }
            if let Some(owner) = authored {
                return Some(format!(
                    "#{id}{name} S{}{type_label} Original - no completed battles{assignment}",
                    owner.side,
                ));
            }
            scene.map(|(side, _, _)| format!(
                "#{id}{name} S{side}{type_label} Original - no completed battles{assignment}",
            ))
        }).collect()
    }

    /// Original Ships.GetShipRanking compares living FleetShips only,
    /// independently per side. Equal values receive the first shared rank
    /// (1,1,3), never an arbitrary ship ID tie-breaker. Source-authored
    /// unplayed ships and fresh purchases participate with zero career
    /// counts. No rank is asserted when old receipts lack the information
    /// needed to compare the entire side's fleet.
    pub fn fleet_ranking_rows_with_source(
        &self, source: &[(i32, i64, i64, u8)],
    ) -> [Vec<String>; 6] {
        let mut rankings = self.fleet_rankings(source).into_iter();
        NativeFleetRankMetric::ALL.map(|metric| {
            rankings.next().expect("one standing list per fleet rank metric")
                .into_iter().map(|entry| match entry {
                    FleetRanking::Incomplete(side) => format!("Side {side}: incomplete historical FleetShip records"),
                    FleetRanking::Ranked { side, id, rank, score, battles_fought } => {
                        let label = self.fleet_ship_name(id)
                            .map(|name| format!(" ({name})")).unwrap_or_default();
                        let amount = if matches!(metric, NativeFleetRankMetric::Record) {
                            let percent = score.0 as f64 / score.1 as f64 * 100.0;
                            format!("W{}/{battles_fought} ({percent:.1}%)", score.0)
                        } else { score.0.to_string() };
                        format!("S{side}  Rank {rank}  FleetShip #{id}{label}  {amount}")
                    }
                }).collect()
        })
    }

    fn fleet_rankings(&self, source: &[(i32, i64, i64, u8)]) -> [Vec<FleetRanking>; 6] {
        use NativeFleetRankMetric as Metric;
        #[derive(Clone, Copy)]
        struct Candidate<'a> {
            id: i64,
            side: i32,
            record: Option<&'a FleetProgress>,
        }
        let purchased = self.purchases.iter().map(|(side, ship)|
            (ship.fleet_ship_id, *side)).collect::<HashMap<_, _>>();
        let authored = self.authored_roster.iter().map(|(&id, owner)|
            (id, owner.side)).collect::<HashMap<_, _>>();
        let imported = source.iter().map(|&(side, id, _, _)|
            (id, side)).collect::<HashMap<_, _>>();
        let mut ids = self.fleet.keys().copied()
            .chain(purchased.keys().copied())
            .chain(authored.keys().copied())
            .chain(imported.keys().copied()).collect::<Vec<_>>();
        ids.sort_unstable();
        ids.dedup();
        let candidates = ids.into_iter().filter_map(|id| {
            let record = self.fleet.get(&id);
            if record.is_some_and(|ship| ship.is_dead) { return None; }
            let side = record.map(|record| record.side)
                .or_else(|| purchased.get(&id).copied())
                .or_else(|| authored.get(&id).copied())
                .or_else(|| imported.get(&id).copied())?;
            matches!(side, 1 | 2).then_some(Candidate { id, side, record })
        }).collect::<Vec<_>>();
        let score = |entry: &Candidate<'_>, metric: Metric| -> (u64, u64) {
            let record = entry.record;
            match metric {
                Metric::Shots => (record.map_or(0, |item| item.combat.observed_turret_shots), 1),
                Metric::DamageDone => (record.map_or(0, |item| item.combat.enemy_tsv_damage_done), 1),
                Metric::DamageReceived => (record.map_or(0, |item| item.combat.tsv_damage_received), 1),
                Metric::Kills => (record.and_then(|item| item.combat.source_kills).unwrap_or(0), 1),
                Metric::Record => record.filter(|item| item.battles_fought > 0)
                    .map_or((0, 1), |item| (item.battles_won, item.battles_fought)),
                Metric::Minerals => (record.map_or(0, |item| item.minerals_mined), 1),
            }
        };
        let compare = Metric::compare;
        Metric::ALL.map(|metric| {
            // Source ranks each faction separately. A missing earlier
            // combat receipt for Bees cannot invalidate an otherwise
            // complete Humans leaderboard (or vice versa).
            let incomplete = [1, 2].map(|side| {
                self.battles_without_fleet_data > 0 ||
                (!matches!(metric, Metric::Record | Metric::Minerals) && candidates.iter().any(|ship|
                    ship.side == side && ship.record.is_some_and(|record|
                        !record.combat_history_complete ||
                        (matches!(metric, Metric::Kills) && record.combat.source_kills.is_none())
                    )))
            });
            let mut ranked = candidates.clone();
            ranked.sort_unstable_by(|a, b|
                a.side.cmp(&b.side)
                    .then_with(|| compare(score(b, metric), score(a, metric)))
                    .then_with(|| a.id.cmp(&b.id))
            );
            let mut rows = Vec::with_capacity(ranked.len());
            let mut previous_side = 0;
            let mut previous_score = (0_u64, 1_u64);
            let mut rank = 0;
            let mut members_in_side = 0;
            let mut incomplete_announced = [false; 2];
            for candidate in ranked {
                let index = (candidate.side - 1) as usize;
                if incomplete[index] {
                    if !incomplete_announced[index] {
                        rows.push(FleetRanking::Incomplete(candidate.side));
                        incomplete_announced[index] = true;
                    }
                    continue;
                }
                let value = score(&candidate, metric);
                if candidate.side != previous_side {
                    rank = 1;
                    members_in_side = 0;
                } else if compare(value, previous_score) != std::cmp::Ordering::Equal {
                    rank = members_in_side + 1;
                }
                rows.push(FleetRanking::Ranked {
                    side: candidate.side, id: candidate.id, rank, score: value,
                    battles_fought: candidate.record.map_or(0, |item| item.battles_fought),
                });
                previous_side = candidate.side;
                previous_score = value;
                members_in_side += 1;
            }
            rows
        })
    }

    pub fn fleet_rows(&self) -> Vec<String> {
        self.fleet_rows_with_source(&[])
    }

}

impl BattleCatalog {
    pub fn reserved_saved_squad_id_ceiling(&self) -> i64 {
        self.battles.iter().filter_map(|entry| entry.mission.as_ref())
            .flat_map(|mission| &mission.victory_squads)
            .map(|grant| grant.saved_squad_id)
            .max().unwrap_or(0)
    }

    pub fn validate(&self) -> io::Result<()> {
        if self.battles.is_empty() || self.battles.iter().any(|entry|
            entry.title.trim().is_empty() || entry.config.as_os_str().is_empty())
        {
            return Err(invalid("The battle catalog needs at least one battle, each with a title and run configuration"));
        }
        if self.campaign_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
            return Err(invalid("campaign_id must not be blank"));
        }
        if let Some(first) = self.buildable_ships.first() {
            if self.buildable_ships.iter().any(|ship|
                ship.player_side != first.player_side) ||
                self.battles.iter().filter_map(|entry| entry.mission.as_ref())
                    .any(|mission| mission.player_side != first.player_side)
            {
                return Err(invalid(
                    "the campaign ship bank and shop must belong to one player faction",
                ));
            }
        }
        if !self.buildable_ships.is_empty() &&
            !self.max_squad_ships.is_some_and(|n| (1..=1024).contains(&n))
        {
            return Err(invalid("a native campaign ship shop requires the authored maximum SavedSquad size"));
        }
        if self.codex_initial.iter().any(|&kind| kind >= 23) ||
            self.codex_initial.iter().copied().collect::<HashSet<_>>().len() !=
                self.codex_initial.len() ||
            self.battles.iter().filter_map(|battle| battle.mission.as_ref())
                .any(|mission| mission.codex_reveals.iter().any(|reveal|
                        reveal.ship_type >= 23) ||
                    mission.codex_reveals.iter().map(|reveal| reveal.ship_type)
                        .collect::<HashSet<_>>().len() != mission.codex_reveals.len())
        {
            return Err(invalid("campaign Codex requires distinct real ship classes 0..22"));
        }
        if self.freeplay_initial.as_ref().is_some_and(|initial| initial.iter().any(|types|
            types.is_empty() || types.iter().any(|&kind| kind >= 23) ||
                types.iter().copied().collect::<HashSet<_>>().len() != types.len()))
        {
            return Err(invalid("campaign FreePlay needs two distinct nonempty faction ship pools"));
        }
        for mission in self.battles.iter().filter_map(|battle| battle.mission.as_ref()) {
            let mut unique = HashSet::new();
            if mission.freeplay_reveals.iter().any(|reveal|
                !matches!(reveal.side, 1 | 2) || reveal.ship_type >= 23 ||
                !unique.insert((reveal.side, reveal.ship_type)))
            {
                return Err(invalid("campaign FreePlay visibility requires distinct faction ship classes"));
            }
            if mission.mode_unlocks.iter().copied().collect::<HashSet<_>>().len() !=
                mission.mode_unlocks.len()
            {
                return Err(invalid("campaign mode unlocks must be distinct"));
            }
        }
        // The original Codex belongs to the campaign's one human account.
        // Do not accidentally merge rival player sides into one career
        // projection when a custom catalog contains mixed missions.
        if !self.codex_initial.is_empty() ||
            self.battles.iter().filter_map(|battle| battle.mission.as_ref())
                .any(|mission| !mission.codex_reveals.is_empty())
        {
            let codex_sides = self.battles.iter()
                .filter_map(|battle| battle.mission.as_ref().map(|mission|
                    mission.player_side))
                .collect::<HashSet<_>>();
            if codex_sides.len() != 1 {
                return Err(invalid("campaign Codex progression requires one player faction"));
            }
        }
        let mut available = HashSet::new();
        for ship in &self.buildable_ships {
            if self.campaign_id.is_none() ||
                !matches!(ship.player_side, 1 | 2) ||
                ship.price_tsv == 0 || ship.ship_type >= 32 ||
                !available.insert((ship.player_side, ship.ship_type)) ||
                !self.battles.iter().any(|entry| entry.mission.as_ref()
                    .is_some_and(|mission| mission.player_side == ship.player_side)) ||
                (!ship.purchasable &&
                    (!ship.unlocked_after.is_empty() || !ship.unlocked_if_any.is_empty())) ||
                ship.unlocked_after.iter().any(|required|
                    !self.battles.iter().any(|entry| entry.mission.as_ref()
                        .is_some_and(|mission| mission.player_side == ship.player_side &&
                            mission.id == *required))) ||
                ship.unlocked_if_any.iter().any(|gate|
                    !self.battles.iter().any(|entry| entry.mission.as_ref()
                        .is_some_and(|mission| mission.player_side == ship.player_side &&
                            mission.id == gate.mission))) ||
                self.battles.iter().filter_map(|entry| entry.mission.as_ref())
                    .any(|mission| mission.player_side == ship.player_side &&
                        (!mission.record_fleet_stats || !mission.persist_fleet_losses))
            {
                return Err(invalid(
                    "native campaign ship shops require unique source prices and persistent casualty receipts on every mission",
                ));
            }
        }
        let mut earlier = HashSet::new();
        let mut advances_on_finish = HashSet::new();
        let mut awarded_squad_ids = HashSet::new();
        for mission in self.battles.iter().filter_map(|entry| entry.mission.as_ref()) {
            let mut enemy_ship_types = HashSet::new();
            if mission.enemy_ship_counts.iter().any(|row|
                row.ship_type >= bees_sim::ship_assets::SHIP_TYPE_COUNT as u8 ||
                    row.count == 0 || !enemy_ship_types.insert(row.ship_type)
            ) {
                return Err(invalid("campaign enemy detail counts have invalid or repeated ship types"));
            }
            if self.campaign_id.is_none() || mission.id.trim().is_empty() ||
                !matches!(mission.player_side, 1 | 2) ||
                ((mission.persist_fleet_losses || mission.bank_player_minerals) &&
                    !mission.record_fleet_stats) ||
                (mission.bank_on_finished &&
                    (!mission.bank_player_minerals ||
                        !matches!(mission.advance_on, AdvanceOn::Finished))) ||
                (mission.persist_enemy_fleet_losses &&
                    (!mission.persist_fleet_losses || !mission.record_fleet_stats)) ||
                (mission.grants_on_finished() &&
                    !matches!(mission.advance_on, AdvanceOn::Finished)) ||
                (mission.evacuation_rewards &&
                    (!mission.grants_on_finished() || !mission.evacuation_rewards_valid())) ||
                (mission.defeat_salvage_prices.is_some_and(|prices|
                    !mission.record_fleet_stats ||
                    prices.iter().any(|&price| price == 0 || price > i32::MAX as u64))) ||
                (!mission.evacuation_rewards &&
                    !mission.evacuation_reward_tiers.is_empty()) ||
                earlier.contains(mission.id.as_str()) ||
                matches!(&mission.intermission,
                    Some(CampaignIntermission::TitaniaToUranus {
                        prior_titania_mission: Some(id),
                    }) if !earlier.contains(id.as_str())) ||
                mission.met_scientists_after.as_ref().is_some_and(|id|
                    !earlier.contains(id.as_str())) ||
                mission.met_scientists_after_any.len() > 128 ||
                mission.met_scientists_after_any.iter().enumerate().any(|(index, id)|
                    !earlier.contains(id.as_str()) ||
                    mission.met_scientists_after_any[..index].contains(id)) ||
                mission.requires.iter().any(|id| !earlier.contains(id.as_str())) ||
                mission.unlock_if_any.len() > 40 ||
                (!mission.retire_on_defeat_types.is_empty() &&
                    (!mission.record_fleet_stats || !mission.persist_fleet_losses)) ||
                mission.retire_on_defeat_types.iter().any(|&kind| kind >= 32) ||
                mission.retire_on_defeat_types.iter().enumerate().any(|(index, kind)|
                    mission.retire_on_defeat_types[..index].contains(kind)) ||
                mission.unlock_if_any.iter().any(|route|
                    !earlier.contains(route.mission.as_str())) ||
                mission.unlock_if_any.iter().enumerate().any(|(index, route)|
                    mission.unlock_if_any[..index].iter().any(|earlier|
                        earlier.mission == route.mission && earlier.result == route.result))
            {
                return Err(invalid(format!(
                    "Mission {:?} needs a campaign ID, unique mission ID, player side 1 or 2, and prerequisites listed earlier in the catalog",
                    mission.id,
                )));
            }
            if !mission.victory_squads.is_empty() && (
                !mission.record_fleet_stats || !mission.persist_fleet_losses ||
                !self.max_squad_ships.is_some_and(|n| (1..=1024).contains(&n)) ||
                mission.victory_squads.len() > 64 ||
                mission.victory_squads.iter().any(|grant|
                    grant.saved_squad_id <= 0 ||
                    grant.saved_squad_id == i64::MAX ||
                    grant.template_saved_squad_id <= 0 ||
                    grant.template_saved_squad_id == i64::MAX ||
                    grant.saved_squad_id == grant.template_saved_squad_id ||
                    !awarded_squad_ids.insert(grant.saved_squad_id))
            ) {
                return Err(invalid(format!(
                    "Mission {:?} requires unique valid new persistent SavedSquads and fleet history",
                    mission.id,
                )));
            }
            if !mission.victory_grants.is_empty() && (
                !self.max_squad_ships.is_some_and(|n| (1..=1024).contains(&n)) ||
                !mission.record_fleet_stats || !mission.persist_fleet_losses ||
                mission.victory_grants.iter().any(|grant|
                    grant.count == 0 || grant.count > 1024 ||
                    // Zero is an unassigned permanent FleetShip in
                    // the source account, not an instantiated game squad.
                    // Players may later assign it using the existing
                    // authoritative purchased-hull transfer transaction.
                    grant.saved_squad_id < 0 ||
                    !self.buildable_ships.iter().any(|shop|
                        shop.player_side == mission.player_side &&
                        shop.ship_type == grant.ship_type)) ||
                mission.victory_grants.iter().map(|grant| grant.count as usize)
                    .sum::<usize>() > 1024
            ) {
                return Err(invalid(format!(
                    "Mission {:?} needs source-priced ship rewards, persistent fleet losses and a SavedSquad cap",
                    mission.id,
                )));
            }
            // Conditional scenarios must have a realizable path for their
            // named outcome. A defeat-only gate cannot activate a victory
            // scenario, and a victory-only advancement cannot unlock a
            // first-attempt defeat. No separate campaign state is needed.
            let route_reachable = |route: &MissionRoute, victory: bool| {
                let prior_finishes = advances_on_finish.contains(route.mission.as_str());
                let required = mission.requires.contains(&route.mission) &&
                    (victory || prior_finishes);
                let alternative = mission.unlock_if_any.iter().any(|condition|
                    condition.mission == route.mission &&
                    match condition.result {
                        RequiredOutcome::Victory => victory,
                        RequiredOutcome::Defeat => !victory,
                        RequiredOutcome::Finished => victory || prior_finishes,
                    });
                !route.config.as_os_str().is_empty() && (required || alternative)
            };
            if mission.on_victory.as_ref().is_some_and(|route|
                !route_reachable(route, true)) ||
                mission.on_defeat.as_ref().is_some_and(|route|
                    !route_reachable(route, false)) ||
                mission.on_victory.as_ref().zip(mission.on_defeat.as_ref())
                    .is_some_and(|(win, defeat)| win.mission != defeat.mission) {
                return Err(invalid(format!(
                    "Mission {:?} requires a reachable previous outcome and a native run for its conditional route",
                    mission.id,
                )));
            }
            earlier.insert(mission.id.as_str());
            if mission.advances_on_finished() {
                advances_on_finish.insert(mission.id.as_str());
            }
        }
        Ok(())
    }

    pub(super) fn shipyard_has_factory(
        &self, progress: &CampaignProgress<'_>, side: i32,
    ) -> bool {
        // The original Challenge SquadMaker exposes ship construction only
        // while the player still owns a living Factory, just like Campaign.
        // Its missions have no NeptuneSeizeMeans preparation marker, so keep
        // the canonical source campaign identity in this shared gate.
        let source_shipyard = matches!(self.campaign_id.as_deref(),
            Some("original-human-challenge" | "original-bee-challenge")) ||
            self.battles.iter().filter_map(|entry| entry.mission.as_ref())
            .any(|mission| mission.player_side == side && matches!(mission.preparation,
                Some(bees_host::presentation::NativeCampaignPreparation::NeptuneSeizeMeans)));
        !source_shipyard || progress.owns_living_factory(side)
    }

    pub(super) fn require_shipyard_factory(
        &self, progress: &CampaignProgress<'_>, side: i32,
    ) -> io::Result<()> {
        if !self.shipyard_has_factory(progress, side) {
            return Err(invalid("campaign ship construction requires a surviving Factory"));
        }
        Ok(())
    }

    /// Commit the exact preflighted requisition and its casualty assignments
    /// in one receipt. Earlier single and batch receipts still replay.
    pub(super) fn buy_fleet(
        &self, progress: &CampaignProgress<'_>, output: &Path, side: i32,
        ships: &[NativePurchasedShip], refills: Vec<CampaignCasualtyRefill>,
    ) -> io::Result<()> {
        let campaign = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("native fleet requisition requires a campaign"))?;
        self.require_shipyard_factory(progress, side)?;
        if !matches!(side, 1 | 2) || ships.is_empty() || ships.len() > 256 ||
            !progress.bank_history_complete
        {
            return Err(invalid("invalid native fleet requisition ownership or quantity"));
        }
        let mut highest = progress.highest_fleet_id();
        let mut cost = 0u64;
        for ship in ships {
            if ship.fleet_ship_id <= highest || ship.saved_squad_id < 0 ||
                progress.is_retired_saved_squad(ship.saved_squad_id) ||
                progress.squads.get(&ship.saved_squad_id).is_some_and(|squad| squad.side != side) ||
                progress.created_squads.iter().any(|squad|
                    squad.saved_squad_id == ship.saved_squad_id && squad.side != side) ||
                !self.buildable_ships.iter().any(|class|
                    class.player_side == side && class.ship_type == ship.ship_type &&
                    class.price_tsv == ship.price_tsv && class.purchasable &&
                    progress.is_ship_unlocked(class))
            {
                return Err(invalid("invalid fleet requisition identity, destination or class"));
            }
            highest = ship.fleet_ship_id;
            cost = cost.checked_add(ship.price_tsv)
                .ok_or_else(|| invalid("fleet requisition cost overflow"))?;
        }
        if progress.unspent_minerals()? < cost {
            return Err(invalid("fleet requisition exceeds verified campaign minerals"));
        }
        if refills.iter().any(|refill| progress.fleet.get(&refill.fleet_ship_id)
            .is_some_and(|ship| ship.is_dead))
        {
            return Err(invalid("Shipyard replacements must be living FleetShips"));
        }
        progress.validate_shipyard_refills(side, ships, &refills)?;
        commit_sequenced_edit(output, campaign, CampaignSequencedEdit::BatchPurchase {
            player_side: side, ships: ships.to_vec(), refills,
        })
    }

    pub(super) fn refill_from_reserve(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, refills: Vec<CampaignCasualtyRefill>,
    ) -> io::Result<()> {
        let campaign = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("reserve refills require a native campaign"))?;
        let lost = progress.lost_player_fleet_ids(side)?;
        if refills.iter().any(|refill| lost.contains(&refill.fleet_ship_id)) {
            return Err(invalid("reserve refills require surviving FleetShips"));
        }
        progress.validate_reserve_refills(side, &refills)?;
        commit_sequenced_edit(output, campaign, CampaignSequencedEdit::ReserveRefills { side, refills })
    }

    /// One immutable career rename. Caller verifies the source squad
    /// against the selected playable missions before committing.
    pub fn name_saved_squad(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, saved_squad_id: i64, name: &str,
    ) -> io::Result<()> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("squad naming requires a native campaign"))?;
        if !matches!(side, 1 | 2) || saved_squad_id <= 0 ||
            progress.is_retired_saved_squad(saved_squad_id) ||
            !valid_saved_squad_name(name) ||
            progress.squad_name(saved_squad_id) == Some(name) ||
            progress.squads.get(&saved_squad_id)
                .is_some_and(|record| record.side != side) ||
            progress.created_squads.iter().any(|record|
                record.saved_squad_id == saved_squad_id && record.side != side)
        {
            return Err(invalid("squad rename needs a live, owned SavedSquad and printable name"));
        }
        let edit = CampaignSquadNameEdit {
            campaign_id: campaign_id.to_owned(), side,
            saved_squad_id, name: name.to_owned(),
        };
        if progress.sequenced_edit_count > 0 {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::SquadName(edit))
        } else {
            commit_campaign_edit(output, "squad-name-", "name.json", &edit)
        }
    }

    /// Record source-verified initial ownership without moving the ship.
    /// Uses the original roster receipt format: equal source/destination
    /// is legal only for the very first provenance claim, never a transfer.
    /// The caller must prove the claimed identity against the playable
    /// authored scene before writing; replay never invents a source ship.
    pub fn register_authored_ship(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, fleet_ship_id: i64, source_squad_id: i64,
        ship_type: u8,
    ) -> io::Result<()> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("original FleetShip registration requires a campaign"))?;
        if !matches!(side, 1 | 2) || fleet_ship_id <= 0 ||
            source_squad_id <= 0 ||
            progress.authored_roster.contains_key(&fleet_ship_id) ||
            progress.purchased_ship(fleet_ship_id).is_some() ||
            progress.fleet.get(&fleet_ship_id)
                .is_some_and(|entry| entry.side != side || entry.is_dead)
        {
            return Err(invalid("original FleetShip needs a new, live, source-owned identity"));
        }
        let edit = CampaignAuthoredAssignment {
            campaign_id: campaign_id.to_owned(), player_side: side,
            fleet_ship_id, from_saved_squad_id: source_squad_id,
            to_saved_squad_id: source_squad_id, ship_type: Some(ship_type),
        };
        if progress.sequenced_edit_count > 0 {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::AuthoredAssignment(edit))
        } else {
            commit_campaign_edit(output, "squad-edit-", "assignment.json", &edit)
        }
    }

    /// One immutable player FleetShip rename. No combat, ownership,
    /// economic or original squad assignment is modified by this edit.
    pub fn name_fleet_ship(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, fleet_ship_id: i64, name: &str,
    ) -> io::Result<()> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("ship naming requires a native campaign"))?;
        if !self.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .any(|mission| mission.player_side == side) ||
            !progress.nameable_fleet_ships().contains(&(side, fleet_ship_id)) ||
            !valid_saved_squad_name(name) ||
            progress.fleet_ship_name(fleet_ship_id) == Some(name)
        {
            return Err(invalid("fleet rename needs a live owned FleetShip and printable name"));
        }
        let edit = CampaignFleetShipNameEdit {
            campaign_id: campaign_id.to_owned(), side,
            fleet_ship_id, name: name.to_owned(),
        };
        if progress.sequenced_edit_count > 0 {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::FleetName(edit))
        } else {
            commit_campaign_edit(output, "fleet-name-", "name.json", &edit)
        }
    }

    /// Append a player-owned SavedSquad without borrowing a transient
    /// Level ItemId. An empty squad remains in the campaign editor and
    /// only becomes a live SquadLifetime after a real ship joins it.
    pub fn create_saved_squad(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, template_id: i64, new_id: i64,
    ) -> io::Result<NativeCreatedSquad> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("new SavedSquads require a native campaign"))?;
        // The caller has already verified the original player template
        // against each native scene. On a fresh campaign, the physical
        // SavedSquad does not yet have a career receipt in progress.squads.
        if !matches!(side, 1 | 2) || template_id <= 0 ||
            progress.is_retired_saved_squad(template_id) ||
            new_id <= progress.highest_saved_squad_id() ||
            new_id <= 0 || new_id == i64::MAX
        {
            return Err(invalid("new SavedSquad requires an owned template and unused persistent ID"));
        }
        let squad = NativeCreatedSquad {
            saved_squad_id: new_id, template_saved_squad_id: template_id,
            side,
        };
        let edit = CampaignSquadCreation {
            campaign_id: campaign_id.to_owned(), squad,
        };
        if progress.sequenced_edit_count > 0 {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::Create(edit))?;
        } else {
            commit_campaign_edit(output, "squad-", "squad.json", &edit)?;
        }
        Ok(squad)
    }

    /// Save a new squad, its assigned reserve ships and the associated
    /// player tactics together, for both formation and duplication.
    /// Future edits use the same ordered career stream, so subsequent
    /// transfers and renames cannot replay before this new squad exists.
    pub fn create_populated_saved_squad(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        squad: NativeCreatedSquad, purchased_ids: &[i64],
        authored: &[(i64, u8)], tactics: NativeSavedSquadTactics,
    ) -> io::Result<()> {
        let campaign = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("native squad duplication requires a campaign"))?;
        if !matches!(squad.side, 1 | 2) ||
            squad.saved_squad_id <= progress.highest_saved_squad_id() ||
            squad.saved_squad_id == i64::MAX ||
            squad.template_saved_squad_id <= 0 ||
            squad.template_saved_squad_id == squad.saved_squad_id ||
            progress.is_retired_saved_squad(squad.template_saved_squad_id) ||
            tactics.side != squad.side ||
            tactics.saved_squad_id != squad.saved_squad_id ||
            !(1..=40).contains(&tactics.shooting_strategy_id) ||
            tactics.formation.is_some_and(|formation| !formation.is_valid()) ||
            !tactics.placements_valid() ||
            purchased_ids.len() + authored.len() > 32768
        {
            return Err(invalid("invalid SavedSquad duplicate source or tactics"));
        }
        let mut seen = HashSet::new();
        for &id in purchased_ids {
            if id <= 0 || !seen.insert(id) ||
                !progress.purchased_ship(id).is_some_and(|(side, ship)|
                    side == squad.side && ship.saved_squad_id == 0) ||
                progress.fleet.get(&id).is_some_and(|fleet| fleet.is_dead)
            {
                return Err(invalid("duplicated purchased FleetShip must be live and in reserve"));
            }
        }
        for &(id, kind) in authored {
            if id <= 0 || !seen.insert(id) ||
                !progress.authored_roster.get(&id).is_some_and(|owner|
                    owner.side == squad.side && owner.current_saved_squad_id == 0 &&
                    owner.ship_type.is_none_or(|old| old == kind)) ||
                progress.fleet.get(&id).is_some_and(|fleet|
                    fleet.is_dead || fleet.ship_type.is_some_and(|old| old != kind))
            {
                return Err(invalid("duplicated source FleetShip must be owned and in reserve"));
            }
        }
        commit_sequenced_edit(output, campaign, CampaignSequencedEdit::Duplicate {
            squad, purchased_ids: purchased_ids.to_vec(),
            authored: authored.to_vec(), tactics,
        })
    }

    /// Persist a full validated set of purchased FleetShip assignments as
    /// one immutable career receipt. The scene preflight belongs to the
    /// caller; this method enforces precise current ownership and uniqueness.
    pub fn transfer_purchased_ships(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, moves: &[(i64, i64)], refills: Vec<CampaignCasualtyRefill>,
    ) -> io::Result<usize> {
        let campaign = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("fleet reorganization requires a native campaign"))?;
        if !matches!(side, 1 | 2) || moves.is_empty() || moves.len() > 32768 {
            return Err(invalid("invalid fleet reorganization size or player side"));
        }
        let mut seen = HashSet::with_capacity(moves.len());
        let mut transfers = Vec::with_capacity(moves.len());
        let foreign_created_squads = progress.foreign_created_squads(side);
        for &(fleet_id, destination) in moves {
            let (owner, ship) = progress.purchased_ship(fleet_id)
                .ok_or_else(|| invalid("reorganized ship must be a purchased FleetShip"))?;
            if fleet_id <= 0 || !seen.insert(fleet_id) || owner != side ||
                destination < 0 || ship.saved_squad_id == destination ||
                progress.is_retired_saved_squad(destination) ||
                progress.fleet.get(&fleet_id).is_some_and(|fleet|
                    fleet.side != side || fleet.is_dead) ||
                (destination > 0 && (
                    progress.squads.get(&destination).is_some_and(|squad|
                        squad.side != side) ||
                    foreign_created_squads.contains(&destination)))
            {
                return Err(invalid("invalid or stale fleet batch assignment"));
            }
            transfers.push((fleet_id, ship.saved_squad_id, destination));
        }
        progress.validate_refills(side, &refills, moves.iter().map(|&(id, to)|
            (id, to, progress.known_fleet_ship_type(id))))?;
        commit_sequenced_edit(output, campaign,
            CampaignSequencedEdit::BatchTransfer { side, transfers, refills })?;
        Ok(moves.len())
    }

    /// Publish acquired and original hull assignments as one roster edit.
    /// A first claim of an original hull still needs its source class.
    pub fn move_squad_ships(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, moves: &[(i64, i64, i64, Option<u8>)], transfers: Vec<(i64, i64, i64)>,
        refills: Vec<CampaignCasualtyRefill>,
    ) -> io::Result<usize> {
        let campaign = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("original fleet batch requires a native campaign"))?;
        let count = moves.len().saturating_add(transfers.len());
        if !matches!(side, 1 | 2) || count == 0 || count > 32768 {
            return Err(invalid("invalid original fleet batch size or faction"));
        }
        let mut seen = HashSet::with_capacity(moves.len());
        let mut assignments = Vec::with_capacity(moves.len());
        let foreign_created_squads = progress.foreign_created_squads(side);
        for &(id, from, to, kind) in moves {
            let owner = progress.authored_roster.get(&id);
            if id <= 0 || !seen.insert(id) || from < 0 || to < 0 ||
                from == to || progress.purchased_ship(id).is_some() ||
                progress.is_retired_saved_squad(to) ||
                owner.is_some_and(|row| row.side != side ||
                    row.current_saved_squad_id != from ||
                    kind.is_some_and(|value|
                        row.ship_type.is_some_and(|recorded| recorded != value))) ||
                (owner.is_none() && (from == 0 || kind.is_none())) ||
                progress.fleet.get(&id).is_some_and(|fleet|
                    fleet.side != side || (fleet.is_dead && to != 0) ||
                    kind.is_some_and(|value|
                        fleet.ship_type.is_some_and(|recorded| recorded != value))) ||
                (to > 0 && (
                    progress.squads.get(&to).is_some_and(|squad| squad.side != side) ||
                    foreign_created_squads.contains(&to)))
            {
                return Err(invalid("unowned or stale original FleetShip in batch"));
            }
            assignments.push(CampaignAuthoredAssignment {
                campaign_id: campaign.to_owned(), player_side: side,
                fleet_ship_id: id, from_saved_squad_id: from,
                to_saved_squad_id: to, ship_type: kind,
            });
        }
        progress.validate_acquired_transfers(side, &transfers, &mut seen)?;
        if transfers.iter().any(|&(id, _, _)| progress.fleet.get(&id).is_some_and(|ship| ship.is_dead)) {
            return Err(invalid("cannot move lost acquired ships in a squad edit"));
        }
        let replacements = moves.iter().map(|&(id, _, to, kind)|
            (id, to, kind.or_else(|| progress.known_fleet_ship_type(id))))
            .chain(transfers.iter().map(|&(id, _, to)| (id, to, progress.known_fleet_ship_type(id))));
        progress.validate_refills(side, &refills, replacements)?;
        let edit = if transfers.is_empty() {
            CampaignSequencedEdit::BatchAuthoredAssignments { side, assignments, refills }
        } else {
            CampaignSequencedEdit::BatchFleetMove { side, assignments, transfers, refills }
        };
        commit_sequenced_edit(output, campaign, edit)?;
        Ok(count)
    }

    /// Retire a vacant user-created or earned squad without rewriting
    /// previous battles. Its stable ID remains reserved for all time.
    /// Physical ships must first be moved into another squad or reserve
    /// through the existing validated transfer/assignment operations.
    pub fn retire_saved_squad(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, saved_squad_id: i64,
    ) -> io::Result<()> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("SavedSquad deletion requires a native campaign"))?;
        if !progress.can_commit_saved_squad_retirement(side, saved_squad_id) {
            return Err(invalid("retired SavedSquad must be created, unreferenced and have all ships in reserve"));
        }
        let edit = CampaignSquadRetirement {
            campaign_id: campaign_id.to_owned(), side, saved_squad_id,
        };
        if progress.sequenced_edit_count > 0 {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::Retire(CampaignSquadRetirementWithReserve {
                    campaign_id: campaign_id.to_owned(), side, saved_squad_id,
                    purchased_fleet_ids: Vec::new(), authored_fleet_ids: Vec::new(),
                    refills: Vec::new(),
                }))
        } else {
            commit_campaign_edit(output, "squad-retire-", "retirement.json", &edit)
        }
    }

    /// Retire a created squad, fill its verified casualty replacements,
    /// and return the other FleetShips to reserve in one immutable edit.
    /// The caller has preflighted the final fleet across campaign routes.
    pub fn retire_saved_squad_with_reserve(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        side: i32, saved_squad_id: i64,
        purchased_fleet_ids: &[i64], authored_fleet_ids: &[i64],
        refills: &[CampaignCasualtyRefill],
    ) -> io::Result<()> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("SavedSquad deletion requires a native campaign"))?;
        if !progress.can_retire_saved_squad(side, saved_squad_id) ||
            purchased_fleet_ids.len() > 32768 || authored_fleet_ids.len() > 32768 {
            return Err(invalid("SavedSquad cannot be deleted or contains too many FleetShips"));
        }
        let purchased = progress.purchase_indices_for_side(side).filter_map(|index| {
            let ship = progress.purchases[index].1;
            (ship.saved_squad_id == saved_squad_id).then_some(ship.fleet_ship_id)
        }).collect::<HashSet<_>>();
        let authored = progress.authored_roster.iter().filter_map(|(&id, owner)|
            (owner.side == side && owner.current_saved_squad_id == saved_squad_id)
                .then_some(id)).collect::<HashSet<_>>();
        if purchased.len() != purchased_fleet_ids.len() ||
            authored.len() != authored_fleet_ids.len() ||
            purchased_fleet_ids.iter().any(|id| !purchased.contains(id)) ||
            authored_fleet_ids.iter().any(|id| !authored.contains(id)) {
            return Err(invalid("SavedSquad reserve transfers differ from its current FleetShips"));
        }
        let edit = CampaignSquadRetirementWithReserve {
            campaign_id: campaign_id.to_owned(), side, saved_squad_id,
            purchased_fleet_ids: purchased_fleet_ids.to_vec(),
            authored_fleet_ids: authored_fleet_ids.to_vec(),
            refills: refills.to_vec(),
        };
        edit.refill_destinations(progress, &purchased, &authored)?;
        if progress.sequenced_edit_count > 0 || !refills.is_empty() {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::Retire(edit))
        } else {
            commit_campaign_edit(output, "squad-reserve-retire-", "retirement.json", &edit)
        }
    }

    /// Publish an authenticated, zero-cost SavedSquad tactics change.
    /// The caller has already checked every mission configuration using
    /// the common native scene installer. No completed battle is mutated.
    pub fn set_saved_squad_tactics(
        &self, progress: &CampaignProgress<'_>, output: &Path,
        entry: NativeSavedSquadTactics,
    ) -> io::Result<()> {
        let campaign_id = self.campaign_id.as_deref()
            .ok_or_else(|| invalid("saved tactics require a campaign"))?;
        if !matches!(entry.side, 1 | 2) || entry.saved_squad_id <= 0 ||
            progress.is_retired_saved_squad(entry.saved_squad_id) ||
            !(1..=40).contains(&entry.shooting_strategy_id) ||
            entry.formation.is_some_and(|formation| !formation.is_valid()) ||
            !entry.placements_valid() ||
            progress.tactics_for_squad(entry.side, entry.saved_squad_id).as_ref() == Some(&entry) ||
            progress.squads.get(&entry.saved_squad_id)
                .is_some_and(|squad| squad.side != entry.side) ||
            progress.created_squads.iter().any(|squad|
                squad.saved_squad_id == entry.saved_squad_id &&
                squad.side != entry.side)
        {
            return Err(invalid("invalid or unchanged SavedSquad tactics"));
        }
        let edit = CampaignTacticsEdit {
            campaign_id: campaign_id.to_owned(), tactics: entry,
        };
        if progress.sequenced_edit_count > 0 {
            commit_sequenced_edit(output, campaign_id,
                CampaignSequencedEdit::Tactics(edit))
        } else {
            commit_campaign_edit(output, "tactics-", "tactics.json", &edit)
        }
    }

    /// Apply one fully published, chronologically ordered career edit.
    /// Historical per-kind receipts remain immutable and replay first.
    fn apply_sequenced_edit(
        &self, progress: &mut CampaignProgress<'_>, edit: CampaignSequencedEdit,
    ) -> io::Result<()> {
        let edit = match edit {
            CampaignSequencedEdit::BatchAuthoredAssignments { side, assignments, refills } =>
                CampaignSequencedEdit::BatchFleetMove { side, assignments, transfers: Vec::new(), refills },
            other => other,
        };
        // The outer career receipt is bound to the active campaign by the
        // reader. Also authenticate embedded legacy-format edit payloads:
        // they must not claim a different career under an otherwise valid
        // outer receipt.
        let campaign = self.campaign_id.as_deref().unwrap_or("");
        let belongs = match &edit {
            CampaignSequencedEdit::Duplicate { .. } => true,
            CampaignSequencedEdit::Purchase(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::BatchPurchase { .. } => true,
            CampaignSequencedEdit::Transfer(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::BatchTransfer { .. } => true,
            CampaignSequencedEdit::BatchAuthoredAssignments { .. } |
            CampaignSequencedEdit::BatchFleetMove { .. } => true,
            CampaignSequencedEdit::ReserveRefills { .. } => true,
            CampaignSequencedEdit::AuthoredAssignment(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::Tactics(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::SquadName(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::FleetName(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::Create(row) => row.campaign_id == campaign,
            CampaignSequencedEdit::Retire(row) => row.campaign_id == campaign,
        };
        if !belongs {
            return Err(invalid("sequenced campaign edit belongs to another career"));
        }
        // Completed battle outcomes are folded before these edits.
        // Consequently a hull can already be marked lost by a LATER battle
        // at replay time. Validate current loss at command admission; here
        // enforce immutable ownership and receipt order without rejecting
        // an historically valid earlier ship transfer.
        match edit {
            CampaignSequencedEdit::Duplicate {
                squad, purchased_ids, authored, tactics,
            } => {
                if !matches!(squad.side, 1 | 2) ||
                    squad.saved_squad_id <= 0 ||
                    squad.saved_squad_id == i64::MAX ||
                    progress.squads.get(&squad.saved_squad_id)
                        .is_some_and(|record| record.side != squad.side) ||
                    progress.awarded_saved_squad_ids.contains(&squad.saved_squad_id) ||
                    progress.retired_squad_ids.contains(&squad.saved_squad_id) ||
                    squad.template_saved_squad_id <= 0 ||
                    squad.template_saved_squad_id == squad.saved_squad_id ||
                    progress.is_retired_saved_squad(squad.template_saved_squad_id) ||
                    progress.squads.get(&squad.template_saved_squad_id)
                        .is_some_and(|record| record.side != squad.side) ||
                    progress.created_squads.iter().any(|record|
                        record.saved_squad_id == squad.template_saved_squad_id &&
                        record.side != squad.side) ||                    progress.created_squads.iter().any(|old|
                        old.saved_squad_id == squad.saved_squad_id) ||
                    tactics.side != squad.side ||
                    tactics.saved_squad_id != squad.saved_squad_id ||
                    !(1..=40).contains(&tactics.shooting_strategy_id) ||
                    tactics.formation.is_some_and(|formation| !formation.is_valid()) ||
                    !tactics.placements_valid() ||
                    purchased_ids.len() + authored.len() > 32768
                {
                    return Err(invalid("invalid atomic SavedSquad duplicate"));
                }
                let mut seen = HashSet::new();
                for &id in &purchased_ids {
                    if id <= 0 || !seen.insert(id) ||
                        !progress.purchased_ship(id).is_some_and(|(side, ship)|
                            side == squad.side && ship.saved_squad_id == 0) ||
                        progress.fleet.get(&id)
                            .is_some_and(|fleet| fleet.side != squad.side)
                    {
                        return Err(invalid("duplicate claims an unavailable purchased reserve hull"));
                    }
                }
                for &(id, kind) in &authored {
                    if id <= 0 || !seen.insert(id) ||
                        !progress.authored_roster.get(&id).is_some_and(|owner|
                            owner.side == squad.side &&
                            owner.current_saved_squad_id == 0 &&
                            owner.ship_type.is_none_or(|known| known == kind)) ||
                        progress.fleet.get(&id).is_some_and(|fleet|
                            fleet.side != squad.side ||
                            fleet.ship_type.is_some_and(|known| known != kind))
                    {
                        return Err(invalid("duplicate claims an unavailable original reserve hull"));
                    }
                }
                let purchased_set = purchased_ids.iter().copied()
                    .collect::<HashSet<_>>();
                for (_, ship) in &mut progress.purchases {
                    if purchased_set.contains(&ship.fleet_ship_id) {
                        ship.saved_squad_id = squad.saved_squad_id;
                    }
                }
                for (id, kind) in authored {
                    let owner = progress.authored_roster.get_mut(&id)
                        .expect("duplicate authored reserve was verified");
                    owner.current_saved_squad_id = squad.saved_squad_id;
                    if owner.ship_type.is_none() { owner.ship_type = Some(kind); }
                }
                progress.created_squads.push(squad);
                progress.tactics.push(tactics);
                progress.transfer_count = progress.transfer_count
                    .checked_add(purchased_ids.len() as u64)
                    .ok_or_else(|| invalid("saved squad transfer count overflow"))?;
                progress.authored_transfer_count = progress.authored_transfer_count
                    .checked_add((seen.len() - purchased_ids.len()) as u64)
                    .ok_or_else(|| invalid("authored squad edit counter overflow"))?;
                progress.tactics_edits = progress.tactics_edits.checked_add(1)
                    .ok_or_else(|| invalid("SavedSquad tactics history overflow"))?;
            }
            CampaignSequencedEdit::Purchase(receipt) => {
                let ship = receipt.ship;
                if ship.fleet_ship_id <= 0 ||
                    progress.purchased_by_id.contains_key(&ship.fleet_ship_id) ||
                    progress.authored_roster.contains_key(&ship.fleet_ship_id) ||
                    ship.saved_squad_id < 0 ||
                    progress.is_retired_saved_squad(ship.saved_squad_id) ||
                    !self.buildable_ships.iter().any(|entry|
                        entry.player_side == receipt.player_side &&
                        entry.ship_type == ship.ship_type &&
                        entry.price_tsv == ship.price_tsv && entry.purchasable)
                {
                    return Err(invalid("invalid sequenced fleet purchase"));
                }
                progress.spent_minerals = progress.spent_minerals
                    .checked_add(ship.price_tsv)
                    .ok_or_else(|| invalid("campaign purchase total overflow"))?;
                let fleet = progress.fleet.entry(ship.fleet_ship_id)
                    .or_insert_with(|| FleetProgress {
                        side: receipt.player_side, ship_type: Some(ship.ship_type),
                        loss_history_complete: true, combat_history_complete: true,
                        special_history_complete: true,
                        combat: NativeFleetCombatStats {
                            source_kills: Some(0), ..NativeFleetCombatStats::default()
                        },
                        ..FleetProgress::default()
                    });
                if fleet.side != receipt.player_side ||
                    fleet.ship_type.is_some_and(|kind| kind != ship.ship_type)
                {
                    return Err(invalid("sequenced purchase conflicts with recorded FleetShip"));
                }
                progress.append_purchase(receipt.player_side, ship)?;
            }
            CampaignSequencedEdit::BatchPurchase { player_side, ships, refills } => {
                if !matches!(player_side, 1 | 2) ||
                    ships.is_empty() || ships.len() > 256 {
                    return Err(invalid("invalid native multi-hull purchase"));
                }
                let mut ids = HashSet::with_capacity(ships.len());
                let mut cost = 0u64;
                // The edition is immutable and all hulls and their exact
                // source prices are checked before changing the bank.
                for ship in &ships {
                    if ship.fleet_ship_id <= 0 || !ids.insert(ship.fleet_ship_id) ||
                        ship.saved_squad_id < 0 ||
                        progress.is_retired_saved_squad(ship.saved_squad_id) ||
                        progress.purchased_by_id.contains_key(&ship.fleet_ship_id) ||
                        progress.authored_roster.contains_key(&ship.fleet_ship_id) ||
                        !self.buildable_ships.iter().any(|class|
                            class.player_side == player_side &&
                            class.ship_type == ship.ship_type &&
                            class.price_tsv == ship.price_tsv && class.purchasable) ||
                        (ship.saved_squad_id > 0 &&
                            (progress.squads.get(&ship.saved_squad_id)
                                .is_some_and(|squad| squad.side != player_side) ||
                             progress.created_squads.iter().any(|squad|
                                squad.saved_squad_id == ship.saved_squad_id &&
                                squad.side != player_side)))
                    {
                        return Err(invalid("invalid class, destination or identity in native batch purchase"));
                    }
                    cost = cost.checked_add(ship.price_tsv)
                        .ok_or_else(|| invalid("batch purchase mineral cost overflow"))?;
                    if progress.fleet.get(&ship.fleet_ship_id)
                        .is_some_and(|fleet| fleet.side != player_side ||
                            fleet.ship_type.is_some_and(|kind| kind != ship.ship_type)) {
                        return Err(invalid("historical FleetShip conflicts with batch purchase"));
                    }
                }
                progress.validate_shipyard_refills(player_side, &ships, &refills)?;
                progress.assign_reserved_refills(&refills)?;
                progress.spent_minerals = progress.spent_minerals
                    .checked_add(cost)
                    .ok_or_else(|| invalid("batch purchase total overflow"))?;
                progress.record_casualty_refills(player_side, refills);
                for ship in ships {
                    progress.fleet.entry(ship.fleet_ship_id)
                        .or_insert_with(|| FleetProgress {
                            side: player_side, ship_type: Some(ship.ship_type),
                            loss_history_complete: true, combat_history_complete: true,
                            special_history_complete: true,
                            combat: NativeFleetCombatStats {
                                source_kills: Some(0),
                                ..NativeFleetCombatStats::default()
                            },
                            ..FleetProgress::default()
                        });
                    progress.append_purchase(player_side, ship)?;
                }
            }
            CampaignSequencedEdit::Transfer(transfer) => {
                let index = *progress.purchased_by_id.get(&transfer.fleet_ship_id)
                    .ok_or_else(|| invalid("sequenced transfer has no purchased FleetShip"))?;
                let member = progress.purchases.get_mut(index)
                    .ok_or_else(|| invalid("sequenced transfer purchase index is invalid"))?;
                if member.0 != transfer.player_side ||
                    member.1.saved_squad_id != transfer.from_saved_squad_id ||
                    transfer.to_saved_squad_id < 0 ||
                    transfer.to_saved_squad_id == transfer.from_saved_squad_id ||
                    progress.retired_squad_ids.contains(&transfer.to_saved_squad_id) ||
                    progress.fleet.get(&transfer.fleet_ship_id)
                        .is_some_and(|fleet| fleet.side != transfer.player_side) ||
                    (transfer.to_saved_squad_id > 0 &&
                        (progress.squads.get(&transfer.to_saved_squad_id)
                            .is_some_and(|squad| squad.side != transfer.player_side) ||
                         progress.created_squads.iter().any(|squad|
                            squad.saved_squad_id == transfer.to_saved_squad_id &&
                            squad.side != transfer.player_side) ||
                         progress.tactics.iter().any(|entry|
                            entry.saved_squad_id == transfer.to_saved_squad_id &&
                            entry.side != transfer.player_side)))
                {
                    return Err(invalid("invalid or stale sequenced purchased FleetShip transfer"));
                }
                member.1.saved_squad_id = transfer.to_saved_squad_id;
                progress.transfer_count = progress.transfer_count.checked_add(1)
                    .ok_or_else(|| invalid("saved squad transfer count overflow"))?;
            }
            CampaignSequencedEdit::BatchTransfer { side, transfers, refills } => {
                if !matches!(side, 1 | 2) || transfers.is_empty() || transfers.len() > 32768 {
                    return Err(invalid("invalid native fleet batch assignment"));
                }
                progress.validate_acquired_transfers(side, &transfers, &mut HashSet::new())?;
                progress.validate_refills(side, &refills, transfers.iter().map(|&(id, _, to)|
                    (id, to, progress.known_fleet_ship_type(id))))?;
                progress.apply_acquired_transfers(side, &transfers)?;
                progress.record_casualty_refills(side, refills);
            }
            CampaignSequencedEdit::BatchAuthoredAssignments { .. } =>
                unreachable!("legacy assignments are normalized before replay"),
            CampaignSequencedEdit::BatchFleetMove { side, assignments, transfers, refills } => {
                let count = assignments.len().saturating_add(transfers.len());
                if !matches!(side, 1 | 2) || count == 0 || count > 32768 {
                    return Err(invalid("invalid original FleetShip batch assignment"));
                }
                let mut seen = HashSet::with_capacity(assignments.len());
                for edit in &assignments {
                    let owner = progress.authored_roster.get(&edit.fleet_ship_id);
                    if edit.campaign_id != campaign ||
                        edit.player_side != side ||
                        edit.fleet_ship_id <= 0 || !seen.insert(edit.fleet_ship_id) ||
                        edit.from_saved_squad_id < 0 || edit.to_saved_squad_id < 0 ||
                        edit.from_saved_squad_id == edit.to_saved_squad_id ||
                        progress.purchased_ship(edit.fleet_ship_id).is_some() ||
                        progress.is_retired_saved_squad(edit.to_saved_squad_id) ||
                        owner.is_some_and(|row| row.side != side ||
                            row.current_saved_squad_id != edit.from_saved_squad_id ||
                            edit.ship_type.is_some_and(|kind|
                                row.ship_type.is_some_and(|recorded| recorded != kind))) ||
                        (owner.is_none() && (edit.from_saved_squad_id == 0 ||
                            edit.ship_type.is_none())) ||
                        progress.fleet.get(&edit.fleet_ship_id).is_some_and(|fleet|
                            fleet.side != side ||
                            edit.ship_type.is_some_and(|kind|
                                fleet.ship_type.is_some_and(|recorded| recorded != kind))) ||
                        (edit.to_saved_squad_id > 0 &&
                            (progress.squads.get(&edit.to_saved_squad_id)
                                .is_some_and(|squad| squad.side != side) ||
                             progress.created_squads.iter().any(|squad|
                                squad.saved_squad_id == edit.to_saved_squad_id &&
                                squad.side != side)))
                    {
                        return Err(invalid("invalid or stale original FleetShip batch assignment"));
                    }
                }
                progress.validate_acquired_transfers(side, &transfers, &mut seen)?;
                let replacements = assignments.iter().map(|edit|
                    (edit.fleet_ship_id, edit.to_saved_squad_id, edit.ship_type
                        .or_else(|| progress.known_fleet_ship_type(edit.fleet_ship_id))))
                    .chain(transfers.iter().map(|&(id, _, to)| (id, to, progress.known_fleet_ship_type(id))));
                progress.validate_refills(side, &refills, replacements)?;
                progress.apply_acquired_transfers(side, &transfers)?;
                progress.record_casualty_refills(side, refills);
                let authored_count = assignments.len() as u64;
                for edit in assignments {
                    let owner = progress.authored_roster.entry(edit.fleet_ship_id)
                        .or_insert(AuthoredRosterOwner {
                            side, initial_saved_squad_id: edit.from_saved_squad_id,
                            current_saved_squad_id: edit.from_saved_squad_id,
                            ship_type: edit.ship_type,
                        });
                    owner.current_saved_squad_id = edit.to_saved_squad_id;
                    if owner.ship_type.is_none() { owner.ship_type = edit.ship_type; }
                }
                progress.authored_transfer_count = progress.authored_transfer_count
                    .checked_add(authored_count)
                    .ok_or_else(|| invalid("authored squad edit counter overflow"))?;
            }
            CampaignSequencedEdit::ReserveRefills { side, refills } => {
                progress.apply_reserve_refills(side, refills)?;
            }
            CampaignSequencedEdit::AuthoredAssignment(edit) => {
                if !matches!(edit.player_side, 1 | 2) ||
                    edit.fleet_ship_id <= 0 || edit.from_saved_squad_id < 0 ||
                    edit.to_saved_squad_id < 0 ||
                    (edit.from_saved_squad_id == edit.to_saved_squad_id &&
                        (edit.from_saved_squad_id == 0 ||
                         progress.authored_roster.contains_key(&edit.fleet_ship_id))) ||
                    progress.purchased_ship(edit.fleet_ship_id).is_some() ||
                    progress.is_retired_saved_squad(edit.to_saved_squad_id) ||
                    (edit.to_saved_squad_id > 0 &&
                        (progress.squads.get(&edit.to_saved_squad_id)
                            .is_some_and(|squad| squad.side != edit.player_side) ||
                         progress.created_squads.iter().any(|squad|
                            squad.saved_squad_id == edit.to_saved_squad_id &&
                            squad.side != edit.player_side))) ||
                    progress.fleet.get(&edit.fleet_ship_id)
                        .is_some_and(|fleet| fleet.side != edit.player_side)
                {
                    return Err(invalid("invalid sequenced authored assignment"));
                }
                let owner = progress.authored_roster.entry(edit.fleet_ship_id)
                    .or_insert(AuthoredRosterOwner {
                        side: edit.player_side,
                        initial_saved_squad_id: edit.from_saved_squad_id,
                        current_saved_squad_id: edit.from_saved_squad_id,
                        ship_type: edit.ship_type,
                    });
                if owner.side != edit.player_side ||
                    owner.current_saved_squad_id != edit.from_saved_squad_id ||
                    edit.ship_type.is_some_and(|kind|
                        owner.ship_type.is_some_and(|old| old != kind) ||
                        progress.fleet.get(&edit.fleet_ship_id)
                            .and_then(|fleet| fleet.ship_type)
                            .is_some_and(|old| old != kind))
                {
                    return Err(invalid("stale sequenced authored assignment"));
                }
                owner.current_saved_squad_id = edit.to_saved_squad_id;
                if owner.ship_type.is_none() { owner.ship_type = edit.ship_type; }
                if edit.from_saved_squad_id != edit.to_saved_squad_id {
                    progress.authored_transfer_count = progress.authored_transfer_count.checked_add(1)
                        .ok_or_else(|| invalid("authored squad edit counter overflow"))?;
                }
            }
            CampaignSequencedEdit::Tactics(edit) => {
                let entry = edit.tactics;
                if !matches!(entry.side, 1 | 2) || entry.saved_squad_id <= 0 ||
                    progress.is_retired_saved_squad(entry.saved_squad_id) ||
                    !(1..=40).contains(&entry.shooting_strategy_id) ||
                    entry.formation.is_some_and(|formation| !formation.is_valid()) ||
                    !entry.placements_valid() ||
                    progress.tactics_for_squad(entry.side, entry.saved_squad_id).as_ref() == Some(&entry) ||
                    progress.tactics.iter().any(|other| other.saved_squad_id ==
                        entry.saved_squad_id && other.side != entry.side) ||
                    progress.squads.get(&entry.saved_squad_id)
                        .is_some_and(|squad| squad.side != entry.side) ||
                    progress.created_squads.iter().any(|squad|
                        squad.saved_squad_id == entry.saved_squad_id &&
                        squad.side != entry.side)
                {
                    return Err(invalid("invalid sequenced SavedSquad tactics"));
                }
                progress.tactics.retain(|other| other.saved_squad_id != entry.saved_squad_id);
                progress.tactics.push(entry);
                progress.tactics_edits = progress.tactics_edits.checked_add(1)
                    .ok_or_else(|| invalid("SavedSquad tactics history overflow"))?;
            }
            CampaignSequencedEdit::SquadName(edit) => {
                if !matches!(edit.side, 1 | 2) || edit.saved_squad_id <= 0 ||
                    progress.is_retired_saved_squad(edit.saved_squad_id) ||
                    !valid_saved_squad_name(&edit.name) ||
                    progress.squad_name(edit.saved_squad_id) == Some(edit.name.as_str()) ||
                    progress.squads.get(&edit.saved_squad_id)
                        .is_some_and(|squad| squad.side != edit.side) ||
                    progress.created_squads.iter().any(|squad|
                        squad.saved_squad_id == edit.saved_squad_id &&
                        squad.side != edit.side)
                {
                    return Err(invalid("invalid sequenced SavedSquad rename"));
                }
                progress.squad_names.insert(edit.saved_squad_id, edit.name);
            }
            CampaignSequencedEdit::FleetName(edit) => {
                if !matches!(edit.side, 1 | 2) || edit.fleet_ship_id <= 0 ||
                    !progress.nameable_fleet_ships().contains(&(edit.side, edit.fleet_ship_id)) ||
                    !valid_saved_squad_name(&edit.name) ||
                    progress.fleet_ship_name(edit.fleet_ship_id) == Some(edit.name.as_str())
                {
                    return Err(invalid("invalid sequenced FleetShip rename"));
                }
                progress.fleet_names.insert(edit.fleet_ship_id, edit.name);
            }
            CampaignSequencedEdit::Create(edit) => {
                let squad = edit.squad;
                if !matches!(squad.side, 1 | 2) ||
                    squad.saved_squad_id <= 0 ||
                    squad.saved_squad_id == i64::MAX ||
                    progress.squads.get(&squad.saved_squad_id)
                        .is_some_and(|record| record.side != squad.side) ||
                    progress.retired_squad_ids.contains(&squad.saved_squad_id) ||
                    progress.created_squads.iter().any(|old|
                        old.saved_squad_id == squad.saved_squad_id) ||
                    squad.template_saved_squad_id <= 0 ||
                    squad.template_saved_squad_id == squad.saved_squad_id ||
                    progress.is_retired_saved_squad(squad.template_saved_squad_id) ||
                    progress.created_squads.iter().any(|old|
                        old.saved_squad_id == squad.template_saved_squad_id &&
                        old.side != squad.side) ||
                    progress.squads.get(&squad.template_saved_squad_id)
                        .is_some_and(|old| old.side != squad.side)
                {
                    return Err(invalid("invalid sequenced SavedSquad creation"));
                }
                progress.created_squads.push(squad);
            }
            CampaignSequencedEdit::Retire(edit) => {
                if !progress.can_retire_saved_squad(edit.side, edit.saved_squad_id) ||
                    edit.purchased_fleet_ids.len() > 32768 ||
                    edit.authored_fleet_ids.len() > 32768
                {
                    return Err(invalid("invalid sequenced SavedSquad retirement"));
                }
                let purchased = progress.purchase_indices_for_side(edit.side).filter_map(|index| {
                    let ship = progress.purchases[index].1;
                    (ship.saved_squad_id == edit.saved_squad_id)
                        .then_some(ship.fleet_ship_id)
                }).collect::<HashSet<_>>();
                let authored = progress.authored_roster.iter().filter_map(|(&id, owner)|
                    (owner.side == edit.side &&
                     owner.current_saved_squad_id == edit.saved_squad_id).then_some(id))
                    .collect::<HashSet<_>>();
                if purchased.len() != edit.purchased_fleet_ids.len() ||
                    authored.len() != edit.authored_fleet_ids.len() ||
                    edit.purchased_fleet_ids.iter().any(|id| !purchased.contains(id)) ||
                    edit.authored_fleet_ids.iter().any(|id| !authored.contains(id)) {
                    return Err(invalid("invalid sequenced SavedSquad reserve members"));
                }
                let destinations = edit.refill_destinations(progress, &purchased, &authored)?;
                for (_, ship) in &mut progress.purchases {
                    if purchased.contains(&ship.fleet_ship_id) {
                        ship.saved_squad_id = destinations.get(&ship.fleet_ship_id).copied().unwrap_or(0);
                    }
                }
                for (&id, owner) in &mut progress.authored_roster {
                    if authored.contains(&id) {
                        owner.current_saved_squad_id = destinations.get(&id).copied().unwrap_or(0);
                    }
                }
                progress.casualty_refills.retain(|refill|
                    !purchased.contains(&refill.fleet_ship_id) && !authored.contains(&refill.fleet_ship_id));
                progress.record_casualty_refills(edit.side, edit.refills);
                progress.transfer_count = progress.transfer_count
                    .checked_add(purchased.len() as u64)
                    .ok_or_else(|| invalid("saved squad transfer count overflow"))?;
                progress.authored_transfer_count = progress.authored_transfer_count
                    .checked_add(authored.len() as u64)
                    .ok_or_else(|| invalid("authored squad edit counter overflow"))?;
                progress.created_squads.retain(|squad|
                    squad.saved_squad_id != edit.saved_squad_id);
                progress.tactics.retain(|row| row.saved_squad_id != edit.saved_squad_id);
                progress.retired_squad_ids.insert(edit.saved_squad_id);
            }
        }
        progress.sequenced_edit_count = progress.sequenced_edit_count.checked_add(1)
            .ok_or_else(|| invalid("sequenced campaign edit count overflow"))?;
        Ok(())
    }

    /// Reconstruct save data from *completed* campaign summaries, not from
    /// mutable UI state. A crashed game cannot half-credit minerals or a
    /// rematch, and re-opening the menu cannot credit the same run twice.
    /// Every FleetShip in a finished battle contributes one BattlesFought,
    /// one BattlesWon on its side's victory, and its exact settled mineral
    /// tally from that battle's Level-owned FleetShip inventory.
    pub(super) fn unity_career_mode(&self, side: i32) -> Option<UnityCareerMode> {
        if !matches!(side, 1 | 2) || self.battles.iter().any(|entry|
            entry.mission.as_ref().is_none_or(|mission| mission.player_side != side))
        {
            return None;
        }
        let original_challenge = match side {
            1 => "original-bee-challenge",
            2 => "original-human-challenge",
            _ => unreachable!("side validated above"),
        };
        if self.campaign_id.as_deref() == Some(original_challenge) {
            return Some(UnityCareerMode::Challenge);
        }
        if self.battles.iter().filter_map(|entry| entry.mission.as_ref()).any(|mission|
            matches!(mission.preparation, Some(
                bees_host::presentation::NativeCampaignPreparation::PlutoReinforcements
            )))
        {
            return Some(UnityCareerMode::Campaign);
        }
        None
    }

    pub(super) fn seed_unity_resume<'a>(
        &'a self, progress: &mut CampaignProgress<'a>, side: i32,
        opening: Option<&super::unity_fleet_progress::CareerOpening>,
    ) -> io::Result<()> {
        use bees_host::presentation::NativeCampaignPreparation as Story;
        use super::unity_fleet_progress::HistoricalOutcome::{Defeat, Victory};

        let Some(opening) = opening else { return Ok(()); };
        let Some(outcomes) = &opening.resume_outcomes else { return Ok(()); };
        let mode = self.unity_career_mode(side)
            .ok_or_else(|| invalid("Unity resume requires a supported original career"))?;
        const ORIGINAL_STORY: [Option<Story>; 12] = [
            None, Some(Story::PlutoReinforcements), Some(Story::PlutoPushback),
            Some(Story::PlutoBluerPastures), Some(Story::NeptuneSeizeMeans),
            Some(Story::NeptuneProduction), Some(Story::NeptunePressingForward),
            Some(Story::TitaniaMinesweeper), Some(Story::TitaniaBeenoculars),
            Some(Story::UranusOffensive), Some(Story::UranusDefensive), Some(Story::UranusNewThreat),
        ];
        let challenge = mode == UnityCareerMode::Challenge;
        let count = if challenge { 10 } else { ORIGINAL_STORY.len() };
        if self.battles.len() != count || opening.next_level > count ||
            outcomes.keys().any(|&level| level >= opening.next_level)
        {
            return Err(invalid("Unity resume needs the complete matching original mission sequence"));
        }
        let mut index_by_id = HashMap::new();
        let mut missions = Vec::new();
        for (index, battle) in self.battles.iter().enumerate() {
            let mission = battle.mission.as_ref().ok_or_else(|| invalid("Unity resume mission is missing"))?;
            let id = if challenge { format!("challenge-{index:02}") }
                else { format!("mission-{:03}", index + 1) };
            let expected_story = if challenge { None } else { ORIGINAL_STORY[index] };
            if mission.id != id || mission.preparation != expected_story {
                return Err(invalid(format!("Unity level {index} does not match native mission {id}")));
            }
            index_by_id.insert(mission.id.as_str(), index);
            missions.push(mission);
        }

        let mut used_outcomes = HashSet::new();
        let mut skipped = Vec::new();
        let mut level = 0;
        while level <= opening.next_level && level < count {
            let mission = missions[level];
            let history_dependencies = mission.on_defeat.iter().chain(mission.on_victory.iter())
                .map(|route| route.mission.as_str())
                .chain(mission.unlock_if_any.iter().filter_map(|gate|
                    (gate.result != RequiredOutcome::Finished).then_some(gate.mission.as_str())))
                .chain(mission.intermission.iter().filter_map(|intermission| match intermission {
                    CampaignIntermission::TitaniaToUranus { prior_titania_mission } =>
                        prior_titania_mission.as_deref(),
                    _ => None,
                }));
            for previous in history_dependencies {
                if progress.missions.get(previous).is_some_and(|state| state.imported_outcome_unknown) {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput,
                        MissingUnityOutcome { level: index_by_id[previous], branching: false }));
                }
            }
            if !mission.unlocked(progress) {
                return Err(invalid(format!("saved Unity route cannot unlock {}", mission.id)));
            }
            if level == opening.next_level { break; }

            let supplied = outcomes.get(&level).copied();
            if supplied.is_some() { used_outcomes.insert(level); }
            let branches = !challenge && matches!(level, 4 | 9);
            let advanced_on_victory = challenge ||
                if branches { level + 1 == opening.next_level }
                else { !mission.advances_on_finished() };
            let outcome = if advanced_on_victory {
                if supplied == Some(Defeat) {
                    return Err(invalid(format!(
                        "a defeat at Unity level {level} cannot reach the saved level",
                    )));
                }
                Some(Victory)
            } else if branches && supplied.is_none() {
                return Err(io::Error::new(io::ErrorKind::InvalidInput,
                    MissingUnityOutcome { level, branching: true }));
            } else { supplied };

            let victory = outcome == Some(Victory);
            progress.missions.insert(&mission.id, MissionProgress {
                completed: mission.completes_with(victory),
                attempted: true,
                latest_victory: victory,
                ever_defeated: outcome == Some(Defeat),
                imported_ending: true,
                imported_outcome_unknown: outcome.is_none(),
                ever_victorious: victory,
                // The opening fleet already includes historical rewards.
                // A known defeat leaves victory-only rewards available.
                grants_claimed: outcome != Some(Defeat) || mission.grants_on_finished(),
                ..MissionProgress::default()
            });
            if branches && outcome == Some(Defeat) {
                skipped.push(level + 1);
                level += 2;
            } else {
                level += 1;
            }
        }
        if level != opening.next_level || used_outcomes.len() != outcomes.len() ||
            skipped.iter().any(|&index| missions[index].unlocked(progress))
        {
            return Err(invalid("saved Unity route contradicts the mission catalog or supplied outcomes"));
        }
        Ok(())
    }

    pub(super) fn ensure_empty_unity_fleet_destination(&self, output: &Path) -> io::Result<()> {
        for prefix in [
            "battle-", "build-", "squad-", "tactics-", "transfer-", "squad-edit-",
            "squad-name-", "fleet-name-", "squad-retire-", "squad-reserve-retire-", "career-edit-",
        ] {
            if !numbered_directories(output, prefix)?.is_empty() {
                return Err(invalid("Unity fleet history must be imported before the first native battle or career edit"));
            }
        }
        Ok(())
    }

    pub fn load_progress<'a>(&'a self, output: &Path) -> io::Result<CampaignProgress<'a>> {
        let mut progress = CampaignProgress {
            bank_history_complete: true,
            score_history_complete: true,
            player_match_history_complete: true,
            loss_type_history_complete: true,
            player_match_totals: NativePlayerMatchCounts {
                player_minerals_mined: Some(0),
                ..NativePlayerMatchCounts::default()
            },
            ..CampaignProgress::default()
        };
        let Some(campaign) = &self.campaign_id else { return Ok(progress) };
        if let Some(baseline) = super::unity_fleet_progress::FleetBaseline::read(output)? {
            baseline.validate(campaign)?;
            if baseline.opening.is_some() && self.unity_career_mode(baseline.side).is_none() {
                return Err(invalid("Unity opening balance is attached to an unrelated campaign"));
            }
            self.seed_unity_resume(&mut progress, baseline.side, baseline.opening.as_ref())?;
            if self.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .any(|mission| mission.player_side != baseline.side ||
                    (!progress.grants_claimed(&mission.id) &&
                        mission.victory_squads.iter().any(|grant|
                            baseline.squads.iter().any(|squad| squad.id == grant.saved_squad_id))))
            {
                return Err(invalid("imported Unity fleet history conflicts with the authored campaign"));
            }
            progress.seed_unity_fleet(&baseline)?;
        }
        if matches!(campaign.as_str(), "original-human-challenge" | "original-bee-challenge") ||
            self.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .any(|mission| mission.preparation.is_some())
        {
            let imported = super::UnityLibraryProgress::for_career(output, campaign)?;
            progress.imported_codex = imported.codex_known;
            let visible_index = self.battles.iter()
                .filter_map(|entry| entry.mission.as_ref())
                .map(|mission| mission.player_side)
                .find(|side| matches!(*side, 1 | 2))
                .map(|side| (side - 1) as usize);
            progress.imported_visible_ships = visible_index
                .and_then(|index| imported.freeplay_visible_ships[index].clone())
                .unwrap_or_default();
            // Unity's Challenge squad editor uses faction-visible ships;
            // only Campaign uses the separate UnlockedCampaignShips set.
            progress.imported_unlocked_ships = if matches!(campaign.as_str(),
                "original-human-challenge" | "original-bee-challenge")
            {
                let index = if campaign == "original-human-challenge" { 1 } else { 0 };
                imported.freeplay_visible_ships[index].clone().unwrap_or_default()
            } else {
                imported.campaign_unlocked_ships.unwrap_or_default()
            };
            progress.imported_scientists_met = imported.has_met_scientists == Some(true);
        }
        let record = |directory: &Path, progress: &mut CampaignProgress<'a>| -> io::Result<()> {
            #[derive(Deserialize)]
            struct Summary {
                #[serde(default)]
                kind: Option<String>,
                #[serde(default)]
                failed_window: Option<Value>,
                #[serde(default)]
                cleanup_errors: Option<Vec<Value>>,
                #[serde(default)]
                user_closed: Option<bool>,
                campaign_outcome: Option<CampaignOutcome>,
                #[serde(default)]
                campaign_fleet: Option<Vec<CampaignFleetShipOutcome>>,
                #[serde(default)]
                campaign_squads: Option<Vec<super::CampaignSquadOutcome>>,
                #[serde(default)]
                campaign_casualty_slots: HashMap<i64, CampaignCasualtySlot>,
                #[serde(default)]
                campaign_banked_minerals: Option<u64>,
                /// Older campaign receipts had no event-based score.
                #[serde(default)]
                campaign_score_delta: Option<i64>,
                #[serde(default)]
                player_score: Option<i64>,
                #[serde(default)]
                player_match_counts: Option<NativePlayerMatchCounts>,
            }

            let bytes = match fs::read(directory.join("rollout-summary.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            // Older interrupted runs may have a partial summary. Only a
            // complete, readable campaign outcome can grant progress.
            let Ok(Summary {
                kind, failed_window, cleanup_errors, user_closed,
                campaign_outcome: Some(outcome), campaign_fleet,
                campaign_squads, mut campaign_casualty_slots, campaign_banked_minerals,
                campaign_score_delta, player_score, player_match_counts,
            }) = serde_json::from_slice(&bytes) else { return Ok(()) };
            if outcome.campaign_id != *campaign { return Ok(()); }
            // Source progress can only come from the immutable successful
            // run_final transaction, not a failed/aborted multiplayer battle
            // or a partial summary that happens to contain a winner. Keep
            // older incomplete summaries inert, but never let a conflicting
            // terminal record mint fleet rewards or banked career income.
            if kind.as_deref() != Some("run_final") ||
                failed_window.is_some() ||
                cleanup_errors.as_ref().is_some_and(|errors| !errors.is_empty()) ||
                user_closed == Some(true)
            {
                return Err(invalid("campaign result is not a successful committed native battle"));
            }
            if let Some(mission) = self.battles.iter().filter_map(|entry| entry.mission.as_ref())
                .find(|mission| mission.id == outcome.mission_id && mission.player_side == outcome.player_side)
            {
                if mission.evacuation_rewards != outcome.evacuated_personnel.is_some() ||
                    outcome.evacuated_personnel.is_some_and(|count| count > 60) {
                    return Err(invalid("campaign evacuation needs an authentic bounded personnel count"));
                }
                // Missing fleet rows are possible in older receipts. A
                // present ledger must identify each physical FleetShip once.
                let fleet = campaign_fleet.as_deref().filter(|ships| {
                    let mut seen = HashSet::with_capacity(ships.len());
                    ships.iter().all(|ship| ship.fleet_ship_id > 0 &&
                        ship.side > 0 && ship.minerals_mined_this_level >= 0 &&
                        seen.insert(ship.fleet_ship_id))
                });
                if let Some(amount) = campaign_banked_minerals {
                    let may_bank = outcome.banks_minerals(
                        mission.bank_player_minerals, mission.bank_on_finished,
                    );
                    if (!may_bank && amount != 0) || (may_bank && fleet.is_none() && campaign_fleet.is_some())
                    {
                        return Err(invalid("campaign mineral receipt is inconsistent with the mission or fleet ledger"));
                    }
                    if let Some(ships) = fleet.filter(|ships| may_bank && ships.iter()
                        .all(|ship| ship.side != mission.player_side || ship.is_dead.is_some()))
                    {
                        if amount != surviving_fleet_minerals(ships, mission.player_side)? {
                            return Err(invalid("campaign banked minerals differ from surviving FleetShip cargo"));
                        }
                    }
                }
                progress.match_results.played = progress.match_results.played
                    .checked_add(1)
                    .ok_or_else(|| invalid("career match count overflow"))?;
                let wins = match outcome.winner_side {
                    1 => Some(&mut progress.match_results.side_one_wins),
                    2 => Some(&mut progress.match_results.side_two_wins),
                    _ => None, // A settled draw is a real played battle.
                };
                if let Some(total) = wins {
                    *total = total.checked_add(1)
                        .ok_or_else(|| invalid("career faction win count overflow"))?;
                }
                let mut state = progress.missions.get(mission.id.as_str())
                    .cloned().unwrap_or_default();
                state.attempted = true;
                state.imported_ending = false;
                state.imported_outcome_unknown = false;
                state.latest_victory = outcome.mission_victory();
                state.ever_victorious |= state.latest_victory;
                state.ever_defeated |= !state.latest_victory;
                state.latest_score_delta = campaign_score_delta;
                state.latest_battle_score = player_score;
                state.latest_player_match_counts = player_match_counts;
                state.latest_awards = outcome.ending_awards(if mission.bank_player_minerals {
                    campaign_banked_minerals
                } else { Some(0) })?;
                state.completed |= mission.completes_with(state.latest_victory);
                if let Some(delta) = campaign_score_delta {
                    progress.campaign_score = progress.campaign_score
                        .checked_add(delta)
                        .ok_or_else(|| invalid("campaign score accumulation overflow"))?;
                } else {
                    // Do not misrepresent an older unscored career as
                    // exactly zero. All other progression remains valid.
                    progress.score_history_complete = false;
                }
                if let Some(counts) = player_match_counts {
                    let totals = &mut progress.player_match_totals;
                    totals.ships_lost = totals.ships_lost.checked_add(counts.ships_lost)
                        .ok_or_else(|| invalid("campaign lost-ship counter overflow"))?;
                    let mut typed_losses = 0_u64;
                    for (total, &count) in totals.ships_lost_by_type.iter_mut()
                        .zip(counts.ships_lost_by_type.iter())
                    {
                        *total = total.checked_add(count)
                            .ok_or_else(|| invalid("campaign ship-type loss counter overflow"))?;
                        typed_losses = typed_losses.checked_add(count)
                            .ok_or_else(|| invalid("campaign ship-type loss sum overflow"))?;
                    }
                    if typed_losses != counts.ships_lost {
                        progress.loss_type_history_complete = false;
                    }
                    totals.ships_returned = totals.ships_returned.checked_add(counts.ships_returned)
                        .ok_or_else(|| invalid("campaign safe-return counter overflow"))?;
                    totals.ships_destroyed_by_player =
                        totals.ships_destroyed_by_player.checked_add(counts.ships_destroyed_by_player)
                        .ok_or_else(|| invalid("campaign player-kill counter overflow"))?;
                    totals.player_minerals_mined = match (
                        totals.player_minerals_mined, counts.player_minerals_mined,
                    ) {
                        (Some(total), Some(amount)) => Some(total.checked_add(amount)
                            .ok_or_else(|| invalid("campaign player mined-TSV counter overflow"))?),
                        _ => None, // A missing historical mining field is not zero.
                    };
                } else {
                    progress.player_match_history_complete = false;
                    progress.loss_type_history_complete = false;
                    progress.player_match_totals.player_minerals_mined = None;
                }
                // Awarded hulls and SavedSquads are one atomic campaign
                // outcome. They are reconstructed together from this
                // immutable winning battle, not from player-edit receipts.
                if !outcome.awarded_ships.is_empty() || !outcome.awarded_squads.is_empty() ||
                    outcome.carrier_reward_suppressed {
                    if (!state.latest_victory && !mission.grants_on_finished()) ||
                        state.grants_claimed {
                        return Err(invalid("campaign victory ships were granted on an ineligible or repeated result"));
                    }
                    let carrier_suppression_authorized =
                        mission.preparation == Some(
                            bees_host::presentation::NativeCampaignPreparation::NeptunePressingForward,
                        ) || (mission.preparation == Some(
                            bees_host::presentation::NativeCampaignPreparation::TitaniaBeenoculars,
                        ) && progress.has_ship_class(mission.player_side, 5));
                    if outcome.carrier_reward_suppressed &&
                        (!state.latest_victory || !carrier_suppression_authorized ||
                            !mission.victory_grants.iter().any(|grant| grant.ship_type == 5))
                    {
                        return Err(invalid("Carrier reward suppression requires an authorized winning source ending with an authored Carrier grant"));
                    }
                    let suppressed_carrier_squads = if outcome.carrier_reward_suppressed {
                        mission.victory_grants.iter().filter(|grant| grant.ship_type == 5)
                            .map(|grant| grant.saved_squad_id).collect::<HashSet<_>>()
                    } else { HashSet::new() };
                    let expected_squads = mission.victory_squads.iter().filter(|squad|
                        !suppressed_carrier_squads.contains(&squad.saved_squad_id) ||
                            mission.victory_grants.iter().any(|grant|
                                grant.saved_squad_id == squad.saved_squad_id && grant.ship_type != 5
                            )
                    ).collect::<Vec<_>>();
                    if outcome.awarded_squads.len() != expected_squads.len() {
                        return Err(invalid("campaign winning SavedSquad reward count differs from authored mission"));
                    }
                    for (received, expected) in outcome.awarded_squads.iter()
                        .zip(expected_squads)
                    {
                        if received.saved_squad_id != expected.saved_squad_id ||
                            received.template_saved_squad_id != expected.template_saved_squad_id ||
                            received.side != mission.player_side ||
                            progress.created_squads.iter().any(|squad|
                                squad.saved_squad_id == received.saved_squad_id) ||
                            progress.squads.contains_key(&received.saved_squad_id)
                        {
                            return Err(invalid("invalid, repeated or stale campaign SavedSquad reward"));
                        }
                    }
                    let mut selected = HashMap::<u8, u32>::new();
                    let expected: Vec<_> = mission.victory_grants.iter()
                        .filter(|grant| !(outcome.carrier_reward_suppressed && grant.ship_type == 5))
                        .flat_map(|grant| std::iter::repeat((
                            grant.ship_type, grant.saved_squad_id,
                        )).take(grant.count as usize))
                        .filter(|(kind, _)| {
                            if let Some(evacuated) = outcome.evacuated_personnel {
                                let count = selected.entry(*kind).or_default();
                                if *count >= evacuation_reward_count(mission, *kind, evacuated) {
                                    return false;
                                }
                                *count += 1;
                            }
                            true
                        }).collect();
                    if expected.len() != outcome.awarded_ships.len() {
                        return Err(invalid("campaign victory ship count differs from authored reward"));
                    }
                    let mut unique = HashSet::new();
                    for (ship, (ship_type, saved_squad_id)) in
                        outcome.awarded_ships.iter().zip(expected)
                    {
                        let shop = self.buildable_ships.iter().find(|item|
                            item.player_side == mission.player_side &&
                            item.ship_type == ship_type
                        ).ok_or_else(|| invalid("campaign grant has no authored ship class"))?;
                        if ship.fleet_ship_id <= 0 || !unique.insert(ship.fleet_ship_id) ||
                            progress.fleet.contains_key(&ship.fleet_ship_id) ||
                            shop.price_tsv != ship.price_tsv ||
                            ship.ship_type != ship_type ||
                            ship.saved_squad_id != saved_squad_id
                        {
                            return Err(invalid("invalid, duplicated or stale campaign FleetShip reward"));
                        }
                    }
                    for squad in &outcome.awarded_squads {
                        progress.awarded_saved_squad_ids.insert(squad.saved_squad_id);
                        progress.created_squads.push(*squad);
                    }
                    for ship in &outcome.awarded_ships {
                        progress.fleet.insert(ship.fleet_ship_id, FleetProgress {
                            side: mission.player_side, loss_history_complete: true,
                            combat_history_complete: true, special_history_complete: true,
                            combat: NativeFleetCombatStats {
                                source_kills: Some(0),
                                ..NativeFleetCombatStats::default()
                            },
                            ..FleetProgress::default()
                        });
                        progress.append_purchase(mission.player_side, *ship)?;
                        progress.awarded_fleet_ids.insert(ship.fleet_ship_id);
                    }
                    state.grants_claimed = true;
                }
                // Original Neptune I defeat recycles only surviving enemy
                // miners' physical FleetShip cargo into unassigned Bee hulls.
                // Recompute the exact source conversion from the committed
                // combat receipt; a crafted outcome cannot mint free ships.
                if let Some(prices) = mission.defeat_salvage_prices {
                    let ledger = fleet.ok_or_else(||
                        invalid("Neptune defeat salvage requires valid FleetShip receipts"))?;
                    let mut remaining = if outcome.winner_side != mission.player_side {
                        surviving_fleet_minerals(ledger, 3 - mission.player_side)?
                    } else { 0 };
                    let mut received = outcome.defeat_salvage_ships.iter();
                    let deployed_ids = ledger.iter().map(|ship| ship.fleet_ship_id)
                        .collect::<HashSet<_>>();
                    let mut previous_id = progress.highest_fleet_id();
                    for (kind, price) in [(3_u8, prices[0]), (16, prices[1]), (15, prices[2])] {
                        let count = remaining / price;
                        remaining %= price;
                        if count > 32768 {
                            return Err(invalid("Neptune salvage fleet reward exceeds safe capacity"));
                        }
                        for _ in 0..count {
                            let ship = received.next().ok_or_else(||
                                invalid("Neptune salvage omitted a mined FleetShip"))?;
                            if ship.ship_type != kind || ship.price_tsv != price ||
                                ship.saved_squad_id != 0 || ship.fleet_ship_id <= previous_id ||
                                deployed_ids.contains(&ship.fleet_ship_id) ||
                                progress.fleet.contains_key(&ship.fleet_ship_id) ||
                                progress.authored_roster.contains_key(&ship.fleet_ship_id)
                            {
                                return Err(invalid("Neptune salvage FleetShip identity or value is invalid"));
                            }
                            previous_id = ship.fleet_ship_id;
                        }
                    }
                    if received.next().is_some() {
                        return Err(invalid("Neptune salvage exceeds observed mined FleetShip credit"));
                    }
                    for ship in &outcome.defeat_salvage_ships {
                        progress.fleet.insert(ship.fleet_ship_id, FleetProgress {
                            side: 3 - mission.player_side,
                            ship_type: Some(ship.ship_type),
                            loss_history_complete: true,
                            combat_history_complete: true,
                            special_history_complete: true,
                            combat: NativeFleetCombatStats {
                                source_kills: Some(0),
                                ..NativeFleetCombatStats::default()
                            },
                            ..FleetProgress::default()
                        });
                        progress.append_purchase(3 - mission.player_side, *ship)?;
                    }
                } else if !outcome.defeat_salvage_ships.is_empty() {
                    return Err(invalid("campaign has unauthorized defeat salvage FleetShips"));
                }
                if mission.bank_player_minerals {
                    if let Some(minerals) = campaign_banked_minerals {
                        progress.banked_minerals = progress.banked_minerals
                            .checked_add(minerals)
                            .ok_or_else(|| invalid("campaign banked mineral overflow"))?;
                    } else {
                        progress.bank_history_complete = false;
                    }
                }
                let mut squads_with_losses = HashSet::new();
                if let Some(squads) = campaign_squads.filter(|squads| {
                    let mut seen = HashSet::new();
                    squads.iter().all(|squad| {
                        squad.saved_squad_id > 0 && squad.side > 0 &&
                        squad.ships_deployed > 0 && squad.ships_lost <= squad.ships_deployed &&
                        seen.insert(squad.saved_squad_id)
                    })
                }) {
                    for squad in squads {
                        if squad.side == mission.player_side && squad.ships_lost > 0 {
                            squads_with_losses.insert(squad.saved_squad_id);
                        }
                        let career = progress.squads.entry(squad.saved_squad_id).or_insert_with(||
                            SquadProgress { side: squad.side, ..SquadProgress::default() }
                        );
                        if career.side != squad.side {
                            return Err(invalid(format!(
                                "SavedSquad {} changed sides between campaigns", squad.saved_squad_id,
                            )));
                        }
                        let sum = |left: u64, right: u64| left.checked_add(right)
                            .ok_or_else(|| invalid("campaign squad career count overflow"));
                        career.battles_fought = sum(career.battles_fought, 1)?;
                        career.battles_won = sum(career.battles_won,
                            u64::from(outcome.winner_side == squad.side))?;
                        career.ships_lost = sum(career.ships_lost, squad.ships_lost)?;
                        career.damage_done = sum(career.damage_done, squad.damage_done)?;
                        career.damage_received = sum(career.damage_received, squad.damage_received)?;
                        career.kills = sum(career.kills, squad.kills)?;
                    }
                } else {
                    progress.battles_without_squad_data += 1;
                }
                if let Some(ships) = fleet {
                    for ship in ships {
                        let fleet = progress.fleet.entry(ship.fleet_ship_id).or_insert_with(|| {
                            FleetProgress { side: ship.side,
                                loss_history_complete: true,
                                combat_history_complete: true,
                                special_history_complete: true,
                                combat: NativeFleetCombatStats {
                                source_kills: Some(0),
                                ..NativeFleetCombatStats::default()
                            },
                            ..FleetProgress::default() }
                        });
                        if let Some(kind) = ship.ship_type {
                            if fleet.ship_type.is_some_and(|recorded| recorded != kind) {
                                return Err(invalid(format!(
                                    "FleetShip {} changed its physical class between campaign battles",
                                    ship.fleet_ship_id,
                                )));
                            }
                            fleet.ship_type = Some(kind);
                        }
                        if let Some(stats) = ship.combat {
                            let add = |left: u64, right: u64| left.checked_add(right)
                                .ok_or_else(|| invalid("campaign combat counter overflow"));
                            fleet.combat.observed_turret_shots =
                                add(fleet.combat.observed_turret_shots, stats.observed_turret_shots)?;
                            fleet.combat.enemy_tsv_damage_done =
                                add(fleet.combat.enemy_tsv_damage_done, stats.enemy_tsv_damage_done)?;
                            fleet.combat.tsv_damage_received =
                                add(fleet.combat.tsv_damage_received, stats.tsv_damage_received)?;
                            fleet.combat.attributed_enemy_kills =
                                add(fleet.combat.attributed_enemy_kills, stats.attributed_enemy_kills)?;
                            // Unity FleetShip.Kills counts every attributed
                            // kill, even friendly-fire victims. Older match
                            // receipts only recorded enemy kills; once any
                            // sample is missing, the exact career total is
                            // permanently unknown rather than an estimate.
                            fleet.combat.source_kills = match (
                                fleet.combat.source_kills, stats.source_kills,
                            ) {
                                (Some(total), Some(delta)) => Some(add(total, delta)?),
                                _ => None,
                            };
                            fleet.combat.striker_bombs_dropped =
                                add(fleet.combat.striker_bombs_dropped, stats.striker_bombs_dropped)?;
                            fleet.combat.fire_barge_explosions =
                                add(fleet.combat.fire_barge_explosions, stats.fire_barge_explosions)?;
                            fleet.combat.yellow_jacket_detonations =
                                add(fleet.combat.yellow_jacket_detonations, stats.yellow_jacket_detonations)?;
                            fleet.combat.barge_charges_started =
                                add(fleet.combat.barge_charges_started, stats.barge_charges_started)?;
                            fleet.combat.scout_beacons_deployed =
                                add(fleet.combat.scout_beacons_deployed, stats.scout_beacons_deployed)?;
                            fleet.combat.queen_minions_spawned =
                                add(fleet.combat.queen_minions_spawned, stats.queen_minions_spawned)?;
                            if !stats.special_actions_recorded {
                                fleet.special_history_complete = false;
                            }
                        } else {
                            fleet.combat_history_complete = false;
                            fleet.special_history_complete = false;
                            fleet.combat.source_kills = None;
                        }
                        if let Some(slot) = campaign_casualty_slots.remove(&ship.fleet_ship_id) {
                            if !mission.persist_fleet_losses || ship.side != mission.player_side ||
                                ship.is_dead != Some(true) || ship.ship_type.is_none() ||
                                !squads_with_losses.contains(&slot.saved_squad_id) ||
                                !slot.offset.iter().all(|coord| coord.is_finite())
                            {
                                return Err(invalid("campaign casualty slot lacks a matching recorded loss"));
                            }
                            fleet.casualty_slot.get_or_insert(slot);
                        }
                        if let Some(dead) = ship.is_dead {
                            fleet.is_dead |= dead;
                        } else {
                            fleet.loss_history_complete = false;
                        }
                        if fleet.side != ship.side {
                            return Err(invalid(format!(
                                "FleetShip {} changed sides between completed campaign battles",
                                ship.fleet_ship_id,
                            )));
                        }
                        fleet.battles_fought = fleet.battles_fought.checked_add(1)
                            .ok_or_else(|| invalid("campaign fleet battle count overflow"))?;
                        if outcome.winner_side == ship.side {
                            fleet.battles_won = fleet.battles_won.checked_add(1)
                                .ok_or_else(|| invalid("campaign fleet victory count overflow"))?;
                        }
                        fleet.minerals_mined = fleet.minerals_mined
                            .checked_add(ship.minerals_mined_this_level as u64)
                            .ok_or_else(|| invalid("campaign fleet mineral count overflow"))?;
                    }
                } else {
                    // Pre-fleet-receipt runs still unlock missions, but do
                    // not invent fleet statistics for unavailable history.
                    progress.battles_without_fleet_data += 1;
                }
                if !campaign_casualty_slots.is_empty() {
                    return Err(invalid("campaign casualty slot names an unrecorded FleetShip"));
                }
                // Neptune's source ending can permanently sacrifice all
                // Factories even when some were in reserve and never
                // appeared in the physical World. Read the exact retired
                // FleetShip IDs from this battle's committed terminal
                // outcome, not its current combat casualties or mutable
                // player menu. Retired ships cannot be redeployed.
                if !outcome.retired_fleet_ids.is_empty() {
                    if state.latest_victory ||
                        mission.retire_on_defeat_types.is_empty() ||
                        !mission.persist_fleet_losses ||
                        outcome.retired_fleet_ids.len() > 32768
                    {
                        return Err(invalid(
                            "unauthorized native campaign defeat FleetShip retirement",
                        ));
                    }
                    let mut seen = HashSet::new();
                    for &id in &outcome.retired_fleet_ids {
                        if id <= 0 || !seen.insert(id) {
                            return Err(invalid(
                                "invalid duplicate permanent campaign FleetShip loss",
                            ));
                        }
                        let fleet = progress.fleet.entry(id).or_insert_with(||
                            FleetProgress {
                                side: mission.player_side,
                                loss_history_complete: true,
                                combat_history_complete: true,
                                special_history_complete: true,
                                combat: NativeFleetCombatStats {
                                source_kills: Some(0),
                                ..NativeFleetCombatStats::default()
                            },
                            ..FleetProgress::default()
                            }
                        );
                        if fleet.side != mission.player_side {
                            return Err(invalid(
                                "campaign defeat attempted to retire another faction's FleetShip",
                            ));
                        }
                        fleet.is_dead = true;
                        fleet.loss_history_complete = true;
                    }
                }
                progress.missions.insert(&mission.id, state);
            }
            Ok(())
        };
        for battle in numbered_directories(output, "battle-")? {
            let run = battle.join("run");
            record(&run, &mut progress)?;
            // A fresh rematch can complete a mission or change its route.
            // Watching a recording has no campaign outcome in its summary.
            for rematch in numbered_directories(&run, "replay-")? {
                record(&rematch, &mut progress)?;
            }
        }
        let mut created_ids = progress.created_squads.iter()
            .map(|squad| squad.saved_squad_id).collect::<HashSet<_>>();
        for created_dir in numbered_directories(output, "squad-")? {
            let bytes = match fs::read(created_dir.join("squad.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let creation: CampaignSquadCreation = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid SavedSquad creation: {error}")))?;
            let squad = creation.squad;
            if creation.campaign_id != *campaign ||
                !matches!(squad.side, 1 | 2) || squad.saved_squad_id <= 0 ||
                squad.saved_squad_id == i64::MAX ||
                squad.template_saved_squad_id <= 0 ||
                squad.template_saved_squad_id == squad.saved_squad_id ||
                !created_ids.insert(squad.saved_squad_id) ||
                progress.squads.get(&squad.saved_squad_id)
                    .is_some_and(|record| record.side != squad.side)
            {
                return Err(invalid("campaign created an invalid or duplicated SavedSquad"));
            }
            progress.created_squads.push(squad);
        }
        for directory in numbered_directories(output, "tactics-")? {
            let bytes = match fs::read(directory.join("tactics.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let edit: CampaignTacticsEdit = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid SavedSquad tactics: {error}")))?;
            let entry = edit.tactics;
            if edit.campaign_id != *campaign ||
                !matches!(entry.side, 1 | 2) || entry.saved_squad_id <= 0 ||
                !(1..=40).contains(&entry.shooting_strategy_id) ||
                entry.formation.is_some_and(|formation| !formation.is_valid()) ||
            !entry.placements_valid() ||
                progress.tactics_for_squad(entry.side, entry.saved_squad_id).as_ref() == Some(&entry) ||
                progress.squads.get(&entry.saved_squad_id)
                    .is_some_and(|squad| squad.side != entry.side) ||
                progress.created_squads.iter().any(|squad|
                    squad.saved_squad_id == entry.saved_squad_id &&
                    squad.side != entry.side) ||
                progress.tactics.iter().any(|other|
                    other.saved_squad_id == entry.saved_squad_id &&
                    other.side != entry.side)
            {
                return Err(invalid("invalid, duplicate or unchanged saved squad tactics receipt"));
            }
            progress.tactics.retain(|other|
                other.saved_squad_id != entry.saved_squad_id);
            progress.tactics.push(entry);
            progress.tactics_edits = progress.tactics_edits.checked_add(1)
                .ok_or_else(|| invalid("SavedSquad tactics history overflow"))?;
        }
        let mut purchased_ids = HashSet::new();
        for build in numbered_directories(output, "build-")? {
            let bytes = match fs::read(build.join("purchase.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let purchase: CampaignPurchase = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid campaign purchase: {error}")))?;
            if purchase.campaign_id != *campaign ||
                progress.purchased_by_id.contains_key(&purchase.ship.fleet_ship_id) ||
                purchase.ship.fleet_ship_id <= 0 ||
                purchase.ship.saved_squad_id < 0 ||
                !purchased_ids.insert(purchase.ship.fleet_ship_id) ||
                !self.buildable_ships.iter().any(|shop|
                    shop.player_side == purchase.player_side &&
                    shop.ship_type == purchase.ship.ship_type &&
                    shop.price_tsv == purchase.ship.price_tsv &&
                    shop.purchasable)
            {
                return Err(invalid("campaign purchase has an unknown type, cost, or identity"));
            }
            progress.spent_minerals = progress.spent_minerals
                .checked_add(purchase.ship.price_tsv)
                .ok_or_else(|| invalid("campaign purchase total overflow"))?;
            let fleet = progress.fleet.entry(purchase.ship.fleet_ship_id)
                .or_insert_with(|| FleetProgress {
                    side: purchase.player_side,
                    loss_history_complete: true,
                    combat_history_complete: true,
                    special_history_complete: true,
                    combat: NativeFleetCombatStats {
                                source_kills: Some(0),
                                ..NativeFleetCombatStats::default()
                            },
                            ..FleetProgress::default()
                });
            if fleet.side != purchase.player_side ||
                fleet.ship_type.is_some_and(|kind| kind != purchase.ship.ship_type)
            {
                return Err(invalid("purchased FleetShip changed its authoritative side or class"));
            }
            progress.append_purchase(purchase.player_side, purchase.ship)?;
        }
        for transfer_dir in numbered_directories(output, "transfer-")? {
            let bytes = match fs::read(transfer_dir.join("transfer.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let transfer: CampaignTransfer = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid saved squad transfer: {error}")))?;
            let index = *progress.purchased_by_id.get(&transfer.fleet_ship_id)
                .ok_or_else(|| invalid("transfer references an unpurchased FleetShip"))?;
            let member = progress.purchases.get_mut(index)
                .ok_or_else(|| invalid("transfer purchase index is invalid"))?;
            if transfer.campaign_id != *campaign ||
                member.0 != transfer.player_side ||
                transfer.to_saved_squad_id < 0 ||
                transfer.from_saved_squad_id == transfer.to_saved_squad_id ||
                member.1.saved_squad_id != transfer.from_saved_squad_id ||
                progress.fleet.get(&transfer.fleet_ship_id)
                    .is_some_and(|ship| ship.side != transfer.player_side) ||
                // Empty source-authored SavedSquads have no career history
                // until their first battle. The command's physical scene
                // preflight validates the destination before publishing this
                // receipt; replay must not reject it merely for lacking a
                // prior squad outcome. Still reject known foreign ownership.
                (transfer.to_saved_squad_id != 0 &&
                    (progress.squads.get(&transfer.to_saved_squad_id)
                        .is_some_and(|squad| squad.side != transfer.player_side) ||
                     progress.created_squads.iter().any(|squad|
                        squad.saved_squad_id == transfer.to_saved_squad_id &&
                        squad.side != transfer.player_side) ||
                     progress.tactics.iter().any(|tactics|
                        tactics.saved_squad_id == transfer.to_saved_squad_id &&
                        tactics.side != transfer.player_side)))
            {
                return Err(invalid("invalid or stale saved-squad FleetShip transfer receipt"));
            }
            member.1.saved_squad_id = transfer.to_saved_squad_id;
            progress.transfer_count = progress.transfer_count.checked_add(1)
                .ok_or_else(|| invalid("saved squad transfer count overflow"))?;
        }
        for assignment_dir in numbered_directories(output, "squad-edit-")? {
            let bytes = match fs::read(assignment_dir.join("assignment.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let edit: CampaignAuthoredAssignment = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid authored fleet assignment: {error}")))?;
            if edit.campaign_id != *campaign || !matches!(edit.player_side, 1 | 2) ||
                edit.fleet_ship_id <= 0 ||
                edit.from_saved_squad_id < 0 || edit.to_saved_squad_id < 0 ||
                (edit.from_saved_squad_id == edit.to_saved_squad_id &&
                    (edit.from_saved_squad_id == 0 ||
                     progress.authored_roster.contains_key(&edit.fleet_ship_id))) ||
                progress.purchased_by_id.contains_key(&edit.fleet_ship_id) ||
                progress.fleet.get(&edit.fleet_ship_id)
                    .is_some_and(|ship| ship.side != edit.player_side)
            {
                return Err(invalid("invalid original FleetShip reassignment receipt"));
            }
            let owner = progress.authored_roster.entry(edit.fleet_ship_id)
                .or_insert(AuthoredRosterOwner {
                    side: edit.player_side,
                    initial_saved_squad_id: edit.from_saved_squad_id,
                    current_saved_squad_id: edit.from_saved_squad_id,
                    ship_type: edit.ship_type,
                });
            if owner.side != edit.player_side ||
                owner.current_saved_squad_id != edit.from_saved_squad_id ||
                edit.ship_type.is_some_and(|kind|
                    owner.ship_type.is_some_and(|recorded| recorded != kind) ||
                    progress.fleet.get(&edit.fleet_ship_id)
                        .and_then(|row| row.ship_type)
                        .is_some_and(|recorded| recorded != kind)) ||
                (edit.to_saved_squad_id != 0 &&
                    progress.squads.get(&edit.to_saved_squad_id)
                        .is_some_and(|squad| squad.side != edit.player_side))
            {
                return Err(invalid("stale original FleetShip squad assignment"));
            }
            owner.current_saved_squad_id = edit.to_saved_squad_id;
            if owner.ship_type.is_none() { owner.ship_type = edit.ship_type; }
            if edit.from_saved_squad_id != edit.to_saved_squad_id {
                progress.authored_transfer_count = progress.authored_transfer_count.checked_add(1)
                    .ok_or_else(|| invalid("authored squad edit counter overflow"))?;
            }
        }
        // Renames are presentation-only career history, kept separately
        // from tactics, physical source offsets, and past mission receipts.
        for directory in numbered_directories(output, "squad-name-")? {
            let bytes = match fs::read(directory.join("name.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let edit: CampaignSquadNameEdit = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid saved squad name: {error}")))?;
            if edit.campaign_id != *campaign ||
                !matches!(edit.side, 1 | 2) || edit.saved_squad_id <= 0 ||
                !valid_saved_squad_name(&edit.name) ||
                progress.squad_name(edit.saved_squad_id) == Some(edit.name.as_str()) ||
                progress.squads.get(&edit.saved_squad_id)
                    .is_some_and(|record| record.side != edit.side) ||
                progress.created_squads.iter().any(|record|
                    record.saved_squad_id == edit.saved_squad_id &&
                    record.side != edit.side)
            {
                return Err(invalid("invalid or stale saved squad name receipt"));
            }
            progress.squad_names.insert(edit.saved_squad_id, edit.name);
        }
        // Names remain readable even after the original FleetShip is lost.
        // The durable owner must have existed at some historical battle
        // or purchase; an unrecognized numeric identity is never accepted.
        for directory in numbered_directories(output, "fleet-name-")? {
            let bytes = match fs::read(directory.join("name.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let edit: CampaignFleetShipNameEdit = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid FleetShip name: {error}")))?;
            let recorded_side = progress.fleet.get(&edit.fleet_ship_id)
                .map(|entry| entry.side)
                .or_else(|| progress.purchases.iter().find_map(|(side, ship)|
                    (ship.fleet_ship_id == edit.fleet_ship_id).then_some(*side)))
                .or_else(|| progress.authored_roster.get(&edit.fleet_ship_id)
                    .map(|owner| owner.side));
            if edit.campaign_id != *campaign ||
                !matches!(edit.side, 1 | 2) || edit.fleet_ship_id <= 0 ||
                recorded_side != Some(edit.side) ||
                !valid_saved_squad_name(&edit.name) ||
                progress.fleet_ship_name(edit.fleet_ship_id) == Some(edit.name.as_str())
            {
                return Err(invalid("invalid or stale FleetShip name receipt"));
            }
            progress.fleet_names.insert(edit.fleet_ship_id, edit.name);
        }
        // Retirement is replayed after every fleet assignment. Because
        // retirement is allowed only for an empty created squad, later
        // valid transfers cannot depend on a removed identity. Keep an
        // immutable tombstone rather than making that ID reusable.
        for directory in numbered_directories(output, "squad-retire-")? {
            let bytes = match fs::read(directory.join("retirement.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let edit: CampaignSquadRetirement = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid SavedSquad retirement: {error}")))?;
            if edit.campaign_id != *campaign ||
                !progress.can_commit_saved_squad_retirement(edit.side, edit.saved_squad_id)
            {
                return Err(invalid("stale or nonempty retired SavedSquad receipt"));
            }
            progress.created_squads.retain(|squad|
                squad.saved_squad_id != edit.saved_squad_id);
            progress.tactics.retain(|row|
                row.saved_squad_id != edit.saved_squad_id);
            progress.retired_squad_ids.insert(edit.saved_squad_id);
        }
        // A generated squad's reserve moves and retirement are one atomic
        // ledger edit. Existing one-by-one transfer/retirement receipts above
        // remain readable; new edits never expose an intermediate fleet.
        for directory in numbered_directories(output, "squad-reserve-retire-")? {
            let bytes = match fs::read(directory.join("retirement.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let edit: CampaignSquadRetirementWithReserve =
                serde_json::from_slice(&bytes).map_err(|error|
                    invalid(format!("invalid atomic SavedSquad retirement: {error}")))?;
            if edit.campaign_id != *campaign || !edit.refills.is_empty() ||
                !progress.can_retire_saved_squad(edit.side, edit.saved_squad_id) ||
                edit.purchased_fleet_ids.len() > 32768 ||
                edit.authored_fleet_ids.len() > 32768 {
                return Err(invalid("invalid atomic SavedSquad retirement identity"));
            }
            let purchased = progress.purchase_indices_for_side(edit.side).filter_map(|index| {
                let ship = progress.purchases[index].1;
                (ship.saved_squad_id == edit.saved_squad_id)
                    .then_some(ship.fleet_ship_id)
            }).collect::<HashSet<_>>();
            let authored = progress.authored_roster.iter().filter_map(|(&id, owner)|
                (owner.side == edit.side &&
                    owner.current_saved_squad_id == edit.saved_squad_id).then_some(id))
                .collect::<HashSet<_>>();
            if purchased.len() != edit.purchased_fleet_ids.len() ||
                authored.len() != edit.authored_fleet_ids.len() ||
                edit.purchased_fleet_ids.iter().any(|id| !purchased.contains(id)) ||
                edit.authored_fleet_ids.iter().any(|id| !authored.contains(id)) {
                return Err(invalid("atomic SavedSquad retirement cannot claim foreign or stale FleetShips"));
            }
            for (_, ship) in progress.purchases.iter_mut() {
                if purchased.contains(&ship.fleet_ship_id) {
                    ship.saved_squad_id = 0;
                }
            }
            for (&id, owner) in progress.authored_roster.iter_mut() {
                if authored.contains(&id) {
                    owner.current_saved_squad_id = 0;
                }
            }
            progress.transfer_count = progress.transfer_count
                .checked_add(purchased.len() as u64)
                .ok_or_else(|| invalid("saved squad transfer count overflow"))?;
            progress.authored_transfer_count = progress.authored_transfer_count
                .checked_add(authored.len() as u64)
                .ok_or_else(|| invalid("authored squad edit counter overflow"))?;
            progress.created_squads.retain(|squad|
                squad.saved_squad_id != edit.saved_squad_id);
            progress.tactics.retain(|row|
                row.saved_squad_id != edit.saved_squad_id);
            progress.retired_squad_ids.insert(edit.saved_squad_id);
        }
        for directory in numbered_directories(output, "career-edit-")? {
            let bytes = match fs::read(directory.join("edit.json")) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let receipt: CampaignSequencedReceipt = serde_json::from_slice(&bytes)
                .map_err(|error| invalid(format!("invalid chronological campaign edit: {error}")))?;
            if receipt.campaign_id != *campaign {
                return Err(invalid("foreign sequenced campaign edit"));
            }
            self.apply_sequenced_edit(&mut progress, receipt.edit)?;
        }
        progress.unspent_minerals()?;
        progress.titania_carrier_unlocked = self.battles.iter()
            .filter_map(|battle| battle.mission.as_ref())
            .any(|mission| {
                mission.preparation == Some(
                    bees_host::presentation::NativeCampaignPreparation::TitaniaBeenoculars,
                ) && progress.missions.get(mission.id.as_str())
                    .is_some_and(|result| result.ever_victorious)
            });
        progress.uranus_finale_player_side = self.battles.iter()
            .filter_map(|battle| battle.mission.as_ref())
            .find_map(|mission| {
                (mission.preparation == Some(
                    bees_host::presentation::NativeCampaignPreparation::UranusNewThreat,
                ) && progress.missions.get(mission.id.as_str())
                    .is_some_and(|result| result.attempted))
                    .then_some(mission.player_side)
            });
        Ok(progress)
    }

    /// Deterministic career identity for resuming an existing physical
    /// World. Unlike the public status view, this excludes authored mission
    /// menus, prices and reward definitions, which can change independently
    /// of the durable player record. The original source is checked by its
    /// separate frozen configuration digest.
    pub fn career_identity(&self, progress: &CampaignProgress<'_>) -> Value {
        let mut identity = self.status(progress);
        let fields = identity.as_object_mut()
            .expect("native campaign status must be a JSON object");
        fields.remove("shop");
        fields.remove("fleet_classes");
        fields.remove("max_squad_ships");
        // Presentation projections are not new durable checkpoint identity.
        fields.remove("fleet_roster");
        fields.remove("codex_known_types");
        fields.remove("codex_progression_authored");
        // Imported outcome confidence is pinned with mission_results below.
        if let Some(rows) = fields.get_mut("missions").and_then(Value::as_array_mut) {
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.remove("imported_ending");
                row.remove("outcome_known");
            }
        }
        let mut mission_ids = progress.missions.keys().copied().collect::<Vec<_>>();
        mission_ids.sort_unstable();
        let missions = self.battles.iter().filter_map(|entry|
            entry.mission.as_ref()).collect::<Vec<_>>();
        let defeat_routes = missions.iter().any(|mission|
            mission.on_defeat.is_some() ||
            mission.unlock_if_any.iter().any(|condition|
                condition.result == RequiredOutcome::Defeat));
        let evacuation_history = missions.iter().any(|mission| mission.evacuation_rewards);
        let mission_results = mission_ids.into_iter().map(|id| {
            let result = &progress.missions[id];
            let mut row = json!({
                "id": id,
                "completed": result.completed,
                "latest_victory": result.latest_victory,
                "grants_claimed": result.grants_claimed,
            });
            // Existing campaigns retain their checkpoint identity. An
            // outcome-branching campaign must additionally pin whether a
            // non-victorious mission was ever played: false is not the same
            // as never attempted for a defeat-conditioned mission variant.
            if defeat_routes { row["attempted"] = json!(result.attempted); }
            if result.imported_outcome_unknown { row["outcome_known"] = json!(false); }
            if evacuation_history {
                row["evacuated_personnel"] = json!(result.latest_awards.evacuated_personnel);
            }
            row
        }).collect::<Vec<_>>();
        fields.insert("missions".to_owned(), json!(mission_results));
        identity
    }

    /// Read-only, complete campaign view for the game menu and external
    /// tooling. No sidecar save file is ever more authoritative than the
    /// original successful battle summaries.
    /// Only original source-authored Codex gates may reveal a class in a
    /// campaign. All visibility is derived from committed mission outcomes,
    /// including previously won stages later replayed on a losing route.
    /// None preserves old custom catalogs without an authored Codex.
    pub fn codex_known_types(&self, progress: &CampaignProgress<'_>) -> Option<Vec<u8>> {
        if self.codex_initial.is_empty() &&
            !self.battles.iter().filter_map(|battle| battle.mission.as_ref())
                .any(|mission| !mission.codex_reveals.is_empty()) {
            return None;
        }
        let mut types = self.codex_initial.clone();
        types.extend_from_slice(&progress.imported_codex);
        for mission in self.battles.iter().filter_map(|battle| battle.mission.as_ref()) {
            let Some(result) = progress.missions.get(mission.id.as_str()) else { continue };
            for reveal in &mission.codex_reveals {
                if reveal.on.grants_visibility(result) {
                    types.push(reveal.ship_type);
                }
            }
        }
        types.sort_unstable();
        types.dedup();
        Some(types)
    }

    /// Collect earned FreePlay ship classes across campaign catalogs.
    pub fn collect_freeplay_unlocks(
        &self, progress: &CampaignProgress<'_>, unlocked: &mut [Vec<u8>; 2],
    ) {
        for mission in self.battles.iter().filter_map(|battle| battle.mission.as_ref()) {
            let Some(result) = progress.missions.get(mission.id.as_str()) else { continue };
            for reveal in &mission.freeplay_reveals {
                if reveal.on.grants_visibility(result) {
                    let types = &mut unlocked[(reveal.side - 1) as usize];
                    if !types.contains(&reveal.ship_type) {
                        types.push(reveal.ship_type);
                    }
                }
            }
        }
    }

    pub fn status(&self, progress: &CampaignProgress<'_>) -> Value {
        let has_defeat_conditions = self.battles.iter().filter_map(|entry|
            entry.mission.as_ref()).any(|mission|
                mission.on_defeat.is_some() ||
                mission.unlock_if_any.iter().any(|condition|
                    condition.result == RequiredOutcome::Defeat));
        let missions = self.battles.iter().filter_map(|entry| {
            let mission = entry.mission.as_ref()?;
            let mut row = json!({
                "id": mission.id,
                "title": entry.title,
                "selected_config": entry.config_for(progress),
                "victory_route": mission.on_victory.as_ref().map(|route| json!({
                    "previous_mission": route.mission,
                    "config": route.config,
                    "active": progress.latest_victory(&route.mission),
                })),
                
                "requires": mission.requires,
                "waiting_for": mission.requires.iter().filter(|id|
                    !progress.completed(id)).collect::<Vec<_>>(),
                "advance_on": if mission.advances_on_finished() {
                    "finished"
                } else { "victory" },
                "unlocked": mission.unlocked(progress),
                "completed": progress.completed(&mission.id),
                "latest_victory": progress.latest_victory(&mission.id),
                "victory_grants_claimed": progress.grants_claimed(&mission.id),
                "latest_score_delta": progress.latest_mission_score_delta(&mission.id),
                "latest_player_match_counts": progress.missions.get(mission.id.as_str())
                    .and_then(|state| state.latest_player_match_counts),
                "latest_ships_received": progress.latest_mission_rewards(&mission.id)
                    .map(|(ships, _)| ships),
                "latest_minerals_received": progress.latest_mission_rewards(&mission.id)
                    .and_then(|(_, minerals)| minerals),
                "victory_squads": mission.victory_squads.iter().map(|grant| json!({
                    "saved_squad_id": grant.saved_squad_id,
                    "template_saved_squad_id": grant.template_saved_squad_id,
                })).collect::<Vec<_>>(),
                "victory_grants": mission.victory_grants.iter().map(|grant| json!({
                    "ship_type": grant.ship_type, "count": grant.count,
                    "saved_squad_id": grant.saved_squad_id,
                })).collect::<Vec<_>>(),
                "record_fleet_stats": mission.record_fleet_stats,
                "bank_player_minerals": mission.bank_player_minerals,
                "persist_fleet_losses": mission.persist_fleet_losses,
            });
            if let Some(state) = progress.missions.get(mission.id.as_str())
                .filter(|state| state.imported_ending)
            {
                row["imported_ending"] = json!(true);
                row["outcome_known"] = json!(!state.imported_outcome_unknown);
            }
            if mission.persist_enemy_fleet_losses {
                row["persist_enemy_fleet_losses"] = json!(true);
            }
            if !mission.retire_on_defeat_types.is_empty() {
                row["retire_on_defeat_types"] = json!(mission.retire_on_defeat_types);
            }
            if mission.grants_on_finished() {
                row["grant_on"] = json!("finished");
            }
            if mission.bank_on_finished {
                row["bank_on_finished"] = json!(true);
            }
            if mission.evacuation_rewards {
                row["evacuation_rewards"] = json!(true);
                row["evacuated_personnel"] = json!(progress.missions
                    .get(mission.id.as_str())
                    .and_then(|result| result.latest_awards.evacuated_personnel));
            }
            if has_defeat_conditions {
                row["attempted"] = json!(progress.missions.get(mission.id.as_str())
                    .is_some_and(|result| result.attempted));
                row["latest_defeat"] = json!(progress.latest_defeat(&mission.id));
            }
            if !mission.unlock_if_any.is_empty() {
                row["unlock_if_any"] = json!(mission.unlock_if_any.iter()
                    .map(|condition| json!({
                        "mission": condition.mission,
                        "result": match condition.result {
                            RequiredOutcome::Finished => "finished",
                            RequiredOutcome::Victory => "victory",
                            RequiredOutcome::Defeat => "defeat",
                        },
                        "satisfied": condition.satisfied(progress),
                    })).collect::<Vec<_>>());
            }
            if let Some(route) = &mission.on_defeat {
                row["defeat_route"] = json!({
                    "previous_mission": route.mission,
                    "config": route.config,
                    "active": progress.latest_defeat(&route.mission) &&
                        mission.on_victory.as_ref().is_none_or(|win|
                            !progress.latest_victory(&win.mission)),
                });
            }
            Some(row)
        }).collect::<Vec<_>>();
        let mut ids = progress.fleet.keys().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        let fleet = ids.into_iter().map(|id| {
            let record = &progress.fleet[&id];
            let mut row = json!({
                "fleet_ship_id": id,
                "side": record.side,
                "battles_fought": record.battles_fought,
                "battles_won": record.battles_won,
                "minerals_mined": record.minerals_mined,
                "is_dead": record.is_dead,
                "loss_history_complete": record.loss_history_complete,
                "observed_turret_shots": record.combat.observed_turret_shots,
                "enemy_tsv_damage_done": record.combat.enemy_tsv_damage_done,
                "tsv_damage_received": record.combat.tsv_damage_received,
                "attributed_enemy_kills": (!record.imported_kill_breakdown_missing)
                    .then_some(record.combat.attributed_enemy_kills),
                "source_kills": record.combat.source_kills,
                "friendly_fire_kills": record.combat.source_kills
                    .filter(|_| !record.imported_kill_breakdown_missing)
                    .map(|total| total.saturating_sub(record.combat.attributed_enemy_kills)),
                "combat_history_complete": record.combat_history_complete,
                "special_history_complete": record.special_history_complete,
                "striker_bombs_dropped": record.special_history_complete
                    .then_some(record.combat.striker_bombs_dropped),
                "fire_barge_explosions": record.special_history_complete
                    .then_some(record.combat.fire_barge_explosions),
                "yellow_jacket_detonations": record.special_history_complete
                    .then_some(record.combat.yellow_jacket_detonations),
                "barge_charges_started": record.special_history_complete
                    .then_some(record.combat.barge_charges_started),
                "scout_beacons_deployed": record.special_history_complete
                    .then_some(record.combat.scout_beacons_deployed),
                "queen_minions_spawned": record.special_history_complete
                    .then_some(record.combat.queen_minions_spawned),
            });
            // Older receipts have no observed class: absence means unknown,
            // not a guessed source archetype or a concrete class zero.
            if let Some(kind) = record.ship_type {
                row["ship_type"] = json!(kind);
            }
            row
        }).collect::<Vec<_>>();
        // Current player fleet projection, including reserve hulls which have
        // never entered a completed battle. The combat ledger above retains
        // its historical meaning and remains unchanged for existing clients.
        let mut roster_ids = progress.fleet.keys().copied()
            .chain(progress.purchases.iter().map(|(_, ship)| ship.fleet_ship_id))
            .chain(progress.authored_roster.keys().copied())
            .collect::<Vec<_>>();
        roster_ids.sort_unstable();
        roster_ids.dedup();
        let playable_sides = self.battles.iter()
            .filter_map(|entry| entry.mission.as_ref().map(|mission| mission.player_side))
            .collect::<HashSet<_>>();
        let fleet_roster = roster_ids.into_iter().filter_map(|id| {
            let history = progress.fleet.get(&id);
            let purchased = progress.purchased_ship(id);
            let authored = progress.authored_roster.get(&id);
            let side = history.map(|record| record.side)
                .or_else(|| purchased.map(|(side, _)| side))
                .or_else(|| authored.map(|owner| owner.side))?;
            if !playable_sides.contains(&side) { return None; }
            let squad = purchased.map(|(_, ship)| ship.saved_squad_id)
                .or_else(|| authored.map(|owner| owner.current_saved_squad_id));
            let acquisition = if purchased.is_some() {
                if progress.imported_fleet_ids.contains(&id) {
                    "unity_import"
                } else if progress.awarded_fleet_ids.contains(&id) {
                    "victory_grant"
                } else { "purchase" }
            } else if authored.is_some() {
                "authored"
            } else {
                "battle_history"
            };
            Some(json!({
                "fleet_ship_id": id,
                "side": side,
                "name": progress.fleet_ship_name(id),
                "acquisition": acquisition,
                "ship_type": purchased.map(|(_, ship)| ship.ship_type)
                    .or_else(|| history.and_then(|record| record.ship_type))
                    .or_else(|| authored.and_then(|owner| owner.ship_type)),
                // null means the original assignment is not in the durable
                // ledger; zero means an explicitly recorded reserve ship.
                "saved_squad_id": squad,
                "in_reserve": squad.map(|id| id == 0),
                "has_recorded_battle": history.is_some_and(|row| row.battles_fought > 0),
                "is_dead": history.is_some_and(|row| row.is_dead),
            }))
        }).collect::<Vec<_>>();
        let mut squad_ids = progress.squads.keys().copied().collect::<Vec<_>>();
        squad_ids.sort_unstable();
        let squads = squad_ids.into_iter().map(|id| {
            let row = &progress.squads[&id];
            json!({
                "saved_squad_id": id,
                "side": row.side,
                "battles_fought": row.battles_fought,
                "battles_won": row.battles_won,
                "ships_lost": row.ships_lost,
                "damage_done": row.damage_done,
                "damage_received": row.damage_received,
                "kills": row.kills,
            })
        }).collect::<Vec<_>>();
        let mut retired_saved_squad_ids = progress.retired_squad_ids.iter()
            .copied().collect::<Vec<_>>();
        retired_saved_squad_ids.sort_unstable();
        let mut named_ship_ids = progress.fleet_names.keys().copied().collect::<Vec<_>>();
        named_ship_ids.sort_unstable();
        let named_fleet_ships = named_ship_ids.into_iter().map(|id| json!({
            "fleet_ship_id": id,
            "name": progress.fleet_names[&id],
            "retired": progress.fleet.get(&id).is_some_and(|ship| ship.is_dead),
        })).collect::<Vec<_>>();
        let mut named_squad_ids = progress.squad_names.keys().copied().collect::<Vec<_>>();
        named_squad_ids.sort_unstable();
        let named_saved_squads = named_squad_ids.into_iter().map(|id| json!({
            "saved_squad_id": id,
            "name": progress.squad_names[&id],
            "retired": progress.retired_squad_ids.contains(&id),
        })).collect::<Vec<_>>();
        json!({
            "schema_version": 1,
            "kind": "native_campaign_status",
            "campaign_id": self.campaign_id,
            "missions": missions,
            "fleet": fleet,
            "fleet_roster": fleet_roster,
            "codex_known_types": self.codex_known_types(progress),
            "codex_progression_authored": self.codex_known_types(progress).is_some(),
            "squads": squads,
            "battles_without_fleet_data": progress.battles_without_fleet_data,
            "battles_without_squad_data": progress.battles_without_squad_data,
            "banked_minerals": progress.banked_minerals,
            "campaign_score": progress.campaign_score,
            "career_match_results": {
                "played": progress.match_results.played,
                "side_one_wins": progress.career_match_results().side_one_wins,
                "side_two_wins": progress.career_match_results().side_two_wins,
            },
            "campaign_score_history_complete": progress.score_history_complete,
            "player_match_totals": progress.player_match_totals,
            "player_match_history_complete": progress.player_match_history_complete,
            "ship_type_loss_history_complete": progress.loss_type_history_complete,
            "spent_minerals": progress.spent_minerals,
            "available_minerals": progress.unspent_minerals().expect("validated account balance"),
            "bank_history_complete": progress.bank_history_complete,
            "max_squad_ships": self.max_squad_ships,
            // Only paid stock belongs in the shop. The class registry
            // below exposes grant-only source templates without making
            // them accidentally purchasable in any client.
            "shop": self.buildable_ships.iter().filter(|shop|
                shop.purchasable).map(|shop| json!({
                "player_side": shop.player_side,
                "ship_type": shop.ship_type,
                "price_tsv": shop.price_tsv,
                "unlocked": progress.is_ship_unlocked(shop),
                "unlocked_after": shop.unlocked_after,
                "unlocked_if_any": shop.unlocked_if_any,
            })).collect::<Vec<_>>(),
            "fleet_classes": self.buildable_ships.iter().map(|class| json!({
                "player_side": class.player_side,
                "ship_type": class.ship_type,
                "source_max_tsv": class.price_tsv,
                "purchasable": class.purchasable,
            })).collect::<Vec<_>>(),
            "squad_transfers": progress.transfer_count,
            "created_squads": progress.created_squads.iter().map(|squad| json!({
                "saved_squad_id": squad.saved_squad_id,
                "template_saved_squad_id": squad.template_saved_squad_id,
                "side": squad.side,
                "has_recorded_battle": progress.squads.get(&squad.saved_squad_id)
                    .is_some_and(|row| row.battles_fought > 0),
                "acquisition": if progress.awarded_saved_squad_ids.contains(&squad.saved_squad_id) {
                    "victory_grant"
                } else { "player_created" },
            })).collect::<Vec<_>>(),
            "retired_saved_squad_ids": retired_saved_squad_ids,
            "named_fleet_ships": named_fleet_ships,
            "named_saved_squads": named_saved_squads,
            "saved_squad_tactics_edits": progress.tactics_edits,
            "saved_squad_tactics": progress.tactics.iter().map(|entry| json!({
                "side": entry.side,
                "saved_squad_id": entry.saved_squad_id,
                "shooting_strategy_id": entry.shooting_strategy_id,
                "shooting_strategy": bees_hivemind::protocol::SHOOTING_STRATEGIES[
                    usize::from(entry.shooting_strategy_id - 1)
                ],
                "should_chase": entry.should_chase,
                "cease_fire": entry.cease_fire,
                "match_speed": entry.match_speed,
                "color_setting": entry.color_setting,
                "formation": entry.formation,
            })).collect::<Vec<_>>(),
            "original_fleet_transfers": progress.authored_transfer_count,
            "original_roster_overrides": progress.authored_roster_for_all(),
            "purchased_ships": progress.purchases.iter().map(|(side, ship)| json!({
                "player_side": side,
                "in_reserve": ship.saved_squad_id == 0,
                "fleet_ship_id": ship.fleet_ship_id,
                "saved_squad_id": ship.saved_squad_id,
                "ship_type": ship.ship_type,
                "acquisition": if progress.imported_fleet_ids.contains(&ship.fleet_ship_id) {
                    "unity_import"
                } else if progress.awarded_fleet_ids.contains(&ship.fleet_ship_id) {
                    "victory_grant"
                } else { "purchase" },
                "cost_tsv": if progress.imported_fleet_ids.contains(&ship.fleet_ship_id) ||
                    progress.awarded_fleet_ids.contains(&ship.fleet_ship_id) { 0 } else { ship.price_tsv },
                "source_price_tsv": ship.price_tsv,
            })).collect::<Vec<_>>(),
        })
    }
}

/// One publication path for player edits. An incomplete write never
/// appears in a replay, and an existing numbered receipt is never changed.
fn commit_sequenced_edit(
    output: &Path, campaign_id: &str, edit: CampaignSequencedEdit,
) -> io::Result<()> {
    commit_campaign_edit(output, "career-edit-", "edit.json",
        &CampaignSequencedReceipt { campaign_id: campaign_id.to_owned(), edit })
}

fn commit_campaign_edit<T: Serialize>(
    root: &Path, prefix: &str, filename: &str, value: &T,
) -> io::Result<()> {
    fs::create_dir_all(root)?;
    // Replay orders receipts numerically. Append beyond every occupied slot,
    // including an interrupted write, so earlier gaps cannot reorder an edit.
    let mut number = 0_u64;
    for entry in fs::read_dir(root)? {
        if let Some(taken) = numbered_entry(&entry?.file_name(), prefix) {
            number = number.max(taken);
        }
    }
    let directory = loop {
        number = number.checked_add(1)
            .ok_or_else(|| invalid("campaign edit receipt sequence exhausted"))?;
        let directory = root.join(format!("{prefix}{number:04}"));
        match fs::create_dir(&directory) {
            Ok(()) => break directory,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let pending = directory.join(format!("{filename}.tmp"));
    let final_path = directory.join(filename);
    let file = match fs::OpenOptions::new().create_new(true).write(true).open(&pending) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_dir(&directory);
            return Err(error);
        }
    };
    let publish = || {
        serde_json::to_writer(&file, value)
            .map_err(|error| invalid(format!("cannot serialize campaign edit: {error}")))?;
        file.sync_all()?;
        drop(file);
        fs::rename(&pending, &final_path)
    };
    if let Err(error) = publish() {
        // This directory was created by this writer. Only remove the
        // unpublished receipt and the directory if it is now empty.
        let _ = fs::remove_file(&pending);
        let _ = fs::remove_dir(&directory);
        return Err(error);
    }
    // The ledger can see the edit once the rename succeeds. A sync failure
    // after publication must not present the edit as safe to submit again.
    #[cfg(unix)]
    for path in [directory.as_path(), root] {
        if let Err(error) = fs::File::open(path).and_then(|file| file.sync_all()) {
            eprintln!("Campaign edit {} was published, but syncing {} failed: {error}",
                final_path.display(), path.display());
        }
    }
    Ok(())
}

fn numbered_entry(name: &std::ffi::OsStr, prefix: &str) -> Option<u64> {
    let suffix = name.to_str()?.strip_prefix(prefix)?;
    if !suffix.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
    suffix.parse().ok()
}

fn numbered_directories(root: &Path, prefix: &str) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut numbered = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(number) = numbered_entry(&entry.file_name(), prefix) else { continue };
        if entry.file_type()?.is_dir() {
            numbered.push((number, entry.path()));
        }
    }
    numbered.sort_unstable();
    Ok(numbered.into_iter().map(|(_, path)| path).collect())
}
