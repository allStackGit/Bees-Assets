

using System.Collections;
using UnityEngine;
using Assets.Scripts.Entities.Ships.Weapons;


namespace Assets.Scripts.Entities.Ships
{
    public class LaserBuilder : Turret
    {
        /// <summary>
        /// The turret is ready to fire when the animation is finished.
        /// </summary>
        //public bool IsReadyForFiring;
        public SpriteRenderer Pupil;
        public LaserBuilderControl LaserBuilderControl;
        public GameObject LaserBuilderAnimation;
        public Animator Animator;
        private bool _rlShotQueued;
        private bool _animatorResetPending;
        private bool _arenaChargeRunning;
        internal bool OwnsArenaAnimation => Level != null && Level.HasOwnedSimulationClock;
        protected bool IsRlShotQueued => _rlShotQueued;
        public override bool RlShotInProgress => IsRlControlled ? _rlShotQueued :
            LaserBuilderAnimation != null && LaserBuilderAnimation.activeSelf;

        public override void Create(Ship ship, ConfigData.WeaponTypes type, ConfigData.WeaponSoundTypes weaponSound, int range, int power, float rateOfFire, float projectileValue, GameObject piece,
            ConfigData.ProjectileTypes projectileType, bool fireAtFrontOfShip, float rotationRate)
        {
            WeaponsData weaponsData = piece.GetComponent<WeaponsData>();
            Animator = weaponsData.Animator;

            base.Create(ship, type, weaponSound, range, power, rateOfFire, projectileValue, piece, projectileType, fireAtFrontOfShip, rotationRate);
            LaserBuilderAnimation = PieceTransform.Find("Laser Animation").gameObject;
            LaserBuilderControl = LaserBuilderAnimation.GetComponent<LaserBuilderControl>();
            LaserBuilderControl.Setup(this);
        }
        public override void ClearData()
        {
            CancelArenaChargeAnimation();
            base.ClearData();
            _rlShotQueued = false;
            LaserBuilderAnimation.SetActive(false);
            Animator.speed = 1f;
            ResetAnimatorWhenSafe();
            //IsReadyForFiring = false;
        }
        public override void Activate()
        {
            base.Activate();
            Animator.enabled = !OwnsArenaAnimation;
            if (_animatorResetPending && !OwnsArenaAnimation)
            {
                ResetAnimatorWhenSafe();
            }
        }
        public override void Deactivate()
        {
            CancelArenaChargeAnimation();
            base.Deactivate();
            _rlShotQueued = false;
            Animator.enabled = false;
        }
        internal void BeginArenaChargeAnimation()
        {
            if (!OwnsArenaAnimation || _arenaChargeRunning || !isActiveAndEnabled)
                return;
            var events = Assets.Scripts.Levels.Level.GetArenaAnimationEvents(Animator, "Fire");
            if (events.Length != 1 || events[0].functionName != "Fire")
                throw new System.InvalidOperationException("Unexpected arena laser charge events.");
            Animator.enabled = false;
            _arenaChargeRunning = true;
            Level.StartArenaRoutine(this, AdvanceArenaCharge(events[0].time));
        }

        internal void CancelArenaChargeAnimation()
        {
            if (_arenaChargeRunning && Level != null)
                Level.CancelArenaRoutines(this);
            _arenaChargeRunning = false;
        }

        private IEnumerator AdvanceArenaCharge(float delay)
        {
            var level = Level;
            float elapsed = 0f;
            while (elapsed + 0.000001f < delay)
            {
                yield return null;
                if (!_arenaChargeRunning || Level != level || !isActiveAndEnabled ||
                    !LaserBuilderAnimation.activeInHierarchy)
                    yield break;
                // FullShipTurret pauses its authored animation when a
                // scripted aim is not aligned. Retain that speed contract.
                elapsed += level.SimulationDeltaTime * Mathf.Max(0f, Animator.speed);
            }
            _arenaChargeRunning = false;
            ActuallyShoot();
        }

        private void ResetAnimatorWhenSafe()
        {
            if (Animator == null)
            {
                _animatorResetPending = false;
                return;
            }

            if (!Animator.isActiveAndEnabled || !Animator.gameObject.activeInHierarchy)
            {
                _animatorResetPending = true;
                return;
            }

            Animator.Rebind();
            Animator.Update(0f);
            _animatorResetPending = false;
        }
        protected override void SendProjectile() // [projectile-method] [note] this doesn't actually send the projectile because we need to wait for the animation to finish
        {
            // Normal gameplay starts the animation when a target/manual point is selected. RL point
            // fire reaches this method only after the shared turret timer has accepted a fire request,
            // so queue the animation here instead of continuously driving it from Aim().
            if (IsRlControlled)
            {
                _rlShotQueued = true;
                LaserBuilderAnimation.SetActive(true);
                BeginArenaChargeAnimation();
            }
        }
        public void ActuallyShoot() // [projectile-method] [note] this actually sends the projectile once the animation is finished
        {
            bool directPointFire = IsRlControlled ? _rlShotQueued : IsFiringManually;
            bool canShoot = !Ship.IsDead && !Ship.IsCeaseFire &&
                (directPointFire || (IsFiringAtAsteroid ? ShouldFireAtAsteroid : ShouldFire)) &&
                CanCompleteQueuedShot();
            bool fired = false;

            if (canShoot)
            {
                base.SendProjectile();
                fired = true;
            }
            _rlShotQueued = false;
            LaserBuilderAnimation.SetActive(false);
            OnShotResolved(fired);

        }
        protected virtual bool CanCompleteQueuedShot()
        {
            return IsAlignedWithTargetPoint;
        }
        protected virtual void OnShotResolved(bool fired) { }
        protected override void SetTargetShip(Ship ship)
        {
            //Debug.Log($"{Name} set target ship to {ship}");
            base.SetTargetShip(ship);
            if (!IsRlControlled)
            {
                LaserBuilderAnimation.SetActive(true);
            }
        }
        protected override void Aim()
        {
            //Debug.Log("Leafcutter aiming");
            //base.Aim();

            if (IsRlControlled)
            {
                TargetPoint = RlTargetPoint;
                IsAlignedWithTargetPoint = true;
                IsFiringAtAsteroid = false;
                if (!_rlShotQueued && LaserBuilderAnimation.activeSelf)
                {
                    LaserBuilderAnimation.SetActive(false);
                }
            }
            else if (IsFiringManually)
            {
                TargetPoint = Stage.InputManager.GetMousePosition();
                IsAlignedWithTargetPoint = true;
            }
            else
            {
                if (ShouldFire)
                {
                    TargetPoint = GetTargetPoint(TargetShip);
                    IsAlignedWithTargetPoint = true;
                    IsFiringAtAsteroid = false;
                }
                else if (ShouldFireAtAsteroid)
                {
                    TargetPoint = TargetAsteroid.GetPosition();
                    IsAlignedWithTargetPoint = true;
                    IsFiringAtAsteroid = true;
                }
                else
                {
                    IsAlignedWithTargetPoint = false;
                    IsFiringAtAsteroid = false;
                }
            }
            MoveTargetingMarker();

            if (IsRlControlled)
            {
                return;
            }

            if ((IsFiringManually && IsAlignedWithTargetPoint) || (IsFiringAtAsteroid && IsAlignedWithTargetPoint))
            {
                LaserBuilderAnimation.SetActive(true);
            }
            else
            {
                if (LaserBuilderAnimation.activeSelf && (!HasTargetShip || Ship.IsCeaseFire || !IsAlignedWithTargetPoint))
                {
                    //Debug.Log($"{Name} has no TargetShip, deactivating animation");
                    LaserBuilderAnimation.SetActive(false);
                }
            }

        }
    }
}
