using Assets.Scripts;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Levels;
using System;
using System.Collections.Generic;
using System.IO;
using Unity.Profiling;
using UnityEngine;
using UnityEngine.SceneManagement;

/// <summary>
/// Opt-in process-local arena parallelism for the dedicated RL training scene. The existing training
/// bootstrap remains the source of truth for every gameplay/training setting; this component only
/// raises Stage.LevelCount and gives the additional Levels non-overlapping world-space origins.
/// </summary>
[DefaultExecutionOrder(-9999)]
internal sealed class RlOneVsOneMultiArenaBootstrap : MonoBehaviour
{
    internal const string ArenasPerEnvironmentFlag = "--bees-rl-arenas-per-env";
    internal const int DefaultArenasPerEnvironment = 1;
    internal const int MaximumArenasPerEnvironment = 16;

    private Stage _stage;
    private bool _applied;

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void Install()
    {
        if (!RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime)
        {
            return;
        }

        Stage stage = FindFirstObjectByType<Stage>();
        if (stage == null)
        {
            Debug.LogError("RL multi-arena bootstrap could not find the training Stage.");
            return;
        }

        RlOneVsOneMultiArenaBootstrap bootstrap = stage.GetComponent<RlOneVsOneMultiArenaBootstrap>();
        if (bootstrap == null)
        {
            bootstrap = stage.gameObject.AddComponent<RlOneVsOneMultiArenaBootstrap>();
        }
        bootstrap._stage = stage;
    }

    internal static int ReadRequestedArenaCount(string[] args)
    {
        if (args == null)
        {
            return DefaultArenasPerEnvironment;
        }

        for (int i = 0; i < args.Length; i++)
        {
            string argument = args[i];
            if (string.IsNullOrWhiteSpace(argument))
            {
                continue;
            }

            string value = null;
            if (argument.Equals(ArenasPerEnvironmentFlag, StringComparison.OrdinalIgnoreCase))
            {
                if (i + 1 >= args.Length || string.IsNullOrWhiteSpace(args[i + 1]) || args[i + 1].StartsWith("--"))
                {
                    throw new ArgumentException($"{ArenasPerEnvironmentFlag} requires a value.");
                }
                value = args[++i];
            }
            else
            {
                string prefix = ArenasPerEnvironmentFlag + "=";
                if (argument.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
                {
                    value = argument.Substring(prefix.Length);
                }
            }

            if (value == null)
            {
                continue;
            }

            if (!int.TryParse(value, out int count) || count < 1 || count > MaximumArenasPerEnvironment)
            {
                throw new ArgumentException(
                    $"{ArenasPerEnvironmentFlag} must be a whole number between 1 and {MaximumArenasPerEnvironment}.");
            }
            return count;
        }

        return DefaultArenasPerEnvironment;
    }

    private void Update()
    {
        RlTrainingStageProfile.Tick();
        if (_applied || _stage == null || !ConfigData.AreAllSettingsLoaded)
        {
            return;
        }

        // RlOneVsOneTrainingStartupGate executes at -10000 and applies all normal RL settings first.
        // This component runs immediately afterwards, still before the ordinary Scene.Update path can
        // finalize the Stage and spawn Levels.
        if (!RlOneVsOneTrainingBootstrap.IsActiveFor(_stage))
        {
            return;
        }

        // Do not disable this component after setup. FixedUpdate below owns confinement for every
        // non-primary arena for the lifetime of the training process.
        _applied = true;

        try
        {
            int arenaCount = ReadRequestedArenaCount(Environment.GetCommandLineArgs());
            _stage.LevelCount = arenaCount;
            if (arenaCount > 1)
            {
                RlOneVsOneTrainingOptions options = RlOneVsOneTrainingOptions.Parse(Environment.GetCommandLineArgs());
                _stage.LevelLayouts[arenaCount] = BuildLayout(arenaCount, options.MapSizeMaximum);
            }
            Debug.Log($"RL training arenas_per_environment={arenaCount}");
        }
        catch (ArgumentException exception)
        {
            _stage.IsTrainingNueralNetwork = false;
            Debug.LogError($"Invalid RL multi-arena configuration: {exception.Message}");
            if (!Application.isEditor)
            {
                Application.Quit(2);
            }
        }
    }

    internal static Vector2[] BuildLayout(int arenaCount, float maximumMapSize)
    {
        if (arenaCount < 1 || arenaCount > MaximumArenasPerEnvironment)
        {
            throw new ArgumentOutOfRangeException(nameof(arenaCount));
        }

        Vector2[] positions = new Vector2[arenaCount];
        if (arenaCount == 1)
        {
            positions[0] = Vector2.zero;
            return positions;
        }

        int columns = Mathf.CeilToInt(Mathf.Sqrt(arenaCount));
        int rows = Mathf.CeilToInt((float)arenaCount / columns);
        float spacing = Mathf.Max(256f, maximumMapSize + 128f);
        float centerX = (columns - 1) * 0.5f;
        float centerY = (rows - 1) * 0.5f;

        for (int index = 0; index < arenaCount; index++)
        {
            int row = index / columns;
            int column = index % columns;
            positions[index] = new Vector2(
                (column - centerX) * spacing,
                (row - centerY) * spacing);
        }
        return positions;
    }

    private void FixedUpdate()
    {
        if (!_applied || _stage == null || !RlOneVsOneTrainingBootstrap.IsActiveFor(_stage) ||
            !RlOneVsOneTrainingBootstrap.ShouldConstrainShipsToArena(
                RlOneVsOneTrainingBootstrap.CurrentStaticObstaclesEnabled))
        {
            return;
        }

        // The legacy runtime guard handles PrimaryLevel. Handle confinement only for the additional
        // Levels here when the non-lethal boundary guard is active. Training
        // durability is now applied by each Ship.Setup, in every arena.
        IReadOnlyList<Level> levels = _stage.Levels;
        for (int levelIndex = 1; levelIndex < levels.Count; levelIndex++)
        {
            Level level = levels[levelIndex];
            if (level == null || level.State == null)
            {
                continue;
            }

            List<Ship> ships = level.State.GetShips();
            for (int shipIndex = 0; shipIndex < ships.Count; shipIndex++)
            {
                ConstrainShipToArena(level, ships[shipIndex]);
            }
        }
    }

    internal static Vector2 GetWorldPositionForLocalShipPosition(Transform shipTransform, Vector3 localPosition)
    {
        Transform parent = shipTransform.parent;
        Vector3 worldPosition = parent == null
            ? localPosition
            : parent.TransformPoint(localPosition);
        return worldPosition;
    }

    internal static Vector2 ClampProjectedVelocityToArena(
        Vector2 position,
        Vector2 velocity,
        float minX,
        float maxX,
        float minY,
        float maxY,
        float fixedDeltaTime)
    {
        float deltaTime = Mathf.Max(fixedDeltaTime, 0.0001f);
        Vector2 projectedPosition = position + velocity * deltaTime;

        if (projectedPosition.x < minX && velocity.x < 0f)
        {
            velocity.x = (minX - position.x) / deltaTime;
        }
        else if (projectedPosition.x > maxX && velocity.x > 0f)
        {
            velocity.x = (maxX - position.x) / deltaTime;
        }

        if (projectedPosition.y < minY && velocity.y < 0f)
        {
            velocity.y = (minY - position.y) / deltaTime;
        }
        else if (projectedPosition.y > maxY && velocity.y > 0f)
        {
            velocity.y = (maxY - position.y) / deltaTime;
        }

        return velocity;
    }

    private static void ConstrainShipToArena(Level level, Ship ship)
    {
        if (ship == null || ship.IsDead || ship.CanOverrideBounds || ship.Body == null)
        {
            return;
        }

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
            Vector2 worldPosition = GetWorldPositionForLocalShipPosition(ship.transform, localPosition);
            ship.transform.localPosition = localPosition;
            ship.Body.position = worldPosition;
            position = clampedPosition;
        }

        ship.Body.linearVelocity = ClampProjectedVelocityToArena(
            position,
            ship.Body.linearVelocity,
            minX,
            maxX,
            minY,
            maxY,
            Time.fixedDeltaTime);
    }
}


/// <summary>Bounded process-local stage accounting for native headless training.</summary>
internal static class RlTrainingStageProfile
{
    internal enum Stage { Observations, ActionMask, Actions, AgentFixedUpdate, LevelUpdate, EpisodeUpdate }
    private static readonly long[] Ticks = new long[6];
    private static readonly long[] Calls = new long[6];
    private static readonly string[] Names =
        { "observations", "action_mask", "actions", "agent_fixed_update", "level_update", "episode_update" };
    private static readonly string Root = Environment.GetEnvironmentVariable("BEES_RL_PROFILE_DIR");
    private static double _nextWrite;
    private static ProfilerRecorder _physics;
    private static bool _initialized;
    private static long _physicsNanoseconds;
    private static long _physicsSamples;
    private static bool _warned;

    internal readonly struct Scope : IDisposable
    {
        private readonly int _stage;
        private readonly long _started;
        internal Scope(Stage stage)
        {
            _stage = (int)stage;
            _started = string.IsNullOrEmpty(Root) ? 0 : System.Diagnostics.Stopwatch.GetTimestamp();
        }
        public void Dispose()
        {
            if (_started == 0) return;
            Ticks[_stage] += System.Diagnostics.Stopwatch.GetTimestamp() - _started;
            Calls[_stage]++;
        }
    }

    internal static Scope Measure(Stage stage) => new Scope(stage);

    internal static void Tick()
    {
        if (string.IsNullOrEmpty(Root)) return;
        if (!_initialized)
        {
            _initialized = true;
            // Availability is build/backend dependent; do not report a
            // fabricated zero when Unity does not expose this marker.
            try
            {
                _physics = ProfilerRecorder.StartNew(ProfilerCategory.Any, "Physics2D.Simulate", 1,
                    ProfilerRecorderOptions.SumAllSamplesInFrame |
                    ProfilerRecorderOptions.WrapAroundWhenCapacityReached);
            }
            catch (Exception) { }
            Application.quitting += Dispose;
        }
        if (_physics.Valid && _physics.Count > 0)
        {
            _physicsNanoseconds += Math.Max(0L, _physics.LastValue);
            _physicsSamples++;
        }
        double now = Time.realtimeSinceStartupAsDouble;
        if (now < _nextWrite) return;
        _nextWrite = now + 15;
        try
        {
            int pid = System.Diagnostics.Process.GetCurrentProcess().Id;
            var values = new Dictionary<string, object>();
            for (int i = 0; i < Names.Length; i++)
            {
                values[Names[i] + "_seconds"] = Ticks[i] / (double)System.Diagnostics.Stopwatch.Frequency;
                values[Names[i] + "_calls"] = Calls[i];
            }
            if (_physics.Valid && _physicsSamples > 0)
            {
                values["physics_marker_seconds"] = _physicsNanoseconds / 1e9;
                values["physics_marker_samples"] = _physicsSamples;
            }
            var record = new Dictionary<string, object>
            {
                ["pid"] = pid,
                ["unix_seconds"] = DateTimeOffset.UtcNow.ToUnixTimeMilliseconds() / 1000d,
                ["values"] = values,
            };
            Directory.CreateDirectory(Root);
            string path = Path.Combine(Root, $"unity-{pid}.json");
            string temp = path + ".tmp";
            File.WriteAllText(temp, Newtonsoft.Json.JsonConvert.SerializeObject(record));
            // Same-directory rename keeps readers from seeing partial JSON.
            if (File.Exists(path)) File.Replace(temp, path, null);
            else File.Move(temp, path);
        }
        catch (Exception exception)
        {
            if (!_warned)
            {
                _warned = true;
                Debug.LogWarning("RL stage profiling unavailable: " + exception.Message);
            }
        }
    }

    private static void Dispose()
    {
        if (_physics.Valid) _physics.Dispose();
    }
}
