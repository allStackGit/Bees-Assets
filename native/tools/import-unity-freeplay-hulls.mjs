#!/usr/bin/env node
// Compose stock native hulls from version-5 stats and local Unity prefabs.
// The user configuration supplies the stage's rotation multiplier at import.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { documents, property } from './unity-box-obstacle-colliders.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const read = name => fs.readFileSync(path.join(root, name), 'utf8');
const game = read('Scripts/ConfigData.Gameplay.cs');
const typeSource = read('Scripts/ConfigData.Types.cs');
const utilities = read('Scripts/Utilities.cs');
const stats = read('Bees_Ship_Stats_Reference.md');
const shipAssets = JSON.parse(read('native/assets/ship-colliders.json')).ships;
const projectileAssets = JSON.parse(read('native/assets/projectile-colliders.json')).projectiles;

function require(condition, label) {
    if (!condition) throw new Error(label);
}

function number(raw, label) {
    const value = Number(raw);
    require(raw !== undefined && raw !== '' && Number.isFinite(value), 'Invalid number: ' + label);
    return value;
}

function constant(text, name) {
    return number(new RegExp('const int ' + name + ' = (\\d+);').exec(text)?.[1], name);
}

const pixels = constant(game, 'PixelsPerUnit');
const pathScale = constant(read('Scripts/Levels/Pathfinder.cs'), 'Scale');
const minimumClearance = constant(game, 'MinimumClearance');
const sizes = new Map([...game.matchAll(
    /\{ ShipTypes\.(\w+), new Vector2Int\((\d+), (\d+)\) \}/g,
)].slice(0, shipAssets.length).map(([, name, width, height]) =>
    [name, [Number(width) / pixels, Number(height) / pixels]]));
const front = new Map([...game.matchAll(/\{ ShipTypes\.(\w+), ([\d.]+)f \}/g)]
    .map(([, name, offset]) => [name, Number(offset)]));
const faction = new Map([...utilities.matchAll(/\{ConfigData\.ShipTypes\.(\w+), ([12]) \}/g)]
    .map(([, name, side]) => [name, Number(side)]));

const enumValues = name => new RegExp('enum ' + name + '\\s*\\{([^}]+)\\}').exec(typeSource)[1]
    .split(',').map(value => value.trim()).filter(Boolean);
function nameMap(type) {
    const ids = enumValues(type);
    return new Map([...utilities.matchAll(new RegExp(
        '\\{ "([^"]+)", ConfigData\\.' + type + '\\.(\\w+) \\}', 'g',
    ))].map(([, label, member]) => [label, ids.indexOf(member)]));
}
const weaponTypes = nameMap('WeaponTypes');
const soundTypes = nameMap('WeaponSoundTypes');
const projectileTypes = nameMap('ProjectileTypes');
const enumShip = enumValues('ShipTypes');

const shipStats = new Map(), weaponStats = new Map();
for (const line of stats.split(/\r?\n/).filter(line => line.startsWith('|'))) {
    const values = line.split('|').slice(1, -1).map(value => value.trim());
    if (!shipAssets.some(ship => ship.name === values[0])) continue;
    const [name] = values;
    if (values.length === 9 && /^\d+$/.test(values[1])) {
        const [, supply, health, speed, sight] = values;
        shipStats.set(name, [supply, health, speed, sight].map(value => number(value, name)));
    } else if (values.length === 10 && values[2] !== '—') {
        const weapons = weaponStats.get(name) ?? [];
        const [, slot, weapon, range, power, rate, rotation, value, projectile, sound] = values;
        require(slot === '' || Number(slot) === weapons.length + 1, 'Noncontiguous mounts: ' + name);
        weapons.push({
            weapon, projectile, sound, range: number(range, name), power: number(power, name),
            rate: number(rate, name), rotation: number(rotation, name), value: number(value, name),
        });
        weaponStats.set(name, weapons);
    }
}
require(shipStats.size === shipAssets.length, 'Original ship stats are incomplete');

const shipRoot = path.join(root, 'Prefabs/Entities/Ships');
const partsRoot = path.join(shipRoot, 'Ship Parts');
const parts = new Map();
for (const file of fs.readdirSync(partsRoot).filter(file => file.endsWith('.prefab.meta'))) {
    const metadata = fs.readFileSync(path.join(partsRoot, file), 'utf8');
    const guid = /^guid: (\w{32})\r?$/m.exec(metadata)?.[1];
    require(guid && !parts.has(guid), 'Invalid ship part metadata: ' + file);
    parts.set(guid, file.slice(0, -5));
}
const fileId = value => /fileID: (-?\d+)/.exec(value ?? '')?.[1];
const guidOf = value => /guid: (\w{32})/.exec(value ?? '')?.[1];
const field = (doc, name) => property(doc.text, name);

function only(values, predicate, label) {
    const matches = [...values].filter(predicate);
    require(matches.length === 1, label + ' requires one source component');
    return matches[0];
}
function part(guid) {
    const name = parts.get(guid);
    require(name, 'Unknown ship part: ' + guid);
    return { name, docs: documents(name, fs.readFileSync(path.join(partsRoot, name), 'utf8')) };
}
function transformFor(docs, owner) {
    return only(docs, ([, node]) => node.kind === 'Transform' &&
        fileId(field(node, 'm_GameObject')) === owner, 'Transform');
}
function values(object, property, axes) {
    return [...axes].map(axis => number(new RegExp('(?:[{,] *)' + axis +
        ': (-?[\\d.eE+-]+)').exec(field(object, property) ?? '')?.[1], property + '.' + axis));
}

function pose(node, instance, sourceId, sourceGuid) {
    const changes = new Map();
    if (instance) {
        const entries = /^    - target: \{fileID: (-?\d+), guid: (\w{32}), type: 3\}\r?\n      propertyPath: ([^\r\n]+)\r?\n      value: ([^\r\n]*)/gm;
        for (const [, target, guid, property, raw] of instance.text.matchAll(entries)) {
            if (target === sourceId && guid === sourceGuid &&
                /^m_Local(Position|Rotation|Scale)\./.test(property)) {
                changes.set(property, raw.trim());
            }
        }
    }
    const vector = (property, axes) => values(node, property, axes).map((defaultValue, index) => {
        const key = property + '.' + axes[index];
        return changes.has(key) ? number(changes.get(key), key) : defaultValue;
    });
    const position = vector('m_LocalPosition', 'xy');
    const scale = vector('m_LocalScale', 'xy');
    const [x,y,z,w] = vector('m_LocalRotation', 'xyzw');
    require(Math.abs(x) < 1e-5 && Math.abs(y) < 1e-5 &&
        Math.abs(z*z+w*w-1) < 0.0003, 'Nonplanar stock hull transform');
    return { position, scale, angle: 2*Math.atan2(z,w) };
}
function mapPoint(transform, point) {
    const [x,y] = point.map((value, i) => value * transform.scale[i]);
    const sin = Math.sin(transform.angle), cos = Math.cos(transform.angle);
    return [transform.position[0]+x*cos-y*sin, transform.position[1]+x*sin+y*cos];
}
function instanceRoot(instance, owner) {
    const guid = guidOf(field(instance, 'm_SourcePrefab'));
    const prefab = part(guid);
    let id, transform;
    if (owner) {
        [id, transform] = transformFor(prefab.docs, owner);
    } else {
        [id, transform] = only(prefab.docs, ([, doc]) => doc.kind === 'Transform' &&
            fileId(field(doc, 'm_Father')) === '0', prefab.name + ' root');
    }
    require(fileId(field(transform, 'm_Father')) === '0', 'Expected root part mount');
    return { ...prefab, id, transform, pose: pose(transform, instance, id, guid) };
}
function circle(docs, collider, transforms, radiusOverride) {
    require(collider?.kind === 'CircleCollider2D' && field(collider, 'm_IsTrigger') === '1',
        'Stock support or targeting zone needs a trigger circle');
    const owner = docs.get(fileId(field(collider, 'm_GameObject')));
    let offset = values(collider, 'm_Offset', 'xy');
    let radius = radiusOverride ?? number(field(collider, 'm_Radius'), 'CircleCollider2D radius');
    for (const transform of transforms) {
        const [x,y] = transform.scale.map(Math.abs);
        require(Math.abs(x-y) < 1e-5 && x > 0, 'Nonuniform stock circle scale');
        offset = mapPoint(transform, offset);
        radius *= x;
    }
    return { offset, radius, layer: number(field(owner, 'm_Layer'), 'circle layer'), enabled: true };
}
function mountedCircle(mount, expectedLayerName, radius) {
    const select = (source, parentId) => [...source.values()].filter(node =>
        node.kind === 'PrefabInstance' &&
        parts.get(guidOf(field(node, 'm_SourcePrefab'))) === expectedLayerName + '.prefab' &&
        fileId(/m_TransformParent: ([^\r\n]+)/.exec(node.text)?.[1]) === parentId);
    const candidates = select(mount.docs, mount.id);
    if (mount.instanceRootId) candidates.push(...select(mount.ownerDocs, mount.instanceRootId));
    require(candidates.length === 1, 'Missing or ambiguous range collider in ' + mount.name);
    const [instance] = candidates;
    const range = instanceRoot(instance);
    const collider = only(range.docs.values(), node => node.kind === 'CircleCollider2D', range.name);
    const result = circle(range.docs, collider, [range.pose, { ...mount.pose, position: [0,0], angle: 0 }], radius);
    return result;
}
function mountedPiece(docs, owner, rootId, name) {
    const reference = docs.get(owner);
    require(reference?.kind === 'GameObject', 'Missing projectile weapon reference');
    const corresponding = field(reference, 'm_CorrespondingSourceObject');
    const instanceId = fileId(field(reference, 'm_PrefabInstance'));
    if (instanceId === '0') {
        const [id, transform] = transformFor(docs, owner);
        require(id === rootId, 'Inline stock full-hull turret must use the hull transform: ' + name);
        const hullPose = pose(transform);
        return { docs, id, name, pose: { ...hullPose, position: [0,0], angle: 0 } };
    }
    const instance = docs.get(instanceId);
    require(instance?.kind === 'PrefabInstance' &&
        fileId(/m_TransformParent: ([^\r\n]+)/.exec(instance.text)?.[1]) === rootId,
    'Stock weapon mount must be a direct part instance: ' + name);
    const mount = instanceRoot(instance, fileId(corresponding));
    const outer = [...docs].find(([, node]) => node.kind === 'Transform' &&
        fileId(field(node, 'm_PrefabInstance')) === instanceId &&
        fileId(field(node, 'm_CorrespondingSourceObject')) === mount.id);
    return { ...mount, ownerDocs: docs, instanceRootId: outer?.[0] };
}
function sourceCircle(docs, collider, rootId, radiusOverride) {
    const [transformId, tr] = transformFor(docs, fileId(field(collider, 'm_GameObject')));
    require(transformId === rootId || fileId(field(tr, 'm_Father')) === rootId,
        'Expected a root or direct stock collider');
    return circle(docs, collider, transformId === rootId ? [] : [pose(tr)], radiusOverride);
}
function auxCollider(docs, source, property, rootId, radiusOverride) {
    const reference = docs.get(fileId(field(source, property)));
    require(reference, 'Missing stock ' + property);
    const instanceId = fileId(field(reference, 'm_PrefabInstance'));
    if (instanceId && instanceId !== '0') {
        const instance = docs.get(instanceId);
        require(fileId(/m_TransformParent: ([^\r\n]+)/.exec(instance.text)?.[1]) === rootId,
            'Stock auxiliary collider is not attached to the hull');
        const prefab = instanceRoot(instance);
        const original = prefab.docs.get(fileId(field(reference, 'm_CorrespondingSourceObject')));
        const collider = prefab.docs.get(fileId(field(original, 'Collider')));
        return circle(prefab.docs, collider, [prefab.pose], radiusOverride);
    }
    const collider = reference.kind === 'CircleCollider2D' ? reference :
        docs.get(fileId(field(reference, 'Collider')));
    return sourceCircle(docs, collider, rootId, radiusOverride);
}
function projectileSpeed(id) {
    const entry = projectileAssets.find(projectile => projectile.projectile_type === id);
    require(entry, 'Missing physical projectile: ' + id);
    const text = read('Prefabs/Entities/Projectiles/' + entry.name + '.prefab');
    return number(/^  Speed: ([\d.]+)/m.exec(text)?.[1], entry.name + ' speed');
}
function dualCannon() {
    const text = read('Scripts/Entities/Ships/Weapons/DualCannon.cs');
    const offset = name => new RegExp(name + 'CannonOffset = new Vector2\\((-?[\\d.]+)f, ([\\d.]+)f\\)')
        .exec(text).slice(1).map(Number);
    return { kind: 'dual_cannon', left_offset: offset('Left'), right_offset: offset('Right') };
}

const bombs = new Map([[0, 'barge'], [10, 'fire_barge'], [19, 'striker'], [22, 'yellow_jacket']]);
const specialShips = new Set([23]);
const hulls = shipAssets.filter(ship => !specialShips.has(ship.ship_type)).map(asset => {
    const id = asset.ship_type;
    const name = asset.name;
    const enumName = enumShip[id];
    const docs = documents(name, fs.readFileSync(path.join(shipRoot, name + '.prefab'), 'utf8'));
    const source = only(docs.values(), doc => doc.kind === 'MonoBehaviour' &&
        field(doc, 'ShipType') === String(id), name);
    const [rootId, tr] = transformFor(docs, fileId(field(source, 'm_GameObject')));
    const side = number(field(source, 'Side'), name + ' side');
    require(side === faction.get(enumName), 'Stock faction mismatch: ' + name);
    const shipPose = pose(tr);
    const size = sizes.get(enumName);
    require(size && shipPose.scale.every(n => n === 1) &&
        fileId(field(tr, 'm_Father')) === '0', 'Unsupported stock hull root: ' + name);
    const [tsv, health, speed, sight] = shipStats.get(name);
    const stats = weaponStats.get(name) ?? [];
    const maxRange = Math.max(0, ...stats.map(weapon => weapon.range));
    const vision = sight || maxRange;
    const refs = /^  WeaponPrefabs:\r?\n((?:  - [^\r\n]+\r?\n)+)/m.exec(source.text)?.[1] ?? '';
    const mounts = [...refs.matchAll(/fileID: (-?\d+)/g)].map(match => match[1]);
    let firepower = 0;
    const turrets = [];
    const rotation = shipPose.angle * 180 / Math.PI;
    const maxFireInterval = stats.length ? Math.max(...stats.map(weapon => weapon.rate)) : 2;
    const fields = {
        entity_id: id + 1, ship_type: id, side, position: [0,0],
        rotation_degrees: rotation, base_speed: speed,
        height: size[1], size_class: number(field(source, 'SizeClass'), name + ' size class'),
        health, max_health: health, original_health: health, max_tsv: tsv,
        formation_offset: [0,0], path_clearance: Math.max(minimumClearance, Math.ceil(Math.max(...size)/2/pathScale)),
        sight: { source_sight: sight, trigger_range: vision, effective_range: vision, fog_radius: vision, enabled: vision > 0 },
        max_weapon_range: maxRange, target_max_range: maxRange,
        is_bomber: id === 10 || id === 19 || id === 22 || field(source, 'IsBomber') === '1',
        ship_type_letter: number(field(source, 'ShipTypeLetter'), name + ' targeting class'),
        front_offset: size[1]/2 - (front.get(enumName) ?? 0),
        combat_window_seconds: Math.max(maxFireInterval + 1, Math.min(5, maxFireInterval + 2)),
    };
    for (const [slot, stat] of stats.entries()) {
        const mount = mountedPiece(docs, mounts[slot], rootId, name);
        if (stat.weapon === 'Bomb') {
            require(bombs.has(id), 'Unsupported stock bomb ship: ' + name);
            firepower = id === 22 ? Math.trunc(stat.power / 5) :
                id === 0 || id === 19 ? Math.trunc(stat.power / 3) : stat.power * stat.value;
            fields.special = { kind: bombs.get(id), power: stat.power };
            fields.special_weapon = {
                weapon_id: 100 + id, slot, power: stat.power, mount_offset: [0,0], linecast_offset: [0,0],
                observation: { range: stat.range, rate_of_fire: 0, rotation_rate: 0,
                    projectile_value: stat.value, has_target_ship: false },
            };
            if (id === 19) {
                fields.special.offset_from_center = [0,0];
                fields.special.refill_distance = number(/RefillDistanceToCarrier = ([0-9.]+)f?;/.exec(game)?.[1], 'Striker refill range');
            }
            if (id === 0) {
                fields.special.can_override_bounds = false;
                fields.special_weapon.linecast_offset = mount.pose.position;
                const charge = mountedCircle(mount, 'Human Range Collider', stat.range);
                charge.offset = mapPoint({ ...mount.pose, scale: [1,1] }, charge.offset);
                fields.special_weapon.charge_range = charge;
            } else {
                require(field(source, 'HasProximityCollider') === '1', 'Missing bomber proximity: ' + name);
                fields.special_weapon.proximity = auxCollider(docs, source, 'ProximityCollider', rootId, vision);
            }
            continue;
        }
        const weapon = weaponTypes.get(stat.weapon);
        const projectile = stat.weapon === 'Beam Cannon' ? projectileTypes.get('Beam') : projectileTypes.get(stat.projectile);
        const sound = soundTypes.get(stat.sound);
        require([weapon, projectile, sound].every(n => Number.isInteger(n) && n >= 0),
            'Missing native weapon identity: ' + name);
        const fire = stat.weapon === 'Dual Cannon' ? dualCannon() : { kind:
            ({ 'Full Ship Turret': 'full_ship_turret', 'Split Shot': 'laser_builder',
                'Beam Cannon': 'beam_cannon' })[stat.weapon] ?? 'single',
        };
        // Weapon.Create computes Firepower before Turret.Create assigns RotationRate.
        firepower += stat.power * stat.value / stat.rate * 0.5 * Math.trunc(stat.range / 20) ** 2;
        turrets.push({
            slot, weapon_type: weapon, projectile_type: projectile, weapon_sound_type: sound,
            mount_offset: mount.pose.position,
            initial_rotation_degrees: rotation + mount.pose.angle * 180 / Math.PI,
            rotation_rate: stat.rotation, range: stat.range, power: stat.power,
            rate_of_fire: stat.rate, projectile_value: stat.value, projectile_speed: projectileSpeed(projectile),
            fire_pattern: fire, aim_at_front_of_ship: field(source, 'FireAtFrontOfShip') === '1',
            range_collider: mountedCircle(mount, side === 1 ? 'Bee Range Collider' : 'Human Range Collider',
                stat.range - (id === 12 ? 7 : 0)),
        });
    }
    if (id === 2 || id === 20) {
        const trigger = auxCollider(docs, source, id === 2 ? 'HealCollider' : 'WarpCollider', rootId);
        fields.support_zone = { kind: 'circle', offset: trigger.offset, radius: trigger.radius };
    }
    if (id === 17) {
        require(field(source, 'MinionType') === '22', 'Queen prefab must spawn Yellow Jackets');
        fields.special = { kind: 'queen', spawn: {
            minions_per_wave: number(field(source, 'MinionCount'), 'Queen minion count'),
            spawn_frequency_seconds: number(field(source, 'SpawnFrequency'), 'Queen wave interval'),
            seconds_between_minions: number(field(source, 'TimeBetweenMinions'), 'Queen minion interval'),
            spawn_point: values(source, 'SpawnPoint', 'xy'),
        }};
    }
    if (id === 18) {
        require(field(source, 'MinionType') === '1', 'Scout prefab must spawn Beacons');
        fields.special = { kind: 'scout', enabled: true };
    }
    return { ...fields, firepower, turrets };
});

const queen = hulls.find(hull => hull.ship_type === 17);
const child = hulls.find(hull => hull.ship_type === 22);
const scout = hulls.find(hull => hull.ship_type === 18);
const beacon = hulls.find(hull => hull.ship_type === 1);
require(queen.side === child.side && scout.side === beacon.side,
    'Stock minion faction differs from its parent');
function lifeStats(hull) {
    const { health, original_health, max_tsv, size_class, base_speed, height,
        front_offset, ship_type_letter, firepower, combat_window_seconds } = hull;
    return { health, original_health, max_tsv, size_class, base_speed, height,
        front_offset, ship_type_letter, firepower, combat_window_seconds };
}
queen.special.spawn.minion = {
    ...lifeStats(child),
    spawn_rotation_degrees: child.rotation_degrees,
    path_clearance: child.path_clearance, sight: { ...child.sight, fog_radius: null },
    max_weapon_range: child.max_weapon_range, combat_activity_enabled: false,
    observed_weapon_type: weaponTypes.get('Bomb'),
    special_weapon: { ...child.special_weapon, weapon_id: 0 },
};
scout.special.beacon = {
    ...lifeStats(beacon),
    longest_side: Math.max(...sizes.get('Beacon')),
    effective_vision_range: beacon.sight.effective_range,
    hivemind_registered: true, hivemind_vision_enabled: true,
};

const filename = path.join(root, 'native/assets/unity-freeplay-hulls.json');
const deployable = hulls.filter(hull => hull.ship_type !== 1);
const offset = /ShipOffset = new Vector2\(([\d.]+), ([\d.]+)\);/.exec(game).slice(1).map(Number);
const form = /CarrierColumnFormationOffsets =\s*\{([^}]+)\}/.exec(game)[1];
const fox = number(/const float FOX = ([.\d]+)f;/.exec(game)?.[1], 'Carrier column X');
const foy = number(/const float FOY = ([.\d]+)f;/.exec(game)?.[1], 'Carrier column Y');
const formationNumber = token => ({ '-FOX': -fox, '-FOY': -foy, '0': 0 })[token];
const columns = [...form.matchAll(/ShipOffset \* new Vector2\(([^,]+), ([^)]+)\)/g)]
    .map(([, x, y]) => [formationNumber(x) * offset[0], formationNumber(y) * offset[1]]);
require(columns.length > 0 && columns.flat().every(Number.isFinite), 'Invalid stock Carrier columns');
const content = '{\n  "carrier_columns": ' + JSON.stringify(columns) + ',\n  "ships": [\n' +
    deployable.map(hull => '    ' + JSON.stringify(hull)).join(',\n') + '\n  ]\n}\n';
if (process.argv.includes('--check')) {
    require(fs.existsSync(filename) && fs.readFileSync(filename, 'utf8') === content,
        'Stock hull catalog differs from Unity sources');
} else {
    fs.writeFileSync(filename, content);
}
console.log('Verified ' + deployable.length + ' stock FreePlay hull and deck definitions.');
