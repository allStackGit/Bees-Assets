'use strict';

// Bounded visualization samples only. The optional chart archive is not
// training evidence, checkpoint history, or project-owned metrics.
const fs=require('node:fs');
const crypto=require('node:crypto');
const path=require('node:path');
const {validateProgress,selectChartMetrics}=require('./experiment_hub_progress');
const {chartGameplayPoints,gameplayMetrics,withoutRaw}=require('./experiment_hub_bees_gameplay_metrics');
const MAX_FILE_BYTES=128*1024*1024;
const MAX_JOBS=256;
const MAX_POINTS=256;
const PROJECT=/^[a-z][a-z0-9_-]{0,47}$/;
const MIN_SAMPLE_INTERVAL_MS=60000;
const UUID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
function compact(progress,receivedMs) {
    return {
        observed_at:new Date(receivedMs).toISOString(),
        source_modified_at:progress.source_modified_at,
        experiment_id:progress.experiment_id,
        segment_id:progress.segment_id,
        steps_completed:progress.steps_completed,
        metrics:progress.metrics,
    };
}
function validatedEntry(entry) {
    if(!entry||!UUID.test(String(entry.job_id))||
        !PROJECT.test(String(entry.project_id))||
        entry.project_id==='bees'||
        !Array.isArray(entry.points)||!entry.points.length||
        entry.points.length>MAX_POINTS||
        !Number.isSafeInteger(entry.last_received_ms)||
        !Number.isSafeInteger(entry.bucket_started_ms)||
        entry.bucket_started_ms>entry.last_received_ms)
        throw Error('Invalid chart archive entry.');
    const points=entry.points.map((point,i)=>{
        if(!point||typeof point.observed_at!=='string'||
            !Number.isFinite(Date.parse(point.observed_at))||
            new Date(point.observed_at).toISOString()!==point.observed_at||
            typeof point.break_before!=='boolean'||
            (i===0&&point.break_before))
            throw Error('Invalid chart archive sample.');
        const {observed_at,break_before,...values}=point;
        const verified=validateProgress({
            ...values,schema_version:1,
            source:'hub-metrics-v1',
        },entry.project_id);
        if(verified.experiment_id!==entry.experiment_id||
            (i>0&&Date.parse(verified.source_modified_at)<=
                Date.parse(entry.points[i-1].source_modified_at))||
            (i>0&&Date.parse(observed_at)<
                Date.parse(entry.points[i-1].observed_at)))
            throw Error('Chart archive lineage or order invalid.');
        return {...compact(verified,Date.parse(observed_at)),
            break_before};
    });
    if(Date.parse(points[points.length-1].observed_at)>
        entry.last_received_ms)
        throw Error('Chart archive receipt order invalid.');
    return {
        project_id:entry.project_id,
        experiment_id:entry.experiment_id,
        points,last_received_ms:entry.last_received_ms,
        bucket_started_ms:entry.bucket_started_ms,
    };
}
class ProgressHistory {
    constructor(file=null) {
        this.byJob=new Map();
        // Cache only the most recently requested Bees chart, not every
        // archived run. Raw samples remain the sole durable history.
        this.chartJob=null;
        this.chartCache=new WeakMap();
        this.file=file;
        this.directory=file?file+'.d':null;
        this.dirtyJobs=new Set();
        this.issues=new Map();
        this.last_saved_ms=0;
        if(!file)return;
        // Preserve the old monolithic cache as a migration source.
        if(fs.existsSync(file)) {
            try {
                if(fs.statSync(file).size>MAX_FILE_BYTES)
                    throw Error('Chart archive is too large.');
                const saved=JSON.parse(fs.readFileSync(file,'utf8'));
                if(saved.version!==1||!Array.isArray(saved.samples)||saved.samples.length>MAX_JOBS)
                    throw Error('Invalid chart archive format.');
                for(const entry of saved.samples) {
                    if(entry?.project_id==='ants')continue;
                    try {
                        this.byJob.set(entry.job_id,validatedEntry(entry));
                        this.dirtyJobs.add(entry.job_id);
                    }catch {
                        this.issues.set('legacy','Some legacy chart entries are invalid; original file retained.');
                    }
                }
            }catch {
                this.issues.set('legacy','Stored legacy comparison history is invalid; file retained for inspection.');
            }
        }
        try {
            if(fs.existsSync(this.directory)) {
                if(!fs.lstatSync(this.directory).isDirectory())
                    throw Error('Unsafe chart directory.');
                const files=fs.readdirSync(this.directory).filter(name=>
                    name.endsWith('.json')&&UUID.test(name.slice(0,-5)))
                    .map(name=>({name,stat:fs.lstatSync(path.join(this.directory,name))}))
                    .sort((a,b)=>b.stat.mtimeMs-a.stat.mtimeMs).slice(0,MAX_JOBS);
                for(const {name,stat} of files) {
                    const id=name.slice(0,-5);
                    try {
                        if(!stat.isFile()||stat.size>MAX_FILE_BYTES)
                            throw Error('Unsafe chart cache file.');
                        const entry=JSON.parse(fs.readFileSync(path.join(this.directory,name),'utf8'));
                        if(entry.job_id!==id)throw Error('Wrong chart job identity.');
                        const verified=validatedEntry(entry);
                        const prior=this.byJob.get(id);
                        if(!prior||verified.last_received_ms>=prior.last_received_ms) {
                            this.byJob.set(id,verified);
                            this.dirtyJobs.delete(id);
                        }
                    }catch {
                        this.issues.set(id,'Stored comparison history invalid for '+id+'; original retained.');
                    }
                }
            }
        }catch(error) {
            this.issues.set('directory','Comparison cache unavailable: '+String(error.message||error).slice(0,120));
        }
        this.trim();
    }
    trim() {
        const newest=[...this.byJob].sort((a,b)=>b[1].last_received_ms-a[1].last_received_ms);
        for(const [id] of newest.slice(MAX_JOBS)) {
            this.byJob.delete(id);
            this.dirtyJobs.delete(id);
        }
    }
    get persistError() {
        return this.issues.size?[...this.issues.values()].slice(0,3).join(' '):null;
    }
    // Restore missing local history from the durable observations, using the
    // same chart selector and decimator as live reports. WAN learner totals
    // were pooled after archival and cannot be reconstructed from this file.
    recover(root,jobs) {
        for(const job of jobs) {
            if(!['bees_native','bees_rollout'].includes(job.project_id)||
                !UUID.test(String(job.id))||
                (job.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0))continue;
            const prior=this.byJob.get(job.id);
            const last=prior?.points.at(-1);
            const final=job.final_progress;
            if(prior?.points.length>1&&(!final||
                Date.parse(last.source_modified_at)>=Date.parse(final.source_modified_at)))continue;
            const filename=path.join(root,'hub-observations-v1',job.id+'.jsonl');
            if(!fs.existsSync(filename))continue;
            let fd;
            try {
                const stat=fs.lstatSync(filename);
                if(!stat.isFile()||stat.size>512*1024*1024)throw Error('Unsafe or oversized observation archive.');
                fd=fs.openSync(filename,fs.constants.O_RDONLY|(fs.constants.O_NOFOLLOW||0));
                const candidate=new ProgressHistory();
                const buffer=Buffer.alloc(256*1024);
                let pending=Buffer.alloc(0),offset=0,raw={},fingerprint=null;
                const consume=line=>{
                    let row;
                    try {row=JSON.parse(line.toString('utf8'));}catch{return;}
                    if(row?.schema_version!==1||row.job_id!==job.id||
                        row.project_id!==job.project_id||row.observation_kind==='host_only')return;
                    const received=Date.parse(row.observed_at);
                    if(!Number.isSafeInteger(received))return;
                    try {
                        const progress=validateProgress({
                            schema_version:1,source:'hub-metrics-v1',
                            experiment_id:row.experiment_id,segment_id:row.segment_id,
                            source_modified_at:row.source_modified_at,steps_completed:row.steps_completed,
                            metrics:{...row.metrics,...row.gameplay_totals}
                        },job.project_id);
                        const nextRaw=gameplayMetrics(progress.metrics);
                        if(nextRaw.bees_raw_epoch) {
                            raw=nextRaw;fingerprint=row.gameplay_fingerprint??null;
                        }else if(!fingerprint||fingerprint!==row.gameplay_fingerprint) {
                            raw={};fingerprint=null;
                        }
                        const metrics={...selectChartMetrics(withoutRaw(progress.metrics),
                            row.resource_metrics||{},job.metric_selection,progress.steps_completed),...raw};
                        const chart=validateProgress({...progress,metrics},job.project_id);
                        candidate.record(job.id,job.project_id,chart,received);
                    }catch { /* Invalid observations contribute no chart value. */ }
                };
                while(offset<stat.size) {
                    const n=fs.readSync(fd,buffer,0,Math.min(buffer.length,stat.size-offset),offset);
                    if(n<=0)break;
                    offset+=n;
                    const data=Buffer.concat([pending,buffer.subarray(0,n)]);
                    let start=0,end;
                    while((end=data.indexOf(10,start))!==-1) {
                        if(end-start<=512*1024)consume(data.subarray(start,end));
                        start=end+1;
                    }
                    pending=data.subarray(start);
                    if(pending.length>512*1024)throw Error('Observation record exceeds size limit.');
                }
                const restored=candidate.byJob.get(job.id);
                if(restored&&(!prior||(
                    restored.experiment_id===prior.experiment_id&&
                    Date.parse(restored.points[0].source_modified_at)<=Date.parse(prior.points[0].source_modified_at)&&
                    Date.parse(restored.points.at(-1).source_modified_at)>=Date.parse(last.source_modified_at)&&
                    (restored.points.length>prior.points.length||
                        Date.parse(restored.points.at(-1).source_modified_at)>Date.parse(last.source_modified_at))))) {
                    this.byJob.set(job.id,restored);
                    this.dirtyJobs.add(job.id);
                }
            }catch(error) {
                this.issues.set('recover:'+job.id,'Could not recover comparison history for '+job.id+': '+String(error.message||error).slice(0,100));
            }finally {if(fd!==undefined)fs.closeSync(fd);}
        }
        this.trim();
        this.persist(Date.now(),true);
    }
    record(jobId,projectId,progress,receivedMs=Date.now()) {
        if(!PROJECT.test(String(projectId))||['bees','ants'].includes(projectId)||
            !UUID.test(String(jobId))||!progress||
            progress.source!=='hub-metrics-v1'||
            !Number.isFinite(receivedMs))
            return false;
        const point=compact(progress,receivedMs);
        let entry=this.byJob.get(jobId);
        if(!entry) {
            // Old histories are discarded entirely; this is bounded memory,
            // never an archive or a source for training comparisons.
            if(this.byJob.size>=MAX_JOBS) {
                let oldestId=null,oldestTime=Infinity;
                for(const [id,item] of this.byJob) {
                    if(item.last_received_ms<oldestTime) {
                        oldestId=id;oldestTime=item.last_received_ms;
                    }
                }
                this.byJob.delete(oldestId);
                this.dirtyJobs.delete(oldestId);
            }
            entry={project_id:projectId,experiment_id:point.experiment_id,
                points:[],last_received_ms:receivedMs};
            this.byJob.set(jobId,entry);
        }
        if(entry.project_id!==projectId||
            entry.experiment_id!==point.experiment_id||
            receivedMs<entry.last_received_ms)return false;
        const previous=entry.points[entry.points.length-1];
        // The source file is written atomically. Repeated reads of the same
        // exact source version must never manufacture extra chart points.
        if(previous&&
            Date.parse(point.source_modified_at)<=
                Date.parse(previous.source_modified_at))return false;
        point.break_before=Boolean(previous&&(
            point.segment_id!==previous.segment_id||
            (point.metrics?.bees_raw_epoch&&previous.metrics?.bees_raw_epoch&&
                point.metrics.bees_raw_epoch.value!==previous.metrics.bees_raw_epoch.value)||
            (Number.isSafeInteger(point.steps_completed)&&
                Number.isSafeInteger(previous.steps_completed)&&
                point.steps_completed<previous.steps_completed)||
            Object.entries(point.metrics||{}).some(([key,metric])=>
                previous.metrics?.[key]&&
                previous.metrics[key].unit!==metric.unit)));
        if(previous&&entry.points.length>1&&!point.break_before&&
            receivedMs-entry.bucket_started_ms<MIN_SAMPLE_INTERVAL_MS) {
            // Coalesce a recent sample without losing the discontinuity
            // carried by the point being replaced. A segment transition or
            // rollback must remain visually distinct after later updates.
            point.break_before=point.break_before||previous.break_before;
            entry.points[entry.points.length-1]=point;
        }else {
            entry.points.push(point);
            entry.bucket_started_ms=receivedMs;
        }
        if(entry.points.length>MAX_POINTS) {
            // Keep the first reference point and decimate the older samples
            // without erasing discontinuities or the latest observation.
            const old=entry.points;
            const retained=[old[0]];
            for(let i=2;i<old.length-1;i+=2) {
                retained.push({...old[i],
                    break_before:old[i].break_before||old[i-1].break_before});
            }
            retained.push({...old[old.length-1],
                break_before:old[old.length-1].break_before||
                    old[old.length-2].break_before});
            entry.points=retained;
        }
        entry.last_received_ms=receivedMs;
        this.dirtyJobs.add(jobId);
        return true;
    }
    persist(receivedMs=Date.now(),force=false) {
        if(!this.file||!this.dirtyJobs.size)return;
        if(!force&&this.last_saved_ms&&receivedMs-this.last_saved_ms<MIN_SAMPLE_INTERVAL_MS)return;
        this.last_saved_ms=receivedMs;
        try {
            fs.mkdirSync(this.directory,{recursive:true,mode:0o700});
            if(!fs.lstatSync(this.directory).isDirectory())throw Error('Unsafe chart directory.');
            this.issues.delete('directory');
        }catch(error) {
            this.issues.set('directory','Comparison cache unavailable: '+String(error.message||error).slice(0,120));
            return;
        }
        for(const id of this.dirtyJobs) {
            const entry=this.byJob.get(id);
            if(!entry){this.dirtyJobs.delete(id);continue;}
            const filename=path.join(this.directory,id+'.json');
            const pending=filename+'.'+crypto.randomBytes(8).toString('hex')+'.tmp';
            try {
                const body=JSON.stringify({job_id:id,...entry})+'\n';
                if(Buffer.byteLength(body,'utf8')>MAX_FILE_BYTES)throw Error('Per-job chart archive exceeds size cap.');
                fs.writeFileSync(pending,body,{flag:'wx',mode:0o600});
                if(this.issues.get(id)?.startsWith('Stored comparison history invalid')&&fs.existsSync(filename))
                    fs.renameSync(filename,filename+'.invalid-'+crypto.randomBytes(8).toString('hex'));
                fs.renameSync(pending,filename);
                this.dirtyJobs.delete(id);
                this.issues.delete(id);
            }catch(error) {
                this.issues.set(id,'Comparison history was not saved for '+id+': '+String(error.message||error).slice(0,120));
            }finally {
                try {if(fs.existsSync(pending))fs.unlinkSync(pending);}catch {}
            }
        }
    }
    latestBees(jobId) {
        const entry=this.byJob.get(jobId);
        if(!entry||!['bees_native','bees_rollout'].includes(entry.project_id))return null;
        const points=entry.points;
        const latest=points.at(-1);
        if(!latest)return null;
        // Same interval boundaries as Compare, not a second rolling window.
        let prior=null;
        for(let i=points.length-2;i>=0;i--) {
            if(points[i].metrics?.bees_raw_epoch) {prior=points[i];break;}
        }
        return chartGameplayPoints(prior?[prior,latest]:[latest]).at(-1);
    }
    revision(jobId) {
        const entry=this.byJob.get(jobId);
        return entry?[entry.last_received_ms,entry.points.length,
            entry.points.at(-1)?.source_modified_at]:null;
    }
    chartPoints(jobId,entry) {
        if(this.chartJob!==jobId) {
            this.chartJob=jobId;
            this.chartCache=new WeakMap();
        }
        return chartGameplayPoints(entry.points,this.chartCache);
    }
    snapshot(projectId,knownJobs) {
        const known=new Set(knownJobs.filter(j=>j.project_id===projectId)
            .map(j=>j.id));
        return {
            project_id:projectId,
            ephemeral:!this.file||Boolean(this.persistError),
            storage_warning:this.persistError,
            max_tracked_jobs:MAX_JOBS,max_samples_per_job:MAX_POINTS,
            samples:[...this.byJob].filter(([id,e])=>
                e.project_id===projectId&&known.has(id))
                .map(([jobId,e])=>({
                    job_id:jobId,points:['bees_native','bees_rollout'].includes(e.project_id)
                        ?this.chartPoints(jobId,e):e.points.map(p=>({...p})),
                })),
        };
    }
}
module.exports={ProgressHistory};
