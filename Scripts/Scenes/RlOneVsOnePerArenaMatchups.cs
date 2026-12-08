using Assets.Scripts;
using Assets.Scripts.Levels;
using System;
using System.Collections.Generic;
using UnityEngine;

/// <summary>
/// Owns sampled matchup state per training Level. A selector contains both the prepared matchup and
/// its recent-result history, so keeping one selector per Level prevents asynchronously completing
/// arenas from overwriting each other's prepared matchup or attributing outcomes to the wrong pair.
/// Player-derived adversarial pressure wraps that selector per arena and reserves only its explicitly
/// configured bounded fraction of episodes.
/// </summary>
internal static class RlOneVsOnePerArenaMatchups
{
    private static readonly Dictionary<Level, RlOneVsOneAdversarialMatchupSelector> Selectors =
        new Dictionary<Level, RlOneVsOneAdversarialMatchupSelector>();
    private static readonly Dictionary<(Level, int), RlOneVsOneAdversarialMatchupSelector> CurriculumSelectors =
        new Dictionary<(Level, int), RlOneVsOneAdversarialMatchupSelector>();
    private static readonly HashSet<Level> PlayerDerivedPressureLevels = new HashSet<Level>();
    private static readonly HashSet<Level> PreparedEpisodes = new HashSet<Level>();
    private static readonly Dictionary<Level, RlOneVsOneTrainingOptions> PreparedOptions =
        new Dictionary<Level, RlOneVsOneTrainingOptions>();
    private static readonly Dictionary<Level, System.Random> ShipCountRandoms =
        new Dictionary<Level, System.Random>();
    private static readonly Dictionary<(Level, int, int), RlOneVsOneAdversarialMatchupSelector> VariableCountSelectors =
        new Dictionary<(Level, int, int), RlOneVsOneAdversarialMatchupSelector>();

    internal static RlOneVsOneTrainingOptions PreparedOptionsFor(Level level) =>
        level != null && PreparedOptions.TryGetValue(level, out var options) ? options : null;

    internal static void ClearPreparedOptions(Level level)
    {
        if (level != null)
            PreparedOptions.Remove(level);
    }

    static RlOneVsOnePerArenaMatchups()
    {
        RlOneVsOneEpisodeCoordinator.EpisodeEnded += HandleEpisodeEnded;
    }

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.BeforeSceneLoad)]
    private static void ResetForSceneLoad()
    {
        Selectors.Clear();
        CurriculumSelectors.Clear();
        PlayerDerivedPressureLevels.Clear();
        PreparedEpisodes.Clear();
        PreparedOptions.Clear();
        ShipCountRandoms.Clear();
        VariableCountSelectors.Clear();
    }

    /// <summary>
    /// Prepare exactly one matchup for the current Level episode. Map setup may call this before ship
    /// setup so player-derived tactical geometry can affect the map; the existing ship-setup call is
    /// deliberately retained and becomes an idempotent no-op for the same episode.
    /// </summary>
    internal static void PrepareEpisode(Level level)
    {
        if (level == null)
        {
            throw new ArgumentNullException(nameof(level));
        }
        if (PreparedEpisodes.Contains(level))
        {
            return;
        }

        var scenarioOptions = RlOneVsOneTrainingBootstrap.ScenarioOptionsFor(level);
        if (scenarioOptions.HasVariableShipCount)
        {
            if (!ShipCountRandoms.TryGetValue(level, out var random))
            {
                random = new System.Random(RlOneVsOneScenarioSeed.Create(level,
                    RlOneVsOneScenarioSeed.ShipCountStreamSalt));
                ShipCountRandoms.Add(level, random);
            }
            int count = random.Next(scenarioOptions.ShipsPerSideMinimum,
                scenarioOptions.ShipsPerSideMaximum + 1);
            PreparedOptions[level] = scenarioOptions.ForShipCount(count);
        }
        else
        {
            PreparedOptions.Remove(level);
        }
        RlOneVsOneAdversarialMatchupSelector selector = GetSelector(level);
        selector.PrepareEpisode();
        PreparedEpisodes.Add(level);
        RlPlayerDerivedActionReplay.PrepareEpisode(level);
        if (PlayerDerivedPressureLevels.Contains(level))
        {
            RlPlayerDerivedPressureTelemetry.RecordPrepared(level, selector.CurrentPressureTag);
        }
    }

    internal static ConfigData.ShipTypes GetShipType(Level level, int side, int shipIndex)
    {
        return GetSelector(level).GetShipType(side, shipIndex);
    }

    internal static string GetCurrentPressureTag(Level level)
    {
        if (level == null || !PreparedEpisodes.Contains(level) ||
            !Selectors.TryGetValue(level, out RlOneVsOneAdversarialMatchupSelector selector))
        {
            return null;
        }
        return selector.CurrentPressureTag;
    }

    private static RlOneVsOneAdversarialMatchupSelector GetSelector(Level level)
    {
        if (level == null)
        {
            throw new ArgumentNullException(nameof(level));
        }

        var scenarioOptions = RlOneVsOneTrainingBootstrap.ScenarioOptionsFor(level);
        if (scenarioOptions.HasVariableShipCount)
        {
            if (!PreparedOptions.TryGetValue(level, out var options))
                throw new InvalidOperationException("Variable fleet size must be sampled before preparing the matchup.");
            int scenario = RlOneVsOneTrainingBootstrap.CurriculumScenarioFor(level);
            var key = (level, scenario, options.ShipsPerSide);
            if (!VariableCountSelectors.TryGetValue(key, out var variableSelector))
            {
                var scenarios = RlOneVsOneTrainingBootstrap.HasCurriculum
                    ? Array.Empty<RlPlayerDerivedAdversarialScenario>()
                    : RlPlayerDerivedAdversarialPressure.Parse(Environment.GetCommandLineArgs(), scenarioOptions);
                int root = RlOneVsOneScenarioSeed.Create(level, RlOneVsOneScenarioSeed.MatchupStreamSalt);
                int seed = RlOneVsOneScenarioSeed.Derive(
                    RlOneVsOneScenarioSeed.Derive(root, scenario, RlOneVsOneScenarioSeed.MatchupStreamSalt),
                    options.ShipsPerSide, RlOneVsOneScenarioSeed.ShipCountStreamSalt);
                variableSelector = new RlOneVsOneAdversarialMatchupSelector(options, seed, scenarios);
                VariableCountSelectors.Add(key, variableSelector);
            }
            Selectors[level] = variableSelector;
            return variableSelector;
        }

        if (RlOneVsOneTrainingBootstrap.HasCurriculum)
        {
            int scenario = RlOneVsOneTrainingBootstrap.CurriculumScenarioFor(level);
            var key = (level, scenario);
            if (!CurriculumSelectors.TryGetValue(key, out RlOneVsOneAdversarialMatchupSelector curriculumSelector))
            {
                int seed = RlOneVsOneScenarioSeed.Derive(
                    RlOneVsOneScenarioSeed.Create(level, RlOneVsOneScenarioSeed.MatchupStreamSalt),
                    scenario, RlOneVsOneScenarioSeed.MatchupStreamSalt);
                curriculumSelector = new RlOneVsOneAdversarialMatchupSelector(
                    RlOneVsOneTrainingBootstrap.OptionsFor(level),
                    seed, Array.Empty<RlPlayerDerivedAdversarialScenario>());
                CurriculumSelectors.Add(key, curriculumSelector);
            }
            // Keep the active selector available to existing episode-end accounting.
            Selectors[level] = curriculumSelector;
            return curriculumSelector;
        }

        if (!Selectors.TryGetValue(level, out RlOneVsOneAdversarialMatchupSelector selector))
        {
            string[] args = Environment.GetCommandLineArgs();
            RlOneVsOneTrainingOptions options = RlOneVsOneTrainingOptions.Parse(args);
            IReadOnlyList<RlPlayerDerivedAdversarialScenario> playerDerivedScenarios =
                RlPlayerDerivedAdversarialPressure.Parse(args, options);
            int seed = RlOneVsOneScenarioSeed.Create(
                level,
                RlOneVsOneScenarioSeed.MatchupStreamSalt,
                args);
            selector = new RlOneVsOneAdversarialMatchupSelector(
                options,
                seed,
                playerDerivedScenarios);
            Selectors.Add(level, selector);
            if (playerDerivedScenarios.Count > 0)
            {
                PlayerDerivedPressureLevels.Add(level);
            }
        }
        return selector;
    }

    private static void HandleEpisodeEnded(Level level, RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        if (level == null)
        {
            return;
        }

        RlPlayerDerivedActionReplay.EndEpisode(level);
        if (Selectors.TryGetValue(level, out RlOneVsOneAdversarialMatchupSelector selector))
        {
            selector.RecordEpisodeOutcome(result.WinningSide, result.TimedOut);
        }
        PreparedEpisodes.Remove(level);
    }

    internal static int GetSelectorCountForTests()
    {
        return Selectors.Count;
    }

    internal static int GetPreparedEpisodeCountForTests()
    {
        return PreparedEpisodes.Count;
    }

    internal static void ResetForTests()
    {
        Selectors.Clear();
        CurriculumSelectors.Clear();
        PlayerDerivedPressureLevels.Clear();
        PreparedEpisodes.Clear();
        PreparedOptions.Clear();
        ShipCountRandoms.Clear();
        VariableCountSelectors.Clear();
        RlPlayerDerivedPressureTelemetry.ResetForTests();
        RlPlayerDerivedActionReplay.ResetForTests();
        RlOneVsOneScenarioSeed.ResetForTests();
    }
}
