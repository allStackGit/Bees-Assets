//! Unity InAndOut: attack using the shared retained-target queue, then
//! issue one formation return order and finish after all ships arrive.
//! This does not duplicate targeting, navigation, or weapon firing.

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
    choose_random_coordinate, CommandFinishCause, GameCommandError,
    NativeSquadOrder, NativeSwipeCommandSnapshot,
};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct InAndOutRun {
    target: NativeAttackTarget,
    pub(super) members: Vec<SquadFormationMember>,
    formation: SquadFormationOptions,
    return_point: Vec2,
    reached_enemy: bool,
    #[serde(default)]
    return_order_rejected: bool,
    approach: NativeTargetApproach,
}

impl InAndOutRun {
    pub(super) fn restore_imported(
        world: &CombatWorld,
        squad: NativeSquadOrder<'_>,
        state: super::NativeInAndOutInitialState,
    ) -> Result<Self, GameCommandError> {
        if !state.return_point.is_finite() || !squad.formation.valid() {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let enemy = squad.enemy.filter(|enemy| enemy.is_alive)
            .ok_or(GameCommandError::InvalidEnemy)?;
        for member in squad.members {
            world.validate_ship_game_order(member.ship_id)?;
        }
        Ok(Self {
            target: NativeAttackTarget::new(enemy.owner),
            members: squad.members.to_vec(),
            formation: squad.formation,
            return_point: state.return_point,
            reached_enemy: state.reached_enemy,
            return_order_rejected: false,
            approach: NativeTargetApproach::from_source_state(
                state.target_original_queue, state.target_pending_queue,
                state.retained_targets,
            )?,
        })
    }

    pub(super) fn valid_recovery(&self) -> bool {
        self.formation.valid() && self.return_point.is_finite()
    }

    pub(super) fn start(
        world: &CombatWorld,
        random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
    ) -> Result<Option<Self>, GameCommandError> {
        let Some(enemy) = squad.enemy else { return Ok(None); };
        if !enemy.valid() { return Err(GameCommandError::InvalidEnemy); }
        if !enemy.is_alive { return Ok(None); }
        for member in squad.members {
            world.validate_ship_game_order(member.ship_id)?;
        }
        // Unity Execute calls RandomCoordinate immediately, before the
        // recurring timer. The optional 50-unit close-range branch uses
        // exactly enemy.MaxRange and Squad.DistanceToPoint(enemy.GetPosition).
        let distance = (squad.squad_center - enemy.position)
            .length_squared().sqrt();
        let (origin, max_distance, min_distance) =
            if distance > enemy.max_range && distance < 50.0 {
                (squad.squad_center, 45.0, 0.0)
            } else {
                (enemy.position, enemy.max_range + 45.0,
                    enemy.max_range + 10.0)
            };
        let return_point = choose_random_coordinate(
            random, origin, squad.formation.map_bounds,
            max_distance, min_distance,
        );
        Ok(Some(Self {
            target: NativeAttackTarget::new(enemy.owner),
            members: squad.members.to_vec(),
            formation: squad.formation,
            return_point,
            reached_enemy: false,
            return_order_rejected: false,
            approach: NativeTargetApproach::default(),
        }))
    }

    pub(super) fn enemy_owner(&self) -> SquadLifetime {
        self.target.owner()
    }

    pub(super) fn is_finishing_maneuver(&self) -> bool {
        self.reached_enemy
    }

    pub(super) fn poll_maneuver(
        &self, world: &CombatWorld, roster: &NativeSquadRoster, owner: SquadLifetime,
    ) -> Result<Option<CommandFinishCause>, GameCommandError> {
        self.target.poll_maneuver(
            world, roster, owner, &self.members, self.return_order_rejected,
            CommandFinishCause::ReturnedToStart,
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

        if !snapshot.every_member_has_target_in_range {
            if !self.approach.issue_tracked_approach(
                world, roster, random, &self.members, self.formation,
                selection, snapshot.enemy_owner, snapshot.squad_center,
                &snapshot.candidates,
            )? {
                return Ok(Some(CommandFinishCause::NoEnemyTargets));
            }
        } else {
            self.reached_enemy = true;
            // Command.SetAndMove records the requested ReturnPoint.
            // Squad.Move may adjust individual navigation destinations,
            // but does not rewrite Command.GetDestination.
            self.return_order_rejected = issue_squad_move(
                world, navigation, &self.members,
                self.return_point, self.formation,
            )?.is_none();
        }
        Ok(None)
    }
}
