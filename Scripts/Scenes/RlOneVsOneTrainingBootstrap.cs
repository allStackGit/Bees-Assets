using Assets.Scripts;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Levels;
using Assets.Scripts.UIComponents;
using Assets.Scripts.UI_Components;
using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Compression;
using System.Text;
using Newtonsoft.Json;
using Unity.MLAgents;
using UnityEngine;
using UnityEngine.Rendering;
using UnityEngine.SceneManagement;

/// <summary>
/// Configures the dedicated neural-network combat scene. The defaults preserve the original small
/// Wasp-vs-Gunship 1v1 proof, while standalone ML-Agents workers can override curriculum/environment
/// dimensions through command-line arguments passed with mlagents-learn --env-args.
/// </summary>
internal static class RlOneVsOneTrainingBootstrap
{
    internal const string TrainingSceneName = "RL 1v1 Training";
    internal const string ObserveVisibleObstaclesFlag = "--bees-rl-observe-visible-obstacles";
    internal const string ObserveRealtimeFlag = "--bees-rl-observe-realtime";
    internal const int TrainingLevelCount = 1;

    // Keep these original proof constants as the stable no-argument defaults. Runtime code uses the
    // Current* accessors below so command-line curriculum changes do not alter serialized scene state.
    internal const int TrainingTimeoutSeconds = RlOneVsOneTrainingOptions.DefaultEpisodeTimeoutSeconds;
    internal const int TrainingMapIndex = 2; // Reuse Titania's art/prefab plumbing, then resize it for this scene only.
    internal const float TrainingMapSize = RlOneVsOneTrainingOptions.DefaultMapSize;
    internal const float TrainingCameraSize = TrainingMapSize / 2f;
    internal const float SpawnRadius = TrainingMapSize / 4f;

    private const float AuthoredMapSize = 512f;
    private const float BorderThickness = 24f;
    private const float BorderHalfThickness = BorderThickness / 2f;
    private const float BorderOverhang = BorderThickness * 2f;

    // Stable default matchup retained for checkpoint compatibility and the no-argument proof.
    internal const ConfigData.ShipTypes BeeShipType = ConfigData.ShipTypes.Wasp;
    internal const ConfigData.ShipTypes HumanShipType = ConfigData.ShipTypes.Gunship;

    private static RlOneVsOneTrainingOptions _runtimeOptions;
    private static ulong? _trainingSceneHandle;
    private static bool _trainingSceneMatches;

    internal const string CurriculumStageParameter = "bees_curriculum_stage";
    internal const string CurriculumReplayParameter = "bees_curriculum_replay_probability";
    private const string CurriculumArgument = "--rl-curriculum-json=";
    private const string CurriculumGzipPrefix = "gzip:";
    private const int CurriculumJsonLimit = 2 * 1024 * 1024;

    private static string DecodeCurriculumArgument(string argument)
    {
        string json = argument.Substring(CurriculumArgument.Length);
        if (json.StartsWith(CurriculumGzipPrefix, StringComparison.Ordinal))
        {
            if (argument.Length > 20000)
                throw new ArgumentException("Compressed Bees curriculum exceeds the portable command-line budget.");
            byte[] compressed = Convert.FromBase64String(json.Substring(CurriculumGzipPrefix.Length));
            using (var input = new MemoryStream(compressed))
            using (var gzip = new GZipStream(input, CompressionMode.Decompress))
            using (var output = new MemoryStream())
            {
                byte[] buffer = new byte[8192];
                int count;
                while ((count = gzip.Read(buffer, 0, buffer.Length)) > 0)
                {
                    if (output.Length + count > CurriculumJsonLimit)
                        throw new ArgumentException("Resolved Bees curriculum exceeds the decoded size limit.");
                    output.Write(buffer, 0, count);
                }
                json = Encoding.UTF8.GetString(output.ToArray());
            }
        }
        if (json.Length > CurriculumJsonLimit)
            throw new ArgumentException("Resolved Bees curriculum exceeds the decoded size limit.");
        return json;
    }

    [Serializable]
    private sealed class CurriculumSelfPlay
    {
        [JsonProperty(Required = Required.Always)]
        public float latest_ratio;
    }

    [Serializable]
    private sealed class CurriculumStage
    {
        public string[] environment_args;
        public int[] replay_stages;
        public float replay_fraction;
        public CurriculumSelfPlay self_play;
    }

    [Serializable]
    private sealed class CurriculumDefinition
    {
        public int seed;
        public int initial_stage;
        public float initial_replay_probability;
        public CurriculumStage[] stages;
    }

    private static CurriculumDefinition _curriculum;
    private static RlOneVsOneTrainingOptions[] _curriculumOptions;
    private static int _curriculumRootSeed;

    private sealed class ArenaCurriculum
    {
        internal System.Random Random;
        internal int Scenario;
        internal int ScheduledStage;
        internal float ReplayProbability;
    }

    private static readonly Dictionary<Level, ArenaCurriculum> ArenaCurricula =
        new Dictionary<Level, ArenaCurriculum>();

    internal static bool HasCurriculum => _curriculum != null;
    internal static int CurriculumScenarioFor(Level level) =>
        level != null && ArenaCurricula.TryGetValue(level, out var state)
            ? state.Scenario : _curriculum?.initial_stage ?? 0;
    internal static int CurriculumScheduledStageFor(Level level) =>
        level != null && ArenaCurricula.TryGetValue(level, out var state)
            ? state.ScheduledStage : _curriculum?.initial_stage ?? 0;
    internal static int CurriculumBattleIdentityFor(Level level) =>
        CurriculumScheduledStageFor(level) * 128 + CurriculumScenarioFor(level);
    internal static float CurriculumBattleProbabilityFor(Level level) =>
        level != null && ArenaCurricula.TryGetValue(level, out var state)
            ? state.ReplayProbability : _curriculum?.initial_replay_probability ?? 0f;

    // Process defaults define the immutable policy ABI. Mutable battle
    // settings are read from the owning Level, including mid-battle spawns.
    internal static RlOneVsOneTrainingOptions CurrentOptions => RuntimeOptions;
    internal static RlOneVsOneTrainingOptions OptionsFor(Level level) =>
        RlOneVsOnePerArenaMatchups.PreparedOptionsFor(level) ?? ScenarioOptionsFor(level);

    internal static RlOneVsOneTrainingOptions ScenarioOptionsFor(Level level) =>
        _curriculumOptions != null && level != null && ArenaCurricula.TryGetValue(level, out var state)
            ? _curriculumOptions[state.Scenario - 1] : RuntimeOptions;

    internal static float MaximumArenaMapSize
    {
        get
        {
            float maximum = RuntimeOptions.MapSizeMaximum;
            if (_curriculumOptions != null)
                foreach (var options in _curriculumOptions)
                    maximum = Mathf.Max(maximum, options.MapSizeMaximum);
            return maximum;
        }
    }

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.SubsystemRegistration)]
    private static void ResetTrainingOptions()
    {
        _runtimeOptions = null;
        _trainingSceneHandle = null;
        _curriculum = null;
        _curriculumOptions = null;
        _curriculumRootSeed = 0;
        ArenaCurricula.Clear();
        ConfigureHeadlessRpcPoller();
    }

    private static void ConfigureHeadlessRpcPoller()
    {
        // ML-Agents owns one synchronous gRPC channel per Unity player.
        // Grpc.Core normally creates a completion-polling pool proportional
        // to host CPU count in every player, even with one Unity job worker.
        // Configure it before Academy's first channel is initialized.
        if (Application.isEditor || !HasCommandLineFlag("--bees-grpc-single-poller"))
            return;
        try
        {
            // The ML-Agents package owns this precompiled dependency; do
            // not add a second direct assembly/package reference to Bees.
            Type environment = Type.GetType("Grpc.Core.GrpcEnvironment, Grpc.Core", false);
            var setThreads = environment?.GetMethod("SetThreadPoolSize", new[] { typeof(int) });
            var setQueues = environment?.GetMethod("SetCompletionQueueCount", new[] { typeof(int) });
            if (setThreads == null || setQueues == null)
            {
                Debug.LogWarning("Bees headless gRPC poller configuration unavailable.");
                return;
            }
            setThreads.Invoke(null, new object[] { 1 });
            setQueues.Invoke(null, new object[] { 1 });
            Debug.Log("Bees headless gRPC completion pollers=1 queues=1.");
        }
        catch (Exception exception)
        {
            // Package or initialization-order differences must not prevent
            // a player from connecting to its trainer.
            Debug.LogWarning("Bees headless gRPC poller configuration failed: " +
                exception.GetBaseException().Message);
        }
    }

    private static void LoadCurriculum()
    {
        if (_curriculum != null)
        {
            return;
        }
        string[] args = Environment.GetCommandLineArgs();
        string encoded = Array.Find(args, arg => arg.StartsWith(CurriculumArgument, StringComparison.Ordinal));
        if (encoded == null)
        {
            return;
        }
        // An omitted self_play is an inherited ratio, not a zero-valued override.
        // Unity's inline serializer can materialize missing nested classes.
        CurriculumDefinition plan = JsonConvert.DeserializeObject<CurriculumDefinition>(
            DecodeCurriculumArgument(encoded));
        if (plan == null || plan.stages == null || plan.stages.Length < 1 ||
            plan.stages.Length > 64 || plan.initial_stage < 1 || plan.initial_stage > plan.stages.Length ||
            plan.seed < 0)
        {
            throw new ArgumentException("Invalid frozen Bees curriculum.");
        }
        // Native Hub environment options are complete --rl-* flag/value tokens.
        // Preserve non-environment runtime flags, especially hybrid self-play.
        var common = new List<string>();
        foreach (string arg in args)
        {
            if (!arg.StartsWith("--rl-", StringComparison.OrdinalIgnoreCase) &&
                !arg.StartsWith(CurriculumArgument, StringComparison.Ordinal))
            {
                common.Add(arg);
            }
        }
        var options = new RlOneVsOneTrainingOptions[plan.stages.Length];
        for (int i = 0; i < plan.stages.Length; i++)
        {
            CurriculumStage stage = plan.stages[i];
            if (stage == null || stage.environment_args == null || stage.replay_stages == null ||
                float.IsNaN(stage.replay_fraction) || stage.replay_fraction < 0f || stage.replay_fraction >= 1f ||
                (stage.replay_fraction > 0f && stage.replay_stages.Length == 0))
            {
                throw new ArgumentException("Invalid frozen Bees curriculum stage " + (i + 1));
            }
            var earlier = new HashSet<int>();
            foreach (int previous in stage.replay_stages)
            {
                if (previous < 1 || previous > i || !earlier.Add(previous))
                {
                    throw new ArgumentException("Invalid earlier Bees curriculum stage.");
                }
            }
            var stageArgs = new List<string>(common);
            stageArgs.AddRange(stage.environment_args);
            options[i] = RlOneVsOneTrainingOptions.Parse(stageArgs.ToArray());
            if (stage.self_play != null &&
                (float.IsNaN(stage.self_play.latest_ratio) || stage.self_play.latest_ratio < 0f ||
                 stage.self_play.latest_ratio > 1f || !options[i].HybridSelfPlayLatestRatio.HasValue ||
                 (stage.self_play.latest_ratio < 1f && options[i].HybridSelfPlayLatestRatio.Value >= 1d)))
            {
                throw new ArgumentException("Invalid curriculum self-play probability or missing historical controller roles.");
            }
        }
        ValidateReplayProbability(plan.stages[plan.initial_stage - 1], plan.initial_replay_probability);
        _curriculumOptions = options;
        _curriculum = plan;
        _runtimeOptions = options[plan.initial_stage - 1];
        _curriculumRootSeed = RlOneVsOneScenarioSeed.DeriveProcessRoot(plan.seed, args);
    }

    private static void ValidateReplayProbability(CurriculumStage stage, float probability)
    {
        if (float.IsNaN(probability) || probability < 0f || probability >= 1f ||
            ((stage.replay_fraction > 0f) != (probability > 0f)))
        {
            throw new ArgumentException("Invalid learner-owned Bees curriculum replay probability.");
        }
    }

    // SetupLevel is called after the previous battle has terminated and before
    // a new map, fleet, timeout or any ship observations are initialized.
    internal static bool PrepareCurriculumEpisode(Level level)
    {
        RlOneVsOnePerArenaMatchups.ClearPreparedOptions(level);
        if (_curriculum == null)
        {
            return false;
        }
        float requested = Academy.Instance.EnvironmentParameters.GetWithDefault(
            CurriculumStageParameter, _curriculum.initial_stage);
        int current = Mathf.RoundToInt(requested);
        if (requested != current || current < 1 || current > _curriculum.stages.Length)
        {
            throw new InvalidOperationException("Invalid learner-owned Bees curriculum stage.");
        }
        CurriculumStage definition = _curriculum.stages[current - 1];
        float probability = Academy.Instance.EnvironmentParameters.GetWithDefault(
            CurriculumReplayParameter, current == _curriculum.initial_stage
                ? _curriculum.initial_replay_probability : definition.replay_fraction);
        ValidateReplayProbability(definition, probability);
        if (!ArenaCurricula.TryGetValue(level, out ArenaCurriculum arena))
        {
            int index = RlOneVsOneScenarioSeed.GetArenaIndex(level);
            int seed = index == 0 ? _curriculumRootSeed :
                RlOneVsOneScenarioSeed.Derive(_curriculumRootSeed, index, 0x43555252);
            arena = new ArenaCurriculum
            {
                Random = new System.Random(seed),
                Scenario = _curriculum.initial_stage
            };
            ArenaCurricula.Add(level, arena);
        }
        int selected = current;
        if (definition.replay_stages.Length > 0 && arena.Random.NextDouble() < probability)
            selected = definition.replay_stages[arena.Random.Next(definition.replay_stages.Length)];
        bool changed = selected != arena.Scenario;
        arena.ScheduledStage = current;
        arena.ReplayProbability = probability;
        arena.Scenario = selected;
        return changed;
    }


    private static bool ValidationOnlyRequested
    {
        get
        {
            string[] args = Environment.GetCommandLineArgs();
            for (int i = 0; i < args.Length; i++)
            {
                if (string.Equals(
                    args[i],
                    RlOneVsOneTrainingOptions.ValidationOnlyFlag,
                    StringComparison.OrdinalIgnoreCase))
                {
                    return true;
                }
            }
            return false;
        }
    }

    internal static bool IsDedicatedTrainingRuntime
    {
        get
        {
            Scene scene = SceneManager.GetActiveScene();
            // The scene name is a native-to-managed string conversion on
            // every access. Controller and ship checks run many times per
            // fixed step; classify once per active scene handle instead.
            ulong handle = scene.handle.GetRawData();
            if (_trainingSceneHandle != handle)
            {
                _trainingSceneMatches = ShouldApply(scene.name);
                _trainingSceneHandle = handle;
            }
            return _trainingSceneMatches;
        }
    }

    internal static bool ObserveVisibleObstaclesRequested =>
        HasCommandLineFlag(ObserveVisibleObstaclesFlag);

    internal static bool ObserveRealtimeRequested =>
        Application.isEditor && HasCommandLineFlag(ObserveRealtimeFlag);

    internal static float CurrentHealthRatio => RuntimeOptions.HealthRatio;
    internal static float CurrentMapSize => RuntimeOptions.MapSize;
    internal static float CurrentCameraSize => CurrentMapSize / 2f;
    internal static float CurrentSpawnRadius => CurrentMapSize / 4f;
    internal static int CurrentTimeoutSeconds => RuntimeOptions.EpisodeTimeoutSeconds;
    internal static int CurrentShipsPerSide => RuntimeOptions.ShipsPerSide;

    // The RL team-size setting caps all living ships, including temporary minions and Carrier
    // children. Normal campaign, Free Play, and other gameplay modes retain their own rules.
    // Fixed single-type spawner matchups use one spawner and ordinary faction teammates,
    // rather than N copies of the Queen, Scout, or Carrier. Explicit multi-type and sampled
    // compositions remain intact.
    internal static ConfigData.ShipTypes GetInitialRosterShipType(Level level, int side, int slot)
    {
        ConfigData.ShipTypes type = RlOneVsOnePerArenaMatchups.GetShipType(level, side, slot);
        var options = OptionsFor(level);
        if (slot == 0 || options.MatchupMode != RlOneVsOneMatchupMode.Fixed)
        {
            return type;
        }

        IReadOnlyList<ConfigData.ShipTypes> configured = side == ConfigData.Configuration.BeeSide
            ? options.BeeShipTypes
            : options.HumanShipTypes;
        if (configured.Count == 1 &&
            (type == ConfigData.ShipTypes.Queen ||
             type == ConfigData.ShipTypes.Scout ||
             type == ConfigData.ShipTypes.Carrier))
        {
            return side == ConfigData.Configuration.BeeSide
                ? ConfigData.ShipTypes.Wasp
                : ConfigData.ShipTypes.Gunship;
        }
        return type;
    }

    internal static int GetAvailableSpawnSlots(Level level, int side)
    {
        if (level == null || level.State == null || !IsActiveFor(level.Stage))
        {
            return int.MaxValue;
        }

        int available = OptionsFor(level).ShipsPerSide;
        List<Ship> ships = level.State.GetShips(side);
        for (int i = 0; i < ships.Count && available > 0; i++)
        {
            if (ships[i] != null && !ships[i].IsDead)
            {
                available--;
            }
        }
        return available;
    }
    internal static int CurrentDecisionPeriod => RuntimeOptions.DecisionPeriod;
    internal static double? CurrentHybridSelfPlayLatestRatio => RuntimeOptions.HybridSelfPlayLatestRatio;
    // Use the scheduled stage even when replaying an earlier environment.
    // Keep the original role ABI fixed for the whole job.
    internal static double? BattleSelfPlayLatestRatioFor(Level level) =>
        _curriculum?.stages[CurriculumScheduledStageFor(level) - 1].self_play is CurriculumSelfPlay selfPlay
            ? (double?)selfPlay.latest_ratio : CurrentHybridSelfPlayLatestRatio;
    internal static bool HasCurriculumSelfPlayOverrides =>
        _curriculum != null && Array.Exists(_curriculum.stages, stage => stage.self_play != null);
    internal static bool UsesHistoricalControllerSlots =>
        CurrentHybridSelfPlayLatestRatio.HasValue && CurrentHybridSelfPlayLatestRatio.Value < 1d;
    internal static bool CurrentMovementDisabled => RuntimeOptions.MovementDisabled;
    internal static bool CurrentMovementDisabledForTeam(int teamId) =>
        RuntimeOptions.MovementDisabledForTeam(teamId);
    internal static bool CurrentMovementDisabledForSide(Level level, int side) =>
        OptionsFor(level).MovementDisabledForTeam(
            RlOneVsOneEpisodeCoordinator.GetAssignedOrNextTeamIdForSide(level, side));
    internal static float CurrentCollisionAsteroidSpawnSeconds => RuntimeOptions.CollisionAsteroidSpawnSeconds;
    internal static bool CurrentStaticObstaclesEnabled => RuntimeOptions.StaticObstaclesEnabled;
    internal static bool CurrentMiningAsteroidsEnabled => RuntimeOptions.MiningAsteroidsEnabled;
    internal static bool CurrentCommunicationLoggingEnabled => RuntimeOptions.CommunicationLoggingEnabled;
    internal static bool CurrentEpisodeLoggingEnabled => RuntimeOptions.EpisodeLoggingEnabled;
    internal static RlEpisodeLogCategory CurrentEpisodeLogCategories => RuntimeOptions.EpisodeLogCategories;

    internal static bool ShouldConstrainShipsToArena(bool staticObstaclesEnabled)
    {
        return !staticObstaclesEnabled;
    }

    private static RlOneVsOneTrainingOptions RuntimeOptions
    {
        get
        {
            if (_runtimeOptions == null)
            {
                _runtimeOptions = RlOneVsOneTrainingOptions.Parse(Environment.GetCommandLineArgs());
            }
            return _runtimeOptions;
        }
    }

    private static bool HasCommandLineFlag(string flag)
    {
        string[] args = Environment.GetCommandLineArgs();
        for (int i = 0; i < args.Length; i++)
        {
            if (string.Equals(args[i], flag, StringComparison.OrdinalIgnoreCase))
            {
                return true;
            }
        }
        return false;
    }

    internal static bool ShouldApply(string sceneName)
    {
        return sceneName == TrainingSceneName;
    }

    internal static bool IsActiveFor(Stage stage)
    {
        return stage != null && stage.IsTrainingNueralNetwork && IsDedicatedTrainingRuntime;
    }

    /// <summary>
    /// Keep the visual training view in the Unity Editor and ordinary standalone players, but do not
    /// ask the gameplay layer to construct/render presentation work in a dedicated headless player.
    /// ML-Agents --no-graphics produces a null graphics device; batch-mode standalone execution is
    /// also treated as headless. Editor tests remain on the visible-training path regardless of how
    /// the Editor process itself was launched.
    /// </summary>
    internal static bool IsHeadlessTrainingRuntime =>
        !ShouldRenderTraining(Application.isEditor, Application.isBatchMode, SystemInfo.graphicsDeviceType) &&
        IsDedicatedTrainingRuntime;

    internal static bool ShouldRenderTraining(bool isEditor, bool isBatchMode, GraphicsDeviceType graphicsDeviceType)
    {
        if (isEditor)
        {
            return true;
        }

        return !isBatchMode && graphicsDeviceType != GraphicsDeviceType.Null;
    }

    internal static ConfigData.ShipTypes GetShipTypeForSide(int side)
    {
        return GetShipTypeForSide(side, 0);
    }

    internal static ConfigData.ShipTypes GetShipTypeForSide(int side, int shipIndex)
    {
        if (side == ConfigData.Configuration.BeeSide)
        {
            return RuntimeOptions.GetBeeShipType(shipIndex);
        }
        if (side == ConfigData.Configuration.HumanSide)
        {
            return RuntimeOptions.GetHumanShipType(shipIndex);
        }
        throw new ArgumentOutOfRangeException(nameof(side), side, "RL training side must be Bees or Humans.");
    }

    internal static Vector2 GetShipFormationOffset(int shipIndex)
    {
        int shipCount = CurrentShipsPerSide;
        if (shipIndex < 0 || shipIndex >= shipCount)
        {
            throw new ArgumentOutOfRangeException(nameof(shipIndex));
        }
        if (shipCount == 1)
        {
            return Vector2.zero;
        }

        int columns = Mathf.CeilToInt(Mathf.Sqrt(shipCount));
        int rows = Mathf.CeilToInt((float)shipCount / columns);
        int row = shipIndex / columns;
        int column = shipIndex % columns;
        int itemsInRow = Mathf.Min(columns, shipCount - row * columns);

        // Scale formation spacing with the selected arena while capping it so a larger map does not
        // scatter a small team unnecessarily. The last partial row is centered independently.
        float spacing = Mathf.Clamp(CurrentMapSize / (Mathf.Max(columns, rows) + 4f), 1.5f, 6f);
        float x = (column - (itemsInRow - 1) * 0.5f) * spacing;
        float y = (row - (rows - 1) * 0.5f) * spacing;
        return new Vector2(x, y);
    }

    /// <summary>
    /// Reuses the normal Titania map object so all normal map ownership/pooling code stays intact,
    /// but resizes the playable area and its four trigger borders for this training process only.
    /// </summary>
    internal static void ConfigureTrainingMap(Map map)
    {
        if (map == null || map.SpriteRenderer == null)
        {
            return;
        }

        float mapSize = CurrentMapSize;
        float spawnRadius = CurrentSpawnRadius;
        map.SpriteRenderer.size = new Vector2(mapSize, mapSize);
        float scale = mapSize / AuthoredMapSize;
        map.SizeMultiplier = new Vector2(scale, scale);
        map.UserStartingPosition = new Vector2(0f, -spawnRadius);
        map.AIStartingPosition = new Vector2(0f, spawnRadius);

        float halfMap = mapSize / 2f;
        float borderCenter = halfMap + BorderHalfThickness;
        float longBorder = mapSize + BorderOverhang;
        MapBorder[] borders = map.GetComponentsInChildren<MapBorder>(true);
        for (int i = 0; i < borders.Length; i++)
        {
            Transform border = borders[i].transform;
            string borderName = border.name;
            Vector3 position = border.localPosition;
            Vector3 size = border.localScale;

            if (borderName.Contains("Top Border"))
            {
                position.x = 0f;
                position.y = borderCenter;
                size.x = longBorder;
                size.y = BorderThickness;
            }
            else if (borderName.Contains("Bottom Border"))
            {
                position.x = 0f;
                position.y = -borderCenter;
                size.x = longBorder;
                size.y = BorderThickness;
            }
            else if (borderName.Contains("Right Border"))
            {
                position.x = borderCenter;
                position.y = 0f;
                size.x = BorderThickness;
                size.y = longBorder;
            }
            else if (borderName.Contains("Left Border"))
            {
                position.x = -borderCenter;
                position.y = 0f;
                size.x = BorderThickness;
                size.y = longBorder;
            }
            else
            {
                continue;
            }

            border.localPosition = position;
            border.localScale = size;
        }
    }

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void InstallStartupGate()
    {
        if (!IsDedicatedTrainingRuntime)
        {
            return;
        }

        Stage stage = UnityEngine.Object.FindFirstObjectByType<Stage>();
        if (stage == null)
        {
            Debug.LogError("RL 1v1 training scene loaded without a Stage.");
            return;
        }

        RlOneVsOneTrainingStartupGate gate = stage.GetComponent<RlOneVsOneTrainingStartupGate>();
        if (gate == null)
        {
            gate = stage.gameObject.AddComponent<RlOneVsOneTrainingStartupGate>();
        }
        gate.Configure(stage);
    }

    internal static bool TryApplyAfterSettingsLoaded(Stage stage)
    {
        if (stage == null)
        {
            return false;
        }

        if (!ConfigData.AreAllSettingsLoaded)
        {
            throw new InvalidOperationException(
                "RL 1v1 training bootstrap cannot run before all server settings have loaded.");
        }

        try
        {
            LoadCurriculum();
            if (ValidationOnlyRequested)
            {
                RlOneVsOneTrainingOptions options = RuntimeOptions;
                stage.IsTrainingNueralNetwork = false;
                Debug.Log($"RL training command-line validation succeeded: {options.Describe()}");
                if (!Application.isEditor)
                {
                    Application.Quit(0);
                }
                return false;
            }

            Apply(stage);
            return true;
        }
        catch (ArgumentException exception)
        {
            // A typo in an --env-args flag must never silently train the default environment.
            stage.IsTrainingNueralNetwork = false;
            Debug.LogError($"Invalid RL training command-line configuration: {exception.Message}");
            if (!Application.isEditor)
            {
                Application.Quit(2);
            }
            return false;
        }
    }

    internal static void Apply(Stage stage)
    {
        if (stage == null)
        {
            return;
        }

        if (!ConfigData.AreAllSettingsLoaded)
        {
            throw new InvalidOperationException(
                "RL 1v1 training bootstrap requires all server settings to be loaded before applying training options.");
        }

        RlOneVsOneTrainingOptions options = RuntimeOptions;

        // Training skips normal GameMenus.Setup(), while Level.SetupLevel() still expects the
        // serialized ActionBox hierarchy to exist. Preserve it but keep it inactive.
        if (stage.Menus == null && stage.UIManager != null)
        {
            stage.Menus = stage.UIManager.GetComponentInChildren<GameMenus>(true);
        }
        if (stage.Menus != null && stage.Menus.ActionBox == null && stage.Menus.SquadActionBoxUI != null)
        {
            stage.Menus.ActionBox = stage.Menus.SquadActionBoxUI.GetComponent<SquadActionBox>();
        }
        PreserveLegacySetupUi(stage);

        stage.IsTrainingHiveMind = false;
        stage.IsTrainingNueralNetwork = true;
        stage.ActivateHiveMind = false;
        stage.DoesUserHaveController = false;
        stage.UseFullyRandomSquads = true;
        stage.UseFullyRandomEnemySquads = false;
        stage.HasRandomizedOptions = false;
        stage.IsRendering = ShouldRenderTraining(Application.isEditor, Application.isBatchMode, SystemInfo.graphicsDeviceType);

        if (ObserveRealtimeRequested)
        {
            // StageConfigOptions applies OverrideTimeScale each episode. Ensure
            // those resets do not replace the observer's normal 1x speed with
            // the accelerated gameplay/server configuration.
            stage.OverrideTimeScale = 1;
            stage.TimeScale = 1f;
            Time.timeScale = 1f;
            Debug.Log("RL visual observer running at 1x time scale.");
        }

        // Automated training skips AudioController.Setup(), so inherited scene audio flags must
        // not reach music or effect paths that expect the controller to have a bound Level.
        stage.ActivateAudio = false;
        stage.PlayMusic = false;
        stage.LevelCount = TrainingLevelCount;
        stage.DefaultCameraPosition = Vector2.zero;

        // The dedicated RL path always creates one explicit squad per side; CurrentShipsPerSide
        // controls the number of explicit FleetShips inside that squad.
        stage.GeneratedSquadCountOverride = 1;
        stage.GeneratedSquadCountMinimum = 0;

        stage.OverrideMapIndex = TrainingMapIndex;
        stage.TimeoutTime = options.EpisodeTimeoutSeconds;
        stage.InitialCommandDelay = 0;

        stage.OverrideBeeShipTypes = new List<ConfigData.ShipTypes>(options.BeeShipTypes);
        stage.OverrideHumanShipTypes = new List<ConfigData.ShipTypes>(options.HumanShipTypes);

        Debug.Log($"RL training configuration {options.Describe()}");

        // The owned scheduler already performs confinement. Headless
        // players have no camera to maintain.
        if (!stage.IsRendering && RlOneVsOneMultiArenaBootstrap.UsesOwnedArenas(stage))
            return;

        RlOneVsOneTrainingRuntimeGuard guard = stage.GetComponent<RlOneVsOneTrainingRuntimeGuard>();
        if (guard == null)
        {
            guard = stage.gameObject.AddComponent<RlOneVsOneTrainingRuntimeGuard>();
        }
        guard.Configure(stage);
    }

    private static void PreserveLegacySetupUi(Stage stage)
    {
        if (stage.UIManager == null)
        {
            return;
        }

        Transform uiManagerTransform = stage.UIManager.transform;
        if (stage.UIElements != null)
        {
            for (int i = stage.UIElements.Count - 1; i >= 0; i--)
            {
                GameObject uiElement = stage.UIElements[i];
                if (uiElement == null)
                {
                    continue;
                }

                Transform elementTransform = uiElement.transform;
                if (elementTransform == uiManagerTransform ||
                    elementTransform.IsChildOf(uiManagerTransform) ||
                    uiManagerTransform.IsChildOf(elementTransform))
                {
                    uiElement.SetActive(false);
                    stage.UIElements.RemoveAt(i);
                }
            }
        }

        stage.UIManager.SetActive(false);
    }
}

/// <summary>
/// Waits for the normal server-settings lifecycle before applying dedicated RL overrides. It runs
/// before Scene.Update. If the final settings response is pumped during Scene.Update, that frame's
/// settings-only training gate suppresses user-data/network handling; on the next frame this gate
/// applies the RL flags before Scene finalizes and spawns the entirely local training level.
/// </summary>
[DefaultExecutionOrder(-10000)]
internal sealed class RlOneVsOneTrainingStartupGate : MonoBehaviour
{
    private Stage _stage;
    private bool _completed;

    internal void Configure(Stage stage)
    {
        _stage = stage;
    }

    private void Update()
    {
        if (_completed || _stage == null || !ConfigData.AreAllSettingsLoaded)
        {
            return;
        }

        _completed = true;
        enabled = false;
        RlOneVsOneTrainingBootstrap.TryApplyAfterSettingsLoaded(_stage);
    }
}

/// <summary>
/// Dedicated presentation and optional arena guard for RL combat training. It runs after ordinary
/// gameplay FixedUpdate callbacks. When static obstacles are enabled, the lethal map border owns
/// confinement so the policy experiences the border exactly like the navigation grid represents it.
/// This component clamps movement only when static obstacles are disabled.
/// </summary>
[DefaultExecutionOrder(10000)]
internal sealed class RlOneVsOneTrainingRuntimeGuard : MonoBehaviour
{
    private Stage _stage;
    private bool _cameraInitialized;
    private float _framedExtent;
    private float _framedAspect;
    private Vector2 _framedCenter;

    internal void Configure(Stage stage)
    {
        _stage = stage;
        _cameraInitialized = false;
    }

    private void FixedUpdate()
    {
        if (!RlOneVsOneTrainingBootstrap.IsActiveFor(_stage))
        {
            return;
        }

        Level level = _stage.PrimaryLevel;
        if (level == null || level.HasOwnedSimulationClock || level.State == null ||
            !RlOneVsOneTrainingBootstrap.ShouldConstrainShipsToArena(
                RlOneVsOneTrainingBootstrap.OptionsFor(level).StaticObstaclesEnabled))
        {
            return;
        }

        List<Ship> ships = level.State.GetShips();
        for (int i = 0; i < ships.Count; i++)
        {
            ConstrainShipToArena(level, ships[i]);
        }
    }

    private void LateUpdate()
    {
        if (!RlOneVsOneTrainingBootstrap.IsActiveFor(_stage) || _stage.Camera == null || _stage.PrimaryLevel == null)
        {
            return;
        }

        // Keep the existing initialization for non-observer training.
        if (!RlOneVsOneTrainingBootstrap.ObserveRealtimeRequested)
        {
            if (!_cameraInitialized)
            {
                _stage.Camera.orthographicSize = RlOneVsOneArenaMapSizeState.GetMapSize(_stage.PrimaryLevel) / 2f;
                _stage.Camera.transform.position = new Vector3(0f, 0f, -10f);
                _cameraInitialized = true;
            }
            return;
        }

        // A new episode can resize its arena, and the Editor Game View
        // can change shape while playing. Fit both axes and the full border.
        // Preserve manual pan/zoom until the arena or viewport changes.
        Camera camera = _stage.Camera;
        float aspect = camera.aspect;
        if (aspect <= 0f || float.IsNaN(aspect) || float.IsInfinity(aspect))
        {
            return;
        }
        float extent = RlOneVsOneArenaMapSizeState.GetOuterMapHalfExtent(_stage.PrimaryLevel);
        Vector2 center = _stage.PrimaryLevel.GetPosition();
        if (_cameraInitialized && Mathf.Approximately(extent, _framedExtent) &&
            Mathf.Approximately(aspect, _framedAspect) && center == _framedCenter)
        {
            return;
        }
        camera.orthographicSize = extent * 1.02f / Mathf.Min(1f, aspect);
        camera.transform.position = new Vector3(center.x, center.y, -10f);
        _framedExtent = extent;
        _framedAspect = aspect;
        _framedCenter = center;
        _cameraInitialized = true;
    }

    private static void ConstrainShipToArena(Level level, Ship ship)
    {
        if (ship == null || ship.IsDead || ship.CanOverrideBounds || ship.Body == null)
        {
            return;
        }

        // Keep the complete rotated ship inside the map by reserving its largest half-dimension
        // on every side. This is slightly conservative for non-square ships but remains correct
        // for every heading without needing an expensive rotated-bounds calculation each step.
        float shipExtent = Mathf.Max(ship.GetHalfWidth(), ship.GetHalfHeight());
        float minX = level.MinX + shipExtent;
        float maxX = level.MaxX - shipExtent;
        float minY = level.MinY + shipExtent;
        float maxY = level.MaxY - shipExtent;
        if (minX > maxX || minY > maxY)
        {
            ship.Body.linearVelocity = Vector2.zero;
            return;
        }

        Vector2 position = ship.GetPosition();
        Vector2 clampedPosition = new Vector2(
            Mathf.Clamp(position.x, minX, maxX),
            Mathf.Clamp(position.y, minY, maxY));

        if (position != clampedPosition)
        {
            Vector3 localPosition = ship.transform.localPosition;
            localPosition.x = clampedPosition.x;
            localPosition.y = clampedPosition.y;
            ship.transform.localPosition = localPosition;
            ship.Body.position = ship.transform.position;
            position = clampedPosition;
        }

        Vector2 velocity = ship.Body.linearVelocity;
        Vector2 constrained = RlOneVsOneMultiArenaBootstrap.ClampProjectedVelocityToArena(
            position, velocity, minX, maxX, minY, maxY, Time.fixedDeltaTime);
        if (constrained.x != velocity.x || constrained.y != velocity.y)
        {
            ship.Body.linearVelocity = constrained;
        }
    }
}
