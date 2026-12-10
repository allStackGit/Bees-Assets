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

    static RlOneVsOneArenaMapSizeState()
    {
        RlOneVsOneEpisodeCoordinator.EpisodeEnded += HandleEpisodeEnded;
    }

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.BeforeSceneLoad)]
    private static void ResetForSceneLoad()
    {
        EpisodeMapSizes.Clear();
        MapSizeRandoms.Clear();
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
            if (RlPlayerDerivedTacticalGeometry.TryGetCurrent(
                level, out RlPlayerDerivedTacticalGeometry geometry))
            {
                mapSize = geometry.MapSize;
            }
            else
            {
                var options = RlOneVsOneTrainingBootstrap.OptionsFor(level);
                mapSize = options.HasMapSizeRange
                    ? SampleMapSizeForLevel(level, options.MapSizeMinimum, options.MapSizeMaximum)
                    : options.MapSize;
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

    internal static float GetOuterMapHalfExtent(Level level)
    {
        // The outer edge includes the lethal border, not just the arena.
        return GetMapSize(level) / 2f + BorderThickness;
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

    private const float FormationGap = 0.1f;

    private sealed class FleetRows
    {
        internal Vector2[] Positions;
        internal float MinY;
        internal float MaxY;
    }

    // Actual hull diameters determine spacing within a row; the largest
    // hull in each row determines its clearance from adjacent rows.
    private static FleetRows BuildFleetRows(float[] radii, int columns)
    {
        var positions = new Vector2[radii.Length];
        float y = 0f, previousRadius = 0f;
        Vector2 centroid = Vector2.zero;
        for (int start = 0; start < radii.Length; start += columns)
        {
            int end = Math.Min(start + columns, radii.Length);
            float rowRadius = 0f, width = 0f;
            for (int i = start; i < end; i++)
            {
                rowRadius = Mathf.Max(rowRadius, radii[i]);
                width += 2f * radii[i];
            }
            width += (end - start - 1) * FormationGap;
            if (start > 0)
                y += previousRadius + rowRadius + FormationGap;
            previousRadius = rowRadius;
            float x = -width * 0.5f;
            for (int i = start; i < end; i++)
            {
                positions[i] = new Vector2(x + radii[i], y);
                centroid += positions[i];
                x += 2f * radii[i] + FormationGap;
            }
        }
        // Preserve the exact arithmetic mean of ship centers.
        centroid /= radii.Length;
        var layout = new FleetRows { Positions = positions, MinY = float.PositiveInfinity, MaxY = float.NegativeInfinity };
        for (int i = 0; i < radii.Length; i++)
        {
            positions[i] -= centroid;
            layout.MinY = Mathf.Min(layout.MinY, positions[i].y - radii[i]);
            layout.MaxY = Mathf.Max(layout.MaxY, positions[i].y + radii[i]);
        }
        return layout;
    }

    private static List<FleetRows> BuildFleetShapes(float[] radii)
    {
        var shapes = new List<FleetRows>(radii.Length);
        int preferred = Math.Min(radii.Length, Math.Max(4, Mathf.CeilToInt(Mathf.Sqrt(radii.Length))));
        shapes.Add(BuildFleetRows(radii, preferred));
        for (int columns = 1; columns <= radii.Length; columns++)
            if (columns != preferred)
                shapes.Add(BuildFleetRows(radii, columns));
        return shapes;
    }

    internal static Vector2 RotateFleetOffset(Vector2 offset, float angle)
    {
        float c = Mathf.Cos(angle), s = Mathf.Sin(angle);
        return new Vector2(c * offset.x - s * offset.y, s * offset.x + c * offset.y);
    }

    internal static bool TryGetFleetTranslationBounds(
        Vector2[] offsets, float[] firstRadii, float[] secondRadii,
        float minX, float maxX, float minY, float maxY,
        out Vector2 lower, out Vector2 upper)
    {
        lower = new Vector2(float.NegativeInfinity, float.NegativeInfinity);
        upper = new Vector2(float.PositiveInfinity, float.PositiveInfinity);
        for (int i = 0; i < offsets.Length; i++)
        {
            float r = (i < firstRadii.Length ? firstRadii[i] : secondRadii[i - firstRadii.Length]) + 0.01f;
            Vector2 p = offsets[i];
            lower.x = Mathf.Max(lower.x, minX + r - p.x);
            upper.x = Mathf.Min(upper.x, maxX - r - p.x);
            lower.y = Mathf.Max(lower.y, minY + r - p.y);
            upper.y = Mathf.Min(upper.y, maxY - r - p.y);
        }
        return lower.x < upper.x && lower.y < upper.y;
    }

    // Inputs and outputs retain descending radius order. Use the same
    // constructive geometry for stage validation and actual fleet placement.
    // Positive distance is exact; zero allows compact separated fleets.
    internal static bool TryBuildFleetLayout(float[] firstRadii, float[] secondRadii,
        float width, float height, float distance, out Vector2[] offsets)
    {
        offsets = null;
        if (firstRadii.Length == 0 || secondRadii.Length == 0)
            return false;
        double area = 0d;
        foreach (float r in firstRadii)
            area += Math.PI * r * r;
        foreach (float r in secondRadii)
            area += Math.PI * r * r;
        if (area >= (double)width * height)
            return false;

        var firstShapes = BuildFleetShapes(firstRadii);
        var secondShapes = BuildFleetShapes(secondRadii);
        var local = new Vector2[firstRadii.Length + secondRadii.Length];
        var rotated = new Vector2[local.Length];
        foreach (var first in firstShapes)
        foreach (var second in secondShapes)
        {
            for (int flips = 0; flips < 4; flips++)
            {
                float firstSign = (flips & 1) == 0 ? 1f : -1f;
                float secondSign = (flips & 2) == 0 ? -1f : 1f;
                float firstFront = firstSign > 0 ? first.MaxY : -first.MinY;
                float secondFront = secondSign > 0 ? -second.MinY : second.MaxY;
                float separation = distance > 0f ? distance : firstFront + secondFront + FormationGap;
                for (int i = 0; i < firstRadii.Length; i++)
                    local[i] = new Vector2(first.Positions[i].x, firstSign * first.Positions[i].y - separation * 0.5f);
                for (int i = 0; i < secondRadii.Length; i++)
                    local[firstRadii.Length + i] = new Vector2(second.Positions[i].x, secondSign * second.Positions[i].y + separation * 0.5f);

                bool clear = true;
                if (separation <= firstFront + secondFront + 0.01f)
                {
                    for (int i = 0; i < firstRadii.Length && clear; i++)
                    for (int j = 0; j < secondRadii.Length; j++)
                    {
                        float gap = firstRadii[i] + secondRadii[j] + 0.01f;
                        if ((local[i] - local[firstRadii.Length + j]).sqrMagnitude <= gap * gap)
                        {
                            clear = false;
                            break;
                        }
                    }
                }
                if (!clear)
                    continue;

                // Prefer cardinal and diagonal layouts, then intermediate
                // orientations. Negative angles cover asymmetric formations.
                for (int a = 0; a < 32; a++)
                {
                    int index = a == 0 ? 0 : a == 1 ? 8 : a <= 8 ? a - 1 : a;
                    float angle = index * Mathf.PI / 32f;
                    for (int i = 0; i < local.Length; i++)
                        rotated[i] = RotateFleetOffset(local[i], angle);
                    if (TryGetFleetTranslationBounds(rotated, firstRadii, secondRadii,
                        0f, width, 0f, height, out _, out _))
                    {
                        offsets = rotated;
                        return true;
                    }
                }
            }
        }
        return false;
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
    }
}
