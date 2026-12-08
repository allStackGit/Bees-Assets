using Assets.Scripts.Data;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using System.Collections.Generic;
using UnityEngine;

namespace Assets.Scripts.Levels
{
    public partial class Level
    {
        private readonly List<SavedSquad> _randomSquadBuffer = new List<SavedSquad>();
        private int _randomQueenCount;

        private static float GetRlShipClearanceRadius(ConfigData.ShipTypes shipType)
        {
            return global::RlOneVsOneArenaMapSizeState.GetRotationSafeShipRadius(shipType);
        }

        private static float GetRlShipClearanceRadius(Ship ship)
        {
            float halfWidth = Mathf.Max(0f, ship.GetHalfWidth());
            float halfHeight = Mathf.Max(0f, ship.GetHalfHeight());
            return Mathf.Sqrt(halfWidth * halfWidth + halfHeight * halfHeight) +
                   global::RlOneVsOneArenaMapSizeState.SpawnSafetyMargin;
        }

        private void SetupShipsForSide(int side)
        {
            bool rlOneVsOneTraining = global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage);
            if (rlOneVsOneTraining && side == ConfigData.Configuration.AISide)
            {
                // SetupShips always processes the AI side first. Advance this arena's balanced matchup
                // cycle exactly once here so both sides use the same prepared pair for the whole episode.
                global::RlOneVsOnePerArenaMatchups.PrepareEpisode(this);
                ConfigureRlOneVsOneSpawnPositions();
            }

            bool generateRandomSquads = Stage.IsTrainingNueralNetwork ||
                                        Stage.UseFullyRandomSquads ||
                                        ((Stage.UseFullyRandomEnemySquads || CurrentLevelOptions.EnemySquadGenerationCount > 0) &&
                                         side == ConfigData.Configuration.AISide);

            if (rlOneVsOneTraining)
            {
                AddRlOneVsOneSquadForSetup(side);
            }
            else if (generateRandomSquads)
            {
                AddRandomSquadsForSetup(side);
            }
            else if ((Stage.UseOverrideSquads && side == ConfigData.Configuration.UserSide) ||
                     (Stage.UseOverrideEnemySquads && side == ConfigData.Configuration.AISide))
            {
                LevelConstructor.AddOverrideSquads(side);
            }

            if (side == ConfigData.Configuration.AISide)
            {
                List<int> existingSquadIds = CurrentLevelOptions.EnemyExistingSquads;
                for (int i = 0; i < existingSquadIds.Count; i++)
                {
                    SavedSquad existingSquad = ConfigData.CurrentShips.GetSavedSquad(existingSquadIds[i]);
                    if (existingSquad != null)
                    {
                        CurrentLevelOptions.EnemySquads.Add(existingSquad);
                    }
                }
                LevelConstructor.SpawnShipsAndSquads(
                    CurrentLevelOptions.EnemySquads,
                    StartingPositions[side - 1],
                    Vector2.zero,
                    false);
            }
            else
            {
                LevelConstructor.SpawnShipsAndSquads(
                    CurrentLevelOptions.ChosenSquads,
                    StartingPositions[side - 1],
                    Vector2.zero,
                    false);
            }

        }

        private void ConfigureRlOneVsOneSpawnPositions()
        {
            float spawnRadius = global::RlOneVsOneArenaMapSizeState.GetSpawnRadius(this);
            float angle = Random.Range(0f, Mathf.PI * 2f);
            Vector2 offset = new Vector2(Mathf.Cos(angle), Mathf.Sin(angle)) * spawnRadius;
            StartingPositions[ConfigData.Configuration.BeeSide - 1] = -offset;
            StartingPositions[ConfigData.Configuration.HumanSide - 1] = offset;
        }

        // All starting ships must be present before choosing positions. This lets us
        // reject an entire layout when one ship leaves no space for another, rather
        // than getting stuck on the last ship after committing earlier placements.
        private readonly List<Ship> _rlSpawnShips = new List<Ship>();
        private readonly List<Vector2> _rlSpawnPositions = new List<Vector2>();
        private readonly HashSet<Squad> _rlSpawnSquads = new HashSet<Squad>();

        private void RandomizeRlOneVsOneSpawnPositions()
        {
            _rlSpawnShips.Clear();
            List<Ship> aiShips = State.GetShips(ConfigData.Configuration.AISide);
            List<Ship> userShips = State.GetShips(ConfigData.Configuration.UserSide);
            for (int i = 0; i < aiShips.Count; i++)
            {
                if (aiShips[i] != null && !aiShips[i].IsDead)
                {
                    _rlSpawnShips.Add(aiShips[i]);
                }
            }
            for (int i = 0; i < userShips.Count; i++)
            {
                if (userShips[i] != null && !userShips[i].IsDead)
                {
                    _rlSpawnShips.Add(userShips[i]);
                }
            }
            if (_rlSpawnShips.Count == 0)
            {
                return;
            }

            // Vary placement order so no faction consistently receives the easier
            // first pick. Try complete layouts without moving any actual ship until
            // every position is valid.
            for (int i = _rlSpawnShips.Count - 1; i > 0; i--)
            {
                int otherIndex = Random.Range(0, i + 1);
                Ship temporary = _rlSpawnShips[i];
                _rlSpawnShips[i] = _rlSpawnShips[otherIndex];
                _rlSpawnShips[otherIndex] = temporary;
            }

            var options = global::RlOneVsOneTrainingBootstrap.OptionsFor(this);
            float engagementDistance = options.InitialEngagementDistance;
            bool fixedFleet = engagementDistance > 0f && options.ShipsPerSide > 1;
            if (engagementDistance > 0f && !fixedFleet && _rlSpawnShips.Count != 2)
                throw new System.InvalidOperationException("Configured RL duel engagement distance requires exactly two starting ships.");

            bool layoutFound = fixedFleet &&
                TryPlaceRlHullAwareFleets(aiShips, engagementDistance, options);
            // A configured fleet layout must not silently fall back to
            // unrestricted random positions if the requested geometry fails.
            for (int layoutAttempt = 0; !fixedFleet && layoutAttempt < 128 && !layoutFound; layoutAttempt++)
            {
                _rlSpawnPositions.Clear();
                bool layoutValid = true;
                for (int shipIndex = 0; shipIndex < _rlSpawnShips.Count; shipIndex++)
                {
                    Ship ship = _rlSpawnShips[shipIndex];
                    float clearance = GetRlShipClearanceRadius(ship);
                    float minX = MinX + clearance;
                    float maxX = MaxX - clearance;
                    float minY = MinY + clearance;
                    float maxY = MaxY - clearance;
                    if (minX >= maxX || minY >= maxY)
                    {
                        throw new System.InvalidOperationException(
                            $"RL training map is too small for the rotation-safe extent of {ship.ShipType}.");
                    }

                    bool positionFound = false;
                    for (int attempt = 0; attempt < 128; attempt++)
                    {
                        Vector2 candidate = new Vector2(
                            Random.Range(minX, maxX),
                            Random.Range(minY, maxY));
                        if (engagementDistance > 0f && shipIndex == 1)
                        {
                            float angle = Random.Range(0f, Mathf.PI * 2f);
                            candidate = _rlSpawnPositions[0] +
                                new Vector2(Mathf.Cos(angle), Mathf.Sin(angle)) * engagementDistance;
                        }
                        if (!IsRlShipPositionHazardClear(candidate, clearance))
                        {
                            continue;
                        }
                        _rlSpawnPositions.Add(candidate);
                        positionFound = true;
                        break;
                    }
                    if (!positionFound)
                    {
                        layoutValid = false;
                        break;
                    }
                }
                layoutFound = layoutValid;
            }

            // Keep unrestricted random placement where it works. Use
            // the constructive hull-aware layout as a dense-map fallback.
            if (!layoutFound && !fixedFleet)
                layoutFound = TryPlaceRlHullAwareFleets(aiShips, engagementDistance, options);

            if (!layoutFound)
            {
                float mapSize = global::RlOneVsOneArenaMapSizeState.GetMapSize(this);
                throw new System.InvalidOperationException(
                    $"RL training could not fit {_rlSpawnShips.Count} ships together on a " +
                    $"{mapSize:0.###}-unit map." +
                    (fixedFleet ? $" Requested fleet-centre separation: {engagementDistance:0.###}." : ""));
            }

            _rlSpawnSquads.Clear();
            for (int i = 0; i < _rlSpawnShips.Count; i++)
            {
                Ship ship = _rlSpawnShips[i];
                ship.transform.localPosition = _rlSpawnPositions[i];
                if (ship.Squad != null)
                {
                    _rlSpawnSquads.Add(ship.Squad);
                }
            }
            foreach (Squad squad in _rlSpawnSquads)
            {
                squad.SetOffsets();
            }
        }

        private bool TryPlaceRlHullAwareFleets(List<Ship> aiShips, float distance,
            global::RlOneVsOneTrainingOptions options)
        {
            var ai = new List<int>();
            var user = new List<int>();
            for (int i = 0; i < _rlSpawnShips.Count; i++)
                (aiShips.Contains(_rlSpawnShips[i]) ? ai : user).Add(i);
            if (ai.Count == 0 || user.Count == 0)
                return false;

            int CompareRadii(int left, int right)
            {
                int comparison = GetRlShipClearanceRadius(_rlSpawnShips[right])
                    .CompareTo(GetRlShipClearanceRadius(_rlSpawnShips[left]));
                return comparison != 0 ? comparison : left.CompareTo(right);
            }
            ai.Sort(CompareRadii);
            user.Sort(CompareRadii);
            float[] aiRadii = new float[ai.Count], userRadii = new float[user.Count];
            for (int i = 0; i < ai.Count; i++)
                aiRadii[i] = GetRlShipClearanceRadius(_rlSpawnShips[ai[i]]);
            for (int i = 0; i < user.Count; i++)
                userRadii[i] = GetRlShipClearanceRadius(_rlSpawnShips[user[i]]);

            if (global::RlOneVsOneArenaMapSizeState.TryBuildFleetLayout(aiRadii, userRadii,
                MaxX - MinX, MaxY - MinY, distance, out var offsets) &&
                TryApplyRlFleetOffsets(ai, user, aiRadii, userRadii, offsets))
                return true;

            // Reuse the prevalidated worst-case slots only if their radii
            // dominate the actual hulls. Normal placement uses actual sizes.
            bool aiBee = ConfigData.Configuration.AISide == ConfigData.Configuration.BeeSide;
            if (ai.Count != options.ShipsPerSide || user.Count != options.ShipsPerSide)
                return false;
            float[] worstAi = options.GetLargestAllowedFleetRadii(aiBee, ai.Count);
            float[] worstUser = options.GetLargestAllowedFleetRadii(!aiBee, user.Count);
            for (int i = 0; i < ai.Count; i++)
                if (aiRadii[i] > worstAi[i])
                    return false;
            for (int i = 0; i < user.Count; i++)
                if (userRadii[i] > worstUser[i])
                    return false;
            // Validation used Bee first. Retain that orientation of the
            // search even if the AI side is Human, then swap the slots.
            if (aiBee)
                return global::RlOneVsOneArenaMapSizeState.TryBuildFleetLayout(worstAi, worstUser,
                    MaxX - MinX, MaxY - MinY, distance, out offsets) &&
                    TryApplyRlFleetOffsets(ai, user, aiRadii, userRadii, offsets);
            return global::RlOneVsOneArenaMapSizeState.TryBuildFleetLayout(worstUser, worstAi,
                MaxX - MinX, MaxY - MinY, distance, out offsets) &&
                TryApplyRlFleetOffsets(user, ai, userRadii, aiRadii, offsets);
        }

        private bool TryApplyRlFleetOffsets(List<int> ai, List<int> user,
            float[] aiRadii, float[] userRadii, Vector2[] offsets)
        {
            var rotated = new Vector2[offsets.Length];
            var ordered = new Vector2[_rlSpawnShips.Count];
            for (int attempt = 0; attempt < 128; attempt++)
            {
                // Random orientations first, then the known fitting angle
                // and its quarter-turns as a deterministic geometry fallback.
                float angle = attempt < 32 ? Random.Range(0f, Mathf.PI * 2f) :
                    ((attempt - 32) % 4) * Mathf.PI * 0.5f;
                for (int i = 0; i < offsets.Length; i++)
                    rotated[i] = global::RlOneVsOneArenaMapSizeState.RotateFleetOffset(offsets[i], angle);
                if (!global::RlOneVsOneArenaMapSizeState.TryGetFleetTranslationBounds(
                    rotated, aiRadii, userRadii, MinX, MaxX, MinY, MaxY, out var lower, out var upper))
                    continue;

                Vector2 translation = new Vector2(Random.Range(lower.x, upper.x), Random.Range(lower.y, upper.y));
                for (int i = 0; i < ai.Count; i++)
                    ordered[ai[i]] = translation + rotated[i];
                for (int i = 0; i < user.Count; i++)
                    ordered[user[i]] = translation + rotated[ai.Count + i];
                _rlSpawnPositions.Clear();
                bool valid = true;
                for (int i = 0; i < _rlSpawnShips.Count; i++)
                {
                    if (!IsRlShipPositionHazardClear(ordered[i], GetRlShipClearanceRadius(_rlSpawnShips[i])))
                    {
                        valid = false;
                        break;
                    }
                    _rlSpawnPositions.Add(ordered[i]);
                }
                if (valid)
                    return true;
            }
            return false;
        }

        private bool IsRlShipPositionHazardClear(Vector2 shipPosition, float shipExtent)
        {
            if (shipPosition.x - shipExtent <= MinX ||
                shipPosition.x + shipExtent >= MaxX ||
                shipPosition.y - shipExtent <= MinY ||
                shipPosition.y + shipExtent >= MaxY)
            {
                return false;
            }

            // Only the already proposed positions participate in collision
            // checking. Unplaced ships are still at temporary setup positions.
            for (int i = 0; i < _rlSpawnPositions.Count; i++)
            {
                float separation = shipExtent + GetRlShipClearanceRadius(_rlSpawnShips[i]);
                if ((shipPosition - _rlSpawnPositions[i]).sqrMagnitude <= separation * separation)
                {
                    return false;
                }
            }

            // Dynamic obstacles are registered in GameState, not the static map list.
            if (State != null)
            {
                List<Obstacle> activeObstacles = State.GetObstacles();
                for (int i = 0; i < activeObstacles.Count; i++)
                {
                    Obstacle obstacle = activeObstacles[i];
                    if (obstacle == null || obstacle.IsDead ||
                        obstacle.ObstacleType == ConfigData.ObstacleTypes.MapBorder ||
                        obstacle.Collider == null)
                    {
                        continue;
                    }
                    Bounds bounds = obstacle.Collider.bounds;
                    Vector3 min = Map.Transform.InverseTransformPoint(bounds.min);
                    Vector3 max = Map.Transform.InverseTransformPoint(bounds.max);
                    if (shipPosition.x + shipExtent > Mathf.Min(min.x, max.x) &&
                        shipPosition.x - shipExtent < Mathf.Max(min.x, max.x) &&
                        shipPosition.y + shipExtent > Mathf.Min(min.y, max.y) &&
                        shipPosition.y - shipExtent < Mathf.Max(min.y, max.y))
                    {
                        return false;
                    }
                }
            }

            if (!global::RlOneVsOneTrainingBootstrap.OptionsFor(this).StaticObstaclesEnabled ||
                ObstacleMap == null ||
                ObstacleMap.Obstacles == null)
            {
                return true;
            }

            for (int obstacleIndex = 0; obstacleIndex < ObstacleMap.Obstacles.Count; obstacleIndex++)
            {
                StaticObstacle obstacle = ObstacleMap.Obstacles[obstacleIndex];
                if (obstacle == null || obstacle.IsDead || obstacle.Collider == null)
                {
                    continue;
                }

                Bounds worldBounds = obstacle.Collider.bounds;
                Vector3 localMin = Map.Transform.InverseTransformPoint(worldBounds.min);
                Vector3 localMax = Map.Transform.InverseTransformPoint(worldBounds.max);
                float obstacleMinX = Mathf.Min(localMin.x, localMax.x);
                float obstacleMaxX = Mathf.Max(localMin.x, localMax.x);
                float obstacleMinY = Mathf.Min(localMin.y, localMax.y);
                float obstacleMaxY = Mathf.Max(localMin.y, localMax.y);

                if (shipPosition.x + shipExtent > obstacleMinX &&
                    shipPosition.x - shipExtent < obstacleMaxX &&
                    shipPosition.y + shipExtent > obstacleMinY &&
                    shipPosition.y - shipExtent < obstacleMaxY)
                {
                    return false;
                }
            }

            return true;
        }

        private void RandomizeRlOneVsOneFacing(int side)
        {
            List<Ship> ships = State.GetShips(side);
            for (int i = 0; i < ships.Count; i++)
            {
                Ship ship = ships[i];
                Vector3 euler = ship.transform.localEulerAngles;
                euler.z = Random.Range(0f, 360f);
                ship.transform.localEulerAngles = euler;

                // Ship movement and turret aiming use their cached world rotations rather than
                // reading the Transform every frame. Keep those caches synchronized with the
                // randomized visual facing or the ship can physically travel tail-first.
                ship.Rotation = ship.transform.eulerAngles.z;
                for (int turretIndex = 0; turretIndex < ship.Turrets.Count; turretIndex++)
                {
                    var turret = ship.Turrets[turretIndex];
                    if (!(turret is Assets.Scripts.Entities.Ships.Weapons.FullShipTurret))
                    {
                        // All independently rotating turrets start at a random orientation,
                        // irrespective of whether movement is enabled for this team.
                        Vector3 turretEuler = turret.PieceTransform.eulerAngles;
                        turretEuler.z = Random.Range(0f, 360f);
                        turret.PieceTransform.eulerAngles = turretEuler;
                    }
                    turret.Rotation = turret.PieceTransform.eulerAngles.z;
                }
            }
        }

        private void AddRlOneVsOneSquadForSetup(int side)
        {
            int shipCount = global::RlOneVsOneTrainingBootstrap.OptionsFor(this).ShipsPerSide;

            // Dedicated RL finalizes after server settings and deliberately never loads the player's
            // fleet/profile facade. Hash() is already process-unique, so transient negative IDs do not
            // need the CurrentShips collection-count salt used by ordinary player-facing generation.
            long squadId = -Utilities.Hash();
            SavedSquad savedSquad = new SavedSquad(
                squadId,
                side,
                $"RL training squad #{squadId}",
                Vector2.zero,
                false,
                false,
                ConfigData.DefaultShootingStrategy,
                ConfigData.UnsetColor,
                null);

            // First reserve every Carrier's finite initial complement. The cap is on living ships,
            // not just on this saved roster: Carrier children will fill the reserved slots below.
            // Keep selected non-Carrier teammates only when room remains after those children.
            var requestedTypes = new List<ConfigData.ShipTypes>(shipCount);
            int carrierCount = 0;
            for (int slot = 0; slot < shipCount; slot++)
            {
                ConfigData.ShipTypes requested = global::RlOneVsOneTrainingBootstrap.GetInitialRosterShipType(this, side, slot);
                requestedTypes.Add(requested);
                if (requested == ConfigData.ShipTypes.Carrier)
                {
                    carrierCount++;
                }
            }

            long childrenPerCarrier = (long)System.Math.Max(0, ConfigData.Configuration.CarrierSquadCount) *
                (System.Math.Max(0, ConfigData.Configuration.CarrierCarryDroneMax) +
                 (long)System.Math.Max(0, ConfigData.Configuration.CarrierCarryStrikerMax));
            int reservedChildren = (int)System.Math.Min(
                shipCount - carrierCount, carrierCount * childrenPerCarrier);
            int rootShipCount = shipCount - reservedChildren;
            var roster = new List<ConfigData.ShipTypes>(rootShipCount);
            for (int i = 0; i < requestedTypes.Count; i++)
            {
                if (requestedTypes[i] == ConfigData.ShipTypes.Carrier)
                {
                    roster.Add(requestedTypes[i]);
                }
            }
            for (int i = 0; i < requestedTypes.Count && roster.Count < rootShipCount; i++)
            {
                if (requestedTypes[i] != ConfigData.ShipTypes.Carrier)
                {
                    roster.Add(requestedTypes[i]);
                }
            }

            for (int shipIndex = 0; shipIndex < roster.Count; shipIndex++)
            {
                ConfigData.ShipTypes type = roster[shipIndex];
                if (Utilities.ConvertShipTypeToSide[type] != side)
                {
                    throw new System.InvalidOperationException(
                        $"RL training requires a ship belonging to side {side}; configured type at slot {shipIndex} was {type}.");
                }

                long fleetShipId = -Utilities.Hash();
                FleetShip fleetShip = new FleetShip(
                    fleetShipId,
                    type,
                    false,
                    false,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0);

                // Preserve the exact original spawn for the default 1v1. Larger teams use a compact,
                // deterministic formation around the same side-specific squad starting position.
                if (roster.Count == 1)
                {
                    savedSquad.AddShipToSquad(new SquadShip(fleetShip, Vector2.zero));
                }
                else
                {
                    Vector2 shipOffset = global::RlOneVsOneArenaMapSizeState.GetShipFormationOffset(this, shipIndex);
                    savedSquad.AddShipToSquad(new SquadShip(fleetShip, shipOffset));
                }
            }

            if (side == ConfigData.Configuration.AISide)
            {
                CurrentLevelOptions.EnemySquads.Add(savedSquad);
            }
            else
            {
                CurrentLevelOptions.ChosenSquads.Add(savedSquad);
            }
        }

        private void AddRandomSquadsForSetup(int side)
        {
            _randomQueenCount = 0;
            bool noVisibleArmedTypes = HasNoVisibleArmedTypes(side);

            for (int option = 0; option < (ActivateLoadingShipsMidLevel ? 2 : 1); option++)
            {
                bool hasArmedSquads = false;
                _randomSquadBuffer.Clear();

                for (int i = 0; i < CurrentLevelOptions.EnemySquadGenerationCount; i++)
                {
                    // Preserve the legacy random draw order exactly. Human-side generation first
                    // consumes a Bee-type draw and then replaces it with the Human-type draw.
                    ConfigData.ShipTypes type = Stage.BeeShipTypes[Random.Range(0, Stage.BeeShipTypes.Count)];
                    if (side == ConfigData.Configuration.HumanSide)
                    {
                        type = Stage.HumanShipTypes[Random.Range(0, Stage.HumanShipTypes.Count)];
                    }
                    while (side == ConfigData.Configuration.BeeSide &&
                           type == ConfigData.ShipTypes.Queen &&
                           Stage.BeeShipTypes.Count > 1 &&
                           (HasObstacles || _randomQueenCount == 2 || Utilities.RandomInt(4) != 3))
                    {
                        type = Stage.BeeShipTypes[Random.Range(0, Stage.BeeShipTypes.Count)];
                    }

                    long squadId = Utilities.GetNegativeSavedSquadId();
                    SavedSquad savedSquad = new SavedSquad(
                        squadId,
                        side,
                        $"{type}s #{squadId}",
                        Vector2.zero,
                        false,
                        false,
                        ConfigData.DefaultShootingStrategy,
                        ConfigData.UnsetColor,
                        null);
                    savedSquad.SetupRandomShips(type);
                    _randomSquadBuffer.Add(savedSquad);

                    if (type == ConfigData.ShipTypes.Queen)
                    {
                        _randomQueenCount++;
                    }

                    if (ConfigData.ArmedShipTypes.Contains(type) ||
                        (side == ConfigData.Configuration.BeeSide && Stage.OverrideBeeShipTypes.Count > 0) ||
                        (side == ConfigData.Configuration.HumanSide && Stage.OverrideHumanShipTypes.Count > 0) ||
                        CurrentLevelOptions.EnemyShipTypeOption != 0 ||
                        noVisibleArmedTypes)
                    {
                        hasArmedSquads = true;
                    }

                    if (i == CurrentLevelOptions.EnemySquadGenerationCount - 1 && !hasArmedSquads)
                    {
                        i--;
                        _randomSquadBuffer.RemoveAt(_randomSquadBuffer.Count - 1);
                    }
                }

                if (option == 0)
                {
                    if (side == ConfigData.Configuration.AISide)
                    {
                        CurrentLevelOptions.EnemySquads.AddRange(_randomSquadBuffer);
                    }
                    else
                    {
                        CurrentLevelOptions.ChosenSquads.AddRange(_randomSquadBuffer);
                    }
                }
                else if (side == ConfigData.Configuration.AISide)
                {
                    CurrentLevelOptions.EnemyReinforcements.AddRange(_randomSquadBuffer);
                }
            }
        }

        private static bool HasNoVisibleArmedTypes(int side)
        {
            if (side == ConfigData.Configuration.BeeSide)
            {
                foreach (ConfigData.ShipTypes type in ConfigData.UserProgressData.VisibleBeeShipTypes)
                {
                    if (ConfigData.ArmedShipTypes.Contains(type))
                    {
                        return false;
                    }
                }
                return true;
            }

            foreach (ConfigData.ShipTypes type in ConfigData.UserProgressData.VisibleHumanShipTypes)
            {
                if (ConfigData.ArmedShipTypes.Contains(type))
                {
                    return false;
                }
            }
            return true;
        }
    }
}
