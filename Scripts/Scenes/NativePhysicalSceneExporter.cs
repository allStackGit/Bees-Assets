#if UNITY_EDITOR
using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Security.Cryptography;
using System.Text;
using Assets.Scripts;
using Assets.Scripts.Data;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Entities.Projectiles;
using Assets.Scripts.Levels;
using Assets.Scripts.Levels.Commands;
using Newtonsoft.Json.Linq;
using UnityEditor;
using UnityEngine;

/// <summary>Shared source-artifact export routines used by Editor menu items and captures.</summary>
public static class NativeEditorExportPaths
{
    [Serializable]
    private sealed class Palette
    {
        public int schema_version = 1;
        public string stage_name;
        public int asteroid_max_speed_exclusive;
        public int[] prefab_numbers;
        public int[] shard_prefab_numbers;
        public int[] piece_prefab_numbers;
    }

    public static string DirectoryPath
    {
        get
        {
            string configured = Environment.GetEnvironmentVariable(
                "BEES_NATIVE_PHYSICAL_EXPORT_DIR");
            return string.IsNullOrWhiteSpace(configured)
                ? Path.Combine(Application.dataPath, "native", "assets")
                : Path.GetFullPath(configured);
        }
    }

    public static NativeEditorArtifactReference ExportPhysicsMatrix()
    {
        string targetDirectory = DirectoryPath;
        Directory.CreateDirectory(targetDirectory);
        string output = Path.Combine(targetDirectory, "unity-physics-matrix.json");
        var builder = new StringBuilder(550);
        builder.Append("{\n  \"schema_version\": 1,\n  \"rows\": [\n");
        for (int first = 0; first < 32; first++)
        {
            uint mask = 0;
            for (int second = 0; second < 32; second++)
                if (!Physics2D.GetIgnoreLayerCollision(first, second))
                    mask |= 1u << second;
            builder.Append("    ").Append(mask.ToString(CultureInfo.InvariantCulture))
                .Append(first == 31 ? "\n" : ",\n");
        }
        builder.Append("  ]\n}\n");
        WriteSnapshotAtomically(output,
            new UTF8Encoding(false).GetBytes(builder.ToString()), File.Exists(output));
        return Reference(output);
    }

    public static NativeEditorArtifactReference ExportStagePalette(
        Stage stage, bool contentAddressed)
    {
        if (stage == null || stage.Prefabs == null ||
            stage.Prefabs.CollisionAsteroidPrefabs == null ||
            stage.Prefabs.CollisionAsteroidPrefabs.Count == 0 ||
            stage.Prefabs.BreakawayAsteroids == null ||
            stage.Prefabs.AsteroidPieces == null ||
            stage.Prefabs.BreakawayAsteroids.Count == 0 ||
            stage.Prefabs.AsteroidPieces.Count == 0 ||
            stage.AsteroidMaxSpeed < 0)
            throw new InvalidOperationException(
                "Select an authored Stage with valid asteroid, shard, and debris prefab palettes.");

        var source = stage.Prefabs.CollisionAsteroidPrefabs;
        var numbers = new int[source.Count];
        for (int i = 0; i < source.Count; i++)
        {
            GameObject prefab = source[i];
            if (prefab == null || prefab.GetComponent<CollisionAsteroid>() == null ||
                !prefab.name.StartsWith("Asteroid ", StringComparison.Ordinal) ||
                !int.TryParse(prefab.name.Substring("Asteroid ".Length), out int number) ||
                number < 1 || number > 28)
                throw new InvalidOperationException(
                    "Missing or unrecognized full CollisionAsteroid prefab at index " + i);
            numbers[i] = number;
        }
        int[] shardNumbers = ReadPrefabNumbers(
            stage.Prefabs.BreakawayAsteroids, "Asteroid ", 28,
            "breakaway asteroid", typeof(CollisionAsteroid));
        int[] pieceNumbers = ReadPrefabNumbers(
            stage.Prefabs.AsteroidPieces, "Piece ", 18,
            "asteroid debris piece", typeof(AsteroidPiece));
        string stageName = stage.gameObject.name;
        if (string.IsNullOrWhiteSpace(stageName))
            throw new InvalidOperationException("Stage requires an authored name.");

        var safe = new StringBuilder(stageName.Length);
        foreach (char character in stageName)
            safe.Append(char.IsLetterOrDigit(character) || character == '-' || character == '_'
                ? character : '_');
        string directory = DirectoryPath;
        Directory.CreateDirectory(directory);
        string json = JsonUtility.ToJson(new Palette {
            stage_name = stageName,
            asteroid_max_speed_exclusive = stage.AsteroidMaxSpeed,
            prefab_numbers = numbers,
            shard_prefab_numbers = shardNumbers,
            piece_prefab_numbers = pieceNumbers,
        }, true) + "\n";
        string filename = "unity-stage-asteroids-" + safe;
        byte[] encoded = new UTF8Encoding(false).GetBytes(json);
        byte[] digest;
        using (var sha = SHA256.Create()) digest = sha.ComputeHash(encoded);
        if (contentAddressed)
            filename += "-" + BitConverter.ToString(digest, 0, 12)
                .Replace("-", "").ToLowerInvariant();
        string output = Path.Combine(directory, filename + ".json");
        if (contentAddressed && File.Exists(output))
        {
            if (!string.Equals(File.ReadAllText(output, Encoding.UTF8), json,
                    StringComparison.Ordinal))
                throw new IOException("Original Stage palette hash collision: " + output);
        }
        else WriteSnapshotAtomically(output, encoded,
            replaceExisting: !contentAddressed && File.Exists(output));
        Debug.Log("Exported Stage-specific native collision asteroids: " + output);
        return Reference(output);
    }

    private static int[] ReadPrefabNumbers(
        List<GameObject> prefabs, string namePrefix, int maximum, string label,
        Type requiredComponent)
    {
        var numbers = new int[prefabs.Count];
        for (int i = 0; i < prefabs.Count; i++)
        {
            GameObject prefab = prefabs[i];
            if (prefab == null ||
                prefab.GetComponent(requiredComponent) == null ||
                !prefab.name.StartsWith(namePrefix, StringComparison.Ordinal) ||
                !int.TryParse(prefab.name.Substring(namePrefix.Length), out int number) ||
                number < 1 || number > maximum)
                throw new InvalidOperationException(
                    "Missing or unrecognized " + label + " prefab at index " + i);
            numbers[i] = number;
        }
        return numbers;
    }

    public static string CaptureBundleSha256(
        string sceneSha256, string matrixSha256, string paletteSha256)
    {
        string identity = "bees-native-physical-bundle-v1\n" + sceneSha256 + "\n" +
            matrixSha256 + "\n" + paletteSha256 + "\n";
        byte[] digest;
        using (var sha = SHA256.Create())
            digest = sha.ComputeHash(new UTF8Encoding(false).GetBytes(identity));
        return BitConverter.ToString(digest).Replace("-", "").ToLowerInvariant();
    }

    internal static void WriteSnapshotAtomically(
        string path, byte[] bytes, bool replaceExisting)
    {
        string temporary = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            using (var output = new FileStream(
                temporary, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                output.Write(bytes, 0, bytes.Length);
                output.Flush(true);
            }
            if (replaceExisting)
                File.Replace(temporary, path, null);
            else
                File.Move(temporary, path);
        }
        finally
        {
            if (File.Exists(temporary))
            {
                try { File.Delete(temporary); }
                catch (IOException) { }
                catch (UnauthorizedAccessException) { }
            }
        }
    }

    private static NativeEditorArtifactReference Reference(string path)
    {
        byte[] digest;
        using (var sha = SHA256.Create()) digest = sha.ComputeHash(File.ReadAllBytes(path));
        return new NativeEditorArtifactReference {
            file = Path.GetFileName(path),
            sha256 = BitConverter.ToString(digest).Replace("-", "").ToLowerInvariant(),
        };
    }
}

[Serializable]
public sealed class NativeEditorArtifactReference
{
    public string file;
    public string sha256;
}

/// <summary>
/// Export SOURCE-owned physical scene inputs from a live Unity Level.
/// This is NOT a full episode checkpoint: unsupported projectile histories,
/// campaign command queues, squad lifecycle tokens, trained-policy state,
/// and reward progress are deliberately not synthesized here. Faction-wide
/// learned visibility is captured from the live GameState caches.
/// A standalone player MoveToPoint command carries its two live timer phases.
/// </summary>
internal static class NativePhysicalSceneExporter
{
    private static readonly char[] INVALID_ARTIFACT_PATH_CHARS = { '/', '\\', ':' };

    [Serializable]
    private sealed class SourceShip
    {
        public SourceCombatActivity combat_activity;
        public SourceWeaponRank weapon_rank_source;
        public SourceSpecialWeapon special_weapon;
        public SourceShipTargetGeometry target_geometry;
        public long entity_id;
        public int ship_type;
        public int side;
        public int health, max_health, max_tsv, current_tsv;
        public int mined_cargo, original_health;
        public float size_class;
        public Vector2Int size_pixels;
        public bool has_healing_zone, has_warp_zone;
        public SourceCollider healing_zone = new SourceCollider();
        public SourceCollider warp_zone = new SourceCollider();
        public SourceShipSpecial special = new SourceShipSpecial();
        public long fleet_ship_id;
        public bool persistent_fleet;
        public Vector2 position, body_velocity, target_coordinates;
        public float rotation_degrees, rotation_speed;
        public float base_speed, current_speed, height;
        public float turning_radius, half_width, half_height;
        public Vector2 offset_from_center;
        public int path_clearance;
        public bool mobile, cannot_change_orders, user_controlled;
        public bool has_target_coordinates, is_rl_policy_controlled, is_moving;
        public bool has_initial_move_destination;
        public Vector2 initial_move_destination;
        public bool has_initial_move_direction;
        public float initial_move_direction_degrees;
        public int movement_direction;
        public float longest_side, max_weapon_range, firepower;
        public bool is_bomber, is_carrier_ship, has_communication;
        public bool has_bound_policy, policy_movement_disabled, policy_cease_fire;
        public int policy_team_id, policy_quarter_turns;
        // Frozen source v26 controller/capability observations.
        // Model slot remains a separately authenticated host decision.
        public int source_sight, effective_vision_range;
        // Fixed at FogOfWarVision.Create, independent of later upgrades.
        // Zero for ships without an activated player mask.
        public float fog_vision_radius;
        public bool has_weapons, has_turrets, has_special_action, special_ready;
        public float special_resource_fraction, special_cooldown_fraction, special_phase;
        public bool mining_possible, healing_possible, warp_possible;
        public bool is_carrier_child, has_living_parent_carrier;
        public long parent_carrier_id;
        public int team_retainable_mined_tsv, side_starting_tsv;
        public bool hivemind_registered, hivemind_vision_enabled;
        public int hivemind_sight_range;
        public List<SourceSelfWeapon> self_weapons = new List<SourceSelfWeapon>();
        public Vector4 communication;
        public List<SourceObservedWeapon> observed_weapons =
            new List<SourceObservedWeapon>();
        public List<SourceTurret> turrets = new List<SourceTurret>();
    }

    [Serializable]
    private sealed class SourceCollider
    {
        public string kind = "";
        public List<Vector2> vertices = new List<Vector2>();
        public List<SourceColliderPath> paths = new List<SourceColliderPath>();
        public Vector2 offset;
        public float radius;
    }

    [Serializable]
    private sealed class SourceShipSpecial
    {
        public string kind = "none";
        public int power;
        // Ship.CanOverrideBounds belongs to the authored Barge, not a
        // guessed Level-wide mobility default.
        public bool can_override_bounds;
        public int initial_charge_phase;
        public float initial_charge_elapsed_seconds;
        public List<long> initial_charge_hit_ship_ids = new List<long>();
        public bool initial_charge_queued;
        public bool initial_charge_command_owned;
        public bool initial_charge_completed;
        public bool striker_bomb_ready;
        public float striker_reload_elapsed_seconds;
        public long carrier_id;
        public Vector2 last_carrier_position;
        public Vector2 offset_from_center;
        public float refill_distance;
        public bool scout_enabled;
        public int scout_beacons_dropped;
        public float scout_remaining_cooldown_seconds;
        public bool scout_cooldown_ready;
        public SourceBeaconTemplate beacon = new SourceBeaconTemplate();
    }

    [Serializable]
    private sealed class SourceBeaconTemplate
    {
        public SourceCombatActivity combat_activity;
        public SourceBeaconTarget targeting;
        public int original_health, health, max_tsv, effective_vision_range;
        public float size_class, base_speed, rotation_speed, height, longest_side;
        public bool hivemind_registered, hivemind_vision_enabled;
        // Zero is the ordinary game with no training population cap.
        public int max_living_ships_per_side;
    }

    [Serializable]
    private sealed class SourceBeaconTarget
    {
        public float front_offset, firepower;
        public int ship_type_letter;
    }

    [Serializable]
    private sealed class SourceSelfWeapon
    {
        public int slot, weapon_type;
        public Vector2 position;
        public float range, power, rate_of_fire, rotation_rate, projectile_value;
        public double projectile_speed;
        public bool has_projectile_speed, has_target_ship;
    }

    [Serializable]
    private sealed class SourceObservedWeapon
    {
        public int slot, weapon_type;
        public float range, power, rate_of_fire, firepower;
    }

    [Serializable]
    private sealed class SourceWeaponRank
    {
        public long fleet_owner_ship_id;
        public int fleet_damage_done;
        public int ship_type_letter, last_killed, max_range;
        public float firepower, speed;
    }

    [Serializable]
    private sealed class SourceTrigger
    {
        public SourceCollider collider;
        public int layer;
        public bool enabled;
    }

    [Serializable]
    private sealed class SourceSpecialWeapon
    {
        public int weapon_id, power, slot;
        // Bomb.SetTargetShip owns a damage reservation until the command
        // retargets, finalizes, or transfers it to a projectile.
        public long initial_target_ship_id;
        public Vector2 mount_offset;
        public Vector2 linecast_offset;
        public SourceTrigger charge_range, proximity;
        // Immutable v26 input for an authentic physical Bomb/Charge. The
        // native author may later enroll this ORIGINAL hull in a policy,
        // without inventing a special weapon or borrowing another class's
        // timing. The source game remains in control during export.
        public SourceSpecialWeaponObservation observation;
    }

    [Serializable]
    private sealed class SourceSpecialWeaponObservation
    {
        public float range, rate_of_fire, rotation_rate, projectile_value;
        public bool has_target_ship;
    }

    [Serializable]
    private sealed class SourceShipTargetGeometry
    {
        public float front_offset;
        public bool bounds_latched;
    }

    [Serializable]
    private sealed class SourceTurret
    {
        public SourceCollider range_collider;
        public bool aim_at_front_of_ship;
        public int range_layer;
        public bool range_enabled;
        public int slot;
        public long weapon_id;
        public int weapon_type, projectile_type, weapon_sound_type, power;
        public Vector2 mount_offset, left_offset, right_offset;
        public float initial_rotation_degrees, rotation_rate, range;
        public float rate_of_fire, projectile_value;
        public double projectile_speed;
        public byte targeting_passes;
        public bool ready_to_fire, is_aligned_with_target;
        public bool is_firing_manually, is_rl_controlled, rl_fire_requested;
        public bool has_charge_state, charge_paused;
        public long target_ship_id, target_asteroid_id;
        public Vector2 target_point;
        public float targeting_timer_elapsed, charge_elapsed_seconds;
        public string fire_pattern;
    }

    [Serializable]
    private sealed class SourceObstacle
    {
        public string kind;
        public long entity_id;
        public string prefab_name;
        // Identifies composite source artwork whose child renderers are
        // packaged in the native terrain sprite catalog.
        public string visual_prefab_guid;
        public int prefab_number;
        public int speed, health, effective_max_health;
        public int half_seconds;
        public float timer_elapsed;
        public bool timer_start_immediate;
        public bool has_entered_map, has_touched_map_border;
        public long shard_family_id;
        public bool is_delay_killed;
        public float delay_kill_timer_elapsed;
        public bool has_pending_collision_plume;
        public float collision_plume_timer_length, collision_plume_timer_elapsed;
        public long collision_plume_partner_id;
        public Vector2 collision_plume_retired_partner_position;
        public int layer;
        public bool is_shard;
        // Original StaticObstacle.KillsShipsOnContact belongs to the
        // physical prefab instance, not to the episode controller.
        public bool kills_ships_on_contact;
        public bool is_map_border;
        // Static obstacle artwork is a SpriteRenderer quad, not its
        // independent collision outline. Vertices use obstacle-local space.
        public List<Vector2> visual_vertices = new List<Vector2>();
        public Vector4 visual_color;
        public Vector2 position, velocity;
        public float rotation_degrees, angular_velocity_degrees;
        public List<Vector2> collider_vertices = new List<Vector2>();
        public List<SourceColliderPath> collider_paths = new List<SourceColliderPath>();
        public string collider_kind;
        public Vector2 circle_offset;
        public float circle_radius;
    }

    [Serializable]
    private sealed class SourceColliderPath
    {
        public List<Vector2> vertices = new List<Vector2>();
    }

    [Serializable]
    private sealed class SourceMapObject
    {
        public long entity_id, linked_obstacle_id;
        public string kind, collider_kind;
        public int layer, health, max_health, explosion_power;
        public int fire_tank_sprite_variant = -1;
        public Vector2 position, linear_velocity, circle_offset;
        public float rotation_degrees, angular_velocity_degrees, circle_radius;
        public bool fire_tank_smoke_captured, fire_tank_has_smoke;
        public float fire_tank_smoke_frames_per_second;
        public Vector2[] fire_tank_smoke_positions = new Vector2[0];
        public bool fire_tank_debris_captured;
        public int fire_tank_debris_count;
        public float fire_tank_debris_min_speed, fire_tank_debris_max_speed;
        public float fire_tank_debris_max_spin, fire_tank_debris_lifetime;
        public float fire_tank_debris_damping;
        public float fire_tank_debris_min_scale, fire_tank_debris_max_scale;
        public List<Vector2> visual_vertices = new List<Vector2>();
        public Vector4 visual_color;
        public List<Vector2> collider_vertices = new List<Vector2>();
        public List<SourceColliderPath> collider_paths = new List<SourceColliderPath>();
    }

    [Serializable]
    private sealed class SourceSquad
    {
        // ItemId is the runtime ID allocated by Stage.Pool.ItemCount++ at
        // every Squad.Setup, including reuse of a pooled Squad wrapper.
        public long item_id;
        // Native durable identity (source SavedSquad ID + 1); zero denotes
        // a transient or minion squad because native reserves zero as empty.
        public long saved_squad_id;
        // Position in the original CurrentShips.GetSavedSquads() list. The
        // campaign Level code selects reinforcement squads by first match.
        public int saved_squad_order = -1;
        // Source campaign waves may select previously battle-tested Bee
        // SavedSquads independently of their composition.
        public int saved_squad_battles_fought = -1;
        // CurrentShips.GetSquadByComposition and veteran-wave filters both
        // exclude squads already loaded into the active Level.
        public bool saved_squad_is_loaded_into_level;
        public int side;
        public string name;
        public int squad_number;
        public bool is_minion_squad;
        public long mother_squad_item_id;
        public long queen_id, queen_wave_sequence;
        public List<long> member_ids = new List<long>();
        public bool user_controlled, can_accept_input, locked_on, is_carrier_squad;
        // Source Squad.Setup sets this separately from any active command.
        public bool should_chase;
        public bool is_matching_speed;
        public float current_speed;
        public bool cease_fire;
        // Sprite recoloring is a presentation-only authoring property.
        // Export actual squad ownership rather than deriving a palette
        // from a ship's side or its default sprite.
        public bool has_custom_color;
        public Color custom_color;
        public bool is_hivemind_controlled, is_immobile;
        // Preserve ulong exactly; JsonUtility's numeric roundtrips can
        // lose 64-bit client identity through JavaScript intermediaries.
        public string opponent_id_decimal;
        public List<string> banned_strategies = new List<string>();
        public string shooting_strategy;
        public SourceActiveMoveCommand initial_move_command;
        public SourceActiveAggressiveCommand initial_aggressive_command;
        public SourceActiveCircleCommand initial_circle_command;
        public SourceActiveFriendlyCommand initial_friendly_command;
        public SourceActiveChargeCommand initial_charge_command;
        public SourceActiveBombingCommand initial_bombing_command;
        public SourceActiveMiningCommand initial_mining_command;
        public SourceActivePatrolCommand initial_patrol_command;
        public SourceActiveHoldCommand initial_hold_command;
        public SourceActiveScoutingCommand initial_scouting_command;
        public SourceActiveHealCommand initial_heal_command;
        public SourceActiveFullRetreatCommand initial_full_retreat_command;
        public SourceActiveSwipeCommand initial_swipe_command;
        public SourceActiveInAndOutCommand initial_in_and_out_command;
        public SourceActiveRetreatCommand initial_retreat_command;
        public bool initial_scripted_queue_repeat;
        public List<SourceScriptedCommand> initial_scripted_queue =
            new List<SourceScriptedCommand>();
    }

    [Serializable]
    private sealed class SourceSavedSquadRoster
    {
        public long saved_squad_id;
        public int side, saved_squad_order, battles_fought;
        public string name, shooting_strategy;
        public bool cease_fire, should_chase, is_matching_speed, has_custom_color;
        public Color custom_color;
        public bool is_loaded_into_level;
        public List<SourceSavedSquadShip> ships = new List<SourceSavedSquadShip>();
    }

    [Serializable]
    private sealed class SourceSavedSquadShip
    {
        public long fleet_ship_id;
        public int ship_type, health, max_health;
        public bool is_dead;
        public Vector2 offset;
    }

    [Serializable]
    private sealed class SourceActiveMoveCommand
    {
        public long command_id;
        public string kind;
        public bool scripted;
        public SourceTimerState command_poll, timeout;
    }

    [Serializable]
    private sealed class SourceActiveAggressiveCommand
    {
        public long command_id, enemy_squad_item_id;
        public SourceTimerState command_poll;
        public bool comfortably_in_range, has_taken_position, close_to_target;
        public int consecutive_range_polls;
        public List<long> coroutine_member_ids = new List<long>();
        public int coroutine_next_member = -1;
        public List<long> target_original_queue = new List<long>();
        public List<long> target_pending_queue = new List<long>();
        public List<SourceRetainedCommandTarget> retained_targets =
            new List<SourceRetainedCommandTarget>();
    }

    [Serializable]
    private sealed class SourceActiveCircleCommand
    {
        public long command_id, enemy_squad_item_id;
        public SourceTimerState command_poll;
        public bool reached_enemy, has_set_ideal_distance;
        public float ideal_distance;
        public Vector2 last_destination;
    }

    [Serializable]
    private sealed class SourceActiveFriendlyCommand
    {
        public long command_id, target_squad_item_id;
        public SourceTimerState command_poll, timeout;
        public bool guard, has_timeout;
        public int guard_position;
    }

    [Serializable]
    private sealed class SourceActiveChargeCommand
    {
        public long command_id, enemy_squad_item_id;
        public SourceTimerState command_poll, timeout;
    }

    [Serializable]
    private sealed class SourceActiveBombingCommand
    {
        public long command_id, enemy_squad_item_id;
        public SourceTimerState command_poll;
        public bool fast_poll;
        public int timer_loops;
        public List<SourceStrikerBombingState> strikers = new List<SourceStrikerBombingState>();
    }

    [Serializable]
    private sealed class SourceActiveMiningCommand
    {
        public long command_id, target_asteroid_id, mined_tsv;
        public Vector2 destination_offset;
        public SourceTimerState command_poll, mining_poll, stop_moving_poll;
        public bool has_found_all;
        public List<long> mining_ship_ids = new List<long>();
        public List<long> currently_mining_ship_ids = new List<long>();
        public List<SourceMiningAnimationState> mining_animation_states = new List<SourceMiningAnimationState>();
    }

    [Serializable]
    private sealed class SourceMiningAnimationState
    {
        public long ship_id;
        public float elapsed_seconds;
    }

    [Serializable]
    private sealed class SourceActivePatrolCommand
    {
        public long command_id;
        public Vector2[] corners = new Vector2[4];
        public SourceTimerState command_poll;
    }

    [Serializable]
    private sealed class SourceActiveHoldCommand
    {
        public long command_id;
        public SourceTimerState timeout;
    }

    [Serializable]
    private sealed class SourceActiveScoutingCommand
    {
        public long command_id;
        public SourceTimerState command_poll, timeout, beacon_poll, after_sighting;
        public bool found_ships, has_timeout;
        public List<long> scout_ids = new List<long>();
    }

    [Serializable]
    private sealed class SourceActiveHealCommand
    {
        public long command_id, earned_tsv;
        public SourceTimerState command_poll, healing_poll;
        public List<long> beehive_ids = new List<long>();
        public List<long> pending_ship_ids = new List<long>();
        public List<long> waiting_ship_ids = new List<long>();
        public List<long> healing_ship_ids = new List<long>();
        public List<SourceHealAssignment> assignments = new List<SourceHealAssignment>();
    }

    [Serializable]
    private sealed class SourceHealAssignment
    {
        public long ship_id, beehive_id;
    }

    [Serializable]
    private sealed class SourceActiveFullRetreatCommand
    {
        public long command_id, gate_id, earned_tsv;
        public SourceTimerState command_poll, timeout, warp_poll;
        public List<long> participant_ids = new List<long>();
        public List<long> waiting_ids = new List<long>();
        public float gate_opening_elapsed, gate_ready_loop_elapsed;
        public bool gate_ready, wait_precedes_timeout;
    }

    [Serializable]
    private sealed class SourceActiveSwipeCommand
    {
        public long command_id, enemy_squad_item_id;
        public string kind;
        public SourceTimerState command_poll;
        public List<long> target_original_queue = new List<long>();
        public List<long> target_pending_queue = new List<long>();
        public List<SourceRetainedCommandTarget> retained_targets = new List<SourceRetainedCommandTarget>();
        public float destination_x, destination_y;
        public bool reached_enemy;
    }

    [Serializable]
    private sealed class SourceActiveInAndOutCommand
    {
        public long command_id, enemy_squad_item_id;
        public SourceTimerState command_poll;
        public List<long> target_original_queue = new List<long>();
        public List<long> target_pending_queue = new List<long>();
        public List<SourceRetainedCommandTarget> retained_targets = new List<SourceRetainedCommandTarget>();
        public float return_x, return_y;
        public bool reached_enemy;
    }

    [Serializable]
    private sealed class SourceActiveRetreatCommand
    {
        public long command_id, enemy_squad_item_id;
        public SourceTimerState command_poll, delay_finalize;
        public bool already_safe;
    }

    [Serializable]
    private sealed class SourceStrikerBombingState
    {
        public long ship_id;
        public bool completed, returned;
    }

    [Serializable]
    private sealed class SourceRetainedCommandTarget
    {
        public long ship_id, target_ship_id;
    }

    [Serializable]
    private sealed class SourceScriptedCommand
    {
        public string kind;
        public Vector2 destination;
        public float range;
        public long target_squad_item_id;
        public long target_entity_id;
        public List<long> target_entity_ids = new List<long>();
    }

    [Serializable]
    private sealed class SourceHiveMindDiscovery
    {
        public int side;
        public List<long> ship_ids = new List<long>();
        public List<long> obstacle_ids = new List<long>();
        public List<long> mining_asteroid_ids = new List<long>();
        public List<long> map_object_ids = new List<long>();
    }

    [Serializable]
    private sealed class SourceTimerState
    {
        public float length_seconds, elapsed_seconds;
        public bool recurring, canceled, start_immediate;
    }

    [Serializable]
    private sealed class SourcePolicyEpisode
    {
        public int bee_side, human_side, bee_starting_tsv, human_starting_tsv;
        public int episode_number;
        public bool team0_movement_disabled, team1_movement_disabled;
        public float timeout_seconds;
        public int[] discovery_baselines;
        public List<SourceGroupParticipant> group_participants =
            new List<SourceGroupParticipant>();
    }

    [Serializable]
    private sealed class SourceGroupParticipant
    {
        // Active Unity Agent instance, NOT the runtime ship it controls.
        public long agent_id, ship_id;
        public int side, team_id;
    }

    [Serializable]
    private sealed class SourceCommandSettings
    {
        public float max_command_seconds, ai_random_max_distance, ai_patrol_max_size;
        public float ai_squad_patrol_seconds, ai_squad_following_seconds, ai_squad_guard_seconds;
    }

    [Serializable]
    private sealed class SourceCollisionAsteroidTimer
    {
        // The source Level samples ONE interval once and repeats it.
        // Minimum is inclusive and maximum exclusive, exactly matching
        // the existing native NativeCollisionAsteroidTimerSpec.
        public float minimum_seconds, maximum_seconds;
    }

    [Serializable]
    private sealed class SourceCombatActivity
    {
        public bool enabled, active;
        public float window_seconds, elapsed_seconds;
    }
    [Serializable]
    private sealed class SourceTargetingContext
    {
        public bool has_player;
        public int user_side;
    }

    [Serializable]
    private sealed class CameraMotion
    {
        public int scroll_step, zoom_step, initial_half_height;
        public float[] initial_center, mouse_edge_distance;
        public bool unlocked;
    }

    private static float[] ExportInitialCameraCenter(Level level)
    {
        Vector2 world = level.Stage.DefaultCameraPosition + level.GetPosition();
        Vector3 center = level.Map.Transform.InverseTransformPoint(world);
        return new[] { center.x, center.y };
    }

    private static List<SourceSavedSquadRoster> ExportSavedSquadRoster()
    {
        var result = new List<SourceSavedSquadRoster>();
        List<SavedSquad> squads = ConfigData.CurrentShips.GetSavedSquads();
        for (int order = 0; order < squads.Count; order++)
        {
            SavedSquad squad = squads[order];
            if (squad == null || squad.Id < 0) continue;
            var entry = new SourceSavedSquadRoster {
                saved_squad_id = (long)squad.Id + 1,
                side = squad.Side,
                saved_squad_order = order,
                battles_fought = squad.Stats != null ? squad.Stats.BattlesFought : 0,
                name = squad.Name,
                shooting_strategy = Utilities.ConvertShootingStrategyTypeToName[
                    squad.ChosenShootingStrategy],
                cease_fire = squad.CeaseFire,
                should_chase = squad.IsSetToChase,
                is_matching_speed = squad.IsMatchingSpeed,
                has_custom_color = squad.HasCustomColor,
                custom_color = squad.Color,
                is_loaded_into_level = squad.IsLoadedIntoLevel,
            };
            foreach (SquadShip member in squad.GetSquadShips())
            {
                if (member == null) continue;
                FleetShip ship = member.GetFleetShip();
                if (ship == null)
                    throw new InvalidOperationException(
                        "Cannot export a SavedSquad member without its FleetShip identity.");
                entry.ships.Add(new SourceSavedSquadShip {
                    fleet_ship_id = member.FleetId,
                    ship_type = (int)member.ShipType,
                    is_dead = ship.IsDead,
                    health = ship.Health,
                    max_health = ship.MaxHealth,
                    offset = member.Offset,
                });
            }
            result.Add(entry);
        }
        return result;
    }

    [Serializable]
    private sealed class PhysicalScene
    {
        public int schema_version = 73;
        public SourceTargetingContext targeting_context;
        public int source_frame_count = Time.frameCount;
        // Stage.Pool.ItemCount is the source's shared next-identity
        // frontier, including retired commands/squads. Native scene
        // authoring must not reconstruct it from only surviving squads.
        public long source_pool_item_count;
        // Literal source LevelOptions identity, not an inferred campaign
        // mission. The native campaign author may independently verify
        // this against the canonical mission catalog before deployment.
        public int source_level_options_id;
        public int source_level_map_index;
        public string source_level_options_name;
        // Original LevelOptions.SupplyCapacity governs the user-selected
        // persistent FleetShip roster, not mining or temporary children.
        // -1 means that this capture did not provide a positive source cap.
        public int source_level_supply_capacity = -1;
        public int source_level_supply_player_side;
        // LevelConstructor creates these Carrier children for initial and
        // reinforcement deployments. Preserve the loaded source settings so
        // native staging never substitutes stock or inferred capacities.
        public int carrier_squad_count;
        public int carrier_carry_drone_max;
        public int carrier_carry_striker_max;
        public string level_name;
        public string stage_name;
        // Stage-level sound effects and music activation; menu audio remains client-owned.
        public bool activate_audio;
        // Authored MapData.Location, used only by the client soundtrack.
        public string music_location;
        // Authored Map prefab, independent of soundtrack/mission identity.
        public string map_background;
        public float fixed_dt_seconds;
        // Actual Stage presentation speed, independent of physics fixed dt.
        public float time_scale;
        public bool shots_harmless;
        public bool activate_collision_asteroids;
        public bool activate_mining;
        public bool activate_fog_of_war;
        // Authored Map orthographic half-height zoom limits. Zero means
        // the source map did not configure this optional presentation field.
        public int camera_min_zoom, camera_max_zoom;
        public CameraMotion camera_motion;
        // Source Stage or persisted user setting; graphical input only.
        public bool camera_edge_scrolling;
        public bool activate_hivemind;
        public int hivemind_initial_command_delay_seconds;
        public bool has_obstacles;
        public SourceCommandSettings command_settings;
        public int bee_side, human_side;
        public Vector2Int beehive_size_pixels;
        public bool has_policy_episode;
        // Original physical action capabilities captured even for ordinary
        // non-policy ships; policy authoring must not infer missing inputs.
        public bool native_policy_capabilities_captured = true;
        public SourcePolicyEpisode policy_episode = new SourcePolicyEpisode();
        public Vector2 min, max;
        // The original source's Map dimensions, not an estimate inferred
        // from a camera viewport or the ship confinement bounds.
        public Vector2 half_map_extents;
        public SourceCollisionAsteroidTimer collision_asteroid_timer;
        // Source Level.StartingPositions[Side-1] for a squad returning
        // in bounds before requesting its next HiveMind target.
        public Vector2[] starting_positions;
        // Counts survive original squad deaths, unlike the live roster.
        // Unity's 1-0 hotkeys wrap against this original side-specific count.
        public int[] original_squad_counts;
        // Exact Pathfinder grid dimensions and map-to-Unity affine frame,
        // not approximations from gameplay ForceBounds or broadphase.
        public int navigation_map_width, navigation_map_height;
        public Vector2 navigation_origin_world;
        public Vector2 navigation_x_axis_world, navigation_y_axis_world;
        public List<SourceShip> ships = new List<SourceShip>();
        public List<SourceSquad> squads = new List<SourceSquad>();
        // Source campaign selectors read CurrentShips' persistent roster,
        // including SavedSquads with no live Squad or Ship in this Level.
        public List<SourceSavedSquadRoster> saved_squad_roster =
            new List<SourceSavedSquadRoster>();
        public List<SourceObstacle> obstacles = new List<SourceObstacle>();
        public List<SourceObstacle> asteroid_pieces = new List<SourceObstacle>();
        public List<SourceMapObject> map_objects = new List<SourceMapObject>();
        public List<SourceProjectile> projectiles = new List<SourceProjectile>();
        public List<SourceHiveMindDiscovery> hivemind_discovery =
            new List<SourceHiveMindDiscovery>();
    }

    [Serializable]
    private sealed class SourceProjectile
    {
        public long entity_id;
        public int projectile_type, power, range;
        public Vector2 position, starting_position, velocity;
        public float angle_radians, rotation_degrees;
        public float rocket_timer_elapsed_seconds;
        public float beam_length_scale;
        public float bomb_timer_elapsed_seconds, bomb_local_rotation;
        public float explosion_elapsed_seconds, explosion_radius;
        public int rl_root_active_count;
        public long shooter_id, target_id, root_shot_id, command_outcome_id;
        public long rl_root_shooter_id;
        public int rl_root_shooter_side;
        public long contacted_ship_id, shooter_fleet_ship_id;
        public int shooter_side, weapon_slot;
        public bool shooter_is_fire_barge, self_detonation;
        public bool has_rocket_timer, rocket_timer_start_immediate;
        public bool has_beam_state;
        public bool has_bomb_state, bomb_pending_damage;
        public Vector2 bomb_local_offset;
        public bool has_explosion_state, explosion_harmless;
        public bool rl_track_shot, has_tracked_root, rl_root_contact, rl_root_near;
        public List<long> ignored_ship_ids = new List<long>();
        public List<long> hit_ship_ids = new List<long>();
        public List<long> hit_obstacle_ids = new List<long>();
    }

    [Serializable]
    private sealed class PhysicalCaptureIndex
    {
        public int schema_version = 1;
        public string kind = "bees_native_physical_capture_index";
        public List<PhysicalCaptureReference> captures = new List<PhysicalCaptureReference>();
    }

    [Serializable]
    private sealed class PhysicalCaptureReference
    {
        public int source_level_options_id;
        public int source_level_map_index;
        public string source_level_options_name;
        public string level_name;
        public string file;
        public string sha256;
        public string physics_matrix_file;
        public string physics_matrix_sha256;
        public string stage_palette_file;
        public string stage_palette_sha256;
        public string bundle_sha256;
    }

    [MenuItem("Bees/Native/Export Selected Level Physical Scene")]
    private static void Export()
    {
        var selected = Selection.activeGameObject;
        var level = selected == null ? null : selected.GetComponent<Level>();
        ExportLevel(level, contentAddressed: false);
        AssetDatabase.Refresh();
    }

    // One native source exporter serves interactive capture and a complete
    // collection of simultaneously initialized campaign/challenge Levels.
    // Never move Selection while exporting; doing so changes user/editor
    // state and can disturb the live Level or its selected units.
    [MenuItem("Bees/Native/Export All Active Level Physical Scenes")]
    private static void ExportAllActive()
    {
        var levels = UnityEngine.Object.FindObjectsByType<Level>(
            FindObjectsInactive.Exclude, FindObjectsSortMode.None);
        if (levels.Length == 0)
            throw new InvalidOperationException("No active Level exists for native physical capture.");
        Array.Sort(levels, (left, right) =>
            StringComparer.Ordinal.Compare(left.gameObject.name, right.gameObject.name));
        NativeEditorArtifactReference matrix = NativeEditorExportPaths.ExportPhysicsMatrix();
        var captures = new List<PhysicalCaptureReference>(levels.Length);
        foreach (var level in levels)
        {
            NativeEditorArtifactReference palette =
                NativeEditorExportPaths.ExportStagePalette(level.Stage, contentAddressed: true);
            PhysicalCaptureReference capture = ExportLevel(level, contentAddressed: true);
            capture.physics_matrix_file = matrix.file;
            capture.physics_matrix_sha256 = matrix.sha256;
            capture.stage_palette_file = palette.file;
            capture.stage_palette_sha256 = palette.sha256;
            capture.bundle_sha256 = NativeEditorExportPaths.CaptureBundleSha256(
                capture.sha256, matrix.sha256, palette.sha256);
            captures.Add(capture);
        }
        WriteCaptureIndex(captures);
        AssetDatabase.Refresh();
        Debug.Log("Exported " + levels.Length +
            " initialized native Level physical sources and their capture index without overwriting previous captures.");
    }

    private static PhysicalCaptureReference ExportLevel(Level level, bool contentAddressed)
    {
        if (level == null || level.Stage == null || level.State == null ||
            ConfigData.Configuration == null ||
            !IsFinite(level.MinX) || !IsFinite(level.MaxX) ||
            !IsFinite(level.MinY) || !IsFinite(level.MaxY) ||
            level.MinX >= level.MaxX || level.MinY >= level.MaxY ||
            level.HalfMapWidth <= 0 || level.HalfMapHeight <= 0 ||
            !IsFinite(level.Stage.FixedDeltaTime) ||
            level.Stage.FixedDeltaTime <= 0 ||
            !IsFinite(level.Stage.TimeScale) ||
            level.Stage.TimeScale <= 0 ||
            level.Map == null || level.Map.Transform == null)
        {
            throw new InvalidOperationException(
                "Select a fully initialized live Level with valid source bounds.");
        }

        if (level.StartingPositions == null ||
            level.StartingPositions.Length != 2 ||
            !IsFinite(level.StartingPositions[0].x) ||
            !IsFinite(level.StartingPositions[0].y) ||
            !IsFinite(level.StartingPositions[1].x) ||
            !IsFinite(level.StartingPositions[1].y))
        {
            throw new InvalidOperationException(
                "Native source squad return positions must be finite and complete.");
        }

        if (level.Stage.Pool == null || level.Stage.Pool.ItemCount < 0)
            throw new InvalidOperationException("Native source Level requires its live Stage pool identity.");
        var snapshot = new PhysicalScene {
            hivemind_discovery = CaptureHiveMindDiscovery(level.State),
            source_pool_item_count = level.Stage.Pool.ItemCount,
            source_level_options_id = level.CurrentLevelOptions != null
                ? level.CurrentLevelOptions.Id : -1,
            source_level_map_index = level.CurrentLevelOptions != null
                ? level.CurrentLevelOptions.MapIndex : -1,
            source_level_options_name = level.CurrentLevelOptions != null
                ? level.CurrentLevelOptions.Name : null,
            source_level_supply_capacity = level.CurrentLevelOptions != null &&
                level.CurrentLevelOptions.SupplyCapacity > 0
                ? level.CurrentLevelOptions.SupplyCapacity : -1,
            source_level_supply_player_side = level.HasPlayer
                ? ConfigData.Configuration.UserSide : 0,
            carrier_squad_count = ConfigData.Configuration.CarrierSquadCount,
            carrier_carry_drone_max = ConfigData.Configuration.CarrierCarryDroneMax,
            carrier_carry_striker_max = ConfigData.Configuration.CarrierCarryStrikerMax,
            targeting_context = new SourceTargetingContext { has_player = level.HasPlayer, user_side = ConfigData.Configuration.UserSide },
            level_name = !string.IsNullOrEmpty(level.Name)
                ? level.Name : level.gameObject.name,
            fixed_dt_seconds = level.Stage.FixedDeltaTime,
            time_scale = level.Stage.TimeScale,
            stage_name = level.Stage.gameObject.name,
            activate_audio = level.Stage.ActivateAudio,
            music_location = level.Stage.ActivateAudio && level.Stage.PlayMusic && level.MapData != null
                ? level.MapData.Location.ToString().ToLowerInvariant() : null,
            // Map.Name is assigned from the actual selected prefab's
            // authored catalog name by Map.Create, not inferred from
            // the music location or the level's bounding rectangle.
            map_background = level.Map.Name == "Pluto" ? "pluto"
                : level.Map.Name == "Neptune" ? "neptune"
                : level.Map.Name == "Titania" ? "titania"
                : level.Map.Name == "Uranus" ? "uranus" : null,
            shots_harmless = level.Stage.MakeShotsHarmless,
            activate_collision_asteroids = level.ActivateCollisionAsteroids,
            activate_mining = level.ActivateMining,
            activate_fog_of_war = level.ActivateFogOfWar,
            camera_min_zoom = level.Map.MinZoom > 0 &&
                level.Map.MaxZoom >= level.Map.MinZoom ? level.Map.MinZoom : 0,
            camera_max_zoom = level.Map.MinZoom > 0 &&
                level.Map.MaxZoom >= level.Map.MinZoom ? level.Map.MaxZoom : 0,
            camera_motion = new CameraMotion
            {
                scroll_step = level.Stage.ScrollSpeed,
                zoom_step = level.Stage.ZoomSpeed,
                initial_half_height = level.Stage.DefaultZoom,
                initial_center = ExportInitialCameraCenter(level),
                mouse_edge_distance = new[]
                {
                    level.Stage.MouseScrollDistanceFromEdge.x,
                    level.Stage.MouseScrollDistanceFromEdge.y
                },
                unlocked = level.Stage.UnlockCamera
            },
            camera_edge_scrolling = level.Stage.UseMouseScrolling ||
                (ConfigData.UserProgressData != null &&
                 ConfigData.UserProgressData.UseMouseScrolling),
            activate_hivemind = level.Stage.ActivateHiveMind,
            hivemind_initial_command_delay_seconds = level.Stage.InitialCommandDelay,
            has_obstacles = level.HasObstacles,
            command_settings = new SourceCommandSettings {
                max_command_seconds = ConfigData.StandardMaxCommandTime,
                ai_random_max_distance = ConfigData.Configuration.AIRandomMovementMaxDistance,
                ai_patrol_max_size = ConfigData.Configuration.AIPatrolMaxSize,
                ai_squad_patrol_seconds = ConfigData.Configuration.AISquadPatrolTime,
                ai_squad_following_seconds = ConfigData.Configuration.AISquadFollowingTime,
                ai_squad_guard_seconds = ConfigData.Configuration.AISquadGuardTime
            },
            bee_side = ConfigData.Configuration.BeeSide,
            human_side = ConfigData.Configuration.HumanSide,
            beehive_size_pixels = ConfigData.ShipSizes[ConfigData.ShipTypes.Beehive],
            min = new Vector2(level.MinX, level.MinY),
            max = new Vector2(level.MaxX, level.MaxY),
            half_map_extents = new Vector2(level.HalfMapWidth, level.HalfMapHeight),
            collision_asteroid_timer = CaptureCollisionAsteroidTimer(level),
            starting_positions = (Vector2[])level.StartingPositions.Clone(),
            original_squad_counts = (int[])level.State.OriginalSquadCounts.Clone(),
            saved_squad_roster = ExportSavedSquadRoster(),
            navigation_map_width = level.MapWidth,
            navigation_map_height = level.MapHeight,
            navigation_origin_world = level.Map.Transform.TransformPoint(
                Vector3.zero),
            navigation_x_axis_world =
                level.Map.Transform.TransformPoint(Vector3.right) -
                level.Map.Transform.TransformPoint(Vector3.zero),
            navigation_y_axis_world =
                level.Map.Transform.TransformPoint(Vector3.up) -
                level.Map.Transform.TransformPoint(Vector3.zero)
        };

        if (snapshot.original_squad_counts == null ||
            snapshot.original_squad_counts.Length != 2 ||
            snapshot.original_squad_counts[0] < 0 ||
            snapshot.original_squad_counts[1] < 0)
        {
            throw new InvalidOperationException(
                "Native squad hotkeys require the source's original side counts.");
        }

        if (snapshot.navigation_map_width <= 0 ||
            snapshot.navigation_map_height <= 0 ||
            !IsFinite(snapshot.navigation_origin_world.x) ||
            !IsFinite(snapshot.navigation_origin_world.y) ||
            !IsFinite(snapshot.navigation_x_axis_world.x) ||
            !IsFinite(snapshot.navigation_x_axis_world.y) ||
            !IsFinite(snapshot.navigation_y_axis_world.x) ||
            !IsFinite(snapshot.navigation_y_axis_world.y))
        {
            throw new InvalidOperationException(
                "Source Pathfinder map size or affine frame is invalid.");
        }

        if (RlOneVsOneEpisodeCoordinator.TryReadNativeInitialEpisode(
                level,
                out int beeSide, out int humanSide,
                out int beeStartingTsv, out int humanStartingTsv,
                out float timeoutSeconds, out int[] discoveryBaselines))
        {
            snapshot.has_policy_episode = true;
            snapshot.policy_episode = new SourcePolicyEpisode {
                bee_side = beeSide, human_side = humanSide,
                bee_starting_tsv = beeStartingTsv,
                human_starting_tsv = humanStartingTsv,
                timeout_seconds = timeoutSeconds,
                discovery_baselines = discoveryBaselines,
            };
        }

        if (string.IsNullOrWhiteSpace(snapshot.stage_name))
            throw new InvalidOperationException(
                "Native scene must retain the original Stage identity.");

        var queenSpawns = new Dictionary<long, JObject>();
        foreach (Ship ship in level.State.Ships)
        {
            if (ship == null || ship.IsDead) continue;
            if (ship.Body == null || ship.FleetShip == null ||
                ship.Health <= 0 || ship.MaxHealth <= 0 ||
                ship.OriginalHealth <= 0 || ship.Id <= 0)
            {
                throw new InvalidOperationException(
                    "Cannot export an incomplete source ship: " +
                    (ship == null ? "<null>" : ship.name));
            }
            var fleet = ship.FleetShip;
            if (!IsFinite(ship.SizeClass) || ship.SizeClass < 0f)
                throw new InvalidOperationException("Invalid source SizeClass on ship " + ship.Id);
            Collider2D healingZone = (ship as Beehive)?.HealCollider;
            Collider2D warpZone = (ship as WarpGate)?.WarpCollider;
            if ((ship is Beehive && healingZone == null) ||
                (ship is WarpGate && warpZone == null))
                throw new InvalidOperationException("Missing authored support collider on ship " + ship.Id);
            bool hasCommunication = RlOneVsOneAgent.TryReadCommunication(
                ship, out Vector4 communication);
            bool hasBoundPolicy = RlOneVsOneAgent.TryReadBoundPolicy(
                ship, out int policyTeamId,
                out int policyQuarterTurns, out bool movementDisabled);
            // Read only the real current policy controller. Do not request
            // a new frame or start the episode merely for export.
            CarrierShip carrierChild = ship as CarrierShip;
            bool hasParent = carrierChild != null &&
                carrierChild.Carrier != null && !carrierChild.Carrier.IsDead;
            if (hasBoundPolicy &&
                (ship.Side < 1 || ship.Side > level.State.InitialTsv.Length ||
                 level.State.InitialTsv[ship.Side - 1] <= 0))
            {
                throw new InvalidOperationException(
                    "Bound policy ship has no configured source episode TSV: " + ship.Id);
            }
            bool manualBargeCharge = ship is Barge barge &&
                !ship.IsRlPolicyControlled && !ship.Squad.HasCommand &&
                !ship.Squad.HasCommandQueue && ship.Squad.CommandQueue.Count == 0 &&
                ship.Squad.CommandQueueEmptyAction == null &&
                barge.TryCopyNativeManualChargeState(out int chargePhase, out _, out _) &&
                chargePhase == 2 && barge.IsCharging && barge.HasStartedCharging;
            if ((!ship.IsRlPolicyControlled || ship.IsUserControlled) &&
                ship.IsMoving && !ship.HasTargetCoordinates &&
                !ship.HasTargetDirection)
            {
                throw new InvalidOperationException(
                    "Cannot export an active movement order without a target: " + ship.Id);
            }
            if (ship.HasTargetDirection && ship.CannotChangeMovementOrders &&
                !manualBargeCharge)
                throw new InvalidOperationException(
                    "Cannot export a directional order held by a movement lock: " + ship.Id);
            if ((!ship.IsRlPolicyControlled || ship.IsUserControlled) &&
                ship.CannotChangeMovementOrders && ship.IsMoving &&
                !manualBargeCharge)
                throw new InvalidOperationException(
                    "Cannot export an active route held by a movement lock: " + ship.Id);
            if (ship.HasTargetDirection &&
                (ship.HasTargetCoordinates || ship.HasWaitingTargetCoordinates))
                throw new InvalidOperationException(
                    "Source ship has conflicting movement orders: " + ship.Id);
            float turningRadius = ConfigData.ShipTurningRadius;
            float halfWidth = ship.GetHalfWidth();
            float halfHeight = ship.GetHalfHeight();
            if (!IsFinite(turningRadius) || turningRadius <= 0f ||
                !IsFinite(halfWidth) || halfWidth <= 0f ||
                !IsFinite(halfHeight) || halfHeight <= 0f)
                throw new InvalidOperationException(
                    "Cannot export source game steering profile for ship: " + ship.Id);
            if (ship is Queen queen)
                queenSpawns.Add(ship.Id, ExportQueenSpawn(queen));
            snapshot.ships.Add(new SourceShip {
                combat_activity = new SourceCombatActivity {
                    enabled = ship.Stage.ActivateHiveMind, active = ship.InCombat,
                    window_seconds = ship.CombatActivityWindowSeconds,
                    elapsed_seconds = ship.CombatActivityElapsedSeconds,
                },
                entity_id = ship.Id,
                ship_type = (int)ship.ShipType,
                side = ship.Side,
                health = ship.Health,
                max_health = ship.MaxHealth,
                max_tsv = ship.OriginalTsv,
                current_tsv = ship.Tsv,
                mined_cargo = fleet.MineralsMinedThisLevel,
                original_health = ship.OriginalHealth,
                size_class = ship.SizeClass,
                size_pixels = ConfigData.ShipSizes[ship.ShipType],
                has_healing_zone = healingZone != null && healingZone.isActiveAndEnabled,
                has_warp_zone = warpZone != null && warpZone.isActiveAndEnabled,
                healing_zone = ExportShipSupportZone(level, ship, healingZone),
                warp_zone = ExportShipSupportZone(level, ship, warpZone),
                special = ExportShipSpecial(ship),
                fleet_ship_id = fleet.Id,
                persistent_fleet = fleet.Id > 0 &&
                    !ship.IsMinionShip && !ship.IsCarrierShip,
                position = ship.GetPosition(),
                rotation_degrees = ship.Rotation,
                rotation_speed = ship.RotationSpeed,
                base_speed = ship.Speed,
                current_speed = ship.CurrentSpeed,
                body_velocity = ship.Body.linearVelocity,
                weapon_rank_source = new SourceWeaponRank {
                    fleet_owner_ship_id = FindRankFleetOwner(ship),
                    ship_type_letter = (int)ship.ShipTypeLetter,
                    last_killed = ship.LastKilled,
                    fleet_damage_done = ship.FleetShip.DamageDone,
                    firepower = ship.Firepower,
                    max_range = ship.MaxRange,
                    speed = ship.Speed,
                },
                special_weapon = ExportSpecialWeapon(ship),
                target_geometry = new SourceShipTargetGeometry {
                    front_offset = halfHeight - ConfigData.OffsetFromFrontOfShip.GetValueOrDefault(ship.ShipType),
                    bounds_latched = ship.IsInBoundsLatched
                },
                height = ship.GetHeight(),
                turning_radius = turningRadius,
                half_width = halfWidth,
                half_height = halfHeight,
                offset_from_center = ship.OffsetFromCenter,
                path_clearance = ship.GetClearance(),
                mobile = ship.IsMobile,
                cannot_change_orders = ship.CannotChangeMovementOrders,
                user_controlled = ship.IsUserControlled,
                has_target_coordinates = ship.HasTargetCoordinates,
                target_coordinates = ship.TargetCoordinates,
                has_initial_move_destination = !ship.IsRlPolicyControlled &&
                    (ship.HasTargetCoordinates || ship.HasWaitingTargetCoordinates),
                initial_move_destination = ship.HasWaitingTargetCoordinates
                    ? ship.WaitingTargetCoordinates : ship.FinalDestination,
                has_initial_move_direction = !ship.IsRlPolicyControlled &&
                    ship.HasTargetDirection,
                initial_move_direction_degrees = ship.TargetDirection,
                is_rl_policy_controlled = ship.IsRlPolicyControlled,
                is_moving = ship.IsMoving,
                movement_direction = ship.RlMovementDirection,
                longest_side = ship.LongestSide,
                max_weapon_range = ship.MaxRange,
                firepower = ship.Firepower,
                is_bomber = ship.IsBomber,
                is_carrier_ship = ship.IsCarrierShip,
                has_communication = hasCommunication,
                has_bound_policy = hasBoundPolicy,
                policy_team_id = policyTeamId,
                policy_quarter_turns = policyQuarterTurns,
                policy_movement_disabled = movementDisabled,
                policy_cease_fire = ship.IsCeaseFire,
                source_sight = ship.Sight,
                effective_vision_range = HiveMindVision.GetEffectiveRange(ship),
                fog_vision_radius = ship.HasUserFogOfWarVision &&
                    ship.FogOfWarVision != null
                    ? ship.FogOfWarVision.Range * 0.5f : 0f,
                hivemind_registered = ship.IsHiveMindControlled,
                hivemind_vision_enabled = ship.HiveMindVision != null &&
                    ship.HiveMindVision.enabled &&
                    ship.HiveMindVision.gameObject.activeInHierarchy &&
                    ship.HiveMindVision.Collider != null &&
                    ship.HiveMindVision.Collider.enabled,
                // The Unity trigger keeps its Create-time Range even if
                // a weapon's observed MaxRange later changes.
                hivemind_sight_range = ship.HiveMindVision != null
                    ? ship.HiveMindVision.Range : 0,
                has_weapons = ship.HasWeapons,
                has_turrets = ship.HasTurrets,
                has_special_action = RlCombatPerception.HasSpecialAction(ship),
                special_ready = RlCombatPerception.GetSpecialReadiness(ship) > 0f,
                special_resource_fraction = RlCombatPerception.GetSpecialResourceFraction(ship),
                special_cooldown_fraction = RlCombatPerception.GetSpecialCooldownFraction(ship),
                special_phase = RlCombatPerception.GetSpecialPhase(ship),
                mining_possible = RlOneVsOneAgent.CanUseMiningAction(ship),
                healing_possible = RlOneVsOneAgent.CanUseHealingAction(ship),
                warp_possible = RlOneVsOneAgent.CanUseWarpAction(ship),
                // Carrier.Kill reassigns ordinary Drone/Striker children
                // too. Preserve their real link independently of whether
                // a neural policy happens to control this ship.
                is_carrier_child = carrierChild != null,
                has_living_parent_carrier = hasParent,
                parent_carrier_id = hasParent ? carrierChild.Carrier.Id : 0,
                side_starting_tsv = ship.Side > 0 && ship.Side <= level.State.InitialTsv.Length
                    ? level.State.InitialTsv[ship.Side - 1] : 0,
                team_retainable_mined_tsv = hasBoundPolicy
                    ? RlOneVsOneEpisodeCoordinator.GetRetainableMinedTsv(
                        level, ship.Side) : 0,
                // These are immutable observations of the original
                // physical Weapon slots, not policy action state. Preserve
                // them even on ordinary game hulls, so native policy
                // enrollment can later select the SAME source units
                // without inventing or resampling Bomb/Charge metadata.
                // The Rust importer ignores them for unbound controllers.
                self_weapons = ExportNonTurretSelfWeapons(ship),
                communication = communication,
                observed_weapons = ExportObservedWeapons(ship),
                turrets = ExportTurrets(ship)
            });
        }
        var capturedShipsById = new Dictionary<long, SourceShip>(snapshot.ships.Count);
        foreach (SourceShip capturedShip in snapshot.ships)
        {
            if (capturedShip.entity_id <= 0 ||
                capturedShipsById.ContainsKey(capturedShip.entity_id))
                throw new InvalidOperationException(
                    "Cannot index duplicate or invalid captured ship identity: " +
                    capturedShip.entity_id);
            capturedShipsById.Add(capturedShip.entity_id, capturedShip);
        }
        if (snapshot.has_policy_episode)
        {
            if (!RlOneVsOneEpisodeCoordinator.TryReadNativeEpisodeNumber(
                    level, out int episodeNumber))
            {
                throw new InvalidOperationException(
                    "Source MA-POCA episode identity is unavailable.");
            }
            snapshot.policy_episode.episode_number = episodeNumber;
            snapshot.policy_episode.team0_movement_disabled =
                RlOneVsOneTrainingBootstrap.CurrentMovementDisabledForTeam(0);
            snapshot.policy_episode.team1_movement_disabled =
                RlOneVsOneTrainingBootstrap.CurrentMovementDisabledForTeam(1);
            var registeredBoundShips = new HashSet<long>();
            foreach (var member in RlOneVsOneAgent.ReadNativeGroupMembers(level))
            {
                if (member.Side != snapshot.policy_episode.bee_side &&
                    member.Side != snapshot.policy_episode.human_side)
                {
                    throw new InvalidOperationException(
                        "MA-POCA group participant belongs to another source side.");
                }
                if (member.BoundShipId != 0)
                {
                    capturedShipsById.TryGetValue(member.BoundShipId, out SourceShip bound);
                    if (bound == null || !bound.has_bound_policy ||
                        bound.side != member.Side ||
                        bound.policy_team_id != member.TeamId ||
                        !registeredBoundShips.Add(member.BoundShipId))
                    {
                        throw new InvalidOperationException(
                            "MA-POCA participant does not own its exported policy ship.");
                    }
                }
                snapshot.policy_episode.group_participants.Add(
                    new SourceGroupParticipant {
                        agent_id = member.AgentId, side = member.Side,
                        team_id = member.TeamId, ship_id = member.BoundShipId
                    });
            }
            foreach (SourceShip ship in snapshot.ships)
            {
                if (ship.has_bound_policy &&
                    !registeredBoundShips.Contains(ship.entity_id))
                {
                    throw new InvalidOperationException(
                        "Exported policy ship has no participating MA-POCA Agent.");
                }
            }
        }
        if (!snapshot.has_policy_episode &&
            snapshot.ships.Exists(ship => ship.has_bound_policy))
        {
            throw new InvalidOperationException(
                "A bound policy requires the real source episode seed; " +
                "do not invent starting TSV or discovery reward baselines.");
        }
        if (snapshot.ships.Count == 0)
        {
            throw new InvalidOperationException(
                "Native scene export requires at least one living source ship.");
        }

        // Source GameState.Squads defines membership and source order; the
        // physics snapshot alone cannot recover command or group ownership.
        // Reject partial formation, double ownership and unbound living
        // ships rather than constructing a plausible but false native game.
        var liveIds = new HashSet<long>();
        foreach (var ship in snapshot.ships) liveIds.Add(ship.entity_id);
        var registered = new HashSet<long>();
        var liveSquadNumbers = new HashSet<long>();
        var queenMinionOwners = new Dictionary<long, (long queenId, long waveSequence)>();
        foreach (Ship ship in level.State.Ships)
        {
            if (ship is not Queen queen) continue;
            foreach (var identity in queen.MinionSquadWaveIdentities)
            {
                if (identity.squadItemId <= 0 || identity.waveSequence <= 0 ||
                    queenMinionOwners.ContainsKey(identity.squadItemId))
                    throw new InvalidOperationException(
                        "Invalid or duplicate Queen minion Squad identity: " + identity.squadItemId);
                queenMinionOwners.Add(identity.squadItemId,
                    (queen.Id, identity.waveSequence));
            }
        }
        var savedSquadOrderById = new Dictionary<long, int>();
        var savedSquads = ConfigData.CurrentShips.GetSavedSquads();
        for (int i = 0; i < savedSquads.Count; i++)
        {
            SavedSquad saved = savedSquads[i];
            if (saved != null && saved.Id >= 0)
            {
                long nativeId = (long)saved.Id + 1;
                if (!savedSquadOrderById.ContainsKey(nativeId))
                    savedSquadOrderById.Add(nativeId, i);
            }
        }
        foreach (Squad squad in level.State.Squads)
        {
            if (squad == null || squad.IsDead) continue;
            if (squad.ItemId <= 0 || squad.Side <= 0)
                throw new InvalidOperationException(
                    "Cannot export a Squad without an allocated source identity.");
            if (squad.Side > snapshot.original_squad_counts.Length ||
                squad.SquadNumber <= 0 ||
                (!squad.IsMinionSquad &&
                 (squad.SquadNumber > snapshot.original_squad_counts[squad.Side - 1] ||
                  !liveSquadNumbers.Add(((long)squad.Side << 32) | (uint)squad.SquadNumber))))
            {
                throw new InvalidOperationException(
                    "Invalid or repeated source squad number for side " + squad.Side);
            }
            var members = squad.GetShips();
            if (members == null || members.Count == 0)
                throw new InvalidOperationException(
                    "Cannot export an empty living Squad " + squad.ItemId);
            long savedSquadId = !squad.IsMinionSquad && squad.SavedSquad != null &&
                squad.SavedSquad.HasBeenSavedToStorage && squad.SavedSquad.Id >= 0
                ? (long)squad.SavedSquad.Id + 1 : 0;
            int savedSquadOrder = savedSquadId > 0 &&
                savedSquadOrderById.TryGetValue(savedSquadId, out int savedOrder)
                ? savedOrder : -1;
            var sourceSquad = new SourceSquad {
                item_id = squad.ItemId, side = squad.Side,
                saved_squad_id = savedSquadId,
                saved_squad_order = savedSquadOrder,
                saved_squad_battles_fought = squad.SavedSquad != null
                    ? squad.SavedSquad.Stats.BattlesFought : -1,
                saved_squad_is_loaded_into_level = squad.SavedSquad != null &&
                    squad.SavedSquad.IsLoadedIntoLevel,
                name = squad.Name,
                squad_number = squad.SquadNumber,
                is_minion_squad = squad.IsMinionSquad,
                user_controlled = squad.IsUserControlled,
                can_accept_input = squad.CanAcceptUserInput,
                locked_on = squad.IsLockedOn,
                should_chase = squad.ShouldChase(),
                is_matching_speed = squad.IsMatchingSpeed,
                current_speed = squad.CurrentSpeed,
                cease_fire = squad.CeaseFire,
                has_custom_color = squad.HasCustomColor,
                custom_color = squad.Color,
                is_carrier_squad = squad.IsCarrierSquad,
                is_hivemind_controlled = squad.IsHiveMindControlled,
                is_immobile = squad.IsImmobile,
                opponent_id_decimal = squad.OpponentId.ToString(System.Globalization.CultureInfo.InvariantCulture),
                shooting_strategy = Utilities.ConvertShootingStrategyTypeToName[squad.GetShootingStrategy()]
            };
            if (queenMinionOwners.TryGetValue(squad.ItemId, out var queenOwner))
            {
                if (!squad.IsMinionSquad)
                    throw new InvalidOperationException(
                        "Queen wave identity points to a non-minion Squad: " + squad.ItemId);
                sourceSquad.queen_id = queenOwner.queenId;
                sourceSquad.queen_wave_sequence = queenOwner.waveSequence;
            }
            Command active = squad.GetCommand();
            MoveToPoint pendingUranusBargeMove = squad.CommandQueue.Count == 1
                ? squad.CommandQueue.Peek() as MoveToPoint
                : null;
            Vector2 pendingUranusBargeDestination = pendingUranusBargeMove != null
                ? level.Map.Transform.InverseTransformPoint(pendingUranusBargeMove.Destination)
                : Vector2.zero;
            bool nativeUranusBargeQueueOwnsCallback = level.CurrentLevelOptions != null &&
                level.CurrentLevelOptions.Id == 11 &&
                squad.Side == ConfigData.Configuration.HumanSide &&
                members.Count == 3 && members.All(ship =>
                    ship != null && ship.ShipType == ConfigData.ShipTypes.Barge) &&
                !squad.HasCommand && active == null && squad.HasCommandQueue &&
                squad.CommandQueueEmptyAction != null && pendingUranusBargeMove != null &&
                !pendingUranusBargeMove.IsDead && !pendingUranusBargeMove.IsFinalized &&
                pendingUranusBargeMove.Level == level && pendingUranusBargeMove.OutcomeId == 0 &&
                pendingUranusBargeMove.CommandType == ConfigData.CommandTypes.MoveToPoint &&
                !pendingUranusBargeMove.HasEnemy &&
                Mathf.Abs(pendingUranusBargeDestination.x) <= 0.001f &&
                Mathf.Abs(pendingUranusBargeDestination.y) <= 0.001f;
            Aggressive activeAggressive = active as Aggressive;
            Squad aggressiveTarget = activeAggressive != null && activeAggressive.HasEnemy
                ? activeAggressive.EnemySquad
                : null;
            List<Ship> aggressiveTargetMembers = aggressiveTarget != null
                ? aggressiveTarget.GetShips()
                : null;
            bool nativePlutoGunshipAttackOwnsCallback = level.CurrentLevelOptions != null &&
                level.CurrentLevelOptions.Id == 0 &&
                squad.Side == ConfigData.Configuration.HumanSide &&
                members.Count == 1 && members[0].ShipType == ConfigData.ShipTypes.Gunship &&
                squad.HasCommand && activeAggressive != null &&
                activeAggressive.CommandType == ConfigData.CommandTypes.Aggressive &&
                !activeAggressive.IsDead && !activeAggressive.IsFinalized &&
                activeAggressive.Level == level && activeAggressive.OutcomeId == 0 &&
                !activeAggressive.HasStoredOutcomeRecord &&
                !activeAggressive.HasShootingStrategy &&
                !activeAggressive.IsHiveMindCommand && aggressiveTarget != null &&
                !aggressiveTarget.IsDead && aggressiveTarget.Level == level &&
                aggressiveTarget.Side == ConfigData.Configuration.AISide &&
                aggressiveTargetMembers != null && aggressiveTargetMembers.Count == 1 &&
                aggressiveTargetMembers[0].ShipType == ConfigData.ShipTypes.Honeybee &&
                squad.HasCommandQueue && squad.CommandQueue.Count == 0 &&
                squad.CommandQueueEmptyAction != null;
            MoveToPoint activePlutoGunshipArrivalMove = active as MoveToPoint;
            int humanSideIndex = ConfigData.Configuration.HumanSide - 1;
            Vector2 expectedPlutoGunshipArrival = level.StartingPositions != null &&
                humanSideIndex >= 0 && humanSideIndex < level.StartingPositions.Length
                ? level.Map.Transform.InverseTransformPoint(
                    level.StartingPositions[humanSideIndex] + new Vector2(0f, 40f))
                : Vector2.zero;
            Vector2 actualPlutoGunshipDestination = activePlutoGunshipArrivalMove != null
                ? level.Map.Transform.InverseTransformPoint(activePlutoGunshipArrivalMove.Destination)
                : Vector2.zero;
            bool nativePlutoGunshipArrivalOwnsCallback = level.CurrentLevelOptions != null &&
                level.CurrentLevelOptions.Id == 0 &&
                squad.Side == ConfigData.Configuration.HumanSide &&
                members.Count == 1 && members[0].ShipType == ConfigData.ShipTypes.Gunship &&
                activePlutoGunshipArrivalMove != null && squad.HasCommand &&
                !activePlutoGunshipArrivalMove.IsDead &&
                !activePlutoGunshipArrivalMove.IsFinalized &&
                activePlutoGunshipArrivalMove.Level == level &&
                activePlutoGunshipArrivalMove.OutcomeId == 0 &&
                activePlutoGunshipArrivalMove.CommandType == ConfigData.CommandTypes.MoveToPoint &&
                !activePlutoGunshipArrivalMove.HasEnemy && squad.HasCommandQueue &&
                squad.CommandQueue.Count == 0 && squad.CommandQueueEmptyAction != null &&
                level.StartingPositions != null && humanSideIndex >= 0 &&
                humanSideIndex < level.StartingPositions.Length &&
                Mathf.Abs(actualPlutoGunshipDestination.x - expectedPlutoGunshipArrival.x) <= 0.001f &&
                Mathf.Abs(actualPlutoGunshipDestination.y - expectedPlutoGunshipArrival.y) <= 0.001f;
            if (!nativeUranusBargeQueueOwnsCallback &&
                !nativePlutoGunshipAttackOwnsCallback &&
                !nativePlutoGunshipArrivalOwnsCallback &&
                (squad.HasCommand || active != null ||
                 squad.HasCommandQueue || squad.CommandQueue.Count > 0))
            {
                bool isPointMove = active is MoveToPoint &&
                    active.CommandType == ConfigData.CommandTypes.MoveToPoint;
                bool isRandomMove = active is MoveToRandom &&
                    active.CommandType == ConfigData.CommandTypes.MoveToRandom;
                bool isAggressive = active is Aggressive &&
                    active.CommandType == ConfigData.CommandTypes.Aggressive;
                bool isCircle = active is CircleSquad &&
                    active.CommandType == ConfigData.CommandTypes.CircleSquad;
                bool isClosestFriendly = active is ClosestFriendly &&
                    active.CommandType == ConfigData.CommandTypes.ClosestFriendly;
                bool isGuard = active is Guard &&
                    active.CommandType == ConfigData.CommandTypes.Guard;
                bool isCharge = active is Charge &&
                    active.CommandType == ConfigData.CommandTypes.Charge;
                bool isBombingRun = active is BombingRun &&
                    active.CommandType == ConfigData.CommandTypes.BombingRun;
                bool isMining = active is Mining &&
                    active.CommandType == ConfigData.CommandTypes.Mining;
                bool isPatrol = active is Patrol &&
                    active.CommandType == ConfigData.CommandTypes.Patrol;
                bool isHold = active is Hold &&
                    active.CommandType == ConfigData.CommandTypes.Hold;
                bool isScouting = active is Scouting &&
                    active.CommandType == ConfigData.CommandTypes.Scouting;
                bool isHeal = active is Heal &&
                    active.CommandType == ConfigData.CommandTypes.Heal;
                bool isFullRetreat = active is FullRetreat &&
                    active.CommandType == ConfigData.CommandTypes.FullRetreat;
                bool isSwipe = active is SwipeSquad &&
                    (active.CommandType == ConfigData.CommandTypes.RightSwipe ||
                     active.CommandType == ConfigData.CommandTypes.LeftSwipe);
                bool isInAndOut = active is InAndOut &&
                    active.CommandType == ConfigData.CommandTypes.InAndOut;
                bool isRetreat = active is Retreat &&
                    active.CommandType == ConfigData.CommandTypes.Retreat;
                bool retreatAlreadySafe = isRetreat && ((Retreat)active).NativeAlreadySafe;
                bool isUncreditedRandomMove = isRandomMove && active.OutcomeId == 0;
                MoveToPoint honeybeeOpeningMove = active as MoveToPoint;
                Vector2 honeybeeOpeningDestination = honeybeeOpeningMove != null
                    ? level.Map.Transform.InverseTransformPoint(honeybeeOpeningMove.Destination)
                    : Vector2.zero;
                bool repeatPlutoHoneybeeQueue = level.CurrentLevelOptions != null &&
                    level.CurrentLevelOptions.Id == 0 && squad.Side == ConfigData.Configuration.AISide &&
                    members.Count == 1 && members[0].ShipType == ConfigData.ShipTypes.Honeybee &&
                    isPointMove && honeybeeOpeningMove != null &&
                    Mathf.Abs(honeybeeOpeningDestination.x - 70f) <= 0.001f &&
                    Mathf.Abs(honeybeeOpeningDestination.y + 30f) <= 0.001f &&
                    squad.CommandQueue.Count == 5 && squad.CommandQueueEmptyAction != null &&
                    squad.CommandQueue.All(queued => queued is MoveToRandom random &&
                        random.CommandType == ConfigData.CommandTypes.MoveToRandom &&
                        !random.HasEnemy && random.ExportRange() == 16);
                bool canContinueScriptedQueue = active != null &&
                    (isPointMove || isRandomMove || isAggressive) && !active.IsHiveMindCommand &&
                    squad.CommandQueue.Count > 0 &&
                    (squad.CommandQueueEmptyAction == null || repeatPlutoHoneybeeQueue);
                bool hasQueueState = squad.HasCommandQueue ||
                    squad.CommandQueue.Count > 0 || squad.CommandQueueEmptyAction != null;
                if (!squad.HasCommand || active == null || active.IsDead || active.IsFinalized ||
                    (!isPointMove && !isRandomMove && !isAggressive && !isCircle && !isClosestFriendly && !isGuard && !isCharge && !isBombingRun && !isMining && !isPatrol && !isHold && !isScouting && !isHeal && !isFullRetreat && !isSwipe && !isInAndOut && !isRetreat) || active.IsHiveMindCommand ||
                    active.ItemId <= 0 || active.OutcomeId != 0 ||
                    (!(isUncreditedRandomMove || isAggressive || isCircle || isClosestFriendly || isGuard || isCharge || isBombingRun || isMining || isPatrol || isHold || isScouting || isHeal || isFullRetreat || isSwipe || isInAndOut || isRetreat) &&
                        (active.HasStoredOutcomeRecord || active.HasShootingStrategy)) ||
                    (isAggressive || isCircle || isCharge || isBombingRun || isSwipe || isInAndOut || isRetreat
                        ? (!active.HasEnemy || active.EnemySquad == null || active.EnemySquad.IsDead ||
                            active.EnemySquad.Level != level || active.EnemySquad.Side == squad.Side ||
                            active.EnemySquad.ItemId <= 0)
                        : active.HasEnemy) ||
                    (isPointMove && !canContinueScriptedQueue &&
                        (!squad.IsUserControlled || !squad.CanAcceptUserInput)) ||
                    (hasQueueState && !canContinueScriptedQueue) ||
                    (active.CommandTimer == null && !isHold && !retreatAlreadySafe) ||
                    (active.TimeoutTimer == null && !isSwipe && !isInAndOut && !isRetreat) ||
                    (!(isHold || isScouting || retreatAlreadySafe) && (active.CommandTimer == null || active.CommandTimer.Action == null ||
                    (active.CommandTimer.IsCanceled && !isMining) ||
                    !IsFinite(active.CommandTimer.Length) || active.CommandTimer.Length <= 0f ||
                    !IsFinite(active.CommandTimer.Elapsed) || active.CommandTimer.Elapsed < 0f ||
                    !active.CommandTimer.IsRecurring)) ||
                    (!isAggressive && !isCircle && !isGuard && !isBombingRun && !isMining && !isPatrol && !isScouting && !isHeal && !isSwipe && !isInAndOut && !isRetreat && (active.TimeoutTimer.Action == null ||
                        active.TimeoutTimer.IsCanceled ||
                        !IsFinite(active.TimeoutTimer.Length) || active.TimeoutTimer.Length <= 0f ||
                        !IsFinite(active.TimeoutTimer.Elapsed) || active.TimeoutTimer.Elapsed < 0f ||
                        active.TimeoutTimer.IsRecurring)))
                    throw new InvalidOperationException(
                        "Only active MoveToPoint, MoveToRandom, Aggressive, CircleSquad, ClosestFriendly, Guard, Charge, BombingRun, Mining, Patrol, Hold, Scouting, Heal, FullRetreat, SwipeSquad, InAndOut, or Retreat commands with representable state can be imported: " + squad.ItemId);
                if (isAggressive)
                {
                    Aggressive aggressive = (Aggressive)active;
                    List<long> currentMemberIds = members
                        .Select(ship => ship == null ? 0 : ship.Id).ToList();
                    List<long> coroutineMembers = aggressive.HasPendingMoveTowardsEnemies
                        ? aggressive.MoveTowardsEnemiesShips.Select(ship => ship.Id).ToList()
                        : new List<long>();
                    int? coroutineCursor = aggressive.HasPendingMoveTowardsEnemies
                        ? aggressive.MoveTowardsEnemiesNextShipIndex : (int?)null;
                    if (aggressive.ConsecutiveTimesWithinRange < 0 ||
                        aggressive.ConsecutiveTimesWithinRange > 2 ||
                        (aggressive.IsComfortablyWithinRange &&
                            aggressive.ConsecutiveTimesWithinRange != 0) ||
                        (aggressive.HasTakenPosition && !aggressive.IsComfortablyWithinRange) ||
                        (aggressive.HasPendingMoveTowardsEnemies &&
                            (!coroutineCursor.HasValue || coroutineCursor < 0 ||
                                coroutineCursor > coroutineMembers.Count ||
                                !coroutineMembers.SequenceEqual(currentMemberIds))) ||
                        (!aggressive.HasPendingMoveTowardsEnemies && coroutineMembers.Count != 0))
                        throw new InvalidOperationException(
                            "Aggressive command has an unrepresentable in-flight cursor: " + squad.ItemId);

                    SourceActiveAggressiveCommand capture = new SourceActiveAggressiveCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        comfortably_in_range = aggressive.IsComfortablyWithinRange,
                        consecutive_range_polls = aggressive.ConsecutiveTimesWithinRange,
                        has_taken_position = aggressive.HasTakenPosition,
                        close_to_target = active.IsCloseToTarget,
                        coroutine_member_ids = coroutineMembers,
                        coroutine_next_member = coroutineCursor ?? -1,
                        target_original_queue = active.OriginalQueue
                            .Select(target => target == null ? 0 : target.Id).ToList(),
                        target_pending_queue = active.TargetingQueue
                            .Select(target => target == null ? 0 : target.Id).ToList(),
                    };
                    foreach (Ship ship in members)
                    {
                        if (ship.TargetEnemyShipToFollow != null)
                            capture.retained_targets.Add(new SourceRetainedCommandTarget {
                                ship_id = ship.Id,
                                target_ship_id = ship.TargetEnemyShipToFollow.Id,
                            });
                    }
                    if (capture.target_original_queue.Any(id => id <= 0) ||
                        capture.target_pending_queue.Any(id => id <= 0))
                        throw new InvalidOperationException(
                            "Aggressive command has an invalid target queue: " + squad.ItemId);
                    sourceSquad.initial_aggressive_command = capture;
                }
                else if (isCircle)
                {
                    CircleSquad circle = (CircleSquad)active;
                    if (circle.NativeReachedEnemy != circle.NativeHasSetIdealDistance ||
                        !IsFinite(circle.NativeIdealDistance) || circle.NativeIdealDistance < 0f ||
                        !IsFinite(circle.NativeLastDestination.x) ||
                        !IsFinite(circle.NativeLastDestination.y) ||
                        (circle.NativeReachedEnemy
                            ? Mathf.Abs(active.CommandTimer.Length - 0.25f) > 0.001f
                            : Mathf.Abs(active.CommandTimer.Length - 3f) > 0.001f))
                        throw new InvalidOperationException(
                            "CircleSquad has an unrepresentable active orbit state: " + squad.ItemId);
                    sourceSquad.initial_circle_command = new SourceActiveCircleCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        reached_enemy = circle.NativeReachedEnemy,
                        has_set_ideal_distance = circle.NativeHasSetIdealDistance,
                        ideal_distance = circle.NativeIdealDistance,
                        last_destination = circle.NativeLastDestination,
                    };
                }
                else if (isClosestFriendly || isGuard)
                {
                    long targetSquadId = isGuard
                        ? ((Guard)active).NativeGuardedSquadItemId
                        : ((ClosestFriendly)active).NativeClosestFriendlySquadItemId;
                    int guardPosition = isGuard ? ((Guard)active).GuardPosition : -1;
                    if (targetSquadId <= 0 ||
                        (isGuard && (guardPosition < 0 || guardPosition > 3)) ||
                        Mathf.Abs(active.CommandTimer.Length - 3f) > 0.001f)
                        throw new InvalidOperationException(
                            "Friendly-follow command has an unrepresentable target or timer: " + squad.ItemId);
                    SourceActiveFriendlyCommand capture = new SourceActiveFriendlyCommand {
                        command_id = active.ItemId,
                        target_squad_item_id = targetSquadId,
                        guard = isGuard,
                        has_timeout = isClosestFriendly,
                        guard_position = guardPosition,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        timeout = new SourceTimerState {
                            length_seconds = active.TimeoutTimer.Length,
                            elapsed_seconds = active.TimeoutTimer.Elapsed,
                            recurring = active.TimeoutTimer.IsRecurring,
                            canceled = active.TimeoutTimer.IsCanceled,
                            start_immediate = active.TimeoutTimer.StartImmediate,
                        },
                    };
                    if (isClosestFriendly)
                    {
                        if (active.TimeoutTimer.Action == null || active.TimeoutTimer.IsCanceled ||
                            active.TimeoutTimer.IsRecurring ||
                            !IsFinite(active.TimeoutTimer.Length) || active.TimeoutTimer.Length <= 0f ||
                            !IsFinite(active.TimeoutTimer.Elapsed) || active.TimeoutTimer.Elapsed < 0f)
                            throw new InvalidOperationException(
                                "ClosestFriendly has an unrepresentable timeout: " + squad.ItemId);
                    }
                    sourceSquad.initial_friendly_command = capture;
                }
                else if (isCharge)
                {
                    if (members.Count == 0 || members.Any(member =>
                        member == null || member.ShipType != ConfigData.ShipTypes.Barge))
                        throw new InvalidOperationException(
                            "Charge command contains a non-Barge member: " + squad.ItemId);
                    sourceSquad.initial_charge_command = new SourceActiveChargeCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        timeout = new SourceTimerState {
                            length_seconds = active.TimeoutTimer.Length,
                            elapsed_seconds = active.TimeoutTimer.Elapsed,
                            recurring = active.TimeoutTimer.IsRecurring,
                            canceled = active.TimeoutTimer.IsCanceled,
                            start_immediate = active.TimeoutTimer.StartImmediate,
                        },
                    };
                }
                else if (isBombingRun)
                {
                    BombingRun bombing = (BombingRun)active;
                    if (members.Count == 0 || members.Any(member => member == null ||
                        (member.ShipType != ConfigData.ShipTypes.FireBarge &&
                         member.ShipType != ConfigData.ShipTypes.Striker &&
                         member.ShipType != ConfigData.ShipTypes.YellowJacket)) ||
                        bombing.NativeTimerLoops < 0 ||
                        (bombing.IsCloseToTarget
                            ? Mathf.Abs(active.CommandTimer.Length - 0.25f) > 0.001f
                            : Mathf.Abs(active.CommandTimer.Length - 2f) > 0.001f))
                        throw new InvalidOperationException(
                            "BombingRun has an unrepresentable active roster or timer: " + squad.ItemId);
                    SourceActiveBombingCommand capture = new SourceActiveBombingCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        fast_poll = bombing.IsCloseToTarget,
                        timer_loops = bombing.NativeTimerLoops,
                    };
                    foreach (Striker striker in members.OfType<Striker>())
                    {
                        if (striker.HasReturnedToCarrier && !striker.HasCompletedRun)
                            throw new InvalidOperationException(
                                "Striker return state has no completed run: " + striker.Id);
                        capture.strikers.Add(new SourceStrikerBombingState {
                            ship_id = striker.Id,
                            completed = striker.HasCompletedRun,
                            returned = striker.HasReturnedToCarrier,
                        });
                    }
                    long[] completedStrikerIds = capture.strikers
                        .Where(striker => striker.returned)
                        .Select(striker => striker.ship_id).OrderBy(id => id).ToArray();
                    long[] sourceCompletedIds = bombing.ShipsCompletedCommand
                        .Where(ship => ship != null).Select(ship => ship.Id)
                        .OrderBy(id => id).ToArray();
                    if (!completedStrikerIds.SequenceEqual(sourceCompletedIds))
                        throw new InvalidOperationException(
                            "BombingRun completed-Striker set is inconsistent: " + squad.ItemId);
                    sourceSquad.initial_bombing_command = capture;
                }
                else if (isMining)
                {
                    Mining mining = (Mining)active;
                    List<long> miningShipIds = mining.CopyNativeMiningShipIds(false);
                    List<long> currentlyMiningIds = mining.CopyNativeMiningShipIds(true);
                    bool hasMiningTimer = mining.NativeHasMiningTimer;
                    bool hasStopMovingTimer = mining.NativeHasStopMovingTimer;
                    long targetAsteroidId = mining.NativeTargetAsteroidId;
                    Vector2 destinationOffset = mining.NativeDestinationOffset;
                    if (targetAsteroidId <= 0 ||
                        miningShipIds.Any(id => !members.Any(member => member.Id == id)) ||
                        currentlyMiningIds.Any(id => !miningShipIds.Contains(id)) ||
                        !IsFinite(destinationOffset.x) || !IsFinite(destinationOffset.y) ||
                        mining.NativeMinedTsv < 0 ||
                        (hasStopMovingTimer && !mining.NativeHasFoundAsteroid) ||
                        (currentlyMiningIds.Count > 0 && !hasMiningTimer) ||
                        (active.CommandTimer.IsCanceled && !mining.NativeHasFoundAsteroid))
                        throw new InvalidOperationException(
                            "Mining command has an unrepresentable active roster or timer: " + squad.ItemId);
                    SourceActiveMiningCommand capture = new SourceActiveMiningCommand {
                        command_id = active.ItemId,
                        target_asteroid_id = targetAsteroidId,
                        mined_tsv = mining.NativeMinedTsv,
                        destination_offset = destinationOffset,
                        has_found_all = mining.NativeHasFoundAsteroid,
                        mining_ship_ids = miningShipIds,
                        currently_mining_ship_ids = currentlyMiningIds,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                    };
                    foreach (long miningShipId in currentlyMiningIds)
                    {
                        Ship miningShip = members.First(member => member.Id == miningShipId);
                        Animator animator = miningShip.ShipAnimationController != null
                            ? miningShip.ShipAnimationController.Animator : null;
                        if (animator == null && miningShip.ShipAnimation != null)
                        {
                            animator = miningShip.ShipAnimation.GetComponentInChildren<Animator>();
                        }
                        float elapsedSeconds = 0f;
                        if (animator != null && animator.isActiveAndEnabled)
                        {
                            AnimatorStateInfo animationState = animator.GetCurrentAnimatorStateInfo(0);
                            elapsedSeconds = animationState.normalizedTime * animationState.length;
                        }
                        if (!IsFinite(elapsedSeconds) || elapsedSeconds < 0f)
                            throw new InvalidOperationException(
                                "Mining ship animation phase cannot be represented: " + miningShipId);
                        capture.mining_animation_states.Add(new SourceMiningAnimationState {
                            ship_id = miningShipId,
                            elapsed_seconds = elapsedSeconds,
                        });
                    }
                    if (hasMiningTimer)
                    {
                        capture.mining_poll = new SourceTimerState {
                            length_seconds = 5f,
                            elapsed_seconds = mining.NativeMiningTimerElapsed,
                            recurring = true,
                            start_immediate = mining.NativeMiningTimerStartImmediate,
                        };
                    }
                    if (hasStopMovingTimer)
                    {
                        capture.stop_moving_poll = new SourceTimerState {
                            length_seconds = 5f,
                            elapsed_seconds = mining.NativeStopMovingTimerElapsed,
                            recurring = false,
                            start_immediate = mining.NativeStopMovingTimerStartImmediate,
                        };
                    }
                    sourceSquad.initial_mining_command = capture;
                }
                else if (isPatrol)
                {
                    Patrol patrol = (Patrol)active;
                    SourceActivePatrolCommand capture = new SourceActivePatrolCommand {
                        command_id = active.ItemId,
                        corners = new[] { patrol.NativeTopLeft, patrol.NativeTopRight,
                            patrol.NativeBottomRight, patrol.NativeBottomLeft },
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                    };
                    if (capture.corners.Any(point => !IsFinite(point.x) || !IsFinite(point.y)))
                        throw new InvalidOperationException("Patrol route is not finite: " + squad.ItemId);
                    sourceSquad.initial_patrol_command = capture;
                }
                else if (isHold)
                {
                    sourceSquad.initial_hold_command = new SourceActiveHoldCommand {
                        command_id = active.ItemId,
                        timeout = new SourceTimerState {
                            length_seconds = active.TimeoutTimer.Length,
                            elapsed_seconds = active.TimeoutTimer.Elapsed,
                            recurring = active.TimeoutTimer.IsRecurring,
                            canceled = active.TimeoutTimer.IsCanceled,
                            start_immediate = active.TimeoutTimer.StartImmediate,
                        },
                    };
                }
                else if (isScouting)
                {
                    Scouting scouting = (Scouting)active;
                    List<long> scoutIds = scouting.CopyNativeScoutIds();
                    bool hasTimeout = !active.TimeoutTimer.IsCanceled;
                    if (active.CommandTimer.IsCanceled || !active.CommandTimer.IsRecurring ||
                        Mathf.Abs(active.CommandTimer.Length - 5f) > 0.001f ||
                        (hasTimeout && (active.TimeoutTimer.Action == null ||
                            active.TimeoutTimer.IsRecurring ||
                            Mathf.Abs(active.TimeoutTimer.Length - 300f) > 0.001f)) ||
                        (scouting.NativeFoundShips != !hasTimeout) ||
                        ((scoutIds.Count > 0) != scouting.NativeHasBeaconTimer))
                        throw new InvalidOperationException(
                            "Scouting command has an unrepresentable timer or Scout roster: " + squad.ItemId);
                    SourceActiveScoutingCommand capture = new SourceActiveScoutingCommand {
                        command_id = active.ItemId,
                        found_ships = scouting.NativeFoundShips,
                        has_timeout = hasTimeout,
                        scout_ids = scoutIds,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                    };
                    if (hasTimeout)
                    {
                        capture.timeout = new SourceTimerState {
                            length_seconds = active.TimeoutTimer.Length,
                            elapsed_seconds = active.TimeoutTimer.Elapsed,
                            recurring = active.TimeoutTimer.IsRecurring,
                            canceled = active.TimeoutTimer.IsCanceled,
                            start_immediate = active.TimeoutTimer.StartImmediate,
                        };
                    }
                    if (scouting.NativeHasBeaconTimer)
                    {
                        ScaledTimer timer = scouting.NativeBeaconTimer;
                        if (timer.Action == null || timer.IsCanceled || !timer.IsRecurring ||
                            Mathf.Abs(timer.Length - ConfigData.MinimumDelayPerBeacon) > 0.001f)
                            throw new InvalidOperationException(
                                "Scouting beacon timer is not representable: " + squad.ItemId);
                        capture.beacon_poll = new SourceTimerState {
                            length_seconds = timer.Length,
                            elapsed_seconds = timer.Elapsed,
                            recurring = timer.IsRecurring,
                            canceled = timer.IsCanceled,
                            start_immediate = timer.StartImmediate,
                        };
                    }
                    if (scouting.NativeFoundShips)
                    {
                        ScaledTimer timer = scouting.NativeEndCommandTimer;
                        if (timer.Action == null || timer.IsCanceled || timer.IsRecurring ||
                            Mathf.Abs(timer.Length - 5f) > 0.001f)
                            throw new InvalidOperationException(
                                "Scouting sighting timer is not representable: " + squad.ItemId);
                        capture.after_sighting = new SourceTimerState {
                            length_seconds = timer.Length,
                            elapsed_seconds = timer.Elapsed,
                            recurring = timer.IsRecurring,
                            canceled = timer.IsCanceled,
                            start_immediate = timer.StartImmediate,
                        };
                    }
                    sourceSquad.initial_scouting_command = capture;
                }
                else if (isHeal)
                {
                    Heal heal = (Heal)active;
                    Dictionary<long, long> assignments = heal.CopyNativeHealingAssignments();
                    SourceActiveHealCommand capture = new SourceActiveHealCommand {
                        command_id = active.ItemId,
                        earned_tsv = active.Tsv,
                        beehive_ids = heal.CopyNativeTargetBeehiveIds(),
                        pending_ship_ids = heal.CopyNativePendingShipIds(),
                        waiting_ship_ids = heal.CopyNativeWaitingShipIds(),
                        healing_ship_ids = heal.CopyNativeHealingShipIds(),
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                    };
                    if (active.CommandTimer.Action == null || active.CommandTimer.IsCanceled ||
                        !active.CommandTimer.IsRecurring ||
                        Mathf.Abs(active.CommandTimer.Length - 3f) > 0.001f ||
                        capture.earned_tsv < 0 || capture.beehive_ids.Count == 0 ||
                        heal.NativeHasHealingTimer != heal.IsHealing)
                        throw new InvalidOperationException(
                            "Heal command has an unrepresentable timer or value: " + squad.ItemId);
                    foreach (KeyValuePair<long, long> assignment in assignments.OrderBy(pair => pair.Key))
                        capture.assignments.Add(new SourceHealAssignment {
                            ship_id = assignment.Key,
                            beehive_id = assignment.Value,
                        });
                    if (heal.IsHealing)
                    {
                        ScaledTimer timer = heal.NativeHealingTimer;
                        if (timer.Action == null || timer.IsCanceled || !timer.IsRecurring ||
                            Mathf.Abs(timer.Length - 1f) > 0.001f)
                            throw new InvalidOperationException(
                                "Heal interval timer is not representable: " + squad.ItemId);
                        capture.healing_poll = new SourceTimerState {
                            length_seconds = timer.Length,
                            elapsed_seconds = timer.Elapsed,
                            recurring = timer.IsRecurring,
                            canceled = timer.IsCanceled,
                            start_immediate = timer.StartImmediate,
                        };
                    }
                    sourceSquad.initial_heal_command = capture;
                }
                else if (isFullRetreat)
                {
                    FullRetreat retreat = (FullRetreat)active;
                    WarpGate gate = retreat.TargetWarpGate;
                    if (gate == null || gate.IsDead || gate.Level != level ||
                        gate.Side != squad.Side || gate.Id <= 0 ||
                        gate.ShipAnimationController == null ||
                        gate.ShipAnimationController.Animator == null)
                        throw new InvalidOperationException(
                            "FullRetreat has no representable live Warp Gate: " + squad.ItemId);
                    float animationElapsed = gate.NativeAnimationElapsedSeconds;
                    if (!IsFinite(animationElapsed) || animationElapsed < 0f ||
                        (gate.NativeAnimationReady && animationElapsed < 2.375f) ||
                        (!gate.NativeAnimationReady && animationElapsed >= 2.375f))
                        throw new InvalidOperationException(
                            "Warp Gate animation phase cannot be represented: " + gate.Id);
                    SourceActiveFullRetreatCommand capture = new SourceActiveFullRetreatCommand {
                        command_id = active.ItemId,
                        gate_id = gate.Id,
                        earned_tsv = active.Tsv,
                        gate_ready = gate.NativeAnimationReady,
                        gate_opening_elapsed = gate.NativeAnimationReady
                            ? 2.375f : animationElapsed,
                        gate_ready_loop_elapsed = gate.NativeAnimationReady
                            ? animationElapsed - 2.375f : 0f,
                        wait_precedes_timeout = retreat.NativeWaitTimerPrecedesTimeout,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        timeout = new SourceTimerState {
                            length_seconds = active.TimeoutTimer.Length,
                            elapsed_seconds = active.TimeoutTimer.Elapsed,
                            recurring = active.TimeoutTimer.IsRecurring,
                            canceled = active.TimeoutTimer.IsCanceled,
                            start_immediate = active.TimeoutTimer.StartImmediate,
                        },
                    };
                    foreach (Ship member in members)
                        if (retreat.NativeIsWarpParticipant(member.Id))
                            capture.participant_ids.Add(member.Id);
                    foreach (Ship waiting in retreat.ShipsWaitingToWarp)
                        if (waiting != null && !waiting.IsDead)
                            capture.waiting_ids.Add(waiting.Id);
                    if (retreat.NativeWaitTimerActive)
                    {
                        ScaledTimer timer = retreat.NativeWaitTimer;
                        if (timer.Action == null || timer.IsCanceled || !timer.IsRecurring ||
                            Mathf.Abs(timer.Length - 2f) > 0.001f)
                            throw new InvalidOperationException(
                                "FullRetreat wait timer is not representable: " + squad.ItemId);
                        capture.warp_poll = new SourceTimerState {
                            length_seconds = timer.Length,
                            elapsed_seconds = timer.Elapsed,
                            recurring = timer.IsRecurring,
                            canceled = timer.IsCanceled,
                            start_immediate = timer.StartImmediate,
                        };
                    }
                    if (capture.participant_ids.Count == 0 ||
                        capture.participant_ids.Distinct().Count() != capture.participant_ids.Count ||
                        capture.waiting_ids.Any(id => !capture.participant_ids.Contains(id)) ||
                        capture.waiting_ids.Distinct().Count() != capture.waiting_ids.Count)
                        throw new InvalidOperationException(
                            "FullRetreat participant state is inconsistent: " + squad.ItemId);
                    sourceSquad.initial_full_retreat_command = capture;
                }
                else if (isSwipe)
                {
                    SwipeSquad swipe = (SwipeSquad)active;
                    Vector2 destination = swipe.NativeSwipeDestination;
                    if (active.EnemySquad == null || active.EnemySquad.IsDead ||
                        active.EnemySquad.Level != level || active.EnemySquad.Side == squad.Side ||
                        active.EnemySquad.ItemId <= 0 || !IsFinite(destination.x) || !IsFinite(destination.y))
                        throw new InvalidOperationException(
                            "SwipeSquad has no representable live enemy or destination: " + squad.ItemId);
                    sourceSquad.initial_swipe_command = new SourceActiveSwipeCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        kind = active.CommandType == ConfigData.CommandTypes.RightSwipe ? "right" : "left",
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        target_original_queue = active.OriginalQueue
                            .Select(target => target == null ? 0 : target.Id).ToList(),
                        target_pending_queue = active.TargetingQueue
                            .Select(target => target == null ? 0 : target.Id).ToList(),
                        destination_x = destination.x,
                        destination_y = destination.y,
                        reached_enemy = swipe.NativeHasReachedEnemy,
                    };
                    foreach (Ship member in members)
                    {
                        if (member.TargetEnemyShipToFollow != null)
                            sourceSquad.initial_swipe_command.retained_targets.Add(
                                new SourceRetainedCommandTarget {
                                    ship_id = member.Id,
                                    target_ship_id = member.TargetEnemyShipToFollow.Id,
                                });
                    }
                    if (sourceSquad.initial_swipe_command.target_original_queue.Any(id => id <= 0) ||
                        sourceSquad.initial_swipe_command.target_pending_queue.Any(id => id <= 0))
                        throw new InvalidOperationException(
                            "SwipeSquad has an invalid target queue: " + squad.ItemId);
                }
                else if (isInAndOut)
                {
                    InAndOut inAndOut = (InAndOut)active;
                    Vector2 returnPoint = inAndOut.NativeReturnPoint;
                    if (active.EnemySquad == null || active.EnemySquad.IsDead ||
                        active.EnemySquad.Level != level || active.EnemySquad.Side == squad.Side ||
                        active.EnemySquad.ItemId <= 0 || !IsFinite(returnPoint.x) || !IsFinite(returnPoint.y))
                        throw new InvalidOperationException(
                            "InAndOut has no representable live enemy or return point: " + squad.ItemId);
                    sourceSquad.initial_in_and_out_command = new SourceActiveInAndOutCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        target_original_queue = active.OriginalQueue
                            .Select(target => target == null ? 0 : target.Id).ToList(),
                        target_pending_queue = active.TargetingQueue
                            .Select(target => target == null ? 0 : target.Id).ToList(),
                        return_x = returnPoint.x,
                        return_y = returnPoint.y,
                        reached_enemy = inAndOut.NativeHasReachedEnemy,
                    };
                    foreach (Ship member in members)
                    {
                        if (member.TargetEnemyShipToFollow != null)
                            sourceSquad.initial_in_and_out_command.retained_targets.Add(
                                new SourceRetainedCommandTarget {
                                    ship_id = member.Id,
                                    target_ship_id = member.TargetEnemyShipToFollow.Id,
                                });
                    }
                    if (sourceSquad.initial_in_and_out_command.target_original_queue.Any(id => id <= 0) ||
                        sourceSquad.initial_in_and_out_command.target_pending_queue.Any(id => id <= 0))
                        throw new InvalidOperationException(
                            "InAndOut has an invalid target queue: " + squad.ItemId);
                }
                else if (isRetreat)
                {
                    Retreat retreat = (Retreat)active;
                    if (active.EnemySquad == null || active.EnemySquad.IsDead ||
                        active.EnemySquad.Level != level || active.EnemySquad.Side == squad.Side ||
                        active.EnemySquad.ItemId <= 0)
                        throw new InvalidOperationException(
                            "Retreat has no representable live enemy: " + squad.ItemId);
                    SourceActiveRetreatCommand capture = new SourceActiveRetreatCommand {
                        command_id = active.ItemId,
                        enemy_squad_item_id = active.EnemySquad.ItemId,
                        already_safe = retreat.NativeAlreadySafe,
                    };
                    if (capture.already_safe)
                    {
                        ScaledTimer timer = retreat.NativeDelayFinalizeTimer;
                        if (timer.Action == null || timer.IsCanceled || timer.IsRecurring ||
                            Mathf.Abs(timer.Length - 3f) > 0.001f)
                            throw new InvalidOperationException(
                                "Retreat delayed finalization timer is not representable: " + squad.ItemId);
                        capture.delay_finalize = new SourceTimerState {
                            length_seconds = timer.Length,
                            elapsed_seconds = timer.Elapsed,
                            recurring = timer.IsRecurring,
                            canceled = timer.IsCanceled,
                            start_immediate = timer.StartImmediate,
                        };
                    }
                    else
                    {
                        capture.command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        };
                    }
                    sourceSquad.initial_retreat_command = capture;
                }
                else
                {
                    sourceSquad.initial_move_command = new SourceActiveMoveCommand {
                        command_id = active.ItemId,
                        kind = isPointMove ? "move-to-point" : "move-to-random",
                        scripted = canContinueScriptedQueue || isRandomMove,
                        command_poll = new SourceTimerState {
                            length_seconds = active.CommandTimer.Length,
                            elapsed_seconds = active.CommandTimer.Elapsed,
                            recurring = active.CommandTimer.IsRecurring,
                            canceled = active.CommandTimer.IsCanceled,
                            start_immediate = active.CommandTimer.StartImmediate,
                        },
                        timeout = new SourceTimerState {
                            length_seconds = active.TimeoutTimer.Length,
                            elapsed_seconds = active.TimeoutTimer.Elapsed,
                            recurring = active.TimeoutTimer.IsRecurring,
                            canceled = active.TimeoutTimer.IsCanceled,
                            start_immediate = active.TimeoutTimer.StartImmediate,
                        },
                    };
                }
                if (canContinueScriptedQueue)
                {
                    sourceSquad.initial_scripted_queue_repeat = repeatPlutoHoneybeeQueue;
                    foreach (Command queued in squad.CommandQueue)
                        sourceSquad.initial_scripted_queue.Add(
                            CaptureScriptedCommand(level, squad, queued));
                }
            }
            long motherSquadItemId = 0;
            foreach (Ship ship in members)
            {
                if (ship == null || ship.IsDead || ship.Side != squad.Side ||
                    !liveIds.Contains(ship.Id) || !registered.Add(ship.Id))
                {
                    throw new InvalidOperationException(
                        "Invalid/duplicate live Squad membership in " +
                        squad.ItemId);
                }
                if (ship is Beacon)
                {
                    if (!squad.IsMinionSquad || ship.MotherSquad == null ||
                        ship.MotherSquad.IsDead || ship.MotherSquad.ItemId <= 0 ||
                        (motherSquadItemId != 0 &&
                         motherSquadItemId != ship.MotherSquad.ItemId))
                    {
                        throw new InvalidOperationException(
                            "Cannot export a Beacon without one valid mother Squad: " + ship.Id);
                    }
                    motherSquadItemId = ship.MotherSquad.ItemId;
                }
                sourceSquad.member_ids.Add(ship.Id);
            }
            sourceSquad.mother_squad_item_id = motherSquadItemId;
            foreach (var banned in squad.BannedStrats)
                sourceSquad.banned_strategies.Add(Utilities.ConvertCommandTypeToName[banned]);
            sourceSquad.banned_strategies.Sort(StringComparer.Ordinal);
            snapshot.squads.Add(sourceSquad);
        }
        if (registered.Count != liveIds.Count)
        {
            throw new InvalidOperationException(
                "Not all living ships belong to exactly one source Squad.");
        }

        // GameState.Obstacles does not include all map-authored physical
        // borders and static colliders. PathfinderObstacleScope uses the
        // Level's actual active obstacle hierarchy, while the State list
        // also includes transient physical entities outside that hierarchy.
        // Union by reference, then reject repeated or missing source IDs.
        var exportedObjects =
            new HashSet<Obstacle>(ReferenceIdentityComparer<Obstacle>.Instance);
        var exportedIds = new HashSet<long>(liveIds);
        foreach (Obstacle obstacle in level.State.Obstacles)
        {
            if (!IsLivePhysicalObstacle(obstacle)) continue;
            AddPhysicalObstacle(level, snapshot, obstacle,
                exportedObjects, exportedIds);
        }
        foreach (GameObject mapChild in
                 PathfinderObstacleScope.GetActiveObstacleObjects(level))
        {
            if (mapChild == null) continue;
            Obstacle obstacle = mapChild.GetComponent<Obstacle>();
            if (!IsLivePhysicalObstacle(obstacle)) continue;
            AddPhysicalObstacle(level, snapshot, obstacle,
                exportedObjects, exportedIds);
        }
        foreach (Obstacle obstacle in level.State.Obstacles)
        {
            if (obstacle is AsteroidPiece piece)
                AddAsteroidPiece(level, snapshot, piece, exportedIds);
        }

        // MapObjects do NOT derive from Obstacle and were previously
        // omitted even when their physics and damage were active. The
        // canonical native combat world already owns their collision,
        // health, Fire Tank explosion and discovery gameplay.
        foreach (MapObject obj in
                 level.Map.Transform.GetComponentsInChildren<MapObject>(false))
        {
            if (obj == null || obj.IsDead) continue;
            if (!obj.gameObject.activeInHierarchy) continue;
            if (obj.Level != level)
                throw new InvalidOperationException(
                    "MapObject belongs to a different Level: " + obj.name);
            AddMapObject(level, snapshot, obj, exportedIds);
        }

        foreach (Projectile projectile in level.State.Projectiles)
        {
            if (projectile == null || projectile.IsDead) continue;
            int projectileType = (int)projectile.Type;
            bool isStrikerBomb = projectileType == 12 && projectile is StrikerBomb;
            bool isExplosion = projectileType >= 13 && projectileType <= 15 &&
                projectile is RocketExplosion;
            // Unity stops accepting delayed TSV for an outcome as soon as
            // StoreCommands removes it from this index. Preserve attribution
            // only while the source still owns a mutable StoredCommand; the
            // native scene importer intentionally has no server outcome ledger.
            long projectileOutcomeId = projectile.CommandOutcomeId;
            bool hasPendingOutcome = projectileOutcomeId > 0 &&
                level.State.OutcomeIdToPastCommandIndex.ContainsKey(projectileOutcomeId);
            if (!(projectileType == 1 || projectileType == 2 ||
                  projectileType == 3 || projectileType == 4 ||
                  projectileType == 5 || projectileType == 6 || projectileType == 7 ||
                  projectileType == 8 || projectileType == 12 ||
                  (projectileType >= 13 && projectileType <= 15) ||
                  projectileType == 9 || projectileType == 10 ||
                  projectileType == 11) ||
                (projectileType == 12 && !isStrikerBomb) ||
                (projectileType != 12 && !isExplosion &&
                    (!projectile.HasBody || !projectile.HasCollider ||
                    projectile.Body == null || projectile.Collider == null)) ||
                (projectileType == 12 && (projectile.HasBody || projectile.HasCollider)) ||
                (isExplosion && (projectile.HasBody || !projectile.HasCollider ||
                    projectile.Body != null || projectile.Collider == null)) ||
                (projectileType >= 13 && projectileType <= 15 && !isExplosion) ||
                projectileOutcomeId < 0 || hasPendingOutcome || projectile.Shooter == null ||
                (projectileType == 4 && !(projectile is PowerShot)) ||
                (projectileType == 5 && !(projectile is Rocket)) ||
                (projectileType == 8 && (!(projectile is LaserBeam) ||
                    !(projectile.Weapon is BeamCannon) || projectile.Shooter.IsDead)) ||
                (projectileType == 9 && !(projectile is SplitterShot)) ||
                projectile.Id <= 0 || projectile.Shooter.Id <= 0 ||
                projectile.Shooter.Side <= 0 || projectile.Power < 0 ||
                (projectileType != 12 && !isExplosion && projectile.Range <= 0) ||
                projectile.RlRootProjectileId <= 0)
            {
                throw new InvalidOperationException(
                    "Cannot export an active projectile without its supported lifecycle state: " +
                    projectile.Id);
            }
            // An outcome absent from the source credit index has already
            // been submitted (or otherwise closed) and cannot receive more
            // source TSV. Do not carry a dead identity into the native scene.
            if (projectileOutcomeId > 0) projectileOutcomeId = 0;
            Vector2 position = isStrikerBomb
                ? (Vector2)level.Map.Transform.InverseTransformPoint(projectile.Transform.position)
                : projectile.GetPosition();
            Vector2 velocity = projectile.Body != null
                ? projectile.Body.linearVelocity : Vector2.zero;
            if (!IsFinite(position.x) || !IsFinite(position.y) ||
                !IsFinite(projectile.StartingPosition.x) ||
                !IsFinite(projectile.StartingPosition.y) ||
                !IsFinite(velocity.x) || !IsFinite(velocity.y) ||
                !IsFinite(projectile.Angle) || !IsFinite(projectile.Rotation) ||
                !IsFinite((float)projectile.Speed))
            {
                throw new InvalidOperationException(
                    "Cannot export non-finite active projectile state: " + projectile.Id);
            }
            var captured = new SourceProjectile {
                entity_id = projectile.Id,
                projectile_type = projectileType,
                power = projectile.Power,
                range = projectile.Range,
                position = position,
                starting_position = projectile.StartingPosition,
                velocity = velocity,
                angle_radians = projectile.Angle,
                rotation_degrees = projectile.Rotation,
                shooter_id = projectile.Shooter.Id,
                shooter_side = projectile.Shooter.Side,
                shooter_is_fire_barge = projectile.Shooter.ShipType == ConfigData.ShipTypes.FireBarge,
                target_id = projectile.Target != null && !projectile.Target.IsDead
                    ? projectile.Target.Id : 0,
                root_shot_id = projectile.RlRootProjectileId,
                command_outcome_id = projectileOutcomeId,
                weapon_slot = -1,
            };
            if (projectile.Weapon != null)
            {
                capturedShipsById.TryGetValue(projectile.Shooter.Id, out SourceShip shooter);
                SourceTurret mount = shooter == null ? null : shooter.turrets.Find(turret =>
                    turret.weapon_id == projectile.Weapon.Id);
                if (mount != null) captured.weapon_slot = mount.slot;
            }
            if (projectile is Rocket rocket)
            {
                if (!rocket.TryCopySpeedTimerForNativeSnapshot(
                    out float elapsed, out bool startImmediate))
                {
                    throw new InvalidOperationException(
                        "Cannot export an active Rocket without its timer state: " + projectile.Id);
                }
                captured.has_rocket_timer = true;
                captured.rocket_timer_elapsed_seconds = elapsed;
                captured.rocket_timer_start_immediate = startImmediate;
            }
            foreach (Ship ignored in projectile.ShipsToIgnore)
                if (ignored != null) captured.ignored_ship_ids.Add(ignored.Id);
            if (projectile is PowerShot powerShot)
                powerShot.CopyHitShipIdsTo(captured.hit_ship_ids);
            if (projectile is LaserBeam beam)
            {
                if (captured.weapon_slot < 0 ||
                    !beam.TryCopyNativeSnapshotState(out float lengthScale))
                {
                    throw new InvalidOperationException(
                        "Cannot export an active Laser Beam without its real cannon state: " +
                        projectile.Id);
                }
                captured.has_beam_state = true;
                captured.beam_length_scale = lengthScale;
                beam.CopyHitShipIdsTo(captured.hit_ship_ids);
            }
            if (isStrikerBomb)
            {
                var bomb = (StrikerBomb)projectile;
                if (!bomb.TryCopyNativeSnapshotState(
                    out bool pendingDamage, out float elapsed,
                    out long targetId, out long shooterFleetId,
                    out Vector2 localOffset, out float localRotation))
                {
                    throw new InvalidOperationException(
                        "Cannot export an active Striker Bomb without its live fuse state: " +
                        projectile.Id);
                }
                captured.has_bomb_state = true;
                captured.bomb_pending_damage = pendingDamage;
                captured.bomb_timer_elapsed_seconds = elapsed;
                captured.contacted_ship_id = targetId;
                captured.shooter_fleet_ship_id = shooterFleetId;
                captured.bomb_local_offset = localOffset;
                captured.bomb_local_rotation = localRotation;
                captured.target_id = targetId;
            }
            if (isExplosion)
            {
                var explosion = (RocketExplosion)projectile;
                if (!explosion.TryCopyNativeSnapshotState(
                    out float elapsed, out float radius, out bool harmless,
                    captured.hit_ship_ids, captured.hit_obstacle_ids,
                    out long reservationTargetId))
                {
                    throw new InvalidOperationException(
                        "Cannot export an active explosion without its animation, contacts, and reservation state: " +
                        projectile.Id);
                }
                captured.has_explosion_state = true;
                captured.explosion_elapsed_seconds = elapsed;
                captured.explosion_radius = radius;
                captured.explosion_harmless = harmless;
                captured.target_id = reservationTargetId;
                if (projectileType == 14 && projectile.Shooter is FireBarge fireBarge)
                    captured.self_detonation = fireBarge.RlSelfDetonationRequested;
            }
            if (projectile.RlTrackShot)
            {
                if (!global::RlProjectileNearMissTelemetry.TryCopyRootState(
                    level, projectile.RlRootProjectileId, out long rootShooterId,
                    out int rootShooterSide,
                    out int active,
                    out bool contact, out bool near, out int sideIndex) ||
                    sideIndex != (rootShooterSide == snapshot.bee_side ? 0 : 1) ||
                    (rootShooterSide != snapshot.bee_side &&
                     rootShooterSide != snapshot.human_side))
                {
                    throw new InvalidOperationException(
                        "Cannot export a tracked projectile without its live episode root: " +
                        projectile.Id);
                }
                captured.rl_track_shot = true;
                captured.has_tracked_root = true;
                captured.rl_root_shooter_id = rootShooterId;
                captured.rl_root_shooter_side = rootShooterSide;
                captured.rl_root_active_count = active;
                captured.rl_root_contact = contact;
                captured.rl_root_near = near;
            }
            snapshot.projectiles.Add(captured);
        }

        // Capture the stable physical scene and actual participating
        // Agent instance identities. The model weight slots, runtime
        // squad lifetimes and pending server commands are still supplied
        // independently; this is not a resumable gameplay checkpoint.
        string safe = Sanitize(snapshot.level_name);
        string dir = PhysicalExportDirectory();
        Directory.CreateDirectory(dir);
        string json = JsonUtility.ToJson(snapshot, true);
        if (queenSpawns.Count != 0)
        {
            // The shared native Queen template has optional fields, unlike
            // Unity's field serializer. Preserve that exact schema here.
            var document = JObject.Parse(json);
            foreach (JObject source in (JArray)document["ships"])
            {
                if (queenSpawns.TryGetValue(source.Value<long>("entity_id"), out JObject spawn))
                    ((JObject)source["special"])["queen_spawn"] = spawn;
            }
            json = document.ToString(Newtonsoft.Json.Formatting.Indented);
        }
        string bytes = json + "\n";
        byte[] encoded = new UTF8Encoding(false).GetBytes(bytes);
        byte[] digest = null;
        string filename = "unity-physical-" + safe;
        if (contentAddressed)
        {
            // Level names are reused across sessions and mission variants.
            // Content-address the *actual physical snapshot*, including
            // weapons, spawn geometry and source squad ownership, so a
            // later campaign capture can never replace another variant.
            using (var sha = SHA256.Create())
                digest = sha.ComputeHash(encoded);
            filename += "-" + BitConverter.ToString(digest, 0, 12)
                .Replace("-", "").ToLowerInvariant();
        }
        string path = Path.Combine(dir, filename + ".json");
        if (contentAddressed && File.Exists(path))
        {
            if (!string.Equals(File.ReadAllText(path, Encoding.UTF8),
                    bytes, StringComparison.Ordinal))
                throw new IOException("Existing native physical source has a hash collision: " + path);
        }
        else
        {
            NativeEditorExportPaths.WriteSnapshotAtomically(
                path, encoded, File.Exists(path));
        }
        Debug.Log("Exported native physical Level source: " + path);
        return new PhysicalCaptureReference {
            source_level_options_id = snapshot.source_level_options_id,
            source_level_map_index = snapshot.source_level_map_index,
            source_level_options_name = snapshot.source_level_options_name,
            level_name = snapshot.level_name,
            file = Path.GetFileName(path),
            sha256 = contentAddressed
                ? BitConverter.ToString(digest).Replace("-", "").ToLowerInvariant()
                : "",
        };
    }

    private static SourceScriptedCommand CaptureScriptedCommand(
        Level level, Squad squad, Command command)
    {
        if (command == null || command.IsDead || command.IsFinalized ||
            command.IsHiveMindCommand || command.ItemId <= 0 ||
            command.OutcomeId != 0 || command.HasStoredOutcomeRecord ||
            command.HasShootingStrategy || !ReferenceEquals(command.GetSquad(), squad) ||
            command.Level != level)
            throw new InvalidOperationException(
                "Unsupported prepared command in a running scripted queue.");

        if (command is MoveToPoint point &&
            command.CommandType == ConfigData.CommandTypes.MoveToPoint)
        {
            if (command.HasEnemy)
                throw new InvalidOperationException(
                    "Prepared MoveToPoint unexpectedly has an enemy target.");
            Vector2 destination = level.Map.Transform.InverseTransformPoint(point.Destination);
            if (!IsFinite(destination.x) || !IsFinite(destination.y))
                throw new InvalidOperationException(
                    "Scripted MoveToPoint has a non-finite destination.");
            return new SourceScriptedCommand {
                kind = "move-to-point", destination = destination,
            };
        }

        if (command is MoveToRandom random &&
            command.CommandType == ConfigData.CommandTypes.MoveToRandom)
        {
            if (command.HasEnemy)
                throw new InvalidOperationException(
                    "Prepared MoveToRandom unexpectedly has an enemy target.");
            int range = random.ExportRange();
            if (range <= 0)
                throw new InvalidOperationException(
                    "Prepared MoveToRandom has an invalid range.");
            return new SourceScriptedCommand { kind = "move-to-random", range = range };
        }

        if (command is Aggressive &&
            command.CommandType == ConfigData.CommandTypes.Aggressive &&
            command.HasEnemy && command.EnemySquad != null &&
            !command.EnemySquad.IsDead && command.EnemySquad.Level == level &&
            command.EnemySquad.Side != squad.Side && command.EnemySquad.ItemId > 0)
            return new SourceScriptedCommand {
                kind = "aggressive",
                target_squad_item_id = command.EnemySquad.ItemId,
            };

        if (command is Hold &&
            command.CommandType == ConfigData.CommandTypes.Hold &&
            !command.HasEnemy)
            return new SourceScriptedCommand { kind = "hold" };

        if (command is ClosestFriendly &&
            command.CommandType == ConfigData.CommandTypes.ClosestFriendly &&
            !command.HasEnemy)
            return new SourceScriptedCommand { kind = "closest-friendly" };

        if (command is Scouting &&
            command.CommandType == ConfigData.CommandTypes.Scouting &&
            !command.HasEnemy)
            return new SourceScriptedCommand { kind = "scouting" };

        if (command is FullRetreat retreat &&
            command.CommandType == ConfigData.CommandTypes.FullRetreat &&
            !command.HasEnemy && retreat.TargetWarpGate != null &&
            !retreat.TargetWarpGate.IsDead && retreat.TargetWarpGate.Level == level &&
            retreat.TargetWarpGate.Side == squad.Side && retreat.TargetWarpGate.Id > 0)
            return new SourceScriptedCommand {
                kind = "full-retreat",
                target_entity_id = retreat.TargetWarpGate.Id,
            };

        if (command is Heal heal &&
            command.CommandType == ConfigData.CommandTypes.Heal &&
            !command.HasEnemy && heal.TargetBeehives != null &&
            heal.TargetBeehives.Count > 0 && heal.TargetBeehives.All(beehive =>
                beehive != null && !beehive.IsDead && beehive.Level == level &&
                beehive.Side == squad.Side && beehive.Id > 0))
            return new SourceScriptedCommand {
                kind = "heal",
                target_entity_ids = heal.TargetBeehives.Select(beehive => beehive.Id).ToList(),
            };

        if (command is Mining mining &&
            command.CommandType == ConfigData.CommandTypes.Mining &&
            !command.HasEnemy && mining.TargetAstroid != null &&
            !mining.TargetAstroid.IsDead && mining.TargetAstroid.Level == level &&
            mining.TargetAstroid.Id > 0)
            return new SourceScriptedCommand {
                kind = "mining",
                target_entity_id = mining.TargetAstroid.Id,
            };

        if (command is Retreat &&
            command.CommandType == ConfigData.CommandTypes.Retreat &&
            command.HasEnemy && command.EnemySquad != null &&
            !command.EnemySquad.IsDead && command.EnemySquad.Level == level &&
            command.EnemySquad.Side != squad.Side && command.EnemySquad.ItemId > 0)
            return new SourceScriptedCommand {
                kind = "retreat",
                target_squad_item_id = command.EnemySquad.ItemId,
            };

        if (command.HasEnemy && command.EnemySquad != null &&
            !command.EnemySquad.IsDead && command.EnemySquad.Level == level &&
            command.EnemySquad.Side != squad.Side && command.EnemySquad.ItemId > 0)
        {
            string kind = null;
            if (command is BombingRun && command.CommandType == ConfigData.CommandTypes.BombingRun)
                kind = "bombing-run";
            else if (command is Charge && command.CommandType == ConfigData.CommandTypes.Charge)
                kind = "charge";
            else if (command is CircleSquad && command.CommandType == ConfigData.CommandTypes.CircleSquad)
                kind = "circle-squad";
            else if (command is SwipeSquad && command.CommandType == ConfigData.CommandTypes.RightSwipe)
                kind = "right-swipe";
            else if (command is SwipeSquad && command.CommandType == ConfigData.CommandTypes.LeftSwipe)
                kind = "left-swipe";
            else if (command is InAndOut && command.CommandType == ConfigData.CommandTypes.InAndOut)
                kind = "in-and-out";
            if (kind != null)
                return new SourceScriptedCommand {
                    kind = kind,
                    target_squad_item_id = command.EnemySquad.ItemId,
                };
        }

        throw new InvalidOperationException(
            "Unsupported prepared command in a running scripted queue.");
    }

    private static string PhysicalExportDirectory()
    {
        return NativeEditorExportPaths.DirectoryPath;
    }

    private static void WriteCaptureIndex(List<PhysicalCaptureReference> captures)
    {
        string directory = PhysicalExportDirectory();
        Directory.CreateDirectory(directory);
        string path = Path.Combine(directory, "native-physical-capture-index.json");
        var merged = new List<PhysicalCaptureReference>();
        var positions = new Dictionary<string, int>();
        var legacyPositions = new Dictionary<string, int>();
        if (File.Exists(path))
        {
            PhysicalCaptureIndex previous = JsonUtility.FromJson<PhysicalCaptureIndex>(
                File.ReadAllText(path, Encoding.UTF8));
            if (previous == null || previous.schema_version != 1 ||
                previous.kind != "bees_native_physical_capture_index" ||
                previous.captures == null)
            {
                throw new InvalidDataException(
                    "Existing native physical capture index is invalid: " + path);
            }
            foreach (PhysicalCaptureReference capture in previous.captures)
                MergeCapture(merged, positions, legacyPositions, capture);
        }
        foreach (PhysicalCaptureReference capture in captures)
            MergeCapture(merged, positions, legacyPositions, capture);
        // Older index versions listed scene-only captures. They cannot be
        // consumed as a physics-complete native Level, so keep only bundles
        // created by the current all-active export path.
        merged.RemoveAll(capture => string.IsNullOrEmpty(capture.bundle_sha256));
        merged.Sort((left, right) => {
            int order = left.source_level_options_id.CompareTo(right.source_level_options_id);
            if (order != 0) return order;
            order = StringComparer.Ordinal.Compare(left.sha256, right.sha256);
            return order != 0 ? order : StringComparer.Ordinal.Compare(left.file, right.file);
        });

        string json = JsonUtility.ToJson(new PhysicalCaptureIndex { captures = merged }, true) + "\n";
        byte[] encoded = new UTF8Encoding(false).GetBytes(json);
        NativeEditorExportPaths.WriteSnapshotAtomically(
            path, encoded, File.Exists(path));
    }

    private static void MergeCapture(
        List<PhysicalCaptureReference> captures,
        Dictionary<string, int> positions,
        Dictionary<string, int> legacyPositions,
        PhysicalCaptureReference capture)
    {
        if (capture == null || !IsArtifactFile(capture.file) ||
            !IsSha256(capture.sha256))
        {
            throw new InvalidDataException(
                "Native physical capture index contains an invalid file or digest.");
        }
        bool hasMatrix = !string.IsNullOrEmpty(capture.physics_matrix_file) ||
            !string.IsNullOrEmpty(capture.physics_matrix_sha256);
        bool hasPalette = !string.IsNullOrEmpty(capture.stage_palette_file) ||
            !string.IsNullOrEmpty(capture.stage_palette_sha256);
        bool hasBundle = !string.IsNullOrEmpty(capture.bundle_sha256);
        bool completeArtifactRefs =
            IsArtifactFile(capture.physics_matrix_file) &&
            IsSha256(capture.physics_matrix_sha256) &&
            IsArtifactFile(capture.stage_palette_file) &&
            IsSha256(capture.stage_palette_sha256);
        if (((hasMatrix || hasPalette) && !completeArtifactRefs) ||
            (hasBundle && (!completeArtifactRefs || !IsSha256(capture.bundle_sha256) ||
                capture.bundle_sha256 != NativeEditorExportPaths.CaptureBundleSha256(
                    capture.sha256, capture.physics_matrix_sha256,
                    capture.stage_palette_sha256))))
        {
            throw new InvalidDataException(
                "Native physical capture index contains an incomplete or inconsistent artifact bundle.");
        }
        // Keep distinct content-addressed variants of the same mission so a
        // campaign manifest can select the intended physical snapshot by
        // hash. Re-exporting identical content refreshes its one index row.
        // Uncatalogued scenes (ID -1) remain separate entries.
        string key = capture.source_level_options_id + ":" +
            (capture.bundle_sha256 ?? capture.sha256);
        string legacyKey = capture.source_level_options_id + ":" + capture.sha256;
        if (capture.source_level_options_id >= 0 && hasBundle)
        {
            if (legacyPositions.TryGetValue(legacyKey, out int legacy))
            {
                captures[legacy] = capture;
                legacyPositions.Remove(legacyKey);
                positions.Remove(legacyKey);
                positions[key] = legacy;
                return;
            }
        }
        if (capture.source_level_options_id >= 0 &&
            positions.TryGetValue(key, out int position))
        {
            captures[position] = capture;
            return;
        }
        if (capture.source_level_options_id >= 0)
        {
            positions.Add(key, captures.Count);
            if (!hasBundle)
                legacyPositions[legacyKey] = captures.Count;
        }
        captures.Add(capture);
    }

    private static bool IsSha256(string digest)
    {
        if (digest == null || digest.Length != 64)
            return false;
        foreach (char value in digest)
        {
            if (!((value >= '0' && value <= '9') ||
                  (value >= 'a' && value <= 'f')))
                return false;
        }
        return true;
    }

    private static bool IsArtifactFile(string file)
    {
        return !string.IsNullOrEmpty(file) &&
            Path.GetFileName(file) == file &&
            file.IndexOfAny(INVALID_ARTIFACT_PATH_CHARS) < 0 &&
            file.EndsWith(".json", StringComparison.Ordinal);
    }

    private static SourceCollisionAsteroidTimer CaptureCollisionAsteroidTimer(Level level)
    {
        if (!level.ActivateCollisionAsteroids)
            return null;
        if (RlOneVsOneTrainingBootstrap.IsActiveFor(level.Stage))
        {
            float seconds = RlOneVsOneTrainingBootstrap.CurrentCollisionAsteroidSpawnSeconds;
            return seconds > 0f && IsFinite(seconds)
                ? new SourceCollisionAsteroidTimer {
                    minimum_seconds = seconds, maximum_seconds = seconds
                } : null;
        }

        // Mirror the ORIGINAL Level.Environment initial timer setup:
        // LevelOptions 2 and 3 change spawn cadence, not asteroid physics.
        // Unity's RandomInt receives an exclusive upper range and the
        // timer reuses its first sampled interval for every later spawn.
        if (level.CurrentLevelOptions == null)
            throw new InvalidOperationException(
                "Cannot export original asteroid cadence without LevelOptions.");
        int minimum = Math.Max(1, level.Stage.AsteroidMinimumSpawnRate);
        int maximum = Math.Max(minimum, level.Stage.AsteroidMaxSpawnRate);
        if (level.CurrentLevelOptions.AsteroidOption == 2)
        {
            minimum = Math.Max(1, minimum / 2);
            maximum = Math.Max(minimum, maximum / 2);
        }
        else if (level.CurrentLevelOptions.AsteroidOption == 3)
        {
            minimum = 1;
            maximum = Math.Max(minimum, maximum / 2);
        }
        int span = Math.Max(1, maximum - minimum);
        return new SourceCollisionAsteroidTimer {
            minimum_seconds = minimum, maximum_seconds = (float)minimum + span,
        };
    }

    private static bool IsLivePhysicalObstacle(Obstacle obstacle)
    {
        return obstacle != null && !obstacle.IsDead &&
            obstacle.gameObject.activeInHierarchy &&
            obstacle.Collider != null && obstacle.Collider.isActiveAndEnabled;
    }

    private static List<SourceHiveMindDiscovery> CaptureHiveMindDiscovery(GameState state)
    {
        var sides = new List<SourceHiveMindDiscovery>(2);
        for (int sideIndex = 0; sideIndex < 2; sideIndex++)
        {
            var discovery = new SourceHiveMindDiscovery { side = sideIndex + 1 };
            foreach (Ship ship in state.VisionCache[sideIndex])
                if (ship != null && !ship.IsDead && ship.Id > 0)
                    discovery.ship_ids.Add(ship.Id);
            foreach (Obstacle obstacle in state.HiveMindObstacleCache[sideIndex])
                if (obstacle != null && !obstacle.IsDead && obstacle.Id > 0)
                    discovery.obstacle_ids.Add(obstacle.Id);
            foreach (MiningAsteroid asteroid in state.HiveMindMiningAsteroidCache[sideIndex])
                if (asteroid != null && !asteroid.IsDead && asteroid.Id > 0)
                    discovery.mining_asteroid_ids.Add(asteroid.Id);
            foreach (MapObject mapObject in state.HiveMindMapObjectCache[sideIndex])
                if (mapObject != null && !mapObject.IsDead && mapObject.Id > 0)
                    discovery.map_object_ids.Add(mapObject.Id);
            sides.Add(discovery);
        }
        return sides;
    }

    private static void AddPhysicalObstacle(
        Level level,
        PhysicalScene snapshot,
        Obstacle obstacle,
        HashSet<Obstacle> exportedObjects,
        HashSet<long> exportedIds)
    {
        // AsteroidPiece is a timed visual entity with no Collider. Preserve it
        // through its dedicated snapshot list instead of treating it as terrain.
        if (obstacle is AsteroidPiece) return;
        if (!exportedObjects.Add(obstacle)) return;
        if (obstacle.Id <= 0)
        {
            // Some map borders are active before Pathfinder has called
            // Obstacle.Setup. Allocating a fake Unity ID here would change
            // transport/event identity. Export is deliberately refused.
            throw new InvalidOperationException(
                "Active map obstacle has no assigned source ID: " +
                obstacle.gameObject.name +
                ". Export after the Level has initialized its obstacles.");
        }
        if (!exportedIds.Add(obstacle.Id))
        {
            throw new InvalidOperationException(
                "Duplicate source physical entity ID " + obstacle.Id);
        }

        var prefab = PrefabUtility.GetCorrespondingObjectFromSource(
            obstacle.gameObject);
        if (prefab == null)
        {
            throw new InvalidOperationException(
                "Native obstacle needs a verified source prefab: " +
                obstacle.gameObject.name);
        }
        Transform map = level.Map.Transform;
        var entity = new SourceObstacle {
            entity_id = obstacle.Id,
            prefab_name = prefab.name,
            visual_prefab_guid = AssetDatabase.AssetPathToGUID(
                AssetDatabase.GetAssetPath(prefab)),
            // A map-authored obstacle may have a nested parent. The
            // physical world and native simulation both use Level-local
            // coordinates, not the immediate parent-local transform.
            position = map.InverseTransformPoint(obstacle.transform.position),
            rotation_degrees = Mathf.DeltaAngle(
                map.eulerAngles.z, obstacle.transform.eulerAngles.z),
            health = obstacle.Health,
            effective_max_health = obstacle.OriginalHealth,
            layer = obstacle.Collider.gameObject.layer,
            kills_ships_on_contact = obstacle is StaticObstacle staticObstacle &&
                !(obstacle is MapBorder) && staticObstacle.KillsShipsOnContact,
            is_map_border = obstacle.ObstacleType == ConfigData.ObstacleTypes.MapBorder
        };
        if (obstacle.ObstacleType == ConfigData.ObstacleTypes.StaticObstacle ||
            obstacle.ObstacleType == ConfigData.ObstacleTypes.MapBorder)
            entity.visual_color = CaptureRootSpriteVisual(map, obstacle.transform,
                entity.position, entity.rotation_degrees, entity.visual_vertices);
        if (obstacle is MiningAsteroid)
        {
            // Source mining asteroids are authored PolygonCollider2D
            // resources, not asteroid-size approximations. Preserve the live
            // remaining resource health for mid-command scene handoff.
            if (!(obstacle.Collider is PolygonCollider2D polygon) ||
                polygon.pathCount < 1 ||
                obstacle.OriginalHealth <= 0 ||
                obstacle.Health <= 0 || obstacle.Health > obstacle.OriginalHealth)
            {
                throw new InvalidOperationException(
                    "Only live authored polygon mining asteroids with valid remaining health " +
                    "can be imported: " + obstacle.name);
            }
            entity.kind = "mining";
            for (int path = 0; path < polygon.pathCount; path++)
            {
                Vector2[] points = polygon.GetPath(path);
                for (int i = 0; i < points.Length; i++)
                    points[i] += polygon.offset;
                var exported = new SourceColliderPath();
                ExportColliderVertices(map, polygon, entity.position,
                    entity.rotation_degrees, points, exported.vertices);
                if (path == 0)
                    entity.collider_vertices.AddRange(exported.vertices);
                if (polygon.pathCount > 1)
                    entity.collider_paths.Add(exported);
            }
        }
        else if (obstacle is CollisionAsteroid full)
        {
            float delayKillTimerElapsed = 0f;
            if ((full.IsDelayKilled && !full.TryCopyNativeDelayKillState(out delayKillTimerElapsed)) ||
                (full.IsDelayKilled ? full.Health != 0 : full.Health <= 0) ||
                full.Health > full.EffectiveMaxHealth ||
                !prefab.name.StartsWith("Asteroid ", StringComparison.Ordinal) ||
                !int.TryParse(
                    prefab.name.Substring("Asteroid ".Length),
                    out int prefabNumber) ||
                prefabNumber < 1 || prefabNumber > 28 ||
                full.Body == null)
            {
                throw new InvalidOperationException(
                    "Only complete ordinary source asteroids can be imported: " +
                    obstacle.name);
            }
            entity.kind = "full-asteroid";
            entity.prefab_number = prefabNumber;
            entity.speed = full.Speed;
            entity.health = full.Health;
            entity.effective_max_health = full.EffectiveMaxHealth;
            entity.velocity = map.InverseTransformVector(
                full.Body.linearVelocity);
            entity.angular_velocity_degrees = full.Body.angularVelocity;
            entity.is_shard = full.IsShard;
            entity.has_entered_map = full.HasEnteredMap;
            entity.has_touched_map_border = full.HasTouchedMapBorder;
            entity.is_delay_killed = full.IsDelayKilled;
            entity.delay_kill_timer_elapsed = delayKillTimerElapsed;
            entity.has_pending_collision_plume = full.TryCopyNativeCollisionPlumeState(
                out entity.collision_plume_timer_length,
                out entity.collision_plume_timer_elapsed,
                out entity.collision_plume_partner_id,
                out entity.collision_plume_retired_partner_position);
            if (full.IsShard)
            {
                long familyId = full.Id;
                bool hasLiveSibling = false;
                foreach (CollisionAsteroid sibling in full.ShardFamily)
                {
                    if (sibling != null && sibling != full && !sibling.IsDead &&
                        sibling.IsShard && sibling.gameObject.activeInHierarchy &&
                        sibling.Level == level && sibling.Id > 0)
                    {
                        hasLiveSibling = true;
                        familyId = Math.Min(familyId, sibling.Id);
                    }
                }
                if (hasLiveSibling)
                    entity.shard_family_id = familyId;
            }
        }
        else if (obstacle.ObstacleType == ConfigData.ObstacleTypes.StaticObstacle ||
            obstacle.ObstacleType == ConfigData.ObstacleTypes.MapBorder)
        {
            if (obstacle.Collider is PolygonCollider2D polygon)
            {
                if (polygon.pathCount < 1)
                    throw new InvalidOperationException(
                        "An actual primary PolygonCollider2D path is required: " +
                        obstacle.name);
                entity.kind = "polygon";
                for (int path = 0; path < polygon.pathCount; path++)
                {
                    Vector2[] points = polygon.GetPath(path);
                    for (int i = 0; i < points.Length; i++)
                        points[i] += polygon.offset;
                    var exported = new SourceColliderPath();
                    ExportColliderVertices(map, polygon, entity.position,
                        entity.rotation_degrees, points, exported.vertices);
                    if (path == 0)
                        entity.collider_vertices.AddRange(exported.vertices);
                    if (polygon.pathCount > 1)
                        entity.collider_paths.Add(exported);
                }
            }
            else if (obstacle.Collider is BoxCollider2D ||
                obstacle.Collider is CapsuleCollider2D)
            {
                SourceCollider shape = ExportColliderShape(
                    map, obstacle.Collider, entity.position, entity.rotation_degrees);
                entity.kind = shape.kind;
                entity.collider_vertices = shape.vertices;
                entity.collider_paths = shape.paths;
                entity.collider_kind = shape.kind;
                entity.circle_offset = shape.offset;
                entity.circle_radius = shape.radius;
            }
            else if (obstacle.Collider is CircleCollider2D circle)
            {
                SourceCollider shape = ExportColliderShape(
                    map, circle, entity.position, entity.rotation_degrees);
                entity.kind = shape.kind;
                entity.collider_vertices = shape.vertices;
                entity.collider_paths = shape.paths;
                entity.collider_kind = shape.kind;
                entity.circle_offset = shape.offset;
                entity.circle_radius = shape.radius;
            }
            else
            {
                throw new InvalidOperationException(
                    "Only primary BoxCollider2D, CapsuleCollider2D, PolygonCollider2D or CircleCollider2D shapes can be imported: " +
                    obstacle.name);
            }
        }
        else
        {
            // MiningAsteroids and other classes require authentic
            // source-specific bodies/reward state, not invented boxes.
            throw new InvalidOperationException(
                "Native physical snapshot cannot represent obstacle " +
                obstacle.name + " (" + prefab.name + ")");
        }
        snapshot.obstacles.Add(entity);
    }

    private static void AddAsteroidPiece(
        Level level, PhysicalScene snapshot, AsteroidPiece piece,
        HashSet<long> exportedIds)
    {
        if (piece == null || piece.IsDead || !piece.gameObject.activeInHierarchy) return;
        if (piece.Level != level || piece.Id <= 0 || !exportedIds.Add(piece.Id))
            throw new InvalidOperationException("Invalid live asteroid piece identity: " + piece.name);
        var prefab = PrefabUtility.GetCorrespondingObjectFromSource(piece.gameObject);
        if (prefab == null || !prefab.name.StartsWith("Piece ", StringComparison.Ordinal) ||
            !int.TryParse(prefab.name.Substring("Piece ".Length), out int prefabNumber) ||
            prefabNumber < 1 || prefabNumber > 18 ||
            !piece.TryCopyNativeSnapshotState(out float timerElapsed, out bool timerStartImmediate))
            throw new InvalidOperationException("Cannot preserve live asteroid piece state: " + piece.name);

        Transform map = level.Map.Transform;
        snapshot.asteroid_pieces.Add(new SourceObstacle {
            kind = "asteroid-piece",
            entity_id = piece.Id,
            prefab_name = prefab.name,
            prefab_number = prefabNumber,
            speed = piece.Speed,
            half_seconds = piece.HalfSeconds,
            timer_elapsed = timerElapsed,
            timer_start_immediate = timerStartImmediate,
            position = map.InverseTransformPoint(piece.transform.position),
            rotation_degrees = Mathf.DeltaAngle(map.eulerAngles.z, piece.transform.eulerAngles.z),
            velocity = map.InverseTransformVector(piece.Body.linearVelocity),
            angular_velocity_degrees = piece.Body.angularVelocity
        });
    }

    /// Re-express the live primary Collider2D geometry in the native
    /// Obstacle body local frame, including nested rotation/scale. The
    /// Level owns these coordinates; presentation never affects them.
    private static void ExportColliderVertices(
        Transform map, Collider2D collider,
        Vector2 rootPosition, float rootRotation,
        Vector2[] points, List<Vector2> destination)
    {
        Quaternion unrotate = Quaternion.Euler(0f, 0f, -rootRotation);
        foreach (Vector2 point in points)
        {
            Vector2 world = collider.transform.TransformPoint(point);
            Vector2 local = map.InverseTransformPoint(world);
            destination.Add(unrotate * (local - rootPosition));
        }
    }

    private static void AddMapObject(
        Level level, PhysicalScene snapshot, MapObject obj,
        HashSet<long> exportedIds)
    {
        if (obj.Id <= 0 || !exportedIds.Add(obj.Id) ||
            obj.Health <= 0 || obj.MaxHealth <= 0 ||
            obj.Health > obj.MaxHealth ||
            obj.Collider == null || !obj.Collider.isActiveAndEnabled)
        {
            throw new InvalidOperationException(
                "Cannot export an invalid/inactive physical MapObject: " + obj.name);
        }
        Transform map = level.Map.Transform;
        Collider2D collider = obj.Collider;
        SourceMapObject entry = new SourceMapObject {
            entity_id = obj.Id,
            kind = obj is CanisterBomb ? "fire-tank" : "generic",
            layer = collider.gameObject.layer,
            health = obj.Health,
            max_health = obj.MaxHealth,
            position = map.InverseTransformPoint(obj.transform.position),
            rotation_degrees = Mathf.DeltaAngle(
                map.eulerAngles.z, obj.transform.eulerAngles.z),
            linear_velocity = obj.Body != null
                ? (Vector2)map.InverseTransformVector(obj.Body.linearVelocity)
                : Vector2.zero,
            angular_velocity_degrees = obj.Body != null
                ? obj.Body.angularVelocity : 0f,
        };
        entry.visual_color = CaptureRootSpriteVisual(map, obj.transform,
            entry.position, entry.rotation_degrees, entry.visual_vertices);
        if (obj is CanisterBomb tank)
        {
            if (!tank.TryCopyNativeSpriteVariant(out entry.fire_tank_sprite_variant))
                throw new InvalidOperationException(
                    "Cannot export a Fire Tank without its initialized source sprite variant: " + obj.name);
            if (!tank.TryCopyNativeSmokeState(
                out entry.fire_tank_smoke_positions,
                out entry.fire_tank_smoke_frames_per_second,
                out entry.fire_tank_has_smoke))
                throw new InvalidOperationException(
                    "Cannot export invalid Fire Tank smoke state: " + obj.name);
            entry.fire_tank_smoke_captured = true;
            entry.fire_tank_debris_captured = true;
            entry.fire_tank_debris_count = tank.ObstacleDebrisCount;
            entry.fire_tank_debris_min_speed = tank.ObstacleDebrisMinSpeed;
            entry.fire_tank_debris_max_speed = tank.ObstacleDebrisMaxSpeed;
            entry.fire_tank_debris_max_spin = tank.ObstacleDebrisMaxSpin;
            entry.fire_tank_debris_lifetime = tank.ObstacleDebrisLifetime;
            entry.fire_tank_debris_damping = tank.ObstacleDebrisDamping;
            entry.fire_tank_debris_min_scale = tank.ObstacleDebrisMinScale;
            entry.fire_tank_debris_max_scale = tank.ObstacleDebrisMaxScale;
            entry.explosion_power = tank.Power;
            if (tank.TargetObstacle != null)
            {
                if (tank.TargetObstacle.IsDead || tank.TargetObstacle.Id <= 0)
                    throw new InvalidOperationException(
                        "Fire Tank has no live linked obstacle: " + obj.name);
                entry.linked_obstacle_id = tank.TargetObstacle.Id;
            }
        }
        SourceCollider shape = ExportColliderShape(map, collider, entry.position, entry.rotation_degrees);
        entry.collider_kind = shape.kind;
        entry.collider_vertices = shape.vertices;
        entry.collider_paths = shape.paths;
        entry.circle_offset = shape.offset;
        entry.circle_radius = shape.radius;
        snapshot.map_objects.Add(entry);
    }

    private static Vector4 CaptureRootSpriteVisual(
        Transform map, Transform root, Vector2 rootPosition, float rootRotation,
        List<Vector2> vertices)
    {
        SpriteRenderer renderer = root.GetComponent<SpriteRenderer>();
        if (renderer == null || !renderer.enabled ||
            !renderer.gameObject.activeInHierarchy || renderer.sprite == null)
            return Vector4.zero;

        Bounds bounds = renderer.sprite.bounds;
        Vector2[] corners = {
            new Vector2(bounds.min.x, bounds.min.y),
            new Vector2(bounds.max.x, bounds.min.y),
            new Vector2(bounds.max.x, bounds.max.y),
            new Vector2(bounds.min.x, bounds.max.y),
        };
        Quaternion unrotate = Quaternion.Euler(0f, 0f, -rootRotation);
        foreach (Vector2 corner in corners)
        {
            Vector2 world = renderer.transform.TransformPoint(corner);
            Vector2 mapLocal = map.InverseTransformPoint(world);
            vertices.Add(unrotate * (mapLocal - rootPosition));
        }
        Color tint = renderer.color;
        return new Vector4(tint.r, tint.g, tint.b, tint.a);
    }

    private static SourceCollider ExportShipSupportZone(Level level, Ship ship, Collider2D collider)
    {
        if (collider == null || !collider.isActiveAndEnabled) return new SourceCollider();
        return ExportColliderShape(level.Map.Transform, collider, ship.GetPosition(), ship.Rotation);
    }

    private static SourceSpecialWeapon ExportSpecialWeapon(Ship ship)
    {
        Weapon weapon = ship is Barge barge ? barge.Charge :
            ship is Striker striker ? striker.Bomb : ship is FireBarge fire ? fire.Bomb :
            ship is YellowJacket jacket ? jacket.Bomb : null;
        if (weapon == null)
        {
            if (ship is Barge || ship is Striker || ship is FireBarge || ship is YellowJacket)
                throw new InvalidOperationException("Missing actual special weapon: " + ship.Id);
            return null;
        }
        int slot = ship.Weapons.IndexOf(weapon);
        if (!(weapon is Bomb) || weapon.Id <= 0 || weapon.Power < 0 || slot < 0 || slot >= 5)
            throw new InvalidOperationException("Invalid actual special weapon: " + ship.Id);
        if (ship is Barge && weapon.PieceTransform == null)
            throw new InvalidOperationException("Barge Charge has no source linecast piece: " + ship.Id);
        SourceTrigger Capture(CircleCollider2D collider)
        {
            if (collider == null) throw new InvalidOperationException("Missing special trigger: " + ship.Id);
            return new SourceTrigger {
                collider = ExportColliderShape(ship.Level.Map.Transform, collider, ship.GetPosition(), ship.Rotation),
                layer = collider.gameObject.layer,
                enabled = collider.enabled && collider.gameObject.activeInHierarchy,
            };
        }
        return new SourceSpecialWeapon {
            weapon_id = weapon.Id, power = weapon.Power,
            initial_target_ship_id = weapon is Bomb bomb && bomb.TargetShip != null &&
                !bomb.TargetShip.IsDead ? bomb.TargetShip.Id : 0,
            slot = slot,
            // Weapon.GetPosition is authoritative; Bomb inherits the ship
            // origin even when its visual piece has an offset.
            mount_offset = Quaternion.Euler(0f, 0f, -ship.Rotation) * (weapon.GetPosition() - ship.GetPosition()),
            // Weapon.HasClearLineOfFire uses PieceTransform.position,
            // which can differ from Weapon.GetPosition (Barge base
            // Weapon uses the hull origin). Export that true local
            // collider ray origin without altering Bomb gameplay mounts.
            linecast_offset = ship is Barge
                ? (Vector2)ship.Transform.InverseTransformPoint(
                    weapon.PieceTransform.position)
                : Vector2.zero,
            charge_range = ship is Barge ? Capture(weapon.RangeCollider?.Collider) : null,
            proximity = ship is Barge ? null : Capture(ship.ProximityCollider?.Collider),
            // Read all observation-only fields from the EXACT Unity
            // Weapon in ship.Weapons[slot]. They are never used to modify
            // the collider/power/cooldown snapshot or Bomb physics.
            observation = new SourceSpecialWeaponObservation {
                range = weapon.Range,
                rate_of_fire = weapon.RateOfFire,
                rotation_rate = weapon.RotationRate,
                projectile_value = weapon.ProjectileValue,
                has_target_ship = weapon.HasTargetShip,
            },
        };
    }

    private static SourceShipSpecial ExportShipSpecial(Ship ship)
    {
        var result = new SourceShipSpecial();
        Weapon weapon = null;
        if (ship is Striker striker)
        {
            if (!striker.TryCopyNativeBombRuntime(
                    out bool bombReady, out float reloadElapsed) ||
                (striker.IsBombReady && reloadElapsed >= 1f))
                throw new InvalidOperationException("Cannot export an invalid Striker reload timer: " + ship.Id);
            result.kind = "striker";
            result.striker_bomb_ready = bombReady;
            result.striker_reload_elapsed_seconds = reloadElapsed;
            // CarrierShip clears a dead Carrier relationship. A living
            // standalone Striker keeps the source behavior: it may deliver
            // its loaded Bomb, but cannot reload from a missing Carrier.
            result.carrier_id = striker.Carrier != null && !striker.Carrier.IsDead
                ? striker.Carrier.Id : 0;
            result.last_carrier_position = striker.LastCarrierPosition;
            result.offset_from_center = ship.OffsetFromCenter;
            // Source Striker.CheckCarrierReload uses the fixed 15-unit radius.
            result.refill_distance = 15f;
            weapon = striker.Bomb;
        }
        else if (ship is FireBarge fireBarge)
        {
            if (fireBarge.RlSelfDetonationRequested)
                throw new InvalidOperationException("Cannot export a detonating Fire Barge: " + ship.Id);
            result.kind = "fire-barge";
            weapon = fireBarge.Bomb;
        }
        else if (ship is YellowJacket jacket)
        {
            result.kind = "yellow-jacket";
            weapon = jacket.Bomb;
        }
        else if (ship is Barge barge)
        {
            Command activeCommand = ship.Squad != null && ship.Squad.HasCommand
                ? ship.Squad.GetCommand() : null;
            bool commandOwnedCharge = activeCommand is Charge &&
                !activeCommand.IsHiveMindCommand && activeCommand.OutcomeId == 0;
            if (!barge.TryCopyNativeManualChargeState(
                    out int chargePhase, out float chargeElapsed, out bool queuedCharge) ||
                (chargePhase == 0 && (barge.IsCharging || barge.HasStartedCharging)) ||
                (chargePhase == 1 && (barge.IsCharging || barge.HasStartedCharging)) ||
                (chargePhase == 2 && (!barge.IsCharging || !barge.HasStartedCharging)) ||
                (chargePhase == 2 && !ship.HasTargetDirection) ||
                (chargePhase == 3 && (barge.IsCharging || !barge.HasStartedCharging)) ||
                (chargePhase != 0 && ship.IsRlPolicyControlled) ||
                (commandOwnedCharge && ship.IsRlPolicyControlled) ||
                (chargePhase != 0 && ((ship.Squad.HasCommand && !commandOwnedCharge) ||
                    ship.Squad.HasCommandQueue ||
                    ship.Squad.CommandQueue.Count > 0 || ship.Squad.CommandQueueEmptyAction != null)) ||
                (commandOwnedCharge && (ship.Squad.HasCommandQueue ||
                    ship.Squad.CommandQueue.Count > 0 || ship.Squad.CommandQueueEmptyAction != null)))
                throw new InvalidOperationException("Cannot export an unsupported Barge charge owner/state: " + ship.Id);
            result.kind = "barge";
            result.can_override_bounds = barge.CanOverrideBounds;
            result.initial_charge_phase = commandOwnedCharge && barge.HasCompletedRun ? 4 : chargePhase;
            result.initial_charge_elapsed_seconds = chargeElapsed;
            result.initial_charge_queued = queuedCharge;
            result.initial_charge_command_owned = commandOwnedCharge;
            result.initial_charge_completed = commandOwnedCharge && barge.HasCompletedRun;
            if (chargePhase == 2 &&
                !barge.TryCopyNativeChargeHitShipIds(result.initial_charge_hit_ship_ids))
                throw new InvalidOperationException("Cannot export Barge charge contact history: " + ship.Id);
            weapon = barge.Charge;
        }
        else if (ship is Queen)
        {
            result.kind = "queen";
            return result;
        }
        else if (ship is Scout scout)
        {
            float clock = ship.Stage.IsTraining ? Time.time : Time.realtimeSinceStartup;
            float remainingCooldown = Mathf.Clamp(
                ConfigData.MinimumDelayPerBeacon -
                    (clock - scout.TimeSinceLastBeaconDropped),
                0f, ConfigData.MinimumDelayPerBeacon);
            if (scout.MinionType != ConfigData.ShipTypes.Beacon ||
                scout.BeaconsDropped < 0 || scout.BeaconsDropped > 5 ||
                (scout.BeaconsDropped == 5 && scout.CanDropBeacons) ||
                !IsFinite(remainingCooldown))
                throw new InvalidOperationException("Cannot export an invalid Scout lifecycle: " + ship.Id);
            result.kind = "scout";
            result.scout_enabled = scout.CanDropBeacons;
            result.scout_beacons_dropped = scout.BeaconsDropped;
            result.scout_remaining_cooldown_seconds = remainingCooldown;
            result.scout_cooldown_ready = clock - scout.TimeSinceLastBeaconDropped >
                ConfigData.MinimumDelayPerBeacon;
            result.beacon = ExportBeaconTemplate(ship);
            return result;
        }
        else return result;

        if (weapon == null || weapon.Power < 0)
            throw new InvalidOperationException("Missing real ship-special weapon power: " + ship.Id);
        result.power = weapon.Power;
        return result;
    }

    private static JObject ExportQueenSpawn(Queen queen)
    {
        if (queen.MinionType != ConfigData.ShipTypes.YellowJacket ||
            queen.MinionCount < 0 || queen.MinionCount > 16 ||
            queen.SpawnFrequency < 0 || queen.TimeBetweenMinions < 0 ||
            queen.NextWaveSequence < queen.ActiveWaveExportState.Count ||
            queen.MinionSquadsCount != queen.MinionSquadWaveIdentities.Count ||
            queen.MinionsSpawned < 0 || queen.MaxConcurrentWaves < 0 ||
            queen.MaxConcurrentWaves < queen.ActiveWaveExportState.Count ||
            queen.ActiveWaveExportState.Select(wave => wave.sequence).Distinct().Count() !=
                queen.ActiveWaveExportState.Count ||
            queen.ActiveWaveExportState.Any(wave =>
                wave.sequence <= 0 || wave.sequence > queen.NextWaveSequence ||
                wave.next_minion_index < 0 || wave.next_minion_index >= queen.MinionCount ||
                !IsFinite(wave.elapsed_seconds) || wave.elapsed_seconds < 0f) ||
            !IsFinite(queen.SecondsUntilNextWave))
            throw new InvalidOperationException("Cannot export active or invalid Queen waves: " + queen.Id);

        GameObject prefab = queen.Stage.Prefabs.YellowJacketPrefab;
        YellowJacket child = prefab != null ? prefab.GetComponent<YellowJacket>() : null;
        var type = ConfigData.ShipTypes.YellowJacket;
        var stats = ConfigData.GetShipInfo(type);
        if (child == null || child.Side != queen.Side ||
            AssetDatabase.GetAssetPath(prefab) != "Assets/Prefabs/Entities/Ships/Yellow Jacket.prefab" ||
            child.Transform != prefab.transform || !child.HasProximityCollider ||
            child.ProximityCollider == null || child.ProximityCollider.Collider == null ||
            stats.Health <= 0 || stats.WeaponTypes.Count != 1 ||
            stats.WeaponTypes[0] != ConfigData.WeaponTypes.Bomb ||
            stats.Ranges.Count != 1 || stats.Powers.Count != 1 ||
            stats.RatesOfFire.Count != 1 || stats.ProjectileValues.Count != 1 ||
            stats.ProjectileTypes.Count != 1 || stats.Powers[0] < 0)
            throw new InvalidOperationException("Missing authentic YellowJacket spawn inputs: " + queen.Id);

        // Ship.Create, Weapon.Create, ProximityCollider.Create and
        // Ship.Setup are the source of these values, not guessed stats.
        Vector2 size = ConfigData.ShipSizes[type] / ConfigData.PixelsPerUnit;
        int range = stats.Ranges[0];
        int visionRange = stats.Sight != 0 ? stats.Sight : range;
        float rate = stats.RatesOfFire[0];
        float projectileValue = stats.ProjectileValues[0];
        float firepower = Utilities.CalculateFirepower(stats.Powers[0], range, rate,
            0f, projectileValue, Ship.CalculateYellowJacketSpecialFirepower(stats.Powers[0]));
        bool training = RlOneVsOneTrainingBootstrap.IsActiveFor(queen.Stage);
        bool user = child.Side == ConfigData.Configuration.UserSide && queen.Stage.DoesUserHaveController;
        bool registered = queen.Stage.IsTrainingNueralNetwork || !user;
        int clearance = queen.Stage.ShipClearances.TryGetValue(type, out int cachedClearance)
            ? cachedClearance : Level.CalculateShipClearanceForSize(size.x * 0.5f, size.y * 0.5f);

        // A future child does not yet exist in Level.State. Read the
        // prefab's actual trigger transform at its source Create radius,
        // in hull-local phase, without acquiring an ID or a pool item.
        CircleCollider2D trigger = child.ProximityCollider.Collider;
        Quaternion unrotate = Quaternion.Inverse(child.Transform.rotation);
        Vector2 x = unrotate * trigger.transform.TransformVector(Vector3.right * visionRange);
        Vector2 y = unrotate * trigger.transform.TransformVector(Vector3.up * visionRange);
        Vector2 offset = unrotate * (trigger.transform.TransformPoint(trigger.offset) - child.Transform.position);
        float radius = x.magnitude;
        float tolerance = Mathf.Max(0.0001f, radius * 0.0001f);
        if (!IsFinite(radius) || radius <= 0f ||
            !IsFinite(y.magnitude) || Mathf.Abs(y.magnitude - radius) > tolerance ||
            Mathf.Abs(Vector2.Dot(x, y)) > tolerance * radius ||
            !IsFinite(offset.x) || !IsFinite(offset.y))
            throw new InvalidOperationException("YellowJacket proximity trigger is not an exact source circle");

        GameObject projectilePrefab = FindProjectilePrefab(queen.Stage.Prefabs, stats.ProjectileTypes[0]);
        Projectile projectile = projectilePrefab != null ? projectilePrefab.GetComponent<Projectile>() : null;
        return JObject.FromObject(new {
            minions_per_wave = queen.MinionCount,
            spawn_frequency_seconds = queen.SpawnFrequency,
            seconds_between_minions = queen.TimeBetweenMinions,
            spawn_point = new[] { queen.SpawnPoint.x, queen.SpawnPoint.y },
            initial_until_next_wave_seconds = queen.SecondsUntilNextWave,
            initial_start_immediate = queen.SpawnTimerStartImmediate,
            initial_next_wave_sequence = queen.NextWaveSequence,
            initial_minions_spawned = queen.MinionsSpawned,
            initial_max_concurrent_waves = queen.MaxConcurrentWaves,
            initial_active_waves = queen.ActiveWaveExportState.Select(wave => new {
                sequence = wave.sequence,
                elapsed_seconds = wave.elapsed_seconds,
                next_index = wave.next_minion_index,
            }).ToArray(),
            minion = new {
                health = training ? RlOneVsOneTrainingDurabilityGuard.CalculateTrainingHealth(stats.Health) : stats.Health,
                original_health = stats.Health,
                max_tsv = Utilities.GetMaxTsv(type),
                size_class = child.SizeClass,
                base_speed = stats.Speed,
                rotation_speed = stats.Speed * ConfigData.Configuration.RotationMultiplier,
                height = size.y,
                spawn_rotation_degrees = child.Transform.eulerAngles.z,
                path_clearance = clearance,
                turning_radius = ConfigData.ShipTurningRadius,
                sight = new {
                    source_sight = stats.Sight,
                    effective_range = visionRange,
                    trigger_range = registered ? visionRange : 0,
                    fog_radius = user && !queen.Stage.IsTrainingNueralNetwork ? (float?)visionRange : null,
                    enabled = registered,
                },
                vision_registered = registered,
                front_offset = size.y * 0.5f - ConfigData.OffsetFromFrontOfShip.GetValueOrDefault(type),
                ship_type_letter = (int)Utilities.ConvertShipTypeToShipTypeLetter[type],
                max_weapon_range = range,
                firepower,
                combat_window_seconds = Ship.CalculateCombatActivityWindowFromMaxRate(rate),
                combat_activity_enabled = queen.Stage.ActivateHiveMind,
                observed_weapon_type = (int)stats.WeaponTypes[0],
                max_living_ships_per_side = training ? (int?)RlOneVsOneTrainingBootstrap.CurrentShipsPerSide : null,
                special_weapon = new {
                    weapon_id = 0, slot = 0, power = stats.Powers[0],
                    mount_offset = new[] { 0f, 0f },
                    proximity = new {
                        offset = new[] { offset.x, offset.y },
                        radius, layer = trigger.gameObject.layer, enabled = true,
                    },
                    observation = new {
                        range, rate_of_fire = rate, rotation_rate = 0f, projectile_value = projectileValue,
                        projectile_speed = projectile != null ? (double?)projectile.Speed : null,
                        has_target_ship = false,
                    },
                },
            },
        });
    }

    private static SourceBeaconTemplate ExportBeaconTemplate(Ship scout)
    {
        GameObject prefab = scout.Stage.Prefabs.BeaconPrefab;
        Beacon beacon = prefab != null ? prefab.GetComponent<Beacon>() : null;
        var stats = ConfigData.GetShipInfo(ConfigData.ShipTypes.Beacon);
        if (beacon == null || beacon.Side != scout.Side ||
            AssetDatabase.GetAssetPath(prefab) != "Assets/Prefabs/Entities/Ships/Beacon.prefab" ||
            stats.Health <= 0 || stats.ProjectileValues.Count != 0 ||
            beacon.HiveMindVision == null || beacon.HiveMindVision.Collider == null)
            throw new InvalidOperationException("Unsupported/missing authored Beacon prefab on Scout " + scout.Id);
        // Read the SAME source Create/Setup inputs without instantiating a
        // pool item or changing the live Level merely to produce an export.
        Vector2 size = ConfigData.ShipSizes[ConfigData.ShipTypes.Beacon] / ConfigData.PixelsPerUnit;
        bool training = RlOneVsOneTrainingBootstrap.IsActiveFor(scout.Stage);
        bool user = scout.Side == ConfigData.Configuration.UserSide && scout.Stage.DoesUserHaveController;
        bool registered = scout.Stage.IsTrainingNueralNetwork || !user;
        if (beacon.GetComponentsInChildren<Weapon>(true).Length != 0)
            throw new InvalidOperationException("Beacon combat activity requires initialized source weapon rates.");
        return new SourceBeaconTemplate {
            combat_activity = new SourceCombatActivity {
                enabled = scout.Stage.ActivateHiveMind, active = false, elapsed_seconds = 0f,
                window_seconds = Ship.CalculateCombatActivityWindow(Array.Empty<Weapon>()),
            },
            targeting = new SourceBeaconTarget {
                front_offset = size.y * 0.5f - ConfigData.OffsetFromFrontOfShip.GetValueOrDefault(ConfigData.ShipTypes.Beacon),
                ship_type_letter = (int)Utilities.ConvertShipTypeToShipTypeLetter[ConfigData.ShipTypes.Beacon],
                firepower = beacon.SpecialFirePower,
            },
            original_health = stats.Health,
            health = training ? RlOneVsOneTrainingDurabilityGuard.CalculateTrainingHealth(stats.Health) : stats.Health,
            max_tsv = stats.Tsv,
            size_class = beacon.SizeClass,
            base_speed = stats.Speed,
            rotation_speed = stats.Speed * ConfigData.Configuration.RotationMultiplier,
            height = size.y,
            longest_side = Mathf.Max(size.x, size.y),
            effective_vision_range = stats.Sight,
            hivemind_registered = registered,
            hivemind_vision_enabled = registered,
            max_living_ships_per_side = training ? RlOneVsOneTrainingBootstrap.CurrentShipsPerSide : 0,
        };
    }

    private static SourceCollider ExportColliderShape(
        Transform map, Collider2D collider, Vector2 rootPosition, float rootRotation)
    {
        var shape = new SourceCollider();
        if (collider is BoxCollider2D box)
        {
            Vector2 h = box.size * 0.5f;
            if (!IsFinite(h.x) || !IsFinite(h.y) || h.x <= 0f || h.y <= 0f ||
                !IsFinite(box.offset.x) || !IsFinite(box.offset.y) ||
                !IsFinite(box.edgeRadius) || box.edgeRadius < 0f)
                throw new InvalidOperationException(
                    "Invalid authored BoxCollider2D dimensions or edge radius: " + collider.name);
            if (box.edgeRadius == 0f)
            {
                shape.kind = "box";
                Vector2 c = box.offset;
                Vector2[] corners = {
                    c + new Vector2(-h.x, -h.y),
                    c + new Vector2(h.x, -h.y),
                    c + new Vector2(h.x, h.y),
                    c + new Vector2(-h.x, h.y),
                };
                ExportColliderVertices(map, box, rootPosition,
                    rootRotation, corners, shape.vertices);
            }
            else
            {
                shape.kind = "polygon";
                Vector2[] rounded = RoundedBoxColliderVertices(box);
                ExportColliderVertices(map, box, rootPosition,
                    rootRotation, rounded, shape.vertices);
            }
        }
        else if (collider is CapsuleCollider2D capsule)
        {
            if (!IsFinite(capsule.size.x) || !IsFinite(capsule.size.y) ||
                capsule.size.x <= 0f || capsule.size.y <= 0f ||
                !IsFinite(capsule.offset.x) || !IsFinite(capsule.offset.y) ||
                (capsule.direction != CapsuleDirection2D.Horizontal &&
                 capsule.direction != CapsuleDirection2D.Vertical))
                throw new InvalidOperationException(
                    "Invalid authored CapsuleCollider2D dimensions or offset: " + collider.name);
            shape.kind = "polygon";
            ExportColliderVertices(map, capsule, rootPosition,
                rootRotation, CapsuleColliderVertices(capsule), shape.vertices);
        }
        else if (collider is PolygonCollider2D polygon)
        {
            if (polygon.pathCount < 1)
                throw new InvalidOperationException(
                    "Collider requires an authored polygon path: " + collider.name);
            shape.kind = "polygon";
            for (int path = 0; path < polygon.pathCount; path++)
            {
                Vector2[] points = polygon.GetPath(path);
                for (int i = 0; i < points.Length; i++)
                    points[i] += polygon.offset;
                var exported = new SourceColliderPath();
                ExportColliderVertices(map, polygon, rootPosition,
                    rootRotation, points, exported.vertices);
                if (path == 0)
                    shape.vertices.AddRange(exported.vertices);
                if (polygon.pathCount > 1)
                    shape.paths.Add(exported);
            }
        }
        else if (collider is CircleCollider2D circle)
        {
            // Keep uniform transforms on the exact native circle path. A
            // nonuniform parent transform produces an ellipse, represented
            // by a bounded convex polygon instead of rejecting the Level or
            // silently substituting its axis-aligned bounds.
            Vector2 x = map.InverseTransformVector(
                circle.transform.TransformVector(Vector3.right * circle.radius));
            Vector2 y = map.InverseTransformVector(
                circle.transform.TransformVector(Vector3.up * circle.radius));
            float radiusX = x.magnitude;
            float radiusY = y.magnitude;
            float limit = Mathf.Max(0.0001f, Mathf.Max(radiusX, radiusY) * 0.0001f);
            if (!IsFinite(circle.radius) || circle.radius <= 0f ||
                !IsFinite(radiusX) || !IsFinite(radiusY) ||
                radiusX <= 0f || radiusY <= 0f)
                throw new InvalidOperationException(
                    "Invalid authored CircleCollider2D transform: " + collider.name);
            bool isotropic = Mathf.Abs(radiusX - radiusY) <= limit &&
                Mathf.Abs(Vector2.Dot(x, y)) <= limit * Mathf.Max(radiusX, radiusY);
            if (isotropic)
            {
                shape.kind = "circle";
                shape.radius = (radiusX + radiusY) * 0.5f;
                Vector2 center = map.InverseTransformPoint(
                    circle.transform.TransformPoint(circle.offset));
                shape.offset = Quaternion.Euler(
                    0f, 0f, -rootRotation) * (center - rootPosition);
            }
            else
            {
                shape.kind = "polygon";
                ExportColliderVertices(map, circle, rootPosition,
                    rootRotation, EllipseColliderVertices(circle), shape.vertices);
            }
        }
        else
        {
            throw new InvalidOperationException(
                "Unsupported primary authored Collider2D: " +
                collider.GetType().Name);
        }
        return shape;
    }

    // Native physics consumes convex polygons. Preserve Unity's rounded-box
    // edge radius with eight chords per quarter arc, then transform every
    // sampled source point through the actual collider hierarchy.
    private static Vector2[] RoundedBoxColliderVertices(BoxCollider2D box)
    {
        Vector2 half = box.size * 0.5f;
        float radius = Mathf.Min(box.edgeRadius, Mathf.Min(half.x, half.y));
        Vector2 center = box.offset;
        Vector2[] arcCenters = {
            center + new Vector2(half.x - radius, -half.y + radius),
            center + new Vector2(half.x - radius, half.y - radius),
            center + new Vector2(-half.x + radius, half.y - radius),
            center + new Vector2(-half.x + radius, -half.y + radius),
        };
        float[] startAngles = { -90f, 0f, 90f, 180f };
        var points = new List<Vector2>(32);
        for (int corner = 0; corner < 4; corner++)
        {
            for (int step = 0; step <= 8; step++)
            {
                float angle = (startAngles[corner] + step * 90f / 8f) * Mathf.Deg2Rad;
                Vector2 point = arcCenters[corner] + radius *
                    new Vector2(Mathf.Cos(angle), Mathf.Sin(angle));
                if (points.Count == 0 || (point - points[points.Count - 1]).sqrMagnitude > 1e-8f)
                    points.Add(point);
            }
        }
        if (points.Count > 1 && (points[0] - points[points.Count - 1]).sqrMagnitude <= 1e-8f)
            points.RemoveAt(points.Count - 1);
        return points.ToArray();
    }

    // CapsuleCollider2D is a straight segment swept by its perpendicular
    // radius. Export its convex outline through the same transformed polygon
    // path used by PolygonCollider2D; sixteen chords per semicircle keep the
    // bounded collision error small without adding a second native shape type.
    private static Vector2[] CapsuleColliderVertices(CapsuleCollider2D capsule)
    {
        Vector2 half = capsule.size * 0.5f;
        Vector2 center = capsule.offset;
        bool horizontal = capsule.direction == CapsuleDirection2D.Horizontal;
        float radius = horizontal ? half.y : half.x;
        float segment = Mathf.Max(0f, (horizontal ? half.x : half.y) - radius);
        Vector2 firstCenter = center + (horizontal
            ? new Vector2(segment, 0f) : new Vector2(0f, segment));
        Vector2 secondCenter = center - (horizontal
            ? new Vector2(segment, 0f) : new Vector2(0f, segment));
        float firstAngle = horizontal ? -90f : 0f;
        float secondAngle = horizontal ? 90f : 180f;
        var points = new List<Vector2>(32);
        AddCapsuleArc(points, firstCenter, radius, firstAngle);
        AddCapsuleArc(points, secondCenter, radius, secondAngle);
        if (points.Count > 1 && (points[0] - points[points.Count - 1]).sqrMagnitude <= 1e-8f)
            points.RemoveAt(points.Count - 1);
        return points.ToArray();
    }

    private static void AddCapsuleArc(
        List<Vector2> points, Vector2 center, float radius, float startDegrees)
    {
        for (int step = 0; step <= 16; step++)
        {
            float angle = (startDegrees + step * 180f / 16f) * Mathf.Deg2Rad;
            Vector2 point = center + radius *
                new Vector2(Mathf.Cos(angle), Mathf.Sin(angle));
            if (points.Count == 0 || (point - points[points.Count - 1]).sqrMagnitude > 1e-8f)
                points.Add(point);
        }
    }

    // A 64-sided convex outline limits the radial chord error of a transformed
    // circle to below 0.13% while preserving rotation, offset and hierarchy
    // transforms in the Level-local collider frame.
    private static Vector2[] EllipseColliderVertices(CircleCollider2D circle)
    {
        const int sides = 64;
        var points = new Vector2[sides];
        for (int index = 0; index < sides; index++)
        {
            float angle = index * 2f * Mathf.PI / sides;
            points[index] = circle.offset + circle.radius *
                new Vector2(Mathf.Cos(angle), Mathf.Sin(angle));
        }
        return points;
    }

    private static List<SourceSelfWeapon> ExportNonTurretSelfWeapons(Ship ship)
    {
        var entries = new List<SourceSelfWeapon>();
        if (ship.Weapons == null) return entries;
        int count = Math.Min(5, ship.Weapons.Count);
        for (int slot = 0; slot < count; slot++)
        {
            Weapon weapon = ship.Weapons[slot];
            // Turrets are entirely owned by CombatWorld. Passing them
            // again as external observations would duplicate mutable
            // aiming and cooldown state.
            if (weapon == null || weapon is Turret) continue;
            GameObject source = FindProjectilePrefab(
                ship.Stage.Prefabs, weapon.ProjectileType);
            Projectile projectile = source != null
                ? source.GetComponent<Projectile>() : null;
            entries.Add(new SourceSelfWeapon {
                slot = slot,
                weapon_type = (int)weapon.Type,
                position = weapon.GetPosition(),
                range = weapon.Range,
                power = weapon.Power,
                rate_of_fire = weapon.RateOfFire,
                rotation_rate = weapon.RotationRate,
                projectile_value = weapon.ProjectileValue,
                has_projectile_speed = projectile != null,
                projectile_speed = projectile != null ? projectile.Speed : 0d,
                has_target_ship = weapon.HasTargetShip
            });
        }
        return entries;
    }

    private static List<SourceObservedWeapon> ExportObservedWeapons(Ship ship)
    {
        var entries = new List<SourceObservedWeapon>();
        if (ship.Weapons == null) return entries;
        // RlCombatPerception.AddEntityWeaponSlots consumes exactly the
        // first five actual Weapon list slots without compacting gaps.
        int count = Math.Min(5, ship.Weapons.Count);
        for (int slot = 0; slot < count; slot++)
        {
            Weapon weapon = ship.Weapons[slot];
            if (weapon == null) continue;
            entries.Add(new SourceObservedWeapon {
                slot = slot,
                weapon_type = (int)weapon.Type,
                range = weapon.Range,
                power = weapon.Power,
                rate_of_fire = weapon.RateOfFire,
                firepower = weapon.Firepower
            });
        }
        return entries;
    }

    private static long FindRankFleetOwner(Ship ship)
    {
        // Preserve actual FleetShip reference sharing, including transient
        // objects without a persistent database ID. The alias is a REAL ship.
        long owner = ship.Id;
        foreach (Ship candidate in ship.Level.State.Ships)
            if (candidate != null && !candidate.IsDead &&
                ReferenceEquals(candidate.FleetShip, ship.FleetShip))
                owner = Math.Min(owner, candidate.Id);
        return owner;
    }

    private static List<SourceTurret> ExportTurrets(Ship ship)
    {
        var entries = new List<SourceTurret>();
        if (ship.Weapons == null) return entries;
        for (int slot = 0; slot < ship.Weapons.Count; slot++)
        {
            if (!(ship.Weapons[slot] is Turret turret)) continue;
            if (slot >= 5 || turret.PieceTransform == null)
            {
                throw new InvalidOperationException(
                    "Unsupported authored turret slot on ship " + ship.Id);
            }
            string pattern = "single";
            Vector2 left = Vector2.zero, right = Vector2.zero;
            if (turret is FullShipTurret) pattern = "full-ship";
            else if (turret is LaserBuilder) pattern = "laser-builder";
            else if (turret is BeamCannon) pattern = "beam";
            else if (turret is DualCannon dual)
            {
                pattern = "dual";
                left = dual.LeftCannonOffset;
                right = dual.RightCannonOffset;
            }
            GameObject source = FindProjectilePrefab(
                ship.Stage.Prefabs, turret.ProjectileType);
            Projectile projectile = source == null
                ? null : source.GetComponent<Projectile>();
            if (projectile == null)
            {
                throw new InvalidOperationException(
                    "No source projectile Speed for " + turret.ProjectileType +
                    " on ship " + ship.Id);
            }
            Vector3 localMount = ship.Transform.InverseTransformPoint(
                turret.PieceTransform.position);
            CircleCollider2D range = turret.RangeCollider == null ? null : turret.RangeCollider.Collider;
            if (range == null)
                throw new InvalidOperationException("Missing actual turret range collider on ship " + ship.Id);
            SourceCollider rangeShape = ExportColliderShape(
                ship.Level.Map.Transform, range, turret.GetPosition(), turret.Rotation);
            float targetingTimerElapsed = 0f;
            if (turret.RateOfFire > 0 &&
                !turret.TryCopyNativeTargetingTimer(out targetingTimerElapsed))
            {
                throw new InvalidOperationException(
                    "Cannot export a live turret without its targeting timer: " + turret.Id);
            }
            if (turret.TargetingPasses < 0 || turret.TargetingPasses > 3 ||
                !IsFinite(turret.TargetPoint.x) || !IsFinite(turret.TargetPoint.y))
            {
                throw new InvalidOperationException(
                    "Cannot export invalid live turret targeting state: " + turret.Id);
            }
            float chargeElapsed = 0f;
            bool chargePaused = false;
            bool hasChargeState = false;
            if (turret is LaserBuilder laserBuilder &&
                laserBuilder.LaserBuilderAnimation != null &&
                laserBuilder.LaserBuilderAnimation.activeInHierarchy)
            {
                if (!laserBuilder.TryCopyNativeChargeState(out chargeElapsed, out chargePaused))
                {
                    throw new InvalidOperationException(
                        "Cannot export an active charge animation without its playback phase: " + turret.Id);
                }
                hasChargeState = true;
            }
            entries.Add(new SourceTurret {
                range_collider = rangeShape,
                aim_at_front_of_ship = turret.ShouldFireAtFrontOfShip,
                weapon_id = turret.Id,
                range_layer = range.gameObject.layer,
                range_enabled = range.enabled && range.gameObject.activeInHierarchy,
                slot = slot,
                weapon_type = (int)turret.Type,
                projectile_type = (int)turret.ProjectileType,
                weapon_sound_type = (int)turret.WeaponSoundType,
                mount_offset = new Vector2(localMount.x, localMount.y),
                left_offset = left,
                right_offset = right,
                initial_rotation_degrees = turret.Rotation,
                rotation_rate = turret.RotationRate,
                range = turret.Range,
                power = turret.Power,
                rate_of_fire = turret.RateOfFire,
                projectile_value = turret.ProjectileValue,
                projectile_speed = projectile.Speed,
                targeting_passes = (byte)turret.TargetingPasses,
                ready_to_fire = turret.ReadyToFire,
                is_aligned_with_target = turret.IsAlignedWithTargetPoint,
                is_firing_manually = turret.IsFiringManually,
                is_rl_controlled = turret.IsRlControlled,
                rl_fire_requested = turret.RlFireRequested,
                target_ship_id = !turret.IsFiringManually && turret.TargetShip != null &&
                    !turret.TargetShip.IsDead ? turret.TargetShip.Id : 0,
                target_asteroid_id = turret.IsFiringAtAsteroid && turret.HasTargetAsteroid &&
                    turret.TargetAsteroid != null && !turret.TargetAsteroid.IsDead &&
                    turret.TargetAsteroid.HasEnteredMap ? turret.TargetAsteroid.Id : 0,
                target_point = turret.TargetPoint,
                targeting_timer_elapsed = targetingTimerElapsed,
                has_charge_state = hasChargeState,
                charge_elapsed_seconds = chargeElapsed,
                charge_paused = chargePaused,
                fire_pattern = pattern
            });
        }
        return entries;
    }

    private static GameObject FindProjectilePrefab(
        Prefabs p, ConfigData.ProjectileTypes type)
    {
        if (p == null) return null;
        switch (type)
        {
            case ConfigData.ProjectileTypes.BeeSmall:
                return p.BeeSmallLaserShotPrefab;
            case ConfigData.ProjectileTypes.BeeMedium:
                return p.BeeMediumLaserShotPrefab;
            case ConfigData.ProjectileTypes.BumblebeeShot:
                return p.BumblebeeShotPrefab;
            case ConfigData.ProjectileTypes.FlagshipShot:
                return p.FlagshipShotPrefab;
            case ConfigData.ProjectileTypes.Rocket:
                return p.RocketPrefab;
            case ConfigData.ProjectileTypes.HumanSmall:
                return p.HumanSmallPrefab;
            case ConfigData.ProjectileTypes.HumanMedium:
                return p.HumanMediumPrefab;
            case ConfigData.ProjectileTypes.Beam:
                return p.BeamPrefab;
            case ConfigData.ProjectileTypes.SplitShot:
                return p.SplitShotPrefab;
            case ConfigData.ProjectileTypes.QueenSmall:
                return p.QueenSmallPrefab;
            case ConfigData.ProjectileTypes.QueenLarge:
                return p.QueenLargePrefab;
            case ConfigData.ProjectileTypes.StrikerBomb:
                return p.StrikerBombPrefab;
            default:
                return null;
        }
    }

    // Unity targets both .NET Standard and Mono profiles where
    // Single.IsFinite is not consistently available.
    private static bool IsFinite(float value)
    {
        return !float.IsNaN(value) && !float.IsInfinity(value);
    }

    private static string Sanitize(string input)
    {
        var builder = new StringBuilder(input.Length);
        foreach (char c in input)
        {
            builder.Append(char.IsLetterOrDigit(c) || c == '-' || c == '_'
                ? c : '_');
        }
        if (builder.Length == 0)
            throw new InvalidOperationException("Level name cannot be empty.");
        return builder.ToString();
    }

    [MenuItem("Bees/Native/Export Selected Level Physical Scene", true)]
    private static bool CanExport()
    {
        return Selection.activeGameObject != null &&
            Selection.activeGameObject.GetComponent<Level>() != null;
    }
}
#endif
