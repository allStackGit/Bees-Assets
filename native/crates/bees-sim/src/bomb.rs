//! Shared StrikerBomb two-stage fuse and delayed-damage lifecycle.
//!
//! Source: Scripts/Entities/Projectiles/StrikerBomb.cs.
//! The first timer fires after strictly more than 1.5 scaled seconds. The
//! bomb then deactivates its presentation but remains owned and unpooled for
//! another 0.5 seconds. Only the second callback may apply the damage.
//! An invalid/dead contacted ship cancels the bomb on FixedUpdate instead.
//!
//! Each bomb carries the contacted ship's unique runtime ID and the firing
//! Striker's persistent FleetShip ID to prevent attribution to pooled wrappers.
//! The world controls whether these identities are still valid.

use crate::timer::ScaledTimer;
use crate::geometry::Vec2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BombStage {
    Fuse,
    PendingDamage,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BombAction {
    None,
    Detonated,
    ApplyDamageAndEnd,
    EndWithoutDamage,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrikerBombFuse {
    contacted_ship_id: i64,
    shooter_fleet_ship_id: i64,
    local_attachment_offset: Vec2,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_attachment_rotation: Option<f32>,
    timer: ScaledTimer,
    stage: BombStage,
    #[serde(default)]
    pending_rendered_deltas: Vec<f32>,
}

impl StrikerBombFuse {
    /// Preserve an attached fuse's original target and its exact timer
    /// generation instead of rearming a new bomb after recovery.
    pub fn valid_recovery(&self) -> bool {
        self.contacted_ship_id > 0 && self.shooter_fleet_ship_id != 0 &&
        self.local_attachment_offset.is_finite() &&
            self.local_attachment_rotation.is_none_or(|rotation| rotation.is_finite()) &&
            self.timer.valid_recovery() && self.pending_rendered_deltas.iter().all(|dt|
                dt.is_finite() && *dt >= 0.0
            )
    }

    pub fn new(contacted_ship_id: i64, shooter_fleet_ship_id: i64) -> Self {
        Self {
            contacted_ship_id,
            shooter_fleet_ship_id,
            local_attachment_offset: Vec2::ZERO,
            local_attachment_rotation: None,
            timer: ScaledTimer::new(1.5, false, false),
            stage: BombStage::Fuse,
            pending_rendered_deltas: Vec::new(),
        }
    }

    /// Restore either active source timer phase before the fuse enters the
    /// world. Finished bombs are retired from GameState and cannot be seeded.
    pub fn restore_active_state(
        &mut self,
        pending_damage: bool,
        elapsed_seconds: f32,
        local_attachment_offset: Vec2,
        local_attachment_rotation: f32,
    ) -> bool {
        if !elapsed_seconds.is_finite() || elapsed_seconds < 0.0 ||
            !local_attachment_offset.is_finite() ||
            !local_attachment_rotation.is_finite()
        {
            return false;
        }
        self.stage = if pending_damage {
            BombStage::PendingDamage
        } else {
            BombStage::Fuse
        };
        self.timer.length_seconds = if pending_damage { 0.5 } else { 1.5 };
        self.timer.elapsed_seconds = elapsed_seconds;
        self.timer.recurring = false;
        self.timer.canceled = false;
        self.timer.start_immediate = false;
        self.pending_rendered_deltas.clear();
        self.local_attachment_offset = local_attachment_offset;
        self.local_attachment_rotation = Some(local_attachment_rotation);
        true
    }

    pub fn contacted_ship_id(&self) -> i64 {
        self.contacted_ship_id
    }

    pub fn shooter_fleet_ship_id(&self) -> i64 {
        self.shooter_fleet_ship_id
    }

    pub fn stage(&self) -> BombStage {
        self.stage
    }

    /// StrikerBomb.Setup reparents the bomb transform to the contacted ship.
    /// The offset is computed in that target's local frame at launch, then
    /// transformed with its current heading every subsequent game tick.
    pub fn set_attachment_offset(&mut self, local_offset: Vec2) {
        self.local_attachment_offset = local_offset;
    }

    pub fn local_attachment_offset(&self) -> Vec2 {
        self.local_attachment_offset
    }

    pub fn set_attachment_rotation(&mut self, rotation: f32) {
        self.local_attachment_rotation = Some(rotation);
    }

    pub fn local_attachment_rotation(&self) -> Option<f32> {
        self.local_attachment_rotation
    }

    pub fn queue_rendered_delta(&mut self, dt: f32) {
        if dt == 0.0 && self.pending_rendered_deltas.last() == Some(&0.0) { return; }
        self.pending_rendered_deltas.push(dt);
    }

    pub fn advance_rendered(&mut self, target_alive: bool)
        -> (Option<BombAction>, Option<BombAction>)
    {
        // Keep the bomb's rendered-frame scratch allocation across fixed
        // updates. The queue is only appended by the frame adapter between
        // calls, so processing its initial length preserves frame order.
        let pending_count = self.pending_rendered_deltas.len();
        let mut first = None;
        let mut second = None;
        if pending_count == 0 {
            let action = self.advance(0.0, target_alive);
            if action != BombAction::None { first = Some(action); }
        } else {
            for index in 0..pending_count {
                let dt = self.pending_rendered_deltas[index];
                let action = self.advance(dt, target_alive);
                if action == BombAction::None { continue; }
                if first.is_none() { first = Some(action); }
                else { second = Some(action); }
            }
        }
        self.pending_rendered_deltas.clear();
        (first, second)
    }

    pub fn advance(&mut self, dt: f32, original_target_alive: bool) -> BombAction {
        if self.stage == BombStage::Finished {
            return BombAction::None;
        }
        // StrikerBomb.FixedUpdate cancels on the death/reuse of the target
        // even when the damage timer has already started.
        if !original_target_alive {
            self.stage = BombStage::Finished;
            self.timer.cancel();
            return BombAction::EndWithoutDamage;
        }
        let Some(due) = self.timer.begin_update(dt) else {
            return BombAction::None;
        };
        self.timer.finish_update(due);
        match self.stage {
            BombStage::Fuse => {
                self.stage = BombStage::PendingDamage;
                // Matches _damageTimer.Reuse(.5f, DamageAndKill).
                self.timer.reuse(0.5, false, false);
                BombAction::Detonated
            }
            BombStage::PendingDamage => {
                self.stage = BombStage::Finished;
                self.timer.cancel();
                BombAction::ApplyDamageAndEnd
            }
            BombStage::Finished => BombAction::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_stage_bomb_keeps_its_original_target_and_delayed_damage() {
        let mut bomb = StrikerBombFuse::new(7, 100);
        assert_eq!(bomb.advance(1.5, true), BombAction::None);
        assert_eq!(bomb.advance(0.01, true), BombAction::Detonated);
        assert_eq!(bomb.stage(), BombStage::PendingDamage);
        assert_eq!(bomb.advance(0.5, true), BombAction::None);
        assert_eq!(bomb.advance(0.01, true), BombAction::ApplyDamageAndEnd);
        assert_eq!(bomb.advance(5.0, true), BombAction::None);
    }

    #[test]
    fn a_dying_target_cancels_delayed_damage() {
        let mut bomb = StrikerBombFuse::new(7, 100);
        assert_eq!(bomb.advance(1.51, true), BombAction::Detonated);
        assert_eq!(bomb.advance(0.1, false), BombAction::EndWithoutDamage);
        assert_eq!(bomb.advance(10.0, true), BombAction::None);
    }
}
