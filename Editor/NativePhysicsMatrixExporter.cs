#if UNITY_EDITOR
using UnityEditor;
using UnityEngine;

/// <summary>
/// Editor entry point for exporting the authoritative Physics2D matrix used by
/// the cross-platform native game and headless worker.
/// </summary>
internal static class NativePhysicsMatrixExporter
{
    [MenuItem("Bees/Native/Export Physics2D Collision Matrix")]
    private static void Export()
    {
        var artifact = NativeEditorExportPaths.ExportPhysicsMatrix();
        AssetDatabase.Refresh();
        Debug.Log("Exported authoritative native Physics2D matrix: " + artifact.file);
    }
}
#endif
