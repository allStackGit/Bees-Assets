using Assets.Scripts.Entities.Ships;
using System.Collections.Generic;
using UnityEngine;

namespace Assets.Scripts.Levels
{
    public partial class Squad
    {
        private const int FormationCompressionSteps = 20;
        private Vector2 _center;
        // Formation offsets remain in the authored frame, with +Y forward.
        // Keep the heading across repeated command updates and pooled lifecycles.
        private Vector2 _formationForward = Vector2.up;

        private Vector2 RotateFormationOffset(Vector2 offset)
        {
            Vector2 right = new Vector2(_formationForward.y, -_formationForward.x);
            return right * offset.x + _formationForward * offset.y;
        }

        private Vector2 ToFormationOffset(Vector2 offset)
        {
            Vector2 right = new Vector2(_formationForward.y, -_formationForward.x);
            return new Vector2(Vector2.Dot(offset, right), Vector2.Dot(offset, _formationForward));
        }

        public float GetFormationRadius()
        {
            float radius = 1f;
            foreach (Ship ship in GetShips())
                radius = Mathf.Max(radius, ship.OffsetFromCenter.magnitude + ship.GetSize().magnitude * .5f);
            return radius;
        }
        private bool _preserveAuthoredOffsetsOnNextSetOffsets;
        private readonly List<Ship> _mobileShipsForMovement = new List<Ship>();

        public void SetOffsets()
        {
            RefreshCompositionCommandBans();
            if (_preserveAuthoredOffsetsOnNextSetOffsets)
            {
                _preserveAuthoredOffsetsOnNextSetOffsets = false;
                return;
            }

            _center = GetCenterPoint();
            _tempShips = GetShips();
            foreach (Ship ship in _tempShips)
            {
                ship.OffsetFromCenter = ToFormationOffset(new Vector2(ship.GetX() - _center.x, ship.GetY() - _center.y));
            }
        }

        private void RefreshCompositionCommandBans()
        {
            List<Ship> ships = GetShips();
            if (ships.Count == 0)
            {
                return;
            }

            bool isDefenseless = true;
            bool hasOnlyBombers = true;
            bool hasOnlyBarges = true;
            for (int i = 0; i < ships.Count; i++)
            {
                Ship ship = ships[i];
                if (ship.Firepower != 0)
                {
                    isDefenseless = false;
                }
                if (ship.ShipType != ConfigData.ShipTypes.Striker &&
                    ship.ShipType != ConfigData.ShipTypes.YellowJacket &&
                    ship.ShipType != ConfigData.ShipTypes.FireBarge)
                {
                    hasOnlyBombers = false;
                }
                if (ship.ShipType != ConfigData.ShipTypes.Barge)
                {
                    hasOnlyBarges = false;
                }
            }

            if (isDefenseless)
            {
                BannedStrats.Add(ConfigData.CommandTypes.Aggressive);
                BannedStrats.Add(ConfigData.CommandTypes.CircleSquad);
                BannedStrats.Add(ConfigData.CommandTypes.RightSwipe);
                BannedStrats.Add(ConfigData.CommandTypes.LeftSwipe);
                BannedStrats.Add(ConfigData.CommandTypes.InAndOut);
                BannedStrats.Add(ConfigData.CommandTypes.Hold);
            }
            else if (hasOnlyBombers)
            {
                BannedStrats.Remove(ConfigData.CommandTypes.Aggressive);
                BannedStrats.Add(ConfigData.CommandTypes.CircleSquad);
                BannedStrats.Add(ConfigData.CommandTypes.RightSwipe);
                BannedStrats.Add(ConfigData.CommandTypes.LeftSwipe);
                BannedStrats.Add(ConfigData.CommandTypes.InAndOut);
                BannedStrats.Add(ConfigData.CommandTypes.Hold);
            }
            else if (hasOnlyBarges)
            {
                BannedStrats.Remove(ConfigData.CommandTypes.Aggressive);
                BannedStrats.Add(ConfigData.CommandTypes.CircleSquad);
                BannedStrats.Add(ConfigData.CommandTypes.RightSwipe);
                BannedStrats.Add(ConfigData.CommandTypes.LeftSwipe);
                BannedStrats.Add(ConfigData.CommandTypes.InAndOut);
                BannedStrats.Remove(ConfigData.CommandTypes.Hold);
            }
            else
            {
                BannedStrats.Remove(ConfigData.CommandTypes.Aggressive);
                BannedStrats.Remove(ConfigData.CommandTypes.CircleSquad);
                BannedStrats.Remove(ConfigData.CommandTypes.RightSwipe);
                BannedStrats.Remove(ConfigData.CommandTypes.LeftSwipe);
                BannedStrats.Remove(ConfigData.CommandTypes.InAndOut);
                BannedStrats.Remove(ConfigData.CommandTypes.Hold);
            }
        }

        public bool HaveAllShipsReachedDestination()
        {
            List<Ship> ships = GetShips();
            for (int i = 0; i < ships.Count; i++)
            {
                if (!ships[i].HasReachedDestination)
                {
                    return false;
                }
            }
            return true;
        }

        public float GetSlowestShipSpeed()
        {
            List<Ship> ships = GetShips();
            if (ships.Count == 0)
            {
                return 0;
            }
            float slowestSpeed = ships[0].Speed;
            for (int i = 1; i < ships.Count; i++)
            {
                if (ships[i].Speed < slowestSpeed)
                {
                    slowestSpeed = ships[i].Speed;
                }
            }
            return slowestSpeed;
        }

        public void StopMoving()
        {
            _tempShips = GetShips();
            foreach (Ship ship in _tempShips)
            {
                if (ship.IsMobile)
                {
                    ship.StopMoving("Squad ordered to stop");
                }
            }
        }

        public void Move(Vector2 destination)
        {
            MoveInternal(destination, false);
        }

        public void MoveTracked(Vector2 destination)
        {
            MoveInternal(destination, true);
        }

        private void MoveInternal(Vector2 destination, bool trackedDestination)
        {
            if (IsSelected && Level.Stage.Menus.HasSquadActionBox)
            {
                Level.Stage.Menus.ActionBox.HighlightSelectedButtons();
            }

            _mobileShipsForMovement.Clear();
            int largestClearance = 0;
            List<Ship> ships = GetShips();
            for (int i = 0; i < ships.Count; i++)
            {
                Ship ship = ships[i];
                if (!ship.IsMobile)
                {
                    continue;
                }
                _mobileShipsForMovement.Add(ship);
                if (Level.HasObstacles)
                {
                    largestClearance = Mathf.Max(largestClearance, ship.GetClearance());
                }
            }

            Vector2 formationCenter = Level.ForceBounds(destination);
            Vector2 previousForward = _formationForward;
            Vector2 travel = formationCenter - GetCenterPoint();
            // Near arrival a tiny tracked-target update must not reverse or spin
            // the formation just because its center has overshot by a few units.
            float headingThreshold = Mathf.Max(2f, GetFormationRadius() * .25f);
            if ((!HasDestination || (formationCenter - Destination).sqrMagnitude > 0.01f) &&
                travel.sqrMagnitude > headingThreshold * headingThreshold)
                _formationForward = travel.normalized;
            float formationCompression = 1f;

            if (Level.HasObstacles && _mobileShipsForMovement.Count > 0 &&
                !TryGetFormationCompression(formationCenter, _mobileShipsForMovement, out formationCompression))
            {
                if (!Level.Pathfinder.TryFindNearestValidDestination(formationCenter, largestClearance, out formationCenter) ||
                    !TryGetFormationCompression(formationCenter, _mobileShipsForMovement, out formationCompression))
                {
                    _formationForward = previousForward;
                    return;
                }
            }

            for (int i = 0; i < _mobileShipsForMovement.Count; i++)
            {
                Ship ship = _mobileShipsForMovement[i];
                Vector2 shipDestination = Level.ForceBounds(formationCenter + RotateFormationOffset(ship.OffsetFromCenter * formationCompression));
                if (trackedDestination)
                {
                    ship.MoveToTrackedPoint(shipDestination);
                }
                else
                {
                    ship.MoveToPoint(shipDestination);
                }
            }
            Destination = formationCenter;
        }

        private bool TryGetFormationCompression(Vector2 formationCenter, List<Ship> ships, out float compression)
        {
            for (int step = 0; step <= FormationCompressionSteps; step++)
            {
                float candidateCompression = 1f - ((float)step / FormationCompressionSteps);
                bool allDestinationsValid = true;
                for (int shipIndex = 0; shipIndex < ships.Count; shipIndex++)
                {
                    Ship ship = ships[shipIndex];
                    Vector2 candidate = Level.ForceBounds(formationCenter + RotateFormationOffset(ship.OffsetFromCenter * candidateCompression));
                    if (!Level.Pathfinder.CanOccupyDestination(candidate, ship.GetClearance()))
                    {
                        allDestinationsValid = false;
                        break;
                    }
                }

                if (allDestinationsValid)
                {
                    compression = candidateCompression;
                    return true;
                }
            }

            compression = 0f;
            return false;
        }

        public void MatchSpeed(float speed = 0)
        {
            IsMatchingSpeed = true;
            SetSquadSpeed(speed > 0 ? speed : GetSlowestShipSpeed());
        }

        public void UnmatchSpeed()
        {
            _tempShips = GetShips();
            foreach (Ship ship in _tempShips)
            {
                ship.SetCurrentSpeed(ship.Speed);
            }
            IsMatchingSpeed = false;
        }

        public void SetSquadSpeed(float speed)
        {
            CurrentSpeed = speed;
            _tempShips = GetShips();
            foreach (Ship ship in _tempShips)
            {
                ship.SetCurrentSpeed(speed);
            }
        }

        public void SetChase(bool chase) => _shouldChase = chase;

        public bool IsChasing()
        {
            return HasCommand && GetCommand() != null && GetCommand().CommandType == ConfigData.CommandTypes.Aggressive && _shouldChase;
        }

        public void StopChasing()
        {
            if (HasCommand && GetCommand() != null && GetCommand().CommandType == ConfigData.CommandTypes.Aggressive)
            {
                GetCommand().SetFinalize("Stopped Chasing");
            }
            SetChase(false);
        }

        public bool ShouldChase() => _shouldChase;
    }
}
