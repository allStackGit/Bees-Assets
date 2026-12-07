#!/usr/bin/env node
// Export the verified direct and second-level prefab variant obstacle
// families. Other obstacle types require explicit inheritance rules.
// --check compares the live Unity prefabs with the committed native manifest.

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createBoxObstacleBatch, appendNestedBoxVariants, readLegacyBoxObstacle } from './unity-box-obstacle-colliders.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const obstacles = path.join(root, 'Prefabs', 'Entities', 'Obstacles');
const output = path.join(root, 'native', 'assets', 'box-obstacle-colliders.json');

function group(folder, baseName, obstacleType, variantNames, isTrigger = 1) {
    const basePath = path.join(folder, baseName + '.prefab');
    const baseContent = fs.readFileSync(basePath, 'utf8');
    const metadata = fs.readFileSync(basePath + '.meta', 'utf8');
    const baseGuid = /^guid: ([0-9a-f]{32})$/m.exec(metadata)?.[1];
    if (!baseGuid) throw new Error('Missing source .meta GUID: ' + basePath);
    return {
        baseName, baseContent, baseGuid, obstacleType, isTrigger,
        variants: variantNames.map(name => [
            name, fs.readFileSync(path.join(folder, name + '.prefab'), 'utf8')
        ])
    };
}

const names = [
    '_Obstacle', '1x1', '1x1 1', 'Big Wall', 'Corner Obstacle', 'Slanted',
    'Top Border', 'Bottom Border Variant', 'Left Border Variant', 'Right Border Variant',
    'Slanted Variant', 'Box', '_Obstacle Prefab'
];
const sources = [
    group(obstacles, '_Obstacle', 0,
        ['1x1', '1x1 1', 'Big Wall', 'Corner Obstacle', 'Slanted']),
    group(path.join(obstacles, 'Map Borders'), 'Top Border', 1,
        ['Bottom Border Variant', 'Left Border Variant', 'Right Border Variant'])
];
const parentAssets = createBoxObstacleBatch(sources);
function nested(name, parentName) {
    const parentMeta = fs.readFileSync(path.join(obstacles, parentName + '.prefab.meta'), 'utf8');
    const parentGuid = /^guid: ([0-9a-f]{32})$/m.exec(parentMeta)?.[1];
    if (!parentGuid) throw new Error('Missing source GUID: ' + parentName);
    return {
        name, parentName, parentGuid,
        source: fs.readFileSync(path.join(obstacles, name + '.prefab'), 'utf8'),
    };
}
function nestedIn(folder, name, parentFolder, parentName) {
    const parentMeta = fs.readFileSync(path.join(obstacles, parentFolder,
        parentName + '.prefab.meta'), 'utf8');
    const parentGuid = /^guid: ([0-9a-f]{32})$/m.exec(parentMeta)?.[1];
    if (!parentGuid) throw new Error('Missing source GUID: ' + parentName);
    return {
        name, parentName, parentGuid,
        source: fs.readFileSync(path.join(obstacles, folder, name + '.prefab'), 'utf8'),
    };
}
const parsed = appendNestedBoxVariants(parentAssets, [
    nested('Slanted Variant', 'Slanted'),
    nested('Box', 'Corner Obstacle'),
]);
parsed.push(...createBoxObstacleBatch([
    group(path.join(root, 'Resources', 'Obstacles'), '_Obstacle Prefab', 0, [], 0),
]));
// These map families are independent root prefabs with real BoxCollider2D
// primary shapes. Import the physical component rather than approximating
// their broad art bounds. Forest Block (2) is polygonal and Block (7) points
// at an external prefab collider, so neither is silently treated as a box.
for (const folderName of ['The Wall', 'Forest', 'Maze']) {
    const folder = path.join(obstacles, folderName);
    const excluded = folderName === 'Forest'
        ? new Set(['Block (2)', 'Block (7)']) : new Set();
    for (const file of fs.readdirSync(folder).filter(name => name.endsWith('.prefab')).sort()) {
        const name = file.slice(0, -'.prefab'.length);
        if (excluded.has(name)) continue;
        parsed.push(readLegacyBoxObstacle(name,
            fs.readFileSync(path.join(folder, file), 'utf8')));
    }
}
const threePaths = [
    nestedIn('Three Paths', 'Center Wall Variant', 'Maze', 'Bee Wall'),
    nestedIn('Three Paths', 'Left Wall Variant', 'Maze', 'Bee Wall'),
    nestedIn('Three Paths', 'Right Wall Variant', 'Maze', 'Bee Wall'),
];
parsed.push(...appendNestedBoxVariants(parsed, threePaths).slice(parsed.length));
const expectedNames = [...names,
    ...['The Wall', 'Forest', 'Maze'].flatMap(folderName => {
        const excluded = folderName === 'Forest'
            ? new Set(['Block (2)', 'Block (7)']) : new Set();
        return fs.readdirSync(path.join(obstacles, folderName))
            .filter(file => file.endsWith('.prefab') &&
                !excluded.has(file.slice(0, -'.prefab'.length)))
            .sort()
            .map(file => file.slice(0, -'.prefab'.length));
    }),
    'Center Wall Variant', 'Left Wall Variant', 'Right Wall Variant'];
if (parsed.length !== expectedNames.length ||
    new Set(parsed.map(entry => entry.name)).size !== parsed.length ||
    parsed.some((entry,index) => entry.name !== expectedNames[index])) {
    throw new Error('Unexpected native obstacle prefab identity/order');
}
const data = JSON.stringify({
    schema_version: 1,
    source: 'Prefabs/Entities/Obstacles root, Map Borders, The Wall, Forest, Maze, Resources/Obstacles/_Obstacle Prefab',
    obstacles: parsed,
}, null, 2) + '\n';

if (process.argv.includes('--check')) {
    if (!fs.existsSync(output) || fs.readFileSync(output, 'utf8') !== data) {
        process.stderr.write('Box obstacle collider catalog differs from Unity source: ' + output + '\n');
        process.exitCode = 1;
    } else {
        process.stdout.write('Verified ' + parsed.length + ' authored box obstacles.\n');
    }
} else {
    fs.writeFileSync(output, data);
    process.stdout.write('Imported ' + parsed.length + ' authored box obstacles.\n');
}
