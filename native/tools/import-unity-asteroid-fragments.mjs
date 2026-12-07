#!/usr/bin/env node
// Import the exact shard/debris prefab palettes serialized on a Unity Stage.
// Runtime assets retain prefab identities, not Unity GUIDs. A Stage palette
// JSON can be updated in place so native runtime loads all three ordered
// prefab lists from the same Stage-owned asset document.
import fs from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const args = process.argv.slice(2);
function option(name, fallback = null) {
    const index = args.indexOf(name);
    if (index < 0) return fallback;
    const value = args[index + 1];
    if (!value || value.startsWith('--')) throw new Error('Missing value for ' + name);
    return value;
}
for (let index = 0; index < args.length; index++) {
    if (args[index] === '--check') continue;
    if (!['--scene', '--stage-palette', '--output'].includes(args[index]) ||
        !args[index + 1] || args[index + 1].startsWith('--')) {
        throw new Error('Invalid option or missing value: ' + args[index]);
    }
    index++;
}
const scenePath = option('--scene', 'Scenes/RL 1v1 Training.unity');
const sourceDir = 'Prefabs/Entities/Obstacles/Collision Asteroids';
const stagePalettePath = option('--stage-palette');
const output = path.resolve(root, option('--output', stagePalettePath ?? 'native/assets/asteroid-fragments.json'));
const scene = fs.readFileSync(path.join(root, scenePath), 'utf8');

function readList(field) {
    const block = new RegExp(
        '^  ' + field + ':\\r?\\n((?:  - \\{[^\\n]+\\}\\r?\\n)+)', 'm'
    ).exec(scene)?.[1];
    if (!block) throw new Error('Missing prefab palette ' + field);
    const guids = [...block.matchAll(/guid: ([0-9a-f]{32})/g)].map(m => m[1]);
    if (!guids.length || guids.length !== block.split(/\r?\n/).filter(Boolean).length) {
        throw new Error('Malformed prefab palette ' + field);
    }
    return guids;
}

function sourceGuid(folder, name) {
    const file = path.join(root, sourceDir, folder, name + '.prefab.meta');
    const source = fs.readFileSync(file, 'utf8');
    const guid = /^guid:\s*([0-9a-f]{32})\s*$/m.exec(source)?.[1];
    if (!guid) throw new Error('No prefab GUID in ' + file);
    return guid;
}

function indexByGuid(folder, prefix, count) {
    const index = new Map();
    for (let n = 1; n <= count; n++) {
        const guid = sourceGuid(folder, prefix + n);
        if (index.has(guid)) throw new Error('Duplicate source GUID ' + guid);
        index.set(guid, n);
    }
    return index;
}

const asteroidGuids = indexByGuid('', 'Asteroid ', 28);
const pieceGuids = indexByGuid('Pieces', 'Piece ', 18);
function pieceHalfExtents() {
    return Array.from({length: 18}, (_, index) => {
        const number = index + 1;
        const prefabPath = path.join(root, sourceDir, 'Pieces', `Piece ${number}.prefab`);
        const prefab = fs.readFileSync(prefabPath, 'utf8');
        const spriteGuid = /(?:m_Sprite: \{fileID: 21300000|objectReference: \{fileID: 21300000), guid: ([0-9a-f]{32}), type: 3\}/.exec(prefab)?.[1];
        const imagePath = path.join(root, 'Sprites/Asteroids/Pieces', `Piece ${number}.png`);
        const metaPath = imagePath + '.meta';
        const meta = fs.readFileSync(metaPath, 'utf8');
        const metaGuid = /^guid:\s*([0-9a-f]{32})\s*$/m.exec(meta)?.[1];
        const pixelsPerUnit = /^  spritePixelsToUnits:\s*([0-9.]+)\s*$/m.exec(meta)?.[1];
        const image = fs.readFileSync(imagePath);
        if (!spriteGuid || spriteGuid !== metaGuid || !pixelsPerUnit ||
            image.toString('ascii', 1, 4) !== 'PNG' || image.length < 24) {
            throw new Error('Invalid AsteroidPiece sprite source: ' + prefabPath);
        }
        const width = image.readUInt32BE(16);
        const height = image.readUInt32BE(20);
        const scale = Number(pixelsPerUnit);
        if (!width || !height || !Number.isFinite(scale) || scale <= 0) {
            throw new Error('Invalid AsteroidPiece sprite dimensions: ' + imagePath);
        }
        return [width / scale / 2, height / scale / 2];
    });
}
function palette(field, index) {
    const guids = readList(field);
    return guids.map(guid => {
        const number = index.get(guid);
        if (!number) throw new Error('Unknown prefab in ' + field + ': ' + guid);
        return number;
    });
}

const fragmentPalette = {
    shard_prefab_numbers: palette('BreakawayAsteroids', asteroidGuids),
    piece_prefab_numbers: palette('AsteroidPieces', pieceGuids),
    piece_half_extents: pieceHalfExtents(),
};
let manifest = {
    schema_version: 1,
    source: scenePath + ' Prefabs.BreakawayAsteroids / Prefabs.AsteroidPieces',
    ...fragmentPalette,
};
if (stagePalettePath) {
    const stageDocument = JSON.parse(fs.readFileSync(output, 'utf8'));
    if (stageDocument.schema_version !== 1 ||
        typeof stageDocument.stage_name !== 'string' || !stageDocument.stage_name ||
        !Number.isInteger(stageDocument.asteroid_max_speed_exclusive) ||
        !Array.isArray(stageDocument.prefab_numbers) || !stageDocument.prefab_numbers.length) {
        throw new Error('Invalid Stage asteroid palette JSON: ' + stagePalettePath);
    }
    manifest = {
        ...stageDocument,
        ...fragmentPalette,
        fragment_palette_source: manifest.source,
    };
}
const generated = JSON.stringify(manifest, null, 2) + '\n';
if (process.argv.includes('--check')) {
    if (!fs.existsSync(output) || fs.readFileSync(output, 'utf8') !== generated) {
        throw new Error('Asteroid fragment palette differs from ' + scenePath);
    }
} else {
    fs.writeFileSync(output, generated);
}
