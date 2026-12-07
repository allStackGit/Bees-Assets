using Assets.Scripts.Levels;
using Assets.Scripts.Scenes;
using System.Collections;
using UnityEngine;

namespace Assets.Scripts.Entities
{
    /// <summary>
    /// An asteroid piece that breaks off from a larger asteroid upon destruction and doesn't interact with anything
    /// </summary>
    public class AsteroidPiece : Obstacle
    {
        public Rigidbody2D Body;
        public int Speed;
        public int HalfSeconds;
        private ScaledTimer _deathTimer = new ScaledTimer();
        private Color _originalColor;

        public bool TryCopyNativeSnapshotState(out float timerElapsed, out bool timerStartImmediate)
        {
            timerElapsed = _deathTimer.Elapsed;
            timerStartImmediate = _deathTimer.StartImmediate;
            return !IsDead && !_deathTimer.IsCanceled && _deathTimer.IsRecurring &&
                Mathf.Abs(_deathTimer.Length - 0.5f) <= 0.0001f &&
                !float.IsNaN(timerElapsed) && !float.IsInfinity(timerElapsed) &&
                timerElapsed >= 0f && HalfSeconds >= 0 && HalfSeconds <= 8 &&
                Body != null;
        }
        public override void Create(Stage stage)
        {
            if (SpriteRenderer != null)
            {
                _originalColor = SpriteRenderer.color;
            }
            base.Create(stage);
            Speed = Utilities.RandomInt(Stage.AsteroidMaxSpeed) + ConfigData.MinimumAsteroidSpeed;

        }
        public override void ClearData()
        {
            base.ClearData();
            HalfSeconds = 0;
            if (Stage != null && Stage.IsRendering && SpriteRenderer != null)
            {
                SpriteRenderer.color = _originalColor;
            }
        }
        Vector2 _randomPoint;
        public void Setup(Level level, CollisionAsteroid parent)
        {
            base.Setup(level);
            transform.parent = Level.Map.Transform;
            transform.localPosition = parent.GetPosition();
            transform.localEulerAngles = new Vector3(0, 0, Utilities.RandomInt(360));

            //Debug.Log($"Setup Asteroid {Name} with Speed: {Speed}, starting at {transform.localPosition}");
            _randomPoint = Utilities.RandomCoordinate(Level, Vector2.zero, new Vector2(Level.HalfMapWidth, Level.HalfMapHeight), Vector2.zero);
            Body.linearVelocity = Speed * -Utilities.DirectionBetweenPoints(GetPosition(), _randomPoint);
            Body.angularVelocity = parent.Body.angularVelocity;

            _deathTimer.Reuse(.5f, DeathTimer, true);
            Level.AddTimer(_deathTimer);
            Level.State.AddObstacle(this);
            //InvokeRepeating(nameof(DeathTimer), 1f, .5f);
        }
        public void DeathTimer()
        {
            if (HalfSeconds == 8)
            {
                Kill();
            }
            else
            {
                if (Stage != null && Stage.IsRendering && SpriteRenderer != null)
                {
                    SpriteRenderer.color = ConfigData.FadingAsteroidPiecesColors[HalfSeconds];
                }
                HalfSeconds++;
            }
        }

        public void Kill()
        {
            if (!IsDead)
            {
                IsDead = true;
                Level.State.RemoveObstacle(this);
                Level.CancelTimer(_deathTimer);
                Level.State.AsteroidPiecesToRelease.Add(this);
                gameObject.SetActive(false);
            }
        }
    }
}
