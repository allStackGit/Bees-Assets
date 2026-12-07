using Assets.Scripts.Data;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Projectiles;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels.Commands;
using Assets.Scripts.UI_Components;
using Assets.Scripts.UIComponents;
using System;
using System.Collections.Generic;
using System.Linq;
using TMPro;
using UnityEngine;
using UnityEngine.Events;
using UnityEngine.EventSystems;
using UnityEngine.Playables;
using UnityEngine.Rendering;
using UnityEngine.SceneManagement;
using UnityEngine.UI;

namespace Assets.Scripts.Levels
{
    /// <summary>
    /// A container class for the map and all entities in it. Can coexist or be indepdentent with any number of levels. Belongs to a stage.
    /// </summary>
    public partial class Level: MonoBehaviour
    {
        public GameState State;

        // Gameplay time belongs to the Level. The ordinary scene loop
        // retains Unity's frame/fixed-frame semantics until a scheduler
        // explicitly takes ownership of this arena's clock.
        private double? _ownedSimulationTime;
        private float _ownedSimulationDelta;
        private int _ownedSimulationFixedUpdates;
        internal int SimulationFixedUpdates => HasOwnedSimulationClock
            ? _ownedSimulationFixedUpdates : Stage.FixedUpdates;
        internal bool HasOwnedSimulationClock => _ownedSimulationTime.HasValue;
        internal float SimulationTime => _ownedSimulationTime.HasValue
            ? (float)_ownedSimulationTime.Value : Time.time;
        internal float SimulationDeltaTime => _ownedSimulationTime.HasValue
            ? _ownedSimulationDelta : Time.deltaTime;

        internal void OwnSimulationClock(double initialTime, float fixedDelta)
        {
            if (double.IsNaN(initialTime) || double.IsInfinity(initialTime) ||
                float.IsNaN(fixedDelta) || float.IsInfinity(fixedDelta) || fixedDelta <= 0f ||
                _ownedSimulationTime.HasValue || !ArenaPhysicsScene.IsValid() ||
                ArenaPhysicsScene.Equals(Physics2D.defaultPhysicsScene))
                throw new InvalidOperationException("Arena clock ownership requires isolated physics.");
            _ownedSimulationTime = initialTime;
            _ownedSimulationDelta = fixedDelta;
        }

        internal void AdvanceOwnedSimulationClock()
        {
            if (!_ownedSimulationTime.HasValue)
                throw new InvalidOperationException("Arena simulation clock is not owned.");
            _ownedSimulationTime += _ownedSimulationDelta;
            _ownedSimulationFixedUpdates++;
        }

        // Use the physics world that actually owns this Level, not the
        // process-wide default world.
        internal PhysicsScene2D ArenaPhysicsScene => gameObject.scene.GetPhysicsScene2D();

        // Invoked before gameplay setup by an arena scheduler. Existing
        // synchronous training and ordinary game scenes never call this.
        internal void CreateIsolatedArenaPhysicsScene()
        {
            if (State != null || HasOwnedSimulationClock ||
                !ArenaPhysicsScene.Equals(Physics2D.defaultPhysicsScene))
                throw new InvalidOperationException("Arena physics must be isolated before setup.");
            Transform parent = transform.parent;
            // World-space targeting uses Level.GetPosition() as the map
            // offset. Only the XY coordinate contract matters for 2D
            // physics: the authored Stage prefab has scale (1, 1, 0).
            if (parent != null)
            {
                Vector3 scale = parent.lossyScale;
                if (parent.position.x != 0f || parent.position.y != 0f ||
                    parent.rotation != Quaternion.identity ||
                    !Mathf.Approximately(scale.x, 1f) || !Mathf.Approximately(scale.y, 1f))
                    throw new InvalidOperationException("Arena root requires an identity XY stage transform.");
            }
            var isolated = SceneManager.CreateScene(
                $"BeesArena-{GetEntityId()}", new CreateSceneParameters(LocalPhysicsMode.Physics2D));
            transform.SetParent(null, true);
            SceneManager.MoveGameObjectToScene(gameObject, isolated);
        }

        // Pooled gameplay objects may still be parented to a different
        // arena. Move the complete hierarchy before attaching it to the
        // destination, so colliders join that arena's actual physics world.
        internal static void AttachArenaObject(Transform child, Transform parent, bool worldPositionStays = true)
        {
            if (child.gameObject.scene != parent.gameObject.scene &&
                !child.gameObject.scene.GetPhysicsScene2D().Equals(parent.gameObject.scene.GetPhysicsScene2D()))
            {
                Vector3 localPosition = child.localPosition;
                Quaternion localRotation = child.localRotation;
                Vector3 localScale = child.localScale;
                child.SetParent(null, true);
                SceneManager.MoveGameObjectToScene(child.gameObject, parent.gameObject.scene);
                child.SetParent(parent, worldPositionStays);
                if (!worldPositionStays)
                {
                    child.localPosition = localPosition;
                    child.localRotation = localRotation;
                    child.localScale = localScale;
                }
                return;
            }
            child.SetParent(parent, worldPositionStays);
        }
        // If the Hive Mind is active, get commands from the server.
        // Dedicated ML-Agents training is owned by the RlOneVsOne policy adapters.
        public bool HasObstacles, ActivateCollisionAsteroids, ActivateMining, ActivateFogOfWar, ActivateLoadingShipsMidLevel;
        public UI_Components.Map Map;
        public LevelConstructor LevelConstructor;
        public Pathfinder Pathfinder;
        public float MinX, MinY, MaxX, MaxY;
        public Vector2[] StartingPositions = new Vector2[2];

        /// <summary>
        /// Whether or not the level has been setup initially on the server
        /// </summary>
        public bool IsLevelSetupOnServer;
        /// <summary>
        /// Whether or not this level is currently connected and setup on the server, regardless of whether other levels are connected
        /// </summary>
        public bool IsLevelConnectedToServer;
        public bool IsRestarting;
        internal bool IsRlShipSetupInProgress;
        public bool HasPlayer;
        /// <summary>
        /// Some levels have triggers set at the beginning but if a level has continuous triggers then new triggers can be added and need to be checked for throughout the level
        /// </summary>
        public bool HasContinuousTriggers;
        /// <summary>
        /// Whether or not a tester pressed the pause key to pause the game
        /// </summary>
        public bool IsPausedByTester;
        public int WinningSide;
        public float MapX, MapY, MaxDistance, HalfX, HalfY;
        public int MapWidth, MapHeight, HalfMapWidth, HalfMapHeight, MaximumClearance;
        public float Seconds, StartTime;
        public int TriggersActivated;
        public float TimePaused;
        public List<Trigger> Triggers = new List<Trigger>();
        public List<Trigger> NextTriggers = new List<Trigger>();
        public LevelOptions SaveLevelOptions;
        public LevelOptions CurrentLevelOptions;
        public Data.Map MapData;
        public List<SavedSquad> AllSquads = new List<SavedSquad>();
        public string Name;
        /// <summary>
        /// All the ids of requests that have been handled by this level. Must be level specific because it's used to remove handled requests from ConfigData
        /// </summary>
        public HashSet<long> HandledRequests = new HashSet<long>();
        public Stage Stage;
        public bool DidUserWin;
        /// <summary>
        /// The chosen obstacle map
        /// </summary>
        public ObstacleMap ObstacleMap;
        public List<ScaledTimer> Timers = new List<ScaledTimer>();
        /// <summary>
        /// The Id of the Game connection on the server
        /// </summary>
        public long ServerGameId;
        /// <summary>
        /// The sum of all the minerals in asteroids on the map at the start of the level
        /// </summary>
        public int MaxMinerals;


        public void Setup(Stage stage, string name)
        {
            Stage = stage;
            Name = name;
            gameObject.name = $"Level - {Name}";

            if (ConfigData.CurrentGameMode == ConfigData.GameModes.Campaign)
            {
                Stage.ReplaceDeadShips = true;
                Stage.RecordStats = true;
            }

            LevelConstructor = new LevelConstructor(this);
            if (global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage))
            {
                // Dedicated ML-Agents training is fully local once startup settings have loaded.
                // Keep the level logically available to gameplay components without creating a
                // server game or allowing a later socket close to mark the training level offline.
                IsLevelSetupOnServer = true;
                IsLevelConnectedToServer = true;
            }
            else
            {
                LevelConstructor.RequestServerSetup();
            }

            if (Stage.DoesUserHaveController)
            {
                HasPlayer = true;
                if (ConfigData.IsUserLoadingCustomSquads)
                {
                    Stage.UseFullyRandomSquads = false;
                }
                if (ConfigData.IsUserLoadingCustomEnemySquads)
                {
                    Stage.UseFullyRandomEnemySquads = false;
                }
            }
            else
            {
                HasPlayer = ConfigData.Configuration.DoesUserHaveController;
            }

            //_obstacleLists = new Dictionary<int, List<GameObject>>()
            //{
            //    {0, Stage.Prefabs.EmptyObstacleList }, // it's important to have this here so we choose an empty level for testing
            //    {1, Stage.Prefabs.MazePrefabs },
            //    {2, Stage.Prefabs.ThreePathsPrefabs },
            //    {3, Stage.Prefabs.ForestPrefabs },
            //    {4, Stage.Prefabs.TheWallPrefabs }
            //};

            // Setup Game State
            State = gameObject.AddComponent<GameState>();
            State.Setup(this);
            SetupLevel();
        }
    }
}
