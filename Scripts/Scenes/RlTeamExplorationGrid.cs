using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels;
using System.Collections.Generic;
using UnityEngine;

/// <summary>
/// Per-episode, per-side memory of which global map regions have recently been covered by allied
/// sight. The policy receives one 16x16 global grid; all allied ships contribute to the same grid.
/// </summary>
internal sealed class RlTeamExplorationGrid
{
    internal const int Size = 16;
    internal const int CellCount = Size * Size;

    private readonly float[] _lastSeenProgress = new float[CellCount];
    private readonly float[] _policyFreshness = new float[CellCount];
    private int[] _cachedPolicyIndices;
    private float _cachedProgress;
    private bool _cachedFreshnessFinite;

    internal RlTeamExplorationGrid()
    {
        Reset();
    }

    internal void Reset()
    {
        _cachedPolicyIndices = null;
        for (int i = 0; i < _lastSeenProgress.Length; i++)
        {
            _lastSeenProgress[i] = -1f;
        }
    }

    internal void Update(Level level, List<Ship> ships, float episodeProgress)
    {
        if (level == null || ships == null || level.MaxX <= level.MinX || level.MaxY <= level.MinY)
        {
            return;
        }

        float width = level.MaxX - level.MinX;
        float height = level.MaxY - level.MinY;
        float cellWidth = width / Size;
        float cellHeight = height / Size;

        bool changed = false;
        for (int shipIndex = 0; shipIndex < ships.Count; shipIndex++)
        {
            Ship ship = ships[shipIndex];
            if (ship == null || ship.IsDead)
            {
                continue;
            }

            int visionRange = HiveMindVision.GetEffectiveRange(ship);
            if (visionRange <= 0)
            {
                continue;
            }

            Vector2 position = ship.GetPosition();
            float sightSquared = visionRange * visionRange;
            int minX = Mathf.Clamp(Mathf.FloorToInt((position.x - visionRange - level.MinX) / cellWidth), 0, Size - 1);
            int maxX = Mathf.Clamp(Mathf.FloorToInt((position.x + visionRange - level.MinX) / cellWidth), 0, Size - 1);
            int minY = Mathf.Clamp(Mathf.FloorToInt((position.y - visionRange - level.MinY) / cellHeight), 0, Size - 1);
            int maxY = Mathf.Clamp(Mathf.FloorToInt((position.y + visionRange - level.MinY) / cellHeight), 0, Size - 1);

            for (int y = minY; y <= maxY; y++)
            {
                float centerY = level.MinY + (y + 0.5f) * cellHeight;
                for (int x = minX; x <= maxX; x++)
                {
                    int index = y * Size + x;
                    if (_lastSeenProgress[index] == episodeProgress)
                    {
                        continue;
                    }
                    float centerX = level.MinX + (x + 0.5f) * cellWidth;
                    float dx = centerX - position.x;
                    float dy = centerY - position.y;
                    if (dx * dx + dy * dy <= sightSquared)
                    {
                        _lastSeenProgress[index] = episodeProgress;
                        changed = true;
                    }
                }
            }
        }
        if (changed)
        {
            _cachedPolicyIndices = null;
        }
    }

    // All agents observing this side at the same progress and coordinate frame
    // receive the same grid. Keep the existing scalar calculation as the source
    // of truth and invalidate on every actual change to the underlying cells.
    internal float[] GetPolicyFreshness(int[] policyToWorld, float episodeProgress, out bool finite)
    {
        if (!ReferenceEquals(_cachedPolicyIndices, policyToWorld) || _cachedProgress != episodeProgress)
        {
            _cachedFreshnessFinite = true;
            for (int i = 0; i < CellCount; i++)
            {
                float value = GetFreshness(policyToWorld[i], episodeProgress);
                _policyFreshness[i] = value;
                _cachedFreshnessFinite &= !float.IsNaN(value) && !float.IsInfinity(value);
            }
            _cachedPolicyIndices = policyToWorld;
            _cachedProgress = episodeProgress;
        }
        finite = _cachedFreshnessFinite;
        return _policyFreshness;
    }

    internal float GetFreshness(int worldIndex, float episodeProgress)
    {
        if (worldIndex < 0 || worldIndex >= _lastSeenProgress.Length)
        {
            return 0f;
        }

        float lastSeen = _lastSeenProgress[worldIndex];
        if (lastSeen < 0f)
        {
            return 0f;
        }

        return Mathf.Clamp01(1f - Mathf.Max(0f, episodeProgress - lastSeen));
    }
}
