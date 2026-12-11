using Assets.Scripts;
using Assets.Scripts.Data;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Levels;
using System;
using System.Collections.Generic;
using UnityEngine;

/// <summary>
/// Collects compact, episode-scoped combat diagnostics for RL training. Events update in-memory
/// counters only; the coordinator appends one formatted snapshot to the existing episode log line.
/// Mutable diagnostics are partitioned by Level so simultaneous arenas remain independent.
/// </summary>
internal static class RlOneVsOneEpisodeDiagnostics
{
    internal readonly struct EnvironmentSnapshot
    {
        internal readonly bool StaticObstaclesEnabled;
        internal readonly bool CollisionAsteroidsEnabled;
        internal readonly bool MiningAsteroidsEnabled;
        internal readonly bool StaticLayoutEmpty;
        internal readonly int StaticObstacleCount;
        internal readonly float StaticObstacleAreaFraction;
        internal readonly int CollisionAsteroidsSpawned;
        internal readonly int MiningAsteroidsSpawned;
        internal readonly int BeeStaticObstacleContacts;
        internal readonly int HumanStaticObstacleContacts;
        internal readonly int BeeStaticObstacleDeaths;
        internal readonly int HumanStaticObstacleDeaths;
        internal readonly int BeeMapBorderContacts;
        internal readonly int HumanMapBorderContacts;
        internal readonly int BeeMapBorderDeaths;
        internal readonly int HumanMapBorderDeaths;
        internal readonly int BeeCollisionAsteroidHits;
        internal readonly int HumanCollisionAsteroidHits;
        internal readonly int BeeCollisionAsteroidDamage;
        internal readonly int HumanCollisionAsteroidDamage;
        internal readonly int BeeCollisionAsteroidDeaths;
        internal readonly int HumanCollisionAsteroidDeaths;
        internal readonly int BeeMiningEvents;
        internal readonly int HumanMiningEvents;
        internal readonly int BeeResourcesMined;
        internal readonly int HumanResourcesMined;
        internal readonly int BeeMiningAsteroidsMined;
        internal readonly int HumanMiningAsteroidsMined;
        internal readonly int BeeMiningAsteroidsDepleted;
        internal readonly int HumanMiningAsteroidsDepleted;

        private EnvironmentSnapshot(ArenaState state)
        {
            StaticObstaclesEnabled = state.StaticObstaclesEnabled;
            CollisionAsteroidsEnabled = state.CollisionAsteroidsEnabled;
            MiningAsteroidsEnabled = state.MiningAsteroidsEnabled;
            StaticLayoutEmpty = state.StaticLayoutEmpty;
            StaticObstacleCount = state.StaticObstacleCount;
            StaticObstacleAreaFraction = state.StaticObstacleAreaFraction;
            CollisionAsteroidsSpawned = state.CollisionAsteroidsSpawned;
            MiningAsteroidsSpawned = state.MiningAsteroidsSpawned;
            BeeStaticObstacleContacts = state.StaticObstacleContacts[0];
            HumanStaticObstacleContacts = state.StaticObstacleContacts[1];
            BeeStaticObstacleDeaths = state.StaticObstacleDeaths[0];
            HumanStaticObstacleDeaths = state.StaticObstacleDeaths[1];
            BeeMapBorderContacts = state.MapBorderContacts[0];
            HumanMapBorderContacts = state.MapBorderContacts[1];
            BeeMapBorderDeaths = state.MapBorderDeaths[0];
            HumanMapBorderDeaths = state.MapBorderDeaths[1];
            BeeCollisionAsteroidHits = state.CollisionAsteroidHits[0];
            HumanCollisionAsteroidHits = state.CollisionAsteroidHits[1];
            BeeCollisionAsteroidDamage = state.CollisionAsteroidDamage[0];
            HumanCollisionAsteroidDamage = state.CollisionAsteroidDamage[1];
            BeeCollisionAsteroidDeaths = state.CollisionAsteroidDeaths[0];
            HumanCollisionAsteroidDeaths = state.CollisionAsteroidDeaths[1];
            BeeMiningEvents = state.MiningEvents[0];
            HumanMiningEvents = state.MiningEvents[1];
            BeeResourcesMined = state.ResourcesMined[0];
            HumanResourcesMined = state.ResourcesMined[1];
            BeeMiningAsteroidsMined = state.MinedAsteroidIds[0].Count;
            HumanMiningAsteroidsMined = state.MinedAsteroidIds[1].Count;
            BeeMiningAsteroidsDepleted = state.DepletedMiningAsteroidIds[0].Count;
            HumanMiningAsteroidsDepleted = state.DepletedMiningAsteroidIds[1].Count;
        }

        internal static EnvironmentSnapshot FromLevel(Level level)
        {
            return TryGetState(level, out ArenaState state)
                ? new EnvironmentSnapshot(state)
                : default;
        }
    }

    private sealed class RootShipRecord
    {
        internal long Id;
        internal string Type;
    }

    // Count ships rather than damage events, so each tracked ship has exactly one outcome.
    private struct CompactShipOutcomes
    {
        internal int Total, Enemy, Self, Friendly, Border, Static, Asteroid, Other, WarpReturn, Alive, TimeoutAlive;

        internal void Add(string cause, bool timedOut)
        {
            Total++;
            if (cause == null)
            {
                if (timedOut) TimeoutAlive++;
                else Alive++;
            }
            else if (cause.StartsWith("enemy-", StringComparison.Ordinal)) Enemy++;
            else if (cause.StartsWith("friendly-", StringComparison.Ordinal)) Friendly++;
            else if (cause == "self" || cause.StartsWith("self_", StringComparison.Ordinal) ||
                     cause.StartsWith("self-", StringComparison.Ordinal)) Self++;
            else if (cause == "map_border") Border++;
            else if (cause == "static_obstacle") Static++;
            else if (cause == "collision_asteroid") Asteroid++;
            else if (cause == "warp_return") WarpReturn++;
            else Other++;
        }

        public override string ToString()
        {
            return $"total:{Total},enemy:{Enemy},self:{Self},friendly:{Friendly},border:{Border},static:{Static},asteroid:{Asteroid},other:{Other},warp_return:{WarpReturn},alive:{Alive},timeout_alive:{TimeoutAlive}";
        }
    }

    private sealed class ChildSummary
    {
        internal int Spawned;
        internal int Alive;
        internal int Damage;
    }

    private sealed class ShipTypeCounters
    {
        internal long Ships, Shots, Hits, CompletedShots, NearMisses, DamageDealt, DamageReceived, AimSamples;
        internal double AimErrorSum;
    }

    private sealed class ShipLifetime
    {
        internal ConfigData.ShipTypes Type;
        internal float Started, Ended = -1f;
    }

    private sealed class ArenaState
    {
        internal readonly Level Level;
        internal readonly int BeeSide;
        internal readonly int HumanSide;
        // Allocated only when explicitly requested for managed training.
        internal Dictionary<ConfigData.ShipTypes, ShipTypeCounters>[] TypeCounters;
        internal Dictionary<long, ShipLifetime>[] Lifetimes;
        internal readonly Dictionary<long, RootShipRecord>[] RootShips =
        {
            new Dictionary<long, RootShipRecord>(),
            new Dictionary<long, RootShipRecord>()
        };
        internal readonly HashSet<long>[] InitialShipIds =
        {
            new HashSet<long>(),
            new HashSet<long>()
        };
        internal readonly string[] LastDeathCause = new string[2];
        internal readonly Dictionary<long, string>[] ChildShipTypes =
        {
            new Dictionary<long, string>(),
            new Dictionary<long, string>()
        };
        internal readonly Dictionary<string, int>[] DamageSources =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly Dictionary<string, int>[] DamageByShipType =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly Dictionary<string, int>[] ChildDamageByShipType =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly Dictionary<string, int>[] SpecialActions =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly Dictionary<long, string>[] DeathCauses =
        {
            new Dictionary<long, string>(),
            new Dictionary<long, string>()
        };
        internal readonly int[] StrikerReloads = new int[2];
        internal readonly int[] SelfDamage = new int[2];
        internal readonly int[] FriendlyDamage = new int[2];
        internal readonly int[] UnattributedDamage = new int[2];
        internal readonly int[] StaticObstacleContacts = new int[2];
        internal readonly int[] StaticObstacleDeaths = new int[2];
        internal readonly int[] MapBorderContacts = new int[2];
        internal readonly int[] MapBorderDeaths = new int[2];
        internal readonly int[] CollisionAsteroidHits = new int[2];
        internal readonly int[] CollisionAsteroidDamage = new int[2];
        internal readonly int[] CollisionAsteroidDeaths = new int[2];
        internal readonly int[] CollisionAsteroidProjectileKills = new int[2];
        internal readonly int[] CollisionAsteroidProjectileShardKills = new int[2];
        internal readonly int[] MiningEvents = new int[2];
        internal readonly int[] ResourcesMined = new int[2];
        internal readonly Dictionary<string, int>[] StaticObstacleDeathsByShipType =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly Dictionary<string, int>[] MapBorderDeathsByShipType =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly Dictionary<string, int>[] CollisionAsteroidDeathsByShipType =
        {
            new Dictionary<string, int>(StringComparer.Ordinal),
            new Dictionary<string, int>(StringComparer.Ordinal)
        };
        internal readonly HashSet<int>[] MinedAsteroidIds =
        {
            new HashSet<int>(),
            new HashSet<int>()
        };
        internal readonly HashSet<int>[] DepletedMiningAsteroidIds =
        {
            new HashSet<int>(),
            new HashSet<int>()
        };
        internal bool StaticObstaclesEnabled;
        internal bool CollisionAsteroidsEnabled;
        internal bool MiningAsteroidsEnabled;
        internal bool StaticLayoutEmpty;
        internal int StaticObstacleCount;
        internal float StaticObstacleAreaFraction;
        internal int CollisionAsteroidsSpawned;
        internal int MiningAsteroidsSpawned;

        internal ArenaState(Level level, int beeSide, int humanSide)
        {
            Level = level;
            BeeSide = beeSide;
            HumanSide = humanSide;
        }
    }

    private static readonly Dictionary<Level, ArenaState> States = new Dictionary<Level, ArenaState>();

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void ResetStateRegistry()
    {
        States.Clear();
    }

    internal static void Begin(Level level)
    {
        if (level == null || level.State == null || ConfigData.Configuration == null)
        {
            return;
        }

        ArenaState state = new ArenaState(
            level,
            ConfigData.Configuration.BeeSide,
            ConfigData.Configuration.HumanSide);
        States[level] = state;
        var options = RlOneVsOneTrainingBootstrap.OptionsFor(level);
        if (options.MetricLoggingControlled && (options.EpisodeLogCategories & RlEpisodeLogCategory.ShipTypes) != 0)
        {
            state.TypeCounters = new[] { new Dictionary<ConfigData.ShipTypes, ShipTypeCounters>(), new Dictionary<ConfigData.ShipTypes, ShipTypeCounters>() };
            state.Lifetimes = new[] { new Dictionary<long, ShipLifetime>(), new Dictionary<long, ShipLifetime>() };
        }
        CaptureEnvironmentBaseline(state);
        RlOneVsOneCombatTelemetry.Begin(level);

        CaptureInitialSide(state, level.State.GetShips(state.BeeSide), 0);
        CaptureInitialSide(state, level.State.GetShips(state.HumanSide), 1);
    }

    internal static void End(Level level)
    {
        if (level == null)
        {
            return;
        }

        RlOneVsOneCombatTelemetry.End(level);
        States.Remove(level);
    }

    /// <summary>
    /// Kept as a compatibility hook for the coordinator. Initial ships are captured in Begin and
    /// newly spawned ships register from GameState.AddShip, so this no longer performs a per-frame fleet scan.
    /// </summary>
    internal static void Track(Level level)
    {
        if (level == null || !States.ContainsKey(level))
        {
            return;
        }
    }

    /// <summary>
    /// Allows ship lifecycle and event paths to register a newly spawned ship immediately.
    /// </summary>
    internal static void TrackShip(Ship ship)
    {
        if (!TryGetSideIndex(ship, out ArenaState state, out int sideIndex))
        {
            return;
        }
        TrackShip(state, ship, sideIndex);
    }

    /// <summary>
    /// Records actual health damage. Enemy damage is broken down both by broad mechanism and by
    /// attacking ship type. Same-side damage is kept separate so it cannot masquerade as damage done.
    /// </summary>
    internal static void RecordAttributedDamage(Ship sourceShip, Ship target, int damage, string source = "gun")
    {
        if (!TryGetSideIndex(sourceShip, out ArenaState sourceState, out int sourceIndex) ||
            !TryGetSideIndex(target, out ArenaState targetState, out int targetIndex) ||
            sourceState != targetState)
        {
            return;
        }

        TrackShip(sourceState, sourceShip, sourceIndex);
        TrackShip(sourceState, target, targetIndex);
        int appliedDamage = Mathf.Max(0, damage);
        if (appliedDamage <= 0)
        {
            return;
        }

        if (sourceState.TypeCounters != null)
        {
            TypeCountersFor(sourceState, targetIndex, target.ShipType).DamageReceived += appliedDamage;
            if (sourceIndex != targetIndex)
                TypeCountersFor(sourceState, sourceIndex, sourceShip.ShipType).DamageDealt += appliedDamage;
        }
        if (sourceShip.Side != target.Side)
        {
            RlOneVsOneCombatTelemetry.RecordHit(sourceShip, target, appliedDamage);
            string sourceName = string.IsNullOrEmpty(source) ? "other" : source;
            string shipType = sourceShip.ShipType.ToString();
            Increment(sourceState.DamageSources[sourceIndex], sourceName, appliedDamage);
            Increment(sourceState.DamageByShipType[sourceIndex], shipType, appliedDamage);
            if (sourceState.ChildShipTypes[sourceIndex].ContainsKey(sourceShip.Id))
            {
                Increment(sourceState.ChildDamageByShipType[sourceIndex], shipType, appliedDamage);
            }
            return;
        }

        if (sourceShip.Id == target.Id)
        {
            sourceState.SelfDamage[sourceIndex] += appliedDamage;
        }
        else
        {
            sourceState.FriendlyDamage[sourceIndex] += appliedDamage;
        }
    }

    /// <summary>
    /// Records damage that does not have a normal attacker path, such as hazards or explicit
    /// self-damage. The optional source label is intentionally not emitted as a separate field;
    /// self/friendly/unattributed totals stay compact and unambiguous.
    /// </summary>
    internal static void RecordUnattributedDamage(Ship target, int damage, string source = "other", bool selfInflicted = false)
    {
        if (!TryGetSideIndex(target, out ArenaState state, out int sideIndex))
        {
            return;
        }

        TrackShip(state, target, sideIndex);
        int appliedDamage = Mathf.Max(0, damage);
        if (appliedDamage <= 0)
        {
            return;
        }

        if (state.TypeCounters != null)
            TypeCountersFor(state, sideIndex, target.ShipType).DamageReceived += appliedDamage;

        if (string.Equals(source, "static_obstacle", StringComparison.Ordinal))
        {
            state.StaticObstacleContacts[sideIndex]++;
            if (target.Health <= 0)
            {
                state.StaticObstacleDeaths[sideIndex]++;
                Increment(state.StaticObstacleDeathsByShipType[sideIndex], target.ShipType.ToString(), 1);
                RecordEnvironmentDeathCause(state, target, sideIndex, "static_obstacle");
            }
        }
        else if (string.Equals(source, "map_border", StringComparison.Ordinal))
        {
            state.MapBorderContacts[sideIndex]++;
            if (target.Health <= 0)
            {
                state.MapBorderDeaths[sideIndex]++;
                Increment(state.MapBorderDeathsByShipType[sideIndex], target.ShipType.ToString(), 1);
                RecordEnvironmentDeathCause(state, target, sideIndex, "map_border");
            }
        }
        else if (string.Equals(source, "collision_asteroid", StringComparison.Ordinal))
        {
            state.CollisionAsteroidHits[sideIndex]++;
            state.CollisionAsteroidDamage[sideIndex] += appliedDamage;
            if (target.Health <= 0)
            {
                state.CollisionAsteroidDeaths[sideIndex]++;
                Increment(state.CollisionAsteroidDeathsByShipType[sideIndex], target.ShipType.ToString(), 1);
                RecordEnvironmentDeathCause(state, target, sideIndex, "collision_asteroid");
            }
        }

        if (selfInflicted)
        {
            state.SelfDamage[sideIndex] += appliedDamage;
        }
        else
        {
            state.UnattributedDamage[sideIndex] += appliedDamage;
        }
    }

    internal static void RecordMiningOutcome(Ship ship, MiningAsteroid asteroid, int amountMined, bool depleted)
    {
        if (!TryGetSideIndex(ship, out ArenaState state, out int sideIndex) || amountMined <= 0)
        {
            return;
        }

        TrackShip(state, ship, sideIndex);
        state.MiningEvents[sideIndex]++;
        state.ResourcesMined[sideIndex] += amountMined;
        if (asteroid != null)
        {
            state.MinedAsteroidIds[sideIndex].Add(asteroid.Id);
            if (depleted)
            {
                state.DepletedMiningAsteroidIds[sideIndex].Add(asteroid.Id);
            }
        }
    }

    internal static void RecordCollisionAsteroidSpawned(Level level)
    {
        if (TryGetState(level, out ArenaState state))
        {
            state.CollisionAsteroidsSpawned++;
        }
    }

    internal static EnvironmentSnapshot GetEnvironmentSnapshot(Level level)
    {
        return EnvironmentSnapshot.FromLevel(level);
    }

    // Called at the lethal projectile impact, before the asteroid returns to its pool.
    // Projectile explosions use the same damage path, so count both bullets and blast hits.
    internal static void RecordCollisionAsteroidProjectileKill(Ship shooter, CollisionAsteroid asteroid)
    {
        if (asteroid == null || !TryGetSideIndex(shooter, out ArenaState state, out int sideIndex) ||
            asteroid.Level != state.Level)
        {
            return;
        }

        state.CollisionAsteroidProjectileKills[sideIndex]++;
        if (asteroid.IsShard)
        {
            state.CollisionAsteroidProjectileShardKills[sideIndex]++;
        }
    }

    internal static string BuildEnvironmentEpisodeFields(Level level)
    {
        if (!TryGetState(level, out ArenaState state))
        {
            return "env_static=0 env_collision=0 env_mining=0 static_obstacles=0 static_obstacle_area_fraction=0.0000 static_layout_empty=0 " +
                   "collision_asteroids_spawned=0 mining_asteroids_spawned=0 " +
                   "bee_static_contacts=0 human_static_contacts=0 bee_static_deaths=0 human_static_deaths=0 " +
                   "bee_border_contacts=0 human_border_contacts=0 bee_border_deaths=0 human_border_deaths=0 " +
                   "bee_asteroid_hits=0 human_asteroid_hits=0 bee_asteroid_damage=0 human_asteroid_damage=0 bee_asteroid_deaths=0 human_asteroid_deaths=0 " +
                   "bee_asteroid_projectile_kills=0 human_asteroid_projectile_kills=0 bee_asteroid_projectile_shard_kills=0 human_asteroid_projectile_shard_kills=0 " +
                   "bee_mining_events=0 human_mining_events=0 bee_resources_mined=0 human_resources_mined=0 " +
                   "bee_mining_asteroids_mined=0 human_mining_asteroids_mined=0 bee_mining_asteroids_depleted=0 human_mining_asteroids_depleted=0";
        }

        return $"env_static={(state.StaticObstaclesEnabled ? 1 : 0)} env_collision={(state.CollisionAsteroidsEnabled ? 1 : 0)} env_mining={(state.MiningAsteroidsEnabled ? 1 : 0)} " +
               $"static_obstacles={state.StaticObstacleCount} static_obstacle_area_fraction={state.StaticObstacleAreaFraction:F4} static_layout_empty={(state.StaticLayoutEmpty ? 1 : 0)} " +
               $"collision_asteroids_spawned={state.CollisionAsteroidsSpawned} mining_asteroids_spawned={state.MiningAsteroidsSpawned} " +
               $"bee_static_contacts={state.StaticObstacleContacts[0]} human_static_contacts={state.StaticObstacleContacts[1]} " +
               $"bee_static_deaths={state.StaticObstacleDeaths[0]} human_static_deaths={state.StaticObstacleDeaths[1]} " +
               $"bee_border_contacts={state.MapBorderContacts[0]} human_border_contacts={state.MapBorderContacts[1]} " +
               $"bee_border_deaths={state.MapBorderDeaths[0]} human_border_deaths={state.MapBorderDeaths[1]} " +
               $"bee_asteroid_hits={state.CollisionAsteroidHits[0]} human_asteroid_hits={state.CollisionAsteroidHits[1]} " +
               $"bee_asteroid_damage={state.CollisionAsteroidDamage[0]} human_asteroid_damage={state.CollisionAsteroidDamage[1]} " +
               $"bee_asteroid_deaths={state.CollisionAsteroidDeaths[0]} human_asteroid_deaths={state.CollisionAsteroidDeaths[1]} " +
               $"bee_asteroid_projectile_kills={state.CollisionAsteroidProjectileKills[0]} human_asteroid_projectile_kills={state.CollisionAsteroidProjectileKills[1]} " +
               $"bee_asteroid_projectile_shard_kills={state.CollisionAsteroidProjectileShardKills[0]} human_asteroid_projectile_shard_kills={state.CollisionAsteroidProjectileShardKills[1]} " +
               $"bee_mining_events={state.MiningEvents[0]} human_mining_events={state.MiningEvents[1]} " +
               $"bee_resources_mined={state.ResourcesMined[0]} human_resources_mined={state.ResourcesMined[1]} " +
               $"bee_mining_asteroids_mined={state.MinedAsteroidIds[0].Count} human_mining_asteroids_mined={state.MinedAsteroidIds[1].Count} " +
               $"bee_mining_asteroids_depleted={state.DepletedMiningAsteroidIds[0].Count} human_mining_asteroids_depleted={state.DepletedMiningAsteroidIds[1].Count}";
    }

    internal static void RecordSpecialAction(Ship ship, string action)
    {
        if (!TryGetSideIndex(ship, out ArenaState state, out int sideIndex) || string.IsNullOrEmpty(action))
        {
            return;
        }

        TrackShip(state, ship, sideIndex);
        Increment(state.SpecialActions[sideIndex], action, 1);
    }

    internal static void RecordStrikerReplenished(Striker striker)
    {
        if (!TryGetSideIndex(striker, out ArenaState state, out int sideIndex))
        {
            return;
        }

        TrackShip(state, striker, sideIndex);
        state.StrikerReloads[sideIndex]++;
    }

    internal static void RecordShipDeath(Ship victim, Ship killer, bool endKill, string causeOverride = null)
    {
        if (!TryGetSideIndex(victim, out ArenaState state, out int sideIndex))
        {
            return;
        }

        TrackShip(state, victim, sideIndex);
        if ((!state.RootShips[sideIndex].ContainsKey(victim.Id) && !state.ChildShipTypes[sideIndex].ContainsKey(victim.Id)) ||
            state.DeathCauses[sideIndex].ContainsKey(victim.Id))
        {
            return;
        }

        string cause = causeOverride;
        if (string.IsNullOrEmpty(cause))
        {
            if (endKill)
            {
                cause = "warp_return";
            }
            else if (killer == null)
            {
                cause = "unattributed";
            }
            else if (killer.Id == victim.Id)
            {
                cause = "self";
            }
            else if (killer.Side == victim.Side)
            {
                cause = $"friendly-{killer.ShipType}";
            }
            else
            {
                cause = $"enemy-{killer.ShipType}";
            }
        }
        state.DeathCauses[sideIndex][victim.Id] = cause;
        EndShipLifetime(state, sideIndex, victim.Id);
        state.LastDeathCause[sideIndex] = cause;
    }

    // Emitted on every episode; the detailed per-type root outcomes remain sampled.
    internal static string BuildCompactShipOutcomeFields(Level level, bool timedOut)
    {
        if (!TryGetState(level, out ArenaState state))
        {
            return "bee_ship_outcomes=none bee_root_outcome_counts=none human_ship_outcomes=none human_root_outcome_counts=none";
        }

        return FormatCompactSideOutcomes(state, 0, "bee", timedOut) + " " +
               FormatCompactSideOutcomes(state, 1, "human", timedOut);
    }

    private static string FormatCompactSideOutcomes(ArenaState state, int sideIndex, string sideName, bool timedOut)
    {
        CompactShipOutcomes roots = default;
        CompactShipOutcomes all = default;
        foreach (RootShipRecord root in state.RootShips[sideIndex].Values)
        {
            state.DeathCauses[sideIndex].TryGetValue(root.Id, out string cause);
            roots.Add(cause, timedOut);
            all.Add(cause, timedOut);
        }
        foreach (long id in state.ChildShipTypes[sideIndex].Keys)
        {
            state.DeathCauses[sideIndex].TryGetValue(id, out string cause);
            all.Add(cause, timedOut);
        }
        return $"{sideName}_ship_outcomes={all} {sideName}_root_outcome_counts={roots}";
    }

    internal static string BuildFireBargeEpisodeFields(Level level, bool timedOut)
    {
        if (!TryGetState(level, out ArenaState state))
        {
            return "bee_fire_barges=0 bee_fire_barge_self_detonations=0 bee_fire_barge_border_deaths=0 " +
                   "bee_fire_barge_static_deaths=0 bee_fire_barge_asteroid_deaths=0 bee_fire_barge_enemy_deaths=0 " +
                   "bee_fire_barge_other_deaths=0 bee_fire_barge_alive=0 bee_fire_barge_timeout_alive=0 " +
                   "human_fire_barges=0 human_fire_barge_self_detonations=0 human_fire_barge_border_deaths=0 " +
                   "human_fire_barge_static_deaths=0 human_fire_barge_asteroid_deaths=0 human_fire_barge_enemy_deaths=0 " +
                   "human_fire_barge_other_deaths=0 human_fire_barge_alive=0 human_fire_barge_timeout_alive=0";
        }

        return FormatFireBargeOutcomeFields(state, 0, "bee", timedOut) + " " +
               FormatFireBargeOutcomeFields(state, 1, "human", timedOut);
    }

    internal static string BuildEpisodeFields(Level level, bool timedOut)
    {
        string environmentTelemetry = BuildEnvironmentEpisodeFields(level);
        string combatTelemetry = RlOneVsOneCombatTelemetry.BuildEpisodeFields(level);
        if (!TryGetState(level, out ArenaState state))
        {
            return "bee_ships=none human_ships=none bee_children=none human_children=none " +
                   "bee_striker_reloads=0 human_striker_reloads=0 " +
                   "bee_damage_sources=none human_damage_sources=none bee_damage_by_ship=none human_damage_by_ship=none " +
                   "bee_self_damage=0 human_self_damage=0 bee_friendly_damage=0 human_friendly_damage=0 " +
                   "bee_unattributed_damage=0 human_unattributed_damage=0 " +
                   "bee_static_deaths_by_ship=none human_static_deaths_by_ship=none " +
                   "bee_border_deaths_by_ship=none human_border_deaths_by_ship=none " +
                   "bee_asteroid_deaths_by_ship=none human_asteroid_deaths_by_ship=none " +
                   "bee_specials=none human_specials=none bee_root_outcomes=none human_root_outcomes=none " +
                   environmentTelemetry + " " + combatTelemetry;
        }

        return $"bee_ships={FormatRootShips(state, 0)} human_ships={FormatRootShips(state, 1)} " +
               $"bee_children={FormatChildren(state, 0)} human_children={FormatChildren(state, 1)} " +
               $"bee_striker_reloads={state.StrikerReloads[0]} human_striker_reloads={state.StrikerReloads[1]} " +
               $"bee_damage_sources={FormatCounts(state.DamageSources[0])} human_damage_sources={FormatCounts(state.DamageSources[1])} " +
               $"bee_damage_by_ship={FormatCounts(state.DamageByShipType[0])} human_damage_by_ship={FormatCounts(state.DamageByShipType[1])} " +
               $"bee_self_damage={state.SelfDamage[0]} human_self_damage={state.SelfDamage[1]} " +
               $"bee_friendly_damage={state.FriendlyDamage[0]} human_friendly_damage={state.FriendlyDamage[1]} " +
               $"bee_unattributed_damage={state.UnattributedDamage[0]} human_unattributed_damage={state.UnattributedDamage[1]} " +
               $"bee_static_deaths_by_ship={FormatCounts(state.StaticObstacleDeathsByShipType[0])} human_static_deaths_by_ship={FormatCounts(state.StaticObstacleDeathsByShipType[1])} " +
               $"bee_border_deaths_by_ship={FormatCounts(state.MapBorderDeathsByShipType[0])} human_border_deaths_by_ship={FormatCounts(state.MapBorderDeathsByShipType[1])} " +
               $"bee_asteroid_deaths_by_ship={FormatCounts(state.CollisionAsteroidDeathsByShipType[0])} human_asteroid_deaths_by_ship={FormatCounts(state.CollisionAsteroidDeathsByShipType[1])} " +
               $"bee_specials={FormatCounts(state.SpecialActions[0])} human_specials={FormatCounts(state.SpecialActions[1])} " +
               $"bee_root_outcomes={FormatRootOutcomes(state, 0, timedOut)} human_root_outcomes={FormatRootOutcomes(state, 1, timedOut)} " +
               environmentTelemetry + " " + combatTelemetry;
    }

    /// <summary>
    /// Raw, non-duplicated fields for the unified JSONL episode record.
    /// Ship outcome rows are [type, origin (original/spawned), cause, count].
    /// Every ship is represented once, so death/survival statistics can be
    /// reconstructed without the old root/child/Fire Barge summary aliases.
    /// </summary>
    internal static Dictionary<string, object> BuildEpisodeData(Level level)
    {
        if (!TryGetState(level, out ArenaState state))
        {
            return new Dictionary<string, object>();
        }

        return new Dictionary<string, object>
        {
            ["environment"] = new Dictionary<string, object>
            {
                ["static_obstacles"] = state.StaticObstacleCount,
                ["static_area_fraction"] = state.StaticObstacleAreaFraction,
                ["collision_asteroids"] = state.CollisionAsteroidsSpawned,
                ["mining_asteroids"] = state.MiningAsteroidsSpawned
            },
            ["bee"] = BuildSideData(state, 0),
            ["human"] = BuildSideData(state, 1)
        };
    }

    internal static string GetLastDeathCause(Level level, int sideIndex)
    {
        return TryGetState(level, out ArenaState state) && sideIndex >= 0 && sideIndex < 2
            ? state.LastDeathCause[sideIndex]
            : null;
    }

    internal static Dictionary<string, object> BuildDeathCauseMetrics(Level level, int sideIndex)
    {
        if (!TryGetState(level, out ArenaState state)) return null;
        return BuildDeathCauseMetrics(state, sideIndex);
    }

    private static Dictionary<string, object> BuildDeathCauseMetrics(ArenaState state, int sideIndex)
    {
        // DeathCauses already deduplicates ship lifecycles and preserves lethal hazard attribution.
        CompactShipOutcomes deaths = default;
        foreach (string cause in state.DeathCauses[sideIndex].Values)
            deaths.Add(cause, false);
        return new Dictionary<string, object>
        {
            ["enemy"] = deaths.Enemy,
            ["friendly_fire"] = deaths.Friendly,
            ["static_obstacle_wall"] = deaths.Static + deaths.Border,
            ["collision_asteroid"] = deaths.Asteroid,
            ["self"] = deaths.Self,
            ["other"] = deaths.Other
        };
    }

    private static Dictionary<string, object> BuildSideData(ArenaState state, int sideIndex)
    {
        return new Dictionary<string, object>
        {
            ["ships"] = BuildShipOutcomeRows(state, sideIndex),
            ["death_causes"] = BuildDeathCauseMetrics(state, sideIndex),
            ["damage_by_source"] = state.DamageSources[sideIndex],
            ["damage_by_ship_type"] = state.DamageByShipType[sideIndex],
            ["self_damage"] = state.SelfDamage[sideIndex],
            ["friendly_damage"] = state.FriendlyDamage[sideIndex],
            ["unattributed_damage"] = state.UnattributedDamage[sideIndex],
            ["special_actions"] = state.SpecialActions[sideIndex],
            ["striker_reloads"] = state.StrikerReloads[sideIndex],
            ["border_contacts"] = state.MapBorderContacts[sideIndex],
            ["static_contacts"] = state.StaticObstacleContacts[sideIndex],
            ["asteroid_contacts"] = state.CollisionAsteroidHits[sideIndex],
            ["asteroid_damage"] = state.CollisionAsteroidDamage[sideIndex],
            ["asteroid_projectile_kills"] = state.CollisionAsteroidProjectileKills[sideIndex],
            // A hit means a distinct launched turret projectile that actually
            // damaged at least one enemy; one explosion can hit multiple ships.
            ["projectiles_hit"] = RlOneVsOneCombatTelemetry.GetProjectileHitCount(state.Level, sideIndex),
            ["resources_mined"] = state.ResourcesMined[sideIndex]
        };
    }

    private static List<object[]> BuildShipOutcomeRows(ArenaState state, int sideIndex)
    {
        var outcomes = new SortedDictionary<string, int>(StringComparer.Ordinal);
        foreach (RootShipRecord ship in state.RootShips[sideIndex].Values)
        {
            state.DeathCauses[sideIndex].TryGetValue(ship.Id, out string cause);
            string origin = state.InitialShipIds[sideIndex].Contains(ship.Id) ? "original" : "spawned";
            string key = ship.Type + "|" + origin + "|" + (cause ?? "alive");
            outcomes.TryGetValue(key, out int previous);
            outcomes[key] = previous + 1;
        }
        foreach (KeyValuePair<long, string> ship in state.ChildShipTypes[sideIndex])
        {
            state.DeathCauses[sideIndex].TryGetValue(ship.Key, out string cause);
            string origin = state.InitialShipIds[sideIndex].Contains(ship.Key) ? "original" : "spawned";
            string key = ship.Value + "|" + origin + "|" + (cause ?? "alive");
            outcomes.TryGetValue(key, out int previous);
            outcomes[key] = previous + 1;
        }

        var rows = new List<object[]>(outcomes.Count);
        foreach (KeyValuePair<string, int> entry in outcomes)
        {
            string[] parts = entry.Key.Split('|');
            rows.Add(new object[] { parts[0], parts[1], parts[2], entry.Value });
        }
        return rows;
    }

    private static void CaptureEnvironmentBaseline(ArenaState state)
    {
        Level level = state.Level;
        state.StaticObstaclesEnabled = RlOneVsOneTrainingBootstrap.OptionsFor(level).StaticObstaclesEnabled;
        state.CollisionAsteroidsEnabled = level.ActivateCollisionAsteroids;
        state.MiningAsteroidsEnabled = RlOneVsOneTrainingBootstrap.OptionsFor(level).MiningAsteroidsEnabled;

        float staticArea = 0f;
        if (level.ObstacleMap != null && level.ObstacleMap.Obstacles != null)
        {
            for (int i = 0; i < level.ObstacleMap.Obstacles.Count; i++)
            {
                StaticObstacle obstacle = level.ObstacleMap.Obstacles[i];
                if (obstacle == null || obstacle.IsDead || !obstacle.KillsShipsOnContact)
                {
                    continue;
                }

                state.StaticObstacleCount++;
                Vector2 size = obstacle.Collider != null
                    ? obstacle.Collider.bounds.size
                    : new Vector2(Mathf.Abs(obstacle.transform.localScale.x), Mathf.Abs(obstacle.transform.localScale.y));
                staticArea += Mathf.Max(0f, size.x) * Mathf.Max(0f, size.y);
            }
        }

        float playableWidth = Mathf.Max(0f, level.MaxX - level.MinX);
        float playableHeight = Mathf.Max(0f, level.MaxY - level.MinY);
        float playableArea = playableWidth * playableHeight;
        state.StaticObstacleAreaFraction = playableArea > 0f
            ? Mathf.Clamp01(staticArea / playableArea)
            : 0f;
        state.StaticLayoutEmpty = state.StaticObstaclesEnabled && state.StaticObstacleCount == 0;

        if (level.State != null && level.State.MiningAsteroids != null)
        {
            foreach (MiningAsteroid asteroid in level.State.MiningAsteroids)
            {
                if (asteroid != null && !asteroid.IsDead && asteroid.Level == level)
                {
                    state.MiningAsteroidsSpawned++;
                }
            }
        }
    }

    private static void RecordEnvironmentDeathCause(ArenaState state, Ship target, int sideIndex, string cause)
    {
        if ((state.RootShips[sideIndex].ContainsKey(target.Id) || state.ChildShipTypes[sideIndex].ContainsKey(target.Id)) &&
            !state.DeathCauses[sideIndex].ContainsKey(target.Id))
        {
            state.DeathCauses[sideIndex][target.Id] = cause;
            EndShipLifetime(state, sideIndex, target.Id);
            state.LastDeathCause[sideIndex] = cause;
        }
    }

    private static void CaptureInitialSide(ArenaState state, List<Ship> ships, int sideIndex)
    {
        for (int i = 0; i < ships.Count; i++)
        {
            Ship ship = ships[i];
            if (ship != null && !ship.IsDead)
            {
                TrackShip(state, ship, sideIndex);
                // The carrier's attached Drone/Striker ships can already exist
                // before this episode begins. Only fleet roots are "original".
                if (state.RootShips[sideIndex].ContainsKey(ship.Id))
                {
                    state.InitialShipIds[sideIndex].Add(ship.Id);
                }
            }
        }
    }

    private static void TrackShip(ArenaState state, Ship ship, int sideIndex)
    {
        if (state == null || ship == null || ship.Level != state.Level ||
            state.RootShips[sideIndex].ContainsKey(ship.Id) || state.ChildShipTypes[sideIndex].ContainsKey(ship.Id))
        {
            return;
        }

        if (state.Lifetimes != null)
        {
            state.Lifetimes[sideIndex][ship.Id] = new ShipLifetime { Type = ship.ShipType, Started = state.Level.SimulationTime };
            TypeCountersFor(state, sideIndex, ship.ShipType).Ships++;
        }
        if (!ship.IsCarrierShip && !ship.IsMinionShip)
        {
            state.RootShips[sideIndex][ship.Id] = new RootShipRecord { Id = ship.Id, Type = ship.ShipType.ToString() };
            return;
        }

        state.ChildShipTypes[sideIndex][ship.Id] = ship.ShipType.ToString();
    }

    private static ShipTypeCounters TypeCountersFor(ArenaState state, int side, ConfigData.ShipTypes type)
    {
        var counters = state.TypeCounters[side];
        if (!counters.TryGetValue(type, out ShipTypeCounters row))
        {
            row = new ShipTypeCounters();
            counters.Add(type, row);
        }
        return row;
    }

    private static void EndShipLifetime(ArenaState state, int side, long id)
    {
        if (state.Lifetimes != null && state.Lifetimes[side].TryGetValue(id, out ShipLifetime ship) && ship.Ended < 0f)
            ship.Ended = state.Level.SimulationTime;
    }

    internal static bool ShipTypeMetricsEnabled(Level level)
    {
        return TryGetState(level, out ArenaState state) && state.TypeCounters != null;
    }

    internal static void RecordTypeShot(Ship ship)
    {
        if (TryGetSideIndex(ship, out ArenaState state, out int side) && state.TypeCounters != null)
            TypeCountersFor(state, side, ship.ShipType).Shots++;
    }

    internal static void RecordTypeProjectileHit(Ship ship)
    {
        if (TryGetSideIndex(ship, out ArenaState state, out int side) && state.TypeCounters != null)
            TypeCountersFor(state, side, ship.ShipType).Hits++;
    }

    internal static void RecordTypeAim(Ship ship, float error)
    {
        if (TryGetSideIndex(ship, out ArenaState state, out int side) && state.TypeCounters != null)
        {
            var row = TypeCountersFor(state, side, ship.ShipType);
            row.AimSamples++;
            row.AimErrorSum += error;
        }
    }

    internal static void RecordTypeResolvedShot(Level level, int side, ConfigData.ShipTypes type, bool nearMiss)
    {
        if (TryGetState(level, out ArenaState state) && state.TypeCounters != null)
        {
            var row = TypeCountersFor(state, side, type);
            row.CompletedShots++;
            if (nearMiss) row.NearMisses++;
        }
    }

    internal static Dictionary<string, object> BuildShipTypeMetrics(Level level, int side)
    {
        var result = new Dictionary<string, object>();
        if (!TryGetState(level, out ArenaState state) || state.TypeCounters == null) return result;
        // Each tracked ship contributes once. Survivors are right-censored at episode end;
        // a successful warp exit is not a destruction.
        var survival = new Dictionary<ConfigData.ShipTypes, long>();
        var lifetime = new Dictionary<ConfigData.ShipTypes, double>();
        foreach (var pair in state.Lifetimes[side])
        {
            var ship = pair.Value;
            state.DeathCauses[side].TryGetValue(pair.Key, out string cause);
            survival.TryGetValue(ship.Type, out long alive);
            survival[ship.Type] = alive + (cause == null || cause == "warp_return" ? 1 : 0);
            lifetime.TryGetValue(ship.Type, out double seconds);
            lifetime[ship.Type] = seconds + Mathf.Max(0f, (ship.Ended < 0f ? level.SimulationTime : ship.Ended) - ship.Started);
        }
        foreach (var pair in state.TypeCounters[side])
        {
            var row = pair.Value;
            survival.TryGetValue(pair.Key, out long alive);
            lifetime.TryGetValue(pair.Key, out double seconds);
            result[pair.Key.ToString()] = new Dictionary<string, object>
            {
                ["ships"] = row.Ships, ["survivors"] = alive, ["lifetime_sum"] = seconds,
                ["shots"] = row.Shots, ["hits"] = row.Hits,
                ["completed_shots"] = row.CompletedShots, ["near_misses"] = row.NearMisses,
                ["damage_dealt"] = row.DamageDealt, ["damage_received"] = row.DamageReceived,
                ["aim_samples"] = row.AimSamples, ["aim_error_sum"] = row.AimErrorSum
            };
        }
        return result;
    }

    private static bool TryGetSideIndex(Ship ship, out ArenaState state, out int sideIndex)
    {
        state = null;
        sideIndex = -1;
        if (ship == null || !TryGetState(ship.Level, out state))
        {
            return false;
        }
        if (ship.Side == state.BeeSide)
        {
            sideIndex = 0;
            return true;
        }
        if (ship.Side == state.HumanSide)
        {
            sideIndex = 1;
            return true;
        }
        return false;
    }

    private static bool TryGetState(Level level, out ArenaState state)
    {
        state = null;
        return level != null && States.TryGetValue(level, out state) && state != null;
    }

    private static void Increment(Dictionary<string, int> values, string key, int amount)
    {
        values.TryGetValue(key, out int current);
        values[key] = current + amount;
    }

    private static string FormatRootShips(ArenaState state, int sideIndex)
    {
        Dictionary<string, int> counts = new Dictionary<string, int>(StringComparer.Ordinal);
        foreach (RootShipRecord record in state.RootShips[sideIndex].Values)
        {
            Increment(counts, record.Type, 1);
        }
        return FormatCounts(counts);
    }

    private static string FormatChildren(ArenaState state, int sideIndex)
    {
        if (state.ChildShipTypes[sideIndex].Count == 0)
        {
            return "none";
        }

        Dictionary<string, ChildSummary> summaries = new Dictionary<string, ChildSummary>(StringComparer.Ordinal);
        foreach (KeyValuePair<long, string> child in state.ChildShipTypes[sideIndex])
        {
            if (!summaries.TryGetValue(child.Value, out ChildSummary summary))
            {
                summary = new ChildSummary();
                summaries[child.Value] = summary;
            }
            summary.Spawned++;
            if (!state.DeathCauses[sideIndex].ContainsKey(child.Key))
            {
                summary.Alive++;
            }
        }

        foreach (KeyValuePair<string, int> damage in state.ChildDamageByShipType[sideIndex])
        {
            if (!summaries.TryGetValue(damage.Key, out ChildSummary summary))
            {
                summary = new ChildSummary();
                summaries[damage.Key] = summary;
            }
            summary.Damage = damage.Value;
        }

        List<string> types = new List<string>(summaries.Keys);
        types.Sort(StringComparer.Ordinal);
        List<string> values = new List<string>(types.Count);
        for (int i = 0; i < types.Count; i++)
        {
            string type = types[i];
            ChildSummary summary = summaries[type];
            values.Add($"{type}:spawn{summary.Spawned},alive{summary.Alive},dmg{summary.Damage}");
        }
        return string.Join("|", values);
    }

    private static string FormatCounts(Dictionary<string, int> counts)
    {
        if (counts.Count == 0)
        {
            return "none";
        }

        List<string> keys = new List<string>(counts.Keys);
        keys.Sort(StringComparer.Ordinal);
        List<string> values = new List<string>(keys.Count);
        for (int i = 0; i < keys.Count; i++)
        {
            values.Add($"{keys[i]}:{counts[keys[i]]}");
        }
        return string.Join("|", values);
    }

    private static string FormatFireBargeOutcomeFields(
        ArenaState state,
        int sideIndex,
        string sideName,
        bool timedOut)
    {
        int total = 0;
        int selfDetonations = 0;
        int borderDeaths = 0;
        int staticDeaths = 0;
        int asteroidDeaths = 0;
        int enemyDeaths = 0;
        int otherDeaths = 0;
        int alive = 0;
        int timeoutAlive = 0;

        foreach (RootShipRecord root in state.RootShips[sideIndex].Values)
        {
            if (!string.Equals(root.Type, ConfigData.ShipTypes.FireBarge.ToString(), StringComparison.Ordinal))
            {
                continue;
            }

            total++;
            if (!state.DeathCauses[sideIndex].TryGetValue(root.Id, out string cause))
            {
                if (timedOut)
                {
                    timeoutAlive++;
                }
                else
                {
                    alive++;
                }
                continue;
            }

            if (string.Equals(cause, "self_detonate", StringComparison.Ordinal))
            {
                selfDetonations++;
            }
            else if (string.Equals(cause, "map_border", StringComparison.Ordinal))
            {
                borderDeaths++;
            }
            else if (string.Equals(cause, "static_obstacle", StringComparison.Ordinal))
            {
                staticDeaths++;
            }
            else if (string.Equals(cause, "collision_asteroid", StringComparison.Ordinal))
            {
                asteroidDeaths++;
            }
            else if (cause.StartsWith("enemy-", StringComparison.Ordinal))
            {
                enemyDeaths++;
            }
            else
            {
                otherDeaths++;
            }
        }

        return $"{sideName}_fire_barges={total} " +
               $"{sideName}_fire_barge_self_detonations={selfDetonations} " +
               $"{sideName}_fire_barge_border_deaths={borderDeaths} " +
               $"{sideName}_fire_barge_static_deaths={staticDeaths} " +
               $"{sideName}_fire_barge_asteroid_deaths={asteroidDeaths} " +
               $"{sideName}_fire_barge_enemy_deaths={enemyDeaths} " +
               $"{sideName}_fire_barge_other_deaths={otherDeaths} " +
               $"{sideName}_fire_barge_alive={alive} " +
               $"{sideName}_fire_barge_timeout_alive={timeoutAlive}";
    }

    private static string FormatRootOutcomes(ArenaState state, int sideIndex, bool timedOut)
    {
        if (state.RootShips[sideIndex].Count == 0)
        {
            return "none";
        }

        Dictionary<string, int> counts = new Dictionary<string, int>(StringComparer.Ordinal);
        foreach (RootShipRecord root in state.RootShips[sideIndex].Values)
        {
            string outcome = state.DeathCauses[sideIndex].TryGetValue(root.Id, out string cause)
                ? cause
                : timedOut ? "timeout-alive" : "alive";
            Increment(counts, $"{root.Type}/{outcome}", 1);
        }
        return FormatCounts(counts);
    }

    internal static void SetStateForTests(Level level, int beeSide, int humanSide)
    {
        if (level != null)
        {
            States[level] = new ArenaState(level, beeSide, humanSide);
        }
    }

    internal static int GetTrackedLevelCountForTests()
    {
        return States.Count;
    }

    internal static void ResetForTests()
    {
        States.Clear();
    }
}
