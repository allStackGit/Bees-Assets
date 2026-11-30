// Decode the original Resources/Obstacles containers. The serialized child
// order controls wall IDs, so the native Fire Tank links are resolved from
// Unity's local fileIDs before the runtime allocates fresh entity IDs.
import fs from 'node:fs';
import path from 'node:path';

import { documents, property, readInlineBoxObstacle, readLegacyBoxObstacle }
    from './unity-box-obstacle-colliders.mjs';
import { importPolygonObstacle } from './import-unity-polygon-obstacle.mjs';

const field = (doc, key) => property(doc.text, key);
const fileId = value => /fileID: (-?\d+)/.exec(value ?? '')?.[1];
const guid = value => /guid: ([0-9a-f]{32})/.exec(value ?? '')?.[1];

function require(condition, message) {
    if (!condition) throw new Error(message);
}

function prefab(filename) {
    const source = fs.readFileSync(filename, 'utf8');
    const name = path.basename(filename, '.prefab');
    const sourceGuid = /^guid: ([0-9a-f]{32})\r?$/m.exec(
        fs.readFileSync(filename + '.meta', 'utf8'))?.[1];
    require(sourceGuid, 'Missing metadata: ' + name);
    const docs = documents(name, source);
    const roots = [...docs].filter(([, doc]) =>
        doc.kind === 'Transform' && fileId(field(doc, 'm_Father')) === '0');
    require(roots.length === 1, 'Unexpected prefab root: ' + name);
    const [rootId, root] = roots[0];
    return { source, guid: sourceGuid, name, docs, rootId, root };
}

function transform(doc, overrides = new Map()) {
    function axis(property, axis) {
        const base = new RegExp('(?:[{,] *)' + axis + ': ([^,}]+)').exec(field(doc, property))?.[1];
        const value = Number(overrides.get(property + '.' + axis) ?? base);
        require(Number.isFinite(value), 'Invalid transform: ' + property + '.' + axis);
        return value;
    }
    const position = ['x', 'y'].map(key => axis('m_LocalPosition', key));
    const scale = ['x', 'y'].map(key => axis('m_LocalScale', key));
    const [x, y, z, w] = ['x', 'y', 'z', 'w'].map(key => axis('m_LocalRotation', key));
    require(Math.abs(x) < 1e-5 && Math.abs(y) < 1e-5 &&
        Math.abs(z*z + w*w - 1) < 0.0003 && scale.every(value => value !== 0),
    'Unsupported source transform');
    return { position, scale, rotation_degrees: 2 * Math.atan2(z, w) * 180 / Math.PI };
}

function instanceOverrides(doc, source) {
    require(guid(field(doc, 'm_SourcePrefab')) === source.guid, 'Invalid prefab source');
    require(/^    m_RemovedComponents: \[\]\r?$/m.test(doc.text) &&
        /^    m_RemovedGameObjects: \[\]\r?$/m.test(doc.text), 'Removed prefab contents');
    const entries = /^    - target: \{fileID: (-?\d+), guid: ([0-9a-f]{32}), type: 3\}\r?\n      propertyPath: ([^\r\n]+)\r?\n      value: ([^\r\n]*)\r?\n      objectReference: ([^\r\n]+)/gm;
    const overrides = new Map();
    let targetWall;
    for (const [, id, overrideGuid, property, value, reference] of doc.text.matchAll(entries)) {
        const target = source.docs.get(id);
        require(target && overrideGuid === source.guid, 'Unexpected prefab override target');
        if (id === source.rootId) {
            require(/^m_Local(Position|Rotation|Scale|EulerAnglesHint)\.[xyzw]$/.test(property),
                'Unsupported transform override: ' + property);
            overrides.set(property, value.trim());
        } else if (target.kind === 'MonoBehaviour' && property === 'TargetObstacle') {
            targetWall = fileId(reference);
        } else {
            require(target.kind === 'SpriteRenderer' || target.kind === 'SpriteMask' ||
                (target.kind === 'GameObject' && property === 'm_Name') ||
                (target.kind === 'BoxCollider2D' && field(target, 'm_AutoTiling') === '0' &&
                    property.startsWith('m_SpriteTilingProperty.')),
            'Unsupported prefab override: ' + target.kind + ' ' + property);
        }
    }
    return { pose: transform(source.root, overrides), targetWall };
}

function rootTranslation(pose) {
    require(pose.rotation_degrees === 0 && pose.scale.every(value => value === 1),
        'Expected a translated, unscaled obstacle container');
    return pose.position;
}

function boxPlacement(asset, translation) {
    require(asset.layer === 19, 'Unexpected wall collision layer');
    const { offset: [x, y], half_extents: [w, h] } = asset.shape;
    return {
        position: asset.default_pose.position.map((value, axis) => value + translation[axis]),
        rotation_degrees: asset.default_pose.rotation_degrees,
        health: asset.authored_health,
        shape: { kind: 'box', corners: [[x-w,y-h], [x+w,y-h], [x+w,y+h], [x-w,y+h]] },
    };
}

function resourceLayout(filename, background, box, tank) {
    const name = path.basename(filename, '.prefab');
    const source = fs.readFileSync(filename, 'utf8');
    const docs = documents(name, source);
    const wrappers = [...docs].filter(([, doc]) => doc.kind === 'PrefabInstance' &&
        guid(field(doc, 'm_SourcePrefab')) === background.guid);
    require(wrappers.length === 1, name + ': missing obstacle wrapper');
    const [wrapperId, wrapper] = wrappers[0];
    const wrapperTransform = [...docs].filter(([, doc]) => doc.kind === 'Transform' &&
        fileId(field(doc, 'm_PrefabInstance')) === wrapperId);
    require(wrapperTransform.length === 1, name + ': ambiguous wrapper transform');
    const [wrapperTransformId] = wrapperTransform[0];

    const wrapperParent = fileId(/m_TransformParent: ([^\r\n]+)/.exec(wrapper.text)?.[1]);
    const outer = wrapperParent === '0' ? [0, 0] : rootTranslation(transform(docs.get(wrapperParent)));
    const translation = rootTranslation(instanceOverrides(wrapper, background).pose)
        .map((value, axis) => value + outer[axis]);
    const children = [...wrapper.text.matchAll(
        /^    - targetCorrespondingSourceObject: \{fileID: (-?\d+), guid: ([0-9a-f]{32}), type: 3\}\r?\n      insertIndex: -1\r?\n      addedObject: \{fileID: (-?\d+)\}/gm)];
    require(children.length, name + ': empty obstacle wrapper');

    const walls = [], tanks = [];
    const wallsByInstance = new Map();
    const consumed = new Set([wrapperId]);
    for (const [, parent, parentGuid, child] of children) {
        require(parent === background.rootId && parentGuid === background.guid,
            name + ': unexpected child parent');
        const tr = docs.get(child);
        require(tr?.kind === 'Transform', name + ': expected child transform');
        const instanceId = fileId(field(tr, 'm_PrefabInstance'));
        if (instanceId === '0') {
            require(fileId(field(tr, 'm_Father')) === wrapperTransformId,
                name + ': misplaced inline collider');
            const owner = fileId(field(tr, 'm_GameObject'));
            const obstacles = [...docs].filter(([, doc]) => doc.kind === 'MonoBehaviour' &&
                fileId(field(doc, 'm_GameObject')) === owner && field(doc, 'ObstacleType') === '0');
            require(obstacles.length === 1, name + ': missing inline wall');
            walls.push(boxPlacement(readInlineBoxObstacle(name, source, obstacles[0][0]), translation));
            continue;
        }

        const instance = docs.get(instanceId);
        require(instance?.kind === 'PrefabInstance' && !consumed.has(instanceId) &&
            fileId(/m_TransformParent: ([^\r\n]+)/.exec(instance.text)?.[1]) === wrapperTransformId &&
            /^    m_AddedGameObjects: \[\]\r?$/m.test(instance.text),
        name + ': unexpected nested instance');
        consumed.add(instanceId);
        const sourceGuid = guid(field(instance, 'm_SourcePrefab'));
        if (sourceGuid === box.guid) {
            instanceOverrides(instance, box);
            wallsByInstance.set(instanceId, walls.length);
            walls.push(boxPlacement(readLegacyBoxObstacle(name, instance.text, box), translation));
        } else {
            require(sourceGuid === tank.guid, name + ': unknown map object');
            const { pose, targetWall } = instanceOverrides(instance, tank);
            tanks.push({
                targetWall,
                position: pose.position.map((value, axis) => value + translation[axis]),
                rotation_degrees: pose.rotation_degrees,
                layer: tank.layer, max_health: tank.health, explosion_power: tank.power,
                local_vertices: tank.vertices.map(point => point.map((value, axis) =>
                    value * pose.scale[axis])),
            });
        }
    }
    require([...docs].every(([id, doc]) => doc.kind !== 'PrefabInstance' || consumed.has(id)),
        name + ': unaccounted obstacle instance');
    require([...docs.values()].filter(doc => doc.kind === 'BoxCollider2D').length ===
        walls.length - wallsByInstance.size, name + ': unaccounted inline collider');

    const wallLinks = new Map();
    for (const [id, doc] of docs) {
        if (doc.kind !== 'MonoBehaviour') continue;
        const source = field(doc, 'm_CorrespondingSourceObject');
        if (guid(source) !== box.guid || fileId(source) !== box.component) continue;
        const wallIndex = wallsByInstance.get(fileId(field(doc, 'm_PrefabInstance')));
        require(wallIndex !== undefined, name + ': dangling wall reference');
        wallLinks.set(id, wallIndex);
    }
    const fire_tanks = tanks.map(({ targetWall, ...tank }) => {
        const wall = wallLinks.get(targetWall);
        require(wall !== undefined, name + ': unresolved Fire Tank target');
        return { ...tank, wall };
    });
    return { walls, fire_tanks };
}

export function readResourceObstacleLayouts(root) {
    const folder = path.join(root, 'Resources', 'Obstacles');
    const background = prefab(path.join(folder, '_Obstacle Background Prefab.prefab'));
    const box = prefab(path.join(folder, '_Obstacle Prefab.prefab'));
    box.component = [...box.docs].find(([, doc]) =>
        doc.kind === 'MonoBehaviour' && field(doc, 'ObstacleType') === '0')?.[0];
    const tank = prefab(path.join(root, 'Prefabs', 'Entities', 'Objects', 'Fire Tank.prefab'));
    const tankAsset = importPolygonObstacle(tank.source, tank.name).obstacles[0];
    const tankComponent = [...tank.docs.values()].find(doc =>
        doc.kind === 'MonoBehaviour' && field(doc, 'TargetObstacle'));
    tank.layer = tankAsset.layer;
    tank.health = Number(field(tankComponent, 'MaxHealth'));
    tank.power = Number(field(tankComponent, 'Power'));
    tank.vertices = tankAsset.shape.vertices;
    require(tank.health > 0 && tank.power > 0 && box.component, 'Invalid terrain prefab data');
    return Object.fromEntries(fs.readdirSync(folder).sort().filter(filename =>
        !filename.startsWith('_') && filename.endsWith('.prefab')
    ).map(filename => [path.basename(filename, '.prefab'),
        resourceLayout(path.join(folder, filename), background, box, tank)]));
}
