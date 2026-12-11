using System;
using System.Collections.Generic;
using UnityEngine;

namespace Assets.Scripts.Levels
{
    public partial class Level
    {
        /// <summary>
        /// Checks if any of the trigger conditions to load new ships for a level have been satisfied or not. For actual levels, this should probably be defined in some external file on a per level basis
        /// </summary>
        private void CheckTriggers()
        {
            EvaluateCampaignTriggers();
        }

        /// <summary>
        /// Advances the mission trigger graph once. Runtime uses the timer-backed
        /// CheckTriggers wrapper; deterministic scenario tools use this method so
        /// they do not need to wait for wall-clock trigger intervals.
        /// </summary>
        internal int EvaluateCampaignTriggers()
        {
            Triggers.AddRange(NextTriggers);
            NextTriggers.Clear();

            int triggeredCount = 0;
            for (int i = 0; i < Triggers.Count; i++)
            {
                Trigger trigger = Triggers[i];
                if (trigger.Conditional())
                {
                    trigger.Action();
                    triggeredCount++;
                }
            }
            for (int i = Triggers.Count - 1; i >= 0; i--)
            {
                if (Triggers[i].HasBeenTriggered)
                {
                    Triggers.RemoveAt(i);
                }
            }
            if (!HasContinuousTriggers && Triggers.Count == 0)
            {
                CancelTimer(_checkTriggersTimer);
            }
            return triggeredCount;
        }

        private int _updateIndex;
        private int _timerCollectionVersion;
        private int _loopTimerVersion = -1;

        public void CancelTimer(ScaledTimer scaledTimer)
        {
            if (Timers.Remove(scaledTimer))
            {
                _timerCollectionVersion++;
            }
            scaledTimer.IsCanceled = true;
        }

        public void AddTimer(ScaledTimer scaledTimer)
        {
            Timers.Add(scaledTimer);
            _timerCollectionVersion++;
        }

        // Preserve authored gameplay event times without letting the
        // global Animator clock advance a waiting arena. These controllers
        // have one event-bearing clip; reject ambiguous future assets rather
        // than inventing a charge or explosion duration.
        private static readonly Dictionary<(RuntimeAnimatorController Controller, string Event), AnimationEvent[]>
            _arenaAnimationEvents = new Dictionary<(RuntimeAnimatorController, string), AnimationEvent[]>();

        internal static AnimationEvent[] GetArenaAnimationEvents(Animator animator, string requiredEvent)
        {
            var controller = animator != null ? animator.runtimeAnimatorController : null;
            if (controller == null)
                throw new InvalidOperationException("Arena gameplay animation has no controller.");
            var key = (controller, requiredEvent);
            if (_arenaAnimationEvents.TryGetValue(key, out var cached))
                return cached;

            AnimationEvent[] selected = null;
            foreach (var clip in controller.animationClips)
            {
                var events = clip.events;
                if (!Array.Exists(events, item => item.functionName == requiredEvent))
                    continue;
                if (selected != null)
                    throw new InvalidOperationException("Ambiguous arena gameplay animation: " + controller.name);
                selected = events;
            }
            if (selected == null)
                throw new InvalidOperationException("Missing arena gameplay event " + requiredEvent + " in " + controller.name);
            float previous = 0f;
            foreach (var item in selected)
            {
                if (float.IsNaN(item.time) || float.IsInfinity(item.time) || item.time < previous)
                    throw new InvalidOperationException("Invalid arena animation event order: " + controller.name);
                previous = item.time;
            }
            _arenaAnimationEvents.Add(key, selected);
            return selected;
        }

        // Only manually stepped arenas use this small routine scheduler.
        // Legacy gameplay continues to use Unity coroutines unchanged.
        private sealed class ArenaRoutine
        {
            internal MonoBehaviour Owner;
            internal System.Collections.IEnumerator Body;
            internal double ReadyAt;
            internal long ReadyTick;
            internal bool Canceled;
        }

        private readonly List<ArenaRoutine> _arenaRoutines = new List<ArenaRoutine>();
        private readonly List<ArenaRoutine> _readyArenaRoutines = new List<ArenaRoutine>();
        private long _arenaRoutineTick;

        internal void StartArenaRoutine(MonoBehaviour owner, System.Collections.IEnumerator body)
        {
            if (!HasOwnedSimulationClock)
            {
                owner.StartCoroutine(body);
                return;
            }

            var routine = new ArenaRoutine { Owner = owner, Body = body };
            _arenaRoutines.Add(routine);
            ResumeArenaRoutine(routine);
        }

        private void ResumeArenaRoutine(ArenaRoutine routine)
        {
            if (routine.Canceled || routine.Owner == null || !routine.Owner.gameObject.activeInHierarchy ||
                !routine.Body.MoveNext())
            {
                routine.Canceled = true;
                return;
            }

            // A null yield resumes on the next arena update. A float
            // yield is an explicit delay in this arena's simulation time.
            // Never silently interpret an engine-owned yield instruction.
            object wait = routine.Body.Current;
            float seconds = wait == null ? 0f :
                wait is float delay && delay >= 0f && !float.IsInfinity(delay)
                    ? delay : throw new InvalidOperationException("Unsupported arena routine yield.");
            routine.ReadyAt = _ownedSimulationTime.Value + seconds;
            routine.ReadyTick = _arenaRoutineTick + 1;
        }

        internal void CancelArenaRoutines(MonoBehaviour owner)
        {
            for (int i = 0; i < _arenaRoutines.Count; i++)
                if (ReferenceEquals(_arenaRoutines[i].Owner, owner))
                    _arenaRoutines[i].Canceled = true;
        }

        private void ClearArenaRoutines()
        {
            foreach (ArenaRoutine routine in _arenaRoutines)
                routine.Canceled = true;
            _arenaRoutines.Clear();
        }

        private void AdvanceArenaRoutines()
        {
            if (!HasOwnedSimulationClock || _arenaRoutines.Count == 0)
                return;
            _readyArenaRoutines.Clear();
            foreach (ArenaRoutine routine in _arenaRoutines)
                if (!routine.Canceled && routine.ReadyTick <= _arenaRoutineTick &&
                    routine.ReadyAt <= _ownedSimulationTime.Value + 1e-7)
                    _readyArenaRoutines.Add(routine);
            // Callbacks may spawn or cancel routines or even reset this
            // arena. A snapshot prevents invalidating the active traversal.
            foreach (ArenaRoutine routine in _readyArenaRoutines)
                ResumeArenaRoutine(routine);
            _readyArenaRoutines.Clear();
            _arenaRoutines.RemoveAll(routine => routine.Canceled);
        }

        // Snapshot identities before advancing anything: collision and
        // weapon callbacks can return a pooled object and spawn a replacement
        // during the same tick. Never tick the new lifecycle through a stale entry.
        private readonly List<(Assets.Scripts.Entities.Ships.Ship Ship, long Id)> _arenaTickShips =
            new List<(Assets.Scripts.Entities.Ships.Ship, long)>();
        private readonly List<(Assets.Scripts.Entities.Projectiles.Projectile Projectile, long Id)> _arenaTickProjectiles =
            new List<(Assets.Scripts.Entities.Projectiles.Projectile, long)>();
        internal bool IsAdvancingArenaFixedScripts { get; private set; }

        internal void AdvanceArenaFixedScripts()
        {
            if (!HasOwnedSimulationClock || IsAdvancingArenaFixedScripts || State == null)
                throw new InvalidOperationException("Arena fixed-step ownership is invalid.");

            IsAdvancingArenaFixedScripts = true;
            try
            {
                _arenaTickShips.Clear();
                _arenaTickProjectiles.Clear();
                foreach (var ship in State.GetShips())
                    if (ship != null && !ship.IsDead && ship.isActiveAndEnabled)
                        _arenaTickShips.Add((ship, ship.Id));
                foreach (var projectile in State.Projectiles)
                    if (projectile != null && !projectile.IsDead && projectile.isActiveAndEnabled)
                        _arenaTickProjectiles.Add((projectile, projectile.Id));

                foreach (var entry in _arenaTickShips)
                {
                    var ship = entry.Ship;
                    if (ship == null || ship.Level != this || ship.Id != entry.Id ||
                        ship.IsDead || !ship.isActiveAndEnabled)
                        continue;
                    ship.AdvanceArenaFixedScripts();
                }
                foreach (var entry in _arenaTickShips)
                {
                    var ship = entry.Ship;
                    if (ship == null || ship.Level != this || ship.Id != entry.Id ||
                        ship.IsDead || !ship.isActiveAndEnabled)
                        continue;
                    foreach (var turret in ship.Turrets)
                        if (turret != null && turret.isActiveAndEnabled)
                            turret.AdvanceArenaFixedScripts();
                }
                foreach (var entry in _arenaTickProjectiles)
                {
                    var projectile = entry.Projectile;
                    if (projectile != null && projectile.Level == this && projectile.Id == entry.Id &&
                        !projectile.IsDead && projectile.isActiveAndEnabled)
                        projectile.AdvanceArenaFixedScripts();
                }
            }
            finally
            {
                IsAdvancingArenaFixedScripts = false;
                _arenaTickShips.Clear();
                _arenaTickProjectiles.Clear();
            }
        }

        // The scheduler calls this only after every action required by
        // this arena's current decision boundary has been delivered.
        // Never manually simulate the default scene: that would advance
        // all other arenas as well.
        internal void AdvanceOwnedArenaTick()
        {
            var physics = ArenaPhysicsScene;
            if (!HasOwnedSimulationClock || !physics.IsValid() ||
                physics.Equals(Physics2D.defaultPhysicsScene) || State == null)
                throw new InvalidOperationException("Independent arena requires an owned clock and physics world.");

            AdvanceOwnedSimulationClock();
            if (Stage.PrimaryLevel != this)
                global::RlOneVsOneMultiArenaBootstrap.ConstrainArena(this);
            using (global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.OwnedFixedScripts))
                AdvanceArenaFixedScripts();
            if (Stage.PrimaryLevel == this)
                global::RlOneVsOneMultiArenaBootstrap.ConstrainArena(this);
            using (global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.OwnedPhysics))
            {
                if (!physics.Simulate(_ownedSimulationDelta))
                    throw new InvalidOperationException("Arena physics step failed.");
            }
            global::RlOneVsOneEpisodeCoordinator.AdvanceArenaUpdate(this);
            AdvanceGameplayUpdate();
        }

        private readonly List<ScaledTimer> _loopTimers = new List<ScaledTimer>();
        void Update()
        {
            // A newly instantiated level is not a runnable simulation
            // until Level.Setup has constructed its GameState.
            if (State != null && !HasOwnedSimulationClock)
                AdvanceGameplayUpdate();
        }

        internal void AdvanceGameplayUpdate()
        {
            if (HasOwnedSimulationClock)
                _arenaRoutineTick++;
            using var profile = global::RlTrainingStageProfile.Measure(global::RlTrainingStageProfile.Stage.LevelUpdate);
            if (State.GameOver && !State.LevelEnded)
            {
                LevelOver();
                return;
            }
            if ((State.IsPaused || ConfigData.SocketManager.NetworkDisconnection.IsOpen || !IsLevelConnectedToServer) && !Stage.IsTraining)
            {
                if (IsPausedByTester && Stage.InputManager.HasPauseInput() && Time.realtimeSinceStartup - TimePaused > 1)
                {
                    IsPausedByTester = false;
                    TimePaused = Time.realtimeSinceStartup;
                    UnPause();
                }
            }
            else
            {
                if (!_hasSetTimeoutTimer)
                {
                    _hasSetTimeoutTimer = true;
                    int timeout = global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage)
                        ? global::RlOneVsOneTrainingBootstrap.OptionsFor(this).EpisodeTimeoutSeconds
                        : Stage.TimeoutTime;
                    if (timeout > 0)
                    {
                        _timeoutTimer.Reuse(timeout, LevelTimeOut);
                        AddTimer(_timeoutTimer);
                    }
                }
                if (HasObstacles)
                {
                    Pathfinder.Update();
                }
                UpdateTimers();
                AdvanceArenaRoutines();
            }
        }

        public void UpdateTimers() => UpdateTimers(SimulationDeltaTime);

        internal void UpdateTimers(float deltaTime)
        {
            if (Timers.Count == 0)
            {
                return;
            }

            if (_loopTimerVersion != _timerCollectionVersion)
            {
                _loopTimers.Clear();
                _loopTimers.AddRange(Timers);
                _loopTimerVersion = _timerCollectionVersion;
            }

            for (_updateIndex = 0; _updateIndex < _loopTimers.Count; _updateIndex++)
            {
                ScaledTimer timer = _loopTimers[_updateIndex];
                if (timer.Update(deltaTime) && !timer.IsRecurring && !timer.IsCanceled)
                {
                    CancelTimer(timer);
                }
            }
        }

        private ScaledTimer _saveAndEndHalfSecond = new ScaledTimer();
        private ScaledTimer _saveAndEndFiveSecond = new ScaledTimer();

        private void RecordPlayerLevelResult()
        {
            if (Stage.IsTraining)
            {
                DidUserWin = false;
                return;
            }

            if (WinningSide == ConfigData.Configuration.HumanSide)
            {
                if (ConfigData.CurrentGameMode == ConfigData.GameModes.FreePlay)
                {
                    ConfigData.UserProgressData.HumanFreePlayWins++;
                }
                else if (ConfigData.CurrentGameMode == ConfigData.GameModes.Challenge)
                {
                    ConfigData.UserProgressData.HumanChallengeWins++;
                }
                else if (ConfigData.CurrentGameMode == ConfigData.GameModes.FishTank)
                {
                    ConfigData.UserProgressData.HumanFishTankWins++;
                }
            }
            else if (WinningSide == ConfigData.Configuration.BeeSide)
            {
                if (ConfigData.CurrentGameMode == ConfigData.GameModes.FreePlay)
                {
                    ConfigData.UserProgressData.BeeFreePlayWins++;
                }
                else if (ConfigData.CurrentGameMode == ConfigData.GameModes.Challenge)
                {
                    ConfigData.UserProgressData.BeeChallengeWins++;
                }
                else if (ConfigData.CurrentGameMode == ConfigData.GameModes.FishTank)
                {
                    ConfigData.UserProgressData.BeeFishTankWins++;
                }
            }

            if (ConfigData.CurrentGameMode == ConfigData.GameModes.Challenge)
            {
                Stage.Menus.UpdateScore(ConfigData.UserProgressData.HumanChallengeWins, ConfigData.UserProgressData.BeeChallengeWins);
            }
            else if (ConfigData.CurrentGameMode == ConfigData.GameModes.FreePlay)
            {
                Stage.Menus.UpdateScore(ConfigData.UserProgressData.HumanFreePlayWins, ConfigData.UserProgressData.BeeFreePlayWins);
            }
            else if (ConfigData.CurrentGameMode == ConfigData.GameModes.FishTank)
            {
                Stage.Menus.UpdateScore(ConfigData.UserProgressData.HumanFishTankWins, ConfigData.UserProgressData.BeeFishTankWins);
            }

            DidUserWin = WinningSide == ConfigData.Configuration.UserSide;
            ConfigData.UserProgressData.Save();
        }

        /// <summary>
        /// Ends the level and marks the winner
        /// </summary>
        public void LevelOver()
        {
            if (global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage))
            {
                global::RlOneVsOneEpisodeCoordinator.CompleteElimination(this);
            }

            if (!Stage.IsTrainingNueralNetwork)
            {
                State.LevelEnded = true;
                Pause();

                State.GetAllSquads().ForEach((squad) =>
                {
                    if (squad.HasCommand)
                    {
                        squad.GetCommand().SetFinalize("Level ended");
                    }
                });

                if (State.IsSideKilled(ConfigData.Configuration.BeeSide) && !State.IsSideKilled(ConfigData.Configuration.HumanSide))
                {
                    WinningSide = ConfigData.Configuration.HumanSide;
                }
                else if (State.IsSideKilled(ConfigData.Configuration.HumanSide) && !State.IsSideKilled(ConfigData.Configuration.BeeSide))
                {
                    WinningSide = ConfigData.Configuration.BeeSide;
                }
                else if (ConfigData.CurrentGameMode != ConfigData.GameModes.Campaign)
                {
                    if (State.IsSideKilled(ConfigData.Configuration.HumanSide) && State.IsSideKilled(ConfigData.Configuration.BeeSide))
                    {
                        Debug.LogError("Both sides are dead!");
                    }
                    else
                    {
                        Debug.LogError("Neither side is dead!");
                    }
                }

                RecordPlayerLevelResult();
                UnPause();
            }

            if (ActivateCollisionAsteroids)
            {
                CancelTimer(_asteroidSpawnTimer);
            }

            if (Stage.IsTrainingNueralNetwork)
            {
                ResetLevel(false);
            }
            else
            {
                if (Stage.IsTrainingHiveMind)
                {
                    SaveAndEnd();
                }
                else if (!IsLevelConnectedToServer)
                {
                    // Campaign CloseLevel disconnects the completed level before its final dialogue.
                    // Once disconnected, Update intentionally stops advancing level timers, so a
                    // delayed SaveAndEnd timer can never fire. Complete teardown synchronously here.
                    SaveAndEnd();
                }
                else
                {
                    if (State.FireBargeExplosions.Count > 0)
                    {
                        _saveAndEndFiveSecond.Reuse(5f, SaveAndEnd);
                        AddTimer(_saveAndEndFiveSecond);
                    }
                    else
                    {
                        _saveAndEndHalfSecond.Reuse(.5f, SaveAndEnd);
                        AddTimer(_saveAndEndHalfSecond);
                    }
                }
            }
        }
    }
}
