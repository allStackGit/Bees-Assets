#if UNITY_EDITOR
using System;
using UnityEditor;
using UnityEngine;

/// <summary>Editor menu entry points for exact, ordered Stage asteroid palettes.</summary>
internal static class NativeAsteroidPaletteExporter
{
    [MenuItem("Bees/Native/Export Selected Stage Asteroid Palette")]
    private static void ExportSelectedStage()
    {
        Stage stage = Selection.activeGameObject == null
            ? null : Selection.activeGameObject.GetComponent<Stage>();
        NativeEditorExportPaths.ExportStagePalette(stage, contentAddressed: false);
        AssetDatabase.Refresh();
    }

    [MenuItem("Bees/Native/Export All Active Stage Asteroid Palettes")]
    private static void ExportAllActive()
    {
        Stage[] stages = UnityEngine.Object.FindObjectsByType<Stage>(
            FindObjectsInactive.Exclude, FindObjectsSortMode.None);
        if (stages.Length == 0)
            throw new InvalidOperationException("There are no active Stages with source asteroid palettes.");
        Array.Sort(stages, (first, second) =>
            StringComparer.Ordinal.Compare(first.gameObject.name, second.gameObject.name));
        foreach (Stage stage in stages)
            NativeEditorExportPaths.ExportStagePalette(stage, contentAddressed: true);
        AssetDatabase.Refresh();
        Debug.Log("Exported physical asteroid catalogs from " + stages.Length + " active original Stages.");
    }

    [MenuItem("Bees/Native/Export Selected Stage Asteroid Palette", true)]
    private static bool CanExportSelectedStage()
    {
        return Selection.activeGameObject != null &&
            Selection.activeGameObject.GetComponent<Stage>() != null;
    }
}
#endif
