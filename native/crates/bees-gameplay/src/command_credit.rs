//! Game-owned command TSV accounting from immutable native combat outcomes.
//! This is not a StoreCommands transport or a second shot-history registry.
//! Per-command totals remain pending until a trustworthy episode boundary;
//! only the connection-owned ledger can turn them into server submissions.

use std::collections::BTreeMap;

use bees_hivemind::outcomes::{OutcomeBatch, OutcomeSettlement};
use bees_hivemind::protocol::{
    HiveMindProtocolError, StrategyIdentity, ValidatedTargetingSelection,
    TARGETING_STRATEGIES,
};
use bees_hivemind::session::SquadLifetime;

use crate::commands::{
    FinishedNativeCommand, NativeCommandOrigin, NativeCommandSelection,
    NativeCommandSelectionCheckpoint, NativeCommandSettlement,
    CommandFinishCause, GameCommandError,
};

#[derive(Debug)]
pub enum CommandCreditError {
    InvalidOutcomeId(i64),
    ArithmeticOverflow(i64),
    DuplicateFinished(i64),
    IncompleteOutcome(i64),
    AbortedCompletedOutcome(i64),
    InvalidOrigin(i64),
    AlreadyClosed,
    InvalidCheckpoint,
    Protocol(HiveMindProtocolError),
}

/// Transactional snapshot of accrued credit and all unsettled outcomes.
/// A shot may arrive after the initiating command has finished, so neither
/// finished entries nor their attribution IDs may be thrown away on resume.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeCommandCreditCheckpoint {
    schema_version: u32,
    commands: BTreeMap<i64, CommandCreditCheckpoint>,
    targeting: std::collections::BTreeSet<i64>,
    closed: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CommandCreditCheckpoint {
    command_tsv: i64,
    shooting_tsv: i64,
    finished: Option<FinishedCommandCheckpoint>,
    aborted: Option<NativeCommandSelectionCheckpoint>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FinishedCommandCheckpoint {
    targeting: Option<(u8, i64)>,
    targeting_targeted_enemy: bool,
    owner: SquadLifetime,
    selection: NativeCommandSelectionCheckpoint,
    cause: CommandFinishCause,
    shooting_targeted_enemy: bool,
    capability_command_tsv: Option<i64>,
}

impl FinishedCommandCheckpoint {
    fn capture(command: &FinishedNativeCommand) -> Self {
        Self {
            targeting: command.targeting.map(|target|
                (target.strategy.id, target.outcome_id)),
            targeting_targeted_enemy: command.targeting_targeted_enemy,
            owner: command.owner,
            selection: command.selection.checkpoint(),
            cause: command.cause,
            shooting_targeted_enemy: command.shooting_targeted_enemy,
            capability_command_tsv: command.capability_command_tsv,
        }
    }

    fn restore(self) -> Result<FinishedNativeCommand, CommandCreditError> {
        let targeting = self.targeting.map(|(id, outcome_id)| {
            let name = usize::from(id).checked_sub(1)
                .and_then(|i| TARGETING_STRATEGIES.get(i).copied())
                .ok_or(CommandCreditError::InvalidCheckpoint)?;
            if outcome_id <= 0 {
                return Err(CommandCreditError::InvalidCheckpoint);
            }
            Ok(ValidatedTargetingSelection {
                strategy: StrategyIdentity { id, name },
                outcome_id,
            })
        }).transpose()?;
        // Targeting eligibility is a property of the executed command,
        // not proof that a HiveMind targeting reservation was issued.
        // Locally selected enemies can legitimately have no such selection.
        if !self.owner.valid() {
            return Err(CommandCreditError::InvalidCheckpoint);
        }
        let selection = NativeCommandSelection::from_checkpoint(self.selection)
            .map_err(|_error: GameCommandError| CommandCreditError::InvalidCheckpoint)?;
        Ok(FinishedNativeCommand {
            targeting, targeting_targeted_enemy: self.targeting_targeted_enemy,
            owner: self.owner, selection, cause: self.cause,
            shooting_targeted_enemy: self.shooting_targeted_enemy,
            capability_command_tsv: self.capability_command_tsv,
        })
    }
}

#[derive(Default)]
struct CommandCredit {
    command_tsv: i64,
    shooting_tsv: i64,
    finished: Option<FinishedNativeCommand>,
    aborted: Option<NativeCommandSelection>,
}

/// One command-scoped credit projection for one Level episode. It holds no
/// projectile state: shots and their immutable origin IDs belong to CombatWorld.
/// A completed command stays here so a later hit can credit its original ID.
#[derive(Default)]
pub struct NativeCommandCreditLedger {
    commands: BTreeMap<i64, CommandCredit>,
    closed: bool,
    targeting: std::collections::BTreeSet<i64>,
}

impl NativeCommandCreditLedger {
    pub fn new() -> Self { Self::default() }

    /// Persist the one Level-owned command TSV projection, including
    /// finished commands whose projectile damage can still arrive later.
    pub fn checkpoint(&self) -> NativeCommandCreditCheckpoint {
        NativeCommandCreditCheckpoint {
            schema_version: 1,
            commands: self.commands.iter().map(|(&id, value)| (id,
                CommandCreditCheckpoint {
                    command_tsv: value.command_tsv,
                    shooting_tsv: value.shooting_tsv,
                    finished: value.finished.as_ref().map(FinishedCommandCheckpoint::capture),
                    aborted: value.aborted.as_ref().map(NativeCommandSelection::checkpoint),
                },
            )).collect(),
            targeting: self.targeting.clone(),
            closed: self.closed,
        }
    }

    /// Prepare an independent ledger for the outer Level's atomic restore.
    /// Reservation identities are validated before any live TSV is replaced.
    /// The shared connection's durable StoreCommands journal is not owned
    /// here and must be restored at its own host boundary.
    pub fn prepare_restore(
        checkpoint: NativeCommandCreditCheckpoint,
    ) -> Result<Self, CommandCreditError> {
        if checkpoint.schema_version != 1 ||
            (checkpoint.closed &&
                (!checkpoint.commands.is_empty() || !checkpoint.targeting.is_empty())) ||
            checkpoint.targeting.iter().any(|&id| id <= 0) {
            return Err(CommandCreditError::InvalidCheckpoint);
        }
        let mut commands = BTreeMap::new();
        for (id, saved) in checkpoint.commands {
            if id <= 0 {
                return Err(CommandCreditError::InvalidCheckpoint);
            }
            let finished = saved.finished.map(FinishedCommandCheckpoint::restore).transpose()?;
            let aborted = saved.aborted.map(NativeCommandSelection::from_checkpoint)
                .transpose().map_err(|_| CommandCreditError::InvalidCheckpoint)?;
            if finished.as_ref().is_some_and(|command|
                command.selection.server_outcome() != Some(id) ||
                command.targeting.is_some_and(|target|
                    !checkpoint.targeting.contains(&target.outcome_id))
            ) || aborted.as_ref().is_some_and(|selection|
                selection.server_outcome() != Some(id)
            ) {
                return Err(CommandCreditError::InvalidCheckpoint);
            }
            commands.insert(id, CommandCredit {
                command_tsv: saved.command_tsv,
                shooting_tsv: saved.shooting_tsv,
                finished, aborted,
            });
        }
        Ok(Self {
            commands, targeting: checkpoint.targeting, closed: checkpoint.closed,
        })
    }

    pub fn restore_checkpoint(
        &mut self, checkpoint: NativeCommandCreditCheckpoint,
    ) -> Result<(), CommandCreditError> {
        let prepared = Self::prepare_restore(checkpoint)?;
        *self = prepared;
        Ok(())
    }

    fn credit(
        &mut self, id: Option<i64>, command_delta: i64, shooting_delta: i64,
    ) -> Result<(), CommandCreditError> {
        let Some(id) = id else { return Ok(()); };
        if self.closed { return Err(CommandCreditError::AlreadyClosed); }
        if id <= 0 { return Err(CommandCreditError::InvalidOutcomeId(id)); }
        let entry = self.commands.entry(id).or_default();
        let new_command = entry.command_tsv.checked_add(command_delta)
            .ok_or(CommandCreditError::ArithmeticOverflow(id))?;
        let new_shooting = entry.shooting_tsv.checked_add(shooting_delta)
            .ok_or(CommandCreditError::ArithmeticOverflow(id))?;
        entry.command_tsv = new_command;
        entry.shooting_tsv = new_shooting;
        Ok(())
    }

    /// Apply one combat event's credits as a single transaction. A hit can
    /// affect two different commands, or both sides can belong to the same
    /// command. Validate every resulting total before changing either entry
    /// so an overflow cannot leave a half-applied damage event in a checkpoint.
    fn credit_hit(
        &mut self, attacker: Option<i64>, defender: Option<i64>,
        attacker_delta: i64, defender_delta: i64,
    ) -> Result<(), CommandCreditError> {
        let mut updates = [(0_i64, 0_i64, 0_i64); 2];
        let mut update_count = 0;
        for (id, command_delta, shooting_delta) in [
            (attacker, attacker_delta, attacker_delta),
            (defender, defender_delta, defender_delta),
        ] {
            let Some(id) = id else { continue };
            if self.closed { return Err(CommandCreditError::AlreadyClosed); }
            if id <= 0 { return Err(CommandCreditError::InvalidOutcomeId(id)); }
            let (command_tsv, shooting_tsv) = updates[..update_count].iter()
                .find(|(updated_id, _, _)| *updated_id == id)
                .map(|(_, command_tsv, shooting_tsv)| (*command_tsv, *shooting_tsv))
                .unwrap_or_else(|| self.commands.get(&id)
                    .map_or((0, 0), |entry| (entry.command_tsv, entry.shooting_tsv)));
            let command_tsv = command_tsv.checked_add(command_delta)
                .ok_or(CommandCreditError::ArithmeticOverflow(id))?;
            let shooting_tsv = shooting_tsv.checked_add(shooting_delta)
                .ok_or(CommandCreditError::ArithmeticOverflow(id))?;
            if let Some((_, saved_command, saved_shooting)) = updates[..update_count].iter_mut()
                .find(|(updated_id, _, _)| *updated_id == id)
            {
                *saved_command = command_tsv;
                *saved_shooting = shooting_tsv;
            } else {
                updates[update_count] = (id, command_tsv, shooting_tsv);
                update_count += 1;
            }
        }
        for &(id, command_tsv, shooting_tsv) in &updates[..update_count] {
            let entry = self.commands.entry(id).or_default();
            entry.command_tsv = command_tsv;
            entry.shooting_tsv = shooting_tsv;
        }
        Ok(())
    }

    /// Source Ship.LogHitStats: shots add signed TSV to their original
    /// command and shooting strategy. A target with an active command loses
    /// TSV in BOTH categories. Friendly fire can penalize both owners.
    pub fn record_hit(
        &mut self, attacker_command: Option<i64>,
        defender_command: Option<i64>, attacker_tsv_delta: i32, tsv_loss: i32,
    ) -> Result<(), CommandCreditError> {
        let attacker_tsv_delta = i64::from(attacker_tsv_delta);
        let damage = i64::from(tsv_loss);
        // If attacker and defender share one command, both deltas apply.
        self.credit_hit(
            attacker_command, defender_command,
            attacker_tsv_delta, -damage,
        )
    }

    /// Source Ship.LogDamage: an unattributed collision reduces the victim
    /// command TSV, but does not credit or debit a shooting strategy.
    pub fn record_unattributed(
        &mut self, defender_command: Option<i64>, tsv_loss: i32,
    ) -> Result<(), CommandCreditError> {
        self.credit(defender_command, -i64::from(tsv_loss), 0)
    }

    /// First-sighting TSV belongs only to the command, never its shooting choice.
    pub fn record_sighting(
        &mut self, command: Option<i64>, tsv_delta: i32,
    ) -> Result<(), CommandCreditError> {
        self.credit(command, i64::from(tsv_delta), 0)
    }

    pub fn register_targeting(&mut self, id: i64) -> Result<(), CommandCreditError> {
        if self.closed { return Err(CommandCreditError::AlreadyClosed); }
        if id <= 0 || !self.targeting.insert(id) { return Err(CommandCreditError::InvalidOutcomeId(id)); }
        Ok(())
    }

    pub fn finish(
        &mut self, command: &FinishedNativeCommand,
    ) -> Result<(), CommandCreditError> {
        if self.closed { return Err(CommandCreditError::AlreadyClosed); }
        let Some(id) = command.selection.server_outcome() else {
            return Ok(()); // Local gameplay has no server reservation.
        };
        if id <= 0 { return Err(CommandCreditError::InvalidOutcomeId(id)); }
        if self.commands.get(&id).is_some_and(|entry| entry.finished.is_some()) {
            return Err(CommandCreditError::DuplicateFinished(id));
        }
        if command.targeting.is_some_and(|selection| !self.targeting.contains(&selection.outcome_id)) {
            return Err(CommandCreditError::InvalidOutcomeId(command.targeting.unwrap().outcome_id));
        }
        self.commands.entry(id).or_default().finished = Some(command.clone());
        Ok(())
    }

    pub fn abort(
        &mut self, selection: &NativeCommandSelection,
    ) -> Result<(), CommandCreditError> {
        if self.closed { return Err(CommandCreditError::AlreadyClosed); }
        let Some(id) = selection.server_outcome() else { return Ok(()); };
        if id <= 0 { return Err(CommandCreditError::InvalidOutcomeId(id)); }
        let entry = self.commands.entry(id).or_default();
        if entry.aborted.is_some() {
            return Err(CommandCreditError::DuplicateFinished(id));
        }
        entry.aborted = Some(selection.clone());
        Ok(())
    }

    /// The source physical world can no longer deliver a hit after an
    /// authoritative episode final/abort. Before then, FinishedCommand is
    /// NOT a safe StoreCommands settlement signal.
    ///
    /// Successful episodes credit command TSV (including authored capability
    /// TSV) and conditionally credit shooting TSV; failed episodes discard
    /// every known reservation, including formerly finished commands.
    /// A hit whose original server command was never finalized fails closed.
    pub fn close_episode(
        &mut self, successful: bool,
    ) -> Result<OutcomeBatch, CommandCreditError> {
        if self.closed { return Err(CommandCreditError::AlreadyClosed); }
        // Reject missing or inconsistent source identities before removing
        // any records from the one episode-owned projection.
        for (&id, entry) in &self.commands {
            if entry.finished.is_none() && entry.aborted.is_none() {
                return Err(CommandCreditError::IncompleteOutcome(id));
            }
            if successful && entry.aborted.is_some() {
                return Err(CommandCreditError::AbortedCompletedOutcome(id));
            }
        }
        let mut batch = OutcomeBatch::new();
        // Build transactionally from borrowed records. On a duplicate
        // reservation or invalid selection the original episode accounting
        // remains available for explicit abort/discard reconciliation.
        for (&id, entry) in &self.commands {
            if successful {
                let finished = entry.finished.as_ref()
                    .ok_or(CommandCreditError::IncompleteOutcome(id))?;
                let shooting = finished.shooting_targeted_enemy
                    .then_some(entry.shooting_tsv);
                match (*finished).clone().settle(entry.command_tsv, shooting, None) {
                    NativeCommandSettlement::HiveMind(outcome) =>
                        batch.add_finalized(outcome)
                            .map_err(CommandCreditError::Protocol)?,
                    NativeCommandSettlement::Local { .. } =>
                        return Err(CommandCreditError::InvalidOrigin(id)),
                }
            } else {
                let selection = entry.aborted.as_ref().or_else(||
                    entry.finished.as_ref().map(|value| &value.selection)
                ).ok_or(CommandCreditError::IncompleteOutcome(id))?;
                let NativeCommandOrigin::HiveMind(source) = selection.origin() else {
                    return Err(CommandCreditError::InvalidOrigin(id));
                };
                batch.discard_reservations([
                    source.command_outcome_id, source.shooting_outcome_id,
                ]).map_err(CommandCreditError::Protocol)?;
            }
        }
        // Strategic TSV (including source spotting/capability value), never
        // the shooting-only combat total, trains an actually used matchup.
        // Several source commands can retain the same copied matchup ID.
        let mut targeting: BTreeMap<_, Option<i64>> = self.targeting.iter().map(|&id| (id, None)).collect();
        if successful {
            for entry in self.commands.values() {
                let Some(command) = &entry.finished else { continue; };
                if !command.targeting_targeted_enemy { continue; }
                let Some(selection) = command.targeting else { continue; };
                let target = selection.outcome_id;
                let earned = targeting.get_mut(&target).ok_or(CommandCreditError::InvalidOutcomeId(target))?;
                let value = entry.command_tsv.checked_add(command.capability_command_tsv.unwrap_or(0))
                    .ok_or(CommandCreditError::ArithmeticOverflow(target))?;
                *earned = Some(earned.unwrap_or(0).checked_add(value)
                    .ok_or(CommandCreditError::ArithmeticOverflow(target))?);
            }
        }
        for (target, earned) in targeting {
            batch.add_targeting(match earned {
                Some(tsv) => OutcomeSettlement::Credit { outcome_id: target, tsv },
                None => OutcomeSettlement::Discard { outcome_id: target },
            }).map_err(CommandCreditError::Protocol)?;
        }
        self.commands.clear();
        self.targeting.clear();
        self.closed = true;
        Ok(batch)
    }
}
