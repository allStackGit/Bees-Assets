using Assets.Scripts;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Projectiles;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels;
using System.Collections.Generic;
using Unity.MLAgents.Sensors;
using UnityEngine;

/// <summary>
/// Fixed-shape tactical perception for the shared combat policy. GameState/Hive Mind memory may
/// track arbitrarily many discovered objects; each controlled ship receives a bounded deterministic
/// subset plus permanently reserved capability/objective channels.
/// </summary>
internal sealed class RlCombatPerception
{
    internal const int ShipTypeObservationSize = 1;
    internal const int WeaponTypeObservationSize = 1;
    internal const int MapObjectTypeBitCount = 4;

    internal const int MaxObservedAllies = 64;
    internal const int MaxObservedEnemies = 64;
    internal const int MaxObservedMiningAsteroids = 8;
    internal const int MaxObservedMapObjects = 64;
    internal const int MaxObservedCollisionAsteroids = 48;
    internal const int MaxWeaponSlots = 5;
    internal const int MaxObservedEnemyWeaponMounts = 0;

    internal const int NavigationGridSize = 21;
    internal const int NavigationGridCellCount = NavigationGridSize * NavigationGridSize;
    internal const float NavigationGridCellSize = 6f;
    internal const int ExplorationGridSize = RlTeamExplorationGrid.Size;
    internal const int ExplorationGridCellCount = RlTeamExplorationGrid.CellCount;

    internal const int ShipIdentityObservationSize = 1;
    internal const int CommunicationObservationSize = 4;
    internal const int SelfObservationSize = 24 + ShipIdentityObservationSize;
    internal const int CapabilityObservationSize = 12;
    internal const int EntityCoreObservationSize = 15;
    internal const int SelfWeaponObservationSize = 15;
    internal const int ObservedWeaponObservationSize = 5;
    internal const int MaxObservedEntityWeaponSlots = MaxWeaponSlots;
    internal const int EntityObservationSize = EntityCoreObservationSize + ShipIdentityObservationSize + MaxObservedEntityWeaponSlots * ObservedWeaponObservationSize;
    internal const int AllyObservationSize = EntityObservationSize + CommunicationObservationSize;
    internal const int ParentCarrierObservationSize = EntityObservationSize;
    internal const int EnemyWeaponMountObservationSize = 0;
    internal const float ProjectileSpeedObservationMax = 200f;
    internal const int MiningAsteroidObservationSize = 7;
    internal const int MapObjectObservationSize = 12;
    internal const int CollisionAsteroidObservationSize = 11;
    internal const int ObjectiveObservationSize = 16;
    internal const int ObservationSize = SelfObservationSize +
        CapabilityObservationSize +
        ParentCarrierObservationSize +
        MaxObservedAllies * AllyObservationSize +
        MaxObservedEnemies * EntityObservationSize +
        MaxWeaponSlots * SelfWeaponObservationSize +
        MaxObservedMiningAsteroids * MiningAsteroidObservationSize +
        MaxObservedMapObjects * MapObjectObservationSize +
        MaxObservedCollisionAsteroids * CollisionAsteroidObservationSize +
        ObjectiveObservationSize +
        NavigationGridCellCount +
        ExplorationGridCellCount;

    private const int GenericMapObjectObservationType = 2;
    private const int FireTankObservationType = 3;
    private const float LocalDistanceScale = 40f;

    private readonly struct ObservedMiningAsteroid
    {
        internal readonly int Id;
        internal readonly Vector2 Position;
        internal readonly Vector2 HalfExtents;
        internal readonly float ResourceFraction;
        internal readonly float Activity;

        internal ObservedMiningAsteroid(int id, Vector2 position, Vector2 halfExtents, float resourceFraction, float activity)
        {
            Id = id;
            Position = position;
            HalfExtents = halfExtents;
            ResourceFraction = resourceFraction;
            Activity = activity;
        }
    }

    private readonly struct ObservedMapObject
    {
        internal readonly int Id;
        internal readonly int Type;
        internal readonly Vector2 Position;
        internal readonly Vector2 HalfExtents;
        internal readonly float HealthFraction;
        internal readonly float Activity;
        internal readonly bool Targetable;

        internal ObservedMapObject(
            int id,
            int type,
            Vector2 position,
            Vector2 halfExtents,
            float healthFraction,
            float activity,
            bool targetable)
        {
            Id = id;
            Type = type;
            Position = position;
            HalfExtents = halfExtents;
            HealthFraction = healthFraction;
            Activity = activity;
            Targetable = targetable;
        }
    }

    private readonly struct ObservedCollisionAsteroid
    {
        internal readonly int Id;
        internal readonly Vector2 Position;
        internal readonly Vector2 HalfExtents;
        internal readonly float Rotation;
        internal readonly Vector2 Velocity;
        internal readonly float HealthFraction;

        internal ObservedCollisionAsteroid(
            int id,
            Vector2 position,
            Vector2 halfExtents,
            float rotation,
            Vector2 velocity,
            float healthFraction)
        {
            Id = id;
            Position = position;
            HalfExtents = halfExtents;
            Rotation = rotation;
            Velocity = velocity;
            HealthFraction = healthFraction;
        }
    }

    // A decision observes a single synchronous simulation state. Cache
    // native transform reads once, not twice per sort comparison.
    private readonly struct ObservedShip : System.IComparable<ObservedShip>
    {
        internal readonly Ship Ship;
        internal readonly Vector2 Position;
        private readonly float _distanceSquared;
        private readonly int _type;
        private readonly long _fleetId;
        private readonly long _id;

        internal ObservedShip(Ship ship, Vector2 origin)
        {
            Ship = ship;
            Position = ship.GetPosition();
            _distanceSquared = (Position - origin).sqrMagnitude;
            _type = (int)ship.ShipType;
            _fleetId = ship.FleetShip != null ? ship.FleetShip.Id : long.MaxValue;
            _id = ship.Id;
        }

        public int CompareTo(ObservedShip other)
        {
            int compare = _distanceSquared.CompareTo(other._distanceSquared);
            if (compare != 0) return compare;
            compare = _type.CompareTo(other._type);
            if (compare != 0) return compare;
            compare = _fleetId.CompareTo(other._fleetId);
            return compare != 0 ? compare : _id.CompareTo(other._id);
        }
    }

    private readonly List<ObservedShip> _allyCandidates = new List<ObservedShip>();
    private readonly List<ObservedShip> _enemyCandidates = new List<ObservedShip>();
    private readonly List<ObservedMiningAsteroid> _miningAsteroidCandidates = new List<ObservedMiningAsteroid>();
    private readonly List<ObservedMapObject> _mapObjectCandidates = new List<ObservedMapObject>();
    private readonly List<ObservedCollisionAsteroid> _collisionAsteroidCandidates = new List<ObservedCollisionAsteroid>();
    private readonly float[] _navigationOccupancy = new float[NavigationGridCellCount];
    private readonly float[] _policyNavigationOccupancy = new float[NavigationGridCellCount];

    // Each team uses one of four quarter-turn frames for its entire episode.
    // Precompute the exact existing policy-to-world slot permutations rather
    // than repeating hundreds of modulo/coordinate transformations per action.
    private static readonly int[][] NavigationPolicyToWorld = BuildNavigationPolicyToWorld();
    private static readonly int[][] ExplorationPolicyToWorld = BuildExplorationPolicyToWorld();

    private static int[][] BuildNavigationPolicyToWorld()
    {
        int[][] indices = new int[4][];
        for (int turns = 0; turns < indices.Length; turns++)
        {
            indices[turns] = new int[NavigationGridCellCount];
            for (int index = 0; index < NavigationGridCellCount; index++)
            {
                indices[turns][index] = RlPolicyCoordinateFrame.WorldGridIndexForPolicyIndex(
                    index, NavigationGridSize, turns);
            }
        }
        return indices;
    }

    private static int[][] BuildExplorationPolicyToWorld()
    {
        int[][] indices = new int[4][];
        for (int turns = 0; turns < indices.Length; turns++)
        {
            indices[turns] = new int[ExplorationGridCellCount];
            for (int index = 0; index < ExplorationGridCellCount; index++)
            {
                indices[turns][index] = PolicyGridIndexToWorldIndex(
                    index, ExplorationGridSize, turns);
            }
        }
        return indices;
    }

    internal void Collect(Ship ship, int side, VectorSensor sensor, int frameQuarterTurns, int teamId = -1)
    {
        Vector2 origin = ship.GetPosition();
        int sideStartingTsv = RlOneVsOneEpisodeCoordinator.GetStartingTsv(ship.Level, side);
        AddSelfObservations(ship, side, sensor, origin, frameQuarterTurns, teamId);
        AddCapabilityObservations(ship, sensor, sideStartingTsv);
        AddParentCarrierObservations(ship, sensor, origin, frameQuarterTurns, sideStartingTsv);
        CollectAllies(ship, side, origin);
        AddAllySlots(sensor, _allyCandidates, MaxObservedAllies, origin, frameQuarterTurns, sideStartingTsv);
        CollectVisibleEnemies(ship, side, origin);
        AddEntitySlots(sensor, _enemyCandidates, MaxObservedEnemies, origin, frameQuarterTurns, sideStartingTsv);
        AddWeaponSlots(ship, sensor, frameQuarterTurns);
        CollectVisibleMiningAsteroids(ship, side, origin);
        AddMiningAsteroidSlots(sensor, origin, frameQuarterTurns);
        CollectVisibleMapObjects(ship, side, origin);
        AddMapObjectSlots(sensor, origin, frameQuarterTurns);
        CollectVisibleEnvironment(ship, side, origin);
        AddCollisionAsteroidSlots(sensor, origin, frameQuarterTurns);
        AddObjectiveObservations(sensor);
        AddNavigationGridObservations(sensor, frameQuarterTurns);
        AddExplorationGridObservations(ship.Level, side, sensor, frameQuarterTurns);
    }

    private static void AddSelfObservations(
        Ship ship,
        int side,
        VectorSensor sensor,
        Vector2 position,
        int frameQuarterTurns,
        int teamId)
    {
        AddShipIdentityObservation(sensor, ship);
        AddShipTypeObservation(sensor, ship.ShipType);
        Level level = ship.Level;
        Vector2 normalizedPosition = new Vector2(
            NormalizeSignedCoordinate(position.x, level.MinX, level.MaxX),
            NormalizeSignedCoordinate(position.y, level.MinY, level.MaxY));
        normalizedPosition = RlPolicyCoordinateFrame.WorldToPolicy(normalizedPosition, frameQuarterTurns);
        sensor.AddObservation(normalizedPosition.x);
        sensor.AddObservation(normalizedPosition.y);

        Vector2 levelSize = RlPolicyCoordinateFrame.TransformExtents(
            new Vector2(
                Mathf.Max(0f, level.MaxX - level.MinX),
                Mathf.Max(0f, level.MaxY - level.MinY)),
            frameQuarterTurns);
        sensor.AddObservation(NormalizePositive(levelSize.x, 100f));
        sensor.AddObservation(NormalizePositive(levelSize.y, 100f));
        AddHeading(sensor, ship.Rotation, frameQuarterTurns);
        sensor.AddObservation(GetHealthFraction(ship));
        sensor.AddObservation(NormalizePositive(ship.Speed, 20f));
        sensor.AddObservation(NormalizePositive(GetObservedCurrentSpeed(ship), 20f));
        sensor.AddObservation(NormalizePositive(ship.RotationSpeed, 240f));
        sensor.AddObservation(NormalizePositive(ship.LongestSide, 10f));
        sensor.AddObservation(NormalizePositive(HiveMindVision.GetEffectiveRange(ship), 80f));
        sensor.AddObservation(NormalizePositive(ship.MaxRange, 80f));
        sensor.AddObservation(NormalizePositive(ship.Firepower, 200f));
        sensor.AddObservation(ship.IsMobile &&
            !RlOneVsOneTrainingBootstrap.OptionsFor(level).MovementDisabledForTeam(teamId) ? 1f : 0f);
        sensor.AddObservation(ship.IsBomber ? 1f : 0f);
        sensor.AddObservation(ship.IsCarrierShip ? 1f : 0f);
        sensor.AddObservation(ship.HasWeapons ? 1f : 0f);
        sensor.AddObservation(ship.HasTurrets ? 1f : 0f);
        sensor.AddObservation(HasSpecialAction(ship) ? 1f : 0f);
        sensor.AddObservation(GetSpecialReadiness(ship));

        GameState state = level.State;
        sensor.AddObservation(NormalizePositive(CountLiveShips(state.GetShips(side)), 64f));
        sensor.AddObservation(NormalizePositive(CountLiveEnemyShips(state.Ships, side), 64f));
    }

    internal static float NormalizeMinedValueForPolicy(int minedTsv, int receivingSideStartingTsv)
    {
        // Monotonic bounded encoding of the same ratio used by the economic reward:
        // equal-to-starting value => 0.5, 3x starting value => 0.75.
        return NormalizePositive(Mathf.Max(0, minedTsv), Mathf.Max(1, receivingSideStartingTsv));
    }

    private static int GetShipMinedTsv(Ship ship)
    {
        return ship?.FleetShip != null ? Mathf.Max(0, ship.FleetShip.MineralsMinedThisLevel) : 0;
    }

    private static int CountLiveShips(List<Ship> ships)
    {
        int count = 0;
        if (ships == null)
        {
            return count;
        }

        for (int i = 0; i < ships.Count; i++)
        {
            Ship candidate = ships[i];
            if (candidate != null && !candidate.IsDead)
            {
                count++;
            }
        }
        return count;
    }

    private static int CountLiveEnemyShips(List<Ship> ships, int observerSide)
    {
        int count = 0;
        for (int i = 0; i < ships.Count; i++)
        {
            Ship candidate = ships[i];
            if (candidate != null && !candidate.IsDead && candidate.Side != observerSide)
            {
                count++;
            }
        }
        return count;
    }

    private static void AddCapabilityObservations(Ship ship, VectorSensor sensor, int sideStartingTsv)
    {
        bool isCarrierChild = ship is CarrierShip;
        bool hasLiveCarrier = isCarrierChild && ((CarrierShip)ship).Carrier != null && !((CarrierShip)ship).Carrier.IsDead;

        sensor.AddObservation(HasSpecialAction(ship) ? 1f : 0f);
        sensor.AddObservation(GetSpecialReadiness(ship));
        sensor.AddObservation(GetSpecialResourceFraction(ship));
        sensor.AddObservation(GetSpecialCooldownFraction(ship));
        sensor.AddObservation(GetSpecialPhase(ship));
        sensor.AddObservation(RlOneVsOneAgent.CanUseMiningAction(ship) ? 1f : 0f);
        sensor.AddObservation(RlOneVsOneAgent.CanUseHealingAction(ship) ? 1f : 0f);
        sensor.AddObservation(RlOneVsOneAgent.CanUseWarpAction(ship) ? 1f : 0f);
        sensor.AddObservation(isCarrierChild ? 1f : 0f);
        sensor.AddObservation(hasLiveCarrier ? 1f : 0f);
        sensor.AddObservation(NormalizeMinedValueForPolicy(GetShipMinedTsv(ship), sideStartingTsv));
        sensor.AddObservation(NormalizeMinedValueForPolicy(
            RlOneVsOneEpisodeCoordinator.GetRetainableMinedTsv(ship.Level, ship.Side),
            sideStartingTsv));
    }

    private static void AddParentCarrierObservations(
        Ship ship,
        VectorSensor sensor,
        Vector2 origin,
        int frameQuarterTurns,
        int sideStartingTsv)
    {
        if (ship is CarrierShip carrierShip && carrierShip.Carrier != null && !carrierShip.Carrier.IsDead)
        {
            AddEntityObservation(sensor, carrierShip.Carrier, carrierShip.Carrier.GetPosition(), origin, frameQuarterTurns, sideStartingTsv);
            return;
        }
        AddZeroObservations(sensor, ParentCarrierObservationSize);
    }

    private void CollectAllies(Ship ship, int side, Vector2 origin)
    {
        _allyCandidates.Clear();
        List<Ship> ships = ship.Level.State.GetShips(side);
        for (int i = 0; i < ships.Count; i++)
        {
            Ship candidate = ships[i];
            if (candidate != null && candidate != ship && !candidate.IsDead)
            {
                _allyCandidates.Add(new ObservedShip(candidate, origin));
            }
        }
        if (_allyCandidates.Count > 1) _allyCandidates.Sort();
    }

    private void CollectVisibleEnemies(Ship ship, int side, Vector2 origin)
    {
        // "Visible" means ever discovered by any ally: the faction-wide VisionCache keeps
        // live enemies (and their updated state) available to every allied policy until death.
        // Do not replace it with a transient in-range/line-of-sight list.
        _enemyCandidates.Clear();
        foreach (Ship candidate in ship.Level.State.GetShipsVisibleToHiveMind(side))
        {
            if (candidate != null && !candidate.IsDead && candidate.Side != side)
            {
                _enemyCandidates.Add(new ObservedShip(candidate, origin));
            }
        }
        if (_enemyCandidates.Count > 1) _enemyCandidates.Sort();
    }

    private static void AddAllySlots(
        VectorSensor sensor,
        List<ObservedShip> ships,
        int slots,
        Vector2 origin,
        int frameQuarterTurns,
        int sideStartingTsv)
    {
        int populated = Mathf.Min(slots, ships.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            ObservedShip ally = ships[slot];
            AddEntityObservation(sensor, ally.Ship, ally.Position, origin, frameQuarterTurns, sideStartingTsv);
            RlOneVsOneAgent.AddCommunicationObservations(sensor, ally.Ship);
        }
        AddZeroObservations(sensor, (slots - populated) * AllyObservationSize);
    }

    private static void AddEntitySlots(
        VectorSensor sensor,
        List<ObservedShip> ships,
        int slots,
        Vector2 origin,
        int frameQuarterTurns,
        int sideStartingTsv)
    {
        int populated = Mathf.Min(slots, ships.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            ObservedShip enemy = ships[slot];
            AddEntityObservation(sensor, enemy.Ship, enemy.Position, origin, frameQuarterTurns, sideStartingTsv);
        }
        AddZeroObservations(sensor, (slots - populated) * EntityObservationSize);
    }

    private static void AddEntityObservation(
        VectorSensor sensor,
        Ship observed,
        Vector2 position,
        Vector2 origin,
        int frameQuarterTurns,
        int sideStartingTsv)
    {
        Vector2 relative = RlPolicyCoordinateFrame.WorldToPolicy(
            position - origin,
            frameQuarterTurns);
        sensor.AddObservation(1f);
        AddShipIdentityObservation(sensor, observed);
        sensor.AddObservation(SquashSignedDistance(relative.x));
        sensor.AddObservation(SquashSignedDistance(relative.y));
        AddHeading(sensor, observed.Rotation, frameQuarterTurns);
        sensor.AddObservation(GetHealthFraction(observed));
        sensor.AddObservation(NormalizePositive(observed.Speed, 20f));
        sensor.AddObservation(NormalizePositive(GetObservedCurrentSpeed(observed), 20f));
        sensor.AddObservation(NormalizePositive(observed.LongestSide, 10f));
        sensor.AddObservation(NormalizePositive(observed.MaxRange, 80f));
        sensor.AddObservation(NormalizePositive(observed.Firepower, 200f));
        sensor.AddObservation(observed.IsMobile ? 1f : 0f);
        sensor.AddObservation(observed.IsBomber ? 1f : 0f);
        sensor.AddObservation(NormalizeMinedValueForPolicy(GetShipMinedTsv(observed), sideStartingTsv));
        AddShipTypeObservation(sensor, observed.ShipType);
        AddEntityWeaponSlots(observed, sensor);
    }

    private static void AddWeaponSlots(Ship ship, VectorSensor sensor, int frameQuarterTurns)
    {
        int populated = ship.Weapons == null ? 0 : Mathf.Min(MaxWeaponSlots, ship.Weapons.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            Weapon weapon = ship.Weapons[slot];
            if (weapon == null)
            {
                // A missing mount inside the populated range must retain its slot.
                AddZeroObservations(sensor, SelfWeaponObservationSize);
            }
            else
            {
                AddSelfWeaponObservation(ship, weapon, sensor, frameQuarterTurns);
            }
        }
        AddZeroObservations(sensor, (MaxWeaponSlots - populated) * SelfWeaponObservationSize);
    }

    private static void AddEntityWeaponSlots(Ship ship, VectorSensor sensor)
    {
        int populated = ship.Weapons == null
            ? 0 : Mathf.Min(MaxObservedEntityWeaponSlots, ship.Weapons.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            Weapon weapon = ship.Weapons[slot];
            if (weapon == null)
            {
                AddZeroObservations(sensor, ObservedWeaponObservationSize);
            }
            else
            {
                AddObservedWeaponObservation(weapon, sensor);
            }
        }
        AddZeroObservations(
            sensor, (MaxObservedEntityWeaponSlots - populated) * ObservedWeaponObservationSize);
    }

    private static void AddSelfWeaponObservation(
        Ship owner,
        Weapon weapon,
        VectorSensor sensor,
        int frameQuarterTurns)
    {
        sensor.AddObservation(1f);
        AddWeaponTypeObservation(sensor, weapon.Type);
        Vector2 relative = RlPolicyCoordinateFrame.WorldToPolicy(
            weapon.GetPosition() - owner.GetPosition(),
            frameQuarterTurns);
        float size = Mathf.Max(1f, owner.LongestSide);
        sensor.AddObservation(Mathf.Clamp(relative.x / size, -1f, 1f));
        sensor.AddObservation(Mathf.Clamp(relative.y / size, -1f, 1f));
        sensor.AddObservation(NormalizePositive(weapon.Range, 80f));
        sensor.AddObservation(NormalizePositive(weapon.Power, 100f));
        sensor.AddObservation(NormalizePositive(weapon.RateOfFire, 5f));
        sensor.AddObservation(NormalizePositive(weapon.RotationRate, 240f));
        sensor.AddObservation(NormalizePositive(weapon.ProjectileValue, 2f));
        sensor.AddObservation(GetProjectileSpeedObservation(weapon));

        if (weapon is Turret turret)
        {
            sensor.AddObservation(1f);
            AddHeading(sensor, turret.Rotation, frameQuarterTurns);
            sensor.AddObservation(turret.ReadyToFire ? 1f : 0f);
            sensor.AddObservation(turret.SupportsIndependentRlAim && turret.IsAlignedWithTargetPoint ? 1f : 0f);
        }
        else
        {
            sensor.AddObservation(0f);
            sensor.AddObservation(0f);
            sensor.AddObservation(0f);
            sensor.AddObservation(weapon.HasTargetShip ? 1f : 0f);
            sensor.AddObservation(0f);
        }
    }

    private static void AddObservedWeaponObservation(Weapon weapon, VectorSensor sensor)
    {
        sensor.AddObservation(1f);
        AddWeaponTypeObservation(sensor, weapon.Type);
        sensor.AddObservation(NormalizePositive(weapon.Range, 80f));
        sensor.AddObservation(NormalizePositive(weapon.Power, 100f));
        sensor.AddObservation(NormalizePositive(weapon.RateOfFire, 5f));
    }

    internal static float GetProjectileSpeedObservation(Weapon weapon)
    {
        if (weapon == null || weapon.Stage == null || weapon.Stage.Prefabs == null)
        {
            return 0f;
        }

        GameObject prefab = null;
        switch (weapon.ProjectileType)
        {
            case ConfigData.ProjectileTypes.BeeSmall: prefab = weapon.Stage.Prefabs.BeeSmallLaserShotPrefab; break;
            case ConfigData.ProjectileTypes.BeeMedium: prefab = weapon.Stage.Prefabs.BeeMediumLaserShotPrefab; break;
            case ConfigData.ProjectileTypes.BumblebeeShot: prefab = weapon.Stage.Prefabs.BumblebeeShotPrefab; break;
            case ConfigData.ProjectileTypes.FlagshipShot: prefab = weapon.Stage.Prefabs.FlagshipShotPrefab; break;
            case ConfigData.ProjectileTypes.Rocket: prefab = weapon.Stage.Prefabs.RocketPrefab; break;
            case ConfigData.ProjectileTypes.HumanSmall: prefab = weapon.Stage.Prefabs.HumanSmallPrefab; break;
            case ConfigData.ProjectileTypes.HumanMedium: prefab = weapon.Stage.Prefabs.HumanMediumPrefab; break;
            case ConfigData.ProjectileTypes.Beam: prefab = weapon.Stage.Prefabs.BeamPrefab; break;
            case ConfigData.ProjectileTypes.SplitShot: prefab = weapon.Stage.Prefabs.SplitShotPrefab; break;
            case ConfigData.ProjectileTypes.QueenSmall: prefab = weapon.Stage.Prefabs.QueenSmallPrefab; break;
            case ConfigData.ProjectileTypes.QueenLarge: prefab = weapon.Stage.Prefabs.QueenLargePrefab; break;
            case ConfigData.ProjectileTypes.StrikerBomb: prefab = weapon.Stage.Prefabs.StrikerBombPrefab; break;
        }

        Projectile projectile = prefab != null ? prefab.GetComponent<Projectile>() : null;
        return projectile != null
            ? Mathf.Clamp01((float)projectile.Speed / ProjectileSpeedObservationMax)
            : 0f;
    }

    private void CollectVisibleMiningAsteroids(Ship ship, int side, Vector2 origin)
    {
        _miningAsteroidCandidates.Clear();
        foreach (MiningAsteroid asteroid in ship.Level.State.GetMiningAsteroidsVisibleToHiveMind(side))
        {
            if (asteroid == null || asteroid.IsDead)
            {
                continue;
            }

            Collider2D collider = asteroid.ClearanceMappingCollider != null
                ? asteroid.ClearanceMappingCollider
                : asteroid.Collider;
            GetColliderGeometry(ship.Level, collider, asteroid.GetPosition(), out Vector2 position, out Vector2 halfExtents);
            _miningAsteroidCandidates.Add(new ObservedMiningAsteroid(
                asteroid.Id,
                position,
                halfExtents,
                GetMiningAsteroidResourceFraction(asteroid),
                asteroid.SquadsMining.Count));
        }

        _miningAsteroidCandidates.Sort((left, right) =>
        {
            int compare = (left.Position - origin).sqrMagnitude.CompareTo((right.Position - origin).sqrMagnitude);
            return compare != 0 ? compare : left.Id.CompareTo(right.Id);
        });
    }

    private void AddMiningAsteroidSlots(VectorSensor sensor, Vector2 origin, int frameQuarterTurns)
    {
        int populated = Mathf.Min(MaxObservedMiningAsteroids, _miningAsteroidCandidates.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            ObservedMiningAsteroid asteroid = _miningAsteroidCandidates[slot];
            Vector2 relative = RlPolicyCoordinateFrame.WorldToPolicy(
                asteroid.Position - origin,
                frameQuarterTurns);
            Vector2 halfExtents = RlPolicyCoordinateFrame.TransformExtents(
                asteroid.HalfExtents,
                frameQuarterTurns);
            sensor.AddObservation(1f);
            sensor.AddObservation(SquashSignedDistance(relative.x));
            sensor.AddObservation(SquashSignedDistance(relative.y));
            sensor.AddObservation(asteroid.ResourceFraction);
            sensor.AddObservation(NormalizePositive(halfExtents.x, 20f));
            sensor.AddObservation(NormalizePositive(halfExtents.y, 20f));
            sensor.AddObservation(NormalizePositive(asteroid.Activity, 4f));
        }
        AddZeroObservations(
            sensor, (MaxObservedMiningAsteroids - populated) * MiningAsteroidObservationSize);
    }

    private void CollectVisibleMapObjects(Ship ship, int side, Vector2 origin)
    {
        _mapObjectCandidates.Clear();
        foreach (MapObject mapObject in ship.Level.State.GetMapObjectsVisibleToHiveMind(side))
        {
            if (mapObject == null || mapObject.IsDead)
            {
                continue;
            }

            GetColliderGeometry(
                ship.Level,
                mapObject.Collider,
                mapObject.transform.localPosition,
                out Vector2 position,
                out Vector2 halfExtents);
            int type = mapObject is CanisterBomb
                ? FireTankObservationType
                : GenericMapObjectObservationType;
            float healthFraction = mapObject.MaxHealth > 0
                ? Mathf.Clamp01((float)mapObject.Health / mapObject.MaxHealth)
                : 0f;
            _mapObjectCandidates.Add(new ObservedMapObject(
                mapObject.Id,
                type,
                position,
                halfExtents,
                healthFraction,
                0f,
                true));
        }

        _mapObjectCandidates.Sort((left, right) =>
        {
            int compare = (left.Position - origin).sqrMagnitude.CompareTo((right.Position - origin).sqrMagnitude);
            if (compare != 0)
            {
                return compare;
            }
            compare = left.Type.CompareTo(right.Type);
            return compare != 0 ? compare : left.Id.CompareTo(right.Id);
        });
    }

    private void AddMapObjectSlots(VectorSensor sensor, Vector2 origin, int frameQuarterTurns)
    {
        int populated = Mathf.Min(MaxObservedMapObjects, _mapObjectCandidates.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            ObservedMapObject mapObject = _mapObjectCandidates[slot];
            Vector2 relative = RlPolicyCoordinateFrame.WorldToPolicy(
                mapObject.Position - origin,
                frameQuarterTurns);
            Vector2 halfExtents = RlPolicyCoordinateFrame.TransformExtents(
                mapObject.HalfExtents,
                frameQuarterTurns);
            sensor.AddObservation(1f);
            AddEnumBits(sensor, mapObject.Type, MapObjectTypeBitCount);
            sensor.AddObservation(SquashSignedDistance(relative.x));
            sensor.AddObservation(SquashSignedDistance(relative.y));
            sensor.AddObservation(mapObject.HealthFraction);
            sensor.AddObservation(NormalizePositive(halfExtents.x, 20f));
            sensor.AddObservation(NormalizePositive(halfExtents.y, 20f));
            sensor.AddObservation(mapObject.Targetable ? 1f : 0f);
            sensor.AddObservation(NormalizePositive(mapObject.Activity, 4f));
        }
        AddZeroObservations(sensor, (MaxObservedMapObjects - populated) * MapObjectObservationSize);
    }

    private void CollectVisibleEnvironment(Ship ship, int side, Vector2 origin)
    {
        _collisionAsteroidCandidates.Clear();
        System.Array.Clear(_navigationOccupancy, 0, _navigationOccupancy.Length);
        MarkNavigationBounds(_navigationOccupancy, ship.Level, origin);

        foreach (Obstacle obstacle in ship.Level.State.GetObstaclesVisibleToHiveMind(side))
        {
            if (obstacle == null || obstacle.IsDead || obstacle is MiningAsteroid || obstacle is AsteroidPiece)
            {
                continue;
            }

            Collider2D collider = obstacle.ClearanceMappingCollider != null
                ? obstacle.ClearanceMappingCollider
                : obstacle.Collider;
            GetColliderGeometry(ship.Level, collider, obstacle.GetPosition(), out Vector2 position, out Vector2 halfExtents);

            if (obstacle is CollisionAsteroid collisionAsteroid)
            {
                Vector2 velocity = collisionAsteroid.Body != null
                    ? GetLevelLocalVelocity(ship.Level, collisionAsteroid.Body.linearVelocity)
                    : Vector2.zero;
                float healthFraction = collisionAsteroid.EffectiveMaxHealth > 0
                    ? Mathf.Clamp01((float)collisionAsteroid.Health / collisionAsteroid.EffectiveMaxHealth)
                    : 0f;
                _collisionAsteroidCandidates.Add(new ObservedCollisionAsteroid(
                    collisionAsteroid.Id,
                    position,
                    halfExtents,
                    collisionAsteroid.transform.localEulerAngles.z,
                    velocity,
                    healthFraction));
                continue;
            }

            if (obstacle.ObstacleType == ConfigData.ObstacleTypes.StaticObstacle)
            {
                MarkNavigationAabb(_navigationOccupancy, origin, position, halfExtents);
            }
        }

        _collisionAsteroidCandidates.Sort((left, right) =>
        {
            int compare = DistanceSquaredToBounds(left, origin).CompareTo(DistanceSquaredToBounds(right, origin));
            return compare != 0 ? compare : left.Id.CompareTo(right.Id);
        });
    }

    private void AddCollisionAsteroidSlots(VectorSensor sensor, Vector2 origin, int frameQuarterTurns)
    {
        int populated = Mathf.Min(MaxObservedCollisionAsteroids, _collisionAsteroidCandidates.Count);
        for (int slot = 0; slot < populated; slot++)
        {
            ObservedCollisionAsteroid asteroid = _collisionAsteroidCandidates[slot];
            Vector2 relative = RlPolicyCoordinateFrame.WorldToPolicy(
                asteroid.Position - origin,
                frameQuarterTurns);
            Vector2 halfExtents = RlPolicyCoordinateFrame.TransformExtents(
                new Vector2(asteroid.HalfExtents.x, asteroid.HalfExtents.y),
                frameQuarterTurns);
            Vector2 velocity = RlPolicyCoordinateFrame.WorldToPolicy(
                asteroid.Velocity,
                frameQuarterTurns);
            sensor.AddObservation(1f);
            sensor.AddObservation(SquashSignedDistance(relative.x));
            sensor.AddObservation(SquashSignedDistance(relative.y));
            sensor.AddObservation(NormalizePositive(halfExtents.x, 20f));
            sensor.AddObservation(NormalizePositive(halfExtents.y, 20f));
            if (frameQuarterTurns == 0)
            {
                AddHeading(sensor, asteroid.Rotation);
            }
            else
            {
                AddHeading(sensor, asteroid.Rotation, frameQuarterTurns);
            }
            sensor.AddObservation(SquashSignedDistance(velocity.x));
            sensor.AddObservation(SquashSignedDistance(velocity.y));
            sensor.AddObservation(asteroid.HealthFraction);
            sensor.AddObservation(1f); // Collision asteroids are destructible point-fire targets.
        }
        AddZeroObservations(
            sensor, (MaxObservedCollisionAsteroids - populated) * CollisionAsteroidObservationSize);
    }

    private static void AddObjectiveObservations(VectorSensor sensor)
    {
        // Permanent ABI reservation. Future escort/capture/defend/reach-location mechanics must
        // populate these channels without changing their count or shifting any later observation.
        AddZeroObservations(sensor, ObjectiveObservationSize);
    }

    private void AddNavigationGridObservations(VectorSensor sensor, int frameQuarterTurns)
    {
        int normalizedTurns = ((frameQuarterTurns % 4) + 4) % 4;
        int[] indices = NavigationPolicyToWorld[normalizedTurns];
        // Occupancy contains only zero and one. Reorder into reusable scratch
        // and append in bulk without repeated scalar sensor validation.
        for (int policyIndex = 0; policyIndex < _policyNavigationOccupancy.Length; policyIndex++)
        {
            _policyNavigationOccupancy[policyIndex] = _navigationOccupancy[indices[policyIndex]];
        }
        AddObservationRange(sensor, _policyNavigationOccupancy, true);
    }

    private static void AddExplorationGridObservations(
        Level level,
        int side,
        VectorSensor sensor,
        int frameQuarterTurns)
    {
        // A grid and its timeout progress are constant throughout one sensor
        // collection. Looking up the arena coordinator for every cell used to
        // perform 256 dictionary/component lookups per policy decision.
        if (!RlOneVsOneEpisodeCoordinator.TryGetExplorationSnapshot(
            level, side, out RlTeamExplorationGrid grid, out float progress))
        {
            AddZeroObservations(sensor, ExplorationGridCellCount);
            return;
        }

        int normalizedTurns = ((frameQuarterTurns % 4) + 4) % 4;
        int[] indices = ExplorationPolicyToWorld[normalizedTurns];
        float[] freshness = grid.GetPolicyFreshness(indices, progress, out bool finite);
        AddObservationRange(sensor, freshness, finite);
    }

    // The global exploration grid is even-sized, so rotate around the intersection between its
    // four center cells. This preserves every cell under the same quarter-turn policy frames used
    // for positions, headings, movement and the odd-sized local navigation grid.
    internal static int PolicyGridIndexToWorldIndex(int policyIndex, int gridSize, int quarterTurns)
    {
        if (gridSize <= 0 || policyIndex < 0 || policyIndex >= gridSize * gridSize)
        {
            return 0;
        }

        int x = policyIndex % gridSize;
        int y = policyIndex / gridSize;
        int turns = ((quarterTurns % 4) + 4) % 4;
        int worldX;
        int worldY;
        switch (turns)
        {
            case 1:
                worldX = y;
                worldY = gridSize - 1 - x;
                break;
            case 2:
                worldX = gridSize - 1 - x;
                worldY = gridSize - 1 - y;
                break;
            case 3:
                worldX = gridSize - 1 - y;
                worldY = x;
                break;
            default:
                worldX = x;
                worldY = y;
                break;
        }
        return worldY * gridSize + worldX;
    }

    private static void MarkNavigationBounds(float[] occupancy, Level level, Vector2 origin)
    {
        if (level == null || level.MaxX <= level.MinX || level.MaxY <= level.MinY)
        {
            return;
        }

        float halfSpan = NavigationGridSize * NavigationGridCellSize * 0.5f;
        float gridMinX = origin.x - halfSpan;
        float gridMinY = origin.y - halfSpan;
        // Use the same floating-point operations as the last cell in the
        // original loop. Interior observations need no boundary writes.
        float lastMinX = gridMinX + (NavigationGridSize - 1) * NavigationGridCellSize;
        float lastMinY = gridMinY + (NavigationGridSize - 1) * NavigationGridCellSize;
        float minX = level.MinX, maxX = level.MaxX;
        float minY = level.MinY, maxY = level.MaxY;
        if (gridMinX >= minX && lastMinX + NavigationGridCellSize <= maxX &&
            gridMinY >= minY && lastMinY + NavigationGridCellSize <= maxY)
        {
            return;
        }

        // A cell is outside if either of its independent axes is outside.
        // Calculate the column mask once, not once per row (441 checks).
        int outsideColumns = 0;
        for (int x = 0; x < NavigationGridSize; x++)
        {
            float cellMinX = gridMinX + x * NavigationGridCellSize;
            if (cellMinX < minX || cellMinX + NavigationGridCellSize > maxX)
            {
                outsideColumns |= 1 << x;
            }
        }
        for (int y = 0; y < NavigationGridSize; y++)
        {
            float cellMinY = gridMinY + y * NavigationGridCellSize;
            bool outsideRow = cellMinY < minY || cellMinY + NavigationGridCellSize > maxY;
            if (!outsideRow && outsideColumns == 0)
            {
                continue;
            }
            int row = y * NavigationGridSize;
            for (int x = 0; x < NavigationGridSize; x++)
            {
                if (outsideRow || (outsideColumns & (1 << x)) != 0)
                {
                    occupancy[row + x] = 1f;
                }
            }
        }
    }

    internal static void MarkNavigationAabb(float[] occupancy, Vector2 origin, Vector2 position, Vector2 halfExtents)
    {
        if (occupancy == null || occupancy.Length != NavigationGridCellCount)
        {
            return;
        }

        float halfSpan = NavigationGridSize * NavigationGridCellSize * 0.5f;
        float gridMinX = origin.x - halfSpan;
        float gridMinY = origin.y - halfSpan;
        float gridMaxX = gridMinX + NavigationGridSize * NavigationGridCellSize;
        float gridMaxY = gridMinY + NavigationGridSize * NavigationGridCellSize;
        float obstacleMinX = position.x - Mathf.Abs(halfExtents.x);
        float obstacleMaxX = position.x + Mathf.Abs(halfExtents.x);
        float obstacleMinY = position.y - Mathf.Abs(halfExtents.y);
        float obstacleMaxY = position.y + Mathf.Abs(halfExtents.y);

        if (obstacleMaxX <= gridMinX || obstacleMinX >= gridMaxX ||
            obstacleMaxY <= gridMinY || obstacleMinY >= gridMaxY)
        {
            return;
        }

        int minX = Mathf.Clamp(Mathf.FloorToInt((obstacleMinX - gridMinX) / NavigationGridCellSize), 0, NavigationGridSize - 1);
        int maxX = Mathf.Clamp(Mathf.CeilToInt((obstacleMaxX - gridMinX) / NavigationGridCellSize) - 1, 0, NavigationGridSize - 1);
        int minY = Mathf.Clamp(Mathf.FloorToInt((obstacleMinY - gridMinY) / NavigationGridCellSize), 0, NavigationGridSize - 1);
        int maxY = Mathf.Clamp(Mathf.CeilToInt((obstacleMaxY - gridMinY) / NavigationGridCellSize) - 1, 0, NavigationGridSize - 1);

        for (int y = minY; y <= maxY; y++)
        {
            for (int x = minX; x <= maxX; x++)
            {
                occupancy[y * NavigationGridSize + x] = 1f;
            }
        }
    }

    private static void GetColliderGeometry(
        Level level,
        Collider2D collider,
        Vector2 fallbackPosition,
        out Vector2 position,
        out Vector2 halfExtents)
    {
        position = fallbackPosition;
        halfExtents = Vector2.zero;
        if (collider == null || !collider.enabled)
        {
            return;
        }

        Bounds bounds = collider.bounds;
        Vector2 min = PathfinderObstacleScope.WorldToLevel(level, bounds.min);
        Vector2 max = PathfinderObstacleScope.WorldToLevel(level, bounds.max);
        position = (min + max) * 0.5f;
        halfExtents = new Vector2(
            Mathf.Abs(max.x - min.x) * 0.5f,
            Mathf.Abs(max.y - min.y) * 0.5f);
    }

    private static Vector2 GetLevelLocalVelocity(Level level, Vector2 worldVelocity)
    {
        Transform mapTransform = level?.Map?.Transform;
        return mapTransform != null
            ? (Vector2)mapTransform.InverseTransformVector(worldVelocity)
            : worldVelocity;
    }

    private static float DistanceSquaredToBounds(ObservedCollisionAsteroid asteroid, Vector2 origin)
    {
        Vector2 relative = asteroid.Position - origin;
        float dx = Mathf.Max(0f, Mathf.Abs(relative.x) - asteroid.HalfExtents.x);
        float dy = Mathf.Max(0f, Mathf.Abs(relative.y) - asteroid.HalfExtents.y);
        return dx * dx + dy * dy;
    }

    private static bool HasSpecialAction(Ship ship)
    {
        return ship is YellowJacket || ship is Striker || ship is FireBarge || ship is Barge || ship is Scout;
    }

    private static float GetSpecialReadiness(Ship ship)
    {
        if (ship is YellowJacket)
        {
            return 1f;
        }
        if (ship is Striker striker)
        {
            return striker.IsBombReady ? 1f : 0f;
        }
        if (ship is Barge barge)
        {
            return barge.IsRlChargeReady ? 1f : 0f;
        }
        if (ship is FireBarge)
        {
            return 1f;
        }
        if (ship is Scout scout)
        {
            return scout.IsBeaconReady ? 1f : 0f;
        }
        return 0f;
    }

    private static float GetSpecialResourceFraction(Ship ship)
    {
        if (ship is Scout scout)
        {
            int maximum = Mathf.Max(1, ConfigData.MaxBeaconsDroppedPerScout);
            return Mathf.Clamp01((maximum - scout.BeaconsDropped) / (float)maximum);
        }
        if (ship is Striker striker)
        {
            return striker.IsBombReady ? 1f : 0f;
        }
        if (ship is Barge barge)
        {
            return barge.IsRlChargeReady ? 1f : 0f;
        }
        return ship is YellowJacket || ship is FireBarge ? 1f : 0f;
    }

    private static float GetSpecialCooldownFraction(Ship ship)
    {
        if (ship is Barge barge)
        {
            return barge.RlChargeTimeUntilReadyFraction;
        }
        if (ship is Scout scout)
        {
            if (!scout.CanDropBeacons || scout.BeaconsDropped >= ConfigData.MaxBeaconsDroppedPerScout)
            {
                return 0f;
            }
            float delay = Mathf.Max(0.0001f, ConfigData.MinimumDelayPerBeacon);
            float elapsed = Mathf.Max(0f, (scout.Level != null ? scout.Level.SimulationTime : Time.time) - scout.TimeSinceLastBeaconDropped);
            return Mathf.Clamp01((delay - elapsed) / delay);
        }
        return 0f;
    }

    private static float GetSpecialPhase(Ship ship)
    {
        if (ship is Barge barge)
        {
            return barge.RlChargePhase;
        }
        if (ship is Striker striker)
        {
            return striker.IsBombReady ? 0f : 0.75f;
        }
        if (ship is Scout scout)
        {
            if (!scout.CanDropBeacons || scout.BeaconsDropped >= ConfigData.MaxBeaconsDroppedPerScout)
            {
                return 1f;
            }
            return scout.IsBeaconReady ? 0f : 0.75f;
        }
        return 0f;
    }

    // CurrentSpeed controls gameplay movement even while stopped. Only mask the RL
    // observation; the normal Speed stat remains available in its separate channel.
    private static float GetObservedCurrentSpeed(Ship ship)
    {
        if (ship == null || ship.Body == null || ship.Body.linearVelocity.sqrMagnitude <= 0.0001f)
        {
            return 0f;
        }
        return ship.CurrentSpeed;
    }

    private static float GetHealthFraction(Ship ship)
    {
        return ship != null && ship.MaxHealth > 0
            ? Mathf.Clamp01((float)ship.Health / ship.MaxHealth)
            : 0f;
    }

    private static float GetMiningAsteroidResourceFraction(MiningAsteroid asteroid)
    {
        return asteroid != null && asteroid.OriginalHealth > 0
            ? Mathf.Clamp01((float)asteroid.Health / asteroid.OriginalHealth)
            : 0f;
    }

    internal static float SquashSignedDistance(float value)
    {
        float absolute = Mathf.Abs(value);
        return absolute <= 0f ? 0f : Mathf.Sign(value) * absolute / (absolute + LocalDistanceScale);
    }

    private static float NormalizeSignedCoordinate(float value, float minimum, float maximum)
    {
        float range = maximum - minimum;
        if (range <= 0.0001f)
        {
            return 0f;
        }
        return Mathf.Clamp(((value - minimum) / range) * 2f - 1f, -1f, 1f);
    }

    private static float NormalizePositive(float value, float scale)
    {
        float positive = Mathf.Max(0f, value);
        return positive <= 0f ? 0f : positive / (positive + Mathf.Max(0.0001f, scale));
    }

    private static void AddShipIdentityObservation(VectorSensor sensor, Ship ship)
    {
        sensor.AddObservation(RlEpisodeShipIdentity.GetObservation(ship));
    }

    // Fixed scalar vocabularies deliberately scramble enum order while spacing all
    // currently frozen categories evenly across [-1, 1]. Numerical proximity
    // therefore carries no relationship to enum/type ordering.
    private static readonly int[] ShipTypeScalarPermutation =
    {
        11, 2, 19, 7, 22, 4, 15, 0, 17, 9, 23, 5,
        13, 20, 1, 16, 8, 21, 3, 18, 10, 14, 6, 12
    };

    private static readonly int[] WeaponTypeScalarPermutation =
    {
        4, 9, 1, 7, 0, 6, 3, 8, 2, 5
    };

    private static void AddShipTypeObservation(VectorSensor sensor, ConfigData.ShipTypes type)
    {
        sensor.AddObservation(GetFixedTypeScalar((int)type, ShipTypeScalarPermutation));
    }

    private static void AddWeaponTypeObservation(VectorSensor sensor, ConfigData.WeaponTypes type)
    {
        sensor.AddObservation(GetFixedTypeScalar((int)type, WeaponTypeScalarPermutation));
    }

    private static float GetFixedTypeScalar(int value, int[] permutation)
    {
        if (value < 0 || value >= permutation.Length || permutation.Length <= 1)
        {
            return 0f;
        }

        return -1f + 2f * permutation[value] / (permutation.Length - 1f);
    }

    private static void AddEnumBits(VectorSensor sensor, int value, int bits)
    {
        for (int bit = 0; bit < bits; bit++)
        {
            sensor.AddObservation((value & (1 << bit)) != 0 ? 1f : 0f);
        }
    }

    private static void AddHeading(VectorSensor sensor, float degrees)
    {
        AddHeading(sensor, degrees, 0);
    }

    private static void AddHeading(VectorSensor sensor, float degrees, int frameQuarterTurns)
    {
        float radians = degrees * Mathf.Deg2Rad;
        Vector2 heading = RlPolicyCoordinateFrame.WorldToPolicy(
            // Match the physical forward vector used by ship movement and turrets.
            new Vector2(-Mathf.Sin(radians), Mathf.Cos(radians)),
            frameQuarterTurns);
        sensor.AddObservation(heading.x);
        sensor.AddObservation(heading.y);
    }

    // The pinned ML-Agents VectorSensor appends to this preallocated list.
    // Known zero padding needs neither a per-scalar finite check nor
    // thousands of AddObservation calls. Preserve the public scalar path
    // if a different package implementation does not expose this layout.
    // The embedded training adapter exposes these optional methods. Ordinary
    // Unity projects keep the unmodified ML-Agents VectorSensor API.
    private static T SparseMethod<T>(string name) where T : System.Delegate
    {
        var method = typeof(VectorSensor).GetMethod(name,
            System.Reflection.BindingFlags.Instance | System.Reflection.BindingFlags.Public);
        return method == null ? null : (T)System.Delegate.CreateDelegate(typeof(T), method);
    }
    private static readonly System.Action<VectorSensor> BeginSparse =
        SparseMethod<System.Action<VectorSensor>>("BeesBeginSparseObservation");
    private static readonly System.Func<VectorSensor,int,bool> SkipSparse =
        SparseMethod<System.Func<VectorSensor,int,bool>>("BeesTrySkipZeros");
    private static readonly System.Func<VectorSensor,float[],bool> RangeSparse =
        SparseMethod<System.Func<VectorSensor,float[],bool>>("BeesTryAddRange");

    internal static void BeginPolicyObservation(VectorSensor sensor)
    {
        BeginSparse?.Invoke(sensor);
    }

    private static readonly System.Reflection.FieldInfo VectorObservationList =
        typeof(VectorSensor).GetField("m_Observations",
            System.Reflection.BindingFlags.Instance | System.Reflection.BindingFlags.NonPublic);
    private static readonly System.Runtime.CompilerServices.ConditionalWeakTable<VectorSensor, List<float>>
        ObservationLists = new System.Runtime.CompilerServices.ConditionalWeakTable<VectorSensor, List<float>>();
    private static readonly float[] ZeroObservationBuffer = new float[RlPolicySchema.ExpectedObservationSize];
    private static readonly ICollection<float>[] ZeroObservationSegments =
        new ICollection<float>[RlPolicySchema.ExpectedObservationSize + 1];

    private static List<float> GetObservationList(VectorSensor sensor)
    {
        if (VectorObservationList == null ||
            VectorObservationList.FieldType != typeof(List<float>) ||
            sensor.GetType() != typeof(VectorSensor))
        {
            return null;
        }
        if (!ObservationLists.TryGetValue(sensor, out List<float> observations))
        {
            observations = VectorObservationList.GetValue(sensor) as List<float>;
            if (observations != null)
            {
                ObservationLists.Add(sensor, observations);
            }
        }
        return observations;
    }

    private static void AddObservationRange(VectorSensor sensor, float[] values, bool finite)
    {
        if (finite && RangeSparse != null && RangeSparse(sensor, values)) return;
        List<float> observations = finite ? GetObservationList(sensor) : null;
        if (observations != null)
        {
            observations.AddRange(values);
            return;
        }
        for (int i = 0; i < values.Length; i++)
        {
            sensor.AddObservation(values[i]);
        }
    }

    internal static void AddZeroObservations(VectorSensor sensor, int count)
    {
        if (count <= 0)
        {
            return;
        }
        if (SkipSparse != null && SkipSparse(sensor, count)) return;
        List<float> observations = count <= ZeroObservationBuffer.Length
            ? GetObservationList(sensor) : null;
        if (observations != null)
        {
            ICollection<float> zeros = ZeroObservationSegments[count];
            if (zeros == null)
            {
                zeros = new System.ArraySegment<float>(ZeroObservationBuffer, 0, count);
                ZeroObservationSegments[count] = zeros;
            }
            observations.AddRange(zeros);
            return;
        }
        for (int i = 0; i < count; i++)
        {
            sensor.AddObservation(0f);
        }
    }
}
