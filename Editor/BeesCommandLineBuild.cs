#if UNITY_EDITOR
using System;
using System.IO;
using System.Linq;
using UnityEditor;
using UnityEditor.Build;
using UnityEditor.Build.Reporting;
using UnityEngine;

internal static class BeesCommandLineBuild
{
    private const string OutputArgument = "-beesOutput";
    private const string RlScene = "Assets/Scenes/RL 1v1 Training.unity";
    private static readonly string[] FullGameExcludedScenes =
    {
        RlScene,
        "Assets/Scenes/Hivemind Training.unity",
        "Assets/Scenes/Hivemind Training (4k).unity",
        "Assets/Scenes/Hivemind Training Downsized.unity",
        "Assets/Scenes/Sprite Mask Test.unity",
    };

    public static void BuildWindowsRl()
    {
        BuildRl(
            BuildTarget.StandaloneWindows64,
            "Bees RL Training.exe",
            StandaloneBuildSubtarget.Player);
    }

    public static void BuildLinuxRl()
    {
        BuildRl(
            BuildTarget.StandaloneLinux64,
            "Bees RL Training.x86_64",
            StandaloneBuildSubtarget.Server);
    }

    public static void ValidateIndependentArenaPackage()
    {
        var agent = typeof(Unity.MLAgents.Agent);
        var academy = typeof(Unity.MLAgents.Academy);
        if (agent.GetMethod("BeesArenaSendDecision") == null ||
            agent.GetMethod("BeesArenaApplyDecision") == null ||
            academy.GetMethod("BeesArenaBeginManualStepping") == null)
            throw new InvalidOperationException("The pinned Bees ML-Agents arena adapter was not imported.");
        var communicator = academy.GetMethod("BeesArenaCommunicator")?.ReturnType;
        if (communicator == null ||
            communicator.GetMethod("BeesArenaConfigureTagged") == null ||
            communicator.GetMethod("BeesArenaEnterScope") == null ||
            communicator.GetMethod("BeesArenaLeaveScope") == null ||
            communicator.GetMethod("BeesArenaBeginTaggedExchange") == null ||
            communicator.GetMethod("BeesArenaTryCompleteTaggedExchange") == null)
            throw new InvalidOperationException("The pinned Bees tagged arena transport was not imported.");
    }

    private static void BuildRl(
        BuildTarget target,
        string executableName,
        StandaloneBuildSubtarget subtarget)
    {
        ValidateIndependentArenaPackage();
        PluginImporter[] excludedPlugins = ExcludeDedicatedRlNativePlugins();
        try
        {
            Build(
                target,
                new[] { RlScene },
                executableName,
                subtarget,
                // App UI provides an editor-only define to exclude its
                // managed runtime assemblies. Removing the native plugin
                // alone leaves Platform.Initialize attempting a P/Invoke.
                new[] { "APP_UI_EDITOR_ONLY" });
        }
        finally
        {
            foreach (PluginImporter importer in excludedPlugins)
            {
                importer.SetIncludeInBuildDelegate(null);
            }
        }
    }

    private static PluginImporter[] ExcludeDedicatedRlNativePlugins()
    {
        PluginImporter[] excluded = PluginImporter.GetAllImporters()
            .Where(importer =>
                importer != null &&
                (
                    importer.assetPath.IndexOf(
                        "AppUINativePlugin",
                        StringComparison.OrdinalIgnoreCase) >= 0 ||
                    importer.assetPath.IndexOf(
                        "steam_api",
                        StringComparison.OrdinalIgnoreCase) >= 0
                ))
            .ToArray();

        foreach (PluginImporter importer in excluded)
        {
            importer.SetIncludeInBuildDelegate(_ => false);
            Debug.Log($"[Bees build] excluding dedicated-RL native plugin {importer.assetPath}");
        }
        return excluded;
    }

    public static void BuildWindowsFullGame()
    {
        string[] scenes = EditorBuildSettings.scenes
            .Where(scene => scene.enabled && !string.IsNullOrWhiteSpace(scene.path))
            .Select(scene => scene.path)
            .Where(path => !FullGameExcludedScenes.Any(
                excluded => string.Equals(path, excluded, StringComparison.OrdinalIgnoreCase)))
            .ToArray();

        if (scenes.Length == 0)
        {
            throw new InvalidOperationException(
                "The full-game build has no enabled EditorBuildSettings scenes.");
        }

        Build(BuildTarget.StandaloneWindows64, scenes, "Bees.exe");
    }

    private static void Build(
        BuildTarget target,
        string[] scenes,
        string executableName,
        StandaloneBuildSubtarget subtarget = StandaloneBuildSubtarget.Player,
        string[] extraScriptingDefines = null)
    {
        string outputDirectory = ReadRequiredArgument(OutputArgument);
        outputDirectory = Path.GetFullPath(outputDirectory);
        Directory.CreateDirectory(outputDirectory);

        string locationPath = Path.Combine(outputDirectory, executableName);
        Debug.Log(
            $"[Bees build] target={target} subtarget={subtarget} " +
            $"scenes={scenes.Length} output={locationPath}");

        BuildPlayerOptions options = new BuildPlayerOptions
        {
            scenes = scenes,
            locationPathName = locationPath,
            target = target,
            subtarget = (int)subtarget,
            options = BuildOptions.None,
            extraScriptingDefines = extraScriptingDefines ?? Array.Empty<string>(),
        };

        BuildReport report = BuildPipeline.BuildPlayer(options);
        BuildSummary summary = report.summary;
        Debug.Log(
            $"[Bees build] result={summary.result} duration={summary.totalTime} " +
            $"size={summary.totalSize} warnings={summary.totalWarnings} errors={summary.totalErrors}");

        if (summary.result != BuildResult.Succeeded)
        {
            throw new InvalidOperationException(
                $"Unity {target} build failed: {summary.result}; errors={summary.totalErrors}.");
        }

    }

    private static string ReadRequiredArgument(string name)
    {
        string[] args = Environment.GetCommandLineArgs();
        for (int i = 0; i < args.Length - 1; i++)
        {
            if (string.Equals(args[i], name, StringComparison.OrdinalIgnoreCase))
            {
                string value = args[i + 1];
                if (!string.IsNullOrWhiteSpace(value))
                {
                    return value;
                }
            }
        }

        throw new ArgumentException($"Missing required command-line argument {name}.");
    }
}
// The URP build preprocessor writes derived shader-prefiltering state to
// tracked assets. Record their actual bytes after preprocessing, but before
// player content is built, so the outer build can prove source provenance
// without compiling an otherwise identical second player.
internal sealed class BeesRenderSourceCheckpoint : IPreprocessBuildWithContext
{
    public int callbackOrder => int.MaxValue;

    public void OnPreprocessBuild(BuildCallbackContext context)
    {
        string[] args = Environment.GetCommandLineArgs();
        int index = Array.IndexOf(args, "-beesRenderSourceSnapshot");
        if (index < 0 || !BuildPipeline.isBuildingPlayer)
            return;
        if (index + 1 >= args.Length || !Path.IsPathRooted(args[index + 1]))
            throw new BuildFailedException("Missing absolute Bees render source checkpoint path.");
        string snapshot = args[index + 1];
        // Nested content build callbacks must not overwrite the player's
        // original pre-content checkpoint.
        if (File.Exists(snapshot))
            return;
        string[] paths =
        {
            "Assets/Settings/UniversalRP.asset",
            "Assets/UniversalRenderPipelineGlobalSettings.asset",
        };
        string[] digests = new string[paths.Length];
        using (var sha = System.Security.Cryptography.SHA256.Create())
        {
            for (int i = 0; i < paths.Length; i++)
            {
                var asset = AssetDatabase.LoadMainAssetAtPath(paths[i]);
                if (asset == null)
                    throw new BuildFailedException("Missing Bees render source: " + paths[i]);
                AssetDatabase.SaveAssetIfDirty(asset);
                digests[i] = BitConverter.ToString(sha.ComputeHash(File.ReadAllBytes(paths[i])))
                    .Replace("-", "").ToLowerInvariant();
            }
        }
        File.WriteAllLines(snapshot, digests);
    }
}
#endif
