'use strict';

// Local-only administrative actions. User systemd owns both processes; the
// coordinator may request a restart but must never be its own relauncher.
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const crypto=require('node:crypto');
const net=require('node:net');
const {execFile,spawn}=require('node:child_process');
const {promisify}=require('node:util');
const localEvaluators=require('./experiment_hub_local_evaluators');
const courierEvaluators=require('./experiment_hub_local_courier_evaluators');
const beesEvaluators=require('./experiment_hub_local_bees_evaluators');
const run=promisify(execFile);
const {activeEvaluation,evaluationRules}=require('./experiment_hub_evaluation');

const SYSTEMCTL='/usr/bin/systemctl';
const UNITS=Object.freeze({
    coordinator:'bees-experiment-hub-standalone.service',
    agent:'bees-experiment-hub-agent.service',
});
const BUSY=new Set([
    'start_requested','launch_requested','running','stop_requested','unverified',
]);

function reject(message,status=409) {
    const error=Error(message);
    error.status=status;
    throw error;
}
function activeJobs(hub) {
    return hub.state.jobs.filter(job=>!job.capacity_released_at&&BUSY.has(job.status));
}
const MACHINE_ID=/^[a-z][a-z0-9_-]{0,47}$/;
// Establish the identity of the installed local service, not a guessed
// hostname or enrollment path. Never expose the credential in a response.
function authenticatedEnrollment(hub,rows) {
    const value=key=>{
        const matches=rows.filter(row=>row.startsWith(key+'='));
        if(matches.length!==1)return null;
        const raw=matches[0].slice(key.length+1).trim();
        return raw.replace(/^(['"])(.*)\1$/,'$2');
    };
    const id=value('EXPERIMENT_HUB_MACHINE_ID');
    const token=value('EXPERIMENT_HUB_AGENT_TOKEN');
    if(!MACHINE_ID.test(id||'')||!token)return null;
    try {
        hub.authenticateAgent(id,token);
        return id;
    }catch {return null;}
}
async function enrolledLocalAgent(hub) {
    if(process.platform!=='linux')return null;
    try {
        const {stdout}=await run(SYSTEMCTL,['--user','show',UNITS.agent,
            '--property=LoadState,ActiveState,MainPID,ExecStart,EnvironmentFiles'],
            {timeout:5000,maxBuffer:16384});
        const fields=Object.fromEntries(stdout.split('\n')
            .filter(line=>line.includes('='))
            .map(line=>[line.slice(0,line.indexOf('=')),line.slice(line.indexOf('=')+1)]));
        if(fields.LoadState!=='loaded')return null;
        const entry=path.join(__dirname,'experiment_hub_agent.js');
        // Accept a single configured private environment file, including
        // alternative enrollment locations. Multiple files are ambiguous.
        const match=/^(.+?)\s+\(ignore_errors=(?:no|yes)\)$/
            .exec((fields.EnvironmentFiles||'').trim());
        let file=null, configured=null;
        try {
            if(match&&!match[1].includes('(ignore_errors=')) {
                const candidate=match[1];
                if(path.isAbsolute(candidate)) {
                    const stat=fs.lstatSync(candidate);
                    if(stat.isFile()&&!stat.isSymbolicLink()&&
                        stat.uid===process.getuid()&&(stat.mode&0o077)===0&&
                        stat.size<=65536) {
                        configured=authenticatedEnrollment(hub,
                            fs.readFileSync(candidate,'utf8').split(/\r?\n/));
                        if(configured)file=candidate;
                    }
                }
            }
        }catch {
            // A missing or unreadable enrollment file cannot identify a
            // stopped agent. An active agent can still prove its ownership.
        }
        const pid=Number(fields.MainPID);
        if(fields.ActiveState==='active'&&Number.isSafeInteger(pid)&&pid>0) {
            // The process environment is authoritative for the live owner:
            // systemd's textual EnvironmentFiles format and paths can vary.
            const proc='/proc/'+pid;
            if(fs.statSync(proc).uid!==process.getuid())return null;
            const args=fs.readFileSync(proc+'/cmdline','utf8').split('\0');
            if(!args[1])return null;
            const script=path.resolve(fs.realpathSync(proc+'/cwd'),args[1]);
            if(fs.realpathSync(script)!==fs.realpathSync(entry))return null;
            const running=authenticatedEnrollment(hub,
                fs.readFileSync(proc+'/environ','utf8').split('\0'));
            if(!running||(configured&&configured!==running))return null;
            return {id:running,file};
        }
        // A stopped or failed managed unit can still have durable native
        // claims. Its authenticated enrollment identifies those claims.
        if(!['inactive','failed'].includes(fields.ActiveState)||pid!==0||
            !configured||!String(fields.ExecStart||'').includes(' '+entry+' '))
            return null;
        return {id:configured,file};
    }catch {return null;}
}
async function enrolledLocalAgentMachine(hub) {
    return (await enrolledLocalAgent(hub))?.id||null;
}
// The coordinator and learner share a canonical private rollout key. The
// operator selects only a machine ID; neither arbitrary URLs nor key paths
// come from the browser.
function approvedTinyBrainsWorkers(hub) {
    const root=path.dirname(hub.file);
    const keyDirectory=path.join(root,'private-rollouts','tinybrains');
    const key=path.join(keyDirectory,'rollout.key');
    let fingerprint=null;
    try {
        const stat=fs.lstatSync(key);
        if(stat.isFile()&&!stat.isSymbolicLink()&&
            stat.uid===process.getuid()&&(stat.mode&0o077)===0)
            fingerprint=crypto.createHash('sha256')
                .update(fs.readFileSync(key)).digest('hex');
    }catch {}
    const snapshot=hub.snapshot();
    const workers=snapshot.machines.filter(machine=>machine.status==='connected'&&
        machine.id!=='halifax'&&machine.installed_projects?.includes('tinybrains_rollout'))
        .map(machine=>{
            const slots=machine.tinybrains_rollout_slots||[];
            const named=slots.filter(entry=>Number.isSafeInteger(entry.slot)&&
                entry.slot>=0&&entry.slot<=1&&typeof entry.endpoint==='string')
                .sort((a,b)=>a.slot-b.slot);
            const valid=named.length===2&&named[0].slot===0&&named[1].slot===1&&
                [12134,12135].every((port,i)=>{
                    const endpoint=named[i].endpoint;
                    const match=/^(100\.\d{1,3}\.\d{1,3}\.\d{1,3}):(\d{4,5})$/.exec(endpoint);
                    return match&&net.isIP(match[1])===4&&
                        Number(match[2])===port;
                });
            const trusted=machine.native_preflight_passed===true&&
                fingerprint!==null&&machine.tinybrains_rollout_key_fingerprint===fingerprint;
            return {machine_id:machine.id,name:machine.name,
                endpoints:valid?named.map(entry=>entry.endpoint):[],
                ready:Boolean(valid&&trusted),
                reason:!valid?'Worker must advertise its two native TinyBrains slots.'
                    :!fingerprint?'Coordinator has no approved private TinyBrains rollout key.'
                    :!trusted?'Native preflight or HMAC fingerprint does not match Halifax.'
                    :null};
        });
    return {workers,keyDirectory};
}
async function configureTinyBrainsCollectors(hub,value) {
    if(!value||value.confirm_connect!==true||
        !MACHINE_ID.test(String(value.machine_id||''))||
        Object.keys(value).some(k=>!['confirm_connect','machine_id'].includes(k)))
        reject('Confirm one enrolled TinyBrains collector machine.',400);
    const enrollment=await enrolledLocalAgent(hub);
    const localId=enrollment?.id;
    const unit=await unitStatus('agent');
    if(!localId||!unit.managed)reject('Halifax native agent service is not configured for managed local deployment.');
    const activity=await restartActivity(hub,'agent');
    if(activity.count)reject('Reconfigure remote collectors only when Halifax native jobs are idle.');
    if(hub.state.jobs.some(job=>job.project_id==='tinybrains'&&
        !job.capacity_released_at&&job.lease_id&&
        job.assigned_machine_id===localId&&
        job.frozen_parameters?.remote_rollouts===true&&
        !['cancelled','finished','failed','stopped'].includes(job.status)))
        reject('Existing Halifax TinyBrains distributed reservations must be resolved before changing endpoints.');
    const {workers,keyDirectory}=approvedTinyBrainsWorkers(hub);
    const chosen=workers.find(worker=>worker.machine_id===value.machine_id&&worker.ready);
    if(!chosen)reject('Selected machine has not reported two trusted TinyBrains collector ports and native preflight.');
    const file=enrollment.file;
    if(!file)reject('Halifax agent enrollment file could not be verified.');
    const st=fs.lstatSync(file);
    if(!st.isFile()||st.isSymbolicLink()||
        st.uid!==process.getuid()||(st.mode&0o077)!==0)
        reject('Halifax agent environment permissions are not approved.');
    const existing=fs.readFileSync(file,'utf8');
    if(Buffer.byteLength(existing)>65536||existing.includes('\0'))
        reject('Halifax agent environment is invalid.');
    const variables={
        EXPERIMENT_HUB_TINYBRAINS_REMOTE_ENDPOINTS:chosen.endpoints.join(','),
        EXPERIMENT_HUB_TINYBRAINS_KEY_DIRECTORY:keyDirectory,
    };
    const rows=existing.split(/\r?\n/).filter(row=>
        !Object.keys(variables).some(name=>row.startsWith(name+'=')));
    const updated=rows.filter((row,index)=>index<rows.length-1||row!=='')
        .concat(Object.entries(variables).map(([name,v])=>name+'='+v)).join('\n')+'\n';
    if(updated===existing)
        return {configured:true,unchanged:true,endpoints:chosen.endpoints,
            message:'Halifax already approves these two collector endpoints.'};
    const temporary=file+'.'+crypto.randomBytes(6).toString('hex')+'.tmp';
    try {
        fs.writeFileSync(temporary,updated,{flag:'wx',mode:0o600});
        fs.renameSync(temporary,file);
    }finally {try{fs.unlinkSync(temporary);}catch{}}
    return {configured:true,unchanged:false,endpoints:chosen.endpoints,
        message:'Approved private learner endpoints saved; restart local agent to advertise both collectors.'};
}

async function restartActivity(hub,kind) {
    const jobs=activeJobs(hub);
    if(kind!=='agent')return {count:jobs.length,scope:'all'};
    const machine=await enrolledLocalAgentMachine(hub);
    return machine
        ?{count:jobs.filter(job=>!job.assigned_machine_id||
            job.assigned_machine_id===machine).length,
            scope:'local',machine_id:machine}
        :{count:jobs.length,scope:'all',machine_id:null};
}
async function unitStatus(kind,{runCommand=run,platform=process.platform,
    pid=process.pid}={}) {
    if(!Object.hasOwn(UNITS,kind))reject('Unknown local service.',400);
    const unit=UNITS[kind];
    const unavailable=reason=>({
        unit,installed:false,managed:false,active:false,pid:null,reason,
    });
    if(platform!=='linux')
        return unavailable('Local restart controls require Linux user systemd.');
    let stdout;
    try {
        ({stdout}=await runCommand(SYSTEMCTL,[
            '--user','show',unit,'--property=LoadState,ActiveState,MainPID,ExecStart',
        ],{timeout:5000,maxBuffer:16384}));
    }catch {
        return unavailable('Unable to inspect the local user systemd service.');
    }
    const fields=Object.fromEntries(stdout.split('\n').filter(Boolean)
        .map(line=>[line.slice(0,line.indexOf('=')),line.slice(line.indexOf('=')+1)]));
    if(fields.LoadState!=='loaded')
        return unavailable('User systemd unit not installed.');
    const entry=path.join(__dirname,kind==='coordinator'
        ?'experiment_hub_standalone.js':'experiment_hub_agent.js');
    // Do not let a button restart an unrelated or stale checkout's service.
    if(!String(fields.ExecStart||'').includes(' '+entry+' '))
        return unavailable('Installed service targets a different checkout; review its unit.');
    const mainPid=Number(fields.MainPID)||null;
    const active=fields.ActiveState==='active';
    const managed=kind==='coordinator'
        ?active&&mainPid===pid
        :true;
    return {
        unit,installed:true,managed,active,pid:mainPid,
        reason:managed?null:kind==='coordinator'
            ?'Dashboard is not running under its installed systemd unit.'
            :'Service is not managed.',
    };
}
async function status(hub) {
    const [tinybrains,courier]=await Promise.all([
        localEvaluators.status(hub),
        courierEvaluators.status(hub),
    ]);
    const [coordinator,agent]=await Promise.all([
        unitStatus('coordinator'),unitStatus('agent'),
    ]);
    const agentActivity=await restartActivity(hub,'agent');
    const snapshot=hub.snapshot();
    const localId=await enrolledLocalAgentMachine(hub);
    const remoteMachines=snapshot.machines.filter(machine=>
        machine.id!==localId&&
        (machine.evaluator_services?.length||machine.evaluator_service_issue||
            machine.status==='connected'&&machine.agent_platform==='linux'&&
            machine.installed_projects?.some(project=>['tinybrains','courier'].includes(project)))).map(machine=>({
        id:machine.id,name:machine.name,status:machine.status,
        platform:machine.agent_platform||null,
        native_restart_blocked:snapshot.jobs.some(job=>
            (!job.assigned_machine_id||job.assigned_machine_id===machine.id)&&
            !job.capacity_released_at&&BUSY.has(job.status)),
        installed_projects:(machine.installed_projects||[]).filter(project=>
            ['tinybrains','courier'].includes(project)),
        issue:machine.evaluator_service_issue||null,
        services:(machine.evaluator_services||[]).map(entry=>({...entry})),
    }));
    // Archived receipts belong to the coordinator, not to the live local
    // agent. A failed enrollment probe must not erase the evaluation library.
    const beesJobs=snapshot.jobs.filter(job=>job.project_id==='bees_native'&&
        job.assigned_machine_id&&activeEvaluation(job)&&job.dispatch_id);
    const localBeesJobs=beesJobs.filter(job=>job.assigned_machine_id===localId);
    const beesAvailable=Boolean(localId&&snapshot.machines.some(machine=>
        machine.id===localId&&machine.installed_projects?.includes('bees_native')));
    const eligibleBeesJobs=new Set();
    if(beesAvailable) {
        const suites=new Set(localBeesJobs.flatMap(job=>
            evaluationRules(activeEvaluation(job)).map(rule=>rule.suite_id)));
        for(const suite of suites)
            for(const target of hub.evaluationTargets('bees_native',localId,suite))
                eligibleBeesJobs.add(target.job_id);
    }
    let queuedBeesJobs=new Set();
    if(beesAvailable)try {
        queuedBeesJobs=new Set(beesEvaluators.queuedJobIds(localId,localBeesJobs));
    }catch { /* Existing inventory reports machine enrollment failures. */ }
    const beesLeases=snapshot.reservations.filter(lease=>lease.evaluator_owner==='bees-local'&&
        ['offered','acknowledged'].includes(lease.status));
    const localBeesLeases=beesLeases.filter(lease=>lease.machine_id===localId);
    const workJobs=localBeesJobs.filter(job=>eligibleBeesJobs.has(job.id)||
        queuedBeesJobs.has(job.id)||job.bees_evaluation_work_pending||
        job.bees_evaluation_history_pending||job.bees_evaluation_failure_pending||
        job.bees_evaluation_paused||BUSY.has(job.status)||
        beesLeases.some(lease=>lease.evaluator_job_id===job.id));
    const inventory=await beesEvaluators.inventory(localId,workJobs,localBeesLeases);
    const workIds=new Set(workJobs.map(job=>job.id));
    const beesWork=beesJobs.map(job=>{
        const lease=beesLeases.find(item=>item.evaluator_job_id===job.id);
        let history=null,archiveIssue=null;
        try {
            const archive=hub.evaluationHistory.load(job.id,job.project_id);
            const accepted=archive.records.filter(row=>row.dispatch_id===job.dispatch_id);
            const failed=archive.diagnostics.filter(row=>row.dispatch_id===job.dispatch_id&&
                row.evaluation_status==='failed');
            const entries=[...accepted.slice(-25),...failed.slice(-25)].sort((a,b)=>
                String(b.observed_at).localeCompare(String(a.observed_at)));
            history={completed_count:accepted.length,failed_count:failed.length,
                recent:entries.slice(0,25).map(row=>({
                    step:row.steps_completed,sha256:row.checkpoint_sha256,
                    observed_at:row.observed_at,status:row.evaluation_status==='failed'?'failed':'completed',
                    trials:row.trials,successes:row.successes,reason:row.reason,
                }))};
        }catch(error){archiveIssue=String(error.message||error).slice(0,200);}
        const cancelled=snapshot.reservations.findLast(l=>l.evaluator_owner==='bees-local'&&
            l.evaluator_job_id===job.id&&l.evaluator_dispatch_id===job.dispatch_id&&
            l.evaluator_cancel_requested_at&&l.status==='released');
        if(!workIds.has(job.id)&&!lease&&!job.bees_evaluation_paused&&
            !job.bees_evaluation_work_pending&&!job.bees_evaluation_history_pending&&
            !job.bees_evaluation_failure_pending&&!BUSY.has(job.status)&&
            !job.last_evaluation&&!history?.recent.length&&!cancelled&&!archiveIssue)
            return null;
        return {job_id:job.id,name:job.run_name||job.configuration_name||job.id,
            machine_id:job.assigned_machine_id,status:job.status,eligible:eligibleBeesJobs.has(job.id),
            local_owner:localId?job.assigned_machine_id===localId:null,
            paused:job.bees_evaluation_paused===true,
            checkpoint_work_pending:job.bees_evaluation_work_pending===true,
            history_pending:job.bees_evaluation_history_pending===true,
            failure_pending:job.bees_evaluation_failure_pending===true,
            issue:job.live_execution?.evaluation_issue||null,
            latest_receipt:job.last_evaluation||null,
            history,archive_issue:archiveIssue,
            last_cancelled_at:cancelled?.released_at||null,
            inventory:inventory[job.id]||null,
            ...(lease?{lease_id:lease.id,workers:lease.evaluator_workers,cpus:lease.resources.cpus,
                ram_mb:lease.resources.ram_mb,created_at:lease.created_at,
                cancel_requested_at:lease.evaluator_cancel_requested_at||null}:{})};
    }).filter(Boolean);
    const history=snapshot.evaluator_actions||[];
    const remoteActions=history.filter(action=>
        ['pending','dispatched','awaiting_restart','unverified'].includes(action.status)
        ||history.indexOf(action)>=history.length-48).map(action=>({
        id:action.id,machine_id:action.machine_id,unit:action.unit,
        project:action.project,action:action.action,status:action.status,
        created_at:action.created_at,dispatched_at:action.dispatched_at||null,
        finished_at:action.finished_at||null,reason:action.reason||null,
    }));
    return {coordinator,agent,active_jobs:activeJobs(hub).length,
        tinybrains_collectors:approvedTinyBrainsWorkers(hub).workers,
        remote_evaluators:{machines:remoteMachines,actions:remoteActions},
        agent_active_jobs:agentActivity.count,
        agent_restart_scope:agentActivity.scope,
        evaluators:{available:tinybrains.available||courier.available||beesAvailable,
            bees_available:beesAvailable,bees_inventory_available:Boolean(localId),bees_work:beesWork,
            bees_control:snapshot.bees_evaluation_control||{},
            tinybrains_available:tinybrains.available,
            tinybrains_reason:tinybrains.reason||null,
            mini_candidates:tinybrains.mini_candidates||[],
            historical_candidates:tinybrains.historical_candidates||[],
            checkpoint_candidates:tinybrains.checkpoint_candidates||[],
            retired_entries:tinybrains.retired_entries||[],
             retired_suite_ids:tinybrains.retired_suite_ids||[],
             custom_library:tinybrains.custom_library||null,
            custom_library_issue:tinybrains.custom_library_issue||null,
            evaluation_capacity:tinybrains.evaluation_capacity||null,
            courier_available:courier.available,
            courier_reason:courier.reason||null,
            automatic_schedule_issues:Object.fromEntries(automaticScheduleIssues),
            entries:[...tinybrains.entries.map(row=>({project:'tinybrains',...row})),
                ...courier.entries]}};
}
async function scheduleRestart(kind,hub,res) {
    if(!Object.hasOwn(UNITS,kind))reject('Unknown local service.',400);
    const activity=await restartActivity(hub,kind);
    if(activity.count)
        reject(kind==='agent'&&activity.scope==='local'
            ?'Restart refused: local native jobs are active or unverified. Stop or reconcile them first.'
            :'Restart refused: native jobs are active or unverified. Stop or reconcile them first.');
    const service=await unitStatus(kind);
    if(!service.managed)reject(service.reason||'Service is not managed by user systemd.');
    // Deliver the acknowledgement before stopping the HTTP server itself.
    // The caller is never trusted to provide an executable, PID or unit name.
    res.once('finish',()=>{
        const child=spawn(SYSTEMCTL,['--user','restart',UNITS[kind]],{
            detached:true,stdio:'ignore',
        });
        child.once('error',error=>
            console.error('[hub] Local '+kind+' restart dispatch failed: '+error.message));
        child.unref();
    });
    return {requested:true,service:kind,
        message:'Restart requested from the local user systemd manager.'};
}
const activeEvaluatorActions=new Set();
const automaticScheduleIssues=new Map();
async function ensureJobEvaluationSchedules(hub) {
    const machine=await enrolledLocalAgentMachine(hub);
    const snapshot=hub.snapshot();
    if(!machine) {
        if(snapshot.jobs.some(job=>job.project_id==='bees_native'&&activeEvaluation(job)&&
            (BUSY.has(job.status)||job.bees_evaluation_work_pending)))
            automaticScheduleIssues.set('bees_native',['Independent Bees evaluator cannot identify the enrolled local agent service.']);
        else automaticScheduleIssues.delete('bees_native');
        return;
    }
    const host=snapshot.machines.find(m=>m.id===machine);
    try {
        const issues=await beesEvaluators.reconcile(hub,machine);
        if(issues.length)automaticScheduleIssues.set('bees_native',issues);
        else automaticScheduleIssues.delete('bees_native');
    }catch(error) {
        const issue=String(error.message||error).slice(0,220);
        const previous=automaticScheduleIssues.get('bees_native')||[];
        if(previous[0]!==issue)console.warn('[hub-evaluations] Bees independent scheduler: '+issue);
        automaticScheduleIssues.set('bees_native',[issue]);
    }
    if(host?.status!=='connected')return;
    for(const [project,manager] of [['tinybrains',localEvaluators],
        ['courier',courierEvaluators]]) {
        if(activeEvaluatorActions.has(project))continue;
        // Use the same authenticated dispatch and final-checkpoint worklist
        // as the evaluator itself. Stale running records and drafts must not
        // authorize an evaluator service start.
        const suites=[...new Set(snapshot.jobs.filter(job=>
            job.project_id===project&&job.assigned_machine_id===machine&&
            (job.status==='running'||(job.capacity_released_at||project==='tinybrains')&&
                ['finished','stopped'].includes(job.status)))
            .flatMap(job=>evaluationRules(activeEvaluation(job)).map(rule=>rule.suite_id)))]
            .filter(suite=>hub.evaluationTargets(project,machine,suite).length>0);
        if(!suites.length) {
            automaticScheduleIssues.delete(project);
            continue;
        }
        activeEvaluatorActions.add(project);
        let issues;
        try {issues=await manager.ensureJobSchedules(hub,machine,suites);}
        catch(error){issues=[String(error.message||error).slice(0,220)];}
        finally{activeEvaluatorActions.delete(project);}
        const previous=automaticScheduleIssues.get(project)||[];
        if(JSON.stringify(previous)!==JSON.stringify(issues)) {
            if(issues.length)console.warn('[hub-evaluations] '+project+
                ' automatic scheduler: '+issues.join('; '));
            else console.log('[hub-evaluations] '+project+' required schedules active.');
        }
        if(issues.length)automaticScheduleIssues.set(project,issues);
        else automaticScheduleIssues.delete(project);
    }
}
async function evaluatorAction(hub,value) {
    // All suites within a project share an approval manifest. Serialize only
    // that project's local UI operations so overlapping requests cannot
    // interleave timer replacement and immutable suite publication.
    const project=value?.project??'tinybrains';
    if(project==='bees_native')return hub.beesEvaluationControl(value);
    if(!['courier','tinybrains'].includes(project))
        reject('Unknown local evaluator project.',400);
    if(activeEvaluatorActions.has(project))
        reject('An evaluator operation for this project is already in progress.',409);
    activeEvaluatorActions.add(project);
    try {
        // Evaluator actions never stop or restart a native trainer or its owner.
        return await (project==='courier'
            ?courierEvaluators.action(hub,value)
            :localEvaluators.action(hub,value));
    }finally {
        activeEvaluatorActions.delete(project);
    }
}
function evaluatorMapReport(hub,id) {
    return localEvaluators.mapReport(hub,id);
}
module.exports={status,scheduleRestart,unitStatus,restartActivity,evaluatorAction,
    evaluatorMapReport,configureTinyBrainsCollectors,ensureJobEvaluationSchedules};
