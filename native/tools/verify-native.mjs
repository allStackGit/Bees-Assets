#!/usr/bin/env node
// Local, nonmutating verification of the native Bees rewrite.
//
// This is an operator/developer command, not an extra simulation path:
//   node native/tools/verify-native.mjs
//   node native/tools/verify-native.mjs --assets-only
//
// The default runs all Unity-to-native asset checks and the actual Cargo test
// suite. A successful asset-only run does NOT constitute a native build.

import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = resolve(dirname(fileURLToPath(import.meta.url)), '../..');
const checks = [
    'import-unity-ship-colliders.mjs',
    'import-unity-projectile-colliders.mjs',
    'import-unity-asteroid-colliders.mjs',
    'import-unity-asteroid-fragments.mjs',
    'import-unity-box-obstacle-colliders.mjs',
    'import-unity-polygon-obstacle.mjs',
    'import-unity-freeplay-environment.mjs',
    'import-unity-freeplay-hulls.mjs',
];
const flags = process.argv.slice(2);
if (flags.some(flag => flag !== '--assets-only')) {
    process.stderr.write('Usage: node native/tools/verify-native.mjs [--assets-only]\n');
    process.exit(2);
}

function run(label, executable, args) {
    process.stdout.write('\n' + label + '\n');
    const result = spawnSync(executable, args, {
        cwd: root,
        stdio: 'inherit',
        shell: false,
    });
    if (result.error) {
        process.stderr.write(label + ': ' + result.error.message + '\n');
        return false;
    }
    if (result.signal) {
        process.stderr.write(label + ': terminated by ' + result.signal + '\n');
        return false;
    }
    if (result.status !== 0) {
        process.stderr.write(label + ': exit status ' + result.status + '\n');
        return false;
    }
    return true;
}

let assetsPassed = true;
// Keep checking all asset families after a failure to reveal which authored
// Unity source differs. A failed family may not pass silently on to Cargo.
for (const check of checks) {
    const label = 'Verify authored assets: ' + check;
    const args = [resolve(root, 'native', 'tools', check), '--check'];
    if (!run(label, process.execPath, args)) assetsPassed = false;
}

// Rebuild presentation assets into an isolated temporary directory and
// compare them byte-for-byte with the files consumed by the native client.
// This catches stale converted artwork without ever rewriting tracked assets.
const staged = mkdtempSync(join(tmpdir(), 'bees-native-assets-'));
try {
    const expected = [
        'map-backgrounds.rgba', 'map-fog.rgba', 'dialogue-portraits.rgba',
        'ship-sprites.rgba', 'beacon-enemy.rgba', 'projectile-sprites.rgba',
        'projectile-impacts.rgba', 'asteroid-sprites.rgba', 'asteroid-cracked-sprites.rgba',
        'mining-asteroid-sprites.rgba', 'asteroid-piece-sprites.rgba', 'terrain-sprites.rgba',
        'asteroid-plumes.rgba', 'asteroid-plume-768.rgba', 'asteroid-plume-1024.rgba',
        'ship-animations.rgba',
        'ship-remains.rgba', 'carrier-decks.rgba', 'queen-parts.rgba',
        'ship-effects.rgba', 'queen-explosion.rgba',
    ];
    const args = ['native/tools/import-ship-sprites.py'];
    const outputFlags = [
        '--map-background-output', '--map-fog-output', '--portrait-output',
        '--ship-output', '--beacon-output', '--projectile-output',
        '--projectile-impact-output', '--asteroid-output', '--cracked-asteroid-output',
        '--mining-asteroid-output', '--asteroid-piece-output', '--terrain-output', '--asteroid-plume-output',
        '--asteroid-plume-768-output', '--asteroid-plume-1024-output', '--animation-output',
        '--remains-output', '--deck-output', '--queen-output', '--effects-output',
        '--queen-explosion-output',
    ];
    for (let index = 0; index < expected.length; index++) {
        args.push(outputFlags[index], join(staged, expected[index]));
    }
    const python = process.platform === 'win32' ? 'python' : 'python3';
    let visualsPassed = run('Rebuild authored ship and presentation artwork', python, args);
    visualsPassed = run('Rebuild authored Fire Tank artwork', python,
        ['native/tools/import-fire-tank-sprites.py', '--output-dir', staged]) && visualsPassed;
    visualsPassed = run('Rebuild native UI font atlas', python,
        ['native/tools/import-ui-font.py', '--output', join(staged, 'ui-font.alpha')]) && visualsPassed;
    if (visualsPassed) {
        for (const filename of [...expected,
            'fire-tank-body.rgba', 'fire-tank-smoke.rgba',
            'fire-tank-debris.rgba', 'ui-font.alpha']) {
            const stagedPath = join(staged, filename);
            try {
                const generated = readFileSync(stagedPath);
                const packaged = readFileSync(resolve(root, 'native/assets', filename));
                if (generated.equals(packaged)) continue;
                process.stderr.write(`Native presentation asset is stale: ${filename}\n`);
                visualsPassed = false;
            } catch (error) {
                process.stderr.write(`Native presentation asset is missing: ${filename} (${error.message})\n`);
                visualsPassed = false;
            }
        }
    }
    if (!visualsPassed) assetsPassed = false;
} finally {
    rmSync(staged, { recursive: true, force: true });
}

if (!assetsPassed) {
    process.stderr.write('\nNative verification failed: an asset catalog is not synchronized.\n');
    process.exit(1);
}
if (flags.includes('--assets-only')) {
    process.stdout.write('\nAsset catalogs match their Unity sources (Rust NOT checked).\n');
    process.exit(0);
}

const cargo = process.platform === 'win32' ? 'cargo.exe' : 'cargo';
if (!run('Compile and test shared native Rust simulation',
    cargo, ['test', '--manifest-path', 'native/Cargo.toml', '--workspace', '--all-targets']))
{
    process.stderr.write(
        '\nCargo verification failed or cargo was unavailable. ' +
        'No native compilation/test success can be claimed.\n',
    );
    process.exit(1);
}
process.stdout.write(
    '\nAuthored assets and native Rust tests passed. ' +
    'Unity/Physics2D gameplay parity still requires live evaluation.\n',
);
