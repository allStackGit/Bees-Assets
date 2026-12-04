using UnityEngine;

namespace Assets.Scripts.Entities.Ships.Weapons
{
    /// <summary>
    /// Narrow manual-control seam for the dedicated RL experiment. Normal gameplay never enables
    /// this path; when enabled the policy owns turret aim and the request to fire while the existing
    /// turret timer still enforces the weapon's authored rate of fire.
    /// </summary>
    public partial class Turret
    {
        public bool IsRlControlled { get; private set; }
        public bool RlFireRequested { get; private set; }
        private Vector2 _rlTargetPoint;
        private Vector2 _rlAimDirection;
        public virtual bool SupportsIndependentRlAim => true;
        public virtual bool RlShotInProgress => false;
        public bool HasRlDirectionalAim { get; private set; }
        public Vector2 RlAimDirection => HasRlDirectionalAim ? _rlAimDirection : (_rlTargetPoint - GetPosition()).normalized;
        public Vector2 RlTargetPoint => HasRlDirectionalAim
            ? GetPosition() + _rlAimDirection * Mathf.Max(1f, Range)
            : _rlTargetPoint;

        public void SetRlDirectionControl(Vector2 direction, bool fireRequested)
        {
            _rlAimDirection = direction.normalized;
            HasRlDirectionalAim = true;
            UpdateRlControl(fireRequested);
        }

        public void SetRlControl(Vector2 targetPoint, bool fireRequested)
        {
            _rlTargetPoint = targetPoint;
            HasRlDirectionalAim = false;
            UpdateRlControl(fireRequested);
        }

        private void UpdateRlControl(bool fireRequested)
        {
            IsRlControlled = true;
            // Existing projectile implementations use this flag to distinguish point-fire from
            // automatic TargetShip fire. Aim() itself has an RL branch before the mouse-input branch.
            IsFiringManually = true;
            RlFireRequested = fireRequested;
            if (fireRequested)
            {
                global::RlOneVsOneEpisodeCoordinator.RecordFireRequest(Ship, this);
            }
            OnRlControlUpdated();
        }

        public void ClearRlControl()
        {
            IsRlControlled = false;
            RlFireRequested = false;
            _rlTargetPoint = Vector2.zero;
            _rlAimDirection = Vector2.zero;
            HasRlDirectionalAim = false;
            IsFiringManually = false;
            OnRlControlCleared();
        }

        protected virtual void OnRlControlUpdated() { }
        protected virtual void OnRlControlCleared() { }
    }
}
