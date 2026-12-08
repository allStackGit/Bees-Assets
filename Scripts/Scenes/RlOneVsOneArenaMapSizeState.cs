using Assets.Scripts;
using Assets.Scripts.Entities;
using Assets.Scripts.Levels;
using Assets.Scripts.UI_Components;
using System;
using System.Collections.Generic;
using UnityEngine;

/// <summary>
/// Owns randomized training-map size per Level. Multi-arena Levels reset independently, so a map
/// size sampled for one episode must never replace the size observed by another still-running arena.
/// Each Level owns its private RNG stream so asynchronous episode completion cannot perturb peer
/// arenas. Curated player-derived episodes may override the sampled size and spawn separation.
/// </summary>
internal static class RlOneVsOneArenaMapSizeState
{
    private const float AuthoredMapSize = 512f;
    private const float BorderThickness = 24f;
    private const float BorderHalfThickness = BorderThickness / 2f;
    private const float BorderOverhang = BorderThickness * 2f;
    private const int MapSizeStep = 4;
    internal const float SpawnSafetyMargin = 1f;

    private static readonly Dictionary<Level, float> EpisodeMapSizes = new Dictionary<Level, float>();
    private static readonly Dictionary<Level, System.Random> MapSizeRandoms =
        new Dictionary<Level, System.Random>();
    private static RlOneVsOneTrainingOptions _options;

    static RlOneVsOneArenaMapSizeState()
    {
        RlOneVsOneEpisodeCoordinator.EpisodeEnded += HandleEpisodeEnded;
    }

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.BeforeSceneLoad)]
    private static void ResetForSceneLoad()
    {
        EpisodeMapSizes.Clear();
        MapSizeRandoms.Clear();
        _options = null;
    }

    private static RlOneVsOneTrainingOptions Options
    {
        get
        {
            if (_options == null)
            {
                _options = RlOneVsOneTrainingOptions.Parse(Environment.GetCommandLineArgs());
            }
            return _options;
        }
    }

    internal static void ConfigureTrainingMap(Level level, Map map)
    {
        if (level == null || map == null || map.SpriteRenderer == null)
        {
            return;
        }

        // Player-derived tactical geometry is part of the prepared matchup. Prepare it before map
        // dimensions are chosen; the later ship-setup PrepareEpisode call is intentionally idempotent.
        RlOneVsOnePerArenaMatchups.PrepareEpisode(level);

        if (!EpisodeMapSizes.TryGetValue(level, out float mapSize))
        {
            float minimumSafeMapSize = GetMinimumSafeMapSizeForPreparedMatchup(level);
            if (RlPlayerDerivedTacticalGeometry.TryGetCurrent(
                level,
                out RlPlayerDerivedTacticalGeometry geometry))
            {
                mapSize = Mathf.Max(geometry.MapSize, minimumSafeMapSize);
            }
            else
            {
                RlOneVsOneTrainingOptions options = RlOneVsOneTrainingBootstrap.HasCurriculum
                    ? RlOneVsOneTrainingBootstrap.OptionsFor(level) : Options;
                // A sampled pair may need more room than either ship alone. Rejecting
                // that episode prevents Unity reset from completing and leaves the
                // remote rollout actor stuck waiting for its first environment step.
                // Preserve every matchup and requested map size when it fits; only
                // enlarge the specific arena that needs more room. One map-size step
                // of slack keeps random rotation-safe placement away from the exact
                // two-hull geometric fit boundary.
                float safeMapSize = Mathf.Ceil(
                    (minimumSafeMapSize + MapSizeStep) / MapSizeStep) * MapSizeStep;
                float requestedMapSize = options.HasMapSizeRange
                    ? SampleMapSizeForLevel(
                        level,
                        options.MapSizeMinimum,
                        options.MapSizeMaximum,
                        minimumSafeMapSize + MapSizeStep)
                    : options.MapSize;
                mapSize = Mathf.Max(requestedMapSize, safeMapSize);
            }
            EpisodeMapSizes[level] = mapSize;
        }

        ApplyMapSize(map, mapSize);
    }

    internal static float GetMapSize(Level level)
    {
        if (level != null && EpisodeMapSizes.TryGetValue(level, out float mapSize))
        {
            return mapSize;
        }

        if (level != null && level.Map != null && level.Map.SpriteRenderer != null)
        {
            return Mathf.Max(level.Map.SpriteRenderer.size.x, level.Map.SpriteRenderer.size.y);
        }

        return RlOneVsOneTrainingBootstrap.OptionsFor(level).MapSize;
    }

    internal static float GetSpawnRadius(Level level)
    {
        float mapSize = GetMapSize(level);
        if (RlPlayerDerivedTacticalGeometry.TryGetCurrent(
            level,
            out RlPlayerDerivedTacticalGeometry geometry))
        {
            // Existing spawn code places the two side centers at +/- this radius, so half the
            // requested center-to-center separation ratio is the required radius from map center.
            return mapSize * geometry.SpawnSeparationRatio * 0.5f;
        }
        return mapSize / 4f;
    }

    internal static float GetRotationSafeShipRadius(ConfigData.ShipTypes shipType)
    {
        Vector2 shipSize = (Vector2)ConfigData.ShipSizes[shipType] / ConfigData.PixelsPerUnit;
        return 0.5f * Mathf.Sqrt(shipSize.x * shipSize.x + shipSize.y * shipSize.y) +
               SpawnSafetyMargin;
    }

    internal static float GetMinimumSafeMapSizeForShip(ConfigData.ShipTypes shipType)
    {
        // RL training bounds extend to the physical arena edge. Hull radius already
        // includes a clearance margin from the lethal border.
        return 2f * GetRotationSafeShipRadius(shipType) + 0.01f;
    }

    private static float GetMinimumSafeMapSizeForPreparedMatchup(Level level)
    {
        float required = 0f;
        int shipCount = RlOneVsOneTrainingBootstrap.OptionsFor(level).ShipsPerSide;
        int[] sides =
        {
            ConfigData.Configuration.BeeSide,
            ConfigData.Configuration.HumanSide,
        };
        for (int sideIndex = 0; sideIndex < sides.Length; sideIndex++)
        {
            for (int shipIndex = 0; shipIndex < shipCount; shipIndex++)
            {
                required = Mathf.Max(
                    required,
                    GetMinimumSafeMapSizeForShip(
                        RlOneVsOneTrainingBootstrap.GetInitialRosterShipType(level, sides[sideIndex], shipIndex)));
            }
        }

        if (shipCount == 1)
        {
            // The two rotation-safe hull circles can occupy opposite corners of a
            // square only when the diagonal separation is at least their summed
            // radii. Individual-ship fit checks alone would accept impossible
            // pairs and fail at every episode reset.
            float beeRadius = GetRotationSafeShipRadius(
                RlOneVsOneTrainingBootstrap.GetInitialRosterShipType(
                    level, ConfigData.Configuration.BeeSide, 0));
            float humanRadius = GetRotationSafeShipRadius(
                RlOneVsOneTrainingBootstrap.GetInitialRosterShipType(
                    level, ConfigData.Configuration.HumanSide, 0));
            float pairMinimum = (beeRadius + humanRadius) *
                                (1f + 1f / Mathf.Sqrt(2f)) + 0.01f;
            required = Mathf.Max(required, pairMinimum);
        }

        return required;
    }

    // Fixed-distance fleets use a hull-clearance grid perpendicular to the
    // engagement axis. Small teams form a single rank; larger teams use
    // additional centered ranks. The offsets' arithmetic mean is exactly zero.
    internal static int FixedFleetColumns(int shipCount)
    {
        return Math.Min(shipCount, Math.Max(4, Mathf.CeilToInt(Mathf.Sqrt(shipCount))));
    }

    internal static float FixedFleetSpacing(float radius) => 2f * radius + 0.1f;

    internal static Vector2 GetFixedFleetFormationOffset(
        int shipCount, int shipIndex, int columns, float radius)
    {
        columns = Math.Min(columns, shipCount);
        int rows = 1 + (shipCount - 1) / columns;
        int row = shipIndex / columns;
        int column = shipIndex % columns;
        int lastRowCount = shipCount - (rows - 1) * columns;
        int itemsInRow = row == rows - 1 ? lastRowCount : columns;
        // Weight each row by its actual occupancy so an incomplete last
        // rank does not shift the fleet's centre away from the requested one.
        double meanRow = ((double)columns * (rows - 1) * (rows - 2) / 2d +
                          (double)lastRowCount * (rows - 1)) / shipCount;
        float spacing = FixedFleetSpacing(radius);
        return new Vector2(
            (column - (itemsInRow - 1) * 0.5f) * spacing,
            (float)(row - meanRow) * spacing);
    }

    internal static Vector2 GetFixedFleetFormationEnvelope(int shipCount, float radius)
    {
        int columns = FixedFleetColumns(shipCount);
        int rows = 1 + (shipCount - 1) / columns;
        float spacing = FixedFleetSpacing(radius);
        // Conservative longitudinal bound also covers smaller actual
        // starting rosters when a Carrier reserves slots for children.
        return new Vector2((columns - 1) * 0.5f * spacing + radius,
            (rows - 1) * spacing + radius);
    }

    internal static Vector2 GetShipFormationOffset(Level level, int shipIndex)
    {
        int shipCount = RlOneVsOneTrainingBootstrap.OptionsFor(level).ShipsPerSide;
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
        float spacing = Mathf.Clamp(GetMapSize(level) / (Mathf.Max(columns, rows) + 4f), 1.5f, 6f);
        float x = (column - (itemsInRow - 1) * 0.5f) * spacing;
        float y = (row - (rows - 1) * 0.5f) * spacing;
        return new Vector2(x, y);
    }

    internal static float SampleMapSizeForLevel(
        Level level,
        float minimum,
        float maximum,
        float requiredMinimum = 0f)
    {
        return SampleSteppedMapSize(
            GetMapSizeRandom(level),
            minimum,
            maximum,
            requiredMinimum);
    }

    // Retain the focused sampler contract used by existing EditMode coverage. Runtime map sampling
    // uses SampleMapSizeForLevel so every arena keeps an independent random stream.
    internal static float SampleMapSize(float minimum, float maximum)
    {
        System.Random random = new System.Random(0x524C4D50); // "RLMP" test-only stable stream.
        return SampleSteppedMapSize(random, minimum, maximum, 0f);
    }

    private static float SampleSteppedMapSize(
        System.Random random,
        float minimum,
        float maximum,
        float requiredMinimum)
    {
        if (maximum <= minimum)
        {
            return minimum;
        }

        int maximumStep = Mathf.FloorToInt((maximum - minimum) / MapSizeStep);
        int minimumStep = Mathf.Clamp(
            Mathf.CeilToInt((Mathf.Max(minimum, requiredMinimum) - minimum) / MapSizeStep),
            0,
            maximumStep);
        int selectedStep = random.Next(minimumStep, maximumStep + 1);
        return minimum + selectedStep * MapSizeStep;
    }

    private static System.Random GetMapSizeRandom(Level level)
    {
        if (level == null)
        {
            throw new ArgumentNullException(nameof(level));
        }

        if (!MapSizeRandoms.TryGetValue(level, out System.Random random))
        {
            int seed = RlOneVsOneScenarioSeed.Create(level, RlOneVsOneScenarioSeed.MapSizeStreamSalt);
            random = new System.Random(seed);
            MapSizeRandoms.Add(level, random);
        }
        return random;
    }

    private static void ApplyMapSize(Map map, float mapSize)
    {
        float spawnRadius = mapSize / 4f;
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

    private static void HandleEpisodeEnded(Level level, RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        if (level != null)
        {
            // Keep the Level's RNG stream alive across episode resets so its sequence is independent
            // from when other arenas finish. Only the sampled value belongs to the completed episode.
            EpisodeMapSizes.Remove(level);
        }
    }

    internal static int GetTrackedLevelCountForTests()
    {
        return EpisodeMapSizes.Count;
    }

    internal static void SetMapSizeForTests(Level level, float mapSize)
    {
        if (level == null)
        {
            throw new ArgumentNullException(nameof(level));
        }
        EpisodeMapSizes[level] = mapSize;
    }

    internal static void SetRandomSeedForTests(Level level, int seed)
    {
        if (level == null)
        {
            throw new ArgumentNullException(nameof(level));
        }
        MapSizeRandoms[level] = new System.Random(seed);
    }

    internal static void ResetForTests()
    {
        EpisodeMapSizes.Clear();
        MapSizeRandoms.Clear();
        _options = null;
    }
}
