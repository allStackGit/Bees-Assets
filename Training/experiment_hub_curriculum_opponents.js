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
function opponentOrder(a,b) {
    return a.step-b.step||(a.completed_stage??-1)-(b.completed_stage??-1)||
        a.model_sha256.localeCompare(b.model_sha256);
}
function selection(entries,control) {
    if(!control.limit)return [];
    const unique=new Map(entries.slice().sort(opponentOrder).filter(r=>!control.excluded.includes(r.model_sha256))
        .map(r=>[r.model_sha256,r]));
    const eligible=[...unique.values()].sort(opponentOrder);
    const pinned=eligible.filter(r=>control.pinned.includes(r.model_sha256));
    const others=eligible.filter(r=>!control.pinned.includes(r.model_sha256));
    const remaining=control.limit-pinned.length;
    return [...pinned,...(remaining>0?others.slice(-remaining):[])]
        .sort(opponentOrder).map(r=>r.model_sha256);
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
                list.some(sha=>typeof sha!=='string'||!SHA.test(sha)||!known[name].has(sha)))
                throw Error('Select only archived, distinct checkpoint identities.');
        }
        if(row.pinned.length>row.limit||row.pinned.some(sha=>row.excluded.includes(sha)))
            throw Error('Pinned checkpoints must fit within the limit and cannot also be excluded.');
    }
}

function localJobRoot(dataRoot,job) {
    const root=loadRoots(dataRoot).roots.bees_native;
    if(!trustedRoot(root))throw Error('The configured local Bees artifact root is unavailable.');
    if(!UUID.test(job.id))throw Error('Invalid Bees job identity.');
    const jobRoot=directory(path.join(root,job.id));
    const frozen=JSON.parse(regular(path.join(jobRoot,'job.json'),4*1024*1024));
    if(frozen.job_id!==job.id||frozen.runtime_version!==job.frozen_parameters?.runtime_version)
        throw Error('Local artifact identity differs from the managed job.');
    return {root,jobRoot,frozen};
}
function savedSnapshot(jobRoot,sha,verify=false) {
    if(typeof sha!=='string'||!SHA.test(sha))throw Error('Invalid saved evaluation opponent identity.');
    const folder=directory(path.join(jobRoot,'saved-evaluation-opponents',sha));
    const row=JSON.parse(regular(path.join(folder,'snapshot.json'),4096));
    const model=path.join(folder,'model.onnx');
    if(!object(row,['schema_version','step','model_sha256'])||row.schema_version!==1||
        !Number.isSafeInteger(row.step)||row.step<0||row.model_sha256!==sha||
        regularStat(model).size<1||(verify&&hash(regular(model,Infinity))!==sha))
        throw Error('Saved evaluation opponent changed.');
    return {completed_stage:null,step:row.step,model_sha256:sha};
}
function savedEntries(jobRoot) {
    const archive=path.join(jobRoot,'saved-evaluation-opponents');
    if(!fs.existsSync(archive))return [];
    directory(archive);
    return fs.readdirSync(archive).filter(name=>SHA.test(name))
        .map(sha=>savedSnapshot(jobRoot,sha)).sort(opponentOrder);
}
function hasSavedEvaluationOpponent(dataRoot,job,sha) {
    try {return savedSnapshot(localJobRoot(dataRoot,job).jobRoot,sha,true).model_sha256===sha;}
    catch {return false;}
}
function supportsSavedEvaluation({root,frozen}) {
    try {
        const runtime=directory(path.dirname(frozen.training_script));
        if(!runtime.startsWith(path.join(root,'_immutable_runtime','installed')+path.sep))return false;
        return regular(path.join(runtime,'bees_curriculum_opponents.py'),1024*1024)
            .includes(Buffer.from('def saved_evaluation_entries('));
    }catch{return false;}
}
function savedEvaluationCheckpoints(hub,dataRoot,body,write=false) {
    const jobs=hub.snapshot().jobs.filter(j=>j.project_id==='bees_native'&&!j.evaluation_history_only&&j.assigned_machine_id);
    if(!write&&body.job_id===null) {
        const checkpoints=[],root=loadRoots(dataRoot).roots.bees_native;
        if(!trustedRoot(root))return {checkpoints};
        for(const job of jobs) {
            if(!UUID.test(job.id)||!fs.existsSync(path.join(root,job.id,'saved-evaluation-opponents')))continue;
            try {for(const row of savedEntries(localJobRoot(dataRoot,job).jobRoot))
                checkpoints.push({...row,job_id:job.id});}
            catch { /* Remote or unavailable artifacts are not selectable. */ }
        }
        return {checkpoints};
    }
    if(!object(body,write?['job_id','step','model_sha256']:['job_id'])||!UUID.test(body.job_id))
        throw Error('Select a valid managed Bees job.');
    const job=jobs.find(j=>j.id===body.job_id);
    if(!job)throw Error('Bees job not found.');
    const local=localJobRoot(dataRoot,job),{jobRoot,frozen}=local;
    const lineage=frozen.lineage_root_id||job.id;
    if(!UUID.test(lineage))throw Error('Invalid checkpoint lineage.');
    const behavior=path.join(jobRoot,'results',lineage,'BeesRL1v1');
    function candidates() {
        const rows=[];
        if(trustedRoot(behavior))rows.push(...fs.readdirSync(behavior)
            .filter(name=>/^BeesRL1v1-[0-9]+\.pair\.json$/.test(name)).flatMap(name=>{
                try {
                    const row=JSON.parse(regular(path.join(behavior,name),4096));
                    if(!object(row,['schema_version','step','checkpoint_sha256','model_sha256'])||
                        row.schema_version!==1||!Number.isSafeInteger(row.step)||row.step<0||
                        name!=='BeesRL1v1-'+row.step+'.pair.json'||
                        !SHA.test(row.checkpoint_sha256)||!SHA.test(row.model_sha256)||
                        regularStat(path.join(behavior,'BeesRL1v1-'+row.step+'.onnx')).size<1)return [];
                    return [{step:row.step,model_sha256:row.model_sha256,
                        model:path.join(behavior,'BeesRL1v1-'+row.step+'.onnx')}];
                }catch{return [];}
            }));
        // Evaluation snapshots have their own immutable model receipt even
        // after the numbered optimizer checkpoint has been rotated away.
        const evaluationRoot=path.join(jobRoot,'checkpoint-evaluations');
        const snapshotDirs=[path.join(evaluationRoot,'baseline'),path.join(evaluationRoot,'pending')];
        for(const state of ['queued','completed','failed']) {
            const folder=path.join(evaluationRoot,state);
            if(trustedRoot(folder))for(const name of fs.readdirSync(folder))
                if(/^[a-f0-9-]{64,110}$/.test(name))snapshotDirs.push(path.join(folder,name));
        }
        for(const folder of snapshotDirs) {
            try {
                directory(folder);
                const row=JSON.parse(regular(path.join(folder,'snapshot.json'),4096));
                const model=path.join(folder,'model.onnx');
                if(row.schema_version!==1||!Number.isSafeInteger(row.step)||row.step<0||
                    typeof row.model_sha256!=='string'||!SHA.test(row.model_sha256)||
                    regularStat(model).size<1)continue;
                rows.push({step:row.step,model_sha256:row.model_sha256,model});
            }catch{ /* The evaluator may have moved the snapshot. Refresh to retry. */ }
        }
        return [...new Map(rows.map(row=>[row.step+':'+row.model_sha256,row])).values()]
            .sort((a,b)=>b.step-a.step);
    }
    let saved=null;
    if(write) {
        if(!Number.isSafeInteger(body.step)||body.step<0||typeof body.model_sha256!=='string'||!SHA.test(body.model_sha256))
            throw Error('Select a valid saved training checkpoint.');
        const sha=body.model_sha256,archive=path.join(jobRoot,'saved-evaluation-opponents');
        const target=path.join(archive,sha);
        if(fs.existsSync(target))saved=savedSnapshot(jobRoot,sha,true);
        else {
            const candidate=candidates().find(row=>row.step===body.step&&row.model_sha256===sha);
            if(!candidate)throw Error('Training checkpoint is no longer available. Refresh the list.');
            fs.mkdirSync(archive,{recursive:true,mode:0o700});directory(archive);
            const temporary=fs.mkdtempSync(path.join(archive,'.save-'));
            try {
                const source=candidate.model;
                const model=path.join(temporary,'model.onnx');
                // Numbered files are atomically replaced by the learner.
                // Retain their immutable inode and verify against the receipt.
                regularStat(source);
                try {fs.linkSync(source,model);}
                catch(error) {
                    if(!['EXDEV','EPERM','EOPNOTSUPP','ENOSYS'].includes(error.code))throw error;
                    fs.copyFileSync(source,model,fs.constants.COPYFILE_EXCL);
                }
                if(hash(regular(model,Infinity))!==sha)
                    throw Error('Training checkpoint changed while saving. Refresh the list.');
                fs.writeFileSync(path.join(temporary,'snapshot.json'),JSON.stringify({
                    schema_version:1,step:body.step,model_sha256:sha,
                })+'\n',{flag:'wx',mode:0o600});
                fs.renameSync(temporary,target);
                saved=savedSnapshot(jobRoot,sha);
            }finally{fs.rmSync(temporary,{recursive:true,force:true});}
        }
        if(saved.step!==body.step)throw Error('Model already saved at a different training coordinate.');
    }
    return {job_id:job.id,candidates:candidates().map(({step,model_sha256})=>({step,model_sha256})),
        checkpoints:savedEntries(jobRoot),saved,
        automatic_supported:supportsSavedEvaluation(local),
        automatic_enabled:Boolean(frozen.curriculum_evaluation_opponents)};
}
function curriculumOpponentControl(hub,dataRoot,body,write=false) {
    if(!object(body,write?['job_id','revision','controls']:['job_id'])||!UUID.test(body.job_id))
        throw Error('Select a valid managed Bees job.');
    const job=hub.snapshot().jobs.find(j=>j.id===body.job_id&&j.project_id==='bees_native'&&!j.evaluation_history_only);
    if(!job)throw Error('Bees job not found.');
    const limits=Object.fromEntries(POOLS.map(name=>[name,job.frozen_parameters?.['curriculum_'+name+'_opponents']??0]));
    if(!POOLS.some(name=>limits[name]>0))throw Error('This job uses manual opponent selection.');
    const local=localJobRoot(dataRoot,job),{jobRoot,frozen}=local;
    if(POOLS.some(name=>(frozen['curriculum_'+name+'_opponents']??0)!==limits[name]))
        throw Error('Local artifact identity differs from the managed job.');
    const archive=directory(path.join(jobRoot,'curriculum-opponents'));
    const controlFile=path.join(archive,'control.json');
    const raw=regular(controlFile);
    let controls=JSON.parse(raw),revision=hash(raw);
    const active=JSON.parse(regular(path.join(archive,'active-stage.json'),4096));
    if(!object(active,['stage','step'])||!Number.isSafeInteger(active.stage)||active.stage<1||active.stage>64||
        !Number.isSafeInteger(active.step)||active.step<0)throw Error('Invalid current curriculum stage.');
    const entries=fs.readdirSync(archive).filter(name=>/^(stage-[0-9]{3}|step-[0-9]{1,12})$/.test(name)).sort().map(name=>{
        const folder=directory(path.join(archive,name));
        const row=JSON.parse(regular(path.join(folder,'identity.json'),4096));
        const model=path.join(folder,'model.onnx'),stat=fs.lstatSync(model);
        const periodic=name.startsWith('step-');
        if(!object(row,['completed_stage','step','model_sha256'])||
            (periodic?row.completed_stage!==null||row.step<1||name!=='step-'+row.step:
                row.completed_stage!==Number(name.slice(6))||row.completed_stage>64)||
            !Number.isSafeInteger(row.step)||row.step<0||!SHA.test(row.model_sha256)||
            !stat.isFile()||stat.isSymbolicLink()||fs.realpathSync(model)!==model||stat.size<1)
            throw Error('Invalid archived curriculum checkpoint.');
        return periodic?{...row,periodic:true}:row;
    }).sort(opponentOrder);
    const saved=supportsSavedEvaluation(local)?savedEntries(jobRoot):[];
    const known={training:new Set(entries.map(r=>r.model_sha256)),
        evaluation:new Set([...entries,...saved].map(r=>r.model_sha256))};
    const available=[...entries.filter(row=>(row.completed_stage===null||row.completed_stage<active.stage)&&row.step<=active.step),...saved];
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
    return {job_id:job.id,stage:active.stage,step:active.step,revision,controls,entries:[...entries,...saved],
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
                (!Array.isArray(job.curriculum?.stages)&&!job.opponent_snapshot_interval))continue;
        }catch {continue;}
        const checkpoints=[];
        for(let stage=1;stage<=Math.min(64,job.curriculum?.stages?.length??0);stage++) {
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
        const archive=path.join(jobRoot,'curriculum-opponents');
        if(trustedRoot(archive))for(const name of fs.readdirSync(archive).filter(n=>/^step-[0-9]{1,12}$/.test(n))) {
            try {
                const folder=directory(path.join(archive,name));
                const row=JSON.parse(regular(path.join(folder,'identity.json'),4096));
                if(!object(row,['completed_stage','step','model_sha256'])||
                    row.completed_stage!==null||!Number.isSafeInteger(row.step)||row.step<1||
                    name!=='step-'+row.step||typeof row.model_sha256!=='string'||!SHA.test(row.model_sha256)||
                    regularStat(path.join(folder,'model.onnx')).size<1)continue;
                checkpoints.push({...row,job_id:id});
            }catch { /* An unpublished or removed periodic checkpoint is not selectable. */ }
        }
        return {checkpoints:checkpoints.sort(opponentOrder)};
    }
    return {checkpoints:[]};
}
module.exports={curriculumOpponentControl,selection,observationCheckpoints,
    savedEvaluationCheckpoints,hasSavedEvaluationOpponent};
