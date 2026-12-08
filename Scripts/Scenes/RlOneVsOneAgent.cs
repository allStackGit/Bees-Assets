using Assets.Scripts;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels;
using System.Collections;
using System.Collections.Generic;
using Unity.MLAgents;
using Unity.MLAgents.Actuators;
using Unity.MLAgents.Policies;
using Unity.MLAgents.Sensors;
using UnityEngine;

/// <summary>
/// Fixed-shape shared combat policy adapter. Curriculum changes fill or clear reserved observation
/// and action slots instead of changing the neural-network contract.
/// </summary>
internal sealed class RlOneVsOneAgent : Agent
{
    internal const string BehaviorName = "BeesRL1v1";
    internal const int DecisionPeriod = RlOneVsOneTrainingOptions.DefaultDecisionPeriod;

    internal const int ShipTypeObservationSize = RlCombatPerception.ShipTypeObservationSize;
    internal const int WeaponTypeObservationSize = RlCombatPerception.WeaponTypeObservationSize;
    internal const int MapObjectTypeBitCount = RlCombatPerception.MapObjectTypeBitCount;
    internal const int MaxObservedAllies = RlCombatPerception.MaxObservedAllies;
    internal const int MaxObservedEnemies = RlCombatPerception.MaxObservedEnemies;
    internal const int MaxObservedMiningAsteroids = RlCombatPerception.MaxObservedMiningAsteroids;
    internal const int MaxObservedMapObjects = RlCombatPerception.MaxObservedMapObjects;
    internal const int MaxObservedCollisionAsteroids = RlCombatPerception.MaxObservedCollisionAsteroids;
    internal const int MaxObservedEnemyWeaponMounts = RlCombatPerception.MaxObservedEnemyWeaponMounts;
    internal const int NavigationGridSize = RlCombatPerception.NavigationGridSize;
    internal const int NavigationGridCellCount = RlCombatPerception.NavigationGridCellCount;
    internal const int ExplorationGridSize = RlCombatPerception.ExplorationGridSize;
    internal const int ExplorationGridCellCount = RlCombatPerception.ExplorationGridCellCount;
    internal const int MaxWeaponSlots = RlCombatPerception.MaxWeaponSlots;
    internal const int SelfObservationSize = RlCombatPerception.SelfObservationSize;
    internal const int CapabilityObservationSize = RlCombatPerception.CapabilityObservationSize;
    internal const int ParentCarrierObservationSize = RlCombatPerception.ParentCarrierObservationSize;
    internal const int EntityObservationSize = RlCombatPerception.EntityObservationSize;
    internal const int AllyObservationSize = RlCombatPerception.AllyObservationSize;
    internal const int CommunicationObservationSize = RlCombatPerception.CommunicationObservationSize;
    internal const int WeaponObservationSize = RlCombatPerception.SelfWeaponObservationSize;
    internal const int EnemyWeaponMountObservationSize = RlCombatPerception.EnemyWeaponMountObservationSize;
    internal const int MiningAsteroidObservationSize = RlCombatPerception.MiningAsteroidObservationSize;
    internal const int MapObjectObservationSize = RlCombatPerception.MapObjectObservationSize;
    internal const int CollisionAsteroidObservationSize = RlCombatPerception.CollisionAsteroidObservationSize;
    internal const int ObjectiveObservationSize = RlCombatPerception.ObjectiveObservationSize;
    internal const int ObservationSize = RlCombatPerception.ObservationSize + 2 + RlPolicySchema.ReservedObservationCount;

    // Movement occupies the first two continuous actions. Every authored weapon slot then gets its
    // own aim x/y pair and its own fire branch so all turrets can be aimed/fired independently in
    // the same policy decision. The capability branch remains primitive: it acts at CURRENT location.
    internal const int MovementContinuousActionCount = 2;
    internal const int WeaponAimContinuousActionsPerSlot = 1;
    internal const int WeaponAimContinuousActionStart = MovementContinuousActionCount;
    internal const int CommunicationContinuousActionCount = 4;
    internal const int CommunicationContinuousActionStart = MovementContinuousActionCount + MaxWeaponSlots * WeaponAimContinuousActionsPerSlot;
    internal const int ContinuousActionCount = CommunicationContinuousActionStart + CommunicationContinuousActionCount;
    internal const int WeaponFireBranchStart = 0;
    internal const int WeaponFireBranchCount = MaxWeaponSlots;
    internal const int WeaponFireBranchSize = 2;
    internal const int CeaseWeaponAction = 0;
    internal const int FireWeaponAction = 1;
    internal const int WeaponAimChangeBranchStart = WeaponFireBranchStart + WeaponFireBranchCount;
    internal const int RetainAimAction = 0;
    internal const int ChangeAimAction = 1;
    internal const int SpecialActionBranch = WeaponAimChangeBranchStart + MaxWeaponSlots;
    internal const int DiscreteBranchCount = SpecialActionBranch + 1;
    internal const int NoSpecialAction = 0;
    internal const int ShipSpecialAction = 1;
    internal const int MiningAction = 2;
    internal const int HealingAction = 3;
    internal const int WarpAction = 4;
    internal const int SpecialActionBranchSize = 5;

    internal const float MovementDeadZone = 0.2f;
    internal const float AimDeadZone = 0.1f;
    private const float MiningActionIntervalSeconds = 5f;
    private const float HealingActionIntervalSeconds = 1f;
    private const int HealingPerSuccessfulAction = 50;

    private static readonly List<RlOneVsOneAgent> Instances = new List<RlOneVsOneAgent>();
    private static readonly Dictionary<Level, List<RlOneVsOneAgent>> ArenaInstances =
        new Dictionary<Level, List<RlOneVsOneAgent>>();
    private static readonly Dictionary<Ship, RlOneVsOneAgent> ShipControllers =
        new Dictionary<Ship, RlOneVsOneAgent>();
    private static readonly Dictionary<Ship, Vector4> ShipCommunications = new Dictionary<Ship, Vector4>();
    private static readonly Dictionary<Level, Dictionary<int, int>> AgentCounts =
        new Dictionary<Level, Dictionary<int, int>>();
    private static readonly Dictionary<Level, Dictionary<int, SimpleMultiAgentGroup>> AgentGroups =
        new Dictionary<Level, Dictionary<int, SimpleMultiAgentGroup>>();
    // Negotiated only by the full-return WAN collector. On this wire, groupReward
    // is the team's cumulative real reward at the instant an observation is sent.
    // The collector converts it back to per-transition rewards before ML-Agents.
    private static readonly bool FullTeamReturns = System.Array.IndexOf(
        System.Environment.GetCommandLineArgs(), "--bees-full-team-returns") >= 0;
    private static readonly Dictionary<SimpleMultiAgentGroup, float> FullTeamRewardTotals =
        new Dictionary<SimpleMultiAgentGroup, float>();
    private const string FullTeamReturnEndPrefix = "Bees/FullTeamReturns/End/";

    private static bool _invalidEnvironmentReported;
    private static int _lastProvisionFrame = -1;

    private Stage _stage;
    private Level _level;
    private bool _instanceRegistered;
    private Level _indexedArena;
    private Ship _ship;
    private int _side;
    private int _teamId;
    private int _decisionCounter;
    private int _lastRewardedEpisode;
    private bool _hasBoundShip;
    private bool _hasParticipatedThisEpisode;
    private bool _endingShipTrajectory;
    private long _boundRuntimeShipId;
    private SimpleMultiAgentGroup _agentGroup;
    private float _nextMiningActionTime;
    private float _nextHealingActionTime;
    private readonly Vector2[] _weaponAimDirections = new Vector2[MaxWeaponSlots];
    private readonly RlCombatPerception _perception = new RlCombatPerception();

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void InstallForDedicatedTrainingScene()
    {
        if (!RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime)
        {
            return;
        }

        Stage stage = Object.FindFirstObjectByType<Stage>();
        if (stage == null)
        {
            Debug.LogError("RL combat policy adapter could not find the training Stage.");
            return;
        }

        // Owned arenas install synchronously at the end of Stage setup.
        // The real-time observer retains its ordinary Unity coroutine.
        if (RlOneVsOneTrainingBootstrap.ObserveRealtimeRequested)
            stage.StartCoroutine(InstallWhenStageIsReady(stage));
    }

    private static IEnumerator InstallWhenStageIsReady(Stage stage)
    {
        while (stage != null && (!stage.IsFinalized || ConfigData.Configuration == null))
        {
            yield return null;
        }

        if (stage == null || !RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime)
        {
            yield break;
        }
        InstallForStage(stage);
    }

    internal static void InstallForStage(Stage stage)
    {
        if (Instances.Count != 0 || stage.GetComponentsInChildren<RlOneVsOneAgent>(true).Length > 0)
            return;

        if (RlOneVsOneMultiArenaBootstrap.UsesOwnedArenas(stage))
        {
            Debug.Log("[Bees training] Initializing Academy for owned arenas.");
            if (!Academy.Instance.IsCommunicatorOn)
                throw new System.InvalidOperationException("Independent arenas require the remote communicator.");
            Academy.Instance.AutomaticSteppingEnabled = false;
            Debug.Log("[Bees training] Academy ready; creating policy agents.");
        }

        RlPolicySchema.ValidateOrThrow();
        AgentCounts.Clear();
        ShipControllers.Clear();
        ShipCommunications.Clear();
        DisposeAgentGroups();
        _lastProvisionFrame = -1;
        _invalidEnvironmentReported = false;

        IReadOnlyList<Level> levels = stage.Levels;
        for (int levelIndex = 0; levelIndex < levels.Count; levelIndex++)
        {
            Level level = levels[levelIndex];
            if (level == null)
            {
                continue;
            }

            int initialSlots = RlOneVsOneTrainingBootstrap.OptionsFor(level).ShipsPerSide;
            for (int slot = 0; slot < initialSlots; slot++)
            {
                CreateAgent(stage, level, ConfigData.Configuration.BeeSide, 0, $"Arena {levelIndex} Bee Team 0 Slot {slot}");
                CreateAgent(stage, level, ConfigData.Configuration.BeeSide, 1, $"Arena {levelIndex} Bee Team 1 Slot {slot}");
                CreateAgent(stage, level, ConfigData.Configuration.HumanSide, 0, $"Arena {levelIndex} Human Team 0 Slot {slot}");
                CreateAgent(stage, level, ConfigData.Configuration.HumanSide, 1, $"Arena {levelIndex} Human Team 1 Slot {slot}");
                if (RlOneVsOneTrainingBootstrap.UsesHistoricalControllerSlots)
                {
                    for (int team = 2; team <= 3; team++)
                    {
                        CreateAgent(stage, level, ConfigData.Configuration.BeeSide, team, $"Arena {levelIndex} Bee Historical Team {team} Slot {slot}");
                        CreateAgent(stage, level, ConfigData.Configuration.HumanSide, team, $"Arena {levelIndex} Human Historical Team {team} Slot {slot}");
                    }
                }
            }
        }

        // The stock communicator announces a behavior spec only when that
        // role first requests a real decision. Prove the new role ABI at reset
        // independently of which matchup happened to be sampled first.
        Academy.Instance.StatsRecorder.Add("Bees/Runtime/ArenasPerProcess", levels.Count);
        double? hybridRatio = RlOneVsOneTrainingBootstrap.CurrentHybridSelfPlayLatestRatio;
        if (hybridRatio.HasValue)
        {
            Academy.Instance.StatsRecorder.Add("Bees/HybridSelfPlay/RoleABI", (float)hybridRatio.Value);
            if (RlOneVsOneTrainingBootstrap.HasCurriculumSelfPlayOverrides)
            {
                Academy.Instance.StatsRecorder.Add("Bees/HybridSelfPlay/CurriculumABI", 1f);
            }
        }

        Debug.Log($"RL policy ABI v{RlPolicySchema.Version} {RlPolicySchema.Signature} " +
                  $"observations={ObservationSize} continuous_actions={ContinuousActionCount} " +
                  $"weapon_fire_branches={WeaponFireBranchCount}x{WeaponFireBranchSize} " +
                  $"special_branch={SpecialActionBranchSize} " +
                  $"allies={MaxObservedAllies} enemies={MaxObservedEnemies} " +
                  $"moving_asteroids={MaxObservedCollisionAsteroids} mining_asteroids={MaxObservedMiningAsteroids} " +
                  $"map_objects={MaxObservedMapObjects} navigation_grid={NavigationGridSize}x{NavigationGridSize} " +
                  $"exploration_grid={ExplorationGridSize}x{ExplorationGridSize} " +
                  $"weapon_slots={MaxWeaponSlots} enemy_weapon_mounts={MaxObservedEnemyWeaponMounts} " +
                  $"objective_channels={ObjectiveObservationSize} spawned_ship_control=dynamic " +
                  $"arenas={levels.Count}");
        RlOneVsOneMultiArenaBootstrap.StartOwnedScheduler(stage);
    }

    private static int AgentCountKey(int side, int teamId)
    {
        return side * 4 + teamId;
    }

    private static Dictionary<int, int> GetAgentCounts(Level level, bool create)
    {
        if (level == null)
        {
            return null;
        }
        if (!AgentCounts.TryGetValue(level, out Dictionary<int, int> counts) && create)
        {
            counts = new Dictionary<int, int>();
            AgentCounts[level] = counts;
        }
        return counts;
    }

    private static void IncrementAgentCount(Level level, int side, int teamId)
    {
        Dictionary<int, int> counts = GetAgentCounts(level, true);
        int key = AgentCountKey(side, teamId);
        counts.TryGetValue(key, out int count);
        counts[key] = count + 1;
    }

    private static void DecrementAgentCount(Level level, int side, int teamId)
    {
        Dictionary<int, int> counts = GetAgentCounts(level, false);
        if (counts == null)
        {
            return;
        }
        int key = AgentCountKey(side, teamId);
        if (!counts.TryGetValue(key, out int count))
        {
            return;
        }
        if (count <= 1)
        {
            counts.Remove(key);
            if (counts.Count == 0)
            {
                AgentCounts.Remove(level);
            }
        }
        else
        {
            counts[key] = count - 1;
        }
    }

    private static int GetAgentCount(Level level, int side, int teamId)
    {
        Dictionary<int, int> counts = GetAgentCounts(level, false);
        if (counts == null)
        {
            return 0;
        }
        counts.TryGetValue(AgentCountKey(side, teamId), out int count);
        return count;
    }

    private static SimpleMultiAgentGroup GetAgentGroup(Level level, int side, int teamId, bool create)
    {
        if (level == null)
        {
            return null;
        }

        if (!AgentGroups.TryGetValue(level, out Dictionary<int, SimpleMultiAgentGroup> groups))
        {
            if (!create)
            {
                return null;
            }
            groups = new Dictionary<int, SimpleMultiAgentGroup>();
            AgentGroups[level] = groups;
        }

        int key = AgentCountKey(side, teamId);
        if (!groups.TryGetValue(key, out SimpleMultiAgentGroup group) && create)
        {
            group = new SimpleMultiAgentGroup();
            groups[key] = group;
            if (FullTeamReturns)
            {
                FullTeamRewardTotals[group] = 0f;
            }
        }
        return group;
    }

    private static void DisposeAgentGroups()
    {
        foreach (Dictionary<int, SimpleMultiAgentGroup> groups in AgentGroups.Values)
        {
            foreach (SimpleMultiAgentGroup group in groups.Values)
            {
                group?.Dispose();
            }
        }
        AgentGroups.Clear();
        FullTeamRewardTotals.Clear();
        for (int i = 0; i < Instances.Count; i++)
        {
            if (Instances[i] != null)
            {
                Instances[i]._agentGroup = null;
            }
        }
    }

    private static void ReleaseAgentGroup(Level level, int side, int teamId)
    {
        if (level == null ||
            !AgentGroups.TryGetValue(level, out Dictionary<int, SimpleMultiAgentGroup> groups))
        {
            return;
        }

        int key = AgentCountKey(side, teamId);
        if (groups.TryGetValue(key, out SimpleMultiAgentGroup group))
        {
            FullTeamRewardTotals.Remove(group);
            group?.Dispose();
            groups.Remove(key);
        }
        if (groups.Count == 0)
        {
            AgentGroups.Remove(level);
        }

        for (int i = 0; i < Instances.Count; i++)
        {
            RlOneVsOneAgent agent = Instances[i];
            if (agent != null && agent._level == level &&
                agent._side == side && agent._teamId == teamId)
            {
                agent._agentGroup = null;
            }
        }
    }

    internal static int[] CreateDiscreteBranchSizes()
    {
        int[] branchSizes = new int[DiscreteBranchCount];
        for (int slot = 0; slot < WeaponFireBranchCount; slot++)
        {
            branchSizes[WeaponFireBranchStart + slot] = WeaponFireBranchSize;
            branchSizes[WeaponAimChangeBranchStart + slot] = 2;
        }
        branchSizes[SpecialActionBranch] = SpecialActionBranchSize;
        return branchSizes;
    }

    private static void CreateAgent(Stage stage, Level level, int side, int teamId, string label)
    {
        GameObject obj = new GameObject($"RL Combat Agent - {label}");
        Level.AttachArenaObject(obj.transform, level != null ? level.transform : stage.transform, false);

        BehaviorParameters behavior = obj.AddComponent<BehaviorParameters>();
        behavior.BehaviorName = BehaviorName;
        behavior.TeamId = teamId;
        behavior.BrainParameters.VectorObservationSize = ObservationSize;
        behavior.BrainParameters.NumStackedVectorObservations = 1;
        behavior.BrainParameters.ActionSpec = new ActionSpec(
            ContinuousActionCount,
            CreateDiscreteBranchSizes());

        RlOneVsOneAgent agent = obj.AddComponent<RlOneVsOneAgent>();
        agent._stage = stage;
        agent._level = level;
        agent._side = side;
        agent._teamId = teamId;
        agent.IndexArenaInstance();
        IncrementAgentCount(level, side, teamId);
    }

    private static void ProvisionAgentsForSpawnedShips(Stage stage)
    {
        if (stage == null || ConfigData.Configuration == null ||
            Time.frameCount == _lastProvisionFrame)
        {
            return;
        }

        _lastProvisionFrame = Time.frameCount;
        IReadOnlyList<Level> levels = stage.Levels;
        for (int levelIndex = 0; levelIndex < levels.Count; levelIndex++)
        {
            Level level = levels[levelIndex];
            if (level != null && !level.HasOwnedSimulationClock)
                ProvisionArenaAgents(stage, level, Time.frameCount);
        }
    }

    private static void ProvisionArenaAgents(Stage stage, Level level, int tick)
    {
        if (level.State == null || ConfigData.Configuration == null)
            return;

        var options = RlOneVsOneTrainingBootstrap.OptionsFor(level);
        if (tick % options.DecisionPeriod != 0)
            return;
        int beeSide = ConfigData.Configuration.BeeSide;
        int humanSide = ConfigData.Configuration.HumanSide;
        int beeRequired = Mathf.Max(options.ShipsPerSide, CountPolicyControlledShips(level, beeSide));
        int humanRequired = Mathf.Max(options.ShipsPerSide, CountPolicyControlledShips(level, humanSide));
        EnsureAgentCount(stage, level, beeSide, 0, beeRequired);
        EnsureAgentCount(stage, level, beeSide, 1, beeRequired);
        EnsureAgentCount(stage, level, humanSide, 0, humanRequired);
        EnsureAgentCount(stage, level, humanSide, 1, humanRequired);
        if (RlOneVsOneTrainingBootstrap.UsesHistoricalControllerSlots)
        {
            for (int team = 2; team <= 3; team++)
            {
                EnsureAgentCount(stage, level, beeSide, team, beeRequired);
                EnsureAgentCount(stage, level, humanSide, team, humanRequired);
            }
        }
    }

    private static int CountPolicyControlledShips(Level level, int side)
    {
        int count = 0;
        List<Ship> ships = level.State.GetShips(side);
        for (int i = 0; i < ships.Count; i++)
        {
            if (RequiresPolicyControl(ships[i]))
            {
                count++;
            }
        }
        return count;
    }

    internal static bool RequiresPolicyControl(Ship ship)
    {
        // Beacons are passive Hive Mind vision sources. They contribute shared environmental
        // knowledge but must never consume their own policy trajectory.
        return ship != null && !(ship is Beacon) && !ship.IsDead &&
               (ship.IsMobile || ship.HasWeapons || HasSpecialAction(ship) ||
                CanUseMiningAction(ship) || CanUseHealingAction(ship) || CanUseWarpAction(ship));
    }

    private static void EnsureAgentCount(Stage stage, Level level, int side, int teamId, int required)
    {
        int existing = GetAgentCount(level, side, teamId);
        for (int slot = existing; slot < required; slot++)
        {
            CreateAgent(stage, level, side, teamId, $"Dynamic Arena {level.GetEntityId()} Side {side} Team {teamId} Slot {slot}");
        }
    }

    private void RegisterWithMultiAgentGroup()
    {
        if (_agentGroup != null || _level == null || _side == 0)
        {
            return;
        }

        _agentGroup = GetAgentGroup(_level, _side, _teamId, true);
        _agentGroup?.RegisterAgent(this);
    }

    private void IndexArenaInstance()
    {
        // AddComponent may initialize the Agent before CreateAgent assigns
        // its arena. Both paths call this method; register exactly once.
        if (!_instanceRegistered || _level == null || !ReferenceEquals(_indexedArena, null))
            return;
        if (!ArenaInstances.TryGetValue(_level, out var agents))
        {
            agents = new List<RlOneVsOneAgent>();
            ArenaInstances.Add(_level, agents);
        }
        agents.Add(this);
        _indexedArena = _level;
    }

    public override void Initialize()
    {
        ResetWeaponAimDirections();
        Instances.Add(this);
        _instanceRegistered = true;
        IndexArenaInstance();
        if (FullTeamReturns)
        {
            // One ledger per actual group, including periods with no living policy ship.
            RlOneVsOneEpisodeCoordinator.TsvRewardOccurred -= RecordFullTeamReward;
            RlOneVsOneEpisodeCoordinator.TsvRewardOccurred += RecordFullTeamReward;
            RlOneVsOneEpisodeCoordinator.EconomicRewardOccurred -= RecordFullTeamReward;
            RlOneVsOneEpisodeCoordinator.EconomicRewardOccurred += RecordFullTeamReward;
            RlOneVsOneEpisodeCoordinator.EpisodeEnded -= FinishFullTeamReturns;
            RlOneVsOneEpisodeCoordinator.EpisodeEnded += FinishFullTeamReturns;
        }
        RlOneVsOneEpisodeCoordinator.TsvRewardOccurred += HandleTsvRewardOccurred;
        RlOneVsOneEpisodeCoordinator.EconomicRewardOccurred += HandleEconomicRewardOccurred;
        RlOneVsOneEpisodeCoordinator.EpisodeEnded += HandleEpisodeEnded;
    }

    protected override void OnDisable()
    {
        Instances.Remove(this);
        _instanceRegistered = false;
        // Unity's destroyed-object null comparison must not suppress removal.
        if (!ReferenceEquals(_indexedArena, null))
        {
            if (ArenaInstances.TryGetValue(_indexedArena, out var agents))
            {
                agents.Remove(this);
                if (agents.Count == 0)
                    ArenaInstances.Remove(_indexedArena);
            }
            _indexedArena = null;
        }
        RlOneVsOneEpisodeCoordinator.TsvRewardOccurred -= HandleTsvRewardOccurred;
        RlOneVsOneEpisodeCoordinator.EconomicRewardOccurred -= HandleEconomicRewardOccurred;
        RlOneVsOneEpisodeCoordinator.EpisodeEnded -= HandleEpisodeEnded;
        if (_agentGroup != null)
        {
            _agentGroup.UnregisterAgent(this);
            _agentGroup = null;
        }
        ReleaseShip();
        if (_side != 0)
        {
            DecrementAgentCount(_level, _side, _teamId);
        }
        base.OnDisable();
    }

    public override void OnEpisodeBegin()
    {
        ReleaseShip();
        _hasBoundShip = false;
        _hasParticipatedThisEpisode = false;
        _boundRuntimeShipId = 0;
        _decisionCounter = 0;
        _nextMiningActionTime = 0f;
        _nextHealingActionTime = 0f;
        ResetWeaponAimDirections();
    }

    private void ResetWeaponAimDirections()
    {
        // Never replace a randomized physical turret heading with policy-frame up.
        // Binding the ship initializes each slot from its own actual turret facing.
        for (int slot = 0; slot < _weaponAimDirections.Length; slot++)
        {
            _weaponAimDirections[slot] = Vector2.zero;
        }
    }

    private bool IsEpisodeConcluding =>
        _level != null && _level.State != null && _level.State.GameOver;

    private void FixedUpdate()
    {
        if (_level != null && _level.HasOwnedSimulationClock)
            return;
        using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.AgentFixedUpdate);
        ProvisionAgentsForSpawnedShips(_stage);
        if (AdvanceDecisionCounter())
            RequestDecision();
    }

    private bool AdvanceDecisionCounter()
    {
        if (_stage == null || !_stage.IsTrainingNueralNetwork || IsEpisodeConcluding ||
            !IsCurrentController() || !TryBindShip())
            return false;

        _decisionCounter++;
        if (_decisionCounter < RlOneVsOneTrainingBootstrap.OptionsFor(_level).DecisionPeriod)
            return false;
        _decisionCounter = 0;
        RefreshFullTeamReward();
        return true;
    }

    // The asynchronous arena transport must publish only these decisions,
    // not call RequestDecision (which enters the process-global Academy).
    // Call exactly once per owned fixed-step boundary.
    internal static void CollectOwnedArenaDecisions(Level level, List<RlOneVsOneAgent> decisions)
    {
        if (level == null || !level.HasOwnedSimulationClock)
            throw new System.InvalidOperationException("Decision collection requires an owned arena.");
        using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.AgentFixedUpdate);
        decisions.Clear();
        ProvisionArenaAgents(level.Stage, level, level.SimulationFixedUpdates);
        if (!ArenaInstances.TryGetValue(level, out var agents))
            return;
        for (int i = 0; i < agents.Count; i++)
        {
            var agent = agents[i];
            if (agent == null || agent._level != level || !agent.isActiveAndEnabled)
                continue;
            RlMlAgentsArenaExchange.IncrementAgentStep(agent);
            if (agent.AdvanceDecisionCounter())
                decisions.Add(agent);
        }
    }

    public override void CollectObservations(VectorSensor sensor)
    {
        using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.Observations);
        RlCombatPerception.BeginPolicyObservation(sensor);
        if (_endingShipTrajectory || IsEpisodeConcluding || !IsCurrentController() || !TryBindShip())
        {
            AddInactivePolicyObservations(sensor);
            return;
        }

        int frameQuarterTurns = RlPolicyCoordinateFrame.GetQuarterTurns(_ship.Level, _teamId);
        CollectPolicyObservations(_perception, _ship, _side, sensor, frameQuarterTurns, _teamId);
    }

    private void AddInactivePolicyObservations(VectorSensor sensor)
    {
        // Individual MA-POCA members can terminate while their teammates continue. ML-Agents
        // bootstraps those partial-group trajectories from the terminal observation, so preserve
        // the faction discriminator even though all unavailable ship state is zero.
        AddZeroObservations(sensor, RlPolicySchema.FactionObservationIndex);
        float faction = ConfigData.Configuration == null ? 0f :
            _side == ConfigData.Configuration.BeeSide ? 1f :
            _side == ConfigData.Configuration.HumanSide ? -1f : 0f;
        sensor.AddObservation(faction);
        AddZeroObservations(
            sensor,
            ObservationSize - RlPolicySchema.FactionObservationIndex - 1);
    }

    public override void WriteDiscreteActionMask(IDiscreteActionMask actionMask)
    {
        using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.ActionMask);
        bool canControl = !IsEpisodeConcluding && IsCurrentController() && TryBindShip();
        for (int slot = 0; slot < MaxWeaponSlots; slot++)
        {
            bool enabled = canControl && HasTurretForSlot(slot);
            actionMask.SetActionEnabled(WeaponFireBranchStart + slot, FireWeaponAction, enabled);
            actionMask.SetActionEnabled(WeaponAimChangeBranchStart + slot, ChangeAimAction,
                enabled && HasIndependentAim(_ship, slot));
        }

        actionMask.SetActionEnabled(SpecialActionBranch, ShipSpecialAction,
            canControl && CanUseShipSpecialAction(_ship));
        actionMask.SetActionEnabled(SpecialActionBranch, MiningAction,
            canControl && CanApplyMiningActionNow());
        actionMask.SetActionEnabled(SpecialActionBranch, HealingAction,
            canControl && CanApplyHealingActionNow());
        actionMask.SetActionEnabled(SpecialActionBranch, WarpAction,
            canControl && CanApplyWarpActionNow());

    }

    public override void OnActionReceived(ActionBuffers actions)
    {
        using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.Actions);
        if (IsEpisodeConcluding || !IsCurrentController() || !TryBindShip())
        {
            return;
        }

        int frameQuarterTurns = RlPolicyCoordinateFrame.GetQuarterTurns(_ship.Level, _teamId);
        var continuous = actions.ContinuousActions;
        bool movementDisabled = RlOneVsOneTrainingBootstrap.OptionsFor(_level).MovementDisabledForTeam(_teamId);
        if (movementDisabled)
        {
            // Stationary agents still apply every turret aim/fire action.
            _ship.RlMovementDirection = 360;
            _ship.IsRlPolicyControlled = true;
            _ship.Body.linearVelocity = Vector2.zero;
            _ship.IsMoving = false;
        }
        else
        {
            Vector2 policyMovement = new Vector2(continuous[0], continuous[1]);
            ApplyMovementCommand(_ship, RlPolicyCoordinateFrame.PolicyToWorld(policyMovement, frameQuarterTurns));
        }
        SetCommunicationActions(_ship, continuous);

        var discrete = actions.DiscreteActions;
        bool allowWeaponFire = SpecialActionAllowsWeaponFire(discrete[SpecialActionBranch]);
        int freshAimSlotMask = 0;
        for (int slot = 0; slot < MaxWeaponSlots; slot++)
        {
            int aimStart = WeaponAimContinuousActionStart + slot * WeaponAimContinuousActionsPerSlot;
            if (discrete[WeaponAimChangeBranchStart + slot] == ChangeAimAction && HasIndependentAim(_ship, slot))
            {
                freshAimSlotMask |= 1 << slot;
                _weaponAimDirections[slot] = RlPolicyCoordinateFrame.PolicyToWorld(
                    DecodeAimAngle(continuous[aimStart]),
                    frameQuarterTurns);
            }

            bool fire = allowWeaponFire &&
                        discrete[WeaponFireBranchStart + slot] == FireWeaponAction;
            ApplyWeaponCommand(_ship, slot, _weaponAimDirections[slot], fire);
        }

        // Record unfired aiming decisions from both the learning and opponent
        // policies. Distinguish fresh policy outputs from retained aims.
        RlOneVsOneCombatTelemetry.RecordPolicyDecision(
            _ship, _teamId, frameQuarterTurns, _weaponAimDirections, freshAimSlotMask);

        switch (discrete[SpecialActionBranch])
        {
            case ShipSpecialAction:
                ApplySpecialAction();
                break;
            case MiningAction:
                TryApplyMiningAction();
                break;
            case HealingAction:
                TryApplyHealingAction();
                break;
            case WarpAction:
                TryApplyWarpAction();
                break;
        }
    }

    public override void Heuristic(in ActionBuffers actionsOut)
    {
        var continuous = actionsOut.ContinuousActions;
        for (int i = 0; i < ContinuousActionCount; i++)
        {
            continuous[i] = Random.Range(-1f, 1f);
        }
        var discrete = actionsOut.DiscreteActions;
        for (int slot = 0; slot < WeaponFireBranchCount; slot++)
        {
            discrete[WeaponFireBranchStart + slot] = Random.Range(0, WeaponFireBranchSize);
            discrete[WeaponAimChangeBranchStart + slot] = Random.Range(0, 2);
        }
        discrete[SpecialActionBranch] = Random.Range(0, SpecialActionBranchSize);
    }

    internal static void ApplyMovementCommand(Ship ship, Vector2 movement)
    {
        if (ship == null)
        {
            return;
        }
        if (!ship.IsMobile || ship.CannotChangeMovementOrders)
        {
            ship.IsRlPolicyControlled = true;
            return;
        }

        if (movement.sqrMagnitude < MovementDeadZone * MovementDeadZone)
        {
            ship.RlMovementDirection = 360;
        }
        else
        {
            Vector2 point = ship.GetPosition() + movement.normalized;
            int direction = Mathf.RoundToInt(ship.GetDegreesTowardsPoint(point));
            ship.RlMovementDirection = ((direction % 360) + 360) % 360;
        }
        ship.IsRlPolicyControlled = true;
    }

    // Angles are one full turn over [-1,1]. Opposite endpoints are identical.
    internal static Vector2 DecodeAimAngle(float angle)
    {
        float radians = angle * Mathf.PI;
        return new Vector2(Mathf.Cos(radians), Mathf.Sin(radians));
    }

    internal static float EncodeAimAngle(Vector2 direction)
    {
        return Mathf.Atan2(direction.y, direction.x) / Mathf.PI;
    }

    internal static void ApplyWeaponCommand(Ship ship, int slot, Vector2 aimDirection, bool fire)
    {
        if (ship == null || ship.Weapons == null || slot < 0 || slot >= MaxWeaponSlots || slot >= ship.Weapons.Count)
        {
            return;
        }

        if (!(ship.Weapons[slot] is Turret turret))
        {
            return;
        }

        turret.SetRlDirectionControl(aimDirection, fire);
    }

    internal static bool HasIndependentAim(Ship ship, int slot)
    {
        return ship != null && ship.Weapons != null && slot >= 0 && slot < MaxWeaponSlots &&
               slot < ship.Weapons.Count && ship.Weapons[slot] is Turret turret && turret.SupportsIndependentRlAim;
    }

    private bool HasTurretForSlot(int slot)
    {
        return _ship != null && _ship.Weapons != null && slot >= 0 && slot < MaxWeaponSlots &&
               slot < _ship.Weapons.Count && _ship.Weapons[slot] is Turret;
    }

    internal static bool SpecialActionAllowsWeaponFire(int specialAction)
    {
        return specialAction != HealingAction;
    }

    private void ApplySpecialAction()
    {
        if (_ship is YellowJacket yellowJacket)
        {
            yellowJacket.TryToDetonate();
        }
        else if (_ship is Striker striker)
        {
            striker.TryToDropBombs();
        }
        else if (_ship is FireBarge fireBarge)
        {
            fireBarge.Detonate();
        }
        else if (_ship is Barge barge && barge.IsRlChargeReady)
        {
            barge.BeginCharge(FindNearestVisibleEnemy());
        }
        else if (_ship is Scout scout)
        {
            scout.DropBeacon();
        }
    }

    internal static bool CanUseShipSpecialAction(Ship ship)
    {
        if (ship == null || ship.IsDead)
        {
            return false;
        }
        if (ship is YellowJacket || ship is FireBarge)
        {
            return true;
        }
        if (ship is Striker striker)
        {
            return striker.IsBombReady;
        }
        if (ship is Barge barge)
        {
            return barge.IsRlChargeReady;
        }
        if (ship is Scout scout)
        {
            return scout.IsBeaconReady;
        }
        return false;
    }

    internal static bool CanUseMiningAction(Ship ship)
    {
        return ship != null && !ship.IsDead &&
               (ship.ShipType == ConfigData.ShipTypes.Factory ||
                ship.ShipType == ConfigData.ShipTypes.CarpenterBee);
    }

    internal static bool CanUseHealingAction(Ship ship)
    {
        if (ship == null || ship.IsDead || ConfigData.Configuration == null ||
            ship.Side != ConfigData.Configuration.BeeSide)
        {
            return false;
        }

        if (!ConfigData.ShipSizes.TryGetValue(ship.ShipType, out Vector2Int shipSize) ||
            !ConfigData.ShipSizes.TryGetValue(ConfigData.ShipTypes.Beehive, out Vector2Int beehiveSize))
        {
            return false;
        }

        return shipSize.x < beehiveSize.x && shipSize.y < beehiveSize.y;
    }

    internal static bool CanUseWarpAction(Ship ship)
    {
        return ship != null && !ship.IsDead && ConfigData.Configuration != null &&
               ship.Side == ConfigData.Configuration.HumanSide &&
               ship.ShipType != ConfigData.ShipTypes.WarpGate;
    }

    private float ArenaTime => _level != null ? _level.SimulationTime : Time.time;

    private bool CanApplyMiningActionNow()
    {
        return CanUseMiningAction(_ship) &&
               ArenaTime >= _nextMiningActionTime &&
               _ship.Level != null &&
               _ship.Level.State != null &&
               _ship.Collider != null &&
               _ship.FleetShip != null &&
               FindTouchingMiningAsteroid() != null;
    }

    private bool CanApplyHealingActionNow()
    {
        return CanUseHealingAction(_ship) &&
               ArenaTime >= _nextHealingActionTime &&
               _ship.Health < _ship.MaxHealth &&
               _ship.Level != null &&
               _ship.Level.State != null &&
               _ship.Collider != null &&
               _ship.FleetShip != null &&
               FindTouchingBeehive() != null;
    }

    private bool CanApplyWarpActionNow()
    {
        return CanUseWarpAction(_ship) &&
               _ship.Level != null &&
               _ship.Level.State != null &&
               _ship.Collider != null &&
               FindTouchingWarpGate() != null;
    }

    private void TryApplyMiningAction()
    {
        if (!CanUseMiningAction(_ship) || ArenaTime < _nextMiningActionTime ||
            _ship.Level == null || _ship.Level.State == null || _ship.Collider == null || _ship.FleetShip == null)
        {
            return;
        }

        MiningAsteroid asteroid = FindTouchingMiningAsteroid();
        if (asteroid == null)
        {
            return;
        }

        int amountMined = Mathf.Min(ConfigData.MiningRate, asteroid.Health);
        if (amountMined <= 0)
        {
            return;
        }

        _nextMiningActionTime = ArenaTime + MiningActionIntervalSeconds;
        asteroid.Health -= amountMined;
        _ship.FleetShip.MineralsMinedThisLevel += amountMined;
        _ship.Tsv = Utilities.CalculateTsv(_ship);
        RlOneVsOneEpisodeCoordinator.RecordMiningValueUpdated(_ship);
        RlOneVsOneEpisodeDiagnostics.RecordMiningOutcome(
            _ship,
            asteroid,
            amountMined,
            asteroid.Health <= 0);

        if (asteroid.Health <= 0 && !asteroid.IsDead)
        {
            asteroid.Kill(false);
        }
    }

    private MiningAsteroid FindTouchingMiningAsteroid()
    {
        MiningAsteroid selected = null;
        foreach (MiningAsteroid asteroid in _ship.Level.State.MiningAsteroids)
        {
            if (asteroid == null || asteroid.IsDead || asteroid.Collider == null ||
                !_ship.Collider.IsTouching(asteroid.Collider))
            {
                continue;
            }

            if (selected == null || asteroid.Id < selected.Id)
            {
                selected = asteroid;
            }
        }
        return selected;
    }

    private void TryApplyHealingAction()
    {
        if (!CanUseHealingAction(_ship) || ArenaTime < _nextHealingActionTime ||
            _ship.Health >= _ship.MaxHealth || _ship.Level == null || _ship.Level.State == null ||
            _ship.Collider == null || _ship.FleetShip == null)
        {
            return;
        }

        Beehive beehive = FindTouchingBeehive();
        if (beehive == null)
        {
            return;
        }

        int amountHealed = Mathf.Min(HealingPerSuccessfulAction, _ship.MaxHealth - _ship.Health);
        if (amountHealed <= 0)
        {
            return;
        }

        _nextHealingActionTime = ArenaTime + HealingActionIntervalSeconds;
        int oldTsv = _ship.Tsv;
        _ship.Health += amountHealed;
        _ship.Tsv = Utilities.CalculateTsv(_ship);
        _ship.UpdateHealthBar();
        if (_ship.Level.HasPlayer)
        {
            beehive.SpawnHealingCross();
        }
        RewardSuccessfulCapabilityOutcome(_ship.Tsv - oldTsv);
    }

    private Beehive FindTouchingBeehive()
    {
        Beehive selected = null;
        List<Ship> allies = _ship.Level.State.GetShips(_ship.Side);
        for (int i = 0; i < allies.Count; i++)
        {
            if (!(allies[i] is Beehive beehive) || beehive.IsDead || beehive.HealCollider == null ||
                !beehive.HealCollider.IsTouching(_ship.Collider))
            {
                continue;
            }

            if (selected == null || beehive.Id < selected.Id)
            {
                selected = beehive;
            }
        }
        return selected;
    }

    private void TryApplyWarpAction()
    {
        if (!CanUseWarpAction(_ship) || _ship.Level == null || _ship.Level.State == null || _ship.Collider == null)
        {
            return;
        }

        WarpGate warpGate = FindTouchingWarpGate();
        if (warpGate == null)
        {
            return;
        }

        int preservedTsv = Mathf.Max(0, _ship.Tsv);
        RewardSuccessfulCapabilityOutcome(preservedTsv);
        if (warpGate.IsUserControlled && warpGate.EnteringWarpGateSound != null)
        {
            warpGate.EnteringWarpGateSound.Play();
        }
        _ship.EndKill();
    }

    private WarpGate FindTouchingWarpGate()
    {
        WarpGate selected = null;
        List<Ship> allies = _ship.Level.State.GetShips(_ship.Side);
        for (int i = 0; i < allies.Count; i++)
        {
            if (!(allies[i] is WarpGate warpGate) || warpGate.IsDead || warpGate.WarpCollider == null ||
                !warpGate.WarpCollider.IsTouching(_ship.Collider))
            {
                continue;
            }

            if (selected == null || warpGate.Id < selected.Id)
            {
                selected = warpGate;
            }
        }
        return selected;
    }

    private void RewardSuccessfulCapabilityOutcome(int tsvValue)
    {
        if (tsvValue <= 0 || _ship == null || _ship.Level == null || _ship.Level.State == null)
        {
            return;
        }
        RlOneVsOneEpisodeCoordinator.RecordSuccessfulCapabilityOutcome(_ship, tsvValue);
    }

    private bool IsGroupRewardRepresentative(bool requireCurrentController = true)
    {
        if (!_hasParticipatedThisEpisode || _agentGroup == null ||
            (requireCurrentController && !IsCurrentController()))
        {
            return false;
        }

        EntityId entityId = GetEntityId();
        for (int i = 0; i < Instances.Count; i++)
        {
            RlOneVsOneAgent other = Instances[i];
            if (other == null || other == this ||
                other._level != _level || other._side != _side || other._teamId != _teamId ||
                !other._hasParticipatedThisEpisode || other._agentGroup == null ||
                (requireCurrentController && !other.IsCurrentController()))
            {
                continue;
            }

            if (other.GetEntityId() < entityId)
            {
                return false;
            }
        }
        return true;
    }

    private void RefreshFullTeamReward()
    {
        if (FullTeamReturns && _agentGroup != null &&
            FullTeamRewardTotals.TryGetValue(_agentGroup, out float total))
        {
            _agentGroup.SetGroupReward(total);
        }
    }

    private static void RecordFullTeamReward(Level level, int side, float reward)
    {
        int teamId = RlOneVsOneEpisodeCoordinator.GetAssignedOrNextTeamIdForSide(level, side);
        SimpleMultiAgentGroup group = GetAgentGroup(level, side, teamId, false);
        if (group == null || !FullTeamRewardTotals.TryGetValue(group, out float total))
        {
            return;
        }
        total += reward;
        FullTeamRewardTotals[group] = total;
        group.SetGroupReward(total);
    }

    private static void FinishFullTeamReturns(Level level, RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        int beeSide = ConfigData.Configuration.BeeSide;
        int humanSide = ConfigData.Configuration.HumanSide;
        FinishFullTeamReturn(level, beeSide, result.BeeTeamId,
            result.BeeTerminalReward + result.BeeTimeReward + result.BeeRetainedMiningReward, result);
        FinishFullTeamReturn(level, humanSide, result.HumanTeamId,
            result.HumanTerminalReward + result.HumanTimeReward + result.HumanRetainedMiningReward, result);
    }

    private static void FinishFullTeamReturn(Level level, int side, int teamId, float reward,
        RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        SimpleMultiAgentGroup group = GetAgentGroup(level, side, teamId, false);
        if (group == null || !FullTeamRewardTotals.TryGetValue(group, out float total))
        {
            return;
        }
        total += reward;
        // This separate end record is authoritative even if the last controllable
        // ship died earlier. The ELO marker remains transport-only.
        Academy.Instance.StatsRecorder.Add(FullTeamReturnEndPrefix + group.GetId(), total);
        Academy.Instance.StatsRecorder.Add("Bees/FullTeamReturns/Duration/" + group.GetId(), result.DurationSeconds);
        if (RlOneVsOneTrainingBootstrap.HasCurriculum)
        {
            Academy.Instance.StatsRecorder.Add("Bees/FullTeamReturns/Curriculum/" + group.GetId(),
                RlOneVsOneTrainingBootstrap.CurriculumBattleIdentityFor(level));
            Academy.Instance.StatsRecorder.Add("Bees/FullTeamReturns/CurriculumProbability/" + group.GetId(),
                RlOneVsOneTrainingBootstrap.CurriculumBattleProbabilityFor(level));
        }
        FullTeamRewardTotals[group] = total + GetExplicitOutcomeMarker(side, result);
        group.SetGroupReward(FullTeamRewardTotals[group]);
        group.EndGroupEpisode();
        ReleaseAgentGroup(level, side, teamId);
    }

    private void HandleTsvRewardOccurred(Level level, int side, float reward)
    {
        if (!FullTeamReturns && level == _level && side == _side && IsGroupRewardRepresentative())
        {
            _agentGroup?.AddGroupReward(reward);
        }
    }

    private void HandleEconomicRewardOccurred(Level level, int side, float reward)
    {
        if (!FullTeamReturns && level == _level && side == _side && IsGroupRewardRepresentative())
        {
            _agentGroup?.AddGroupReward(reward);
        }
    }

    private void HandleEpisodeEnded(Level level, RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        if (FullTeamReturns || level != _level)
        {
            return;
        }

        int assignedTeam = _side == ConfigData.Configuration.BeeSide ? result.BeeTeamId : result.HumanTeamId;
        if (_teamId != assignedTeam || !_hasParticipatedThisEpisode ||
            result.EpisodeNumber <= _lastRewardedEpisode ||
            !IsGroupRewardRepresentative(requireCurrentController: false))
        {
            return;
        }

        _lastRewardedEpisode = result.EpisodeNumber;

        float terminalReward = _side == ConfigData.Configuration.BeeSide
            ? result.BeeTerminalReward + result.BeeTimeReward + result.BeeRetainedMiningReward
            : result.HumanTerminalReward + result.HumanTimeReward + result.HumanRetainedMiningReward;

        // Stock ML-Agents self-play derives ELO from the sign of the final reward. Put a large
        // explicit-outcome marker in the terminal group reward so every group trajectory carries
        // the same battle result; the Bees learner strips this marker before PPO sees it.
        _agentGroup?.AddGroupReward(GetExplicitOutcomeMarker(_side, result));

        // Timeouts are explicit terminal losses in this environment, not interrupted trajectories.
        // Route the real terminal/economic return through the ordinary MA-POCA group channel.
        _agentGroup?.AddGroupReward(terminalReward);

        // The battle terminates for the complete cooperating side. MA-POCA receives the terminal
        // group transition instead of N duplicated individual terminal rewards.
        _agentGroup?.EndGroupEpisode();

        // EndGroupEpisode invokes OnEpisodeBegin synchronously while iterating the group's
        // registered-agent set. Dispose only after it returns, then create a fresh group when
        // participating agents bind in the next episode.
        ReleaseAgentGroup(_level, _side, _teamId);
    }

    // Keep the transport-only marker large relative to any plausible campaign return, but small
    // enough that float32 group rewards retain sub-0.01 terminal economics before the learner
    // strips the marker.
    internal const float EloWinMarker = 4096f;
    internal const float EloDrawMarker = 8192f;
    internal const float EloLossMarker = -4096f;

    private static float GetExplicitOutcomeMarker(
        int side,
        RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        if (result.TimedOut)
        {
            return EloLossMarker;
        }
        if (result.WinningSide == 0)
        {
            return EloDrawMarker;
        }
        return result.WinningSide == side ? EloWinMarker : EloLossMarker;
    }

    private bool IsCurrentController()
    {
        return !RlPlayerDerivedActionReplay.IsScriptedSide(_level, _side) &&
               RlOneVsOneEpisodeCoordinator.IsControllerForSide(_level, _side, _teamId);
    }

    private bool TryBindShip()
    {
        Level level = _level != null ? _level : (_stage != null ? _stage.PrimaryLevel : null);
        if (level == null || level.State == null)
        {
            ReleaseShip();
            return false;
        }

        // EndGroupEpisode resets participating Agents immediately, but unregistering from the
        // SimpleMultiAgentGroup inside OnEpisodeBegin would mutate its HashSet during iteration.
        // Defer that unregister until this Agent next attempts to participate. This also keeps
        // surplus dynamic controller slots out of the new episode's MA-POCA group when the fleet
        // has shrunk since the previous battle.
        if (!_hasParticipatedThisEpisode && !_hasBoundShip && _agentGroup != null)
        {
            _agentGroup.UnregisterAgent(this);
            _agentGroup = null;
        }

        if (_hasBoundShip)
        {
            if (_ship != null && !_ship.IsDead && _ship.Level == level && _ship.Id == _boundRuntimeShipId)
            {
                return true;
            }

            // Spawned ships can die and be replaced during one battle (for example, repeated Queen
            // YellowJacket waves). Recycle this controller immediately rather than leaving the Agent
            // permanently consumed until the next episode.
            ReleaseStaleShipBinding();
        }

        Ship best = null;
        List<Ship> ships = level.State.GetShips(_side);
        for (int i = 0; i < ships.Count; i++)
        {
            Ship candidate = ships[i];
            if (RequiresPolicyControl(candidate) && !IsControlledByAnotherAgent(candidate) &&
                (best == null || CompareShipsForControl(candidate, best) < 0))
            {
                best = candidate;
            }
        }
        if (best == null)
        {
            return false;
        }

        _ship = best;
        ShipControllers[_ship] = this;
        if (!RlPolicySchema.TryValidateShip(_ship, out string schemaError))
        {
            ReportInvalidEnvironment(schemaError);
            ReleaseShip();
            return false;
        }
        if (!ValidateShipFitsArena(_ship))
        {
            ReleaseShip();
            return false;
        }

        _boundRuntimeShipId = _ship.Id;
        _hasBoundShip = true;
        RegisterWithMultiAgentGroup();
        ResetCommunication(_ship);
        _hasParticipatedThisEpisode = true;
        _decisionCounter = 0;
        _nextMiningActionTime = 0f;
        _nextHealingActionTime = 0f;
        ResetWeaponAimDirections();
        if (_ship.Squad != null)
        {
            _ship.Squad.IsUserControlled = false;
            _ship.Squad.IsHiveMindControlled = true;
            _ship.Squad.CanAcceptUserInput = false;
        }

        _ship.IsRlPolicyControlled = true;
        for (int slot = 0; slot < _ship.Weapons.Count && slot < MaxWeaponSlots; slot++)
        {
            if (!(_ship.Weapons[slot] is Turret turret) || turret.PieceTransform == null)
            {
                continue;
            }

            Vector3 mapForward = _ship.Level.Map.Transform.InverseTransformDirection(
                turret.PieceTransform.up);
            Vector2 initialAim = new Vector2(mapForward.x, mapForward.y).normalized;
            if (initialAim.sqrMagnitude < 0.000001f)
            {
                initialAim = Vector2.right;
            }
            _weaponAimDirections[slot] = initialAim;
            turret.SetRlDirectionControl(initialAim, false);
        }
        return true;
    }

    private void ReleaseStaleShipBinding()
    {
        // A dead/despawned ship must disappear from MA-POCA immediately. If this Agent simply
        // stops requesting decisions, Python retains its last group observation/action and the
        // centralized critic continues to see a ghost teammate until the battle ends.
        bool endTrajectory = _hasParticipatedThisEpisode && _agentGroup != null;
        bool sideEliminated =
            _level != null &&
            _level.State != null &&
            _level.State.IsSideKilled(_side);
        _endingShipTrajectory = true;
        ReleaseShip();
        _hasBoundShip = false;
        _boundRuntimeShipId = 0;
        _decisionCounter = 0;
        _nextMiningActionTime = 0f;
        _nextHealingActionTime = 0f;

        if (!endTrajectory)
        {
            // Participation is episode-scoped, not ship-binding-scoped. A controller may
            // temporarily have no active group while waiting to bind a replacement ship.
            _endingShipTrajectory = false;
            return;
        }

        if (sideEliminated)
        {
            // Level.Update completes elimination after Agent.FixedUpdate. Keep eliminated-side
            // participants registered for that fraction of a frame so HandleEpisodeEnded can
            // deliver the final loss/draw reward through EndGroupEpisode. There is no replacement
            // to bind, and terminal observation collection will naturally emit zeros.
            _endingShipTrajectory = false;
            return;
        }

        SimpleMultiAgentGroup previousGroup = _agentGroup;
        try
        {
            // End this ship-controller trajectory before recycling the controller for a spawned
            // replacement. CollectObservations is forced to zeros during the terminal notification
            // so it cannot bind the replacement prematurely while EndEpisode is resetting.
            RefreshFullTeamReward();
            EndEpisode();
        }
        finally
        {
            previousGroup.UnregisterAgent(this);
            if (_agentGroup == previousGroup)
            {
                _agentGroup = null;
            }
            _endingShipTrajectory = false;
        }
    }

    private bool IsControlledByAnotherAgent(Ship candidate)
    {
        return candidate != null &&
               ShipControllers.TryGetValue(candidate, out RlOneVsOneAgent controller) &&
               controller != null &&
               controller != this;
    }

    private static int CompareShipsForControl(Ship left, Ship right)
    {
        long leftFleet = left != null && left.FleetShip != null ? left.FleetShip.Id : long.MaxValue;
        long rightFleet = right != null && right.FleetShip != null ? right.FleetShip.Id : long.MaxValue;
        int compare = leftFleet.CompareTo(rightFleet);
        if (compare != 0)
        {
            return compare;
        }
        long leftRuntime = left != null ? left.Id : long.MaxValue;
        long rightRuntime = right != null ? right.Id : long.MaxValue;
        return leftRuntime.CompareTo(rightRuntime);
    }

    internal static bool DoesShipExtentFitArena(Level level, float extent)
    {
        float mapSize = RlOneVsOneArenaMapSizeState.GetMapSize(level);
        return mapSize > Mathf.Max(0f, extent) * 2f;
    }

    private bool ValidateShipFitsArena(Ship ship)
    {
        float extent = Mathf.Max(ship.GetHalfWidth(), ship.GetHalfHeight());
        float mapSize = RlOneVsOneArenaMapSizeState.GetMapSize(ship.Level);
        if (DoesShipExtentFitArena(ship.Level, extent))
        {
            return true;
        }

        ReportInvalidEnvironment($"RL arena size {mapSize:0.###} cannot contain " +
                                 $"{ship.ShipType} (diameter {extent * 2f:0.###}).");
        return false;
    }

    private void ReportInvalidEnvironment(string message)
    {
        if (_invalidEnvironmentReported)
        {
            return;
        }

        _invalidEnvironmentReported = true;
        Debug.LogError(message);
        if (_stage != null)
        {
            _stage.IsTrainingNueralNetwork = false;
        }
        if (!Application.isEditor)
        {
            Application.Quit(3);
        }
    }

    private void ReleaseShip()
    {
        Ship ship = _ship;
        if (ship != null &&
            ShipControllers.TryGetValue(ship, out RlOneVsOneAgent controller) &&
            controller == this)
        {
            ShipControllers.Remove(ship);
        }

        if (ship != null && ship.Id == _boundRuntimeShipId)
        {
            // Ship instances are pooled. A stale agent must not clear control or communication
            // state after this object has been reused for a newer runtime ship.
            ClearCommunication(ship);
            ship.IsRlPolicyControlled = false;
            for (int i = 0; i < ship.Turrets.Count; i++)
            {
                ship.Turrets[i].ClearRlControl();
            }
        }
        _ship = null;
    }

    private Ship FindNearestVisibleEnemy()
    {
        if (_ship == null || _ship.Level == null || _ship.Level.State == null)
        {
            return null;
        }

        Ship selected = null;
        float selectedDistance = float.MaxValue;
        Vector2 origin = _ship.GetPosition();
        foreach (Ship candidate in _ship.Level.State.GetShipsVisibleToHiveMind(_side))
        {
            if (candidate == null || candidate.IsDead || candidate.Side == _side)
            {
                continue;
            }

            float distance = (candidate.GetPosition() - origin).sqrMagnitude;
            if (selected == null || distance < selectedDistance ||
                (Mathf.Approximately(distance, selectedDistance) && candidate.Id < selected.Id))
            {
                selected = candidate;
                selectedDistance = distance;
            }
        }
        return selected;
    }

    private static bool HasSpecialAction(Ship ship)
    {
        return ship is YellowJacket || ship is Striker || ship is FireBarge || ship is Barge || ship is Scout;
    }

    internal static void CollectPolicyObservations(
        RlCombatPerception perception,
        Ship ship,
        int side,
        VectorSensor sensor,
        int frameQuarterTurns,
        int teamId = -1)
    {
        if (perception == null || ship == null || sensor == null)
        {
            throw new System.ArgumentNullException();
        }

        perception.Collect(ship, side, sensor, frameQuarterTurns, teamId);
        sensor.AddObservation(ship.Level != null ? ship.Level.GetNormalizedRlEpisodeProgress() : 0f);
        sensor.AddObservation(side == ConfigData.Configuration.BeeSide ? 1f : -1f);
        // Reuse fifteen reserved channels without shifting existing observation offsets.
        for (int slot = 0; slot < MaxWeaponSlots; slot++)
        {
            Turret turret = ship.Weapons != null && slot < ship.Weapons.Count
                ? ship.Weapons[slot] as Turret : null;
            Vector2 aim = Vector2.zero;
            if (turret != null && turret.SupportsIndependentRlAim)
            {
                aim = turret.IsRlControlled ? turret.RlAimDirection : (turret.TargetPoint - turret.GetPosition()).normalized;
                if (aim.sqrMagnitude < 0.000001f)
                {
                    float radians = turret.Rotation * Mathf.Deg2Rad;
                    aim = new Vector2(-Mathf.Sin(radians), Mathf.Cos(radians));
                }
                aim = RlPolicyCoordinateFrame.WorldToPolicy(aim, frameQuarterTurns);
            }
            sensor.AddObservation(aim.x);
            sensor.AddObservation(aim.y);
            sensor.AddObservation(turret != null && turret.RlShotInProgress ? 1f : 0f);
        }
        AddZeroObservations(sensor, RlPolicySchema.ReservedObservationCount - 3 * MaxWeaponSlots);
    }

    internal static void SetCommunicationActions(Ship ship, ActionSegment<float> continuous)
    {
        if (ship == null || continuous.Length < CommunicationContinuousActionStart + CommunicationContinuousActionCount)
        {
            return;
        }

        Vector4 communication = new Vector4(
            Mathf.Clamp(continuous[CommunicationContinuousActionStart], -1f, 1f),
            Mathf.Clamp(continuous[CommunicationContinuousActionStart + 1], -1f, 1f),
            Mathf.Clamp(continuous[CommunicationContinuousActionStart + 2], -1f, 1f),
            Mathf.Clamp(continuous[CommunicationContinuousActionStart + 3], -1f, 1f));
        ShipCommunications[ship] = communication;
        RlOneVsOneEpisodeCoordinator.RecordCommunicationAction(ship, communication);
    }

    internal static void ResetCommunication(Ship ship)
    {
        if (ship != null)
        {
            ShipCommunications[ship] = Vector4.zero;
        }
    }

    internal static void ClearCommunication(Ship ship)
    {
        if (ship != null)
        {
            ShipCommunications.Remove(ship);
        }
    }

    internal static void AddCommunicationObservations(VectorSensor sensor, Ship ally)
    {
        if (ally != null && ShipCommunications.TryGetValue(ally, out Vector4 communication))
        {
            sensor.AddObservation(communication.x);
            sensor.AddObservation(communication.y);
            sensor.AddObservation(communication.z);
            sensor.AddObservation(communication.w);
            return;
        }

        AddZeroObservations(sensor, CommunicationContinuousActionCount);
    }

    internal static float SquashSignedDistance(float value)
    {
        return RlCombatPerception.SquashSignedDistance(value);
    }

    private static void AddZeroObservations(VectorSensor sensor, int count)
    {
        RlCombatPerception.AddZeroObservations(sensor, count);
    }
}

/// <summary>
/// Gives each self-play policy team a stable, randomly rotated coordinate frame for one environment
/// episode. Opposing teams receive different quarter-turn frames, so a constant policy-space action
/// cannot produce the same absolute world direction for both sides. The square arena/grid makes
/// quarter turns lossless while keeping observations and actions exactly equivariant.
/// </summary>
internal static class RlPolicyCoordinateFrame
{
    private const int QuarterTurnCount = 4;
    private const int DistinctOrderedPairCount = QuarterTurnCount * (QuarterTurnCount - 1);
    private static readonly System.Random FrameRandom = new System.Random(System.Guid.NewGuid().GetHashCode());

    private sealed class EpisodeFrame
    {
        internal int Team0QuarterTurns;
        internal int Team1QuarterTurns;
    }

    private static readonly Dictionary<Level, EpisodeFrame> EpisodeFrames =
        new Dictionary<Level, EpisodeFrame>();
    private static int _assignmentGeneration;

    internal static int GetQuarterTurns(Level level, int teamId)
    {
        if (teamId == 2 || teamId == 3)
        {
            teamId -= 2;
        }
        if (level == null || (teamId != 0 && teamId != 1))
        {
            return 0;
        }

        if (!EpisodeFrames.TryGetValue(level, out EpisodeFrame frame))
        {
            DecodeDistinctPair(FrameRandom.Next(DistinctOrderedPairCount),
                out int team0QuarterTurns,
                out int team1QuarterTurns);
            frame = new EpisodeFrame
            {
                Team0QuarterTurns = team0QuarterTurns,
                Team1QuarterTurns = team1QuarterTurns
            };
            EpisodeFrames[level] = frame;
            _assignmentGeneration++;
        }

        return teamId == 0 ? frame.Team0QuarterTurns : frame.Team1QuarterTurns;
    }

    internal static void EndEpisode(Level level)
    {
        if (level != null)
        {
            EpisodeFrames.Remove(level);
        }
    }

    internal static void DecodeDistinctPair(int pairIndex, out int team0QuarterTurns, out int team1QuarterTurns)
    {
        int normalizedPair = ((pairIndex % DistinctOrderedPairCount) + DistinctOrderedPairCount) % DistinctOrderedPairCount;
        team0QuarterTurns = normalizedPair / (QuarterTurnCount - 1);
        int remainingIndex = normalizedPair % (QuarterTurnCount - 1);
        team1QuarterTurns = remainingIndex >= team0QuarterTurns ? remainingIndex + 1 : remainingIndex;
    }

    internal static Vector2 WorldToPolicy(Vector2 worldVector, int quarterTurns)
    {
        switch (NormalizeQuarterTurns(quarterTurns))
        {
            case 1:
                return new Vector2(-worldVector.y, worldVector.x);
            case 2:
                return new Vector2(-worldVector.x, -worldVector.y);
            case 3:
                return new Vector2(worldVector.y, -worldVector.x);
            default:
                return worldVector;
        }
    }

    internal static Vector2 PolicyToWorld(Vector2 policyVector, int quarterTurns)
    {
        switch (NormalizeQuarterTurns(quarterTurns))
        {
            case 1:
                return new Vector2(policyVector.y, -policyVector.x);
            case 2:
                return new Vector2(-policyVector.x, -policyVector.y);
            case 3:
                return new Vector2(-policyVector.y, policyVector.x);
            default:
                return policyVector;
        }
    }

    internal static Vector2 TransformExtents(Vector2 worldExtents, int quarterTurns)
    {
        return (NormalizeQuarterTurns(quarterTurns) & 1) == 0
            ? worldExtents
            : new Vector2(worldExtents.y, worldExtents.x);
    }

    internal static int WorldGridIndexForPolicyIndex(int policyIndex, int gridSize, int quarterTurns)
    {
        if (gridSize <= 0 || (gridSize & 1) == 0 || policyIndex < 0 || policyIndex >= gridSize * gridSize)
        {
            return 0;
        }

        int center = gridSize / 2;
        Vector2Int policyOffset = new Vector2Int(
            policyIndex % gridSize - center,
            policyIndex / gridSize - center);
        Vector2Int worldOffset = PolicyToWorldGrid(policyOffset, quarterTurns);
        int worldX = center + worldOffset.x;
        int worldY = center + worldOffset.y;
        return worldY * gridSize + worldX;
    }

    private static Vector2Int PolicyToWorldGrid(Vector2Int policyVector, int quarterTurns)
    {
        switch (NormalizeQuarterTurns(quarterTurns))
        {
            case 1:
                return new Vector2Int(policyVector.y, -policyVector.x);
            case 2:
                return new Vector2Int(-policyVector.x, -policyVector.y);
            case 3:
                return new Vector2Int(-policyVector.y, policyVector.x);
            default:
                return policyVector;
        }
    }

    private static int NormalizeQuarterTurns(int quarterTurns)
    {
        int normalized = quarterTurns % QuarterTurnCount;
        return normalized < 0 ? normalized + QuarterTurnCount : normalized;
    }

    internal static int GetAssignmentGenerationForTests()
    {
        return _assignmentGeneration;
    }

    internal static int GetActiveFrameCountForTests()
    {
        return EpisodeFrames.Count;
    }

    internal static void ResetForTests()
    {
        EpisodeFrames.Clear();
        _assignmentGeneration = 0;
    }
}
