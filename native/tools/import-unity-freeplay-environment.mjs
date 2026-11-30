#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { readLegacyBoxObstacle } from './unity-box-obstacle-colliders.mjs';
import { importPolygonObstacle } from './import-unity-polygon-obstacle.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const stage = fs.readFileSync(path.join(root, 'Scenes', 'Space.unity'), 'utf8');
const prefabs = path.join(root, 'Prefabs', 'Entities', 'Obstacles');
const output = path.join(root, 'native', 'assets', 'unity-freeplay-environment.json');

const layouts = [
    ['Maze', 'MazePrefabs'],
    ['Three Paths', 'ThreePathsPrefabs'],
    ['Forest', 'ForestPrefabs'],
    ['The Wall', 'TheWallPrefabs'],
];
const sources = new Map();
for (const [folder] of layouts) {
    const directory = path.join(prefabs, folder);
    for (const file of fs.readdirSync(directory).filter(f => f.endsWith('.prefab'))) {
        const filename = path.join(directory, file);
        const metadata = fs.readFileSync(filename + '.meta', 'utf8');
        const guid = /^guid: ([0-9a-f]{32})\r?$/m.exec(metadata)?.[1];
        if (!guid || sources.has(guid)) throw new Error('Invalid obstacle metadata: ' + filename);
        sources.set(guid, {
            guid, folder, name: path.basename(file, '.prefab'),
            source: fs.readFileSync(filename, 'utf8'),
        });
    }
}
function listedGuids(property) {
    const body = new RegExp('^  ' + property + ':\\r?\\n((?:  - [^\\r\\n]+\\r?\\n)+)', 'm')
        .exec(stage)?.[1];
    if (!body) throw new Error('Missing Stage array: ' + property);
    return body.trimEnd().split(/\r?\n/).map(line => {
        const guid = /guid: ([0-9a-f]{32})/.exec(line)?.[1];
        if (!guid) throw new Error('Invalid Stage prefab reference: ' + line);
        return guid;
    });
}
function staticObstacle(guid, layout) {
    const prefab = sources.get(guid);
    if (prefab?.folder !== layout) throw new Error('Unexpected map prefab: ' + guid);
    const { name, source } = prefab;
    const parentGuid = /m_SourcePrefab: \{fileID: 100100000, guid: ([0-9a-f]{32}), type: 3\}/.exec(source)?.[1];
    const parent = sources.get(parentGuid);
    if (parentGuid && !parent) throw new Error('Unresolved parent for ' + name);
    const polygon = !parent && /^PolygonCollider2D:/m.test(source);
    const asset = polygon
        ? importPolygonObstacle(source, name, 0).obstacles[0]
        : readLegacyBoxObstacle(name, source, parent);

    // Both native immutable static collider bases use the source layer 19.
    // The scene record supplies the live prefab outline and discovery value.
    if (asset.layer !== 19) throw new Error('Unexpected collision layer for ' + name);
    let shape = asset.shape;
    if (!polygon) {
        const { offset: [x, y], half_extents: [w, h] } = shape;
        shape = { kind: 'box', corners: [[x-w,y-h], [x+w,y-h], [x+w,y+h], [x-w,y+h]] };
    }
    return { ...asset.default_pose, health: asset.authored_health, shape };
}

function stageNumber(property) {
    const entries = [...stage.matchAll(new RegExp(
        'propertyPath: ' + property + '\\r?\\n +value: (\\d+)\\r?$', 'gm'))];
    if (entries.length !== 1) throw new Error('Missing or ambiguous Stage override: ' + property);
    return Number(entries[0][1]);
}

const collisionDirectory = path.join(prefabs, 'Collision Asteroids');
const collisionPrefabs = new Map();
for (const file of fs.readdirSync(collisionDirectory)) {
    const match = /^Asteroid (\d+)\.prefab\.meta$/.exec(file);
    if (!match) continue;
    const metadata = fs.readFileSync(path.join(collisionDirectory, file), 'utf8');
    const guid = /^guid: ([0-9a-f]{32})\r?$/m.exec(metadata)?.[1];
    if (!guid || collisionPrefabs.has(guid)) throw new Error('Invalid asteroid metadata: ' + file);
    collisionPrefabs.set(guid, Number(match[1]));
}
const asteroidStage = {
    minimum_seconds: stageNumber('AsteroidMinimumSpawnRate'),
    maximum_seconds: stageNumber('AsteroidMaxSpawnRate'),
    max_speed_exclusive: stageNumber('AsteroidMaxSpeed'),
    prefab_numbers: listedGuids('CollisionAsteroidPrefabs').map(guid => {
        const number = collisionPrefabs.get(guid);
        if (!number) throw new Error('Unresolved collision asteroid: ' + guid);
        return number;
    }),
};

const encodedLayouts = layouts.map(([name, property]) => {
    const records = listedGuids(property).map(guid => staticObstacle(guid, name));
    return '    ' + JSON.stringify(name) + ': [\n' +
        records.map(record => '      ' + JSON.stringify(record)).join(',\n') + '\n    ]';
});
const data = '{\n  "collision_asteroids": ' + JSON.stringify(asteroidStage) +
    ',\n  "layouts": {\n' + encodedLayouts.join(',\n') + '\n  }\n}\n';
if (process.argv.includes('--check')) {
    if (!fs.existsSync(output) || fs.readFileSync(output, 'utf8') !== data) {
        process.stderr.write('FreePlay environment differs from Unity source: ' + output + '\n');
        process.exitCode = 1;
    }
} else {
    fs.writeFileSync(output, data);
}
