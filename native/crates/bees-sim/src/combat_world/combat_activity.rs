//! Source Ship.SetCombatTimer / CombatTimer, shared by every native weapon.
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NativeCombatActivity {
    pub enabled: bool,
    pub window_seconds: f32,
    pub elapsed_seconds: Option<f32>,
}
impl NativeCombatActivity {
    pub fn valid(self) -> bool {
        self.window_seconds.is_finite() && self.window_seconds > 0.0 &&
            self.elapsed_seconds.is_none_or(|elapsed| elapsed.is_finite() && elapsed >= 0.0)
    }
}
impl CombatWorld {
    pub fn configure_combat_activity(&mut self, ship_id: i64, source: NativeCombatActivity)
        -> Result<(), CombatWorldError>
    {
        if !source.valid() || !self.ship_by_id.contains_key(&ship_id) {
            return Err(CombatWorldError::MissingAutomaticTargetingInputs);
        }
        if source.elapsed_seconds.is_some() {
            self.combat_activity_active.insert(ship_id);
        } else {
            self.combat_activity_active.remove(&ship_id);
        }
        self.combat_activity.insert(ship_id, source);
        Ok(())
    }

    /// None means the actual source timer metadata was not supplied.
    pub fn ship_in_combat(&self, ship_id: i64) -> Option<bool> {
        let activity = self.combat_activity.get(&ship_id)?;
        Some(activity.elapsed_seconds.is_some() && self.ship(ship_id)
            .is_some_and(|ship| !ship.vitals.is_dead()))
    }

    pub(super) fn advance_combat_activity(&mut self, dt: f32) {
        if self.rendered_game_clock { return; }
        self.advance_active_combat_activity(dt);
    }

    /// Source CombatTimer is a scaled Level.Update timer in interactive
    /// gameplay. Fixed-step training/headless worlds use the normal step
    /// clock; rendered Levels advance this state once per scaled frame.
    pub fn advance_rendered_combat_activity(&mut self, dt: f32) {
        if !self.rendered_game_clock || !dt.is_finite() || dt < 0.0 {
            return;
        }
        self.advance_active_combat_activity(dt);
    }

    pub(super) fn record_combat_activity(&mut self, ship_id: i64) {
        if let Some(state) = self.combat_activity.get_mut(&ship_id) {
            if state.enabled {
                state.elapsed_seconds = Some(0.0);
                self.combat_activity_active.insert(ship_id);
            }
        }
    }

    fn advance_active_combat_activity(&mut self, dt: f32) {
        let timers = &mut self.combat_activity;
        self.combat_activity_active.retain(|ship_id| {
            let Some(state) = timers.get_mut(ship_id) else { return false; };
            let Some(elapsed) = state.elapsed_seconds.as_mut() else { return false; };
            *elapsed += dt;
            // ScaledTimer.Update uses strict >, not >=.
            let expired = *elapsed > state.window_seconds;
            if expired { state.elapsed_seconds = None; }
            !expired
        });
    }

    pub(super) fn retire_combat_activity(&mut self, ship_id: i64) {
        self.combat_activity.remove(&ship_id);
        self.combat_activity_active.remove(&ship_id);
    }

    pub(super) fn restore_combat_activity_index(&mut self) {
        self.combat_activity_active = self.combat_activity.iter()
            .filter_map(|(&ship_id, state)| state.elapsed_seconds.is_some().then_some(ship_id))
            .collect();
    }
}
