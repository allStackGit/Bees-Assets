#!/usr/bin/env node
'use strict';

// Cross-platform Experiment Hub agent. Observation-only by default.
// Native workload ownership requires explicit machine-local adapter opt-in;
// it cannot accept executable paths or shell commands from the Hub.
const http = require('node:http');
const os = require('node:os');
const fs=require('node:fs');
const crypto=require('node:crypto');
const {inspectHost,availableMemoryMb,readCpuPackages}=require('./experiment_hub_host');
const {discoverAmdGpus,discoverNvidiaGpus}=require('./experiment_hub_gpu_inventory');
const {fromEnvironment}=require('./experiment_hub_execution');
const {syncArtifacts}=require('./experiment_hub_artifact_agent');
const {evaluatorHealth}=require('./experiment_hub_evaluator_health');
const remoteEvaluator=require('./experiment_hub_remote_evaluator_control');
const {MAX_BODY_BYTES,isTailnetIPv4}=require('./experiment_hub_agent_listener');
const {request: resourceRequest}=require('./experiment_hub_resources');

const ID = /^[a-z][a-z0-9_-]{0,47}$/;
const TOKEN = /^[0-9a-f]{64}$/;
const INTERVAL_MS = 15000;
let lastCpuSample=null;
let lastCpuBusyPct=null;

// Read global host counters, including Bees and independently started
// programs. A native job's CPU accounting is separate and must not be
// added to this figure. Samples closer than 5 seconds retain the last rate.
function hostCpuBusyPct(hostOs=os,nowMs=Date.now()) {
    const cores=hostOs.cpus();
    if(!Array.isArray(cores)||!cores.length)return null;
    let total=0,idle=0;
    for(const core of cores) {
        const times=core?.times;
        if(!times)return null;
        for(const key of ['user','nice','sys','idle','irq']) {
            const value=times[key];
            if(!Number.isFinite(value)||value<0)return null;
            total+=value;
        }
        idle+=times.idle;
    }
    const next={at:nowMs,cores:cores.length,total,idle};
    if(!lastCpuSample||lastCpuSample.cores!==next.cores||
        nowMs<=lastCpuSample.at) {
        lastCpuSample=next;
        lastCpuBusyPct=null;
        return null;
    }
    if(nowMs-lastCpuSample.at<5000)return lastCpuBusyPct;
    const elapsed=total-lastCpuSample.total,notBusy=idle-lastCpuSample.idle;
    lastCpuSample=next;
    if(elapsed<=0||notBusy<0||notBusy>elapsed) {
        lastCpuBusyPct=null;
        return null;
    }
    lastCpuBusyPct=Math.round((1-notBusy/elapsed)*10000)/100;
    return lastCpuBusyPct;
}

function endpoint(input) {
    const url = new URL(input || 'http://127.0.0.1:7149');
    if (url.protocol !== 'http:' ||
        (!['127.0.0.1','localhost'].includes(url.hostname)&&
            !isTailnetIPv4(url.hostname)) || url.port!=='7149' ||
        url.username || url.password || url.search || url.hash ||
        !['','/'].includes(url.pathname)) {
        throw Error('Agent endpoint must use the local or Tailscale-only HTTP listener on port 7149.');
    }
    url.pathname='/api/hub/agent/heartbeat';
    return url;
}

function observations(machineId) {
    if (typeof machineId !== 'string' || !ID.test(machineId))
        throw Error('EXPERIMENT_HUB_MACHINE_ID must match a registered machine ID.');
    const platform=os.platform();
    // Missing or temporarily unreadable GPU telemetry blocks new GPU
    // claims, but must not disconnect healthy CPU-only native services.
    let gpus=[],gpuSource='none';
    if(platform==='linux'&&process.env.EXPERIMENT_HUB_BEES_WAN_CUDA!=='1') {
        gpuSource='amdgpu-sysfs-v1';
        try{gpus=discoverAmdGpus();}
        catch{gpus=[];}
        // Report hardware even when Bees fell back to CPU. Preserve AMD
        // inventory for ROCm hosts; the selected CUDA runtime uses NVIDIA.
        if(!gpus.length&&fs.existsSync('/proc/driver/nvidia/gpus')) {
            try{gpus=discoverNvidiaGpus();gpuSource='nvidia-smi-v1';}catch{}
        }
    }else if(platform==='win32'||platform==='linux') {
        gpuSource='nvidia-smi-v1';
        try{gpus=discoverNvidiaGpus();}
        catch(error){
            gpus=[];
        }
    }
    return {
        machine_id:machineId,
        cpus:Math.max(1,typeof os.availableParallelism==='function'
            ?os.availableParallelism():os.cpus().length),
        ram_mb:Math.max(128,Math.floor(os.totalmem()/1048576)),
        free_ram_mb:Math.max(0,Math.floor(os.freemem()/1048576)),
        available_ram_mb:availableMemoryMb(),
        platform,
        execution:inspectHost(),
        // Both inventories are physical observations, not execution quotas.
        gpu_inventory_source:gpuSource,
        gpu_devices:gpus,
        host_cpu_packages:readCpuPackages(),
    };
}

function observedOffers(offers,observation) {
    if (!Array.isArray(offers)||offers.length>100)
        throw Error('Invalid coordination lease offer list.');
    const ids=new Set(),budgets=new Map();
    let claimedCpus=0,claimedRam=0;
    for (const offer of offers) {
        const r=offer?.resources;
        if (!offer || typeof offer.id!=='string' ||
            !/^[0-9a-f-]{36}$/.test(offer.id) ||
            !['offered','acknowledged'].includes(offer.status) ||
            ids.has(offer.id) || !r ||
            !Number.isSafeInteger(r.cpus) || r.cpus<1 ||
            !Number.isSafeInteger(r.ram_mb) || r.ram_mb<1)
            throw Error('Invalid coordination lease offer.');
        // A malformed persisted GPU intent is not a CPU-only claim,
        // even when its advertised GPU count is zero.
        let budget;
        try{budget=resourceRequest(r);}
        catch{throw Error('Invalid coordination lease resource budget.');}
        budgets.set(offer.id,budget);
        ids.add(offer.id);
        claimedCpus+=r.cpus;
        claimedRam+=r.ram_mb;
    }
    // Do not claim to have seen a workload arrangement beyond observed
    // CPU/RAM capacity. Physical availability and GPU identity are unproven.
    if (claimedCpus>observation.cpus || claimedRam>observation.ram_mb)
        return [];
    const deviceByPci=new Map((observation.gpu_devices||[])
        .map(g=>[g.pci_address,g]));
    const gpuClaims=new Map(),approved=[];
    for(const offer of offers) {
        // Use the already-validated canonical budget. Older CPU-only
        // leases can legitimately omit gpu_count and gpus altogether.
        const r=budgets.get(offer.id);
        if(r.gpu_count===0) {
            approved.push(offer.id);
            continue;
        }
        if(!['amdgpu-sysfs-v1','nvidia-smi-v1'].includes(observation.gpu_inventory_source)||
            !Number.isSafeInteger(r.gpu_count)||r.gpu_count<1||
            !Array.isArray(r.gpus)||r.gpus.length!==r.gpu_count||
            !Array.isArray(offer.gpu_bindings)||
            offer.gpu_bindings.length!==r.gpu_count)
            continue;
        const proposed=[];
        let safe=true;
        for(const id of r.gpus) {
            const binding=offer.gpu_bindings.find(g=>g?.id===id);
            const physical=deviceByPci.get(binding?.pci_address);
            if(!binding||!physical||
                (observation.gpu_inventory_source==='nvidia-smi-v1'&&
                    (!binding.cuda_uuid||binding.cuda_uuid!==physical.cuda_uuid))||
                !Number.isSafeInteger(binding.vram_mb)||
                binding.vram_mb<1||binding.vram_mb>physical.vram_mb||
                binding.vram_mb<(r.min_gpu_vram_mb||0)||
                proposed.some(p=>p.pci===binding.pci_address)) {
                safe=false;break;
            }
            const previous=gpuClaims.get(binding.pci_address)||
                {exclusive:false,used_vram:0,used_compute:0};
            const perDevice=r.gpu_mode==='shared'?r.gpu_vram_mb:binding.vram_mb;
            const compute=r.gpu_mode==='shared'?r.gpu_compute_pct:100;
            if(previous.exclusive||
                !Number.isSafeInteger(perDevice)||perDevice<1||
                !Number.isSafeInteger(compute)||compute<1||
                previous.used_vram+perDevice>binding.vram_mb||
                previous.used_compute+compute>100||
                (r.gpu_mode==='exclusive'&&previous.used_compute!==0)) {
                safe=false;break;
            }
            proposed.push({pci:binding.pci_address,
                exclusive:r.gpu_mode!=='shared',
                used_vram:previous.used_vram+perDevice,
                used_compute:previous.used_compute+compute});
        }
        if(!safe)continue;
        for(const next of proposed)gpuClaims.set(next.pci,{
            exclusive:next.exclusive,
            used_vram:next.used_vram,used_compute:next.used_compute,
        });
        approved.push(offer.id);
    }
    return approved;
}

function sendHeartbeat(url,machineId,token,observedLeaseIds=[],
    executionReports=[],advertisement={},gpuQualificationReports=[],
    requestExecutionOrders=true,closeAgentSession=false,evaluatorActionReports=[]) {
    if(typeof requestExecutionOrders!=='boolean')
        return Promise.reject(Error('Native instruction request preference must be boolean.'));
    if(typeof closeAgentSession!=='boolean'||
        (closeAgentSession&&requestExecutionOrders))
        return Promise.reject(Error('Agent sign-off requires native instruction delivery disabled.'));
    if (typeof token !== 'string' || !TOKEN.test(token))
        return Promise.reject(Error('Missing/invalid EXPERIMENT_HUB_AGENT_TOKEN.'));
    if (!Array.isArray(observedLeaseIds) || observedLeaseIds.length>100 ||
        observedLeaseIds.some(id=>typeof id!=='string' ||
            !/^[0-9a-f-]{36}$/.test(id)))
        return Promise.reject(Error('Invalid lease acknowledgement IDs.'));
    if(!Array.isArray(executionReports)||executionReports.length>50||
        !Array.isArray(gpuQualificationReports)||
        gpuQualificationReports.length>4||
        !Array.isArray(evaluatorActionReports)||evaluatorActionReports.length>1||
        !advertisement||typeof advertisement!=='object')
        return Promise.reject(Error('Invalid local execution report batch.'));
    const payload=JSON.stringify({
        ...observations(machineId),host_cpu_busy_pct:hostCpuBusyPct(),
        observed_lease_ids:observedLeaseIds,
        request_execution_orders:requestExecutionOrders,
        close_agent_session:closeAgentSession,
        execution_reports:executionReports,
        gpu_qualification_reports:gpuQualificationReports,
        evaluator_action_reports:evaluatorActionReports,
        local_executor:advertisement.local_executor===true,
        installed_projects:advertisement.installed_projects||[],
        evaluation_suites:advertisement.evaluation_suites||{},
        evaluator_services:advertisement.evaluator_services||[],
        evaluator_service_issue:advertisement.evaluator_service_issue||null,
        evaluator_service_checked_at:advertisement.evaluator_service_checked_at||null,
        design_catalog:advertisement.design_catalog||{},
        tinybrains_profiles:advertisement.tinybrains_profiles||{},
        tinybrains_cuda_profiles:advertisement.tinybrains_cuda_profiles||[],
        tinybrains_thread_overrides:advertisement.tinybrains_thread_overrides||[],
        tinybrains_curriculum_stages:advertisement.tinybrains_curriculum_stages||[],
        tinybrains_cpu_fallback_profiles:advertisement.tinybrains_cpu_fallback_profiles||[],
        tinybrains_required_import_profiles:advertisement.tinybrains_required_import_profiles||[],
        tinybrains_remote_rollout_profiles:advertisement.tinybrains_remote_rollout_profiles||[],
        tinybrains_remote_rollout_count:advertisement.tinybrains_remote_rollout_count||0,
        tinybrains_remote_cpu_learner:advertisement.tinybrains_remote_cpu_learner===true,
        tinybrains_rollout_subset:advertisement.tinybrains_rollout_subset===true,
        tinybrains_remote_rollout_endpoints:advertisement.tinybrains_remote_rollout_endpoints||[],
        tinybrains_remote_key_fingerprint:advertisement.tinybrains_remote_key_fingerprint||null,
        tinybrains_rollout_endpoint:advertisement.tinybrains_rollout_endpoint||null,
        tinybrains_rollout_slots:advertisement.tinybrains_rollout_slots||[],
        tinybrains_rollout_key_fingerprint:advertisement.tinybrains_rollout_key_fingerprint||null,
        tinybrains_rollout_thread_limit:advertisement.tinybrains_rollout_thread_limit||0,
        courier_remote_lineage_endpoints:advertisement.courier_remote_lineage_endpoints||[],
        courier_lineage_subset:advertisement.courier_lineage_subset===true,
        courier_shared_policy_maps:advertisement.courier_shared_policy_maps||0,
        courier_shared_policy_collector:advertisement.courier_shared_policy_collector===true,
        courier_remote_key_fingerprint:advertisement.courier_remote_key_fingerprint||null,
        courier_remote_max_shards:advertisement.courier_remote_max_shards||[],
        courier_lineage_endpoint:advertisement.courier_lineage_endpoint||null,
        courier_lineage_slots:advertisement.courier_lineage_slots||[],
        courier_lineage_key_fingerprint:advertisement.courier_lineage_key_fingerprint||null,
        courier_lineage_max_shards:advertisement.courier_lineage_max_shards||0,
        tinybrains_dual_gpu_profiles:advertisement.tinybrains_dual_gpu_profiles||[],
        tinybrains_multi_gpu_profiles:advertisement.tinybrains_multi_gpu_profiles||[],
        tinybrains_imports:advertisement.tinybrains_imports||{},
        gpu_projects:advertisement.gpu_projects||[],
        linux_single_gpu_qualification:advertisement.linux_single_gpu_qualification===true,
        gpu_shared_projects:advertisement.gpu_shared_projects||[],
        native_preflight_passed:advertisement.native_preflight_passed===true,
        native_preflight_reason:advertisement.native_preflight_reason||null,
        agent_instance_id:advertisement.instance_id||null,
    });
    // Progress fits its own bounded envelope; the complete heartbeat
    // separately includes physical inventory, leases and native receipts.
    if(Buffer.byteLength(payload)>MAX_BODY_BYTES)
        return Promise.reject(Error('Agent heartbeat exceeds '+MAX_BODY_BYTES+
            ' bytes, including native reports and machine observations.'));
    return new Promise((resolve,reject)=>{
        const req=http.request(url,{
            method:'POST',timeout:10000,
            headers:{
                'Content-Type':'application/json',
                'Content-Length':Buffer.byteLength(payload),
                'X-Hub-Agent-Token':token,
            },
        },res=>{
            let text='';
            res.setEncoding('utf8');
            res.on('data',chunk=>{
                text+=chunk;
                if(text.length>200000)req.destroy(Error('Oversized hub reply.'));
            });
            res.on('end',()=>{
                let parsed;
                try{parsed=JSON.parse(text);}catch{reject(Error('Invalid hub response.'));return;}
                if(res.statusCode!==200||parsed?.status!=='connected') {
                    reject(Error(parsed?.error||'Agent heartbeat refused: HTTP '+res.statusCode));
                    return;
                }
                resolve(parsed);
            });
        });
        req.on('timeout',()=>req.destroy(Error('Agent heartbeat timed out.')));
        req.on('error',reject);
        req.end(payload);
    });
}

async function main() {
    const url=endpoint(process.env.EXPERIMENT_HUB_URL);
    const id=process.env.EXPERIMENT_HUB_MACHINE_ID;
    const token=process.env.EXPERIMENT_HUB_AGENT_TOKEN;
    observations(id);
    if(!TOKEN.test(token||''))throw Error('Set the one-time enrolled agent credential in EXPERIMENT_HUB_AGENT_TOKEN.');
    // Disabled unless the operator explicitly configures local adapter code,
    // a private supervisor ledger and the opt-in execution environment flag.
    const executor=fromEnvironment(process.env);
    const syncLogs=process.env.EXPERIMENT_HUB_SYNC_ARTIFACTS==='1';
    const syncBeesRollout=process.env.EXPERIMENT_HUB_SYNC_ARTIFACTS!=='0'&&
        Boolean(executor?.projects.includes('bees_rollout'));
    if(syncLogs&&!executor)
        throw Error('Log sync requires an opted-in native execution adapter.');
    const once=process.argv.includes('--once');
    let nativePreflightReason=null;
    // One-shot qualification preserves its diagnostic semantics. Continuous
    // agents first re-authenticate as connected but *not qualified*, so a
    // slow local preflight cannot leave the machine falsely offline.
    if(once&&executor?.projects.length) {
        try {
            await executor.supervisor.qualify();
        }catch(error) {
            nativePreflightReason=String(error.message||error).slice(0,180);
            console.error('[experiment-hub-agent] Native resource preflight: '+
                nativePreflightReason);
        }
    }
    const advertisement={
        ...(executor?executor.advertisement():{}),
        native_preflight_passed:Boolean(once&&executor?.supervisor.qualifiedAt),
        native_preflight_reason:nativePreflightReason,
        instance_id:crypto.randomUUID(),
    };
    // Scheduler status is a cached observation, not native ownership.
    // Refresh once per minute; keep the 15-second heartbeat inexpensive.
    let evaluatorObservation=null;
    const refreshEvaluatorObservation=()=>{
        const tick=Date.now();
        if(!evaluatorObservation||tick-evaluatorObservation.at>=60000)
            evaluatorObservation={at:tick,value:evaluatorHealth(id)};
        Object.assign(advertisement,evaluatorObservation.value);
    };
    // A pending selection must be acknowledged by the coordinator before
    // activation. Its subsequent offer list is the admission barrier:
    // already reserved old-release groups may finish on their exact pins.
    let beesActivationApproved=false;
    let active=false,executingNative=false,busyHeartbeat=null,
        normalHeartbeat=null,stopping=false,reconnectTimer=null,
        reconnectDelay=2500,last='initial',receipts=[],pendingReports=[],pendingGpuReports=[],
        pendingEvaluatorReports=[],pendingRemoteRestart=null;
    const artifactCache=new Map();
    let artifactSync=null;
    const collectArtifacts=()=>{
        // The mirror has its own single-flight guard. A coincident heartbeat
        // must not suppress every 60-second mirror tick.
        if(!(syncLogs||syncBeesRollout)||!executor||executingNative||artifactSync)
            return;
        const work=syncArtifacts(executor,url,id,token,artifactCache,{beesOnly:!syncLogs})
            .catch(error=>console.error('[experiment-hub-agent] Artifact mirror: '+
                String(error.message||error).slice(0,180)))
            .finally(()=>{if(artifactSync===work)artifactSync=null;});
        artifactSync=work;
    };
    const nativeOwned=()=>Boolean(executor?.supervisor.snapshot().some(entry=>
        !['finished','failed','stopped'].includes(entry.state)||entry.quarantined_at)||
        executor?.supervisor.gpuProbeCleanupPending?.());
    const poll=async(expedite=false)=>{
        if(stopping)return;
        if(executor) {
            // Suite setup is independent of the long-lived agent process.
            // The adapter checks local immutable approvals, not Hub requests.
            try {
                advertisement.evaluation_suites=executor.refreshEvaluationSuites();
            }catch(error) {
                console.error('[experiment-hub-agent] Evaluation capabilities: '+
                    String(error.message||error).slice(0,180));
            }
        }
        if(active) {
            if(executingNative&&!busyHeartbeat) {
                // The existing interval must maintain machine liveness while
                // a bounded systemd/Job Object command is still running.
                // Do not deliver another instruction or replay an unflushed
                // report. Its native owner remains the only process authority.
                const inFlight=sendHeartbeat(url,id,token,receipts,[],
                    advertisement,[],false)
                    .catch(error=>console.error('[experiment-hub-agent] Busy heartbeat: '+
                        String(error.message||error)))
                    .finally(()=>{if(busyHeartbeat===inFlight)busyHeartbeat=null;});
                busyHeartbeat=inFlight;
            }
            return;
        }
        refreshEvaluatorObservation();
        active=true;
        try{
            // Check locally selected Unity releases only between native
            // directives. Flush terminal reports before replacing adapters.
            // No unrelated service or supervisor is restarted.
            if(executor&&!once) {
                const changed=executor.refreshBeesRelease({
                    allowActivation:beesActivationApproved&&
                        !pendingReports.length&&!pendingGpuReports.length&&
                        !pendingEvaluatorReports.length&&!pendingRemoteRestart,
                });
                Object.assign(advertisement,executor.advertisement());
                if(changed)console.log('[experiment-hub-agent] Activated selected immutable Bees Unity release.');
            }
            const restartAwaitingReceipt=pendingRemoteRestart;
            // Track the normal request separately from the native command.
            // SIGTERM must not send a sign-off while this request can still
            // re-create the old instance on the coordinator.
            const inFlight=sendHeartbeat(url,id,token,receipts,
                pendingReports,advertisement,pendingGpuReports,
                !restartAwaitingReceipt,false,pendingEvaluatorReports);
            normalHeartbeat=inFlight;
            let response;
            try {response=await inFlight;}
            finally {if(normalHeartbeat===inFlight)normalHeartbeat=null;}
            // The coordinator accepted these reports. Any subsequent agent
            // crash is reconciled using the native service journal.
            pendingReports=[];
            pendingGpuReports=[];
            pendingEvaluatorReports=[];
            const releaseStatus=advertisement.design_catalog?.bees_native||
                advertisement.design_catalog?.bees_rollout;
            beesActivationApproved=Boolean(releaseStatus&&
                ['pending','failed'].includes(releaseStatus.activation_status)&&
                Array.isArray(response.lease_offers)&&response.lease_offers.every(offer=>
                    typeof offer.project_id==='string'&&
                    (!['bees_native','bees_rollout'].includes(offer.project_id)||
                        // The independent evaluator is coordinator-owned and
                        // uses a verified immutable historical runtime. Keep
                        // its capacity claim, but do not pin the live adapter.
                        offer.project_id==='bees_native'&&
                        offer.evaluator_owner==='bees-local'&&
                        offer.resources?.gpu_count===0)));
            // A shutdown requested while this HTTP call was pending cannot
            // execute a newly offered native Start or evaluator directive.
            // The replacement owner must reconcile any durable offer.
            if(stopping)return;
            // Historical terminal-job inspections may produce a report on
            // every heartbeat. Activate after those reports are acknowledged
            // but before handling the next directive, rather than requiring
            // a heartbeat that starts with an empty report queue.
            if(executor&&!once&&beesActivationApproved&&!restartAwaitingReceipt&&
                executor.refreshBeesRelease({allowActivation:true})) {
                Object.assign(advertisement,executor.advertisement());
                beesActivationApproved=false;
                console.log('[experiment-hub-agent] Activated selected immutable Bees Unity release.');
            }
            if(restartAwaitingReceipt) {
                pendingRemoteRestart=null;
                try {
                    await remoteEvaluator.restartAgentAfterAcknowledgement(nativeOwned());
                }catch(error) {
                    pendingEvaluatorReports=[{
                        id:restartAwaitingReceipt.id,unit:'@agent',
                        status:'failed',diagnostic:String(error.message||error).slice(0,200),
                    }];
                    if(expedite)setTimeout(()=>poll(true),0);
                }
            }
            // A corrupt advisory offer must not prevent this worker from
            // executing an independent native Stop or Inspect instruction.
            // Reject all lease receipts for this poll, but keep native
            // ownership reconciliation available.
            try {
                receipts=observedOffers(response.lease_offers||[],observations(id));
            }catch(error) {
                receipts=[];
                console.error('[experiment-hub-agent] Lease offers rejected: '+
                    String(error.message||error));
            }
            if(executor) {
                const orders=response.execution_orders||[];
                if(!Array.isArray(orders)||orders.length>1)
                    throw Error('Invalid machine execution order batch.');
                if(orders.length) {
                    let result;
                    executingNative=true;
                    try {
                        result=await executor.handle(orders[0]);
                    }finally {
                        executingNative=false;
                        // A busy keepalive might still be on the wire. Do
                        // not race a fresh native report against that older
                        // heartbeat's authenticated machine observation.
                        if(busyHeartbeat)await busyHeartbeat;
                    }
                    const gpuResult=result?.kind==='gpu_qualification';
                    if(gpuResult)pendingGpuReports=[result];
                    else pendingReports=[result];
                    // Return consequential results and urgent native observations
                    // promptly. An empty receipt inspection can wait until the
                    // next regular heartbeat, which bounds follow-up traffic.
                    const releasedInspect=orders[0].action==='inspect'&&orders[0].lease.status==='released';
                    if(expedite&&(releasedInspect?(result?.evaluation||result?.evaluations?.length||
                        result?.bees_checkpoint_evaluation||result?.evaluation_failures?.length):
                        gpuResult||orders[0].action==='start'||
                        orders[0].refresh_native_observation===true||
                        ['stop_requested','finished','failed','stopped'].includes(result?.state)))
                        setTimeout(()=>poll(true),0);
                    if(['finished','failed','stopped'].includes(result?.state)||
                        orders[0].job?.project_id==='bees_rollout'&&
                        (orders[0].action==='start'||result?.state==='unverified'))
                        setTimeout(collectArtifacts,0);
                }
            }
            const evaluatorOrders=response.evaluator_orders||[];
            if(!Array.isArray(evaluatorOrders)||evaluatorOrders.length>1||
                evaluatorOrders.length&&(response.execution_orders||[]).length)
                throw Error('Invalid overlapping evaluator and native directive batch.');
            if(evaluatorOrders.length) {
                executingNative=true;
                try {
                    const order=evaluatorOrders[0];
                    pendingEvaluatorReports=[await remoteEvaluator.execute(
                        id,order,advertisement.installed_projects||[],
                        nativeOwned()||once&&order.action==='restart-agent')];
                    if(order.action==='restart-agent'&&
                        pendingEvaluatorReports[0].status==='completed')
                        pendingRemoteRestart={id:order.id};
                }finally {
                    executingNative=false;
                    if(busyHeartbeat)await busyHeartbeat;
                }
                if(expedite)setTimeout(()=>poll(true),0);
            }
            if(last!=='connected')
                console.log('[experiment-hub-agent] connected ('+id+
                    (executor
                        ?!executor.projects.length
                            ?'; native recovery only'
                            :advertisement.native_preflight_passed
                                ?'; native CPU/memory preflight passed'
                                :'; native starts blocked (preflight failed)'
                        :'; observation only, no job execution')+').');
            last='connected';
            reconnectDelay=2500;
            if(reconnectTimer)clearTimeout(reconnectTimer);
            reconnectTimer=null;
        }catch(error){
            beesActivationApproved=false;
            const message=String(error.message||error);
            if(last!==message)console.error('[experiment-hub-agent] '+message);
            last=message;
            // The regular 15-second cadence provides steady-state liveness.
            // After a coordinator restart or brief transport failure, make a
            // bounded earlier re-authentication attempt instead of leaving
            // the machine offline for another full heartbeat interval.
            if(!stopping&&!once&&!reconnectTimer) {
                const delay=reconnectDelay;
                reconnectDelay=Math.min(INTERVAL_MS,reconnectDelay*2);
                reconnectTimer=setTimeout(()=>{
                    reconnectTimer=null;
                    void poll(true);
                },delay);
            }
        }finally{active=false;}
    };
    // Start the existing heartbeat cadence before a potentially slow native
    // directive. It now sends an observation-only heartbeat while that
    // directive is in flight, rather than skipping a whole TTL.
    const timer=setInterval(()=>poll(true),INTERVAL_MS);
    // Large telemetry transfers run separately from the 15-second agent
    // heartbeat and never block native Stop/Inspect report delivery.
    const mirrorTimer=!once&&(syncLogs||syncBeesRollout)
        ?setInterval(collectArtifacts,60000):null;
    if(!once) {
        // systemd-driven software activation can restart only the agent,
        // leaving separately OS-owned native jobs and checkpoint journals.
        // Sign off before this process disappears so the replacement agent
        // does not collide with a stale 45-second instance identity.
        process.once('SIGTERM',async()=>{
            if(stopping)return;
            stopping=true;
            clearInterval(timer);
            if(mirrorTimer)clearInterval(mirrorTimer);
            if(reconnectTimer)clearTimeout(reconnectTimer);
            try {
                // Both ordinary and busy heartbeats may still be in flight.
                // Wait for their coordinator mutations to settle before the
                // closing heartbeat. Native work is separately OS-owned.
                await Promise.allSettled([normalHeartbeat,busyHeartbeat]
                    .filter(Boolean));
                await sendHeartbeat(url,id,token,[],[],advertisement,[],false,true);
            }catch(error) {
                console.error('[experiment-hub-agent] Update sign-off: '+
                    String(error.message||error).slice(0,160));
            }finally {
                process.exit(0);
            }
        });
    }
    await poll(!once);
    // Qualification may involve slow OS/native probes. Keep the heartbeat
    // timer alive throughout; the coordinator will deny native Starts until
    // the fresh qualification is explicitly advertised.
    if(!once&&executor?.projects.length&&!stopping) {
        try {
            await executor.supervisor.qualify();
            nativePreflightReason=null;
        }catch(error) {
            nativePreflightReason=String(error.message||error).slice(0,180);
            console.error('[experiment-hub-agent] Native resource preflight: '+
                nativePreflightReason);
        }
        if(!stopping) {
            advertisement.native_preflight_passed=
                Boolean(executor.supervisor.qualifiedAt);
            advertisement.native_preflight_reason=nativePreflightReason;
            await poll(true);
        }
    }
    if(!once)collectArtifacts();
    if(once) {
        clearInterval(timer);
        if(last!=='connected')process.exitCode=1;
        else {
            try {
                // Always close the one-shot session, even when there are no
                // native reports or lease receipts. An empty final report
                // still tells the coordinator that this process will exit:
                // it must not keep this instance connected for another TTL.
                await sendHeartbeat(url,id,token,receipts,pendingReports,
                    advertisement,pendingGpuReports,false,true,pendingEvaluatorReports);
            }catch(error) {
                console.error('[experiment-hub-agent] Final sign-off failed: '+error.message);
                process.exitCode=1;
            }
        }
        return;
    }
}

if(require.main===module)main().catch(error=>{
    console.error('[experiment-hub-agent] '+error.message);
    process.exitCode=1;
});
module.exports={endpoint,observations,observedOffers,sendHeartbeat};
