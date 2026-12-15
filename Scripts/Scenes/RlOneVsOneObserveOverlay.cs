#if UNITY_EDITOR
using Assets.Scripts;
using Assets.Scripts.Levels;
using System;
using UnityEngine;

/// <summary>Session-local head-to-head scoreboard, instantiated only by desktop Observe.</summary>
internal sealed class RlOneVsOneObserveOverlay : MonoBehaviour
{
    private readonly int[,] _matches = new int[2, 2]; // network, faction (Bee/Human)
    private readonly int[,] _wins = new int[2, 2];
    private int _timeouts, _draws, _unscored;
    private string _lastResult = "No completed episodes";
    private string _network1, _network2, _stage, _actionMode;

    [RuntimeInitializeOnLoadMethod(RuntimeInitializeLoadType.AfterSceneLoad)]
    private static void Install()
    {
        if (Application.isBatchMode ||
            !Array.Exists(Environment.GetCommandLineArgs(), arg =>
                arg.StartsWith("--bees-rl-observe-stop-file=", StringComparison.OrdinalIgnoreCase)))
            return;

        var panel = new GameObject("Bees Observe Scoreboard");
        DontDestroyOnLoad(panel);
        panel.AddComponent<RlOneVsOneObserveOverlay>();
    }

    private void OnEnable()
    {
        _network1 = Environment.GetEnvironmentVariable("BEES_OBSERVE_NETWORK_1") ?? "Selected network 1";
        _network2 = Environment.GetEnvironmentVariable("BEES_OBSERVE_NETWORK_2") ?? "Selected network 2";
        _stage = Environment.GetEnvironmentVariable("BEES_OBSERVE_STAGE") ?? "?";
        _actionMode = Environment.GetEnvironmentVariable("BEES_OBSERVE_ACTION_MODE") ?? "unknown";
        RlOneVsOneEpisodeCoordinator.EpisodeEnded += RecordResult;
    }

    private void OnDisable()
    {
        RlOneVsOneEpisodeCoordinator.EpisodeEnded -= RecordResult;
    }

    private static bool IsNetworkPair(int bee, int human) =>
        (bee == 0 && human == 1) || (bee == 1 && human == 0);

    private static string NetworkName(int team) =>
        team == 0 ? "Network 1" : team == 1 ? "Network 2" : "Unknown team " + team;

    private void RecordResult(Level level, RlOneVsOneEpisodeCoordinator.EpisodeResult result)
    {
        int bee = result.BeeTeamId;
        int human = result.HumanTeamId;
        if (!IsNetworkPair(bee, human) || ConfigData.Configuration == null)
        {
            _unscored++;
            _lastResult = $"Episode {result.EpisodeNumber}: unknown network assignment";
            return;
        }

        _matches[bee, 0]++;
        _matches[human, 1]++;
        string outcome;
        if (result.TimedOut)
        {
            _timeouts++;
            outcome = "timeout";
        }
        else if (result.WinningSide == ConfigData.Configuration.BeeSide)
        {
            _wins[bee, 0]++;
            outcome = NetworkName(bee) + " won as Bees";
        }
        else if (result.WinningSide == ConfigData.Configuration.HumanSide)
        {
            _wins[human, 1]++;
            outcome = NetworkName(human) + " won as Humans";
        }
        else
        {
            _draws++;
            outcome = "draw";
        }
        _lastResult = $"Episode {result.EpisodeNumber}: {outcome}";
    }

    private static string Rate(int wins, int matches) =>
        matches == 0 ? "—" : $"{wins}/{matches} ({100f * wins / matches:F1}%)";

    private void DrawScore(int network)
    {
        int wins = _wins[network, 0] + _wins[network, 1];
        int matches = _matches[network, 0] + _matches[network, 1];
        GUILayout.Label($"{NetworkName(network)}: {Rate(wins, matches)} wins");
        GUILayout.Label($"  Bees: {Rate(_wins[network, 0], _matches[network, 0])}" +
                        $"   Humans: {Rate(_wins[network, 1], _matches[network, 1])}");
    }

    private void OnGUI()
    {
        // Scale with the Game view, keeping the panel inside even a small preview.
        float scale = Mathf.Min(Mathf.Clamp(Screen.height / 1080f, 0.8f, 2f),
                                Screen.width / 410f, Screen.height / 345f);
        if (scale <= 0f) return;

        Matrix4x4 previousMatrix = GUI.matrix;
        int previousDepth = GUI.depth;
        GUI.matrix = Matrix4x4.Scale(new Vector3(scale, scale, 1f));
        GUI.depth = -100;
        GUILayout.BeginArea(new Rect(8f, 8f, 394f, 329f), GUI.skin.box);
        GUILayout.Label($"OBSERVE  |  Stage {_stage}  |  {_actionMode}");
        GUILayout.Label("Network 1: " + _network1);
        GUILayout.Label("Network 2: " + _network2);
        GUILayout.Space(5);

        if (RlOneVsOneEpisodeCoordinator.TryGetObservedEpisode(out int episode, out int bee, out int human))
        {
            GUILayout.Label($"Episode {episode}");
            GUILayout.Label("Bees: " + NetworkName(bee) + "   |   Humans: " + NetworkName(human));
        }
        else
        {
            GUILayout.Label("Waiting for the next episode");
        }

        GUILayout.Space(5);
        int completed = _matches[0, 0] + _matches[0, 1];
        GUILayout.Label($"SESSION RESULTS  |  {completed} scored episodes");
        DrawScore(0);
        DrawScore(1);
        GUILayout.Label($"Timeouts: {_timeouts}   Draws: {_draws}" +
                        (_unscored > 0 ? $"   Unscored: {_unscored}" : ""));
        GUILayout.Label(_lastResult);
        GUILayout.EndArea();
        GUI.depth = previousDepth;
        GUI.matrix = previousMatrix;
    }
}
#endif
