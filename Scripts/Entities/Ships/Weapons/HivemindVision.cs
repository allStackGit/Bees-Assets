using Assets.Scripts.Entities;
using Assets.Scripts.Levels;
using Assets.Scripts.Levels.Commands;
using UnityEngine;

namespace Assets.Scripts.Entities.Ships.Weapons
{
    // A collider for identifying ships and strategic objects to the Hive Mind.
    public class HiveMindVision : MonoBehaviour
    {
        public CircleCollider2D Collider;
        public Ship Ship;
        public int Range;

        public void Create(Ship ship)
        {
            Ship = ship;
            Range = GetEffectiveRange(Ship);
            Collider.radius = Range;
        }

        internal static int GetEffectiveRange(Ship ship)
        {
            if (ship == null)
            {
                return 0;
            }

            return ship.Sight != 0 ? ship.Sight : ship.MaxRange;
        }

        public void Activate()
        {
            Collider.enabled = true;
            enabled = true;
        }

        /// <summary>
        /// Shared geometric visibility test used by RL perception. The target may be a ship,
        /// obstacle, asteroid, wall or MapObject. Collider geometry is preferred so very large
        /// objects become visible when their edge enters sight rather than only when their center does.
        /// </summary>
        public bool CanSee(Collider2D targetCollider, Vector2 fallbackLevelPosition)
        {
            return TryPrepareSight(out SightQuery query) &&
                query.CanSee(targetCollider, fallbackLevelPosition);
        }

        internal bool TryPrepareSight(out SightQuery query)
        {
            if (Ship == null || Ship.IsDead || Ship.Level == null || !enabled ||
                Collider == null || !Collider.enabled || Range <= 0)
            {
                query = default;
                return false;
            }

            query = new SightQuery(Ship.Level, Ship.GetPosition(), Range);
            return true;
        }

        // The entire synchronous visibility pass uses the same observer
        // position and range. Avoid repeated native transform reads and
        // world-coordinate conversions for every target.
        internal readonly struct SightQuery
        {
            private readonly Level _level;
            private readonly Vector2 _position;
            private readonly Vector2 _worldPosition;
            private readonly int _rangeSquared;

            internal SightQuery(Level level, Vector2 position, int range)
            {
                _level = level;
                _position = position;
                _worldPosition = PathfinderObstacleScope.LevelToWorld(level, position);
                _rangeSquared = range * range;
            }

            internal bool CanSee(Collider2D targetCollider, Vector2 fallbackLevelPosition)
            {
                Vector2 target = targetCollider != null && targetCollider.enabled
                    ? Closest(targetCollider)
                    : fallbackLevelPosition;
                return (target - _position).sqrMagnitude <= _rangeSquared;
            }

            internal bool CanSee(Collider2D targetCollider, Transform fallbackTransform)
            {
                // Only read the target transform if collider geometry is
                // unavailable; the geometric path never uses the center.
                Vector2 target = targetCollider != null && targetCollider.enabled
                    ? Closest(targetCollider)
                    : (Vector2)fallbackTransform.localPosition;
                return (target - _position).sqrMagnitude <= _rangeSquared;
            }

            private Vector2 Closest(Collider2D collider)
            {
                return PathfinderObstacleScope.WorldToLevel(
                    _level, collider.ClosestPoint(_worldPosition));
            }
        }

        private Ship _shipEnter;
        private MiningAsteroid _miningAsteroidEnter;

        protected void OnTriggerEnter2D(Collider2D collider)
        {
            _shipEnter = collider.GetComponentInParent<Ship>();
            if (_shipEnter != null)
            {
                RecordShipSighting();
                return;
            }

            _miningAsteroidEnter = collider.GetComponentInParent<MiningAsteroid>();
            if (_miningAsteroidEnter != null && Ship != null && Ship.IsHiveMindControlled && !Ship.IsDead &&
                Ship.Level != null && !_miningAsteroidEnter.IsDead)
            {
                Ship.Level.State.RecordHiveMindMiningAsteroidSighting(Ship, _miningAsteroidEnter);
            }
        }

        private void RecordShipSighting()
        {
            if (!Ship.IsHiveMindControlled || Ship.IsDead || _shipEnter == null || _shipEnter.IsDead || _shipEnter.Side == Ship.Side)
            {
                return;
            }

            GameState state = Ship.Level.State;

            // Record the observer relationship and first-side-wide sighting in one incremental
            // operation. The previous implementation rebuilt the entire side visibility set for
            // every pairwise trigger enter, which caused first contact between dense squads to
            // multiply main-thread work dramatically.
            bool isFirstSideWideSighting = state.RecordHiveMindSighting(Ship, _shipEnter);
            FreezeDiagnostics.RecordHiveMindSightEnter(Ship.Level, isFirstSideWideSighting);
            if (!isFirstSideWideSighting)
            {
                return;
            }

            // Scout-spawned Beacons credit vision to their parent Scout command. Ordinary
            // Beacons are independent squad members and must credit their own live squad.
            Squad rewardSquad = Ship.ShipType == ConfigData.ShipTypes.Beacon && Ship.IsMinionShip
                ? Ship.MotherSquad
                : Ship.Squad;
            if (rewardSquad == null || rewardSquad.IsDead || !rewardSquad.HasCommand || rewardSquad.GetCommand() == null)
            {
                return;
            }

            // Only the first side-wide sighting earns command TSV. Recording visibility itself
            // above does not depend on there being an active command.
            rewardSquad.GetCommand().Tsv += (int)Mathf.Clamp(
                _shipEnter.Tsv * ConfigData.TsvMultiplierForVision,
                ConfigData.MinimumTsvValueForSeeingAShip,
                ConfigData.MaximumTsvValueForSeeingAShip);

            if (rewardSquad.GetCommand().CommandType == ConfigData.CommandTypes.Scouting)
            {
                ((Scouting)rewardSquad.GetCommand()).FoundNewShips();
            }
        }

        public void Deactivate()
        {
            Collider.enabled = false;
            enabled = false;
        }
    }
}
