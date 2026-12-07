using Assets.Scripts;
using Assets.Scripts.Data;
using Assets.Scripts.Entities;
using Assets.Scripts.Levels;
using Assets.Scripts.Levels.Commands;
using System;
using System.Collections;
using System.Collections.Generic;

using UnityEngine;
using UnityEngine.Assertions;

namespace Assets.Scripts.Entities.Ships
{
    public sealed class QueenWaveExportState
    {
        public long sequence;
        public int next_minion_index;
        public float elapsed_seconds;
    }

    public class Queen : Ship
    {
        public ConfigData.ShipTypes MinionType = ConfigData.ShipTypes.YellowJacket;
        public int MinionCount;
        public Vector2 SpawnPoint;
        public int SpawnFrequency;
        public int TimeBetweenMinions;
        public int MinionSquadsCount = 0;
        public bool HasStartedMinionWave { get; private set; }
        public Squad CurrentMinionSquad;
        public List<Squad> MinionSquads = new List<Squad>();
        // Source wave progress is captured only by the native-scene exporter;
        // it does not participate in the coroutine's spawn decisions.
        public readonly List<QueenWaveExportState> ActiveWaveExportState =
            new List<QueenWaveExportState>();
        public readonly List<(long squadItemId, long waveSequence)> MinionSquadWaveIdentities =
            new List<(long, long)>();
        public long NextWaveSequence { get; private set; }
        public int MinionsSpawned { get; private set; }
        public int MaxConcurrentWaves { get; private set; }
        public float SecondsUntilNextWave => _spawnMinionsTimer.StartImmediate
            ? 0f : _spawnMinionsTimer.Length - _spawnMinionsTimer.Elapsed;
        public bool SpawnTimerStartImmediate => _spawnMinionsTimer.StartImmediate;
        public QueenExplosionAnimation QueenExplosionAnimation;

        //private int _maxMinionsPerSquad = 16;
        private ScaledTimer _spawnMinionsTimer = new ScaledTimer();
        private bool _isDeathAnimationPending;
        public override void Create(Stage stage)
        {
            base.Create(stage);
            //if (MinionCount > _maxMinionsPerSquad)
            //{
            //    Debug.LogError($"Queen Property [MinionCount] (MinionCount) cannot be greater than [_maxMinionsPerSquad] ({_maxMinionsPerSquad})");
            //}
            if (!Stage.IsTraining)
            {
                QueenExplosionAnimation = ShipExplosion.GetComponentInChildren<QueenExplosionAnimation>();
                QueenExplosionAnimation.Queen = this;
                QueenExplosionAnimation.Remains = ShipRemains;
                HasRemainsShip = false;
            }

            RotationSpeed = Speed * ConfigData.Configuration.RotationMultiplier / 4;
        }
        public override void Setup(Level level, FleetShip fleetShip, Squad squad, Vector2 offsetFromCenter)
        {
            base.Setup(level, fleetShip, squad, offsetFromCenter);
            if (!Stage.IsTraining)
            {
                QueenExplosionAnimation.Remains.Setup();
            }
            _spawnMinionsTimer.Reuse(SpawnFrequency, SpawnMinions, true);
            Level.AddTimer(_spawnMinionsTimer);
            //InvokeRepeating(nameof(SpawnMinions), SpawnFrequency, SpawnFrequency);
        }
        public override void ClearData()
        {
            // Minion waves are delayed coroutines. A pooled Queen must never inherit a
            // suspended spawn from its previous lifecycle.
            StopAllCoroutines();
            base.ClearData();
            MinionSquadsCount = 0;
            HasStartedMinionWave = false;
            CurrentMinionSquad = null;
            MinionSquads.Clear();
            ActiveWaveExportState.Clear();
            MinionSquadWaveIdentities.Clear();
            NextWaveSequence = 0;
            MinionsSpawned = 0;
            MaxConcurrentWaves = 0;
            _isDeathAnimationPending = false;
        }

        protected override void DropExplosionAnimation()
        {
            if (!Stage.IsTraining)
            {
                _isDeathAnimationPending = true;
            }
            base.DropExplosionAnimation();
        }

        public override bool CanReturnToPool()
        {
            return !_isDeathAnimationPending && base.CanReturnToPool();
        }

        public override void PrepareForLevelTeardown()
        {
            if (!_isDeathAnimationPending)
            {
                return;
            }

            _isDeathAnimationPending = false;
            if (!Stage.IsTraining && ShipExplosion != null)
            {
                ShipExplosion.SetActive(false);
            }
        }

        public void CompleteDeathAnimation()
        {
            _isDeathAnimationPending = false;
        }


        private void SpawnMinions()
        {
            // A wave owns one coroutine rather than one coroutine per minion. Newly spawned
            // minions receive no scripted movement orders; the RL policy owns them immediately.
            CurrentMinionSquad = null;
            HasStartedMinionWave = true;
            NextWaveSequence = checked(NextWaveSequence + 1);
            long sequence = NextWaveSequence;
            int waveMinionCount = MinionCount;
            StartCoroutine(SpawnMinionWave(waveMinionCount, sequence));
        }

        private IEnumerator SpawnMinionWave(int waveMinionCount, long sequence)
        {
            float elapsed = 0f;
            var progress = new QueenWaveExportState {
                sequence = sequence, next_minion_index = 0, elapsed_seconds = 0f,
            };
            ActiveWaveExportState.Add(progress);
            MaxConcurrentWaves = Math.Max(MaxConcurrentWaves, ActiveWaveExportState.Count);
            try
            {
                for (int shipIndex = 0; shipIndex < waveMinionCount; shipIndex++)
                {
                    float targetElapsed = shipIndex * TimeBetweenMinions;
                    while (elapsed < targetElapsed)
                    {
                        yield return null;
                        elapsed += Time.deltaTime;
                        progress.elapsed_seconds = elapsed;
                    }

                    SpawnMinion(shipIndex);
                    progress.next_minion_index = shipIndex + 1;
                }
            }
            finally { ActiveWaveExportState.Remove(progress); }
        }

        private Squad CreateMinionSquad()
        {
            // Create Squad
            Squad squad = Stage.Pool.GetSquadFromPool();
            squad.IsMinionSquad = true;
            squad.Setup(
                Level,
                Squad.SavedSquad,
                Squad.GetShootingStrategy(),
                Squad.CeaseFire,
                Squad.IsMatchingSpeed,
                Squad.ShouldChase(),
                false,
                TransientIdAllocator.GetSavedSquadId(),
                Squad.Side,
                Level.State.OriginalSquadCounts[Side - 1] + 1,
                $"{Squad.Name} - {MinionType} Spawn #{MinionSquadsCount}",
                Squad.Color
            );
            Level.State.AddSquad(squad);
            CurrentMinionSquad = squad;
            MinionSquads.Add(squad);
            MinionSquadWaveIdentities.Add((squad.ItemId, NextWaveSequence));
            MinionSquadsCount++;
            squad.IsGrowingSquad = true;
            if (!Stage.IsTrainingNueralNetwork)
            {
                squad.AddToCommandList();
            }
            return squad;
        }
        private void SpawnMinion(int shipIndex)
        {
            // Each minion is a separate timed spawn. Teammates may have died (or another Queen
            // may have spawned) since the wave began, so check capacity for every ship.
            if (global::RlOneVsOneTrainingBootstrap.GetAvailableSpawnSlots(Level, Side) == 0)
            {
                return;
            }

            //Debug.Log($"Spawning minion {MinionType} #{shipIndex}");
            Squad squad = CurrentMinionSquad;
            if (squad == null || squad.IsDead)
            {
                squad = CreateMinionSquad();
                squad.SetSquadTab();
            }
            long id = TransientIdAllocator.GetFleetShipId();
            Vector2 offset = ConfigData.QueenYellowJacketSpawnFormation[shipIndex];

            Ship ship = Level.LevelConstructor.InstantiateShip(MinionType);
            ship.IsMinionShip = true;
            ship.Setup(
                    Level,
                    new FleetShip(id, MinionType, false, false, 0, 0, 0, 0, 0, 0, 0),
                    squad,
                    offset
                );
            squad.AddShip(ship);
            ship.FleetShip = FleetShip;
            MinionsSpawned++;

            Vector2 position = GetPosition();
            ship.Transform.localPosition = Utilities.RotatePointAroundPoint(position, position + SpawnPoint, Rotation * Mathf.Deg2Rad);


        }

        public override void Kill(Ship killer, FleetShip killerFleetShip, SavedSquad killerSavedSquad, bool endKill = false)
        {
            Level.CancelTimer(_spawnMinionsTimer);
            // Once this lifecycle dies, no active wave may create children through a dead
            // or subsequently reused Queen wrapper.
            StopAllCoroutines();
            base.Kill(killer, killerFleetShip, killerSavedSquad, endKill);
        }

    }


}
