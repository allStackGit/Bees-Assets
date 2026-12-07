using System.Collections;
using UnityEngine;

namespace Assets.Scripts.Entities.Ships
{
    public class LaserBuilderControl : MonoBehaviour
    {
        public LaserBuilder LaserBuilder;
        public void Setup(LaserBuilder laserBuilder)
        {
            //Debug.Log("Called Laser Builder Control Setup");
            LaserBuilder = laserBuilder;
        }
        private void OnEnable()
        {
            if (LaserBuilder != null)
                LaserBuilder.BeginArenaChargeAnimation();
        }

        private void OnDisable()
        {
            if (LaserBuilder != null)
                LaserBuilder.CancelArenaChargeAnimation();
        }

        public void Fire()
        {
            // Owned arenas dispatch this event from their own clock.
            // The engine animation must never fire a second shot.
            if (!LaserBuilder.OwnsArenaAnimation)
                LaserBuilder.ActuallyShoot();
        }
    }
}