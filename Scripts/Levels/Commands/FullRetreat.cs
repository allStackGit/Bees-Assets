using Assets.Scripts;
using Assets.Scripts.Entities.Ships;
using Assets.Scripts.Levels.Commands;
using System.Collections.Generic;
using UnityEngine;

public class FullRetreat : Command
{
    public WarpGate TargetWarpGate;
    public List<Ship> ShipsWaitingToWarp = new List<Ship>();
    private readonly HashSet<long> _shipIdsWarping = new HashSet<long>();
    private readonly List<long> _shipIdSnapshot = new List<long>();
    private readonly List<Ship> _participantShipsSnapshot = new List<Ship>();
    private readonly List<Ship> _waitingShipsSnapshot = new List<Ship>();
    private bool _waitTimerPrecedesTimeout;

    public bool NativeWaitTimerActive => _isWaitingToWarp &&
        _waitToWarpTimer.Action != null && !_waitToWarpTimer.IsCanceled;
    public bool NativeWaitTimerPrecedesTimeout => _waitTimerPrecedesTimeout;
    public ScaledTimer NativeWaitTimer => _waitToWarpTimer;
    public bool NativeIsWarpParticipant(long shipId) => _shipIdsWarping.Contains(shipId);

    public void Execute(ConfigData.ShootingStrategyTypes shootingStrategy, long commandOutcomeId, long shootingStrategyOutcomeId, WarpGate warpgate)
    {
        if (warpgate != null)
        {
            TargetWarpGate = warpgate;

            _participantShipsSnapshot.Clear();
            _participantShipsSnapshot.AddRange(GetSquad().GetShips());
            for (int i = 0; i < _participantShipsSnapshot.Count; i++)
            {
                Ship ship = _participantShipsSnapshot[i];
                if (ship.ShipType != ConfigData.ShipTypes.WarpGate)
                {
                    _shipIdsWarping.Add(ship.Id);
                    TargetWarpGate.ShipsWarpingHere.Add(ship.Id);
                    if (ship.Collider.IsTouching(TargetWarpGate.WarpCollider))
                    {
                        QueueShipForWarp(ship);
                    }
                }
            }
            if (_shipIdsWarping.Count > 0)
            {
                base.Execute(shootingStrategy, commandOutcomeId, shootingStrategyOutcomeId, true);
                if (IsDead)
                {
                    return;
                }

                TimeoutTimer.Reuse(ConfigData.StandardMaxCommandTime, Timeout);
                Level.AddTimer(TimeoutTimer);

                TargetWarpGate.ShipAnimationController.Activate();
                WaitToWarp();
                if (!IsDead)
                {
                    PrepareDamageToSendEntries(1);
                    MoveToWarpGate();
                    if (!IsDead)
                    {
                        CommandTimer.Reuse(CommandFrequency, MoveToWarpGate, true);
                        Level.AddTimer(CommandTimer);
                    }
                }
            }
            else
            {
                SetFinalize("The only ships in this squad are Warp Gates");
            }
        }
        else
        {
            SetFinalize("The warp gate doesn't exist anymore, or there were no warp gates around");
        }
    }

    public override void ClearData()
    {
        base.ClearData();
        TargetWarpGate = null;
        ShipsWaitingToWarp.Clear();
        _shipIdsWarping.Clear();
        _shipIdSnapshot.Clear();
        _participantShipsSnapshot.Clear();
        _waitingShipsSnapshot.Clear();
        _isWaitingToWarp = false;
        _waitTimerPrecedesTimeout = false;
    }

    public void QueueShipForWarp(Ship ship)
    {
        if (ship != null && !ship.IsDead && _shipIdsWarping.Contains(ship.Id) && !ShipsWaitingToWarp.Contains(ship))
        {
            ShipsWaitingToWarp.Add(ship);
        }
        WaitToWarp();
    }

    private void RemoveUnavailableWarpParticipants()
    {
        _shipIdSnapshot.Clear();
        foreach (long shipId in _shipIdsWarping)
        {
            _shipIdSnapshot.Add(shipId);
        }

        for (int i = 0; i < _shipIdSnapshot.Count; i++)
        {
            long shipId = _shipIdSnapshot[i];
            Ship ship = Level.State.GetShipById(shipId);
            if (ship == null || ship.IsDead)
            {
                _shipIdsWarping.Remove(shipId);
                if (TargetWarpGate != null)
                {
                    TargetWarpGate.ShipsWarpingHere.Remove(shipId);
                }
            }
        }

        for (int i = ShipsWaitingToWarp.Count - 1; i >= 0; i--)
        {
            Ship ship = ShipsWaitingToWarp[i];
            if (ship == null || ship.IsDead || !_shipIdsWarping.Contains(ship.Id))
            {
                ShipsWaitingToWarp.RemoveAt(i);
            }
        }
    }

    Vector2 _f_targetPosition;
    public void MoveToWarpGate()
    {
        if (!GetSquad().IsDead)
        {
            if (!TargetWarpGate.IsDead)
            {
                RemoveUnavailableWarpParticipants();
                if (_shipIdsWarping.Count == 0)
                {
                    SetFinalize("No ships remain to warp");
                    return;
                }

                _f_targetPosition = TargetWarpGate.GetPosition() + Utilities.RandomInt(6) * Vector2.one;
                List<Ship> ships = GetSquad().GetShips();
                for (int i = 0; i < ships.Count; i++)
                {
                    Ship ship = ships[i];
                    if (_shipIdsWarping.Contains(ship.Id))
                    {
                        ship.MoveToTrackedPoint(_f_targetPosition);
                    }
                }
                if (!Stage.IsTraining)
                {
                    GetSquad().Status = $"Moving to {TargetWarpGate.Name} to warp out of the level: {_f_targetPosition}";
                }
            }
            else
            {
                SetFinalize("Warp gate was destroyed");
            }
        }
    }

    private readonly ScaledTimer _waitToWarpTimer = new ScaledTimer();
    private bool _isWaitingToWarp = false;
    public void WaitToWarp()
    {
        RemoveUnavailableWarpParticipants();
        if (_shipIdsWarping.Count == 0)
        {
            if (!IsDead)
            {
                SetFinalize("No ships remain to warp");
            }
            return;
        }

        if (TargetWarpGate.ShipAnimationController.IsReadyToWarp && ShipsWaitingToWarp.Count > 0)
        {
            _isWaitingToWarp = false;
            Level.CancelTimer(_waitToWarpTimer);
            _waitingShipsSnapshot.Clear();
            _waitingShipsSnapshot.AddRange(ShipsWaitingToWarp);
            ShipsWaitingToWarp.Clear();
            for (int i = 0; i < _waitingShipsSnapshot.Count; i++)
            {
                WarpKill(_waitingShipsSnapshot[i]);
            }
        }
        else if (!_isWaitingToWarp)
        {
            _isWaitingToWarp = true;
            _waitTimerPrecedesTimeout = TimeoutTimer.Action == null || TimeoutTimer.IsCanceled;
            _waitToWarpTimer.Reuse(2, WaitToWarp, true);
            Level.AddTimer(_waitToWarpTimer);
        }
    }

    public void WarpKill(Ship ship)
    {
        if (IsDead || ship == null || !_shipIdsWarping.Contains(ship.Id))
        {
            return;
        }

        _shipIdsWarping.Remove(ship.Id);
        TargetWarpGate.ShipsWarpingHere.Remove(ship.Id);
        ShipsWaitingToWarp.Remove(ship);

        if (!ship.IsDead)
        {
            global::RlGameplayDemonstrationCapabilityCapture.Record(
                ship,
                global::RlOneVsOneAgent.WarpAction);
            if (ship.ShipType == ConfigData.ShipTypes.Striker || ship.ShipType == ConfigData.ShipTypes.Drone)
            {
                Tsv -= ship.Tsv;
            }
            if (TargetWarpGate.IsUserControlled)
            {
                TargetWarpGate.EnteringWarpGateSound.Play();
            }
            ship.EndKill();
        }

        if (!IsDead && _shipIdsWarping.Count == 0)
        {
            SetFinalize("All ships have warped or become unavailable");
        }
    }

    public void CleanupWarpGate()
    {
        if (TargetWarpGate != null && !TargetWarpGate.IsDead)
        {
            _shipIdSnapshot.Clear();
            foreach (long shipId in _shipIdsWarping)
            {
                _shipIdSnapshot.Add(shipId);
            }
            for (int i = 0; i < _shipIdSnapshot.Count; i++)
            {
                TargetWarpGate.ShipsWarpingHere.Remove(_shipIdSnapshot[i]);
            }
            _shipIdsWarping.Clear();
            ShipsWaitingToWarp.Clear();

            if (TargetWarpGate.ShipsWarpingHere.Count == 0)
            {
                TargetWarpGate.ShipAnimationController.Deactivate();
                TargetWarpGate.ShipAnimationController.UseSecondaryLoop = false;
                TargetWarpGate.ShipAnimationController.IsReadyToWarp = false;
                TargetWarpGate.ShipAnimationController.SpriteIndex = 0;
            }
        }
    }

    public override void SetFinalize(string cause)
    {
        Level.CancelTimer(_waitToWarpTimer);
        CleanupWarpGate();
        base.SetFinalize(cause);
    }
}
