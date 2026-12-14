//! Source Squad.RunCommandQueue over the one native Level command director.
//!
//! Prepared mission movements and targeting are immutable source values. The queue owns
//! only pending order and cursor; CombatWorld owns movement and the canonical
//! director owns timers, completion and command identifiers. No independent
//! scripted physics or HiveMind outcome IDs are created.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use bees_gameplay::commands::{
    Activation, GameCommandError, NativeCommandOrigin, NativeScoutingContext,
    NativeAggressiveSnapshotPhase, NativeLocalCommandAction, NativeLocalCommandSource,
};
use bees_gameplay::level_events::{
    NativeLevelEventError, NativeLevelEventProcessor, NativeLocalBombingTargets,
};
use bees_gameplay::level_host::NativeLevelActivationContext;
use bees_gameplay::campaign_dialogue::CampaignDialogueSpec;
use bees_gameplay::level_inputs::{
    collect_live_friendlies_from_catalog, native_squad_order_from_catalog,
};
use bees_gameplay::squads::NativeSquadRoster;
use bees_hivemind::session::SquadLifetime;
use bees_sim::combat_world::CombatWorld;
use bees_sim::geometry::Vec2;
use bees_sim::simulation::RandomStream;
use bees_sim::squad_movement::SquadFormationOptions;

use super::{NativePolicyOnlyMetadata, NativeMissionCue};
use super::mission_cues::NativeMissionEvent;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum NativeScriptedOrder {
    MoveToPoint { destination: Vec2 },
    MoveToRandom { range: f32 },
    /// Prepared source EnemySquad identity. Never guess an opponent.
    Aggressive { enemy_squad_item_id: i64 },
    /// Native fleet-AI order: select the nearest alive source enemy when
    /// issuing the ordinary Aggressive command, then select again after
    /// its exact target lifetime ends. No extra movement or weapon logic.
    AggressiveNearest,
    /// Reacquire the closest live opposing squad when a scripted targeting
    /// order starts. Uses the normal target-command/weapon eligibility
    /// checks, without caching an enemy across squad retirements.
    TargetNearestEnemy,
    /// Execute the source defensive retreat relative to the currently
    /// nearest living enemy, including the normal delayed completion.
    RetreatNearest,
    /// Select a live opponent, then execute the shared BombingRun engine.
    BombingNearest,
    /// Select a live opponent, then execute the shared Barge Charge engine.
    ChargeNearest,
    /// Tactical maneuvers reselect a living enemy SquadLifetime after their
    /// actual native movement/weapon command completes. No guessed target
    /// or alternate autonomous combat state is retained in the script.
    CircleNearest,
    RightSwipeNearest,
    LeftSwipeNearest,
    InAndOutNearest,
    TargetEnemy { enemy_squad_item_id: i64 },
    Retreat { enemy_squad_item_id: i64 },
    CircleSquad { enemy_squad_item_id: i64 },
    RightSwipe { enemy_squad_item_id: i64 },
    LeftSwipe { enemy_squad_item_id: i64 },
    InAndOut { enemy_squad_item_id: i64 },
    BombingRun { enemy_squad_item_id: i64 },
    Charge { enemy_squad_item_id: i64 },
    /// Prepared source Squad.GuardedSquad identity.
    Guard { friendly_squad_item_id: i64 },
    Patrol { top_left: Vec2, bottom_right: Vec2 },
    Hold,
    /// Hold the normal squad command while physically mounted turrets fire
    /// at the live MapObject's collider position. Only usable for the
    /// exact authored demolition objective (not arbitrary invisible props).
    BombardMapObject { target_map_object_id: i64 },
    ClosestFriendly,
    /// Genuine source Squad.MaxSight and ConfigData.HumanSide.
    Scouting { max_sight: f32, human_side: i32 },
    Mining { asteroid_id: i64 },
    /// Reuse the live Level's nearest-asteroid mining selection on each
    /// completed source command; the next ore body is never pre-scripted.
    MiningNearest,
    Heal { beehive_ids: Arc<[i64]> },
    /// Reuse the existing healing reservation controller's nearest-live
    /// Beehive selection whenever this squad needs repairs.
    HealAvailable,
    FullRetreat { warp_gate_id: i64 },
    /// Source FullRetreat finds the nearest live allied WarpGate when no
    /// authored destination is supplied. Gate acquisition and the complete
    /// warp timer/participant lifecycle stay in the command director.
    FullRetreatNearest,
}

impl NativeScriptedOrder {
    fn action(&self, target: Option<SquadLifetime>) -> NativeLocalCommandAction<'_> {
        match *self {
            Self::MoveToPoint { destination } =>
                NativeLocalCommandAction::MoveToPoint { destination },
            Self::MoveToRandom { range } =>
                NativeLocalCommandAction::MoveToRandom { range },
            Self::Aggressive { .. } | Self::AggressiveNearest =>
                NativeLocalCommandAction::Aggressive,
            Self::TargetEnemy { .. } | Self::TargetNearestEnemy =>
                NativeLocalCommandAction::TargetEnemy {
                target: target.expect("authenticated current enemy squad"),
            },
            Self::Retreat { .. } | Self::RetreatNearest =>
                NativeLocalCommandAction::Retreat,
            Self::CircleSquad { .. } | Self::CircleNearest =>
                NativeLocalCommandAction::CircleSquad,
            Self::RightSwipe { .. } | Self::RightSwipeNearest =>
                NativeLocalCommandAction::RightSwipe,
            Self::LeftSwipe { .. } | Self::LeftSwipeNearest =>
                NativeLocalCommandAction::LeftSwipe,
            Self::InAndOut { .. } | Self::InAndOutNearest =>
                NativeLocalCommandAction::InAndOut,
            Self::BombingRun { .. } | Self::BombingNearest =>
                NativeLocalCommandAction::BombingRun,
            Self::Charge { .. } | Self::ChargeNearest =>
                NativeLocalCommandAction::Charge,
            Self::Guard { .. } => NativeLocalCommandAction::Guard {
                target: target.expect("authenticated current friendly squad"),
            },
            Self::Patrol { top_left, bottom_right } =>
                NativeLocalCommandAction::Patrol { top_left, bottom_right },
            Self::Hold => NativeLocalCommandAction::Hold,
            Self::BombardMapObject { target_map_object_id } =>
                NativeLocalCommandAction::BombardMapObject { target_id: target_map_object_id },
            Self::ClosestFriendly => NativeLocalCommandAction::ClosestFriendly,
            Self::Scouting { .. } => NativeLocalCommandAction::Scouting,
            Self::Mining { asteroid_id } =>
                NativeLocalCommandAction::Mining { asteroid_id },
            Self::MiningNearest => NativeLocalCommandAction::MiningNearest,
            Self::Heal { ref beehive_ids } =>
                NativeLocalCommandAction::Heal { beehive_ids },
            Self::HealAvailable => NativeLocalCommandAction::HealAvailable,
            Self::FullRetreat { warp_gate_id } =>
                NativeLocalCommandAction::FullRetreat { warp_gate_id },
            Self::FullRetreatNearest =>
                NativeLocalCommandAction::FullRetreatNearest,
        }
    }

    pub(crate) fn valid(&self) -> bool {
        match *self {
            Self::MoveToPoint { destination } => destination.is_finite(),
            Self::MoveToRandom { range } => range.is_finite(),
            Self::Aggressive { enemy_squad_item_id } |
            Self::TargetEnemy { enemy_squad_item_id } |
            Self::Retreat { enemy_squad_item_id } |
            Self::CircleSquad { enemy_squad_item_id } |
            Self::RightSwipe { enemy_squad_item_id } |
            Self::LeftSwipe { enemy_squad_item_id } |
            Self::InAndOut { enemy_squad_item_id } |
            Self::BombingRun { enemy_squad_item_id } |
            Self::Charge { enemy_squad_item_id } => enemy_squad_item_id > 0,
            Self::Guard { friendly_squad_item_id } => friendly_squad_item_id > 0,
            Self::BombardMapObject { target_map_object_id } => target_map_object_id > 0,
            Self::Patrol { top_left, bottom_right } =>
                top_left.is_finite() && bottom_right.is_finite(),
            Self::Hold | Self::ClosestFriendly | Self::AggressiveNearest |
            Self::TargetNearestEnemy | Self::RetreatNearest |
            Self::BombingNearest | Self::ChargeNearest |
            Self::CircleNearest | Self::RightSwipeNearest |
            Self::LeftSwipeNearest | Self::InAndOutNearest |
            Self::MiningNearest | Self::HealAvailable |
            Self::FullRetreatNearest => true,
            Self::Scouting { max_sight, human_side } =>
                max_sight.is_finite() && max_sight >= 0.0 && human_side > 0,
            Self::Mining { asteroid_id } => asteroid_id > 0,
            Self::Heal { ref beehive_ids } =>
                !beehive_ids.is_empty() && beehive_ids.iter().all(|id| *id > 0),
            Self::FullRetreat { warp_gate_id } => warp_gate_id > 0,
        }
    }

    fn targets_nearest_enemy(&self) -> bool {
        matches!(self,
            Self::AggressiveNearest | Self::TargetNearestEnemy |
            Self::RetreatNearest | Self::BombingNearest |
            Self::ChargeNearest | Self::CircleNearest |
            Self::RightSwipeNearest | Self::LeftSwipeNearest |
            Self::InAndOutNearest
        )
    }

    pub fn target_squad(&self) -> Option<(i64, bool)> {
        match *self {
            Self::Aggressive { enemy_squad_item_id } |
            Self::TargetEnemy { enemy_squad_item_id } |
            Self::Retreat { enemy_squad_item_id } |
            Self::CircleSquad { enemy_squad_item_id } |
            Self::RightSwipe { enemy_squad_item_id } |
            Self::LeftSwipe { enemy_squad_item_id } |
            Self::InAndOut { enemy_squad_item_id } |
            Self::BombingRun { enemy_squad_item_id } |
            Self::Charge { enemy_squad_item_id } =>
                Some((enemy_squad_item_id, true)),
            Self::Guard { friendly_squad_item_id } =>
                Some((friendly_squad_item_id, false)),
            _ => None,
        }
    }
}

/// Exact nearest squad by source sprite-AABB centers. The x coordinate
/// is a lower bound on squared distance: once its squared gap exceeds the
/// best complete distance, no more distant x coordinate can win. Equal
/// distances still choose the source's smallest squad ID regardless of
/// iteration order. No physics state or target identity is cached between
/// fixed ticks.
fn nearest_scripted_enemy(
    centers: &[(SquadLifetime, i32, Vec2)],
    owner: SquadLifetime, own_side: i32, own_center: Vec2,
) -> Result<(Option<SquadLifetime>, u64), GameCommandError> {
    let pivot = centers.partition_point(|(_, _, center)| center.x < own_center.x);
    let (mut left, mut right) = (pivot, pivot);
    let mut best: Option<(f32, SquadLifetime)> = None;
    let mut inspected = 0;
    while left > 0 || right < centers.len() {
        let left_dx2 = if left > 0 {
            let dx = centers[left - 1].2.x - own_center.x;
            dx * dx
        } else { f32::INFINITY };
        let right_dx2 = if right < centers.len() {
            let dx = centers[right].2.x - own_center.x;
            dx * dx
        } else { f32::INFINITY };
        let (candidate, side, center, lower_bound) = if left_dx2 <= right_dx2 && left > 0 {
            left -= 1;
            let (candidate, side, center) = centers[left];
            (candidate, side, center, left_dx2)
        } else {
            let (candidate, side, center) = centers[right];
            right += 1;
            (candidate, side, center, right_dx2)
        };
        if best.is_some_and(|(distance, _)| lower_bound > distance) {
            break;
        }
        if candidate.level_id != owner.level_id || side == own_side {
            continue;
        }
        inspected += 1;
        let distance = (center - own_center).length_squared();
        if !distance.is_finite() {
            return Err(GameCommandError::InvalidEnemy);
        }
        if best.is_none_or(|(prior, selected)|
            distance < prior || (distance == prior && candidate.squad_id < selected.squad_id))
        {
            best = Some((distance, candidate));
        }
    }
    Ok((best.map(|(_, owner)| owner), inspected))
}

/// Captured scenario orders, keyed by the source Squad.ItemId, not the
/// recycled hotkey number. The initial order starts on the first completed
/// fixed step; delayed/cutscene-triggered orders require their actual Level
/// trigger to enqueue this plan at that boundary.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum NativeScriptedActivation {
    /// Source Squad.RunCommandQueue called at Level start.
    Immediate,
    /// A source-authored elapsed Level time, never elapsed worker wall time.
    AfterSeconds(f32),
    /// Run as soon as the specified deferred source squad enters the roster.
    OnDeployment,
    /// Wait for the authenticated reinforcement entry movement to finish
    /// before running a mission command that would replace that movement.
    OnArrival,
    /// Subscribe to the same-tick authored campaign notification.
    /// A cue is latched once even if the intended squad deploys later.
    OnCampaignCue(NativeMissionCue),
    /// A canonical CombatEvent::ShipDied from this world's authored
    /// squad roster. The trigger is a real event, not an absent-ship poll.
    OnShipDestroyed(i64),
    OnShipDamaged(i64),
    OnShipExtracted(i64),
    OnShipWarped(i64),
    OnMapObjectDestroyed(i64),
    OnMiningAsteroidDepleted(i64),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeScriptedQueuePlan {
    pub squad_item_id: i64,
    pub repeat: bool,
    pub activation: NativeScriptedActivation,
    pub orders: Vec<NativeScriptedOrder>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeScriptedQueueState {
    pub(super) owner: SquadLifetime,
    orders: Vec<NativeScriptedOrder>,
    /// Prepared target lifetimes include reserved, not yet deployed squads.
    #[serde(default)]
    target_owners: BTreeMap<i64, SquadLifetime>,
    cursor: usize,
    repeat: bool,
    ready_tick: u64,
    on_deployment: bool,
    wait_for_entry: bool,
    required_event: Option<NativeMissionEvent>,
    event_armed: bool,
    /// A dormant source trigger does not suppress HiveMind commands before
    /// the mission event actually claims this live squad. Once claimed,
    /// a late server reply cannot take ownership back.
    pub(super) claimed: bool,
}

impl NativeScriptedQueueState {
    pub(super) fn valid_recovery(&self) -> bool {
        self.owner.valid() && !self.orders.is_empty() &&
        self.cursor <= self.orders.len() &&
        self.orders.iter().all(NativeScriptedOrder::valid) &&
        self.target_owners.iter().all(|(&id, target)| target.valid() &&
            target.squad_id == id && target.level_id == self.owner.level_id &&
            self.orders.iter().any(|order| order.target_squad().is_some_and(|(item, _)| item == id))) &&
        self.ready_tick < u64::MAX
    }

    pub(super) fn previous_bombardment_target(&self) -> Option<i64> {
        let previous = self.orders.get(self.cursor.checked_sub(1)?)?;
        match previous {
            NativeScriptedOrder::BombardMapObject { target_map_object_id } => Some(*target_map_object_id),
            _ => None,
        }
    }

    pub(super) fn restore_target_owners(&mut self, authored: &Self) -> bool {
        if self.orders != authored.orders {
            return false;
        }
        if self.target_owners.is_empty() {
            self.target_owners.clone_from(&authored.target_owners);
        }
        self.target_owners == authored.target_owners
    }

    /// Only the source Queen child admission path appends queues after
    /// Level setup. It uses a fixed BombingNearest script; do not accept
    /// arbitrary restored commands as an invented dynamic mission.
    pub(super) fn valid_queen_minion_recovery(&self) -> bool {
        matches!(self.orders.as_slice(), [NativeScriptedOrder::BombingNearest]) &&
        self.cursor <= 1 && self.repeat && self.ready_tick == 1 &&
        !self.on_deployment && !self.wait_for_entry &&
        self.required_event.is_none() && self.event_armed && self.claimed
    }
}

impl NativePolicyOnlyMetadata {
    pub(crate) fn record_reinforcement_entry_rejected(&mut self, owner: SquadLifetime) {
        if let Some(queue) = self.scripted_queues.iter_mut()
            .find(|queue| queue.owner == owner && queue.wait_for_entry) {
            queue.claimed = true;
            queue.wait_for_entry = false;
            self.scripted_counts.entry_routes_unavailable += 1;
        }
    }

    /// Authenticate the whole plan before entering scene construction.
    /// Only initially deployed squads are eligible. Deferred reinforcements
    /// must be enrolled after their actual source deployment, not assigned
    /// commands before their physical ship identities exist.
    pub fn stage_scripted_queues(
        &mut self,
        squads: &[crate::scene_builder::NativeAuthoredSquad],
        mut plans: Vec<NativeScriptedQueuePlan>,
        deferred: &HashSet<i64>,
        with_entry_order: &HashSet<i64>,
        known_ships: &HashSet<i64>,
        known_yellow_jackets: &HashSet<i64>,
        known_player_ships: &HashSet<i64>,
        known_splitter_weapons: &HashSet<(i64, u8)>,
        known_map_objects: &HashSet<i64>,
        known_mining_asteroids: &HashSet<i64>,
        vacant_squads: &HashMap<i64, i32>,
        demolition_target: Option<(i32, i64)>,
        authored_fire_tanks: &HashSet<i64>,
        dt_seconds: f32,
        campaign: Option<CampaignDialogueSpec>,
    ) -> Result<(), &'static str> {
        if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
            return Err("scripted queue requires the source Level fixed-step duration");
        }
        if !self.authored_scripted_queues.is_empty() || !self.scripted_queues.is_empty() {
            return Err("initial mission queues were already installed");
        }
        // Pluto I starts its Honeybee's source RunCommandQueue as soon as
        // the Level is set up. The source completion delegate rebuilds the
        // same six orders forever, so express that behavior in the existing
        // native queue owner instead of retaining a Unity callback.
        if let Some(CampaignDialogueSpec::PlutoAnomaly {
            player_side, honeybee_id, ..
        }) = campaign {
            let honeybee = squads.iter().find(|squad|
                squad.side != player_side && squad.members.contains(&honeybee_id)
            ).ok_or("Pluto anomaly needs its live opposing Honeybee squad")?;
            if !plans.iter().any(|plan| plan.squad_item_id == honeybee.owner.squad_id) {
                let mut orders = Vec::with_capacity(6);
                orders.push(NativeScriptedOrder::MoveToPoint {
                    destination: Vec2::new(70.0, -30.0),
                });
                orders.extend((0..5).map(|_|
                    NativeScriptedOrder::MoveToRandom { range: 16.0 }
                ));
                plans.push(NativeScriptedQueuePlan {
                    squad_item_id: honeybee.owner.squad_id,
                    repeat: true,
                    activation: NativeScriptedActivation::Immediate,
                    orders,
                });
            }
        }
        if let Some(CampaignDialogueSpec::PlutoAnomaly {
            player_side, scout_id, withdrawal_before_report: true, ..
        }) = campaign {
            if let Some(scout) = squads.iter().find(|squad|
                squad.side == player_side && squad.members.as_slice() == [scout_id]
            ) {
                if !plans.iter().any(|plan|
                    plan.squad_item_id == scout.owner.squad_id
                ) {
                    // The campaign queue's point is resolved by the
                    // existing live south-edge exit handler when this cue
                    // fires; the placeholder is never sent to movement.
                    plans.push(NativeScriptedQueuePlan {
                        squad_item_id: scout.owner.squad_id,
                        repeat: false,
                        activation: NativeScriptedActivation::OnCampaignCue(
                            NativeMissionCue::PlutoHoneybeeSpotted,
                        ),
                        orders: vec![NativeScriptedOrder::MoveToPoint {
                            destination: Vec2::new(0.0, 0.0),
                        }],
                    });
                }
            }
        }
        if let Some(CampaignDialogueSpec::PlutoAnomaly {
            player_side, honeybee_id, gunship_id, gunship_contact_briefing, ..
        }) = campaign {
            let gunship = squads.iter().find(|squad|
                squad.side == player_side && squad.members.contains(&gunship_id)
            );
            let honeybee = squads.iter().find(|squad|
                squad.side != player_side && squad.members.contains(&honeybee_id)
            );
            if let (Some(gunship), Some(honeybee)) = (gunship, honeybee) {
                if !plans.iter().any(|plan|
                    plan.squad_item_id == gunship.owner.squad_id
                ) {
                    // The original Pluto I queues Aggressive after its
                    // Gunship briefing (or approach cue in the contact
                    // variant). The cue is the player's dialogue advance,
                    // so this order must not start when the reinforcement
                    // first enters the Level.
                    let cue = if gunship_contact_briefing {
                        NativeMissionCue::PlutoGunshipArrived
                    } else {
                        NativeMissionCue::PlutoGunshipBriefingComplete
                    };
                    plans.push(NativeScriptedQueuePlan {
                        squad_item_id: gunship.owner.squad_id,
                        repeat: false,
                        activation: NativeScriptedActivation::OnCampaignCue(cue),
                        orders: vec![NativeScriptedOrder::Aggressive {
                            enemy_squad_item_id: honeybee.owner.squad_id,
                        }],
                    });
                }
            }
        }
        let mut seen = HashSet::new();
        let mut staged = Vec::with_capacity(plans.len());
        for plan in plans {
            if plan.squad_item_id <= 0 || !seen.insert(plan.squad_item_id) ||
                plan.orders.is_empty() || plan.orders.len() > 256 ||
                plan.orders.iter().any(|order| !order.valid() ||
                    matches!(order, NativeScriptedOrder::Scouting { human_side, .. }
                        if *human_side != self.player.human_side))
            {
                return Err("invalid scripted command plan");
            }
            // A vacant campaign composition cannot own a live command.
            // Still validate plan identity and syntax above, and reject
            // unknown IDs rather than silently ignoring a bad mission.
            if vacant_squads.contains_key(&plan.squad_item_id) { continue; }
            let squad = squads.iter().find(|squad|
                squad.owner.squad_id == plan.squad_item_id
            ).ok_or("scripted commands require an initially deployed squad")?;
            if !self.player.commands.contains_key(&squad.owner) ||
                squad.members.iter().any(|id| !self.player.ships.contains_key(id))
            {
                return Err("scripted command source lacks formation or command settings");
            }
            // Source Titania I can order focused fire on a discovered
            // CanisterBomb. Unlike a demolition target, a hidden Fire
            // Tank must not be known to AI before the exact game's real
            // FireTankSpotted(object_id) cue. Preserve the existing live
            // collider targeting and point-fire command; authorize only
            // an originally authored, destructible FireTank on the
            // mission player side, gated by the same named discovery.
            for order in &plan.orders {
                let NativeScriptedOrder::BombardMapObject { target_map_object_id } =
                    order else { continue };
                let demolition = demolition_target ==
                    Some((squad.side, *target_map_object_id));
                let discovered_tank = matches!(campaign,
                    Some(CampaignDialogueSpec::TitaniaMinesweeper { player_side })
                        if player_side == squad.side) &&
                    authored_fire_tanks.contains(target_map_object_id) &&
                    matches!(plan.activation,
                        NativeScriptedActivation::OnCampaignCue(
                            NativeMissionCue::FireTankSpottedObject { object_id }
                        ) if object_id == *target_map_object_id);
                if !demolition && !discovered_tank {
                    return Err("source MapObject bombardment requires an attacking demolition side or an exact discovered Fire Tank cue");
                }
            }
            let mut target_owners = BTreeMap::new();
            for order in &plan.orders {
                if let Some((target_id, enemy)) = order.target_squad() {
                    let live_target = squads.iter().find(|target|
                        target.owner.squad_id == target_id &&
                        target.owner.level_id == squad.owner.level_id &&
                        (target.side != squad.side) == enemy &&
                        (enemy || target.owner != squad.owner)
                    );
                    // Keep the authored order and its normal target-gone
                    // handling. Only a real vacant source identity may be
                    // absent initially; unrelated targets remain invalid.
                    let vacant_target = vacant_squads.get(&target_id)
                        .is_some_and(|&side| (side != squad.side) == enemy &&
                            target_id != plan.squad_item_id);
                    if let Some(target) = live_target {
                        target_owners.insert(target_id, target.owner);
                    } else if !vacant_target {
                        return Err("scripted command needs an authenticated friendly or opposing source squad");
                    }
                }
            }
            let is_deferred = deferred.contains(&plan.squad_item_id);
            if (is_deferred && !matches!(plan.activation,
                    NativeScriptedActivation::OnDeployment |
                    NativeScriptedActivation::OnArrival |
                    NativeScriptedActivation::OnCampaignCue(_) |
                    NativeScriptedActivation::OnShipDestroyed(_) |
                    NativeScriptedActivation::OnShipDamaged(_) |
                    NativeScriptedActivation::OnShipExtracted(_) |
                    NativeScriptedActivation::OnShipWarped(_) |
                    NativeScriptedActivation::OnMapObjectDestroyed(_) |
                    NativeScriptedActivation::OnMiningAsteroidDepleted(_))) ||
                (!is_deferred && matches!(plan.activation,
                    NativeScriptedActivation::OnDeployment |
                    NativeScriptedActivation::OnArrival)) {
                return Err("deferred scripted squads require a deployment, arrival or campaign cue gate");
            }
            if matches!(plan.activation, NativeScriptedActivation::OnArrival) &&
                !with_entry_order.contains(&plan.squad_item_id) {
                return Err("on_arrival requires a deferred squad with a real entry movement");
            }
            let required_event = match plan.activation {
                NativeScriptedActivation::OnCampaignCue(cue) => {
                    let event = NativeMissionEvent::CampaignCue(cue);
                    let cue_source_is_authentic = match cue {
                        NativeMissionCue::PlutoEvacuationYellowJacketHitBy {
                            ship_id, target_id,
                        } => known_yellow_jackets.contains(&ship_id) &&
                            known_player_ships.contains(&target_id),
                        NativeMissionCue::PlutoEvacuationSplitterShotBy {
                            ship_id, slot,
                        } => known_splitter_weapons.contains(&(ship_id, slot)),
                        _ => true,
                    };
                    if !cue_source_is_authentic || !event.valid_for(campaign,
                        |id| known_ships.contains(&id),
                        |id| authored_fire_tanks.contains(&id), |_| false) {
                        return Err("scripted campaign cue is not available in this Level");
                    }
                    Some(event)
                }
                NativeScriptedActivation::OnShipDestroyed(ship_id) => {
                    let event = NativeMissionEvent::ShipDestroyed(ship_id);
                    if !event.valid_for(campaign,
                        |id| known_ships.contains(&id), |_| false, |_| false) {
                        return Err("scripted ship-death trigger needs an authored source ship");
                    }
                    Some(event)
                }
                NativeScriptedActivation::OnShipDamaged(ship_id) => {
                    let event = NativeMissionEvent::ShipDamaged(ship_id);
                    if !event.valid_for(campaign,
                        |id| known_ships.contains(&id), |_| false, |_| false)
                    {
                        return Err("scripted damage trigger needs an authored source ship");
                    }
                    Some(event)
                }
                NativeScriptedActivation::OnShipExtracted(ship_id) |
                NativeScriptedActivation::OnShipWarped(ship_id) => {
                    let event = if matches!(plan.activation,
                        NativeScriptedActivation::OnShipExtracted(_))
                    {
                        NativeMissionEvent::ShipExtracted(ship_id)
                    } else { NativeMissionEvent::ShipWarped(ship_id) };
                    if !event.valid_for(campaign,
                        |id| known_ships.contains(&id), |_| false, |_| false)
                    {
                        return Err("scripted ship-exit trigger needs a physical source ship");
                    }
                    Some(event)
                }
                NativeScriptedActivation::OnMapObjectDestroyed(object_id) => {
                    let event = NativeMissionEvent::MapObjectDestroyed(object_id);
                    if !event.valid_for(campaign, |_| false,
                        |id| known_map_objects.contains(&id), |_| false)
                    {
                        return Err("scripted MapObject trigger needs a live physical source object");
                    }
                    Some(event)
                }
                NativeScriptedActivation::OnMiningAsteroidDepleted(asteroid_id) => {
                    let event = NativeMissionEvent::MiningAsteroidDepleted(asteroid_id);
                    if !event.valid_for(campaign, |_| false, |_| false,
                        |id| known_mining_asteroids.contains(&id))
                    {
                        return Err("scripted ore-depletion trigger needs a live source mining asteroid");
                    }
                    Some(event)
                }
                _ => None,
            };
            let ready_tick = match plan.activation {
                NativeScriptedActivation::Immediate |
                NativeScriptedActivation::OnDeployment |
                NativeScriptedActivation::OnArrival |
                NativeScriptedActivation::OnCampaignCue(_) |
                NativeScriptedActivation::OnShipDestroyed(_) |
                NativeScriptedActivation::OnShipDamaged(_) |
                NativeScriptedActivation::OnShipExtracted(_) |
                NativeScriptedActivation::OnShipWarped(_) |
                NativeScriptedActivation::OnMapObjectDestroyed(_) |
                NativeScriptedActivation::OnMiningAsteroidDepleted(_) => 1,
                NativeScriptedActivation::AfterSeconds(seconds) => {
                    let tick = (f64::from(seconds) / f64::from(dt_seconds)).floor() + 1.0;
                    if !seconds.is_finite() || seconds <= 0.0 ||
                        !tick.is_finite() || tick >= u64::MAX as f64 {
                        return Err("scripted after_seconds must be finite, positive and representable");
                    }
                    tick as u64
                }
            };
            staged.push(NativeScriptedQueueState {
                owner: squad.owner, orders: plan.orders, target_owners,
                cursor: 0, repeat: plan.repeat, ready_tick,
                on_deployment: is_deferred,
                wait_for_entry: matches!(plan.activation, NativeScriptedActivation::OnArrival),
                required_event, event_armed: required_event.is_none(),
                claimed: matches!(plan.activation, NativeScriptedActivation::Immediate),
            });
        }
        // NativeAuthoredLevel.squads is the source's actual Level.State.Squads
        // registration order. Preserve it across independent queue pulses.
        staged.sort_by_key(|state| squads.iter()
            .position(|squad| squad.owner == state.owner)
            .expect("validated live authored squad"));
        self.scripted_retry_ticks =
            (1.0_f64 / f64::from(dt_seconds)).ceil().max(1.0) as u64;
        // A completed queue can leave the live list before an older save is loaded.
        self.authored_scripted_queues = staged.iter()
            .map(|state| (state.owner, state.clone()))
            .collect();
        self.scripted_queues = staged;
        Ok(())
    }

    /// Called by an authentic native mission trigger after its squad has
    /// actually joined the canonical roster. Unlike a static Level-config
    /// plan, this can arm a scripted sequence after dialogue, reinforcements
    /// or any other Level-owned event. It never invents trigger conditions,
    /// moves ships early, or cancels the command already running.
    ///
    /// The owner is resolved from a current SquadLifetime, not a hotkey or
    /// stale pooled squad object. The first order starts at the next native
    /// completed fixed-tick boundary through advance_source_scripted.
    pub fn enqueue_live_scripted_queue(
        &mut self,
        roster: &NativeSquadRoster,
        plan: NativeScriptedQueuePlan,
    ) -> Result<(), &'static str> {
        self.enqueue_live_scripted_queue_authorized(roster, plan, &HashSet::new())
    }

    /// Variant for authentic campaign callbacks that can authorize the same
    /// MapObject bombardment orders as an initially staged mission queue.
    /// The target must be live in CombatWorld and either be this mission's
    /// authored demolition target or an exact FireTank discovery cue from
    /// the current completed tick. This preserves the source campaign's
    /// authored knowledge boundary for queues added after Level staging.
    pub fn enqueue_live_scripted_queue_with_map_objects(
        &mut self,
        roster: &NativeSquadRoster,
        world: &CombatWorld,
        events: &NativeLevelEventProcessor,
        completed_tick: u64,
        campaign: Option<CampaignDialogueSpec>,
        authored_fire_tanks: &HashSet<i64>,
        demolition_target: Option<(i32, i64)>,
        plan: NativeScriptedQueuePlan,
    ) -> Result<(), &'static str> {
        let owner = roster.source_order().iter().copied()
            .find(|owner| owner.squad_id == plan.squad_item_id)
            .ok_or("live scripted queue requires a registered source squad")?;
        let squad = roster.get(owner).ok_or("missing scripted source squad")?;
        let mut authorized = HashSet::new();
        for order in &plan.orders {
            let NativeScriptedOrder::BombardMapObject { target_map_object_id } = order
                else { continue };
            let target = *target_map_object_id;
            world.map_object_aim_point(target)
                .ok_or("live scripted MapObject target is no longer available")?;
            let demolition = demolition_target == Some((squad.side, target));
            let spotted_fire_tank = authored_fire_tanks.contains(&target) &&
                matches!(campaign,
                    Some(CampaignDialogueSpec::TitaniaMinesweeper { player_side })
                        if player_side == squad.side) &&
                NativeMissionEvent::CampaignCue(
                    NativeMissionCue::FireTankSpottedObject { object_id: target },
                ).valid_for(campaign, |_| false,
                    |id| authored_fire_tanks.contains(&id), |_| false) &&
                events.campaign_cue_fired(completed_tick, |cue|
                    NativeMissionCue::FireTankSpottedObject { object_id: target }
                        .matches(cue));
            if !demolition && !spotted_fire_tank {
                return Err("live scripted MapObject target lacks an authored demolition or exact discovery authorization");
            }
            authorized.insert(target);
        }
        self.enqueue_live_scripted_queue_authorized(roster, plan, &authorized)
    }

    fn enqueue_live_scripted_queue_authorized(
        &mut self,
        roster: &NativeSquadRoster,
        plan: NativeScriptedQueuePlan,
        authorized_map_objects: &HashSet<i64>,
    ) -> Result<(), &'static str> {
        if plan.squad_item_id <= 0 || plan.orders.is_empty() ||
            plan.orders.len() > 256 || plan.orders.iter().any(|order| !order.valid() ||
                matches!(order, NativeScriptedOrder::Scouting { human_side, .. }
                    if *human_side != self.player.human_side)) ||
            !matches!(plan.activation, NativeScriptedActivation::Immediate) {
            return Err("invalid live scripted command plan");
        }
        let owner = roster.source_order().iter().copied()
            .find(|owner| owner.squad_id == plan.squad_item_id)
            .ok_or("live scripted queue requires a registered source squad")?;
        let squad = roster.get(owner).ok_or("missing scripted source squad")?;
        if self.scripted_queues.iter().any(|queue| queue.owner == owner) {
            return Err("a scripted queue already owns this squad");
        }
        if !self.player.commands.contains_key(&owner) ||
            squad.members.iter().any(|id| !self.player.ships.contains_key(id))
        {
            return Err("live scripted command source lacks formation or settings");
        }
        if plan.orders.iter().any(|order|
            matches!(order, NativeScriptedOrder::BombardMapObject {
                target_map_object_id,
            } if !authorized_map_objects.contains(target_map_object_id)))
        {
            return Err("live scripted MapObject bombardment requires physical target authorization");
        }
        let mut target_owners = BTreeMap::new();
        for order in &plan.orders {
            if let Some((target_id, enemy)) = order.target_squad() {
                let target = roster.source_order().iter().copied().find(|target_owner|
                    target_owner.level_id == owner.level_id &&
                    target_owner.squad_id == target_id &&
                    (enemy || *target_owner != owner) &&
                    roster.get(*target_owner).is_some_and(|target|
                        (target.side != squad.side) == enemy)
                ).ok_or("live scripted command needs a real friendly or opposing squad")?;
                target_owners.insert(target_id, target);
            }
        }
        // Insertion is in actual Level.State.Squads order, not numeric ID
        // order or whichever mission trigger happened to fire first.
        let source_order = roster.source_order();
        let destination = source_order.iter().position(|candidate| *candidate == owner)
            .expect("registered source owner");
        let insert_at = self.scripted_queues.partition_point(|queue|
            source_order.iter().position(|candidate| *candidate == queue.owner)
                .is_some_and(|index| index < destination)
        );
        self.scripted_queues.insert(insert_at, NativeScriptedQueueState {
            owner, orders: plan.orders, target_owners, cursor: 0, repeat: plan.repeat,
            ready_tick: 1, on_deployment: false, wait_for_entry: false,
            required_event: None, event_armed: true, claimed: true,
        });
        Ok(())
    }

    /// Unity Queen.CreateMinionSquad adds each autonomous YellowJacket wave
    /// to the ordinary game command list. The authored standalone game's
    /// scripted-command director is that list when HiveMind is disabled.
    /// Do not steal authority from a player, network strategy or the
    /// MA-POCA controller; they operate the SAME physical minion roster.
    ///
    /// Called only for QueenMinionCreated, after the canonical roster
    /// registered the new squad and its real formation/command source has
    /// been installed. A subsequent QueenMinionAdded never adds a duplicate.
    pub(super) fn enqueue_game_queen_minion(
        &mut self, world: &CombatWorld, child: SquadLifetime,
        queen_id: i64, minion_id: i64,
    ) -> Result<(), GameCommandError> {
        let player = self.player.squads.get(&child)
            .ok_or(GameCommandError::InvalidSquad)?;
        let side = world.ship(minion_id)
            .ok_or(GameCommandError::MissingCombatSnapshot)?.side;
        // The other faction's learner does not own this minion. Mirror the
        // side-specific policy admission gate exactly, so neither the
        // scripted director nor policy inference competes for the ship.
        if player.user_controlled || self.hivemind_active == Some(true) ||
            self.queen_policy_controller(
                world, queen_id, side, false,
            ).is_some()
        {
            return Ok(());
        }
        if !self.player.commands.contains_key(&child) ||
            self.scripted_queues.iter().any(|queue| queue.owner == child)
        {
            return Err(GameCommandError::MissingCombatSnapshot);
        }
        // Newly registered Queen squads are appended to the source's
        // Level.State.Squads order. The scripted queue uses that same order.
        // BombingNearest invokes the original special-weapon command and
        // reselects a living enemy only when that command ends. An absent
        // target uses the existing one-second script retry cadence.
        self.scripted_queues.push(NativeScriptedQueueState {
            owner: child, orders: vec![NativeScriptedOrder::BombingNearest],
            target_owners: BTreeMap::new(),
            cursor: 0, repeat: true, ready_tick: 1,
            on_deployment: false, wait_for_entry: false,
            required_event: None, event_armed: true, claimed: true,
        });
        self.scripted_counts.queen_minion_scripted_queues_created += 1;
        Ok(())
    }

    pub(super) fn current_scripted_queue_measurements(
        &self, tick: u64, events: &NativeLevelEventProcessor,
    ) -> bees_gameplay::level_rules::NativeScriptedQueueMeasurements {
        let roster = events.roster();
        let mut counts = self.scripted_counts;
        counts.active_queues = self.scripted_queues.len();
        for state in &self.scripted_queues {
            counts.pending_orders += state.orders.len().saturating_sub(state.cursor);
            if !state.event_armed {
                match state.required_event {
                    Some(NativeMissionEvent::CampaignCue(_)) =>
                        counts.waiting_for_campaign_cue += 1,
                    Some(NativeMissionEvent::ShipDestroyed(_)) =>
                        counts.waiting_for_ship_death += 1,
                    Some(NativeMissionEvent::ShipDamaged(_)) =>
                        counts.waiting_for_ship_damage += 1,
                    Some(NativeMissionEvent::ShipExtracted(_) |
                        NativeMissionEvent::ShipWarped(_)) =>
                        counts.waiting_for_ship_exit += 1,
                    Some(NativeMissionEvent::MapObjectDestroyed(_)) =>
                        counts.waiting_for_map_object_destruction += 1,
                    Some(NativeMissionEvent::MiningAsteroidDepleted(_)) =>
                        counts.waiting_for_mining_asteroid_depletion += 1,
                    None => unreachable!("ungated queue has no source event"),
                }
            } else if roster.get(state.owner).is_none() {
                counts.waiting_for_deployment += 1;
            } else if tick < state.ready_tick {
                counts.waiting_for_start_time += 1;
            } else if state.wait_for_entry {
                counts.waiting_for_arrival += 1;
            } else if events.commands().current_selection(state.owner)
                .is_some_and(|selection| matches!(selection.origin(),
                    NativeCommandOrigin::Local(identity)
                        if identity.source == NativeLocalCommandSource::Scripted
                )) {
                counts.executing_queues += 1;
            } else if state.orders.get(state.cursor)
                .and_then(NativeScriptedOrder::target_squad)
                .and_then(|(id, _)| state.target_owners.get(&id))
                .is_some_and(|&target| roster.get(target).is_none() &&
                    self.reinforcements.iter().any(|wave| wave.contains_squad(target)))
            {
                counts.waiting_for_target_deployment += 1;
            } else {
                counts.ready_queues += 1;
            }
        }
        counts
    }

    /// Dynamic AI commands are the sole owners of their retry cadence.
    /// Keep pending script sequences and physical command timers untouched:
    /// a ready tick is used only after this queue has exhausted its orders.
    fn defer_dynamic_retry(&mut self, index: usize, completed_tick: u64) {
        let state = &mut self.scripted_queues[index];
        if state.repeat && state.cursor == state.orders.len() {
            state.ready_tick = completed_tick.saturating_add(self.scripted_retry_ticks);
            self.scripted_counts.dynamic_order_retries += 1;
        }
    }

    pub(super) fn advance_source_scripted(
        &mut self, world: &mut CombatWorld,
        events: &mut NativeLevelEventProcessor, random: &mut RandomStream,
        completed_tick: u64,
        withdrawing_pluto_scout: Option<(i64, bool)>,
    ) -> Result<u64, NativeLevelEventError> {
        if self.scripted_queues.is_empty() { return Ok(0); }
        let mut started = 0;
        let mut index = 0;
        // No physical step occurs while source orders are activated. Cache
        // real sprite-AABB centers once only if a nearest-enemy command is
        // due, then reuse them across all squads in this fixed-tick pulse.
        let mut centers_ready = false;
        while index < self.scripted_queues.len() {
            let owner = self.scripted_queues[index].owner;
            if !self.scripted_queues[index].event_armed {
                let expected = self.scripted_queues[index].required_event
                    .expect("unarmed queues always wait for a source event");
                if expected.fired(completed_tick, world, events) {
                    // Latch the authentic event before checking deployment:
                    // a ship can die before a reserved squad arrives.
                    self.scripted_queues[index].event_armed = true;
                } else {
                    index += 1;
                    continue;
                }
            }
            if events.roster().get(owner).is_none() {
                if self.scripted_queues[index].on_deployment {
                    // The source squad is still in a pending wave; no
                    // physical ships or command lifetime exist yet.
                    index += 1;
                    continue;
                }
                self.scripted_queues.remove(index);
                self.scripted_counts.queues_cancelled += 1;
                continue;
            }
            self.scripted_queues[index].on_deployment = false;
            if completed_tick < self.scripted_queues[index].ready_tick {
                index += 1;
                continue;
            }
            if self.scripted_queues[index].wait_for_entry {
                // Deployment starts an actual physical entry move. Claim
                // command authority now, but do not replace the movement
                // until the source formation arrives.
                self.scripted_queues[index].claimed = true;
                let squad = events.roster().get(owner)
                    .ok_or(NativeLevelEventError::Commands(GameCommandError::InvalidSquad))?;
                let mut pending = false;
                let mut unavailable = false;
                for &ship_id in &squad.members {
                    if world.ship_body(ship_id).is_none() {
                        return Err(NativeLevelEventError::Commands(
                            GameCommandError::InvalidSquad,
                        ));
                    }
                    pending |= world.ship_has_pending_game_destination(ship_id);
                    unavailable |= world.ship_game_route_unavailable(ship_id);
                }
                if pending {
                    index += 1;
                    continue;
                }
                // Source point-command finalization releases the next
                // script even if the completed entry was unreachable.
                if unavailable {
                    self.scripted_counts.entry_routes_unavailable += 1;
                } else {
                    self.scripted_counts.entry_arrivals += 1;
                }
                self.scripted_queues[index].wait_for_entry = false;
            }
            // The gate has fired for this registered squad. Source
            // RunCommandQueue takes ownership at the trigger boundary,
            // even if a prior HiveMind command is still running.
            self.scripted_queues[index].claimed = true;
            let script_running = events.commands().current_selection(owner)
                .is_some_and(|selection| matches!(selection.origin(),
                    NativeCommandOrigin::Local(identity)
                    if identity.source == NativeLocalCommandSource::Scripted
                ));
            if script_running {
                // Our previous order still owns this command's timer.
                index += 1;
                continue;
            }
            let state = &self.scripted_queues[index];
            if state.cursor == state.orders.len() {
                if !state.repeat {
                    self.scripted_queues.remove(index);
                    self.scripted_counts.queues_completed += 1;
                    continue;
                }
                self.scripted_queues[index].cursor = 0;
                self.scripted_counts.queues_repeated += 1;
            }
            let order = self.scripted_queues[index].orders[
                self.scripted_queues[index].cursor
            ].clone();
            if let NativeScriptedOrder::BombardMapObject { target_map_object_id } = &order {
                if world.map_object_aim_point(*target_map_object_id).is_none() {
                    self.scripted_queues[index].cursor += 1;
                    self.scripted_counts.orders_skipped_target_gone += 1;
                    index += 1;
                    continue;
                }
            }
            let source = *self.player.commands.get(&owner)
                .ok_or(NativeLevelEventError::Commands(GameCommandError::MissingCombatSnapshot))?;
            // Every prepared target is re-resolved against the current
            // roster lifetime. A destroyed squad cannot be replaced by an
            // unrelated new squad with the same hotkey or source item ID.
            let linked_target = if order.targets_nearest_enemy() {
                let roster = events.roster();
                let own_side = roster.get(owner)
                    .ok_or(NativeLevelEventError::Commands(GameCommandError::InvalidSquad))?
                    .side;
                if !centers_ready {
                    self.scripted_centers.clear();
                    self.scripted_center_by_owner.clear();
                    for &candidate in roster.source_order() {
                        let Some(target) = roster.get(candidate) else { continue };
                        if target.members.is_empty() { continue; }
                        let center = self.command_center(world, roster, candidate)
                            .map_err(NativeLevelEventError::Commands)?;
                        if !center.is_finite() {
                            return Err(NativeLevelEventError::Commands(
                                GameCommandError::InvalidEnemy,
                            ));
                        }
                        self.scripted_center_by_owner.insert(candidate, center);
                        self.scripted_centers.push((candidate, target.side, center));
                    }
                    // Sort once for all orders on this tick. The
                    // lower-bound search below cannot alter source tie
                    // ordering, and keeps dense native AI battles from
                    // comparing every opposing squad against every caller.
                    self.scripted_centers.sort_unstable_by(|a, b|
                        a.2.x.total_cmp(&b.2.x)
                            .then_with(|| a.0.squad_id.cmp(&b.0.squad_id))
                    );
                    self.scripted_counts.nearest_enemy_centers_sampled +=
                        self.scripted_centers.len() as u64;
                    centers_ready = true;
                }
                let own_center = self.scripted_center_by_owner.get(&owner)
                    .copied()
                    .ok_or(NativeLevelEventError::Commands(GameCommandError::InvalidSquad))?;
                let (nearest, inspected) = nearest_scripted_enemy(
                    &self.scripted_centers, owner, own_side, own_center,
                ).map_err(NativeLevelEventError::Commands)?;
                self.scripted_counts.nearest_enemy_resolutions += 1;
                self.scripted_counts.nearest_enemy_candidates_scanned += inspected;
                let Some(target) = nearest else {
                    self.scripted_queues[index].cursor += 1;
                    self.scripted_counts.orders_skipped_target_gone += 1;
                    // A faction with queued enemy reinforcements must wait,
                    // not scan the same empty roster fifty times per second.
                    self.defer_dynamic_retry(index, completed_tick);
                    index += 1;
                    continue;
                };
                Some(target)
            } else if let Some((item_id, enemy_side)) = order.target_squad() {
                let own_side = events.roster().get(owner)
                    .ok_or(NativeLevelEventError::Commands(GameCommandError::InvalidSquad))?
                    .side;
                let target = self.scripted_queues[index].target_owners.get(&item_id).copied();
                if target.is_some_and(|target| events.roster().get(target).is_none() &&
                    self.reinforcements.iter().any(|wave| wave.contains_squad(target)))
                {
                    index += 1;
                    continue;
                }
                let Some(target) = target.filter(|target|
                    (enemy_side || *target != owner) &&
                    events.roster().get(*target).is_some_and(|entry|
                        (entry.side != own_side) == enemy_side && !entry.members.is_empty()))
                else {
                    // A prepared Guard or enemy order whose actual target
                    // retired completes without inventing a substitute.
                    self.scripted_queues[index].cursor += 1;
                    self.scripted_counts.orders_skipped_target_gone += 1;
                    index += 1;
                    continue;
                };
                Some(target)
            } else { None };
            let enemy = if matches!(&order,
                NativeScriptedOrder::Aggressive { .. } |
                NativeScriptedOrder::AggressiveNearest |
                NativeScriptedOrder::TargetNearestEnemy |
                NativeScriptedOrder::RetreatNearest |
                NativeScriptedOrder::BombingNearest |
                NativeScriptedOrder::ChargeNearest |
                NativeScriptedOrder::CircleNearest |
                NativeScriptedOrder::RightSwipeNearest |
                NativeScriptedOrder::LeftSwipeNearest |
                NativeScriptedOrder::InAndOutNearest |
                NativeScriptedOrder::TargetEnemy { .. } |
                NativeScriptedOrder::Retreat { .. } |
                NativeScriptedOrder::CircleSquad { .. } |
                NativeScriptedOrder::RightSwipe { .. } |
                NativeScriptedOrder::LeftSwipe { .. } |
                NativeScriptedOrder::InAndOut { .. } |
                NativeScriptedOrder::BombingRun { .. } |
                NativeScriptedOrder::Charge { .. }
            ) {
                let target = linked_target.expect("validated enemy target");
                let enemy = self.live_enemy(world, events.roster(), owner, target)
                    .map_err(NativeLevelEventError::Commands)?;
                if matches!(&order,
                    NativeScriptedOrder::Aggressive { .. } |
                    NativeScriptedOrder::AggressiveNearest |
                    NativeScriptedOrder::TargetNearestEnemy |
                    NativeScriptedOrder::TargetEnemy { .. }
                ) {
                    // Ordinary attack and specialized bombers have
                    // different authored weapon eligibility requirements.
                    self.live_aggressive_snapshot(
                        world, events.roster(), owner, target, NativeAggressiveSnapshotPhase::Approach,
                    ).map_err(NativeLevelEventError::Commands)?;
                }
                Some(enemy)
            } else { None };
            let mut bomb_weapons = Vec::new();
            let mut bomb_enemies = Vec::new();
            let carrier = if matches!(&order,
                NativeScriptedOrder::BombingRun { .. } |
                NativeScriptedOrder::BombingNearest |
                NativeScriptedOrder::Charge { .. } |
                NativeScriptedOrder::ChargeNearest
            ) {
                Some(self.collect_bomb_activation(
                    world, events.roster(), owner,
                    linked_target.expect("validated specialist target"),
                    &mut bomb_weapons, &mut bomb_enemies,
                ).map_err(NativeLevelEventError::Commands)?)
            } else { None };
            let squad = events.roster().get(owner)
                .ok_or(NativeLevelEventError::Commands(GameCommandError::InvalidSquad))?;
            let scout_exit = if let Some((scout, alarm_active)) = withdrawing_pluto_scout
                .filter(|&(scout, _)| squad.members.as_slice() == [scout] &&
                    matches!(&order, NativeScriptedOrder::MoveToPoint { .. }) &&
                    self.scripted_queues[index].required_event ==
                        Some(NativeMissionEvent::CampaignCue(NativeMissionCue::PlutoHoneybeeSpotted)))
            {
                if alarm_active {
                    index += 1;
                    continue;
                }
                Some(world.scripted_south_exit_destination(scout)
                    .ok_or(NativeLevelEventError::Commands(GameCommandError::InvalidSquad))?)
            } else { None };
            let formation = SquadFormationOptions {
                map_bounds: self.bounds, has_obstacles: self.player.has_obstacles,
                can_override_bounds: scout_exit.is_some(),
            };
            let scouting = if let NativeScriptedOrder::Scouting {
                max_sight, human_side,
            } = &order {
                Some(NativeScoutingContext {
                    max_sight: *max_sight, human_side: *human_side,
                })
            } else { None };
            let order_view = native_squad_order_from_catalog(
                world, squad, &self.ship_catalog, formation, enemy, scouting,
                |id| self.player.ships.get(&id).map(|source| source.offset),
                |id| self.player.ships.get(&id).map(|source| source.clearance),
                &mut self.scripted_members,
            ).map_err(NativeLevelEventError::Commands)?;
            // Refresh the same authoritative clearance used by normal
            // player/AI commands, once for all scripted activations on this
            // tick. Empty native arenas retain their already-initialized
            // static grid; a present static collider may have moved/died.
            if started == 0 {
                let rebuild_static =
                    world.static_navigation_needs_refresh(&self.navigation);
                world.refresh_world_navigation(
                    &mut self.navigation, rebuild_static, self.activate_collision_asteroids,
                ).map_err(|error| NativeLevelEventError::Commands(
                    GameCommandError::World(error),
                ))?;
            }
            // Guard's explicit target must be located in the current
            // Level.State.Squads order with its real command/guard relation,
            // exactly as the ordinary player/HiveMind Guard implementation.
            // Non-Guard scripted commands skip this projection entirely.
            self.scripted_friendlies.clear();
            if matches!(&order,
                NativeScriptedOrder::Guard { .. } |
                NativeScriptedOrder::ClosestFriendly
            ) {
                collect_live_friendlies_from_catalog(
                    world, events.roster(), &self.ship_catalog,
                    events.roster().source_order(),
                    |candidate| Ok(events.commands()
                        .current_kind_and_guarded_target(candidate)),
                    &mut self.scripted_friendlies,
                ).map_err(NativeLevelEventError::Commands)?;
            }
            let bombing = carrier.map(|is_carrier_squad| NativeLocalBombingTargets {
                enemy_owner: linked_target.expect("validated specialist target"),
                weapons: &bomb_weapons, enemies: &bomb_enemies,
                is_carrier_squad,
            });
            let result = events.activate_local_command(
                completed_tick, world, &self.navigation, random, order_view,
                &self.scripted_friendlies,
                source.settings, NativeLocalCommandSource::Scripted,
                scout_exit.map_or_else(|| order.action(linked_target),
                    |destination| NativeLocalCommandAction::MoveToPoint { destination }),
                source.shooting, bombing,
            )?;
            match result {
                Activation::Applied { .. } => {
                    self.scripted_queues[index].cursor += 1;
                    self.scripted_counts.commands_started += 1;
                    match order {
                        NativeScriptedOrder::TargetNearestEnemy =>
                            self.scripted_counts.target_nearest_commands_started += 1,
                        NativeScriptedOrder::RetreatNearest =>
                            self.scripted_counts.retreat_nearest_commands_started += 1,
                        NativeScriptedOrder::FullRetreatNearest =>
                            self.scripted_counts.full_retreat_nearest_commands_started += 1,
                        NativeScriptedOrder::MiningNearest =>
                            self.scripted_counts.mining_nearest_commands_started += 1,
                        NativeScriptedOrder::HealAvailable =>
                            self.scripted_counts.healing_available_commands_started += 1,
                        NativeScriptedOrder::BombingNearest =>
                            self.scripted_counts.bombing_nearest_commands_started += 1,
                        NativeScriptedOrder::ChargeNearest =>
                            self.scripted_counts.charge_nearest_commands_started += 1,
                        NativeScriptedOrder::Scouting { .. } =>
                            self.scripted_counts.scouting_commands_started += 1,
                        NativeScriptedOrder::BombardMapObject { .. } =>
                            self.scripted_counts.bombard_map_object_commands_started += 1,
                        NativeScriptedOrder::CircleNearest =>
                            self.scripted_counts.circle_nearest_commands_started += 1,
                        NativeScriptedOrder::RightSwipeNearest |
                        NativeScriptedOrder::LeftSwipeNearest =>
                            self.scripted_counts.swipe_nearest_commands_started += 1,
                        NativeScriptedOrder::InAndOutNearest =>
                            self.scripted_counts.in_and_out_nearest_commands_started += 1,
                        _ => {}
                    }
                    started += 1;
                }
                Activation::Unavailable(_) => {
                    // The actual mining resource, healing slot, warp gate,
                    // squad or other source target may be unavailable. Never
                    // fabricate a command or alter the physical world.
                    self.scripted_queues[index].cursor += 1;
                    self.scripted_counts.orders_skipped_unavailable += 1;
                    if order.targets_nearest_enemy() || matches!(order,
                        NativeScriptedOrder::MiningNearest |
                        NativeScriptedOrder::HealAvailable
                    ) {
                        // Resource-starved, healthy or targetless queues
                        // cannot spin on every fixed step. Heal in a
                        // multi-order combat script still falls through to
                        // the actual attack on the next fixed step.
                        self.defer_dynamic_retry(index, completed_tick);
                    }
                }
                _ => return Err(NativeLevelEventError::Commands(
                    GameCommandError::MissingCombatSnapshot,
                )),
            }
            index += 1;
        }
        Ok(started)
    }
}
