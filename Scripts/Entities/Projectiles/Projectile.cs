using System.Collections.Generic;
using Assets.Scripts.Data;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels;
using Assets.Scripts.Levels.Commands;
using Assets.Scripts.Scenes;
using UnityEngine;

namespace Assets.Scripts.Entities.Projectiles
{
    public class Projectile : Entity
    {
        public int Power, Range;
        public double Speed;
        public Ship Shooter, Target;
        public FleetShip FleetShip;
        public SavedSquad SavedSquad;
        public Weapon Weapon;
        public Vector2 StartingPosition;
        public float Angle;
        public GameObject Explosion;
        public HashSet<Ship> ShipsToIgnore = new HashSet<Ship>(ReferenceIdentityComparer<Ship>.Instance);
        public Queue<Ship> CollidingQueue = new Queue<Ship>();
        public Queue<Obstacle> CollidingObstacleQueue = new Queue<Obstacle>();
        public string Name;
        public ConfigData.ProjectileTypes Type;
        public bool HasExplosion, ShipIsDead, HasBody, HasCollider;
        public bool HasNecessaryAnimation;
        public Animator Animator;
        public bool IsDead;
        public long CommandOutcomeId;
        // Identity of the actual turret-fired shot, shared by explosion/split continuations.
        public long RlRootProjectileId { get; private set; }
        // Bypasses all additional per-frame work outside tracked RL turret shots.
        internal bool RlTrackShot { get; set; }
        private Vector2 _previousRlShotPosition;
        private bool _rlTravelComplete;
        private ShipDamageStatus _damageReservation;
        private int _reservedDamageAmount;

        public override void Create(Stage stage)
        {
            base.Create(stage);
            if (!Stage.IsTraining && HasExplosion)
            {
                Explosion = Instantiate(Stage.Prefabs.ConvertProjectileTypeToExplosionAnimation[Type], Vector2.zero, Quaternion.identity);
                Explosion.gameObject.SetActive(false);
            }
            else
            {
                HasExplosion = false;
            }
            Name = name;
            if (!Stage.IsRendering && !HasNecessaryAnimation)
            {
                Destroy(Animator);
            }
            Deactivate();
        }

        public virtual void Setup(Level level, Weapon weapon, Ship shooter, Ship target, Vector2 startingPosition, float angle, int range, int power)
        {
            ClearData();
            Level = level;
            Id = Level.State.GetId();
            RlRootProjectileId = Id;
            Weapon = weapon;
            Shooter = shooter;
            Target = target;
            Range = range;
            Power = power;
            Angle = angle;
            if (!Stage.IsTraining)
            {
                Name = $"{Shooter.Name}: {Type} - #{Id}";
                gameObject.name = Name;
            }
            StartingPosition = startingPosition;
            _previousRlShotPosition = startingPosition;
            Assets.Scripts.Levels.Level.AttachArenaObject(Transform, Level.Map.Transform);
            Transform.localPosition = StartingPosition;
            IsDead = false;
            Level.State.AddProjectile(this);
            Rotation = -(Angle * Mathf.Rad2Deg);
            FleetShip = shooter.FleetShip;
            SavedSquad = shooter.Squad.SavedSquad;

            // A projectile can land after its firing command has finalized and the squad has
            // begun another command. Snapshot the stable server outcome ID now rather than
            // reading the shooter's current command when damage eventually lands.
            Command firingCommand = shooter.Squad?.GetCommand();
            CommandOutcomeId = firingCommand != null && firingCommand.IsHiveMindCommand
                ? firingCommand.OutcomeId
                : 0;

            _damageReservation = target != null ? Level.State.GetShipDamageStatus(shooter.Side, target) : null;
            _reservedDamageAmount = target != null ? power : 0;
            Activate();
            if (HasBody)
            {
                SetMovement();
            }
        }

        public virtual void ClearData()
        {
            ShipsToIgnore.Clear();
            CollidingQueue.Clear();
            CollidingObstacleQueue.Clear();
            ShipIsDead = false;
            CommandOutcomeId = 0;
            RlRootProjectileId = 0;
            RlTrackShot = false;
            _rlTravelComplete = false;
            _damageReservation = null;
            _reservedDamageAmount = 0;
        }

        public void InheritCommandAttributionFrom(Projectile source)
        {
            CommandOutcomeId = source != null ? source.CommandOutcomeId : 0;
            RlRootProjectileId = source != null ? source.RlRootProjectileId : 0;
            if (source != null && source.RlTrackShot)
            {
                global::RlProjectileNearMissTelemetry.Continuation(this);
            }
        }

        public virtual void Kill()
        {
            if (IsDead)
            {
                return;
            }

            if (RlTrackShot)
            {
                global::RlProjectileNearMissTelemetry.Ended(this);
            }
            RemoveDamageSentEntry();
            Shooter?.ProjectilesInFlight.Remove(this);
            IsDead = true;
            Level.State.RemoveProjectile(this);
            Stage.Pool.ReturnProjectileToPool(this);
            Deactivate();
        }

        public virtual void ContactTarget(Ship target)
        {
            KillSequence();
        }

        private readonly Vector3 _reverse = new Vector3(0, 0, 180);
        public virtual void KillSequence()
        {
            if (HasExplosion)
            {
                Explosion.transform.parent = Level.Map.Transform;
                Explosion.transform.localPosition = GetPosition();
                Explosion.transform.eulerAngles = Transform.eulerAngles - _reverse;
                Explosion.SetActive(true);
            }
            Kill();
        }

        public virtual void ContactObstacle(Obstacle obstacle)
        {
            if (obstacle.IsDead)
            {
                return;
            }

            if (obstacle.ObstacleType == ConfigData.ObstacleTypes.MapBorder)
            {
                Kill();
                return;
            }

            if (obstacle.ObstacleType == ConfigData.ObstacleTypes.CollisionAsteroid)
            {
                DamageObstacle((CollisionAsteroid)obstacle);
            }
            else if (obstacle.ObstacleType == ConfigData.ObstacleTypes.StaticObstacle)
            {
                global::RlOneVsOneEpisodeCoordinator.RecordProjectileStaticObstacleImpact(
                    this,
                    obstacle);
            }
            KillSequence();
        }

        public void DamageObstacle(CollisionAsteroid asteroid)
        {
            if (asteroid == null || asteroid.IsDead)
            {
                return;
            }

            asteroid.Health -= Power;
            if (asteroid.Health <= 0)
            {
                // Includes direct projectiles and their explosion projectiles. Record before
                // Kill returns pooled asteroids (and shards) to their respective pools.
                global::RlOneVsOneEpisodeDiagnostics.RecordCollisionAsteroidProjectileKill(Shooter, asteroid);
                asteroid.Kill(false);
            }
            else if (asteroid.CheckForCrackedSprite())
            {
                asteroid.SwitchToCrackedSprite();
            }
        }

        internal void AdvanceArenaFixedScripts() => FixedUpdate();

        protected bool ArenaFixedScriptsAllowed => Level == null ||
            !Level.HasOwnedSimulationClock || Level.IsAdvancingArenaFixedScripts;

        protected virtual void FixedUpdate()
        {
            if (!ArenaFixedScriptsAllowed)
                return;
            using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.ProjectileFixedUpdate);
            if (IsDead)
            {
                return;
            }
            // Defer cleanup to LevelOver, but do not resolve another collision,
            // near miss or hit after a side has already lost its last squad.
            if (Level != null && Level.State != null && Level.State.GameOver &&
                global::RlOneVsOneTrainingBootstrap.IsActiveFor(Level.Stage))
            {
                return;
            }

            if (RlTrackShot && !_rlTravelComplete)
            {
                _rlTravelComplete = !global::RlProjectileNearMissTelemetry.Travel(this, _previousRlShotPosition);
                if (!_rlTravelComplete)
                {
                    _previousRlShotPosition = GetPosition();
                }
            }

            if (CollidingQueue.Count > 0)
            {
                ShipCollision(CollidingQueue.Dequeue());
                if (IsDead)
                {
                    return;
                }
            }
            if (CollidingObstacleQueue.Count > 0)
            {
                ContactObstacle(CollidingObstacleQueue.Dequeue());
                if (IsDead)
                {
                    return;
                }
            }
            if (DistanceToPoint(StartingPosition) > Range)
            {
                Kill();
            }
        }

        public void TransferDamageReservationTo(Projectile recipient)
        {
            if (recipient == null || ReferenceEquals(recipient, this))
            {
                return;
            }

            recipient._damageReservation = _damageReservation;
            recipient._reservedDamageAmount = _reservedDamageAmount;
            _damageReservation = null;
            _reservedDamageAmount = 0;
        }

        public virtual void RemoveDamageSentEntry()
        {
            if (_damageReservation == null)
            {
                _reservedDamageAmount = 0;
                return;
            }

            if (_damageReservation.TotalDamageSentToShip >= _reservedDamageAmount)
            {
                _damageReservation.TotalDamageSentToShip -= _reservedDamageAmount;
            }
            else
            {
                _damageReservation.TotalDamageSentToShip = 0;
            }
            _damageReservation = null;
            _reservedDamageAmount = 0;
        }

        protected void SetMovement()
        {
            Transform.eulerAngles = Vector3.forward * Rotation;
            Body.linearVelocity = new Vector2((float)(-Speed * Mathf.Sin(Angle)), (float)(-Speed * Mathf.Cos(Angle)));
        }

        private GameObject _collidingThing;
        protected virtual void OnTriggerEnter2D(Collider2D collider)
        {
            _collidingThing = collider.gameObject;
            if (_collidingThing.CompareTag("Ship"))
            {
                CollidingQueue.Enqueue(_collidingThing.GetComponent<Ship>());
            }
            else if (_collidingThing.CompareTag("Obstacle"))
            {
                CollidingObstacleQueue.Enqueue(_collidingThing.GetComponent<Obstacle>());
            }
        }

        private int _originalPower;
        protected virtual void ShipCollision(Ship ship)
        {
            if (ProjectileDamagePolicy.CanBasicProjectileDamage(
                Shooter.Side,
                Shooter.ShipType,
                ship.Side,
                ShipsToIgnore.Contains(ship)))
            {
                _originalPower = Power;
                int healthBefore = ship.Health;
                if (RlTrackShot)
                {
                    global::RlProjectileNearMissTelemetry.EnemyContact(this, ship);
                }
                ContactTarget(ship);
                Ship.LogAttackingDamage(_originalPower, Shooter, FleetShip, SavedSquad, ship, CommandOutcomeId);
                if (ship.Health < healthBefore)
                {
                    global::RlOneVsOneCombatTelemetry.RecordProjectileEnemyHit(this, ship);
                }
            }
        }

        public override void Activate()
        {
            if (HasBody)
            {
                Body.simulated = true;
            }
            if (Stage.IsRendering)
            {
                SpriteRenderer.enabled = true;
                Animator.enabled = true;
                Animator.Rebind();
                Animator.Update(0f);
            }
            else if (HasNecessaryAnimation)
            {
                Animator.enabled = true;
            }
            enabled = true;
        }

        public override void Deactivate()
        {
            if (HasBody)
            {
                Body.simulated = false;
            }
            if (Stage.IsRendering)
            {
                SpriteRenderer.enabled = false;
                Animator.enabled = false;
            }
            else if (HasNecessaryAnimation)
            {
                Animator.enabled = false;
            }
            enabled = false;
        }
    }
}
