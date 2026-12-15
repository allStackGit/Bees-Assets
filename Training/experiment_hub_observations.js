'use strict';

// Append-only, project-neutral observations accepted from trusted native agents.
// This is diagnostic history, not a training, checkpoint or evaluation authority.
// Original trainer histories remain the source of truth for training updates.
const fs=require('node:fs');
const crypto=require('node:crypto');
const {gameplayMetrics,withoutRaw}=require('./experiment_hub_bees_gameplay_metrics');
const path=require('node:path');
const {advanceEnergy,validEnergyState,energySummary,energyMetrics}=require('./experiment_hub_energy');
const UUID=/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
// A validated progress payload may itself be 256 KiB, plus resource metadata.
const MAX_RECORD_BYTES=512*1024;
const dirName='hub-observations-v1';

class ObservationArchive {
    constructor(root) {
        this.directory=path.join(root,dirName);
        this.lastByJob=new Map();
        this.energyByJob=new Map();
        // A healthy job must never hide a different job's archive failure.
        // Track trainer and host-only streams independently.
        this.issues=new Map();
    }
    get error() {
        return this.issues.values().next().value||null;
    }
    trainerErrorFor(job) {
        // Only a trainer-stream failure prevents the normal host-only
        // fallback. A host-stream failure must be allowed to retry.
        return this.issues.has(job.id);
    }
    // Restore just the latest committed observation from each existing
    // stream, not the full training history and not a second energy log.
    energyState(job) {
        if(this.energyByJob.has(job.id))return this.energyByJob.get(job.id);
        if(!UUID.test(String(job.id)))return null;
        try {
            const candidates=[];
            for(const suffix of ['', '-resources']) {
                const file=path.join(this.directory,job.id+suffix+'.jsonl');
                if(!fs.existsSync(file))continue;
                const dir=fs.lstatSync(this.directory),stat=fs.lstatSync(file);
                if(!dir.isDirectory()||dir.isSymbolicLink()||!stat.isFile()||stat.isSymbolicLink()||
                    stat.nlink!==1||(typeof process.getuid==='function'&&
                        (dir.uid!==process.getuid()||(dir.mode&0o077)!==0||
                         stat.uid!==process.getuid()||(stat.mode&0o077)!==0)))
                    throw Error('Unsafe energy observation archive.');
                const fd=fs.openSync(file,fs.constants.O_RDONLY|(fs.constants.O_NOFOLLOW||0));
                try {
                    const opened=fs.fstatSync(fd);
                    if(opened.dev!==stat.dev||opened.ino!==stat.ino||opened.size!==stat.size)
                        throw Error('Energy observation archive changed during read.');
                    if(!stat.size)continue;
                    let row;
                    for(let limit=8192;;limit*=2) {
                        const length=Math.min(stat.size,MAX_RECORD_BYTES,limit);
                        const offset=stat.size-length,buffer=Buffer.alloc(length);
                        if(fs.readSync(fd,buffer,0,length,offset)!==length||buffer[length-1]!==10)
                            throw Error('Incomplete energy observation archive.');
                        const boundary=buffer.lastIndexOf(10,length-2);
                        if(boundary>=0||offset===0) {
                            row=JSON.parse(buffer.subarray(boundary+1,length-1).toString('utf8'));
                            break;
                        }
                        if(length===MAX_RECORD_BYTES)throw Error('Oversized energy observation.');
                    }
                    if(row.job_id!==job.id||row.project_id!==job.project_id)
                        throw Error('Invalid energy observation identity.');
                    if(row.energy_state!=null) {
                        if(!validEnergyState(row.energy_state,job))
                            throw Error('Invalid retained energy state.');
                        candidates.push(row.energy_state);
                    }
                }finally{fs.closeSync(fd);}
            }
            const state=candidates.sort((a,b)=>b.last.at-a.last.at)[0]||null;
            this.energyByJob.set(job.id,state);
            return state;
        }catch(error) {
            // Do not reset a damaged ledger or block normal job telemetry.
            this.issues.set('energy:'+job.id,'Energy accounting unavailable: '+
                String(error.message||error).slice(0,140));
            this.energyByJob.set(job.id,undefined);
            return undefined;
        }
    }
    energySummary(job,jobs,override) {
        try {
            return energySummary(job,jobs,j=>j.id===job.id&&override!==undefined
                ?override:this.energyState(j));
        }catch(error) {
            this.issues.set('energy:'+job.id,'Energy summary unavailable: '+
                String(error.message||error).slice(0,140));
            return null;
        }
    }
    record(job,progress,resourceMetrics,receivedMs,energySample=null,jobs=[job]) {
        if(!progress)return false;
        return this.append(job,progress,resourceMetrics,receivedMs,false,null,energySample,jobs);
    }
    // Host-only samples are distinct from trainer updates. They retain
    // observed CPU/GPU/memory behavior when the trainer's source timestamp
    // stalls (for example, inside a long PPO update).
    recordResources(job,resourceMetrics,receivedMs,sourceStatus,energySample=null,jobs=[job]) {
        if(!resourceMetrics||!Object.keys(resourceMetrics).length)return false;
        if(!['absent','not_advanced','read_error'].includes(sourceStatus))
            throw Error('Host observation needs an explicit trainer source status.');
        return this.append(job,null,resourceMetrics,receivedMs,true,sourceStatus,energySample,jobs);
    }
    append(job,progress,resourceMetrics,receivedMs,hostOnly,sourceStatus,energySample=null,jobs=[job]) {
        const key=hostOnly?String(job?.id)+':host':String(job?.id);
        try {
            if(!UUID.test(String(job?.id))||
                !/^[a-z][a-z0-9_-]{0,47}$/.test(String(job?.project_id))||
                !Number.isSafeInteger(receivedMs))
                throw Error('Invalid observation identity or receipt time.');
            if(!fs.existsSync(this.directory))
                fs.mkdirSync(this.directory,{mode:0o700});
            const directory=fs.lstatSync(this.directory);
            if(!directory.isDirectory()||directory.isSymbolicLink()||
                (typeof process.getuid==='function'&&(
                    directory.uid!==process.getuid()||(directory.mode&0o077)!==0)))
                throw Error('Observation archive directory is redirected or unowned.');
            const file=path.join(this.directory,job.id+
                (hostOnly?'-resources':'')+'.jsonl');
            const flags=fs.constants.O_CREAT|fs.constants.O_RDWR|
                fs.constants.O_APPEND|(fs.constants.O_NOFOLLOW||0);
            const fd=fs.openSync(file,flags,0o600);
            try {
                const stat=fs.fstatSync(fd),current=fs.lstatSync(file);
                if(!stat.isFile()||stat.nlink!==1||!current.isFile()||
                    current.isSymbolicLink()||
                    stat.dev!==current.dev||stat.ino!==current.ino||
                    (typeof process.getuid==='function'&&(
                        stat.uid!==process.getuid()||(stat.mode&0o077)!==0)))
                    throw Error('Observation archive file is unsafe or redirected.');
                let last=this.lastByJob.get(key);
                if(last===undefined) {
                    last=null;
                    if(stat.size) {
                        const length=Math.min(stat.size,MAX_RECORD_BYTES);
                        const buffer=Buffer.alloc(length);
                        if(fs.readSync(fd,buffer,0,length,stat.size-length)!==length||
                            buffer[length-1]!==10)
                            throw Error('Observation archive has an incomplete final record.');
                        const row=JSON.parse(buffer.toString('utf8').trimEnd().split('\n').at(-1));
                        const priorAt=Date.parse(hostOnly?
                            row.observed_at:row.source_modified_at);
                        if(row.job_id!==job.id||row.project_id!==job.project_id||
                            (hostOnly?row.observation_kind!=='host_only':
                                row.observation_kind==='host_only')||
                            !Number.isFinite(priorAt))
                            throw Error('Observation archive lineage is invalid.');
                        last={project_id:row.project_id,at:priorAt,
                            gameplayFingerprint:row.gameplay_fingerprint??null,
                            size:stat.size,dev:stat.dev,ino:stat.ino};
                    }
                    this.lastByJob.set(key,last);
                }
                if(last&&(last.project_id!==job.project_id||
                    last.size!==stat.size||last.dev!==stat.dev||last.ino!==stat.ino))
                    throw Error('Observation archive was replaced or truncated.');
                const at=hostOnly?receivedMs:
                    Date.parse(progress.source_modified_at);
                if(!Number.isFinite(at))
                    throw Error('Observation source timestamp is invalid.');
                if(last&&at<=last.at) {
                    this.issues.delete(key);
                    return false;
                }
                const bees=!hostOnly&&['bees_native','bees_rollout'].includes(job.project_id);
                const raw=bees?gameplayMetrics(progress.metrics):{};
                const fingerprint=raw.bees_raw_epoch?crypto.createHash('sha256').update(
                    JSON.stringify([job.dispatch_id,raw])).digest('hex'):last?.gameplayFingerprint??null;
                const priorEnergy=this.energyState(job);
                let nextEnergy=priorEnergy,energyValues={};
                try {
                    if(priorEnergy!==undefined) {
                        nextEnergy=advanceEnergy(priorEnergy,job,energySample);
                        if(nextEnergy) {
                            const summary=this.energySummary(job,jobs,nextEnergy);
                            if(energySample&&summary?.current_measured_power_w!=null) {
                                nextEnergy.group_peak_w=Math.max(nextEnergy.group_peak_w??0,
                                    summary.current_measured_power_w);
                                summary.peak_measured_power_w=nextEnergy.group_peak_w;
                            }
                            energyValues=energyMetrics(summary,nextEnergy);
                            if(summary)this.issues.delete('energy:'+job.id);
                        }
                    }
                }catch(error) {
                    // Preserve the last committed totals even if one optional
                    // measurement cannot be processed.
                    nextEnergy=priorEnergy;
                    this.issues.set('energy:'+job.id,'Energy accounting unavailable: '+
                        String(error.message||error).slice(0,140));
                }
                const observation={
                    schema_version:1,job_id:job.id,project_id:job.project_id,
                    dispatch_id:job.dispatch_id??null,machine_id:job.assigned_machine_id??null,
                    observed_at:new Date(receivedMs).toISOString(),
                    source_modified_at:hostOnly?null:progress.source_modified_at,
                    experiment_id:hostOnly?null:progress.experiment_id,
                    segment_id:hostOnly?null:progress.segment_id,
                    steps_completed:hostOnly?null:progress.steps_completed,
                    metrics:hostOnly?{}:bees?withoutRaw(progress.metrics):progress.metrics,
                    ...(bees&&fingerprint?{gameplay_fingerprint:fingerprint}:{}),
                    ...(raw.bees_raw_epoch&&fingerprint!==last?.gameplayFingerprint?
                        {gameplay_totals:raw}:{}),
                    resource_metrics:{...resourceMetrics,...energyValues},
                    // Persist an explicit unavailable marker when a retained
                    // ledger could not be recovered. A later restart must not
                    // silently replace unknown historical energy with zero.
                    ...(nextEnergy?{energy_state:nextEnergy}:priorEnergy===undefined
                        ?{energy_state:{version:1,job_id:job.id,unavailable:true}}:{}),
                    ...(hostOnly?{
                        observation_kind:'host_only',
                        trainer_source_status:sourceStatus,
                    }:{}),
                };
                const body=Buffer.from(JSON.stringify(observation)+'\n');
                if(body.length>MAX_RECORD_BYTES)
                    throw Error('Observation record exceeds its size limit.');
                // Filesystems may accept fewer bytes than requested.
                // Complete the *same* bounded JSONL record before advancing
                // the durable size/timestamp cursor.
                try {
                    for(let offset=0;offset<body.length;) {
                        const n=fs.writeSync(fd,body,offset,body.length-offset);
                        if(!Number.isSafeInteger(n)||n<=0)
                            throw Error('Incomplete observation archive append.');
                        offset+=n;
                    }
                }catch(writeError) {
                    // A failed append must not leave a truncated JSON record
                    // blocking every later observation for this job. Preserve
                    // the previously validated complete archive prefix.
                    try{fs.ftruncateSync(fd,stat.size);}
                    catch(rollbackError) {
                        throw Error('Observation append failed and its previous size could not be restored: '+
                            String(rollbackError.message||rollbackError));
                    }
                    throw writeError;
                }
                if(nextEnergy) {
                    this.energyByJob.set(job.id,nextEnergy);
                    Object.assign(resourceMetrics,energyValues);
                }
                this.lastByJob.set(key,{project_id:job.project_id,at,gameplayFingerprint:fingerprint,
                    size:stat.size+body.length,dev:stat.dev,ino:stat.ino});
                this.issues.delete(key);
                return true;
            }finally{fs.closeSync(fd);}
        }catch(error) {
            // Optional diagnostics must never fail an authenticated heartbeat
            // or alter any training lease or process lifecycle.
            this.issues.set(key,'Hub observation archive unavailable: '+
                String(error.message||error).slice(0,180));
            return false;
        }
    }
}
module.exports={ObservationArchive};
