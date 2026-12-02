using Assets.Scripts;
using Assets.Scripts.Entities;
using Assets.Scripts.Entities.Projectiles;
using Assets.Scripts.Entities.Ships.Weapons;
using Assets.Scripts.Levels;
using UnityEngine;
using static UnityEngine.GraphicsBuffer;

public class MapObject : MonoBehaviour
{
    // Static objects in the game that collide with projectiles

    public Rigidbody2D Body;
    public Collider2D Collider;
    public int Id;
    public int MaxHealth, Health;
    public SpriteRenderer SpriteRenderer;
    public Sprite[] Sprites;
    public Level Level;
    public string Name;
    public bool IsDead;
    public Projectile LastHitProjectile;

    public virtual void Setup(Level level)
    {

        Level = level;
        Id = Level.State.GetId();
        Name = $"{Name} #{Id}";
        gameObject.name = Name;
        Health = MaxHealth;

        InitializeSprite();
        //Debug.Log($"Setup {Name}");
    }

    protected virtual void InitializeSprite()
    {
        // Choose a random sprite.
        if (SpriteRenderer != null && Sprites != null && Sprites.Length > 0)
        {
            SpriteRenderer.sprite = Sprites[Utilities.RandomInt(Sprites.Length)];
        }
    }

    protected virtual void OnHealthChanged()
    {
    }

    public void OnTriggerEnter2D(Collider2D collider)
    {
        if (IsDead || !collider.CompareTag("Projectile")) return;

        Projectile projectile = collider.GetComponent<Projectile>();
        if (projectile == null || projectile.IsDead || projectile.Shooter == null ||
            projectile.Level != Level) return;

        // A blast is persistent, including when it overlaps another explosive map object.
        // Consume ordinary shots, but never terminate an explosion on first contact.
        RocketExplosion explosion = projectile as RocketExplosion;
        if (explosion != null && !explosion.TryHitMapObject(this)) return;

        LastHitProjectile = projectile;
        Health -= projectile.Power;
        OnHealthChanged();
        if (Health <= 0) Kill();
        if (explosion == null && !projectile.IsDead) projectile.KillSequence();
    }

    public virtual void Kill()
    {
        if (!IsDead)
        {
            IsDead = true;
            Level?.State?.ForgetHiveMindMapObject(this);
            Destroy(gameObject);
        }
    }

    private void OnDisable()
    {
        RemoveVisibilityOwnership();
    }

    private void OnDestroy()
    {
        RemoveVisibilityOwnership();
    }

    private void RemoveVisibilityOwnership()
    {
        Level?.State?.ForgetHiveMindMapObject(this);
        MapObjectVisibilityTracker tracker = GetComponent<MapObjectVisibilityTracker>();
        if (!System.Object.ReferenceEquals(tracker, null))
        {
            tracker.HandleOwnerUnavailable();
        }
    }

    private MapObject _mapObject;

    public override bool Equals(System.Object obj)
    {
        if (System.Object.ReferenceEquals(this, obj))
        {
            return true;
        }

        // Preserve UnityEngine.Object's destroyed-object semantics. A destroyed
        // MonoBehaviour still has a managed wrapper but must behave as null.
        if ((UnityEngine.Object)this == null || obj == null)
        {
            return false;
        }

        _mapObject = obj as MapObject;
        if ((UnityEngine.Object)_mapObject == null)
        {
            return false;
        }

        // Id 0 means the object has not been registered with a Level yet. Distinct
        // prefab/runtime instances all begin with Id 0, so comparing those by Id
        // incorrectly collapses them into one logical object before Setup assigns
        // production IDs. Until both objects are initialized, only reference
        // equality (handled above) can establish identity.
        if (Id == 0 || _mapObject.Id == 0)
        {
            return false;
        }

        return Id == _mapObject.Id;
    }

    public bool Equals(MapObject other)
    {
        if (System.Object.ReferenceEquals(this, other))
        {
            return true;
        }
        if ((UnityEngine.Object)this == null || (UnityEngine.Object)other == null)
        {
            return false;
        }
        if (Id == 0 || other.Id == 0)
        {
            return false;
        }
        return Id == other.Id;
    }

    public override int GetHashCode()
    {
        // Before Setup, use Unity's per-instance hash so separate prefab/runtime
        // objects with the default Id do not collapse in HashSet/Distinct. After
        // registration, retain the existing stable game-identity hash behavior.
        return Id == 0 ? base.GetHashCode() : Id.GetHashCode();
    }

    public static bool operator ==(MapObject a, MapObject b)
    {
        bool aIsUnityNull = System.Object.ReferenceEquals(a, null) || (UnityEngine.Object)a == null;
        bool bIsUnityNull = System.Object.ReferenceEquals(b, null) || (UnityEngine.Object)b == null;

        if (aIsUnityNull || bIsUnityNull)
        {
            return aIsUnityNull && bIsUnityNull;
        }

        if (System.Object.ReferenceEquals(a, b))
        {
            return true;
        }

        if (a.Id == 0 || b.Id == 0)
        {
            return false;
        }

        return a.Id == b.Id;
    }

    public static bool operator !=(MapObject a, MapObject b)
    {
        return !(a == b);
    }
}
