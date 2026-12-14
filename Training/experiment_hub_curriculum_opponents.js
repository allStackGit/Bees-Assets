'use strict';

// Local-only operator controls. No remote artifact mount is a write authority.
const fs=require('node:fs');
const path=require('node:path');
const crypto=require('node:crypto');
const {loadRoots,trustedRoot}=require('./experiment_hub_job_export');
const UUID=/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const SHA=/^[0-9a-f]{64}$/;
const POOLS=['training','evaluation'];
const hash=bytes=>crypto.createHash('sha256').update(bytes).digest('hex');
function object(value,keys) {
    return value&&typeof value==='object'&&!Array.isArray(value)&&
        Object.keys(value).sort().join(',')===keys.slice().sort().join(',');
}
function regularStat(file,max=Infinity) {
    const stat=fs.lstatSync(file);
    if(!stat.isFile()||stat.isSymbolicLink()||fs.realpathSync(file)!==file||
        stat.size>max||(typeof process.getuid==='function'&&stat.uid!==process.getuid()))
        throw Error('Invalid local curriculum opponent file.');
    return stat;
}
function regular(file,max=65536) {
    regularStat(file,max);
    return fs.readFileSync(file);
}
function directory(file) {
    if(!trustedRoot(file))throw Error('Curriculum opponent archive is unavailable or not locally owned.');
    return file;
}
function selection(entries,control) {
    if(!control.limit)return [];
    const unique=new Map(entries.filter(r=>!control.excluded.includes(r.model_sha256))
        .map(r=>[r.model_sha256,r]));
    const eligible=[...unique.values()].sort((a,b)=>a.completed_stage-b.completed_stage);
    const pinned=eligible.filter(r=>control.pinned.includes(r.model_sha256));
    const others=eligible.filter(r=>!control.pinned.includes(r.model_sha256));
    const remaining=control.limit-pinned.length;
    return [...pinned,...(remaining>0?others.slice(-remaining):[])]
        .sort((a,b)=>a.completed_stage-b.completed_stage).map(r=>r.model_sha256);
}
function validate(control,limits,known) {
    if(!object(control,['schema_version',...POOLS])||control.schema_version!==1)
        throw Error('Invalid curriculum opponent controls.');
    for(const name of POOLS) {
        const row=control[name];
        if(!object(row,['limit','pinned','excluded'])||!Number.isSafeInteger(row.limit)||
            row.limit<0||row.limit>64||Boolean(row.limit)!==Boolean(limits[name]))
            throw Error('Pool mode is frozen for this job; automatic limits must be 1–64.');
        for(const key of ['pinned','excluded']) {
            const list=row[key];
            if(!Array.isArray(list)||list.length>64||new Set(list).size!==list.length||
                list.some(sha=>typeof sha!=='string'||!SHA.test(sha)||!known.has(sha)))
                throw Error('Select only archived, distinct checkpoint identities.');
        }
        if(row.pinned.length>row.limit||row.pinned.some(sha=>row.excluded.includes(sha)))
            throw Error('Pinned checkpoints must fit within the limit and cannot also be excluded.');
    }
}
function curriculumOpponentControl(hub,dataRoot,body,write=false) {
    if(!object(body,write?['job_id','revision','controls']:['job_id'])||!UUID.test(body.job_id))
        throw Error('Select a valid managed Bees job.');
    const job=hub.snapshot().jobs.find(j=>j.id===body.job_id&&j.project_id==='bees_native'&&!j.evaluation_history_only);
    if(!job)throw Error('Bees job not found.');
    const limits=Object.fromEntries(POOLS.map(name=>[name,job.frozen_parameters?.['curriculum_'+name+'_opponents']??0]));
    if(!POOLS.some(name=>limits[name]>0))throw Error('This job uses manual opponent selection.');
    const root=loadRoots(dataRoot).roots.bees_native;
    if(!trustedRoot(root))throw Error('The configured local Bees artifact root is unavailable.');
    const jobRoot=directory(path.join(root,job.id));
    const frozen=JSON.parse(regular(path.join(jobRoot,'job.json'),4*1024*1024));
    if(frozen.job_id!==job.id||frozen.runtime_version!==job.frozen_parameters.runtime_version||
        POOLS.some(name=>(frozen['curriculum_'+name+'_opponents']??0)!==limits[name]))
        throw Error('Local artifact identity differs from the managed job.');
    const archive=directory(path.join(jobRoot,'curriculum-opponents'));
    const controlFile=path.join(archive,'control.json');
    const raw=regular(controlFile);
    let controls=JSON.parse(raw),revision=hash(raw);
    const active=JSON.parse(regular(path.join(archive,'active-stage.json'),4096));
    if(!object(active,['stage','step'])||!Number.isSafeInteger(active.stage)||active.stage<1||active.stage>64||
        !Number.isSafeInteger(active.step)||active.step<0)throw Error('Invalid current curriculum stage.');
    const entries=fs.readdirSync(archive).filter(name=>/^stage-[0-9]{3}$/.test(name)).sort().map(name=>{
        const folder=directory(path.join(archive,name));
        const row=JSON.parse(regular(path.join(folder,'identity.json'),4096));
        const model=path.join(folder,'model.onnx'),stat=fs.lstatSync(model);
        if(!object(row,['completed_stage','step','model_sha256'])||
            row.completed_stage!==Number(name.slice(6))||row.completed_stage>64||
            !Number.isSafeInteger(row.step)||row.step<0||!SHA.test(row.model_sha256)||
            !stat.isFile()||stat.isSymbolicLink()||fs.realpathSync(model)!==model||stat.size<1)
            throw Error('Invalid archived curriculum checkpoint.');
        return row;
    });
    const known=new Set(entries.map(r=>r.model_sha256));
    const available=entries.filter(row=>row.completed_stage<active.stage&&row.step<=active.step);
    validate(controls,limits,known);
    if(write) {
        if(body.revision!==revision)throw Object.assign(Error('Pool controls changed. Refresh before saving.'),{status:409});
        validate(body.controls,limits,known);
        if(limits.evaluation&&!selection(available,body.controls.evaluation).length)
            throw Error('Retain at least one evaluation opponent.');
        const temporary=path.join(archive,'.control-'+crypto.randomUUID());
        const data=Buffer.from(JSON.stringify(body.controls)+'\n');
        try {
            fs.writeFileSync(temporary,data,{flag:'wx',mode:0o600});
            fs.renameSync(temporary,controlFile);
        }finally {try{fs.unlinkSync(temporary);}catch{}}
        controls=body.controls;revision=hash(data);
    }
    return {job_id:job.id,stage:active.stage,step:active.step,revision,controls,entries,
        retained:Object.fromEntries(POOLS.map(name=>[name,selection(name==='evaluation'?available:entries,controls[name])]))};
}
// The desktop observer selects the latest local job by progress mtime.
// Listing reads only small checkpoint identities; launching independently
// verifies the selected model's digest in the observer's private session.
function observationCheckpoints(dataRoot) {
    const root=path.join(dataRoot,'artifacts','bees_native');
    if(!trustedRoot(root))return {checkpoints:[]};
    const candidates=[];
    for(const id of fs.readdirSync(root)) {
        if(!UUID.test(id))continue;
        const jobRoot=path.join(root,id);
        try {
            const modified=regularStat(path.join(jobRoot,'progress.json')).mtimeMs;
            candidates.push({id,jobRoot,modified});
        }catch { /* No locally owned progress for this job. */ }
    }
    candidates.sort((a,b)=>b.modified-a.modified||b.id.localeCompare(a.id));
    for(const {id,jobRoot} of candidates) {
        let job;
        try {
            job=JSON.parse(regular(path.join(jobRoot,'job.json'),4*1024*1024));
            if(job?.job_id!==id||!job.game_binary||!job.training_script||
                !Array.isArray(job.curriculum?.stages))continue;
        }catch {continue;}
        const checkpoints=[];
        for(let stage=1;stage<=Math.min(64,job.curriculum.stages.length);stage++) {
            try {
                const folder=path.join(jobRoot,'curriculum-opponents',
                    'stage-'+String(stage).padStart(3,'0'));
                const row=JSON.parse(regular(path.join(folder,'identity.json'),4096));
                if(!object(row,['completed_stage','step','model_sha256'])||
                    row.completed_stage!==stage||!Number.isSafeInteger(row.step)||
                    row.step<0||row.step<job.curriculum.stages[stage-1].start_step||
                    typeof row.model_sha256!=='string'||!SHA.test(row.model_sha256)||
                    regularStat(path.join(folder,'model.onnx')).size<1)continue;
                checkpoints.push({...row,job_id:id});
            }catch { /* An unpublished or removed boundary is not selectable. */ }
        }
        return {checkpoints};
    }
    return {checkpoints:[]};
}
module.exports={curriculumOpponentControl,selection,observationCheckpoints};
