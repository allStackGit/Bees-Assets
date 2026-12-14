using System;
using System.Collections.Generic;
using System.IO;
using System.Text;
using Newtonsoft.Json;
using UnityEngine;

/// <summary>
/// One self-contained JSONL record per completed RL episode. Files are append-only and
/// rotated between records. Closed segments are retained for historical analysis.
/// </summary>
internal static class RlEpisodeRecordWriter
{
    private const long MaxSegmentBytes = 8L * 1024L * 1024L;
    private static readonly object WriteLock = new object();
    private static readonly Encoding Encoding = new UTF8Encoding(false);
    private static readonly string SessionId = Guid.NewGuid().ToString("N");
    private static int _segment;
    private static bool _warned;
    private static StreamWriter _writer;
    private static string _writerRoot;
    private static long _segmentBytes;
    private static readonly int ProcessId = System.Diagnostics.Process.GetCurrentProcess().Id;

    private static void CloseWriter()
    {
        StreamWriter writer = _writer;
        _writer = null;
        writer?.Dispose();
    }

    private static void OpenWriter(string root)
    {
        Directory.CreateDirectory(root);
        string path = Path.Combine(root, $"BeesEpisode-{ProcessId}-{SessionId}-{_segment:D5}.jsonl");
        var stream = new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.Read, 64 * 1024);
        try
        {
            _segmentBytes = stream.Length;
            _writer = new StreamWriter(stream, Encoding, 16 * 1024);
            _writerRoot = root;
        }
        catch
        {
            stream.Dispose();
            throw;
        }
    }

    // Preserve the episode header, winner/elimination and ship outcomes even with all
    // optional categories disabled. This record is diagnostic-only, so filtering it
    // cannot affect gameplay, delivered rewards or PPO trajectories.
    private static readonly string[] CombatSideFields =
    {
        "combat", "damage_by_source", "damage_by_ship_type", "self_damage",
        "friendly_damage", "unattributed_damage", "special_actions",
        "striker_reloads", "projectiles_hit", "death_causes"
    };
    private static readonly string[] EnvironmentSideFields =
    {
        "border_contacts", "static_contacts", "asteroid_contacts",
        "asteroid_damage", "asteroid_projectile_kills", "resources_mined"
    };
    private static readonly string[] AimFields =
    {
        "samples", "error_sum_deg", "within_5deg",
        "first_fire_distance", "first_hit_distance", "shot_distance_samples", "shot_distance_sum",
        "turret_alignment_samples", "turret_aligned",
        "intercept_range_samples", "no_reachable_center_intercept",
        "intercept_angle_samples", "intercept_error_sum_deg", "intercept_within_5deg"
    };
    private static readonly string[] DecisionAimFields =
    {
        "requested_samples", "fresh_aim_samples", "held_aim_samples",
        "requested_error_sum_deg", "requested_within_5deg",
        "requested_within_15deg", "requested_within_30deg",
        "nearest_known_enemy_range_samples", "nearest_known_enemy_within_range"
    };
    private static readonly string[] DirectionFields =
    {
        "target_bearing_sector_counts", "requested_bearing_sector_counts",
        "target_requested_sector_counts", "fresh_target_requested_sector_counts",
        "held_target_requested_sector_counts", "target_sector_error_sum_deg",
        "target_sector_within_15deg", "requested_bearing_cos_sum",
        "requested_bearing_sin_sum"
    };
    private static readonly string[] AimDecisionSections = { "policy_decisions", "stationary_decisions" };
    private static readonly string[] SideNames = { "bee", "human" };
    private static readonly string[] PolicyFields =
    {
        "team_id", "policy_role", "policy_version", "policy_version_source",
        "policy_version_decision_counts", "unknown_policy_version_decisions",
        "frame_quarter_turns", "movement_disabled",
        "policy_decisions", "with_known_enemy"
    };

    private static bool Includes(RlEpisodeLogCategory selected, RlEpisodeLogCategory category)
    {
        return (selected & category) != 0;
    }

    private static void RemoveFields(Dictionary<string, object> data, string[] fields)
    {
        foreach (string field in fields)
        {
            data.Remove(field);
        }
    }

    private static void FilterAim(
        Dictionary<string, object> side,
        RlEpisodeLogCategory categories)
    {
        if (!side.TryGetValue("aim", out object raw) ||
            !(raw is Dictionary<string, object> aim))
        {
            return;
        }

        if (!Includes(categories, RlEpisodeLogCategory.Aim))
        {
            RemoveFields(aim, AimFields);
        }

        foreach (string key in AimDecisionSections)
        {
            if (!aim.TryGetValue(key, out object section) ||
                !(section is Dictionary<string, object> decisions))
            {
                continue;
            }
            if (!Includes(categories, RlEpisodeLogCategory.Aim))
            {
                RemoveFields(decisions, DecisionAimFields);
            }
            if (!Includes(categories, RlEpisodeLogCategory.AimDirections))
            {
                RemoveFields(decisions, DirectionFields);
            }
            if (!Includes(categories, RlEpisodeLogCategory.Policy))
            {
                RemoveFields(decisions, PolicyFields);
            }
            if (decisions.Count == 0)
            {
                aim.Remove(key);
            }
        }

        if (aim.Count == 0)
        {
            side.Remove("aim");
        }
    }

    internal static void FilterCategories(
        Dictionary<string, object> episode,
        RlEpisodeLogCategory categories)
    {
        if (categories == RlEpisodeLogCategory.All)
        {
            return;
        }

        if (!Includes(categories, RlEpisodeLogCategory.Environment))
        {
            episode.Remove("environment");
        }

        foreach (string name in SideNames)
        {
            if (!episode.TryGetValue(name, out object raw) ||
                !(raw is Dictionary<string, object> side))
            {
                continue;
            }
            if (!Includes(categories, RlEpisodeLogCategory.Combat))
            {
                RemoveFields(side, CombatSideFields);
            }
            if (!Includes(categories, RlEpisodeLogCategory.Environment))
            {
                RemoveFields(side, EnvironmentSideFields);
            }
            if (!Includes(categories, RlEpisodeLogCategory.Visibility))
            {
                side.Remove("visibility");
            }
            if (!Includes(categories, RlEpisodeLogCategory.Rewards))
            {
                side.Remove("rewards");
                side.Remove("retained_mining_tsv");
            }
            FilterAim(side, categories);
        }
    }

    internal static void Write(Dictionary<string, object> episode)
    {
        WriteForArena(episode, RlOneVsOneTrainingBootstrap.CurrentEpisodeLogCategories);
    }

    internal static void WriteForArena(Dictionary<string, object> episode, RlEpisodeLogCategory categories)
    {
        FilterCategories(episode, categories);
        episode["utc"] = DateTime.UtcNow.ToString("o");
        string line = JsonConvert.SerializeObject(episode, Formatting.None);
        string root = Environment.GetEnvironmentVariable("BEES_TRAINING_LOG_DIR");
        if (string.IsNullOrWhiteSpace(root))
        {
            Debug.Log(line);
            return;
        }

        try
        {
            lock (WriteLock)
            {
                if (_writer == null || !string.Equals(_writerRoot, root, StringComparison.Ordinal))
                {
                    CloseWriter();
                    OpenWriter(root);
                }
                long addedBytes = Encoding.GetByteCount(line) + Encoding.GetByteCount(Environment.NewLine);
                if (_segmentBytes > 0 && _segmentBytes + addedBytes > MaxSegmentBytes)
                {
                    CloseWriter();
                    _segment++;
                    OpenWriter(root);
                }
                _writer.WriteLine(line);
                // Readers and crash exports must still see each complete
                // record. Flush managed buffers, not a disk fsync.
                _writer.Flush();
                _segmentBytes += addedBytes;
            }
        }
        catch (Exception exception)
        {
            lock (WriteLock)
            {
                try { CloseWriter(); }
                catch (IOException) { }
            }
            if (!_warned)
            {
                _warned = true;
                Debug.LogWarning("RL episode JSONL write failed; falling back to Unity log: " + exception.Message);
            }
            Debug.Log(line);
        }
    }
}
