import fs from 'node:fs';
import path from 'node:path';

import { documents, property, readMapBorder } from './unity-box-obstacle-colliders.mjs';

const field = (doc, key) => property(doc.text, key);
const fileId = text => /fileID: (-?\d+)/.exec(text ?? '')?.[1];
const guid = text => /guid: ([a-f0-9]{32})/.exec(text ?? '')?.[1];

function require(condition, label) {
    if (!condition) throw new Error(label);
}

function prefab(folder, name) {
    const filename = path.join(folder, name + '.prefab');
    const source = fs.readFileSync(filename, 'utf8');
    const id = /^guid: ([a-f0-9]{32})\r?$/m.exec(
        fs.readFileSync(filename + '.meta', 'utf8'))?.[1];
    require(id, 'Missing map or border prefab GUID: ' + name);
    return { name, source, guid: id };
}

export function readFreeplayMaps(root, mapIds) {
    const maps = path.join(root, 'Prefabs', 'UI', 'Maps');
    const borderFolder = path.join(root, 'Prefabs', 'Entities', 'Obstacles', 'Map Borders');
    const top = prefab(borderFolder, 'Top Border');
    const bordersByGuid = new Map([
        top, ...['Bottom Border Variant', 'Left Border Variant', 'Right Border Variant']
            .map(name => prefab(borderFolder, name)),
    ].map(border => [border.guid, border]));

    const config = fs.readFileSync(path.join(root, 'Scripts', 'ConfigData.Gameplay.cs'), 'utf8');
    const padding = /MapEdgePadding = new Vector2\((\d+), (\d+)\)/.exec(config);
    const homes = [...config.matchAll(
        /new Data\.Map\((\d+), new Vector2\((-?\d+), (-?\d+)\), new Vector2\((-?\d+), (-?\d+)\), Locations\.(\w+)\)/g)];
    require(padding && homes.length === mapIds.length, 'Unexpected gameplay map contract');

    return homes.map(([, index, playerX, playerY, aiX, aiY, name], order) => {
        const map = prefab(maps, name);
        require(Number(index) === order && map.guid === mapIds[order], 'Stage map order differs: ' + name);
        const docs = documents(name, map.source);
        const components = [...docs.values()].filter(doc => doc.kind === 'MonoBehaviour' &&
            field(doc, 'SpriteRenderer') && field(doc, 'MaxZoom') && field(doc, 'MinZoom'));
        require(components.length === 1, 'Missing Map component: ' + name);
        const component = components[0];
        const renderer = docs.get(fileId(field(component, 'SpriteRenderer')));
        require(renderer?.kind === 'SpriteRenderer' && field(renderer, 'm_DrawMode') === '1' &&
            field(renderer, 'm_GameObject') === field(component, 'm_GameObject'), 'Unexpected map art: ' + name);
        const size = /^\{x: (\d+), y: (\d+)\}$/.exec(field(renderer, 'm_Size'));
        require(size, 'Missing source map sprite dimensions: ' + name);
        const half = size.slice(1).map(value => Number(value) / 2);
        const boundsMax = half.map((value, axis) => value - Number(padding[axis + 1]));

        const borders = [];
        for (const [id, doc] of docs) {
            if (doc.kind !== 'PrefabInstance') continue;
            const base = bordersByGuid.get(guid(field(doc, 'm_SourcePrefab')));
            if (!base) continue;
            const links = [...docs.values()].filter(entry => entry.kind === 'Transform' &&
                fileId(field(entry, 'm_PrefabInstance')) === id);
            require(links.length === 1, 'Unexpected border root: ' + base.name);
            const rootId = fileId(field(links[0], 'm_CorrespondingSourceObject'));
            const parentId = fileId(/m_TransformParent: ([^\r\n]+)/.exec(doc.text)?.[1]);
            const parent = docs.get(parentId);
            require(parent?.kind === 'Transform' &&
                /^\{x: -?0, y: -?0, z: -?0\}$/.test(field(parent, 'm_LocalPosition')) &&
                /^\{x: -?0, y: -?0, z: -?0, w: 1\}$/.test(field(parent, 'm_LocalRotation')) &&
                /^\{x: 1, y: 1, z: [01]\}$/.test(field(parent, 'm_LocalScale')),
            'Non-identity border parent: ' + name);
            const border = readMapBorder(base.name, base.source, base.guid, top, doc.text, rootId);
            const { offset: [x, y], half_extents: [w, h] } = border.shape;
            borders.push({
                prefab_name: base.name, ...border.default_pose,
                corners: [[x-w,y-h], [x+w,y-h], [x+w,y+h], [x-w,y+h]],
            });
        }
        require(borders.length === 4 && new Set(borders.map(entry => entry.prefab_name)).size === 4,
            'Expected four distinct physical borders: ' + name);
        return {
            backdrop: name.toLowerCase(), bounds_max: boundsMax, half_extents: half,
            camera_zoom: ['MinZoom', 'MaxZoom'].map(key => Number(field(component, key))),
            player_home: [Number(playerX), Number(playerY)], ai_home: [Number(aiX), Number(aiY)],
            borders,
        };
    });
}
