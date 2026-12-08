//! Unity SwipeSquad (RightSwipe/LeftSwipe) movement and timer phases.
//! Per-weapon shooting remains CombatWorld-owned; target ranking and squad
//! movement use shared native gameplay rather than a training-only model.

use std::f32::consts::{FRAC_PI_4, FRAC_PI_2, PI};

use bees_hivemind::dispatch::LocalCommandKind;
use super::NativeCommandSelection;
use bees_hivemind::session::SquadLifetime;
use bees_sim::combat_world::CombatWorld;
use bees_sim::geometry::Vec2;
use bees_sim::navigation_runtime::NavigationRuntime;
use bees_sim::simulation::RandomStream;
use bees_sim::squad_movement::{
    issue_squad_move, SquadFormationMember, SquadFormationOptions,
};

use crate::squads::NativeSquadRoster;
use super::targeting::{NativeAttackTarget, NativeTargetApproach};
use super::{
    assemble_circle_snapshot_from_live_weapons,
    CommandFinishCause, GameCommandError,
    NativeEnemyTargetStats, NativeSquadOrder,
};

/// Fresh Unity Squad/Ship metrics for SwipeSquadTimer and InAndOutTimer.
/// Candidate stats come from the original live EnemySquad in GetShips order.
/// The Level
/// uses each real Weapon.IsShipValidTarget to compute the same squad-level
/// range condition as CircleSquad. Candidate stats are needed only while
/// approaching: subsequent swipe/arrival polls can leave them empty.
pub struct NativeSwipeCommandSnapshot {
    pub enemy_owner: SquadLifetime,
    pub enemy_alive: bool,
    pub squad_center: Vec2,
    pub enemy_center: Vec2,
    pub own_max_range: f32,
    pub enemy_max_range: f32,
    pub every_member_has_target_in_range: bool,
    pub candidates: Vec<NativeEnemyTargetStats>,
}

impl NativeSwipeCommandSnapshot {
    pub(super) fn valid_for_combat(&self) -> bool {
        self.enemy_owner.valid() && self.squad_center.is_finite() &&
        self.enemy_center.is_finite() && self.own_max_range.is_finite() &&
        self.own_max_range >= 0.0 && self.enemy_max_range.is_finite() &&
        self.enemy_max_range >= 0.0
    }
}

/// Assemble SwipeSquad's shared range predicate from the same real
/// Ship.IsShipWithinRange logic as CircleSquad, without a duplicate
/// implementation or a center-distance approximation. Remaining metrics
/// come from the current authored Level and FleetShip, not copied physics.
pub fn assemble_swipe_snapshot_from_live_weapons(
    world: &mut CombatWorld,
    roster: &NativeSquadRoster,
    owner: SquadLifetime,
    enemy_owner: SquadLifetime,
    squad_center: Vec2,
    enemy_center: Vec2,
    enemy_max_range: f32,
    candidates: Vec<NativeEnemyTargetStats>,
    ship_max_range: impl FnMut(&CombatWorld, i64) -> Result<f32, GameCommandError>,
    weapon_valid_target: impl FnMut(&mut CombatWorld, i64, i64)
        -> Result<bool, GameCommandError>,
) -> Result<NativeSwipeCommandSnapshot, GameCommandError> {
    let common = assemble_circle_snapshot_from_live_weapons(
        world, roster, owner, enemy_owner, squad_center, enemy_center,
        ship_max_range, weapon_valid_target,
    )?;
    if !enemy_max_range.is_finite() || enemy_max_range < 0.0 {
        return Err(GameCommandError::InvalidCombatSnapshot);
    }
    Ok(NativeSwipeCommandSnapshot {
        enemy_owner,
        enemy_alive: common.enemy_alive,
        squad_center: common.squad_center,
        enemy_center: common.enemy_center,
        own_max_range: common.own_max_range,
        enemy_max_range,
        every_member_has_target_in_range:
            common.every_member_has_target_in_range,
        candidates,
    })
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct SwipeRun {
    target: NativeAttackTarget,
    kind: LocalCommandKind,
    pub(super) members: Vec<SquadFormationMember>,
    formation: SquadFormationOptions,
    reached_enemy: bool,
    swipe_destination: Vec2,
    #[serde(default)]
    swipe_order_rejected: bool,
    approach: NativeTargetApproach,
}

impl SwipeRun {
    pub(super) fn restore_imported(
        world: &CombatWorld,
        squad: NativeSquadOrder<'_>,
        kind: LocalCommandKind,
        reached_enemy: bool,
        destination: Vec2,
        target_original_queue: Vec<i64>,
        target_pending_queue: Vec<i64>,
        retained_targets: Vec<(i64, i64)>,
    ) -> Result<Self, GameCommandError> {
        if !matches!(kind, LocalCommandKind::RightSwipe | LocalCommandKind::LeftSwipe) ||
            !destination.is_finite() || (!reached_enemy && destination != Vec2::ZERO) ||
            !squad.formation.valid() {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = squad.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        for member in squad.members {
            world.validate_ship_game_order(member.ship_id)?;
        }
        Ok(Self {
            target: NativeAttackTarget::new(enemy.owner),
            kind,
            members: squad.members.to_vec(),
            formation: squad.formation,
            reached_enemy,
            swipe_destination: destination,
            swipe_order_rejected: false,
            approach: NativeTargetApproach::from_source_state(
                target_original_queue, target_pending_queue, retained_targets,
            )?,
        })
    }

    pub(super) fn valid_recovery(&self, expected: LocalCommandKind) -> bool {
        self.kind == expected && self.formation.valid() &&
            self.swipe_destination.is_finite()
    }

    pub(super) fn start(
        world: &CombatWorld,
        squad: NativeSquadOrder<'_>,
        kind: LocalCommandKind,
    ) -> Result<Option<Self>, GameCommandError> {
        if !matches!(kind, LocalCommandKind::RightSwipe |
            LocalCommandKind::LeftSwipe) {
            return Err(GameCommandError::InvalidSettings);
        }
        let Some(enemy) = squad.enemy else { return Ok(None) };
        if !enemy.valid() { return Err(GameCommandError::InvalidEnemy); }
        if !enemy.is_alive { return Ok(None); }
        for member in squad.members {
            world.validate_ship_game_order(member.ship_id)?;
        }
        Ok(Some(Self {
            target: NativeAttackTarget::new(enemy.owner),
            kind,
            members: squad.members.to_vec(),
            formation: squad.formation,
            reached_enemy: false,
            swipe_destination: Vec2::ZERO,
            swipe_order_rejected: false,
            approach: NativeTargetApproach::default(),
        }))
    }

    pub(super) fn enemy_owner(&self) -> SquadLifetime {
        self.target.owner()
    }

    pub(super) fn needs_target_candidates(&self) -> bool {
        !self.reached_enemy
    }

    pub(super) fn is_finishing_maneuver(&self) -> bool {
        self.swipe_destination != Vec2::ZERO
    }

    pub(super) fn poll_maneuver(
        &self, world: &CombatWorld, roster: &NativeSquadRoster, owner: SquadLifetime,
    ) -> Result<Option<CommandFinishCause>, GameCommandError> {
        self.target.poll_maneuver(
            world, roster, owner, &self.members, self.swipe_order_rejected,
            CommandFinishCause::SwipeFinished,
        )
    }

    pub(super) fn poll_approach(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        roster: &NativeSquadRoster,
        random: &mut RandomStream,
        owner: SquadLifetime,
        selection: &NativeCommandSelection,
        snapshot: NativeSwipeCommandSnapshot,
    ) -> Result<Option<CommandFinishCause>, GameCommandError> {
        if !snapshot.enemy_alive {
            return Ok(Some(CommandFinishCause::EnemySquadGone));
        }
        if !snapshot.valid_for_combat() {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        self.target.validate(owner, snapshot.enemy_owner)?;

        if !self.reached_enemy && !snapshot.every_member_has_target_in_range {
            if !self.approach.issue_tracked_approach(
                world, roster, random, &self.members, self.formation,
                selection, snapshot.enemy_owner, snapshot.squad_center,
                &snapshot.candidates,
            )? {
                return Ok(Some(CommandFinishCause::NoEnemyTargets));
            }
            return Ok(None);
        }

        self.reached_enemy = true;
        let delta = snapshot.squad_center - snapshot.enemy_center;
        let mut angle = delta.x.atan2(delta.y);
        if self.kind == LocalCommandKind::RightSwipe {
            angle += FRAC_PI_4;
            if angle > PI { angle -= 2.0 * PI; }
        } else {
            angle -= FRAC_PI_4;
            if angle < -PI { angle += 2.0 * PI; }
        }
        let distance = (snapshot.enemy_max_range * 2.0)
            .max(snapshot.own_max_range - 2.0);
        let circle_angle = -angle - FRAC_PI_2;
        let destination = snapshot.enemy_center + Vec2::new(
            circle_angle.cos() * distance,
            circle_angle.sin() * distance,
        );
        self.swipe_order_rejected = issue_squad_move(
            world, navigation, &self.members, destination, self.formation,
        )?.is_none();
        self.swipe_destination = destination;
        Ok(None)
    }
}
