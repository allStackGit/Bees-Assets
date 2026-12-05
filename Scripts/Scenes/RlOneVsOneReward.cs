using System;
using UnityEngine;

/// <summary>
/// Reward definition for the dedicated RL combat proof.
/// Terminal victory is deliberately much larger than all positive non-terminal shaping.
/// </summary>
internal static class RlOneVsOneReward
{
    internal const float WinReward = 1f;
    internal const float LossReward = -1f;
    internal const float TimeoutReward = -1.1f;
    internal const float TsvRewardScale = 0.1f;
    internal const float MaximumEpisodeTimePenalty = 0.01f;

    // Tactical shaping is bounded independently for each sign, with one shared episode-wide
    // budget per sign. Damage, hazards, discovery, and near/missed shots all participate.
    // Terminal and economic rewards remain separate from this shaping budget.
    internal const float MaximumPositiveShapingReward = 0.2f;
    internal const float MaximumNegativeShapingReward = MaximumPositiveShapingReward;
    // Ordinary misses incur negative shaping; near misses earn positive shaping instead.
    // Both remain bounded by the existing independent episode-wide shaping budgets.
    internal const float RawMissPenalty = 0.02f;
    internal const float RawNearMissReward = 0.03f;
    internal const float NearMissDistance = 2f;

    // Discovery is intentionally a small fraction of combat outcome shaping. Static categories are
    // normalized against the value present when the episode begins. Collision asteroids can spawn
    // indefinitely, so they use a convergent sequence instead of an episode-start denominator.
    internal const float EnemyShipDiscoveryBudget = 0.006f;
    internal const float MiningAsteroidDiscoveryBudget = 0.0015f;
    internal const float StaticObstacleDiscoveryBudget = 0.0015f;
    internal const float MapObjectDiscoveryBudget = 0.001f;
    internal const float CollisionAsteroidDiscoveryBudget = 0.0025f;

    /// <summary>
    /// Converts an ordinary positive TSV-valued tactical outcome into bounded immediate shaping.
    /// Mined campaign value is deliberately excluded and uses CalculateEconomicValueReward instead.
    /// </summary>
    internal static float CalculateTsvValueReward(int tsvValue, int combinedStartingTsv)
    {
        float denominator = Mathf.Max(1, combinedStartingTsv);
        return (Mathf.Max(0, tsvValue) / denominator) * TsvRewardScale;
    }

    internal static float CalculateTsvLossReward(int tsvLost, int combinedStartingTsv)
    {
        return CalculateTsvValueReward(tsvLost, combinedStartingTsv);
    }

    internal static float CalculateEconomicValueReward(int economicTsv, int receivingSideStartingTsv)
    {
        if (economicTsv <= 0 || receivingSideStartingTsv <= 0)
        {
            return 0f;
        }

        // Campaign economic value is intentionally linear and uncapped: preserving or destroying
        // mined resources can legitimately be worth more than the battle itself.
        return (float)economicTsv / receivingSideStartingTsv;
    }

    /// <summary>
    /// Gives a first-discovery reward proportional to this object's strategic value. If the entire
    /// episode-start category is eventually discovered, its raw rewards sum to at most the category
    /// budget. The discovered value also participates in the denominator so an unexpected spawned
    /// object can never yield more than the whole category budget by itself.
    /// </summary>
    internal static float CalculateStaticDiscoveryReward(
        int discoveryValue,
        int episodeStartCategoryValue,
        float categoryBudget)
    {
        int value = Mathf.Max(0, discoveryValue);
        if (value <= 0 || categoryBudget <= 0f)
        {
            return 0f;
        }

        float denominator = Mathf.Max(value, Mathf.Max(1, episodeStartCategoryValue));
        return Mathf.Max(0f, categoryBudget) * value / denominator;
    }

    /// <summary>
    /// Collision asteroids are dynamic discoveries, so the Nth first-sighting receives a term from
    /// 1/((n+1)(n+2)). Those terms sum to one even for infinitely many spawns. Size scales each term
    /// monotonically but remains below one, preserving the overall collision-asteroid budget while
    /// ensuring every finite discovery still has positive value.
    /// </summary>
    internal static float CalculateCollisionAsteroidDiscoveryReward(int sizeClass, int discoveryIndex)
    {
        int size = Mathf.Max(0, sizeClass);
        if (size <= 0)
        {
            return 0f;
        }

        int index = Mathf.Max(0, discoveryIndex);
        float sequenceWeight = 1f / ((index + 1f) * (index + 2f));
        float sizeWeight = size / (size + 1f);
        return CollisionAsteroidDiscoveryBudget * sizeWeight * sequenceWeight;
    }

    /// <summary>
    /// Maps cumulative raw positive shaping onto [0, MaximumPositiveShapingReward). The rational
    /// form approaches the limit smoothly and is also used to derive an exact positive increment,
    /// avoiding a subtract-two-nearly-equal-floats cutoff late in a long episode.
    /// </summary>
    internal static double CalculateBoundedPositiveShapingReward(double cumulativeRawPositiveReward)
    {
        double raw = Math.Max(0d, cumulativeRawPositiveReward);
        double maximum = MaximumPositiveShapingReward;
        return maximum * raw / (maximum + raw);
    }

    /// <summary>
    /// Exact difference of the bounded-positive function before and after one new raw reward. For
    /// positive finite inputs this remains positive without ever consuming a hard episode budget.
    /// </summary>
    private static double CalculateBoundedShapingIncrement(
        double cumulativeRawReward,
        double additionalRawReward,
        double maximum)
    {
        double raw = Math.Max(0d, cumulativeRawReward);
        double added = Math.Max(0d, additionalRawReward);
        if (added <= 0d)
        {
            return 0d;
        }

        return maximum * maximum * added /
               ((maximum + raw) * (maximum + raw + added));
    }

    internal static double CalculateBoundedPositiveShapingIncrement(
        double cumulativeRawPositiveReward,
        double additionalRawPositiveReward)
    {
        return CalculateBoundedShapingIncrement(
            cumulativeRawPositiveReward,
            additionalRawPositiveReward,
            MaximumPositiveShapingReward);
    }

    /// <summary>
    /// The negative tactical-shaping budget has the same magnitude and asymptotic
    /// behavior as the positive budget; it is shared by misses, damage and hazards.
    /// </summary>
    internal static double CalculateBoundedNegativeShapingIncrement(
        double cumulativeRawNegativeReward,
        double additionalRawNegativeReward)
    {
        return CalculateBoundedShapingIncrement(
            cumulativeRawNegativeReward,
            additionalRawNegativeReward,
            MaximumNegativeShapingReward);
    }

    /// <summary>
    /// Calculates the equivalent net full-episode TSV exchange. This remains useful as a reference
    /// and for validation; live combat training emits the same shaping incrementally as hits occur.
    /// </summary>
    internal static float CalculateTsvDeltaReward(
        int previousFriendlyTsv,
        int currentFriendlyTsv,
        int previousEnemyTsv,
        int currentEnemyTsv,
        int combinedStartingTsv)
    {
        int enemyTsvLost = previousEnemyTsv - currentEnemyTsv;
        int friendlyTsvLost = previousFriendlyTsv - currentFriendlyTsv;
        float denominator = Mathf.Max(1, combinedStartingTsv);
        return ((enemyTsvLost - friendlyTsvLost) / denominator) * TsvRewardScale;
    }

    /// <summary>
    /// Applies a very small continuous cost for elapsed battle time. A complete configured episode
    /// costs only 0.01 reward, so speed can break otherwise similar victories without encouraging
    /// sacrificing a ship merely to finish a little sooner.
    /// </summary>
    internal static float CalculateTimePenalty(float elapsedSeconds)
    {
        return CalculateTimePenaltyForArena(elapsedSeconds, RlOneVsOneTrainingBootstrap.CurrentTimeoutSeconds);
    }

    internal static float CalculateTimePenaltyForArena(float elapsedSeconds, float timeoutSeconds)
    {
        float normalizedElapsed = Mathf.Clamp01(elapsedSeconds / Mathf.Max(1f, timeoutSeconds));
        return -normalizedElapsed * MaximumEpisodeTimePenalty;
    }

    /// <summary>
    /// Timeouts remain failures for both sides so avoiding combat is never preferable to engaging.
    /// A side that loses by eliminating itself through neutral geometry, hazards, friendly damage,
    /// or an explicitly self-inflicted action receives the same terminal value as a timeout. Mutual
    /// elimination remains a draw so legitimate sacrificial attacks are not penalized. When fleet
    /// value is destroyed, existing TSV loss shaping makes a unilateral self-elimination strictly
    /// worse than waiting out the clock, while an ordinary opponent-caused loss remains preferable.
    /// </summary>
    internal static float CalculateTerminalReward(
        int side,
        int winningSide,
        bool timedOut,
        bool nonOpponentElimination = false)
    {
        if (timedOut || nonOpponentElimination)
        {
            return TimeoutReward;
        }
        if (winningSide == 0)
        {
            return 0f;
        }
        return side == winningSide ? WinReward : LossReward;
    }
}
