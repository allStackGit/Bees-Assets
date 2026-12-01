using Assets.Scripts.Levels;
using Newtonsoft.Json;
using Newtonsoft.Json.Linq;
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Security.Cryptography;
using System.Text;
using UnityEngine;

namespace Assets.Scripts.Data
{
    /// <summary>Copies the loaded Unity save to the native game's import format.</summary>
    internal static class NativeSaveExport
    {
        private const string ManifestName = "bees-unity-export.json";
        private static readonly Encoding Utf8 = new UTF8Encoding(false, true);

        internal static string Export()
        {
            if (!ConfigData.IsAllUserDataLoaded || ConfigData.IsLoadingUserData ||
                global::HiveMindTrainingBootstrap.IsDedicatedTrainingRuntime)
            {
                throw new InvalidOperationException("Wait for your player save to finish loading.");
            }

            var stopwatch = Stopwatch.StartNew();
            var documents = new Dictionary<string, byte[]>(StringComparer.Ordinal);
            Add(documents, ConfigData.UserProgressData, progress: true);
            Add(documents, ConfigData.GetUserSettingsData());
            Add(documents, ConfigData.GetFleetData());
            Add(documents, ConfigData.GetSavedSquadsData());
            Add(documents, ConfigData.GetLevelData());
            Add(documents, ConfigData.GetCampaignFleetData());
            Add(documents, ConfigData.GetCampaignSavedSquadsData());
            Add(documents, ConfigData.GetCampaignLevelData());
            Add(documents, ConfigData.GetChallengeFleetData());
            Add(documents, ConfigData.GetChallengeSavedSquadsData());
            Add(documents, ConfigData.GetChallengeLevelData());

            string documentsFolder = Environment.GetFolderPath(Environment.SpecialFolder.MyDocuments);
            string root = Path.Combine(
                string.IsNullOrWhiteSpace(documentsFolder) ? Application.persistentDataPath : documentsFolder,
                "Bees Unity Exports");
            Directory.CreateDirectory(root);

            string id = Guid.NewGuid().ToString("N");
            string staging = Path.Combine(root, ".pending-" + id);
            string destination = Path.Combine(root,
                DateTime.UtcNow.ToString("yyyy-MM-dd-HHmmss", CultureInfo.InvariantCulture) + "-" + id.Substring(0, 12));
            Directory.CreateDirectory(staging);

            long exportedBytes = 0;
            try
            {
                var files = new JObject();
                using (var sha256 = SHA256.Create())
                {
                    foreach (KeyValuePair<string, byte[]> document in documents)
                    {
                        Write(Path.Combine(staging, document.Key), document.Value);
                        files.Add(document.Key,
                            BitConverter.ToString(sha256.ComputeHash(document.Value)).Replace("-", "").ToLowerInvariant());
                        exportedBytes += document.Value.Length;
                    }
                }
                var manifest = new JObject
                {
                    ["schema_version"] = 1,
                    ["kind"] = "bees_unity_save_export",
                    ["files_sha256"] = files,
                };
                Write(Path.Combine(staging, ManifestName), Utf8.GetBytes(manifest.ToString(Formatting.None)));
                // One rename publishes the complete directory. Importers
                // never have to read a profile while its fleet is being written.
                Directory.Move(staging, destination);
            }
            catch
            {
                try { Directory.Delete(staging, true); }
                catch (IOException) { }
                catch (UnauthorizedAccessException) { }
                throw;
            }

            UnityEngine.Debug.Log($"Bees Unity save exported: {documents.Count} files, {exportedBytes} bytes, {stopwatch.ElapsedMilliseconds} ms.");
            return destination;
        }

        private static void Add(Dictionary<string, byte[]> documents, UserData data, bool progress = false)
        {
            if (data == null || !data.IsDataLoaded())
            {
                throw new InvalidOperationException("A player save file is still loading.");
            }
            string json = data.ToJson();
            if (progress)
            {
                json = TitaniaRouteState.AddToPlayerProgressJson(json);
            }
            JToken.Parse(json);
            documents.Add(data.GetDataFile().Name + DataFile.Extension, Utf8.GetBytes(json));
        }

        private static void Write(string path, byte[] bytes)
        {
            using (var output = new FileStream(path, FileMode.CreateNew, FileAccess.Write, FileShare.None))
            {
                output.Write(bytes, 0, bytes.Length);
                output.Flush(true);
            }
        }
    }
}
