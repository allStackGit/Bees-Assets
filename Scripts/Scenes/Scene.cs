using Assets.Scripts;
using Assets.Scripts.Data;
using Assets.Scripts.Server;
using Assets.Scripts.Levels;
using Assets.Scripts.UI_Components;
using System;
using System.Collections;
using System.Collections.Generic;
using System.Linq;
using System.Security.Cryptography;
using UnityEngine;
using UnityEngine.Events;
using UnityEngine.EventSystems;

namespace Assets.Scripts.Scenes
{
    public class Scene : MonoBehaviour
    {
        public string Name = "Base Scene";
        public Camera Camera;
        public UIAudioController UIAudioController;
        public GameObject DialoguePrefab;
        public EventSystem EventSystem;
        public bool IsFinalized, WatchServerRequests, IsSocketManager, IsMainScene;
        //public List<Dialogue> Dialogues = new List<Dialogue>();
        public Dialogue NetworkDisconnection;
        public float TimeScale = 1;
        public Timer SocketTimer, AutomaticReconnectTimer, ResendTimer;
        /// <summary>
        /// The framerate that the application should try to hit. -1 Means syncing it to the monitor refresh rate.
        /// </summary>
        public int TargetFrameRate;
        public ConfigData.SceneTypes Type;

        private int _automaticReconnectAttempts;
        private bool _pausedForNetworkDisconnect;
        private bool _hasShownDeadVersionAlert;
        private bool _dedicatedTrainingSocketDisabled;
        private readonly List<ServerRequest> _resendRequests = new List<ServerRequest>();
        private int _resends;


        // Start is called before the first frame update
        protected void Start()
        {
            if (CampaignScenarioIsolation.IsActive)
            {
                enabled = false;
                return;
            }
            //Debug.Log($"Starting {Name} scene");
            ConfigData.Scenes.Add(this);

            if (!ConfigData.HasSocketManager())
            {
                IsSocketManager = true;
                IsMainScene = true;
                ConfigData.SocketManager = this;
                NetworkDisconnection = new Dialogue( DialoguePrefab, "Server disconnected!", "The game needs to be connected to the server in order to function properly.", new List<string>() { "Retry", "Exit Game" }, new List<UnityAction>() { ConfigData.RetryConnection, Exit });
                NetworkDisconnection.SetButtonWidth(1, 100);
                ConfigData.MaxThreads = Mathf.Max(1, SystemInfo.processorCount - 1);

                if (TargetFrameRate > 0)
                {
                    Application.targetFrameRate = TargetFrameRate;
                }
                else if (TargetFrameRate == -1)
                {
                    QualitySettings.vSyncCount = 1;
                }
            }
            try
            {
                if (ConfigData.TryLoadPackagedTrainingSettings())
                {
                    // Initialize the shared request stopwatch and inert socket
                    // before gameplay starts; never connect a packaged player.
                    ConfigData.Socket.DisableForDedicatedTraining();
                    _dedicatedTrainingSocketDisabled = true;
                    return;
                }
            }
            catch (Exception error)
            {
                Debug.LogError("[Bees training] Cannot load packaged settings: " + error);
                Application.Quit(1);
                enabled = false;
                return;
            }
            InvokeRepeating(nameof(LoadSettingsWhenOpen), .1f, .1f);
            SocketTimer = new Timer(.1f, ConfigData.Socket.Update);
            // Request deadlines can differ per request and the configured default is not known
            // when the first scene starts. Poll the cheap deadline check independently of either value.
            ResendTimer = new Timer(1f, CheckForResends);
            AutomaticReconnectTimer = new Timer(10f, AutomaticConnectionRetry);

            //if (WatchServerRequests)
            //{
            //    InvokeRepeating(nameof(UpdateTestVariables), 1f, 1f);
            //}



        }
        public void LoadSettingsWhenOpen()
        {
            if (ConfigData.Socket.IsOpen)
            {
                ConfigData.LoadSettings();
                CancelInvoke(nameof(LoadSettingsWhenOpen));
            }
        }
        public void Exit()
        {
            Application.Quit();
        }
        /// <summary>
        /// Finishes setting up the scene once its required startup data has loaded. Normal scenes
        /// require user data; dedicated ML-Agents training can finalize from server settings alone.
        /// </summary>
        protected virtual void FinalizeSceneWithUserData()
        {
            //Debug.Log($"Finalizing {Name} Scene");

            if (IsMainScene && ConfigData.CurrentShips == null && !CanRunWithoutServer())
            {
                ConfigData.FreePlayShips = new Ships(ConfigData.GetFleetData(), ConfigData.GetSavedSquadsData());
                ConfigData.CampaignShips = new Ships(ConfigData.GetCampaignFleetData(), ConfigData.GetCampaignSavedSquadsData());
                ConfigData.ChallengeModeShips = new Ships(ConfigData.GetChallengeFleetData(), ConfigData.GetChallengeSavedSquadsData());
                ConfigData.CurrentShips = ConfigData.FreePlayShips;
                ReconcilePersistedIdentityCounters();

            }


            //ConfigData.Ships.ReplaceDeadSquadShips();
            UIAudioController.Instance.PlayMusic();
            ConfigData.IsLoadingUserData = false;
            IsFinalized = true;
        }

        private static int ReconcileCounterWithIds(int currentCounter, IEnumerable<long> existingIds)
        {
            long maxExistingId = existingIds?.DefaultIfEmpty(currentCounter).Max() ?? currentCounter;
            if (maxExistingId > int.MaxValue)
            {
                throw new InvalidOperationException($"Persisted ID {maxExistingId} exceeds the supported 32-bit counter range.");
            }
            return Math.Max(currentCounter, (int)maxExistingId);
        }

        /// <summary>
        /// Global fleet/squad counters and their objects are persisted in separate files.
        /// Reconcile from the loaded objects before gameplay so a stale/partial checkpoint or
        /// changed starting-fleet definition cannot reuse an existing persistent ID.
        /// </summary>
        private static void ReconcilePersistedIdentityCounters()
        {
            UserProgressData progress = ConfigData.UserProgressData;
            if (progress == null)
            {
                return;
            }

            int safeFleetId = ReconcileCounterWithIds(
                progress.FleetId,
                ConfigData.GetFleetData().GetShips()
                    .Concat(ConfigData.GetCampaignFleetData().GetShips())
                    .Concat(ConfigData.GetChallengeFleetData().GetShips())
                    .Select(ship => ship.Id));

            int safeSavedSquadId = ReconcileCounterWithIds(
                progress.SavedSquadId,
                ConfigData.GetSavedSquadsData().GetSquads()
                    .Concat(ConfigData.GetCampaignSavedSquadsData().GetSquads())
                    .Concat(ConfigData.GetChallengeSavedSquadsData().GetSquads())
                    .Select(squad => (long)squad.Id));

            if (safeFleetId == progress.FleetId && safeSavedSquadId == progress.SavedSquadId)
            {
                return;
            }

            Debug.LogWarning($"Reconciled persisted identity counters: FleetId {progress.FleetId}->{safeFleetId}, SavedSquadId {progress.SavedSquadId}->{safeSavedSquadId}.");
            progress.FleetId = safeFleetId;
            progress.SavedSquadId = safeSavedSquadId;
            progress.Save();
        }

        private void CheckForResends()
        {
            if (ConfigData.Production && !SteamWebApiAuth.IsReady)
            {
                return;
            }

            Socket socket = ConfigData.Socket;
            _resends = 0;
            _resendRequests.Clear();
            _resendRequests.AddRange(socket.StandingRequests);
            for (int i = 0; i < _resendRequests.Count; i++)
            {
                ServerRequest request = _resendRequests[i];
                if (!request.HasExceededQueueTimeout(ConfigData.Stopwatch.ElapsedMilliseconds))
                {
                    continue;
                }

                socket.StandingRequests.Remove(request);
                Debug.LogWarning($"Resending #{request.Hash}:{request.Type} because it's been waiting for more than {request.MaxTimeOnQueue}s");
                socket.SendRequest(request, true);
                _resends++;
            }
            if (_resends > 0)
            {
                Debug.LogWarning($"Resending {_resends} timed-out requests");
            }
        }

        /// <summary>
        /// Tries to reconnect to the server on a timer whenever the socket remains unopened.
        /// This covers both a previously closed connection and an initial connection attempt that
        /// fails without producing an OnClose callback.
        /// </summary>
        private void AutomaticConnectionRetry()
        {
            if (!IsSocketManager || ConfigData.Socket == null || ConfigData.Socket.KeepClosed ||
                ConfigData.Socket.IsOpen)
            {
                return;
            }

            _automaticReconnectAttempts++;
            Debug.LogWarning($"Trying to automatically reconnect to the server with {Name} (attempt {_automaticReconnectAttempts})");
            ConfigData.RetryConnection();
        }

        private bool AreOpenLevelsReconnected()
        {
            if (Type != ConfigData.SceneTypes.Stage || ConfigData.Socket == null)
            {
                return true;
            }

            return ConfigData.Socket.OpenLevels.All(level =>
                level == null || level.IsLevelConnectedToServer);
        }

        /// <summary>
        /// The dedicated ML-Agents scene needs the server only until its configuration/settings are
        /// loaded. Deliberately key this off the scene identity rather than IsActiveFor(stage): the
        /// final settings response is pumped inside Scene.Update, one frame before the startup gate
        /// can apply the Stage training flags. This prevents that frame from starting user-data
        /// requests or reconnect/disconnect handling that training does not need.
        /// </summary>
        private bool CanRunWithoutServer()
        {
            return this is Stage &&
                   global::RlOneVsOneTrainingBootstrap.IsDedicatedTrainingRuntime &&
                   ConfigData.AreAllSettingsLoaded &&
                   !ConfigData.Configuration.IsDeadVersion;
        }

        // Update is called once per frame
        protected virtual void Update()
        {
            // Pump startup/server traffic until dedicated RL has all required settings. After
            // dedicated training permanently closes the gameplay socket, there is nothing useful
            // left to dispatch from this transport.
            if (!_dedicatedTrainingSocketDisabled)
            {
                SocketTimer.Update();
            }

            bool canRunWithoutServer = CanRunWithoutServer();
            if (canRunWithoutServer && !_dedicatedTrainingSocketDisabled)
            {
                ConfigData.Socket.DisableForDedicatedTraining();
                _dedicatedTrainingSocketDisabled = true;
            }
            if (!canRunWithoutServer)
            {
                // Do not feed standing requests into a dead WebSocket. They remain in
                // Socket.StandingRequests and the normal resend timer resumes once a connection
                // is open again. Socket.Open first submits ReconnectLevel requests for active levels.
                if (ConfigData.Socket.IsOpen)
                {
                    ResendTimer.Update();
                }

                // Retry any socket that remains unopened, including an initial transport failure that
                // reports OnError without OnClose. Keep the disconnect UI below tied to HasClosed so
                // the normal initial connection window does not show a false disconnect dialogue.
                if (IsSocketManager && !ConfigData.Socket.IsOpen && !ConfigData.Socket.KeepClosed)
                {
                    AutomaticReconnectTimer.Update();
                }

                if (ConfigData.Socket.HasClosed && IsSocketManager)
                {
                    //Debug.Log($"Updating the AutoReconnect Timer. {AutomaticReconnectTimer.Elapsed} seconds have elapsed");

                    if (!NetworkDisconnection.IsOpen)
                    {
                        if (Type == ConfigData.SceneTypes.Stage)
                        {
                            Level primaryLevel = ((Stage)this).PrimaryLevel;
                            if (primaryLevel != null && primaryLevel.State != null)
                            {
                                _pausedForNetworkDisconnect = !primaryLevel.State.IsPaused;
                                if (_pausedForNetworkDisconnect)
                                {
                                    primaryLevel.Pause();
                                }
                            }
                            else
                            {
                                _pausedForNetworkDisconnect = false;
                            }
                        }
                        NetworkDisconnection.Show();
                    }
                }
                else if (ConfigData.Socket.IsOpen && IsSocketManager && NetworkDisconnection.IsOpen && AreOpenLevelsReconnected())
                {
                    _automaticReconnectAttempts = 0;
                    NetworkDisconnection.Hide();
                    if (Type == ConfigData.SceneTypes.Stage && _pausedForNetworkDisconnect)
                    {
                        ((Stage)this).PrimaryLevel.UnPause();
                    }
                    _pausedForNetworkDisconnect = false;
                }
            }
            else if (IsSocketManager && NetworkDisconnection != null && NetworkDisconnection.IsOpen)
            {
                // A close callback can be processed in the same socket-pump frame as the final
                // settings response. Once settings are complete, dismiss any stale disconnect UI;
                // dedicated training will not reconnect or pause because of the transport again.
                NetworkDisconnection.Hide();
                _pausedForNetworkDisconnect = false;
            }

            if (canRunWithoutServer)
            {
                // The startup gate runs before Scene.Update, but settings responses are pumped above.
                // On the response frame, wait without loading user data. On the next frame the gate
                // applies the RL flags first, after which the Stage can finalize entirely from settings.
                if (!IsFinalized && this is Stage trainingStage &&
                    global::RlOneVsOneTrainingBootstrap.IsActiveFor(trainingStage))
                {
                    try
                    {
                        FinalizeSceneWithUserData();
                    }
                    catch (Exception exception)
                    {
                        // The base finalizer marks the scene finalized before
                        // Stage finishes setup. Never run a partial training
                        // scene or bury the initiating failure in later ticks.
                        IsFinalized = false;
                        enabled = false;
                        Debug.LogError("[Bees training] Stage initialization failed: " + exception);
                        if (!Application.isEditor)
                            Application.Quit(2);
                        else
                            throw;
                        return;
                    }
                }
            }
            else if (!ConfigData.SocketManager.NetworkDisconnection.IsOpen)
            {
                // [alert] [debug]
              
                if (!IsFinalized)
                {
                    if (IsMainScene && ConfigData.AreAllSettingsLoaded && !ConfigData.IsAllUserDataLoaded)
                    {
                        if (ConfigData.Configuration.IsDeadVersion)
                        {
                            if (!_hasShownDeadVersionAlert)
                            {
                                _hasShownDeadVersionAlert = true;
                                Dialogue alert = new Dialogue(DialoguePrefab, "The game is out of date!", "Your version of the game is out of date and needs to be updated.",
                                    new List<string>() { ConfigData.Configuration.OK }, new List<UnityAction>() { Exit });
                                alert.Show();
                            }
                        }
                        else
                        {
                            //Debug.Log($"IsMainScene: {IsMainScene}, ConfigData.AreAllSettingsLoaded {ConfigData.AreAllSettingsLoaded}, !ConfigData.IsAllUserDataLoaded {!ConfigData.IsAllUserDataLoaded}");
                            ConfigData.SetupUserData();
                            ConfigData.CheckDataFiles();
                            ConfigData.SquadMakerSide = ConfigData.Configuration.SquadMakerFirstSide;
                        }
                    }
                    else if (ConfigData.AreAllSettingsLoaded && ConfigData.IsAllUserDataLoaded && !IsFinalized)
                    {

                        FinalizeSceneWithUserData();
                    }
                }
                
            }
            
        }
    }
}
