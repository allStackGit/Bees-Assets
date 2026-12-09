using Assets.Scripts;
using System;
using System.Collections.Generic;
using System.Globalization;
using System.Text;

internal enum RlOneVsOneMatchupMode
{
    Fixed,
    Sampled,
}

/// <summary>
/// Immutable command-line configuration for the dedicated ML-Agents combat scene. ML-Agents passes
/// these arguments to standalone Unity workers through --env-args, keeping curriculum/environment
/// changes out of serialized scene state and out of the trainer YAML.
/// </summary>
[Flags]
internal enum RlEpisodeLogCategory
{
    None = 0,
    Combat = 1 << 0,
    Aim = 1 << 1,
    AimDirections = 1 << 2,
    Visibility = 1 << 3,
    Environment = 1 << 4,
    Rewards = 1 << 5,
    Policy = 1 << 6,
    // Separate managed-training category; bit 7 is the episode record switch.
    ShipTypes = 1 << 8,
    All = Combat | Aim | AimDirections | Visibility | Environment | Rewards | Policy
}

internal sealed class RlOneVsOneTrainingOptions
{
    internal const string HealthRatioFlag = "--rl-health-ratio";
    internal const string MapSizeFlag = "--rl-map-size";
    internal const string MapSizeMinimumFlag = "--rl-map-size-min";
    internal const string MapSizeMaximumFlag = "--rl-map-size-max";
    internal const string InitialEngagementDistanceFlag = "--rl-initial-engagement-distance";
    internal const string EpisodeTimeoutFlag = "--rl-episode-timeout";
    internal const string ScenarioSeedFlag = "--rl-scenario-seed";
    internal const string ShipsPerSideFlag = "--rl-ships-per-side";
    internal const string ShipsPerSideMinimumFlag = "--rl-ships-per-side-min";
    internal const string ShipsPerSideMaximumFlag = "--rl-ships-per-side-max";
    internal const string DecisionPeriodFlag = "--rl-decision-period";
    internal const string DisableMovementFlag = "--rl-disable-movement";
    internal const string DisableAgentMovementFlag = "--rl-disable-agent-movement";
    internal const string DisableOpponentMovementFlag = "--rl-disable-opponent-movement";
    internal const string BeeShipTypesFlag = "--rl-bee-ship-types";
    internal const string HumanShipTypesFlag = "--rl-human-ship-types";
    internal const string MatchupModeFlag = "--rl-matchup-mode";
    internal const string CollisionAsteroidSpawnSecondsFlag = "--rl-collision-asteroid-spawn-seconds";
    internal const string CollisionAsteroidSpawnSecondsMinimumFlag = "--rl-collision-asteroid-spawn-seconds-min";
    internal const string CollisionAsteroidSpawnSecondsMaximumFlag = "--rl-collision-asteroid-spawn-seconds-max";
    internal const string StaticObstaclesFlag = "--rl-static-obstacles";
    internal const string MiningAsteroidsFlag = "--rl-mining-asteroids";
    internal const string CommunicationLoggingFlag = "--rl-log-communications";
    internal const string EpisodeLoggingFlag = "--rl-log-episodes";
    internal const string CombatLoggingFlag = "--rl-log-combat";
    internal const string AimLoggingFlag = "--rl-log-aim";
    internal const string AimDirectionsLoggingFlag = "--rl-log-aim-directions";
    internal const string VisibilityLoggingFlag = "--rl-log-visibility";
    internal const string EnvironmentLoggingFlag = "--rl-log-environment";
    internal const string RewardsLoggingFlag = "--rl-log-rewards";
    internal const string PolicyLoggingFlag = "--rl-log-policy";
    // Hub-controlled instrumentation, not an RL environment override.
    internal const string MetricLoggingMaskFlag = "--bees-metric-logging-mask";
    private const int MetricEpisodeBit = 1 << 7;
    internal const string ValidationOnlyFlag = "--rl-validate-options-only";
    internal const string HybridSelfPlayLatestRatioFlag = "--bees-hybrid-self-play-latest-ratio";

    internal const float DefaultHealthRatio = 0.25f;
    internal const float DefaultMapSize = 30f;
    internal const int DefaultEpisodeTimeoutSeconds = 120;
    internal const int DefaultShipsPerSide = 1;
    internal const int DefaultDecisionPeriod = 5;
    internal const float DefaultCollisionAsteroidSpawnSeconds = 0f;
    internal const float MinimumMapSize = 10f;
    internal const RlOneVsOneMatchupMode DefaultMatchupMode = RlOneVsOneMatchupMode.Fixed;

    private static readonly ConfigData.ShipTypes[] DefaultSampledBeeShipTypes =
    {
        ConfigData.ShipTypes.Beehive,
        ConfigData.ShipTypes.Bumblebee,
        ConfigData.ShipTypes.CarpenterBee,
        ConfigData.ShipTypes.Honeybee,
        ConfigData.ShipTypes.Hornet,
        ConfigData.ShipTypes.Leafcutter,
        ConfigData.ShipTypes.Queen,
        ConfigData.ShipTypes.Wasp,
        ConfigData.ShipTypes.YellowJacket,
    };

    private static readonly ConfigData.ShipTypes[] DefaultSampledHumanShipTypes =
    {
        ConfigData.ShipTypes.Barge,
        ConfigData.ShipTypes.Carrier,
        ConfigData.ShipTypes.Cruiser,
        ConfigData.ShipTypes.Dreadnought,
        ConfigData.ShipTypes.Factory,
        ConfigData.ShipTypes.FireBarge,
        ConfigData.ShipTypes.Flagship,
        ConfigData.ShipTypes.Frigate,
        ConfigData.ShipTypes.Gunship,
        ConfigData.ShipTypes.Scout,
        ConfigData.ShipTypes.WarpGate,
    };

    private readonly List<ConfigData.ShipTypes> _beeShipTypes;
    private readonly List<ConfigData.ShipTypes> _humanShipTypes;
    private bool _beeShipTypesSpecified;
    private bool _humanShipTypesSpecified;
    private bool _mapSizeSpecified;
    private bool _mapSizeMinimumSpecified;
    private bool _mapSizeMaximumSpecified;
    private float _mapSize;
    private float _mapSizeMinimum;
    private float _mapSizeMaximum;

    internal float HealthRatio { get; private set; }

    // A range has no single process-wide current value once multiple arenas reset independently.
    // Return the conservative minimum for legacy/global callers; actual episode sizes are owned by
    // RlOneVsOneArenaMapSizeState per Level.
    internal float MapSize => HasMapSizeRange ? _mapSizeMinimum : _mapSize;
    internal float MapSizeMinimum => HasMapSizeRange ? _mapSizeMinimum : _mapSize;
    internal float MapSizeMaximum => HasMapSizeRange ? _mapSizeMaximum : _mapSize;
    internal bool HasMapSizeRange => _mapSizeMinimumSpecified && _mapSizeMaximumSpecified;
    // Zero preserves unconstrained random placement. Positive values are exact duel center distances.
    internal float InitialEngagementDistance { get; private set; }
    internal int EpisodeTimeoutSeconds { get; private set; }
    private bool _shipsPerSideSpecified;
    private int? _shipsPerSideMinimum;
    private int? _shipsPerSideMaximum;
    internal int ShipsPerSide { get; private set; }
    internal int ShipsPerSideMinimum => _shipsPerSideMinimum ?? ShipsPerSide;
    internal int ShipsPerSideMaximum => _shipsPerSideMaximum ?? ShipsPerSide;
    internal bool HasVariableShipCount => ShipsPerSideMinimum != ShipsPerSideMaximum;

    // The validated stage definition is immutable. Only the scalar count
    // differs in its battle-local view; roster lists are never mutated.
    internal RlOneVsOneTrainingOptions ForShipCount(int count)
    {
        if (count < ShipsPerSideMinimum || count > ShipsPerSideMaximum)
            throw new ArgumentOutOfRangeException(nameof(count));
        var resolved = (RlOneVsOneTrainingOptions)MemberwiseClone();
        resolved.ShipsPerSide = count;
        resolved._shipsPerSideMinimum = null;
        resolved._shipsPerSideMaximum = null;
        return resolved;
    }
    internal int DecisionPeriod { get; private set; }
    internal int? ScenarioSeed { get; private set; }
    internal bool MovementDisabled { get; private set; }
    internal bool AgentMovementDisabled { get; private set; }
    internal bool OpponentMovementDisabled { get; private set; }
    // Null preserves the legacy two-team training/evaluation protocol.
    internal double? HybridSelfPlayLatestRatio { get; private set; }

    // The two physical team slots alternate factions each battle. Preserve
    // their curriculum restrictions independently of current/historical roles.
    internal bool MovementDisabledForTeam(int teamId)
    {
        // Historical controller IDs 2 and 3 retain the physical team slots 0 and 1.
        if (teamId == 2 || teamId == 3)
        {
            teamId -= 2;
        }
        return MovementDisabled ||
            (teamId == 0 && AgentMovementDisabled) ||
            (teamId == 1 && OpponentMovementDisabled);
    }
    private bool _collisionAsteroidSpawnSecondsSpecified;
    private float? _collisionAsteroidSpawnSecondsMinimum;
    private float? _collisionAsteroidSpawnSecondsMaximum;
    // Preserve existing activation checks: zero means disabled, otherwise
    // this property holds the minimum interval of the validated range.
    internal float CollisionAsteroidSpawnSeconds { get; private set; }
    internal float CollisionAsteroidSpawnSecondsMinimum => _collisionAsteroidSpawnSecondsMinimum ?? CollisionAsteroidSpawnSeconds;
    internal float CollisionAsteroidSpawnSecondsMaximum => _collisionAsteroidSpawnSecondsMaximum ?? CollisionAsteroidSpawnSeconds;
    internal bool HasVariableCollisionAsteroidSpawnInterval =>
        CollisionAsteroidSpawnSecondsMinimum != CollisionAsteroidSpawnSecondsMaximum;
    internal bool StaticObstaclesEnabled { get; private set; }
    internal bool MiningAsteroidsEnabled { get; private set; }
    internal bool CommunicationLoggingEnabled { get; private set; }
    internal bool EpisodeLoggingEnabled { get; private set; }
    internal bool MetricLoggingControlled { get; private set; }
    internal RlEpisodeLogCategory EpisodeLogCategories { get; private set; }
    internal RlOneVsOneMatchupMode MatchupMode { get; private set; }
    internal IReadOnlyList<ConfigData.ShipTypes> BeeShipTypes => _beeShipTypes;
    internal IReadOnlyList<ConfigData.ShipTypes> HumanShipTypes => _humanShipTypes;

    private RlOneVsOneTrainingOptions()
    {
        HealthRatio = DefaultHealthRatio;
        _mapSize = DefaultMapSize;
        _mapSizeMinimum = DefaultMapSize;
        _mapSizeMaximum = DefaultMapSize;
        EpisodeTimeoutSeconds = DefaultEpisodeTimeoutSeconds;
        ShipsPerSide = DefaultShipsPerSide;
        DecisionPeriod = DefaultDecisionPeriod;
        MovementDisabled = false;
        AgentMovementDisabled = false;
        OpponentMovementDisabled = false;
        CollisionAsteroidSpawnSeconds = DefaultCollisionAsteroidSpawnSeconds;
        StaticObstaclesEnabled = false;
        MiningAsteroidsEnabled = false;
        CommunicationLoggingEnabled = false;
        EpisodeLoggingEnabled = true;
        EpisodeLogCategories = RlEpisodeLogCategory.All;
        MatchupMode = DefaultMatchupMode;
        _beeShipTypes = new List<ConfigData.ShipTypes> { ConfigData.ShipTypes.Wasp };
        _humanShipTypes = new List<ConfigData.ShipTypes> { ConfigData.ShipTypes.Gunship };
    }

    internal static RlOneVsOneTrainingOptions Parse(string[] args)
    {
        RlOneVsOneTrainingOptions options = new RlOneVsOneTrainingOptions();
        if (args == null)
        {
            return options;
        }

        int? metricLoggingMask = null;
        for (int i = 0; i < args.Length; i++)
        {
            string argument = args[i];
            if (string.IsNullOrWhiteSpace(argument))
            {
                continue;
            }

            string value;
            if (TryReadOption(argument, HealthRatioFlag, args, ref i, out value))
            {
                options.HealthRatio = ParseFloat(value, HealthRatioFlag);
            }
            else if (TryReadOption(argument, MetricLoggingMaskFlag, args, ref i, out value))
            {
                int mask = ParseInt(value, MetricLoggingMaskFlag);
                if (metricLoggingMask.HasValue || mask < 0 || mask > 511 ||
                    (mask != 0 && (mask & MetricEpisodeBit) == 0))
                {
                    throw new ArgumentException("Invalid Bees metric logging mask.");
                }
                metricLoggingMask = mask;
            }
            else if (TryReadOption(argument, HybridSelfPlayLatestRatioFlag, args, ref i, out value))
            {
                if (!double.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out double ratio) ||
                    double.IsNaN(ratio) || double.IsInfinity(ratio) || ratio < 0d || ratio > 1d)
                {
                    throw new ArgumentException(HybridSelfPlayLatestRatioFlag + " must be in [0, 1].");
                }
                options.HybridSelfPlayLatestRatio = ratio;
            }
            else if (TryReadOption(argument, MapSizeFlag, args, ref i, out value))
            {
                options._mapSize = ParseFloat(value, MapSizeFlag);
                options._mapSizeSpecified = true;
            }
            else if (TryReadOption(argument, MapSizeMinimumFlag, args, ref i, out value))
            {
                options._mapSizeMinimum = ParseFloat(value, MapSizeMinimumFlag);
                options._mapSizeMinimumSpecified = true;
            }
            else if (TryReadOption(argument, MapSizeMaximumFlag, args, ref i, out value))
            {
                options._mapSizeMaximum = ParseFloat(value, MapSizeMaximumFlag);
                options._mapSizeMaximumSpecified = true;
            }
            else if (TryReadOption(argument, InitialEngagementDistanceFlag, args, ref i, out value))
            {
                options.InitialEngagementDistance = ParseFloat(value, InitialEngagementDistanceFlag);
            }
            else if (TryReadOption(argument, EpisodeTimeoutFlag, args, ref i, out value))
            {
                options.EpisodeTimeoutSeconds = ParseInt(value, EpisodeTimeoutFlag);
            }
            else if (TryReadOption(argument, ScenarioSeedFlag, args, ref i, out value))
            {
                options.ScenarioSeed = ParseInt(value, ScenarioSeedFlag);
                if (options.ScenarioSeed < 0)
                {
                    throw new ArgumentException(ScenarioSeedFlag + " must be nonnegative.");
                }
            }
            else if (TryReadOption(argument, ShipsPerSideFlag, args, ref i, out value))
            {
                options.ShipsPerSide = ParseInt(value, ShipsPerSideFlag);
                options._shipsPerSideSpecified = true;
            }
            else if (TryReadOption(argument, ShipsPerSideMinimumFlag, args, ref i, out value))
            {
                options._shipsPerSideMinimum = ParseInt(value, ShipsPerSideMinimumFlag);
            }
            else if (TryReadOption(argument, ShipsPerSideMaximumFlag, args, ref i, out value))
            {
                options._shipsPerSideMaximum = ParseInt(value, ShipsPerSideMaximumFlag);
            }
            else if (TryReadOption(argument, DecisionPeriodFlag, args, ref i, out value))
            {
                options.DecisionPeriod = ParseInt(value, DecisionPeriodFlag);
            }
            else if (TryReadBooleanOption(argument, DisableMovementFlag, args, ref i, out bool movementDisabled))
            {
                options.MovementDisabled = movementDisabled;
            }
            else if (TryReadBooleanOption(argument, DisableAgentMovementFlag, args, ref i, out bool agentMovementDisabled))
            {
                options.AgentMovementDisabled = agentMovementDisabled;
            }
            else if (TryReadBooleanOption(argument, DisableOpponentMovementFlag, args, ref i, out bool opponentMovementDisabled))
            {
                options.OpponentMovementDisabled = opponentMovementDisabled;
            }
            else if (TryReadOption(argument, BeeShipTypesFlag, args, ref i, out value))
            {
                ReplaceShipTypes(options._beeShipTypes, value, BeeShipTypesFlag);
                options._beeShipTypesSpecified = true;
            }
            else if (TryReadOption(argument, HumanShipTypesFlag, args, ref i, out value))
            {
                ReplaceShipTypes(options._humanShipTypes, value, HumanShipTypesFlag);
                options._humanShipTypesSpecified = true;
            }
            else if (TryReadOption(argument, MatchupModeFlag, args, ref i, out value))
            {
                options.MatchupMode = ParseMatchupMode(value);
            }
            else if (TryReadOption(argument, CollisionAsteroidSpawnSecondsFlag, args, ref i, out value))
            {
                options.CollisionAsteroidSpawnSeconds = ParseFloat(value, CollisionAsteroidSpawnSecondsFlag);
                options._collisionAsteroidSpawnSecondsSpecified = true;
            }
            else if (TryReadOption(argument, CollisionAsteroidSpawnSecondsMinimumFlag, args, ref i, out value))
            {
                options._collisionAsteroidSpawnSecondsMinimum = ParseFloat(value, CollisionAsteroidSpawnSecondsMinimumFlag);
            }
            else if (TryReadOption(argument, CollisionAsteroidSpawnSecondsMaximumFlag, args, ref i, out value))
            {
                options._collisionAsteroidSpawnSecondsMaximum = ParseFloat(value, CollisionAsteroidSpawnSecondsMaximumFlag);
            }
            else if (TryReadBooleanOption(argument, StaticObstaclesFlag, args, ref i, out bool staticObstacles))
            {
                options.StaticObstaclesEnabled = staticObstacles;
            }
            else if (TryReadBooleanOption(argument, MiningAsteroidsFlag, args, ref i, out bool miningAsteroids))
            {
                options.MiningAsteroidsEnabled = miningAsteroids;
            }
            else if (TryReadBooleanOption(argument, CommunicationLoggingFlag, args, ref i, out bool communicationLogging))
            {
                options.CommunicationLoggingEnabled = communicationLogging;
            }
            else if (TryReadBooleanOption(argument, EpisodeLoggingFlag, args, ref i, out bool episodeLogging))
            {
                options.EpisodeLoggingEnabled = episodeLogging;
            }
            else if (TryReadBooleanOption(argument, CombatLoggingFlag, args, ref i, out bool combatLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.Combat, combatLogging);
            }
            else if (TryReadBooleanOption(argument, AimLoggingFlag, args, ref i, out bool aimLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.Aim, aimLogging);
            }
            else if (TryReadBooleanOption(argument, AimDirectionsLoggingFlag, args, ref i, out bool directionsLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.AimDirections, directionsLogging);
            }
            else if (TryReadBooleanOption(argument, VisibilityLoggingFlag, args, ref i, out bool visibilityLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.Visibility, visibilityLogging);
            }
            else if (TryReadBooleanOption(argument, EnvironmentLoggingFlag, args, ref i, out bool environmentLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.Environment, environmentLogging);
            }
            else if (TryReadBooleanOption(argument, RewardsLoggingFlag, args, ref i, out bool rewardsLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.Rewards, rewardsLogging);
            }
            else if (TryReadBooleanOption(argument, PolicyLoggingFlag, args, ref i, out bool policyLogging))
            {
                options.SetEpisodeLogCategory(RlEpisodeLogCategory.Policy, policyLogging);
            }
            else if (argument.Equals(ValidationOnlyFlag, StringComparison.OrdinalIgnoreCase))
            {
                // Validation-only is an operator/preflight control flag, not an environment value.
            }
            else if (argument.StartsWith("--rl-curriculum-json=", StringComparison.Ordinal))
            {
                // The dedicated training bootstrap validates and resolves this frozen plan.
            }
            else if (argument.StartsWith("--rl-", StringComparison.OrdinalIgnoreCase))
            {
                throw new ArgumentException($"Unknown RL training option '{argument}'.");
            }
        }

        // Apply after all legacy flags, including curriculum-stage overrides.
        // Communication logging deliberately remains independent.
        if (metricLoggingMask.HasValue)
        {
            int mask = metricLoggingMask.Value;
            options.MetricLoggingControlled = true;
            options.EpisodeLoggingEnabled = (mask & MetricEpisodeBit) != 0;
            options.EpisodeLogCategories = (RlEpisodeLogCategory)(mask & (int)(RlEpisodeLogCategory.All | RlEpisodeLogCategory.ShipTypes));
        }
        options.ApplySampledRosterDefaults();
        options.Validate();
        return options;
    }

    internal ConfigData.ShipTypes GetBeeShipType(int shipIndex)
    {
        return GetShipType(_beeShipTypes, shipIndex);
    }

    internal ConfigData.ShipTypes GetHumanShipType(int shipIndex)
    {
        return GetShipType(_humanShipTypes, shipIndex);
    }

    internal string Describe()
    {
        string mapDescription = HasMapSizeRange
            ? $"map_size_range={FormatFloat(_mapSizeMinimum)}..{FormatFloat(_mapSizeMaximum)}"
            : $"map_size={FormatFloat(_mapSize)}";
        string collisionAsteroidDescription = HasVariableCollisionAsteroidSpawnInterval
            ? $"{FormatFloat(CollisionAsteroidSpawnSecondsMinimum)}..{FormatFloat(CollisionAsteroidSpawnSecondsMaximum)}s"
            : CollisionAsteroidSpawnSeconds > 0f
                ? $"{FormatFloat(CollisionAsteroidSpawnSeconds)}s"
                : "off";
        return $"health_ratio={FormatFloat(HealthRatio)} {mapDescription} " +
               $"initial_engagement_distance={FormatFloat(InitialEngagementDistance)} " +
               $"episode_timeout={EpisodeTimeoutSeconds}s ships_per_side={(HasVariableShipCount ? $"{ShipsPerSideMinimum}..{ShipsPerSideMaximum}" : ShipsPerSide.ToString())} " +
               $"decision_period={DecisionPeriod} movement={(MovementDisabledForTeam(0) && MovementDisabledForTeam(1) ? "disabled" : MovementDisabledForTeam(0) || MovementDisabledForTeam(1) ? "mixed" : "enabled")} " +
               $"agent_movement={(MovementDisabledForTeam(0) ? "disabled" : "enabled")} " +
               $"opponent_movement={(MovementDisabledForTeam(1) ? "disabled" : "enabled")} " +
               $"matchup_mode={MatchupMode.ToString().ToLowerInvariant()} " +
               $"scenario_seed={(ScenarioSeed.HasValue ? ScenarioSeed.Value.ToString() : "random")} " +
               $"collision_asteroid_spawn={collisionAsteroidDescription} " +
               $"static_obstacles={(StaticObstaclesEnabled ? "on" : "off")} " +
               $"mining_asteroids={(MiningAsteroidsEnabled ? "on" : "off")} " +
               $"communication_logging={(CommunicationLoggingEnabled ? "on" : "off")} " +
               $"episode_logging={(EpisodeLoggingEnabled ? "on" : "off")} " +
               $"log_combat={LogCategoryState(RlEpisodeLogCategory.Combat)} " +
               $"log_aim={LogCategoryState(RlEpisodeLogCategory.Aim)} " +
               $"log_aim_directions={LogCategoryState(RlEpisodeLogCategory.AimDirections)} " +
               $"log_visibility={LogCategoryState(RlEpisodeLogCategory.Visibility)} " +
               $"log_environment={LogCategoryState(RlEpisodeLogCategory.Environment)} " +
               $"log_rewards={LogCategoryState(RlEpisodeLogCategory.Rewards)} " +
               $"log_policy={LogCategoryState(RlEpisodeLogCategory.Policy)} " +
               $"bee_ship_types={JoinShipTypes(_beeShipTypes)} human_ship_types={JoinShipTypes(_humanShipTypes)}";
    }

    private string LogCategoryState(RlEpisodeLogCategory category)
    {
        return (EpisodeLogCategories & category) != 0 ? "on" : "off";
    }

    private void SetEpisodeLogCategory(RlEpisodeLogCategory category, bool enabled)
    {
        EpisodeLogCategories = enabled
            ? EpisodeLogCategories | category
            : EpisodeLogCategories & ~category;
    }

    private void ApplySampledRosterDefaults()
    {
        if (MatchupMode != RlOneVsOneMatchupMode.Sampled)
        {
            return;
        }
        if (!_beeShipTypesSpecified)
        {
            ReplaceShipTypes(_beeShipTypes, DefaultSampledBeeShipTypes);
        }
        if (!_humanShipTypesSpecified)
        {
            ReplaceShipTypes(_humanShipTypes, DefaultSampledHumanShipTypes);
        }
    }

    private void Validate()
    {
        if (float.IsNaN(HealthRatio) || float.IsInfinity(HealthRatio) || HealthRatio <= 0f || HealthRatio > 1f)
        {
            throw new ArgumentException($"{HealthRatioFlag} must be greater than 0 and no greater than 1.");
        }

        ValidateMapSizeOptions();
        if (_shipsPerSideMinimum.HasValue != _shipsPerSideMaximum.HasValue ||
            (_shipsPerSideSpecified && _shipsPerSideMinimum.HasValue))
            throw new ArgumentException("Set both ship-count bounds, or one fixed ships-per-side value.");
        if (_shipsPerSideMinimum.HasValue)
        {
            if (ShipsPerSideMinimum < 1 || ShipsPerSideMaximum > 64 ||
                ShipsPerSideMinimum > ShipsPerSideMaximum)
                throw new ArgumentException("Ship-count bounds must be ordered integers between 1 and 64.");
            ShipsPerSide = ShipsPerSideMinimum;
        }
        if (float.IsNaN(InitialEngagementDistance) || float.IsInfinity(InitialEngagementDistance) ||
            InitialEngagementDistance < 0f)
        {
            throw new ArgumentException($"{InitialEngagementDistanceFlag} must be zero (random) or positive.");
        }
 
        if (EpisodeTimeoutSeconds <= 0)
        {
            throw new ArgumentException($"{EpisodeTimeoutFlag} must be a positive whole number of seconds.");
        }
        if (ShipsPerSide < 1 || ShipsPerSideMaximum > 64)
        {
            throw new ArgumentException($"{ShipsPerSideFlag} must be a whole number between 1 and 64.");
        }
        if (DecisionPeriod <= 0)
        {
            throw new ArgumentException($"{DecisionPeriodFlag} must be a positive whole number of physics steps.");
        }
        if (_collisionAsteroidSpawnSecondsMinimum.HasValue != _collisionAsteroidSpawnSecondsMaximum.HasValue ||
            (_collisionAsteroidSpawnSecondsSpecified && _collisionAsteroidSpawnSecondsMinimum.HasValue))
            throw new ArgumentException("Set both collision asteroid spawn interval bounds, or one fixed interval.");
        if (_collisionAsteroidSpawnSecondsMinimum.HasValue)
        {
            float minimum = CollisionAsteroidSpawnSecondsMinimum;
            float maximum = CollisionAsteroidSpawnSecondsMaximum;
            if (float.IsNaN(minimum) || float.IsInfinity(minimum) ||
                float.IsNaN(maximum) || float.IsInfinity(maximum) ||
                minimum < 0f || maximum < minimum || maximum > 86400f ||
                (minimum == 0f && maximum != 0f))
                throw new ArgumentException("Collision asteroid intervals must be ordered positive seconds up to 86400, or both zero to disable.");
            CollisionAsteroidSpawnSeconds = minimum;
        }
        if (float.IsNaN(CollisionAsteroidSpawnSeconds) ||
            float.IsInfinity(CollisionAsteroidSpawnSeconds) ||
            CollisionAsteroidSpawnSeconds < 0f)
        {
            throw new ArgumentException($"{CollisionAsteroidSpawnSecondsFlag} must be zero (off) or a positive number of seconds.");
        }

        if (MatchupMode == RlOneVsOneMatchupMode.Fixed)
        {
            ValidateComposition(_beeShipTypes, BeeShipTypesFlag);
            ValidateComposition(_humanShipTypes, HumanShipTypesFlag);
            ValidateFleetGeometry();
            return;
        }

        if (ConfigData.Configuration == null || !ConfigData.Configuration.IsLoaded)
        {
            throw new InvalidOperationException("Sampled RL matchup validation requires loaded configuration settings.");
        }

        ValidateSampledCandidatePool(_beeShipTypes, ConfigData.Configuration.BeeSide, BeeShipTypesFlag);
        ValidateSampledCandidatePool(_humanShipTypes, ConfigData.Configuration.HumanSide, HumanShipTypesFlag);
        ValidateFleetGeometry();
    }

    // Sampled pools allow duplicates. This legal fleet's sorted radii
    // dominate every other composition of this count. A weaponless hull
    // can occupy all but one slot; at least one sampled ship must be armed.
    internal float[] GetLargestAllowedFleetRadii(bool bee, int count)
    {
        var types = bee ? _beeShipTypes : _humanShipTypes;
        var radii = new float[count];
        if (MatchupMode == RlOneVsOneMatchupMode.Fixed)
        {
            for (int i = 0; i < count; i++)
            {
                var type = GetShipType(types, i);
                if (i > 0 && types.Count == 1 &&
                    (type == ConfigData.ShipTypes.Queen || type == ConfigData.ShipTypes.Scout ||
                     type == ConfigData.ShipTypes.Carrier))
                    type = bee ? ConfigData.ShipTypes.Wasp : ConfigData.ShipTypes.Gunship;
                radii[i] = RlOneVsOneArenaMapSizeState.GetRotationSafeShipRadius(type);
            }
        }
        else
        {
            float largest = 0f, armed = 0f, queen = 0f;
            foreach (var type in types)
            {
                float r = RlOneVsOneArenaMapSizeState.GetRotationSafeShipRadius(type);
                if (type == ConfigData.ShipTypes.Queen)
                {
                    queen = r;
                    continue;
                }
                largest = Math.Max(largest, r);
                if (!RlShipCombatCapability.IsWeaponless(type))
                    armed = Math.Max(armed, r);
            }
            int queens = queen > 0f ? Math.Min(count, RlShipCombatCapability.MaximumQueensPerFleet) : 0;
            if (queens < count && largest <= 0f)
                throw new ArgumentException("Sampled fleet requires non-Queen candidates when exceeding the two-Queen limit.");
            for (int i = 0; i < count; i++)
                radii[i] = i < queens ? queen : queens == 0 && i == count - 1 ? armed : largest;
        }
        Array.Sort(radii);
        Array.Reverse(radii);
        return radii;
    }

    private void ValidateFleetGeometry()
    {
        // The smallest configured map must accommodate every allowed fleet
        // size. Never narrow the range or enlarge an episode as a workaround.
        for (int count = ShipsPerSideMinimum; count <= ShipsPerSideMaximum; count++)
        {
            float[] bees = GetLargestAllowedFleetRadii(true, count);
            float[] humans = GetLargestAllowedFleetRadii(false, count);
            double area = 0d;
            foreach (float radius in bees)
                area += Math.PI * radius * radius;
            foreach (float radius in humans)
                area += Math.PI * radius * radius;
            double areaMinimum = Math.Sqrt(area);
            if (areaMinimum >= MapSizeMinimum)
                throw new ArgumentException(
                    $"RL fleet of {count} ships per side can require at least {areaMinimum:0.##} units of map width by hull area alone; " +
                    $"configured minimum is {MapSizeMinimum:0.##}. Increase the minimum map size or restrict the roster/count.");
            if (!RlOneVsOneArenaMapSizeState.TryBuildFleetLayout(bees, humans,
                MapSizeMinimum, MapSizeMinimum, InitialEngagementDistance, out _))
                throw new ArgumentException(
                    $"RL fleet of {count} ships per side cannot be guaranteed a safe formation on the {MapSizeMinimum:0.##}-unit minimum map " +
                    $"at engagement distance {InitialEngagementDistance:0.##}. Increase the minimum map size, adjust the distance or restrict the roster/count.");
        }
    }

    private void ValidateMapSizeOptions()
    {
        if (_mapSizeMinimumSpecified != _mapSizeMaximumSpecified)
        {
            throw new ArgumentException($"{MapSizeMinimumFlag} and {MapSizeMaximumFlag} must be specified together.");
        }
        if (_mapSizeSpecified && _mapSizeMinimumSpecified)
        {
            throw new ArgumentException($"{MapSizeFlag} cannot be combined with {MapSizeMinimumFlag}/{MapSizeMaximumFlag}.");
        }

        if (!HasMapSizeRange)
        {
            ValidateMapSize(_mapSize, MapSizeFlag);
            _mapSizeMinimum = _mapSize;
            _mapSizeMaximum = _mapSize;
            return;
        }

        ValidateMapSize(_mapSizeMinimum, MapSizeMinimumFlag);
        ValidateMapSize(_mapSizeMaximum, MapSizeMaximumFlag);
        if (_mapSizeMaximum < _mapSizeMinimum)
        {
            throw new ArgumentException($"{MapSizeMaximumFlag} must be greater than or equal to {MapSizeMinimumFlag}.");
        }
    }

    private static void ValidateMapSize(float value, string flag)
    {
        if (float.IsNaN(value) || float.IsInfinity(value) || value < MinimumMapSize)
        {
            throw new ArgumentException($"{flag} must be at least {MinimumMapSize.ToString("0", CultureInfo.InvariantCulture)}.");
        }
    }

    private void ValidateComposition(List<ConfigData.ShipTypes> shipTypes, string flag)
    {
        // A single fixed Queen type already expands to one Queen plus Wasps.
        // Explicit mixed rosters must obey the same initial fleet cap.
        if (!RlShipCombatCapability.HasAllowedQueenCount(shipTypes))
            throw new ArgumentException($"{flag} allows at most two Queens per fleet.");
        if (shipTypes.Count != 1 && (HasVariableShipCount || shipTypes.Count != ShipsPerSide))
        {
            throw new ArgumentException(
                HasVariableShipCount
                    ? $"{flag} requires one repeated type with variable ship counts; use sampled mode for mixed fleets."
                    : $"{flag} must contain either one type (repeated for every ship) or exactly {ShipsPerSide} comma-separated types.");
        }
    }

    private static void ValidateSampledCandidatePool(List<ConfigData.ShipTypes> shipTypes, int expectedSide, string flag)
    {
        if (shipTypes.Count == 0)
        {
            throw new ArgumentException($"{flag} requires at least one ship type in sampled mode.");
        }

        bool hasArmedCandidate = false;
        HashSet<ConfigData.ShipTypes> seen = new HashSet<ConfigData.ShipTypes>();
        for (int i = 0; i < shipTypes.Count; i++)
        {
            ConfigData.ShipTypes shipType = shipTypes[i];
            int actualSide;
            if (!Utilities.ConvertShipTypeToSide.TryGetValue(shipType, out actualSide) || actualSide != expectedSide)
            {
                throw new ArgumentException($"{flag} contains {shipType}, which does not belong to side {expectedSide}.");
            }
            if (!seen.Add(shipType))
            {
                throw new ArgumentException($"{flag} contains duplicate sampled candidate {shipType}.");
            }
            if (!RlShipCombatCapability.IsWeaponless(shipType))
            {
                hasArmedCandidate = true;
            }
        }

        if (!hasArmedCandidate)
        {
            throw new ArgumentException($"{flag} must contain at least one armed ship type in sampled mode.");
        }
    }

    private static ConfigData.ShipTypes GetShipType(List<ConfigData.ShipTypes> shipTypes, int shipIndex)
    {
        if (shipIndex < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(shipIndex));
        }
        if (shipTypes.Count == 1)
        {
            return shipTypes[0];
        }
        if (shipIndex >= shipTypes.Count)
        {
            throw new ArgumentOutOfRangeException(nameof(shipIndex));
        }
        return shipTypes[shipIndex];
    }

    private static bool TryReadOption(string argument, string optionName, string[] args, ref int index, out string value)
    {
        if (argument.Equals(optionName, StringComparison.OrdinalIgnoreCase))
        {
            if (index + 1 >= args.Length || string.IsNullOrWhiteSpace(args[index + 1]) || args[index + 1].StartsWith("--"))
            {
                throw new ArgumentException($"{optionName} requires a value.");
            }
            index++;
            value = args[index];
            return true;
        }

        string prefix = optionName + "=";
        if (argument.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
        {
            value = argument.Substring(prefix.Length);
            if (string.IsNullOrWhiteSpace(value))
            {
                throw new ArgumentException($"{optionName} requires a value.");
            }
            return true;
        }

        value = null;
        return false;
    }

    private static bool TryReadBooleanOption(
        string argument,
        string optionName,
        string[] args,
        ref int index,
        out bool value)
    {
        if (argument.Equals(optionName, StringComparison.OrdinalIgnoreCase))
        {
            if (index + 1 < args.Length &&
                !string.IsNullOrWhiteSpace(args[index + 1]) &&
                !args[index + 1].StartsWith("--", StringComparison.Ordinal))
            {
                index++;
                value = ParseBoolean(args[index], optionName);
                return true;
            }

            value = true;
            return true;
        }

        string prefix = optionName + "=";
        if (argument.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
        {
            string rawValue = argument.Substring(prefix.Length);
            if (string.IsNullOrWhiteSpace(rawValue))
            {
                throw new ArgumentException($"{optionName} requires true/false when '=' is used.");
            }

            value = ParseBoolean(rawValue, optionName);
            return true;
        }

        value = false;
        return false;
    }

    private static bool ParseBoolean(string value, string flag)
    {
        if (value.Equals("true", StringComparison.OrdinalIgnoreCase) ||
            value.Equals("on", StringComparison.OrdinalIgnoreCase) ||
            value.Equals("yes", StringComparison.OrdinalIgnoreCase) ||
            value == "1")
        {
            return true;
        }
        if (value.Equals("false", StringComparison.OrdinalIgnoreCase) ||
            value.Equals("off", StringComparison.OrdinalIgnoreCase) ||
            value.Equals("no", StringComparison.OrdinalIgnoreCase) ||
            value == "0")
        {
            return false;
        }

        throw new ArgumentException($"{flag} value '{value}' must be true/false, on/off, yes/no, or 1/0.");
    }

    private static float ParseFloat(string value, string flag)
    {
        float parsed;
        if (!float.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out parsed))
        {
            throw new ArgumentException($"{flag} value '{value}' is not a valid number.");
        }
        return parsed;
    }

    private static int ParseInt(string value, string flag)
    {
        int parsed;
        if (!int.TryParse(value, NumberStyles.Integer, CultureInfo.InvariantCulture, out parsed))
        {
            throw new ArgumentException($"{flag} value '{value}' is not a valid whole number.");
        }
        return parsed;
    }

    private static RlOneVsOneMatchupMode ParseMatchupMode(string value)
    {
        if (value.Equals("fixed", StringComparison.OrdinalIgnoreCase))
        {
            return RlOneVsOneMatchupMode.Fixed;
        }
        if (value.Equals("sampled", StringComparison.OrdinalIgnoreCase))
        {
            return RlOneVsOneMatchupMode.Sampled;
        }
        throw new ArgumentException($"{MatchupModeFlag} value '{value}' must be 'fixed' or 'sampled'.");
    }

    private static void ReplaceShipTypes(List<ConfigData.ShipTypes> destination, string value, string flag)
    {
        destination.Clear();
        string[] tokens = value.Split(',');
        for (int i = 0; i < tokens.Length; i++)
        {
            string token = tokens[i].Trim();
            if (token.Length == 0)
            {
                throw new ArgumentException($"{flag} contains an empty ship type.");
            }

            ConfigData.ShipTypes parsed;
            if (!TryParseShipType(token, out parsed))
            {
                throw new ArgumentException($"{flag} contains unknown ship type '{token}'.");
            }
            destination.Add(parsed);
        }
        if (destination.Count == 0)
        {
            throw new ArgumentException($"{flag} requires at least one ship type.");
        }
    }

    private static void ReplaceShipTypes(List<ConfigData.ShipTypes> destination, IReadOnlyList<ConfigData.ShipTypes> source)
    {
        destination.Clear();
        for (int i = 0; i < source.Count; i++)
        {
            destination.Add(source[i]);
        }
    }

    private static bool TryParseShipType(string value, out ConfigData.ShipTypes shipType)
    {
        string normalized = NormalizeShipTypeName(value);
        string[] names = Enum.GetNames(typeof(ConfigData.ShipTypes));
        for (int i = 0; i < names.Length; i++)
        {
            if (!NormalizeShipTypeName(names[i]).Equals(normalized, StringComparison.OrdinalIgnoreCase))
            {
                continue;
            }
            shipType = (ConfigData.ShipTypes)Enum.Parse(typeof(ConfigData.ShipTypes), names[i]);
            return true;
        }
        shipType = default(ConfigData.ShipTypes);
        return false;
    }

    private static string NormalizeShipTypeName(string value)
    {
        return value.Replace("-", string.Empty).Replace("_", string.Empty).Replace(" ", string.Empty);
    }

    private static string JoinShipTypes(List<ConfigData.ShipTypes> shipTypes)
    {
        StringBuilder builder = new StringBuilder();
        for (int i = 0; i < shipTypes.Count; i++)
        {
            if (i > 0)
            {
                builder.Append(',');
            }
            builder.Append(shipTypes[i]);
        }
        return builder.ToString();
    }

    private static string FormatFloat(float value)
    {
        return value.ToString("0.###", CultureInfo.InvariantCulture);
    }
}
