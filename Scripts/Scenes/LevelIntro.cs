using Assets.Scripts;
using Assets.Scripts.UI_Components;
using System;
using System.Collections;
using UnityEngine;
using UnityEngine.SceneManagement;
using UnityEngine.UI;

namespace UIComponents
{
    public class LevelIntro : Assets.Scripts.Scenes.Scene
    {
        public CutsceneManager CutsceneManager;
        public GameObject ContinueButton, SkipButton;
        public Button ContinueButtonAction;
        public int LevelNumber;
        public int StandardDelay = 1;

        private static bool IsPointerOverControl()
        {
            var events = UnityEngine.EventSystems.EventSystem.current;
            if (events == null) return false;
            var pointer = new UnityEngine.EventSystems.PointerEventData(events) { position = Input.mousePosition };
            var hits = new System.Collections.Generic.List<UnityEngine.EventSystems.RaycastResult>();
            events.RaycastAll(pointer, hits);
            foreach (var hit in hits)
            {
                if (!(hit.module is GraphicRaycaster)) continue;
                if (hit.gameObject.name == "Modal Input Blocker" ||
                    hit.gameObject.GetComponentInParent<Selectable>() != null ||
                    UnityEngine.EventSystems.ExecuteEvents.GetEventHandler<UnityEngine.EventSystems.IPointerClickHandler>(hit.gameObject) != null)
                    return true;
            }
            return false;
        }

        protected override void FinalizeSceneWithUserData()
        {
            base.FinalizeSceneWithUserData();

            // Layer the ship ambience under the level-intro presentation. Do not change
            // the persistent music state just to add this screen-specific background cue.
            UIAudioController.Instance?.PlayLevelIntroAmbience();

            LevelNumber = ConfigData.UserProgressData.GetCurrentLevel(ConfigData.Configuration.UserSide);

            CutsceneManager.Setup(() =>
            {
                ShowContinueButton();
            });
            CampaignDialogueOverrides.Apply(CutsceneManager);

            if (ConfigData.CurrentGameMode == ConfigData.GameModes.Challenge && LevelNumber == 0)
            {
                CutsceneManager.PlayDialogueSection(CutsceneManager.StartedChallengeMode, true);

                ContinueButtonAction.onClick.AddListener(() =>
                {
                    SceneManager.LoadSceneAsync("Squad Maker", LoadSceneMode.Single);
                });
                return;
            }

            if (ConfigData.CurrentShips.GetAliveFleetShipsBySide(ConfigData.Configuration.UserSide).Count == 0)
            {
                CutsceneManager.PlayDialogueSection(CutsceneManager.LostCampaign, true);
                ContinueButtonAction.onClick.AddListener(() =>
                {
                    SceneManager.LoadSceneAsync("Main Menu", LoadSceneMode.Single);
                });
                return;
            }

            ContinueButtonAction.onClick.AddListener(Continue);

            switch (LevelNumber)
            {
                case 1:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlayDialogueSection(CutsceneManager.PlutoLines_Reinforcements.GetRange(0, 2), true);
                    }));
                    break;
                case 2:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlaySingleDialogueLine(CutsceneManager.PlutoLines_Pushback[0], true);
                    }));
                    break;
                case 3:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlaySingleDialogueLine(CutsceneManager.PlutoLines_BluerPastures[0], true);
                    }));
                    break;
                case 4:
                    if (ConfigData.HasSeenIntermission)
                    {
                        StartCoroutine(DelayStart(StandardDelay, () =>
                        {
                            CutsceneManager.PlayDialogueSection(CutsceneManager.Neptune_SeizeTheMeans.GetRange(0, 2), true);
                        }));
                    }
                    else
                    {
                        SkipButton.SetActive(true);
                        StartCoroutine(DelayStart(StandardDelay, () =>
                        {
                            CutsceneManager.PlayDialogueSection(CutsceneManager.PlutoToNeptune, true);
                        }));
                    }
                    break;
                case 5:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlayDialogueSection(CutsceneManager.Neptune_OfProduction.GetRange(0, 2), true);
                    }));
                    break;
                case 6:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlaySingleDialogueLine(CutsceneManager.Neptune_PressingForward[0], true);
                    }));
                    break;
                case 7:
                    if (ConfigData.HasSeenIntermission)
                    {
                        StartCoroutine(DelayStart(StandardDelay, () =>
                        {
                            CutsceneManager.PlayDialogueSection(CutsceneManager.Titania_Minesweeper.GetRange(0, 1), true);
                        }));
                    }
                    else
                    {
                        SkipButton.SetActive(true);
                        StartCoroutine(DelayStart(StandardDelay, () =>
                        {
                            CutsceneManager.PlayDialogueSection(CutsceneManager.NeptuneToTitania, true);
                        }));
                    }
                    break;
                case 8:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlaySingleDialogueLine(CutsceneManager.Titania_Beenoculars[0], true);
                    }));
                    break;
                case 9:
                    if (ConfigData.HasSeenIntermission)
                    {
                        StartCoroutine(DelayStart(StandardDelay, () =>
                        {
                            CutsceneManager.PlayDialogueSection(CutsceneManager.Uranus_OnTheOffensive.GetRange(0, 2), true);
                        }));
                    }
                    else
                    {
                        SkipButton.SetActive(true);
                        StartCoroutine(DelayStart(StandardDelay, () =>
                        {
                            CutsceneManager.PlayDialogueSection(
                                CampaignDialogueOverrides.BuildTitaniaToUranus(false), true);
                        }));
                    }
                    break;
                case 10:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlaySingleDialogueLine(CutsceneManager.Uranus_OnTheDefensive[0], true);
                    }));
                    break;
                case 11:
                    ConfigData.HasSeenIntermission = true;
                    StartCoroutine(DelayStart(StandardDelay, () =>
                    {
                        CutsceneManager.PlaySingleDialogueLine(CutsceneManager.Uranus_ANewThreat[0], true);
                    }));
                    break;
            }
        }

        protected override void Update()
        {
            // Scene.Update owns asynchronous settings/user-data finalization and network lifecycle.
            // Keep that lifecycle intact while layering Level Intro keyboard handling on top.
            base.Update();

            if (!IsFinalized)
            {
                return;
            }

            // DialogueManager owns Space while dialogue is on screen. Once the intro has ended and
            // its normal Continue button is visible, a fresh Space press should activate that same
            // button instead of forcing the player to switch back to the mouse.
            bool backgroundClick = Input.GetMouseButtonUp(0) && !IsPointerOverControl();
            if (ContinueButton != null && ContinueButton.activeInHierarchy &&
                ContinueButtonAction != null && ContinueButtonAction.interactable &&
                (CutsceneManager.DialogueManager == null ||
                 !CutsceneManager.DialogueManager.IsDialogueVisible) &&
                (Input.GetKeyDown(KeyCode.Space) || backgroundClick))
            {
                ContinueButtonAction.onClick.Invoke();
            }
        }

        private void OnDestroy()
        {
            UIAudioController.Instance?.StopLevelIntroAmbience();
        }

        public void ShowContinueButton()
        {
            SkipButton.SetActive(false);
            ContinueButton.SetActive(true);
        }

        public void Continue()
        {
            if (!ConfigData.HasSeenIntermission)
            {
                ConfigData.HasSeenIntermission = true;
            }
            else
            {
                ConfigData.HasSeenPreLevelIntro = true;
            }
            ConfigData.LoadLevel();
        }

        public void Skip()
        {
            CutsceneManager.HideDialogue();
            Continue();
        }

        private IEnumerator DelayStart(float delaySeconds, Action action)
        {
            yield return new WaitForSeconds(delaySeconds);
            action();
        }

        public void Back()
        {
            SceneManager.LoadSceneAsync("Main Menu", LoadSceneMode.Single);
        }
    }
}
