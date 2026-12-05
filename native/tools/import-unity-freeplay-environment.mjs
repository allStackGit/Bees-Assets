#!/usr/bin/env node
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { readLegacyBoxObstacle } from './unity-box-obstacle-colliders.mjs';
import { importPolygonObstacle } from './import-unity-polygon-obstacle.mjs';
import { readResourceObstacleLayouts } from './unity-freeplay-resource-layouts.mjs';
import { readFreeplayMaps } from './unity-freeplay-maps.mjs';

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
const fragmentPieces = new Map();
for (const file of fs.readdirSync(path.join(collisionDirectory, 'Pieces'))) {
    const match = /^Piece (\d+)\.prefab\.meta$/.exec(file);
    if (!match) continue;
    const metadata = fs.readFileSync(path.join(collisionDirectory, 'Pieces', file), 'utf8');
    const guid = /^guid: ([0-9a-f]{32})\r?$/m.exec(metadata)?.[1];
    if (!guid || fragmentPieces.has(guid)) throw new Error('Invalid asteroid piece metadata: ' + file);
    fragmentPieces.set(guid, Number(match[1]));
}
function prefabNumbers(property, catalog, description) {
    return listedGuids(property).map(guid => {
        const number = catalog.get(guid);
        if (!number) throw new Error('Unresolved ' + description + ' prefab: ' + guid);
        return number;
    });
}
const asteroidStage = {
    minimum_seconds: stageNumber('AsteroidMinimumSpawnRate'),
    maximum_seconds: stageNumber('AsteroidMaxSpawnRate'),
    max_speed_exclusive: stageNumber('AsteroidMaxSpeed'),
    prefab_numbers: prefabNumbers('CollisionAsteroidPrefabs', collisionPrefabs, 'collision asteroid'),
    shard_prefab_numbers: prefabNumbers('BreakawayAsteroids', collisionPrefabs, 'breakaway asteroid'),
    piece_prefab_numbers: prefabNumbers('AsteroidPieces', fragmentPieces, 'asteroid piece'),
};

const miningDirectory = path.join(prefabs, 'Mining Asteroids');
const miningPrefabs = new Map();
for (const file of fs.readdirSync(miningDirectory).filter(f => f.endsWith('.prefab'))) {
    const filename = path.join(miningDirectory, file);
    const metadata = fs.readFileSync(filename + '.meta', 'utf8');
    const guid = /^guid: ([0-9a-f]{32})\r?$/m.exec(metadata)?.[1];
    if (!guid || miningPrefabs.has(guid)) throw new Error('Invalid mining metadata: ' + file);
    miningPrefabs.set(guid, filename);
}
const mining = listedGuids('MiningAsteroidPrefabs').map(guid => {
    const filename = miningPrefabs.get(guid);
    if (!filename) throw new Error('Unresolved mining asteroid: ' + guid);
    const name = path.basename(filename, '.prefab');
    const asset = importPolygonObstacle(fs.readFileSync(filename, 'utf8'), name, 1, 3).obstacles[0];
    if (asset.authored_health <= 0) throw new Error('Invalid mining health: ' + name);
    return {
        layer: asset.layer, health: asset.authored_health,
        rotation_degrees: asset.default_pose.rotation_degrees, vertices: asset.shape.vertices,
    };
});
const miningOutput = path.join(root, 'native', 'assets', 'unity-freeplay-mining.json');
const miningData = '[\n' + mining.map(prefab => '  ' + JSON.stringify(prefab)).join(',\n') + '\n]\n';

const encodedLayouts = layouts.map(([name, property]) => {
    const records = listedGuids(property).map(guid => staticObstacle(guid, name));
    return '    ' + JSON.stringify(name) + ': [\n' +
        records.map(record => '      ' + JSON.stringify(record)).join(',\n') + '\n    ]';
});
const data = '{\n  "collision_asteroids": ' + JSON.stringify(asteroidStage) +
    ',\n  "layouts": {\n' + encodedLayouts.join(',\n') + '\n  }\n}\n';
const resourceOutput = path.join(root, 'native', 'assets', 'unity-freeplay-resource-layouts.json');
const resourceLayoutEntries = Object.entries(readResourceObstacleLayouts(root)).map(([name, layout]) => {
    const rows = entries => entries.map(entry => '      ' + JSON.stringify(entry)).join(',\n');
    return '  ' + JSON.stringify(name) + ': {\n' +
        '    "walls": [\n' + rows(layout.walls) + '\n    ],\n' +
        '    "fire_tanks": [\n' + rows(layout.fire_tanks) + '\n    ]\n  }';
});
const resourceData = '{\n' + resourceLayoutEntries.join(',\n') + '\n}\n';

const mapOutput = path.join(root, 'native', 'assets', 'unity-freeplay-maps.json');
const mapData = '[\n' + readFreeplayMaps(root, listedGuids('Maps'))
    .map(map => '  ' + JSON.stringify(map)).join(',\n') + '\n]\n';

for (const [filename, content] of [[output, data], [miningOutput, miningData], [resourceOutput, resourceData], [mapOutput, mapData]]) {
    if (process.argv.includes('--check')) {
        if (!fs.existsSync(filename) || fs.readFileSync(filename, 'utf8') !== content) {
            process.stderr.write('FreePlay environment differs from Unity source: ' + filename + '\n');
            process.exitCode = 1;
        }
    } else {
        fs.writeFileSync(filename, content);
    }
}
