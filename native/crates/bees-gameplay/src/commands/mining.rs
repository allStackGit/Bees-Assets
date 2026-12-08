//! One state machine for timed HiveMind mining commands.
use super::*;
use bees_sim::combat_world::is_mining_ship_type;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct MiningRun {
    target_id: i64,
    destination_offset: Vec2,
    formation: SquadFormationOptions,
    pub(super) members: Vec<SquadFormationMember>,
    eligible: Vec<i64>,
    /// Enrollment bits parallel to eligible avoid O(squad size squared)
    /// repeated contains() checks on every physics step.
    registered: Vec<bool>,
    /// Encounter order, not ID order: Unity assigns mining remainders to
    /// ShipsCurrentlyMining in the order FoundAsteroid registered them.
    currently_mining: Vec<i64>,
    /// Visual phase starts when each ship actually touches the asteroid.
    #[serde(default)]
    animation_clock: f32,
    #[serde(default)]
    animation_started: BTreeMap<i64, f32>,
    mining_timer: Option<ScaledTimer>,
    stop_moving_timer: Option<ScaledTimer>,
    has_found_all: bool,
    pub(super) mined_tsv: i64,
}

impl MiningRun {
    pub(super) fn restore_imported(
        world: &CombatWorld,
        order: NativeSquadOrder<'_>,
        command_poll: &ScaledTimer,
        state: NativeMiningInitialState,
    ) -> Result<Self, GameCommandError> {
        if !command_poll.valid_recovery() || !command_poll.recurring ||
            !order.formation.valid() || order.members.is_empty() ||
            state.target_id <= 0 || !state.destination_offset.is_finite() ||
            state.mined_tsv < 0 ||
            world.mining_asteroid_position(state.target_id).is_none() ||
            state.mining_timer.is_some_and(|timer|
                !timer.valid_recovery() || timer.canceled || !timer.recurring ||
                (timer.length_seconds - MINING_RATE_SECONDS).abs() > 0.001
            ) || state.stop_moving_timer.is_some_and(|timer|
                !timer.valid_recovery() || timer.canceled || timer.recurring ||
                (timer.length_seconds - MINING_RATE_SECONDS).abs() > 0.001
            ) || (!state.currently_mining.is_empty() && state.mining_timer.is_none()) ||
            (state.has_found_all && state.stop_moving_timer.is_none() &&
                !command_poll.canceled)
        {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let members = order.members.iter().map(|member| member.ship_id)
            .collect::<std::collections::HashSet<_>>();
        let mut eligible_seen = std::collections::HashSet::with_capacity(state.eligible.len());
        let mut mining_seen = std::collections::HashSet::with_capacity(state.currently_mining.len());
        if state.eligible.iter().any(|&id|
            !members.contains(&id) || !eligible_seen.insert(id) ||
            world.ship(id).is_none_or(|ship|
                ship.vitals.is_dead() || !is_mining_ship_type(ship.ship_type)
            )
        ) || state.currently_mining.iter().any(|&id|
            !eligible_seen.contains(&id) || !mining_seen.insert(id)
        ) || (state.has_found_all && state.eligible.iter().any(|id|
            !state.currently_mining.contains(id)
        )) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let mut animation_elapsed = HashMap::with_capacity(state.animation_elapsed.len());
        if state.animation_elapsed.iter().any(|&(id, elapsed)|
            !state.currently_mining.contains(&id) || !elapsed.is_finite() ||
                !(0.0..=3600.0).contains(&elapsed) ||
                animation_elapsed.insert(id, elapsed).is_some()
        ) || (!state.animation_elapsed.is_empty() &&
            animation_elapsed.len() != state.currently_mining.len()) {
            return Err(GameCommandError::InvalidCombatSnapshot);
        }
        let animation_started = state.currently_mining.iter().map(|&id| {
            (id, -animation_elapsed.get(&id).copied().unwrap_or(0.0))
        }).collect();
        let registered = state.eligible.iter().map(|id|
            state.currently_mining.contains(id)
        ).collect();
        Ok(Self {
            target_id: state.target_id,
            destination_offset: state.destination_offset,
            formation: order.formation,
            members: order.members.to_vec(),
            eligible: state.eligible,
            registered,
            currently_mining: state.currently_mining,
            animation_clock: 0.0,
            animation_started,
            mining_timer: state.mining_timer,
            stop_moving_timer: state.stop_moving_timer,
            has_found_all: state.has_found_all,
            mined_tsv: state.mined_tsv,
        })
    }

    pub(super) fn valid_recovery(&self, original_members: &[i64]) -> bool {
        let mut eligible = std::collections::HashSet::with_capacity(self.eligible.len());
        let mut mining = std::collections::HashSet::with_capacity(self.currently_mining.len());
        self.target_id > 0 && self.destination_offset.is_finite() &&
            self.formation.valid() && self.mined_tsv >= 0 &&
            self.registered.len() == self.eligible.len() &&
            self.eligible.iter().all(|&id|
                id > 0 && original_members.contains(&id) &&
                    eligible.insert(id)
            ) && self.currently_mining.iter().all(|&id|
                eligible.contains(&id) && mining.insert(id) &&
                    self.eligible.iter().position(|&eligible_id| eligible_id == id)
                        .is_some_and(|index| self.registered[index])
            ) &&
            self.valid_animation_clock() &&
            self.mining_timer.is_none_or(|timer| timer.valid_recovery()) &&
            self.stop_moving_timer.is_none_or(|timer| timer.valid_recovery())
    }

    pub(super) fn start(
        world: &CombatWorld, random: &mut RandomStream,
        squad: NativeSquadOrder<'_>,
        chosen_target: Option<i64>,
    ) -> Result<Option<Self>, GameCommandError> {
        // Unity Squad.GetNearestMiningAsteroid selects by distance
        // from the current live squad bounds center. An absent
        // target or no mining ships bans Mining for this strategy
        // response rather than installing a nonfunctional command.
        let target_id = if let Some(id) = chosen_target {
            if world.mining_asteroid_position(id).is_none() { return Ok(None); }
            id
        } else {
            let Some((id, _)) = world.nearest_mining_asteroid(squad.squad_center)
                else { return Ok(None); };
            id
        };
        let spread = world.mining_asteroid_spread_radius(target_id)
            .ok_or(GameCommandError::InvalidMiningTarget)?;
        let mut eligible = Vec::new();
        for member in squad.members {
            let ship = world.ship(member.ship_id)
                .ok_or(GameCommandError::InvalidSquad)?;
            if !ship.vitals.is_dead() &&
                is_mining_ship_type(ship.ship_type) {
                if world.ship_fleet_identity(member.ship_id).is_none() {
                    return Err(GameCommandError::InvalidSquad);
                }
                eligible.push(member.ship_id);
            }
        }
        if eligible.is_empty() {
            return Ok(None);
        }
        // Unity Random.insideUnitCircle uses a uniform disk. Use
        // world-local seeded RNG for comparable statistics, not
        // a per-process global random stream.
        let angle = next_unit(random) * std::f32::consts::TAU;
        let radius = next_unit(random).sqrt() * spread;
        let mut run = Self {
            target_id,
            destination_offset: Vec2::new(
                angle.cos() * radius, angle.sin() * radius,
            ),
            formation: squad.formation,
            members: squad.members.to_vec(),
            registered: vec![false; eligible.len()],
            eligible,
            currently_mining: Vec::new(),
            animation_clock: 0.0,
            animation_started: BTreeMap::new(),
            mining_timer: None,
            stop_moving_timer: None,
            has_found_all: false,
            mined_tsv: 0,
        };
        run.update_contacts(world);
        Ok(Some(run))
    }

    /// Register initial overlap at Execute as well as subsequent
    /// collision entries, preserving the source command's encounter order.
    fn update_contacts(&mut self, world: &CombatWorld) {
        // Contact is checked on the actual cached physical hull,
        // not an extra "close enough" radius or guessed collision grid.
        if !self.has_found_all {
            let previously_mining = self.currently_mining.len();
            for (slot, &id) in self.eligible.iter().enumerate() {
                if self.registered[slot] {
                    continue;
                }
                if world.ship(id).is_some_and(|ship| !ship.vitals.is_dead()) &&
                    world.ship_touches_mining_asteroid(id, self.target_id) {
                    self.registered[slot] = true;
                    self.currently_mining.push(id);
                    self.animation_started.insert(id, self.animation_clock);
                    if self.mining_timer.is_none() {
                        // FoundAsteroid starts a recurring timer whose
                        // first payout is after a full five-second interval.
                        self.mining_timer = Some(ScaledTimer::new(
                            MINING_RATE_SECONDS, true, false,
                        ));
                    }
                }
            }
            // Unity tests arrival from FoundAsteroid. A death alone
            // does not arm the movement-poll cancellation timer.
            if self.currently_mining.len() != previously_mining &&
                self.eligible.iter().enumerate().all(|(i, id)|
                !world.ship(*id).is_some_and(|ship| !ship.vitals.is_dead()) ||
                self.registered[i]
            ) {
                self.has_found_all = true;
                self.stop_moving_timer = Some(ScaledTimer::new(
                    MINING_RATE_SECONDS, false, false,
                ));
            }
        }

    }

    /// Unity MiningAsteroid.SquadsMining adds one Squad when its first
    /// eligible ship physically enters this asteroid. The same squad
    /// stays enrolled until command finalization or asteroid destruction.
    pub(super) fn enrolled_target(&self) -> Option<i64> {
        (!self.currently_mining.is_empty()).then_some(self.target_id)
    }

    /// Cosmetic presentation only; an outbound ship does not animate
    /// mining before the actual asteroid hull contact has registered.
    pub(super) fn animation_elapsed(&self, ship_id: i64) -> Option<f32> {
        if let Some(&started) = self.animation_started.get(&ship_id) {
            return Some((self.animation_clock - started).max(0.0));
        }
        // Checkpoints from before the animation clock already retain the
        // physically enrolled roster. Its animation resumes at frame zero.
        (self.animation_started.len() < self.currently_mining.len() && self.currently_mining.contains(&ship_id))
            .then_some(self.animation_clock)
    }

    pub(super) fn valid_animation_clock(&self) -> bool {
        self.animation_clock.is_finite() && self.animation_clock >= 0.0 &&
        self.animation_started.iter().all(|(id, time)|
            self.currently_mining.contains(id) && time.is_finite() &&
                (-3600.0..=self.animation_clock).contains(time))
    }

    pub(super) fn advance(
        &mut self,
        world: &mut CombatWorld,
        navigation: &NavigationRuntime,
        command_poll: &mut Option<ScaledTimer>,
        dt: f32,
    ) -> Result<(Option<CommandFinishCause>, u64), GameCommandError> {
        self.animation_clock += dt;
        let target_position = world.mining_asteroid_position(self.target_id);
        if target_position.is_some() {
            self.update_contacts(world);
        } else if self.enrolled_target().is_some() {
            // MiningAsteroid.Kill finalizes the squads in SquadsMining.
            return Ok((Some(CommandFinishCause::MiningAsteroidDestroyed), 0));
        }

        if let Some(timer) = self.mining_timer.as_mut() {
            // A checkpoint made just after enrollment on an earlier
            // native build may still be waiting for an immediate payout.
            timer.start_immediate = false;
            if let Some(due) = timer.begin_update(dt) {
                // Source Mine drops dead miners but keeps miners that
                // drift outside the asteroid after first touch.
                let animation_started = &mut self.animation_started;
                self.currently_mining.retain(|id| {
                    let alive = world.ship(*id).is_some_and(|ship|
                        !ship.vitals.is_dead() &&
                        is_mining_ship_type(ship.ship_type)
                    );
                    if !alive { animation_started.remove(id); }
                    alive
                });
                if self.currently_mining.is_empty() {
                    return Ok((Some(CommandFinishCause::NoMiningShipsRemain), 0));
                }
                let amount = world.mine_asteroid_for_ships(
                    self.target_id, &self.currently_mining,
                )?;
                self.mined_tsv = self.mined_tsv.checked_add(i64::from(amount))
                    .ok_or(GameCommandError::InvalidCapabilityAccounting)?;
                timer.finish_update(due);
                if world.mining_asteroid_position(self.target_id).is_none() {
                    return Ok((Some(CommandFinishCause::MiningAsteroidDestroyed), 0));
                }
            }
        }

        // Unity SetAndMove uses the squad's live members. A fallen
        // non-miner must not make an otherwise healthy mining command
        // fail its movement preflight on the next three-second poll.
        let mut callbacks = 0;
        if let Some(timer) = command_poll.as_mut() {
            if let Some(due) = timer.begin_update(dt) {
                let Some(position) = target_position else {
                    // An approaching squad learns of depletion at its
                    // normal movement callback, outside SquadsMining.
                    return Ok((Some(CommandFinishCause::MiningAsteroidDestroyed), 1));
                };
                // Live membership only matters on a movement callback,
                // not every fixed physics tick of a multi-minute command.
                self.members.retain(|member| world.ship(member.ship_id)
                    .is_some_and(|ship| !ship.vitals.is_dead()));
                if self.members.is_empty() {
                    return Ok((Some(CommandFinishCause::NoMiningShipsRemain), 0));
                }
                issue_squad_move(
                    world, navigation, &self.members,
                    position + self.destination_offset, self.formation,
                )?;
                timer.finish_update(due);
                callbacks += 1;
            }
        }
        if let Some(timer) = self.stop_moving_timer.as_mut() {
            if let Some(due) = timer.begin_update(dt) {
                timer.finish_update(due);
                *command_poll = None;
                self.stop_moving_timer = None;
            }
        }
        Ok((None, callbacks))
    }
}

