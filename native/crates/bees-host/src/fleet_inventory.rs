//! Authoritative per-Level FleetShip persistence-facing values.
//!
//! CombatWorld remains the source of physical health/cargo, while the
//! persistent FleetShip owner alone owns MineralsMinedThisLevel and whether
//! damage changes a real long-term fleet. These two domains must not be
//! conflated; the common reward coordinator demands the values by ship ID.
//! One registration per actual source ship, no per-step scans or telemetry.

use std::collections::{BTreeMap, HashMap, HashSet};
use bees_gameplay::level_rules::NativeLevelRewardMetadata;
use bees_gameplay::player_inputs::{NativePlayerAuthority, NativeShipBattleStatistics};
use bees_sim::rl_shaping::DamageRewardMetadata;
use bees_sim::combat_world::{CombatEvent, CombatWorld};
use bees_sim::ship_assets::{BEACON_TYPE, HUMAN_TARGET_TYPE, SHIP_TYPE_COUNT};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFleetShipValue {
    pub ship_id: i64,
    pub has_persistent_fleet_value: bool,
    pub minerals_mined_this_level: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFleetInventoryError {
    InvalidShipValue,
    DuplicateShip(i64),
    UnknownShip(i64),
    InvalidMiningCredit,
    MiningCreditOverflow,
}

/// Source-oriented per-battle career counters computed from real combat
/// events, after the shared reward consumer has processed that tick.
/// These are observed physical events, not inferred from PPO reward
/// totals or model decisions. Direct-hit damage uses loss of TSV,
/// consistent with Unity FleetShip.DamageDone/DamageReceived.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFleetCombatStats {
    pub observed_turret_shots: u64,
    pub enemy_tsv_damage_done: u64,
    pub tsv_damage_received: u64,
    pub attributed_enemy_kills: u64,
    /// Original FleetShip.Kills and SavedSquad.Stats.Kills include credited
    /// friendly-fire victims too. None marks legacy records whose total is
    /// unknown; an enemy-only count must not masquerade as complete history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kills: Option<u64>,
    /// Older career receipts have no special-action observations. A
    /// false value is UNKNOWN, not proof of zero specials in that match.
    #[serde(default)]
    pub special_actions_recorded: bool,
    #[serde(default)]
    pub striker_bombs_dropped: u64,
    #[serde(default)]
    pub fire_barge_explosions: u64,
    #[serde(default)]
    pub yellow_jacket_detonations: u64,
    #[serde(default)]
    pub barge_charges_started: u64,
    #[serde(default)]
    pub scout_beacons_deployed: u64,
    #[serde(default)]
    pub queen_minions_spawned: u64,
}

/// FleetShip career projection. Saved starts hold committed values. A live
/// inspection can add the current battle's observed combat counters to a copy.
/// Partial historical ledgers never report missing totals as zero.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFleetCareerStats {
    pub fleet_ship_id: i64,
    pub name: Option<String>,
    pub battles_fought: Option<u64>,
    pub battles_won: Option<u64>,
    pub combat: Option<NativeFleetCombatStats>,
    pub minerals_mined: Option<u64>,
    #[serde(default)]
    pub ranks: [Option<u64>; 6],
}

#[derive(Clone, Copy)]
pub enum NativeFleetRankMetric { Shots, DamageDone, DamageReceived, Kills, Record, Minerals }

impl NativeFleetRankMetric {
    pub const ALL: [Self; 6] = [
        Self::Shots, Self::DamageDone, Self::DamageReceived, Self::Kills, Self::Record, Self::Minerals,
    ];

    pub fn compare(a: (u64, u64), b: (u64, u64)) -> std::cmp::Ordering {
        (u128::from(a.0) * u128::from(b.1)).cmp(&(u128::from(b.0) * u128::from(a.1)))
    }
}

impl NativeFleetCareerStats {
    pub fn rank(&self, metric: NativeFleetRankMetric) -> Option<u64> {
        self.ranks[metric as usize]
    }

    fn rank_score(&self, metric: NativeFleetRankMetric, live: Option<NativeShipBattleStatistics>)
        -> Option<(u64, u64)>
    {
        use NativeFleetRankMetric as Metric;
        Some(match metric {
            Metric::Shots => (self.combat?.observed_turret_shots
                .saturating_add(live.map_or(0, |stat| stat.observed_turret_shots)), 1),
            Metric::DamageDone => (self.combat?.enemy_tsv_damage_done
                .saturating_add(live.map_or(0, |stat| stat.enemy_tsv_damage_done)), 1),
            Metric::DamageReceived => (self.combat?.tsv_damage_received
                .saturating_add(live.map_or(0, |stat| stat.tsv_damage_received)), 1),
            Metric::Kills => (self.combat?.source_kills?
                .saturating_add(match live { Some(stat) => stat.source_kills?, None => 0 }), 1),
            Metric::Record => (self.battles_won?, self.battles_fought?.max(1)),
            // The source ranks banked minerals only. A miner's unbanked
            // cargo is shown separately and can still be lost on its death.
            Metric::Minerals => (self.minerals_mined?, 1),
        })
    }

    fn add_live_combat(&mut self, live: NativeShipBattleStatistics) {
        if let Some(combat) = &mut self.combat {
            combat.observed_turret_shots = combat.observed_turret_shots.saturating_add(live.observed_turret_shots);
            combat.enemy_tsv_damage_done = combat.enemy_tsv_damage_done.saturating_add(live.enemy_tsv_damage_done);
            combat.tsv_damage_received = combat.tsv_damage_received.saturating_add(live.tsv_damage_received);
            combat.source_kills = combat.source_kills.zip(live.source_kills)
                .map(|(past, current)| past.saturating_add(current));
            combat.special_actions_recorded &= live.special_actions_recorded;
            combat.striker_bombs_dropped = combat.striker_bombs_dropped
                .saturating_add(live.striker_bombs_dropped);
            combat.fire_barge_explosions = combat.fire_barge_explosions
                .saturating_add(live.fire_barge_explosions);
            combat.yellow_jacket_detonations = combat.yellow_jacket_detonations
                .saturating_add(live.yellow_jacket_detonations);
            combat.barge_charges_started = combat.barge_charges_started
                .saturating_add(live.barge_charges_started);
            combat.scout_beacons_deployed = combat.scout_beacons_deployed
                .saturating_add(live.scout_beacons_deployed);
            combat.queen_minions_spawned = combat.queen_minions_spawned
                .saturating_add(live.queen_minions_spawned);
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFleetCareerHistory {
    pub complete: bool,
    pub ships: BTreeMap<i64, NativeFleetCareerStats>,
}

impl NativeFleetCareerHistory {
    pub fn for_ship(&self, id: i64) -> NativeFleetCareerStats {
        self.ships.get(&id).cloned().unwrap_or_else(|| self.new_ship(id))
    }

    pub fn new_ship(&self, id: i64) -> NativeFleetCareerStats {
        NativeFleetCareerStats {
            fleet_ship_id: id, name: None,
            battles_fought: self.complete.then_some(0),
            battles_won: self.complete.then_some(0),
            combat: self.complete.then_some(NativeFleetCombatStats {
                source_kills: Some(0), special_actions_recorded: true,
                ..NativeFleetCombatStats::default()
            }),
            minerals_mined: self.complete.then_some(0),
            ranks: [None; 6],
        }
    }
}

/// View-only battle binding. Reserve hulls stay in the comparison set;
/// physical deaths use the same inventory as the eventual campaign receipt.
pub struct NativeFleetStandings {
    side: i32,
    history: NativeFleetCareerHistory,
    by_entity: HashMap<i64, i64>,
    by_fleet: HashMap<i64, i64>,
}

impl NativeFleetStandings {
    pub fn new(side: i32, history: NativeFleetCareerHistory, by_entity: HashMap<i64, i64>) -> Self {
        let by_fleet = by_entity.iter().map(|(&entity, &fleet)| (fleet, entity)).collect();
        Self { side, history, by_entity, by_fleet }
    }

    pub fn inspect(
        &self, side: i32, entity: i64, world: &dyn NativePlayerAuthority,
    ) -> Option<NativeFleetCareerStats> {
        if side != self.side || world.player_fleet_ship_was_killed(entity) { return None; }
        let fleet_id = *self.by_entity.get(&entity)?;
        let mut career = self.history.for_ship(fleet_id);
        let live = world.player_ship_battle_statistics(entity);
        let mut ranks = NativeFleetRankMetric::ALL.map(|metric|
            career.rank(metric).and_then(|_| career.rank_score(metric, live)).map(|score| (score, 1_u64))
        );
        if ranks.iter().any(Option::is_some) {
            for (&peer_id, peer) in &self.history.ships {
                if peer_id == fleet_id || peer.ranks.iter().all(Option::is_none) { continue; }
                let peer_entity = self.by_fleet.get(&peer_id).copied();
                if peer_entity.is_some_and(|id| world.player_fleet_ship_was_killed(id)) { continue; }
                let peer_live = peer_entity.and_then(|id| world.player_ship_battle_statistics(id));
                for metric in NativeFleetRankMetric::ALL {
                    let index = metric as usize;
                    if let Some((score, rank)) = ranks[index] {
                        ranks[index] = peer.rank(metric)
                            .and_then(|_| peer.rank_score(metric, peer_live))
                            .map(|other| (score, rank + u64::from(
                                NativeFleetRankMetric::compare(other, score).is_gt())));
                    }
                }
            }
        }
        career.ranks = ranks.map(|item| item.map(|(_, rank)| rank));
        if let Some(live) = live { career.add_live_combat(live); }
        Some(career)
    }
}

/// Original GameState's per-match player death and departure counters.
/// Unlike FleetShip careers these include transient ships from actual
/// combat, with no invented permanent identity or per-frame ship scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativePlayerMatchCounts {
    pub ships_lost: u64,
    /// Source GameState.PlayerShipsLostByType indexed by the original
    /// ConfigData.ShipTypes. No per-death heap allocation.
    #[serde(default)]
    pub ships_lost_by_type: [u64; SHIP_TYPE_COUNT],
    pub ships_returned: u64,
    pub ships_destroyed_by_player: u64,
    /// Original GameState.PlayerMineralsMined, including mineral cargo
    /// subsequently lost when a player-controlled miner dies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_minerals_mined: Option<u64>,
}

/// The owning native Level constructs this from its *real* FleetShip
/// registry, including temporary/minion ships with persistent=false.
/// A killed ship's record stays available for deferred damage/economics
/// until the Level itself is retired.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFleetInventory {
    entries: HashMap<i64, NativeFleetShipValue>,
    /// Fatal losses for the current Level. A successful extraction or
    /// WarpGate departure is not a persistent fleet death.
    killed: HashSet<i64>,
    combat: HashMap<i64, NativeFleetCombatStats>,
    career_tracking: bool,
    /// Source GameState.PlayerScore: signed full-health TSV gained for
    /// genuine enemy deaths and lost for player deaths. This is independent
    /// of whether a mission records persistent fleet career statistics.
    #[serde(default)]
    campaign_player_side: Option<i32>,
    #[serde(default)]
    campaign_score: i64,
    /// A pre-scoring checkpoint has already played unknown ticks. It
    /// remains resumable but cannot produce a complete score or ship
    /// counter from those missing earlier events.
    #[serde(default)]
    score_history_incomplete: bool,
    #[serde(default)]
    player_match_counts: NativePlayerMatchCounts,
    /// Only a genuine two-human/dual-controller Level enables the second
    /// player. No AI-controlled side gains an invented player scoreboard.
    #[serde(default)]
    score_opponent: bool,
    #[serde(default)]
    opponent_score: i64,
    #[serde(default)]
    opponent_match_counts: NativePlayerMatchCounts,
    #[serde(default)]
    opponent_history_incomplete: bool,
}

/// Durable FleetShip career/mining credit, distinct from physical hull TSV.
/// Does not serialize a second physics representation or episode reward.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeFleetInventoryCheckpoint {
    schema_version: u32,
    source: NativeFleetInventory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeFleetRestoreError {
    InvalidVersion,
    MissingSourceShip,
    ChangedFleetOwnership,
    InvalidEntry,
    InvalidCombatCredit,
}

impl NativeFleetInventory {
    pub fn checkpoint(&self) -> NativeFleetInventoryCheckpoint {
        NativeFleetInventoryCheckpoint {
            schema_version: 1,
            source: self.clone(),
        }
    }

    /// Stage source career history at the same fixed tick as CombatWorld.
    /// Spawned minions may add genuine new nonpersistent FleetShips, but
    /// neither an original ship's persistent ownership nor its history may
    /// disappear/relabel under recovery.
    pub fn prepare_restore(
        &self, checkpoint: NativeFleetInventoryCheckpoint,
    ) -> Result<Self, NativeFleetRestoreError> {
        self.prepare_restore_for_source(checkpoint, |id| self.entries.contains_key(&id))
    }

    pub(crate) fn source_ship_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.entries.keys().copied()
    }

    pub(crate) fn prepare_restore_for_source(
        &self, checkpoint: NativeFleetInventoryCheckpoint,
        is_source_ship: impl Fn(i64) -> bool,
    ) -> Result<Self, NativeFleetRestoreError> {
        use NativeFleetRestoreError as Error;
        if checkpoint.schema_version != 1 {
            return Err(Error::InvalidVersion);
        }
        let mut restored = checkpoint.source;
        let legacy_score_owner = self.campaign_player_side.is_some() &&
            restored.campaign_player_side.is_none() &&
            restored.campaign_score == 0 &&
            restored.player_match_counts == NativePlayerMatchCounts::default();
        let legacy_opponent_score = self.score_opponent &&
            !restored.score_opponent &&
            restored.opponent_score == 0 &&
            restored.opponent_match_counts == NativePlayerMatchCounts::default();
        if self.career_tracking != restored.career_tracking ||
            (self.campaign_player_side != restored.campaign_player_side &&
                !legacy_score_owner) ||
            (self.score_opponent != restored.score_opponent &&
                !legacy_opponent_score)
        {
            return Err(Error::ChangedFleetOwnership);
        }
        if legacy_opponent_score {
            restored.score_opponent = true;
            restored.opponent_history_incomplete = true;
        }
        if legacy_score_owner {
            // Keep the original physical World and its mineral/career
            // records. Earlier score events were never recorded by the
            // old binary and cannot be reconstructed on recovery.
            restored.campaign_player_side = self.campaign_player_side;
            restored.score_history_incomplete = true;
        }
        for (&ship, old) in &self.entries {
            if !is_source_ship(ship) { continue; }
            let saved = restored.entries.get(&ship).ok_or(Error::MissingSourceShip)?;
            if old.has_persistent_fleet_value != saved.has_persistent_fleet_value {
                return Err(Error::ChangedFleetOwnership);
            }
        }
        if restored.entries.iter().any(|(&id, entry)|
            id <= 0 || entry.ship_id != id ||
            entry.minerals_mined_this_level < 0 ||
            (entry.has_persistent_fleet_value && !is_source_ship(id))
        ) {
            return Err(Error::InvalidEntry);
        }
        if restored.killed.iter().any(|id|
            !restored.entries.get(id).is_some_and(|entry|
                entry.minerals_mined_this_level == 0)
        ) || restored.combat.iter().any(|(id, _)|
            !restored.entries.get(id).is_some_and(|entry|
                entry.has_persistent_fleet_value
            )
        ) || (!restored.career_tracking && !restored.combat.is_empty()) {
            return Err(Error::InvalidCombatCredit);
        }
        Ok(restored)
    }

    pub fn restore_checkpoint(
        &mut self, checkpoint: NativeFleetInventoryCheckpoint,
    ) -> Result<(), NativeFleetRestoreError> {
        let restored = self.prepare_restore(checkpoint)?;
        *self = restored;
        Ok(())
    }

    pub fn from_source(
        values: impl IntoIterator<Item = NativeFleetShipValue>,
    ) -> Result<Self, NativeFleetInventoryError> {
        let mut entries = HashMap::new();
        for value in values {
            if value.ship_id <= 0 || value.minerals_mined_this_level < 0 {
                return Err(NativeFleetInventoryError::InvalidShipValue);
            }
            if entries.insert(value.ship_id, value).is_some() {
                return Err(NativeFleetInventoryError::DuplicateShip(value.ship_id));
            }
        }
        Ok(Self {
            entries, killed: HashSet::new(), combat: HashMap::new(),
            career_tracking: false,
            campaign_player_side: None, campaign_score: 0,
            score_history_incomplete: false,
            player_match_counts: NativePlayerMatchCounts::default(),
            score_opponent: false, opponent_score: 0,
            opponent_match_counts: NativePlayerMatchCounts::default(),
            opponent_history_incomplete: false,
        })
    }

    pub fn get(&self, ship_id: i64) -> Option<NativeFleetShipValue> {
        self.entries.get(&ship_id).copied()
    }

    pub fn was_killed(&self, ship_id: i64) -> bool {
        self.killed.contains(&ship_id)
    }

    /// Career statistics are an opt-in game feature. Headless PPO
    /// collectors keep this ledger disabled to avoid per-event HashMap
    /// traffic and unneeded allocations in the hot training loop.
    pub fn enable_career_tracking(&mut self) {
        self.career_tracking = true;
    }

    /// Campaign GameState score is recorded even on source missions which
    /// do not persist individual FleetShip statistics. This is a single
    /// event-counter on the real physical game, not a training reward.
    pub fn enable_campaign_score(&mut self, player_side: i32) {
        assert!(matches!(player_side, 1 | 2));
        self.campaign_player_side = Some(player_side);
        self.player_match_counts.player_minerals_mined.get_or_insert(0);
    }

    pub fn enable_opponent_match_score(&mut self) {
        assert!(self.campaign_player_side.is_some());
        self.score_opponent = true;
        self.opponent_match_counts.player_minerals_mined.get_or_insert(0);
    }

    pub fn campaign_player_score(&self) -> Option<i64> {
        self.campaign_player_side.filter(|_| !self.score_history_incomplete)
            .map(|_| self.campaign_score)
    }

    pub fn campaign_score_snapshot(&self) -> Option<(i32, i64)> {
        self.campaign_player_side.filter(|_| !self.score_history_incomplete)
            .map(|side| (side, self.campaign_score))
    }

    pub fn player_match_counts(&self) -> Option<NativePlayerMatchCounts> {
        self.campaign_player_side.filter(|_| !self.score_history_incomplete)
            .map(|_| self.player_match_counts)
    }

    pub fn opponent_score_snapshot(&self) -> Option<(i32, i64)> {
        if !self.score_opponent || self.opponent_history_incomplete {
            return None;
        }
        self.campaign_player_side.map(|side| (3 - side, self.opponent_score))
    }

    pub fn opponent_match_counts(&self) -> Option<NativePlayerMatchCounts> {
        (self.score_opponent && !self.opponent_history_incomplete)
            .then_some(self.opponent_match_counts)
    }

    fn fresh_combat_stats() -> NativeFleetCombatStats {
        NativeFleetCombatStats { source_kills: Some(0), ..NativeFleetCombatStats::default() }
    }

    pub fn combat_stats(&self, ship_id: i64) -> Option<NativeFleetCombatStats> {
        if !self.career_tracking { return None; }
        self.entries.get(&ship_id)
            .filter(|entry| entry.has_persistent_fleet_value)?;
        let mut stats = self.combat.get(&ship_id).copied()
            .unwrap_or_else(Self::fresh_combat_stats);
        stats.special_actions_recorded = true;
        Some(stats)
    }

    /// Sparse special actions are authenticated by the same physical
    /// event buffer as combat. Only persistent FleetShips with campaign
    /// career tracking enabled have a stored row.
    fn persistent_credit_owner(&self, world: &CombatWorld, ship_id: i64) -> Option<i64> {
        // Existing rank history represents the same FleetShip object
        // shared by source Carrier/Queen/Scout children. Do not follow a
        // live replacement Carrier after its original owner dies.
        let owner = world.ship_fleet_rank_owner(ship_id).unwrap_or(ship_id);
        self.entries.get(&owner)
            .filter(|entry| entry.has_persistent_fleet_value)
            .map(|_| owner)
    }

    fn special_stats(&mut self, world: &CombatWorld, ship_id: i64)
        -> Option<&mut NativeFleetCombatStats>
    {
        let owner = self.persistent_credit_owner(world, ship_id)?;
        Some(self.combat.entry(owner).or_insert_with(Self::fresh_combat_stats))
    }

    /// Apply original GameState player death scoring independently for
    /// each authenticated faction, using the SAME CombatEvent and physical
    /// full-health TSV. This function owns only terminal counters.
    fn record_player_death(
        score: &mut i64, counts: &mut NativePlayerMatchCounts,
        player_side: i32, victim_side: i32, victim_type: u8,
        victim_tsv: i64, killer_side: Option<i32>, end_kill: bool,
    ) {
        if end_kill {
            if victim_side == player_side {
                counts.ships_returned = counts.ships_returned.saturating_add(1);
            }
            return;
        }
        // Unity Ship.Kill records a player-attributed kill before the
        // beacon-specific LogKilledStats exclusion. Beacon deaths do not
        // change fleet-loss counts or score, but can credit the killer.
        if killer_side == Some(player_side) {
            counts.ships_destroyed_by_player =
                counts.ships_destroyed_by_player.saturating_add(1);
        }
        if victim_type == BEACON_TYPE { return; }
        if victim_side == player_side && victim_type != HUMAN_TARGET_TYPE {
            counts.ships_lost = counts.ships_lost.saturating_add(1);
            if let Some(count) = counts.ships_lost_by_type
                .get_mut(usize::from(victim_type))
            {
                *count = count.saturating_add(1);
            }
        }
        if victim_side != player_side || victim_type != HUMAN_TARGET_TYPE {
            *score = score.saturating_add(if victim_side == player_side {
                -victim_tsv
            } else { victim_tsv });
        }
    }

    /// One pass over the authoritative combat event buffer per completed
    /// tick. No extra full-fleet scan, independent damage ledger, or work
    /// in quiet ticks. All three source gameplay paths share these events.
    pub fn record_combat_events(&mut self, world: &CombatWorld) {
        if !self.career_tracking && self.campaign_player_side.is_none() {
            return;
        }
        for event in world.events() {
            if let CombatEvent::CapabilityMined {
                ship_id, side: mining_side, amount_mined, ..
            } = event {
                // Mining command awards are divided among their actual
                // mining hulls by the shared source Level, preserving the
                // entire command yield. Only user-controlled mining squads
                // count toward the player HUD's mined total.
                if *amount_mined > 0 && world.ship_body(*ship_id)
                    .is_some_and(|body| body.motion.user_controlled)
                {
                    let amount = u64::try_from(*amount_mined)
                        .expect("positive physical mining yield fits u64");
                    if self.campaign_player_side == Some(*mining_side) {
                        if let Some(total) =
                            self.player_match_counts.player_minerals_mined.as_mut()
                        {
                            *total = total.saturating_add(amount);
                        }
                    }
                    if self.score_opponent && self.campaign_player_side
                        .is_some_and(|side| 3 - side == *mining_side)
                    {
                        if let Some(total) =
                            self.opponent_match_counts.player_minerals_mined.as_mut()
                        {
                            *total = total.saturating_add(amount);
                        }
                    }
                }
            }
            // This one sparse branch implements GameState.PlayerScore.
            // Do not spend career-stat HashMap lookups in missions which
            // only request campaign score and not individual histories.
            if let (Some(side), CombatEvent::ShipDied {
                victim_id, killer_id, end_kill, ..
            }) = (self.campaign_player_side, event) {
                if let Some(victim) = world.ship(*victim_id) {
                    let killer_side = world.ship(*killer_id).map(|killer| killer.side);
                    let victim_tsv = i64::from(victim.vitals.max_tsv());
                    Self::record_player_death(
                        &mut self.campaign_score, &mut self.player_match_counts,
                        side, victim.side, victim.ship_type, victim_tsv,
                        killer_side, *end_kill,
                    );
                    if self.score_opponent {
                        Self::record_player_death(
                            &mut self.opponent_score,
                            &mut self.opponent_match_counts,
                            3 - side, victim.side, victim.ship_type,
                            victim_tsv, killer_side, *end_kill,
                        );
                    }
                }
            }
            if !self.career_tracking { continue; }
            match event {
                CombatEvent::GameWeaponFired { ship_id, .. } |
                CombatEvent::PolicyWeaponFired { ship_id, .. } => {
                    if let Some(row) = self.special_stats(world, *ship_id) {
                        row.observed_turret_shots =
                            row.observed_turret_shots.saturating_add(1);
                    }
                }
                CombatEvent::StrikerBombDropped { ship_id, .. } => {
                    if let Some(stats) = self.special_stats(world, *ship_id) {
                        stats.striker_bombs_dropped = stats.striker_bombs_dropped.saturating_add(1);
                    }
                }
                // Also count death-triggered explosions; not every blast
                // was a player special-action input.
                CombatEvent::FireBargeDetonated { ship_id, .. } => {
                    if let Some(stats) = self.special_stats(world, *ship_id) {
                        stats.fire_barge_explosions = stats.fire_barge_explosions.saturating_add(1);
                    }
                }
                CombatEvent::YellowJacketDetonated { ship_id, .. } => {
                    if let Some(stats) = self.special_stats(world, *ship_id) {
                        stats.yellow_jacket_detonations = stats.yellow_jacket_detonations.saturating_add(1);
                    }
                }
                CombatEvent::BargeChargeStarted { ship_id } => {
                    if let Some(stats) = self.special_stats(world, *ship_id) {
                        stats.barge_charges_started = stats.barge_charges_started.saturating_add(1);
                    }
                }
                CombatEvent::ScoutBeaconDropped { scout_id, .. } => {
                    if let Some(stats) = self.special_stats(world, *scout_id) {
                        stats.scout_beacons_deployed = stats.scout_beacons_deployed.saturating_add(1);
                    }
                }
                CombatEvent::QueenMinionSpawned { queen_id, .. } => {
                    if let Some(stats) = self.special_stats(world, *queen_id) {
                        stats.queen_minions_spawned = stats.queen_minions_spawned.saturating_add(1);
                    }
                }
                CombatEvent::Hit(hit) => {
                    let loss = hit.delta.tsv_loss.max(0) as u64;
                    if loss == 0 { continue; }
                    if hit.attacker_side != hit.target_side {
                        if let Some(row) = self.special_stats(world, hit.attacker_id) {
                            row.enemy_tsv_damage_done =
                                row.enemy_tsv_damage_done.saturating_add(loss);
                        }
                    }
                    if let Some(row) = self.special_stats(world, hit.target_id) {
                        row.tsv_damage_received =
                            row.tsv_damage_received.saturating_add(loss);
                    }
                }
                CombatEvent::UnattributedDamage { target_id, delta } => {
                    if let Some(row) = self.special_stats(world, *target_id) {
                        row.tsv_damage_received = row.tsv_damage_received
                            .saturating_add(delta.tsv_loss.max(0) as u64);
                    }
                }
                CombatEvent::ShipDied { victim_id, killer_id, end_kill, .. } => {
                    if *end_kill || killer_id == victim_id || *killer_id <= 0 {
                        continue;
                    }
                    let Some((killer, victim)) = world.ship(*killer_id)
                        .zip(world.ship(*victim_id)) else { continue };
                    let opposing = killer.side != victim.side;
                    if let Some(row) = self.special_stats(world, *killer_id) {
                        // The source calls LogKillerStats irrespective of
                        // faction. Retain enemy-only diagnostics separately.
                        if let Some(kills) = row.source_kills.as_mut() {
                            *kills = kills.saturating_add(1);
                        }
                        if opposing {
                            row.attributed_enemy_kills =
                                row.attributed_enemy_kills.saturating_add(1);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The same source account also credits the Fire Barge's external
    /// killer for any later explosion damage to that Barge's own side.
    /// This is an opt-in career counter, not a second combat/reward path.
    pub fn record_fire_barge_chain_damage(&mut self, killer_id: i64, tsv_loss: i32) {
        if !self.career_tracking || tsv_loss <= 0 ||
            !self.entries.get(&killer_id)
                .is_some_and(|entry| entry.has_persistent_fleet_value)
        {
            return;
        }
        let row = self.combat.entry(killer_id).or_insert_with(Self::fresh_combat_stats);
        row.enemy_tsv_damage_done = row.enemy_tsv_damage_done
            .saturating_add(tsv_loss as u64);
    }

    /// Native initial scene composition can omit ships before the Level is
    /// constructed. This removes only the episode-local FleetShip lookup,
    /// never the external player's persistent fleet/account record.
    pub fn omit_initial_ship(&mut self, ship_id: i64) -> bool {
        self.killed.remove(&ship_id);
        self.combat.remove(&ship_id);
        self.entries.remove(&ship_id).is_some()
    }

    pub fn register_spawned_ship(
        &mut self,
        source: NativeFleetShipValue,
    ) -> Result<(), NativeFleetInventoryError> {
        if source.ship_id <= 0 || source.minerals_mined_this_level < 0 {
            return Err(NativeFleetInventoryError::InvalidShipValue);
        }
        if self.entries.contains_key(&source.ship_id) {
            return Err(NativeFleetInventoryError::DuplicateShip(source.ship_id));
        }
        self.entries.insert(source.ship_id, source);
        Ok(())
    }

    /// Unity Ship.LogKilledStats clears temporary per-Level mining credit on
    /// death; only surviving saved ships contribute it at SaveAndEnd.
    /// Keep the dead FleetShip record for attribution and future diagnostics.
    pub fn retire_mined_credit(&mut self, ship_id: i64) {
        if let Some(value) = self.entries.get_mut(&ship_id) {
            value.minerals_mined_this_level = 0;
            self.killed.insert(ship_id);
        }
    }

    pub fn credit(
        &mut self,
        ship_id: i64,
        positive_amount: i32,
    ) -> Result<i32, NativeFleetInventoryError> {
        if positive_amount <= 0 || self.killed.contains(&ship_id) {
            // Death retires this Level's mining credit permanently. A late
            // settlement must not resurrect minerals on a destroyed FleetShip.
            return Err(NativeFleetInventoryError::InvalidMiningCredit);
        }
        let value = self.entries.get_mut(&ship_id)
            .ok_or(NativeFleetInventoryError::UnknownShip(ship_id))?;
        let total = value.minerals_mined_this_level
            .checked_add(positive_amount)
            .ok_or(NativeFleetInventoryError::MiningCreditOverflow)?;
        value.minerals_mined_this_level = total;
        Ok(total)
    }
}

/// A standalone authoritative FleetShip owner can implement the exact
/// reward/terminal adapter. More featureful rendered Levels may embed this
/// inventory in their own metadata and forward these three methods.
impl NativeLevelRewardMetadata for NativeFleetInventory {
    fn damage_metadata(&self, ship_id: i64) -> Option<DamageRewardMetadata> {
        let value = self.get(ship_id)?;
        Some(DamageRewardMetadata {
            has_persistent_fleet_value: value.has_persistent_fleet_value,
            mined_cargo_before: value.minerals_mined_this_level,
        })
    }

    fn current_mined_tsv(&self, ship_id: i64) -> Option<i32> {
        self.get(ship_id).map(|value| value.minerals_mined_this_level)
    }

    fn credit_mined_minerals(&mut self, ship_id: i64, amount: i32) -> Option<i32> {
        self.credit(ship_id, amount).ok()
    }

    fn retire_mined_credit_on_death(&mut self, ship_id: i64) {
        self.retire_mined_credit(ship_id);
    }

    fn observe_fleet_combat_tick(&mut self, world: &CombatWorld) {
        self.record_combat_events(world);
    }

    fn observe_fire_barge_chain_damage(&mut self, killer_ship_id: i64, tsv_loss: i32) {
        self.record_fire_barge_chain_damage(killer_ship_id, tsv_loss);
    }
}
