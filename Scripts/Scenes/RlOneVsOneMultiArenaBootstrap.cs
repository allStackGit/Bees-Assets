using Assets.Scripts;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Levels;
using System;
using System.Collections.Generic;
using System.IO;
using UnityEngine.LowLevel;
using UnityEngine;
using UnityEngine.SceneManagement;

/// <summary>
/// Process-local independent arena scheduling for dedicated RL training. The existing training
/// bootstrap remains the source of truth for gameplay/training settings.
/// </summary>
[DefaultExecutionOrder(-9999)]
internal sealed class RlOneVsOneMultiArenaBootstrap : MonoBehaviour
{
    internal const string ArenasPerEnvironmentFlag = "--bees-rl-arenas-per-env";
    internal const int DefaultArenasPerEnvironment = 1;
    internal const int MaximumArenasPerEnvironment = 16;

    private Stage _stage;
    private bool _applied;
    private RlOwnedArenaScheduler _scheduler;
    private RlMlAgentsArenaExchange _exchange;
    private bool _amortizePlayerLoop;

    internal static bool UsesOwnedArenas(Stage stage) =>
        RlOneVsOneTrainingBootstrap.IsActiveFor(stage) &&
        !RlOneVsOneTrainingBootstrap.ObserveRealtimeRequested;

    internal static void StartOwnedScheduler(Stage stage)
    {
        if (!UsesOwnedArenas(stage))
            return;
        var bootstrap = stage.GetComponent<RlOneVsOneMultiArenaBootstrap>();
        if (bootstrap == null || bootstrap._scheduler != null)
            throw new InvalidOperationException("Independent arena bootstrap is missing or already active.");
        // Parallelism comes from independent player processes. Their one
        // job worker otherwise wakes for tiny jobs throughout each owned
        // tick. Execute those jobs inline in headless multi-arena players.
        // Leave editor, realtime observation and single-arena jobs alone.
        if (!Application.isEditor && Application.isBatchMode && stage.Levels.Count > 1)
        {
            Unity.Jobs.LowLevel.Unsafe.JobsUtility.JobWorkerCount = 0;
            Debug.Log("Bees headless owned arenas: inline Unity jobs.");
        }
        // The lightweight communicator advertises the tagged protocol in
        // its initial Academy RESET. Existing workers do not advertise it.
        float protocol = Unity.MLAgents.Academy.Instance.EnvironmentParameters.GetWithDefault(
            "bees_arena_protocol_version", 0f);
        if (protocol != 0f && protocol != 1f)
            throw new InvalidOperationException("Unsupported Bees arena transport version.");
        if (protocol == 1f &&
            Unity.MLAgents.Academy.Instance.EnvironmentParameters.GetWithDefault(
                "bees_arena_protocol_count", 0f) != stage.Levels.Count)
            throw new InvalidOperationException("Tagged arena transport population mismatch.");
        bootstrap._exchange = new RlMlAgentsArenaExchange(protocol == 1f ? stage.Levels.Count : 0);
        bootstrap._scheduler = new RlOwnedArenaScheduler(stage.Levels, bootstrap._exchange);
        // Tagged headless arenas own their simulation clocks. Amortize
        // engine frame callbacks over ready arena work, not extra ticks.
        bootstrap._amortizePlayerLoop = protocol == 1f && !Application.isEditor &&
            Application.isBatchMode && stage.Levels.Count > 1;
        if (!stage.IsRendering)
        {
            // Level.Update already yields to the owned clock. Unregister
            // that empty Unity callback; the scheduler calls gameplay
            // updates directly and the Level GameObjects remain active.
            foreach (Level level in stage.Levels)
                level.enabled = false;
        }
        Debug.Log(protocol == 1f
            ? "Bees independent tagged arena transport enabled."
            : "Bees independent arena scheduler enabled.");
    }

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
        if (_scheduler != null)
        {
            using var schedulerProfile = RlTrainingStageProfile.Measure(RlTrainingStageProfile.Stage.OwnedScheduler);
            try
            {
                // Preserve the original two-pass pump for other runtimes.
                // In tagged headless players, continue through ready work
                // before returning to Unity's global frame callbacks. Each
                // sweep still checks controls and uses the same round-robin
                // scheduler, action obligations and simulation time.
                int budget = Math.Max(1, _stage.Levels.Count);
                int passes = _amortizePlayerLoop ? 8 : 2;
                long deadline = _amortizePlayerLoop
                    ? System.Diagnostics.Stopwatch.GetTimestamp() +
                        System.Diagnostics.Stopwatch.Frequency * 12 / 1000
                    : 0;
                bool waited = false;
                for (int pass = 0; pass < passes; pass++)
                {
                    if (_exchange.PollReset())
                        _scheduler.ResetBoundaries();
                    if (_exchange.Closed)
                    {
                        _scheduler = null;
                        enabled = false;
                        return;
                    }
                    int advanced = _scheduler.Pump(budget);
                    _exchange.Flush();
                    // Always perform the original two passes. Bound extra
                    // work by time and sweep count, and never spin on a
                    // stalled exchange or add another blocking wait.
                    if (pass + 1 == passes ||
                        (pass >= 1 && System.Diagnostics.Stopwatch.GetTimestamp() >= deadline))
                        break;
                    if (advanced == 0)
                    {
                        if (waited)
                            break;
                        _exchange.WaitForProgress();
                        waited = true;
                    }
                }
            }
            catch (Exception exception)
            {
                Debug.LogException(exception);
                _scheduler = null;
                enabled = false;
                if (!Application.isEditor)
                    Application.Quit(2);
                else
                    throw;
            }
            return;
        }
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
                _stage.LevelLayouts[arenaCount] = BuildLayout(arenaCount,
                    RlOneVsOneTrainingBootstrap.MaximumArenaMapSize);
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
        if (_scheduler != null)
            return; // All owned worlds are confined inside the scheduler.
        using var profile = RlTrainingStageProfile.Measure(RlTrainingStageProfile.Stage.ArenaConfinement);
        if (!_applied || _stage == null || !RlOneVsOneTrainingBootstrap.IsActiveFor(_stage))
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
            if (level != null && !level.HasOwnedSimulationClock)
                ConstrainArena(level);
        }
    }

    internal static void ConstrainArena(Level level)
    {
        if (level == null || level.State == null ||
            !RlOneVsOneTrainingBootstrap.ShouldConstrainShipsToArena(
                RlOneVsOneTrainingBootstrap.OptionsFor(level).StaticObstaclesEnabled))
            return;

        List<Ship> ships = level.State.GetShips();
        for (int shipIndex = 0; shipIndex < ships.Count; shipIndex++)
            ConstrainShipToArena(level, ships[shipIndex]);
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

        Vector2 velocity = ship.Body.linearVelocity;
        Vector2 constrained = ClampProjectedVelocityToArena(
            position, velocity, minX, maxX, minY, maxY, Time.fixedDeltaTime);
        // Do not touch the native rigidbody on ordinary in-bounds steps.
        if (constrained.x != velocity.x || constrained.y != velocity.y)
        {
            ship.Body.linearVelocity = constrained;
        }
    }
}


/// <summary>
/// Main-thread exchange contract for independently stepped arenas. Publishing
/// a boundary consumes its decision and terminal records exactly once, including
/// a boundary with only terminal records. Backpressure must not consume them.
/// The adapter owns ML-Agents reward, group, episode and action bookkeeping.
/// A successful completion applies only the actions for the matching boundary;
/// a false result must not apply partial actions or wait for another arena.
/// </summary>
internal interface IRlOwnedArenaExchange
{
    bool TryPublishBoundary(Level arena, ulong sequence,
        IReadOnlyList<RlOneVsOneAgent> decisions, out bool awaitingActions);
    bool TryApplyActions(Level arena, ulong sequence);
}

// An arena-aware communicator captures records emitted anywhere in an
// owned tick, not just during the explicit decision publication call.
internal interface IRlOwnedArenaCapture
{
    bool UsesCaptureScopes { get; }
    void EnterArenaScope(int arena);
    void LeaveArenaScope();
}

/// <summary>
/// Cooperative scheduler: one outstanding decision boundary per arena, fair
/// round-robin advancement, no waiting on transport or on unrelated arenas.
/// Unity objects are accessed exclusively from the calling main thread.
/// </summary>
internal sealed class RlOwnedArenaScheduler
{
    private enum Phase { Discover, Publish, AwaitActions, Advance }

    private sealed class Slot
    {
        internal readonly Level Arena;
        internal readonly List<RlOneVsOneAgent> Decisions = new List<RlOneVsOneAgent>();
        internal ulong Sequence = 1;
        internal Phase CurrentPhase;
        internal Slot(Level arena) { Arena = arena; }
    }

    private readonly Slot[] _slots;
    private readonly IRlOwnedArenaExchange _exchange;
    private readonly IRlOwnedArenaCapture _capture;
    private int _cursor;
    private bool _pumping;

    internal RlOwnedArenaScheduler(IReadOnlyList<Level> arenas, IRlOwnedArenaExchange exchange)
    {
        if (arenas == null || arenas.Count == 0 || exchange == null)
            throw new ArgumentException("Arena scheduler requires arenas and an exchange.");
        _exchange = exchange;
        var capture = exchange as IRlOwnedArenaCapture;
        _capture = capture != null && capture.UsesCaptureScopes ? capture : null;
        _slots = new Slot[arenas.Count];
        var worlds = new HashSet<PhysicsScene2D>();
        for (int i = 0; i < arenas.Count; i++)
        {
            Level arena = arenas[i];
            if (arena == null || arena.State == null || !arena.HasOwnedSimulationClock ||
                !arena.ArenaPhysicsScene.IsValid() ||
                arena.ArenaPhysicsScene.Equals(Physics2D.defaultPhysicsScene) ||
                !worlds.Add(arena.ArenaPhysicsScene))
                throw new InvalidOperationException("Every scheduled arena requires its own initialized physics world and clock.");
            _slots[i] = new Slot(arena);
        }
    }

    internal void ResetBoundaries()
    {
        if (_pumping)
            throw new InvalidOperationException("Cannot reset arenas while pumping.");
        foreach (Slot slot in _slots)
        {
            slot.Decisions.Clear();
            slot.Sequence = checked(slot.Sequence + 1);
            slot.CurrentPhase = Phase.Discover;
        }
    }

    // Bounded useful work per call. A full sweep without a state transition
    // means there is no runnable work; return to the host event loop.
    internal int Pump(int maximumTicks)
    {
        if (maximumTicks <= 0 || _pumping)
            throw new InvalidOperationException("Invalid or reentrant arena scheduler pump.");
        _pumping = true;
        try
        {
            int advanced = 0;
            int stalled = 0;
            while (advanced < maximumTicks && stalled < _slots.Length)
            {
                int arenaIndex = _cursor;
                Slot slot = _slots[arenaIndex];
                _cursor = (_cursor + 1) % _slots.Length;
                bool progress = false;
                _capture?.EnterArenaScope(arenaIndex);
                try
                {
                    if (slot.CurrentPhase == Phase.Discover)
                    {
                        RlOneVsOneAgent.CollectOwnedArenaDecisions(slot.Arena, slot.Decisions);
                        slot.CurrentPhase = Phase.Publish;
                        progress = true;
                    }
                    if (slot.CurrentPhase == Phase.Publish &&
                        _exchange.TryPublishBoundary(slot.Arena, slot.Sequence, slot.Decisions, out bool awaitingActions))
                    {
                        if (slot.Decisions.Count != 0 && !awaitingActions)
                            throw new InvalidOperationException("Exchange accepted decisions without an action obligation.");
                        slot.CurrentPhase = awaitingActions ? Phase.AwaitActions : Phase.Advance;
                        progress = true;
                    }
                    if (slot.CurrentPhase == Phase.AwaitActions &&
                        _exchange.TryApplyActions(slot.Arena, slot.Sequence))
                    {
                        slot.CurrentPhase = Phase.Advance;
                        progress = true;
                    }
                    if (slot.CurrentPhase == Phase.Advance)
                    {
                        slot.Arena.AdvanceOwnedArenaTick();
                        slot.Decisions.Clear();
                        slot.Sequence = checked(slot.Sequence + 1);
                        slot.CurrentPhase = Phase.Discover;
                        advanced++;
                        progress = true;
                    }
                }
                finally
                {
                    _capture?.LeaveArenaScope();
                }
                stalled = progress ? 0 : stalled + 1;
            }
            return advanced;
        }
        finally
        {
            _pumping = false;
        }
    }
}

/// <summary>
/// Bind only the explicit Bees extension methods in the pinned ML-Agents
/// package. Ordinary editor and nontraining builds remain source-compatible
/// with the stock package. Delegate binding happens once, not per decision.
/// </summary>
internal sealed class RlMlAgentsArenaExchange : IRlOwnedArenaExchange, IRlOwnedArenaCapture
{
    private sealed class Obligation
    {
        internal ulong Boundary;
        internal ulong Frame;
        internal bool Outstanding;
        internal long ReadyAt;
        internal long SentAt;
        internal readonly List<RlOneVsOneAgent> Agents = new List<RlOneVsOneAgent>();
    }

    private readonly Dictionary<Level, Obligation> _obligations =
        new Dictionary<Level, Obligation>();
    private readonly Func<bool> _poll, _begin, _closed;
    private readonly Action _wait;
    private ulong? _taggedEpoch;
    private readonly Action<int> _enterScope;
    private readonly Action _leaveScope;
    private readonly Func<int, ulong, ulong, bool> _beginTagged, _completeTagged;
    private int _captureArena = -1;
    private readonly Func<ulong> _nextFrame, _completedFrame, _resetFrame;
    private readonly Action<Unity.MLAgents.Agent> _send, _apply, _discard;
    internal static Action<Unity.MLAgents.Agent> IncrementAgentStep;
    private ulong _seenReset;

    private static T Bind<T>(object target, string name) where T : Delegate
    {
        var method = target.GetType().GetMethod(name);
        if (method == null)
            throw new InvalidOperationException("Missing pinned Bees ML-Agents extension: " + name);
        return (T)method.CreateDelegate(typeof(T), target);
    }

    private static Action<Unity.MLAgents.Agent> BindAgent(string name)
    {
        var method = typeof(Unity.MLAgents.Agent).GetMethod(name);
        if (method == null)
            throw new InvalidOperationException("Missing pinned Bees Agent extension: " + name);
        return (Action<Unity.MLAgents.Agent>)method.CreateDelegate(typeof(Action<Unity.MLAgents.Agent>));
    }

    // Zero retains the existing transport. A tagged population can only
    // be supplied after both peers complete process-wide negotiation.
    internal RlMlAgentsArenaExchange(int taggedArenaCount = 0)
    {
        _taggedEpoch = taggedArenaCount == 0 ? null : (ulong?)0;
        var academy = Unity.MLAgents.Academy.Instance;
        var communicatorMethod = academy.GetType().GetMethod("BeesArenaCommunicator");
        if (communicatorMethod == null)
            throw new InvalidOperationException("Build worker with the Bees ML-Agents arena adapter.");
        object communicator = communicatorMethod.Invoke(academy, null);
        _poll = Bind<Func<bool>>(communicator, "BeesArenaPollExchange");
        _begin = Bind<Func<bool>>(communicator, "BeesArenaBeginExchange");
        _closed = Bind<Func<bool>>(communicator, "get_BeesArenaClosed");
        _wait = Bind<Action>(communicator, "BeesArenaWaitForProgress");
        _nextFrame = Bind<Func<ulong>>(communicator, "get_BeesArenaNextSequence");
        _completedFrame = Bind<Func<ulong>>(communicator, "get_BeesArenaCompletedSequence");
        _resetFrame = Bind<Func<ulong>>(communicator, "get_BeesArenaResetSequence");
        if (_taggedEpoch.HasValue)
        {
            Bind<Action<int>>(communicator, "BeesArenaConfigureTagged")(taggedArenaCount);
            _enterScope = Bind<Action<int>>(communicator, "BeesArenaEnterScope");
            _leaveScope = Bind<Action>(communicator, "BeesArenaLeaveScope");
            _beginTagged = Bind<Func<int, ulong, ulong, bool>>(communicator, "BeesArenaBeginTaggedExchange");
            _completeTagged = Bind<Func<int, ulong, ulong, bool>>(communicator, "BeesArenaTryCompleteTaggedExchange");
        }
        _send = BindAgent("BeesArenaSendDecision");
        _apply = BindAgent("BeesArenaApplyDecision");
        _discard = BindAgent("BeesArenaDiscardDecision");
        IncrementAgentStep = BindAgent("BeesArenaIncrementStep");
        Bind<Action>(academy, "BeesArenaBeginManualStepping")();
    }

    public bool UsesCaptureScopes => _taggedEpoch.HasValue;

    public void EnterArenaScope(int arena)
    {
        if (_captureArena != -1)
            throw new InvalidOperationException("Nested arena capture.");
        _enterScope(arena);
        _captureArena = arena;
    }

    public void LeaveArenaScope()
    {
        _leaveScope();
        _captureArena = -1;
    }

    internal bool PollReset()
    {
        bool completed = _poll();
        ulong reset = _resetFrame();
        if (reset == _seenReset)
        {
            // Another arena may already have published observations
            // while the preceding exchange was outstanding. Send that
            // frame immediately when the channel becomes free, before
            // running the next sweep of local physics and scripts.
            if (completed && !Closed && !UsesCaptureScopes)
                Flush();
            return false;
        }
        _seenReset = reset;
        if (UsesCaptureScopes)
            _taggedEpoch = reset;
        foreach (var entry in _obligations.Values)
        {
            foreach (var agent in entry.Agents)
                _discard(agent);
            entry.Agents.Clear();
            entry.Outstanding = false;
        }
        return true;
    }

    internal bool Closed => _closed();
    internal void Flush()
    {
        if (UsesCaptureScopes) return; // Each captured boundary is already submitted.
        bool sent = _begin();
        if (!sent || !RlTrainingStageProfile.Enabled) return;
        long now = System.Diagnostics.Stopwatch.GetTimestamp();
        ulong sentFrame = _nextFrame() - 1;
        foreach (var entry in _obligations.Values)
        {
            if (!entry.Outstanding || entry.Frame != sentFrame) continue;
            entry.SentAt = now;
            RlTrainingStageProfile.RecordArenaSend(now - entry.ReadyAt);
        }
    }

    internal void WaitForProgress()
    {
        if (!RlTrainingStageProfile.Enabled)
        {
            _wait();
            return;
        }
        // The next sequence is the unsent frame; earlier sequences are
        // already in flight (or awaiting main-thread application).
        ulong nextFrame = _nextFrame();
        int queued = 0, sent = 0;
        foreach (var entry in _obligations.Values)
        {
            if (!entry.Outstanding) continue;
            if (!UsesCaptureScopes && entry.Frame == nextFrame) queued++;
            else sent++;
        }
        long started = System.Diagnostics.Stopwatch.GetTimestamp();
        try { _wait(); }
        finally
        {
            RlTrainingStageProfile.RecordArenaWait(
                System.Diagnostics.Stopwatch.GetTimestamp() - started, queued, sent);
        }
    }

    public bool TryPublishBoundary(Level arena, ulong sequence,
        IReadOnlyList<RlOneVsOneAgent> decisions, out bool awaitingActions)
    {
        awaitingActions = decisions.Count != 0;
        if (!awaitingActions && !UsesCaptureScopes)
            return true;
        if (!_obligations.TryGetValue(arena, out var entry))
        {
            entry = new Obligation();
            _obligations.Add(arena, entry);
        }
        if (entry.Outstanding)
            throw new InvalidOperationException("An arena already owns an outstanding action boundary.");
        entry.Boundary = sequence;
        entry.Frame = UsesCaptureScopes ? sequence : _nextFrame();
        foreach (var agent in decisions)
        {
            _send(agent);
            entry.Agents.Add(agent);
        }
        if (RlTrainingStageProfile.Enabled)
        {
            entry.ReadyAt = System.Diagnostics.Stopwatch.GetTimestamp();
            entry.SentAt = 0;
        }
        if (UsesCaptureScopes)
        {
            // Terminal-only frames also receive an acknowledgement. No
            // later boundary may overtake their team completion records.
            bool published = _beginTagged(_captureArena, _taggedEpoch.Value, sequence);
            if (!published && awaitingActions)
                throw new InvalidOperationException("Decision capture did not produce an RPC.");
            awaitingActions = published;
            if (published && RlTrainingStageProfile.Enabled)
            {
                entry.SentAt = System.Diagnostics.Stopwatch.GetTimestamp();
                RlTrainingStageProfile.RecordArenaSend(entry.SentAt - entry.ReadyAt);
            }
        }
        entry.Outstanding = awaitingActions;
        return true;
    }

    public bool TryApplyActions(Level arena, ulong sequence)
    {
        if (!_obligations.TryGetValue(arena, out var entry) ||
            entry.Boundary != sequence || !entry.Outstanding)
            throw new InvalidOperationException("Missing arena action obligation.");
        if (UsesCaptureScopes
            ? !_completeTagged(_captureArena, _taggedEpoch.Value, sequence)
            : _completedFrame() < entry.Frame)
            return false;
        if (RlTrainingStageProfile.Enabled && entry.SentAt != 0)
            RlTrainingStageProfile.RecordArenaApply(
                System.Diagnostics.Stopwatch.GetTimestamp() - entry.SentAt);
        foreach (var agent in entry.Agents)
            _apply(agent);
        entry.Agents.Clear();
        entry.Outstanding = false;
        return true;
    }
}

/// <summary>Bounded process-local stage accounting for native headless training.</summary>
internal static class RlTrainingStageProfile
{
    internal enum Stage
    {
        Observations, ActionMask, Actions, AgentFixedUpdate, LevelUpdate, EpisodeUpdate,
        ShipFixedUpdate, TurretFixedUpdate, ProjectileFixedUpdate, ProjectileNearMiss, ArenaConfinement,
        PhysicsStep, FixedScripts, UpdateScripts, LateScripts,
        OwnedScheduler, OwnedPhysics, OwnedFixedScripts
    }
    private static readonly string[] Names =
    {
        "observations", "action_mask", "actions", "agent_fixed_update", "level_update", "episode_update",
        "ship_fixed_update", "turret_fixed_update", "projectile_fixed_update", "projectile_near_miss", "arena_confinement",
        "physics_step", "fixed_scripts", "update_scripts", "late_scripts",
        "owned_scheduler", "owned_physics", "owned_fixed_scripts"
    };
    private const int FirstLoopStage = (int)Stage.PhysicsStep;
    private const int LastLoopStage = (int)Stage.LateScripts;
    private const int FirstOwnedStage = (int)Stage.OwnedScheduler;
    private static readonly long[] Ticks = new long[Names.Length];
    private static readonly long[] Calls = new long[Names.Length];
    private static readonly long[] LoopStarted = new long[Names.Length];
    private static readonly long[] LoopCpuStarted = new long[Names.Length];
    private static readonly long[] LoopCpuNanoseconds = new long[Names.Length];
    private static bool _threadCpuAvailable;

#if UNITY_STANDALONE_LINUX || UNITY_EDITOR_LINUX
    [System.Runtime.InteropServices.StructLayout(System.Runtime.InteropServices.LayoutKind.Sequential)]
    private struct NativeTimespec
    {
        public long Seconds;
        public long Nanoseconds;
    }

    [System.Runtime.InteropServices.DllImport("libc", EntryPoint = "clock_gettime")]
    private static extern int ClockGetTime(int clock, out NativeTimespec value);
#elif UNITY_STANDALONE_WIN || UNITY_EDITOR_WIN
    [System.Runtime.InteropServices.DllImport("kernel32.dll")]
    [return: System.Runtime.InteropServices.MarshalAs(System.Runtime.InteropServices.UnmanagedType.Bool)]
    private static extern bool GetThreadTimes(IntPtr thread, out long creation, out long exit,
        out long kernel, out long user);
#endif

    // Unlike Stopwatch, this clock advances only while the calling main
    // thread executes. Keep it at the coarse player-loop boundary, not
    // inside the much more frequently called per-agent instrumentation.
    private static long ThreadCpuNanoseconds()
    {
#if UNITY_STANDALONE_LINUX || UNITY_EDITOR_LINUX
        const int ThreadCpuTimeId = 3;
        return ClockGetTime(ThreadCpuTimeId, out NativeTimespec value) == 0
            ? value.Seconds * 1000000000L + value.Nanoseconds : -1L;
#elif UNITY_STANDALONE_WIN || UNITY_EDITOR_WIN
        // GetCurrentThread returns the calling thread's pseudo-handle (-2).
        return GetThreadTimes(new IntPtr(-2), out _, out _, out long kernel, out long user)
            ? (kernel + user) * 100L : -1L;
#else
        return -1L;
#endif
    }
    private static readonly bool[] LoopInstalled = new bool[Names.Length];
    private static readonly string Root = Environment.GetEnvironmentVariable("BEES_RL_PROFILE_DIR");
    internal static bool Enabled => !string.IsNullOrEmpty(Root);
    // Explicit main-thread blocking intervals are disjoint. Arena-weighted
    // intervals describe lost arena capacity and must not be added to wall time.
    private static long _arenaWaitTicks, _arenaWaitQueuedTicks, _arenaWaitSentOnlyTicks;
    private static long _arenaQueuedTicks, _arenaSentTicks, _arenaWaitCalls, _arenaWaitQueuedCalls;
    private static long _arenaReadyToSendTicks, _arenaSentToApplyTicks, _arenaSendCount, _arenaApplyCount;
    private static bool _arenaMeasured;

    internal static void RecordArenaWait(long ticks, int queued, int sent)
    {
        _arenaMeasured = true;
        _arenaWaitTicks += ticks;
        _arenaWaitCalls++;
        if (queued > 0)
        {
            _arenaWaitQueuedTicks += ticks;
            _arenaWaitQueuedCalls++;
        }
        else if (sent > 0) _arenaWaitSentOnlyTicks += ticks;
        _arenaQueuedTicks += ticks * queued;
        _arenaSentTicks += ticks * sent;
    }

    internal static void RecordArenaSend(long ticks)
    {
        _arenaMeasured = true;
        _arenaReadyToSendTicks += ticks;
        _arenaSendCount++;
    }

    internal static void RecordArenaApply(long ticks)
    {
        _arenaSentToApplyTicks += ticks;
        _arenaApplyCount++;
    }

    private static double _nextWrite;
    private static bool _warned;
    private struct LoopBegin { }
    private struct LoopEnd { }

    // Measure the actual main-thread player-loop phases, even in non-development
    // builds where named Unity profiler markers are unavailable. Preserve every
    // original subsystem and its relative order.
    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void InstallLoop()
    {
        if (string.IsNullOrEmpty(Root) || !RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime) return;
        try
        {
            _threadCpuAvailable = ThreadCpuNanoseconds() >= 0;
        }
        catch (Exception exception)
        {
            _threadCpuAvailable = false;
            Debug.LogWarning("RL thread CPU profiling unavailable: " + exception.Message);
        }
        try
        {
            PlayerLoopSystem loop = PlayerLoop.GetCurrentPlayerLoop();
            LoopInstalled[(int)Stage.PhysicsStep] = WrapLoop(ref loop,
                typeof(UnityEngine.PlayerLoop.FixedUpdate.Physics2DFixedUpdate), Stage.PhysicsStep);
            LoopInstalled[(int)Stage.FixedScripts] = WrapLoop(ref loop,
                typeof(UnityEngine.PlayerLoop.FixedUpdate.ScriptRunBehaviourFixedUpdate), Stage.FixedScripts);
            LoopInstalled[(int)Stage.UpdateScripts] = WrapLoop(ref loop,
                typeof(UnityEngine.PlayerLoop.Update.ScriptRunBehaviourUpdate), Stage.UpdateScripts);
            LoopInstalled[(int)Stage.LateScripts] = WrapLoop(ref loop,
                typeof(UnityEngine.PlayerLoop.PreLateUpdate.ScriptRunBehaviourLateUpdate), Stage.LateScripts);
            PlayerLoop.SetPlayerLoop(loop);
        }
        catch (Exception exception)
        {
            Array.Clear(LoopInstalled, 0, LoopInstalled.Length);
            Debug.LogWarning("RL player-loop profiling unavailable: " + exception.Message);
        }
    }

    private static bool WrapLoop(ref PlayerLoopSystem parent, Type target, Stage stage)
    {
        PlayerLoopSystem[] children = parent.subSystemList;
        if (children == null) return false;
        int index = (int)stage;
        for (int i = 0; i < children.Length; i++)
        {
            if (children[i].type == target)
            {
                var list = new List<PlayerLoopSystem>(children);
                list.Insert(i, new PlayerLoopSystem
                {
                    type = typeof(LoopBegin),
                    updateDelegate = () =>
                    {
                        if (_threadCpuAvailable)
                        {
                            LoopCpuStarted[index] = ThreadCpuNanoseconds();
                            if (LoopCpuStarted[index] < 0) _threadCpuAvailable = false;
                        }
                        LoopStarted[index] = System.Diagnostics.Stopwatch.GetTimestamp();
                    }
                });
                list.Insert(i + 2, new PlayerLoopSystem
                {
                    type = typeof(LoopEnd),
                    updateDelegate = () =>
                    {
                        long started = LoopStarted[index];
                        if (started == 0) return;
                        Ticks[index] += System.Diagnostics.Stopwatch.GetTimestamp() - started;
                        if (_threadCpuAvailable)
                        {
                            long ended = ThreadCpuNanoseconds();
                            if (ended >= LoopCpuStarted[index])
                                LoopCpuNanoseconds[index] += ended - LoopCpuStarted[index];
                            else
                                _threadCpuAvailable = false;
                        }
                        Calls[index]++;
                        LoopStarted[index] = 0;
                    }
                });
                parent.subSystemList = list.ToArray();
                return true;
            }
            if (WrapLoop(ref children[i], target, stage)) return true;
        }
        return false;
    }

    internal readonly struct Scope : IDisposable
    {
        private readonly int _stage;
        private readonly long _started;
        private readonly long _cpuStarted;
        internal Scope(Stage stage)
        {
            _stage = (int)stage;
            _started = string.IsNullOrEmpty(Root) ? 0 : System.Diagnostics.Stopwatch.GetTimestamp();
            _cpuStarted = _started != 0 && _stage >= FirstOwnedStage && _threadCpuAvailable
                ? ThreadCpuNanoseconds() : -1;
        }
        public void Dispose()
        {
            if (_started == 0) return;
            Ticks[_stage] += System.Diagnostics.Stopwatch.GetTimestamp() - _started;
            Calls[_stage]++;
            if (_cpuStarted >= 0 && _threadCpuAvailable)
            {
                long ended = ThreadCpuNanoseconds();
                if (ended >= _cpuStarted)
                    LoopCpuNanoseconds[_stage] += ended - _cpuStarted;
                else
                    _threadCpuAvailable = false;
            }
        }
    }

    internal static Scope Measure(Stage stage) => new Scope(stage);

    internal static void Tick()
    {
        if (string.IsNullOrEmpty(Root)) return;
        double now = Time.realtimeSinceStartupAsDouble;
        if (now < _nextWrite) return;
        _nextWrite = now + 15;
        try
        {
            int pid = System.Diagnostics.Process.GetCurrentProcess().Id;
            var values = new Dictionary<string, object>();
            for (int i = 0; i < Names.Length; i++)
            {
                if (i >= FirstLoopStage && i <= LastLoopStage && !LoopInstalled[i]) continue;
                if (i >= FirstOwnedStage && Calls[i] == 0) continue;
                values[Names[i] + "_seconds"] = Ticks[i] / (double)System.Diagnostics.Stopwatch.Frequency;
                values[Names[i] + "_calls"] = Calls[i];
                if (i >= FirstLoopStage && _threadCpuAvailable)
                    values[Names[i] + "_main_thread_cpu_seconds"] = LoopCpuNanoseconds[i] / 1000000000d;
            }
            // Tick runs before the next scheduler scope, so both counters
            // describe completed frames. The scheduler is nested entirely
            // inside ScriptRunBehaviourUpdate.
            int update = (int)Stage.UpdateScripts;
            int scheduler = (int)Stage.OwnedScheduler;
            if (LoopInstalled[update] && Calls[scheduler] > 0)
            {
                values["residual_update_scripts_seconds"] =
                    Math.Max(0L, Ticks[update] - Ticks[scheduler]) / (double)System.Diagnostics.Stopwatch.Frequency;
                values["residual_update_scripts_calls"] = Calls[update];
                if (_threadCpuAvailable)
                    values["residual_update_scripts_main_thread_cpu_seconds"] =
                        Math.Max(0L, LoopCpuNanoseconds[update] - LoopCpuNanoseconds[scheduler]) / 1000000000d;
            }
            if (_arenaMeasured)
            {
                double frequency = System.Diagnostics.Stopwatch.Frequency;
                values["arena_wait_seconds"] = _arenaWaitTicks / frequency;
                values["arena_wait_with_queued_seconds"] = _arenaWaitQueuedTicks / frequency;
                values["arena_wait_sent_only_seconds"] = _arenaWaitSentOnlyTicks / frequency;
                values["arena_wait_queued_arena_seconds"] = _arenaQueuedTicks / frequency;
                values["arena_wait_sent_arena_seconds"] = _arenaSentTicks / frequency;
                values["arena_wait_calls"] = _arenaWaitCalls;
                values["arena_wait_with_queued_calls"] = _arenaWaitQueuedCalls;
                values["arena_ready_to_send_seconds"] = _arenaReadyToSendTicks / frequency;
                values["arena_sent_to_apply_seconds"] = _arenaSentToApplyTicks / frequency;
                values["arena_sent_boundaries"] = _arenaSendCount;
                values["arena_applied_boundaries"] = _arenaApplyCount;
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

}
