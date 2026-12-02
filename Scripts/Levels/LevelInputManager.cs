using System.Collections.Generic;
using System.Linq;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Scenes;
using UnityEngine;
using UnityEngine.EventSystems;

namespace Assets.Scripts.Levels
{
    public class LevelInputManager
    {
        private bool _dialogueOwnsLeftPress;
        private bool _leftMouseClicked;
        private float _leftMouseClickedTime;
        private bool _leftMouseDoubleClicked;
        private bool _rightMouseButtonUp;
        private bool _leftMouseButtonUp;
        private bool _scrollPositive;
        private bool _scrollNegative;
        private bool _leftShift;
        private bool _leftControl;
        private bool _mouseAtTopEdge;
        private bool _mouseAtBottomEdge;
        private bool _mouseAtLeftEdge;
        private bool _mouseAtRightEdge;
        private bool _isLeftMouseDragging;
        private bool _selectingPatrolArea;
        private bool _selectingGuardTarget;
        private bool _isRightMouseDownPrior;
        private bool _isRightMouseDragging;
        private bool _isDragMovementBlockedByTimer;

        private List<HotKey> _hotKeys;
        private Vector2 _mousePosition;
        private Vector2 _mouseDownPosition;
        private Vector2 _previousMousePosition;
        private Vector2 _previousDragMousePosition;
        private Ship _clickedShip = null;
        private MiningAsteroid _clickedMiningAsteroid = null;

        public Selector Selector;
        public Level Level;
        public Stage Stage;
        public const int RightClick = 1;
        public const int LeftClick = 0;
        public List<Timer> Timers = new List<Timer>();
        public List<Turret> TurretsFiringManually = new List<Turret>();
        public EventSystem EventSystem;
        public bool IsShowingRanges;
        public bool IsFiringManually;

        public LevelInputManager(Stage stage, Selector selector)
        {
            Stage = stage;
            Level = stage.PrimaryLevel;
            _mousePosition = Stage.Camera.ScreenToWorldPoint(Input.mousePosition);
            Selector = selector;
            EventSystem = Stage.EventSystem;
            LoadHotKeySettings();
        }

        private int _selectSquad_friendlySquads;
        private Squad _selectSquad_squad;
        private Vector2 _selectSquad_position;
        private int _update_i;

        public void LoadHotKeySettings()
        {
            _hotKeys = ConfigData.GetUserSettingsData().HotKeys;
            _hotKeys.ForEach((hotKey) =>
            {
                switch (hotKey.Name)
                {
                    case "Match Speed":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.MatchSpeed());
                        break;
                    case "Attack on Sight":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.AttackOnSight());
                        break;
                    case "Cease Fire":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.CeaseFire());
                        break;
                    case "Patrol":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.Patrol());
                        break;
                    case "Guard":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.Guard());
                        break;
                    case "Chase":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.Chase());
                        break;
                    case "Hold":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.Hold());
                        break;
                    case "Detonate":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.Detonate());
                        break;
                    case "Charge":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.Charge());
                        break;
                    case "Drop Beacon":
                        hotKey.SetAction(() => Stage.Menus.ActionBox.DropBeacon());
                        break;
                    case var _ when ConfigData.ShootingStrategyNames.Contains(hotKey.Name):
                        hotKey.SetAction(() => Stage.Menus.ActionBox.SetShootingStrategy(hotKey.Name));
                        break;
                    case var _ when hotKey.Name.StartsWith("Select Squad #"):
                        hotKey.SetAction(() => SelectSquadByNumber(int.Parse(hotKey.Name.Substring(hotKey.Name.Length - 1))));
                        break;
                    case "Open Menu":
                        hotKey.SetAction(() =>
                        {
                            if (_selectingGuardTarget || _selectingPatrolArea)
                            {
                                CancelTargetSelection();
                                return;
                            }
                            Stage.Menus.HandleMenuKey();
                        });
                        break;
                    case "Select Entire Fleet":
                        hotKey.SetAction(() => Level.State.SelectSquads(
                            Level.State.GetSquadsBySide(ConfigData.Configuration.UserSide)
                                .Where(squad => squad != null && squad.IsUserControlled && squad.CanAcceptUserInput).ToList()));
                        break;
                    case "Increase Game Speed":
                        hotKey.SetAction(() => Stage.Menus.StepGameSpeed(1));
                        break;
                    case "Decrease Game Speed":
                        hotKey.SetAction(() => Stage.Menus.StepGameSpeed(-1));
                        break;
                    case "Show Ranges":
                        hotKey.SetAction(() =>
                        {
                            if (!IsShowingRanges) ShowRanges();
                        });
                        hotKey.SetReleaseAction(() =>
                        {
                            if (IsShowingRanges) ShowRanges();
                        });
                        break;
                    case "Manual Fire":
                        hotKey.SetAction(() =>
                        {
                            if (!IsFiringManually) ManualFire();
                        });
                        hotKey.SetReleaseAction(() =>
                        {
                            if (IsFiringManually) ManualFire();
                        });
                        break;
                    case "Show Ranges + Manual Fire":
                        hotKey.SetAction(() =>
                        {
                            if (!IsShowingRanges) ShowRanges();
                            if (!IsFiringManually) ManualFire();
                        });
                        hotKey.SetReleaseAction(() =>
                        {
                            ConfigData.GetUserSettingsData().FindKey("Show Ranges").ManuallySetInputRelease(true);
                            ConfigData.GetUserSettingsData().FindKey("Manual Fire").ManuallySetInputRelease(true);
                            if (IsShowingRanges && !ConfigData.GetUserSettingsData().FindKey("Show Ranges").HasInput()) ShowRanges();
                            if (IsFiringManually && !ConfigData.GetUserSettingsData().FindKey("Manual Fire").HasInput()) ManualFire();
                        });
                        break;
                    case "Toggle Mini Map":
                        hotKey.SetAction(() => Stage.Menus.ToggleMiniMapDisplay());
                        break;
                    case "Move Camera Up":
                    case "Move Camera Right":
                    case "Move Camera Down":
                    case "Move Camera Left":
                        // Camera chords are evaluated together, below, rather than as
                        // mutually exclusive gameplay commands.
                        break;
                }
            });
        }

        public void ShowRanges()
        {
            if (!IsShowingRanges)
            {
                Level.State.GetSelectedSquads().ForEach(s =>
                {
                    if (!s.IsShowingRanges) s.ShowSquadRanges();
                });
                IsShowingRanges = true;
            }
            else
            {
                Level.State.GetSelectedSquads().ForEach(s =>
                {
                    if (s.IsShowingRanges) s.HideSquadRanges();
                });
                IsShowingRanges = false;
            }
        }

        public void ManualFire()
        {
            if (!IsFiringManually)
            {
                // This list represents the current manual-fire session. Do not retain turrets
                // from prior sessions or pooled/destroyed ships.
                TurretsFiringManually.Clear();
                Level.State.GetSelectedSquads().ForEach(squad =>
                {
                    squad.GetShips().ForEach(ship =>
                    {
                        ship.Turrets.ForEach(turret =>
                        {
                            turret.IsFiringManually = true;
                            TurretsFiringManually.Add(turret);
                        });
                        if (ship.ShipType == ConfigData.ShipTypes.Flagship)
                        {
                            ship.StopMoving("Flagship is manually firing");
                        }
                    });
                });
                IsFiringManually = true;
                Cursor.SetCursor(Stage.ManualFireCursor, Stage.CursorSpot, CursorMode.Auto);
            }
            else
            {
                TurretsFiringManually.ForEach(turret =>
                {
                    if (turret != null)
                    {
                        turret.IsFiringManually = false;
                    }
                });
                TurretsFiringManually.Clear();
                IsFiringManually = false;
                Cursor.SetCursor(null, Vector2.zero, CursorMode.Auto);
            }
        }

        public void SelectSquadByNumber(int squadNumber)
        {
            if (squadNumber == 0) squadNumber = 10;
            _selectSquad_friendlySquads = Level.State.OriginalSquadCounts[ConfigData.Configuration.UserSide - 1];
            if (_selectSquad_friendlySquads <= 0) return;

            squadNumber %= _selectSquad_friendlySquads;
            if (squadNumber == 0) squadNumber = _selectSquad_friendlySquads;
            _selectSquad_squad = Level.State.GetSquadByNumber(ConfigData.Configuration.UserSide, squadNumber);
            Level.State.SelectSquad(_selectSquad_squad);

            if (_selectSquad_squad != null && _selectSquad_squad.IsSelected)
            {
                _selectSquad_position = _selectSquad_squad.GetPosition();
                Stage.Camera.transform.position = new Vector3(_selectSquad_position.x, _selectSquad_position.y, -10) + Level.Get3DPosition();
                MaintainScrollBoundary();
            }
        }

        public void Update()
        {
            CheckInputs();
            CheckActions();
            ResetInputs();
            for (_update_i = Timers.Count - 1; _update_i >= 0; _update_i--)
            {
                if (Timers[_update_i].Update()) Timers.RemoveAt(_update_i);
            }
        }

        private void ResetInputs()
        {
            _rightMouseButtonUp = false;
            _leftMouseButtonUp = false;
            _scrollPositive = false;
            _scrollNegative = false;
            _leftShift = false;
            _leftControl = false;
            _mouseAtLeftEdge = false;
            _mouseAtRightEdge = false;
            _mouseAtBottomEdge = false;
            _mouseAtTopEdge = false;
            _clickedShip = null;
            _clickedMiningAsteroid = null;
        }

        private Vector2 _checkInputs_mouse;
        private Vector2 _checkInputs_edgePixels;
        private RaycastHit2D[] _hasMiningCommandInput_hits;
        private int _hasMiningCommandInput_i;
        private RaycastHit2D _hasMiningCommandInput_hit;
        private float _checkActions_mouseScrollSpeed;

        private void CheckInputs()
        {
            _previousMousePosition = _mousePosition;
            _checkInputs_mouse = Input.mousePosition;
            _mousePosition = Stage.Camera.ScreenToWorldPoint(_checkInputs_mouse);

            if (Input.GetKey(KeyCode.LeftShift)) _leftShift = true;
            else if (Input.GetKey(KeyCode.LeftControl)) _leftControl = true;

            if (Input.GetMouseButtonDown(LeftClick))
            {
                _dialogueOwnsLeftPress = Stage.CutsceneManager != null &&
                    Stage.CutsceneManager.DialogueManager != null &&
                    Stage.CutsceneManager.DialogueManager.IsDialogueVisible;
                if (_dialogueOwnsLeftPress) return;
                if (EventSystem.IsPointerOverGameObject())
                {
                    CheckForMiniMapNavigation(LeftClick);
                    return;
                }
                _leftMouseButtonUp = false;
                _mouseDownPosition = new Vector2(_mousePosition.x, _mousePosition.y);
                if (_leftMouseClicked) _leftMouseDoubleClicked = true;
                _leftMouseClicked = true;
                _leftMouseClickedTime = Time.realtimeSinceStartup;
            }
            else if (Input.GetMouseButtonUp(LeftClick))
            {
                if (_dialogueOwnsLeftPress ||
                    (Stage.CutsceneManager != null &&
                     Stage.CutsceneManager.DialogueManager != null &&
                     Stage.CutsceneManager.DialogueManager.IsDialogueVisible))
                {
                    _dialogueOwnsLeftPress = false;
                    _isLeftMouseDragging = false;
                    Selector.Deactivate();
                    return;
                }
                if (EventSystem.IsPointerOverGameObject() && !_isLeftMouseDragging) return;
                _leftMouseButtonUp = true;
            }
            else if (Input.GetMouseButtonDown(RightClick))
            {
                if (EventSystem.IsPointerOverGameObject())
                {
                    CheckForMiniMapNavigation(RightClick);
                    return;
                }
                _rightMouseButtonUp = false;
                _isRightMouseDownPrior = true;
                Timers.Add(new Timer(.25f, SetRightMouseDownLongEnoughForDragging));
            }
            else if (Input.GetMouseButtonUp(RightClick))
            {
                _isRightMouseDownPrior = false;
                _isRightMouseDragging = false;
                if (EventSystem.IsPointerOverGameObject())
                {
                    if (_selectingGuardTarget) CancelTargetSelection();
                    return;
                }
                _rightMouseButtonUp = true;
            }

            if (!EventSystem.IsPointerOverGameObject())
            {
                if (Input.GetAxis("Mouse ScrollWheel") > 0) _scrollPositive = true;
                else if (Input.GetAxis("Mouse ScrollWheel") < 0) _scrollNegative = true;
            }

            _checkInputs_edgePixels = Utilities.WorldUnitsToScreenPixels(Stage.MouseScrollDistanceFromEdge, Stage.Camera);
            if (_checkInputs_mouse.x < _checkInputs_edgePixels.x) _mouseAtLeftEdge = true;
            else if (_checkInputs_mouse.x >= ConfigData.ScreenWidth - _checkInputs_edgePixels.x) _mouseAtRightEdge = true;

            if (_checkInputs_mouse.y < _checkInputs_edgePixels.y) _mouseAtBottomEdge = true;
            else if (_checkInputs_mouse.y >= ConfigData.ScreenHeight - _checkInputs_edgePixels.y) _mouseAtTopEdge = true;

            if (Input.GetMouseButton(LeftClick))
            {
                if (_dialogueOwnsLeftPress || EventSystem.IsPointerOverGameObject()) return;
                if (Mathf.Abs(Input.GetAxis("Mouse X")) > .5f || Mathf.Abs(Input.GetAxis("Mouse Y")) > .5f) _isLeftMouseDragging = true;
            }

            if (Time.realtimeSinceStartup - _leftMouseClickedTime > .25f)
            {
                _leftMouseClicked = false;
                _leftMouseDoubleClicked = false;
            }
        }

        private void ToggleZoom()
        {
            if (Stage.Camera.orthographicSize == Level.Map.MaxZoom) Stage.Camera.orthographicSize = Stage.DefaultZoom;
            else Stage.Camera.orthographicSize = Level.Map.MaxZoom;
        }

        private void SetRightMouseDownLongEnoughForDragging()
        {
            if (_isRightMouseDownPrior) _isRightMouseDragging = true;
        }

        private bool HasDragMoveSquadsInput()
        {
            if (!_isDragMovementBlockedByTimer && !EventSystem.IsPointerOverGameObject() && _isRightMouseDragging &&
                Vector2.Distance(_previousDragMousePosition, _mousePosition) > 5)
            {
                _isDragMovementBlockedByTimer = true;
                _previousDragMousePosition = _mousePosition;
                Timers.Add(new Timer(.25f, UnblockDragMovement));
                return Input.GetMouseButton(RightClick);
            }
            return false;
        }

        private void UnblockDragMovement() => _isDragMovementBlockedByTimer = false;

        private bool HasMoveSquadsInput()
        {
            if (EventSystem.IsPointerOverGameObject()) return false;
            return Input.GetMouseButtonUp(RightClick);
        }

        private bool HasSelectingGuardShipInput() => _selectingGuardTarget && _rightMouseButtonUp && _clickedShip != null && _clickedShip.IsUserControlled;

        private bool HasAttackingShipInput()
        {
            if (_rightMouseButtonUp)
            {
                if (_clickedShip != null)
                {
                    if (!_clickedShip.IsUserControlled) return true;
                }
                else if (CheckForAttackAISquad()) return true;
            }
            return false;
        }

        private bool HasMiningCommandInput()
        {
            if (_rightMouseButtonUp)
            {
                _hasMiningCommandInput_hits = Physics2D.RaycastAll(Stage.Camera.ScreenToWorldPoint(Input.mousePosition), Vector2.zero);
                for (_hasMiningCommandInput_i = 0; _hasMiningCommandInput_i < _hasMiningCommandInput_hits.Length; _hasMiningCommandInput_i++)
                {
                    _hasMiningCommandInput_hit = _hasMiningCommandInput_hits[_hasMiningCommandInput_i];
                    if (_hasMiningCommandInput_hit.collider != null && _hasMiningCommandInput_hit.collider.CompareTag("Mining Asteroid"))
                    {
                        _clickedMiningAsteroid = _hasMiningCommandInput_hit.collider.gameObject.GetComponent<MiningAsteroid>();
                        return true;
                    }
                }
            }
            return false;
        }

        private bool HasFullRetreatCommandInput() => _rightMouseButtonUp && _clickedShip != null && _clickedShip.IsWarpGate && ConfigData.Configuration.UserSide == ConfigData.Configuration.HumanSide;
        private bool HasHealCommandInput() => _rightMouseButtonUp && _clickedShip != null && _clickedShip.IsBeehive && ConfigData.Configuration.UserSide == ConfigData.Configuration.BeeSide;
        private bool HasEitherControlKey() => Input.GetKey(KeyCode.LeftControl) || Input.GetKey(KeyCode.RightControl);

        public bool HasPauseInput()
        {
            return false;
        }

        private void CheckActions()
        {
            _checkActions_mouseScrollSpeed = Stage.ScrollSpeed * 20 * Time.deltaTime;
            foreach (HotKey hotKey in _hotKeys)
            {
                if (IsCameraHotKey(hotKey)) continue;
                if (hotKey.Name == "Open Menu" || !Level.State.IsPaused)
                    hotKey.CheckInput();
                else if (hotKey.CheckInputRelease())
                    hotKey.ReleaseAction?.Invoke();
            }
            if (HasPauseInput()) Debug.Break();

            if (!Level.State.IsPaused)
            {
                CheckClickCollision();

                if (_selectingGuardTarget && _rightMouseButtonUp)
                {
                    if (HasSelectingGuardShipInput()) SetSelectingGuard(_clickedShip);
                    else CancelTargetSelection();
                }
                else if (!_selectingGuardTarget && HasDragMoveSquadsInput()) MoveSquads(Stage.Camera.ScreenToWorldPoint(Input.mousePosition));
                else if (HasAttackingShipInput()) _clickedShip?.Clicked(RightClick);
                else if (HasFullRetreatCommandInput()) SetSquadsToFullRetreat((WarpGate)_clickedShip);
                else if (HasHealCommandInput()) SetSquadsToHeal(_clickedShip.Squad.GetShips().Where(s => s.ShipType == ConfigData.ShipTypes.Beehive).Select(b => (Beehive)b).ToList());
                else if (HasMiningCommandInput()) SetSquadsToMine(_clickedMiningAsteroid);
                else if (HasMoveSquadsInput()) MoveSquads(Stage.Camera.ScreenToWorldPoint(Input.mousePosition));
                else if (_leftMouseButtonUp)
                {
                    if (_isLeftMouseDragging && !_selectingPatrolArea) Selector.SelectShipsInBox();
                    else if (!LeftClickAction()) Selector.SelectShipsInBox();
                    _isLeftMouseDragging = false;
                    Selector.Deactivate();
                }
                if (_isLeftMouseDragging) Selector.DrawSelectionBox(_mouseDownPosition, _mousePosition);

                if (_scrollPositive)
                {
                    if (_leftShift) ScrollLeft();
                    else if (_leftControl) ScrollUp();
                    else ZoomIn();
                }
                else if (_scrollNegative)
                {
                    if (_leftShift) ScrollRight();
                    else if (_leftControl) ScrollDown();
                    else ZoomOut();
                }

                MoveCameraWithHotKeys();
                if (Stage.UseMouseScrolling || ConfigData.UserProgressData.UseMouseScrolling)
                {
                    if (_mouseAtLeftEdge) ScrollLeft(_checkActions_mouseScrollSpeed);
                    else if (_mouseAtRightEdge) ScrollRight(_checkActions_mouseScrollSpeed);
                    if (_mouseAtTopEdge) ScrollUp(_checkActions_mouseScrollSpeed);
                    else if (_mouseAtBottomEdge) ScrollDown(_checkActions_mouseScrollSpeed);
                }
            }
        }

        private static bool IsCameraHotKey(HotKey key) =>
            key.Name == "Move Camera Up" || key.Name == "Move Camera Down" ||
            key.Name == "Move Camera Left" || key.Name == "Move Camera Right";

        private void MoveCameraWithHotKeys()
        {
            if (HotKey.IsEditingTextField() || !Input.anyKey || !Application.isFocused) return;
            List<KeyCode> pressed = Utilities.GetAllKeys();
            if (pressed.Count == 0) return;

            // Combine every complete camera chord, but reject unmatched keys. Thus
            // W+A pans diagonally without turning Shift+W into a camera command.
            var consumed = new HashSet<KeyCode>();
            Vector2 direction = Vector2.zero;
            foreach (HotKey key in _hotKeys)
            {
                if (!IsCameraHotKey(key) || key.Keys.Count == 0 ||
                    !key.Keys.All(pressed.Contains)) continue;
                consumed.UnionWith(key.Keys);
                switch (key.Name)
                {
                    case "Move Camera Up": direction.y += 1; break;
                    case "Move Camera Down": direction.y -= 1; break;
                    case "Move Camera Left": direction.x -= 1; break;
                    case "Move Camera Right": direction.x += 1; break;
                }
            }
            if (direction == Vector2.zero || !pressed.All(consumed.Contains)) return;
            // Preserve the previous approximately 50 Hz keyboard-scroll rate,
            // independent of the number of pressed directions or render rate.
            Vector2 delta = direction.normalized * (Stage.ScrollSpeed * 50f * Time.unscaledDeltaTime);
            Stage.Camera.transform.position += new Vector3(delta.x, delta.y, 0);
            MaintainScrollBoundary();
        }

        public Vector2 GetMousePosition() => _mousePosition;

        public void SetPatrolAreaActive()
        {
            _selectingGuardTarget = false;
            Cursor.SetCursor(Stage.PatrolCursor, Vector2.zero, CursorMode.Auto);
            _selectingPatrolArea = true;
        }

        public void SetSelectGuardTargetActive()
        {
            _selectingPatrolArea = false;
            Cursor.SetCursor(Stage.GuardCursor, Vector2.zero, CursorMode.Auto);
            _selectingGuardTarget = true;
        }

        private void SetSelectingGuard(Ship ship)
        {
            Level.State.GetSelectedSquads().ForEach(squad => squad.UserGuard(ship.Squad));
            CancelTargetSelection();
        }

        private void CancelTargetSelection()
        {
            _selectingGuardTarget = false;
            _selectingPatrolArea = false;
            Cursor.SetCursor(IsFiringManually ? Stage.ManualFireCursor : null,
                IsFiringManually ? Stage.CursorSpot : Vector2.zero, CursorMode.Auto);
        }

        private List<Ship> _checkForSelectingSquad_ships;
        private Squad _checkForSelectingSquad_potentialSquad;
        private Vector2 _checkForSelectingSquad_levelPosition;
        private int _checkForSelectingSquad_i;
        private Ship _checkForSelectingSquad_currentShip;
        private List<Ship> _checkForAttackAISquad_ships;
        private Squad _checkForAttackAISquad_potentialSquad;
        private Vector2 _checkForAttackAISquad_levelPosition;
        private int _checkForAttackAISquad_i;
        private Ship _checkForAttackAISquad_currentShip;
        private Vector2 _moveSquads_localized;
        private List<Squad> _moveSquads_selectedSquads;
        private Vector2 _checkForSelectingPatrolArea_startingPosition;
        private Vector2 _checkForSelectingPatrolArea_endingPosition;
        private RaycastHit2D[] _checkClickCollision_hits;
        private int _checkClickCollision_i;
        private RaycastHit2D _checkClickCollision_hit;
        private Ship _checkClickCollision_ship;
        private PointerEventData _checkForMiniMapNavigation_eventData;
        private List<RaycastResult> _minimapNavigationResults;
        private int _checkForMiniMapNavigation_j;
        private RaycastResult _checkForMiniMapNavigation_hit;
        private Vector2 _minimapPoint;
        private Vector2 _viewportPoint;
        private Vector2 _viewportWorldPoint;
        private Vector2 _localizedPoint;
        private Vector2 _checkForMiniMapNavigation_half = new Vector2(.5f, .5f);

        private bool CheckForSelectingSquad()
        {
            _checkForSelectingSquad_ships = Level.State.GetShips(ConfigData.Configuration.UserSide);
            _checkForSelectingSquad_potentialSquad = null;
            _checkForSelectingSquad_levelPosition = _mousePosition - Level.GetPosition();
            for (_checkForSelectingSquad_i = 0; _checkForSelectingSquad_i < _checkForSelectingSquad_ships.Count; _checkForSelectingSquad_i++)
            {
                _checkForSelectingSquad_currentShip = _checkForSelectingSquad_ships[_checkForSelectingSquad_i];
                if (_checkForSelectingSquad_currentShip.DistanceToPoint(_checkForSelectingSquad_levelPosition) <= 5)
                {
                    _checkForSelectingSquad_potentialSquad = _checkForSelectingSquad_currentShip.Squad;
                    _clickedShip = _checkForSelectingSquad_currentShip;
                }
            }

            if (_checkForSelectingSquad_potentialSquad != null)
            {
                if (HasEitherControlKey()) Level.State.AddSelectedSquad(_checkForSelectingSquad_potentialSquad);
                else if (_leftMouseDoubleClicked) Level.State.SelectSquadsByShipType(_clickedShip.ShipType);
                else Level.State.SelectSquad(_checkForSelectingSquad_potentialSquad);
                return true;
            }
            return false;
        }

        private bool CheckForAttackAISquad()
        {
            _checkForAttackAISquad_ships = Level.State.GetShips(ConfigData.Configuration.AISide);
            _checkForAttackAISquad_potentialSquad = null;
            _checkForAttackAISquad_levelPosition = _mousePosition - Level.GetPosition();
            for (_checkForAttackAISquad_i = 0; _checkForAttackAISquad_i < _checkForAttackAISquad_ships.Count; _checkForAttackAISquad_i++)
            {
                _checkForAttackAISquad_currentShip = _checkForAttackAISquad_ships[_checkForAttackAISquad_i];
                if (_checkForAttackAISquad_currentShip.DistanceToPoint(_checkForAttackAISquad_levelPosition) <= 10)
                {
                    _checkForAttackAISquad_potentialSquad = _checkForAttackAISquad_currentShip.Squad;
                    _clickedShip = _checkForAttackAISquad_currentShip;
                }
            }
            if (_checkForAttackAISquad_potentialSquad != null)
            {
                _checkForAttackAISquad_potentialSquad.GetShips().First().Clicked(RightClick);
                return true;
            }
            return false;
        }

        private void MoveSquads(Vector2 targetPosition)
        {
            _moveSquads_selectedSquads = Level.State.GetSelectedSquads().Where(s => !s.IsLockedOn && s.CanAcceptUserInput).ToList();
            if (_moveSquads_selectedSquads.Count == 0) return;
            _moveSquads_localized = targetPosition - Level.GetPosition();
            // Exit/mission zones intentionally funnel ships into a common area.
            // Retain their original movement semantics rather than assigning
            // some squads outside the zone's trigger.
            bool moveIntoZone = _moveSquads_selectedSquads.Count > 1 &&
                Physics2D.OverlapPointAll(targetPosition).Any(hit => hit.GetComponentInParent<Zone>() != null);
            if (_moveSquads_selectedSquads.Count == 1 || moveIntoZone)
            {
                Level.RecordSimulationInput("user-move",
                    $"{string.Join(",", _moveSquads_selectedSquads.Select(squad => squad.ItemId))}|{_moveSquads_localized.x:R}|{_moveSquads_localized.y:R}");
                foreach (Squad squad in _moveSquads_selectedSquads)
                {
                    squad.FinalizeUserCommand();
                    squad.Move(_moveSquads_localized);
                }
                return;
            }
            Vector2 center = Vector2.zero;
            foreach (Squad squad in _moveSquads_selectedSquads) center += squad.GetPosition();
            center /= _moveSquads_selectedSquads.Count;
            Vector2 travel = _moveSquads_localized - center;
            Vector2 lateral = travel.sqrMagnitude > 0.01f
                ? new Vector2(travel.y, -travel.x).normalized : Vector2.right;
            Vector2 target = Level.ForceBounds(_moveSquads_localized);
            // At a map edge, arrange the group along the edge. In particular,
            // a retreat-zone click must not spread squads back into the map.
            float edge = 25f;
            if (target.x <= Level.MinX + edge || target.x >= Level.MaxX - edge)
                lateral = Vector2.up;
            else if (target.y <= Level.MinY + edge || target.y >= Level.MaxY - edge)
                lateral = Vector2.right;

            Vector2 forward = new Vector2(-lateral.y, lateral.x);
            if (Vector2.Dot(forward, travel) < 0f) forward = -forward;

            // Use compact ranks for large fleets instead of a line spanning the
            // entire battlefield. Preserve the group's relative front/back and
            // left/right ordering as much as possible to reduce crossing paths.
            const float squadGap = 2f;
            int columns = Mathf.CeilToInt(Mathf.Sqrt(_moveSquads_selectedSquads.Count));
            var frontToBack = _moveSquads_selectedSquads
                .OrderByDescending(s => Vector2.Dot(s.GetPosition(), forward))
                .ThenBy(s => s.ItemId).ToList();
            var slots = new List<(Squad squad, Vector2 offset)>(frontToBack.Count);
            float depth = 0f;
            for (int row = 0; row < frontToBack.Count; row += columns)
            {
                var rank = frontToBack.Skip(row).Take(columns)
                    .OrderBy(s => Vector2.Dot(s.GetPosition(), lateral)).ThenBy(s => s.ItemId).ToList();
                var radii = rank.Select(s => s.GetFormationRadius()).ToArray();
                float radius = radii.Max();
                float width = radii.Sum(r => r * 2f) + (rank.Count - 1) * squadGap;
                float cursor = -width * .5f;
                for (int i = 0; i < rank.Count; i++)
                {
                    Vector2 offset = lateral * (cursor + radii[i]) - forward * (depth + radius);
                    slots.Add((rank[i], offset));
                    cursor += radii[i] * 2f + squadGap;
                }
                depth += 2f * radius + squadGap;
            }
            Vector2 recenter = forward * ((depth - squadGap) * .5f);
            // Translate and, only if necessary, uniformly compress the group
            // of destinations to fit the map instead of collapsing them to an edge.
            Vector2 low = slots[0].offset + recenter;
            Vector2 high = low;
            foreach (var slot in slots)
            {
                low = Vector2.Min(low, slot.offset + recenter);
                high = Vector2.Max(high, slot.offset + recenter);
            }
            float scale = 1f;
            if (high.x > low.x) scale = Mathf.Min(scale, (Level.MaxX - Level.MinX) / (high.x - low.x));
            if (high.y > low.y) scale = Mathf.Min(scale, (Level.MaxY - Level.MinY) / (high.y - low.y));
            scale = Mathf.Clamp01(scale);
            target.x = Mathf.Clamp(target.x, Level.MinX - low.x * scale, Level.MaxX - high.x * scale);
            target.y = Mathf.Clamp(target.y, Level.MinY - low.y * scale, Level.MaxY - high.y * scale);

            foreach (var slot in slots)
            {
                Squad squad = slot.squad;
                Vector2 destination = Level.ForceBounds(target + (slot.offset + recenter) * scale);
                Level.RecordSimulationInput("user-move", $"{squad.ItemId}|{destination.x:R}|{destination.y:R}");
                squad.FinalizeUserCommand();
                squad.Move(destination);
            }
        }

        private void SetSquadsToMine(MiningAsteroid asteroid)
        {
            Vector2 destination = Stage.Camera.ScreenToWorldPoint(Input.mousePosition);
            destination -= Level.GetPosition();
            Level.State.GetSelectedSquads().ForEach(squad => squad.UserMining(asteroid, destination));
        }

        private void SetSquadsToFullRetreat(WarpGate warpGate)
        {
            Level.State.GetSelectedSquads().ForEach(squad =>
            {
                if (squad.GetShips().Any(s => s.ShipType != ConfigData.ShipTypes.WarpGate)) squad.UserFullRetreat(warpGate);
            });
        }

        private void SetSquadsToHeal(List<Beehive> beehives)
        {
            Level.State.GetSelectedSquads().ForEach(squad => squad.UserHeal(beehives));
        }

        private bool CheckForSelectingPatrolArea()
        {
            if (_selectingPatrolArea)
            {
                Level.State.GetSelectedSquads().ForEach(squad =>
                {
                    _checkForSelectingPatrolArea_startingPosition = _mouseDownPosition - Level.GetPosition();
                    _checkForSelectingPatrolArea_endingPosition = _mousePosition - Level.GetPosition();
                    squad.UserPatrol(_checkForSelectingPatrolArea_startingPosition, _checkForSelectingPatrolArea_endingPosition);
                });
                _selectingPatrolArea = false;
                Cursor.SetCursor(null, Vector2.zero, CursorMode.Auto);
                return true;
            }
            return false;
        }

        private void CheckClickCollision()
        {
            if (_leftMouseButtonUp || _rightMouseButtonUp)
            {
                _checkClickCollision_hits = Physics2D.RaycastAll(Stage.Camera.ScreenToWorldPoint(Input.mousePosition), Vector2.zero);
                for (_checkClickCollision_i = 0; _checkClickCollision_i < _checkClickCollision_hits.Length; _checkClickCollision_i++)
                {
                    _checkClickCollision_hit = _checkClickCollision_hits[_checkClickCollision_i];
                    if (_checkClickCollision_hit.collider != null)
                    {
                        if (_checkClickCollision_hit.collider.CompareTag("Ship"))
                            _clickedShip = _checkClickCollision_hit.collider.gameObject.GetComponent<Ship>();
                        else if (_checkClickCollision_hit.collider.CompareTag("Beehive Heal Collider"))
                            _clickedShip = _checkClickCollision_hit.collider.transform.parent.gameObject.GetComponent<Ship>();
                    }
                }
            }
        }

        private void CheckForMiniMapNavigation(int mouseButton)
        {
            if (!Stage.Menus.HoveringOverMiniMapButton)
            {
                _checkForMiniMapNavigation_eventData = new PointerEventData(EventSystem.current);
                _checkForMiniMapNavigation_eventData.position = new Vector2(Input.mousePosition.x, Input.mousePosition.y);
                _minimapNavigationResults = new List<RaycastResult>();
                EventSystem.RaycastAll(_checkForMiniMapNavigation_eventData, _minimapNavigationResults);

                for (_checkForMiniMapNavigation_j = 0; _checkForMiniMapNavigation_j < _minimapNavigationResults.Count; _checkForMiniMapNavigation_j++)
                {
                    _checkForMiniMapNavigation_hit = _minimapNavigationResults[_checkForMiniMapNavigation_j];
                    if (_checkForMiniMapNavigation_hit.gameObject.name == "Camera Collider")
                    {
                        _minimapPoint = _checkForMiniMapNavigation_hit.gameObject.transform.InverseTransformPoint(_checkForMiniMapNavigation_hit.screenPosition);
                        _viewportPoint = _minimapPoint + _checkForMiniMapNavigation_half;
                        _viewportWorldPoint = Stage.MiniMapCamera.ViewportToWorldPoint(_viewportPoint);
                        _localizedPoint = _viewportWorldPoint - Level.GetPosition();
                        if (mouseButton == RightClick) MoveSquads(_viewportWorldPoint);
                        else
                        {
                            Stage.Camera.transform.localPosition = new Vector3(_localizedPoint.x, _localizedPoint.y, -10);
                            MaintainScrollBoundary();
                        }
                    }
                }
            }
        }

        private bool LeftClickAction()
        {
            if (_clickedShip != null)
            {
                if (_leftMouseDoubleClicked) Level.State.SelectSquadsByShipType(_clickedShip.ShipType);
                else _clickedShip.Clicked(LeftClick, HasEitherControlKey());
                return true;
            }

            if (!CheckForSelectingSquad() && !CheckForSelectingPatrolArea()) return false;
            return true;
        }

        private Vector3 _scrollRight_position;
        private Vector3 _scrollLeft_position;
        private Vector3 _scrollUp_position;
        private Vector3 _scrollDown_position;
        private float _zoomIn_difference;
        private float _zoomOut_difference;
        private Vector3 _maintainHorizontal_position;
        private float _maintainHorizontal_camVertExtent;
        private float _maintainHorizontal_camHorzExtent;
        private Bounds _maintainHorizontal_mapBounds;
        private float _maintainHorizontal_leftBound;
        private float _maintainHorizontal_rightBound;
        private float _maintainHorizontal_camX;
        private Vector3 _maintainVertical_position;
        private float _maintainVertical_camVertExtent;
        private Bounds _maintainVertical_mapBounds;
        private float _maintainVertical_bottomBound;
        private float _maintainVertical_topBound;
        private float _maintainVertical_camY;

        private void ScrollRight(float scrollSpeed = 0)
        {
            if (scrollSpeed == 0) scrollSpeed = Stage.ScrollSpeed;
            _scrollRight_position = Stage.Camera.transform.position;
            Stage.Camera.transform.position = new Vector3(_scrollRight_position.x + scrollSpeed, _scrollRight_position.y, -10);
            MaintainScrollBoundary();
        }

        private void ScrollLeft(float scrollSpeed = 0)
        {
            if (scrollSpeed == 0) scrollSpeed = Stage.ScrollSpeed;
            _scrollLeft_position = Stage.Camera.transform.position;
            Stage.Camera.transform.position = new Vector3(_scrollLeft_position.x - scrollSpeed, _scrollLeft_position.y, -10);
            MaintainScrollBoundary();
        }

        private void ScrollUp(float scrollSpeed = 0)
        {
            if (scrollSpeed == 0) scrollSpeed = Stage.ScrollSpeed;
            _scrollUp_position = Stage.Camera.transform.position;
            Stage.Camera.transform.position = new Vector3(_scrollUp_position.x, _scrollUp_position.y + scrollSpeed, -10);
            MaintainScrollBoundary();
        }

        private void ScrollDown(float scrollSpeed = 0)
        {
            if (scrollSpeed == 0) scrollSpeed = Stage.ScrollSpeed;
            _scrollDown_position = Stage.Camera.transform.position;
            Stage.Camera.transform.position = new Vector3(_scrollDown_position.x, _scrollDown_position.y - scrollSpeed, -10);
            MaintainScrollBoundary();
        }

        private void ZoomIn()
        {
            _zoomIn_difference = -Stage.ZoomSpeed;
            if (Stage.Camera.orthographicSize + _zoomIn_difference < Level.Map.MinZoom)
            {
                _zoomIn_difference = Level.Map.MinZoom - Stage.Camera.orthographicSize;
            }
            Stage.Camera.orthographicSize += _zoomIn_difference;
            MaintainScrollBoundary();
        }

        private void ZoomOut()
        {
            _zoomOut_difference = Stage.ZoomSpeed;
            if (Stage.Camera.orthographicSize + _zoomOut_difference > Level.Map.MaxZoom)
            {
                _zoomOut_difference = Level.Map.MaxZoom - Stage.Camera.orthographicSize;
            }
            Stage.Camera.orthographicSize += _zoomOut_difference;
            MaintainScrollBoundary();
        }

        public void MaintainScrollBoundary()
        {
            if (!Stage.UnlockCamera)
            {
                MaintainHorizontalScrollBoundary(Stage.Camera);
                MaintainVerticalScrollBoundary(Stage.Camera);
            }
        }

        private void MaintainHorizontalScrollBoundary(Camera camera)
        {
            _maintainHorizontal_position = camera.transform.position;
            _maintainHorizontal_camVertExtent = camera.orthographicSize;
            _maintainHorizontal_camHorzExtent = camera.aspect * _maintainHorizontal_camVertExtent;
            _maintainHorizontal_mapBounds = Level.Map.SpriteRenderer.bounds;
            _maintainHorizontal_leftBound = _maintainHorizontal_mapBounds.min.x + _maintainHorizontal_camHorzExtent;
            _maintainHorizontal_rightBound = _maintainHorizontal_mapBounds.max.x - _maintainHorizontal_camHorzExtent;
            _maintainHorizontal_camX = Mathf.Clamp(_maintainHorizontal_position.x, _maintainHorizontal_leftBound, _maintainHorizontal_rightBound);
            camera.transform.position = new Vector3(_maintainHorizontal_camX, _maintainHorizontal_position.y, _maintainHorizontal_position.z);
        }

        private void MaintainVerticalScrollBoundary(Camera camera)
        {
            _maintainVertical_position = camera.transform.position;
            _maintainVertical_camVertExtent = camera.orthographicSize;
            _maintainVertical_mapBounds = Level.Map.SpriteRenderer.bounds;
            _maintainVertical_bottomBound = _maintainVertical_mapBounds.min.y + _maintainVertical_camVertExtent;
            _maintainVertical_topBound = _maintainVertical_mapBounds.max.y - _maintainVertical_camVertExtent;
            _maintainVertical_camY = Mathf.Clamp(_maintainVertical_position.y, _maintainVertical_bottomBound, _maintainVertical_topBound);
            camera.transform.position = new Vector3(_maintainVertical_position.x, _maintainVertical_camY, _maintainVertical_position.z);
        }
    }
}