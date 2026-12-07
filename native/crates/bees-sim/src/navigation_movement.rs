//! Ordinary user/Hive Mind ship steering, sharing ShipMotion/physics with RL.
//!
//! Ported from Ship.Movement.SetMovementVelocity, MoveToTargetCoordinates,
//! MergePathfindingPaths, SkipClosePathWaypoints and EndDestination.
//! This does not choose orders, target ships, squad commands or whether a
//! direct route is blocked. Those game controllers remain separate, and they
//! must supply the real ShipTurningRadius and sprite half-extents.

use std::collections::VecDeque;

use crate::geometry::{
    delta_angle, heading_towards, ship_velocity, Vec2,
};
use crate::movement::{MotionUpdate, ShipMotion};
use crate::navigation_search::NavigationPath;
use crate::timer::ScaledTimer;

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GameMovementProfile {
    /// ConfigData.ShipTurningRadius, calculated from RotationMultiplier.
    pub turning_radius: f32,
    /// Ship.GetHalfWidth/GetHalfHeight (sprite dimensions, not a guess
    /// derived from the physics hull).
    pub half_width: f32,
    pub half_height: f32,
}

impl GameMovementProfile {
    pub fn valid(self) -> bool {
        self.turning_radius.is_finite() && self.turning_radius > 0.0 &&
        self.half_width.is_finite() && self.half_width > 0.0 &&
        self.half_height.is_finite() && self.half_height > 0.0
    }

    fn waypoint_radius(self) -> f32 {
        self.turning_radius.max(self.half_width.min(self.half_height) * 0.75)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct GamePursuit {
    pub target_id: i64,
    pub speed: f32,
    pub advance_destination: bool,
}

/// Route and direct orders are per-ship. The underlying ShipMotion remains
/// the source of truth for pose, velocity, turning rate and speed.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GameShipSteering {
    pub profile: GameMovementProfile,
    /// Authored clearance for collision-asteroid avoidance.
    #[serde(default)]
    pub(crate) path_clearance: Option<i32>,
    pub final_destination: Option<Vec2>,
    pub is_following_path: bool,
    pub remaining_egress_waypoints: usize,
    next_waypoints: VecDeque<Vec2>,
    target_direction: Option<f32>,
    deferred_direct_destination: Option<Vec2>,
    path_failures: u8,
    #[serde(default)]
    route_unavailable: bool,
    failed_path_retry_timer: Option<ScaledTimer>,
    #[serde(default)]
    rendered_failed_path_retry_due: bool,
    /// One-second tracked A* repath gate, using the same scaled fixed step.
    tracked_replan_wait_seconds: f32,
    /// Source Ship._maxSpeed, sampled only when steering writes velocity.
    #[serde(default)]
    velocity_speed: Option<f32>,
    /// Flares use the error before applying the turn, even on a waypoint change.
    #[serde(default)]
    movement_flare_bank: Option<u8>,
    // Older saves stored a pursuit speed override here. CurrentSpeed
    // already lives in the physical checkpoint.
    #[serde(default, skip_serializing, rename = "pursuit_speeds")]
    _legacy_pursuit_speeds: serde::de::IgnoredAny,
}

impl GameShipSteering {
    /// Command recovery requires the actual path cursor, deferral and
    /// one-second replan clock, not a new route from the current position.
    pub fn valid_recovery(&self) -> bool {
        self.profile.valid() &&
        self.path_clearance.is_none_or(|clearance| clearance >= 0) &&
        self.final_destination.is_none_or(|point| point.is_finite()) &&
        self.next_waypoints.iter().all(|point| point.is_finite()) &&
        self.target_direction.is_none_or(|angle| angle.is_finite()) &&
        self.deferred_direct_destination.is_none_or(|point| point.is_finite()) &&
        self.path_failures <= 5 &&
        (!self.route_unavailable || self.failed_path_retry_timer.is_none()) &&
        self.failed_path_retry_timer.is_none_or(|timer| timer.valid_recovery()) &&
        self.tracked_replan_wait_seconds.is_finite() &&
        self.tracked_replan_wait_seconds >= 0.0 &&
        self.velocity_speed.is_none_or(|speed| speed.is_finite() && speed >= 0.0) &&
        self.movement_flare_bank.is_none_or(|bank| bank <= 2)
    }

    pub fn new(profile: GameMovementProfile) -> Option<Self> {
        if !profile.valid() { return None; }
        Some(Self {
            profile, path_clearance: None, final_destination: None,
            is_following_path: false, remaining_egress_waypoints: 0,
            next_waypoints: VecDeque::new(), target_direction: None,
            deferred_direct_destination: None,
            path_failures: 0, route_unavailable: false, failed_path_retry_timer: None,
            rendered_failed_path_retry_due: false,
            tracked_replan_wait_seconds: 0.0,
            velocity_speed: None, movement_flare_bank: None,
            _legacy_pursuit_speeds: serde::de::IgnoredAny,
        })
    }

    /// Unity's tracked target orders replan a still-followed A* route at
    /// most once per second. Direct movement updates are not rate-limited.
    pub fn tracked_replan_ready(&self) -> bool {
        self.tracked_replan_wait_seconds <= 0.0
    }

    pub fn arm_tracked_replan(&mut self) {
        self.tracked_replan_wait_seconds = 1.0;
    }

    pub fn clear_tracked_replan(&mut self) {
        self.tracked_replan_wait_seconds = 0.0;
    }

    pub(crate) fn rocket_flare_bank(&self, motion: &ShipMotion) -> u8 {
        self.movement_flare_bank.unwrap_or_else(|| {
            self.movement_heading(motion).map_or(0, |heading|
                rocket_flare_bank_for_turn(delta_angle(motion.rotation_degrees, heading)))
        })
    }

    fn movement_heading(&self, motion: &ShipMotion) -> Option<f32> {
        if motion.has_target_coordinates {
            Some(heading_towards(motion.target_coordinates - motion.position))
        } else {
            self.target_direction
        }
    }

    /// Direct movement order after the game controller has applied the
    /// Level bounds and checked that no pathfinding is needed.
    pub fn set_direct_destination(
        &mut self,
        motion: &mut ShipMotion,
        destination: Vec2,
    ) -> bool {
        if !motion.mobile || !destination.is_finite() ||
            (motion.is_policy_controlled && !motion.user_controlled) {
            return false;
        }
        if motion.cannot_change_movement_orders {
            self.deferred_direct_destination = Some(destination);
            return false;
        }
        self.next_waypoints.clear();
        self.remaining_egress_waypoints = 0;
        self.is_following_path = false;
        self.final_destination = Some(destination);
        self.target_direction = None;
        self.deferred_direct_destination = None;
        self.failed_path_retry_timer = None;
        self.rendered_failed_path_retry_due = false;
        self.clear_path_failure_history();
        motion.target_coordinates = destination;
        motion.has_target_coordinates = true;
        true
    }

    /// MoveInDirection is also a normal gameplay controller, not an RL
    /// policy action. It clears the old navigation destination.
    pub fn set_direction(&mut self, motion: &mut ShipMotion, direction: f32) -> bool {
        if !motion.mobile || motion.cannot_change_movement_orders ||
            !direction.is_finite() ||
            (motion.is_policy_controlled && !motion.user_controlled) {
            return false;
        }
        self.stop(motion);
        self.target_direction = Some(direction);
        true
    }

    /// Ship.StopMoving clears both active and queued waypoints, and
    /// immediately zeros velocity. Stopping a policy-controlled ship still
    /// uses ShipMotion's established STOP_MOVEMENT sentinel.
    pub fn stop(&mut self, motion: &mut ShipMotion) {
        self.next_waypoints.clear();
        self.target_direction = None;
        self.final_destination = None;
        self.deferred_direct_destination = None;
        self.failed_path_retry_timer = None;
        self.rendered_failed_path_retry_due = false;
        self.clear_path_failure_history();
        self.remaining_egress_waypoints = 0;
        self.is_following_path = false;
        self.clear_tracked_replan();
        motion.has_target_coordinates = false;
        motion.target_coordinates = Vec2::ZERO;
        motion.stop_moving();
        self.movement_flare_bank = None;
    }

    /// Unity MapBorder.OnTriggerEnter2D checks HasTargetDirection, not
    /// HasTargetCoordinates. A normal path/point order therefore survives
    /// border contact; only the source's explicit directional motion stops.
    pub fn has_direction_order(&self) -> bool {
        self.target_direction.is_some()
    }

    pub(crate) fn target_direction(&self) -> Option<f32> {
        self.target_direction
    }

    pub(crate) fn trace_next_waypoints(&self) -> Vec<Vec2> {
        self.next_waypoints.iter().copied().collect()
    }

    pub(crate) fn trace_failed_path_retry_timer(&self) -> Option<ScaledTimer> {
        self.failed_path_retry_timer
    }

    pub(crate) fn trace_path_failures(&self) -> u8 {
        self.path_failures
    }

    pub(crate) fn trace_deferred_direct_destination(&self) -> Option<Vec2> {
        self.deferred_direct_destination
    }

    pub(crate) fn trace_tracked_replan_wait_seconds(&self) -> f32 {
        self.tracked_replan_wait_seconds
    }

    /// Used when the game's controller hands ownership back to the neural
    /// policy. Clear only orders issued through this gameplay route
    /// controller, not arbitrary RL movement/target state.
    pub fn has_game_order(&self) -> bool {
        self.target_direction.is_some() || self.has_point_order()
    }

    pub(crate) fn has_deferred_direct_destination(&self) -> bool {
        self.deferred_direct_destination.is_some()
    }

    pub(crate) fn clear_deferred_direct_destination(&mut self) {
        self.deferred_direct_destination = None;
    }

    pub(crate) fn has_point_order(&self) -> bool {
        self.final_destination.is_some() ||
            self.deferred_direct_destination.is_some() ||
            self.is_following_path ||
            self.failed_path_retry_timer.is_some() ||
            self.rendered_failed_path_retry_due ||
            !self.next_waypoints.is_empty()
    }

    /// Unity ClearPreviousDesintation when an actual path request begins.
    /// The old physics velocity is deliberately retained: Unity clears
    /// movement orders but does not immediately zero Rigidbody velocity.
    pub fn await_path(&mut self, motion: &mut ShipMotion) {
        self.next_waypoints.clear();
        self.target_direction = None;
        self.deferred_direct_destination = None;
        self.failed_path_retry_timer = None;
        self.rendered_failed_path_retry_due = false;
        self.final_destination = None;
        self.remaining_egress_waypoints = 0;
        self.is_following_path = false;
        motion.has_target_coordinates = false;
    }

    /// Called only after request and lifecycle validation. The returned
    /// path excludes its original start cell, as in Unity. Empty search
    /// results cannot become valid movement orders.
    pub fn install_path(
        &mut self,
        motion: &mut ShipMotion,
        path: &NavigationPath,
    ) -> bool {
        if !motion.mobile || path.points.is_empty() ||
            (motion.is_policy_controlled && !motion.user_controlled) ||
            path.points.iter().any(|point| !point.is_finite()) {
            return false;
        }
        self.next_waypoints.clear();
        self.next_waypoints.extend(path.points.iter().copied());
        self.final_destination = path.points.last().copied();
        self.remaining_egress_waypoints = path.egress_point_count;
        self.is_following_path = true;
        self.target_direction = None;
        self.deferred_direct_destination = None;
        self.failed_path_retry_timer = None;
        self.rendered_failed_path_retry_due = false;
        self.clear_path_failure_history();
        self.skip_close_waypoints(motion.position);
        self.advance_waypoint(motion);
        true
    }

    /// Unity MergePathfindingPaths retries failed routes at most five
    /// times, separated by two seconds of ScaledTimer simulation time.
    pub fn failed_path(&mut self, motion: &mut ShipMotion) -> bool {
        let prior_failures = self.path_failures;
        self.stop(motion);
        if prior_failures >= 5 {
            self.route_unavailable = true;
            return false;
        }
        self.path_failures = prior_failures + 1;
        self.failed_path_retry_timer = Some(ScaledTimer::new(2.0, false, false));
        self.rendered_failed_path_retry_due = false;
        true
    }

    pub(crate) fn mark_route_unavailable(&mut self, motion: &mut ShipMotion) {
        self.stop(motion);
        self.route_unavailable = true;
    }

    pub(crate) fn route_unavailable(&self) -> bool { self.route_unavailable }

    pub(crate) fn clear_path_failure_history(&mut self) {
        self.path_failures = 0;
        self.route_unavailable = false;
        self.rendered_failed_path_retry_due = false;
    }

    /// Returns true once on strict elapsed >2s; the Level re-runs
    /// MoveToPoint and its live box cast instead of blindly retrying A*.
    pub fn advance_failed_path_retry(&mut self, dt: f32) -> bool {
        if std::mem::take(&mut self.rendered_failed_path_retry_due) {
            return true;
        }
        let Some(timer) = self.failed_path_retry_timer.as_mut() else {
            return false;
        };
        let Some(due) = timer.begin_update(dt) else { return false };
        timer.finish_update(due);
        self.failed_path_retry_timer = None;
        true
    }

    pub fn advance_rendered_failed_path_retry(&mut self, dt: f32) {
        let due = self.failed_path_retry_timer.as_mut().and_then(|timer|
            timer.begin_update(dt).map(|due| {
                timer.finish_update(due);
            })
        ).is_some();
        if due {
            self.failed_path_retry_timer = None;
            self.rendered_failed_path_retry_due = true;
        }
    }

    pub fn advance_rendered_movement_timers(&mut self, dt: f32) {
        if self.tracked_replan_wait_seconds > 0.0 {
            self.tracked_replan_wait_seconds =
                (self.tracked_replan_wait_seconds - dt).max(0.0);
        }
        self.advance_rendered_failed_path_retry(dt);
    }

    pub fn has_pending_path_retry(&self) -> bool {
        self.failed_path_retry_timer.is_some() ||
            self.rendered_failed_path_retry_due
    }

    fn skip_close_waypoints(&mut self, current_position: Vec2) {
        let radius_sq = self.profile.waypoint_radius().powi(2);
        while self.remaining_egress_waypoints == 0 &&
            self.next_waypoints.len() > 1 &&
            self.next_waypoints.front().is_some_and(|front|
                (*front - current_position).length_squared() < radius_sq) {
            self.next_waypoints.pop_front();
        }
    }

    fn advance_waypoint(&mut self, motion: &mut ShipMotion) {
        if let Some(next) = self.next_waypoints.pop_front() {
            motion.target_coordinates = next;
            motion.has_target_coordinates = true;
            if self.remaining_egress_waypoints > 0 {
                self.remaining_egress_waypoints -= 1;
            }
        } else {
            self.stop(motion);
        }
    }

    /// Called each fixed tick, before shared physics integrates position.
    /// Like Unity, the ship turns by its current RotationSpeed when outside
    /// the three-degree band, then moves at its mutable CurrentSpeed.
    /// A waypoint is consumed only within the runtime ShipTurningRadius.
    ///
    /// RL-controlled non-user ships continue through ShipMotion.fixed_step_rl
    /// instead; they must never be steered by a second training-only system.
    pub fn fixed_step(
        &mut self,
        motion: &mut ShipMotion,
        dt: f32,
    ) -> MotionUpdate {
        self.fixed_step_with_bomber_contact(motion, dt, false)
    }

    /// Striker/YellowJacket.IsCloseEnoughToTargetCoordinates must not
    /// end an unobstructed BombingRun approach merely because the ship
    /// entered its turning radius while its selected target remains in
    /// ProximityCollider.NearbyEnemyShips. The owning CombatWorld supplies
    /// that real trigger/weapon-lease state; route waypoints still finish
    /// normally and other ship orders use the ordinary stop threshold.
    pub fn fixed_step_with_bomber_contact(
        &mut self,
        motion: &mut ShipMotion,
        dt: f32,
        selected_bomber_target_nearby: bool,
    ) -> MotionUpdate {
        self.fixed_step_at(
            motion, dt, selected_bomber_target_nearby, true, None, None, true,
        ).0
    }

    /// A complete Level supplies its shared tenth-tick velocity refresh.
    /// Report whether it retained physical velocity and whether normal
    /// point movement restored its authored or squad speed.
    pub(crate) fn fixed_step_at(
        &mut self, motion: &mut ShipMotion, dt: f32,
        selected_bomber_target_nearby: bool, refresh_velocity: bool,
        pursuit: Option<GamePursuit>, point_speed: Option<f32>,
        advance_replan_clock: bool,
    ) -> (MotionUpdate, bool, bool) {
        // Most game ships never follow a moving A* target. Keep their
        // fixed-step hot path free of needless cooldown arithmetic.
        if advance_replan_clock && self.tracked_replan_wait_seconds > 0.0 {
            self.tracked_replan_wait_seconds =
                (self.tracked_replan_wait_seconds - dt).max(0.0);
        }
        if !motion.mobile ||
            (motion.is_policy_controlled && !motion.user_controlled) {
            return (MotionUpdate::NotPolicyControlled, false, false);
        }
        if !motion.cannot_change_movement_orders {
            if let Some(destination) = self.deferred_direct_destination.take() {
                self.set_direct_destination(motion, destination);
            }
        }
        let Some(desired_heading) = self.movement_heading(motion) else {
            return (MotionUpdate::NotPolicyControlled, false, false);
        };
        let old_rotation = motion.rotation_degrees;
        let turn_error = delta_angle(old_rotation, desired_heading);
        let turning = turn_error.abs() > 3.0;
        self.movement_flare_bank = Some(rocket_flare_bank_for_turn(turn_error));
        if turning {
            motion.rotation_degrees += (dt * motion.rotation_speed_degrees_per_second).copysign(turn_error);
        }
        let preserve_velocity = !turning && !refresh_velocity &&
            self.velocity_speed == Some(motion.current_speed) &&
            motion.body_velocity.length_squared() > 0.0;
        if !preserve_velocity {
            self.velocity_speed = Some(motion.current_speed);
            motion.body_velocity = ship_velocity(motion.current_speed, motion.rotation_degrees);
        }
        motion.is_moving = true;
        let mut restored_speed = false;
        if motion.has_target_coordinates {
            let arrived = (motion.target_coordinates - motion.position).length_squared() <
                self.profile.turning_radius.powi(2) &&
                !(selected_bomber_target_nearby && !self.is_following_path);
            let pursuit = pursuit.filter(|_| !arrived && !motion.cannot_change_movement_orders);
            if arrived || pursuit.is_some_and(|pursuit| pursuit.advance_destination) {
                self.skip_close_waypoints(motion.position);
                self.advance_waypoint(motion);
            }
            // Arrival still restores the point speed. A valid pursuit takes
            // priority even when the half-range check finished the route.
            if let Some(pursuit) = pursuit {
                motion.current_speed = pursuit.speed.min(motion.base_speed);
            } else if !motion.cannot_change_movement_orders {
                if let Some(speed) = point_speed {
                    let speed = speed.min(motion.base_speed);
                    restored_speed = motion.current_speed != speed;
                    motion.current_speed = speed;
                }
            }
        }
        (MotionUpdate::Applied {
            rotation_delta_degrees: motion.rotation_degrees - old_rotation,
        }, preserve_velocity && motion.is_moving, restored_speed)
    }
}

pub(crate) fn rocket_flare_bank_for_turn(angle: f32) -> u8 {
    if angle < -5.0 { 1 } else if angle > 5.0 { 2 } else { 0 }
}
