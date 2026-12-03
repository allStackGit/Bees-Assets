'use strict';

// The coordinator already owns the capacity ledger. Its regular local
// evaluator scheduling tick reconciles this separately owned Docker worker.
// A deterministic name and durable lease survive either service restarting.
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const crypto=require('node:crypto');
const {execFile}=require('node:child_process');
const {promisify}=require('node:util');
const exec=promisify(execFile);
const {SUITES,casesFor,hasPendingExternalEvaluation}=require('./experiment_hub_bees_evaluation');
const {fileHash}=require('./experiment_hub_bees_immutable_runtime');
const {unityWorkerTreeSha256}=require('./experiment_hub_bees_worker_identity');
const UUID=/^[a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12}$/;
const SHA=/^[a-f0-9]{64}$/;
const IMAGE=/^sha256:[a-f0-9]{64}$/;
const ACTIVE=new Set(['offered','acknowledged']);
function name(lease){return 'bees-hub-eval-'+lease.id.replaceAll('-','');}
function readJson(file,max) {
    if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||
        fs.statSync(file).size>max)throw Error('Invalid local Bees evaluator file: '+path.basename(file));
    return JSON.parse(fs.readFileSync(file,'utf8'));
}
function directory(dir) {
    if(!path.isAbsolute(dir)||!/^[A-Za-z0-9_./:@=+\- ]+$/.test(dir)||
        fs.realpathSync(dir)!==dir||!fs.statSync(dir).isDirectory())
        throw Error('Bees evaluator requires an approved real local directory.');
    return dir;
}
function options(machine) {
    const file=path.join(os.homedir(),'.config/experiment-hub/agent.env');
    const stat=fs.lstatSync(file);
    if(!stat.isFile()||stat.isSymbolicLink()||stat.uid!==process.getuid()||stat.mode&0o077)
        throw Error('Independent Bees evaluator requires private agent enrollment.');
    const env={};
    for(const line of fs.readFileSync(file,'utf8').split(/\r?\n/)) {
        const match=/^(EXPERIMENT_HUB_(?:MACHINE_ID|LOCAL_ROOT|DOCKER_SUDO))=(.*)$/.exec(line);
        if(match) {
            if(Object.hasOwn(env,match[1]))throw Error('Duplicate local evaluator enrollment setting.');
            env[match[1]]=match[2].trim().replace(/^(['"])(.*)\1$/,'$2');
        }
    }
    if(env.EXPERIMENT_HUB_MACHINE_ID!==machine)
        throw Error('Local Bees evaluator machine identity changed.');
    const root=directory(env.EXPERIMENT_HUB_LOCAL_ROOT||'');
    return {root,machine,artifacts:directory(path.join(root,'artifacts','bees_native')),
        dockerSudo:env.EXPERIMENT_HUB_DOCKER_SUDO==='1'};
}
async function docker(o,args,timeout=20000) {
    const executable=o.dockerSudo?'/usr/bin/sudo':'/usr/bin/docker';
    const prefix=o.dockerSudo?['-n','/usr/bin/docker']:[];
    const result=await exec(executable,[...prefix,...args],{timeout,maxBuffer:256*1024});
    return result.stdout.trim();
}
async function inspect(o,lease) {
    try {
        const rows=JSON.parse(await docker(o,['container','inspect',name(lease)]));
        if(!Array.isArray(rows)||rows.length!==1)throw Error('Invalid evaluator container inspection.');
        const doc=rows[0],labels=doc.Config?.Labels||{};
        if(doc.Name!=='/'+name(lease)||labels['bees.hub.evaluator.lease']!==lease.id||
            labels['bees.hub.evaluator.job']!==lease.evaluator_job_id||
            labels['bees.hub.evaluator.machine']!==lease.machine_id||
            doc.Image!==lease.evaluator_image_id||doc.HostConfig?.NetworkMode!=='none'||
            doc.HostConfig?.NanoCpus!==lease.resources.cpus*1e9||
            doc.HostConfig?.Memory!==lease.resources.ram_mb*1048576)
            throw Error('Independent Bees evaluator container identity differs; preserving its capacity.');
        return doc;
    }catch(error) {
        if(/No such (?:object|container):/.test(String(error.stderr||'')))return null;
        throw error;
    }
}
async function reconcileLease(hub,o,lease) {
    const doc=await inspect(o,lease);
    if(doc) {
        if(!['exited','dead','created'].includes(doc.State?.Status))return {active:true,issue:null};
        // Never force-remove a potentially live workload or release its CPU.
        // Retain the diagnostic before removing the exited container.
        // A failure before Python promotes the checkpoint otherwise leaves
        // no failure receipt and looks like a silently stalled queue.
        let issue=null;
        if(doc.State?.Status==='dead'||doc.State?.ExitCode!==0) {
            let detail=doc.State?.Error||'';
            try {
                const result=await exec(o.dockerSudo?'/usr/bin/sudo':'/usr/bin/docker',
                    [...(o.dockerSudo?['-n','/usr/bin/docker']:[]),'logs','--tail','20',doc.Id],
                    {timeout:10000,maxBuffer:65536});
                const lines=(result.stderr+'\n'+result.stdout).trim().split(/\r?\n/).filter(Boolean);
                detail=lines.at(-1)||detail;
            }catch {}
            issue='Evaluator exited with status '+doc.State?.ExitCode+
                (detail?': '+String(detail).replace(/\s+/g,' ').slice(0,160):'');
        }
        await docker(o,['container','rm',doc.Id]);
        if(await inspect(o,lease))throw Error('Independent Bees evaluator cleanup is not verified.');
        hub.releaseBeesEvaluator(o.machine,lease.id);
        return {active:false,issue};
    }
    hub.releaseBeesEvaluator(o.machine,lease.id);
    return {active:false,issue:null};
}
function frozenJob(o,target,job) {
    if(!UUID.test(job.id)||target.job_id!==job.id||target.dispatch_id!==job.dispatch_id)
        throw Error('Independent Bees evaluator dispatch identity differs.');
    const root=directory(path.join(o.artifacts,job.id));
    const input=path.join(root,'job.json');
    const frozen=readJson(input,65536);
    if(frozen.evaluation_schedule?.external!==true)return null;
    if(![2,3].includes(frozen.schema_version)||frozen.job_id!==job.id||frozen.output_root!==root||
        frozen.runtime_version!==job.frozen_parameters?.runtime_version||
        frozen.game_sha256!==job.frozen_parameters?.worker_sha256||
        frozen.game_payload_sha256!==job.frozen_parameters?.worker_payload_sha256||
        SUITES[frozen.evaluation_profile]!==SUITES[job.frozen_parameters?.evaluation_profile])
        throw Error('Independent Bees evaluator frozen job differs from its Hub dispatch.');
    if(!hasPendingExternalEvaluation(root))return null;
    // Recover the exact learner image and approved mounts from its durable
    // Docker ownership journal, not a mutable tag or browser-supplied path.
    const journal=readJson(path.join(o.root,'docker-owner.json'),32*1024*1024);
    const record=journal.records?.find(r=>r.job_id===job.id&&r.lease_id===job.lease_id&&r.project_id==='bees_native');
    const runtime=directory(path.dirname(frozen.training_script));
    const installed=path.join(o.artifacts,'_immutable_runtime','installed');
    const runner=path.join(runtime,'experiment_hub_bees_native_train.py');
    if(journal.machine_id!==o.machine||!record||!IMAGE.test(record.image_id||'')||
        !runtime.startsWith(installed+path.sep)||
        JSON.stringify(record.command)!==JSON.stringify(['/opt/bees-venv/bin/python','-B',runner,'--job',input])||
        !record.mounts?.some(m=>m[0]===o.artifacts&&m[1]===o.artifacts&&m[2]===false))
        throw Error('Independent Bees evaluator lacks its trusted local learner owner.');
    const worker=directory(path.dirname(frozen.game_binary));
    if(path.basename(frozen.game_binary)!=='Bees RL Training.x86_64'||
        !record.mounts.some(m=>m[0]===worker&&m[1]===worker&&m[2]===true)||
        !fs.existsSync(path.join(worker,'bees-training-settings.json')))
        throw Error('Independent Bees evaluator requires the approved offline player mount.');
    if(unityWorkerTreeSha256(frozen.game_binary)!==frozen.game_payload_sha256)
        throw Error('Independent Bees evaluator player identity changed.');
    const manifest=readJson(path.join(runtime,'bees-runtime-manifest.json'),1024*1024);
    const entries=manifest.files;
    if(manifest.schema_version!==1||manifest.runtime_version!==frozen.runtime_version||
        !Array.isArray(entries)||!entries.length||entries.length>2000)
        throw Error('Independent Bees evaluator runtime manifest is invalid.');
    const names=new Set();
    const canonical=entries.map(entry=>{
        if(!entry||Object.keys(entry).sort().join(',')!=='path,sha256,size'||
            !/^[A-Za-z0-9_.-]+$/.test(entry.path)||entry.path==='.'||entry.path==='..'||
            names.has(entry.path)||!SHA.test(entry.sha256)||!Number.isSafeInteger(entry.size)||
            entry.size<0||entry.size>128*1024*1024)
            throw Error('Invalid independent Bees evaluator runtime member.');
        names.add(entry.path);
        return {path:entry.path,sha256:entry.sha256,size:entry.size};
    });
    if(crypto.createHash('sha256').update(JSON.stringify({files:canonical})).digest('hex')!==frozen.runtime_version)
        throw Error('Independent Bees evaluator runtime fingerprint changed.');
    for(const entry of canonical) {
        const file=path.join(runtime,entry.path);
        if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||
            fs.statSync(file).size!==entry.size||fileHash(file)!==entry.sha256)
            throw Error('Independent Bees evaluator runtime content changed: '+entry.path);
    }
    if(frozen.schema_version===3&&(!fs.readFileSync(runner,'utf8').includes('WAN_EXTERNAL_EVALUATION = True')||
        frozen.wan_release_sha256!==job.frozen_parameters?.wan_release_sha256||
        frozen.wan_key_fingerprint!==job.frozen_parameters?.wan_key_fingerprint))
        throw Error('Independent WAN evaluation lacks its frozen runtime identity.');
    const script=path.join(runtime,'bees_hub_checkpoint_evaluation.py');
    if(!names.has(path.basename(script)))throw Error('Pinned evaluator script is missing.');
    const cases=casesFor(frozen).length;
    if(!cases)throw Error('Independent Bees evaluator has no frozen cases.');
    // The runtime is immutable; legacy workers only support one process per case.
    const groups=fs.readFileSync(script,'utf8').includes('MATCH_SHARDS_PER_CASE')
        ?cases*Math.min(16,frozen.evaluation_matches):Math.min(8,cases);
    return {input,root,runtime,worker,script,image:record.image_id,cases:groups};
}
async function launch(hub,o,lease,job) {
    const flags=['create','--name='+name(lease),'--label=bees.hub.evaluator.lease='+lease.id,
        '--label=bees.hub.evaluator.job='+lease.evaluator_job_id,
        '--label=bees.hub.evaluator.machine='+o.machine,
        '--pull=never','--network=none','--restart=no','--read-only','--cap-drop=ALL',
        '--security-opt=no-new-privileges','--tmpfs=/tmp:rw,size=2g,mode=1777','--shm-size=1g',
        '--cpus='+lease.resources.cpus,'--memory='+lease.resources.ram_mb+'m',
        '--memory-swap='+lease.resources.ram_mb+'m',
        '--pids-limit='+Math.max(4096,1024+256*lease.evaluator_workers),
        '--user='+process.getuid()+':'+process.getgid(),'--workdir='+o.artifacts];
    for(const [dir,readonly] of [[o.artifacts,false],[job.worker,true],[job.runtime,true]])
        flags.push('--mount=type=bind,source='+dir+',target='+dir+(readonly?',readonly':''));
    for(const [key,value] of Object.entries({HOME:'/tmp',XDG_CONFIG_HOME:'/tmp/bees-config',
        XDG_CACHE_HOME:'/tmp/bees-cache',PYTHONDONTWRITEBYTECODE:'1',MPLCONFIGDIR:'/tmp/bees-matplotlib',
        CUDA_VISIBLE_DEVICES:'',HIP_VISIBLE_DEVICES:'',ROCR_VISIBLE_DEVICES:'',
        OMP_NUM_THREADS:'1',OPENBLAS_NUM_THREADS:'1',MKL_NUM_THREADS:'1'}))
        flags.push('--env='+key+'='+value);
    try {
        await docker(o,[...flags,'--entrypoint=/opt/bees-venv/bin/python',job.image,
            '-B',job.script,'--job',job.input,'--external','--workers',String(lease.evaluator_workers)]);
        const doc=await inspect(o,lease);
        if(!doc||doc.State?.Status!=='created')throw Error('Independent Bees evaluator was not created as reserved.');
        await docker(o,['container','start',doc.Id]);
    }catch(error) {
        // A timed-out Docker CLI may have created/started a container.
        // Keep the durable reservation unless absence is explicitly proven.
        if(!await inspect(o,lease))hub.releaseBeesEvaluator(o.machine,lease.id);
        throw error;
    }
}
async function reconcile(hub,machine) {
    const snapshot=hub.snapshot();
    const existing=snapshot.reservations.filter(lease=>lease.machine_id===machine&&
        lease.evaluator_owner==='bees-local'&&ACTIVE.has(lease.status));
    const host=snapshot.machines.find(m=>m.id===machine);
    if(!existing.length&&!host?.installed_projects?.includes('bees_native'))return [];
    const o=options(machine);
    const activeJobs=new Set();
    const issues=[];
    const note=(id,message)=>issues.push('Job '+id.slice(0,8)+': '+String(message).slice(0,190));
    for(const lease of existing) {
        try {
            const result=await reconcileLease(hub,o,lease);
            if(result.active)activeJobs.add(lease.evaluator_job_id);
            if(result.issue)note(lease.evaluator_job_id,result.issue);
        }catch(error) {
            // Uncertain ownership remains reserved. Do not let an unrelated
            // failed inspection suppress all other evaluation work.
            activeJobs.add(lease.evaluator_job_id);
            note(lease.evaluator_job_id,error.message||error);
        }
    }
    if(host?.status!=='connected'||host.native_preflight_passed!==true)return issues;
    const targets=new Map();
    for(const suite of Object.values(SUITES))
        for(const target of hub.evaluationTargets('bees_native',machine,suite))
            targets.set(target.job_id,{target,suite});
    // Keep each job's checkpoint sequence ordered. Separate cases within
    // the selected checkpoint run in parallel under its own CPU reservation.
    for(const job of snapshot.jobs.filter(j=>targets.has(j.id)&&!activeJobs.has(j.id))) {
        const {target,suite}=targets.get(job.id);
        const root=path.join(o.artifacts,job.id);
        if(!fs.existsSync(path.join(root,'job.json')))continue;
        try {
            const frozen=frozenJob(o,target,job);
            if(!frozen)continue;
            const lease=hub.reserveBeesEvaluator(machine,job.id,suite,frozen.cases,frozen.image);
            if(!lease) {
                note(job.id,'Waiting for independent Bees evaluator CPU/RAM capacity or software activation.');
                continue;
            }
            await launch(hub,o,lease,frozen);
        }catch(error) {
            note(job.id,error.message||error);
        }
    }
    return issues;
}
module.exports={reconcile};
