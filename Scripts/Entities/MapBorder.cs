using Assets.Scripts.Entities.Ships;
using System.Collections;
using UnityEngine;

namespace Assets.Scripts.Entities
{
    public class MapBorder : Obstacle
    {

        private GameObject _collidingThing;
        private CollisionAsteroid _collisionAsteroid;
        private Ship _collidingShip;
        private Barge _collidingBarge;
        private bool IsTraining => Stage != null && Stage.IsTraining;

        protected void OnTriggerExit2D(Collider2D collider)
        {
            if (collider == null)
            {
                return;
            }

            //Debug.Log($"{Name} collided");
            _collidingThing = collider.gameObject;
            //Debug.Log($"Projectile #{Id} collided with {collidingThing.name} at {Level.Updates} updates");
            if (_collidingThing.CompareTag("Obstacle"))
            {
                _collisionAsteroid = _collidingThing.GetComponent<CollisionAsteroid>() ??
                    _collidingThing.GetComponentInParent<CollisionAsteroid>();
                if (_collisionAsteroid == null)
                {
                    return;
                }

                if (_collisionAsteroid.HasEnteredMap) 
                {
                    //Debug.Log($"{_collisionAsteroid.Name} left the map border and is being killed at {_collisionAsteroid.GetPosition()}");
                    _collisionAsteroid.Kill(true);
                }
                else
                {
                    //Debug.Log($"{_collisionAsteroid.Name} entered the map border at {_collisionAsteroid.GetPosition()}");
                    _collisionAsteroid.HasEnteredMap = true;
                }


            }
        }

        protected void OnTriggerEnter2D(Collider2D collider)
        {
            if (collider == null)
            {
                return;
            }

            _collidingThing = collider.gameObject;
            if (!IsTraining)
            {
            }
            if (_collidingThing.CompareTag("Ship"))
            {
                if (!IsTraining)
                {
                }

                // Some ship prefabs expose a tagged child collider rather than putting every
                // collider on the Ship component's GameObject. Resolve through the hierarchy so a
                // valid ship collision cannot turn into a null dereference at the border.
                _collidingShip = _collidingThing.GetComponent<Ship>() ??
                    _collidingThing.GetComponentInParent<Ship>();
                if (_collidingShip == null)
                {
                    return;
                }

                // The RL policy perceives the map border as an obstacle, so when lethal static
                // obstacles are enabled the border owns confinement too. The training movement
                // guard is disabled in this mode so border contact remains an observable lethal
                // consequence instead of being silently clamped away.
                if (global::RlOneVsOneTrainingBootstrap.IsActiveFor(Stage) &&
                    global::RlOneVsOneTrainingBootstrap.OptionsFor(_collidingShip.Level).StaticObstaclesEnabled)
                {
                    _collidingShip.LogDamage(_collidingShip.Health, "map_border");
                    return;
                }

                // Scripted exits deliberately opt out of the playable-map clamp. Keep the camera
                // attached to non-interactive cutscene ships (such as Pluto I's Scout) while they
                // leave. If an override-bounds ship is still user-controllable, release the camera
                // at the edge rather than letting normal play drag it outside the map.
                if (_collidingShip.CanOverrideBounds)
                {
                    if (Stage != null && Stage.IsFollowingShip && Stage.CameraShip == _collidingShip &&
                        Stage.InputManager != null && Stage.PrimaryLevel != null &&
                        _collidingShip.Squad != null && _collidingShip.Squad.CanAcceptUserInput)
                    {
                        Stage.IsFollowingShip = false;
                        Stage.SetupCamera();
                    }
                    return;
                }

                if (_collidingShip.HasTargetDirection)
                {
                    if (!IsTraining)
                    {
                    }
                    if (_collidingShip.ShipType == ConfigData.ShipTypes.Barge)
                    {
                        _collidingBarge = (Barge)_collidingShip;
                        if (_collidingBarge.IsCharging)
                        {
                            _collidingBarge.BeginStopCharge(coroutineOwner: this);
                            return;
                        }
                    }
                    _collidingShip.StopMoving("Hit map border");
                }
            }
            else if (_collidingThing.CompareTag("Obstacle"))
            {
                _collisionAsteroid = _collidingThing.GetComponent<CollisionAsteroid>() ??
                    _collidingThing.GetComponentInParent<CollisionAsteroid>();
                if (_collisionAsteroid == null)
                {
                    return;
                }
                _collisionAsteroid.HasTouchedMapBorder = true;
                //Debug.Log($"{_collisionAsteroid.Name} has touched the map border");

            }

        }
    }
}