#!/usr/bin/env node
'use strict';

// Dedicated machine-local periodic updater. It is not an experiment owner.
// Signed-in tailnet + Hub machine credential authorize versioned source
// artifacts; SHA-256 verifies every downloaded byte before extraction.
const fs=require('node:fs');
const path=require('node:path');
const http=require('node:http');
const {Transform}=require('node:stream');
const {pipeline}=require('node:stream/promises');
const crypto=require('node:crypto');
const {spawnSync}=require('node:child_process');
const net=require('node:net');
const {discoverNvidiaGpus,discoverAmdGpus}=require('./experiment_hub_gpu_inventory');
const isTailnetIPv4=value=>{
    if(net.isIP(value)!==4)return false;
    const octets=value.split('.').map(Number);
    return octets[0]===100&&octets[1]>=64&&octets[1]<=127;
};
const ID=/^[a-z][a-z0-9_-]{0,47}$/;
const SHA=/^[0-9a-f]{40}$/;
const HASH=/^[0-9a-f]{64}$/;
const TERMINAL=new Set(['finished','failed','stopped']);
const MAX=512*1024*1024;
const SERVICE=process.platform==='win32'?'Bees-ExperimentHub-agent':
    'bees-experiment-hub-agent.service';
function exec(program,args,options={}) {
    const call=spawnSync(program,args,{encoding:'utf8',timeout:240000,
        maxBuffer:1024*1024,windowsHide:true,...options});
    if(call.error||call.status!==0)
        throw Error(program+' failed: '+String(call.error?.message||
            call.stderr||call.stdout||call.status).slice(0,250));
    return call.stdout.trim();
}
function save(file,content) {
    const temp=file+'.'+process.pid+'.tmp';
    try {
        fs.writeFileSync(temp,content,{flag:'wx',mode:0o600});
        fs.renameSync(temp,file);
    }finally{try{fs.unlinkSync(temp);}catch{}}
}
function config(file) {
    if(!fs.statSync(file).isFile()||fs.lstatSync(file).isSymbolicLink())
        throw Error('Private worker environment file must be a regular file.');
    const lines=fs.readFileSync(file,'utf8').split(/\r?\n/);
    const values={};
    for(const line of lines) {
        if(!line||line.startsWith('#'))continue;
        const index=line.indexOf('=');
        if(index<1)throw Error('Invalid environment file');
        const name=line.slice(0,index),value=line.slice(index+1);
        if(!/^EXPERIMENT_HUB_[A-Z0-9_]+$/.test(name)||Object.hasOwn(values,name)||
            /[\r\n\x00]/.test(value))throw Error('Invalid private environment field.');
        values[name]=value;
    }
    return values;
}
function sourcePath(env,root) {
    const url=new URL(env.EXPERIMENT_HUB_URL||'');
    if(url.protocol!=='http:'||url.port!=='7149'||
        (!isTailnetIPv4(url.hostname)&&!['127.0.0.1','localhost'].includes(url.hostname))||
        url.username||url.password||url.search||url.hash||!['/',''].includes(url.pathname))
        throw Error('Updater requires the restricted Hub Tailscale endpoint.');
    if(!ID.test(env.EXPERIMENT_HUB_MACHINE_ID||'')||
        !HASH.test(env.EXPERIMENT_HUB_AGENT_TOKEN||''))
        throw Error('Updater has no valid enrolled machine identity.');
    if(!path.isAbsolute(root)||!fs.statSync(root).isDirectory())
        throw Error('Updater requires an installed absolute local root.');
    return url;
}
function request(base,env,method,route,query=null,body=null,max=65536) {
    return new Promise((resolve,reject)=>{
        const url=new URL('/api/hub/agent/releases'+route,base);
        url.searchParams.set('machine_id',env.EXPERIMENT_HUB_MACHINE_ID);
        for(const [key,value] of Object.entries(query||{}))url.searchParams.set(key,value);
        const payload=body===null?null:Buffer.from(JSON.stringify(body),'utf8');
        const req=http.request(url,{method,timeout:30000,
            headers:{'x-hub-agent-token':env.EXPERIMENT_HUB_AGENT_TOKEN,
                ...(payload?{'content-type':'application/json','content-length':payload.length}:{})}},
        res=>{
            if(res.statusCode!==200){res.resume();return reject(Error('Hub release HTTP '+res.statusCode));}
            const data=[];let length=0;
            res.on('data',b=>{length+=b.length;if(length>max)req.destroy(Error('Release response too large.'));
                else data.push(b);});
            res.on('end',()=>{try{resolve(JSON.parse(Buffer.concat(data).toString('utf8')));}
                catch(e){reject(e);}});
            res.on('error',reject);
        });
        req.on('timeout',()=>req.destroy(Error('Hub release request timed out.')));
        req.on('error',reject);
        req.end(payload);
    });
}
async function download(base,env,entry,destination) {
    const url=new URL('/api/hub/agent/releases/bundle',base);
    for(const [key,val] of Object.entries({
        machine_id:env.EXPERIMENT_HUB_MACHINE_ID,
        component:entry.component,sha256:entry.sha256
    }))url.searchParams.set(key,val);
    const response=await new Promise((resolve,reject)=>{
        const req=http.get(url,{timeout:120000,headers:{
            'x-hub-agent-token':env.EXPERIMENT_HUB_AGENT_TOKEN}},resolve);
        req.on('timeout',()=>req.destroy(Error('Release download timed out.')));
        req.on('error',reject);
    });
    if(response.statusCode!==200) {
        response.destroy();
        throw Error('Release bundle HTTP '+response.statusCode);
    }
    const hash=crypto.createHash('sha256');
    const limit=Math.min(entry.bytes,entry.component==='bees'?16*1024**3:MAX);
    let bytes=0,created=false;
    const meter=new Transform({transform(part,encoding,callback){
        bytes+=part.length;
        if(bytes>limit)return callback(Error('Release size exceeds manifest.'));
        hash.update(part);callback(null,part);
    }});
    const stream=fs.createWriteStream(destination,{flags:'wx',mode:0o600});
    stream.once('open',()=>{created=true;});
    try {
        await pipeline(response,meter,stream);
        if(bytes!==entry.bytes||hash.digest('hex')!==entry.sha256)
            throw Error('Release archive SHA-256/length mismatch.');
    }catch(error) {
        // pipeline has closed the streams before we remove the partial file.
        // In particular, Windows cannot unlink a still-open download.
        if(created)try{fs.unlinkSync(destination);}catch{}
        throw error;
    }
}
async function status(base,env,entry,state,message='') {
    try {
        await request(base,env,'POST','/status',null,{
            machine_id:env.EXPERIMENT_HUB_MACHINE_ID,
            component:entry.component,version:entry.version,
            sha256:entry.sha256,status:state,message:String(message).slice(0,250)
        });
    }catch(error){console.error('[worker-updater] Report: '+error.message);}
}
function journalActive(root,env={}) {
    const native=env.EXPERIMENT_HUB_LOCAL_ROOT||path.join(root,
        process.platform==='win32'?'NativeState':'native-state');
    if(!path.isAbsolute(native))
        throw Error('Native supervisor root must be an absolute local path.');
    // All owners share this ledger directory, including the mixed Linux
    // systemd/Docker owner. Absence of one journal is not proof of idleness.
    const journals=process.platform==='win32'
        ?['windows-supervisor-v1.json']
        :['supervisor-v1.json','docker-owner.json'];
    const locks=process.platform==='win32'
        ?['windows-supervisor.lock']
        :['supervisor.lock','docker-owner.lock','mixed-launch.lock',
            'gpu-preflight-pending.json','docker-gpu-probe.json'];
    for(const name of locks)
        if(fs.existsSync(path.join(native,name)))
            throw Error('Native ownership or GPU probe is unresolved; update blocked.');
    for(const name of journals) {
        const file=path.join(native,name);
        if(!fs.existsSync(file))continue;
        if(fs.lstatSync(file).isSymbolicLink()||!fs.statSync(file).isFile())
            throw Error('Native ownership journal is redirected.');
        const state=JSON.parse(fs.readFileSync(file,'utf8'));
        if(!Array.isArray(state.records)||
            state.records.some(record=>!record||typeof record.state!=='string'))
            throw Error('Invalid native job journal.');
        if(state.records.some(record=>!TERMINAL.has(record.state)||record.quarantined_at))
            return true;
    }
    return false;
}
// Only rewrite the installer-owned default adapter path. A custom local
// adapter (notably Halifax's mixed ROCm Docker/native map) is not part of
// the remote worker release and must retain its enrollment and Python pins.
function managedAdapterPath(root,adapter) {
    if(!adapter)return true;
    if(!path.isAbsolute(adapter)||path.basename(adapter)!=='experiment_hub_worker_adapters.js')
        return false;
    const source=path.join(root,process.platform==='win32'?'Sources':'sources',
        'Bees-Assets','Training','experiment_hub_worker_adapters.js');
    if(path.resolve(adapter)===path.resolve(source))return true;
    const base=path.join(root,'Software','Releases','worker');
    const relative=path.relative(base,adapter).split(path.sep);
    return relative.length===3&&SHA.test(relative[0])&&relative[1]==='Training'&&
        relative[2]==='experiment_hub_worker_adapters.js';
}
function beesManagedInstallation(root,env) {
    const selected=(env.EXPERIMENT_HUB_WORKER_PROJECTS||'').split(',');
    const managedRoot=path.join(root,'Software','BeesUnity');
    return managedAdapterPath(root,env.EXPERIMENT_HUB_LOCAL_ADAPTERS)&&
        !selected.includes('bees_native')&&!env.EXPERIMENT_HUB_BEES_ASSETS_ROOT&&
        !env.EXPERIMENT_HUB_BEES_ADDON_ROLES&&
        !Object.keys(env).some(key=>key.startsWith('EXPERIMENT_HUB_BEES_WAN_SSH_'))&&
        (!env.EXPERIMENT_HUB_BEES_WORKER_INSTALL_ROOT||
            path.resolve(env.EXPERIMENT_HUB_BEES_WORKER_INSTALL_ROOT)===managedRoot);
}
function validRelease(entry,name) {
    if(!entry||entry.component!==name||!SHA.test(entry.version||'')||
        typeof entry.activation_ready!=='boolean'||
        !HASH.test(entry.sha256||'')||!Number.isSafeInteger(entry.bytes)||
        entry.bytes<1||entry.bytes>MAX)
        throw Error('Invalid approved release version for '+name);
}
function escapeTar(destination,archive) {
    const tar=process.platform==='win32'?'tar.exe':'tar';
    const names=exec(tar,['-tf',archive],{maxBuffer:4*1024*1024}).split(/\r?\n/);
    if(names.length>100000||names.some(name=>!name||name.startsWith('/')||
        name.startsWith('\\')||name.includes('\\')||
        name.split('/').includes('..')||name.includes(':')||
        name.includes('\x00')))
        throw Error('Release archive includes an invalid path.');
    fs.mkdirSync(destination,{recursive:true,mode:0o700});
    exec(tar,['-xf',archive,'-C',destination]);
}
function initialVersion(root,name,env) {
    const locations={
        worker:path.join(root,process.platform==='win32'?'Sources':'sources','Bees-Assets'),
        tinybrains:path.join(root,process.platform==='win32'?'Sources':'sources','TinyBrains'),
        courier:path.join(root,process.platform==='win32'?'Sources':'sources','Basic-Training'),
    };
    const folder=locations[name];
    if(!folder)return null;
    // Initial one-file bootstrap installs verified immutable release archives
    // without a private Git clone. Recognize their signed-off version marker
    // instead of downloading and duplicating the same software on the first
    // update timer tick.
    const marker=path.join(folder,'.hub-release-version');
    if(fs.existsSync(marker)) {
        const version=fs.readFileSync(marker,'utf8').trim();
        if(!SHA.test(version))throw Error('Invalid initial software version marker: '+name);
        return version;
    }
    if(!fs.existsSync(path.join(folder,'.git')))return null;
    try {
        const sha=exec('git',['-C',folder,'rev-parse','HEAD']);
        return SHA.test(sha)?sha:null;
    }catch{return null;}
}
async function stageBees(base,env,root,entry) {
    const player=process.platform==='win32'?'rl-windows.zip':'rl-linux.zip';
    const limits={'worker-build-manifest.json':32768,'bees-runtime.zip':MAX,[player]:16*1024*1024*1024};
    if(entry.platform!==process.platform||!['runtime_version','trainer_sha256','worker_payload_sha256','wan_key_fingerprint'].every(key=>HASH.test(entry[key]||''))||
        !isTailnetIPv4(entry.broker_host)||!Array.isArray(entry.files)||entry.files.length!==3||
        new Set(entry.files.map(f=>f.name)).size!==3||entry.files.some(f=>
        !Object.hasOwn(limits,f.name)||!HASH.test(f.sha256||'')||
        !Number.isSafeInteger(f.bytes)||f.bytes<1||f.bytes>limits[f.name])||
        !entry.files.some(f=>f.name==='worker-build-manifest.json'&&f.sha256===entry.sha256&&f.bytes===entry.bytes))
        throw Error('Invalid platform-specific Bees publication.');
    const directory=path.join(root,'Software','Releases','bees',entry.version);
    if(fs.existsSync(path.join(directory,'.verified-'+entry.sha256)))return directory;
    const temp=directory+'.'+process.pid+'.staging';
    fs.mkdirSync(temp,{recursive:true,mode:0o700});
    try {
        for(const file of entry.files)
            await download(base,env,{...file,component:'bees'},path.join(temp,file.name));
        save(path.join(temp,'.verified-'+entry.sha256),'verified\n');
        fs.renameSync(temp,directory);
        return directory;
    }finally{fs.rmSync(temp,{recursive:true,force:true});}
}
async function stage(base,env,root,name,entry) {
    if(name==='bees')return stageBees(base,env,root,entry);
    const directory=path.join(root,'Software','Releases',name,entry.version);
    const verified=path.join(directory,'.verified-'+entry.sha256);
    if(fs.existsSync(verified))return directory;
    const parent=path.dirname(directory);
    fs.mkdirSync(parent,{recursive:true,mode:0o700});
    const archive=path.join(parent,entry.version+'.tar');
    if(!fs.existsSync(archive))await download(base,env,entry,archive);
    else {
        const info=await (async()=>{
            let bytes=0;const hash=crypto.createHash('sha256');
            for await(const block of fs.createReadStream(archive)){bytes+=block.length;hash.update(block);}
            return {bytes,digest:hash.digest('hex')};
        })();
        if(info.bytes!==entry.bytes||info.digest!==entry.sha256) {
            fs.unlinkSync(archive);await download(base,env,entry,archive);
        }
    }
    const temporary=directory+'.'+process.pid+'.staging';
    try{
        escapeTar(temporary,archive);
        // The worker entrypoint must exist before the old service is touched.
        if(name==='worker'&&
            !fs.existsSync(path.join(temporary,'Training','experiment_hub_agent.js')))
            throw Error('Worker release is missing its native entrypoint.');
        if(name==='courier'&&
            !fs.existsSync(path.join(temporary,'requirements.txt')))
            throw Error('Courier release has no dependency contract.');
        if(name==='tinybrains'&&
            !fs.existsSync(path.join(temporary,'Ants-MAPOCA','pyproject.toml')))
            throw Error('TinyBrains release has no simulation package.');
        if(name==='tinybrains') {
            const heldout=path.join(temporary,'Ants-MAPOCA','configs','onnx-parity-observations.json');
            let observations;
            try {
                const size=fs.statSync(heldout).size;
                if(size<1||size>8*1024*1024)
                    throw Error('Held-out observations exceed the approved size.');
                observations=JSON.parse(fs.readFileSync(heldout,'utf8')).observations;
            }catch {
                throw Error('TinyBrains release lacks valid source-controlled ONNX parity observations.');
            }
            if(!Array.isArray(observations)||!observations.length)
                throw Error('TinyBrains release has no representative observations for ONNX export parity.');
        }
        if(name==='tinybrains') {
            // The coordinator packages both exact upstream source commits and
            // the SHA-256-checked official 0.5.0 CLI for both platforms. No
            // worker-side Git clone, GitHub account or simulator install step.
            const project=path.join(temporary,'Ants-MAPOCA');
            if(!fs.existsSync(path.join(project,'upstream','ants','baselines'))||
                !fs.existsSync(path.join(project,'upstream','ants-starter'))||
                !fs.existsSync(path.join(project,'downloads','SHA256SUMS')))
                throw Error('Published TinyBrains bundle has no pinned upstream engines.');
            const archiveName=process.platform==='win32'
                ?'tinybrains-x86_64-pc-windows-msvc.zip'
                :'tinybrains-x86_64-unknown-linux-gnu.tar.gz';
            const archiveFile=path.join(project,'downloads',archiveName);
            const sums=fs.readFileSync(path.join(project,'downloads','SHA256SUMS'),'utf8');
            const lines=sums.split(/\r?\n/).filter(line=>line.trim().endsWith(' '+archiveName));
            if(lines.length!==1||!HASH.test(lines[0].trim().split(/\s+/)[0]))
                throw Error('Pinned official TinyBrains CLI checksum missing.');
            const wanted=lines[0].trim().split(/\s+/)[0];
            const actual=crypto.createHash('sha256')
                .update(fs.readFileSync(archiveFile)).digest('hex');
            if(actual!==wanted)throw Error('Pinned TinyBrains engine checksum mismatch.');
            const engineDir=path.join(project,'tools','tinybrains-0.5.0');
            fs.mkdirSync(engineDir,{recursive:true,mode:0o700});
            const tar=process.platform==='win32'?'tar.exe':'tar';
            exec(tar,[process.platform==='win32'?'-xf':'-xzf',
                archiveFile,'-C',engineDir]);
            const engine=path.join(engineDir,process.platform==='win32'
                ?'tinybrains.exe':'tinybrains');
            if(!fs.existsSync(engine))
                throw Error('Pinned TinyBrains CLI does not contain the approved executable.');
            // The trainer's runtime.configure uses this version's project
            // cache by default. Populate the exact CLI cache layout before
            // the release is marked verified, so simultaneous collectors
            // cannot race the first download or require outbound Internet.
            const downloads=path.join(project,'downloads');
            const pin=JSON.parse(fs.readFileSync(path.join(downloads,'ants-cartridge.json'),'utf8'));
            if(!HASH.test(pin.sha256||'')||!HASH.test(pin.engine_sha256||''))
                throw Error('Invalid pinned TinyBrains cartridge metadata.');
            const cartridgeArchive=path.join(downloads,'ants-artifacts.tar.gz');
            if(crypto.createHash('sha256').update(fs.readFileSync(cartridgeArchive)).digest('hex')!==pin.sha256)
                throw Error('Pinned TinyBrains cartridge archive checksum mismatch.');
            const cartridge=path.join(project,'cache','cartridges',pin.sha256);
            escapeTar(cartridge,cartridgeArchive);
            if(!fs.statSync(path.join(cartridge,'cartridge.json')).isFile()||
                crypto.createHash('sha256').update(fs.readFileSync(path.join(cartridge,'tb-ants.wasm'))).digest('hex')!==pin.engine_sha256)
                throw Error('Pinned TinyBrains cartridge engine checksum mismatch.');
        }
        fs.writeFileSync(path.join(temporary,'.verified-'+entry.sha256),'\n',{mode:0o600});
        fs.renameSync(temporary,directory);
    }finally {if(fs.existsSync(temporary))fs.rmSync(temporary,{recursive:true,force:true});}
    return directory;
}
function updateEnv(file,entries) {
    const original=fs.readFileSync(file,'utf8');
    const values=new Map(Object.entries(entries));
    const lines=original.split(/\r?\n/).filter(Boolean).map(line=>{
        const i=line.indexOf('='),key=line.slice(0,i);
        if(!values.has(key))return line;
        const value=values.get(key);values.delete(key);
        return key+'='+value;
    });
    for(const [key,val] of values)lines.push(key+'='+val);
    save(file,lines.join('\n')+'\n');
    return original;
}
function runningService() {
    if(process.platform==='win32') {
        const state=exec('sc.exe',['query',SERVICE]);
        return /STATE\s*:\s*4\s+RUNNING/.test(state);
    }
    try{return exec('systemctl',['--user','is-active',SERVICE])==='active';}
    catch{return false;}
}
function shouldRunService() {
    if(process.platform==='win32')
        return /START_TYPE\s*:\s*2\s+AUTO_START/.test(
            exec('sc.exe',['qc',SERVICE]));
    try{return exec('systemctl',['--user','is-enabled',SERVICE])==='enabled';}
    catch{return false;}
}
function awaitWindowsState(wanted) {
    // SCM stop/start requests are asynchronous, unlike systemctl.
    for(let count=0;count<60;count++) {
        const result=exec('sc.exe',['query',SERVICE]);
        if(result.includes(wanted))return;
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)),0,0,1000);
    }
    throw Error('Windows agent service failed to reach '+wanted);
}
function stopService() {
    if(process.platform==='win32') {
        exec('sc.exe',['stop',SERVICE]);
        awaitWindowsState('STOPPED');
    }else exec('systemctl',['--user','stop',SERVICE]);
}
function startService() {
    if(process.platform==='win32') {
        exec('sc.exe',['start',SERVICE]);
        awaitWindowsState('RUNNING');
    }else exec('systemctl',['--user','start',SERVICE]);
}
function configureService(root,training,serviceBinary=null) {
    if(process.platform==='win32') {
        const json=path.join(root,'Private','agent-service.json');
        const old=fs.readFileSync(json,'utf8'),parsed=JSON.parse(old);
        const previous=exec('sc.exe',['qc',SERVICE]);
        const match=/BINARY_PATH_NAME\s*:\s*(.+)/.exec(previous);
        if(!match)throw Error('Cannot inspect existing Windows agent service binary.');
        const originalCommand=match[1].trim();
        parsed.TrainingDirectory=training;
        save(json,JSON.stringify(parsed)+'\n');
        try {
            if(serviceBinary) {
                const command='"'+serviceBinary+'" --service "'+json+'"';
                exec('sc.exe',['config',SERVICE,'binPath=',command]);
            }
        }catch(error){save(json,old);throw error;}
        return ()=>{
            save(json,old);
            if(serviceBinary)
                exec('sc.exe',['config',SERVICE,'binPath=',originalCommand]);
        };
    }
    const dir=path.join(require('node:os').homedir(),'.config','systemd','user',
        SERVICE+'.d');
    fs.mkdirSync(dir,{recursive:true,mode:0o700});
    const file=path.join(dir,'software-release.conf');
    const old=fs.existsSync(file)?fs.readFileSync(file,'utf8'):null;
    const node=process.execPath;
    if(/[\s%]/.test(training)||/[\s%]/.test(node))
        throw Error('Systemd release paths may not contain spaces or specifiers.');
    save(file,'[Service]\nWorkingDirectory='+training+
        '\nExecStart=\nExecStart='+node+' '+
        path.join(training,'experiment_hub_agent.js')+'\n');
    exec('systemctl',['--user','daemon-reload']);
    return ()=>{
        if(old===null)fs.unlinkSync(file);else save(file,old);
        exec('systemctl',['--user','daemon-reload']);
    };
}
// uv is a self-contained executable: project-specific Python provisioning
// must not depend on the Windows py launcher or a machine-wide interpreter.
const UV_WINDOWS_VERSION='0.13.6';
const UV_WINDOWS_SHA256='a2a8820d5eea32f08ef467ef3b7f66883a9b076d5737a2fc2fbb5f458d1bb50f';
function verifyWindowsUvVersion(executable) {
    // Official uv may append its build identifier and build date. Verify the
    // pinned semantic version rather than requiring the whole banner to equal
    // "uv X.Y.Z". The downloaded ZIP is separately SHA-256 verified.
    const reported=exec(executable,['--version']);
    const match=/^uv ([0-9]+\.[0-9]+\.[0-9]+)(?: \([^\r\n]{1,128}\))?$/.exec(reported);
    if(!match||match[1]!==UV_WINDOWS_VERSION)
        throw Error('Pinned Windows uv runtime version mismatch: '+reported.slice(0,120));
}
function windowsUv(root) {
    const tools=path.join(root,'Tooling');
    const directory=path.join(tools,'uv-'+UV_WINDOWS_VERSION);
    const uv=path.join(directory,'uv.exe');
    if(fs.existsSync(uv)) {
        verifyWindowsUvVersion(uv);
        return uv;
    }
    fs.mkdirSync(tools,{recursive:true,mode:0o700});
    const archive=path.join(tools,'uv-'+UV_WINDOWS_VERSION+'.'+process.pid+'.zip');
    const temporary=directory+'.'+process.pid+'.staging';
    try {
        const url='https://github.com/astral-sh/uv/releases/download/'+
            UV_WINDOWS_VERSION+'/uv-x86_64-pc-windows-msvc.zip';
        exec('curl.exe',['--fail','--location','--silent','--show-error',
            '--max-time','200','--output',archive,url]);
        if(fs.statSync(archive).size>48*1024*1024||
            crypto.createHash('sha256').update(fs.readFileSync(archive))
                .digest('hex')!==UV_WINDOWS_SHA256)
            throw Error('Pinned Windows uv archive checksum mismatch.');
        const names=exec('tar.exe',['-tf',archive]).split(/\r?\n/).filter(Boolean);
        if(!names.includes('uv.exe')||names.length>12||
            names.some(name=>name.includes('/')||name.includes('\\')||
                name==='.'||name==='..'||name.includes(':')))
            throw Error('Pinned Windows uv archive contains unexpected paths.');
        fs.mkdirSync(temporary,{recursive:true,mode:0o700});
        exec('tar.exe',['-xf',archive,'-C',temporary]);
        verifyWindowsUvVersion(path.join(temporary,'uv.exe'));
        fs.renameSync(temporary,directory);
        return uv;
    }finally{
        try{fs.unlinkSync(archive);}catch{}
        if(fs.existsSync(temporary))
            fs.rmSync(temporary,{recursive:true,force:true});
    }
}
function linuxUv(root) {
    if(process.arch!=='x64')
        throw Error('Pinned Linux uv provisioning currently needs x86_64.');
    const target=path.join(root,'Tooling','uv-'+UV_WINDOWS_VERSION);
    const binary=path.join(target,'uv');
    if(fs.existsSync(binary)) {
        verifyWindowsUvVersion(binary);
        return binary;
    }
    fs.mkdirSync(path.dirname(target),{recursive:true,mode:0o700});
    const filename='uv-x86_64-unknown-linux-gnu.tar.gz';
    const base='https://github.com/astral-sh/uv/releases/download/'+
        UV_WINDOWS_VERSION+'/'+filename;
    const archive=path.join(path.dirname(target),'.uv-'+process.pid+'.tar.gz');
    const checksum=archive+'.sha256';
    const temporary=target+'.'+process.pid+'.stage';
    try {
        exec('curl',['--fail','--location','--silent','--show-error',
            '--max-time','180','--output',checksum,base+'.sha256']);
        const expected=fs.readFileSync(checksum,'utf8').trim().split(/\s+/)[0];
        if(!HASH.test(expected)||fs.statSync(checksum).size>4096)
            throw Error('The pinned official Linux uv checksum is invalid.');
        exec('curl',['--fail','--location','--silent','--show-error',
            '--max-time','180','--output',archive,base]);
        if(fs.statSync(archive).size>48*1024*1024||
            crypto.createHash('sha256').update(fs.readFileSync(archive))
                .digest('hex')!==expected)
            throw Error('Official Linux uv archive checksum mismatch.');
        const names=exec('tar',['-tzf',archive]).split(/\r?\n/).filter(Boolean);
        if(!names.includes('uv-x86_64-unknown-linux-gnu/uv')||
            names.length>24||names.some(name=>name.startsWith('/')||
                name.includes('\\')||name.includes(':')||
                name.split('/').includes('..'))||
            exec('tar',['-tvzf',archive]).split(/\r?\n/)
                .some(line=>/^[lh]/.test(line)))
            throw Error('Pinned official Linux uv archive has unexpected paths.');
        fs.mkdirSync(temporary,{recursive:true,mode:0o700});
        exec('tar',['-xzf',archive,'-C',temporary]);
        const unpacked=path.join(temporary,'uv-x86_64-unknown-linux-gnu','uv');
        verifyWindowsUvVersion(unpacked);
        fs.chmodSync(unpacked,0o700);
        // Publish the entire validated runtime atomically. A power loss
        // never leaves a half-written executable at the installed path.
        fs.renameSync(path.dirname(unpacked),target);
        return binary;
    }finally {
        for(const file of [archive,checksum]) {
            try{fs.unlinkSync(file);}catch{}
        }
        if(fs.existsSync(temporary))
            fs.rmSync(temporary,{recursive:true,force:true});
    }
}
function preparePythonRuntimes(root,changes) {
    // The permanent Hub worker has no Python requirement. Only simulation
    // releases create or update Python environments.
    if(!changes.tinybrains&&!changes.courier)return {};
    const env={...process.env};
    const windows=process.platform==='win32';
    // Both platforms use a project-local pinned uv executable only when
    // installing a simulation. No system-wide Python or uv prerequisite.
    let command=windows?null:linuxUv(root);
    const prefix=[];
    let pythonVersion='3.11.18';
    if(windows) {
        command=windowsUv(root);
        const managed=path.join(root,'Tooling','Python');
        fs.mkdirSync(managed,{recursive:true,mode:0o700});
        env.UV_PYTHON_INSTALL_DIR=managed;
        env.UV_CACHE_DIR=path.join(root,'Tooling','Cache');
        env.UV_NO_PROGRESS='1';
        env.UV_NO_CONFIG='1';
        fs.mkdirSync(env.UV_CACHE_DIR,{recursive:true,mode:0o700});
        // Use an immutable machine-local interpreter, not "py.exe -3.11".
        // The latter may be installed even with no Python runtime available.
        exec(command,['python','install','3.11.18',
            '--install-dir',managed,'--no-bin'],{env});
        const matches=fs.readdirSync(managed,{withFileTypes:true})
            .filter(item=>item.isDirectory()&&item.name.startsWith('cpython-3.11.18-'))
            .map(item=>path.join(managed,item.name,'python.exe'))
            .filter(file=>fs.existsSync(file));
        if(matches.length!==1)
            throw Error('Pinned machine-local Python 3.11.18 installation failed.');
        pythonVersion=matches[0];
    }
    const pythonPaths={};
    for(const name of ['tinybrains','courier']) {
        if(!changes[name])continue;
        const version=path.basename(changes[name]);
        const venv=path.join(root,'Software','Venvs',name,version);
        const python=path.join(venv,windows?'Scripts/python.exe':'bin/python');
        if(!fs.existsSync(python)) {
            fs.mkdirSync(path.dirname(venv),{recursive:true,mode:0o700});
            exec(command,[...prefix,'venv','--python',pythonVersion,venv],{env});
        }
        if(name==='courier') {
            exec(command,[...prefix,'pip','install','--python',python,
                '-r',path.join(changes.courier,'requirements.txt')],{env});
            exec(python,['-B','-c','import courier_remote_lineage'],{
                cwd:changes.courier,env:{...env,PYTHONPATH:changes.courier}});
        }else {
            const project=path.join(changes.tinybrains,'Ants-MAPOCA');
            // One pinned CUDA-capable runtime also runs ordinary CPU jobs.
            // Do not switch the existing active environment until the new
            // one passes its native engine and (where applicable) CUDA probes.
            let cuda=false;
            if(windows) {
                try {cuda=discoverNvidiaGpus().length>0;}
                catch(error) {console.warn('TinyBrains NVIDIA inventory unavailable: '+error.message);}
            }
            exec(command,[...prefix,'pip','install','--python',python,
                '--index-url','https://download.pytorch.org/whl/'+(cuda?'cu124':'cpu'),
                'torch==2.6.0+'+(cuda?'cu124':'cpu')],{env,timeout:cuda?1200000:240000});
            if(cuda)exec(python,['-B','-c',
                'import torch; assert torch.version.cuda and torch.cuda.is_available(); assert torch.ones(16, device="cuda").sum().item() == 16; torch.cuda.synchronize()'],
                {env,timeout:120000});
            pythonPaths.tinybrainsCuda=cuda;
            const requirements=path.join(project,'requirements-lock.txt');
            if(fs.existsSync(requirements))
                exec(command,[...prefix,'pip','install','--python',python,
                    '-r',requirements],{env});
            exec(command,[...prefix,'pip','install','--python',python,
                '--no-deps','-e',path.join(project,'upstream','ants','baselines'),
                '-e',project],{env});
            // Exercise the same runtime and engine handshake that a remote
            // collector needs, before replacing the active service. The
            // pinned cartridge is already local and needs no runtime fetch.
            exec(python,['-B','-c',[
                'from ants_mapoca.runtime import configure, ENGINE',
                'from ants_mapoca.env import Engine',
                'import ants_mapoca.remote_rollout',
                'configure(threads=1)',
                'engine = Engine(waves=1, matches_per_wave=1, max_turns=2, maps=["basic-tiny-2p"])',
                'try:',
                '    assert engine.engine_digest == ENGINE, "Unexpected Ants engine digest"',
                '    engine.reset()',
                'finally:',
                '    engine.close()',
            ].join('\n')],{
                cwd:project,env:{...env,PYTHONPATH:project,
                    TINYBRAINS_HOME:path.join(project,'cache'),
                    TINYBRAINS_REGISTRY:path.join(project,'games.toml'),
                    TINYBRAINS:path.join(project,'tools','tinybrains-0.5.0',
                        windows?'tinybrains.exe':'tinybrains')},timeout:120000});
        }
        pythonPaths[name]=python;
    }
    return pythonPaths;
}
function prepareBeesPython(root) {
    const windows=process.platform==='win32';
    const uv=windows?windowsUv(root):linuxUv(root);
    const env={...process.env,UV_PYTHON_INSTALL_DIR:path.join(root,'Tooling','Python'),
        UV_CACHE_DIR:path.join(root,'Tooling','Cache'),UV_NO_CONFIG:'1',UV_NO_PROGRESS:'1'};
    const backends=[];
    if(!windows&&fs.existsSync('/dev/kfd')) {
        try{if(discoverAmdGpus().length)backends.push('rocm6.4');}
        catch(error){console.warn('Bees AMD inventory: '+error.message);}
    }
    try{if(discoverNvidiaGpus().length)backends.push('cu128');}
    catch(error){console.warn('Bees NVIDIA inventory: '+error.message);}
    backends.push('cpu');
    for(const backend of backends) {
        const venv=path.join(root,'Software','Venvs','bees','py31012-torch28-'+backend);
        const python=path.join(venv,windows?'Scripts/python.exe':'bin/python');
        const marker=path.join(venv,'.bees-runtime-v1');
        const probe=['import sys, torch, mlagents, mlagents_envs, numpy, onnxruntime, tensorboard, psutil',
            'from mlagents.trainers.settings import RunOptions',
            'assert sys.version_info[:3]==(3,10,12)',
            'assert torch.__version__.split("+")[0]=="2.8.0"',
            ...(backend==='cpu'?['assert not torch.version.cuda and not torch.version.hip',
                'assert torch.ones(16).sum().item()==16']:
                [backend.startsWith('rocm')?'assert torch.version.hip':'assert torch.version.cuda and not torch.version.hip',
                'assert torch.cuda.is_available()','assert torch.ones(16, device="cuda").sum().item()==16','torch.cuda.synchronize()'])].join('; ');
        try {
            if(!fs.existsSync(marker)) {
                fs.mkdirSync(path.dirname(venv),{recursive:true,mode:0o700});
                if(!fs.existsSync(python))exec(uv,['venv','--python','3.10.12','--managed-python',venv],{env});
                exec(uv,['pip','install','--python',python,'--index-url',
                    'https://download.pytorch.org/whl/'+backend,'torch==2.8.0+'+backend],{env,timeout:1200000});
                exec(uv,['pip','install','--python',python,'numpy==1.23.5','mlagents==1.1.0',
                    'mlagents-envs==1.1.0','onnxruntime==1.19.2','tensorboard','psutil','setuptools<82'],{env,timeout:600000});
                exec(uv,['pip','check','--python',python],{env});
            }
            exec(python,['-B','-c',probe],{env,timeout:120000});
            // Install and independently re-probe the two native codecs.
            // One unavailable wheel must not prevent the other from working.
            for(const [pkg,check] of [
                ['zstandard==0.23.0','import zstandard as z; assert z.ZstdDecompressor().decompress(z.ZstdCompressor().compress(b"bees"))==b"bees"'],
                ['lz4==4.3.3','import lz4.frame as z; assert z.decompress(z.compress(b"bees"))==b"bees"'],
            ]) {
                try{exec(python,['-B','-c',check],{env});}
                catch{
                    try{
                        exec(uv,['pip','install','--python',python,'--only-binary',':all:',pkg],{env,timeout:600000});
                        exec(python,['-B','-c',check],{env});
                    }catch(error){console.warn('Optional WAN codec '+pkg+' unavailable: '+error.message);}
                }
            }
            // Torch 2.8 on Windows does not install Triton. Turing (sm75,
            // including GTX 1660) requires the last supporting 3.2 series.
            // Newer CUDA devices use the 3.4 series matching Torch 2.8.
            // This is optional: the job's disposable FP32 parity/speed
            // qualification, not import success, authorizes fused kernels.
            if(windows&&backend==='cu128') {
                try {
                    const sm=Number(exec(python,['-B','-c',
                        'import torch; print(min(10*a+b for a,b in (torch.cuda.get_device_capability(i) for i in range(torch.cuda.device_count()))))'],{env,timeout:120000}));
                    if(Number.isInteger(sm)&&sm>=75) {
                        const version=sm<80?'3.2.0.post21':'3.4.0.post21';
                        const check='import importlib.metadata as m; import triton; assert m.version("triton-windows")=="'+version+'"';
                        try{exec(python,['-B','-c',check],{env,timeout:120000});}
                        catch{
                            exec(uv,['pip','install','--python',python,'--only-binary',':all:',
                                '--no-deps','triton-windows=='+version],{env,timeout:600000});
                            exec(python,['-B','-c',check],{env,timeout:120000});
                        }
                    }
                }catch(error){console.warn('Optional Windows Triton unavailable; retaining ordinary CUDA inference: '+error.message);}
            }
            // Existing Linux workers may not have a compiler and cannot
            // elevate from the periodic updater. Zig is a self-contained
            // native compiler, including the Windows headers and linker.
            if(windows||!['cc','gcc'].some(name=>
                (process.env.PATH||'').split(path.delimiter).some(dir=>
                    fs.existsSync(path.join(dir,name))))) {
                try {
                    exec(python,['-B','-c','import importlib.metadata as m; assert m.version("ziglang")=="0.13.0.post1"'],{env});
                } catch {
                    try{exec(uv,['pip','install','--python',python,'ziglang==0.13.0.post1'],{env,timeout:600000});}
                    catch(error){console.warn('Native Bees CPU packing unavailable; NumPy fallback: '+error.message);}
                }
            }
            if(!fs.existsSync(marker))save(marker,'verified\n');
            return {python,backend};
        }catch(error) {
            if(backend==='cpu')throw error;
            console.warn('Bees '+backend+' qualification failed; trying CPU: '+error.message);
        }
    }
    throw Error('No qualified Bees runtime.');
}
function matchingBeesRelease(observed,entry) {
    const pin=observed.agent_bees_release;
    return pin?.activation_status==='active'&&pin.wan_release_sha256===entry.sha256&&
        pin.worker_payload_sha256===entry.worker_payload_sha256&&pin.runtime_version===entry.runtime_version&&
        pin.trainer_sha256===entry.trainer_sha256&&pin.wan_key_fingerprint===entry.wan_key_fingerprint&&
        pin.wan_target_machine_id===entry.learner_machine_id&&pin.wan_direct_host===entry.broker_host&&
        pin.wan_direct_port===entry.broker_port;
}
async function confirmAgentReplacement(base,env,priorInstance,beesEntry=null) {
    let diagnostic='No authenticated replacement agent has reported yet.';
    for(let attempt=0;attempt<24;attempt++) {
        try {
            const observed=await request(base,env,'GET','');
            if(observed.agent_instance_id&&
                observed.agent_instance_id!==priorInstance&&
                (observed.agent_preflight_passed===true||
                    // A brand-new base-only worker has no simulation to
                    // qualify yet; keep its authenticated recovery agent.
                    Array.isArray(observed.agent_installed_projects)&&
                    observed.agent_installed_projects.length===0)&&
                (!beesEntry||observed.agent_installed_projects?.includes('bees_rollout')&&matchingBeesRelease(observed,beesEntry))&&
                Number.isFinite(observed.agent_report_age_ms)&&
                observed.agent_report_age_ms>=0&&observed.agent_report_age_ms<45000)
                return;
            diagnostic=observed.agent_instance_id===priorInstance
                ?'Previous agent instance is still reporting.'
                :'Replacement native agent has not passed authenticated preflight.';
        }catch(error){diagnostic=error.message;}
        await new Promise(resolve=>setTimeout(resolve,5000));
    }
    throw Error('Updated agent did not reconnect successfully: '+diagnostic);
}
async function apply(root,envFile,previous,changes,confirmReplacement=null,rolloutKeys={}) {
    const hasWorker=changes.worker;
    const localEnv=config(envFile);
    const managedAdapters=managedAdapterPath(root,localEnv.EXPERIMENT_HUB_LOCAL_ADAPTERS);
    if(!managedAdapters&&(changes.tinybrains||changes.courier||changes.bees))
        throw Error('Custom native adapter owns simulation source and Python paths; update its approved runtime locally instead of replacing enrollment.');
    const entries={};
    let nativeServiceBinary=null;
    if(hasWorker&&process.platform==='win32') {
        const version=path.basename(changes.worker);
        const binaries=path.join(root,'Software','Binaries',version);
        const ownerDir=path.join(binaries,'Owner');
        const serviceDir=path.join(binaries,'Service');
        fs.mkdirSync(ownerDir,{recursive:true,mode:0o700});
        fs.mkdirSync(serviceDir,{recursive:true,mode:0o700});
        const training=path.join(changes.worker,'Training');
        const owner=path.join(ownerDir,'ExperimentHubWindowsOwner.exe');
        const service=path.join(serviceDir,'ExperimentHubWindowsService.exe');
        if(!fs.existsSync(owner)||!fs.existsSync(service)) {
            exec('dotnet.exe',['publish',path.join(training,'experiment_hub_windows_owner',
                'ExperimentHubWindowsOwner.csproj'),'-c','Release','-r','win-x64',
                '--self-contained','true','-o',ownerDir]);
            exec('dotnet.exe',['publish',path.join(training,'experiment_hub_windows_service',
                'ExperimentHubWindowsService.csproj'),'-c','Release','-r','win-x64',
                '--self-contained','true','-o',serviceDir]);
        }
        nativeServiceBinary=service;
        entries.EXPERIMENT_HUB_WINDOWS_HELPER=owner;
        entries.EXPERIMENT_HUB_WINDOWS_HELPER_SHA256=
            crypto.createHash('sha256').update(fs.readFileSync(owner)).digest('hex');
    }
    if(hasWorker&&managedAdapters)entries.EXPERIMENT_HUB_LOCAL_ADAPTERS=path.join(
        changes.worker,'Training','experiment_hub_worker_adapters.js');
    if(changes.tinybrains)
        entries.EXPERIMENT_HUB_TINYBRAINS_PROJECT_ROOT=
            path.join(changes.tinybrains,'Ants-MAPOCA');
    if(changes.courier)
        entries.EXPERIMENT_HUB_COURIER_PROJECT_ROOT=changes.courier;

    // Install only the coordinator-requested simulations, retaining all
    // previously installed components. Private keys are never stored in
    // published source archives or replaced silently.
    const selected=new Set((localEnv.EXPERIMENT_HUB_WORKER_PROJECTS||'')
        .split(',').filter(Boolean));
    const privateDir=path.join(root,process.platform==='win32'?'Private':'private');
    for(const name of ['tinybrains','courier']) {
        if(!changes[name])continue;
        const key=rolloutKeys[name];
        if(!HASH.test(key||''))throw Error('Missing machine-authorized '+name+' rollout key.');
        const target=path.join(privateDir,name+'-rollout.key');
        if(fs.existsSync(target)) {
            if(fs.readFileSync(target,'utf8').trim()!==key)
                throw Error('Existing '+name+' rollout key differs from coordinator; refusing rotation.');
        }else save(target,key+'\n');
        selected.add(name);
        entries['EXPERIMENT_HUB_'+name.toUpperCase()+'_ROLLOUT_KEY']=target;
        const cache=path.join(root,process.platform==='win32'?'Cache':'cache',name);
        fs.mkdirSync(cache,{recursive:true,mode:0o700});
        entries['EXPERIMENT_HUB_'+name.toUpperCase()+'_CACHE']=cache;
        if(name==='tinybrains')
            entries.EXPERIMENT_HUB_TINYBRAINS_THREAD_LIMIT=
                String(require('node:os').availableParallelism());
    }
    let beesActivation=null;
    if(changes.bees) {
        const managedUnityRoot=path.join(root,'Software','BeesUnity');
        if(!beesManagedInstallation(root,localEnv))
            throw Error('Existing locally owned Bees installation requires local approval.');
        const credential=rolloutKeys.bees;
        if(!credential||!HASH.test(credential.key||'')||!HASH.test(credential.releaseSha||'')||
            !ID.test(credential.learner_machine_id||'')||credential.learner_machine_id===localEnv.EXPERIMENT_HUB_MACHINE_ID||
            !Number.isInteger(credential.broker_port)||credential.broker_port<1||credential.broker_port>65535)
            throw Error('Invalid machine-authorized Bees enrollment.');
        if(!isTailnetIPv4(credential.broker_host)||credential.broker_host!==new URL(localEnv.EXPERIMENT_HUB_URL).hostname)
            throw Error('Automatically provisioned Bees actors require the actual Hub tailnet address.');
        const runtime=prepareBeesPython(root);
        const target=path.join(privateDir,'bees-rollout.key');
        if(fs.existsSync(target)) {
            if(fs.readFileSync(target,'utf8').trim()!==credential.key)
                throw Error('Existing Bees rollout key differs; refusing silent rotation.');
        }else save(target,credential.key+'\n');
        const installRoot=managedUnityRoot;
        const installer=path.join(__dirname,'bees_hub_worker_install.py');
        const marker=path.join(installRoot,'current.json');
        const receipt=JSON.parse(exec(runtime.python,['-B',installer,'install','--root',installRoot,
            '--manifest',path.join(changes.bees,'worker-build-manifest.json'),
            '--archive',path.join(changes.bees,process.platform==='win32'?'rl-windows.zip':'rl-linux.zip')],
            {timeout:1200000}));
        if(receipt.release_sha256!==credential.releaseSha)throw Error('Installed Bees release differs from publication.');
        beesActivation={marker,original:fs.existsSync(marker)?fs.readFileSync(marker):null,
            activate:()=>exec(runtime.python,['-B',installer,'activate','--root',installRoot,'--release',credential.releaseSha],{timeout:1200000})};
        selected.add('bees_rollout');
        Object.assign(entries,{
            EXPERIMENT_HUB_BEES_WORKER_INSTALL_ROOT:installRoot,
            EXPERIMENT_HUB_BEES_PYTHON:runtime.python,
            EXPERIMENT_HUB_BEES_WAN_KEY:target,
            EXPERIMENT_HUB_BEES_WAN_FORWARD_PORT:String(credential.broker_port),
            EXPERIMENT_HUB_BEES_WAN_DIRECT_IP:credential.broker_host,
            EXPERIMENT_HUB_BEES_WAN_DIRECT_LEARNER:credential.learner_machine_id,
            EXPERIMENT_HUB_BEES_WAN_CUDA:runtime.backend.startsWith('cu')?'1':'0',
            EXPERIMENT_HUB_BEES_WAN_ROCM:runtime.backend.startsWith('rocm')?'1':'0',
            ...(runtime.backend.startsWith('rocm')?{EXPERIMENT_HUB_ENABLE_ROCM:'1'}:{})
        });
    }
    if(changes.tinybrains||changes.courier||changes.bees)
        entries.EXPERIMENT_HUB_WORKER_PROJECTS=[...selected].sort().join(',');
    // Prepare a separate dependency environment before any service is stopped.
    // Previously running jobs keep their old Python executable and imports.
    const pythonPaths=preparePythonRuntimes(root,changes);
    if(pythonPaths.courier)entries.EXPERIMENT_HUB_COURIER_PYTHON=pythonPaths.courier;
    if(pythonPaths.tinybrains) {
        entries.EXPERIMENT_HUB_TINYBRAINS_PYTHON=pythonPaths.tinybrains;
        entries.EXPERIMENT_HUB_TINYBRAINS_CUDA=pythonPaths.tinybrainsCuda?'1':'0';
    }
    let rollbackService=null,original=null,wasRunning=false,shouldStart=false;
    try {
        wasRunning=runningService();
        shouldStart=wasRunning||shouldRunService();
        if(wasRunning)stopService();
        if(hasWorker)rollbackService=configureService(root,
            path.join(changes.worker,'Training'),nativeServiceBinary);
        if(beesActivation)beesActivation.activate();
        original=updateEnv(envFile,entries);
        if(shouldStart)startService();
        if(shouldStart&&!runningService())throw Error('Updated agent did not restart.');
        if(shouldStart&&confirmReplacement)await confirmReplacement();
    }catch(error) {
        try {
            // A newly launched but unqualified agent is not a successful
            // installation. Stop it before restoring the old service path.
            if(runningService())stopService();
            if(beesActivation) {
                if(beesActivation.original!==null)save(beesActivation.marker,beesActivation.original);
                else fs.rmSync(beesActivation.marker,{force:true});
            }
            if(original!==null)save(envFile,original);
            if(rollbackService)rollbackService();
            if(shouldStart&&!runningService())startService();
        }catch(rollbackError) {
            throw Error('Activation failed: '+error.message+
                '; rollback requires inspection: '+rollbackError.message);
        }
        throw error;
    }
}
async function main(argv=process.argv.slice(2)) {
    const component=argv.length===4&&argv[2]==='--component'
        ?argv[3]:argv.length===2?'all':null;
    if(argv[0]!=='--root'||!path.isAbsolute(argv[1]||'')||
        !['all','worker','tinybrains','courier','bees'].includes(component))
        throw Error('Usage: node experiment_hub_worker_updater.js --root ABSOLUTE_PATH [--component worker|tinybrains|courier|bees]');
    // The persistent update launcher invokes worker infrastructure first,
    // then each requested simulation separately. A failed simulation update
    // cannot block worker update or another simulation's installation.
    const root=path.resolve(argv[1]);
    const privateDir=path.join(root,process.platform==='win32'?'Private':'private');
    const envFile=path.join(privateDir,'worker.env'),env=config(envFile);
    const base=sourcePath(env,root);
    const stateDir=path.join(root,'Software');
    fs.mkdirSync(stateDir,{recursive:true,mode:0o700});
    const lock=path.join(stateDir,'updater.lock');
    let fd;
    try{fd=fs.openSync(lock,'wx',0o600);}
    catch(openError) {
        if(openError.code!=='EEXIST')throw openError;
        // Only a definitively dead owner permits lock recovery. An updater
        // crash must not suspend all future software reconciliation for eight
        // hours, but an active updater must never be interrupted by a lease.
        try {
            if(fs.lstatSync(lock).isSymbolicLink())
                throw Error('Updater lock is redirected.');
            const info=JSON.parse(fs.readFileSync(lock,'utf8'));
            const age=Date.now()-info.started_at;
            if(!Number.isSafeInteger(info.pid)||info.pid<=0||
                !Number.isSafeInteger(info.started_at)||age<0)
                throw Error('Updater lock has an invalid owner identity.');
            let dead=false;
            try { process.kill(info.pid,0); }
            catch(error) {
                if(error.code==='ESRCH')dead=true;
                else throw Error('Cannot establish whether the updater owner is running.');
            }
            if(!dead)
                throw Error('Updater process '+info.pid+' is still running.');
            fs.unlinkSync(lock);
            fd=fs.openSync(lock,'wx',0o600);
            console.log('[worker-updater] Recovered abandoned lock from dead process '+info.pid+'.');
        }catch(error) {
            console.error('[worker-updater] Lock not recoverable: '+error.message);
            return;
        }
    }
    fs.writeFileSync(fd,JSON.stringify({pid:process.pid,started_at:Date.now()}));
    try {
        const activeFile=path.join(stateDir,'active.json');
        const active=fs.existsSync(activeFile)
            ?JSON.parse(fs.readFileSync(activeFile,'utf8')):{};
        const manifest=await request(base,env,'GET','');
        if(!manifest||!manifest.components||
            !Array.isArray(manifest.pending_native_jobs)||
            !['defer','override'].includes(manifest.mode))
            throw Error('Invalid authenticated Hub software manifest.');
        // The authenticated coordinator manifest is an allowlist of
        // machine-requested components, not a frozen enrollment selection.
        const plan={};let dirty=false,baselineSaved=false;
        for(const [name,entry] of Object.entries(manifest.components)) {
            if(!['worker','tinybrains','courier','bees'].includes(name)||
                component!=='all'&&component!==name)continue;
            validRelease(entry,name);
            const baseline=active[name]?.version||initialVersion(root,name,env);
            if(baseline===entry.version) {
                if(active[name]&&active[name].sha256!==entry.sha256)
                    throw Error('Immutable software version changed its archive hash: '+name);
                if(!active[name]) {
                    active[name]={version:entry.version,sha256:entry.sha256,
                        activated_at:new Date().toISOString()};
                    baselineSaved=true;
                }
                // Software activation and acknowledgement are separate
                // operations. If the one-time acknowledgement was lost
                // during agent replacement, the Hub may still persist
                // "activating" and block every new lease indefinitely.
                // Reaffirm locally verified active versions on each
                // scheduled updater cycle. Reporting is idempotent.
                if(name==='bees'&&(!manifest.agent_preflight_passed||!matchingBeesRelease(manifest,entry))) {
                    await status(base,env,entry,'waiting','Installed Bees release awaits authenticated matching native capability.');
                    continue;
                }
                await status(base,env,entry,'active',
                    'Installed release verified by local updater.');
                continue;
            }
            if(name==='bees'&&!beesManagedInstallation(root,env)) {
                await status(base,env,entry,'waiting','Existing locally owned Bees installation requires local approval.');
                continue;
            }
            let directory;
            try{directory=await stage(base,env,root,name,entry);}catch(error){
                await status(base,env,entry,'failed',error.message);throw error;
            }
            dirty=true;
            await status(base,env,entry,'staged');
            if(!entry.activation_ready) {
                await status(base,env,entry,'waiting',
                    'Coordinator has not yet activated matching learner/worker source.');
                continue;
            }
            if(['tinybrains','courier','bees'].includes(name)&&
                !managedAdapterPath(root,env.EXPERIMENT_HUB_LOCAL_ADAPTERS)) {
                await status(base,env,entry,'waiting',
                    'Machine has a locally owned custom simulation adapter; its runtime pins require local approval.');
                continue;
            }
            plan[name]={directory,entry};
        }
        if(baselineSaved)save(activeFile,JSON.stringify(active,null,2)+'\n');
        if(!dirty||!Object.keys(plan).length)return;
        let busy;
        try{busy=journalActive(root,env)||manifest.pending_native_jobs.length>0;}catch(error) {
            for(const item of Object.values(plan))
                await status(base,env,item.entry,'waiting',error.message);
            return;
        }
        // Current Windows Job Objects can terminate native children when
        // their service owner restarts. Never risk a live Windows job.
        // On Linux, an override can refresh agent code while separately
        // systemd-owned workloads continue on their pinned existing code.
        const liveOverride=busy&&manifest.mode==='override'&&
            process.platform==='linux'&&Boolean(plan.worker);
        if(busy) {
            for(const [name,item] of Object.entries(plan)) {
                if(liveOverride&&name==='worker')continue;
                await status(base,env,item.entry,'waiting',
                    manifest.mode==='override'
                        ?'Live simulation restart needs compatible checkpoint recovery; no unsafe replacement performed.'
                        :'Active native experiment retains its pinned runtime.');
                delete plan[name];
            }
            if(!Object.keys(plan).length)return;
        }
        for(const item of Object.values(plan))
            await status(base,env,item.entry,'activating');
        try {
            // A new dispatch may have been authorized after the original
            // GET. Failures here must also close the activating episode.
            const fresh=await request(base,env,'GET','');
            if((fresh.pending_native_jobs||[]).length>0&&!liveOverride) {
                for(const item of Object.values(plan))
                    await status(base,env,item.entry,'waiting',
                        'A native job was dispatched during staging.');
                return;
            }
            if(!liveOverride&&journalActive(root,env)) {
                for(const item of Object.values(plan))
                    await status(base,env,item.entry,'waiting',
                        'A native owner became active during staging.');
                return;
            }
            const changes=Object.fromEntries(Object.entries(plan)
                .map(([key,value])=>[key,value.directory]));
            const rolloutKeys={};
            for(const name of ['tinybrains','courier']) {
                if(!changes[name])continue;
                const credential=await request(base,env,'GET','/rollout-key',{component:name});
                if(credential?.component!==name||!HASH.test(credential.key||''))
                    throw Error('Coordinator refused '+name+' rollout credential.');
                rolloutKeys[name]=credential.key;
            }
            if(changes.bees) {
                const expected=plan.bees.entry;
                const credential=await request(base,env,'GET','/rollout-key',{component:'bees'});
                if(credential?.component!=='bees'||!HASH.test(credential.key||'')||
                    crypto.createHash('sha256').update(credential.key).digest('hex')!==expected.wan_key_fingerprint||
                    credential.learner_machine_id!==expected.learner_machine_id||credential.broker_port!==expected.broker_port||
                    credential.broker_host!==expected.broker_host)
                    throw Error('Coordinator Bees enrollment differs from publication.');
                rolloutKeys.bees={...credential,releaseSha:expected.sha256};
            }
            await apply(root,envFile,active,changes,()=>{
                return confirmAgentReplacement(base,env,manifest.agent_instance_id||null,plan.bees?.entry||null);
            },rolloutKeys);
            for(const [name,item] of Object.entries(plan)) {
                active[name]={version:item.entry.version,
                    sha256:item.entry.sha256,activated_at:new Date().toISOString()};
            }
            save(activeFile,JSON.stringify(active,null,2)+'\n');
            for(const item of Object.values(plan))
                await status(base,env,item.entry,'active');
            if(plan.bees) {
                // The immutable installed release owns the player and
                // runtime now. Staging ZIPs are not referenced by any job.
                try{fs.rmSync(plan.bees.directory,{recursive:true,force:true});}
                catch(error){console.warn('Bees staging cleanup: '+error.message);}
            }
            // The stable scheduler bootstrap retains verified, versioned
            // updater engines and their last-good pointer. Never overwrite the
            // fallback updater in-place from a replaceable updater process.
        }catch(error) {
            for(const item of Object.values(plan))
                await status(base,env,item.entry,'failed',error.message);
            throw error;
        }
    }finally{fs.closeSync(fd);fs.unlinkSync(lock);}
}
if(require.main===module)main().catch(error=>{
    console.error('[worker-updater] '+String(error.message||error));process.exitCode=1;
});
module.exports={main,config,journalActive,validRelease,managedAdapterPath};
