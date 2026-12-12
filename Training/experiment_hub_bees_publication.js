'use strict';

// Publish the exact, already selected learner build, not the newest directory
// or an independently built platform. Serve original immutable archives rather
// than constructing and storing a second copy of each large Unity payload.
const fs=require('node:fs');
const path=require('node:path');
const os=require('node:os');
const crypto=require('node:crypto');
const {privateKey,brokerPort}=require('./experiment_hub_bees_wan_identity');

const HASH=/^[0-9a-f]{64}$/;
// Offline worker builds record git rev-parse --short=12, not a full commit ID.
const SHA=/^[0-9a-f]{12,40}$/;
const ID=/^[a-z][a-z0-9_-]{0,47}$/;
const ARCHIVES={linux:['LinuxPlayer','rl-linux.zip'],win32:['WindowsPlayer','rl-windows.zip']};
const MAX=16*1024**3;
function regular(file,limit) {
    if(!path.isAbsolute(file)||fs.realpathSync(file)!==file)
        throw Error('Bees publication path must be real and absolute.');
    const st=fs.statSync(file);
    if(!st.isFile()||st.size<1||st.size>limit)
        throw Error('Invalid Bees publication file size or type.');
    return st;
}
async function verify(file,name,bytes,digest,limit) {
    const before=regular(file,limit);
    if(before.size!==bytes||!HASH.test(digest||''))
        throw Error('Bees publication size or digest mismatch for '+name);
    const hash=crypto.createHash('sha256');
    for await(const chunk of fs.createReadStream(file))hash.update(chunk);
    const after=regular(file,limit);
    if(hash.digest('hex')!==digest||before.size!==after.size||
        before.mtimeMs!==after.mtimeMs||before.ino!==after.ino)
        throw Error('Bees publication changed or failed verification: '+name);
    return {name,sha256:digest,bytes,path:file,mtime:after.mtimeMs,ino:after.ino,limit};
}
function publicFile({name,sha256,bytes}){return {name,sha256,bytes};}
function unchanged(item) {
    try {
        const st=regular(item.path,item.limit);
        return st.size===item.bytes&&st.mtimeMs===item.mtime&&st.ino===item.ino;
    }catch{return false;}
}
function activeCatalog(report) {
    const catalog=report?.design_catalog?.bees_native;
    const age=Date.now()-report?.received_ms;
    return catalog&&report.native_preflight_passed===true&&age>=0&&age<45000&&
        HASH.test(catalog.wan_release_sha256||'')&&HASH.test(catalog.wan_key_fingerprint||'')&&
        (!catalog.activation_status||
            catalog.loaded_release_sha256===catalog.wan_release_sha256&&
            /^[A-Za-z0-9._-]{1,160}$/.test(catalog.loaded_build_id||''))?catalog:null;
}
class BeesPublication {
    constructor(options={}) {
        this.installRoot=options.installRoot||process.env.EXPERIMENT_HUB_BEES_WORKER_INSTALL_ROOT||
            path.join(os.homedir(),'ai','bees-unity-workers');
        this.buildRoot=options.buildRoot||process.env.EXPERIMENT_HUB_BEES_OFFLINE_BUILD_ROOT||
            path.join(os.homedir(),'ai','projects','bees-unity','Builds','OfflineWorkers');
        this.learner=options.learner||process.env.EXPERIMENT_HUB_BEES_LEARNER_MACHINE||'halifax';
        this.keyPath=options.keyPath||process.env.EXPERIMENT_HUB_BEES_WAN_KEY||null;
        this.port=brokerPort(options.port||process.env.EXPERIMENT_HUB_BEES_WAN_BROKER_PORT||55051);
        if(!ID.test(this.learner))throw Error('Invalid Bees publication learner identity.');
        this.entries={};this.files=new Map();this.identity=null;
    }
    async refresh(hub) {
        const catalog=activeCatalog(hub.agentReports.get(this.learner));
        // Publish what the learner has actually loaded, not a pending
        // selection. A newer build must not strand idle compatible actors.
        if(!catalog) {
            this.clear();return;
        }
        if(catalog.wan_tailnet_host!==process.env.EXPERIMENT_HUB_AGENT_TAILNET_IP||
            catalog.wan_broker_port!==this.port) {
            this.clear();throw Error('Activated Bees learner must advertise the coordinator tailnet address and matching broker port. Rebuild and activate the worker release.');
        }
        if(!this.keyPath) {
            this.clear();
            throw Error('Configure the coordinator Bees WAN key path to match the enrolled learner.');
        }
        const secret=privateKey(this.keyPath);
        if(secret.fingerprint!==catalog.wan_key_fingerprint) {
            this.clear();throw Error('Coordinator Bees WAN key does not match the learner.');
        }
        const release=catalog.wan_release_sha256;
        const marker=path.join(this.installRoot,'current.json');
        // Newer agents attest the loaded immutable build independently of
        // current.json, which may already select the next release. Legacy
        // agents still require the local selector receipt to match.
        const loadedBuild=catalog.loaded_build_id;
        const selected=loadedBuild?{build_id:loadedBuild}:(()=>{
            regular(marker,4096);
            const receipt=JSON.parse(fs.readFileSync(marker,'utf8'));
            if(receipt.release_sha256!==release||receipt.platform!=='LinuxPlayer'||
                receipt.schema_version!==1||
                !/^[A-Za-z0-9._-]{1,160}$/.test(receipt.build_id||''))
                return null;
            return receipt;
        })();
        if(!selected) {this.clear();return;}
        const identity=JSON.stringify([release,secret.fingerprint,this.learner,this.port,catalog.wan_tailnet_host]);
        if(this.identity===identity&&[...this.files.values()].every(unchanged)&&
            Object.values(this.entries).every(e=>e.runtime_version===catalog.runtime_version&&
                e.trainer_sha256===catalog.trainer_sha256))return;
        this.clear();
        const directory=path.join(this.buildRoot,selected.build_id);
        const manifest=path.join(directory,'worker-build-manifest.json');
        const st=regular(manifest,32768);
        const common=await verify(manifest,'worker-build-manifest.json',st.size,release,32768);
        const doc=JSON.parse(fs.readFileSync(manifest,'utf8'));
        if(doc.schema_version!==1||doc.kind!=='offline-unity-workers'||
            doc.deployment_status!=='unpublished'||doc.build_id!==selected.build_id||
            !SHA.test(doc.source_commit||'')||
            !Array.isArray(doc.artifacts)||doc.artifacts.length<1||doc.artifacts.length>2||
            new Set(doc.artifacts.map(a=>a.platform)).size!==doc.artifacts.length||
            doc.artifacts.some(a=>!Object.values(ARCHIVES).some(([p,n])=>
                a.platform===p&&a.archive===n&&a.role==='dedicated'))||
            doc.runtime?.archive!=='bees-runtime.zip'||
            doc.runtime.runtime_version!==catalog.runtime_version)
            throw Error('Active Bees build is not a matching immutable worker/runtime release.');
        const runtime=await verify(path.join(directory,'bees-runtime.zip'),'bees-runtime.zip',
            doc.runtime.archive_bytes,doc.runtime.archive_sha256,512*1024**2);
        const entries={},files=new Map();
        for(const [platform,[target,name]] of Object.entries(ARCHIVES)) {
            const artifact=doc.artifacts.find(a=>a.platform===target);
            if(!artifact)continue;
            const player=await verify(path.join(directory,name),name,
                artifact.archive_bytes,artifact.archive_sha256,MAX);
            const parts=[common,runtime,player];
            const version=crypto.createHash('sha256').update(identity+':'+platform)
                .digest('hex').slice(0,40);
            entries[platform]={component:'bees',version,source_commit:doc.source_commit,
                sha256:release,bytes:common.bytes,activation_ready:true,
                platform,learner_machine_id:this.learner,broker_port:this.port,broker_host:catalog.wan_tailnet_host,
                wan_key_fingerprint:secret.fingerprint,runtime_version:catalog.runtime_version,
                trainer_sha256:catalog.trainer_sha256,worker_payload_sha256:artifact.player_tree_sha256,
                files:parts.map(publicFile)};
            for(const item of parts)files.set(item.sha256,item);
        }
        // Reject a publication that crossed a local activation boundary.
        const current=activeCatalog(hub.agentReports.get(this.learner));
        const sameBuild=loadedBuild?current?.loaded_build_id===loadedBuild:(()=>{
            const after=JSON.parse(fs.readFileSync(marker,'utf8'));
            return after.release_sha256===release&&after.build_id===selected.build_id;
        })();
        if(!sameBuild||current?.wan_release_sha256!==release||
            current?.wan_key_fingerprint!==secret.fingerprint||current?.wan_tailnet_host!==catalog.wan_tailnet_host||
            current?.wan_broker_port!==this.port||current?.runtime_version!==catalog.runtime_version||
            current?.trainer_sha256!==catalog.trainer_sha256||
            ![...files.values()].every(unchanged))return;
        this.entries=entries;this.files=files;this.identity=identity;
    }
    clear(){this.entries={};this.files=new Map();this.identity=null;}
    manifest(platform){return this.entries[platform]||null;}
    archive(platform,sha) {
        const entry=this.manifest(platform);
        if(!entry?.files.some(file=>file.sha256===sha))throw Error('Unknown approved Bees worker file.');
        const item=this.files.get(sha);
        if(!unchanged(item)) {
            this.clear();
            throw Error('Published Bees worker file changed; rebuild the release.');
        }
        return {path:item.path,bytes:item.bytes};
    }
    key(platform) {
        const entry=this.manifest(platform);
        if(!entry)throw Error('No matching active Bees release for this worker.');
        const secret=privateKey(this.keyPath);
        if(secret.fingerprint!==entry.wan_key_fingerprint)
            throw Error('Bees WAN key changed after publication.');
        return {component:'bees',key:fs.readFileSync(secret.path,'utf8').trim(),
            learner_machine_id:entry.learner_machine_id,broker_port:entry.broker_port,broker_host:entry.broker_host,
            wan_key_fingerprint:entry.wan_key_fingerprint};
    }
}
module.exports={BeesPublication};
