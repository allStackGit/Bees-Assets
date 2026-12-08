using Assets.Scripts.Data;
using Assets.Scripts.Entities.Ships;
using System;
using System.Collections.Generic;
using System.Linq;
using UnityEngine;

namespace Assets.Scripts.Levels
{
    public partial class Level
    {
        private ScaledTimer _hivemindTimer = new ScaledTimer();
        private ScaledTimer _checkTriggersTimer = new ScaledTimer();
        private ScaledTimer _initialCommandDelayTimer = new ScaledTimer();
        private Action _startHivemindTimerCallback;

        private void StartHivemindTimer()
        {
            AddTimer(_hivemindTimer);
        }

        public void SetupHivemind()
        {
            CancelTimer(_hivemindTimer);
            if (Stage.ActivateHiveMind)
            {
                List<Squad> squads = State.GetAllSquads();
                for (int i = 0; i < squads.Count; i++)
                {
                    Squad squad = squads[i];
                    if ((HasPlayer && squad.Side != ConfigData.Configuration.AISide) || squad.IsImmobile || squad.HasCommandQueue)
                    {
                        continue;
                    }
                    squad.AddToCommandList();
                }

                _hivemindTimer.Reuse(.25f, GetHiveMindCommands, true);
                if (_startHivemindTimerCallback == null)
                {
                    _startHivemindTimerCallback = StartHivemindTimer;
                }
                _initialCommandDelayTimer.Reuse(Stage.InitialCommandDelay - .25f, _startHivemindTimerCallback);
                AddTimer(_initialCommandDelayTimer);
            }
        }
        public void MakeSaveLevel()
        {
            SaveLevelOptions = new LevelOptions(ConfigData.GetLevelData().GetNewId(), ConfigData.Configuration.AISide, $"Random Level #{ConfigData.GetLevelData().GetNewId()}", CurrentLevelOptions.MapIndex,
                CurrentLevelOptions.Obstacles, CurrentLevelOptions.ObstacleList, CurrentLevelOptions.AsteroidOption == 2 ? 2 : (ActivateCollisionAsteroids ? 1 : 0),
                ActivateFogOfWar ? 1 : 0, ActivateMining ? 1 : 0, false, true, -1, ActivateLoadingShipsMidLevel ? 1 : 0, CurrentLevelOptions.EnemyReinforcementDelay, CurrentLevelOptions.EnemyShipTypeOption, 0,
                CurrentLevelOptions.EnemyReinforcements.ToList(), CurrentLevelOptions.EnemySquads.ToList(), new List<int>(), "", new List<SavedSquad>(), Vector2.zero, Vector2.zero);
        }
        public void SetupShips()
        {
            bool rlShipSetup = global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage);
            if (rlShipSetup)
            {
                IsRlShipSetupInProgress = true;
            }

            try
            {
                SetupShipsForSide(ConfigData.Configuration.AISide);
                SetupShipsForSide(ConfigData.Configuration.UserSide);
                if (rlShipSetup)
                {
                    RandomizeRlOneVsOneSpawnPositions();
                    RandomizeRlOneVsOneFacing(ConfigData.Configuration.AISide);
                    RandomizeRlOneVsOneFacing(ConfigData.Configuration.UserSide);
                }
                AssignShipClearancesForSetup();
                // Static RL geometry is chosen only after every actual starting
                // hull (including Carrier children) has a valid position.
                if (rlShipSetup && global::RlOneVsOneTrainingBootstrap.OptionsFor(this).StaticObstaclesEnabled)
                    SetupObstacleLayoutAndPathfinder();
                if (CurrentLevelOptions.EnemyReinforcementDelay == 0)
                {
                    CurrentLevelOptions.EnemyReinforcementDelay = ConfigData.StandardReinforcementsDelay;
                }
            }
            finally
            {
                if (rlShipSetup)
                {
                    // Ship.Setup activates Hive Mind colliders before PositionSquads places them.
                    // Publish only the final formation geometry to sight/trigger consumers.
                    Physics2D.SyncTransforms();
                    IsRlShipSetupInProgress = false;
                }
            }
        }

        private void AssignShipClearancesForSetup()
        {
            List<Ship> ships = State.Ships;
            for (int i = 0; i < ships.Count; i++)
            {
                Ship ship = ships[i];
                if (!Stage.ShipClearances.TryGetValue(ship.ShipType, out int clearance))
                {
                    float halfWidth = ship.GetHalfWidth();
                    float halfHeight = ship.GetHalfHeight();
                    clearance = Mathf.CeilToInt(halfWidth > halfHeight ? halfWidth : halfHeight);
                    while (clearance % Pathfinder.Scale > 0)
                    {
                        clearance++;
                    }
                    clearance /= Pathfinder.Scale;
                    clearance = Mathf.Max(clearance, ConfigData.MinimumClearance);
                    Stage.ShipClearances.Add(ship.ShipType, clearance);
                }

                ship.Clearance = clearance;
                if (clearance > MaximumClearance)
                {
                    MaximumClearance = clearance;
                }
            }
        }

        private void SetupObstacleLayoutAndPathfinder()
        {
            SpawnObstacles();
            // SpawnObstacles activates pooled objects after layout creation.
            Physics2D.SyncTransforms();
            if (Pathfinder != null)
                Pathfinder.Setup();
            else
                Pathfinder = new Pathfinder(this);
        }

        private ScaledTimer _timeoutTimer = new ScaledTimer();
        public void SetupMapAndCamera(bool reuseActiveTrainingMap = false)
        {
            if (global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage))
            {
                // Static-obstacle geometry depends on the selected ship sizes, so the sampled
                // matchup must exist before map setup asks for those ship types. Ship setup calls
                // PrepareEpisode again later; that call is intentionally idempotent.
                global::RlOneVsOnePerArenaMatchups.PrepareEpisode(this);
                global::RlOneVsOneArenaMapSizeState.ConfigureTrainingMap(this, Map);

                bool useStaticObstacles = global::RlOneVsOneTrainingBootstrap.OptionsFor(this).StaticObstaclesEnabled;
                bool useCollisionAsteroids =
                    global::RlOneVsOneTrainingBootstrap.OptionsFor(this).CollisionAsteroidSpawnSeconds > 0f;
                bool useMiningAsteroids = global::RlOneVsOneTrainingBootstrap.OptionsFor(this).MiningAsteroidsEnabled;

                CurrentLevelOptions.Obstacles = useStaticObstacles ? "" : "No";
                CurrentLevelOptions.AsteroidOption = useCollisionAsteroids ? 1 : 0;
                CurrentLevelOptions.FogOfWar = 0;
                CurrentLevelOptions.Mining = useMiningAsteroids ? 1 : 0;
                HasObstacles = useStaticObstacles || useCollisionAsteroids;
                ActivateCollisionAsteroids = useCollisionAsteroids;
                ActivateMining = useMiningAsteroids;
                ActivateFogOfWar = false;
            }

            // A retained training map is already parented to this Level, active and
            // owned by the same Stage. Avoid re-walking its authored obstacle
            // hierarchy. ConfigureTrainingMap above still updates every arena
            // size and border transform before new ships are positioned.
            if (!reuseActiveTrainingMap)
            {
                Map.Setup(this);
            }

            if (CurrentLevelOptions.UserStartingPosition != Vector2.zero)
            {
                StartingPositions[ConfigData.Configuration.UserSide - 1] = CurrentLevelOptions.UserStartingPosition;
                Stage.DefaultCameraPosition = CurrentLevelOptions.UserStartingPosition;

            }
            else
            {
                StartingPositions[ConfigData.Configuration.UserSide - 1] = Map.UserStartingPosition;
            }
            if (CurrentLevelOptions.AIStartingPosition != Vector2.zero)
            {
                StartingPositions[ConfigData.Configuration.AISide - 1] = CurrentLevelOptions.AIStartingPosition;
            }
            else
            {
                StartingPositions[ConfigData.Configuration.AISide - 1] = Map.AIStartingPosition;
            }

            MapWidth = (int)(Mathf.Abs(Map.SpriteRenderer.localBounds.min.x) + Map.SpriteRenderer.localBounds.max.x);
            MapHeight = (int)(Mathf.Abs(Map.SpriteRenderer.localBounds.min.y) + Map.SpriteRenderer.localBounds.max.y);
            HalfMapWidth = MapWidth / 2;
            HalfMapHeight = MapHeight / 2;

            // Dedicated RL maps have physical lethal borders at the sprite edges.
            // Do not subtract the general-gameplay 5-unit navigation padding here:
            // the spawn sampler already reserves each rotated hull's radius plus
            // its own safety margin, and 24-unit arenas need the actual interior.
            bool rlArena = global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage);
            float paddingX = rlArena ? 0f : ConfigData.MapEdgePadding.x;
            float paddingY = rlArena ? 0f : ConfigData.MapEdgePadding.y;
            MinX = Map.SpriteRenderer.localBounds.min.x + paddingX;
            MinY = Map.SpriteRenderer.localBounds.min.y + paddingY;
            MaxX = Map.SpriteRenderer.localBounds.max.x - paddingX;
            MaxY = Map.SpriteRenderer.localBounds.max.y - paddingY;
            MapX = Map.SpriteRenderer.localBounds.max.x * 2;
            MapY = Map.SpriteRenderer.localBounds.max.y * 2;
            MaxDistance = Mathf.Sqrt(MapX * MapX + MapY * MapY);
            HalfX = MapX / 2;
            HalfY = MapY / 2;

            if (!Stage.IsTraining && !Stage.UnlockCamera && Stage.PrimaryLevel == this)
            {
                Stage.SetupCamera();

                Stage.SquadTabs.ForEach((tab) =>
                {
                    tab.Background.GetComponent<UnityEngine.UI.Image>().color = ConfigData.GetUIColor("ui-green-screen");
                    tab.HideTab();
                });

            }

            if (HasObstacles &&
                !(rlArena && global::RlOneVsOneTrainingBootstrap.OptionsFor(this).StaticObstaclesEnabled))
                SetupObstacleLayoutAndPathfinder();

            if (ConfigData.CurrentGameMode == ConfigData.GameModes.FishTank)
            {
                Stage.Camera.orthographicSize = Map.MaxZoom;
            }

        }
    }
}
