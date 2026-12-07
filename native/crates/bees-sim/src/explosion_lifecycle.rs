//! Shared explosion lifecycle driven by authored Unity AnimationClip events.
//!
//! Source clips:
//!   Sprites/Projectiles/Animations/Frigate Rocket Explosion.anim
//!   Sprites/Projectiles/Animations/Fireship Explosion.anim
//!   Sprites/Objects/Fire Tank Explosion.anim
//! Imported into native/assets/projectile-colliders.json. Gameplay advances
//! the clip on rendered scaled time, then applies due radius, damage and end
//! events at the next physics boundary shared with training.
//!
//! Each projectile keeps only a clock and an index into immutable shared
//! events. No event lists are allocated during stepping or on each spawn.
//! Each projectile keeps only its clock, event index, and the small queue of
//! animation events waiting for the next physics boundary.

use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ExplosionAction {
    SetRadius(f32),
    SetHarmless,
    Kill,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExplosionEvent {
    pub time_seconds: f32,
    pub action: ExplosionAction,
}

/// Immutable animation events are shared between all explosions of a type.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExplosionTimeline {
    events: Arc<[ExplosionEvent]>,
    elapsed_seconds: f32,
    next_event: usize,
    #[serde(default)]
    pending_rendered_actions: Vec<ExplosionAction>,
    #[serde(default)]
    pending_rendered_action_index: usize,
}

impl ExplosionTimeline {
    /// The saved clip events must be the original prefab events. A
    /// checkpoint may advance the clock, never redefine blast radii.
    pub fn valid_recovery(&self, authored: &[ExplosionEvent]) -> bool {
        self.elapsed_seconds.is_finite() && self.elapsed_seconds >= 0.0 &&
        self.next_event <= self.events.len() &&
            self.pending_rendered_action_index <= self.pending_rendered_actions.len() &&
            self.pending_rendered_actions.iter().all(|action|
                self.events[..self.next_event].iter().any(|event| event.action == *action)
            ) &&
        self.events.as_ref() == authored
    }

    pub fn new(events: Arc<[ExplosionEvent]>) -> Self {
        Self {
            events,
            elapsed_seconds: 0.0,
            next_event: 0,
            pending_rendered_actions: Vec::new(),
            pending_rendered_action_index: 0,
        }
    }

    /// Restore an active clip without replaying any event the source already
    /// applied. The source must still be before its terminal Kill event.
    pub fn restore_active_state(&mut self, elapsed_seconds: f32) -> bool {
        if !elapsed_seconds.is_finite() || elapsed_seconds < 0.0 {
            return false;
        }
        let Some(kill_time) = self.events.iter().find_map(|event|
            matches!(event.action, ExplosionAction::Kill).then_some(event.time_seconds)
        ) else {
            return false;
        };
        if elapsed_seconds > kill_time {
            return false;
        }
        self.elapsed_seconds = elapsed_seconds;
        self.pending_rendered_actions.clear();
        self.pending_rendered_action_index = 0;
        self.next_event = self.events.iter()
            // Reapplying an event on its exact timestamp is idempotent and
            // handles Unity snapshots taken before a time-zero animation
            // callback has run.
            .take_while(|event| event.time_seconds < elapsed_seconds)
            .count();
        true
    }

    pub fn advance(&mut self, dt: f32) {
        self.elapsed_seconds += dt;
    }

    pub fn advance_rendered(&mut self, dt: f32) {
        if self.pending_rendered_actions[self.pending_rendered_action_index..]
            .contains(&ExplosionAction::Kill)
        { return; }
        self.advance(dt);
        while let Some(action) = self.take_due() {
            self.pending_rendered_actions.push(action);
            if action == ExplosionAction::Kill { break; }
        }
    }

    pub fn take_rendered_action(&mut self) -> Option<ExplosionAction> {
        let action = self.pending_rendered_actions
            .get(self.pending_rendered_action_index).copied()?;
        self.pending_rendered_action_index += 1;
        if self.pending_rendered_action_index == self.pending_rendered_actions.len() {
            self.pending_rendered_actions.clear();
            self.pending_rendered_action_index = 0;
        }
        Some(action)
    }

    /// Return one event at a time. The world applies each effect and may
    /// immediately end the projectile on Kill without an intermediate Vec.
    pub fn take_due(&mut self) -> Option<ExplosionAction> {
        let event = *self.events.get(self.next_event)?;
        if event.time_seconds > self.elapsed_seconds {
            return None;
        }
        self.next_event += 1;
        Some(event.action)
    }

    pub fn elapsed_seconds(&self) -> f32 {
        self.elapsed_seconds
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projectile_assets::ProjectileAssetCatalog;

    #[test]
    fn frigate_explosion_harmless_and_kill_events() {
        let catalog = ProjectileAssetCatalog::embedded().unwrap();
        let mut clock = ExplosionTimeline::new(
            catalog.by_type(13).unwrap().explosion_events.clone()
        );
        clock.advance(0.49);
        assert_eq!(clock.take_due(), None);
        clock.advance(0.01);
        assert_eq!(clock.take_due(), Some(ExplosionAction::SetHarmless));
        clock.advance(0.3);
        assert_eq!(clock.take_due(), Some(ExplosionAction::Kill));
        assert_eq!(clock.take_due(), None);
    }

    #[test]
    fn fire_tank_growth_and_end_events_are_in_clip_order() {
        let catalog = ProjectileAssetCatalog::embedded().unwrap();
        let mut clock = ExplosionTimeline::new(
            catalog.by_type(15).unwrap().explosion_events.clone()
        );
        clock.advance(2.0);
        let mut actions = Vec::new();
        while let Some(action) = clock.take_due() {
            actions.push(action);
        }
        assert_eq!(actions, [
            ExplosionAction::SetRadius(7.0),
            ExplosionAction::SetRadius(8.0),
            ExplosionAction::SetRadius(9.0),
            ExplosionAction::SetRadius(18.0),
            ExplosionAction::SetHarmless,
            ExplosionAction::Kill,
        ]);
    }

    #[test]
    fn fireship_radius_events_are_applied_in_authored_order() {
        let catalog = ProjectileAssetCatalog::embedded().unwrap();
        let mut clock = ExplosionTimeline::new(
            catalog.by_type(14).unwrap().explosion_events.clone()
        );
        clock.advance(2.9);
        let mut events = Vec::new();
        while let Some(event) = clock.take_due() {
            events.push(event);
        }
        assert_eq!(events, [
            ExplosionAction::SetRadius(1.0),
            ExplosionAction::SetRadius(17.0),
            ExplosionAction::SetRadius(34.0),
            ExplosionAction::SetRadius(51.0),
            ExplosionAction::SetRadius(56.0),
            ExplosionAction::SetHarmless,
            ExplosionAction::Kill,
        ]);
    }
}
