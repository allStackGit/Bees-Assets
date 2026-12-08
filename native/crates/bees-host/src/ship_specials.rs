//! Immutable source ship-special inputs shared by scene startup and the
//! Level's spawned-ship metadata. All execution remains in CombatWorld.
use std::sync::Arc;
use bees_sim::combat_world::{CombatWorld, CombatWorldError, GameBargeChargeInitialState, GameStrikerCarrier, StrikerInitialState, ScoutBeaconSpec, QueenSpawnSpec, QueenSpawnInitialState};
use bees_sim::combat_perception_bridge::AuthoredShipPerception;
use bees_sim::perception_weapons::SelfWeapon;
use crate::policy_only_metadata::NativeSourceVision;

#[derive(Clone, Debug)]
pub struct NativeBeaconTemplate {
    pub physical: ScoutBeaconSpec,
    pub perception: AuthoredShipPerception,
    pub vision: NativeSourceVision,
}

#[derive(Clone, Debug)]
pub struct NativeQueenTemplate {
    pub physical: QueenSpawnSpec,
    pub perception: AuthoredShipPerception,
    pub vision: NativeSourceVision,
    /// Exact source Bomb observation supplied only by a policy-enabled
    /// native scene. Gameplay uses the physical Bomb contacts directly.
    pub policy_weapon: Option<SelfWeapon>,
}

#[derive(Clone, Debug)]
pub enum NativeAuthoredShipSpecial {
    Barge {
        power: i32,
        can_override_bounds: Option<bool>,
        initial_manual_charge: Option<GameBargeChargeInitialState>,
    },
    FireBarge { power: i32 },
    Striker {
        power: i32, carrier: GameStrikerCarrier,
        initial: Option<StrikerInitialState>,
    },
    YellowJacket { power: i32 },
    Scout {
        beacon: Arc<NativeBeaconTemplate>, enabled: bool,
        dropped: u8, remaining_cooldown_seconds: f32,
        cooldown_at_exact_boundary: bool,
    },
    Queen { minions: Arc<NativeQueenTemplate>, initial: QueenSpawnInitialState },
}

impl NativeAuthoredShipSpecial {
    pub(crate) fn initial_barge_charge(&self)
        -> Option<GameBargeChargeInitialState>
    {
        match self {
            Self::Barge { initial_manual_charge, .. } => initial_manual_charge.clone(),
            _ => None,
        }
    }

    pub(crate) fn configure(self, world: &mut CombatWorld, id: i64, policy: bool)
        -> Result<(), CombatWorldError>
    {
        match self {
            Self::FireBarge { power } => {
                world.configure_fire_barge_bomb(id, power)?;
                if policy { world.configure_policy_fire_barge(id, power)?; }
            }
            Self::Striker { power, carrier, initial } => {
                if policy { world.configure_policy_striker(
                    id, carrier.carrier_id, carrier.last_carrier_position, power,
                )?; }
                else { world.configure_game_striker(id, carrier)?; }
                if let Some(initial) = initial {
                    world.restore_striker_initial_state(id, initial)?;
                }
            }
            Self::Barge { power, can_override_bounds, initial_manual_charge } => {
                if policy {
                    if initial_manual_charge.is_some() {
                        return Err(CombatWorldError::InvalidPolicyBarge);
                    }
                    world.configure_policy_barge(id, power)?;
                }
                else if let Some(can_override_bounds) = can_override_bounds {
                    world.configure_game_barge(id, power, can_override_bounds)?;
                } else if initial_manual_charge.is_some() {
                    return Err(CombatWorldError::InvalidPolicyBarge);
                }
            }
            Self::YellowJacket { power } if policy => world.configure_policy_yellow_jacket(id, power)?,
            Self::Queen { minions, initial } => {
                world.configure_queen_spawning_from_source(
                    id, Arc::new(minions.physical.clone()), initial,
                )?;
            }
            Self::Scout { beacon, enabled, dropped, remaining_cooldown_seconds,
                cooldown_at_exact_boundary } => {
                if policy {
                    world.configure_policy_scout(id, beacon.physical.clone())?;
                } else {
                    world.configure_game_scout(id, beacon.physical.clone())?;
                }
                world.set_authored_scout_runtime(
                    id, dropped, remaining_cooldown_seconds, enabled,
                    cooldown_at_exact_boundary,
                )?;
            }
            // Non-policy YellowJacket attacks remain command-owned and
            // receive their live weapon power through the command context.
            Self::YellowJacket { .. } => {},
        }
        Ok(())
    }
}
