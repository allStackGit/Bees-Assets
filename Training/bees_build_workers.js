#!/usr/bin/env node
'use strict';

// Compile distributable Unity RL worker binaries without starting BeesServer,
// changing run state, or publishing an unqualified training release.
const crypto = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const {
    exists,
    getGitShortSha,
    paths,
    readText,
    resolveCommand,
    resolveUnityEditor,
    runSync,
} = require('./operator/common');
const {unityWorkerTreeSha256}=require('./experiment_hub_bees_worker_identity');
const {
    assertUnityProjectAvailableForBatchBuild,
    invokeUnityBuild,
    packageBuild,
} = require('./operator/build');

const TARGETS = Object.freeze({
    linux: {
        method: 'BeesCommandLineBuild.BuildLinuxRl',
        entrypoint: 'Bees RL Training.x86_64',
        folder: 'Linux',
        archive: 'rl-linux.zip',
        platform: 'LinuxPlayer',
    },
    windows: {
        method: 'BeesCommandLineBuild.BuildWindowsRl',
        entrypoint: 'Bees RL Training.exe',
        folder: 'Windows',
        archive: 'rl-windows.zip',
        platform: 'WindowsPlayer',
    },
});

function usage() {
    return [
        'Usage: node Training/bees_build_workers.js [--platform linux|windows|both]',
        '       [--unity-editor /absolute/path/to/Editor/Unity] [--python EXECUTABLE]',
        '       [--install-root /absolute/worker/install/root] [--activate]',
        '       [--runtime-only] (reuse the currently installed Unity player release)',
        '       [--settings-snapshot /absolute/bees-training-settings.json]',
        '       [--inventory /absolute/private/machines.json] [--machine ID]...',
        '       [--apply] [--activate]',
        '',
        'Builds one or both Unity RL simulation workers, packages ZIPs and writes',
        'an artifact manifest under ../Builds/OfflineWorkers/. No server, learner,',
        'experiment, checkpoint, remote worker or active release is modified.',
        'The Windows target requires Windows Build Support installed in Unity.',
        'Every build also packages the exact matching Bees Python learner/actor runtime.',
        'Dedicated releases require a frozen global settings snapshot. Capture it explicitly',
        'with Training/bees_capture_training_settings.js; subsequent builds reuse it.',
        'With --install-root, verifies and installs the host-platform player locally.',
        'Only an explicit --activate selects it for future Hub agent starts.',
        'With --inventory, builds then previews distribution to selected machines.',
        '--apply installs on remote machines; --apply --activate also selects the',
        'release after every selected remote installation has been verified.',
        'Local --install-root may be combined with --inventory --apply:',
        'the local player is installed first, but activated last after remote success.',
    ].join('\n');
}

function options(argv) {
    const result = { platform: 'linux', editor: '', python: '', installRoot: '',
        inventory: '', machines: [], apply: false, activate: false, runtimeOnly: false,
        settingsSnapshot: path.join(paths.beesRoot,'TrainingSettings','bees-training-settings.json') };
    for (let i = 0; i < argv.length; i++) {
        if (argv[i] === '-h' || argv[i] === '--help') return { help: true };
        const name = argv[i], value = argv[i + 1];
        if (name === '--platform' && value) {
            if (!['linux', 'windows', 'both'].includes(value)) {
                throw Error('Expected --platform linux, windows, or both.');
            }
            result.platform = value;
        } else if (name === '--unity-editor' && value) {
            if (!path.isAbsolute(value)) throw Error('--unity-editor must be an absolute path.');
            result.editor = value;
        } else if (name === '--python' && value) {
            result.python = value;
        } else if (name === '--install-root' && value) {
            if (!path.isAbsolute(value)) throw Error('--install-root must be an absolute path.');
            result.installRoot = path.resolve(value);
        } else if (name === '--settings-snapshot' && value) {
            if(!path.isAbsolute(value))throw Error('--settings-snapshot must be absolute.');
            result.settingsSnapshot=path.resolve(value);
        } else if (name === '--inventory' && value) {
            if (!path.isAbsolute(value)) throw Error('--inventory must be an absolute path.');
            result.inventory = path.resolve(value);
        } else if (name === '--machine' && value) {
            if (!/^[a-z][a-z0-9_-]{0,47}$/.test(value))
                throw Error('--machine requires an enrolled machine ID.');
            if (result.machines.includes(value))
                throw Error('--machine cannot be selected twice: '+value);
            result.machines.push(value);
        } else if (name === '--runtime-only') {
            result.runtimeOnly = true;
            continue;
        } else if (name === '--apply') {
            result.apply = true;
            continue;
        } else if (name === '--activate') {
            result.activate = true;
            continue;
        } else {
            throw Error('Unknown or incomplete argument: ' + name + '\n' + usage());
        }
        i++;
    }
    if (result.runtimeOnly && !result.installRoot)
        throw Error('--runtime-only requires the local installed base release (--install-root).');
    if (result.installRoot && result.inventory && !result.apply)
        throw Error('Local --install-root with remote --inventory requires --apply.');
    if (result.machines.length && !result.inventory)
        throw Error('--machine requires --inventory.');
    if (result.apply && !result.inventory)
        throw Error('--apply requires --inventory.');
    if (result.activate && !result.installRoot && !(result.inventory && result.apply))
        throw Error('--activate requires --install-root or --inventory --apply.');
    return result;
}

function projectVersion() {
    const required = [
        path.join(paths.beesRoot, 'ProjectSettings', 'ProjectVersion.txt'),
        path.join(paths.beesRoot, 'Packages', 'manifest.json'),
        path.join(paths.assetsRoot, 'Editor', 'BeesCommandLineBuild.cs'),
    ];
    const missing = required.filter(file => !exists(file));
    if (missing.length) {
        throw Error(
            'The Unity project is incomplete. The repository checkout must be ' +
            'the Assets/ directory of a complete Unity project (with sibling ' +
            'Packages/ and ProjectSettings/). Missing:\n' + missing.join('\n')
        );
    }
    const text = readText(required[0]);
    const match = text.match(/^m_EditorVersion:\s*(\S+)/m);
    if (!match) throw Error('ProjectSettings/ProjectVersion.txt has no Unity Editor version.');
    return match[1];
}

// Unity generates .meta for tracked, non-game Hub tooling and external .NET
// helper projects. Their auto-GUIDs are not source inputs for the game.
// Exclude only metadata paths that are themselves NOT tracked in Git;
// tracked Unity/game metadata and actual source always retain their source
// identity, even on subsequent builds after the first Editor import.
function initialToolMetadata() {
    const result=runSync('git',['ls-files','-z','--','Training'],{
        cwd:paths.assetsRoot,timeout:30000,maxBuffer:16*1024*1024,check:false,
    });
    if(result.status!==0)
        throw Error('Cannot inspect tracked tooling before Unity compilation.');
    const tracked=new Set(String(result.stdout||'').split('\0').filter(Boolean));
    const ignored=new Set();
    const externalDirs=['experiment_hub_windows_owner',
        'experiment_hub_windows_service','experiment_legacy_evaluator','systemd'];
    for(const name of tracked) {
        const standalone=externalDirs.some(dir=>name.startsWith('Training/'+dir+'/'));
        if(!standalone&&
            !/^Training\/[^/]+\.(?:js|py|md|svg|html|json|sh|cmd|ps1)$/i.test(name)&&
            !['Training/Dockerfile.tinybrains-rocm-node',
                'Training/experiment_hub_bees_rocm.Dockerfile',
                'Training/experiment_hub_bees_rocm_next.Dockerfile',
                'Training/experiment_hub_tinybrains_gpu_evaluator.Dockerfile'].includes(name))
            continue;
        if(name.endsWith('.meta'))continue;
        const candidates=[name];
        if(standalone) {
            let dir=path.posix.dirname(name);
            while(dir!=='Training') {
                candidates.push(dir);
                dir=path.posix.dirname(dir);
            }
        }
        for(const candidate of candidates) {
            const meta=candidate+'.meta';
            if(!tracked.has(meta))ignored.add(meta);
        }
    }
    return ignored;
}
function dirtySource(ignoredMeta=new Set()) {
    const result = runSync('git', ['status', '--porcelain', '--untracked-files=normal','--',
        '.',...protectedExclusions()], {
        cwd: paths.assetsRoot,
        timeout: 30000,
        maxBuffer: 2 * 1024 * 1024,
        check: false,
    });
    if(result.status!==0)return null;
    return String(result.stdout||'').split(/\r?\n/).filter(Boolean)
        .some(line=>!line.startsWith('?? ')||
            !ignoredMeta.has(line.slice(3)));
}

async function sha256(file) {
    const hash = crypto.createHash('sha256');
    for await (const chunk of fs.createReadStream(file)) hash.update(chunk);
    return hash.digest('hex');
}

// The same manifest must never describe Linux and Windows players compiled
// from two different dirty checkout states. Git HEAD identifies committed
// sources; hash modified/untracked Assets plus the entire Unity package and
// project-settings trees before and after both target builds.
const PROTECTED=new Set(['results','.results','Demonstrations','Logs','TrainingHistory~']);
const protectedPath=name=>name.split(/[\\/]/).some(part=>PROTECTED.has(part));
const protectedExclusions=()=>[...PROTECTED].flatMap(name=>[
    ':(exclude)'+name+'/**',
    ':(exclude)**/'+name+'/**',
]);
async function sourceSnapshot(ignoredMeta=new Set()) {
    const names=new Set();
    for(const args of [
        ['diff','--name-only','-z','HEAD','--','.',...protectedExclusions()],
        ['ls-files','--others','--exclude-standard','-z','--',
            '.',...protectedExclusions()],
    ]) {
        const result=runSync('git',args,{
            cwd:paths.assetsRoot,timeout:60000,maxBuffer:16*1024*1024,
            check:false,
        });
        if(result.status!==0)
            throw Error('Cannot capture the exact modified Unity source inventory.');
        for(const name of String(result.stdout||'').split('\0')) {
            if(name&&!protectedPath(name)&&
                !(args[0]==='ls-files'&&ignoredMeta.has(name)))names.add(name);
        }
    }
    const hashes=[];
    const add=async (root,prefix,name)=>{
        const relative=name.split(path.sep).join('/');
        if(protectedPath(relative))return;
        const absolute=path.join(root,name);
        const st=fs.existsSync(absolute)?fs.lstatSync(absolute):null;
        if(st===null){hashes.push([prefix+relative,'deleted']);return;}
        if(!st.isFile()||st.isSymbolicLink())
            throw Error('Unity build source is not a regular file: '+prefix+relative);
        hashes.push([prefix+relative,st.size,await sha256(absolute)]);
    };
    for(const name of [...names].sort())await add(paths.assetsRoot,'Assets/',name);
    const projectRoot=paths.beesRoot;
    for(const folder of ['Packages','ProjectSettings']) {
        const base=path.join(projectRoot,folder);
        if(!fs.existsSync(base)||!fs.statSync(base).isDirectory())
            throw Error('Unity source snapshot is missing '+folder);
        const files=[];
        const pending=[''];
        while(pending.length) {
            const rel=pending.shift();
            for(const entry of fs.readdirSync(path.join(base,rel),{withFileTypes:true})) {
                const sub=path.join(rel,entry.name);
                if(protectedPath(sub))continue;
                if(entry.isSymbolicLink())
                    throw Error('Unity source snapshots cannot follow package/project symlinks.');
                if(entry.isDirectory())pending.push(sub);
                else if(entry.isFile())files.push(sub);
                else throw Error('Unity project source contains an unsupported filesystem entry.');
            }
        }
        for(const name of files.sort())await add(base,folder+'/',name);
    }
    hashes.sort((a,b)=>a[0]<b[0]?-1:a[0]>b[0]?1:0);
    return {sha256:crypto.createHash('sha256')
        .update(JSON.stringify(hashes)).digest('hex'),
        files:new Map(hashes.map(([name,...identity])=>[name,JSON.stringify(identity)]))};
}

async function build(argv = process.argv.slice(2)) {
    const arg = options(argv);
    if (arg.help) {
        console.log(usage());
        return null;
    }
    if (arg.inventory && process.platform !== 'linux')
        throw Error('Remote Unity distribution from the build command requires a Linux SSH operator host.');
    const python = arg.python
        ? resolveCommand(arg.python)
        : resolveCommand(process.platform === 'win32' ? 'python' : 'python3');
    if (arg.runtimeOnly) return buildRuntimeOnly(arg,python);
    const version = projectVersion();
    const {readSnapshot}=require('./bees_capture_training_settings');
    const settings=readSnapshot(arg.settingsSnapshot,paths.assetsRoot);
    console.log('Frozen training settings: '+crypto.createHash('sha256').update(settings).digest('hex'));
    const editor = resolveUnityEditor({ unityEditor: arg.editor });
    assertUnityProjectAvailableForBatchBuild();
    require('./bees_mlagents_arena_patch').prepare(paths.beesRoot);
    // Resolve the required embedded package before taking the source snapshot.
    fs.mkdirSync(paths.runtimeRoot,{recursive:true});
    const log=path.join(paths.runtimeRoot,'independent-arena-import.log');
    console.log('Importing and compiling pinned independent-arena ML-Agents package.');
    runSync(editor,['-batchmode','-nographics','-quit','-projectPath',paths.beesRoot,
        '-executeMethod','BeesCommandLineBuild.ValidateIndependentArenaPackage','-logFile',log],
        {cwd:paths.beesRoot,stdio:'inherit'});

    return buildPreparedWorkers(arg,{version,settings,editor,python});
}

// Unity's URP preprocessor can serialize these tracked assets during a
// player build. Accept the resulting source only if every target proves it
// was already present before player content compilation. Otherwise retain
// the bounded rebuild from the normalized source.
const UNITY_RENDER_SERIALIZATION_PATHS=new Set([
    'Assets/Settings/UniversalRP.asset',
    'Assets/UniversalRenderPipelineGlobalSettings.asset',
]);

async function buildPreparedWorkers(arg,{version,settings,editor,python},normalized=null) {
    const targets = arg.platform === 'both'
        ? [TARGETS.linux, TARGETS.windows]
        : [TARGETS[arg.platform]];
    const hostPlatform = process.platform === 'linux' ? 'linux'
        : process.platform === 'win32' ? 'windows' : null;
    if (arg.installRoot) {
        if (!hostPlatform || !targets.includes(TARGETS[hostPlatform]))
            throw Error('--install-root requires building the worker for this host OS.');
        const prefix = paths.beesRoot.endsWith(path.sep) ? paths.beesRoot
            : paths.beesRoot + path.sep;
        if (arg.installRoot === paths.beesRoot || arg.installRoot.startsWith(prefix))
            throw Error('--install-root must be outside the Unity project tree.');
    }
    const commit = getGitShortSha();
    const ignoredMeta=initialToolMetadata();
    const sourceDirty = dirtySource(ignoredMeta);
    if(sourceDirty===null)
        throw Error('Cannot establish the Unity source status before building workers.');
    const initialSource=await sourceSnapshot(ignoredMeta);
    const sourceFingerprint=initialSource.sha256;
    const packagesManifest = path.join(paths.beesRoot, 'Packages', 'manifest.json');
    const packagesSha = await sha256(packagesManifest);
    if(normalized&&(commit!==normalized.commit||
        sourceFingerprint!==normalized.sha256||
        packagesSha!==normalized.packagesSha||
        sourceDirty!==normalized.dirty))
        throw Error('Unity source changed after render-pipeline normalization; no release was published.');
    const timestamp = new Date().toISOString().replace(/[-:]/g, '').replace(/\.\d{3}Z$/, 'Z');
    const buildId = 'offline-unity-' + timestamp + '-' + commit + '-' +
        crypto.randomBytes(3).toString('hex');
    const root = path.join(paths.buildsRoot, 'OfflineWorkers', buildId);
    fs.mkdirSync(root, { recursive: true });
    console.log('Building Bees Unity ' + version + ' workers: ' +
        targets.map(target => target.platform).join(', '));
    console.log('Output: ' + root);
    const artifacts = [];
    const renderCheckpoints = [];

    for (const target of targets) {
        const folder = path.join(root, target.folder);
        const checkpoint = path.join(root, target.folder + '-render-source.txt');
        renderCheckpoints.push(checkpoint);
        await invokeUnityBuild(
            editor, target.method, folder, target.entrypoint,
            buildId + '-' + target.folder.toLowerCase() + '.log', null, checkpoint,
        );
        // Dedicated players run many independent simulations on one host.
        // The engine otherwise creates one asset-GC helper per host core
        // in every player, even though the pooled training scene rarely
        // unloads assets. Set the documented standalone boot option before
        // hashing the complete immutable player tree.
        const boot=path.join(folder,path.parse(target.entrypoint).name+'_Data','boot.config');
        if(!fs.lstatSync(boot).isFile())throw Error('Missing regular Unity worker boot.config.');
        const bootConfig=fs.readFileSync(boot,'utf8');
        const newline=bootConfig.includes('\r\n')?'\r\n':'\n';
        const lines=bootConfig.split(/\r?\n/).filter(line=>!/^gc-helper-count\s*=/.test(line));
        while(lines.length&&!lines.at(-1))lines.pop();
        lines.push('gc-helper-count=1');
        fs.writeFileSync(boot,lines.join(newline)+newline,'utf8');
        fs.writeFileSync(path.join(folder,'bees-training-settings.json'),settings,{flag:'wx'});
        const archive = path.join(root, target.archive);
        const entrypoint=path.join(folder,target.entrypoint);
        // Reject redirected/native build content before the ZIP packager can
        // follow a symlink. Check again after packaging so the manifest never
        // pins a player tree that changed while its archive was being written.
        const playerTree=unityWorkerTreeSha256(entrypoint);
        packageBuild(python, folder, archive, target.entrypoint);
        if(unityWorkerTreeSha256(entrypoint)!==playerTree)
            throw Error('Unity worker files changed during archive packaging; no release was published.');
        const stat = fs.statSync(archive);
        artifacts.push({
            role: 'dedicated',
            platform: target.platform,
            folder: target.folder,
            archive: target.archive,
            entrypoint: target.entrypoint,
            archive_sha256: await sha256(archive),
            archive_bytes: stat.size,
            player_tree_sha256: playerTree,
        });
    }

    // Freeze the actual Python learner/actor code from the same Assets
    // snapshot as both Unity players. The WAN runtime is a content-addressed
    // source release, never whatever an actor's checkout happens to contain.
    const runtimeArchive=path.join(root,'bees-runtime.zip');
    const runtimeTool=path.join(paths.assetsRoot,'Training','bees_release_runtime.py');
    const packaged=runSync(python,['-B',runtimeTool,'package',
        '--assets-root',paths.assetsRoot,'--output',runtimeArchive,
        '--build-id',buildId,'--source-commit',commit],{
        cwd:paths.assetsRoot,timeout:120000,maxBuffer:1024*1024,
    });
    const runtime=JSON.parse(String(packaged.stdout||''));
    if(runtime.archive!==runtimeArchive||runtime.build_id!==buildId||
        runtime.source_commit!==commit||
        !/^[0-9a-f]{64}$/.test(String(runtime.archive_sha256||''))||
        !/^[0-9a-f]{64}$/.test(String(runtime.runtime_version||''))||
        runtime.archive_sha256!==(await sha256(runtimeArchive))||
        runtime.archive_size_bytes!==fs.statSync(runtimeArchive).size)
        throw Error('Compiled Bees runtime ZIP failed immutable source provenance verification.');

    const finalSource=await sourceSnapshot(ignoredMeta);
    const changes=[];
    const headUnchanged=getGitShortSha()===commit;
    const packagesUnchanged=(await sha256(packagesManifest))===packagesSha;
    const finalDirty=dirtySource(ignoredMeta);
    if(!headUnchanged)changes.push('Git HEAD changed');
    if(!packagesUnchanged)changes.push('Packages/manifest.json changed');
    if(finalDirty!==sourceDirty)changes.push('Git dirty status changed');
    const changedPaths=[];
    if(finalSource.sha256!==sourceFingerprint) {
        const names=new Set([...initialSource.files.keys(),...finalSource.files.keys()]);
        for(const name of [...names].sort())
            if(initialSource.files.get(name)!==finalSource.files.get(name))
                changedPaths.push(name);
        changes.push(...changedPaths);
        if(!changedPaths.length)changes.push('Source fingerprint changed');
    }
    const renderOnly=headUnchanged&&packagesUnchanged&&finalDirty!==null&&
        changedPaths.length&&changedPaths.every(name=>
            UNITY_RENDER_SERIALIZATION_PATHS.has(name)&&
            finalSource.files.get(name)!==JSON.stringify(['deleted'])&&
            fs.lstatSync(path.join(paths.beesRoot,name)).isFile());
    let renderProven=false;
    if(renderOnly) {
        const expected=[];
        for(const name of UNITY_RENDER_SERIALIZATION_PATHS) {
            const absolute=path.join(paths.beesRoot,name);
            const stat=fs.lstatSync(absolute);
            if(!stat.isFile())throw Error('Invalid render-pipeline source: '+name);
            const digest=await sha256(absolute);
            if(finalSource.files.has(name)&&
                finalSource.files.get(name)!==JSON.stringify([stat.size,digest]))
                throw Error('Render-pipeline source changed after final fingerprint: '+name);
            expected.push(digest);
        }
        // Each Unity process records the exact saved source after URP's
        // preprocessor and before content compilation. Never combine a
        // Linux player with a Windows player built against different bytes.
        renderProven=renderCheckpoints.every(file=>
            fs.existsSync(file)&&fs.lstatSync(file).isFile()&&
            fs.statSync(file).size<1024&&
            JSON.stringify(fs.readFileSync(file,'utf8').trim().split(/\r?\n/))===
                JSON.stringify(expected));
        if(renderProven) {
            console.log('Unity normalized render-pipeline settings before player compilation:\n'+
                changedPaths.map(name=>'  '+name).join('\n')+
                '\nAll requested players used the verified final render source; no duplicate build needed.');
        } else if(!normalized) {
            console.log('Unity serialized render-pipeline settings without a matching pre-content checkpoint:\n'+
                changedPaths.map(name=>'  '+name).join('\n')+
                '\nFirst candidate remains unpublished. Rebuilding all requested targets from the normalized source.');
            return buildPreparedWorkers(arg,{version,settings,editor,python},{
                commit,sha256:finalSource.sha256,packagesSha,dirty:finalDirty,
            });
        }
    }
    if(changes.length&&!renderProven) {
        throw Error('Unity source or project packages changed during the worker build; artifacts were not published.\n'+
            changes.slice(0,30).map(name=>'  '+name).join('\n')+
            (changes.length>30?'\n  ... '+(changes.length-30)+' more changes':''));
    }
    const manifest = {
        schema_version: 1,
        kind: 'offline-unity-workers',
        deployment_status: 'unpublished',
        build_id: buildId,
        created_utc: new Date().toISOString(),
        source_commit: commit,
        source_dirty: finalDirty,
        source_snapshot_sha256: finalSource.sha256,
        unity_version: version,
        packages_manifest_sha256: packagesSha,
        artifacts,
        runtime:{
            archive:'bees-runtime.zip',
            archive_sha256:runtime.archive_sha256,
            archive_bytes:runtime.archive_size_bytes,
            runtime_version:runtime.runtime_version,
        },
    };
    return publishWorkerBuild(arg,python,root,manifest);
}

async function buildRuntimeOnly(arg,python) {
    const installer=path.join(paths.assetsRoot,'Training','bees_hub_worker_install.py');
    const base=JSON.parse(String(runSync(python,['-B',installer,'current','--root',arg.installRoot],{
        cwd:paths.assetsRoot,timeout:180000,maxBuffer:1024*1024,
    }).stdout||'').trim());
    const baseManifest=JSON.parse(fs.readFileSync(base.manifest_path,'utf8'));
    if (await sha256(base.manifest_path)!==base.release_sha256 || !base.runtime_version)
        throw Error('Runtime-only build requires a verified installed runtime and player release.');
    // Reject uncommitted runtime sources (including new modules). Unity
    // assets are deliberately not rebuilt or represented as new player bytes.
    const status=()=>String(runSync('git',['status','--porcelain','--untracked-files=all','--','Training'],{
        cwd:paths.assetsRoot,timeout:30000,maxBuffer:16*1024*1024,
    }).stdout||'');
    const mutableRuntime=()=>status().split(/\r?\n/).some(line=>
        /Training\/[^/]+\.(?:py|txt|yaml|json)(?:"|$)/.test(line));
    if(mutableRuntime())throw Error('Commit training runtime source changes before packaging.');
    const commit=getGitShortSha();
    const buildId='offline-runtime-'+new Date().toISOString().replace(/[-:]/g,'').replace(/\.\d{3}Z$/,'Z')+
        '-'+commit+'-'+crypto.randomBytes(3).toString('hex');
    const root=path.join(paths.buildsRoot,'OfflineWorkers',buildId);
    fs.mkdirSync(root,{recursive:true});
    const archive=path.join(root,'bees-runtime.zip');
    const packager=path.join(paths.assetsRoot,'Training','bees_release_runtime.py');
    const packaged=JSON.parse(String(runSync(python,['-B',packager,'package',
        '--assets-root',paths.assetsRoot,'--output',archive,'--build-id',buildId,'--source-commit',commit],{
        cwd:paths.assetsRoot,timeout:120000,maxBuffer:1024*1024,
    }).stdout||''));
    if(getGitShortSha()!==commit||mutableRuntime()||packaged.source_commit!==commit||
        packaged.build_id!==buildId||packaged.archive!==archive||
        packaged.archive_sha256!==await sha256(archive)||packaged.archive_size_bytes!==fs.statSync(archive).size||
        !/^[0-9a-f]{64}$/.test(String(packaged.runtime_version||'')))
        throw Error('Runtime-only build source or archive identity changed.');
    const manifest={...baseManifest,build_id:buildId,created_utc:new Date().toISOString(),
        source_commit:commit,reused_player_release_sha256:base.release_sha256,
        player_source_commit:baseManifest.player_source_commit||baseManifest.source_commit,
        runtime:{archive:'bees-runtime.zip',archive_sha256:packaged.archive_sha256,
            archive_bytes:packaged.archive_size_bytes,runtime_version:packaged.runtime_version}};
    console.log('Packaging updated Python runtime; retaining the exact verified Unity player release '+base.release_sha256);
    return publishWorkerBuild(arg,python,root,manifest);
}

async function publishWorkerBuild(arg,python,root,manifest) {
    const artifacts=manifest.artifacts;
    const hostPlatform=process.platform==='linux'?'linux':process.platform==='win32'?'windows':null;
    const manifestPath = path.join(root, 'worker-build-manifest.json');
    fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + os.EOL, {
        encoding: 'utf8',
        flag: 'wx',
    });
    console.log('Worker build completed. Manifest: ' + manifestPath);
    console.log('These artifacts have not been published to any training cluster.');
    const releaseSha=await sha256(manifestPath);
    if (arg.installRoot) {
        const installer = path.join(paths.assetsRoot, 'Training',
            'bees_hub_worker_install.py');
        // If distributing remotely as well, do not select the new Halifax
        // worker until every remote machine has installed and activated it.
        const activateLocalNow=arg.activate&&!arg.inventory;
        const command = [
            '-B', installer, 'install',
            '--root', arg.installRoot,
            '--manifest', manifestPath,
            ...(manifest.reused_player_release_sha256?[]:['--archive',path.join(root,TARGETS[hostPlatform].archive)]),
            ...(activateLocalNow ? ['--activate'] : []),
        ];
        const receipt = JSON.parse(String(runSync(python, command, {
            cwd: paths.assetsRoot, timeout: 180000, maxBuffer: 1024 * 1024,
        }).stdout || '').trim());
        const matching = artifacts.find(artifact =>
            artifact.platform === TARGETS[hostPlatform].platform);
        if (receipt.release_sha256 !== releaseSha ||
            receipt.platform !== matching.platform ||
            receipt.player_tree_sha256 !== matching.player_tree_sha256 ||
            receipt.runtime_version !== manifest.runtime.runtime_version ||
            receipt.runtime_sha256 !== manifest.runtime.archive_sha256 ||
            (activateLocalNow && receipt.activated !== true))
            throw Error('Local Unity worker installer did not return the expected verified release receipt.');
        console.log('Host worker release installed: ' + receipt.release_sha256);
        if (activateLocalNow)
            console.log('Host worker release selected; the Hub agent adopts it at a safe idle boundary.');
    }
    if (arg.inventory) {
        // Do not repackage or infer a release from an older build. The trusted
        // distributor verifies this invocation's manifest and both archive
        // identities, then stages ALL selected hosts before any activation.
        const distributor=path.join(paths.assetsRoot,'Training',
            'bees_hub_worker_distribute.py');
        console.log('Distributing this verified Unity build to the approved machine inventory.');
        runSync(python,['-B',distributor,
            '--manifest',manifestPath,'--inventory',arg.inventory,
            ...arg.machines.flatMap(machine=>['--machine',machine]),
            ...(arg.apply?['--apply']:[]),
            ...(arg.activate?['--activate']:[])],{
            cwd:paths.assetsRoot,stdio:'inherit',
        });
        console.log(arg.apply
            ?'Remote Unity release installed'+(arg.activate?' and activated.':'.')
            :'Remote Unity distribution plan completed; no machine changed.');
    }
    if (arg.installRoot && arg.inventory && arg.activate) {
        const installer=path.join(paths.assetsRoot,'Training',
            'bees_hub_worker_install.py');
        const receipt=JSON.parse(String(runSync(python,[
            '-B',installer,'activate',
            '--root',arg.installRoot,'--release',releaseSha,
        ],{cwd:paths.assetsRoot,timeout:180000,maxBuffer:1024*1024})
            .stdout||'').trim());
        if(receipt.release_sha256!==releaseSha||receipt.activated!==true)
            throw Error('Local Unity activation did not confirm the remotely installed release.');
        console.log('Halifax worker activated after verified remote distribution.');
    }
    return manifest;
}

if (require.main === module) {
    build().catch(error => {
        console.error(error && error.stack ? error.stack : String(error));
        process.exitCode = 1;
    });
}

module.exports = { build, options, projectVersion, TARGETS };
