"""Convert original Bees ship and projectile art to portable native sprite atlases.

Pillow is used only during asset preparation. The compiled game and all
native training/evaluation processes run without Python, PNG decoding or Unity.
"""

import argparse
from itertools import groupby
from pathlib import Path
import os
import re
import struct
from tempfile import NamedTemporaryFile

from PIL import Image

ROOT = Path(__file__).resolve().parents[2]

# Zero-based ConfigData.ShipTypes enum IDs, not Stage ItemIds. The Queen's
# living hull is a single large source sprite; pack() downsamples it for the
# native atlas while preserving its source pixels-per-unit scale. Crown and
# eye mounts are imported separately. HumanTarget is intentionally blank;
# it retains physical hull rendering.
SHIP_IMAGES = (
    "barge.png", "Beacon Standard.png", "beehive.png",
    "bumblebee_bowless.png", "carpenter.png", "carrier.png",
    "cruiser.png", "dreadnought.png", "drone.png", "factory.png",
    "firebarge.png", "flagship.png", "frigate.png", "gunship.png",
    "honeybee.png", "hornet.png", "leafcutter.png", "queen_nocrown.png",
    "scout.png", "striker.png", "warpgate.png", "wasp.png",
    "yellowjacket.png", None,
)

# (ShipTypes ID, animation variant, sheet, authored Unity animation clip).
# Barge: 0=wind-up, 1=active rush, 2=charge image, 3=charge rocket flares.
# WarpGate: 0=opening, 1=ready.
# Other classes use variant 0 for the source's working animation.
SHIP_ANIMATIONS = (
    (0, 0, "Parts/barge_charging.png", "Barge Charging.anim"),
    (0, 1, "Parts/barge_charge.png", "Barge Charge.anim"),
    (0, 2, "Parts/barge_charge_image.png", "Barge Charge Image.anim"),
    (0, 3, "Parts/barge_charge_flames.png", "Barge Charge Rocket Flare.anim"),
    (4, 0, "carpenter_anim.png", "Carpenter Bee Mining.anim"),
    (9, 0, "factory_anim.png", "Factory Mining.anim"),
    (20, 0, "warpgate_anim.png", "Warp Gate Opening.anim"),
    (20, 1, "warpgate_loop.png", "Warp Gate Loop.anim"),
)

# Ordinary rocket flares share BSA1 with the living ship animations.
# A clip may mount on multiple classes, so store it once at its source key.
ROCKET_FLARES = (
    (0, 4, "barge_tail.png", "Barge Rocket Flare.anim"),
    (5, 4, "carrier_tail.png", "Carrier Rocket Flare.anim"),
    (6, 4, "cruiser_tail.png", "Cruiser Rocket Flare.anim"),
    (7, 4, "dreadnought_tail.png", "Dreadnought Rocket Flare.anim"),
    (7, 5, "dreadnought_tail_smaller.png", "Dreadnought Minor Rocket Flare.anim"),
    (8, 4, "drone_tail.png", "Drone Rocket Flare.anim"),
    (9, 4, "factory_tail.png", "Factory Rocket Flare.anim"),
    (11, 4, "flagship_tail.png", "Flagship Rocket Flare.anim"),
    (12, 4, "frigate_tail.png", "Frigate Rocket Flare.anim"),
    (12, 5, "frigate_tail_smaller.png", "Frigate Minor Rocket Flare.anim"),
    (13, 4, "gunship_tail.png", "Gunship Rocket Flare.anim"),
    (18, 4, "Scout Rocket Flare.png", "Scout Rocket Flare.anim"),
    (19, 4, "striker_tail.png", "Striker Rocket Flare.anim"),
    (20, 4, "warpgate_tail.png", "Warp Gate Rocket Flare.anim"),
    (20, 5, "warpgate_tail_small.png", "Warp Gate Minor Rocket Flare.anim"),
)

# Weapon charge clips use only the sprite keys from their authored animations.
WEAPON_CHARGE_ANIMATIONS = (
    (11, 6, "Ships/Parts/Flagship_Charge_Up.png", "Ships/Animations/Flagship Laser Charging.anim"),
    (16, 6, "Projectiles/Leafcutter Shot.png", "Projectiles/Animations/Leaf Cutter Shot Form.anim"),
)

# The weapon mount art shares the ship atlas. Only the Dreadnought's
# original light cannon has a running idle clip.
WEAPON_MOUNT_VARIANT = 7
WEAPON_MOUNTS = (
    (3, "bumblebee_bow.png", None),
    (6, "cruiser_cannon.png", None),
    (7, "cannon_med_light.png", "Larger Light Cannon.anim"),
    (8, "drone_cannon.png", None),
    (11, "huge_ship_cannon.png", None),
    (12, "frigate_cannon.png", None),
    (13, "small_cannon.png", None),
    (15, "eye.gif", None),
    (21, "eye.gif", None),
)

# Queen.prefab draws its original Crown (0) and Queen Eye (1) child
# sprites above the massive source Queen hull. Their authored transforms
# are reconstructed in the common native local/LAN presentation path.
QUEEN_PART_IMAGES = ("queen_crown.png", "queen_eye.png", "eye.gif")

# Beacon.SetBeaconStatus switches to this original alternate sprite
# whenever its authored sight collider overlaps a living enemy ship.
BEACON_ENEMY_IMAGES = ("Beacon Enemy.png",)

# Immutable prefab sprites shared by local and authenticated LAN effects.
# The original Beehive Healing Cross uses a 50x50 sprite at 8 pixels/unit.
SHIP_EFFECT_IMAGES = (
    "Sprites/Ships/Parts/healing.png",
    "Prefabs/Entities/Ships/Ship Parts/Circle.png",
    "Sprites/UI/cursor1.png",
)

# The Queen Explosion prefab has four independently sorted SpriteRenderers
# with original 40-frame, 10 FPS clips and one Kill event at 4s.
QUEEN_EXPLOSION = (
    ("queen_death_body.png", "Queen Explosion Body.anim"),
    ("queen_death_crown.png", "Queen Explosion Crown.anim"),
    ("queen_death_wings_eyes.png", "Queen Explosion Wings.anim"),
    ("queen_death_rings.png", "Queen Explosion Rings.anim"),
)

# Source Map.SpriteRenderer backgrounds, in native map type order.
MAP_BACKGROUND_IMAGES = (
    "pluto 1k resize.png", "neptune.png", "titania_rough.png", "uranus.png",
    # Uranus' distinct Ring Sparkle child, behind the main planet (sort -1).
    "Uranus_ring_bg_texture.png",
)

# Exact SpriteRenderer overrides on the original four Map prefabs.
# Their fog overlay uses uniform 56/255 gray tint at m_SortingOrder 1.
# Pre-tint RGB once while importing; no RGB multiplies in the masked
# screen-pixel loop or any headless simulation.
MAP_FOG_IMAGES = (
    "pluto_fog_of_war.png", "neptune fog of war.png",
    "titania_fow.png", "uranus_fog_bg-export.png",
)

# The original CutsceneManager.Portraits registry: two authentic
# chat frames per speaker, in the stable order decoded by the native UI.
# These are only loaded by graphical campaign dialogue, never by workers.
DIALOGUE_PORTRAITS = (
    "samuel_chat.png", "tom_chat.png", "commander_chat.png",
    "oviya_chat.png", "marco_chat.png", "yoshiko_chat.png",
    "joey_chat.png", "wesley_chat.png", "alejandra_chat.png",
    "emilia_chat.png", "fritz_chat.png", "marge_chat.png",
    "barge_pilot_chat.png", "ami_chat.png",
)

# Original ShipRemains and Beehive Shrinking sheets. The tuple is keyed
# directly by ConfigData.ShipTypes; None denotes source classes without
# authored wreck art. The 20-slice clips hold their final frame until the
# source ShipRemains five-second Kill timer completes.
SHIP_REMAINS = (
    ("barge_remains.png", "Barge Remains.anim"), None,
    ("beehive_shrinking.png", "Beehive Shrinking.anim"),
    ("bumblebee_remains.png", None),
    ("carpenterbee_remains.png", None),
    ("carrier_remains.png", "Carrier Remains.anim"),
    ("cruiser_remains.png", "Cruiser Remains.anim"),
    ("dreadnought_remains.png", "Dreadnought Remains.anim"),
    ("drone_remains.png", "Drone Remains.anim"),
    ("factory_remains.png", "Factory Reamins.anim"),
    None,  # Fire Barge explodes rather than leaving a persistent corpse
    ("flagship_remains.png", "Flagship Remains.anim"),
    ("frigate_remains.png", "Frigate Remains.anim"),
    ("gunship_remains.png", "Gunship Remains.anim"),
    ("honeybee_remains.png", None),
    ("hornet_remains.png", None),
    ("leafcutter_remains.png", None),
    ("queen_remains.png", None),
    ("scout_remains.png", "Scout Remains.anim"),
    ("striker_remains.png", "Striker Remains.anim"),
    ("warpgate_remains.png", "Warp Gate Remains.anim"),
    ("wasp_remains.png", None),
    ("yellowjacket_remains.png", None),
    None,  # HumanTarget has no authored corpse
)

# Source CollisionAsteroidCatalog prefab numbers 1..28. Slot zero is
# unused, so native sprites retain the real authored asteroid identities.
ASTEROID_IMAGES = (None,) + tuple(f"Asteroid {n}.png" for n in range(1, 29))
CRACKED_ASTEROID_IMAGES = (None,) + tuple(
    f"Asteroid {n} Cracked.png" for n in range(1, 29))
MINING_ASTEROID_IMAGES = (None,
    "resource_asteroid_1_512.png", "resource_asteroid_2_512.png",
    "resource_Asteroid_yet_again.png", "resource_asteroid_yet_yet_again.png",
    "mineral_asteroid_second_to_last.png", "last_resource_asteroid.png",
)
ASTEROID_PIECE_IMAGES = (None,) + tuple(f"Piece {n}.png" for n in range(1, 19))


def pack_asteroid_pieces():
    """Keep the Stage's fragment prefab identity tied to its actual sprite."""
    prefabs = ROOT / "Prefabs/Entities/Obstacles/Collision Asteroids/Pieces"
    images = ROOT / "Sprites/Asteroids/Pieces"
    for number, name in enumerate(ASTEROID_PIECE_IMAGES[1:], 1):
        prefab = (prefabs / f"Piece {number}.prefab").read_text(encoding="utf-8-sig")
        sprite = re.search(
            r"(?:m_Sprite: \{fileID: [^,]+, guid: |"
            r"propertyPath: m_Sprite\s+value:[^\n]*\n\s+objectReference: \{fileID: [^,]+, guid: )"
            r"([0-9a-f]{32})", prefab)
        metadata = (images / name).with_suffix(".png.meta").read_text()
        image_guid = re.search(r"^guid: ([0-9a-f]{32})$", metadata, re.MULTILINE)
        if not sprite or not image_guid or sprite[1] != image_guid[1]:
            raise ValueError(f"Source asteroid piece sprite does not match prefab {number}")
    return pack(ASTEROID_PIECE_IMAGES, images, b"BFP1", False)


def pack_terrain_sprites():
    # The importer retains the original GUIDs and child transforms. The
    # sorted GUID order is shared with the native renderer's lookup table.
    import json
    source = json.loads((ROOT / "native/assets/unity-freeplay-environment.json").read_text())
    children = [child for records in source["layouts"].values() for item in records
                for child in item.get("visual_children", [])]
    guids = sorted({child["sprite_guid"] for child in children})
    if len(guids) != 21 or len(children) != 26:
        raise ValueError("Unexpected composite terrain sprite catalog")
    wanted = set(guids)
    images = {}
    sprites = ROOT / "Sprites"
    for meta in sprites.rglob("*.png.meta"):
        match = re.search(r"^guid: ([0-9a-f]{32})$", meta.read_text(), re.MULTILINE)
        if match and match[1] in wanted:
            if match[1] in images:
                raise ValueError("Duplicate terrain sprite GUID")
            images[match[1]] = str(meta.with_suffix("").relative_to(sprites))
    if set(images) != wanted:
        raise ValueError("Missing authored terrain sprite")
    return pack(tuple(images[guid] for guid in guids), sprites, b"BSS1", False)


def pack_mining_asteroids():
    # Validate the Stage's prefab order and each prefab's SpriteRenderer
    # reference before assigning native atlas numbers 1..6.
    stage = (ROOT / "Scenes/Space.unity").read_text(encoding="utf-8")
    block = re.search(r"^  MiningAsteroidPrefabs:\n((?:  - [^\n]+\n)+)", stage, re.MULTILINE)
    guids = re.findall(r"guid: ([0-9a-f]{32})", block[1]) if block else []
    directory = ROOT / "Prefabs/Entities/Obstacles/Mining Asteroids"
    prefabs = {
        re.search(r"^guid: ([0-9a-f]{32})$", meta.read_text(), re.MULTILINE)[1]:
            meta.with_suffix("")
        for meta in directory.glob("*.prefab.meta")
    }
    if len(guids) != 6 or len(prefabs) != 6:
        raise ValueError("Unexpected source mining prefab catalog")
    images = ROOT / "Sprites/Asteroids/Mining Asteroids"
    for guid, name in zip(guids, MINING_ASTEROID_IMAGES[1:], strict=True):
        prefab = prefabs.get(guid)
        sprite = re.search(r"m_Sprite: \{fileID: [^,]+, guid: ([0-9a-f]{32})",
                           prefab.read_text()) if prefab else None
        metadata = (images / name).with_suffix(".png.meta").read_text()
        image_guid = re.search(r"^guid: ([0-9a-f]{32})$", metadata, re.MULTILINE)
        if not sprite or not image_guid or sprite[1] != image_guid[1]:
            raise ValueError(f"Source mining sprite does not match {prefab}")
    return pack(MINING_ASTEROID_IMAGES, images, b"BMS1", False)

# ConfigData.ProjectileTypes. Some explosion/beam visuals require custom
# source timing or geometry; leave their authoritative collider outlines
# until those presentations can be supported without inventing physics.
PROJECTILE_IMAGES = (
    None,
    "Projectiles/Bee Small Laser Shot.png",
    "Projectiles/pill_projectile_bee.png",
    "Projectiles/Bumblebee Laser Shot.png",
    "Projectiles/flagship_bolt.png",
    "Projectiles/Frigate Rocket In Flight.png",
    "Projectiles/Human Small Laser Shot.png",
    "Projectiles/pill_projectile.png",
    "Projectiles/beam.png",
    "Projectiles/Leafcutter Shot.png",
    "Projectiles/Queen Small Laser Shot.png",
    "Projectiles/Queen Stinger Laser Shot.png",
    "Projectiles/Striker Bomb.png",
    "Projectiles/Frigate Rocket Explosion.png",
    "Projectiles/Fireship Explosion.png",
    "Objects/fire_tank_explosion.png",
)


PROJECTILE_CLIPS = (
    None,
    "Projectiles/Animations/Bee Small Laser Shot.anim",
    "Projectiles/Animations/Bee Medium Laser Shot.anim",
    "Projectiles/Animations/Bumblebee Laser Shot.anim",
    "Projectiles/Animations/Flagship Laser Shot.anim",
    "Projectiles/Animations/Frigate Rocket In Flight.anim",
    "Projectiles/Animations/Human Small Laser Shot.anim",
    "Projectiles/Animations/Human Medium Laser Shot.anim",
    "Projectiles/Animations/Laser Beam.anim",
    "Projectiles/Animations/Leaf Cutter Shot Idle.anim",
    "Projectiles/Animations/Queen Small Laser Shot.anim",
    "Projectiles/Animations/Queen Stinger Laser Shot.anim",
    "Projectiles/Animations/Striker Bomb.anim",
    "Projectiles/Animations/Frigate Rocket Explosion.anim",
    "Projectiles/Animations/Fireship Explosion.anim",
    "Objects/Fire Tank Explosion.anim",
)


def source_frames(path: Path, animation: bool, *, large_static: bool = False):
    metadata = path.with_suffix(path.suffix + ".meta").read_text(encoding="utf-8")
    source_ppu = re.search(r"^  spritePixelsToUnits: (\d+)$", metadata, re.MULTILINE)
    if source_ppu is None or not (1 <= int(source_ppu[1]) <= 65535):
        raise ValueError(f"Missing valid Unity pixels-per-unit: {path}")
    mode = re.search(r"^  spriteMode: ([12])$", metadata, re.MULTILINE)
    if mode is None:
        raise ValueError(f"Missing supported Unity sprite import mode: {path}")
    with Image.open(path) as image:
        if mode[1] == "1":
            # Unity imports the whole current texture in Single mode. The
            # legacy sprite table can still describe a pre-resize PNG.
            rects = [(0, 0, image.width, image.height)]
        else:
            rects = re.findall(
                r"^      rect:\n        serializedVersion: 2\n"
                r"        x: (\d+)\n        y: (\d+)\n"
                r"        width: (\d+)\n        height: (\d+)$",
                metadata, re.MULTILINE,
            )
            if not 1 <= len(rects) <= (64 if animation else 1):
                raise ValueError(f"Invalid Unity sprite slice count: {path}")
        boxes = []
        largest = 0
        limit = 8192 if large_static else 2048
        for rect in rects:
            x, y, width, height = map(int, rect)
            top = image.height - y - height
            if (x < 0 or top < 0 or not 1 <= width <= limit or
                    not 1 <= height <= limit or x + width > image.width or
                    top + height > image.height):
                raise ValueError(f"Out-of-range source sprite rect: {path}")
            boxes.append((x, top, x + width, top + height))
            largest = max(largest, width, height)
        # Resample each frame before retaining it. Large sheets need only
        # one decoded PNG plus the bounded output frames, even for explosions.
        ppu = int(source_ppu[1])
        divisor = 1
        if animation or large_static:
            target = 256 if animation else 2048
            while largest // divisor > target and ppu % (2 * divisor) == 0:
                divisor *= 2
            if large_static and not animation and largest // divisor > target:
                raise ValueError(f"Source sprite cannot fit the native atlas: {path}")
        frames = []
        for box in boxes:
            frame = image.crop(box)
            if frame.mode != "RGBA":
                frame = frame.convert("RGBA")
            if divisor > 1:
                frame = frame.resize((max(1, frame.width // divisor),
                                      max(1, frame.height // divisor)),
                                     Image.Resampling.BOX)
            frames.append(frame)
    return ppu // divisor, frames


def packed_pixels(data: bytearray, frame):
    for color, pixels in groupby(struct.iter_unpack("<4B", frame.tobytes())):
        count = sum(1 for _ in pixels)
        while count:
            run = min(count, 65535)
            data.extend(struct.pack("<H4B", run, *color))
            count -= run


def source_ship_color_palettes():
    """Read the original Unity recolor matching palette, not an invented tint.

    Like Utilities.GetChangablePixelsForImage, select alpha-positive pixels
    whose RGB squared distance from a ConfigData palette color is < .035².
    The native game never needs to parse C# or scan palettes per frame.
    """
    type_source = (ROOT / "Scripts/ConfigData.Types.cs").read_text(encoding="utf-8-sig")
    match = re.search(r"enum ShipTypes\s*\{([^}]+)\}", type_source, re.DOTALL)
    if match is None:
        raise ValueError("Source ConfigData.ShipTypes enumeration is missing")
    type_names = re.findall(r"^\s*([A-Za-z][A-Za-z0-9_]*)\s*,?\s*$",
                            match[1], re.MULTILINE)
    if len(type_names) != len(SHIP_IMAGES):
        raise ValueError("Ship type atlas does not match the source enumeration")
    source = (ROOT / "Scripts/ConfigData.Gameplay.cs").read_text(encoding="utf-8-sig")
    start = source.index("ChangeableShipColors =")
    end = source.index("\n        };", start)
    palette_source = source[start:end]
    entries = re.findall(
        r"\{\s*ShipTypes\.(\w+),\s*new\[\]\s*\{(.*?)\}\s*\}",
        palette_source, re.DOTALL,
    )
    palettes = {}
    for name, body in entries:
        colors = []
        for color in re.findall(r"new Color\(([^)]+)\)", body):
            values = [float(value.strip().rstrip("f"))
                      for value in color.split(",")]
            if len(values) != 4 or any(not 0 <= value <= 1 for value in values):
                raise ValueError(f"Invalid source recolor palette for {name}")
            colors.append(values[:3])
        palettes[name] = colors
    return [palettes.get(name, ()) for name in type_names]


def packed_color_mask(data: bytearray, frame, colors):
    """One source RGB match per pixel, compressed to a 1-byte mask run."""
    # Cache repeated artwork colors; multi-layer sprites often share
    # thousands of pixels of the same palette color.
    from functools import lru_cache

    @lru_cache(maxsize=16384)
    def changeable(rgb):
        red, green, blue = (value / 255.0 for value in rgb)
        return int(any(
            (red - r) ** 2 + (green - g) ** 2 + (blue - b) ** 2 < .035 ** 2
            for r, g, b in colors
        ))

    mask = (changeable(rgba[:3]) if rgba[3] else 0
            for rgba in frame.getdata())
    for color, items in groupby(mask):
        count = sum(1 for _ in items)
        while count:
            run = min(count, 65535)
            data.extend(struct.pack("<HB", run, color))
            count -= run


def pack(images, directory, magic, animated, palettes=None,
         *, large_static=False, tint_rgb=None):
    entries = [(kind, name) for kind, name in enumerate(images) if name]
    data = bytearray(struct.pack("<4sH", magic, len(entries)))
    for kind, name in entries:
        ppu, frames = source_frames(
            directory / name, animated,
            large_static=large_static or (magic == b"BSS2" and kind == 17),
        )
        if tint_rgb is not None:
            tinted = []
            for frame in frames:
                rgb = frame.convert("RGB").point(
                    lambda channel: (channel * tint_rgb + 127) // 255)
                tinted.append(Image.merge("RGBA", (*rgb.split(), frame.getchannel("A"))))
            frames = tinted
        if animated:
            data.extend(struct.pack("<BHH", kind, ppu, len(frames)))
            for frame in frames:
                data.extend(struct.pack("<HH", frame.width, frame.height))
                packed_pixels(data, frame)
        else:
            frame = frames[0]
            data.extend(struct.pack("<BHHH", kind, ppu, frame.width, frame.height))
            packed_pixels(data, frame)
            if palettes is not None:
                packed_color_mask(data, frame, palettes[kind])
    return data, len(entries)


PROJECTILE_IMPACTS = (
    (1, "Bee Small Laser Shot Explosion.png", "Bee Small Laser Shot Explosion.anim"),
    (2, "Bee Medium Laser Shot Impact Splash.png", "Bee Medium Laser Shot impact Splash.anim"),
    (3, "large_projectile_impact_24.png", "Bumblebee Laser Shot Impact.anim"),
    (4, "flagship_laser_contact_1_optimized-export.png", "Flagship Laser Shot Impact Splash.anim"),
    (6, "Human Small Laser Shot Explosion.png", "Human Small Laser Shot Explosion.anim"),
    (7, "Human Medium Laser Shot Impact Splash.png", "Human Medium Laser Shot Impact Splash.anim"),
    (9, "Leafcutter Shot.png", "Leaf Cutter Shot Explode.anim"),
    (10, "Queen Small Laser Shot Explosion.png", "Queen Small Laser Shot Explosion.anim"),
    (11, "stinger_explosion_24.png", "Queen Stinger Laser Shot Impact.anim"),
)


def pack_projectiles():
    return pack_projectile_clips([
        (kind, image, PROJECTILE_CLIPS[kind])
        for kind, image in enumerate(PROJECTILE_IMAGES) if image
    ])


def pack_projectile_impacts():
    clips = [
        (kind, f"Projectiles/{image}", f"Projectiles/Animations/{clip}")
        for kind, image, clip in PROJECTILE_IMPACTS
    ]
    # Striker Bomb Explosion.prefab uses the Tiny Explosion controller.
    clips.append((12, "Ships/Parts/Ship Explosions/Tiny Explosion.png",
                  "Ships/Parts/Animations/Tiny Explosion.anim"))
    return pack_projectile_clips(clips, one_shot=True)


def source_sprite_clip(image, clip):
    texture = ROOT / "Sprites" / image
    metadata = texture.with_suffix(".png.meta").read_text(encoding="utf-8")
    authored = (ROOT / "Sprites" / clip).read_text(encoding="utf-8")
    sprite_guid = re.search(r"^guid: ([0-9a-f]{32})$", metadata, re.MULTILINE)
    ids = re.findall(r"^      internalID: (-?\d+)$", metadata, re.MULTILINE)
    rate = re.search(r"^  m_SampleRate: (\d+)$", authored, re.MULTILINE)
    loop = re.search(r"^    m_LoopTime: ([01])$", authored, re.MULTILINE)
    duration = re.search(r"^    m_StopTime: ([\d.]+)$", authored, re.MULTILINE)
    keys = re.findall(
        r"^    - time: ([\d.]+)\n      value: \{fileID: (-?\d+), guid: ([0-9a-f]{32}), type: 3\}$",
        authored, re.MULTILINE,
    )
    ppu, frames = source_frames(texture, True)
    if (not all((sprite_guid, rate, loop, duration)) or
            len(ids) != len(frames) or len(set(ids)) != len(ids) or
            not 1 <= len(keys) <= 64 or not 1 <= int(rate[1]) <= 120):
        raise ValueError(f"Invalid source sprite animation: {clip}")
    fps = int(rate[1])
    frame_count = round(float(duration[1]) * fps)
    if (not 1 <= frame_count <= 64 or
            abs(float(duration[1]) * fps - frame_count) > 0.001):
        raise ValueError(f"Invalid source sprite duration: {clip}")
    slices = dict(zip(ids, frames, strict=True))
    keyframes = {}
    for seconds, sprite_id, guid in keys:
        index = round(float(seconds) * fps)
        if (abs(float(seconds) * fps - index) > 0.001 or
                not 0 <= index < frame_count or index in keyframes or
                guid != sprite_guid[1] or sprite_id not in slices):
            raise ValueError(f"Invalid source sprite frame {index}: {clip}")
        keyframes[index] = sprite_id
    sprite_id = keyframes.get(0)
    if sprite_id is None:
        raise ValueError(f"Source projectile clip has no opening frame: {clip}")
    ordered = []
    for index in range(frame_count):
        sprite_id = keyframes.get(index, sprite_id)
        ordered.append(slices[sprite_id])
    return ppu, fps, int(loop[1]), ordered


def pack_projectile_clips(entries, *, one_shot=False, magic=b"BPS2"):
    data = bytearray(struct.pack("<4sH", magic, len(entries)))
    for kind, image, clip in entries:
        ppu, fps, loop, frames = source_sprite_clip(image, clip)
        data.extend(struct.pack("<BHHHB", kind, ppu, len(frames), fps,
                                0 if one_shot else loop))
        for frame in frames:
            data.extend(struct.pack("<HH", frame.width, frame.height))
            packed_pixels(data, frame)
    return data, len(entries)


def pack_asteroid_plumes():
    # Enormous Asteroid Collision 1.anim references a missing source sprite
    # GUID. Preserve every clip with an intact authored image and keyframes.
    clips = [
        (1, "Small Asteroid Explosion 1"),
        (2, "Medium Asteroid Explosion 1"),
        (3, "Large Asteroid Explosion 1"),
        (4, "Huge Asteroid Explosion 1"),
    ]
    entries = [(kind, f"Asteroids/Collision Plumes/{name}.png",
                f"Asteroids/Animations/{name}.anim") for kind, name in clips]
    entries.append((5, "Asteroids/Collision Plumes/Huge Asteroid Explosion 2.png",
                    "Asteroids/Animations/250x Asteroid Explosion.anim"))
    return pack_projectile_clips(entries, one_shot=True, magic=b"BAP1")


def pack_large_asteroid_plume(kind, image, clip):
    # Keep these clips separate so the renderer loads their source-keyed
    # frames only when a collision actually uses that prefab size.
    return pack_projectile_clips(
        [(kind, f"Asteroids/Collision Plumes/{image}",
          f"Asteroids/Collision Plumes/{clip}")],
        one_shot=True, magic=b"BAP1",
    )


def pack_ship_effects():
    data, count = pack(SHIP_EFFECT_IMAGES, ROOT, b"BSS1", False)
    ppu, fps, loop, frames = source_sprite_clip("UI/commands.png", "UI/Targeting Squad.anim")
    # The shared renderer uses this authored two-frame 2 FPS loop.
    if fps != 2 or loop != 1 or len(frames) != 2:
        raise ValueError("Unexpected source attack marker clip")
    for kind, frame in enumerate(frames, start=count):
        data.extend(struct.pack("<BHHH", kind, ppu, frame.width, frame.height))
        packed_pixels(data, frame)
    count += len(frames)
    ppu, (marker,) = source_frames(
        ROOT / "Prefabs/Entities/Ships/Ship Parts/Triangle.png", False,
    )
    if any(pixel[3] and pixel[:3] != (255, 255, 255) for pixel in marker.getdata()):
        raise ValueError("The source movement marker must have a white tint mask")
    data.extend(struct.pack("<BHHH", count, ppu, marker.width, marker.height))
    packed_pixels(data, marker)
    count += 1
    struct.pack_into("<H", data, 4, count)
    return data, count


def pack_carrier_decks():
    """Exact original thirteen carrier-deck overlays, from a 7x2 PNG.

    Source Carrier.SetColor stretches each 96x112 deck to the living carrier
    sprite bounds. Do that once, during asset conversion, rather than adding
    a second resampling pass to every rendered native combat frame.
    """
    ppu, carrier_frames = source_frames(
        ROOT / "Sprites/Ships/carrier.png", False,
    )
    if len(carrier_frames) != 1:
        raise ValueError("native carrier base must contain one source sprite")
    base_size = carrier_frames[0].size
    sheet_path = ROOT / "Sprites/Ships/Parts/carrier_alts_deck.png"
    with Image.open(sheet_path) as image:
        sheet = image.convert("RGBA")
    if sheet.size != (672, 224):
        raise ValueError(f"carrier deck sheet must be 672x224: {sheet_path}")
    data = bytearray(struct.pack(
        "<4sHHHH", b"BCD1", 13, ppu, base_size[0], base_size[1],
    ))
    for index in range(13):
        x = (index % 7) * 96
        y = (index // 7) * 112
        frame = sheet.crop((x, y, x + 96, y + 112))
        if frame.size != base_size:
            frame = frame.resize(base_size, Image.Resampling.BILINEAR)
        packed_pixels(data, frame)
    return data


def pack_ship_animations(palettes):
    """Portable BSA1 animation sheets with genuine source recolor masks."""
    clips = tuple(
        (ship_type, variant, f"Ships/{name}", f"Ships/Animations/{clip}")
        for ship_type, variant, name, clip in SHIP_ANIMATIONS
    ) + tuple(
        (ship_type, variant, f"Ships/Parts/Rocket Flares/{name}", f"Ships/Animations/{clip}")
        for ship_type, variant, name, clip in ROCKET_FLARES
    ) + WEAPON_CHARGE_ANIMATIONS + tuple(
        (ship_type, WEAPON_MOUNT_VARIANT, f"Ships/Parts/{name}",
         f"Ships/Animations/{clip}" if clip else None)
        for ship_type, name, clip in WEAPON_MOUNTS
    )
    data = bytearray(struct.pack("<4sH", b"BSA1", len(clips)))
    for ship_type, variant, name, clip in clips:
        if clip is None:
            ppu, frames = source_frames(ROOT / "Sprites" / name, False)
            fps = 1
        elif variant >= 4:
            ppu, fps, _, frames = source_sprite_clip(name, clip)
        else:
            ppu, frames = source_frames(ROOT / "Sprites" / name, True)
            text = (ROOT / "Sprites" / clip).read_text(encoding="utf-8")
            match = re.search(r"^  m_SampleRate: (\d+)(?:\.0+)?$", text, re.MULTILINE)
            if match is None or not 1 <= int(match[1]) <= 120:
                raise ValueError(f"Missing native ship animation frame rate: {clip}")
            fps = int(match[1])
        if not 1 <= len(frames) <= 64:
            raise ValueError(f"Invalid native ship animation frame count: {name}")
        data.extend(struct.pack("<BBHHH", ship_type, variant, ppu, fps, len(frames)))
        for frame in frames:
            data.extend(struct.pack("<HH", frame.width, frame.height))
            packed_pixels(data, frame)
            recolor = variant < 4 or (variant == WEAPON_MOUNT_VARIANT and ship_type == 6)
            packed_color_mask(data, frame, palettes[ship_type] if recolor else ())
    return data, len(clips)


def pack_ship_remains(palettes):
    """One independently lazy-loadable BSR1 atlas of original corpse art.

    The same RGBA/mask RLE as the living sprite animation atlas preserves
    Unity frame ordering, PPU and source custom-color behavior.
    """
    if len(SHIP_REMAINS) != len(SHIP_IMAGES):
        raise ValueError("Ship remains map differs from source ShipTypes")
    entries = [(kind, spec) for kind, spec in enumerate(SHIP_REMAINS) if spec]
    data = bytearray(struct.pack("<4sH", b"BSR1", len(entries)))
    for kind, (filename, clip) in entries:
        path = ROOT / "Sprites/Ships/Parts/Remains" / filename
        ppu, frames = source_frames(path, True)
        fps = 1
        if clip:
            text = (ROOT / "Sprites/Ships/Animations" / clip).read_text(encoding="utf-8")
            match = re.search(r"^  m_SampleRate: (\d+)(?:\.0+)?$", text, re.MULTILINE)
            if match is None or not 1 <= int(match[1]) <= 120:
                raise ValueError(f"Invalid native remains clip rate: {clip}")
            fps = int(match[1])
        if not 1 <= len(frames) <= 64:
            raise ValueError(f"Invalid source ship remains frames: {filename}")
        if len(frames) > 1 and not clip:
            raise ValueError(f"Animated source ship remains need a real clip: {filename}")
        data.extend(struct.pack("<BHHH", kind, ppu, fps, len(frames)))
        for frame in frames:
            data.extend(struct.pack("<HH", frame.width, frame.height))
            packed_pixels(data, frame)
            packed_color_mask(data, frame, palettes[kind])
    return data, len(entries)


def pack_dialogue_portraits():
    # Pair both source SpriteMode.Multiple chat frames in a small, bounded
    # file independent of the large ship animation and campaign text.
    data = bytearray(struct.pack("<4sH", b"BDP1", len(DIALOGUE_PORTRAITS)))
    for speaker, filename in enumerate(DIALOGUE_PORTRAITS):
        _, frames = source_frames(
            ROOT / "Resources/Sprites/Portraits" / filename, True,
        )
        if len(frames) != 2:
            raise ValueError(f"Source portrait must have exactly two frames: {filename}")
        data.append(speaker)
        for frame in frames:
            data.extend(struct.pack("<HH", frame.width, frame.height))
            packed_pixels(data, frame)
    return data


def pack_queen_explosion():
    """Pack all Queen death layers in the existing lazy remains envelope.

    The source QueenExplosionAnimation completes after 4 seconds. Its
    parts are rendered only after a true ShipDied combat event; no gameplay
    clock, debris physics, or extra train-time state is introduced.
    """
    data = bytearray(struct.pack("<4sH", b"BSR1", len(QUEEN_EXPLOSION)))
    for layer, (filename, clip) in enumerate(QUEEN_EXPLOSION):
        path = ROOT / "Sprites/Ships/Parts/Ship Explosions" / filename
        ppu, frames = source_frames(path, True)
        text = (ROOT / "Sprites/Ships/Animations" / clip).read_text(
            encoding="utf-8",
        )
        match = re.search(r"^  m_SampleRate: (\d+)(?:\.0+)?$", text, re.MULTILINE)
        if match is None or int(match[1]) != 10 or len(frames) != 40:
            raise ValueError(f"Queen explosion must retain 40 frames at 10FPS: {clip}")
        data.extend(struct.pack("<BHHH", layer, ppu, 10, len(frames)))
        for frame in frames:
            data.extend(struct.pack("<HH", frame.width, frame.height))
            packed_pixels(data, frame)
            # Queen explosion has no source squad-recolor surface. The
            # existing remains decoder requires one bounded zero mask.
            left = frame.width * frame.height
            while left:
                run = min(left, 65535)
                data.extend(struct.pack("<HB", run, 0))
                left -= run
    return data


def write_atomic(output: Path, data: bytearray):
    output = output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    with NamedTemporaryFile(dir=output.parent, prefix=".bees-art-",
                            suffix=".tmp", delete=False) as temporary:
        pending = Path(temporary.name)
        try:
            temporary.write(data)
            temporary.flush()
            os.fsync(temporary.fileno())
        except BaseException:
            pending.unlink(missing_ok=True)
            raise
    os.replace(pending, output)
    return output


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--map-background-output", type=Path,
                        default=ROOT / "native/assets/map-backgrounds.rgba")
    parser.add_argument("--map-fog-output", type=Path,
                        default=ROOT / "native/assets/map-fog.rgba")
    parser.add_argument("--portrait-output", type=Path,
                        default=ROOT / "native/assets/dialogue-portraits.rgba")
    parser.add_argument("--ship-output", type=Path,
                        default=ROOT / "native/assets/ship-sprites.rgba")
    parser.add_argument("--beacon-output", type=Path,
                        default=ROOT / "native/assets/beacon-enemy.rgba")
    parser.add_argument("--projectile-output", type=Path,
                        default=ROOT / "native/assets/projectile-sprites.rgba")
    parser.add_argument("--projectile-impact-output", type=Path,
                        default=ROOT / "native/assets/projectile-impacts.rgba")
    parser.add_argument("--asteroid-output", type=Path,
                        default=ROOT / "native/assets/asteroid-sprites.rgba")
    parser.add_argument("--cracked-asteroid-output", type=Path,
                        default=ROOT / "native/assets/asteroid-cracked-sprites.rgba")
    parser.add_argument("--mining-asteroid-output", type=Path,
                        default=ROOT / "native/assets/mining-asteroid-sprites.rgba")
    parser.add_argument("--asteroid-piece-output", type=Path,
                        default=ROOT / "native/assets/asteroid-piece-sprites.rgba")
    parser.add_argument("--terrain-output", type=Path,
                        default=ROOT / "native/assets/terrain-sprites.rgba")
    parser.add_argument("--asteroid-plume-output", type=Path,
                        default=ROOT / "native/assets/asteroid-plumes.rgba")
    parser.add_argument("--asteroid-plume-768-output", type=Path,
                        default=ROOT / "native/assets/asteroid-plume-768.rgba")
    parser.add_argument("--asteroid-plume-1024-output", type=Path,
                        default=ROOT / "native/assets/asteroid-plume-1024.rgba")
    parser.add_argument("--animation-output", type=Path,
                        default=ROOT / "native/assets/ship-animations.rgba")
    parser.add_argument("--remains-output", type=Path,
                        default=ROOT / "native/assets/ship-remains.rgba")
    parser.add_argument("--deck-output", type=Path,
                        default=ROOT / "native/assets/carrier-decks.rgba")
    parser.add_argument("--queen-output", type=Path,
                        default=ROOT / "native/assets/queen-parts.rgba")
    parser.add_argument("--effects-output", type=Path,
                        default=ROOT / "native/assets/ship-effects.rgba")
    parser.add_argument("--queen-explosion-output", type=Path,
                        default=ROOT / "native/assets/queen-explosion.rgba")
    args = parser.parse_args()
    palettes = source_ship_color_palettes()
    ships, ship_count = pack(
        SHIP_IMAGES, ROOT / "Sprites/Ships", b"BSS2", False,
        palettes,
    )
    beacon_enemy, beacon_enemy_count = pack(
        BEACON_ENEMY_IMAGES, ROOT / "Sprites/Ships", b"BSS2",
        False, (palettes[1],),
    )
    backgrounds, background_count = pack(
        MAP_BACKGROUND_IMAGES, ROOT / "Sprites/Backgrounds", b"BSS1",
        False, large_static=True,
    )
    fog, fog_count = pack(
        MAP_FOG_IMAGES, ROOT / "Sprites/Backgrounds", b"BSS1",
        False, large_static=True, tint_rgb=56,
    )
    portrait_art = pack_dialogue_portraits()
    animations, animation_count = pack_ship_animations(palettes)
    remains, remains_count = pack_ship_remains(palettes)
    decks = pack_carrier_decks()
    queen_parts, queen_part_count = pack(
        QUEEN_PART_IMAGES, ROOT / "Sprites/Ships/Parts", b"BSS1", False,
    )
    queen_explosion = pack_queen_explosion()
    effects, effect_count = pack_ship_effects()
    projectiles, projectile_count = pack_projectiles()
    impacts, _ = pack_projectile_impacts()
    asteroids, asteroid_count = pack(
        ASTEROID_IMAGES, ROOT / "Sprites/Asteroids", b"BAS1", False,
    )
    cracked_asteroids, cracked_asteroid_count = pack(
        CRACKED_ASTEROID_IMAGES, ROOT / "Sprites/Asteroids/Cracked Asteroids", b"BAS1", False,
    )
    mining_asteroids, mining_asteroid_count = pack_mining_asteroids()
    asteroid_pieces, asteroid_piece_count = pack_asteroid_pieces()
    terrain, terrain_count = pack_terrain_sprites()
    asteroid_plumes, asteroid_plume_count = pack_asteroid_plumes()
    plume_768, _ = pack_large_asteroid_plume(6, "768-plume.png", "768 Plume.anim")
    plume_1024, _ = pack_large_asteroid_plume(7, "1024_asteroid_plume.png", "1024 Plume.anim")
    backgrounds_path = write_atomic(args.map_background_output, backgrounds)
    fog_path = write_atomic(args.map_fog_output, fog)
    portrait_path = write_atomic(args.portrait_output, portrait_art)
    ships_path = write_atomic(args.ship_output, ships)
    beacon_path = write_atomic(args.beacon_output, beacon_enemy)
    projectiles_path = write_atomic(args.projectile_output, projectiles)
    write_atomic(args.projectile_impact_output, impacts)
    asteroids_path = write_atomic(args.asteroid_output, asteroids)
    cracked_asteroids_path = write_atomic(args.cracked_asteroid_output, cracked_asteroids)
    mining_asteroids_path = write_atomic(args.mining_asteroid_output, mining_asteroids)
    asteroid_pieces_path = write_atomic(args.asteroid_piece_output, asteroid_pieces)
    terrain_path = write_atomic(args.terrain_output, terrain)
    asteroid_plumes_path = write_atomic(args.asteroid_plume_output, asteroid_plumes)
    plume_768_path = write_atomic(args.asteroid_plume_768_output, plume_768)
    plume_1024_path = write_atomic(args.asteroid_plume_1024_output, plume_1024)
    animations_path = write_atomic(args.animation_output, animations)
    remains_path = write_atomic(args.remains_output, remains)
    decks_path = write_atomic(args.deck_output, decks)
    queen_path = write_atomic(args.queen_output, queen_parts)
    effects_path = write_atomic(args.effects_output, effects)
    queen_explosion_path = write_atomic(args.queen_explosion_output, queen_explosion)
    print(f"Queen explosion: 4 original animated layers, {len(queen_explosion)} bytes at {queen_explosion_path}")
    print(f"Queen prefab parts: {queen_part_count} sprites, {len(queen_parts)} bytes at {queen_path}")
    print(f"Source visual effects: {effect_count} sprites, {len(effects)} bytes at {effects_path}")
    print(f"Beacon warning artwork: {beacon_enemy_count} source sprites, "
          f"{len(beacon_enemy)} bytes at {beacon_path}")
    print(f"Carrier deck overlays: 13 variants, {len(decks)} bytes at {decks_path}")
    print(f"Ship remains: {remains_count} classes, "
          f"{len(remains)} bytes at {remains_path}")
    print(f"Ship animations: {animation_count} clips, "
          f"{len(animations)} bytes at {animations_path}")
    print(f"Planetary backdrops: {background_count} types, "
          f"{len(backgrounds)} bytes at {backgrounds_path}")
    print(f"Original fog map overlays: {fog_count} types, "
          f"{len(fog)} bytes at {fog_path}")
    print(f"Original campaign portraits: {len(DIALOGUE_PORTRAITS)} speakers, "
          f"{len(portrait_art)} bytes at {portrait_path}")
    print(f"Ship sprites: {ship_count} types, {len(ships)} bytes at {ships_path}")
    print(f"Projectile sprites: {projectile_count} types, "
          f"{len(projectiles)} bytes at {projectiles_path}")
    print(f"Asteroid sprites: {asteroid_count} types, "
          f"{len(asteroids)} bytes at {asteroids_path}")
    print(f"Cracked asteroid sprites: {cracked_asteroid_count} types, "
          f"{len(cracked_asteroids)} bytes at {cracked_asteroids_path}")
    print(f"Mining asteroid sprites: {mining_asteroid_count} types, "
          f"{len(mining_asteroids)} bytes at {mining_asteroids_path}")
    print(f"Asteroid piece sprites: {asteroid_piece_count} types, "
          f"{len(asteroid_pieces)} bytes at {asteroid_pieces_path}")
    print(f"Terrain sprites: {terrain_count} types, {len(terrain)} bytes at {terrain_path}")
    print(f"Asteroid plume clips: {asteroid_plume_count} types, "
          f"{len(asteroid_plumes)} bytes at {asteroid_plumes_path}")
    print(f"Large asteroid plumes: {len(plume_768)} bytes at {plume_768_path}, "
          f"{len(plume_1024)} bytes at {plume_1024_path}")


if __name__ == "__main__":
    main()
