'use strict';

// Project-neutral definitions and job records. This never starts a Bees run.
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const {request: resourceRequest,matchingLeaseBudget,remaining: remainingResources,placements: resourcePlacements,
    placementAlternatives, startHeadroom,observedLoadPreference,
    gpuReservationPreference,approvedEndpointSubset} =
    require('./experiment_hub_resources');
const {validateProgress,selectChartMetrics,BottleneckEvidence}=require('./experiment_hub_progress');
const {normalizeCpuPackages}=require('./experiment_hub_energy');
const {tinyBrainsProfiles,tinyBrainsImports,supportsTinyBrainsProfile,
    tinyBrainsDeviceForLease}=require('./experiment_hub_tinybrains_adapter');
const {approvedCourierLineages}=require('./experiment_hub_courier_adapter');
const {evaluationPolicy,monitoringPolicy,compatibleMonitoringStop,activeEvaluation,
       evaluationEvidence,evaluationFailure,evaluationRules,evaluationComplete,suiteIds,supportsEvaluation,requiredEvaluationSuiteSets}=
    require('./experiment_hub_evaluation');
const {ProgressHistory}=require('./experiment_hub_history');
const {EvaluationHistory}=require('./experiment_hub_evaluation_history');
const {validateCatalog,supportsDesign}=require('./experiment_hub_design_fields');
const {validateEnvironmentArgs,resolveCurriculum,stripMetricLoggingArgs,stripMetricLoggingCurriculum}=require('./experiment_hub_bees_environment');
const {SUITES:BEES_EVALUATION_SUITES,validateDefinition:validateBeesEvaluation,
    validateHistoricalOpponents}=require('./experiment_hub_bees_evaluation');
const beesTrainerSettings=require('./experiment_hub_bees_hyperparameters');
const {MAX_NATIVE_REMOTE_ENVS}=require('./experiment_hub_bees_wan_identity');
const {gameplayMetrics,withoutRaw,withoutGameplay,pooledGameplayMetrics}=require('./experiment_hub_bees_gameplay_metrics');
const {ObservationArchive}=require('./experiment_hub_observations');
const {ThroughputHistory}=require('./experiment_hub_throughput');
const {hasSavedEvaluationOpponent}=require('./experiment_hub_curriculum_opponents');
// A split Bees lease has exactly one optimizer device and one isolated
// collector inference device. It is not data-parallel PPO.
function beesSplitGpu(job,machine=null) {
    return job?.project_id==='bees_native'&&job.frozen_parameters?.device==='cuda'&&
        job.frozen_parameters?.inference_device==='separate'&&
        job.frozen_parameters?.local_collectors>0&&job.resources?.gpu_count===2&&
        job.resources.gpu_mode==='exclusive'&&(!machine||
            machine.agent_platform==='linux'&&machine.design_catalog?.bees_native?.docker_gpu_start===true&&
            machine.design_catalog.bees_native.fields?.some(f=>f.key==='inference_device'&&f.options?.includes('separate')));
}
function supportsJobRuntime(machine,job) {
    if(job?.project_id==='bees_rollout') {
        const approved=machine?.design_catalog?.bees_rollout;
        const frozen=job.frozen_parameters||{};
        return ['linux','win32'].includes(machine?.agent_platform)&&
            (!approved?.activation_status||approved.activation_status==='active'||
                Boolean(job.lease_id))&&
            machine?.installed_projects?.includes('bees_rollout')&&
            approved?.worker_sha256===frozen.worker_sha256&&
            approved?.worker_payload_sha256===frozen.worker_payload_sha256&&
            approved?.wan_release_sha256===frozen.wan_release_sha256&&
            approved?.trainer_sha256===frozen.trainer_sha256&&
            approved?.runtime_version===frozen.runtime_version&&
            approved?.wan_key_fingerprint===frozen.wan_key_fingerprint;
    }
    if(job?.project_id==='bees_native') {
        const pinned=machine?.design_catalog?.bees_native;
        return machine?.agent_platform==='linux'&&
            (!pinned?.activation_status||pinned.activation_status==='active'||
                Boolean(job.lease_id))&&
            machine?.installed_projects?.includes('bees_native')&&
            beesTrainerSettings.supports(pinned,job.frozen_parameters?.hyperparameters||{})&&
            (!job.frozen_parameters?.curriculum||pinned?.curriculum_experience_sampling===true)&&
            (!job.frozen_parameters?.curriculum_training_opponents||pinned?.fields?.some(f=>f.key==='curriculum_training_opponents'))&&
            (!job.frozen_parameters?.curriculum_evaluation_opponents||pinned?.curriculum_opponent_pools===true)&&
            (!(job.frozen_parameters?.opponent_snapshot_interval||job.frozen_parameters?.opponent_snapshot_on_stage_change===0)||
                pinned?.fields?.some(f=>f.key==='opponent_snapshot_interval'))&&
            (!job.frozen_parameters?.evaluation_definition?.faction_balanced||pinned?.faction_balanced_evaluation===true)&&
            (!(job.frozen_parameters?.local_collectors>0)&&job.frozen_parameters?.inference_device!=='cpu'||
                pinned?.fields?.some(field=>field.key==='local_collectors'))&&
            (job.frozen_parameters?.inference_device!=='separate'||beesSplitGpu(job,machine))&&
            pinned?.worker_sha256===job.frozen_parameters?.worker_sha256&&
            pinned?.trainer_sha256===job.frozen_parameters?.trainer_sha256&&
            pinned?.runtime_version===job.frozen_parameters?.runtime_version&&
            (job.frozen_parameters?.evaluation_profile!=='design-v1'||
                pinned?.fields?.some(field=>field.key==='evaluation_profile'&&field.options?.includes('design-v1'))&&
                job.frozen_parameters.evaluation_definition?.opponents.every(o=>typeof o==='string'||o.machine_id===machine.id))&&
            (!(job.frozen_parameters?.historical_opponents||[]).length||
                pinned?.historical_checkpoint_pool===true&&
                job.frozen_parameters.historical_opponents.every(o=>o.machine_id===machine.id))&&
            SHA256.test(String(job.frozen_parameters?.worker_payload_sha256||''))&&
            pinned?.worker_payload_sha256===job.frozen_parameters.worker_payload_sha256&&
            ((job.frozen_parameters?.wan_actors||0)===0||
                pinned?.wan_release_sha256===job.frozen_parameters.wan_release_sha256)&&
            ((job.frozen_parameters?.wan_actors||0)===0||
                pinned?.wan_key_fingerprint===job.frozen_parameters.wan_key_fingerprint);
    }
    return supportsTinyBrainsProfile(machine,job);
}
const ID = /^[a-z][a-z0-9_-]{0,47}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const SHA256 = /^[0-9a-f]{64}$/;
function rolloutEndpoint(value) {
    if(typeof value!=='string')return false;
    const parts=value.split(':');
    if(parts.length!==2||!/^[0-9]{1,5}$/.test(parts[1]))return false;
    const octets=parts[0].split('.');
    return octets.length===4&&octets.every(p=>/^[0-9]{1,3}$/.test(p)&&Number(p)<=255)&&
        Number(octets[0])===100&&Number(octets[1])>=64&&Number(octets[1])<=127&&
        Number(parts[1])>=1&&Number(parts[1])<=65535;
}
const PCI = /^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/;
const CUDA_UUID = /^GPU-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const now = () => new Date().toISOString();
function softwareActivationBlock(snapshot,machineId) {
    const activating=Object.entries(snapshot.machine_software?.[machineId]||{})
        .filter(([,item])=>item?.status==='activating');
    if(!activating.length)return null;
    return 'Machine '+machineId+' software update still reports activating ('+
        activating.map(([name,item])=>name+' since '+(item.at||'unknown')).join(', ')+
        '). New leases are blocked until the authenticated worker updater reports active, waiting, or failed.';
}
const AGENT_HEARTBEAT_TTL_MS = 45000;
const DISTRIBUTED_LAUNCH_TTL_MS = 20 * 60 * 1000;
const FINAL_EVALUATION_GRACE_MS = 24 * 60 * 60 * 1000;
function fingerprint(machineId, token) {
    return crypto.createHash('sha256').update(machineId + ':' + token).digest('hex');
}
function configuredGpus(input,requirePci=false) {
    if(!Array.isArray(input)||input.length>32||
        input.some(g=>!object(g)||!ID.test(String(g.id||''))||
            !Number.isSafeInteger(g.vram_mb)||g.vram_mb<1||
            g.vram_mb>1000000||
            (g.hub_vram_mb!=null&&
                (!Number.isSafeInteger(g.hub_vram_mb)||g.hub_vram_mb<0||
                    g.hub_vram_mb>g.vram_mb))||
            (g.hub_compute_pct!=null&&
                (!Number.isSafeInteger(g.hub_compute_pct)||g.hub_compute_pct<0||
                    g.hub_compute_pct>100))||
            (requirePci&&!PCI.test(String(g.pci_address||'')))||
            (g.pci_address!=null&&!PCI.test(String(g.pci_address))))||
        new Set(input.map(g=>g.id)).size!==input.length||
        new Set(input.filter(g=>g.pci_address).map(g=>g.pci_address)).size!==
            input.filter(g=>g.pci_address).length)
        throw Error('GPU IDs, PCI addresses, or nominal VRAM inventory invalid.');
    return input.map(g=>({
        id:g.id,vram_mb:g.vram_mb,
        ...(g.pci_address?{pci_address:g.pci_address}:{}),
        hub_vram_mb:g.hub_vram_mb??g.vram_mb,
        hub_compute_pct:g.hub_compute_pct??100,
    }));
}
function physicalGpuBindings(machine,report,resources,pinned) {
    // Legacy claims can omit GPU fields, but inconsistent GPU budgets
    // must never be treated as CPU-only or acknowledged after rebinding.
    let validated;
    try { validated=resourceRequest(resources); }
    catch { return null; }
    if(validated.gpu_count===0)return [];
    const ids=resources.gpus;
    // A lease freezes logical ID -> physical PCI identity at allocation.
    // Never reconstruct a missing old pin from a later machine registration.
    if(!Number.isSafeInteger(resources.gpu_count)||resources.gpu_count<1||
        !Array.isArray(ids)||ids.length!==resources.gpu_count||
        !Array.isArray(pinned)||pinned.length!==ids.length||
        !['amdgpu-sysfs-v1','nvidia-smi-v1'].includes(report.gpu_inventory_source))
        return null;
    const bindings=[];
    for(const id of ids) {
        const config=machine.gpus.find(g=>g.id===id);
        const bound=pinned.find(g=>g?.id===id);
        if(!config?.pci_address||!bound||
            !PCI.test(String(bound.pci_address))||
            bound.pci_address!==config.pci_address||
            !Number.isSafeInteger(bound.vram_mb)||bound.vram_mb<1||
            bound.vram_mb>config.vram_mb)
            return null;
        const physical=report.gpu_devices.find(g=>
            g.pci_address===bound.pci_address);
        if(!physical||physical.vram_mb<bound.vram_mb||
            (report.gpu_inventory_source==='nvidia-smi-v1'&&
                (!CUDA_UUID.test(String(bound.cuda_uuid||''))||
                    bound.cuda_uuid!==physical.cuda_uuid))||
            bound.vram_mb<(resources.min_gpu_vram_mb||0)||
            (resources.gpu_mode==='shared'&&
                bound.vram_mb<(resources.gpu_vram_mb||0)))
            return null;
        bindings.push({id,pci_address:bound.pci_address,
            vram_mb:bound.vram_mb,
            ...(report.gpu_inventory_source==='nvidia-smi-v1'
                ?{cuda_uuid:bound.cuda_uuid}:{})});
    }
    return bindings;
}
function boundedReport(value) {
    if (!object(value) ||
        !Number.isSafeInteger(value.cpus) || value.cpus < 1 || value.cpus > 4096 ||
        !Number.isSafeInteger(value.ram_mb) || value.ram_mb < 128 ||
        value.ram_mb > 100000000 ||
        typeof value.platform !== 'string' ||
        !/^[a-z0-9_-]{1,32}$/i.test(value.platform))
        throw Error('Invalid agent CPU, RAM, or platform report.');
    let execution={
        protocol_version:0,backend:'none',process_supervision:false,
        cpu_quota_enforced:false,memory_limit_enforced:false,
        gpu_isolation_enforced:false,cgroup_v2_detected:false,
        cgroup_controllers:[],reason:'Agent has not reported host isolation capabilities.',
    };
    if(value.execution!==undefined) {
        const e=value.execution;
        if(!object(e)||e.protocol_version!==1||e.platform!==value.platform||
            e.backend!=='none'||e.process_supervision!==false||
            e.cpu_quota_enforced!==false||e.memory_limit_enforced!==false||
            e.gpu_isolation_enforced!==false||
            typeof e.cgroup_v2_detected!=='boolean'||
            !Array.isArray(e.cgroup_controllers)||e.cgroup_controllers.length>5||
            e.cgroup_controllers.some(x=>
                !['cpu','memory','io','pids','cpuset'].includes(x))||
            new Set(e.cgroup_controllers).size!==e.cgroup_controllers.length||
            typeof e.reason!=='string'||e.reason.length>220)
            throw Error('Invalid agent execution capability report.');
        // A reported cgroup hierarchy is discovery only. No credential
        // or heartbeat can turn these flags into enforcement.
        execution={
            protocol_version:1,backend:'none',process_supervision:false,
            cpu_quota_enforced:false,memory_limit_enforced:false,
            gpu_isolation_enforced:false,
            cgroup_v2_detected:e.cgroup_v2_detected,
            cgroup_controllers:e.cgroup_controllers.slice(),reason:e.reason,
        };
    }
    const freeRam=value.free_ram_mb??null;
    if(freeRam!==null&&
        (!Number.isSafeInteger(freeRam)||freeRam<0||freeRam>value.ram_mb))
        throw Error('Invalid host free RAM observation.');
    const cpuBusy=value.host_cpu_busy_pct??null;
    if(cpuBusy!==null&&(!Number.isFinite(cpuBusy)||cpuBusy<0||cpuBusy>100))
        throw Error('Invalid host-wide CPU utilization sample.');
    const availableRam=value.available_ram_mb??null;
    if(availableRam!==null&&
        (!Number.isSafeInteger(availableRam)||availableRam<0||availableRam>value.ram_mb))
        throw Error('Invalid host available memory observation.');
    const gpuSource=value.gpu_inventory_source||'none';
    const devices=value.gpu_devices==null?[]:value.gpu_devices;
    if(!['none','amdgpu-sysfs-v1','nvidia-smi-v1'].includes(gpuSource)||
        (gpuSource==='amdgpu-sysfs-v1'&&value.platform!=='linux')||
        (gpuSource==='nvidia-smi-v1'&&!['linux','win32'].includes(value.platform))||
        !Array.isArray(devices)||devices.length>32||
        (gpuSource==='none'&&devices.length)||
        devices.some(g=>!object(g)||!PCI.test(String(g.pci_address||''))||
            (gpuSource==='nvidia-smi-v1'
                ?!CUDA_UUID.test(String(g.cuda_uuid||'')):g.cuda_uuid!=null)||
            !Number.isSafeInteger(g.vram_mb)||g.vram_mb<1||
            g.vram_mb>1000000||
            (g.used_vram_mb!=null&&
                (!Number.isSafeInteger(g.used_vram_mb)||
                    g.used_vram_mb<0||g.used_vram_mb>g.vram_mb))||
            (g.gpu_busy_pct!=null&&
                (!Number.isSafeInteger(g.gpu_busy_pct)||
                    g.gpu_busy_pct<0||g.gpu_busy_pct>100))||
            ['temperature_c','hotspot_temperature_c'].some(k=>
                g[k]!=null&&(!Number.isFinite(g[k])||
                    g[k]<0||g[k]>150))||
            (g.power_w!=null&&(!Number.isFinite(g.power_w)||
                g.power_w<0||g.power_w>1500)))||
        new Set(devices.map(g=>g.pci_address)).size!==devices.length||
        (gpuSource==='nvidia-smi-v1'&&
            new Set(devices.map(g=>g.cuda_uuid.toLowerCase())).size!==devices.length))
        throw Error('Invalid bounded physical GPU inventory.');
    const observedGpus=devices.map(g=>({
        pci_address:g.pci_address,vram_mb:g.vram_mb,
        used_vram_mb:g.used_vram_mb??null,
        gpu_busy_pct:g.gpu_busy_pct??null,
        temperature_c:g.temperature_c??null,
        hotspot_temperature_c:g.hotspot_temperature_c??null,
        power_w:g.power_w??null,
        ...(gpuSource==='nvidia-smi-v1'?{cuda_uuid:g.cuda_uuid}:{}),
    }));
    const localExecutor=value.local_executor===true;
    const preflight=value.native_preflight_passed===true;
    const reason=value.native_preflight_reason;
    if((preflight&&!localExecutor)||
        (reason!=null&&
            (typeof reason!=='string'||reason.length>180)))
        throw Error('Invalid native execution qualification report.');
    const installed=value.installed_projects==null?[]:value.installed_projects;
    if(!Array.isArray(installed)||installed.length>32||
        installed.some(p=>typeof p!=='string'||!ID.test(p))||
        new Set(installed).size!==installed.length||
        (!localExecutor&&installed.length))
        throw Error('Invalid locally installed execution adapters.');
    const evaluators=value.evaluation_suites??{};
    if(!object(evaluators)||Object.keys(evaluators).length>installed.length||
        Object.keys(evaluators).some(project=>!installed.includes(project)))
        throw Error('Evaluation capability requires a corresponding installed adapter.');
    const profiles=tinyBrainsProfiles(value.tinybrains_profiles??{});
    const designCatalog=validateCatalog(value.design_catalog,installed,profiles);
    if(Object.keys(profiles).length&&(!installed.includes('tinybrains')||!['win32','linux'].includes(value.platform)))
        throw Error('TinyBrains profiles require an installed native adapter.');
    const cudaProfiles=value.tinybrains_cuda_profiles??[];
    if(!Array.isArray(cudaProfiles)||cudaProfiles.length>Object.keys(profiles).length||
        cudaProfiles.some(id=>typeof id!=='string'||!Object.hasOwn(profiles,id))||
        new Set(cudaProfiles).size!==cudaProfiles.length||
        (cudaProfiles.length&&(!installed.includes('tinybrains')||
            !['linux','win32'].includes(value.platform))))
        throw Error('CUDA/ROCm TinyBrains profiles require an installed native adapter.');
    const threadOverrides=value.tinybrains_thread_overrides??[];
    if(!Array.isArray(threadOverrides)||
        threadOverrides.length>Object.keys(profiles).length||
        threadOverrides.some(id=>typeof id!=='string'||!Object.hasOwn(profiles,id))||
        new Set(threadOverrides).size!==threadOverrides.length)
        throw Error('TinyBrains thread override requires a locally approved profile.');
    const curriculumStages=value.tinybrains_curriculum_stages??[];
    const knownStages=['basic_tiny','tiny_two_player','small_two_player',
        'all_two_player','full_multiplayer'];
    if(!Array.isArray(curriculumStages)||
        curriculumStages.length>knownStages.length||
        curriculumStages.some(stage=>!knownStages.includes(stage))||
        new Set(curriculumStages).size!==curriculumStages.length||
        (curriculumStages.length&&
            (!['linux','win32'].includes(value.platform)||!Object.keys(profiles).length)))
        throw Error('TinyBrains curriculum stages require an approved native training runner.');
    const cpuFallback=value.tinybrains_cpu_fallback_profiles??[];
    if(!Array.isArray(cpuFallback)||cpuFallback.length>cudaProfiles.length||
        cpuFallback.some(id=>typeof id!=='string'||!cudaProfiles.includes(id))||
        new Set(cpuFallback).size!==cpuFallback.length)
        throw Error('TinyBrains CPU fallback requires an approved GPU profile.');
    const dualProfiles=value.tinybrains_dual_gpu_profiles??[];
    if(!Array.isArray(dualProfiles)||dualProfiles.length>cudaProfiles.length||
        dualProfiles.some(id=>typeof id!=='string'||!cudaProfiles.includes(id))||
        new Set(dualProfiles).size!==dualProfiles.length||
        (dualProfiles.length&&
            (!['linux','win32'].includes(value.platform)||
             !installed.includes('tinybrains'))))
        throw Error('Dual GPU TinyBrains requires an installed native CUDA/ROCm profile.');
    const multiProfiles=value.tinybrains_multi_gpu_profiles??[];
    if(!Array.isArray(multiProfiles)||multiProfiles.length>dualProfiles.length||
        multiProfiles.some(id=>typeof id!=='string'||!dualProfiles.includes(id))||
        new Set(multiProfiles).size!==multiProfiles.length||
        (multiProfiles.length&&
            (!['linux','win32'].includes(value.platform)||
             !installed.includes('tinybrains'))))
        throw Error('Multi-GPU TinyBrains requires an installed persistent CUDA/ROCm profile.');
    const remoteRollouts=value.tinybrains_remote_rollout_profiles??[];
    const remoteCount=value.tinybrains_remote_rollout_count??0;
    const remoteCpu=value.tinybrains_remote_cpu_learner??false;
    const remoteSubset=value.tinybrains_rollout_subset??false;
    const remoteEndpoints=value.tinybrains_remote_rollout_endpoints??[];
    const remoteFingerprint=value.tinybrains_remote_key_fingerprint??null;
    const workerEndpoint=value.tinybrains_rollout_endpoint??null;
    const workerSlots=value.tinybrains_rollout_slots??[];
    const workerFingerprint=value.tinybrains_rollout_key_fingerprint??null;
    const workerThreadLimit=value.tinybrains_rollout_thread_limit??0;
    const courierEndpoints=value.courier_remote_lineage_endpoints??[];
    const courierSubset=value.courier_lineage_subset??false;
    const courierSharedMaps=value.courier_shared_policy_maps??0;
    const courierSharedCollector=value.courier_shared_policy_collector??false;
    const courierPpoSettings=value.courier_remote_ppo_settings??false;
    const courierWorkerPpoSettings=value.courier_lineage_remote_ppo_settings??false;
    const courierKey=value.courier_remote_key_fingerprint??null;
    const courierShards=value.courier_remote_max_shards??[];
    const courierWorkerEndpoint=value.courier_lineage_endpoint??null;
    const courierWorkerKey=value.courier_lineage_key_fingerprint??null;
    const courierWorkerShards=value.courier_lineage_max_shards??0;
    const courierWorkerSlots=value.courier_lineage_slots??[];
    if(!Array.isArray(courierEndpoints)||courierEndpoints.length>16||
        typeof courierSubset!=='boolean'||(courierSubset&&!courierEndpoints.length)||
        ![0,4,32,64].includes(courierSharedMaps)||(courierSharedMaps>0&&!courierSubset)||
        typeof courierSharedCollector!=='boolean'||(courierSharedCollector&&!courierWorkerEndpoint)||
        typeof courierPpoSettings!=='boolean'||
        (courierPpoSettings&&(!installed.includes('courier')||!courierEndpoints.length))||
        typeof courierWorkerPpoSettings!=='boolean'||
        (courierWorkerPpoSettings&&(!installed.includes('courier_lineage')||!courierWorkerEndpoint))||
        courierEndpoints.some(endpoint=>!rolloutEndpoint(endpoint))||
        new Set(courierEndpoints).size!==courierEndpoints.length||
        !Array.isArray(courierShards)||courierShards.length!==courierEndpoints.length||
        courierShards.some(value=>!Number.isSafeInteger(value)||value<1||value>64)||
        (courierEndpoints.length
            ?!installed.includes('courier')||!SHA256.test(String(courierKey||''))
            :courierKey!==null)||
        (courierWorkerEndpoint===null)!==(courierWorkerKey===null)||
        (courierWorkerEndpoint===null)!==(courierWorkerShards===0)||
        (courierWorkerEndpoint!==null&&(
            !installed.includes('courier_lineage')||
            !rolloutEndpoint(courierWorkerEndpoint)||
            !SHA256.test(String(courierWorkerKey||''))||
            !Number.isSafeInteger(courierWorkerShards)||
            courierWorkerShards<1||courierWorkerShards>64)))
        throw Error('Courier remote lineages require approved native adapters and private pinned endpoints.');
    if(!Array.isArray(courierWorkerSlots)||courierWorkerSlots.length>16||
        (courierWorkerSlots.length>0&&
            (!courierSharedCollector||courierWorkerEndpoint===null||
                !courierWorkerSlots.some(item=>item?.endpoint===courierWorkerEndpoint)))||
        courierWorkerSlots.some(item=>!object(item)||
            Object.keys(item).sort().join(',')!=='endpoint,max_shards,slot'||
            !Number.isSafeInteger(item.slot)||item.slot<0||item.slot>63||
            !rolloutEndpoint(item.endpoint)||
            item.max_shards!==courierWorkerShards)||
        new Set(courierWorkerSlots.map(item=>item.slot)).size!==courierWorkerSlots.length||
        new Set(courierWorkerSlots.map(item=>item.endpoint)).size!==courierWorkerSlots.length)
        throw Error('Courier shared-policy multi-GPU collectors require unique, approved slot listener endpoints.');
    if(!Array.isArray(remoteRollouts)||remoteRollouts.length>cudaProfiles.length||
        remoteRollouts.some(id=>typeof id!=='string'||!cudaProfiles.includes(id))||
        new Set(remoteRollouts).size!==remoteRollouts.length||
        (remoteRollouts.length&&
            !['linux','win32'].includes(value.platform))||
        !Number.isSafeInteger(remoteCount)||remoteCount<0||remoteCount>8||
        typeof remoteSubset!=='boolean'||(remoteSubset&&!remoteCount)||
        typeof remoteCpu!=='boolean'||(remoteCpu&&
            (!remoteCount||!remoteRollouts.some(id=>cpuFallback.includes(id))))||
        Boolean(remoteRollouts.length)!==Boolean(remoteCount)||
        !Array.isArray(remoteEndpoints)||remoteEndpoints.length!==remoteCount||
        remoteEndpoints.some(endpoint=>!rolloutEndpoint(endpoint))||
        new Set(remoteEndpoints).size!==remoteEndpoints.length||
        (remoteCount>0?!SHA256.test(String(remoteFingerprint||'')):remoteFingerprint!==null)||
        (workerEndpoint===null)!==(workerFingerprint===null)||
        (workerEndpoint!==null&&(!rolloutEndpoint(workerEndpoint)||
            !SHA256.test(String(workerFingerprint||''))||
            !installed.includes('tinybrains_rollout')))||
        (installed.includes('tinybrains_rollout')&&workerEndpoint===null)||
        !Number.isSafeInteger(workerThreadLimit)||workerThreadLimit<0||workerThreadLimit>256||
        Boolean(workerThreadLimit)!==Boolean(workerEndpoint))
        throw Error('Remote rollout requires a compatible native TinyBrains learner adapter.');
    if(!Array.isArray(workerSlots)||workerSlots.length>8||
        (workerSlots.length>0&&
            (!installed.includes('tinybrains_rollout')||workerEndpoint===null||
             !workerSlots.some(item=>item?.endpoint===workerEndpoint)))||
        workerSlots.some(item=>!object(item)||
            Object.keys(item).sort().join(',')!=='endpoint,slot'||
            !Number.isSafeInteger(item.slot)||item.slot<0||item.slot>7||
            !rolloutEndpoint(item.endpoint))||
        new Set(workerSlots.map(item=>item.slot)).size!==workerSlots.length||
        new Set(workerSlots.map(item=>item.endpoint)).size!==workerSlots.length)
        throw Error('TinyBrains remote collector slots require distinct trusted listener endpoints.');
    const requiredImports=value.tinybrains_required_import_profiles??[];
    if(!Array.isArray(requiredImports)||requiredImports.length>Object.keys(profiles).length||
        requiredImports.some(id=>typeof id!=='string'||!Object.hasOwn(profiles,id))||
        new Set(requiredImports).size!==requiredImports.length)
        throw Error('Pinned-seed requirement must reference approved TinyBrains profiles.');
    const imports=tinyBrainsImports(value.tinybrains_imports??{});
    if(Object.keys(imports).length&&!installed.includes('tinybrains')||
        Object.values(imports).some(item=>!Object.hasOwn(profiles,item.profile)))
        throw Error('Trusted TinyBrains checkpoint imports require an approved profile.');
    const gpuProjects=value.gpu_projects??[];
    if(!Array.isArray(gpuProjects)||new Set(gpuProjects).size!==gpuProjects.length||
        gpuProjects.length>installed.length||
        gpuProjects.some(project=>!installed.includes(project))||
        (gpuProjects.length&&!['linux','win32'].includes(value.platform)))
        throw Error('GPU execution capability requires installed native adapters.');
    const gpuShared=value.gpu_shared_projects??[];
    if(!Array.isArray(gpuShared)||gpuShared.length>gpuProjects.length||
        gpuShared.some(p=>typeof p!=='string'||!gpuProjects.includes(p))||
        new Set(gpuShared).size!==gpuShared.length||
        (gpuShared.length&&!['win32','linux'].includes(value.platform)))
        throw Error('Shared GPU execution requires an opted-in native adapter.');
    const linuxSingleGpu=value.linux_single_gpu_qualification??false;
    if(typeof linuxSingleGpu!=='boolean'||(linuxSingleGpu&&
        (!localExecutor||value.platform!=='linux')))
        throw Error('Single-GPU Linux qualification requires a local Linux executor.');
    const evaluationSuites=Object.fromEntries(Object.entries(evaluators)
        .map(([project,ids])=>[project,suiteIds(ids)]));
    const serviceIssue=value.evaluator_service_issue??null;
    const serviceChecked=value.evaluator_service_checked_at??null;
    const rawServices=value.evaluator_services??[];
    if((serviceChecked!==null&&
        (typeof serviceChecked!=='string'||
         !Number.isFinite(Date.parse(serviceChecked))||
         new Date(serviceChecked).toISOString()!==serviceChecked))||
        (serviceIssue!==null&&(typeof serviceIssue!=='string'||
        serviceIssue.length<1||serviceIssue.length>160))||
        !Array.isArray(rawServices)||rawServices.length>64)
        throw Error('Invalid evaluator service health report.');
    const services=rawServices.map(row=>{
        if(!object(row)||
            !['courier','tinybrains'].includes(row.project)||
            !['systemd-user','windows-service'].includes(row.executor)||
            (row.executor==='systemd-user')!==(value.platform==='linux')||
            (row.executor==='windows-service')!==(value.platform==='win32')||
            typeof row.unit!=='string'||
            !(row.executor==='systemd-user'
                ?/^bees-experiment-hub-(courier|tinybrains)-[a-z][a-z0-9_-]{0,47}-evaluator(?:-[a-z][a-z0-9_-]{0,31})?\.service$/.test(row.unit)
                :/^Bees-ExperimentHub-[A-Za-z0-9-]{1,64}$/.test(row.unit))||
            (row.executor==='systemd-user'&&
                !row.unit.startsWith('bees-experiment-hub-'+row.project+'-'+value.machine_id+'-evaluator'))||
            !['running','stopped','failed','unknown'].includes(row.service_state)||
            !['active','inactive','unknown'].includes(row.scheduler_state)||
            !['completed','failed','unknown'].includes(row.last_result)||
            (row.last_exit_code!=null&&(!Number.isSafeInteger(row.last_exit_code)||
                row.last_exit_code<0||row.last_exit_code>255))||
            (row.last_finished_at!=null&&
                (typeof row.last_finished_at!=='string'||
                 !Number.isFinite(Date.parse(row.last_finished_at))||
                 new Date(row.last_finished_at).toISOString()!==row.last_finished_at))||
            (row.evaluator_cpus!=null&&
                (!Number.isSafeInteger(row.evaluator_cpus)||
                 row.evaluator_cpus<1||row.evaluator_cpus>64))||
            (row.evaluator_ram_mb!=null&&
                (!Number.isSafeInteger(row.evaluator_ram_mb)||
                 row.evaluator_ram_mb<512||row.evaluator_ram_mb>1048576))||
            (row.diagnostic!=null&&(typeof row.diagnostic!=='string'||
                row.diagnostic.length>160)))
            throw Error('Invalid evaluator scheduler service observation.');
        return {project:row.project,unit:row.unit,executor:row.executor,
            service_state:row.service_state,scheduler_state:row.scheduler_state,
            last_result:row.last_result,last_exit_code:row.last_exit_code??null,
            last_finished_at:row.last_finished_at??null,
            evaluator_cpus:row.evaluator_cpus??null,
            evaluator_ram_mb:row.evaluator_ram_mb??null,
            diagnostic:row.diagnostic??null};
    });
    if(new Set(services.map(row=>row.unit)).size!==services.length)
        throw Error('Duplicate evaluator services in machine heartbeat.');
    return {cpus:value.cpus,ram_mb:value.ram_mb,
        free_ram_mb:freeRam,available_ram_mb:availableRam,
        host_cpu_busy_pct:cpuBusy,
        host_cpu_packages:normalizeCpuPackages(value.host_cpu_packages),
        platform:value.platform,execution,
        gpu_inventory_source:gpuSource,gpu_devices:observedGpus,
        local_executor:localExecutor&&['linux','win32'].includes(value.platform),
        native_preflight_passed:localExecutor&&
            ['linux','win32'].includes(value.platform)&&preflight,
        native_preflight_reason:reason||null,
        evaluation_suites:localExecutor?evaluationSuites:{},
        evaluator_services:services,evaluator_service_issue:serviceIssue,
        evaluator_service_checked_at:serviceChecked,
        tinybrains_profiles:profiles,
        design_catalog:designCatalog,
        tinybrains_cuda_profiles:cudaProfiles.slice(),
        tinybrains_thread_overrides:threadOverrides.slice(),
        tinybrains_curriculum_stages:curriculumStages.slice(),
        tinybrains_cpu_fallback_profiles:cpuFallback.slice(),
        tinybrains_required_import_profiles:requiredImports.slice(),
        tinybrains_dual_gpu_profiles:dualProfiles.slice(),
        tinybrains_multi_gpu_profiles:multiProfiles.slice(),
        tinybrains_remote_rollout_profiles:remoteRollouts.slice(),
        tinybrains_remote_rollout_count:remoteCount,
        tinybrains_remote_cpu_learner:remoteCpu,
        tinybrains_rollout_subset:remoteSubset,
        tinybrains_remote_rollout_endpoints:remoteEndpoints.slice(),
        tinybrains_remote_key_fingerprint:remoteFingerprint,
        tinybrains_rollout_endpoint:workerEndpoint,
        tinybrains_rollout_slots:workerSlots.map(item=>({...item})),
        tinybrains_rollout_key_fingerprint:workerFingerprint,
        tinybrains_rollout_thread_limit:workerThreadLimit,
        courier_remote_lineage_endpoints:courierEndpoints.slice(),
        courier_lineage_subset:courierSubset,
        courier_shared_policy_maps:courierSharedMaps,
        courier_shared_policy_collector:courierSharedCollector,
        courier_remote_ppo_settings:courierPpoSettings,
        courier_lineage_remote_ppo_settings:courierWorkerPpoSettings,
        courier_remote_key_fingerprint:courierKey,
        courier_remote_max_shards:courierShards.slice(),
        courier_lineage_endpoint:courierWorkerEndpoint,
        courier_lineage_slots:courierWorkerSlots.map(item=>({...item})),
        courier_lineage_key_fingerprint:courierWorkerKey,
        courier_lineage_max_shards:courierWorkerShards,
        tinybrains_imports:imports,
        gpu_projects:gpuProjects.slice(),
        linux_single_gpu_qualification:linuxSingleGpu,
        gpu_shared_projects:gpuShared.slice(),
        installed_projects:['linux','win32'].includes(value.platform)&&
            localExecutor?installed.slice():[]};
}

function object(value) {
    return value && typeof value === 'object' && !Array.isArray(value);
}
function copy(value) { return JSON.parse(JSON.stringify(value)); }
// Metrics are a job-level observation selection, independent of the
// frozen optimizer and simulation configuration.
function metricSelection(value) {
    if(!Array.isArray(value)||
        value.some(key=>typeof key!=='string'||
            !/^[a-z][a-z0-9_]{0,99}$/.test(key))||
        new Set(value).size!==value.length)
        throw Error('Select distinct valid project metric names.');
    return value.slice();
}
function name(value, label) {
    if (typeof value !== 'string' || !value.trim() || value.length > 100)
        throw Error(label + ' must contain 1–100 characters.');
    return value.trim();
}
function config(value) {
    if (!object(value)) throw Error('Configuration parameters must be a JSON object.');
    const serialized = JSON.stringify(value);
    if (serialized.length > 65536) throw Error('Configuration exceeds 64 KiB.');
    return JSON.parse(serialized);
}
// A duplicate refers to a server-owned frozen job, not an editable Design.
function queueSelection(snapshot,value) {
    const reference=/^frozen-job:([0-9a-f-]{36}):([0-9a-f]{64})$/.exec(value?.configuration_id||'');
    if(!reference) {
        const selected=snapshot.configurations.find(c=>c.id===value?.configuration_id);
        if(selected?.active===false)throw Error('This configuration is inactive. Reactivate it before using it for new work.');
        return selected;
    }
    const source=snapshot.jobs.find(j=>j.id===reference[1]);
    if(!source||!['bees_native','tinybrains','courier'].includes(source.project_id)||
        source.configuration_sha256!==reference[2]||
        source.configuration_revision!==value.expected_revision||
        !object(source.frozen_parameters)||
        (source.project_id==='bees_native'&&(source.frozen_parameters.wan_actors||0)>0))
        throw Error('The original frozen job is unavailable or changed. Reopen Duplicate Job.');
    if(snapshot.configurations.some(c=>c.id===source.configuration_id&&c.active===false))
        throw Error('The original configuration is inactive. Reactivate it before duplicating this job.');
    const parameters=config(source.frozen_parameters);
    // Rebuild placement from the newly selected resource plan.
    delete parameters.rollout_endpoints;
    delete parameters.remote_lineage_plan;
    delete parameters.shared_policy_cpus;
    return {id:source.configuration_id,revision:source.configuration_revision,
        name:source.configuration_name,project_id:source.project_id,parameters,
        evaluation_monitor:source.evaluation_monitor,evaluation_stop:source.evaluation_stop};
}
// Execution topology is owned by the resource plan, never by a saved Design.
// Older configurations may contain these fields; ignore them for new jobs.
function tinyBrainsDesignParameters(parameters) {
    const result=config(parameters);
    delete result.remote_rollouts;
    delete result.rollout_action_weights;
    return result;
}
// Remote actor topology belongs to the execution request, not the Design.
// Read old Designs without rewriting their stored revisions or existing jobs.
function beesDesignParameters(parameters) {
    const result=config(parameters);
    for(const key of ['wan_actors','wan_actor_slots','wan_actor_capacity'])delete result[key];
    return result;
}
// Validate the persisted capability pin at configuration save and job freeze,
// not only during placement. A stale Design page must not queue jobs that can
// never be admitted by a worker supporting the requested PPO overrides.
function medianPositive(values) {
    const sorted=values.filter(n=>Number.isFinite(n)&&n>0).sort((a,b)=>a-b);
    if(!sorted.length)return null;
    const mid=Math.floor(sorted.length/2);
    return sorted.length%2?sorted[mid]:(sorted[mid-1]+sorted[mid])/2;
}
function measuredBeesInference(parameters,resources,history,machineId=null) {
    if(!parameters.local_collectors)return 'learner';
    if(parameters.device!=='cuda')return 'cpu';
    // Compare complete independent jobs using the same game/runtime, PPO
    // settings, collection population, CPU/RAM budget, and physical host.
    // Never infer inference speed from GPU utilization percentages.
    const fields=['worker_payload_sha256','runtime_version','trainer_sha256',
        'hyperparameters','environment_args','seed','max_steps','checkpoint_interval',
        'evaluation_profile','evaluation_definition','evaluation_matches','evaluation_seed','historical_opponents','curriculum_training_opponents','curriculum_evaluation_opponents','opponent_snapshot_interval','opponent_snapshot_on_stage_change',
        'local_collectors','envs','auto_envs','max_policy_lag','wan_actors','batch_inference'];
    const byHost=new Map();
    for(const job of history) {
        const p=job.frozen_parameters||{}, m=job.final_progress?.metrics||{};
        const mode=p.inference_device;
        if(job.project_id!=='bees_native'||job.status!=='finished'||
            job.continuation_of_job_id||!job.assigned_machine_id||
            machineId&&machineId!==job.assigned_machine_id||
            !['cpu','learner'].includes(mode)||p.device!=='cuda'||
            job.resources?.gpu_count!==1||job.resources?.cpus!==resources.cpus||
            job.resources?.ram_mb!==resources.ram_mb||
            (resources.gpus?.length&&JSON.stringify(job.resources?.gpus)!==JSON.stringify(resources.gpus))||
            fields.some(key=>JSON.stringify(p[key]??null)!==JSON.stringify(parameters[key]??null)))
            continue;
        const seconds=m.elapsed_training_seconds?.value;
        const steps=m.training_steps_this_job?.value;
        if(!Number.isFinite(seconds)||seconds<120||!Number.isFinite(steps)||steps<=0||
            !(m.ppo_updates_this_job?.value>0))continue;
        const host=job.assigned_machine_id;
        if(!byHost.has(host))byHost.set(host,{cpu:[],learner:[]});
        byHost.get(host)[mode].push(steps/seconds);
    }
    const ratios=[];
    let cpuSeen=false, gpuSeen=false;
    for(const values of byHost.values()) {
        const c=medianPositive(values.cpu),g=medianPositive(values.learner);
        cpuSeen ||= c!==null;gpuSeen ||= g!==null;
        if(c!==null&&g!==null)ratios.push(g/c);
    }
    const relative=medianPositive(ratios);
    if(relative!==null)return relative>1.05?'learner':'cpu';
    // Only the explicitly automatic setting explores the unmeasured mode.
    // On a first run keep inference off the learner's accelerator.
    return cpuSeen&&!gpuSeen?'learner':'cpu';
}
function resolveBeesResources(parameters,resources,history=[],machineId=null) {
    const result={...parameters};
    if(result.local_collectors===-1) {
        // A separate inference GPU leaves collection CPU-bound well
        // before the host CPU lease is saturated. Each independent rollout
        // process has a serial trajectory loop and a frozen inference lane.
        // Allocate automatic dual-GPU jobs enough owners to use the CPU;
        // explicit collector counts and single-GPU placements stay intact.
        const maxActors=Math.min(8,resources.cpus);
        const separate=result.device==='cuda'&&resources.gpu_count===2&&
            ['auto','separate'].includes(result.inference_device);
        const cpusPerActor=separate?4:8;
        result.local_collectors=Math.max(1,Math.min(maxActors,
            Math.max(Math.ceil(resources.cpus/cpusPerActor),Math.ceil(result.envs/64)),
            result.envs||maxActors));
    }
    if(result.envs===0) {
        const local=result.local_collectors??0;
        const ramStart=Math.max(1,Math.floor((resources.ram_mb-4096)/1536));
        result.envs=local?Math.max(local,Math.min(resources.cpus,ramStart,64*local)):
            Math.min(resources.cpus,64);
        if(local)result.auto_envs=true;
    }
    if(result.inference_device==='auto')
        result.inference_device=resources.gpu_count===2?'separate':
            measuredBeesInference(result,resources,history,machineId);
    return result;
}
// A fresh saved Design can outlive a training-payload release. Only rebind
// when the active worker proves the same Unity executable and trainer identity,
// and there is one unambiguous compatible replacement. Frozen jobs and
// checkpoint continuations never use this path.
function currentFreshBeesParameters(parameters,resources,configuration,machines,jobs,machineId=null) {
    const candidates=machines.filter(machine=>machine.status==='connected'&&
        !machine.software_update_blocked&&(!machineId||machine.id===machineId));
    const usable=(machine,frozen)=>supportsJobRuntime(machine,{
        project_id:'bees_native',frozen_parameters:frozen,resources,
    })&&supportsEvaluation(machine.evaluation_suites,{
        project_id:'bees_native',evaluation_monitor:configuration.evaluation_monitor,
        evaluation_stop:configuration.evaluation_stop,
    });
    const resolve=parameters=>resolveBeesResources(parameters,resources,jobs,machineId);
    const original=resolve(parameters);
    if(candidates.some(machine=>usable(machine,original)))return original;
    const replacements=new Map();
    for(const machine of candidates) {
        const entry=machine.design_catalog?.bees_native;
        if(!entry||entry.worker_sha256!==parameters.worker_sha256||
            entry.trainer_sha256!==parameters.trainer_sha256||
            !SHA256.test(String(entry.worker_payload_sha256||''))||
            !SHA256.test(String(entry.runtime_version||'')))continue;
        const updated={...parameters};
        const keys=['worker_payload_sha256','runtime_version','wan_release_sha256','wan_key_fingerprint'];
        for(const key of keys) {
            if(entry[key]===undefined)delete updated[key];
            else updated[key]=entry[key];
        }
        const opponents=[...(parameters.evaluation_definition?.opponents||[]),
            ...(parameters.historical_opponents||[])].filter(o=>typeof o!=='string');
        if(opponents.some(o=>{
            const source=jobs.find(job=>job.id===o.job_id&&job.project_id==='bees_native'&&
                job.assigned_machine_id===machine.id);
            return o.machine_id!==machine.id||!source||
                (Array.isArray(entry.compatible_opponent_runtimes)
                    ?!entry.compatible_opponent_runtimes.includes(source.frozen_parameters?.runtime_version)
                    :source.frozen_parameters?.worker_payload_sha256!==updated.worker_payload_sha256);
        }))continue;
        const resolved=resolve(updated);
        if(usable(machine,resolved))
            replacements.set(JSON.stringify(keys.map(key=>updated[key]??null)),resolved);
    }
    return replacements.size===1?replacements.values().next().value:original;
}
function validateBeesNativeDefinition(projectId,parameters,resources=null) {
    if(projectId!=='bees_native')return;
    const keys=new Set(['max_steps','envs','seed','device','hyperparameters',
        'environment_args','curriculum','worker_sha256','trainer_sha256','runtime_version',
        'evaluation_profile','evaluation_matches','evaluation_seed','evaluation_definition','historical_opponents','curriculum_training_opponents','curriculum_evaluation_opponents','opponent_snapshot_interval','opponent_snapshot_on_stage_change','batch_inference','checkpoint_interval',
        'wan_actors','wan_key_fingerprint','worker_payload_sha256',
        'wan_release_sha256','local_collectors','inference_device','max_policy_lag','auto_envs','wan_actor_slots','wan_actor_capacity']);
    if(!object(parameters)||Object.keys(parameters).some(key=>!keys.has(key))||
        !SHA256.test(String(parameters.worker_sha256||''))||
        !SHA256.test(String(parameters.worker_payload_sha256||''))||
        !SHA256.test(String(parameters.trainer_sha256||''))||
        !SHA256.test(String(parameters.runtime_version||''))||
        !Number.isSafeInteger(parameters.max_steps)||
        parameters.max_steps<1000||parameters.max_steps>100000000000||
        !Number.isSafeInteger(parameters.envs)||
        parameters.envs<0||parameters.envs>512||
        !Number.isSafeInteger(parameters.seed)||
        parameters.seed<0||parameters.seed>2147483647||
        !['cpu','cuda'].includes(parameters.device))
        throw Error('Bees native jobs require the complete Unity worker content and MA-POCA trainer pins, 1,000–100 billion steps, automatic or explicit environments, a seed and a CPU/ROCm device. Re-save an older Design using its current approved build.');
    const local=parameters.local_collectors??0;
    const maxEnvs=64*(local===-1?8:Math.max(1,local));
    const inference=parameters.inference_device??(local?'cpu':'learner');
    const lag=parameters.max_policy_lag??0;
    if(parameters.auto_envs!==undefined&&(typeof parameters.auto_envs!=='boolean'||(parameters.auto_envs&&!local)))
        throw Error('Adaptive environments require isolated local collectors.');
    if(!Number.isSafeInteger(local)||local< -1||local>8||
        parameters.envs>maxEnvs||
        (parameters.envs>0&&parameters.envs<local)||
        !['learner','cpu','auto','separate'].includes(inference)||
        (inference==='separate'&&(!local||parameters.device!=='cuda'))||
        !Number.isSafeInteger(lag)||lag<0||lag>32||
        (!local&&inference==='cpu'&&parameters.batch_inference===false))
        throw Error('Bees collectors need automatic (-1), inline (0) or 1–8 isolated actors, at most 64 environments per actor, valid inference placement and policy lag 0 (unlimited) or 1–32.');
    const actors=parameters.wan_actors??0;
    const slots=parameters.wan_actor_slots??actors;
    const capacity=parameters.wan_actor_capacity??slots;
    if(!Number.isSafeInteger(actors)||actors<0||actors>64||
        !Number.isSafeInteger(slots)||slots<actors||slots>64||(!actors&&slots!==0)||
        !Number.isSafeInteger(capacity)||capacity<slots||capacity>64||(!actors&&capacity!==0)||
        capacity+Math.max(0,local)>72||
        actors>0&&(!SHA256.test(String(parameters.wan_key_fingerprint||''))||
            !SHA256.test(String(parameters.worker_payload_sha256||''))||
            !SHA256.test(String(parameters.wan_release_sha256||'')))||
        actors===0&&parameters.wan_key_fingerprint!==undefined&&
            !SHA256.test(String(parameters.wan_key_fingerprint)))
        throw Error('Bees WAN actors require a private key fingerprint and a frozen 1–64 machine capacity.');
    if(parameters.checkpoint_interval!==undefined&&
        (!Number.isSafeInteger(parameters.checkpoint_interval)||
         parameters.checkpoint_interval<1000||parameters.checkpoint_interval>100000000000))
        throw Error('Bees checkpoint interval must be 1,000–100 billion steps.');
    if(typeof (parameters.batch_inference??true)!=='boolean')
        throw Error('Bees native batched inference preference must be a boolean.');
    if(!['off',...Object.keys(BEES_EVALUATION_SUITES)].includes(parameters.evaluation_profile??'off')||
        !Number.isSafeInteger(parameters.evaluation_matches??8)||
        (parameters.evaluation_matches??8)<1||
        (parameters.evaluation_matches??8)>100||
        !Number.isSafeInteger(parameters.evaluation_seed??parameters.seed)||
        (parameters.evaluation_seed??parameters.seed)<0||
        (parameters.evaluation_seed??parameters.seed)>2147483647)
        throw Error('Native Bees scripted benchmark requires a supported profile, independent seed and 1–100 matches per scenario.');
    validateEnvironmentArgs(parameters.environment_args??[]);
    if(parameters.curriculum!==undefined) {
        const resolved=resolveCurriculum(parameters.environment_args??[],parameters.curriculum);
        if(parameters.max_steps!==resolved.total_steps)
            throw Error('Bees curriculum total must equal the Design training step target.');
        if(!local)
            throw Error('Bees curriculum requires isolated collectors (automatic or explicit).');
    }
    const snapshotInterval=parameters.opponent_snapshot_interval??0;
    const snapshotBoundary=parameters.opponent_snapshot_on_stage_change??1;
    if(!Number.isSafeInteger(snapshotInterval)||snapshotInterval<0||snapshotInterval>100000000000||
        (snapshotInterval!==0&&snapshotInterval<1000)||![0,1].includes(snapshotBoundary))
        throw Error('Invalid opponent snapshot schedule.');
    const automaticSchedule=Boolean(snapshotInterval||snapshotBoundary&&parameters.curriculum);
    validateBeesEvaluation(parameters);
    if(parameters.curriculum_evaluation_opponents&&(!local||!automaticSchedule))
        throw Error('Automatic curriculum evaluation requires isolated collectors.');
    const autoTraining=parameters.curriculum_training_opponents??0;
    if(!Number.isSafeInteger(autoTraining)||autoTraining<0||autoTraining>64||
        autoTraining&&(!automaticSchedule||!local||parameters.historical_opponents?.length||
            parameters.hyperparameters?.self_play_latest_ratio===1))
        throw Error('Automatic training opponents need an enabled snapshot schedule, isolated collectors, no manual pool, and historical controller roles.');
    if(validateHistoricalOpponents(parameters).length&&!local)
        throw Error('Frozen historical opponents require isolated local collectors.');
    beesTrainerSettings.validate(parameters.hyperparameters??{});
    if(resources!==null) {
        if(local<0||inference==='auto'||parameters.envs<1||
            (!local&&parameters.envs>resources.cpus)||local>resources.cpus||
            (parameters.device==='cuda'
                ?resources.gpu_count!==(inference==='separate'?2:1)||resources.gpu_mode!=='exclusive'
                :resources.gpu_count!==0))
            throw Error('Bees native resources must fit the collector topology: one exclusive ROCm GPU, two for separate inference, or none for CPU.');
    }
}
// Intermediate and final Bees scripted benchmarks share one frozen suite.
function validateBeesFinalEvaluation(projectId,parameters,configuration) {
    if(projectId!=='bees_native')return;
    const monitor=monitoringPolicy(configuration.evaluation_monitor);
    const stop=evaluationPolicy(configuration.evaluation_stop);
    if(parameters.curriculum&&stop)
        throw Error('Fixed Bees curricula support independent monitoring, not evaluation-triggered training stops.');
    if(!monitor&&!stop) {
        if(parameters.evaluation_profile==='design-v1')throw Error('Enable checkpoint monitoring for the saved Bees evaluation.');
        return;
    }
    const suite=BEES_EVALUATION_SUITES[parameters.evaluation_profile]||null;
    if(parameters.curriculum_evaluation_opponents&&(!monitor||stop||monitor.suite_sha256||monitor.regression_alert?.stop_on_regression))
        throw Error('Changing curriculum opponent suites support monitoring only, without a fixed suite fingerprint or evaluation Stop.');
    const cases=parameters.curriculum_evaluation_opponents?1:parameters.evaluation_profile==='scripted-maps-v1'?4:
        parameters.evaluation_profile==='scripted-coverage-v2'?48:
        parameters.evaluation_profile==='design-v1'?parameters.evaluation_definition.opponents.length:0;
    for(const rule of [monitor,stop].filter(Boolean)) {
        if(!suite||rule.all_of||rule.suite_id!==suite)
            throw Error('Bees evaluation policy must select the saved scripted profile.');
        if(rule.min_trials>cases*(parameters.evaluation_matches??8)*(parameters.evaluation_definition?.faction_balanced?2:1))
            throw Error('Bees evaluation policy requests more trials than the frozen suite provides.');
    }
 }
// Persisted TinyBrains authoring metadata originates exclusively from a
// bounded, authenticated agent report. Offline catalogues may define drafts,
// but may never prove execution readiness or reserve native resources.
function tinyBrainsAuthoringCatalog(machine) {
    if(machine.status==='connected')
        return machine.local_executor_enabled===true&&
            machine.installed_projects?.includes('tinybrains')
            ?machine.design_catalog?.tinybrains||null:null;
    if(machine.status==='offline'&&machine.agent_enrolled===true)
        return machine.trusted_design_catalog?.tinybrains||null;
    return null;
}
// Preserve only worker-advertised, approved environment scalar defaults when
// a TinyBrains Design is saved. Evaluation authoring can then resolve the
// identical saved environment while the agent is temporarily disconnected.
// Never accept environment defaults supplied in a browser request.
function approvedTinyBrainsEnvironment(parameters,machines) {
    const catalog=[...(machines||[])].sort((a,b)=>
        Number(b.status==='connected')-Number(a.status==='connected'))
        .map(tinyBrainsAuthoringCatalog)
        .find(item=>item?.profiles?.[parameters.profile]
            ?.profile_sha256===parameters.profile_sha256);
    if(!catalog||!Array.isArray(catalog.fields)||catalog.fields.length>128||
        !SHA256.test(String(catalog.source_sha256||'')))return null;
    if(parameters.design_source_sha256&&
        parameters.design_source_sha256!==catalog.source_sha256)return null;
    const fields=catalog.fields.filter(field=>
        typeof field.key==='string'&&field.key.startsWith('environment.')&&
        field.section==='environment'&&field.default!==undefined);
    const values={};
    for(const field of fields) {
        const key=field.key.slice('environment.'.length);
        const value=parameters.design_overrides?.[field.key]??field.default;
        if(!/^[a-z][a-z0-9_]{0,63}$/.test(key)||
            !['number','boolean','string'].includes(typeof value)||
            typeof value==='number'&&!Number.isFinite(value))
            return null;
        values[key]=value;
    }
    if(!Number.isSafeInteger(values.max_turns)||values.max_turns<1||
        values.max_turns>1000)return null;
    return {parameters_sha256:crypto.createHash('sha256')
        .update(JSON.stringify(parameters)).digest('hex'),
        source_sha256:catalog.source_sha256,
        profile_sha256:parameters.profile_sha256,
        parameters:values};
}
// Resolve browser-selected opponent IDs against trusted, bounded catalogue
// data. Persist immutable hashes so changed or missing opponent bytes cannot
// silently alter queued training jobs.
function pinTinyBrainsOpponents(parameters,machines,previous=null) {
    if(parameters.training_opponent_ids===undefined) {
        delete parameters.training_opponent_pins;
        return;
    }
    const ids=parameters.training_opponent_ids;
    if(!Array.isArray(ids)||!ids.length||ids.length>16||
        new Set(ids).size!==ids.length||
        ids.some(id=>typeof id!=='string'||id.length>64))
        throw Error('Select 1–16 distinct approved training opponents.');
    // Editing map settings or attaching an evaluation must not silently
    // re-pin an unchanged opponent roster to newer/different model bytes.
    // These pins were derived and verified by the Hub at the earlier save.
    const earlier=previous?.parameters;
    if(earlier?.profile===parameters.profile&&
        earlier.profile_sha256===parameters.profile_sha256&&
        JSON.stringify(earlier.training_opponent_ids)===JSON.stringify(ids)&&
        Array.isArray(earlier.training_opponent_pins)&&
        earlier.training_opponent_pins.length===ids.length&&
        earlier.training_opponent_pins.every((pin,i)=>pin?.id===ids[i])) {
        parameters.training_opponent_pins=copy(earlier.training_opponent_pins);
        return;
    }
    const catalog=[...(machines||[])].sort((a,b)=>
        Number(b.status==='connected')-Number(a.status==='connected'))
        .map(tinyBrainsAuthoringCatalog)
        .find(item=>item?.profiles?.[parameters.profile]
            ?.profile_sha256===parameters.profile_sha256&&
            Array.isArray(item.opponent_catalog))?.opponent_catalog;
    if(!catalog)
        throw Error('No authenticated TinyBrains opponent catalog matches this Design profile. Check the worker profile and installed opponent models.');
    parameters.training_opponent_pins=ids.map(id=>{
        const row=catalog.find(item=>item.id===id);
        if(!row)throw Error('Selected opponent '+id+' is not installed and verified on the TinyBrains worker.');
        if(!['current','frozen'].includes(id)&&
            !SHA256.test(String(row.model_sha256||'')))
            throw Error('Selected training model has no valid frozen fingerprint.');
        if(!['current','frozen','nano','micro'].includes(id)&&
            !SHA256.test(String(row.checkpoint_sha256||'')))
            throw Error('Selected frozen network requires its original checkpoint SHA-256.');
        return {id,...(row.model_sha256?{model_sha256:row.model_sha256}:{}),
            ...(row.checkpoint_sha256?{checkpoint_sha256:row.checkpoint_sha256}:{})};
    });
}
function requireCourierTrainingPin(projectId,parameters) {
    if(projectId!=='courier')return;
    const changes=parameters?.design_overrides;
    if(changes!==undefined&&(!object(changes)||Object.keys(changes).length>128))
        throw Error('Courier Design overrides must be a bounded object.');
    const hasTraining=Object.keys(changes||{}).some(key=>key.startsWith('training.'));
    if(hasTraining&&!SHA256.test(String(parameters.training_schema_sha256||'')))
        throw Error('Courier PPO overrides require a frozen training schema SHA-256. Reopen the configuration in Design and save a new revision.');
    if(!hasTraining&&parameters.training_schema_sha256!==undefined)
        throw Error('Courier training schema must only be pinned with PPO overrides. Reopen the configuration in Design and save a new revision.');
}
function linuxGpuQualificationSupported(machine,count) {
    const observed=machine.observed_gpus?.length??0;
    return Number.isSafeInteger(count)&&count>=1&&observed>=count&&
        (observed>=2||machine.linux_single_gpu_qualification===true);
}
function gpuStartBlock(job,lease,machine) {
    const r=job.resources,allocated=lease.resources;
    if(r.gpu_count===0&&allocated.gpu_count===0&&
        !(r.gpus||[]).length&&!(allocated.gpus||[]).length)return null;
    const sharedApproved=['win32','linux'].includes(machine.agent_platform)&&
        r.gpu_mode==='shared'&&allocated.gpu_mode==='shared'&&
        machine.gpu_shared_projects?.includes(job.project_id);
    const single=r.gpu_count===1&&allocated.gpu_count===1&&
        (r.gpu_mode==='exclusive'&&allocated.gpu_mode==='exclusive'||sharedApproved);
    const dual=['linux','win32'].includes(machine.agent_platform)&&
        job.project_id==='tinybrains'&&job.frozen_parameters?.device==='dual'&&
        machine.tinybrains_dual_gpu_profiles?.includes(job.frozen_parameters.profile)&&
        r.gpu_count===2&&allocated.gpu_count===2&&
        r.gpu_mode==='exclusive'&&allocated.gpu_mode==='exclusive';
    const multiTiny=['linux','win32'].includes(machine.agent_platform)&&
        job.project_id==='tinybrains'&&job.frozen_parameters?.device==='multi'&&
        machine.tinybrains_multi_gpu_profiles?.includes(job.frozen_parameters.profile)&&
        r.gpu_count>=3&&r.gpu_count<=8&&allocated.gpu_count===r.gpu_count&&
        r.gpu_mode==='exclusive'&&allocated.gpu_mode==='exclusive';
    const multi=['linux','win32'].includes(machine.agent_platform)&&
        job.project_id==='courier'&&r.gpu_count>=2&&r.gpu_count<=8&&
        allocated.gpu_count===r.gpu_count&&
        r.gpu_mode==='exclusive'&&allocated.gpu_mode==='exclusive';
    const beesDual=beesSplitGpu(job,machine)&&allocated.gpu_count===2&&allocated.gpu_mode==='exclusive';
    if(!(single||dual||multiTiny||multi||beesDual)||allocated.gpus?.length!==r.gpu_count||
        (r.gpus?.length&&r.gpus.some((id,i)=>id!==allocated.gpus[i])))
        return 'Native GPU Start requires the exact approved PCI lease and project GPU execution mode.';
    if(!machine.gpu_projects?.includes(job.project_id))
        return 'The local adapter has not opted into native GPU execution.';
    if(machine.agent_platform==='win32') {
        if(machine.gpu_inventory_source!=='nvidia-smi-v1'||
            physicalGpuBindings(machine,{
                gpu_inventory_source:machine.gpu_inventory_source,
                gpu_devices:machine.observed_gpus||[],
            },allocated,lease.gpu_bindings)?.length!==r.gpu_count)
            return 'Windows CUDA Start requires a fresh PCI/UUID-pinned NVIDIA lease.';
        return null; // Cooperative CUDA visibility, not kernel GPU isolation.
    }
    if(machine.agent_platform!=='linux')
        return 'Native GPU execution is unavailable on this operating system.';
    if(!linuxGpuQualificationSupported(machine,r.gpu_count))
        return 'Native GPU Start requires a supported device qualification on the observed GPU set.';
    if(job.project_id==='bees_rollout'||job.project_id==='bees_native'&&machine.design_catalog?.bees_native?.docker_gpu_start===true) {
        if(job.gpu_qualification?.lease_id===lease.id&&
            (job.gpu_qualification.cleanup_required||job.gpu_qualification.status==='requested'))
            return 'Wait for the outstanding GPU probe or verified cleanup before Start.';
        if(physicalGpuBindings(machine,{
            gpu_inventory_source:machine.gpu_inventory_source,
            gpu_devices:machine.observed_gpus||[],
        },allocated,lease.gpu_bindings)?.length!==r.gpu_count)
            return 'Bees GPU launch requires a fresh physical PCI lease.';
        return null; // The actual native unit/container verifies device denial and the runtime.
    }
    if(job.gpu_qualification?.current!==true) {
        const proof=job.gpu_qualification;
        if(proof?.lease_id===lease.id&&proof.status==='rejected')
            return 'GPU startup failed: '+(proof.diagnostic||'device access rejected');
        return 'Waiting for Linux GPU device access and runtime verification.';
    }
    return null;
}
function nativeResourceBlock(job,lease) {
    try {
        return matchingLeaseBudget(job.resources,lease.resources)
            ?null:'Stored job resource budget differs from its reserved lease.';
    }catch {
        return 'Stored job or lease resource budget is invalid.';
    }
}
function gpuProbeWorkerReady(job,lease,machine) {
    return Boolean(job&&job.project_id!=='bees'&&job.adapter==='unconfigured'&&
        job.status==='waiting_adapter'&&!job.dispatch_id&&
        lease&&lease.job_id===job.id&&lease.project_id===job.project_id&&
        lease.machine_id===job.assigned_machine_id&&lease.issued_by==='experiment-hub'&&
        lease.status==='acknowledged'&&machine?.status==='connected'&&
        machine.agent_platform==='linux'&&machine.local_executor_enabled===true&&
        machine.native_preflight_passed===true);
}
function gpuProbeBlock(job,lease,machine) {
    const count=job?.resources?.gpu_count;
    const dual=count===2&&job.project_id==='tinybrains'&&
        job.frozen_parameters?.device==='dual'&&
        machine?.tinybrains_dual_gpu_profiles?.includes(job.frozen_parameters.profile)&&
        job.resources.gpu_mode==='exclusive';
    const multiTiny=job.project_id==='tinybrains'&&count>=3&&count<=8&&
        job.frozen_parameters?.device==='multi'&&
        machine?.tinybrains_multi_gpu_profiles?.includes(job.frozen_parameters.profile)&&
        job.resources.gpu_mode==='exclusive';
    const multi=job.project_id==='courier'&&count>=2&&count<=8&&
        job.resources.gpu_mode==='exclusive';
    if(!gpuProbeWorkerReady(job,lease,machine)||!lease.receipt_fresh||
        !machine.installed_projects?.includes(job.project_id)||
        !machine.gpu_projects?.includes(job.project_id)||
        !(count===1&&(job.resources.gpu_mode==='exclusive'||
            job.resources.gpu_mode==='shared'&&
                machine.gpu_shared_projects?.includes(job.project_id))||dual||multiTiny||multi||beesSplitGpu(job,machine))||
        (job.resources.gpus?.length>0&&
            job.resources.gpus.some((id,i)=>id!==lease?.resources.gpus?.[i]))||
        lease.resources.gpu_mode!==job.resources.gpu_mode||
        lease.resources.gpu_count!==count||lease.resources.gpus?.length!==count||
        physicalGpuBindings(machine,{
            gpu_inventory_source:machine.gpu_inventory_source,
            gpu_devices:machine.observed_gpus,
        },lease.resources,lease.gpu_bindings)?.length!==count)
        return 'GPU access probe requires a fresh approved physical GPU lease on a qualified Linux agent.';
    const resourceBlock=nativeResourceBlock(job,lease);
    if(resourceBlock)return resourceBlock;
    if(!linuxGpuQualificationSupported(machine,count))
        return 'GPU access probe requires a supported qualification on the observed GPU set.';
    return null;
}
// Native finish can complete an independent sequence. Checkpoint continuations
// additionally require a verified resumable artifact; independent sequences
// never inherit an optimizer or model checkpoint.
function independentSequenceComplete(job) {
    // Retired Ants-v2 records remain inspectable, but cannot unlock
    // new experiment work or previously queued dependent launches.
    if(!job||job.project_id==='ants')return false;
    if(job.status==='finished')return true;
    if(job.status!=='stopped'||!job.evaluation_stop||
        !job.evaluation_stop_evidence||!UUID.test(String(job.dispatch_id||''))||
        !job.stop_requested_at||!job.execution_updated_at)
        return false;
    return evaluationComplete(job.evaluation_stop_evidence,
        job.evaluation_stop,job.dispatch_id);
}
function checkpointContinuationComplete(job) {
    if(!['courier','tinybrains','bees_native'].includes(job?.project_id))return false;
    if(job.project_id==='bees_native')
        return job.status==='finished'&&job.checkpoint_ready_verified===true||
            job.status==='stopped'&&job.checkpoint_stop_verified===true||
            job.status==='failed'&&job.checkpoint_recovery_verified===true&&
                SHA256.test(String(job.checkpoint_model_sha256||''));
    return job.status==='finished'
        ?job.checkpoint_ready_verified===true||
            job.checkpoint_proof_required!==true
        :job.status==='stopped'&&job.checkpoint_stop_verified===true;
}
// A failed dispatch occupies no checkpoint lineage slot only after the
// original worker has verified that no Docker trainer was ever created,
// the capacity is released, and no live successor depends on the attempt.
function occupiesSuccessorSlot(job,jobs) {
    if(job.status==='cancelled')return false;
    if(job.status==='failed'&&job.prelaunch_absence_verified===true&&
        Boolean(job.capacity_released_at)&&
        !jobs.some(child=>child.status!=='cancelled'&&
            (child.continuation_of_job_id===job.id||child.after_job_id===job.id)))
        return false;
    return true;
}
// A finished native job may lack checkpoint proof even though the trainer exited
// successfully. Only an explicit administrator request may authorize another
// authenticated inspection. The existing owner and dispatch must attest the
// artifact; this routine never promotes based on filesystem guesses.
function retainBeesCheckpointRecovery(job,report,observedAt) {
    if(job.project_id!=='bees_native'||report.state!=='failed'||
        job.prelaunch_absence_verified===true||report.prelaunch_absence_verified===true)
        return false;
    const proof=report.checkpoint_recovery;
    if(proof&&SHA256.test(String(proof.model_sha256||''))&&
        Number.isSafeInteger(proof.steps_completed)&&proof.steps_completed>=0&&
        (!job.checkpoint_model_sha256||job.checkpoint_model_sha256===proof.model_sha256)&&
        (!job.checkpoint_recovery_verified||job.checkpoint_recovered_step===proof.steps_completed)) {
        job.checkpoint_recovery_verified=true;
        job.checkpoint_model_sha256=proof.model_sha256;
        job.checkpoint_recovered_step=proof.steps_completed;
        job.checkpoint_reinspected_at=observedAt;
        job.checkpoint_recovery_error=null;
        return true;
    }
    if(!job.checkpoint_recovery_verified&&typeof report.checkpoint_recovery_error==='string') {
        job.checkpoint_recovery_error=report.checkpoint_recovery_error.slice(0,220);
        return true;
    }
    return false;
}
function finishCheckpointReinspection(job,report,observedAt) {
    if(job.checkpoint_reinspection_requested_at&&job.project_id==='bees_native'&&job.status==='failed') {
        retainBeesCheckpointRecovery(job,report,observedAt);
        if(!job.checkpoint_recovery_verified)
            job.checkpoint_recovery_error=job.checkpoint_recovery_error||
                'Original worker did not return verified failed-checkpoint proof.';
        job.checkpoint_reinspection_requested_at=null;
        return true;
    }
    if(!job.checkpoint_reinspection_requested_at||
        job.project_id!=='tinybrains'||job.status!=='finished')
        return false;
    const fingerprint=String(report.checkpoint_model_sha256||'');
    if(report.state==='finished'&&report.checkpoint_ready_verified===true&&
        SHA256.test(fingerprint)&&
        (!job.checkpoint_model_sha256||job.checkpoint_model_sha256===fingerprint)) {
        job.checkpoint_ready_verified=true;
        job.checkpoint_model_sha256=fingerprint;
        job.checkpoint_reinspected_at=observedAt;
        job.status_reason='Resumable checkpoint verified by operator-requested authenticated inspection; original Finish report retained.';
    }else {
        job.status_reason=('Checkpoint reinspection could not verify resumable artifacts: '+
            (report.diagnostic||report.state||'missing proof')).slice(0,220);
    }
    job.checkpoint_reinspection_requested_at=null;
    return true;
}
// A second receipt for the same immutable model and suite must not change
// its accepted result. Contradictions are diagnostics, never new Stop or
// candidate-promotion evidence.
function conflictingEvaluationReceipt(job,receipt) {
    const prior=(job.evaluation_candidates||[]).find(cohort=>
        cohort.checkpoint_sha256===receipt.checkpoint_sha256)
        ?.receipts?.[receipt.suite_id];
    return Boolean(prior&&JSON.stringify(prior)!==JSON.stringify(receipt));
}
// Preserve a bounded set of independent evaluation receipts by exact model
// identity for both single-suite and multi-suite gates. A final resumable
// checkpoint may differ from the last observed intermediate checkpoint.
function retainEvaluationCohorts(job,receipts) {
    const cohorts=job.evaluation_candidates||[];
    let changed=false;
    for(const receipt of receipts) {
        const index=cohorts.findIndex(c=>
            c.checkpoint_sha256===receipt.checkpoint_sha256);
        const cohort=index>=0?cohorts[index]:{
            checkpoint_sha256:receipt.checkpoint_sha256,receipts:{}};
        if(cohort.receipts[receipt.suite_id])continue;
        cohort.receipts[receipt.suite_id]=receipt;
        if(index>=0)cohorts.splice(index,1);
        cohorts.unshift(cohort);
        if(cohorts.length>8)cohorts.length=8;
        changed=true;
    }
    if(changed)job.evaluation_candidates=cohorts;
    return changed;
}
// A verified TinyBrains final checkpoint is immutable irrespective of
// whether the operator has released the finished learner's reservation.
function verifiedTinyBrainsTerminal(job) {
    return job?.project_id==='tinybrains'&&
        ['finished','stopped'].includes(job.status)&&
        (job.status==='finished'?job.checkpoint_ready_verified===true:
            job.checkpoint_stop_verified===true)&&
        SHA256.test(String(job.checkpoint_model_sha256||''));
}
function automaticCurriculumEvaluation(job) {
    return job?.project_id==='bees_native'&&Boolean(job.frozen_parameters?.curriculum_evaluation_opponents);
}
function missingFinalEvaluationRules(job,allowOwnedBeesTerminal=false) {
    if(job.evaluation_monitor?.include_final===false&&!job.evaluation_stop)return [];
    // A regression Stop is not a successful training sequence and cannot
    // authorize promotion/continuation. It can still request an evaluation
    // of its independently verified final model during the ordinary grace
    // window, without releasing or reopening native ownership.
    const regressionStopped=job.status==='stopped'&&
        job.evaluation_monitor?.regression_alert?.stop_on_regression===true&&
        job.evaluation_regression_stop_evidence?.dispatch_id===job.dispatch_id&&
        SHA256.test(String(job.evaluation_regression_stop_evidence?.checkpoint_sha256||''))&&
        Boolean(job.stop_requested_at);
    if((!job.capacity_released_at&&!verifiedTinyBrainsTerminal(job)&&
        !(allowOwnedBeesTerminal&&job.project_id==='bees_native'))||
        !checkpointContinuationComplete(job)||
        !(independentSequenceComplete(job)||regressionStopped)||
        !SHA256.test(job.checkpoint_model_sha256||''))return [];
    const cohort=job.evaluation_candidates?.find(row=>row.checkpoint_sha256===job.checkpoint_model_sha256);
    return evaluationRules(activeEvaluation(job)).filter(rule=>{
        const receipt=cohort?.receipts?.[rule.suite_id];
        try {
            const evidence=evaluationEvidence(receipt,rule,job.dispatch_id);
            return evidence.checkpoint_sha256!==job.checkpoint_model_sha256||
                !evidence.suite_sha256||evidence.trials<rule.min_trials||
                (!automaticCurriculumEvaluation(job)&&job.evaluation_suite_definitions?.[rule.suite_id]&&
                    evidence.suite_sha256!==job.evaluation_suite_definitions[rule.suite_id]);
        }catch {
            return true;
        }
    });
}
// A missing final receipt cannot justify inspecting a historical terminal
// job forever. A waiting candidate plan extends the grace period until
// 24 hours after its last contender releases verified native capacity.
function terminalTinyBrainsBacklog(job) {
    return verifiedTinyBrainsTerminal(job)&&Boolean(job.evaluation_monitor)&&
        !job.evaluation_stop&&
        Number.isSafeInteger(job.final_progress?.steps_completed)&&
        job.final_progress.steps_completed>=0;
}
function lateTinyBrainsReceipt(job,report,raw,rule) {
    if(!terminalTinyBrainsBacklog(job)||report.state!==job.status||
        report.checkpoint_model_sha256!==job.checkpoint_model_sha256||
        (job.status==='finished'?report.checkpoint_ready_verified!==true:
            report.checkpoint_stop_verified!==true))return null;
    const receipt=evaluationEvidence(raw,rule,job.dispatch_id);
    const pinned=rule.suite_sha256||job.evaluation_suite_definitions?.[rule.suite_id];
    if(receipt.checkpoint_sha256===job.checkpoint_model_sha256||
        !receipt.suite_sha256||(pinned&&pinned!==receipt.suite_sha256)||
        receipt.trials<rule.min_trials||
        !Number.isSafeInteger(receipt.steps_completed)||
        receipt.steps_completed<0||receipt.steps_completed>job.final_progress.steps_completed||
        conflictingEvaluationReceipt(job,receipt))return null;
    return receipt;
}
function finalEvaluationPending(snapshot,job,observedAt,history) {
    let pending=missingFinalEvaluationRules(job).length>0;
    if(terminalTinyBrainsBacklog(job)) {
        if(job.evaluation_monitor.include_final===false)pending=true;
        else if(!pending) {
            // The candidate cache can commit before the archive append.
            // Keep terminal Inspect eligible until the actual final receipt
            // has been acknowledged by the durable evaluation history.
            const cohort=job.evaluation_candidates?.find(row=>
                row.checkpoint_sha256===job.checkpoint_model_sha256);
            pending=evaluationRules(activeEvaluation(job)).some(rule=>{
                if(!cohort?.receipts?.[rule.suite_id])return false;
                try {
                    return history.latestAccepted(job,rule.suite_id)?.checkpoint_sha256!==
                        job.checkpoint_model_sha256;
                }catch {return true;}
            });
        }
    }
    if(!pending)return false;
    // Do not expire a missing final TinyBrains evaluation merely because
    // the retained checkpoint queue takes longer than the old grace window.
    if(verifiedTinyBrainsTerminal(job)&&
        (job.evaluation_monitor?.include_final!==false||job.evaluation_stop))
        return true;
    if(!job.capacity_released_at&&terminalTinyBrainsBacklog(job))return true;
    const releasedAt=Date.parse(job.capacity_released_at);
    if(!Number.isFinite(releasedAt)||observedAt<releasedAt)return false;
    let deadline=releasedAt+FINAL_EVALUATION_GRACE_MS;
    for(const plan of snapshot.candidate_selections||[]) {
        if(plan.status!=='waiting'||!plan.candidate_job_ids?.includes(job.id))
            continue;
        const candidates=plan.candidate_job_ids.map(id=>
            snapshot.jobs.find(candidate=>candidate.id===id));
        const incomplete=candidates.filter(candidate=>!candidate||
            !['finished','stopped'].includes(candidate.status)||
            !candidate.capacity_released_at);
        if(incomplete.length) {
            // Only a fresh native observation keeps an old final model
            // eligible while another contender is training. A persisted
            // running status cannot prolong work across an agent outage.
            if(incomplete.every(candidate=>candidate?.dispatch_id&&
                ['running','stop_requested'].includes(candidate.status)&&
                candidate.live_execution?.dispatch_id===candidate.dispatch_id&&
                ['running','stop_requested'].includes(
                    candidate.live_execution.state)))return true;
            continue;
        }
        const lastRelease=Math.max(...candidates.map(candidate=>
            Date.parse(candidate.capacity_released_at)));
        if(Number.isFinite(lastRelease))
            deadline=Math.max(deadline,lastRelease+FINAL_EVALUATION_GRACE_MS);
    }
    return observedAt<deadline;
}
function beesEvaluationArchivePending(job,observedAt) {
    if(job.project_id!=='bees_native'||
        !['finished','stopped','failed'].includes(job.status))return false;
    // Independent work is durable until the authenticated owner observes
    // the queue and archive fully drained, regardless of its wall time.
    if(job.bees_evaluation_work_pending===true)return true;
    if(!(job.bees_evaluation_failure_pending===true||job.bees_evaluation_history_pending===true))return false;
    const at=Date.parse(job.capacity_released_at||job.execution_updated_at);
    return Number.isFinite(at)&&observedAt<at+FINAL_EVALUATION_GRACE_MS;
}
function retainFinalEvaluations(job,report,allowOwnedBeesTerminal=false) {
    const rules=missingFinalEvaluationRules(job,allowOwnedBeesTerminal);
    if(!rules.length||report.checkpoint_model_sha256!==job.checkpoint_model_sha256)return false;
    const policy=activeEvaluation(job);
    const raw=policy.all_of?report.evaluations:report.evaluation?[report.evaluation]:[];
    if(!Array.isArray(raw)||raw.length>8)return false;
    const definitions={...job.evaluation_suite_definitions};
    const receipts=[];
    for(const rule of rules) {
        const matching=raw.filter(receipt=>receipt?.suite_id===rule.suite_id);
        if(matching.length!==1)continue;
        try {
            const receipt=evaluationEvidence(matching[0],rule,job.dispatch_id);
            if(receipt.checkpoint_sha256!==job.checkpoint_model_sha256||!receipt.suite_sha256||
                receipt.trials<rule.min_trials||
                (!automaticCurriculumEvaluation(job)&&definitions[rule.suite_id]&&definitions[rule.suite_id]!==receipt.suite_sha256)||
                conflictingEvaluationReceipt(job,receipt))continue;
            definitions[rule.suite_id]=receipt.suite_sha256;
            receipts.push(receipt);
        }catch { /* Keep other valid suites eligible for comparison. */ }
    }
    if(!receipts.length)return false;
    job.evaluation_suite_definitions=definitions;
    return retainEvaluationCohorts(job,receipts);
}
// Candidate ranking accepts either monitored suites or success-gated suites.
// Its evidence remains the verified final checkpoint cohort, never chart or
// archived observational history. Preserve stopping thresholds when matching
// candidate policies, even when monitoring supplied the evaluation suites.
function candidateEvaluationPolicy(job) {
    if(automaticCurriculumEvaluation(job))
        throw Error('Automatic curriculum evaluations change opponents and environments; use a separate fixed suite for candidate ranking.');
    const monitor=monitoringPolicy(job.evaluation_monitor);
    const stop=evaluationPolicy(job.evaluation_stop);
    compatibleMonitoringStop(monitor,stop);
    const policy=monitor||stop;
    if(!policy)
        throw Error('Candidate lacks frozen independent evaluation suites.');
    if(monitor?.include_final===false&&!stop)
        throw Error('Candidate selection requires final-checkpoint evaluations.');
    const stopRules=new Map(evaluationRules(stop).map(rule=>
        [rule.suite_id,rule.min_success_rate]));
    const signature=JSON.stringify({
        stopping:Boolean(stop),
        suites:evaluationRules(policy).map(rule=>[
            rule.suite_id,rule.min_trials,stopRules.get(rule.suite_id)??null,
        ]).sort(([a],[b])=>a.localeCompare(b)),
    });
    return {policy,signature};
}
// Only compare policies that have actually been evaluated and remain the
// exact bytes used for native checkpoint continuation. Training charts and
// a checkpoint-ready flag alone cannot select a winning model.
function validateBeesContinuation(parent,frozen,machines=[]) {
    const previousPins=parent.frozen_parameters||{};
    const changedRuntime=['worker_sha256','worker_payload_sha256','runtime_version','wan_release_sha256']
        .some(key=>previousPins[key]!==frozen[key]);
    if(changedRuntime) {
        // Upgrades are allowed only on the original connected learner,
        // which advertises compatible immutable installed policy ABIs.
        // Native launch independently verifies both runtime manifests.
        const owner=machines.find(machine=>machine.id===parent.assigned_machine_id);
        const entry=owner?.design_catalog?.bees_native;
        if(owner?.status!=='connected'||entry?.worker_sha256!==frozen.worker_sha256||
            entry.worker_payload_sha256!==frozen.worker_payload_sha256||
            entry.runtime_version!==frozen.runtime_version||
            entry.trainer_sha256!==frozen.trainer_sha256||
            (frozen.wan_actors>0&&entry.wan_release_sha256!==frozen.wan_release_sha256)||
            !Array.isArray(entry.compatible_opponent_runtimes)||
            !entry.compatible_opponent_runtimes.includes(previousPins.runtime_version))
            throw Error('Bees checkpoint upgrade requires the original connected learner and an installed compatible policy ABI.');
    }
    // The coordinator can queue successors before their parent checkpoint
    // exists, and final_progress is observational, not a checkpoint receipt.
    // Keep curriculum mode stable here; the native adapter and trainer
    // compare the experienced prefix using the verified checkpoint step
    // before staging any resumed optimizer state.
    if(Boolean(previousPins.curriculum)!==Boolean(frozen.curriculum))
        throw Error('Bees checkpoint continuation must preserve curriculum mode.');
    // Collector placement is not checkpoint state. Moving an already
    // distributed learner to its private local broker requires an installed
    // runner supporting that transition and a released, verified checkpoint.
    if((previousPins.wan_actors||0)>0) {
        if(frozen.wan_actors>0) {
            if(previousPins.wan_key_fingerprint!==frozen.wan_key_fingerprint)
                throw Error('Bees WAN continuation must preserve the trusted broker key.');
        }else {
            const owner=machines.find(machine=>machine.id===parent.assigned_machine_id);
            const entry=owner?.design_catalog?.bees_native;
            if(!checkpointContinuationComplete(parent)||!parent.capacity_released_at)
                throw Error('WAN-to-local continuation requires a verified checkpoint and released learner capacity.');
            if(!(frozen.local_collectors>0))
                throw Error('WAN-to-local continuation requires isolated local collectors; select automatic or 1–8 local collector processes.');
            if(owner?.status!=='connected')
                throw Error('Reconnect the original Bees learner '+parent.assigned_machine_id+' before resuming locally.');
            if(entry?.wan_to_local_continuation!==true)
                throw Error('The installed Bees learner on '+owner.id+' does not support WAN-to-local continuation yet. Use Pull & rebuild to install and activate the current Bees runtime, then retry.');
            if(entry.runtime_version!==frozen.runtime_version)
                throw Error('WAN-to-local continuation requires the current installed runtime on '+owner.id+'. Rebind the Design or confirm the current runtime in Train.');
        }
    }
    for(const key of ['trainer_sha256','seed']) {
        if(parent.frozen_parameters?.[key]!==frozen[key])
            throw Error('Bees checkpoint continuation must preserve the trainer and seed: '+key);
    }
    // Preserve optimizer settings except entropy pressure, which is
    // independently applied by the new job's learner configuration.
    const previous=parent.frozen_parameters?.hyperparameters||{};
    const current=frozen.hyperparameters||{};
    if(!beesTrainerSettings.preservesContinuationSettings(previous,current))
        throw Error('Bees checkpoint continuation must preserve PPO hyperparameters other than entropy coefficients. Queue a new independent trial to change optimizer settings.');
}
function beesWinnerOptimizer(parent,value) {
    if(value.inherit_winner_optimizer!==true)return undefined;
    if(parent?.project_id!=='bees_native')
        throw Error('Winner optimizer inheritance is only supported for exact Bees Unity continuation.');
    return {seed:parent.frozen_parameters.seed,
        hyperparameters:copy(parent.frozen_parameters.hyperparameters||{})};
}
function approveBeesAssignment(job) {
    job.pending_bees_bundle_start={lease_id:job.lease_id,machine_id:job.assigned_machine_id,
        configuration_sha256:job.configuration_sha256};
    job.release_on_terminal=true;
    job.status_reason='Assigned to training; waiting for worker startup.';
}
function beesWanJob(job) {
    return job?.project_id==='bees_rollout'||
        job?.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0;
}
// The winner's original immutable actor layout is the only layout implicitly
// approved by candidate selection. No model can move to another learner host.
function beesCandidateWanRequest(snapshot,parent,value) {
    if(parent?.project_id!=='bees_native'||!parent.frozen_parameters?.wan_actors||
        value.reuse_wan_group!==true)
        throw Error('Confirm reuse of the winning Bees WAN learner and its original actor layout.');
    const bundle=parent.resource_bundle;
    if(!bundle||!UUID.test(String(bundle.id||'')))
        throw Error('Winning Bees WAN candidate has no frozen resource bundle.');
    const members=snapshot.jobs.filter(job=>job.resource_bundle?.id===bundle.id)
        .sort((a,b)=>a.resource_bundle.index-b.resource_bundle.index);
    if(!bundle||bundle.index!==1||bundle.size!==parent.frozen_parameters.wan_actors+1||
        members.length!==bundle.size||members[0]?.id!==parent.id||
        members.some((job,i)=>job.resource_bundle.index!==i+1||
            job.resource_bundle.size!==members.length||
            !ID.test(String(job.assigned_machine_id||''))||
            (i>0&&(job.project_id!=='bees_rollout'||
                job.frozen_parameters?.learner_job_id!==parent.id||
                job.frozen_parameters?.slot!==i-1||
                job.frozen_parameters?.lineage_root_id!==
                    (parent.artifact_lineage_root_id||parent.id)||
                ['wan_release_sha256','trainer_sha256','runtime_version',
                    'wan_key_fingerprint'].some(key=>
                        job.frozen_parameters[key]!==parent.frozen_parameters[key]))))||
        new Set(members.map(job=>job.assigned_machine_id)).size!==members.length)
        throw Error('Winning Bees WAN candidate lacks its complete original learner/actor membership.');
    const request={confirm_queue:true,learner:{
        configuration_id:value.configuration_id,expected_revision:value.expected_revision,
        resources:resourceRequest(value.resources),machine_id:parent.assigned_machine_id,
        continuation_of_job_id:parent.id,
    },actors:members.slice(1).map(job=>({
        machine_id:job.assigned_machine_id,resources:resourceRequest(job.resources),
        envs:job.frozen_parameters.envs,device:job.frozen_parameters.device,
        actor_processes:job.frozen_parameters.actor_processes??1,
        ...(job.frozen_parameters.auto_envs===true?{auto_envs:true}:{}),
    }))};
    const released=members.every(job=>
        ['finished','stopped','failed'].includes(job.status)&&job.capacity_released_at&&
        snapshot.reservations.some(lease=>lease.id===job.lease_id&&
            lease.job_id===job.id&&lease.project_id===job.project_id&&
            lease.machine_id===job.assigned_machine_id&&
            lease.issued_by==='experiment-hub'&&lease.status==='released'&&lease.released_at));
    return {request,released};
}
function beesCandidateWanCapacityBlock(snapshot,group,session) {
    if(!group.released)return 'Awaiting verified release of every original Bees WAN actor.';
    const placements=[group.request.learner,...group.request.actors];
    for(const placement of placements) {
        if(!session.machine_ids.includes(placement.machine_id))
            return 'Arm native automation on every winning Bees WAN machine.';
        if(placement.resources.gpu_count>0&&!session.claim_exclusive_gpu)
            return 'Bees WAN winner continuation awaits explicitly opted-in GPU claims.';
        const machine=snapshot.machines.find(item=>item.id===placement.machine_id);
        if(!machine||machine.status!=='connected'||machine.software_update_blocked||
            !machine.native_preflight_passed)
            return 'Awaiting the connected qualified Bees WAN machine '+placement.machine_id+'.';
        if(snapshot.jobs.some(job=>beesWanJob(job)&&
            job.assigned_machine_id===placement.machine_id&&
            (!job.capacity_released_at||!['finished','stopped','failed','cancelled'].includes(job.status))))
            return 'Awaiting release of the fixed Bees WAN broker/actor port on '+placement.machine_id+'.';
        if(!resourcePlacements([machine],snapshot.reservations,
            placement.resources)[0]?.capacity_fits)
            return 'Awaiting Bees WAN continuation capacity on '+placement.machine_id+'.';
    }
    return null;
}
function independentCandidateLineages(snapshot,jobs) {
    const roots=jobs.map(job=>job.artifact_lineage_root_id||job.id);
    if(new Set(roots).size===roots.length)return true;
    const parentId=jobs[0].continuation_of_job_id;
    const source=snapshot.jobs.find(job=>job.id===parentId);
    return Boolean(parentId&&source&&source.status==='finished'&&
        source.capacity_released_at&&source.checkpoint_ready_verified===true&&
        SHA256.test(String(source.checkpoint_model_sha256||''))&&
        jobs.every(job=>job.continuation_of_job_id===parentId&&
            job.expected_parent_model_sha256===source.checkpoint_model_sha256));
}
function comparableCandidate(job) {
    if(!job||!['courier','tinybrains','bees_native'].includes(job.project_id)||
        !['finished','stopped'].includes(job.status)||
        !checkpointContinuationComplete(job)||
        !independentSequenceComplete(job)||
        !SHA256.test(String(job.checkpoint_model_sha256||'')))
        throw Error('Candidate needs a verified, completed native checkpoint and model fingerprint.');
    const {policy,signature}=candidateEvaluationPolicy(job);
    const rules=evaluationRules(policy);
    const sha=job.checkpoint_model_sha256;
    let receipts;
    if(policy.all_of) {
        const proved=job.evaluation_stop_evidence?.all_of;
        const cohort=(job.evaluation_candidates||[])
            .find(c=>c.checkpoint_sha256===sha);
        receipts=Array.isArray(proved)&&
            proved.every(r=>r?.checkpoint_sha256===sha)
            ?proved:rules.map(rule=>cohort?.receipts?.[rule.suite_id]);
    }else {
        const cohort=(job.evaluation_candidates||[])
            .find(c=>c.checkpoint_sha256===sha);
        receipts=[cohort?.receipts?.[policy.suite_id]||(job.evaluation_stop_evidence?.checkpoint_sha256===sha
            ?job.evaluation_stop_evidence
            :job.last_evaluation?.checkpoint_sha256===sha
                ?job.last_evaluation:null)];
    }
    if(receipts.length!==rules.length)
        throw Error('Candidate evaluations do not cover the frozen suite set.');
    const evidence=rules.map((rule,index)=>{
        const receipt=evaluationEvidence(receipts[index],rule,job.dispatch_id);
        if(receipt.checkpoint_sha256!==sha||
            !SHA256.test(String(receipt.suite_sha256||''))||
            receipt.trials<rule.min_trials||
            job.evaluation_suite_definitions?.[rule.suite_id]&&
                job.evaluation_suite_definitions[rule.suite_id]!==receipt.suite_sha256)
            throw Error('Candidate evaluation differs from its resumable checkpoint or frozen suite.');
        // New monitoring-only selection must prove a stable evaluator runtime.
        // Legacy success-gated candidates retain their existing receipt rules.
        if(!job.evaluation_stop&&!SHA256.test(String(receipt.runtime_sha256||'')))
            throw Error('Monitored candidate lacks a verified evaluator runtime fingerprint.');
        return receipt;
    });
    const suites=evidence.map(r=>({
        suite_id:r.suite_id,suite_sha256:r.suite_sha256,
        successes:r.successes,trials:r.trials,
        ...(r.runtime_sha256?{runtime_sha256:r.runtime_sha256}:{}),
    }));
    const score=evidence.reduce((n,r)=>n+r.successes/r.trials,0)/evidence.length;
    return {job_id:job.id,project_id:job.project_id,
        checkpoint_sha256:sha,suites,score,
        policy_signature:signature,
        comparison_signature:JSON.stringify(suites.map(r=>[
            r.suite_id,r.suite_sha256,r.trials,r.runtime_sha256||null,
        ]).sort(([a],[b])=>a.localeCompare(b))),
    };
}

// Shared by planning, capacity claims, automation and native Start.
function predecessorBlock(snapshot,job) {
    if(job.continuation_of_job_id&&job.after_job_id)
        return 'A job cannot both continue a checkpoint and follow an independent predecessor.';
    if(job.continuation_of_job_id) {
        const parent=snapshot.jobs.find(j=>j.id===job.continuation_of_job_id);
        if(job.project_id==='bees_native'&&
            (!SHA256.test(String(parent?.checkpoint_model_sha256||''))||
                job.expected_parent_model_sha256!==parent.checkpoint_model_sha256))
            return 'Bees continuation requires the pinned verified parent model digest.';
        if(!parent||parent.project_id!==job.project_id||
            !checkpointContinuationComplete(parent)||!parent.capacity_released_at||
            !parent.assigned_machine_id||
            (parent.artifact_lineage_root_id||parent.id)!==
                job.artifact_lineage_root_id||
            job.continuation_machine_id!==parent.assigned_machine_id||
            (job.assigned_machine_id&&
                job.assigned_machine_id!==parent.assigned_machine_id))
            return 'Continuation lineage, completed parent, or original machine is not verified.';
    }
    if(job.after_job_id) {
        const parent=snapshot.jobs.find(j=>j.id===job.after_job_id);
        // The release records readiness atomically. A prior lease can later
        // be archived, so do not require the historical lease for each claim.
        if(!independentSequenceComplete(parent)||
            !parent.capacity_released_at||!parent.dispatch_id||
            !parent.execution_updated_at||
            typeof job.predecessor_ready_at!=='string'||
            !Number.isFinite(Date.parse(job.predecessor_ready_at))||
            job.artifact_lineage_root_id!==job.id||
            job.continuation_machine_id)
            return 'Independent predecessor has not completed and released verified native capacity.';
    }
    return null;
}
// Read-only admission check: the trusted machine advertises which
// curriculum fields its installed trainer can actually apply. Compare frozen
// Design values against the same pinned defaults on both stages; training.*
// settings never change the simulation environment.
function courierCurriculumBlock(snapshot,job,machine) {
    if(job.project_id!=='courier'||job.continuation_mode!=='curriculum')
        return null;
    const parent=snapshot.jobs.find(j=>j.id===job.continuation_of_job_id);
    const catalog=machine.design_catalog?.courier;
    if(!parent||!catalog||parent.frozen_parameters?.config_sha256!==
        job.frozen_parameters?.config_sha256)
        return 'Curriculum predecessor or installed Courier environment identity is missing.';
    const fields=catalog.fields.filter(field=>field.section==='environment');
    const defaults=new Map(fields.map(field=>[field.key,field.default]));
    const before=parent.frozen_parameters?.design_overrides||{};
    const after=job.frozen_parameters?.design_overrides||{};
    const selectedKeys=new Set([...Object.keys(before),...Object.keys(after)]
        .filter(key=>!key.startsWith('training.')));
    if([...selectedKeys].some(key=>!defaults.has(key)))
        return 'The installed Courier trainer does not describe every frozen curriculum setting.';
    const allowed=new Set(catalog.curriculum_fields||[]);
    const changes=fields.filter(field=>{
        const old=Object.hasOwn(before,field.key)?before[field.key]:defaults.get(field.key);
        const next=Object.hasOwn(after,field.key)?after[field.key]:defaults.get(field.key);
        return !Object.is(old,next);
    });
    const unsupported=changes.filter(field=>!allowed.has(field.key));
    return unsupported.length
        ?'The assigned Courier trainer cannot apply curriculum changes to: '+
            unsupported.map(field=>field.key).sort().join(', ')+
            '. Update the approved local trainer and restart its agent.'
        :null;
}
// Pure, non-authorizing readiness projection. The dashboard and the actual
// start authorization share one eligibility contract; displaying readiness
// does not claim a reservation or dispatch any native process.
function distributedVersionBlock(snapshot,job) {
    const project=job?.project_id;
    const component=project==='tinybrains'||project==='tinybrains_rollout'
        ?'tinybrains':project==='courier'||project==='courier_lineage'
            ?'courier':null;
    if(!component)return null;
    const release=machine=>snapshot.machine_active_software?.[machine]?.[component];
    const self=release(job.assigned_machine_id);
    // Missing version observations remain conservative unknowns; a known
    // mismatch is never silently admitted as protocol-compatible.
    const parentId=job.frozen_parameters?.learner_job_id;
    if(parentId) {
        const parent=snapshot.jobs.find(item=>item.id===parentId);
        const learner=release(parent?.assigned_machine_id);
        if(self?.version&&learner?.version&&self.version!==learner.version)
            return 'Learner and remote collector have different deployed '+component+
                ' versions; wait for coordinated software activation.';
    }else if((project==='tinybrains'&&job.distributed_rollout_managed===true)||
             (project==='courier'&&job.distributed_courier_managed===true)) {
        const children=snapshot.jobs.filter(child=>
            child.frozen_parameters?.learner_job_id===job.id&&
            child.project_id===(component==='tinybrains'?'tinybrains_rollout':'courier_lineage'));
        if(self?.version&&children.some(child=>{
            const worker=release(child.assigned_machine_id);
            return worker?.version&&worker.version!==self.version;
        }))
            return 'Distributed learner and remote collector software revisions differ.';
    }
    return null;
}
function beesWanRouteMatches(pin,owner) {
    if(!pin||!owner)return false;
    if(pin.wan_forward_managed===true&&pin.wan_target_machine_id!==owner.id)return false;
    if(pin.wan_direct_host) {
        const learner=owner.design_catalog?.bees_native;
        return learner?.wan_tailnet_host===pin.wan_direct_host&&learner.wan_broker_port===pin.wan_direct_port;
    }
    return true;
}
// Frozen bundles describe initial placement, not the lifetime actor population.
function beesActorOwnsCapacity(job) {
    return job.project_id==='bees_rollout'&&job.status!=='cancelled'&&!job.capacity_released_at;
}
// Uncalibrated CPU-only actors on a sufficiently large lease can start
// independent collectors immediately. Keep explicit and measured layouts
// authoritative; the adaptive search still qualifies later changes.
function beesParallelCpuStart(actor,budget) {
    return actor.auto_envs===true&&actor.device==='cpu'&&
        budget.cpus>=16&&budget.ram_mb>=16384&&actor.envs>=4
        ?Math.min(8,Math.floor(budget.cpus/4),Math.floor(actor.envs/2)):1;
}
function beesActorSlots(job) {
    const initial=job.frozen_parameters.actor_processes??1;
    return job.frozen_parameters.auto_envs===true?
        Math.max(initial,Math.min(8,job.resources.cpus)):initial;
}
function beesLiveActorBlock(snapshot,job) {
    const frozen=job.frozen_parameters||{};
    const learner=snapshot.jobs.find(item=>item.id===frozen.learner_job_id);
    const owner=snapshot.machines.find(m=>m.id===learner?.assigned_machine_id);
    const host=snapshot.machines.find(m=>m.id===job.assigned_machine_id);
    if(learner?.project_id!=='bees_native'||learner.status!=='running'||
        !(learner.frozen_parameters?.wan_actors>0)||learner.capacity_released_at||
        !learner.dispatch_id||owner?.status!=='connected'||!supportsJobRuntime(owner,learner)||
        !snapshot.reservations.some(l=>l.id===learner.lease_id&&
            l.job_id===learner.id&&l.machine_id===owner.id&&l.project_id==='bees_native'&&
            l.issued_by==='experiment-hub'&&l.status==='acknowledged'))
        return 'Attach requires an active WAN-enabled learner on its original machine.';
    if(!host||host.id===owner.id||host.status!=='connected'||
        !supportsJobRuntime(host,job)||!beesWanRouteMatches(host.design_catalog?.bees_rollout,owner)||
        frozen.lineage_root_id!==(learner.artifact_lineage_root_id||learner.id)||
        ['wan_release_sha256','trainer_sha256','runtime_version','wan_key_fingerprint']
            .some(key=>frozen[key]!==learner.frozen_parameters[key]))
        return 'Actor must have the running learner’s exact approved release, private route and a distinct connected machine.';
    const others=snapshot.jobs.filter(item=>item.id!==job.id&&beesActorOwnsCapacity(item));
    if(others.some(item=>item.assigned_machine_id===host.id))
        return 'This machine still owns or may own another Bees actor; reconcile its original lease first.';
    const siblings=others.filter(item=>item.frozen_parameters?.learner_job_id===learner.id);
    if(siblings.some(item=>item.frozen_parameters.slot===frozen.slot))
        return 'This learner actor slot is still owned or awaiting verified release.';
    const capacity=learner.frozen_parameters.wan_actor_capacity??
        learner.frozen_parameters.wan_actor_slots??learner.frozen_parameters.wan_actors;
    if(siblings.reduce((sum,item)=>sum+beesActorSlots(item),beesActorSlots(job))>capacity)
        return 'Not enough reserved broker process slots; remove another actor or choose a smaller fixed population.';
    return null;
}
function beesWanGroupBlock(snapshot,job) {
    if(job?.project_id==='bees_rollout'&&job.bees_live_actor===true)
        return beesLiveActorBlock(snapshot,job);
    if(job?.project_id!=='bees_rollout'&&
        !(job?.project_id==='bees_native'&&
            job.frozen_parameters?.wan_actors>0))return null;
    const learner=job.project_id==='bees_native'?job:
        snapshot.jobs.find(item=>item.id===job.frozen_parameters?.learner_job_id);
    const bundle=learner?.resource_bundle;
    const actors=learner?.frozen_parameters?.wan_actors;
    if(learner?.project_id!=='bees_native'||
        !Number.isSafeInteger(actors)||actors<1||actors>64||
        !bundle||bundle.index!==1||bundle.size!==actors+1||
        job.resource_bundle?.id!==bundle.id)
        return 'Bees WAN actors require an exact frozen learner-led resource bundle.';
    const members=snapshot.jobs.filter(item=>
        item.resource_bundle?.id===bundle.id);
    const children=members.filter(item=>item.project_id==='bees_rollout');
    const processSlots=children.reduce((sum,item)=>sum+(item.frozen_parameters?.actor_processes??1),0);
    if(members.length!==actors+1||children.length!==actors||
        processSlots!==(learner.frozen_parameters.wan_actor_slots??actors))
        return 'Bees WAN bundle membership or reserved actor slots differ.';
    if(!['waiting_adapter','start_requested','launch_requested','running'].includes(learner.status)||
        learner.capacity_released_at)
        return 'The frozen Bees learner is no longer available for actor Start.';
    const owners=new Set([learner.assigned_machine_id]);
    for(let slot=0;slot<actors;slot++) {
        const actor=children.find(child=>
            child.frozen_parameters?.slot===slot&&
            child.resource_bundle?.index===slot+2);
        if(!actor||actor.status!=='cancelled'&&owners.has(actor.assigned_machine_id)||
            actor.frozen_parameters?.learner_job_id!==learner.id||
            actor.frozen_parameters?.lineage_root_id!==
                (learner.artifact_lineage_root_id||learner.id)||
            ['wan_release_sha256','trainer_sha256','runtime_version',
                'wan_key_fingerprint'].some(key=>
                    actor.frozen_parameters[key]!==learner.frozen_parameters[key]))
            return 'Bees WAN slot, machine, worker/runtime or broker key differs from the learner.';
        if(actor.status!=='cancelled')owners.add(actor.assigned_machine_id);
        // An optional WAN member must not hold up another member's
        // Start. Verify its live lease and runtime only when starting it.
        if(actor.id!==job.id)continue;
        const host=snapshot.machines.find(m=>m.id===actor.assigned_machine_id);
        if(!beesWanRouteMatches(host?.design_catalog?.bees_rollout,
            snapshot.machines.find(m=>m.id===learner.assigned_machine_id)))
            return 'The actor broker route differs from its assigned learner.';

    }
    return null;
}
function nativeStartReadiness(snapshot, job) {
    const block=reason=>({eligible:false,reason});
    if(job?.distributed_abort_requested_at)
        return block('The distributed group is aborting; no new learner Start is permitted.');
    if(!job||job.status!=='waiting_adapter'||
        job.adapter!=='unconfigured'||['bees','ants'].includes(job.project_id))
        return block('Only queued non-Bees jobs support Hub native starts.');
    const predecessor=predecessorBlock(snapshot,job);
    if(predecessor)return block(predecessor);
    if(!job.lease_id)
        return block('Coordinate machine capacity before requesting Start.');
    const lease=snapshot.reservations.find(l=>l.id===job.lease_id &&
        l.job_id===job.id&&l.project_id===job.project_id &&
        l.machine_id===job.assigned_machine_id&&
        l.issued_by==='experiment-hub'&&l.status==='acknowledged');
    if(!lease||!lease.receipt_fresh)
        return block('A fresh, acknowledged matching machine lease is required.');
    const machine=snapshot.machines.find(m=>m.id===job.assigned_machine_id);
    if(!machine||machine.status!=='connected')
        return block('The assigned machine must have a fresh authenticated heartbeat.');
    if(machine.software_update_blocked)
        return block(softwareActivationBlock(snapshot,machine.id)||
            'Machine software update is activating; wait for version confirmation.');
    if(!['linux','win32'].includes(machine.agent_platform)||
        machine.local_executor_enabled!==true)
        return block('A supported locally installed native executor is required.');
    if(!machine.installed_projects?.includes(job.project_id))
        return block('The assigned machine has no trusted adapter for this project.');
    if(machine.native_preflight_passed!==true)
        return block('The local CPU/RAM supervisor preflight has not passed.');
    const deployed=distributedVersionBlock(snapshot,job);
    if(deployed)return block(deployed);
    if(machine.agent_platform==='linux'&&
        (machine.execution_capabilities?.cgroup_v2_detected!==true||
            !['cpu','memory'].every(c=>
                machine.execution_capabilities?.cgroup_controllers.includes(c))))
        return block('Linux cgroup v2 CPU and memory controllers are unavailable.');
    const activation=machine.design_catalog?.[job.project_id]?.activation_status;
    // An existing claim retains the loaded release. New claims are
    // paused separately so a partially dispatched WAN group is never
    // stranded merely because an operator selected a later build.
    if(['bees_native','bees_rollout'].includes(job.project_id)&&
        !job.lease_id&&activation&&activation!=='active')
        return block('Selected Unity release awaits activation; inspect Machines.');
    if(!supportsJobRuntime(machine,job))
        return block('The assigned native worker does not approve this job\'s frozen simulation/runtime identity.');
    if(!supportsDesign(machine.design_catalog,job.project_id,job.frozen_parameters))
        return block('The assigned worker has not approved this exact Design configuration.');
    const beesGroup=beesWanGroupBlock(snapshot,job);
    if(beesGroup)return block(beesGroup);
    const curriculum=courierCurriculumBlock(snapshot,job,machine);
    if(curriculum)return block(curriculum);
    if(!distributedRolloutHost(snapshot,job,machine))
        return block('The remote collector is not assigned to an active learner and its pinned physical endpoint.');
    if(!courierLineageHost(snapshot,job,machine))
        return block('The Courier remote lineage is not assigned to its pinned learner, slot and private endpoint.');
    if(job.project_id==='courier'&&job.frozen_parameters?.remote_lineages===true) {
        const {endpoints,shards}=courierPlanFor(job,machine);
        const key=machine.courier_remote_key_fingerprint;
        const workers=snapshot.jobs.filter(worker=>
            worker.project_id==='courier_lineage'&&
            worker.frozen_parameters?.learner_job_id===job.id&&
            worker.status!=='cancelled');
        if(!Array.isArray(endpoints)||!endpoints.length||endpoints.length>16||
            !Array.isArray(shards)||shards.length!==endpoints.length||
            !SHA256.test(String(key||''))||
            workers.length!==endpoints.length)
            return block('The Courier learner needs its exact locally pinned remote PPO population.');
        if(!courierGroupMachinesValid(snapshot,job,workers))
            return block('Courier collectors need their approved slot endpoints and disjoint native machine GPU leases.');
        const first=courierFirstSlot(job,endpoints.length);
        if(first===null)
            return block('Courier remote PPO workers require a compatible frozen learner.');
        for(let index=0;index<endpoints.length;index++) {
            const endpoint=endpoints[index];
            const slot=first+index;
            const worker=workers.find(item=>item.frozen_parameters?.slot===slot);
            if(!worker||worker.status!=='running'||
                worker.live_execution?.state!=='running'||
                worker.live_execution?.dispatch_id!==worker.dispatch_id||
                !worker.dispatch_id||worker.capacity_released_at||
                !worker.assigned_machine_id)
                return block('Every Courier PPO lineage needs an independently running Hub worker.');
            const host=snapshot.machines.find(item=>item.id===worker.assigned_machine_id);
            const owned=snapshot.reservations.find(lease=>
                lease.id===worker.lease_id&&lease.job_id===worker.id&&
                lease.project_id==='courier_lineage'&&
                lease.machine_id===worker.assigned_machine_id&&
                lease.issued_by==='experiment-hub'&&
                lease.status==='acknowledged'&&lease.receipt_fresh===true);
            if(!host||host.status!=='connected'||
                !host.local_executor_enabled||!host.native_preflight_passed||
                !host.installed_projects?.includes('courier_lineage')||
                courierWorkerListener(host,worker)?.endpoint!==endpoint||
                host.courier_lineage_key_fingerprint!==key||
                courierWorkerListener(host,worker)?.max_shards!==shards[index]||
                !owned||!courierLineageHost(snapshot,worker,host)||nativeResourceBlock(worker,owned)||
                gpuStartBlock(worker,owned,host))
                return block('Courier PPO remote endpoint, identity, GPU proof or fresh independent lease differs from its learner.');
        }
    }
    if(job.project_id==='tinybrains'&&job.frozen_parameters?.remote_rollouts===true) {
        const expectedEndpoints=rolloutEndpointsFor(job,machine);
        const count=expectedEndpoints?.length;
        const keyFingerprint=machine.tinybrains_remote_key_fingerprint;
        if(!Number.isSafeInteger(count)||count<1||count>8||
            !Array.isArray(expectedEndpoints)||expectedEndpoints.length!==count||
            expectedEndpoints.some(endpoint=>!rolloutEndpoint(endpoint))||
            new Set(expectedEndpoints).size!==count||
            !SHA256.test(String(keyFingerprint||'')))
            return block('The learner has no complete, locally pinned remote collector identities.');
        const workers=snapshot.jobs.filter(worker=>
            worker.project_id==='tinybrains_rollout'&&
            worker.frozen_parameters?.learner_job_id===job.id&&
            worker.status!=='cancelled');
        if(workers.length!==count)
            return block('The learner requires exactly '+count+' separately reserved remote collector jobs.');
        const hosts=new Set([machine.id]);
        const matchedEndpoints=new Set();
        for(const worker of workers) {
            // A persisted "running" status is not proof the service is still
            // present. Require a recent authenticated owner observation too.
            if(worker.status!=='running'||worker.live_execution?.state!=='running'||
                worker.live_execution.dispatch_id!==worker.dispatch_id||
                worker.capacity_released_at||
                !worker.dispatch_id||![0,1].includes(worker.resources?.gpu_count)||
                (worker.resources.gpu_count===1&&
                    !['exclusive','shared'].includes(worker.resources.gpu_mode)))
                return block('Every remote collector must be running under its own active Hub job.');
            if(!worker.assigned_machine_id||hosts.has(worker.assigned_machine_id))
                return block('Every remote collector requires a distinct worker machine.');
            hosts.add(worker.assigned_machine_id);
            const host=snapshot.machines.find(m=>m.id===worker.assigned_machine_id);
            const owned=snapshot.reservations.find(l=>
                l.id===worker.lease_id&&l.job_id===worker.id&&
                l.project_id==='tinybrains_rollout'&&
                l.machine_id===worker.assigned_machine_id&&
                l.issued_by==='experiment-hub'&&
                l.status==='acknowledged'&&l.receipt_fresh===true);
            if(!host||host.status!=='connected'||host.local_executor_enabled!==true||
                host.native_preflight_passed!==true||
                !host.installed_projects?.includes('tinybrains_rollout')||!owned||
                nativeResourceBlock(worker,owned)||
                gpuStartBlock(worker,owned,host))
                return block('The remote collector has lost its authenticated host or CPU/RAM ownership.');
            const endpoint=tinybrainsWorkerListener(host,worker)?.endpoint;
            if(!distributedRolloutHost(snapshot,worker,host)||
                !expectedEndpoints.includes(endpoint)||
                matchedEndpoints.has(endpoint)||
                host.tinybrains_rollout_key_fingerprint!==keyFingerprint)
                return block('Remote collector endpoint or key identity differs from the learner\'s pinned worker set.');
            matchedEndpoints.add(endpoint);
        }
    }
    if(!supportsEvaluation(machine.evaluation_suites,job))
        return block('The assigned adapter does not advertise all required evaluation suites.');
    const r=job.resources;
    if(!r||r.ram_mb<128)
        return block('Native Start requires at least 128 MiB RAM.');
    // Recovered jobs and leases must meet the original resource contract,
    // not just the CPU-only shortcut in the native readiness projection.
    const resourceBlock=nativeResourceBlock(job,lease);
    if(resourceBlock)return block(resourceBlock);
    const gpuBlock=gpuStartBlock(job,lease,machine);
    if(gpuBlock)return block(gpuBlock);
    if(r.cpus>machine.reported_cpus||r.ram_mb>machine.reported_ram_mb)
        return block('Requested CPU/RAM exceeds the machine\'s fresh reported capacity.');
    const bound=lease.gpu_bindings?.[0];
    const device=bound?machine.observed_gpus?.find(g=>
        g.pci_address===bound.pci_address):null;
    const headroom=startHeadroom(r,machine.reported_available_ram_mb,device);
    if(headroom)return block(headroom);
    return {eligible:true,reason:r.gpu_count
        ?machine.agent_platform==='win32'
            ?r.gpu_mode==='shared'
                ?'Eligible for cooperative shared CUDA Start: PyTorch allocator VRAM ceiling; GPU compute share is advisory.'
                :'Eligible for explicit cooperative CUDA Start; Windows cannot isolate GPU access.'
            :r.gpu_mode==='shared'
                ?'Eligible for cooperative ROCm Start: PyTorch allocator VRAM ceiling; GPU compute budget is advisory.'
                :'Eligible for explicit exclusive GPU Start with in-service verification.'
        :'Eligible for explicit CPU-only native Start authorization.'};
}
// Match the operator's cross-project FIFO fairness in both the read-only
// preview and the actual advisory claim pass.
function fairPending(jobs,lastProjectId=null) {
    const buckets=new Map();
    for(const job of jobs) {
        if(!buckets.has(job.project_id))buckets.set(job.project_id,[]);
        buckets.get(job.project_id).push(job);
    }
    // The read-only preview and manual allocation retain their stable order.
    // A one-transition automation tick resumes after the previously served
    // project instead of resetting its priority on every invocation.
    const rotated=[...buckets];
    const after=rotated.findIndex(([id])=>id===lastProjectId);
    if(after>=0)rotated.push(...rotated.splice(0,after+1));
    const ordered=[];
    while(rotated.some(([,bucket])=>bucket.length)) {
        for(const [,bucket] of rotated) {
            if(bucket.length)ordered.push(bucket.shift());
        }
    }
    return ordered;
}
// Read-only pipeline diagnosis, never an execution authorization.
function waitingStageReason(job,byId) {
    const visited=new Set([job.id]);
    let dependent=job;
    for(let depth=1;depth<=1000;depth++) {
        const parentId=dependent.continuation_of_job_id||dependent.after_job_id;
        const parent=byId.get(parentId);
        if(!parent||visited.has(parentId))
            return {status:'broken_lineage',depth,
                reason:'Prequeued stage has missing or cyclic predecessor lineage; operator review required.'};
        visited.add(parentId);
        if(parent.status==='waiting_predecessor') {
            dependent=parent;
            continue;
        }
        const label=parent.configuration_name||parent.id.slice(-8);
        let status,explanation;
        if(parent.status==='waiting_adapter') {
            status='queued';explanation='has not started';
        }else if(['start_requested','launch_requested'].includes(parent.status)) {
            status='starting';explanation='is starting';
        }else if(parent.status==='running') {
            status='running';explanation='is still running';
        }else if(parent.status==='stop_requested') {
            status='stopping';explanation='has a pending Stop request; automatic advancement is blocked';
        }else if(parent.status==='finished'&&dependent.continuation_of_job_id&&
            !checkpointContinuationComplete(parent)) {
            status='needs_review';
            explanation='finished without a verified resumable checkpoint; checkpoint continuation is blocked';
        }else if(parent.status==='finished'&&!parent.capacity_released_at) {
            status='release_pending';explanation='finished; capacity release is required';
        }else if(parent.status==='stopped') {
            if(dependent.after_job_id) {
                if(independentSequenceComplete(parent)&&!parent.capacity_released_at) {
                    status='release_pending';
                    explanation='met its evaluation stop target; verified capacity release is required';
                }else {
                    status='needs_review';
                    explanation='stopped without an eligible released evaluation result; dependent jobs remain blocked';
                }
            }else if(independentSequenceComplete(parent)&&
                checkpointContinuationComplete(parent)&&
                !parent.capacity_released_at) {
                status='release_pending';
                explanation='met the independent evaluation target with a verified resumable checkpoint; capacity release is required to unlock the prequeued next stage';
            }else {
                status='needs_review';
                explanation=checkpointContinuationComplete(parent)
                    ?'saved a checkpoint on Stop without an accepted evaluation advancement result'
                    :'stopped without a verified resumable checkpoint';
            }
        }else {
            status='needs_review';explanation=
                'is '+parent.status+'; pipeline will not auto-advance without operator review';
        }
        return {status,depth,blocked_by_job_id:parent.id,
            blocked_by_status:parent.status,
            reason:'Stage '+label+' '+explanation+'.'};
    }
    return {status:'broken_lineage',depth:1000,
        reason:'Prequeued pipeline depth exceeds the job-history bound; operator review required.'};
}
// A remote collector has one physical endpoint approved by the learner's
// machine-local adapter. CPU capacity alone cannot authorize another host:
// a wrong claim would strand the learner and could launch an unrelated service.
function rolloutEndpointsFor(job,machine) {
    return approvedEndpointSubset(machine?.tinybrains_remote_rollout_endpoints,
        job.frozen_parameters?.rollout_endpoints);
}
function courierFirstSlot(job,count) {
    if(job?.frozen_parameters?.shared_policy===true)return 0;
    const total=job?.frozen_parameters?.workers;
    return Number.isSafeInteger(total)&&total>count&&total<=64?total-count:null;
}

function courierPlanFor(job,machine) {
    const advertised=machine?.courier_remote_lineage_endpoints;
    const ceilings=machine?.courier_remote_max_shards;
    const frozen=job?.frozen_parameters?.remote_lineage_plan;
    if(!Array.isArray(advertised)||!advertised.length||
        !Array.isArray(ceilings)||advertised.length!==ceilings.length||
        (frozen!==undefined&&machine.courier_lineage_subset!==true))return {};
    const plan=approvedCourierLineages(advertised.map((endpoint,index)=>
        ({endpoint,maxShards:ceilings[index]})),frozen);
    if(job?.frozen_parameters?.shared_policy===true) {
        const cpus=job.frozen_parameters.shared_policy_cpus;
        if(!plan||!frozen||!(machine.courier_shared_policy_maps>=plan.length)||
            !Array.isArray(cpus)||cpus.length!==plan.length||
            cpus.some(cpu=>!Number.isSafeInteger(cpu)||cpu<1||cpu>256))return {};
    }
    return plan?{endpoints:plan.map(item=>item.endpoint),
        shards:plan.map(item=>item.maxShards),plan}:{};
}

// Preserve each native service's frozen PPO slot-to-listener mapping.
function courierWorkerSlot(machine,slot) {
    if(!machine||!Number.isSafeInteger(slot)||slot<0||slot>63)return null;
    const slots=machine.courier_lineage_slots;
    if(Array.isArray(slots)&&slots.length)
        return slots.find(item=>item.slot===slot)||null;
    return machine.courier_lineage_endpoint
        ?{slot,endpoint:machine.courier_lineage_endpoint,
            max_shards:machine.courier_lineage_max_shards}:null;
}
// PPO's recurrent worker slot is independent of the native port index.
// Previously frozen jobs without a distinct listener slot retain parity.
function courierWorkerListener(machine,job) {
    if(job?.frozen_parameters?.listener_slot!==undefined&&
        !machine?.courier_lineage_slots?.length)return null;
    return courierWorkerSlot(machine,
        job?.frozen_parameters?.listener_slot??job?.frozen_parameters?.slot);
}
// Active native owners must retain the endpoint frozen into their learner's
// plan. A changed/unknown advertisement is not permission to claim a free
// port: the old service might still be listening there after agent recovery.
function courierEndpointOccupied(snapshot,machine,endpoint,exceptJobId=null) {
    if(!machine||!endpoint)return true;
    return snapshot.jobs.some(job=>{
        if(job.id===exceptJobId||job.project_id!=='courier_lineage'||
            job.assigned_machine_id!==machine.id||
            ['cancelled','finished','stopped'].includes(job.status))return false;
        // Failed native jobs retain endpoint ownership until the operator
        // releases the verified terminal lease. A released failure must
        // not permanently strand an otherwise reusable private listener.
        if(job.status==='failed'&&job.capacity_released_at&&
            snapshot.reservations?.some(lease=>lease.id===job.lease_id&&
                lease.job_id===job.id&&lease.machine_id===machine.id&&
                lease.status==='released'&&lease.released_at))return false;
        const learner=snapshot.jobs.find(parent=>
            parent.id===job.frozen_parameters?.learner_job_id&&
            parent.project_id==='courier');
        const plan=learner?.frozen_parameters?.remote_lineage_plan;
        const first=Array.isArray(plan)?courierFirstSlot(learner,plan.length):null;
        const index=first===null?null:job.frozen_parameters?.slot-first;
        const frozen=Number.isSafeInteger(index)&&index>=0&&
            index<plan.length?plan[index]?.endpoint:null;
        const advertised=courierWorkerListener(machine,job)?.endpoint;
        // Legacy groups without a durable endpoint plan, or a changed
        // listener mapping, own uncertain native state on the entire host.
        if(!frozen||!advertised||advertised!==frozen)return true;
        return frozen===endpoint;
    });
}
function selectDistributedMachines(machines,learner,selections,approved,capability,endpointField,
    allowLearnerMachine=false) {
    const byMachine=selections.some(worker=>object(worker)&&Object.hasOwn(worker,'machine_id'));
    if(!byMachine)return {byMachine,endpoints:approved,selections};
    if(learner?.[capability]!==true||selections.some(worker=>!object(worker)||
        typeof worker.machine_id!=='string'||!ID.test(worker.machine_id)||
        (!allowLearnerMachine&&worker.machine_id===learner.id)))
        throw Error('Choose an approved remote machine for each resource budget.');
    const byEndpoint=new Map(selections.map(selection=>[
        machines.find(host=>host.id===selection.machine_id)?.[endpointField],selection,
    ]));
    const endpoints=Array.isArray(approved)?approved.filter(endpoint=>byEndpoint.has(endpoint)):[];
    if(!endpoints.length||endpoints.length!==selections.length)
        throw Error('Every selected machine must have a distinct approved remote endpoint.');
    return {byMachine,endpoints,selections:endpoints.map(endpoint=>byEndpoint.get(endpoint))};
}

function readySidecar(host,project,budget) {
    return host.status==='connected'&&host.installed_projects?.includes(project)&&
        host.local_executor_enabled===true&&host.native_preflight_passed===true&&
        (host.agent_platform==='win32'||host.agent_platform==='linux'&&
            host.execution_capabilities?.cgroup_v2_detected===true&&
            ['cpu','memory'].every(c=>host.execution_capabilities.cgroup_controllers?.includes(c)))&&
        (!budget.gpu_count||host.gpu_projects?.includes(project)&&(
            budget.gpu_mode==='shared'
                ?project==='tinybrains_rollout'&&host.agent_platform==='win32'&&
                    host.gpu_inventory_source==='nvidia-smi-v1'&&
                    host.gpu_shared_projects?.includes(project)
                :host.agent_platform==='win32'&&host.gpu_inventory_source==='nvidia-smi-v1'||
                    host.agent_platform==='linux'&&host.gpu_inventory_source==='amdgpu-sysfs-v1'&&
                        linuxGpuQualificationSupported(host,budget.gpu_count)));
}

function sidecarBudget(selection,threadOverride=false) {
    const keys=threadOverride?['resources','machine_id','threads','endpoint']:
        ['resources','machine_id','endpoint'];
    if(!object(selection)||Object.keys(selection).some(key=>!keys.includes(key))||
        (selection.endpoint!==undefined&&!rolloutEndpoint(selection.endpoint)))
        throw Error('Each remote worker needs a CPU/RAM budget and optionally an approved endpoint and GPU.');
    const budget=resourceRequest(selection.resources);
    // Only TinyBrains collectors (the thread-override form) currently
    // support cooperative Windows CUDA shares. Courier stays exclusive.
    if(budget.gpu_count>1||budget.gpu_count===1&&
        !(budget.gpu_mode==='exclusive'||threadOverride&&budget.gpu_mode==='shared'))
        throw Error('A remote worker may use CPU only or one approved GPU; sharing requires a qualified TinyBrains CUDA collector.');
    return budget;
}

function rolloutThreads(selection,budget,host) {
    const threads=selection.threads??Math.min(budget.cpus,host.tinybrains_rollout_thread_limit);
    return Number.isSafeInteger(threads)&&threads>=1&&threads<=budget.cpus&&
        threads<=host.tinybrains_rollout_thread_limit?threads:null;
}

function matchDistributedBudgets(snapshot,orderedHosts,selections,lookup) {
    const candidates=selections.map((selection,index)=>{
        const {budget,eligible}=lookup(selection);
        const placements=orderedHosts.flatMap(host=>{
            const matches=eligible(host);
            return matches.length===1&&matches[0].id===host.id
                ?resourcePlacements([host],snapshot.reservations,budget)
                :[];
        }).filter(p=>p.capacity_fits).sort((a,b)=>
            Number(Boolean(a.observed_headroom_block))-Number(Boolean(b.observed_headroom_block))||
            observedLoadPreference(a,b,budget)||
            a.machine_id.localeCompare(b.machine_id));
        return {index,hosts:placements.map(p=>p.machine_id)};
    });
    const owners=new Map();
    function assign(item,seen) {
        const vacant=item.hosts.find(host=>!seen.has(host)&&!owners.has(host));
        if(vacant) {
            owners.set(vacant,item);
            return true;
        }
        for(const host of item.hosts) {
            if(seen.has(host))continue;
            seen.add(host);
            const prior=owners.get(host);
            if(!assign(prior,seen))continue;
            owners.set(host,item);
            return true;
        }
        return false;
    }
    // Reassign earlier matches when necessary to fit the entire fixed
    // budget set. No resources are claimed while searching.
    candidates.sort((a,b)=>a.hosts.length-b.hosts.length||a.index-b.index);
    if(candidates.some(item=>!assign(item,new Set())))
        throw Error('The selected machines cannot fit all remote worker budgets.');
    return orderedHosts.map(host=>({...selections[owners.get(host.id).index],machine_id:host.id}));
}

function selectDistributedBudgets(snapshot,learner,selections,approved,capability,endpointField,
    machineIds,limit,lookup,allowLearnerMachine=false) {
    if(machineIds===undefined)
        return selectDistributedMachines(
            snapshot.machines,learner,selections,approved,capability,endpointField);
    if(!Array.isArray(machineIds)||machineIds.length!==selections.length||
        !machineIds.length||machineIds.length>limit||
        new Set(machineIds).size!==machineIds.length||
        selections.some(item=>!object(item)||Object.hasOwn(item,'machine_id')))
        throw Error('Select one distinct remote machine per unassigned budget.');
    const {endpoints,selections:ordered}=selectDistributedMachines(snapshot.machines,learner,
        machineIds.map(machine_id=>({machine_id})),approved,capability,endpointField,
        allowLearnerMachine);
    const hosts=new Map(snapshot.machines.map(host=>[host.id,host]));
    return {byMachine:true,endpoints,selections:matchDistributedBudgets(
        snapshot,ordered.map(item=>hosts.get(item.machine_id)),selections,lookup)};
}

// One enrolled machine may own several fixed TinyBrains collector ports.
// The job selects a machine-local listener ordinal; the endpoint is still
// independently frozen into its learner's authenticated rollout plan.
function tinybrainsWorkerListener(machine,job) {
    if(!machine)return null;
    const slot=job?.frozen_parameters?.listener_slot;
    if(slot!==undefined)
        return machine.tinybrains_rollout_slots?.find(item=>item.slot===slot)||null;
    return machine.tinybrains_rollout_endpoint
        ?{endpoint:machine.tinybrains_rollout_endpoint,slot:null}:null;
}
function tinybrainsEndpointOccupied(snapshot,machine,endpoint,exceptJobId=null) {
    if(!machine||!endpoint)return true;
    return snapshot.jobs.some(job=>{
        if(job.id===exceptJobId||job.project_id!=='tinybrains_rollout'||
            job.assigned_machine_id!==machine.id||
            ['cancelled','finished','stopped'].includes(job.status))return false;
        if(job.status==='failed'&&job.capacity_released_at&&
            snapshot.reservations?.some(lease=>lease.id===job.lease_id&&
                lease.job_id===job.id&&lease.machine_id===machine.id&&
                lease.status==='released'&&lease.released_at))return false;
        const parent=snapshot.jobs.find(item=>item.id===job.frozen_parameters?.learner_job_id);
        const parentHost=snapshot.machines.find(item=>item.id===parent?.assigned_machine_id);
        if(!parent||!parentHost)return true;
        const approved=rolloutEndpointsFor(parent,parentHost);
        const pinned=job.rollout_endpoint||
            (approved?.includes(machine.tinybrains_rollout_endpoint)
                ?machine.tinybrains_rollout_endpoint:null);
        const installed=tinybrainsWorkerListener(machine,job)?.endpoint;
        // Unknown previous ownership blocks every port: it may still be
        // listening after agent replacement or an interrupted Stop.
        if(!pinned||!installed||pinned!==installed)return true;
        return pinned===endpoint;
    });
}
function distributedRolloutHost(snapshot,job,machine) {
    if(job.project_id!=='tinybrains_rollout')return true;
    const parent=snapshot.jobs.find(j=>j.id===job.frozen_parameters?.learner_job_id);
    if(!parent||parent.project_id!=='tinybrains'||
        parent.distributed_abort_requested_at||
        parent.frozen_parameters?.remote_rollouts!==true||
        !['waiting_adapter','start_requested','launch_requested','running'].includes(parent.status)||
        !parent.assigned_machine_id||!machine||
        machine.id===parent.assigned_machine_id||
        machine.status!=='connected'||
        !machine.installed_projects?.includes('tinybrains_rollout'))return false;
    const learner=snapshot.machines.find(m=>m.id===parent.assigned_machine_id);
    const selected=tinybrainsWorkerListener(machine,job)?.endpoint;
    if(!learner||learner.status!=='connected'||!selected||
        !rolloutEndpointsFor(parent,learner)?.includes(selected)||
        (job.rollout_endpoint!==undefined&&
            job.rollout_endpoint!==selected)||
        learner.tinybrains_remote_key_fingerprint!==machine.tinybrains_rollout_key_fingerprint)
        return false;
    if(!Number.isSafeInteger(machine.tinybrains_rollout_thread_limit)||
        machine.tinybrains_rollout_thread_limit<1||
        (job.frozen_parameters?.threads!==undefined&&
            (!Number.isSafeInteger(job.frozen_parameters.threads)||
                job.frozen_parameters.threads<1||
                job.frozen_parameters.threads>machine.tinybrains_rollout_thread_limit||
                job.frozen_parameters.threads>job.resources?.cpus)))return false;
    if(snapshot.jobs.some(other=>other.id!==job.id&&
        other.project_id==='tinybrains_rollout'&&
        other.status!=='cancelled'&&
        other.frozen_parameters?.learner_job_id===parent.id&&
        other.assigned_machine_id===machine.id))return false;
    return !tinybrainsEndpointOccupied(snapshot,machine,selected,job.id);
}
// The same native Start gate is used for individual remote-lineage worker
// claims, so a generic job cannot start a service for an unrelated learner.
// The coordinator, not the job payload, pins the original endpoint and slot.
// The existing shared PPO learner has one optimizer; a separately leased
// collector can run on another GPU in the SAME native machine/agent. This
// is never permission to share a device: both native jobs must own distinct
// exclusive physical GPU IDs, and the ordinary CPU/RAM reservation and
// native Start checks continue to enforce their budgets.
function colocatedCourierCollector(snapshot,learner,worker) {
    if(learner?.project_id!=='courier'||
        learner.frozen_parameters?.shared_policy!==true||
        worker?.project_id!=='courier_lineage'||
        worker.frozen_parameters?.shared_policy!==true||
        !learner.assigned_machine_id||
        (worker.assigned_machine_id&&
            learner.assigned_machine_id!==worker.assigned_machine_id))
        return false;
    const reservations=snapshot.reservations||[];
    const chosen=job=>reservations.find(lease=>
        lease.id===job.lease_id&&lease.job_id===job.id&&
        lease.project_id===job.project_id&&
        lease.machine_id===job.assigned_machine_id&&
        lease.issued_by==='experiment-hub'&&
        ['offered','acknowledged'].includes(lease.status));
    const a=chosen(learner),b=chosen(worker);
    // The initial claim is checked BEFORE the collector lease is offered.
    // Admit only its immutable exclusive-GPU budget provisionally; offerIn
    // then picks a spare physical GPU under the same fixed resource ledger.
    // Every actual Start/recovery checks BOTH completed, disjoint leases.
    if(!worker.lease_id&&!worker.assigned_machine_id)
        return Boolean(a&&a.resources?.gpu_count===1&&
            a.resources.gpu_mode==='exclusive'&&
            worker.resources?.gpu_count===1&&
            worker.resources.gpu_mode==='exclusive');
    return Boolean(a&&b&&a.id!==b.id&&
        a.resources?.gpu_mode==='exclusive'&&
        b.resources?.gpu_mode==='exclusive'&&
        a.resources.gpu_count===1&&b.resources.gpu_count===1&&
        Array.isArray(a.resources.gpus)&&a.resources.gpus.length===1&&
        Array.isArray(b.resources.gpus)&&b.resources.gpus.length===1&&
        a.resources.gpus[0]!==b.resources.gpus[0]);
}
// A learner may share its host with multiple independent native collectors,
// provided each owns a distinct approved listener and a distinct exclusive
// physical GPU. Remote hosts remain unique. The ordinary lease ledger still
// accounts for all CPU, RAM and GPU reservations on the shared machine.
function courierGroupMachinesValid(snapshot,learner,workers) {
    const perHost=new Map(),localEndpoints=new Set(),localGpus=new Set();
    const parent=snapshot.machines.find(host=>host.id===learner.assigned_machine_id);
    const {endpoints,shards}=courierPlanFor(learner,parent);
    const first=courierFirstSlot(learner,workers.length);
    if(!Array.isArray(endpoints)||endpoints.length!==workers.length||
        first===null)return false;
    for(const worker of workers) {
        const id=worker.assigned_machine_id;
        const machine=snapshot.machines.find(host=>host.id===id);
        const index=worker.frozen_parameters?.slot-first;
        const slot=courierWorkerListener(machine,worker);
        if(!id||!slot||!Number.isSafeInteger(index)||index<0||
            index>=endpoints.length||slot.endpoint!==endpoints[index]||
            slot.max_shards!==shards[index])return false;
        const lease=(snapshot.reservations||[]).find(item=>
            item.id===worker.lease_id&&item.job_id===worker.id&&
            item.machine_id===id&&item.project_id==='courier_lineage'&&
            item.issued_by==='experiment-hub'&&
            ['offered','acknowledged'].includes(item.status));
        if(!lease)return false;
        if(!perHost.has(id))perHost.set(id,[]);
        perHost.get(id).push({worker,lease,machine,slot});
        if(id===learner.assigned_machine_id) {
            if(!colocatedCourierCollector(snapshot,learner,worker)||
                localEndpoints.has(slot.endpoint))return false;
            const gpu=lease.resources?.gpus?.[0];
            if(!gpu||localGpus.has(gpu))return false;
            localGpus.add(gpu);
            localEndpoints.add(slot.endpoint);
        }
    }
    for(const [id,members] of perHost) {
        if(id===learner.assigned_machine_id||members.length===1)continue;
        // Several native collectors may occupy a remote multi-GPU machine
        // only when every PPO slot has its own approved listener and
        // separately frozen exclusive physical GPU. One ordinary CPU-only
        // remote collector per host retains the original behavior.
        const machine=members[0].machine;
        if(learner.frozen_parameters?.shared_policy!==true||
            !Array.isArray(machine?.courier_lineage_slots)||
            machine.courier_lineage_slots.length<members.length||
            members.some(({worker,lease,slot})=>
                worker.frozen_parameters?.shared_policy!==true||
                machine.courier_lineage_slots.every(item=>
                    item.slot!==slot.slot||item.endpoint!==slot.endpoint)||
                lease.resources?.gpu_mode!=='exclusive'||
                lease.resources?.gpu_count!==1||
                lease.resources?.gpus?.length!==1)||
            new Set(members.map(({lease})=>lease.resources.gpus[0])).size!==members.length)
            return false;
    }
    return true;
}
function courierLineageHost(snapshot,job,machine) {
    if(job.project_id!=='courier_lineage')return true;
    const learner=snapshot.jobs.find(item=>
        item.id===job.frozen_parameters?.learner_job_id);
    if(!learner||learner.project_id!=='courier'||
        learner.frozen_parameters?.remote_lineages!==true||
        learner.distributed_abort_requested_at||
        !['waiting_adapter','start_requested','launch_requested','running'].includes(learner.status)||
        !learner.assigned_machine_id||!machine||
        (machine.id===learner.assigned_machine_id&&
            !colocatedCourierCollector(snapshot,learner,job))||
        machine.status!=='connected'||
        !machine.installed_projects?.includes('courier_lineage'))
        return false;
    const parent=snapshot.machines.find(host=>host.id===learner.assigned_machine_id);
    const {endpoints,shards}=courierPlanFor(learner,parent);
    if(!parent||parent.status!=='connected'||!Array.isArray(endpoints)||
        !endpoints.length||endpoints.length>16||
        !SHA256.test(String(parent.courier_remote_key_fingerprint||''))||
        machine.courier_lineage_key_fingerprint!==parent.courier_remote_key_fingerprint)
        return false;
    const slot=courierWorkerListener(machine,job);
    const index=endpoints.indexOf(slot?.endpoint);
    const first=courierFirstSlot(learner,endpoints.length);
    const shared=learner.frozen_parameters.shared_policy===true;
    if(index<0||first===null||job.frozen_parameters?.slot!==first+index||
        (job.frozen_parameters?.shared_policy===true)!==shared||
        (shared&&(machine.courier_shared_policy_collector!==true||
            job.resources?.cpus!==learner.frozen_parameters.shared_policy_cpus[index]))||
        shards[index]!==slot?.max_shards)
        return false;
    return !courierEndpointOccupied(snapshot,machine,slot.endpoint,job.id)&&
        !snapshot.jobs.some(other=>other.id!==job.id&&
            other.project_id==='courier_lineage'&&
            !['cancelled','finished','stopped'].includes(other.status)&&
            other.frozen_parameters?.learner_job_id===learner.id&&
            other.frozen_parameters?.slot===job.frozen_parameters.slot);
}
function allocationBlockReason(machines,job,preferredMachineId=null) {
    const candidates=preferredMachineId
        ?machines.filter(machine=>machine.id===preferredMachineId):machines;
    if(!candidates.length)
        return preferredMachineId?'The selected worker is offline or unavailable.'
            :'No worker is connected.';
    if(job.project_id==='bees_native') {
        const current=candidates.filter(machine=>!machine.software_update_blocked);
        if(!current.length)return 'Connected workers are awaiting software activation.';
        const adapters=current.filter(machine=>machine.agent_platform==='linux'&&
            machine.installed_projects?.includes('bees_native'));
        if(!adapters.length)return 'No connected Linux worker advertises the Bees learner adapter.';
        const compatible=adapters.filter(machine=>supportsJobRuntime(machine,job));
        if(!compatible.length) {
            const frozen=job.frozen_parameters||{};
            return adapters.map(machine=>{
                const pinned=machine.design_catalog?.bees_native||{};
                const mismatches=['worker_sha256','worker_payload_sha256','trainer_sha256','runtime_version']
                    .filter(key=>!frozen[key]||pinned[key]!==frozen[key]);
                if(pinned.activation_status&&pinned.activation_status!=='active')
                    mismatches.push('release activation '+pinned.activation_status);
                if(!beesTrainerSettings.supports(pinned,frozen.hyperparameters||{}))
                    mismatches.push('trainer protocol or hyperparameters');
                if((frozen.wan_actors||0)>0)for(const key of ['wan_release_sha256','wan_key_fingerprint'])
                    if(!frozen[key]||pinned[key]!==frozen[key])mismatches.push(key);
                const details=mismatches.includes('runtime_version')
                    ?' (job '+String(frozen.runtime_version||'missing').slice(0,12)+
                        ', worker '+String(pinned.runtime_version||'missing').slice(0,12)+')'
                    :'';
                return machine.id+': incompatible '+(mismatches.join(', ')||'frozen runtime')+details;
            }).join('; ');
        }
        const evaluated=compatible.filter(machine=>supportsEvaluation(machine.evaluation_suites,job));
        if(!evaluated.length)return 'No compatible Bees worker advertises all required evaluation suites.';
        if(!evaluated.some(machine=>supportsDesign(machine.design_catalog,job.project_id,job.frozen_parameters)))
            return 'No compatible Bees worker approves the frozen Design overrides.';
    }
    if(job.project_id==='tinybrains'&&
        !candidates.some(machine=>supportsTinyBrainsProfile(machine,job)))
        return 'No eligible worker approves this TinyBrains profile, GPU mode, checkpoint import and update count.';
    // An incompatible frozen Design contract is not a lack of CPU/RAM.
    // Make the failed capability gate visible without weakening admission.
    if(job.project_id==='courier'&&job.frozen_parameters?.design_overrides&&
        !candidates.some(machine=>supportsDesign(
            machine.design_catalog,'courier',job.frozen_parameters))) {
        const frozen=job.frozen_parameters;
        const compatibleEnvironment=candidates.filter(machine=>
            machine.installed_projects?.includes('courier')&&
            machine.design_catalog?.courier?.config_sha256===frozen.config_sha256);
        if(compatibleEnvironment.length&&
            Object.keys(frozen.design_overrides).some(key=>key.startsWith('training.'))&&
            !compatibleEnvironment.some(machine=>
                machine.design_catalog.courier.training_schema_sha256===
                    frozen.training_schema_sha256))
            return 'No connected Courier worker advertises the frozen PPO training schema SHA-256. Check the installed Basic-Training branch, trusted adapter path, and worker restart.';
        return 'No connected Courier worker approves the frozen Design environment identity or parameter overrides.';
    }
    return 'No eligible connected worker has enough remaining capacity.';
}
// A base worker may reserve CPU capacity while its simulation is installed.
// This is never evidence that an uninstalled adapter can execute a job.
function canPrepareSimulation(machine,job) {
    if(!machine||machine.status!=='connected'||
        machine.local_executor_enabled!==true||
        !['tinybrains','courier'].includes(job?.project_id)||
        machine.installed_projects?.includes(job.project_id)||
        job.resources?.gpu_count!==0||
        job.continuation_of_job_id||job.after_job_id||
        job.distributed_rollout_managed===true||
        job.distributed_courier_managed===true||
        job.frozen_parameters?.remote_rollouts===true||
        job.frozen_parameters?.remote_lineages===true)
        return false;
    return machine.agent_platform==='win32'||
        machine.agent_platform==='linux'&&
        machine.execution_capabilities?.cgroup_v2_detected===true&&
        ['cpu','memory'].every(c=>
            machine.execution_capabilities?.cgroup_controllers?.includes(c));
}
function allocationChoice(machines,reservations,job,preferredMachineId=null,
    following=[],futureMachinesFor=()=>machines,snapshot=null,throughput=null) {
    const eligibleOptions=(selected,hosts,preferred=null,claims=reservations,
        expandGpuChoices=true)=>{
        const eligible=hosts.filter(machine=>
            machine.software_update_blocked!==true&&
            (canPrepareSimulation(machine,selected)||
                supportsEvaluation(machine.evaluation_suites,selected)&&
                supportsJobRuntime(machine,selected)&&
                supportsDesign(machine.design_catalog,selected.project_id,selected.frozen_parameters)&&
                (!snapshot||!courierCurriculumBlock(snapshot,selected,machine)))&&
            (!snapshot||distributedRolloutHost(snapshot,selected,machine))&&
            (!preferred||preferred===machine.id)&&
            (!selected.continuation_machine_id||selected.continuation_machine_id===machine.id));
        const fits=(expandGpuChoices?placementAlternatives:resourcePlacements)(
            eligible,claims,selected.resources).filter(p=>p.capacity_fits);
        const r=selected.resources;
        const cpuOnly=r.gpu_count===0&&!(r.gpus||[]).length;
        const exclusiveGpu=r.gpu_count===1&&r.gpu_mode==='exclusive';
        const nativeGpu=r.gpu_count===1&&['exclusive','shared'].includes(r.gpu_mode);
        const dualGpu=r.gpu_count===2&&r.gpu_mode==='exclusive'&&
            selected.project_id==='tinybrains'&&selected.frozen_parameters?.device==='dual';
        const courierMulti=r.gpu_count>=2&&r.gpu_count<=8&&
            r.gpu_mode==='exclusive'&&selected.project_id==='courier';
        const tinyMulti=r.gpu_count>=3&&r.gpu_count<=8&&
            r.gpu_mode==='exclusive'&&selected.project_id==='tinybrains'&&
            selected.frozen_parameters?.device==='multi';
        if(r.ram_mb<128||(!cpuOnly&&!nativeGpu&&!dualGpu&&!courierMulti&&!tinyMulti&&!beesSplitGpu(selected)))return fits;
        const ready=new Set(eligible.filter(machine=>
            machine.local_executor_enabled===true&&machine.native_preflight_passed===true&&
            machine.installed_projects?.includes(selected.project_id)&&
            (machine.agent_platform==='win32'||machine.agent_platform==='linux'&&
                machine.execution_capabilities?.cgroup_v2_detected===true&&
                ['cpu','memory'].every(controller=>
                    machine.execution_capabilities.cgroup_controllers.includes(controller)))&&
            (cpuOnly||machine.gpu_projects?.includes(selected.project_id)&&
                (machine.agent_platform==='win32'
                    ?machine.gpu_inventory_source==='nvidia-smi-v1'&&
                        machine.observed_gpus?.length>=r.gpu_count&&
                        (r.gpu_count===1||courierMulti||
                            dualGpu&&machine.tinybrains_dual_gpu_profiles
                                ?.includes(selected.frozen_parameters.profile)||
                            tinyMulti&&machine.tinybrains_multi_gpu_profiles
                                ?.includes(selected.frozen_parameters.profile))&&
                        (r.gpu_mode!=='shared'||machine.gpu_shared_projects?.includes(selected.project_id))
                    :(beesSplitGpu(selected,machine)||courierMulti||
                        tinyMulti&&machine.tinybrains_multi_gpu_profiles
                            ?.includes(selected.frozen_parameters.profile)||
                        dualGpu&&machine.tinybrains_dual_gpu_profiles
                            ?.includes(selected.frozen_parameters.profile)||
                        r.gpu_count===1&&(r.gpu_mode==='exclusive'||
                            r.gpu_mode==='shared'&&
                                machine.gpu_shared_projects?.includes(selected.project_id)))&&
                        linuxGpuQualificationSupported(machine,r.gpu_count)))
        ).map(machine=>machine.id));
        const runnable=fits.filter(p=>ready.has(p.machine_id));
        if(runnable.length)return runnable;
        if(exclusiveGpu) {
            const optedIn=new Set(eligible.filter(machine=>
                machine.gpu_projects?.includes(selected.project_id)).map(machine=>machine.id));
            const optedInFits=fits.filter(p=>optedIn.has(p.machine_id));
            if(optedInFits.length)return optedInFits;
        }
        return fits;
    };
    const options=eligibleOptions(job,machines,preferredMachineId)
        .sort((a,b)=>
            Number(Boolean(a.observed_headroom_block))-
                Number(Boolean(b.observed_headroom_block))||
            (throughput?throughput.compare(job,a,b,snapshot&&{
                jobs:snapshot.jobs,reservations,
            }):0)||
            gpuReservationPreference(a,b,job.resources)||
            observedLoadPreference(a,b,job.resources)||
            a.available.cpus-b.available.cpus||
            a.available.ram_mb-b.available.ram_mb||
            a.machine_id.localeCompare(b.machine_id)||
            (a.suggested_gpus||[]).join(',').localeCompare(
                (b.suggested_gpus||[]).join(',')));
    if(options.length<2||!following.length)return options[0]||null;
    // Compare all physically feasible GPU choices, not only machines.
    // A later unpinned exclusive job may fit either of two GPUs today but
    // neither after spreading smaller cooperative leases across both.
    // Bound queue lookahead to eight pending jobs and retain the user's
    // FIFO decision order; the next queue pass handles the remainder.
    const future=following.filter(next=>!next.lease_id).slice(0,8)
        .map(next=>{
            const hosts=futureMachinesFor(next);
            // Feasibility needs one planner pass per machine, not all 64
            // ranked device alternatives used for the current choice.
            const before=eligibleOptions(next,hosts,null,reservations,false);
            return before.length?{job:next,hosts}:null;
        }).filter(Boolean);
    if(!future.length)return options[0];
    const remainingOptionLoss=option=>{
        const shadow=reservations.concat([{
            machine_id:option.machine_id,status:'offered',
            resources:{...job.resources,gpus:option.suggested_gpus},
        }]);
        let blocked=0;
        for(const next of future) {
            if(!eligibleOptions(next.job,next.hosts,null,shadow,false).length)
                blocked++;
        }
        return blocked;
    };
    const loss=new Map(options.map(option=>[
        option,remainingOptionLoss(option),
    ]));
    options.sort((a,b)=>
        Number(Boolean(a.observed_headroom_block))-
            Number(Boolean(b.observed_headroom_block))||
        loss.get(a)-loss.get(b)||
        (throughput?throughput.compare(job,a,b,snapshot&&{
            jobs:snapshot.jobs,reservations,
        }):0)||
        gpuReservationPreference(a,b,job.resources)||
        observedLoadPreference(a,b,job.resources));
    return options[0];
}
function writeAtomic(file, value) {
    fs.mkdirSync(path.dirname(file), {recursive:true});
    const pending = file + '.' + process.pid + '.' + crypto.randomBytes(6).toString('hex') + '.tmp';
    try {
        fs.writeFileSync(pending, JSON.stringify(value, null, 2) + '\n', {flag:'wx'});
        fs.renameSync(pending, file);
    } finally {
        if (fs.existsSync(pending)) fs.unlinkSync(pending);
    }
}
function claimsFitCpuRam(reservations,machine,reportedCpus,reportedRam) {
    const outstanding=reservations.filter(lease=>lease.machine_id===machine.id&&
        ['active','offered','acknowledged'].includes(lease.status));
    return outstanding.every(lease=>
        Number.isSafeInteger(lease.resources?.cpus)&&lease.resources.cpus>0&&
        Number.isSafeInteger(lease.resources?.ram_mb)&&lease.resources.ram_mb>0)&&
        outstanding.reduce((sum,lease)=>sum+lease.resources.cpus,0)<=Math.min(machine.cpus,reportedCpus)&&
        outstanding.reduce((sum,lease)=>sum+lease.resources.ram_mb,0)<=Math.min(machine.ram_mb,reportedRam);
}

// Diagnostic CPU seconds preserve useful utilization measurements after
// the legacy nanosecond integer becomes unrepresentable over JSON.
function observedCpuSeconds(report) {
    if(Number.isFinite(report?.cpu_time_seconds)&&
        report.cpu_time_seconds>=0&&report.cpu_time_seconds<=1e12)
        return report.cpu_time_seconds;
    return Number.isSafeInteger(report?.cpu_time_ns)&&report.cpu_time_ns>=0
        ?report.cpu_time_ns/1e9:null;
}
function summarizeResourceSample(previous,report,observedAt) {
    if(!['running','stop_requested','finished','failed','stopped'].includes(report.state)||
        (observedCpuSeconds(report)===null&&report.memory_current_mb==null&&
         report.peak_job_memory_bytes==null&&
         report.cpu_throttled_seconds==null&&report.cpu_throttle_events==null&&
         report.cpu_quota_periods==null))
        return previous;
    const highest=(a,b)=>a==null?b??null:b==null?a:Math.max(a,b);
    return {
        first_observed_at:previous?.first_observed_at||observedAt,
        last_observed_at:observedAt,
        cpu_time_ns_high_water:highest(previous?.cpu_time_ns_high_water,report.cpu_time_ns),
        cpu_time_seconds_high_water:highest(
            previous?.cpu_time_seconds_high_water,observedCpuSeconds(report)),
        cpu_throttled_seconds_high_water:highest(
            previous?.cpu_throttled_seconds_high_water,report.cpu_throttled_seconds),
        cpu_throttle_events_high_water:highest(
            previous?.cpu_throttle_events_high_water,report.cpu_throttle_events),
        cpu_quota_periods_high_water:highest(
            previous?.cpu_quota_periods_high_water,report.cpu_quota_periods),
        peak_observed_memory_mb:highest(previous?.peak_observed_memory_mb,report.memory_current_mb),
        peak_job_memory_bytes:highest(previous?.peak_job_memory_bytes,report.peak_job_memory_bytes),
    };
}

function gpuProbeHoldsClaim(job) {
    const proof=job.gpu_qualification;
    return Boolean(job.lease_id&&proof?.lease_id===job.lease_id&&
        (proof.cleanup_required||
            (proof.status==='requested'&&proof.first_offered_at!==null)));
}

// The whole original bundle is the unit of operator authorization.
// Validate exact membership and frozen member order before any draft is changed.
function exactResourceBundle(snapshot,value,confirmation) {
    if(!object(value)||value[confirmation]!==true||
        !UUID.test(String(value.bundle_id||''))||
        !Array.isArray(value.expected_job_ids)||
        value.expected_job_ids.length<2||value.expected_job_ids.length>65||
        value.expected_job_ids.some(id=>!UUID.test(String(id)))||
        new Set(value.expected_job_ids).size!==value.expected_job_ids.length)
        throw Error('Confirm the exact resource-bundle members (2–65) and operation.');
    const members=snapshot.jobs.filter(job=>job.resource_bundle?.id===value.bundle_id)
        .sort((a,b)=>a.resource_bundle.index-b.resource_bundle.index);
    if(members.length!==value.expected_job_ids.length||
        members.some((job,index)=>job.resource_bundle.index!==index+1||
            job.resource_bundle.size!==members.length||
            job.id!==value.expected_job_ids[index]))
        throw Error('Bundle membership or order changed; refresh before authorizing an action.');
    return members;
}

// Distributed execution roles retain their existing IDs for leases, journals
// and historical jobs. They are owned by the parent project, not a separate
// project an operator needs to register.
function ensureDistributedRoles(state) {
    let changed=false;
    for(const [parent,id,roleName] of [
        ['tinybrains','tinybrains_rollout','TinyBrains rollout collectors'],
        ['courier','courier_lineage','Courier remote lineages'],
        ['bees_native','bees_rollout','Bees Unity WAN simulation actors'],
    ]) {
        if(!state.projects.some(p=>p.id===parent&&p.adapter==='unconfigured')||
            state.projects.some(p=>p.id===id))continue;
        state.projects.push({
            id,name:roleName,adapter:'unconfigured',
            description:'Internal distributed execution role of '+parent,
            created_at:now(),
        });
        changed=true;
    }
    return changed;
}

class ExperimentHub {
    constructor(root) {
        this.file = path.join(root, 'hub-v1.json');
        this.state = fs.existsSync(this.file) ? JSON.parse(fs.readFileSync(this.file, 'utf8')) : {
            version:1,
            projects:[{id:'bees', name:'Bees', adapter:'bees', description:'Distributed Unity reinforcement learning'}],
            configurations:[],
            jobs:[],
            machines:[],
            reservations:[],
        };
        // Heartbeats are ephemeral. After a coordinator restart, a machine is
        // not considered connected until it authenticates again.
        this.agentReports = new Map();
        // Process-local replay barrier. A delayed in-flight request from an
        // instance that explicitly signed off must never resurrect its
        // connection or block a newly authenticated replacement.
        this.closedAgentInstances = new Map();
        // A planned software switch can briefly replace the agent process.
        // Pause queue automation while the new OS owner re-authenticates;
        // unrelated unplanned disconnects still disarm for safety.
        this.updateRecovery=new Map();
        this.softwareMaintenance=false;
        // Receipt freshness is process-local, never inferred after restart.
        // Persisted leases remain capacity-blocking until explicitly released.
        this.leaseReceipts = new Map();
        // Native process usage observations are ephemeral, not registry history.
        this.executionTelemetry = new Map();
        this.progressHistory = new ProgressHistory(path.join(root,'hub-chart-v1.json'));
        this.evaluationHistory = new EvaluationHistory(root);
        this.observations = new ObservationArchive(root);
        this.throughputHistory = new ThroughputHistory(root);
        this.bottleneckEvidence = new BottleneckEvidence();
        this.executionOrderCursor = new Map();
        // Coordinated learner Starts are one-use durable approvals bound
        // to the exact already-reserved collector dispatches. A coordinator
        // restart revokes ordinary approvals; explicit recovery permission
        // still requires fresh native owner and GPU readiness proof.
        // Native queue automation is an explicitly armed, process-local
        // session. Durable opt-in recovery still requires fresh native and
        // lease proof before a new session can start unattended workloads.
        this.automation = {
            enabled:false,machine_ids:[],agent_instances:{},managed_job_ids:[],
            rebalance_queued:false,start_qualified_gpu:false,claim_exclusive_gpu:false,probe_exclusive_gpu:false,claimed_lease_ids:[],
            session_id:null,
            armed_at:null,last_tick_at:null,last_action:null,last_error:null,
            last_transition_at:null,waiting_reason:null,
            last_claimed_project_id:null,last_started_project_id:null,
        };
        const s = this.state;
        if(s.automation_restart)
            this.automation.last_action='Opted-in CPU automation awaiting fresh native reconciliation after coordinator restart.';
        if (!object(s) || s.version !== 1 ||
            !['projects','configurations','jobs','machines','reservations'].every(key=>Array.isArray(s[key])))
            throw Error('Experiment Hub registry invalid; refusing to start.');
        if (!s.projects.some(p=>p.id==='bees' && p.adapter==='bees'))
            throw Error('Experiment Hub Bees project identity changed; refusing to start.');
        // No new native Start is issued on startup. Only explicitly
        // restart-approved plans remain pending; fresh agents must later
        // re-prove their exact native ownership and original leases.
        const resetBundles=(s.bundle_start_plans||[]).some(plan=>
            plan.status==='pending'&&plan.resume_after_restart!==true);
        const resetDistributed=(s.distributed_launch_plans||[]).some(plan=>
            plan.status==='pending');
        const resetQueuedDistributed=(s.distributed_group_plans||[]).some(plan=>
            plan.status==='pending');
        // An interrupted evaluator action is never replayed after a
        // coordinator restart. A dispatched operation may have run.
        const resetEvaluators=(s.evaluator_actions||[]).some(action=>
            ['pending','dispatched'].includes(action.status));
        const resetInstallStarts=s.jobs.some(job=>job.pending_install_start);
        if(resetBundles||resetDistributed||resetQueuedDistributed||
            resetEvaluators||resetInstallStarts) {
            const next=copy(s);
            for(const job of next.jobs) {
                if(job.pending_install_start) {
                    // An install may finish while the coordinator is down.
                    // An ordinary restart is not renewed Start approval.
                    delete job.pending_install_start;
                    if(job.status==='waiting_adapter'&&!job.dispatch_id)
                        job.status_reason='Coordinator restarted; pending install/Start approval disarmed. Reauthorize Start after reconnect.';
                }
            }
            for(const plan of next.bundle_start_plans||[])
                if(plan.status==='pending'&&plan.resume_after_restart!==true) {
                    plan.status='disarmed';
                    plan.reason='Coordinator restarted; this launch requires a new explicit approval.';
                    plan.resolved_at=now();
                }
            for(const plan of next.distributed_launch_plans||[])
                if(plan.status==='pending') {
                    if(plan.resume_after_restart===true) {
                        plan.recovery_pending=true;
                        plan.reason='Coordinator restarted; waiting for fresh native collector and learner proof.';
                    }else {
                        plan.status='disarmed';
                        plan.reason='Coordinator restarted without explicit learner recovery approval.';
                        plan.resolved_at=now();
                    }
                }
            for(const action of next.evaluator_actions||[]) {
                if(action.status==='pending') {
                    action.status='cancelled';
                    action.reason='Coordinator restarted before evaluator dispatch.';
                }else if(action.status==='dispatched') {
                    action.status='unverified';
                    action.reason='Coordinator restarted after evaluator dispatch; inspect the remote service before retrying.';
                }
            }
            for(const plan of next.distributed_group_plans||[])
                if(plan.status==='pending') {
                    if(plan.resume_after_restart===true) {
                        plan.recovery_pending=true;
                        plan.reason='Coordinator restarted; waiting for fresh native capacity and GPU proof.';
                    }else {
                        plan.status='disarmed';
                        plan.reason='Coordinator restarted without a future distributed group Start approval.';
                        plan.resolved_at=now();
                    }
                }
            this.commit(next);
        }
        // Repair existing registries as well as new deployments without
        // modifying existing project definitions, frozen jobs or leases.
        const withRoles=copy(this.state);
        if(ensureDistributedRoles(withRoles))this.commit(withRoles);
        this.progressHistory.recover(root,this.state.jobs);
    }
    // Durable transitions are observational. A missing heartbeat cannot
    // authorize native Stop, release capacity, or mark a job terminal.
    recordMachineConnectivity(machineId,kind,observedAt=Date.now()) {
        if(!ID.test(String(machineId))||!['connected','offline'].includes(kind))
            throw Error('Invalid machine connectivity observation.');
        const current=this.state.machine_connectivity||{};
        if(current[machineId]?.status===kind)return false;
        const next=copy(this.state);
        next.machine_connectivity=next.machine_connectivity||{};
        next.machine_connection_events=next.machine_connection_events||[];
        const stamp=new Date(observedAt).toISOString();
        const affected=next.jobs.filter(job=>
            job.assigned_machine_id===machineId&&job.dispatch_id&&
            !job.capacity_released_at&&
            !['finished','failed','stopped','cancelled'].includes(job.status))
            .map(job=>job.id);
        next.machine_connectivity[machineId]={status:kind,changed_at:stamp};
        next.machine_connection_events.push({
            machine_id:machineId,event:kind,at:stamp,active_job_ids:affected,
        });
        if(next.machine_connection_events.length>1000)
            next.machine_connection_events=next.machine_connection_events.slice(-1000);
        this.commit(next);
        return true;
    }
    noteExpiredAgents(observedAt=Date.now()) {
        for(const machine of this.state.machines) {
            const report=this.agentReports.get(machine.id);
            if(!machine.agent_key_sha256)continue;
            if(!report||observedAt-report.received_ms>=AGENT_HEARTBEAT_TTL_MS)
                this.recordMachineConnectivity(machine.id,'offline',observedAt);
        }
    }
    machineUpdatePolicy(machineId) {
        return this.state.machine_update_policies?.[machineId]||'defer';
    }
    requestMachineSoftware(value) {
        if(!object(value)||value.confirm_install!==true||
            !ID.test(String(value.machine_id||''))||
            !Array.isArray(value.projects)||value.projects.length<1||
            value.projects.length>3||
            value.projects.some(p=>!['tinybrains','courier','bees'].includes(p))||
            new Set(value.projects).size!==value.projects.length)
            throw Error('Choose approved simulation releases and confirm installation.');
        const machine=this.snapshot().machines.find(m=>m.id===value.machine_id);
        if(!machine||machine.status!=='connected'||machine.agent_enrolled!==true||
            machine.local_executor_enabled!==true)
            throw Error('Simulation installation needs a connected enrolled native worker.');
        if(value.projects.includes('bees')&&machine.installed_projects?.includes('bees_native'))
            throw Error('Do not replace the locally managed Bees learner with a remote actor.');
        const next=copy(this.state);
        next.machine_software_requests=next.machine_software_requests||{};
        const projects=new Set(next.machine_software_requests[value.machine_id]||[]);
        for(const project of value.projects)projects.add(project);
        next.machine_software_requests[value.machine_id]=[...projects];
        this.commit(next);
        return {machine_id:value.machine_id,projects:[...projects],requested:true};
    }
    configureMachineUpdate(value) {
        if(!object(value)||!ID.test(String(value.machine_id||''))||
            !this.state.machines.some(machine=>machine.id===value.machine_id)||
            !['defer','override'].includes(value.mode)||
            (value.mode==='override'&&value.confirm_override!==true))
            throw Error('Select an enrolled machine and explicitly confirm a mid-job update override.');
        const next=copy(this.state);
        next.machine_update_policies=next.machine_update_policies||{};
        next.machine_update_policies[value.machine_id]=value.mode;
        this.commit(next);
        return {machine_id:value.machine_id,mode:value.mode};
    }
    reportMachineSoftware(value,token) {
        if(!object(value)||!ID.test(String(value.machine_id||''))||
            !['worker','tinybrains','courier','bees'].includes(value.component)||
            !['staged','waiting','activating','active','failed'].includes(value.status)||
            !SHA256.test(String(value.sha256||''))||
            !/^[0-9a-f]{40}$/.test(String(value.version||''))||
            (value.message!==undefined&&
                (typeof value.message!=='string'||value.message.length>250)))
            throw Error('Invalid worker software status.');
        this.authenticateAgent(value.machine_id,token);
        const prior=this.state.machine_software?.[value.machine_id]?.[value.component];
        if(prior?.status===value.status&&prior.version===value.version&&
            prior.sha256===value.sha256&&
            (prior.message||'')===(value.message||''))
            return {accepted:true};
        const next=copy(this.state);
        next.machine_software=next.machine_software||{};
        next.machine_software[value.machine_id]=next.machine_software[value.machine_id]||{};
        const item={component:value.component,status:value.status,
            version:value.version,sha256:value.sha256,at:now(),
            ...(value.message?{message:value.message}:{})};
        if(value.status==='activating')
            this.updateRecovery.set(value.machine_id,Date.now());
        next.machine_software[value.machine_id][value.component]=item;
        if(value.status==='active') {
            next.machine_active_software=next.machine_active_software||{};
            next.machine_active_software[value.machine_id]=
                next.machine_active_software[value.machine_id]||{};
            next.machine_active_software[value.machine_id][value.component]={
                version:value.version,sha256:value.sha256,at:item.at,
            };
        }
        next.machine_software_events=next.machine_software_events||[];
        const previous=this.state.machine_software?.[value.machine_id]?.[value.component];
        if(!previous||previous.status!==item.status||
            previous.version!==item.version||previous.message!==item.message) {
            next.machine_software_events.push({machine_id:value.machine_id,...item});
            if(next.machine_software_events.length>1000)
                next.machine_software_events=next.machine_software_events.slice(-1000);
        }
        this.commit(next);
        return {accepted:true};
    }
    // Publish in-memory changes only after the complete registry is durably
    // written. A full disk must not leave the API believing a draft was saved.
    commit(next) {
        writeAtomic(this.file, next);
        this.state = next;
        // A released/pruned claim cannot retain an in-memory receipt.
        const outstanding=new Set(next.reservations.filter(r=>
            ['offered','acknowledged'].includes(r.status)).map(r=>r.id));
        for(const id of this.leaseReceipts.keys())
            if(!outstanding.has(id))this.leaseReceipts.delete(id);
    }
    snapshot() {
        const snapshot = copy(this.state);
        snapshot.hub_observation_archive_issue=this.observations.error;
        snapshot.throughput_placement_evidence=this.throughputHistory.summary();
        snapshot.throughput_history_issue=this.throughputHistory.persist_issue||
            this.throughputHistory.load_issue||null;
        snapshot.bundle_start_plans=(snapshot.bundle_start_plans||[]).map(plan=>{
            if(plan.status!=='pending')return plan;
            const jobs=plan.member_job_ids.map(id=>snapshot.jobs.find(job=>job.id===id));
            return {...plan,waiting_reason:jobs.some(job=>!job)
                ?'A saved bundle member is missing.'
                :jobs.some(job=>job.status!=='waiting_adapter'||job.dispatch_id)
                    ?'A member changed native status; plan needs review.'
                :'Waiting for matching fresh machine lease receipts and native Start readiness.'};
        });
        snapshot.distributed_group_plans=(snapshot.distributed_group_plans||[]).map(plan=>({
            id:plan.id,learner_job_id:plan.learner_job_id,
            collector_job_ids:plan.collector_job_ids.slice(),
            status:plan.status,reason:plan.reason,
            expires_at:plan.expires_at,
            resume_after_restart:plan.resume_after_restart===true,
            recovery_pending:plan.recovery_pending===true,
        }));
        snapshot.distributed_launches=(snapshot.distributed_launch_plans||[]).map(intent=>({
            learner_job_id:intent.learner_job_id,
            collector_job_ids:Object.keys(intent.collector_dispatches),
            status:intent.status,reason:intent.reason,
            approved_at:intent.approved_at,
            expires_at:intent.expires_at,
            recovery_pending:intent.recovery_pending===true,
            resume_after_restart:intent.resume_after_restart===true,
        }));
        delete snapshot.distributed_launch_plans;
        // Preserve existing Ants-v2 registry provenance without presenting
        // it as a supported executable project.
        snapshot.projects=snapshot.projects.map(project=>project.id==='ants'
            ?{...project,name:'Ants-v2 (retired)',retired:true}:project);
        const observedAt = Date.now();
        snapshot.machines = snapshot.machines.map(machine => {
            const report = this.agentReports.get(machine.id);
            machine.software_update_blocked=Object.values(
                snapshot.machine_software?.[machine.id]||{}).some(item=>
                    item.status==='activating');
            const enrolled = typeof machine.agent_key_sha256 === 'string';
            const fresh = enrolled && report &&
                observedAt >= report.received_ms &&
                observedAt - report.received_ms < AGENT_HEARTBEAT_TTL_MS;
            // Never leak even a credential verifier through any dashboard API.
            delete machine.agent_key_sha256;
            machine.agent_enrolled = enrolled;
            machine.status = !enrolled ? 'unverified' : fresh ? 'connected' : 'offline';
            machine.last_seen_at = report
                ? new Date(report.received_ms).toISOString() : null;
            machine.gpu_inventory_source=fresh?report.gpu_inventory_source:'none';
            machine.observed_gpus=fresh?copy(report.gpu_devices):[];
            // Only PCI-address-bound configured GPUs enter the planner.
            // A manually named GPU without a matching physical identity
            // remains advisory and unavailable for even a Hub capacity claim.
            machine.verified_gpus=fresh?machine.gpus.flatMap(configured=>{
                if(!configured.pci_address)return [];
                const actual=report.gpu_devices.find(g=>
                    g.pci_address===configured.pci_address);
                return actual?[{
                    id:configured.id,pci_address:configured.pci_address,
                    vram_mb:Math.min(configured.vram_mb,actual.vram_mb),
                    hub_vram_mb:Math.min(configured.hub_vram_mb??configured.vram_mb,
                        configured.vram_mb,actual.vram_mb),
                    hub_compute_pct:configured.hub_compute_pct??100,
                    observed_vram_mb:actual.vram_mb,
                    used_vram_mb:actual.used_vram_mb,
                    gpu_busy_pct:actual.gpu_busy_pct,
                    temperature_c:actual.temperature_c,
                    hotspot_temperature_c:actual.hotspot_temperature_c,
                    power_w:actual.power_w,
                    ...(actual.cuda_uuid?{cuda_uuid:actual.cuda_uuid}:{}),
                }]:[];
            }):[];
            if (fresh) {
                machine.reported_cpus = report.cpus;
                machine.reported_ram_mb = report.ram_mb;
                machine.reported_free_ram_mb = report.free_ram_mb;
                machine.reported_available_ram_mb = report.available_ram_mb;
                machine.host_cpu_busy_pct = report.host_cpu_busy_pct;
                machine.capacity_overcommitted=!claimsFitCpuRam(snapshot.reservations,machine,report.cpus,report.ram_mb);
                machine.agent_platform = report.platform;
                machine.execution_capabilities = copy(report.execution);
                machine.local_executor_enabled = report.local_executor;
                machine.native_preflight_passed = report.native_preflight_passed;
                machine.native_preflight_reason = report.native_preflight_reason;
                machine.installed_projects = report.installed_projects.slice();
                machine.evaluation_suites = copy(report.evaluation_suites);
                machine.evaluator_services=copy(report.evaluator_services||[]);
                machine.evaluator_service_issue=report.evaluator_service_issue||null;
                machine.evaluator_service_checked_at=
                    report.evaluator_service_checked_at||null;
                machine.tinybrains_profiles = copy(report.tinybrains_profiles||{});
                machine.design_catalog=copy(report.design_catalog||{});
                machine.tinybrains_cuda_profiles=report.tinybrains_cuda_profiles.slice();
                machine.tinybrains_thread_overrides=report.tinybrains_thread_overrides.slice();
                machine.tinybrains_curriculum_stages=report.tinybrains_curriculum_stages.slice();
                machine.tinybrains_cpu_fallback_profiles=report.tinybrains_cpu_fallback_profiles.slice();
                machine.tinybrains_required_import_profiles=report.tinybrains_required_import_profiles.slice();
                machine.tinybrains_dual_gpu_profiles=report.tinybrains_dual_gpu_profiles.slice();
                machine.tinybrains_multi_gpu_profiles=report.tinybrains_multi_gpu_profiles.slice();
                machine.tinybrains_remote_rollout_profiles=report.tinybrains_remote_rollout_profiles.slice();
                machine.tinybrains_remote_rollout_count=report.tinybrains_remote_rollout_count;
                machine.tinybrains_remote_cpu_learner=report.tinybrains_remote_cpu_learner;
                machine.tinybrains_rollout_subset=report.tinybrains_rollout_subset;
                machine.tinybrains_remote_rollout_endpoints=report.tinybrains_remote_rollout_endpoints.slice();
                machine.tinybrains_remote_key_fingerprint=report.tinybrains_remote_key_fingerprint;
                machine.tinybrains_rollout_endpoint=report.tinybrains_rollout_endpoint;
                machine.tinybrains_rollout_slots=report.tinybrains_rollout_slots.map(item=>({...item}));
                machine.tinybrains_rollout_key_fingerprint=report.tinybrains_rollout_key_fingerprint;
                machine.tinybrains_rollout_thread_limit=report.tinybrains_rollout_thread_limit;
                machine.courier_remote_lineage_endpoints=report.courier_remote_lineage_endpoints.slice();
                machine.courier_lineage_subset=report.courier_lineage_subset;
                machine.courier_shared_policy_maps=report.courier_shared_policy_maps;
                machine.courier_shared_policy_collector=report.courier_shared_policy_collector;
                machine.courier_remote_ppo_settings=report.courier_remote_ppo_settings;
                machine.courier_lineage_remote_ppo_settings=report.courier_lineage_remote_ppo_settings;
                machine.courier_remote_key_fingerprint=report.courier_remote_key_fingerprint;
                machine.courier_remote_max_shards=report.courier_remote_max_shards.slice();
                machine.courier_lineage_endpoint=report.courier_lineage_endpoint;
                machine.courier_lineage_slots=report.courier_lineage_slots.map(item=>({...item}));
                machine.courier_lineage_key_fingerprint=report.courier_lineage_key_fingerprint;
                machine.courier_lineage_max_shards=report.courier_lineage_max_shards;
                machine.tinybrains_imports=copy(report.tinybrains_imports);
                machine.gpu_projects = report.gpu_projects.slice();
                machine.linux_single_gpu_qualification=report.linux_single_gpu_qualification;
                machine.gpu_shared_projects=report.gpu_shared_projects.slice();
            }
            return machine;
        });
        snapshot.machine_connection_events=copy((snapshot.machine_connection_events||[]).slice(-100));
        snapshot.machine_software=copy(snapshot.machine_software||{});
        snapshot.machine_active_software=copy(snapshot.machine_active_software||{});
        snapshot.machine_software_events=copy((snapshot.machine_software_events||[]).slice(-100));
        snapshot.machine_update_policies=copy(snapshot.machine_update_policies||{});
        snapshot.machine_connectivity=copy(snapshot.machine_connectivity||{});
        snapshot.jobs = snapshot.jobs.map(job=>{
            const observed=this.executionTelemetry.get(job.id);
            const machine=snapshot.machines.find(m=>m.id===job.assigned_machine_id);
            const age=observedAt-Date.parse(observed?.at||'');
            const live=observed&&machine?.status==='connected'&&
                age>=0&&age<AGENT_HEARTBEAT_TTL_MS?observed:null;
            const energy=job.dispatch_id?this.observations.energySummary(job,snapshot.jobs):null;
            const energyFields=energy?{energy_usage:energy}:{};
            if(!['bees_native','bees_rollout'].includes(job.project_id))
                return {...job,...energyFields,live_execution:live};
            // Raw sufficient statistics are internal to the history and
            // source archives, not user-facing progress or selectable metrics.
            const {bees_gameplay,...displayLive}=live||{};
            const latest=this.progressHistory.latestBees(job.id);
            if(displayLive.progress&&latest?.source_modified_at===displayLive.progress.source_modified_at&&latest.metric_weights)
                displayLive.progress={...displayLive.progress,metric_weights:latest.metric_weights};
            let final=job.final_progress;
            if(final) {
                const matched=latest?.source_modified_at===final.source_modified_at;
                final={...final,metrics:matched?latest.metrics:withoutGameplay(final.metrics),
                    ...(matched&&latest.metric_weights?{metric_weights:latest.metric_weights}:{})};
            }
            return {...job,...energyFields,final_progress:final,live_execution:live?displayLive:null};
        });
        snapshot.reservations = snapshot.reservations.map(lease => ({
            ...lease,
            receipt_fresh:lease.status==='acknowledged' &&
                snapshot.machines.some(machine=>machine.id===lease.machine_id &&
                    machine.status==='connected') &&
                this.leaseReceipts.has(lease.id) &&
                observedAt >= this.leaseReceipts.get(lease.id) &&
                observedAt - this.leaseReceipts.get(lease.id) < AGENT_HEARTBEAT_TTL_MS,
        }));
        snapshot.jobs=snapshot.jobs.map(job=>{
            const proof=job.gpu_qualification;
            if(!proof)return job;
            proof.holds_claim=gpuProbeHoldsClaim(job);
            const machine=snapshot.machines.find(m=>m.id===proof.machine_id);
            const lease=snapshot.reservations.find(l=>l.id===proof.lease_id);
            const report=this.agentReports.get(proof.machine_id);
            const pinned=lease?.gpu_bindings;
            const stillMatched=Boolean(lease&&machine&&
                (job.project_id==='courier'?pinned?.length>=1&&pinned.length<=8:
                    [1,2].includes(pinned?.length))&&
                proof.selected_pci_addresses?.length===pinned.length&&
                pinned.every((bound,index)=>
                    proof.selected_pci_addresses[index]===bound.pci_address&&
                    machine.verified_gpus?.some(g=>
                        g.pci_address===bound.pci_address&&
                        g.vram_mb>=bound.vram_mb)));
            proof.automation_paused=Boolean(proof.status==='requested'&&proof.automation_session_id&&
                !this.automationSessionCurrent(proof.automation_session_id,proof.machine_id));
            proof.current=Boolean(proof.status==='verified'&&
                ['waiting_adapter','start_requested'].includes(job.status)&&
                job.lease_id===proof.lease_id&&lease?.receipt_fresh&&
                machine?.status==='connected'&&
                machine.native_preflight_passed===true&&
                report?.instance_id===proof.agent_instance_id&&stillMatched);
            return job;
        });
        const jobsById=new Map(snapshot.jobs.map(job=>[job.id,job]));
        for(const job of snapshot.jobs) {
            // Keep independent-sequence eligibility a coordinator-owned
            // decision. The UI must not reimplement evidence validation.
            job.independent_sequence_complete=independentSequenceComplete(job);
            job.checkpoint_continuation_complete=checkpointContinuationComplete(job);
            if(job.status==='waiting_predecessor')
                job.predecessor_wait=waitingStageReason(job,jobsById);
            if(job.status==='waiting_adapter'&&job.project_id!=='bees')
                job.native_start_readiness=nativeStartReadiness(snapshot,job);
            if(job.status==='waiting_adapter'&&job.lease_id&&
                job.resources?.gpu_count>=1&&job.resources.gpu_count<=8) {
                const lease=snapshot.reservations.find(l=>l.id===job.lease_id);
                const machine=snapshot.machines.find(m=>m.id===job.assigned_machine_id);
                job.gpu_probe_block=gpuProbeBlock(job,lease,machine);
                job.gpu_probe_cleanup_ready=Boolean(gpuProbeWorkerReady(job,lease,machine)&&
                    job.gpu_qualification?.lease_id===lease?.id&&
                    job.gpu_qualification.cleanup_required&&job.gpu_qualification.status!=='requested');
            }
            if(job.status==='start_requested'&&job.automation_start_session_id)
                job.automation_start_paused=!(
                    this.automation.enabled&&
                    this.automation.session_id===job.automation_start_session_id&&
                    this.automation.agent_instances[job.assigned_machine_id]===
                        this.agentReports.get(job.assigned_machine_id)?.instance_id&&
                    snapshot.machines.some(m=>m.id===job.assigned_machine_id&&
                        m.status==='connected'));
        }
        snapshot.automation=this.automationStatus();
        return snapshot;
    }
    automationSessionCurrent(sessionId,machineId) {
        const instance=this.automation.agent_instances[machineId];
        return Boolean(instance&&this.automation.enabled&&this.automation.session_id===sessionId&&
            instance===this.agentReports.get(machineId)?.instance_id);
    }
    automationStatus() {
        const {agent_instances,managed_job_ids,claimed_lease_ids,session_id,...publicState}=this.automation;
        return {...copy(publicState),managed_jobs:managed_job_ids.length,
            resume_after_restart:this.automation.enabled&&
                Boolean(this.state.automation_restart),
            resume_after_agent_restart:this.automation.enabled&&
                this.state.automation_restart?.agent_restart===true,
            restart_rearm_pending:!this.automation.enabled&&
                Boolean(this.state.automation_restart)};
    }
    configureAutomation(value,origin='operator') {
        if(!['operator','restart'].includes(origin))
            throw Error('Unknown native automation authorization source.');
        if(!object(value)||typeof value.enabled!=='boolean')
            throw Error('Choose whether to arm or disarm native queue automation.');
        if(value.enabled===false) {
            if(value.confirm_disarm!==true)
                throw Error('Explicitly confirm disarming native automation.');
            this.automation.enabled=false;
            if(this.state.automation_restart) {
                const next=copy(this.state);
                delete next.automation_restart;
                this.commit(next);
            }
            this.automation={
                enabled:false,machine_ids:[],agent_instances:{},managed_job_ids:[],
                rebalance_queued:false,start_qualified_gpu:false,claim_exclusive_gpu:false,probe_exclusive_gpu:false,claimed_lease_ids:[],
                session_id:null,armed_at:null,last_tick_at:this.automation.last_tick_at,
                last_action:'Disarmed by operator.',last_error:null,
                last_transition_at:this.automation.last_transition_at,
                waiting_reason:null,
                last_claimed_project_id:null,last_started_project_id:null,
            };
            return this.automationStatus();
        }
        if(this.automation.enabled)
            throw Error('Native automation is already armed; disarm explicitly before starting another session.');
        if((this.state.candidate_selections||[])
            .some(p=>p.status==='needs_review'))
            throw Error('Cancel or resolve review-required candidate selections before arming native automation.');
        if(this.state.automation_restart&&origin!=='restart')
            throw Error('Restart restoration is pending; cancel it with Disarm before manually arming.');
        if(value.probe_exclusive_gpu===true&&value.claim_exclusive_gpu!==true)
            throw Error('Automatic GPU probes require automatic exclusive GPU claims.');
        if(value.resume_after_restart===true&&
            (value.confirm_restart_rearm!==true||
             value.start_qualified_gpu===true||
             value.claim_exclusive_gpu===true||
             value.probe_exclusive_gpu===true))
            throw Error('Unattended restart restoration needs explicit permission and CPU-only scheduling.');
        if(value.confirm_agent_restart_rearm===true&&value.resume_after_restart!==true)
            throw Error('Agent recovery requires explicitly authorized CPU-only restart restoration.');
        const ids=value.machine_ids;
        if(value.confirm_arm!==true||value.confirm_untracked_load!==true||
            !Array.isArray(ids)||ids.length<1||ids.length>16||
            ids.some(id=>typeof id!=='string'||!ID.test(id))||
            new Set(ids).size!==ids.length)
            throw Error('Explicitly confirm 1–16 distinct machines and responsibility for untracked host workloads.');
        if(value.adopt_reconciled_running===true&&
            value.confirm_adopt_running!==true)
            throw Error('Explicitly confirm adoption of previously managed running services.');
        const snapshot=this.snapshot();
        const agentInstances={};
        for(const id of ids) {
            const machine=snapshot.machines.find(m=>m.id===id);
            const report=this.agentReports.get(id);
            if(!machine||machine.status!=='connected'||
                !['linux','win32'].includes(machine.agent_platform)||
                machine.local_executor_enabled!==true||
                machine.native_preflight_passed!==true||
                !machine.installed_projects?.length||
                (machine.agent_platform==='linux'&&
                    (machine.execution_capabilities?.cgroup_v2_detected!==true||
                        !['cpu','memory'].every(c=>
                            machine.execution_capabilities?.cgroup_controllers.includes(c))))||
                !UUID.test(String(report?.instance_id||'')))
                throw Error('Every armed machine needs a fresh authenticated native agent, preflight and installed project adapter.');
            if(snapshot.jobs.some(j=>j.assigned_machine_id===id&&
                !j.capacity_released_at&&['unverified','failed'].includes(j.status)))
                throw Error('Resolve unverified or failed native jobs before arming this machine.');
            agentInstances[id]=report.instance_id;
        }
        const adopted=[];
        if(value.adopt_reconciled_running===true) {
            const observedAt=Date.now();
            const leases=new Map(snapshot.reservations.map(lease=>[lease.id,lease]));
            for(const job of snapshot.jobs) {
                if(!ids.includes(job.assigned_machine_id)||
                    !job.automation_start_session_id||job.capacity_released_at)
                    continue;
                // A prior automated launch remains owned by its original
                // supervisor. Only a freshly inspected running or terminal
                // dispatch may be re-adopted for capacity release; never
                // retry an old Start, Stop, or an ambiguous report.
                const lease=leases.get(job.lease_id);
                const observed=this.executionTelemetry.get(job.id);
                const age=observedAt-Date.parse(observed?.at||'');
                if(!['running','finished','stopped'].includes(job.status)||
                    (job.status==='running'&&job.stop_requested_at)||
                    !UUID.test(String(job.dispatch_id||''))||
                    !lease||lease.issued_by!=='experiment-hub'||
                    lease.job_id!==job.id||
                    lease.project_id!==job.project_id||
                    lease.machine_id!==job.assigned_machine_id||
                    lease.status!=='acknowledged'||lease.receipt_fresh!==true||
                    observed?.state!==job.status||
                    observed.dispatch_id!==job.dispatch_id||
                    observed.agent_instance_id!==
                        agentInstances[job.assigned_machine_id]||
                    !(age>=0&&age<AGENT_HEARTBEAT_TTL_MS))
                    throw Error('Prior automated job '+job.id+
                        ' is not a freshly verified native running or terminal dispatch. Resolve its Start, Stop, or capacity release before adoption.');
                adopted.push(job.id);
            }
        }
        const next=copy(this.state);
        if(value.resume_after_restart===true)
            next.automation_restart={
                machine_ids:ids.slice(),
                rebalance_queued:value.rebalance_queued===true,
                ...(value.confirm_agent_restart_rearm===true?{agent_restart:true}:{}),
                authorized_at:now(),
            };
        else delete next.automation_restart;
        if(JSON.stringify(next.automation_restart||null)!==
            JSON.stringify(this.state.automation_restart||null))
            this.commit(next);
        this.automation={
            enabled:true,machine_ids:ids.slice(),agent_instances:agentInstances,
            managed_job_ids:adopted,session_id:crypto.randomUUID(),
            rebalance_queued:value.rebalance_queued===true,claimed_lease_ids:[],
            start_qualified_gpu:value.start_qualified_gpu===true,
            claim_exclusive_gpu:value.claim_exclusive_gpu===true,
            probe_exclusive_gpu:value.probe_exclusive_gpu===true,
            armed_at:now(),last_tick_at:null,
            last_action:value.start_qualified_gpu===true
                ?'Armed for CPU jobs and explicitly qualified GPU claims; no job dispatched yet.'
                :value.claim_exclusive_gpu===true
                    ?'Armed for CPU jobs and opted-in GPU claims; GPU Starts require operator approval.'
                    :'Armed for qualified CPU-only jobs; no job dispatched yet.',
            last_error:null,last_transition_at:null,waiting_reason:null,
            last_claimed_project_id:null,last_started_project_id:null,
        };
        if(adopted.length)
            this.automation.last_action+=' Re-adopted '+adopted.length+
                ' freshly inspected native job(s) for terminal capacity release.';
        return this.automationStatus();
    }
    reconcileAutomationContinuity(observedAt) {
        for(const id of this.automation.machine_ids) {
            const report=this.agentReports.get(id);
            if(!report||observedAt<report.received_ms||
                observedAt-report.received_ms>=AGENT_HEARTBEAT_TTL_MS||
                report.instance_id!==this.automation.agent_instances[id]||
                report.native_preflight_passed!==true||report.local_executor!==true)
            {
                const message='Machine '+id+' lost qualified agent continuity.';
                const pending=this.updateRecovery.get(id);
                if(pending!==undefined&&observedAt-pending<180000) {
                    this.automation.waiting_reason=message+
                        ' Paused for the authenticated software update and new native preflight.';
                    return false;
                }
                if(pending!==undefined)this.updateRecovery.delete(id);
                if(this.state.automation_restart?.agent_restart===true) {
                    // Keep only the separately authorized CPU recovery intent.
                    // No dispatch resumes until the existing restoration path
                    // verifies fresh native ownership and matching leases.
                    this.automation.enabled=false;
                    this.automation.last_error=null;
                    this.automation.last_action='CPU automation paused for agent reconciliation.';
                    this.automation.waiting_reason=message+' Awaiting fresh native and lease proof.';
                }else this.disarmUnsafeAutomation(Error(message+' Operator must re-arm.'));
                return false;
            }
        }
        return true;
    }
    disarmUnsafeAutomation(error) {
        this.automation.enabled=false;
        this.automation.last_error=String(error.message||error).slice(0,240);
        this.automation.last_action='Automation disarmed; operator review required.';
        this.automation.waiting_reason=null;
        if(this.state.automation_restart) {
            const next=copy(this.state);
            delete next.automation_restart;
            this.commit(next);
        }
    }
    restoreOptedInAutomation() {
        const intent=this.state.automation_restart;
        if(!intent||this.automation.enabled)return;
        const reason=message=>{
            this.automation.waiting_reason=message;
            return;
        };
        // A restart provides no proof of current machine ownership.
        // Wait for every selected native agent and its lease receipts.
        const snapshot=this.snapshot(),nowMs=Date.now();
        for(const id of intent.machine_ids||[]) {
            const machine=snapshot.machines.find(item=>item.id===id);
            const report=this.agentReports.get(id);
            if(!report||!machine||machine.status!=='connected'||
                nowMs-report.received_ms>=AGENT_HEARTBEAT_TTL_MS)
                return reason('Restart restoration is awaiting a fresh authenticated agent on '+id+'.');
        }
        for(const job of snapshot.jobs) {
            if(!intent.machine_ids.includes(job.assigned_machine_id)||
                !job.automation_start_session_id||job.capacity_released_at)
                continue;
            if(['start_requested','launch_requested','stop_requested'].includes(job.status))
                return this.disarmUnsafeAutomation(Error('Prior automated job '+job.id+
                    ' has an uncertain in-flight Start or Stop after restart.'));
            if(['unverified','failed'].includes(job.status))
                return this.disarmUnsafeAutomation(Error('Prior automated job '+job.id+
                    ' needs operator review after restart.'));
            const observed=this.executionTelemetry.get(job.id),agent=this.agentReports.get(job.assigned_machine_id);
            const age=nowMs-Date.parse(observed?.at||'');
            const lease=snapshot.reservations.find(l=>l.id===job.lease_id&&
                l.job_id===job.id&&l.status==='acknowledged'&&l.receipt_fresh===true);
            if(!observed||observed.dispatch_id!==job.dispatch_id||
                observed.agent_instance_id!==agent?.instance_id||
                observed.state!==job.status||
                !(age>=0&&age<AGENT_HEARTBEAT_TTL_MS)||!lease)
                return reason('Restart restoration is awaiting fresh native dispatch and lease proof for '+job.id+'.');
        }
        try {
            this.configureAutomation({
                enabled:true,machine_ids:intent.machine_ids,
                rebalance_queued:intent.rebalance_queued===true,
                adopt_reconciled_running:true,confirm_adopt_running:true,
                resume_after_restart:true,confirm_restart_rearm:true,
                confirm_agent_restart_rearm:intent.agent_restart===true,
                confirm_arm:true,confirm_untracked_load:true,
            },'restart');
            this.automation.last_action='Restored explicitly opted-in CPU automation after fresh native reconciliation.';
            this.automation.waiting_reason=null;
        }catch(error) {
            this.disarmUnsafeAutomation(error);
        }
    }
    // At most one durable transition per pass. Existing lifecycle methods
    // remain the only admission, start and release authorities. Stop/failed
    // recovery is deliberately manual; this never retries an uncertain job.
    tickAutomation() {
        if(this.softwareMaintenance)
            return this.automationStatus();
        if(!this.automation.enabled&&this.state.automation_restart) {
            this.restoreOptedInAutomation();
            // Recovery only arms the session. Never dispatch a new Start in
            // the same tick that first confirms restarted native ownership.
            return this.automationStatus();
        }
        const session=this.automation;
        if(!session.enabled)return this.automationStatus();
        session.last_tick_at=now();
        const transitioned=message=>{
            session.last_action=message;
            session.last_transition_at=now();
            session.waiting_reason=null;
            return this.automationStatus();
        };
        try {
            const snapshot=this.snapshot();
            const selected=snapshot.machines.filter(m=>
                session.machine_ids.includes(m.id));
            if(!this.reconcileAutomationContinuity(Date.now()))return this.automationStatus();
            const unsafe=snapshot.jobs.find(j=>
                session.machine_ids.includes(j.assigned_machine_id)&&
                !j.capacity_released_at&&
                ['unverified','failed'].includes(j.status));
            if(unsafe)throw Error('Job '+unsafe.id+' requires operator review before further automatic execution.');
            const complete=snapshot.jobs.find(j=>
                session.managed_job_ids.includes(j.id)&&
                session.machine_ids.includes(j.assigned_machine_id)&&
                !j.capacity_released_at&&j.execution_updated_at&&
                ['finished','stopped'].includes(j.status)&&
                snapshot.reservations.some(l=>l.id===j.lease_id&&
                    l.job_id===j.id&&l.project_id===j.project_id&&
                    l.machine_id===j.assigned_machine_id&&
                    l.issued_by==='experiment-hub'&&l.status==='acknowledged'));
            if(complete) {
                const blocked=snapshot.jobs.find(j=>
                    j.status==='waiting_predecessor'&&
                    (j.continuation_of_job_id===complete.id||
                     j.after_job_id===complete.id)&&
                    (!independentSequenceComplete(complete)||
                     (j.continuation_of_job_id===complete.id&&
                      !checkpointContinuationComplete(complete))));
                this.releaseLease({lease_id:complete.lease_id,confirm_release:true});
                session.managed_job_ids=session.managed_job_ids.filter(id=>id!==complete.id);
                if(blocked)throw Error('Job '+complete.id+
                    ' ended without an eligible stage handoff; stage '+
                    blocked.id+' is blocked after capacity release. Review the '+
                    (independentSequenceComplete(complete)
                        ?'resumable checkpoint proof.':'evaluation completion or manual Stop.'));
                return transitioned('Released verified capacity: '+complete.project_id+
                    ' / '+(complete.configuration_name||complete.id.slice(-8))+'.');
            }
            // A native terminal report can release capacity before the
            // scheduler observes it if release-on-terminal was enabled.
            const releasedParents=new Map(snapshot.jobs.filter(parent=>
                (parent.automation_start_session_id===session.session_id||
                 session.managed_job_ids.includes(parent.id))&&
                parent.capacity_released_at&&
                ['finished','stopped'].includes(parent.status))
                .map(parent=>[parent.id,parent]));
            const blocked=snapshot.jobs.find(j=>{
                if(j.status!=='waiting_predecessor')return false;
                const parent=releasedParents.get(
                    j.continuation_of_job_id||j.after_job_id);
                return Boolean(parent&&
                    (!independentSequenceComplete(parent)||
                     (j.continuation_of_job_id&&
                      !checkpointContinuationComplete(parent))));
            });
            if(blocked)throw Error('Job '+
                (blocked.continuation_of_job_id||blocked.after_job_id)+
                ' released capacity without an eligible stage handoff; stage '+
                blocked.id+' requires operator review.');
            let wanWaitingReason=null;
            // Fulfill at most one frozen candidate decision per pass.
            // Evaluation/checkpoint mismatches remain visible and cannot
            // silently promote a different native model.
            for(const plan of snapshot.candidate_selections||[]) {
                if(plan.status!=='waiting')continue;
                const candidates=plan.candidate_job_ids.map(id=>
                    snapshot.jobs.find(job=>job.id===id));
                const bad=candidates.some(j=>!j||
                    ['failed','unverified','cancelled'].includes(j.status));
                const completed=candidates.every(j=>j&&
                    ['finished','stopped'].includes(j.status)&&
                    j.capacity_released_at);
                if(!bad&&!completed)continue;
                if(!bad&&candidates.some(j=>missingFinalEvaluationRules(j).length)&&
                    Date.now()-Math.max(...candidates.map(j=>Date.parse(j.capacity_released_at)))<
                        FINAL_EVALUATION_GRACE_MS)
                    continue;
                try {
                    const decision=this.rankCandidates({
                        candidate_job_ids:plan.candidate_job_ids});
                    if(plan.reuse_wan_group===true) {
                        const parent=candidates.find(job=>job?.id===decision.winner_job_id);
                        const layout=beesCandidateWanRequest(snapshot,parent,plan);
                        const blocked=beesCandidateWanCapacityBlock(snapshot,layout,session);
                        if(blocked) {
                            wanWaitingReason=blocked;
                            continue;
                        }
                    }
                    const result=this.queueBestCandidate({...plan,
                        selection_plan_id:plan.id,
                        expected_winner_job_id:decision.winner_job_id,
                        confirm_queue:true});
                    return transitioned('Promoted best evaluated '+plan.project_id+
                        ' candidate '+decision.winner_job_id+
                        '; queued exact-model continuation '+result.job.id+'.');
                }catch(error) {
                    const next=copy(this.state);
                    const current=(next.candidate_selections||[])
                        .find(item=>item.id===plan.id);
                    if(current&&current.status==='waiting') {
                        current.status='needs_review';
                        current.error=String(error.message||error).slice(0,200);
                        current.resolved_at=now();
                        this.commit(next);
                    }
                    throw Error('Candidate selection '+plan.id+
                        ' needs review: '+String(error.message||error));
                }
            }
            // Frozen group plans have their own all-member atomic Start
            // gate. Generic queue automation must neither issue an early
            // Start for a collector nor race the approved learner barrier.
            const reservedForGroupStarts=new Set([
                ...(this.state.bundle_start_plans||[])
                    .filter(plan=>['pending','needs_review'].includes(plan.status))
                    .flatMap(plan=>plan.member_job_ids),
                ...(this.state.distributed_group_plans||[])
                    .filter(plan=>['pending','needs_review'].includes(plan.status))
                    .flatMap(plan=>[plan.learner_job_id,...plan.collector_job_ids]),
                ...(this.state.distributed_launch_plans||[])
                    .filter(plan=>plan.status==='pending')
                    .map(plan=>plan.learner_job_id),
            ]);
            const pending=snapshot.jobs.filter(j=>
                !reservedForGroupStarts.has(j.id)&&
                j.adapter==='unconfigured'&&j.status==='waiting_adapter'&&
                !['bees','ants'].includes(j.project_id)&&
                !predecessorBlock(snapshot,j));
            // Claims and starts can become eligible at different times,
            // so fairness needs an independent cursor for each operation.
            const pendingStarts=fairPending(pending,session.last_started_project_id);
            const pendingClaims=fairPending(pending,session.last_claimed_project_id);
            const blockedMachines=new Set(snapshot.jobs.filter(j=>
                ['stop_requested','unverified','failed'].includes(j.status)&&
                !j.capacity_released_at).map(j=>j.assigned_machine_id));
            // A coordinator Start authorization is durable and can outlive
            // the next scheduler pass. Wait for its native acknowledgement
            // before authorizing another service launch on the same host.
            const startingMachines=new Set(snapshot.jobs.filter(j=>
                ['start_requested','launch_requested'].includes(j.status)&&
                !j.capacity_released_at).map(j=>j.assigned_machine_id));
            // An automatically selected WAN winner is one atomic bundle,
            // not a set of independent queued jobs. Only the current armed
            // session may launch it, and only after every original claim is ready.
            const automaticWanGroups=(snapshot.candidate_selections||[])
                .filter(plan=>plan.status==='queued'&&plan.reuse_wan_group===true&&
                    plan.promoted_bundle_id)
                .map(plan=>snapshot.jobs.filter(job=>
                    job.resource_bundle?.id===plan.promoted_bundle_id)
                    .sort((a,b)=>a.resource_bundle.index-b.resource_bundle.index))
                .filter(members=>members.length>1&&members[0]?.project_id==='bees_native'&&
                    members.length===members[0].resource_bundle.size&&
                    members.every(job=>job.status==='waiting_adapter'&&!job.dispatch_id&&job.lease_id&&
                        !reservedForGroupStarts.has(job.id)&&
                        this.automationSessionCurrent(session.session_id,job.assigned_machine_id)));
            for(const members of automaticWanGroups) {
                if(members.some(job=>blockedMachines.has(job.assigned_machine_id)||
                    startingMachines.has(job.assigned_machine_id)||
                    job.resources.gpu_count>0&&!session.start_qualified_gpu||
                    job.native_start_readiness?.eligible!==true))continue;
                this.authorizeResourceBundle({
                    bundle_id:members[0].resource_bundle.id,
                    expected_job_ids:members.map(job=>job.id),
                    confirm_start:true,release_on_terminal:true,
                },'automation');
                session.managed_job_ids.push(...members.map(job=>job.id));
                session.last_started_project_id='bees_native';
                return transitioned('Authorized all '+members.length+
                    ' Bees WAN winner continuation members as one verified bundle.');
            }
            for(const job of pendingStarts) {
                if(beesWanJob(job)||
                    (job.resources.gpu_count!==0&&!session.start_qualified_gpu)||!job.lease_id||
                    !session.machine_ids.includes(job.assigned_machine_id)||
                    blockedMachines.has(job.assigned_machine_id)||
                    startingMachines.has(job.assigned_machine_id)||
                    job.native_start_readiness?.eligible!==true)continue;
                this.authorizeStart({job_id:job.id,confirm_start:true},'automation');
                session.managed_job_ids.push(job.id);
                session.last_started_project_id=job.project_id;
                return transitioned('Authorized '+(job.resources.gpu_count?job.resources.gpu_mode+' GPU':'CPU-only')+
                    ' Start: '+job.project_id+
                    ' / '+(job.configuration_name||job.id.slice(-8))+'.');
            }
            const capable=selected.filter(m=>!blockedMachines.has(m.id)&&
                ['linux','win32'].includes(m.agent_platform)&&
                (m.agent_platform!=='linux'||
                    (m.execution_capabilities?.cgroup_v2_detected===true&&
                     ['cpu','memory'].every(c=>
                        m.execution_capabilities?.cgroup_controllers.includes(c)))));
            const overcommitted=new Set(selected.filter(m=>m.capacity_overcommitted).map(m=>m.id));
            const queuedLeases=new Set(pending.map(job=>job.lease_id));
            session.claimed_lease_ids=session.claimed_lease_ids.filter(id=>queuedLeases.has(id));
            // Reserved WAN groups came from an approved winner decision;
            // the current session must still separately opt into GPU probes.
            if(session.claim_exclusive_gpu&&session.probe_exclusive_gpu)
                session.claimed_lease_ids=[...new Set([...session.claimed_lease_ids,
                    ...automaticWanGroups.flatMap(members=>members
                        .filter(job=>job.resources.gpu_count>0).map(job=>job.lease_id))])];
            const owned=new Set(session.claimed_lease_ids);
            const canHostJob=(machine,job)=>
                machine.installed_projects?.includes(job.project_id)&&
                supportsEvaluation(machine.evaluation_suites,job)&&
                supportsJobRuntime(machine,job)&&
                (job.resources.gpu_count===0||
                    machine.gpu_projects?.includes(job.project_id)&&
                    (machine.agent_platform==='linux'
                        ?(job.resources.gpu_count>=2
                            ?job.resources.gpu_mode==='exclusive'&&(
                                beesSplitGpu(job,machine)||job.project_id==='courier'&&job.resources.gpu_count<=8||
                                job.project_id==='tinybrains'&&
                                    job.resources.gpu_count===2&&
                                    job.frozen_parameters?.device==='dual'&&
                                    machine.tinybrains_dual_gpu_profiles
                                        ?.includes(job.frozen_parameters.profile)||
                                job.project_id==='tinybrains'&&
                                    job.resources.gpu_count>=3&&
                                    job.resources.gpu_count<=8&&
                                    job.frozen_parameters?.device==='multi'&&
                                    machine.tinybrains_multi_gpu_profiles
                                        ?.includes(job.frozen_parameters.profile))
                            :job.resources.gpu_count===1&&
                                (job.resources.gpu_mode==='exclusive'||
                                    job.resources.gpu_mode==='shared'&&
                                        machine.gpu_shared_projects?.includes(job.project_id)))&&
                            linuxGpuQualificationSupported(machine,job.resources.gpu_count)
                        :machine.agent_platform==='win32'&&
                            machine.gpu_inventory_source==='nvidia-smi-v1'&&
                            machine.observed_gpus?.length>=job.resources.gpu_count&&
                            (job.resources.gpu_count===1||
                                job.project_id==='courier'&&
                                job.resources.gpu_count<=8&&
                                job.resources.gpu_mode==='exclusive'||
                                job.project_id==='tinybrains'&&
                                job.resources.gpu_count===2&&
                                job.frozen_parameters?.device==='dual'&&
                                machine.tinybrains_dual_gpu_profiles
                                    ?.includes(job.frozen_parameters.profile)||
                                job.project_id==='tinybrains'&&
                                job.resources.gpu_count>=3&&
                                job.resources.gpu_count<=8&&
                                job.frozen_parameters?.device==='multi'&&
                                machine.tinybrains_multi_gpu_profiles
                                    ?.includes(job.frozen_parameters.profile))&&
                            (job.resources.gpu_mode!=='shared'||
                                machine.gpu_shared_projects?.includes(job.project_id))));
            const eligibleHosts=job=>capable.filter(machine=>
                canHostJob(machine,job)&&distributedRolloutHost(snapshot,job,machine));
            if(session.rebalance_queued) {
                for(const job of pendingClaims) {
                    if(!owned.has(job.lease_id)||job.dispatch_id||
                        job.continuation_machine_id||job.resource_bundle)
                        continue;
                    const gpu=job.resources.gpu_count!==0;
                    // Keep any already requested or observed probe with its claim.
                    if(gpu&&job.gpu_qualification?.lease_id===job.lease_id)continue;
                    const source=selected.find(m=>m.id===job.assigned_machine_id);
                    const lease=snapshot.reservations.find(l=>l.id===job.lease_id);
                    if(!source||!lease)continue;
                    const gpuUnavailable=gpu&&physicalGpuBindings(source,{
                        gpu_inventory_source:source.gpu_inventory_source,
                        gpu_devices:source.observed_gpus,
                    },lease.resources,lease.gpu_bindings)===null;
                    const currentBinding=lease.gpu_bindings?.[0];
                    const observedGpu=currentBinding?source.observed_gpus?.find(g=>
                        g.pci_address===currentBinding.pci_address):null;
                    const physicalBlock=startHeadroom(job.resources,
                        source.reported_available_ram_mb,observedGpu);
                    if(!overcommitted.has(source.id)&&!gpuUnavailable&&
                        !physicalBlock&&canHostJob(source,job))
                        continue;
                    const eligible=eligibleHosts(job).filter(m=>
                        m.id!==source.id&&!overcommitted.has(m.id));
                    const chosen=allocationChoice(eligible,snapshot.reservations,job,
                        null,[],undefined,snapshot,this.throughputHistory);
                    if(!chosen||chosen.observed_headroom_block)continue;
                    const moved=this.moveJobClaim({job_id:job.id,expected_lease_id:job.lease_id,
                        machine_id:chosen.machine_id,confirm_move:true});
                    session.claimed_lease_ids=session.claimed_lease_ids
                        .filter(id=>id!==moved.released_lease_id).concat(moved.lease_id);
                    return transitioned('Moved queued '+(gpu?'GPU':'CPU')+' claim from '+job.assigned_machine_id+
                        ' to '+moved.machine_id+'; awaiting a new receipt.');
                }
            }
            if(session.probe_exclusive_gpu) {
                for(const job of pendingClaims) {
                    if(!(job.resources.gpu_count===1||beesSplitGpu(job)||
                            job.project_id==='tinybrains'&&
                                job.resources.gpu_count>=2&&job.resources.gpu_count<=8||
                            job.project_id==='courier'&&
                                job.resources.gpu_count>=2&&job.resources.gpu_count<=8)||
                        !(job.resources.gpu_mode==='exclusive'||
                            job.resources.gpu_mode==='shared'&&
                                snapshot.machines.find(m=>m.id===job.assigned_machine_id)
                                    ?.gpu_shared_projects?.includes(job.project_id))||
                        !owned.has(job.lease_id)||
                        job.gpu_qualification?.lease_id===job.lease_id||
                        startingMachines.has(job.assigned_machine_id))
                        continue;
                    const machine=capable.find(m=>m.id===job.assigned_machine_id);
                    const lease=snapshot.reservations.find(l=>l.id===job.lease_id);
                    // Linux alone has a kernel device-denial probe.
                    // Windows CUDA uses a PCI/UUID-pinned cooperative lease
                    // and must never dispatch a Linux-only probe.
                    if(machine?.agent_platform!=='linux'||
                        job.project_id==='bees_native'&&machine.design_catalog?.bees_native?.docker_gpu_start===true||
                        !machine.gpu_projects?.includes(job.project_id)||
                        !linuxGpuQualificationSupported(machine,job.resources.gpu_count)||
                        !lease?.receipt_fresh)
                        continue;
                    this.requestGpuQualification({job_id:job.id,confirm_qualify:true},'automation');
                    return transitioned('Requested GPU access probe on '+machine.id+
                        ' for '+job.configuration_name+'.');
                }
            }
            const claimable=job=>{
                const r=job.resources;
                return !beesWanJob(job)&&!job.lease_id&&r.ram_mb>=128&&(
                    r.gpu_count===0&&!(r.gpus||[]).length||
                    session.claim_exclusive_gpu&&(
                        r.gpu_count===1&&['exclusive','shared'].includes(r.gpu_mode)||beesSplitGpu(job)||
                        r.gpu_count===2&&r.gpu_mode==='exclusive'&&
                            job.project_id==='tinybrains'&&
                            job.frozen_parameters?.device==='dual'||
                        r.gpu_count>=2&&r.gpu_count<=8&&
                            r.gpu_mode==='exclusive'&&job.project_id==='courier'||
                        r.gpu_count>=3&&r.gpu_count<=8&&
                            r.gpu_mode==='exclusive'&&
                            job.project_id==='tinybrains'&&
                            job.frozen_parameters?.device==='multi'));
            };
            for(const [index,job] of pendingClaims.entries()) {
                if(!claimable(job))continue;
                // Keep the fair project order while preserving sole fitting
                // hosts for later CPU or exclusive GPU jobs.
                const following=pendingClaims.slice(index+1).filter(claimable);
                const chosen=allocationChoice(eligibleHosts(job),snapshot.reservations,
                    job,null,following,eligibleHosts,snapshot,this.throughputHistory);
                if(!chosen)continue;
                const result=this.allocateJobs({
                    all_projects:true,job_ids:[job.id],
                    machine_id:chosen.machine_id,
                    selected_gpus:chosen.suggested_gpus,
                    confirm_allocate:true,
                });
                if(result.results[0]?.status!=='claimed')
                    throw Error('Selected placement did not produce an atomic claim.');
                if(session.rebalance_queued||job.resources.gpu_count!==0&&session.probe_exclusive_gpu)
                    session.claimed_lease_ids.push(result.results[0].lease_id);
                session.last_claimed_project_id=job.project_id;
                return transitioned((job.resources.gpu_count
                    ?'Claimed '+job.resources.gpu_mode+' GPU: ':'Claimed CPU/RAM: ')+
                    job.project_id+' / '+
                    (job.configuration_name||job.id.slice(-8))+
                    ' on '+chosen.machine_id+'; awaiting agent receipt.');
            }
            const manualComplete=snapshot.jobs.some(j=>
                session.machine_ids.includes(j.assigned_machine_id)&&
                !session.managed_job_ids.includes(j.id)&&!j.capacity_released_at&&
                ['finished','stopped'].includes(j.status)&&j.lease_id);
            session.waiting_reason=wanWaitingReason||(manualComplete
                ?'Completed jobs outside this automation session retain capacity until manually released.'
                :overcommitted.size
                    ?'Outstanding claims exceed CPU/RAM capacity on '+[...overcommitted].join(', ')+
                        '; move idle claims or release verified capacity.'
                    :session.start_qualified_gpu||session.claim_exclusive_gpu
                        ?'Awaiting capacity, agent receipts or a platform-specific GPU authorization.'
                        :'No eligible CPU-only transition; awaiting agent receipts or available capacity.');
            return this.automationStatus();
        }catch(error) {
            // An ambiguous state must never provoke repeated automatic
            // dispatches. Native services and claims remain untouched.
            this.disarmUnsafeAutomation(error);
            return this.automationStatus();
        }
    }
    // Only the local Bees scheduler opts in, after inspecting the durable queue.
    evaluationTargets(projectId,machineId,suiteId,includeTerminalBeesQueue=false) {
        this.project(projectId);
        if(projectId==='ants')return [];
        if(!ID.test(machineId||'')||!ID.test(suiteId||'')||
            !this.state.machines.some(machine=>machine.id===machineId))
            throw Error('Select a registered machine and evaluation suite.');
        const report=this.agentReports.get(machineId);
        const age=Date.now()-(report?.received_ms??0);
        // A persisted "running" record is not proof the worker is still
        // present. This is a read-only evaluator worklist, not a native
        // service or checkpoint authority.
        if(!report?.local_executor||age<0||age>=AGENT_HEARTBEAT_TTL_MS||
            !report.installed_projects?.includes(projectId)||
            !report.evaluation_suites?.[projectId]?.includes(suiteId))
            return [];
        const observedAt=Date.now();
        const snapshot=this.snapshot();
        return snapshot.jobs.filter(job=>{
            // Native liveness is per dispatch, not inferred from a fresh
            // agent heartbeat. Use the same 45-second observation window as
            // Monitor so a busy but uninspected service cannot remain
            // indefinitely eligible for independent evaluation.
            const observed=this.executionTelemetry.get(job.id);
            const age=observedAt-Date.parse(observed?.at||'');
            return job.project_id===projectId&&job.assigned_machine_id===machineId&&
                evaluationRules(activeEvaluation(job)).some(rule=>rule.suite_id===suiteId)&&
                UUID.test(job.dispatch_id||'')&&UUID.test(job.artifact_lineage_root_id||job.id)&&
                ((finalEvaluationPending(snapshot,job,observedAt,this.evaluationHistory)||
                    beesEvaluationArchivePending(job,observedAt)||
                    includeTerminalBeesQueue&&projectId==='bees_native'&&
                    ['finished','stopped','failed'].includes(job.status))&&snapshot.reservations.some(lease=>
                    lease.id===job.lease_id&&lease.job_id===job.id&&lease.machine_id===machineId&&
                    (lease.status==='released'&&lease.released_at||
                     lease.status==='acknowledged'&&verifiedTinyBrainsTerminal(job)))||
                (job.status==='running'&&observed?.dispatch_id===job.dispatch_id&&
                observed?.agent_instance_id===report.instance_id&&
                observed?.state==='running'&&
                age>=0&&age<AGENT_HEARTBEAT_TTL_MS));
        }).map(job=>{
            const policy=activeEvaluation(job);
            const rule=evaluationRules(policy)
                .find(candidate=>candidate.suite_id===suiteId);
            const frozenSuite=rule.suite_sha256||
                (!automaticCurriculumEvaluation(job)?job.evaluation_suite_definitions?.[rule.suite_id]:null);
            const requiredSet=requiredEvaluationSuiteSets(job)
                .find(set=>set.includes(suiteId));
            return {job_id:job.id,dispatch_id:job.dispatch_id,
                artifact_lineage_root_id:job.artifact_lineage_root_id||job.id,
                ...(frozenSuite?{suite_sha256:frozenSuite}:{}),
                ...(job.capacity_released_at||verifiedTinyBrainsTerminal(job)
                    ?{final_checkpoint_sha256:job.checkpoint_model_sha256}:{}),
                ...(terminalTinyBrainsBacklog(job)?{
                    drain_checkpoint_backlog:true,
                    ...(job.evaluation_monitor.include_final===false?{include_final:false}:{}),
                }:{}),
                ...((job.capacity_released_at||verifiedTinyBrainsTerminal(job))&&
                    Number.isSafeInteger(job.final_progress?.steps_completed)
                    ?{final_steps_completed:job.final_progress.steps_completed}:{}),
                // The poller can advance its receipt cursor only after
                // the preceding observation has reached the fsynced Hub
                // archive. A bounded candidate cache is not an ACK.
                archived_evaluation:this.evaluationHistory.latestAccepted(
                    job,rule.suite_id),
                min_trials:rule.min_trials,
                min_success_rate:job.evaluation_monitor?0:rule.min_success_rate,
                ...(job.evaluation_monitor?{
                    monitor_only:true,
                    ...(projectId==='tinybrains'&&!job.evaluation_stop&&
                        job.evaluation_monitor.regression_alert?.stop_on_regression!==true
                        ?{gpu_strength_allowed:true}:{}),
                    ...((rule.min_minutes_between_evaluations||
                        job.evaluation_monitor.min_minutes_between_evaluations)
                        ?{min_minutes_between_evaluations:
                            rule.min_minutes_between_evaluations||
                                job.evaluation_monitor.min_minutes_between_evaluations}:{}),
                    every_n_checkpoints:rule.every_n_checkpoints||
                        job.evaluation_monitor.every_n_checkpoints||1,
                    ...(job.evaluation_monitor.include_baseline===false
                        ?{include_baseline:false}:{}),
                }:{}),
                required_suite_ids:requiredSet};
        });
    }
    hasPendingFinalEvaluations(jobId=null) {
        const snapshot=this.snapshot(),observedAt=Date.now();
        return snapshot.jobs.some(job=>(jobId===null||job.id===jobId)&&
            finalEvaluationPending(snapshot,job,observedAt,this.evaluationHistory));
    }
    // Historical audits are read-only comparison sources, not native jobs.
    // Keep them out of lifecycle, scheduling, reservation and promotion state.
    historicalEvaluations() {
        return this.evaluationHistory.historicalJobs();
    }
    importHistoricalEvaluation(value) {
        if(!value||value.project_id!=='tinybrains'||
            !this.state.projects.some(p=>p.id==='tinybrains'))
            throw Error('Historical evaluation imports require a registered TinyBrains project.');
        return this.evaluationHistory.importHistorical(value,this.state.jobs.map(j=>j.id));
    }
    progressComparison(projectId,jobIds=null,known=new Map(),checkpointsOnly=false) {
        this.project(projectId);
        let comparisonJobs=jobIds!==null&&['bees_native','bees_rollout'].includes(projectId)
            ?this.state.jobs:[...this.state.jobs,...this.historicalEvaluations()];
        let revisions=null,unchanged=null;
        if(jobIds!==null) {
            const selected=new Set(jobIds);
            comparisonJobs=comparisonJobs.filter(job=>
                job.project_id===projectId&&selected.has(job.id));
            if(checkpointsOnly)return {
                evaluations:this.evaluationHistory.snapshot(projectId,comparisonJobs,true).samples,
            };
            // Tokens are valid only for this coordinator lifetime. A restart,
            // recovery or archive replacement cannot certify an old response.
            this.comparisonEpoch??=crypto.randomUUID();
            revisions={};unchanged=[];
            comparisonJobs=comparisonJobs.filter(job=>{
                const evaluation=this.evaluationHistory.revision(job);
                if(evaluation===null)return true;
                const token=crypto.createHash('sha256').update(JSON.stringify([
                    this.comparisonEpoch,job.id,
                    this.progressHistory.revision(job.id),evaluation,
                    job.evaluation_monitor,job.evaluation_suite_definitions,
                ])).digest('hex');
                revisions[job.id]=token;
                if(known.get(job.id)!==token)return true;
                unchanged.push(job.id);
                return false;
            });
        }
        const chart=this.progressHistory.snapshot(projectId,
            jobIds===null?this.state.jobs:comparisonJobs);
        const evaluations=this.evaluationHistory.snapshot(projectId,comparisonJobs);
        return {...chart,evaluations:evaluations.samples,
            evaluation_regressions:evaluations.regressions,
            evaluation_diagnostics:evaluations.diagnostics,
            evaluation_open_diagnostics:evaluations.open_diagnostics,
            evaluation_storage_warning:evaluations.storage_warning,
            ...(revisions===null?{}:{comparison_revisions:revisions,
                comparison_unchanged:unchanged})};
    }
    // These are conservative coordinator-side claims, NOT operating system
    // isolation or an authorization to execute a workload.
    // Build an offer in a caller-owned registry copy. A batch of job claims
    // can then be durably committed together or not at all.
    offerIn(next, projectId, machineId, wanted, jobId = null,
        machine=this.snapshot().machines.find(m=>m.id===machineId)) {
        const project=this.project(projectId);
        if(this.softwareMaintenance)
            throw Error('Local software release maintenance is in progress; new allocations are paused.');
        if(project.id==='ants')
            throw Error('Ants-v2 Hub integration is retired; no new capacity claims.');
        if(!machine || machine.id!==machineId || machine.status!=='connected')
            throw Error('Machine must have a currently authenticated agent.');
        if(machine.software_update_blocked)
            throw Error(softwareActivationBlock(this.snapshot(),machine.id)||
                'Machine software update is activating; new leases are blocked.');
        const activation=machine.design_catalog?.[project.id]?.activation_status;
        if(['bees_native','bees_rollout'].includes(project.id)&&
            activation&&activation!=='active')
            throw Error('New Bees claims are paused while the selected Unity release is being activated on '+machine.id+'.');
        const place=resourcePlacements([machine],next.reservations,wanted)[0];
        if(!place.online || !place.capacity_fits)
            throw Error('Requested capacity is unavailable on this machine.');
        if(next.reservations.filter(r=>
            ['active','offered','acknowledged'].includes(r.status)).length>=100)
            throw Error('Maximum simultaneous coordination claims reached.');
        const lease={
            id:crypto.randomUUID(),issued_by:'experiment-hub',
            project_id:project.id,machine_id:machine.id,
            status:'offered',created_at:now(),acknowledged_at:null,
            released_at:null,
            resources:{...wanted,gpus:place.suggested_gpus},
            gpu_bindings:place.suggested_gpus.map(id=>{
                const observed=machine.verified_gpus?.find(g=>g.id===id);
                if(!observed||!PCI.test(observed.pci_address))
                    throw Error('Cannot freeze physical GPU identity at lease allocation.');
                return {id,pci_address:observed.pci_address,
                    vram_mb:observed.vram_mb,
                    ...(observed.cuda_uuid?{cuda_uuid:observed.cuda_uuid}:{})};
            }),
        };
        if(jobId!==null)lease.job_id=jobId;
        // Terminal jobs still need their original lease to prove native
        // ownership on continuation, dependency creation and report replay.
        const retainedJobLeases=new Set(next.jobs
            .filter(job=>job.capacity_released_at&&job.lease_id)
            .map(job=>job.lease_id));
        const standaloneHistory=next.reservations.filter(r=>
            r.status==='released'&&!retainedJobLeases.has(r.id)).slice(-100);
        next.reservations=next.reservations.filter(r=>
            r.status!=='released'||retainedJobLeases.has(r.id))
            .concat(standaloneHistory,lease);
        return lease;
    }
    // A local independent evaluator uses the same durable capacity ledger
    // as native training. Offers reserve capacity before Docker starts.
    evaluatorGpuLease(value) {
        if(!object(value)||!ID.test(String(value.machine_id||''))||
            !['acquire','release'].includes(value.action))
            throw Error('Invalid local evaluator GPU reservation request.');
        const next=copy(this.state);
        const existing=next.reservations.find(lease=>
            lease.machine_id===value.machine_id&&lease.evaluator_owner==='tinybrains-local'&&
            ['offered','acknowledged'].includes(lease.status));
        if(value.action==='release') {
            if(existing) {
                if(existing.id!==value.lease_id)
                    throw Error('Evaluator reservation identity differs.');
                this.releaseIn(next,existing);
                this.commit(next);
                this.leaseReceipts.delete(existing.id);
            }
            return {released:true};
        }
        if(existing)return copy(existing);
        const machine=this.snapshot().machines.find(m=>m.id===value.machine_id);
        if(machine?.agent_platform!=='linux'||
            !machine.installed_projects?.includes('tinybrains'))
            return {unavailable:true};
        const wanted=resourceRequest({cpus:2,ram_mb:8192,gpu_count:1,
            min_gpu_vram_mb:8192});
        if(this.softwareMaintenance||machine.software_update_blocked||
            !resourcePlacements([machine],next.reservations,wanted)[0]?.capacity_fits)
            return {unavailable:true};
        const lease=this.offerIn(next,'tinybrains',machine.id,wanted,null,machine);
        lease.evaluator_owner='tinybrains-local';
        this.commit(next);
        return copy(lease);
    }
    // Operator scheduling controls are durable and do not mutate frozen evaluation
    // policies, receipts, or native trainer state.
    beesEvaluationControl(value) {
        if(!object(value)||value.confirm_action!==true)
            throw Error('Explicit Bees evaluator confirmation required.');
        const next=copy(this.state);
        const controls=next.bees_evaluation_control??={};
        switch(value.action) {
        case 'pause-scheduling':
            controls.paused=true;break;
        case 'resume-scheduling':
            controls.paused=false;break;
        case 'set-priority':
            if(!['training','evaluation'].includes(value.priority))
                throw Error('Select training or evaluation priority.');
            controls.priority=value.priority;break;
        case 'pause-job':
        case 'resume-job':
        case 'cancel-current': {
            const job=next.jobs.find(j=>j.id===value.job_id&&
                j.project_id==='bees_native'&&j.dispatch_id&&activeEvaluation(j));
            if(!job)throw Error('Select a dispatched Bees job with a frozen evaluation policy.');
            const leases=next.reservations.filter(l=>l.evaluator_owner==='bees-local'&&
                l.evaluator_job_id===job.id&&['offered','acknowledged'].includes(l.status));
            if(value.action==='resume-job'&&leases.some(l=>l.evaluator_cancel_requested_at))
                throw Error('Wait for verified evaluator shutdown before resuming.');
            if(value.action==='cancel-current') {
                const lease=leases.find(l=>l.id===value.lease_id&&
                    l.evaluator_dispatch_id===job.dispatch_id);
                if(!lease)throw Error('The selected evaluation is no longer active. Refresh its status.');
                lease.evaluator_cancel_requested_at??=now();
            }
            job.bees_evaluation_paused=value.action!=='resume-job';
            break;
        }
        default:throw Error('Unknown Bees evaluator action.');
        }
        this.commit(next);
        return {accepted:true};
    }
    beesEvaluationBlock(machineId,jobId) {
        const controls=this.state.bees_evaluation_control||{};
        if(controls.paused===true)return 'Automatic Bees evaluations are paused.';
        if(this.state.jobs.find(j=>j.id===jobId)?.bees_evaluation_paused===true)
            return 'Evaluation scheduling for this run is paused.';
        const machine=this.snapshot().machines.find(m=>m.id===machineId);
        const activation=machine?.design_catalog?.bees_native?.activation_status;
        if(activation==='pending'||activation==='failed')
            return 'Waiting for the selected Bees Unity release to activate before scheduling another evaluation.';
        // Do not consume capacity needed by a currently placeable training job.
        // An already running evaluator is not preempted by a priority change.
        if(controls.priority==='training') {
            const snapshot=this.snapshot();
            const machine=snapshot.machines.find(m=>m.id===machineId);
            if(machine&&snapshot.jobs.some(job=>
                ['bees_native','tinybrains','courier'].includes(job.project_id)&&
                job.status==='waiting_adapter'&&!job.lease_id&&
                !predecessorBlock(snapshot,job)&&
                allocationChoice([machine],snapshot.reservations,job,machineId,
                    [],()=>[machine],snapshot,this.throughputHistory)))
                return 'Training priority: a pending training job fits this machine.';
        }
        return null;
    }
    // Local coordinator-owned CPU evaluator. The reservation is separate
    // from the learner's job claim and survives coordinator restarts.
    reserveBeesEvaluator(machineId,jobId,suiteId,caseCount,imageId,includeTerminalBeesQueue=false) {
        if(!UUID.test(String(jobId||''))||!ID.test(String(machineId||''))||
            !ID.test(String(suiteId||''))||!Number.isSafeInteger(caseCount)||
            caseCount<1||caseCount>768||!/^sha256:[a-f0-9]{64}$/.test(imageId||''))
            throw Error('Invalid local Bees evaluator request.');
        if(this.beesEvaluationBlock(machineId,jobId))return null;
        const next=copy(this.state);
        if(next.reservations.some(lease=>lease.machine_id===machineId&&
            lease.evaluator_owner==='bees-local'&&lease.evaluator_job_id===jobId&&
            ['offered','acknowledged'].includes(lease.status)))
            return null;
        const machine=this.snapshot().machines.find(m=>m.id===machineId);
        const target=this.evaluationTargets('bees_native',machineId,suiteId,includeTerminalBeesQueue)
            .find(item=>item.job_id===jobId);
        if(!target||machine?.agent_platform!=='linux'||machine.native_preflight_passed!==true||
            this.softwareMaintenance||machine.software_update_blocked)return null;
        for(let workers=Math.min(caseCount,Math.floor((machine.cpus??machine.reported_cpus??0)/2)||caseCount);workers>=1;workers--) {
            const wanted=resourceRequest({cpus:workers*2,ram_mb:1024+3072*workers,gpu_count:0});
            if(!resourcePlacements([machine],next.reservations,wanted)[0]?.capacity_fits)continue;
            const lease=this.offerIn(next,'bees_native',machineId,wanted,null,machine);
            Object.assign(lease,{evaluator_owner:'bees-local',evaluator_job_id:jobId,
                evaluator_dispatch_id:target.dispatch_id,evaluator_suite_id:suiteId,
                evaluator_workers:workers,evaluator_image_id:imageId});
            this.commit(next);
            return copy(lease);
        }
        return null;
    }
    releaseBeesEvaluator(machineId,leaseId) {
        const next=copy(this.state);
        const lease=next.reservations.find(item=>item.id===leaseId&&
            item.machine_id===machineId&&item.evaluator_owner==='bees-local');
        if(!lease||!['offered','acknowledged'].includes(lease.status))
            throw Error('Independent Bees evaluator reservation identity differs.');
        this.releaseIn(next,lease);
        this.commit(next);
        this.leaseReceipts.delete(lease.id);
    }
    requestLease(value) {
        if(!object(value)||value.confirm_request!==true||
            !ID.test(String(value.machine_id||'')))
            throw Error('Select a machine and explicitly confirm the coordination lease.');
        const next=copy(this.state);
        const lease=this.offerIn(next,value.project_id,value.machine_id,
            resourceRequest(value.resources));
        this.commit(next);
        return {...copy(lease),receipt_fresh:false};
    }
    // Releasing a Hub-owned job claim also unassigns its unstarted job
    // in the same durable update, so job and lease can never disagree.
    releaseIn(next, lease) {
        if(!lease || lease.issued_by!=='experiment-hub' ||
            !['offered','acknowledged'].includes(lease.status))
            throw Error('Only an outstanding Hub coordination lease can be released.');
        if(lease.job_id) {
            const job=next.jobs.find(j=>j.id===lease.job_id);
            if(!job || job.lease_id!==lease.id||
                !['waiting_adapter','finished','failed','stopped'].includes(job.status))
                throw Error('Cannot release an unknown, active, or unverified managed job.');
            if(job.status==='waiting_adapter') {
                if(job.dispatch_id)throw Error('Cannot release a claim after native dispatch.');
                if(gpuProbeHoldsClaim(job))
                    throw Error('Wait for the offered GPU probe and verified cleanup before releasing its claim.');
                if(job.gpu_qualification?.status==='requested') {
                    job.gpu_qualification.status='cancelled';
                    job.gpu_qualification.diagnostic=
                        'Lease released before GPU access proof completed.';
                }
                delete job.pending_bees_bundle_start;
                job.lease_id=null;
                job.assigned_machine_id=null;
                job.assigned_at=null;
                job.status_reason='No allocation or trusted execution adapter is installed.';
            }else {
                // Retain historical machine and lease IDs for provenance after
                // a native terminal report has been received and reviewed.
                job.capacity_released_at=now();
                // Independent successors advance after a verified finish or
                // successful evaluation Stop. A checkpoint continuation may
                // also advance after evaluation Stop, but only if the native
                // supervisor verifies a checkpoint-preserving shutdown.
                // Manual Stops do not automatically advance any stage.
                if(independentSequenceComplete(job)) {
                    const children=next.jobs.filter(j=>
                        j.status==='waiting_predecessor'&&
                        (j.after_job_id===job.id||
                         (checkpointContinuationComplete(job)&&
                          j.continuation_of_job_id===job.id)));
                    if(children.length>1)throw Error(
                        'Multiple successor jobs claim one predecessor; refusing release.');
                    const child=children[0];
                    if(child?.continuation_of_job_id) {
                        if(child.project_id!==job.project_id||
                            child.artifact_lineage_root_id!==
                                (job.artifact_lineage_root_id||job.id)||
                            (job.continuation_machine_id&&
                                job.continuation_machine_id!==job.assigned_machine_id)||
                            (child.continuation_machine_id&&
                                child.continuation_machine_id!==job.assigned_machine_id))
                            throw Error('Prequeued stage lineage changed; refusing capacity release.');
                        child.continuation_machine_id=job.assigned_machine_id;
                        if(child.project_id==='bees_native'&&
                            SHA256.test(String(job.checkpoint_model_sha256||'')))
                            child.expected_parent_model_sha256=job.checkpoint_model_sha256;
                    }else if(child) {
                        if(child.after_job_id!==job.id||
                            child.continuation_of_job_id||
                            child.artifact_lineage_root_id!==child.id||
                            child.continuation_machine_id)
                            throw Error('Independent sequence identity changed; refusing capacity release.');
                    }
                    if(child) {
                        child.status='waiting_adapter';
                        child.status_reason=job.status==='stopped'
                            ?child.continuation_of_job_id
                                ?'Evaluation target met; checkpoint-preserving Stop and capacity release verified. The next stage can now be allocated and started.'
                                :'Independent evaluation target met; native Stop verified and capacity released. Separate allocation and Start remain required.'
                            :'Predecessor finished and released verified capacity; separate allocation and Start remain required.';
                        child.predecessor_ready_at=now();
                    }
                }
            }
        }
        lease.status='released';
        lease.released_at=now();
        return lease;
    }
    releaseLease(value) {
        if(!object(value)||value.confirm_release!==true||
            typeof value.lease_id!=='string')
            throw Error('Explicitly confirm which lease should be released.');
        const next=copy(this.state);
        const lease=next.reservations.find(x=>x.id===value.lease_id &&
            x.issued_by==='experiment-hub');
        if(!lease)throw Error('Hub-issued lease not found.');
        if(lease.evaluator_owner&&lease.status!=='released')
            throw Error('The independent evaluator owns this reservation until its container exits.');
        if(lease.status!=='released') {
            const job=next.jobs.find(item=>item.id===lease.job_id);
            if(job?.project_id==='bees_rollout'&&job.status==='waiting_adapter')
                this.cancelUnstartedJob(next,job,now());
            else this.releaseIn(next,lease);
            this.commit(next);
        }
        this.leaseReceipts.delete(lease.id);
        return {...copy(lease),receipt_fresh:false};
    }
    // Queue placement is operator-triggered and advisory, never a process launch.
    // All selected jobs, claim records, and linked IDs commit atomically.
    allocateJobs(value) {
        if(!object(value)||value.confirm_allocate!==true)
            throw Error('Explicitly confirm the advisory allocation.');
        const allProjects=value.all_projects===true;
        if(allProjects && value.project_id!=null)
            throw Error('Specify either all projects or one project.');
        const project=allProjects?null:this.project(value.project_id);
        if(project?.adapter==='bees')
            throw Error('Bees uses its existing coordinator, not Hub allocation.');
        if(project?.id==='ants')
            throw Error('Ants-v2 Hub integration is retired.');
        const requested=value.job_ids;
        if(requested!==undefined && (!Array.isArray(requested) ||
            requested.length<1 || requested.length>100 ||
            new Set(requested).size!==requested.length ||
            requested.some(id=>typeof id!=='string')))
            throw Error('Select 1–100 distinct pending job IDs.');
        const next=copy(this.state);
        const candidates=next.jobs.filter(j=>
            (allProjects||j.project_id===project.id) &&
            j.project_id!=='ants'&&j.adapter==='unconfigured'&&
            j.status==='waiting_adapter'&&!predecessorBlock(next,j)&&
            (requested===undefined || requested.includes(j.id)));
        // Fair interleaving across project queues, preserving FIFO within
        // each project. This is only a claim planner, not job execution.
        const jobs=fairPending(candidates);
        if(requested && jobs.length!==requested.length)
            throw Error('One or more selected jobs are unavailable or no longer pending.');
        if(!jobs.length)throw Error('No pending jobs to allocate.');
        if(value.machine_id!=null &&
            (!ID.test(String(value.machine_id))||jobs.length!==1))
            throw Error('A preferred machine may only be selected for one job.');
        // Used by the native queue optimizer to carry its exact physical
        // choice into an atomic offer. The real capacity planner and PCI
        // binding checks still revalidate the selected device IDs.
        if(value.selected_gpus!==undefined&&(
            jobs.length!==1||value.machine_id==null||
            !Array.isArray(value.selected_gpus)||
            value.selected_gpus.length!==jobs[0].resources.gpu_count||
            value.selected_gpus.some(id=>!ID.test(String(id)))||
            new Set(value.selected_gpus).size!==value.selected_gpus.length))
            throw Error('Selected GPUs must match one explicitly placed job.');
        const machines=this.snapshot().machines.filter(m=>m.status==='connected');
        const results=[];
        for(const [index,job] of jobs.entries()) {
            if(job.lease_id) {
                const lease=next.reservations.find(l=>l.id===job.lease_id &&
                    l.job_id===job.id && l.project_id===job.project_id &&
                    ['offered','acknowledged'].includes(l.status));
                if(!lease)throw Error('Job allocation ledger inconsistent; no changes committed.');
                results.push({job_id:job.id,machine_id:lease.machine_id,
                    lease_id:lease.id,status:'already_claimed'});
                continue;
            }
            const chosen=allocationChoice(machines,next.reservations,job,
                value.machine_id||null,jobs.slice(index+1),()=>machines,
                {machines,jobs:next.jobs},this.throughputHistory);
            if(!chosen) {
                results.push({job_id:job.id,machine_id:null,lease_id:null,
                    status:'insufficient_capacity',
                    reason:allocationBlockReason(machines,job,value.machine_id)});
                continue;
            }
            const lease=this.claimJobIn(next,job,chosen.machine_id,undefined,
                value.selected_gpus!==undefined
                    ?value.selected_gpus:chosen.suggested_gpus);
            results.push({job_id:job.id,machine_id:lease.machine_id,
                lease_id:lease.id,gpu_ids:lease.resources.gpus,status:'claimed'});
        }
        if(results.some(r=>r.status==='claimed'))this.commit(next);
        return {results,executable:false,
            note:'Coordination only: no process started or hardware limits enforced.'};
    }
    claimJobIn(next,job,machineId,machine,selectedGpus=null) {
        const host=machine||this.snapshot().machines.find(m=>m.id===machineId);
        if(!distributedRolloutHost({jobs:next.jobs,machines:this.snapshot().machines},job,host))
            throw Error('Remote collector must be placed on its learner-approved endpoint and distinct host.');
        if(job.project_id==='courier_lineage'&&
            !courierLineageHost({jobs:next.jobs,machines:this.snapshot().machines,
                reservations:next.reservations},job,host))
            throw Error('Courier lineage must be placed on its learner-approved endpoint and PPO slot.');
        const wanted=resourceRequest(job.resources);
        // The scheduler selected a precise verified device set. Carry
        // that choice into the atomic offer instead of recomputing the
        // machine's default GPU. Explicitly pinned job IDs are immutable.
        if(selectedGpus!==null) {
            if(!Array.isArray(selectedGpus)||
                selectedGpus.length!==wanted.gpu_count||
                new Set(selectedGpus).size!==selectedGpus.length||
                wanted.gpus.length&&
                    wanted.gpus.some((id,i)=>id!==selectedGpus[i]))
                throw Error('Selected GPU devices differ from the frozen job request.');
            wanted.gpus=selectedGpus.slice();
        }
        const lease=this.offerIn(next,job.project_id,machineId,
            wanted,job.id,host);
        job.lease_id=lease.id;
        job.assigned_machine_id=lease.machine_id;
        job.assigned_at=now();
        job.status_reason='Hub coordination capacity claimed; execution still blocked.';
        // The approved coordinator claim is also a request to prepare this
        // simulation on the selected machine, without launching any job.
        const component=['tinybrains','tinybrains_rollout'].includes(job.project_id)
            ?'tinybrains':['courier','courier_lineage'].includes(job.project_id)
                ?'courier':null;
        if(component) {
            next.machine_software_requests=next.machine_software_requests||{};
            next.machine_software_requests[machineId]=[...new Set([
                ...(next.machine_software_requests[machineId]||[]),component,
            ])];
        }
        return lease;
    }
    moveJobClaim(value) {
        const result=this.moveJobClaims({moves:[value],confirm_move:value?.confirm_move});
        return result.moves[0];
    }
    moveJobClaims(value) {
        const moves=value?.moves;
        if(!object(value)||value.confirm_move!==true||!Array.isArray(moves)||
            moves.length<1||moves.length>100||moves.some(move=>!object(move)||
                !UUID.test(String(move.job_id||''))||
                !UUID.test(String(move.expected_lease_id||''))||
                !ID.test(String(move.machine_id||'')))||
            new Set(moves.map(move=>move.job_id)).size!==moves.length)
            throw Error('Select distinct queued claims and explicitly confirm their destinations.');
        const next=copy(this.state);
        const machines=new Map(this.snapshot().machines.map(machine=>[machine.id,machine]));
        const transfers=moves.map(move=>{
            const job=next.jobs.find(j=>j.id===move.job_id);
            if(!job||job.adapter!=='unconfigured'||job.status!=='waiting_adapter'||job.dispatch_id)
                throw Error('Only an unstarted non-Bees job claim can move.');
            if(job.resource_bundle||job.project_id==='bees_rollout'||job.distributed_rollout_managed===true||
                job.project_id==='tinybrains_rollout'&&next.jobs.some(parent=>
                    parent.id===job.frozen_parameters?.learner_job_id&&
                    parent.distributed_rollout_managed===true))
                throw Error('Distributed group and resource-bundle machines are pinned; abandon the group before changing placement.');
            if(job.lease_id!==move.expected_lease_id)
                throw Error('A job claim changed. Refresh Train before moving it.');
            const predecessor=predecessorBlock(next,job);
            if(predecessor)throw Error(predecessor);
            const source=next.reservations.find(l=>l.id===job.lease_id&&l.job_id===job.id&&
                l.project_id===job.project_id&&l.machine_id===job.assigned_machine_id);
            if(!source||source.machine_id===move.machine_id)
                throw Error('Select a different destination for the current job claim.');
            if(job.continuation_machine_id&&job.continuation_machine_id!==move.machine_id)
                throw Error('Checkpoint continuation must stay on the original machine.');
            const machine=machines.get(move.machine_id);
            if(machine?.status!=='connected'||!machine.installed_projects?.includes(job.project_id)||
                !supportsEvaluation(machine.evaluation_suites,job)||!supportsJobRuntime(machine,job)||
                !distributedRolloutHost({machines:[...machines.values()],jobs:next.jobs},job,machine))
                throw Error('Destination requires a connected adapter supporting the project, configuration and evaluation suite.');
            return {job,source,machine};
        });
        // Release all sources only in the draft ledger so full hosts can swap.
        for(const {source} of transfers)this.releaseIn(next,source);
        // Reserve exact device requests before flexible ones at each destination.
        const ordered=transfers.slice().sort((a,b)=>
            Number(Boolean(b.job.resources.gpus?.length))-Number(Boolean(a.job.resources.gpus?.length))||
            (b.job.resources.min_gpu_vram_mb||0)-(a.job.resources.min_gpu_vram_mb||0)||
            (b.job.resources.gpu_count||0)-(a.job.resources.gpu_count||0));
        const replacements=new Map();
        for(const {job,machine} of ordered) {
            try{replacements.set(job.id,this.claimJobIn(next,job,machine.id,machine));}
            catch(error){
                throw Error('Cannot move '+job.configuration_name+' to '+machine.id+': '+error.message);
            }
        }
        this.commit(next);
        return {moves:transfers.map(({job,source,machine})=>({
            job_id:job.id,machine_id:machine.id,
            released_lease_id:source.id,lease_id:replacements.get(job.id).id,
        }))};
    }
    // Explicitly request bounded device access and runtime PCI proof, not a trainer launch.
    requestGpuQualification(value,origin='operator') {
        if(!object(value)||value.confirm_qualify!==true||
            !UUID.test(String(value.job_id||'')))
            throw Error('Explicitly confirm the job whose GPU access will be probed.');
        const snapshot=this.snapshot();
        const job=snapshot.jobs.find(j=>j.id===value.job_id);
        const lease=snapshot.reservations.find(l=>l.id===job?.lease_id);
        const machine=snapshot.machines.find(m=>m.id===job?.assigned_machine_id);
        const cleanupOnly=value.confirm_cleanup===true;
        if(cleanupOnly) {
            if(origin!=='operator'||job?.gpu_probe_cleanup_ready!==true)
                throw Error('Cleanup recheck requires a held probe and its connected qualified worker.');
        }else {
            const block=gpuProbeBlock(job,lease,machine);
            if(block)throw Error(block);
        }
        const session=this.automation;
        if(origin==='automation'&&(!session.probe_exclusive_gpu||
            !session.claimed_lease_ids.includes(lease.id)||
            !this.automationSessionCurrent(session.session_id,machine.id)))
            throw Error('This session no longer authorizes an automatic GPU probe.');
        const next=copy(this.state);
        const selected=next.jobs.find(j=>j.id===job.id);
        if(job.gpu_qualification?.status==='requested') {
            if(origin!=='operator'||!job.gpu_qualification.automation_paused||
                job.gpu_qualification.lease_id!==lease.id)
                throw Error('GPU access probe is already requested for this job.');
            delete selected.gpu_qualification.automation_session_id;
        }else selected.gpu_qualification={
            request_id:crypto.randomUUID(),lease_id:lease.id,
            machine_id:machine.id,status:'requested',
            requested_at:now(),first_offered_at:null,
            ...(cleanupOnly?{cleanup_only:true}:{}),
            ...(job.gpu_qualification?.lease_id===lease.id&&job.gpu_qualification.cleanup_required
                ?{cleanup_required:true}:{}),
            ...(origin==='automation'?{automation_session_id:session.session_id}:{}),
        };
        this.commit(next);
        return {job_id:job.id,lease_id:lease.id,
            request_id:selected.gpu_qualification.request_id,
            status:'requested',starts_training:false};
    }
    withdrawGpuQualification(value) {
        if(!object(value)||value.confirm_withdraw!==true||
            !UUID.test(String(value.expected_request_id||'')))
            throw Error('Explicitly confirm which GPU access probe to withdraw.');
        const next=copy(this.state);
        const job=next.jobs.find(j=>j.id===value.job_id);
        const proof=job?.gpu_qualification;
        if(job?.status!=='waiting_adapter'||!job.lease_id||job.dispatch_id||
            proof?.lease_id!==job.lease_id||proof.request_id!==value.expected_request_id||
            proof.status!=='requested'||proof.first_offered_at!==null)
            throw Error('Only a matching GPU probe that has never been offered can be withdrawn.');
        proof.status='cancelled';
        proof.diagnostic='Operator withdrew this undelivered GPU access probe.';
        this.commit(next);
        return {job_id:job.id,request_id:proof.request_id,status:proof.status};
    }
    cancelPendingInstallStart(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.job_id||'')))
            throw Error('Confirm the queued simulation Start approval to cancel.');
        const next=copy(this.state);
        const job=next.jobs.find(j=>j.id===value.job_id);
        if(!job?.pending_install_start||job.status!=='waiting_adapter'||job.dispatch_id)
            throw Error('No unstarted installation approval remains for this job.');
        delete job.pending_install_start;
        job.status_reason='Unstarted simulation Start approval withdrawn; machine claim retained.';
        this.commit(next);
        return {job_id:job.id,cancelled:true};
    }
    advancePendingInstallStarts() {
        const ids=this.state.jobs.filter(j=>j.pending_install_start).map(j=>j.id);
        for(const id of ids) {
            const job=this.state.jobs.find(j=>j.id===id);
            const approval=job?.pending_install_start;
            if(!approval)continue;
            const valid=job.status==='waiting_adapter'&&!job.dispatch_id&&
                job.lease_id===approval.lease_id&&
                job.assigned_machine_id===approval.machine_id&&
                job.project_id===approval.project_id&&
                job.configuration_sha256===approval.configuration_sha256&&
                Date.parse(approval.expires_at)>Date.now()&&
                this.state.reservations.some(lease=>
                    lease.id===approval.lease_id&&lease.job_id===job.id&&
                    ['offered','acknowledged'].includes(lease.status));
            if(!valid) {
                const next=copy(this.state);
                const updated=next.jobs.find(j=>j.id===id);
                delete updated.pending_install_start;
                updated.status_reason='Simulation Start approval expired or its frozen claim changed; Start not issued.';
                this.commit(next);
                continue;
            }
            if(!nativeStartReadiness(this.snapshot(),job).eligible)continue;
            try {
                this.authorizeStart({job_id:id,confirm_start:true,
                    release_on_terminal:approval.release_on_terminal},'operator');
            }catch(error) {
                // A mutable native gate can close between the snapshot and
                // the final authorization. Keep the unstarted approval, but
                // never bypass the same checks or blindly issue a dispatch.
                console.error('[hub-install-start] '+String(error.message||error).slice(0,180));
            }
        }
    }
    // A GPU preflight report never changes the job's execution state.
    recordGpuQualifications(next,machine,reports,instanceId) {
        if(!Array.isArray(reports)||reports.length>4)
            throw Error('Invalid GPU qualification report count.');
        const seen=new Set();
        let changed=false;
        for(const report of reports) {
            if(!object(report)||!UUID.test(String(report.job_id||''))||
                !UUID.test(String(report.lease_id||''))||
                !UUID.test(String(report.dispatch_id||''))||
                !['verified','rejected'].includes(report.result)||
                (report.cleanup_verified!==undefined&&typeof report.cleanup_verified!=='boolean')||
                (report.result==='verified'&&report.cleanup_verified===false)||
                seen.has(report.job_id)||
                !Array.isArray(report.selected_pci_addresses)||
                report.selected_pci_addresses.length>2||
                report.selected_pci_addresses.some(p=>!PCI.test(String(p)))||
                (report.diagnostic!=null&&
                    (typeof report.diagnostic!=='string'||report.diagnostic.length>160)))
                throw Error('Invalid bounded GPU preflight report.');
            seen.add(report.job_id);
            const job=next.jobs.find(j=>j.id===report.job_id);
            const lease=next.reservations.find(l=>l.id===report.lease_id);
            const request=job?.gpu_qualification;
            if(!job||!lease||lease.issued_by!=='experiment-hub'||
                lease.job_id!==job.id||lease.machine_id!==machine.id||
                lease.project_id!==job.project_id)
                throw Error('GPU proof does not belong to this job and machine.');
            // An acknowledged report may be retried after the response is
            // lost, even if the operator has since replaced the request or
            // released the lease. A stale receipt has no authority.
            if(lease.status==='released')continue;
            if(lease.status!=='acknowledged'||job.lease_id!==lease.id||
                job.assigned_machine_id!==machine.id)
                throw Error('GPU proof does not belong to this job and machine.');
            if(request?.lease_id!==lease.id||request.machine_id!==machine.id||
                request.request_id!==report.dispatch_id)
                continue;
            if(request.status!=='requested')continue;
            if(request.first_offered_at===null)
                throw Error('GPU access report arrived before its probe was offered.');
            if(job.status!=='waiting_adapter')
                throw Error('GPU access probe no longer belongs to a queued job.');
            if(request.cleanup_only&&report.result!=='rejected')
                throw Error('A cleanup recheck cannot qualify GPU access.');
            const pinned=lease.gpu_bindings;
            const verified=report.result==='verified'&&
                (job.project_id==='courier'?pinned?.length>=1&&pinned.length<=8:
                    [1,2].includes(pinned?.length))&&
                report.selected_pci_addresses.length===pinned.length&&
                pinned.every((bound,index)=>
                    report.selected_pci_addresses[index]===bound.pci_address);
            if(report.result==='verified'&&!verified)
                throw Error('GPU proof does not match the frozen physical PCI allocation.');
            request.status=report.result;
            request.cleanup_required=!verified&&report.cleanup_verified!==true;
            request.diagnostic=report.diagnostic||null;
            request.observed_at=now();
            request.agent_instance_id=instanceId;
            request.selected_pci_addresses=verified
                ?report.selected_pci_addresses.slice():[];
            changed=true;
        }
        return changed;
    }

    authorizeStart(value,origin='operator') {
        if(this.softwareMaintenance)
            throw Error('Software release maintenance is in progress; no new native Start is authorized.');
        if(!['operator','automation','distributed'].includes(origin))
            throw Error('Unknown native Start authorization source.');
        if(!object(value)||value.confirm_start!==true||
            typeof value.job_id!=='string')
            throw Error('Explicitly confirm which queued job to start.');
        if((this.state.bundle_start_plans||[]).some(plan=>
            ['pending','needs_review'].includes(plan.status)&&
            plan.member_job_ids.includes(value.job_id)))
            throw Error('Cancel the approved bundle launch before starting one of its members separately.');
        if((this.state.distributed_group_plans||[]).some(plan=>
            ['pending','needs_review'].includes(plan.status)&&
            (plan.learner_job_id===value.job_id||
             plan.collector_job_ids.includes(value.job_id))))
            throw Error('Cancel the frozen distributed group plan before individually starting one of its members.');
        const snapshot=this.snapshot();
        const job=snapshot.jobs.find(j=>j.id===value.job_id);
        if(job?.project_id==='courier_lineage')
            throw Error('Courier remote PPO workers must Start through the frozen distributed group.');
        if(job?.project_id==='bees_rollout'&&
            !(job.bees_live_actor===true&&origin==='operator')||
            job?.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0)
            throw Error('Start the original Bees WAN members through their resource bundle; separately attached actors use their individual Start.');
        const readiness=nativeStartReadiness(snapshot,job);
        if(!readiness.eligible) {
            // One explicit Start approval may wait for an approved, CPU-only
            // simulation to be installed. It is NOT a launch instruction.
            // Actual authorization still runs the complete readiness gate.
            const host=snapshot.machines.find(m=>m.id===job?.assigned_machine_id);
            const lease=snapshot.reservations.find(l=>l.id===job?.lease_id);
            const preparable=origin==='operator'&&
                job?.status==='waiting_adapter'&&!job.dispatch_id&&
                canPrepareSimulation(host,job)&&
                lease?.job_id===job.id&&lease.machine_id===host.id&&
                lease.project_id===job.project_id&&
                ['offered','acknowledged'].includes(lease.status)&&
                !job.pending_install_start;
            if(!preparable)throw Error(readiness.reason);
            const next=copy(this.state);
            const selected=next.jobs.find(j=>j.id===job.id);
            selected.pending_install_start={
                machine_id:host.id,lease_id:lease.id,
                project_id:job.project_id,
                configuration_sha256:job.configuration_sha256,
                requested_at:now(),
                expires_at:new Date(Date.now()+24*60*60*1000).toISOString(),
                release_on_terminal:value.release_on_terminal===true,
            };
            selected.status_reason='Operator approved a single Start after this machine installs and qualifies the exact simulation.';
            this.commit(next);
            return {id:selected.id,status:selected.status,
                pending_install:true,expires_at:selected.pending_install_start.expires_at};
        }
        if(origin==='automation'&&(
            (job.resources.gpu_count!==0&&!this.automation.start_qualified_gpu)||!this.automation.enabled||
            !this.automation.machine_ids.includes(job.assigned_machine_id)||
            !UUID.test(String(this.automation.session_id||''))))
            throw Error('Native automation session no longer authorizes this Start.');
        const pendingPlan=origin==='distributed'
            ?(this.state.distributed_launch_plans||[]).find(plan=>
                plan.learner_job_id===job.id&&plan.status==='pending')
            :null;
        if(origin==='distributed'&&!pendingPlan)
            throw Error('No live, approved distributed learner Start plan was found.');
        const next=copy(this.state);
        const selected=next.jobs.find(j=>j.id===job.id);
        selected.status='start_requested';
        delete selected.pending_install_start;
        const component=['tinybrains','tinybrains_rollout'].includes(selected.project_id)
            ?'tinybrains':['courier','courier_lineage'].includes(selected.project_id)
                ?'courier':null;
        const software=component&&snapshot.machine_active_software
            ?.[selected.assigned_machine_id]?.[component];
        if(software?.version)
            selected.dispatched_software_version=software.version;
        if(origin==='automation')
            selected.automation_start_session_id=this.automation.session_id;
        selected.dispatch_id=crypto.randomUUID();
        selected.start_requested_at=now();
        selected.start_first_offered_at=null;
        if(origin==='operator'&&value.release_on_terminal===true)
            selected.release_on_terminal=true;
        selected.status_reason='Start authorized; waiting for machine-local OS resource enforcement verification.';
        if(origin==='distributed') {
            const resolved=next.distributed_launch_plans.find(plan=>plan.id===pendingPlan.id);
            resolved.status='authorized';
            resolved.reason='All remote native owners freshly verified; one learner Start durably authorized.';
            resolved.resolved_at=now();
        }
        this.commit(next);
        return {id:selected.id,status:selected.status,dispatch_id:selected.dispatch_id};
    }
    // One frozen operator approval bridges group reservation to complete
    // collector/learner authorization. No native owner is created until all
    // original machine claims have fresh authenticated readiness.
    scheduleDistributedGroup(value) {
        if(!object(value)||value.confirm_schedule!==true||
            !UUID.test(String(value.learner_job_id||''))||
            !Array.isArray(value.expected_collector_job_ids)||
            value.expected_collector_job_ids.length<1||
            value.expected_collector_job_ids.length>8||
            value.expected_collector_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_collector_job_ids).size!==
                value.expected_collector_job_ids.length||
            Object.keys(value).some(key=>![
                'learner_job_id','expected_collector_job_ids','confirm_schedule',
                'confirm_learner_start','resume_after_restart','confirm_restart_rearm',
            ].includes(key))||
            value.confirm_learner_start!==true||
            (value.resume_after_restart===true
                ?value.confirm_restart_rearm!==true
                :value.confirm_restart_rearm!==undefined))
            throw Error('Confirm the exact remote collectors and one future native learner Start.');
        const snapshot=this.snapshot();
        const learner=snapshot.jobs.find(job=>job.id===value.learner_job_id);
        if(!learner||learner.project_id!=='tinybrains'||
            learner.distributed_rollout_managed!==true||
            learner.frozen_parameters?.remote_rollouts!==true||
            learner.status!=='waiting_adapter'||learner.dispatch_id||
            learner.distributed_abort_requested_at||
            !learner.lease_id||predecessorBlock(snapshot,learner))
            throw Error('Only an unstarted, checkpoint-eligible distributed group can schedule future launch.');
        if((this.state.distributed_group_plans||[]).some(plan=>
            plan.learner_job_id===learner.id&&
            ['pending','needs_review'].includes(plan.status))||
            (this.state.distributed_launch_plans||[]).some(plan=>
                plan.learner_job_id===learner.id&&plan.status==='pending'))
            throw Error('Cancel the existing distributed Start approval before scheduling another.');
        const host=snapshot.machines.find(machine=>
            machine.id===learner.assigned_machine_id);
        const endpoints=rolloutEndpointsFor(learner,host);
        if(!host||host.status!=='connected'||!Array.isArray(endpoints)||
            endpoints.length!==value.expected_collector_job_ids.length||
            !SHA256.test(String(host.tinybrains_remote_key_fingerprint||''))||
            !host.installed_projects?.includes('tinybrains')||
            !supportsTinyBrainsProfile(host,learner))
            throw Error('The original learner must approve the saved profile, device and collector endpoints.');
        const workers=snapshot.jobs.filter(job=>
            job.project_id==='tinybrains_rollout'&&
            job.frozen_parameters?.learner_job_id===learner.id);
        if(workers.length!==endpoints.length||
            workers.some(job=>!value.expected_collector_job_ids.includes(job.id)||
                job.status!=='waiting_adapter'||job.dispatch_id))
            throw Error('The full original collector membership must remain reserved and unstarted.');
        const ordered=value.expected_collector_job_ids.map(id=>
            workers.find(job=>job.id===id));
        const seen=new Set([learner.assigned_machine_id]);
        const all=[learner,...ordered];
        const members=all.map((job,index)=>{
            const machine=snapshot.machines.find(host=>host.id===job.assigned_machine_id);
            const lease=snapshot.reservations.find(item=>
                item.id===job.lease_id&&item.job_id===job.id&&
                item.machine_id===job.assigned_machine_id&&
                item.project_id===job.project_id&&
                item.issued_by==='experiment-hub'&&
                ['offered','acknowledged'].includes(item.status));
            if(!machine||!lease||!job.assigned_machine_id)
                throw Error('An original group member or Hub resource lease changed.');
            if(index!==0) {
                if(seen.has(machine.id)||
                    tinybrainsWorkerListener(machine,job)?.endpoint!==endpoints[index-1]||
                    machine.tinybrains_rollout_key_fingerprint!==
                        host.tinybrains_remote_key_fingerprint)
                    throw Error('Remote machine/HMAC endpoint identity does not match the learner slot.');
                seen.add(machine.id);
            }
            return {job_id:job.id,lease_id:lease.id,machine_id:machine.id,
                ...(index?{endpoint:tinybrainsWorkerListener(machine,job)?.endpoint}:{})};
        });
        const plans=copy(this.state.distributed_group_plans||[]);
        if(plans.length>=64) {
            const index=plans.findIndex(plan=>
                !['pending','needs_review'].includes(plan.status));
            if(index<0)throw Error('Resolve older distributed group approvals before adding another.');
            plans.splice(index,1);
        }
        const at=Date.now(),intent={
            id:crypto.randomUUID(),learner_job_id:learner.id,
            collector_job_ids:ordered.map(job=>job.id),
            frozen_members:members,
            learner_endpoints:endpoints.slice(),
            key_fingerprint:host.tinybrains_remote_key_fingerprint,
            agent_instances:Object.fromEntries(members.map(member=>[
                member.machine_id,
                this.agentReports.get(member.machine_id)?.instance_id||null,
            ])),
            resume_after_restart:value.resume_after_restart===true,
            recovery_pending:false,status:'pending',
            reason:'Waiting for every original group member to acknowledge native capacity and GPU access.',
            approved_at:new Date(at).toISOString(),
            expires_at:new Date(at+DISTRIBUTED_LAUNCH_TTL_MS).toISOString(),
        };
        plans.push(intent);
        const next=copy(this.state);next.distributed_group_plans=plans;
        this.commit(next);
        this.advancePendingDistributedGroups();
        return copy(this.state.distributed_group_plans.find(plan=>plan.id===intent.id));
    }
    // A one-use operator approval covers the entire original Courier
    // reservation, including GPU qualification that may finish later.
    // Reuse the Hub's heartbeat-driven distributed plan lifecycle; no
    // second scheduler or speculative remote-process retry is introduced.
    scheduleCourierGroup(value) {
        if(!object(value)||value.confirm_schedule!==true||
            value.confirm_learner_start!==true||
            !UUID.test(String(value.learner_job_id||''))||
            !Array.isArray(value.expected_lineage_job_ids)||
            !value.expected_lineage_job_ids.length||
            value.expected_lineage_job_ids.length>16||
            value.expected_lineage_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_lineage_job_ids).size!==value.expected_lineage_job_ids.length||
            Object.keys(value).some(key=>![
                'learner_job_id','expected_lineage_job_ids',
                'confirm_schedule','confirm_learner_start',
                'resume_after_restart','confirm_restart_rearm'].includes(key))||
            (value.resume_after_restart===true
                ?value.confirm_restart_rearm!==true
                :value.confirm_restart_rearm!==undefined))
            throw Error('Approve the exact Courier remote membership and optional coordinator-restart rearm.');
        const snapshot=this.snapshot();
        const learner=snapshot.jobs.find(job=>job.id===value.learner_job_id);
        const host=snapshot.machines.find(machine=>
            machine.id===learner?.assigned_machine_id);
        const {endpoints,shards:ceilings}=courierPlanFor(learner,host);
        if(!learner||learner.project_id!=='courier'||
            learner.distributed_courier_managed!==true||
            learner.frozen_parameters?.remote_lineages!==true||
            learner.status!=='waiting_adapter'||learner.dispatch_id||
            learner.distributed_abort_requested_at||
            !learner.lease_id||predecessorBlock(snapshot,learner)||
            !host||host.status!=='connected'||
            !host.installed_projects?.includes('courier')||
            !Array.isArray(endpoints)||
            endpoints.length!==value.expected_lineage_job_ids.length||
            !Array.isArray(ceilings)||ceilings.length!==endpoints.length||
            !SHA256.test(String(host.courier_remote_key_fingerprint||'')))
            throw Error('Courier future Start requires the original, pinned learner and approved remote population.');
        if((this.state.distributed_group_plans||[]).some(plan=>
            plan.learner_job_id===learner.id&&
            ['pending','needs_review'].includes(plan.status))||
            (this.state.distributed_launch_plans||[]).some(plan=>
                plan.learner_job_id===learner.id&&plan.status==='pending'))
            throw Error('Cancel an earlier pending Courier distributed approval before authorizing another.');
        const workers=snapshot.jobs.filter(job=>
            job.project_id==='courier_lineage'&&
            job.frozen_parameters?.learner_job_id===learner.id&&
            job.status!=='cancelled');
        const ids=new Set(value.expected_lineage_job_ids);
        if(workers.length!==endpoints.length||
            workers.some(job=>!ids.has(job.id)||job.status!=='waiting_adapter'||
                job.dispatch_id))
            throw Error('The complete original Courier remote population must remain unstarted.');
        const ordered=endpoints.map((endpoint,index)=>
            workers.find(worker=>worker.frozen_parameters?.slot===
                courierFirstSlot(learner,endpoints.length)+index));
        if(ordered.some(worker=>!worker)||
            new Set(ordered.map(worker=>worker.id)).size!==ordered.length)
            throw Error('Courier remote policy slot-to-endpoint membership changed.');
        if(!courierGroupMachinesValid(snapshot,learner,ordered))
            throw Error('Courier group needs uniquely pinned endpoints and separate exclusive GPUs on reused machines.');
        const members=[learner,...ordered].map((job,index)=>{
            const machine=snapshot.machines.find(item=>item.id===job.assigned_machine_id);
            const lease=snapshot.reservations.find(item=>
                item.id===job.lease_id&&item.job_id===job.id&&
                item.machine_id===job.assigned_machine_id&&
                item.project_id===job.project_id&&
                item.issued_by==='experiment-hub'&&
                ['offered','acknowledged'].includes(item.status));
            if(!machine||!lease||!job.assigned_machine_id)
                throw Error('Courier group needs registered machines and original resource leases.');
            if(index>0&&(courierWorkerListener(machine,job)?.endpoint!==endpoints[index-1]||
                machine.courier_lineage_key_fingerprint!==
                    host.courier_remote_key_fingerprint||
                courierWorkerListener(machine,job)?.max_shards!==ceilings[index-1]))
                throw Error('Courier group endpoint/key/process ceiling no longer matches its original slot.');
            const agent=this.agentReports.get(machine.id);
            if(!UUID.test(String(agent?.instance_id||'')))
                throw Error('Courier group requires a current native agent identity on every original machine.');
            return {job_id:job.id,lease_id:lease.id,machine_id:machine.id,
                ...(index>0?{endpoint:endpoints[index-1],
                    slot:job.frozen_parameters.slot,
                    listener_slot:job.frozen_parameters.listener_slot??job.frozen_parameters.slot,
                    max_shards:ceilings[index-1]}:{})};
        });
        const plans=copy(this.state.distributed_group_plans||[]);
        if(plans.length>=64) {
            const index=plans.findIndex(plan=>!['pending','needs_review'].includes(plan.status));
            if(index<0)throw Error('Resolve earlier future group approvals.');
            plans.splice(index,1);
        }
        const at=Date.now(),intent={
            id:crypto.randomUUID(),kind:'courier',
            learner_job_id:learner.id,
            collector_job_ids:ordered.map(job=>job.id),
            frozen_members:members,
            learner_endpoints:endpoints.slice(),
            learner_shards:ceilings.slice(),
            key_fingerprint:host.courier_remote_key_fingerprint,
            agent_instances:Object.fromEntries(members.map(member=>[
                member.machine_id,this.agentReports.get(member.machine_id).instance_id,
            ])),
            resume_after_restart:value.resume_after_restart===true,
            recovery_pending:false,status:'pending',
            reason:'Waiting for original Courier native leases and GPU access proof.',
            approved_at:new Date(at).toISOString(),
            expires_at:new Date(at+DISTRIBUTED_LAUNCH_TTL_MS).toISOString(),
        };
        plans.push(intent);
        const next=copy(this.state);next.distributed_group_plans=plans;
        this.commit(next);
        this.advancePendingDistributedGroups();
        return copy(this.state.distributed_group_plans.find(item=>item.id===intent.id));
    }
    cancelScheduledDistributedGroup(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.plan_id||''))||
            Object.keys(value).some(key=>!['plan_id','confirm_cancel'].includes(key)))
            throw Error('Explicitly confirm which future distributed launch to cancel.');
        const next=copy(this.state);
        const plan=(next.distributed_group_plans||[])
            .find(item=>item.id===value.plan_id&&
                ['pending','needs_review'].includes(item.status));
        if(!plan)throw Error('No unresolved distributed group approval with this identity.');
        plan.status='cancelled';
        plan.reason='Operator revoked the future group Start; reserved jobs and claims remain unchanged.';
        plan.resolved_at=now();
        this.commit(next);
        return {plan_id:plan.id,learner_job_id:plan.learner_job_id,
            status:plan.status,starts_authorized:0};
    }
    // A native heartbeat is the only trigger for future group admission:
    // no polling timers or speculative retries on unknown workers. The
    // existing collector-Start + learner-plan transaction stays authoritative.
    advancePendingDistributedGroups() {
        const pending=(this.state.distributed_group_plans||[])
            .filter(plan=>plan.status==='pending').map(plan=>plan.id);
        for(const id of pending) {
            const plan=(this.state.distributed_group_plans||[]).find(item=>
                item.id===id&&item.status==='pending');
            if(!plan)continue;
            const halt=(status,reason)=>{
                const next=copy(this.state);
                const current=(next.distributed_group_plans||[])
                    .find(item=>item.id===id&&item.status==='pending');
                if(!current)return;
                current.status=status;
                current.reason=reason;
                current.resolved_at=now();
                this.commit(next);
            };
            if(Date.now()>=Date.parse(plan.expires_at)) {
                halt('expired','Future distributed group authorization expired; no native Starts were created.');
                continue;
            }
            const snapshot=this.snapshot();
            const members=plan.frozen_members.map(owner=>
                snapshot.jobs.find(job=>job.id===owner.job_id));
            if(members.some((job,index)=>!job||
                job.lease_id!==plan.frozen_members[index].lease_id||
                job.assigned_machine_id!==plan.frozen_members[index].machine_id||
                job.status!=='waiting_adapter'||job.dispatch_id||
                job.distributed_abort_requested_at)) {
                halt('needs_review','A group member, native status or original machine lease changed.');
                continue;
            }
            const learner=members[0];
            if(plan.kind==='courier') {
                const workers=snapshot.jobs.filter(job=>
                    job.project_id==='courier_lineage'&&
                    job.frozen_parameters?.learner_job_id===learner.id&&
                    job.status!=='cancelled');
                const expected=new Set(plan.collector_job_ids);
                if(learner.project_id!=='courier'||
                    learner.distributed_courier_managed!==true||
                    workers.length!==expected.size||
                    workers.length!==members.length-1||
                    workers.some(worker=>!expected.has(worker.id))||
                    members.slice(1).some(worker=>
                        worker.project_id!=='courier_lineage'||
                        worker.frozen_parameters?.learner_job_id!==learner.id)) {
                    halt('needs_review','Courier group membership changed before native Start.');
                    continue;
                }
                if(members.some((job,index)=>!snapshot.reservations.some(lease=>
                    lease.id===plan.frozen_members[index].lease_id&&
                    lease.job_id===job.id&&lease.project_id===job.project_id&&
                    lease.machine_id===job.assigned_machine_id&&
                    lease.issued_by==='experiment-hub'&&
                    ['offered','acknowledged'].includes(lease.status)))) {
                    halt('needs_review','Courier group original resource reservation changed.');
                    continue;
                }
                const offline=members.some(job=>
                    snapshot.machines.find(host=>
                        host.id===job.assigned_machine_id)?.status!=='connected');
                if(offline)continue;
                const host=snapshot.machines.find(item=>
                    item.id===learner.assigned_machine_id);
                const {endpoints,shards}=courierPlanFor(learner,host);
                if(host?.courier_remote_key_fingerprint!==plan.key_fingerprint||
                    JSON.stringify(endpoints)!==
                        JSON.stringify(plan.learner_endpoints)||
                    JSON.stringify(shards)!==
                        JSON.stringify(plan.learner_shards)||
                    members.slice(1).some((worker,index)=>{
                        const machine=snapshot.machines.find(item=>
                            item.id===worker.assigned_machine_id);
                        const frozen=plan.frozen_members[index+1];
                        return !machine||worker.frozen_parameters?.slot!==frozen.slot||
                            (worker.frozen_parameters?.listener_slot??worker.frozen_parameters?.slot)!==
                                (frozen.listener_slot??frozen.slot)||
                            courierWorkerSlot(machine,frozen.listener_slot??frozen.slot)?.endpoint!==frozen.endpoint||
                            machine.courier_lineage_key_fingerprint!==plan.key_fingerprint||
                            courierWorkerSlot(machine,frozen.listener_slot??frozen.slot)?.max_shards!==frozen.max_shards;
                    })) {
                    halt('needs_review','Courier group private endpoint, slot or key identity changed.');
                    continue;
                }
                // Restart-approved groups must obtain fresh signed native
                // receipts before Start. A replacement agent alone is not
                // authorization, but after coordinator restart the original
                // frozen leases, endpoint/HMAC identity and GPU proof still
                // determine the same single-use group.
                if(!plan.recovery_pending&&members.some(job=>
                    this.agentReports.get(job.assigned_machine_id)?.instance_id!==
                        plan.agent_instances[job.assigned_machine_id])) {
                    halt('disarmed','Courier group native agent identity changed before Start.');
                    continue;
                }
                if(!workers.every(job=>
                    nativeStartReadiness(snapshot,job).eligible))
                    continue;
                try {
                    this.authorizeCourierLineages({
                        learner_job_id:learner.id,
                        expected_lineage_job_ids:plan.collector_job_ids,
                        confirm_start:true,confirm_learner_start:true,
                        ...(plan.resume_after_restart?{
                            resume_after_restart:true,confirm_restart_rearm:true,
                        }:{}),
                    },plan.id);
                }catch(error) {
                    const message=String(error.message||error).slice(0,180);
                    if(!['The Courier learner needs a fresh',
                        'Courier remote lineage ','Every Courier remote worker needs',
                        'Courier learner requires a live'].some(prefix=>
                        message.startsWith(prefix)))
                        halt('needs_review','Courier group admission needs review: '+message);
                }
                continue;
            }
            const other=snapshot.jobs.filter(job=>
                job.project_id==='tinybrains_rollout'&&
                job.frozen_parameters?.learner_job_id===learner.id);
            if(learner.project_id!=='tinybrains'||other.length!==members.length-1||
                members.slice(1).some(job=>job.project_id!=='tinybrains_rollout'||
                    job.frozen_parameters?.learner_job_id!==learner.id)) {
                halt('needs_review','Remote rollout membership changed; no Start can be authorized.');
                continue;
            }
            if(members.some((job,index)=>!snapshot.reservations.some(lease=>
                lease.id===plan.frozen_members[index].lease_id&&
                lease.job_id===job.id&&lease.project_id===job.project_id&&
                lease.machine_id===job.assigned_machine_id&&
                lease.issued_by==='experiment-hub'&&
                ['offered','acknowledged'].includes(lease.status)))) {
                halt('needs_review','The pinned native resource ownership no longer exists.');
                continue;
            }
            const learnerHost=snapshot.machines.find(host=>
                host.id===learner.assigned_machine_id);
            if(learnerHost?.tinybrains_remote_key_fingerprint!==plan.key_fingerprint||
                JSON.stringify(rolloutEndpointsFor(learner,learnerHost))!==
                    JSON.stringify(plan.learner_endpoints)||
                members.slice(1).some((worker,index)=>{
                    const host=snapshot.machines.find(item=>
                        item.id===worker.assigned_machine_id);
                    return tinybrainsWorkerListener(host,worker)?.endpoint!==
                        plan.frozen_members[index+1].endpoint||
                        host?.tinybrains_rollout_key_fingerprint!==plan.key_fingerprint;
                })) {
                // Offline reports lack current HMAC identity. Only a live
                // mismatch can revoke identity; a disconnected host waits
                // for its fresh authenticated report before comparing.
                const offline=members.some(job=>
                    snapshot.machines.find(m=>m.id===job.assigned_machine_id)
                        ?.status!=='connected');
                if(offline)continue;
                halt('needs_review','Learner/collector HMAC fingerprint or ordered endpoint changed.');
                continue;
            }
            if(members.some(job=>snapshot.machines.find(host=>
                host.id===job.assigned_machine_id)?.status!=='connected'))
                continue;
            if(!plan.recovery_pending&&members.some(job=>
                this.agentReports.get(job.assigned_machine_id)?.instance_id!==
                    plan.agent_instances[job.assigned_machine_id])) {
                halt('disarmed','A group machine changed its native agent instance before Start.');
                continue;
            }
            if(!members.slice(1).every(job=>
                nativeStartReadiness(snapshot,job).eligible))
                continue;
            // The learner cannot meet the final nativeStartReadiness until
            // its collectors have started. The existing collector admission
            // checks its complete CPU/GPU lease, preflight, endpoint and key.
            try {
                this.authorizeDistributedCollectors({
                    learner_job_id:learner.id,
                    expected_collector_job_ids:plan.collector_job_ids,
                    confirm_start:true,start_learner_when_ready:true,
                    confirm_learner_start:true,
                    ...(plan.resume_after_restart?{
                        resume_after_restart:true,confirm_restart_rearm:true,
                    }:{}),
                },plan.id);
            }catch(error) {
                // Probe or fresh-lease readiness can change between two
                // authenticated heartbeats. Do not retry native processes;
                // none were authorized by a rejected atomic transaction.
                const message=String(error.message||error).slice(0,180);
                if(!['The learner must retain','Collector ','Coordinated launch needs']
                    .some(prefix=>message.startsWith(prefix)))
                    halt('needs_review','Group admission requires review: '+message);
            }
        }
    }
    // Authorize an entire already-reserved remote rollout tier in one durable
    // transition. No partial Starts are offered if any collector, endpoint, or
    // native owner has lost eligibility since the operator's last refresh.
    // Learner Start retains its independent running-collector safety barrier.
    authorizeDistributedCollectors(value,sourcePlanId=null) {
        if(sourcePlanId!==null&&
            !UUID.test(String(sourcePlanId)))
            throw Error('Invalid frozen distributed group approval.');
        const pending=sourcePlanId===null?null:(this.state.distributed_group_plans||[])
            .find(plan=>plan.id===sourcePlanId&&plan.status==='pending');
        if(sourcePlanId!==null&&!pending)
            throw Error('This future distributed group launch is no longer approved.');
        if(sourcePlanId===null&&(this.state.distributed_group_plans||[])
            .some(plan=>['pending','needs_review'].includes(plan.status)&&
                plan.learner_job_id===value?.learner_job_id))
            throw Error('Cancel the outstanding frozen group plan before manually launching its collectors.');
        if(!object(value)||value.confirm_start!==true||
            Object.keys(value).some(key=>![
                'learner_job_id','expected_collector_job_ids','confirm_start',
                'start_learner_when_ready','confirm_learner_start',
                'resume_after_restart','confirm_restart_rearm',
            ].includes(key))||
            (value.start_learner_when_ready!==undefined&&
                typeof value.start_learner_when_ready!=='boolean')||
            (value.start_learner_when_ready===true
                ?value.confirm_learner_start!==true
                :value.confirm_learner_start!==undefined)||
            (value.resume_after_restart!==undefined&&
                typeof value.resume_after_restart!=='boolean')||
            (value.resume_after_restart===true&&
                (value.start_learner_when_ready!==true||
                 value.confirm_restart_rearm!==true))||
            (value.confirm_restart_rearm!==undefined&&
                (value.resume_after_restart!==true||
                 value.confirm_restart_rearm!==true))||
            !UUID.test(String(value.learner_job_id||''))||
            !Array.isArray(value.expected_collector_job_ids)||
            value.expected_collector_job_ids.length<1||
            value.expected_collector_job_ids.length>8||
            value.expected_collector_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_collector_job_ids).size!==
                value.expected_collector_job_ids.length)
            throw Error('Confirm the learner and exact 1–8 remote collector jobs to start.');
        const snapshot=this.snapshot();
        const learner=snapshot.jobs.find(job=>job.id===value.learner_job_id);
        if(!learner||learner.project_id!=='tinybrains'||
            learner.distributed_rollout_managed!==true||
            learner.frozen_parameters?.remote_rollouts!==true||
            learner.status!=='waiting_adapter'||learner.dispatch_id||
            !learner.lease_id||predecessorBlock(snapshot,learner))
            throw Error('Only an unstarted, checkpoint-eligible distributed TinyBrains learner can authorize its collectors.');
        const learnerHost=snapshot.machines.find(host=>
            host.id===learner.assigned_machine_id);
        const endpoints=rolloutEndpointsFor(learner,learnerHost);
        const learnerLease=snapshot.reservations.find(lease=>
            lease.id===learner.lease_id&&lease.job_id===learner.id&&
            lease.project_id==='tinybrains'&&
            lease.machine_id===learner.assigned_machine_id&&
            lease.issued_by==='experiment-hub'&&
            lease.status==='acknowledged'&&lease.receipt_fresh===true);
        if(!learnerHost||learnerHost.status!=='connected'||
            learnerHost.local_executor_enabled!==true||
            learnerHost.native_preflight_passed!==true||
            !learnerHost.installed_projects?.includes('tinybrains')||
            !learnerLease||nativeResourceBlock(learner,learnerLease)||
            gpuStartBlock(learner,learnerLease,learnerHost)||
            !supportsTinyBrainsProfile(learnerHost,learner)||
            !Array.isArray(endpoints)||endpoints.length<1||
            endpoints.length>8||new Set(endpoints).size!==endpoints.length)
            throw Error('The learner must retain its fresh native resource claim, required device qualification and pinned remote endpoints.');
        const workers=snapshot.jobs.filter(job=>
            job.project_id==='tinybrains_rollout'&&
            job.frozen_parameters?.learner_job_id===learner.id&&
            job.status!=='cancelled');
        const expected=new Set(value.expected_collector_job_ids);
        if(workers.length!==endpoints.length||workers.length!==expected.size||
            workers.some(job=>!expected.has(job.id)))
            throw Error('Collector membership changed; refresh before authorizing any Start.');
        const seenEndpoints=new Set(),seenMachines=new Set([learnerHost.id]);
        for(const worker of workers) {
            if(worker.status!=='waiting_adapter'||worker.dispatch_id)
                throw Error('A collector already started or changed state; no group Starts authorized.');
            const readiness=nativeStartReadiness(snapshot,worker);
            if(!readiness.eligible)
                throw Error('Collector '+worker.id+' is not ready: '+readiness.reason);
            const host=snapshot.machines.find(item=>item.id===worker.assigned_machine_id);
            const endpoint=tinybrainsWorkerListener(host,worker)?.endpoint;
            if(!host||seenMachines.has(host.id)||
                !endpoints.includes(endpoint)||
                seenEndpoints.has(endpoint)||
                host.tinybrains_rollout_key_fingerprint!==
                    learnerHost.tinybrains_remote_key_fingerprint)
                throw Error('Collector host or pinned HMAC endpoint identity changed; no Starts authorized.');
            seenMachines.add(host.id);
            seenEndpoints.add(endpoint);
        }
        const coordinated=value.start_learner_when_ready===true;
        const agents={};
        if(coordinated) {
            for(const id of seenMachines) {
                const report=this.agentReports.get(id);
                if(!UUID.test(String(report?.instance_id||'')))
                    throw Error('Coordinated launch needs a live, identified native agent on every group machine.');
                agents[id]=report.instance_id;
            }
        }
        if(pending&&(pending.learner_job_id!==learner.id||
            pending.resume_after_restart!==(value.resume_after_restart===true)||
            pending.collector_job_ids.length!==workers.length||
            pending.collector_job_ids.some(id=>!expected.has(id))))
            throw Error('Frozen distributed group approval changed before Start.');
        const next=copy(this.state),requestedAt=now();
        const collectorDispatches={};
        for(const worker of workers) {
            const selected=next.jobs.find(job=>job.id===worker.id);
            selected.status='start_requested';
            selected.dispatch_id=crypto.randomUUID();
            collectorDispatches[worker.id]=selected.dispatch_id;
            selected.start_requested_at=requestedAt;
            selected.start_first_offered_at=null;
            selected.status_reason='Remote collector Start authorized as part of the learner group; awaiting native OS enforcement.';
        }
        if(coordinated) {
            const plans=next.distributed_launch_plans||[];
            if(plans.length>=64) {
                const old=plans.findIndex(plan=>plan.status!=='pending');
                if(old<0)throw Error('Resolve earlier coordinated launch approvals before approving another.');
                plans.splice(old,1);
            }
            const approvedMs=Date.now();
            plans.push({
                id:crypto.randomUUID(),learner_job_id:learner.id,
                learner_machine_id:learner.assigned_machine_id,
                learner_lease_id:learner.lease_id,
                collector_dispatches:collectorDispatches,
                collector_owners:workers.map(worker=>{
                    const host=snapshot.machines.find(m=>m.id===worker.assigned_machine_id);
                    return {job_id:worker.id,dispatch_id:collectorDispatches[worker.id],
                        machine_id:worker.assigned_machine_id,lease_id:worker.lease_id,
                        endpoint:tinybrainsWorkerListener(host,worker)?.endpoint,
                        key_fingerprint:host.tinybrains_rollout_key_fingerprint};
                }),
                key_fingerprint:learnerHost.tinybrains_remote_key_fingerprint,
                learner_endpoints:endpoints.slice(),
                agent_instances:agents,
                resume_after_restart:value.resume_after_restart===true,
                recovery_pending:false,status:'pending',
                reason:'Waiting for verified running remote collector dispatches.',
                approved_at:new Date(approvedMs).toISOString(),
                expires_at:new Date(approvedMs+DISTRIBUTED_LAUNCH_TTL_MS).toISOString(),
            });
            next.distributed_launch_plans=plans;
        }
        if(pending) {
            const resolved=next.distributed_group_plans.find(item=>item.id===pending.id);
            resolved.status='authorized';
            resolved.reason='Every original native collector Start and the future learner gate were committed atomically.';
            resolved.resolved_at=requestedAt;
            // The unattended group also owns the learner's verified terminal
            // capacity release. The existing terminal report remains the
            // authority; this flag does not terminate a process.
            next.jobs.find(job=>job.id===learner.id).release_on_terminal=true;
        }
        // Collector Start authorizations and future learner permission form
        // one crash-atomic commit. Restart cannot observe only half of them.
        this.commit(next);
        return {learner_job_id:learner.id,
            collector_job_ids:workers.map(job=>job.id),
            starts_authorized:workers.length,
            learner_start_authorized:false,
            learner_start_pending:coordinated,
            resume_after_restart:coordinated&&value.resume_after_restart===true};
    }
    // A never-started learner may abandon its already-dispatched sidecars
    // without inventing a second process owner. Stops remain native orders;
    // no claim is released while a process/probe is active or unverified.
    reconcileDistributedAborts(next) {
        let changed=false;
        for(const learner of next.jobs.filter(job=>
            (job.project_id==='tinybrains'&&job.distributed_rollout_managed===true||
                job.project_id==='courier'&&job.distributed_courier_managed===true)&&
            job.distributed_abort_requested_at&&
            job.status==='waiting_adapter'&&!job.dispatch_id)) {
            const workerProject=learner.project_id==='courier'
                ?'courier_lineage':'tinybrains_rollout';
            const children=next.jobs.filter(job=>
                job.project_id===workerProject&&
                job.frozen_parameters?.learner_job_id===learner.id);
            for(const child of children) {
                if(child.status==='start_requested'&&
                    child.start_first_offered_at===null) {
                    // No instruction left the coordinator. Forget this
                    // undelivered authority before releasing its CPU claim.
                    child.status='waiting_adapter';
                    delete child.dispatch_id;
                    delete child.start_requested_at;
                    delete child.start_first_offered_at;
                    delete child.automation_start_session_id;
                    changed=true;
                }
                if(child.status==='waiting_adapter'&&!child.dispatch_id) {
                    if(!gpuProbeHoldsClaim(child)) {
                        this.cancelUnstartedJob(next,child,now());
                        changed=true;
                    }
                    continue;
                }
                if(['start_requested','launch_requested','running','unverified']
                    .includes(child.status)) {
                    const lease=next.reservations.find(item=>
                        item.id===child.lease_id&&item.job_id===child.id&&
                        item.project_id===workerProject&&
                        item.machine_id===child.assigned_machine_id&&
                        item.issued_by==='experiment-hub'&&
                        item.status==='acknowledged');
                    if(!lease||!child.dispatch_id)continue;
                    // First-offered native Starts cannot be safely withdrawn.
                    // Convert them to native Stop orders and require receipts.
                    child.status='stop_requested';
                    child.stop_requested_at=now();
                    child.status_reason='Distributed learner startup aborted; stopping this owned remote collector.';
                    changed=true;
                    continue;
                }
                const lease=next.reservations.find(item=>
                    item.id===child.lease_id&&item.job_id===child.id&&
                    item.machine_id===child.assigned_machine_id&&
                    item.project_id===workerProject&&
                    item.issued_by==='experiment-hub');
                if(lease&&lease.status==='acknowledged'&&
                    ['finished','stopped','failed'].includes(child.status)&&
                    child.dispatch_id&&child.execution_updated_at&&
                    (child.status!=='failed'||
                        child.prelaunch_absence_verified===true)) {
                    // A verified terminal service has no active native
                    // owner; failed services without prelaunch absence proof
                    // deliberately retain the claim for operator review.
                    this.releaseIn(next,lease);
                    changed=true;
                }
            }
            const safe=children.length>0&&children.every(child=>{
                if(child.status==='cancelled')
                    return !child.lease_id||next.reservations.some(lease=>
                        lease.id===child.lease_id&&lease.status==='released');
                if(!['finished','stopped','failed'].includes(child.status)||
                    !child.capacity_released_at)return false;
                const lease=next.reservations.find(item=>
                    item.id===child.lease_id&&item.job_id===child.id&&
                    item.project_id===workerProject&&
                    item.status==='released');
                return Boolean(lease);
            });
            if(safe&&!gpuProbeHoldsClaim(learner)) {
                this.cancelUnstartedJob(next,learner,now());
                learner.status_reason='Distributed startup abandoned: every collector was cancelled or released after verified native termination.';
                changed=true;
            }
        }
        return changed;
    }
    // Abort a never-dispatched Courier learner and its exact remote PPO
    // population. Delivered Starts become supervised Stop orders; native
    // resources remain reserved until verified termination or absence.
    abortCourierStartup(value) {
        if(!object(value)||value.confirm_abort!==true||
            !UUID.test(String(value.learner_job_id||''))||
            !Array.isArray(value.expected_lineage_job_ids)||
            !value.expected_lineage_job_ids.length||
            value.expected_lineage_job_ids.length>16||
            value.expected_lineage_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_lineage_job_ids).size!==value.expected_lineage_job_ids.length||
            Object.keys(value).some(key=>![
                'learner_job_id','expected_lineage_job_ids','confirm_abort'].includes(key)))
            throw Error('Confirm the exact Courier native learner and remote sidecar jobs to abort.');
        const next=copy(this.state);
        const learner=next.jobs.find(job=>job.id===value.learner_job_id);
        if(!learner||learner.project_id!=='courier'||
            learner.distributed_courier_managed!==true||
            learner.frozen_parameters?.remote_lineages!==true||
            learner.status!=='waiting_adapter'||learner.dispatch_id)
            throw Error('Only a never-started Courier distributed learner can abort its remote launch.');
        const children=next.jobs.filter(job=>
            job.project_id==='courier_lineage'&&
            job.frozen_parameters?.learner_job_id===learner.id);
        const expected=new Set(value.expected_lineage_job_ids);
        if(children.length!==expected.size||
            children.some(job=>!expected.has(job.id)))
            throw Error('Courier remote sidecar membership changed; no native Stops authorized.');
        const members=[learner,...children];
        if(next.jobs.some(job=>job.status!=='cancelled'&&
            members.some(parent=>job.after_job_id===parent.id||
                job.continuation_of_job_id===parent.id))||
            (next.candidate_selections||[]).some(plan=>
                ['waiting','needs_review'].includes(plan.status)&&
                members.some(job=>plan.candidate_job_ids?.includes(job.id))))
            throw Error('Resolve dependent experiment stages before abandoning the Courier group.');
        learner.distributed_abort_requested_at??=now();
        learner.status_reason='Courier distributed startup aborted; stopping native remote lineages and retaining uncertain leases.';
        this.reconcileDistributedAborts(next);
        const scheduled=(next.distributed_group_plans||[]).find(plan=>
            plan.kind==='courier'&&plan.learner_job_id===learner.id&&
            ['pending','needs_review'].includes(plan.status));
        if(scheduled) {
            scheduled.status='disarmed';
            scheduled.reason='Courier distributed group abandoned before its native Start.';
            scheduled.resolved_at=now();
        }
        const pending=(next.distributed_launch_plans||[]).find(plan=>
            plan.kind==='courier'&&plan.learner_job_id===learner.id&&
            plan.status==='pending');
        if(pending) {
            pending.status='disarmed';
            pending.reason='Courier group startup aborted; future learner Start revoked.';
            pending.resolved_at=now();
        }
        this.commit(next);
        return {learner_job_id:learner.id,
            learner_cancelled:next.jobs.find(job=>job.id===learner.id).status==='cancelled',
            lineage_statuses:children.map(job=>({
                job_id:job.id,status:job.status,
                released:Boolean(job.capacity_released_at)}))};
    }

    // Explicit abort is available only while the learner has never been
    // authorized to start. A GPU learner that was dispatched must use its
    // normal checkpoint-preserving native Stop and reconciliation.
    abortDistributedStartup(value) {
        if(!object(value)||value.confirm_abort!==true||
            !UUID.test(String(value.learner_job_id||''))||
            !Array.isArray(value.expected_collector_job_ids)||
            value.expected_collector_job_ids.length<1||
            value.expected_collector_job_ids.length>8||
            value.expected_collector_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_collector_job_ids).size!==
                value.expected_collector_job_ids.length||
            Object.keys(value).some(key=>![
                'learner_job_id','expected_collector_job_ids','confirm_abort',
            ].includes(key)))
            throw Error('Confirm the exact distributed group and its remote collector IDs to abort.');
        const next=copy(this.state);
        const learner=next.jobs.find(job=>job.id===value.learner_job_id);
        if(!learner||learner.project_id!=='tinybrains'||
            learner.distributed_rollout_managed!==true||
            learner.frozen_parameters?.remote_rollouts!==true||
            learner.status!=='waiting_adapter'||learner.dispatch_id)
            throw Error('Only a never-dispatched distributed learner can abort startup.');
        const children=next.jobs.filter(job=>
            job.project_id==='tinybrains_rollout'&&
            job.frozen_parameters?.learner_job_id===learner.id);
        const expected=new Set(value.expected_collector_job_ids);
        if(children.length!==expected.size||children.some(job=>!expected.has(job.id)))
            throw Error('Collector membership changed; refresh before abandoning the group.');
        const members=[learner,...children];
        if(next.jobs.some(job=>job.status!=='cancelled'&&
            members.some(parent=>job.after_job_id===parent.id||
                job.continuation_of_job_id===parent.id))||
            (next.candidate_selections||[]).some(plan=>
                ['waiting','needs_review'].includes(plan.status)&&
                members.some(job=>plan.candidate_job_ids?.includes(job.id))))
            throw Error('Cancel outstanding group dependencies and candidate selections before abandoning startup.');
        learner.distributed_abort_requested_at??=now();
        learner.status_reason='Distributed startup abort requested; stopping collectors and awaiting native ownership receipts.';
        this.reconcileDistributedAborts(next);
        const queued=(next.distributed_group_plans||[]).find(plan=>
            plan.learner_job_id===learner.id&&
            ['pending','needs_review'].includes(plan.status));
        if(queued) {
            queued.status='disarmed';
            queued.reason='Operator abandoned the unstarted distributed group.';
            queued.resolved_at=now();
        }
        const intent=(next.distributed_launch_plans||[]).find(plan=>
            plan.learner_job_id===learner.id&&plan.status==='pending');
        if(intent) {
            intent.status='disarmed';
            intent.reason='Distributed startup abandoned; future learner Start revoked.';
            intent.resolved_at=now();
        }
        this.commit(next);
        const member=next.jobs.find(job=>job.id===learner.id);
        return {learner_job_id:learner.id,
            learner_cancelled:member.status==='cancelled',
            collector_statuses:next.jobs.filter(job=>
                job.project_id==='tinybrains_rollout'&&
                job.frozen_parameters?.learner_job_id===learner.id)
                .map(job=>({job_id:job.id,status:job.status,
                    released:Boolean(job.capacity_released_at)})),
            note:'Native Stops are durable requests, not proof that a process exited. Claims remain held until verified absence or terminal receipts.'};
    }
    // Cancel only the future automatic learner authorization. Remote
    // processes keep their own durable native owners, Stops and reservations.
    cancelDistributedLaunch(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.learner_job_id||''))||
            Object.keys(value).some(key=>![
                'learner_job_id','confirm_cancel',
            ].includes(key)))
            throw Error('Explicitly confirm the coordinated learner launch to disarm.');
        const next=copy(this.state);
        const intent=(next.distributed_launch_plans||[]).find(plan=>
            plan.learner_job_id===value.learner_job_id&&plan.status==='pending');
        if(!intent)
            throw Error('No pending coordinated learner Start for this job.');
        intent.status='disarmed';
        intent.reason='Future learner Start cancelled by operator; existing collector processes are unchanged.';
        intent.resolved_at=now();
        this.commit(next);
        return {learner_job_id:intent.learner_job_id,
            learner_start_pending:false,collector_starts_withdrawn:0};
    }
    // A heartbeat first authenticates native ownership and refreshes
    // capacity receipts. Only then may one preapproved learner Start be
    // committed. Restart recovery requires the same durable worker dispatches,
    // lease owners, HMAC endpoints and a fresh live native running report;
    // an uncertain job is never restarted or treated as active proof.
    advanceDistributedLaunches() {
        const ids=(this.state.distributed_launch_plans||[])
            .filter(plan=>plan.status==='pending').map(plan=>plan.id);
        for(const id of ids) {
            const intent=(this.state.distributed_launch_plans||[]).find(plan=>
                plan.id===id&&plan.status==='pending');
            if(!intent)continue;
            const disarm=reason=>{
                const next=copy(this.state);
                const current=(next.distributed_launch_plans||[]).find(plan=>
                    plan.id===id&&plan.status==='pending');
                if(!current)return;
                current.status='disarmed';
                current.reason=reason;
                current.resolved_at=now();
                this.commit(next);
            };
            if(Date.now()>=Date.parse(intent.expires_at)) {
                disarm('Coordinated launch approval expired; native collector owners are unchanged.');
                continue;
            }
            const snapshot=this.snapshot();
            const learner=snapshot.jobs.find(job=>job.id===intent.learner_job_id);
            if(!learner||learner.status!=='waiting_adapter'||learner.dispatch_id||
                learner.lease_id!==intent.learner_lease_id||
                learner.assigned_machine_id!==intent.learner_machine_id) {
                disarm('Learner dispatch, host or original resource claim changed.');
                continue;
            }
            if(intent.kind==='courier') {
                // Reuse the existing one-use distributed launch plan and
                // heartbeat-driven learner gate, not a second scheduler.
                const workers=snapshot.jobs.filter(job=>
                    job.project_id==='courier_lineage'&&
                    job.frozen_parameters?.learner_job_id===learner.id&&
                    job.status!=='cancelled');
                const expected=Object.keys(intent.collector_dispatches||{});
                if(workers.length===expected.length&&
                    workers.some(worker=>['finished','stopped','failed'].includes(worker.status))) {
                    try {
                        this.abortCourierStartup({
                            learner_job_id:learner.id,
                            expected_lineage_job_ids:expected,confirm_abort:true,
                        });
                    }catch(error) {
                        disarm('Courier remote service terminated before learner Start: '+
                            String(error.message||error).slice(0,150));
                    }
                    continue;
                }
                if(learner.project_id!=='courier'||
                    learner.distributed_courier_managed!==true||
                    workers.length!==expected.length||
                    workers.length!==intent.collector_owners?.length||
                    workers.some(worker=>{
                        const owner=intent.collector_owners.find(item=>item.job_id===worker.id);
                        return !owner||owner.dispatch_id!==worker.dispatch_id||
                            owner.dispatch_id!==intent.collector_dispatches[worker.id]||
                            owner.lease_id!==worker.lease_id||
                            owner.machine_id!==worker.assigned_machine_id||
                            owner.slot!==worker.frozen_parameters?.slot||
                            (owner.listener_slot??owner.slot)!==
                                (worker.frozen_parameters?.listener_slot??worker.frozen_parameters?.slot)||
                            !['start_requested','launch_requested','running'].includes(worker.status);
                    })) {
                    disarm('Courier remote lineage population, dispatch or frozen machine ownership changed.');
                    continue;
                }
                const machines=[learner.assigned_machine_id,
                    ...workers.map(worker=>worker.assigned_machine_id)];
                if(!courierGroupMachinesValid(snapshot,learner,workers)) {
                    disarm('Courier native machine and exclusive GPU ownership changed.');
                    continue;
                }
                const offline=machines.some(id=>!snapshot.machines.some(machine=>
                    machine.id===id&&machine.status==='connected'));
                if(offline) {
                    if(!intent.recovery_pending)
                        disarm('Courier remote machine went offline before learner Start.');
                    continue;
                }
                const changedAgent=machines.some(id=>
                    this.agentReports.get(id)?.instance_id!==intent.agent_instances[id]);
                if(changedAgent&&!intent.recovery_pending) {
                    disarm('Courier native agent identity changed before learner Start.');
                    continue;
                }
                const leases=[learner,...workers].map(job=>
                    snapshot.reservations.find(lease=>
                        lease.id===job.lease_id&&lease.job_id===job.id&&
                        lease.machine_id===job.assigned_machine_id&&
                        lease.project_id===job.project_id&&
                        lease.issued_by==='experiment-hub'&&
                        lease.status==='acknowledged'&&lease.receipt_fresh===true));
                if(leases.some(lease=>!lease)) {
                    if(!intent.recovery_pending)
                        disarm('Courier remote CPU/RAM/GPU lease receipt is no longer fresh.');
                    continue;
                }
                const parent=snapshot.machines.find(item=>
                    item.id===learner.assigned_machine_id);
                const {endpoints,shards}=courierPlanFor(learner,parent);
                if(parent?.courier_remote_key_fingerprint!==intent.key_fingerprint||
                    JSON.stringify(endpoints)!==
                        JSON.stringify(intent.learner_endpoints)||
                    JSON.stringify(shards)!==
                        JSON.stringify(intent.learner_shards)||
                    workers.some(worker=>{
                        const owner=intent.collector_owners.find(item=>item.job_id===worker.id);
                        const host=snapshot.machines.find(item=>
                            item.id===worker.assigned_machine_id);
                        return !host||!owner||
                            courierWorkerSlot(host,owner.listener_slot??owner.slot)?.endpoint!==owner.endpoint||
                            host.courier_lineage_key_fingerprint!==owner.key_fingerprint||
                            courierWorkerSlot(host,owner.listener_slot??owner.slot)?.max_shards!==owner.max_shards||
                            owner.key_fingerprint!==intent.key_fingerprint;
                    })) {
                    disarm('Courier remote private endpoint or shared key identity changed.');
                    continue;
                }
                if(!nativeStartReadiness(snapshot,learner).eligible)
                    continue;
                try {
                    this.authorizeStart({job_id:learner.id,confirm_start:true},'distributed');
                }catch(error) {
                    disarm('Courier learner native Start needs review: '+
                        String(error.message||error).slice(0,150));
                }
                continue;
            }
            const workers=snapshot.jobs.filter(job=>
                job.project_id==='tinybrains_rollout'&&
                job.frozen_parameters?.learner_job_id===learner.id&&
                job.status!=='cancelled');
            const expectedIds=Object.keys(intent.collector_dispatches);
            if(workers.some(job=>['failed','finished','stopped'].includes(job.status))) {
                try {
                    this.abortDistributedStartup({
                        learner_job_id:learner.id,
                        expected_collector_job_ids:expectedIds,
                        confirm_abort:true,
                    });
                }catch(error) {
                    disarm('Collector exited before learner Start; manual abort review required: '+
                        String(error.message||error).slice(0,120));
                }
                continue;
            }
            if(workers.length!==expectedIds.length||
                workers.length!==intent.collector_owners.length||
                workers.some(job=>{
                    const frozen=intent.collector_owners.find(owner=>owner.job_id===job.id);
                    return !frozen||frozen.dispatch_id!==job.dispatch_id||
                        frozen.dispatch_id!==intent.collector_dispatches[job.id]||
                        frozen.lease_id!==job.lease_id||
                        frozen.machine_id!==job.assigned_machine_id||
                        !['start_requested','launch_requested','running'].includes(job.status);
                })) {
                disarm('Collector membership, native dispatch or original lease changed.');
                continue;
            }
            const machines=[learner.assigned_machine_id,
                ...workers.map(job=>job.assigned_machine_id)];
            if(machines.length!==new Set(machines).size) {
                disarm('Distinct native collector machine identities no longer match the approved group.');
                continue;
            }
            const offline=machines.some(id=>
                !snapshot.machines.some(host=>host.id===id&&host.status==='connected'));
            if(offline) {
                if(!intent.recovery_pending)
                    disarm('A group machine went offline before learner launch.');
                continue;
            }
            const changedAgent=machines.some(id=>
                this.agentReports.get(id)?.instance_id!==intent.agent_instances[id]);
            if(changedAgent&&!intent.recovery_pending) {
                disarm('A group machine changed its authenticated native agent identity.');
                continue;
            }
            // A new agent after coordinator restart must prove this exact
            // preexisting native dispatch running; status alone cannot pass
            // nativeStartReadiness's live_execution ownership barrier.
            const leases=[learner,...workers].map(job=>
                snapshot.reservations.find(lease=>lease.id===job.lease_id&&
                    lease.job_id===job.id&&
                    lease.machine_id===job.assigned_machine_id&&
                    lease.project_id===job.project_id&&
                    lease.issued_by==='experiment-hub'&&
                    lease.status==='acknowledged'));
            if(leases.some(lease=>!lease)) {
                disarm('An original Hub-owned machine lease changed or disappeared.');
                continue;
            }
            if(leases.some(lease=>!lease.receipt_fresh)) {
                if(!intent.recovery_pending)
                    disarm('A group resource receipt was lost or expired.');
                continue;
            }
            const learnerHost=snapshot.machines.find(host=>
                host.id===learner.assigned_machine_id);
            const endpoints=rolloutEndpointsFor(learner,learnerHost)||[];
            if(learnerHost?.tinybrains_remote_key_fingerprint!==intent.key_fingerprint||
                JSON.stringify(endpoints)!==JSON.stringify(intent.learner_endpoints)||
                endpoints.length!==workers.length||
                new Set(endpoints).size!==workers.length||
                workers.some(worker=>{
                    const host=snapshot.machines.find(item=>
                        item.id===worker.assigned_machine_id);
                    const frozen=intent.collector_owners.find(owner=>owner.job_id===worker.id);
                    return !host||!frozen||
                        tinybrainsWorkerListener(host,worker)?.endpoint!==frozen.endpoint||
                        host.tinybrains_rollout_key_fingerprint!==frozen.key_fingerprint||
                        frozen.key_fingerprint!==intent.key_fingerprint||
                        !endpoints.includes(frozen.endpoint);
                })) {
                disarm('Pinned HMAC key or collector endpoint identity changed.');
                continue;
            }
            if(!nativeStartReadiness(snapshot,learner).eligible)
                continue;
            try {
                // The native learner Start and one-use plan resolution must
                // be committed together before any Start can be offered.
                this.authorizeStart({job_id:learner.id,confirm_start:true},
                    'distributed');
            }catch(error) {
                disarm('Learner Start failed; operator review required: '+
                    String(error.message||error).slice(0,150));
            }
        }
    }
    withdrawStart(value) {
        if(!object(value)||value.confirm_withdraw!==true||
            !UUID.test(String(value.expected_dispatch_id||'')))
            throw Error('Explicitly confirm which Start authorization to withdraw.');
        const next=copy(this.state);
        const job=next.jobs.find(j=>j.id===value.job_id);
        if(!job||job.status!=='start_requested'||job.dispatch_id!==value.expected_dispatch_id||
            job.start_first_offered_at!==null)
            throw Error('Only a matching Start that has never been offered to a worker can be withdrawn.');
        if(this.automation.enabled&&this.automation.machine_ids.includes(job.assigned_machine_id))
            throw Error('Disarm automation for this machine before withdrawing Start.');
        job.status='waiting_adapter';
        delete job.dispatch_id;
        delete job.start_requested_at;
        delete job.start_first_offered_at;
        if(job.project_id==='bees_rollout') {
            this.cancelUnstartedJob(next,job,now());
            this.commit(next);
            return {id:job.id,status:job.status,lease_id:job.lease_id};
        }
        // A distributed sidecar's terminal-release policy was frozen at
        // group queue time, not selected by this Start. Withdrawing an
        // undelivered offer must not turn its next verified terminal receipt
        // into a permanently held CPU/GPU reservation.
        const groupOwnedCollector=['tinybrains_rollout','courier_lineage'].includes(job.project_id)&&
            next.jobs.some(parent=>parent.id===job.frozen_parameters?.learner_job_id&&(
                parent.project_id==='tinybrains'&&parent.distributed_rollout_managed===true||
                parent.project_id==='courier'&&parent.distributed_courier_managed===true));
        if(!groupOwnedCollector)delete job.release_on_terminal;
        delete job.automation_start_session_id;
        job.status_reason='Undelivered Start withdrawn. The queued job retains its existing claim.';
        this.commit(next);
        return {id:job.id,status:job.status,lease_id:job.lease_id};
    }
    authorizeStop(value) {
        if(!object(value)||value.confirm_stop!==true||
            typeof value.job_id!=='string')
            throw Error('Explicitly confirm which managed job to stop.');
        const next=copy(this.state);
        const job=next.jobs.find(j=>j.id===value.job_id);
        if(job?.resource_bundle&&job.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0)
            throw Error('Stop the Bees WAN learner and all remote simulation actors through their resource bundle.');
        if(job?.project_id==='bees_rollout'&&job.status==='waiting_adapter'&&!job.dispatch_id)
            return this.cancelJob({job_id:job.id,confirm_cancel:true});
        if(!job||!job.dispatch_id||
            !['start_requested','launch_requested','running','unverified'].includes(job.status))
            throw Error('Only a dispatched, nonterminal job may request a native stop.');
        const lease=next.reservations.find(l=>l.id===job.lease_id &&
            l.job_id===job.id&&l.status==='acknowledged');
        if(job.status==='start_requested'&&job.start_first_offered_at===null)
            return this.withdrawStart({job_id:job.id,expected_dispatch_id:job.dispatch_id,
                confirm_withdraw:true});
        if(!lease)throw Error('Job/lease ownership cannot be verified.');
        job.status='stop_requested';
        job.stop_requested_at=now();
        job.status_reason='Stop requested; awaiting local service confirmation.';
        this.commit(next);
        return {id:job.id,status:job.status};
    }
    requestCheckpointReinspection(value) {
        if(!object(value)||value.confirm_reinspect!==true||
            !UUID.test(String(value.job_id||'')))
            throw Error('Explicitly confirm the finished checkpoint job to reinspect.');
        const next=copy(this.state);
        const job=next.jobs.find(j=>j.id===value.job_id);
        const lease=next.reservations.find(l=>l.id===job?.lease_id&&
            l.job_id===job.id&&l.machine_id===job.assigned_machine_id&&
            l.project_id===job.project_id&&
            (l.status==='acknowledged'||l.status==='released'));
        const tinybrains=job?.project_id==='tinybrains'&&job.status==='finished'&&
            job.checkpoint_proof_required===true&&job.checkpoint_ready_verified!==true;
        const bees=job?.project_id==='bees_native'&&job.status==='failed'&&
            job.capacity_released_at&&lease?.status==='released'&&
            job.prelaunch_absence_verified!==true&&job.checkpoint_recovery_verified!==true;
        if(!(tinybrains||bees)||!job.dispatch_id||!job.start_first_offered_at||!lease)
            throw Error('Checkpoint reinspection requires an eligible authenticated terminal job without verified checkpoint proof.');
        if(job.checkpoint_reinspection_requested_at)
            throw Error('Checkpoint reinspection is already pending.');
        job.checkpoint_reinspection_requested_at=now();
        this.commit(next);
        return {id:job.id,status:job.status,reinspection:'requested'};
    }
    // The report is authenticated by the machine-token heartbeat. A second
    // machine, retired dispatch ID or unrelated lease cannot update the job.
    recordExecution(next,machine,items,accepted=new Map(),evaluationSuites={},
        receivedMs=Date.now()) {
        if(!Array.isArray(items)||items.length>50)
            throw Error('Invalid execution reports.');
        const seen=new Set();
        const observedAt=new Date(receivedMs).toISOString();
        let changed=false;
        for(const report of items) {
            if(!object(report)||typeof report.job_id!=='string'||
                typeof report.lease_id!=='string'||
                typeof report.dispatch_id!=='string'||
                !['launch_requested','running','stop_requested','finished','failed','stopped','unverified']
                    .includes(report.state)||
                seen.has(report.job_id)||
                (report.prelaunch_absence_verified!=null&&
                    (report.prelaunch_absence_verified!==true||report.state!=='failed'))||
                (report.terminal_absence_verified!=null&&
                    (report.terminal_absence_verified!==true||report.state!=='failed'))||
                (report.diagnostic!=null&&
                    (typeof report.diagnostic!=='string'||report.diagnostic.length>220))||
                (report.progress_issue!=null&&
                    (typeof report.progress_issue!=='string'||
                        report.progress_issue.length>160))||
                (report.evaluation_issue!=null&&
                    (typeof report.evaluation_issue!=='string'||
                        report.evaluation_issue.length<1||
                        report.evaluation_issue.length>160))||
                (report.evaluation_issues!=null&&
                    (!Array.isArray(report.evaluation_issues)||
                     report.evaluation_issues.length<1||
                     report.evaluation_issues.length>8||
                     report.evaluation_issues.some(issue=>
                         typeof issue!=='string'||issue.length<1||
                         issue.length>160)||
                     new Set(report.evaluation_issues).size!==
                         report.evaluation_issues.length||
                     (report.evaluation_issue!=null&&
                         report.evaluation_issue!==report.evaluation_issues.at(-1))))||
                ['memory_current_mb','cpu_time_ns','peak_job_memory_bytes','process_tasks',
                 'cpu_throttle_events','cpu_quota_periods'].some(k=>
                    report[k]!=null&&
                    (!Number.isSafeInteger(report[k])||report[k]<0))||
                ['cpu_time_seconds','cpu_throttled_seconds'].some(k=>
                    report[k]!=null&&
                    (!Number.isFinite(report[k])||
                     report[k]<0||report[k]>1e12)))
                throw Error('Invalid native execution report.');
            seen.add(report.job_id);
            const job=next.jobs.find(j=>j.id===report.job_id);
            const lease=next.reservations.find(l=>l.id===report.lease_id);
            if(!job||job.start_first_offered_at===null||!lease||
                job.dispatch_id!==report.dispatch_id||
                job.lease_id!==lease.id||lease.job_id!==job.id||
                lease.machine_id!==machine.id||job.assigned_machine_id!==machine.id||
                lease.project_id!==job.project_id)
                throw Error('Native execution report does not match its job and machine.');
            // An authenticated owner may pin the initialized model without
            // claiming a successful evaluation or a resumable final checkpoint.
            const baseline=report.bees_baseline_checkpoint;
            if(job.project_id==='bees_native'&&activeEvaluation(job)&&
                supportsEvaluation(evaluationSuites,job)&&!job.bees_baseline_checkpoint&&
                ['running','stop_requested','finished','stopped','failed'].includes(report.state)&&
                (['start_requested','launch_requested','running','stop_requested','unverified'].includes(job.status)&&
                    lease.status==='acknowledged'||
                    ['finished','stopped','failed'].includes(job.status)&&report.state===job.status&&
                    (lease.status==='acknowledged'||lease.status==='released'&&job.capacity_released_at))&&
                object(baseline)&&SHA256.test(String(baseline.checkpoint_sha256||''))&&
                Number.isSafeInteger(baseline.steps_completed)&&baseline.steps_completed>=0&&
                (job.continuation_of_job_id||baseline.steps_completed===0)) {
                job.bees_baseline_checkpoint={checkpoint_sha256:baseline.checkpoint_sha256,
                    steps_completed:baseline.steps_completed};
                changed=true;
            }
            // Terminal evaluation archives are observational only. Keep
            // draining both receipt streams without reopening native capacity.
            if(job.project_id==='bees_native'&&supportsEvaluation(evaluationSuites,job)&&
                ['finished','stopped','failed'].includes(report.state)&&
                (!['finished','stopped','failed'].includes(job.status)||job.status===report.state))
                for(const field of ['bees_evaluation_failure_pending','bees_evaluation_history_pending','bees_evaluation_work_pending'])
                    if(typeof report[field]==='boolean'&&job[field]!==report[field]) {
                        job[field]=report[field];
                        changed=true;
                    }
            // Released capacity stays released. Final-model qualification
            // and observation-only TinyBrains backlog receipts are separate.
            if(lease.status==='released'&&lease.released_at&&
                job.capacity_released_at&&
                ['finished','failed','stopped'].includes(job.status)||
                lease.status==='acknowledged'&&verifiedTinyBrainsTerminal(job)) {
                if(finishCheckpointReinspection(job,report,observedAt))changed=true;
                if(report.state===job.status&&supportsEvaluation(evaluationSuites,job)) {
                    if((!verifiedTinyBrainsTerminal(job)||
                        report.checkpoint_model_sha256===job.checkpoint_model_sha256&&
                        (job.status==='finished'?report.checkpoint_ready_verified===true:
                            report.checkpoint_stop_verified===true))&&
                        retainFinalEvaluations(job,report))changed=true;
                    if(terminalTinyBrainsBacklog(job)) {
                        const policy=activeEvaluation(job);
                        const raw=policy.all_of?report.evaluations:
                            report.evaluation?[report.evaluation]:[];
                        const rules=evaluationRules(policy);
                        if(Array.isArray(raw)&&raw.length<=rules.length) {
                            for(const rule of rules) {
                                const matches=raw.filter(value=>value?.suite_id===rule.suite_id);
                                if(matches.length!==1)continue;
                                try {
                                    const receipt=lateTinyBrainsReceipt(job,report,matches[0],rule);
                                    if(receipt&&!job.evaluation_suite_definitions?.[rule.suite_id]) {
                                        job.evaluation_suite_definitions={
                                            ...job.evaluation_suite_definitions,
                                            [rule.suite_id]:receipt.suite_sha256};
                                        changed=true;
                                    }
                                }catch { /* Invalid observations grant no authority. */ }
                            }
                        }
                    }
                }
                continue;
            }
            if(lease.status!=='acknowledged')
                throw Error('Native execution report requires an acknowledged lease.');
            // Metrics cannot grant authority or change status: they are
            // validated only after machine/job/dispatch ownership checks.
            const progress=report.progress==null||job.project_id==='ants'
                ?null:validateProgress(report.progress,job.project_id);
            if(['finished','failed','stopped'].includes(job.status)) {
                // An authenticated same-dispatch native Inspect may supply
                // an exact model identity missing from an older terminal
                // record. Never rewrite previously pinned bytes, native
                // status, or checkpoint ownership on a repeated report.
                const reinspected=finishCheckpointReinspection(job,report,observedAt);
                if(reinspected)changed=true;
                if(report.state===job.status) {
                    if(job.project_id==='bees_rollout'&&job.status==='failed'&&
                        (report.terminal_absence_verified===true||report.prelaunch_absence_verified===true)) {
                        job.terminal_absence_verified=true;
                        this.releaseIn(next,lease);
                        changed=true;
                    }
                    if(!reinspected&&report.checkpoint_model_sha256!=null) {
                        const verified=job.status==='finished'
                            ?job.checkpoint_ready_verified===true&&
                                report.checkpoint_ready_verified===true
                            :job.status==='stopped'&&
                                job.checkpoint_stop_verified===true&&
                                report.checkpoint_stop_verified===true;
                        if(!verified||
                            !SHA256.test(String(report.checkpoint_model_sha256))||
                            (job.checkpoint_model_sha256&&
                             job.checkpoint_model_sha256!==report.checkpoint_model_sha256))
                            throw Error('Terminal model fingerprint changed or lacks native proof.');
                        if(!job.checkpoint_model_sha256) {
                            job.checkpoint_model_sha256=report.checkpoint_model_sha256;
                            changed=true;
                        }
                    }
                    if(job.project_id==='bees_native'&&supportsEvaluation(evaluationSuites,job)&&
                        retainFinalEvaluations(job,report,true))changed=true;
                    accepted.set(report.job_id,{progress:null,evaluation:null,
                        evaluationIssue:null,resources:null});
                }
                continue;
            }
            if(!['start_requested','launch_requested','running',
                    'stop_requested','unverified'].includes(job.status))
                throw Error('Job is not awaiting a native execution report.');
            // Inspect an unverified service before retrying Stop. Once the
            // worker confirms it is running, restore the durable Stop intent.
            const state=report.state==='running'&&
                (job.status==='stop_requested'||job.stop_requested_at)
                ?'stop_requested':report.state;
            if(state==='launch_requested'&&job.status!=='start_requested')continue;
            if(job.status==='stop_requested'&&report.state==='launch_requested')continue;
            if(state==='failed'&&retainBeesCheckpointRecovery(job,report,observedAt))changed=true;
            if(['courier','tinybrains','bees_native'].includes(job.project_id)) {
                if(state==='finished'&&report.checkpoint_ready_verified===true) {
                    job.checkpoint_ready_verified=true;
                    changed=true;
                }else if(state==='stopped'&&job.stop_requested_at&&
                    report.checkpoint_stop_verified===true) {
                    job.checkpoint_stop_verified=true;
                    changed=true;
                }
                if(report.checkpoint_model_sha256!=null) {
                    if(!SHA256.test(String(report.checkpoint_model_sha256))||
                        !(state==='finished'&&job.checkpoint_ready_verified===true||
                          state==='stopped'&&job.checkpoint_stop_verified===true))
                        throw Error('Model fingerprint requires verified terminal checkpoint ownership.');
                    job.checkpoint_model_sha256=report.checkpoint_model_sha256;
                    changed=true;
                }
            }
            // Only reports accepted into the lifecycle may update live
            // telemetry and comparison samples. A delayed older report
            // must not make a terminal job appear to be running again.
            let evaluation=null,evaluations=[],evaluationDefinitions=null,
                evaluationIssue=null,evaluationIssues=[],evaluationFailures=[];
            if(state==='running'&&job.project_id!=='ants'&&activeEvaluation(job)&&
                supportsEvaluation(evaluationSuites,job)) {
                evaluationIssue=report.evaluation_issue||null;
                evaluationIssues=report.evaluation_issues?.slice()||
                    (evaluationIssue?[evaluationIssue]:[]);
                const activePolicy=activeEvaluation(job);
                const rules=evaluationRules(activePolicy);
                if(activePolicy.all_of) {
                    if(report.evaluations!=null) {
                        try {
                            if(!Array.isArray(report.evaluations)||
                                report.evaluations.length>rules.length)
                                throw Error('Invalid multi-suite evaluation report count.');
                            // Unpinned suite IDs must not silently change
                            // meaning between checkpoints. Recover the initial
                            // fingerprints from earlier persisted receipts when
                            // upgrading a running experiment.
                            const definitions={...(job.evaluation_suite_definitions||{})};
                            if(!job.evaluation_suite_definitions) {
                                for(const cohort of job.evaluation_candidates||[])
                                    for(const receipt of Object.values(cohort.receipts||{})) {
                                        const prior=definitions[receipt.suite_id];
                                        if(!receipt.suite_sha256||
                                            Object.hasOwn(definitions,receipt.suite_id)&&
                                            prior!==receipt.suite_sha256)
                                            throw Error('Existing evaluation suite definitions conflict; review this run.');
                                        definitions[receipt.suite_id]=receipt.suite_sha256;
                                    }
                            }
                            const seen=new Set();
                            for(const raw of report.evaluations) {
                                const rule=rules.find(r=>r.suite_id===raw?.suite_id);
                                if(!rule||seen.has(rule.suite_id))
                                    throw Error('Unexpected or duplicate evaluation suite.');
                                seen.add(rule.suite_id);
                                const receipt=evaluationEvidence(raw,rule,job.dispatch_id);
                                if(!receipt.suite_sha256)
                                    throw Error('Multi-suite evaluations require suite SHA-256 fingerprints.');
                                if(Object.hasOwn(definitions,receipt.suite_id)&&
                                    definitions[receipt.suite_id]!==receipt.suite_sha256)
                                    throw Error('Evaluation suite '+receipt.suite_id+
                                        ' changed definition during training; use a new experiment.');
                                definitions[receipt.suite_id]=receipt.suite_sha256;
                                evaluations.push(receipt);
                            }
                            evaluationDefinitions=definitions;
                        }catch(error) {
                            evaluations=[];
                            evaluationIssue=String(error.message).slice(0,160);
                        }
                    }
                }else if(report.evaluation!=null) {
                    try {
                        evaluation=evaluationEvidence(
                            report.evaluation,activePolicy,job.dispatch_id);
                        // A suite name alone cannot authorize a training Stop.
                        // Keep single-suite receipts as strictly identified as
                        // all-of batches before pinning or acting on results.
                        if(!evaluation.suite_sha256)
                            throw Error('Single-suite evaluations require suite SHA-256 fingerprints.');
                        const prior=job.evaluation_suite_definitions?.[evaluation.suite_id];
                        if(!automaticCurriculumEvaluation(job)&&prior&&prior!==evaluation.suite_sha256)
                            throw Error('Evaluation suite '+evaluation.suite_id+
                                ' changed definition during training; use a new experiment.');
                        if(evaluation.suite_sha256)
                            evaluationDefinitions={...(job.evaluation_suite_definitions||{}),
                                [evaluation.suite_id]:evaluation.suite_sha256};
                    }catch(error) {
                        evaluation=null;
                        evaluationIssue=String(error.message).slice(0,160);
                    }
                }
            }
            // Independently validate failed-attempt observations. They are
            // inert for Stop, continuation and candidate ranking and cannot
            // replace any successful checkpoint receipt.
            if((report.state==='running'||job.project_id==='bees_native'&&report.state==='stop_requested')&&activeEvaluation(job)&&
                supportsEvaluation(evaluationSuites,job)&&
                report.evaluation_failures!=null)try {
                const rules=evaluationRules(activeEvaluation(job));
                if(!Array.isArray(report.evaluation_failures)||
                    report.evaluation_failures.length>rules.length)
                    throw Error('Invalid failed evaluation attempt count.');
                const ids=new Set();
                for(const value of report.evaluation_failures) {
                    const rule=rules.find(rule=>rule.suite_id===value?.suite_id);
                    if(!rule||ids.has(rule.suite_id))
                        throw Error('Unknown or duplicate failed evaluation suite.');
                    ids.add(rule.suite_id);
                    evaluationFailures.push(evaluationFailure(value,{
                        project_id:job.project_id,job_id:job.id,
                        dispatch_id:job.dispatch_id,suite_id:rule.suite_id,
                        suite_sha256:(!automaticCurriculumEvaluation(job)?job.evaluation_suite_definitions?.[rule.suite_id]:null)||
                            rule.suite_sha256||undefined,
                    }));
                }
            }catch(error) {
                evaluationFailures=[];
                evaluationIssues.push(('Invalid independent evaluator failed-attempt observation: '+
                    String(error.message||error)).slice(0,160));
            }
            // Reject contradictory same-checkpoint receipts before either
            // monitoring cache retention or any success-based Stop decision.
            // An evaluator error never invalidates the native heartbeat.
            const conflictIssue=receipt=>(receipt.suite_id+': '+
                'Conflicting independent result for checkpoint '+
                receipt.checkpoint_sha256.slice(0,12)+
                '; first accepted receipt retained.').slice(0,160);
            evaluations=evaluations.filter(receipt=>{
                if(!conflictingEvaluationReceipt(job,receipt))return true;
                evaluationIssues.push(conflictIssue(receipt));
                return false;
            });
            if(evaluation&&conflictingEvaluationReceipt(job,evaluation)) {
                evaluationIssues.push(conflictIssue(evaluation));
                evaluation=null;
            }
            if(evaluationIssues.length)evaluationIssue=evaluationIssues.at(-1);
            if(state==='failed'&&report.prelaunch_absence_verified===true&&
                job.prelaunch_absence_verified!==true) {
                job.prelaunch_absence_verified=true;
                changed=true;
            }
            const previous=this.executionTelemetry.get(job.id);
            const resources=summarizeResourceSample(
                previous?.dispatch_id===job.dispatch_id?previous.resource_usage:null,
                report,observedAt);
            if(evaluationIssue&&!evaluationIssues.includes(evaluationIssue))
                evaluationIssues.push(evaluationIssue);
            accepted.set(report.job_id,{progress,evaluation,evaluationIssue,
                evaluationIssues,evaluationFailures,resources});
            if(job.status!==state||
                (job.execution_diagnostic||null)!==(report.diagnostic||null)) {
                job.status=state;
                job.status_reason=state==='unverified'
                    ?'Native service state requires inspection; no automatic retry.'
                    :state==='stop_requested'
                    ?'Stop requested; native process still reported running.'
                    :state==='running'
                    ?'Locally verified native service running.'
                    :'Native service state reported by its machine-local supervisor.';
                job.execution_diagnostic=report.diagnostic||null;
                job.execution_updated_at=now();
                changed=true;
            }
            if(evaluationDefinitions&&
                JSON.stringify(job.evaluation_suite_definitions||{})!==
                    JSON.stringify(evaluationDefinitions)) {
                job.evaluation_suite_definitions=evaluationDefinitions;
                changed=true;
            }
            if(evaluations.length) {
                // Results from different checkpoints must never be mixed
                // to authorize a benchmark-driven Stop.
                if(retainEvaluationCohorts(job,evaluations))changed=true;
                if(job.evaluation_stop)for(const cohort of job.evaluation_candidates||[]) {
                    const proof={all_of:evaluationRules(job.evaluation_stop)
                        .map(rule=>cohort.receipts[rule.suite_id])};
                    if(evaluationComplete(proof,job.evaluation_stop,job.dispatch_id)) {
                        job.status='stop_requested';
                        job.stop_requested_at=now();
                        job.status_reason='All independent evaluation targets met at one checkpoint; awaiting native Stop.';
                        job.evaluation_stop_evidence=proof;
                        changed=true;
                        break;
                    }
                }
            }else if(evaluation&&job.evaluation_stop&&evaluationComplete(evaluation,
                job.evaluation_stop,job.dispatch_id)) {
                if(retainEvaluationCohorts(job,[evaluation]))changed=true;
                job.status='stop_requested';
                job.stop_requested_at=now();
                job.status_reason='Independent evaluation target met; awaiting native Stop.';
                job.evaluation_stop_evidence=evaluation;
                changed=true;
            }else if(evaluation) {
                if(retainEvaluationCohorts(job,[evaluation]))changed=true;
                if(JSON.stringify(evaluation)!==JSON.stringify(job.last_evaluation)) {
                    job.last_evaluation=evaluation;
                    changed=true;
                }
            }
            // Keep the last accepted source version if the terminal report
            // omitted progress or supplied an older/unrelated summary.
            // This observation never authorizes an execution transition.
            if(['finished','failed','stopped'].includes(job.status)) {
                if(resources)job.final_resource_usage=resources;
                const source='hub-metrics-v1';
                const latest=previous?.dispatch_id===job.dispatch_id&&
                    previous.progress?.source===source
                    ?previous.progress:null;
                const selected=latest&&(!progress||
                    progress.experiment_id!==latest.experiment_id||
                    Date.parse(progress.source_modified_at)<
                        Date.parse(latest.source_modified_at))
                    ?latest:progress;
                if(selected&&!job.final_progress) {
                    job.final_progress=selected;
                    changed=true;
                }
                // Final Bees evaluation is part of the native job. Retain
                // it with the verified terminal model without requiring the
                // operator to first release the otherwise terminal lease.
                if(job.project_id==='bees_native'&&supportsEvaluation(evaluationSuites,job)&&
                    retainFinalEvaluations(job,report,true))changed=true;
                if(job.project_id==='bees_rollout'&&job.status==='failed'&&
                    (report.terminal_absence_verified===true||report.prelaunch_absence_verified===true)) {
                    job.terminal_absence_verified=true;
                    this.releaseIn(next,lease);
                    changed=true;
                }else if(job.release_on_terminal&&(['finished','stopped'].includes(job.status)||
                    job.project_id==='bees_native'&&job.status==='failed'&&report.prelaunch_absence_verified===true))
                    this.releaseIn(next,lease);
            }
        }
        // Terminal learner receipts end the lifecycle of its exclusively
        // owned remote collection sidecars. Never launch or stop a different
        // learner's worker, and never infer a native process has disappeared.
        for(const learner of next.jobs.filter(j=>
            (j.project_id==='tinybrains'&&j.distributed_rollout_managed===true||
                j.project_id==='courier'&&j.distributed_courier_managed===true||
                j.project_id==='bees_native'&&j.frozen_parameters?.wan_actors>0&&
                    j.resource_bundle?.index===1)&&
            ['finished','failed','stopped'].includes(j.status))) {
            const workerProject=learner.project_id==='courier'
                ?'courier_lineage':learner.project_id==='bees_native'
                    ?'bees_rollout':'tinybrains_rollout';
            for(const child of next.jobs.filter(j=>j.project_id===workerProject&&
                j.frozen_parameters?.learner_job_id===learner.id)) {
                if(['running','launch_requested','unverified'].includes(child.status)||
                    child.status==='start_requested'&&child.start_first_offered_at!==null) {
                    const owned=next.reservations.find(lease=>
                        lease.id===child.lease_id&&lease.job_id===child.id&&
                        lease.machine_id===child.assigned_machine_id&&
                        lease.project_id===workerProject&&
                        lease.status==='acknowledged'&&
                        lease.issued_by==='experiment-hub');
                    if(!child.dispatch_id||!owned)continue;
                    child.status='stop_requested';
                    child.stop_requested_at=now();
                    child.status_reason='Parent learner is terminal; stopping its reserved remote training worker.';
                    changed=true;
                }else if(child.status==='start_requested'&&
                    child.start_first_offered_at===null) {
                    // This Start was never delivered to the local owner.
                    // Withdraw the orphaned authority before cancellation.
                    child.status='waiting_adapter';
                    delete child.dispatch_id;
                    delete child.start_requested_at;
                    delete child.start_first_offered_at;
                    delete child.automation_start_session_id;
                    changed=true;
                }
                if(child.status==='waiting_adapter'&&!child.dispatch_id&&
                    !gpuProbeHoldsClaim(child)) {
                    const lease=next.reservations.find(l=>l.id===child.lease_id&&
                        l.job_id===child.id&&
                        ['offered','acknowledged'].includes(l.status));
                    if(lease||!child.lease_id) {
                        this.cancelUnstartedJob(next,child,now());
                        changed=true;
                    }
                }
            }
        }
        // Bees' elastic broker expires disconnected actors and keeps the
        // remaining population productive. A terminal sidecar is not a
        // learner failure; the operator may attach a new independently
        // leased worker without changing the learner or its checkpoint.
        if(this.reconcileDistributedAborts(next))changed=true;
        return changed;
    }
    executionOrders(machineId) {
        const snapshot=this.snapshot();
        const retiredParents=new Set(snapshot.jobs.filter(j=>
            j.project_id==='ants').map(j=>j.id));
        const machine=snapshot.machines.find(m=>m.id===machineId);
        if(!machine||machine.status!=='connected'||
            machine.local_executor_enabled!==true)return [];
        const observedAt=Date.now();
        const jobs=snapshot.jobs.filter(j=>j.assigned_machine_id===machineId &&
            (j.dispatch_id&&['start_requested','launch_requested','running',
                'stop_requested','unverified'].includes(j.status)||
             j.dispatch_id&&j.automation_start_session_id&&
                !j.capacity_released_at&&
                ['finished','stopped'].includes(j.status)||
             j.dispatch_id&&supportsEvaluation(machine.evaluation_suites,j)&&
                (finalEvaluationPending(snapshot,j,observedAt,this.evaluationHistory)||
                    beesEvaluationArchivePending(j,observedAt))||
             j.dispatch_id&&['finished','failed'].includes(j.status)&&
                Boolean(j.checkpoint_reinspection_requested_at)||
             j.project_id==='bees_rollout'&&j.dispatch_id&&j.status==='failed'&&
                !j.capacity_released_at||
             j.status==='waiting_adapter'&&
                j.gpu_qualification?.status==='requested'));
        // A native Stop acknowledgement means the local supervisor has
        // persisted its stop intent. Further observations only need Inspect;
        // repeatedly dispatching Stop would starve unrelated running jobs.
        // A lost/stale acknowledgement keeps Stop urgent until confirmed.
        const actionFor=j=>j.status==='stop_requested'
            ?j.live_execution?.state==='stop_requested'?'inspect':'stop'
            :j.status==='start_requested'?'start'
            :j.gpu_qualification?.status==='requested'?'qualify_gpu':'inspect';
        const priority=j=>{
            const action=actionFor(j);
            if(action!=='inspect')return {stop:0,start:1,qualify_gpu:2}[action];
            if(j.checkpoint_reinspection_requested_at)return 3;
            // Starts and overdue native Inspects share one rotating tier.
            // Otherwise a sustained Start backlog can starve the inspection
            // that establishes which earlier jobs are still running. Stops
            // remain urgent and unexpired Inspects remain low priority.
            const age=observedAt-Date.parse(j.live_execution?.at||'');
            return !j.capacity_released_at&&!(age>=0&&age<AGENT_HEARTBEAT_TTL_MS/2)?1:4;
        };
        jobs.sort((a,b)=>priority(a)-priority(b));
        const ordered=[];
        for(const level of [0,1,2,3,4]) {
            const group=jobs.filter(j=>priority(j)===level);
            // Keep a separate cursor for each priority tier. An urgent
            // Stop must not reset fair rotation among pending Starts.
            const last=this.executionOrderCursor.get(machineId+':'+level);
            if(group.length>1) {
                const position=group.findIndex(j=>j.id===last);
                if(position>=0)
                    group.push(...group.splice(0,position+1));
            }
            ordered.push(...group);
        }
        for(const job of ordered) {
            const lease=snapshot.reservations.find(l=>l.id===job.lease_id &&
                l.job_id===job.id&&l.project_id===job.project_id&&
                l.machine_id===machineId&&(l.status==='acknowledged'||
                    (l.status==='released'&&l.released_at&&
                        (finalEvaluationPending(snapshot,job,observedAt,this.evaluationHistory)||
                         beesEvaluationArchivePending(job,observedAt)||
                         Boolean(job.checkpoint_reinspection_requested_at)))));
            if(!lease)continue;
            const adapterInstalled=machine.installed_projects.includes(job.project_id);
            let action=actionFor(job);
            // Legacy Ants-v2 jobs and dependents must not initiate new
            // launches after retirement. Preserve Inspect and Stop for
            // native work that may already have been offered.
            const retired=job.project_id==='ants'||
                retiredParents.has(job.after_job_id);
            if(retired&&action==='start') {
                if(typeof job.start_first_offered_at!=='string')continue;
                action='inspect';
            }
            if(retired&&action==='qualify_gpu'&&
                !job.gpu_qualification?.first_offered_at)
                continue;
            if(action==='start') {
                // Start authorization and the actual heartbeat offer may be
                // separated by multiple native observations. Recheck the
                // complete original learner/collector barrier just before
                // first delivery, rather than relying on yesterday's slot,
                // endpoint, live owner or physical GPU evidence. The
                // readiness contract expects a queued job, so project its
                // unchanged frozen job as waiting without mutating state.
                const distributedLearner=
                    job.project_id==='courier'&&job.distributed_courier_managed===true||
                    job.project_id==='tinybrains'&&job.distributed_rollout_managed===true;
                const groupStillReady=!(distributedLearner||job.project_id==='bees_rollout')||
                    nativeStartReadiness(snapshot,{...job,status:'waiting_adapter'}).eligible;
                const automationValid=!job.automation_start_session_id||
                    (this.automation.enabled&&
                     this.automation.session_id===job.automation_start_session_id&&
                     this.automation.agent_instances[machineId]===
                        this.agentReports.get(machineId)?.instance_id);
                if(!adapterInstalled||!automationValid||!groupStillReady||
                    !lease.receipt_fresh||
                    machine.native_preflight_passed!==true||
                    !supportsEvaluation(machine.evaluation_suites,job)||
                    !supportsJobRuntime(machine,job)||
                    !distributedRolloutHost(snapshot,job,machine)||
                    !courierLineageHost(snapshot,job,machine)||
                    nativeResourceBlock(job,lease)||
                    gpuStartBlock(job,lease,machine)) {
                    // A previously offered Start may already own a process.
                    // Recover observation without re-authorizing a launch.
                    if(typeof job.start_first_offered_at!=='string')continue;
                    action='inspect';
                }
            }
            let probeRecoveryOnly=false;
            if(action==='qualify_gpu') {
                const proof=job.gpu_qualification;
                if(proof.lease_id!==lease.id||proof.automation_paused||
                    !gpuProbeWorkerReady(job,lease,machine))
                    continue;
                const blocked=gpuProbeBlock(job,lease,machine);
                if(blocked&&proof.first_offered_at===null&&!proof.cleanup_only)continue;
                // An offered probe can still owe a result when its lease
                // loses eligibility. The worker rejects an order without
                // a fresh receipt and reports whether cleanup is verified.
                probeRecoveryOnly=Boolean(blocked||proof.cleanup_only);
            }
            if(action==='start'&&job.start_first_offered_at==null) {
                // Persist the point of no return before the order can leave
                // the coordinator, including when the HTTP reply is lost.
                const next=copy(this.state);
                next.jobs.find(j=>j.id===job.id).start_first_offered_at=now();
                this.commit(next);
            }
            if(action==='qualify_gpu'&&job.gpu_qualification.first_offered_at==null) {
                const next=copy(this.state);
                next.jobs.find(j=>j.id===job.id).gpu_qualification.first_offered_at=now();
                this.commit(next);
            }
            this.executionOrderCursor.set(machineId+':'+priority(job),job.id);
            return [{
                action,dispatch_id:action==='qualify_gpu'
                    ?job.gpu_qualification.request_id:job.dispatch_id,
                ...(action==='inspect'&&priority(job)<=3?{refresh_native_observation:true}:{}),
                job:{
                    id:job.id,project_id:job.project_id,adapter:job.adapter,
                    lease_id:job.lease_id,status:'waiting_adapter',
                    frozen_parameters:copy(job.frozen_parameters),
                    configuration_sha256:job.configuration_sha256,
                    continuation_of_job_id:job.continuation_of_job_id||null,
                    ...(job.continuation_mode?{continuation_mode:job.continuation_mode}:{}),
                    artifact_lineage_root_id:job.artifact_lineage_root_id||job.id,
                    resources:copy(job.resources),
                    ...(action==='start'&&job.project_id==='bees_native'
                        ?{metric_selection:copy(job.metric_selection??null)}:{}),
                    ...(action==='inspect'&&job.checkpoint_reinspection_requested_at
                        ?{reverify_checkpoint:true}:{}),
                    ...(job.evaluation_stop?{evaluation_stop:copy(job.evaluation_stop)}:{}),
                    ...(action==='stop'&&job.project_id==='bees_native'&&
                        evaluationComplete(job.evaluation_stop_evidence,
                            job.evaluation_stop,job.dispatch_id)?{
                        evaluation_stop_checkpoint_sha256:job.evaluation_stop_evidence.checkpoint_sha256,
                    }:action==='stop'&&job.project_id==='bees_native'&&
                        job.evaluation_monitor?.regression_alert?.stop_on_regression===true&&
                        job.evaluation_regression_stop_evidence?.dispatch_id===job.dispatch_id&&
                        SHA256.test(String(job.evaluation_regression_stop_evidence?.checkpoint_sha256||''))?{
                        evaluation_stop_checkpoint_sha256:job.evaluation_regression_stop_evidence.checkpoint_sha256,
                        evaluation_stop_kind:'regression',
                    }:{}),
                    ...(job.evaluation_monitor?{evaluation_monitor:copy(job.evaluation_monitor)}:{}),
                    ...(job.project_id==='bees_native'&&activeEvaluation(job)?{
                        evaluation_archive_ack:job.bees_evaluation_archive_cursor||null,
                        bees_baseline_checkpoint_known:Boolean(job.bees_baseline_checkpoint),
                        ...(['finished','stopped','failed'].includes(job.status)?{
                            bees_final_evaluation_needed:missingFinalEvaluationRules(job,true).length>0,
                        }:{}),
                        evaluation_failure_archive_ack:(()=>{
                            try {
                                return this.evaluationHistory.latestFailure(job,
                                    evaluationRules(activeEvaluation(job))[0].suite_id);
                            }catch {return null;}
                        })(),
                    }:{}),
                    ...(lease.status==='released'||verifiedTinyBrainsTerminal(job)
                        ?{final_checkpoint_sha256:job.checkpoint_model_sha256}:{}),
                    ...(terminalTinyBrainsBacklog(job)?{drain_checkpoint_backlog:true}:{}),
                    ...(job.expected_parent_model_sha256
                        ?{expected_parent_model_sha256:job.expected_parent_model_sha256}:{}),
                },
                lease:{
                    id:lease.id,job_id:job.id,project_id:lease.project_id,
                    machine_id:lease.machine_id,issued_by:lease.issued_by,
                    status:lease.status,receipt_fresh:lease.receipt_fresh&&!probeRecoveryOnly,
                    resources:copy(lease.resources),
                    gpu_bindings:copy(lease.gpu_bindings||[]),
                },
            }];
        }
        return [];
    }
    // Withhold physical GPU admission capacity for existing Bees or other
    // independently owned jobs. These limits only constrain new Hub leases.
    // No native GPU quotas are created, and an issued lease is never resized.
    updateMachineGpuBudget(value) {
        if(!object(value)||value.confirm_budget!==true||
            !ID.test(String(value.machine_id||'')))
            throw Error('Explicitly confirm the machine whose Hub GPU budget will change.');
        if(this.automation.enabled)
            throw Error('Disarm native queue automation before changing GPU budgets.');
        const machine=this.state.machines.find(m=>m.id===value.machine_id);
        if(!machine)throw Error('Machine not registered.');
        if(!Array.isArray(value.expected_gpus)||
            JSON.stringify(value.expected_gpus)!==JSON.stringify(machine.gpus))
            throw Error('Machine GPU configuration changed; refresh before saving its budget.');
        const before=configuredGpus(machine.gpus);
        if(!before.length)throw Error('Configure physical GPUs before setting their admission budgets.');
        const requested=configuredGpus(value.gpus);
        if(requested.length!==before.length||requested.some((g,i)=>
            g.id!==before[i].id||g.vram_mb!==before[i].vram_mb||
            g.pci_address!==before[i].pci_address))
            throw Error('GPU budgets cannot change device identity, PCI address or nominal VRAM.');
        if(this.state.reservations.some(lease=>{
            if(lease.machine_id!==machine.id||
                !['active','offered','acknowledged'].includes(lease.status))return false;
            try{return resourceRequest(lease.resources).gpu_count!==0;}
            catch{return true;} // Unreconciled leases may own the entire GPU.
        }))
            throw Error('Release or finish existing GPU-bearing leases before changing GPU budgets.');
        if(JSON.stringify(before)===JSON.stringify(requested))
            return {machine_id:machine.id,gpus:before,changed:false};
        const next=copy(this.state);
        next.machines.find(m=>m.id===machine.id).gpus=requested;
        this.commit(next);
        return {machine_id:machine.id,gpus:copy(requested),changed:true};
    }
    bindMachineGpus(value) {
        if(!object(value)||value.confirm_bind!==true||
            !ID.test(String(value.machine_id||'')))
            throw Error('Explicitly confirm the machine whose GPU bindings will change.');
        const gpu=configuredGpus(value.gpus,true);
        const snapshot=this.snapshot();
        const machine=snapshot.machines.find(m=>m.id===value.machine_id);
        if(!machine||machine.status!=='connected'||
            !['amdgpu-sysfs-v1','nvidia-smi-v1'].includes(machine.gpu_inventory_source))
            throw Error('A fresh authenticated physical GPU inventory is required to bind GPUs.');
        if(gpu.some(g=>!machine.observed_gpus.some(actual=>
            actual.pci_address===g.pci_address)))
            throw Error('Configured PCI GPU does not match a currently observed physical device.');
        if(this.state.reservations.some(l=>{
            if(l.machine_id!==machine.id||
                !['active','offered','acknowledged'].includes(l.status))return false;
            try { return resourceRequest(l.resources).gpu_count!==0; }
            catch { return true; } // Unreconciled claims may own a GPU.
        }))
            throw Error('Release all GPU-bearing leases before rebinding machine GPU identities.');
        // Rebinding is a physical identity operation, not permission to
        // increase Hub GPU admission. Preserve configured budgets for the
        // same logical ID even when an older client omits the new fields.
        const retained=gpu.map(g=>{
            const previous=machine.gpus.find(old=>old.id===g.id);
            return previous?{...g,
                hub_vram_mb:Math.min(g.vram_mb,
                    previous.hub_vram_mb??previous.vram_mb),
                hub_compute_pct:previous.hub_compute_pct??100,
            }:g;
        });
        const next=copy(this.state);
        const target=next.machines.find(m=>m.id===machine.id);
        target.gpus=retained;
        target.bees_gpu_inventory_initialized=true;
        this.commit(next);
        return {machine_id:machine.id,gpus:copy(retained)};
    }
    approveMachineReinstallation(value) {
        if(!object(value)||value.confirm_reinstall!==true||
            !ID.test(String(value.machine_id||''))||
            Object.keys(value).some(key=>
                !['machine_id','confirm_reinstall'].includes(key)))
            throw Error('Confirm which machine identity may be reinstalled.');
        const machine=this.state.machines.find(m=>m.id===value.machine_id);
        if(!machine||!machine.agent_key_sha256)
            throw Error('This machine has no prior enrollment to recover.');
        const report=this.agentReports.get(machine.id);
        if(report&&Date.now()-report.received_ms>=0&&
            Date.now()-report.received_ms<AGENT_HEARTBEAT_TTL_MS)
            throw Error('The old worker is still connected. Do not replace an active agent.');
        if(this.state.reservations.some(lease=>
            lease.machine_id===machine.id&&
            ['active','offered','acknowledged'].includes(lease.status)))
            throw Error('Release outstanding machine capacity claims before reinstalling.');
        if(this.state.jobs.some(job=>
            job.assigned_machine_id===machine.id&&job.dispatch_id&&
            !job.capacity_released_at&&
            !['finished','failed','stopped','cancelled'].includes(job.status)))
            throw Error('Reconcile uncertain or unfinished native jobs before reinstalling.');
        const next=copy(this.state);
        next.machines.find(m=>m.id===machine.id).bootstrap_reinstall_approved_until=
            new Date(Date.now()+15*60*1000).toISOString();
        this.commit(next);
        return {machine_id:machine.id,reinstall_approved:true,
            expires_at:next.machines.find(m=>m.id===machine.id)
                .bootstrap_reinstall_approved_until};
    }
    enrollMachine(value) {
        if (!object(value) || !ID.test(String(value.machine_id || '')))
            throw Error('Invalid machine identity.');
        const next = copy(this.state);
        const machine = next.machines.find(x => x.id === value.machine_id);
        if (!machine) throw Error('Machine not registered.');
        if (machine.agent_key_sha256 && value.confirm_rotate !== true)
            throw Error('Explicitly confirm replacing this agent credential.');
        if (value.confirm_enroll !== true)
            throw Error('Explicitly confirm issuing a machine credential.');
        // 256-bit secrets are not stored in plaintext. This value is returned
        // only by this enrollment call; future snapshots never reveal it.
        const token = crypto.randomBytes(32).toString('hex');
        machine.agent_key_sha256 = fingerprint(machine.id, token);
        this.commit(next);
        this.invalidateAgentIdentity(machine.id,'Agent credential changed; review and re-arm native automation.');
        return {machine_id:machine.id, agent_token:token};
    }
    revokeMachine(value) {
        if (!object(value) || !ID.test(String(value.machine_id || '')) ||
            value.confirm_revoke !== true)
            throw Error('Explicitly confirm the machine credential revocation.');
        const next = copy(this.state);
        const machine = next.machines.find(x => x.id === value.machine_id);
        if (!machine) throw Error('Machine not registered.');
        delete machine.agent_key_sha256;
        this.commit(next);
        this.invalidateAgentIdentity(machine.id,'Agent credential revoked; review and re-arm native automation.');
        return {machine_id:machine.id, revoked:true};
    }
    invalidateAgentIdentity(machineId,reason) {
        this.agentReports.delete(machineId);
        for (const lease of this.state.reservations)
            if (lease.machine_id===machineId) this.leaseReceipts.delete(lease.id);
        for(const job of this.state.jobs)
            if(job.assigned_machine_id===machineId)
                this.executionTelemetry.delete(job.id);
        if((this.automation.enabled&&this.automation.machine_ids.includes(machineId))||
            this.state.automation_restart?.machine_ids?.includes(machineId)) {
            if(this.updateRecovery.has(machineId)) {
                this.automation.waiting_reason=
                    'Machine '+machineId+' is applying an authenticated update; native jobs remain owned.';
            }else this.disarmUnsafeAutomation(Error(reason));
        }
    }
    // The worker-only listener uses the same machine-scoped credential
    // for heartbeat and read-only evaluation scheduling. Never authorize
    // one enrolled worker to inspect another worker's dispatches.
    authenticateAgent(machineId,token) {
        const machine=ID.test(String(machineId||''))
            ?this.state.machines.find(x=>x.id===machineId):null;
        if(!machine||!machine.agent_key_sha256||
            typeof token!=='string'||!/^[0-9a-f]{64}$/.test(token)) {
            const error=Error('Agent authentication failed.');
            error.status=401;throw error;
        }
        const expected=Buffer.from(machine.agent_key_sha256,'hex');
        const supplied=Buffer.from(fingerprint(machine.id,token),'hex');
        if(expected.length!==supplied.length||
            !crypto.timingSafeEqual(expected,supplied)) {
            const error=Error('Agent authentication failed.');
            error.status=401;throw error;
        }
        return machine;
    }
    authenticatedEvaluationTargets(machineId,token,projectId,suiteId) {
        const machine=this.authenticateAgent(machineId,token);
        return this.evaluationTargets(projectId,machine.id,suiteId);
    }
    // The loopback administrator may schedule only actions on units
    // already observed by the enrolled agent. No command, path, or
    // executable supplied by the browser crosses this trust boundary.
    queueEvaluatorAction(value) {
        if(!object(value)||Object.keys(value).some(key=>
            !['machine_id','unit','action','confirm_action'].includes(key))||
            value.confirm_action!==true||!ID.test(String(value.machine_id||''))||
            typeof value.unit!=='string'||value.unit.length>160||
            !['start','stop','restart','run','setup','refresh','restart-agent'].includes(value.action))
            throw Error('Confirm a bounded action for an enrolled evaluator service.');
        const host=this.snapshot().machines.find(m=>m.id===value.machine_id);
        const setup=value.action==='setup'&&
            ['@setup:tinybrains','@setup:courier'].includes(value.unit);
        const restartAgent=value.action==='restart-agent'&&value.unit==='@agent';
        const row=host?.evaluator_services?.find(item=>item.unit===value.unit);
        const project=restartAgent?'agent':setup?value.unit.slice('@setup:'.length):row?.project;
        const executor=restartAgent||setup?'systemd-user':row?.executor;
        if(!host||host.status!=='connected'||
            !['tinybrains','courier','agent'].includes(project)||
            !['systemd-user','windows-service'].includes(executor)||
            (setup&&(!host.installed_projects?.includes(project)||
                host.agent_platform!=='linux'))||
            (restartAgent&&(host.agent_platform!=='linux'||!host.agent_enrolled||
                this.state.jobs.some(job=>
                    (!job.assigned_machine_id||job.assigned_machine_id===host.id)&&
                    ['start_requested','launch_requested','running','stop_requested','unverified']
                        .includes(job.status))))||
            (!setup&&!restartAgent&&(!row||
                (row.executor==='systemd-user'&&host.agent_platform!=='linux')||
                (row.executor==='windows-service'&&host.agent_platform!=='win32')))||
            (!setup&&value.action==='setup')||
            (!restartAgent&&value.action==='restart-agent')||
            (value.action==='refresh'&&
                (project!=='tinybrains'||executor!=='systemd-user'||
                    !new RegExp('^bees-experiment-hub-tinybrains-'+
                        host.id+'-evaluator-(nano|micro)\\.service$').test(value.unit)))||
            (executor==='windows-service'&&!['start','stop'].includes(value.action))||
            (value.action==='run'&&executor!=='systemd-user'))
            throw Error('An online enrolled agent must approve the exact evaluator service and action.');
        const all=this.state.evaluator_actions||[];
        if(all.some(action=>action.machine_id===host.id&&action.project===project&&
            ['pending','dispatched','awaiting_restart','unverified'].includes(action.status))) {
            const error=Error('A previous evaluator action needs completion or manual reconciliation.');
            error.status=409;throw error;
        }
        const next=copy(this.state);
        next.evaluator_actions=(next.evaluator_actions||[]).filter(action=>
            ['pending','dispatched','awaiting_restart','unverified'].includes(action.status)).concat(
            (next.evaluator_actions||[]).filter(action=>
                !['pending','dispatched','awaiting_restart','unverified'].includes(action.status)).slice(-63));
        if(next.evaluator_actions.length>=64)
            throw Error('Too many unresolved evaluator operations; reconcile them first.');
        const action={id:crypto.randomUUID(),machine_id:host.id,
            unit:value.unit,project,executor,
            action:value.action,status:'pending',created_at:now()};
        next.evaluator_actions.push(action);
        this.commit(next);
        return copy(action);
    }
    // Manual reconciliation never issues a second command. A nonresponsive
    // remote service must be inspected before the operator can reissue it.
    reconcileEvaluatorAction(value) {
        if(!object(value)||Object.keys(value).some(key=>
            !['id','confirm_reconcile'].includes(key))||
            value.confirm_reconcile!==true||!UUID.test(String(value.id||'')))
            throw Error('Explicit remote evaluator reconciliation is required.');
        const entry=(this.state.evaluator_actions||[]).find(a=>a.id===value.id);
        if(!entry||!['pending','dispatched','awaiting_restart','unverified'].includes(entry.status))
            throw Error('No outstanding evaluator operation has this identity.');
        if(['dispatched','awaiting_restart'].includes(entry.status)&&
            Date.now()-Date.parse(entry.dispatched_at||'')<120000)
            throw Error('Wait for the agent result before reconciling a dispatched operation.');
        if(entry.status!=='pending') {
            const host=this.snapshot().machines.find(m=>m.id===entry.machine_id);
            if(host?.status!=='connected'||
                (entry.action==='setup'
                    ?!host.installed_projects?.includes(entry.project)
                    :entry.action==='restart-agent'
                        ?host.agent_platform!=='linux'
                        :!host.evaluator_services?.some(service=>
                            service.unit===entry.unit&&service.executor===entry.executor)))
                throw Error('Refresh the enrolled agent service observation before reconciling.');
        }
        const next=copy(this.state);
        const saved=next.evaluator_actions.find(a=>a.id===entry.id);
        saved.status=entry.status==='pending'?'cancelled':'reviewed';
        saved.finished_at=now();
        saved.reason=entry.status==='pending'
            ?'Cancelled before dispatch.'
            :'Operator explicitly reconciled the observed remote service; original action not replayed.';
        this.commit(next);
        return copy(saved);
    }
    evaluatorActionReport(next,machine,items,instance) {
        if(!Array.isArray(items)||items.length>1)
            throw Error('Invalid evaluator result batch.');
        let changed=false;
        for(const report of items) {
            if(!object(report)||Object.keys(report).some(key=>
                    !['id','unit','status','diagnostic'].includes(key))||
                !UUID.test(String(report.id||''))||
                typeof report.unit!=='string'||
                !['completed','failed'].includes(report.status)||
                (report.diagnostic!==undefined&&
                    (typeof report.diagnostic!=='string'||report.diagnostic.length>200)))
                throw Error('Invalid authenticated evaluator action report.');
            const saved=(next.evaluator_actions||[]).find(item=>
                item.id===report.id&&item.machine_id===machine.id&&
                item.unit===report.unit);
            if(!saved||!['dispatched','awaiting_restart'].includes(saved.status)||
                saved.agent_instance_id!==instance||
                (saved.status==='awaiting_restart'&&report.status!=='failed'))continue;
            saved.status=saved.action==='restart-agent'&&report.status==='completed'
                ?'awaiting_restart':report.status;
            if(saved.status!=='awaiting_restart')saved.finished_at=now();
            if(report.diagnostic)saved.reason=report.diagnostic;
            changed=true;
        }
        return changed;
    }
    offerEvaluatorAction(machine,instance) {
        if(!UUID.test(String(instance||'')))return [];
        const snapshot=this.state;
        const item=(snapshot.evaluator_actions||[]).find(action=>
            action.machine_id===machine.id&&action.status==='pending');
        if(!item)return [];
        const observed=this.agentReports.get(machine.id);
        if(!observed||observed.instance_id!==instance||
            (item.action==='setup'
                ?!(observed.platform==='linux'&&
                    observed.installed_projects?.includes(item.project))
                :item.action==='restart-agent'
                    ?observed.platform!=='linux'
                    :!observed.evaluator_services?.some(service=>
                        service.unit===item.unit&&service.project===item.project&&
                        service.executor===item.executor)))return [];
        const next=copy(this.state);
        const pending=next.evaluator_actions.find(action=>action.id===item.id);
        pending.status='dispatched';
        pending.dispatched_at=now();
        pending.agent_instance_id=instance;
        // Commit before sending. A lost HTTP response or restart can only
        // leave an unverified operation, never trigger an automatic replay.
        this.commit(next);
        return [{id:item.id,unit:item.unit,action:item.action}];
    }
    heartbeat(value, token) {
        if (!object(value) || !ID.test(String(value.machine_id || '')))
            throw Error('Invalid agent identity.');
        // A one-shot agent's final report can durably acknowledge native
        // results, but must not receive a new instruction it will not run.
        // In particular, constructing a Start order persists its first-offer
        // point of no return even if the final response is discarded.
        if(value.request_execution_orders!==undefined&&
            typeof value.request_execution_orders!=='boolean')
            throw Error('Invalid native instruction request preference.');
        if(value.close_agent_session!==undefined&&
            typeof value.close_agent_session!=='boolean')
            throw Error('Invalid agent session closure request.');
        if(value.close_agent_session===true&&value.request_execution_orders!==false)
            throw Error('Agent may sign off only with native instruction delivery disabled.');
        const machine=this.authenticateAgent(value.machine_id,token);
        const report = boundedReport(value);
        const received = Date.now();
        const instance=value.agent_instance_id;
        if(report.local_executor &&
            (typeof instance!=='string'||
             !/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(instance)))
            throw Error('Native execution agent requires a process instance identity.');
        const previous=this.agentReports.get(machine.id);
        if(instance&&this.closedAgentInstances.get(machine.id)?.includes(instance)) {
            const error=Error('Agent instance has already signed off; start a new service instance.');
            error.status=409;
            throw error;
        }
        const restartApproval=(this.state.evaluator_actions||[]).find(action=>
            action.machine_id===machine.id&&action.action==='restart-agent'&&
            action.status==='awaiting_restart'&&action.agent_instance_id!==instance&&
            UUID.test(String(instance||'')));
        if(previous&&previous.local_executor&&!restartApproval&&
            (received<previous.received_ms||
                received-previous.received_ms<AGENT_HEARTBEAT_TTL_MS)&&
            instance!==previous.instance_id) {
            const error=Error('Another authenticated native agent instance is still active.');
            error.status=409;throw error;
        }
        const ids=value.observed_lease_ids==null?[]:value.observed_lease_ids;
        if (!Array.isArray(ids) || ids.length>100 ||
            ids.some(id=>typeof id!=='string'||!/^[0-9a-f-]{36}$/.test(id)) ||
            new Set(ids).size!==ids.length)
            throw Error('Invalid observed lease IDs.');
        // Only this authenticated machine may acknowledge its own offers.
        // No lease is evidence of OS resource enforcement.
        const next=copy(this.state);
        if(restartApproval) {
            const completed=next.evaluator_actions.find(item=>item.id===restartApproval.id);
            completed.status='completed';
            completed.finished_at=now();
            completed.reason='A fresh authenticated agent instance confirmed the requested restart.';
        }
        // Receipt IDs are based on the agent's previous offer response,
        // while this heartbeat reports the current host capacity. Reject
        // carried-over IDs if *all* outstanding claims no longer fit.
        const withinCapacity=claimsFitCpuRam(next.reservations,machine,report.cpus,report.ram_mb);
        const acknowledgedIds=new Set();
        let changed=Boolean(restartApproval);
        for (const id of ids) {
            if(!withinCapacity)break;
            const lease=next.reservations.find(x=>x.id===id &&
                x.machine_id===machine.id && x.issued_by==='experiment-hub');
            if (!lease || !['offered','acknowledged'].includes(lease.status)) continue;
            if(physicalGpuBindings(machine,report,lease.resources,lease.gpu_bindings)===null)
                continue;
            acknowledgedIds.add(id);
            if (lease.status==='offered') {
                lease.status='acknowledged';
                lease.acknowledged_at=new Date(received).toISOString();
                changed=true;
            }
        }
        const reports=value.execution_reports==null?[]:value.execution_reports;
        if(reports.length&&(!report.local_executor||
            !['linux','win32'].includes(report.platform)))
            throw Error('Native lifecycle reports require a locally enabled supported executor.');
        const acceptedReports=new Map();
        if(this.recordExecution(next,machine,reports,acceptedReports,report.evaluation_suites,received))
            changed=true;
        const evaluatorReports=value.evaluator_action_reports??[];
        if(evaluatorReports.length&&!UUID.test(String(instance||'')))
            throw Error('Evaluator action reports require a live agent instance identity.');
        if(this.evaluatorActionReport(next,machine,evaluatorReports,instance))
            changed=true;
        const gpuReports=value.gpu_qualification_reports==null
            ?[]:value.gpu_qualification_reports;
        if(gpuReports.length&&(!report.local_executor||
            report.platform!=='linux'||!report.native_preflight_passed))
            throw Error('GPU access reports require a qualified Linux executor.');
        if(this.recordGpuQualifications(next,machine,gpuReports,instance))
            changed=true;
        // A GPU that disappeared or changed after a successful access
        // proof may be reenumerated with different render-node identity.
        // Re-acknowledging the same PCI address must never revive that
        // old cgroup access proof. An explicit new probe is required.
        for(const job of next.jobs) {
            const proof=job.gpu_qualification;
            if(proof?.status!=='verified'||proof.machine_id!==machine.id)
                continue;
            const lease=next.reservations.find(l=>l.id===proof.lease_id);
            if(!lease||physicalGpuBindings(machine,report,
                lease.resources,lease.gpu_bindings)===null) {
                proof.status='stale';
                proof.diagnostic='Physical GPU identity changed or disappeared; request a fresh device access probe.';
                changed=true;
            }
        }
        // Save only genuinely changed, validated authoring metadata. This
        // comes from the already authenticated heartbeat, never browser
        // input. It remains available when the agent or coordinator restarts.
        if(report.local_executor&&
            report.installed_projects.includes('tinybrains')&&
            report.design_catalog?.tinybrains) {
            const registered=next.machines.find(m=>m.id===machine.id);
            const trusted={tinybrains:report.design_catalog.tinybrains};
            if(registered&&JSON.stringify(registered.trusted_design_catalog)!==
                    JSON.stringify(trusted)) {
                registered.trusted_design_catalog=copy(trusted);
                changed=true;
            }
        }
        if (changed) this.commit(next);
        // Keep non-authoritative history independent from the native Stop
        // path. Only a separate, explicitly opted-in and immutable receipt
        // regression decision may request native Stop after fsynced archive.
        const regressionStops=new Map(),beesArchiveCursors=new Map();
        // Machine registration contains enrollment identity, not the
        // authenticated heartbeat's advertised evaluator capabilities.
        const reportedEvaluationSuites=report.evaluation_suites;
        const advanceBeesArchive=(job,receipt)=>{
            if(this.evaluationHistory.matchesReceipt(job,receipt))
                beesArchiveCursors.set(job.id,receipt);
        };
        for(const report of reports) {
            const job=this.state.jobs.find(j=>j.id===report.job_id);
            const policy=activeEvaluation(job);
            if(!job||!policy||job.dispatch_id!==report.dispatch_id)continue;
            // Only an authenticated, lifecycle-accepted native observation
            // may produce a diagnostic entry. Receipt-reader failures have
            // no trustworthy checkpoint coordinate or outcome count.
            for(const issue of acceptedReports.get(job.id)?.evaluationIssues||[]) {
                const rule=evaluationRules(policy).find(rule=>
                    issue.startsWith(rule.suite_id+': '));
                this.evaluationHistory.recordIssue(job,issue,rule?.suite_id||null);
            }
            for(const failure of acceptedReports.get(job.id)?.evaluationFailures||[])
                this.evaluationHistory.recordFailure(job,failure);
            // A released native owner may still report a failed attempt at
            // its pinned final checkpoint. Archive only exact-final failures
            // from an authenticated, verified terminal job. Do not revive
            // the lease, add telemetry or treat a failure as a Stop result.
            const terminalFailureReport=!acceptedReports.has(job.id)&&
                ['finished','stopped'].includes(job.status)&&
                report.state===job.status&&
                (job.capacity_released_at||verifiedTinyBrainsTerminal(job)&&
                    this.state.reservations.some(lease=>lease.id===job.lease_id&&
                        lease.job_id===job.id&&lease.machine_id===machine.id&&
                        lease.status==='acknowledged'))&&
                job.assigned_machine_id===machine.id&&
                report.lease_id===job.lease_id&&
                SHA256.test(String(job.checkpoint_model_sha256||''))&&
                (job.status==='finished'&&job.checkpoint_ready_verified===true||
                 job.status==='stopped'&&job.checkpoint_stop_verified===true)&&
                supportsEvaluation(reportedEvaluationSuites,job);
            // Terminal reads may fail without a score. Retain those
            // diagnostics just as for running jobs, so archive waits are
            // explainable rather than indefinitely silent.
            if(terminalFailureReport) {
                const issues=report.evaluation_issues||
                    (report.evaluation_issue?[report.evaluation_issue]:[]);
                for(const issue of issues) {
                    const rule=evaluationRules(policy).find(rule=>
                        issue.startsWith(rule.suite_id+': '));
                    this.evaluationHistory.recordIssue(job,issue,rule?.suite_id||null);
                }
            }
            const beesTerminal=job.project_id==='bees_native'&&
                ['finished','stopped','failed'].includes(job.status)&&
                report.state===job.status&&job.assigned_machine_id===machine.id&&
                report.lease_id===job.lease_id&&
                supportsEvaluation(reportedEvaluationSuites,job);
            if((terminalFailureReport||beesTerminal)&&Array.isArray(report.evaluation_failures)&&
                report.evaluation_failures.length<=8)
                for(const failure of report.evaluation_failures)
                    if(beesTerminal||failure?.checkpoint_sha256===job.checkpoint_model_sha256)
                        this.evaluationHistory.recordFailure(job,failure);
            if(beesTerminal&&!terminalFailureReport)
                for(const issue of report.evaluation_issues||[])
                    this.evaluationHistory.recordIssue(job,issue,
                        evaluationRules(policy).find(rule=>issue.startsWith(rule.suite_id+': '))?.suite_id||null);
            const raw=Array.isArray(report.evaluations)?report.evaluations:
                report.evaluation?[report.evaluation]:[];
            for(const value of raw) {
                try {
                    const rule=evaluationRules(policy)
                        .find(rule=>rule.suite_id===value?.suite_id);
                    if(!rule)continue;
                    const receipt=evaluationEvidence(value,rule,job.dispatch_id);
                    const stored=(job.evaluation_candidates||[])
                        .find(c=>c.checkpoint_sha256===receipt.checkpoint_sha256)
                        ?.receipts?.[receipt.suite_id];
                    // Late monitor receipts are history-only and must not
                    // enter the bounded candidate or success-stop cache.
                    const late=terminalFailureReport&&raw.length<=evaluationRules(policy).length&&
                        raw.filter(value=>value?.suite_id===rule.suite_id).length===1&&
                        job.evaluation_suite_definitions?.[rule.suite_id]===receipt.suite_sha256&&
                        lateTinyBrainsReceipt(job,report,value,rule);
                    if(late) {
                        this.evaluationHistory.record(job,late);
                        continue;
                    }
                    if(stored&&JSON.stringify(stored)===JSON.stringify(receipt)) {
                        this.evaluationHistory.record(job,receipt);
                        if(job.project_id==='bees_native'&&report.state==='running'&&
                            acceptedReports.has(job.id))advanceBeesArchive(job,receipt);
                        if(report.state==='running'&&job.status==='running'&&
                            acceptedReports.has(job.id)&&
                            job.evaluation_monitor?.regression_alert?.stop_on_regression===true&&
                            receipt.metrics?.gpu_strength_backend?.value!==1) {
                            const decision=this.evaluationHistory.regressionStopDecision(job,receipt);
                            if(decision)regressionStops.set(job.id,decision);
                        }
                    }
                }catch { /* Reject unaccepted or unrelated receipt observations. */ }
            }
            // A late intermediate checkpoint is never a final receipt or
            // success/regression Stop trigger. Preserve its measurements in
            // the durable chart history without replacing candidate cohorts.
            if((beesTerminal||job.project_id==='bees_native'&&
                job.status==='stop_requested'&&report.state==='stop_requested'&&
                acceptedReports.has(job.id))&&report.bees_checkpoint_evaluation!=null) {
                const rule=evaluationRules(policy)[0];
                try {
                    const receipt=evaluationEvidence(report.bees_checkpoint_evaluation,rule,job.dispatch_id);
                    const pinned=job.evaluation_suite_definitions?.[rule.suite_id];
                    if(!receipt.suite_sha256||!receipt.runtime_sha256||
                        (!automaticCurriculumEvaluation(job)&&pinned&&pinned!==receipt.suite_sha256)||
                        conflictingEvaluationReceipt(job,receipt))
                        throw Error('Conflicting or unpinned Bees intermediate checkpoint receipt.');
                    this.evaluationHistory.record(job,receipt);
                    advanceBeesArchive(job,receipt);
                }catch(error) {
                    this.evaluationHistory.recordIssue(job,
                        (rule.suite_id+': checkpoint history: '+String(error.message||error)).slice(0,160),
                        rule.suite_id);
                }
            }
        }
        // Commit an independent regression Stop as a normal durable native
        // lifecycle transition, never as a model-selection or continuation
        // authorization. The original authenticated owner remains responsible
        // for stopping, verifying checkpoints and releasing resources.
        if(regressionStops.size||beesArchiveCursors.size) {
            const updated=copy(this.state);
            let stopChanged=false;
            for(const [jobId,receipt] of beesArchiveCursors) {
                const job=updated.jobs.find(item=>item.id===jobId);
                if(!job||job.dispatch_id!==receipt.dispatch_id)continue;
                if(job.bees_evaluation_archive_cursor!==receipt.checkpoint_sha256) {
                    job.bees_evaluation_archive_cursor=receipt.checkpoint_sha256;
                    job.evaluation_suite_definitions={...job.evaluation_suite_definitions,
                        [receipt.suite_id]:receipt.suite_sha256};
                    stopChanged=true;
                }
            }
            for(const [jobId,evidence] of regressionStops) {
                const job=updated.jobs.find(j=>j.id===jobId);
                const lease=updated.reservations.find(l=>
                    l.id===job?.lease_id&&l.job_id===jobId&&
                    l.project_id===job.project_id&&
                    l.machine_id===machine.id&&l.status==='acknowledged');
                if(!job||job.status!=='running'||job.stop_requested_at||
                    job.evaluation_monitor?.regression_alert?.stop_on_regression!==true||
                    job.dispatch_id!==evidence.dispatch_id||
                    job.assigned_machine_id!==machine.id||!lease)continue;
                job.status='stop_requested';
                job.stop_requested_at=now();
                job.status_reason='Confirmed independent evaluation regression on '+
                    evidence.suite_id+' at checkpoint update '+evidence.steps_completed+
                    '; awaiting verified native Stop.';
                job.evaluation_regression_stop_evidence=evidence;
                stopChanged=true;
            }
            if(stopChanged)this.commit(updated);
        }
        // Do not mark receipt or liveness until the durable acknowledgement
        // succeeds. A disk failure leaves the previous lease available.
        // Check the previous heartbeat before replacing it. A reconnect
        // must not erase an expired gap before the scheduler observes it.
        if(this.automation.enabled) {
            this.reconcileAutomationContinuity(received);
        }
        // A disconnected or replaced agent must re-observe its native
        // services before evaluator worklists or resource-rate samples
        // can use their prior execution state. Clear only ephemeral data;
        // retained job ownership and native leases are unchanged.
        if(previous&&(received<previous.received_ms||
            received-previous.received_ms>=AGENT_HEARTBEAT_TTL_MS||
            previous.instance_id!==(instance||null)||
            previous.local_executor!==report.local_executor)) {
            for(const job of this.state.jobs)
                if(job.assigned_machine_id===machine.id)
                    this.executionTelemetry.delete(job.id);
        }
        this.agentReports.set(machine.id,{
            ...report,instance_id:instance||null,received_ms:received,
        });
        // Initialize GPU admission only on a new, explicitly Bees-enrolled worker.
        // Existing/manual budgets and explicit empty bindings are never replaced.
        if((machine.bootstrap_projects?.includes('bees')||
            this.state.machine_software_requests?.[machine.id]?.includes('bees'))&&
            !machine.bees_gpu_inventory_initialized&&!machine.gpus?.length&&
            report.native_preflight_passed===true&&report.gpu_projects?.includes('bees_rollout')&&
            report.gpu_devices.length>0) {
            const next=copy(this.state);
            const target=next.machines.find(m=>m.id===machine.id);
            target.gpus=configuredGpus(report.gpu_devices.map((gpu,index)=>({
                id:'gpu'+index,pci_address:gpu.pci_address,vram_mb:gpu.vram_mb,
            })),true);
            target.bees_gpu_inventory_initialized=true;
            this.commit(next);
        }
        if(this.updateRecovery.has(machine.id)&&
            report.local_executor===true&&report.native_preflight_passed===true) {
            if(this.automation.enabled&&
                this.automation.machine_ids.includes(machine.id))
                this.automation.agent_instances[machine.id]=instance;
            this.updateRecovery.delete(machine.id);
            this.automation.waiting_reason=null;
        }
        this.recordMachineConnectivity(machine.id,'connected',received);
        // A successful heartbeat supersedes the previous receipt set for
        // this machine. Missing IDs, reduced CPU/RAM capacity, or changed GPU
        // identity revoke *freshness* immediately, without freeing the
        // persisted capacity claims or touching native processes.
        for(const lease of this.state.reservations) {
            if(lease.machine_id!==machine.id)continue;
            if(!acknowledgedIds.has(lease.id))
                this.leaseReceipts.delete(lease.id);
            else if(lease.status==='acknowledged')
                this.leaseReceipts.set(lease.id,received);
        }
        let changedHistory=false,terminalHistory=false;
        for(const item of reports) {
            if(!acceptedReports.has(item.job_id))continue;
            const {progress,evaluation,evaluationIssue,resources}=acceptedReports.get(item.job_id);
            const previousTelemetry=this.executionTelemetry.get(item.job_id);
            const previousProgress=previousTelemetry?.progress||null;
            const job=this.state.jobs.find(j=>j.id===item.job_id);
            // Estimate CPU-core equivalents from authenticated server
            // arrival times, not a worker-supplied wall clock. Neither a
            // restarted agent nor a replaced native dispatch is continuous.
            const elapsedMs=received-Date.parse(previousTelemetry?.at||'');
            const cpuAfter=item.cpu_time_ns;
            const cpuBeforeSeconds=observedCpuSeconds(previousTelemetry);
            const cpuAfterSeconds=observedCpuSeconds(item);
            const continuous=previousTelemetry?.dispatch_id===item.dispatch_id&&
                previousTelemetry.agent_instance_id===instance&&
                ['running','stop_requested'].includes(previousTelemetry.state)&&
                ['running','stop_requested'].includes(item.state);
            const sampleWindow=continuous&&Number.isFinite(elapsedMs)&&
                elapsedMs>=1000&&elapsedMs<=120000;
            const cpuCores=sampleWindow&&
                cpuBeforeSeconds!==null&&cpuAfterSeconds!==null&&
                cpuAfterSeconds>=cpuBeforeSeconds
                ?1000*(cpuAfterSeconds-cpuBeforeSeconds)/elapsedMs:null;
            // These counters belong to the same verified cgroup. Compare
            // their deltas only across continuous authenticated samples;
            // counters can reset when a native owner is replaced.
            const beforePeriods=previousTelemetry?.cpu_quota_periods;
            const beforeThrottled=previousTelemetry?.cpu_throttle_events;
            const afterPeriods=item.cpu_quota_periods;
            const afterThrottled=item.cpu_throttle_events;
            const periodDelta=afterPeriods-beforePeriods;
            const throttledDelta=afterThrottled-beforeThrottled;
            const throttledPeriodPct=sampleWindow&&
                Number.isSafeInteger(beforePeriods)&&
                Number.isSafeInteger(beforeThrottled)&&
                Number.isSafeInteger(afterPeriods)&&
                Number.isSafeInteger(afterThrottled)&&
                Number.isSafeInteger(periodDelta)&&
                Number.isSafeInteger(throttledDelta)&&
                periodDelta>0&&throttledDelta>=0&&
                throttledDelta<=periodDelta
                ?100*throttledDelta/periodDelta:null;
            // Resource samples are authenticated machine/job observations.
            // GPU values are HOST-WIDE observations on the physically bound
            // device; they are not measured per-job GPU consumption.
            // Diagnoses are observational only: neither native ownership nor
            // checkpoint, stop, admission or promotion decisions use them.
            let chartProgress=null;
            {
                const liveOwner=['running','stop_requested'].includes(item.state);
                const observed={};
                const add=(key,value,unit)=>{
                    if(Number.isFinite(value)&&value>=0&&value<=1e12)
                        observed[key]={value,unit};
                };
                add('job_cpu_cores',cpuCores,'scalar');
                // Process CPU-time deltas are already tied to the verified
                // native dispatch. Normalize against its frozen CPU budget,
                // not host-wide activity or an inferred worker count.
                const leasedCpus=job.resources?.cpus;
                if(Number.isSafeInteger(leasedCpus)&&leasedCpus>0&&cpuCores!==null)
                    add('job_cpu_lease_utilization_pct',
                        100*cpuCores/leasedCpus,'scalar');
                add('job_memory_mb',item.memory_current_mb,'mb');
                add('job_peak_memory_mb',Number.isFinite(item.peak_job_memory_bytes)
                    ?item.peak_job_memory_bytes/1048576:null,'mb');
                add('job_process_tasks',item.process_tasks,'count');
                // These are cumulative cgroup-v2 throttling counters, not
                // sampled durations for individual PPO stages.
                add('job_cpu_throttled_seconds',
                    item.cpu_throttled_seconds,'seconds');
                add('job_cpu_throttle_events',item.cpu_throttle_events,'count');
                add('job_cpu_quota_periods',item.cpu_quota_periods,'count');
                add('job_cpu_quota_throttled_periods_pct',
                    throttledPeriodPct,'scalar');
                const leasedRam=job.resources?.ram_mb;
                if(Number.isSafeInteger(leasedRam)&&leasedRam>0&&
                    Number.isSafeInteger(item.memory_current_mb)&&
                    item.memory_current_mb>=0)
                    add('job_memory_lease_utilization_pct',
                        100*item.memory_current_mb/leasedRam,'scalar');
                if(liveOwner)add('host_cpu_busy_pct',
                    report.host_cpu_busy_pct,'scalar');
                const lease=this.state.reservations.find(l=>
                    l.id===job.lease_id&&l.job_id===job.id);
                const bindings=lease?.gpu_bindings||[];
                for(const [i,binding] of (liveOwner?bindings:[]).entries()) {
                    const device=report.gpu_devices?.find(observedGpu=>
                        observedGpu.pci_address===binding.pci_address);
                    if(!device)continue;
                    add('host_gpu_'+i+'_busy_pct',device.gpu_busy_pct,'scalar');
                    add('host_gpu_'+i+'_used_vram_mb',device.used_vram_mb,'mb');
                    add('host_gpu_'+i+'_power_w',device.power_w,'watts');
                    add('host_gpu_'+i+'_temperature_c',device.temperature_c,'scalar');
                    add('host_gpu_'+i+'_hotspot_temperature_c',
                        device.hotspot_temperature_c,'scalar');
                    if(bindings.length===1) {
                        add('host_gpu_busy_pct',device.gpu_busy_pct,'scalar');
                        add('host_gpu_vram_mb',device.used_vram_mb,'mb');
                        add('host_gpu_power_w',device.power_w,'watts');
                        add('host_gpu_temperature_c',device.temperature_c,'scalar');
                        add('host_gpu_hotspot_temperature_c',
                            device.hotspot_temperature_c,'scalar');
                    }
                }
                // A CPU package is host-wide; a shared reservation cannot be
                // attributed to one run. Likewise never count a physical GPU
                // twice when separate jobs have claims on it.
                const otherClaims=liveOwner?this.state.reservations.filter(r=>
                    r.machine_id===machine.id&&r.job_id!==job.id&&
                    ['active','offered','acknowledged'].includes(r.status)):[];
                const energyLearner=job.project_id==='bees_rollout'
                    ?this.executionTelemetry.get(job.frozen_parameters?.learner_job_id):null;
                const energyLearnerAge=received-Date.parse(energyLearner?.at||'');
                const energyProgress=job.project_id==='bees_rollout'
                    ?(energyLearnerAge>=0&&energyLearnerAge<AGENT_HEARTBEAT_TTL_MS&&
                        ['running','stop_requested'].includes(energyLearner?.state)
                            ?energyLearner.progress:null)
                    :progress&&(!previousProgress||
                        Date.parse(progress.source_modified_at)>=Date.parse(previousProgress.source_modified_at))
                        ?progress:previousProgress;
                const energySample=liveOwner?{at:received,dispatch:item.dispatch_id,
                    machine:machine.id,previousAt:continuous?Date.parse(previousTelemetry.at):null,
                    stage:energyProgress?.metrics?.curriculum_stage?.value,
                    step:job.project_id==='bees_rollout'?null:energyProgress?.steps_completed,
                    cpu:lease&&!otherClaims.length?report.host_cpu_packages:[],
                    gpus:bindings.map(binding=>({pci:binding.pci_address,
                        watts:otherClaims.some(r=>(r.gpu_bindings||[]).some(g=>
                            g.pci_address===binding.pci_address))?null:
                            report.gpu_devices?.find(g=>g.pci_address===binding.pci_address)?.power_w??null,
                    })),
                }:null;
                // Correlate completed training stages with authenticated
                // per-job lease observations only after the host sample has
                // been constructed. Missing/host-wide device data never
                // becomes invented trainer-level GPU utilization.
                chartProgress=this.bottleneckEvidence.enrich(job,progress,observed);
                // Archive validated source and host measurements before the
                // bounded chart selector/coalescer discards sampling detail.
                // This archive is observational and cannot gate training.
                const archived=chartProgress?
                    this.observations.record(job,chartProgress,observed,received,energySample,this.state.jobs):false;
                if(archived&&liveOwner) {
                    const lease=this.state.reservations.find(r=>r.id===job.lease_id);
                    if(lease&&lease.machine_id===machine.id)
                        this.throughputHistory.observe(job,lease.machine_id,chartProgress,
                            lease.resources?.gpus||[],{
                                jobs:this.state.jobs,
                                reservations:this.state.reservations,
                            });
                }
                // When a source update is unchanged or absent, keep the
                // authenticated host observation with no invented trainer
                // step count or source timestamp. An archive failure stays
                // visible rather than being hidden by another write.
                // Terminal Inspect may legitimately report the host's busy
                // CPU/GPU after this job has exited. Do not append those
                // physical-host samples as if the finished process used them.
                if(liveOwner&&!archived&&
                    (!progress||!this.observations.trainerErrorFor(job)))
                    this.observations.recordResources(job,observed,received,
                        progress?'not_advanced':
                        item.progress_issue?'read_error':'absent',energySample,this.state.jobs);
                if(chartProgress) {
                    let raw=gameplayMetrics(progress?.metrics);
                    if(job.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0) {
                        const actors=this.state.jobs.filter(actor=>
                            beesActorOwnsCapacity(actor)&&
                            actor.frozen_parameters?.learner_job_id===job.id&&
                            ['running','stop_requested'].includes(actor.status));
                        const sources=[{id:job.dispatch_id,metrics:raw}];
                        for(const actor of actors) {
                            const telemetry=this.executionTelemetry.get(actor.id);
                            if(!actor.dispatch_id||telemetry?.dispatch_id!==actor.dispatch_id||
                                !telemetry.bees_gameplay)continue;
                            const age=received-telemetry.bees_gameplay.received_ms;
                            if(age>=0&&age<AGENT_HEARTBEAT_TTL_MS&&
                                ['running','stop_requested','finished','stopped'].includes(telemetry.state))
                                sources.push({id:actor.dispatch_id,metrics:telemetry.bees_gameplay.metrics});
                        }
                        // Changing the live source set changes the pooled epoch.
                        // Never subtract cumulative counters across membership changes.
                        raw=pooledGameplayMetrics(sources,sources.length);
                    }
                    chartProgress={...chartProgress,metrics:{
                        ...selectChartMetrics(withoutRaw(chartProgress.metrics),observed,
                            job.metric_selection,chartProgress.steps_completed),...raw,
                    }};
                }
            }
            const progressAccepted=chartProgress&&this.progressHistory.record(
                job.id,job.project_id,chartProgress,received);
            if(progressAccepted)changedHistory=true;
            if(['finished','failed','stopped'].includes(job.status)) {
                terminalHistory=true;
                this.throughputHistory.persist();
            }
            this.executionTelemetry.set(item.job_id,{
                at:new Date(received).toISOString(),state:item.state,
                dispatch_id:item.dispatch_id,agent_instance_id:instance||null,
                memory_current_mb:item.memory_current_mb??null,
                peak_job_memory_bytes:item.peak_job_memory_bytes??null,
                cpu_time_ns:cpuAfter??null,
                cpu_time_seconds:cpuAfterSeconds,
                cpu_throttled_seconds:item.cpu_throttled_seconds??null,
                cpu_throttle_events:item.cpu_throttle_events??null,
                cpu_quota_periods:item.cpu_quota_periods??null,
                cpu_cores_used:cpuCores,
                resource_usage:resources,
                process_tasks:item.process_tasks??null,
                progress:progressAccepted?(()=>{
                    if(!['bees_native','bees_rollout'].includes(job.project_id))return chartProgress;
                    const latest=this.progressHistory.latestBees(job.id);
                    return {...chartProgress,metrics:latest?.metrics||withoutGameplay(chartProgress.metrics)};
                })():previousProgress,
                ...(['bees_native','bees_rollout'].includes(job.project_id)?(()=>{
                    const prior=previousTelemetry?.dispatch_id===item.dispatch_id?
                        previousTelemetry.bees_gameplay:null;
                    const raw=gameplayMetrics(progress?.metrics);
                    if(raw.bees_raw_epoch&&(!prior||
                        Date.parse(progress.source_modified_at)>Date.parse(prior.source_modified_at)))
                        return {bees_gameplay:{source_modified_at:progress.source_modified_at,
                            received_ms:received,metrics:raw}};
                    return prior?{bees_gameplay:prior}:{};
                })():{}),
                progress_issue:item.progress_issue||null,
                evaluation:evaluation||previousTelemetry?.evaluation||null,
                evaluation_issue:evaluationIssue,
            });
        }
        if(changedHistory||terminalHistory)
            this.progressHistory.persist(received,terminalHistory);
        if(value.close_agent_session===true) {
            // The final report of a --once agent closes its native session.
            // It has no further instruction loop. Do not leave a fictitious
            // connected worker, a fresh execution lease receipt or an agent
            // instance lock until the heartbeat TTL expires. Persisted job
            // ownership and native service journals remain untouched.
            if(instance) {
                const closed=this.closedAgentInstances.get(machine.id)||[];
                if(!closed.includes(instance))
                    this.closedAgentInstances.set(machine.id,
                        [...closed,instance].slice(-16));
            }
            this.invalidateAgentIdentity(machine.id,
                'One-shot native agent signed off; review and re-arm automation with a continuously running agent.');
            return {machine_id:machine.id,status:'connected',
                heartbeat_ttl_seconds:Math.floor(AGENT_HEARTBEAT_TTL_MS/1000),
                lease_offers:[],execution_orders:[],evaluator_orders:[]};
        }
        // A --once agent closes its native session; never authorize a new
        // learner on the closing heartbeat when it cannot receive a Start.
        this.advanceDistributedTinyBrainsPreparations();
        this.advancePendingDistributedGroups();
        this.advanceDistributedLaunches();
        this.advancePendingResourceBundles();
        this.advancePendingBeesBundleStarts();
        this.advancePendingInstallStarts();
        const nativeOrders=value.request_execution_orders===false
            ?[]:this.executionOrders(machine.id);
        const evaluatorOrders=value.request_execution_orders===false||nativeOrders.length
            ?[]:this.offerEvaluatorAction(machine,instance);
        // An agent awaiting a slow native Start/Stop/probe can renew
        // authenticated liveness without receiving a second instruction.
        // This does not close the session or release native ownership.
        return {machine_id:machine.id,status:'connected',
            heartbeat_ttl_seconds:Math.floor(AGENT_HEARTBEAT_TTL_MS/1000),
            lease_offers:this.state.reservations.filter(x=>
                x.machine_id===machine.id && x.issued_by==='experiment-hub' &&
                ['offered','acknowledged'].includes(x.status)
            ).map(x=>({
                id:x.id,status:x.status,project_id:x.project_id,resources:copy(x.resources),
                // This coordinator-owned evaluator has its own frozen image,
                // player and runtime mounts. It is not an agent dispatch.
                ...(x.evaluator_owner==='bees-local'&&!x.job_id
                    ?{evaluator_owner:'bees-local'}:{}),
                // This is an expected PCI binding, not GPU isolation or
                // a process launch token. The agent checks it against sysfs.
                gpu_bindings:physicalGpuBindings(machine,report,x.resources,x.gpu_bindings)||[],
            })),
            execution_orders:nativeOrders,evaluator_orders:evaluatorOrders};
    }
    project(id) {
        const project = this.state.projects.find(p=>p.id===id);
        if (!project) throw Error('Unknown project.');
        return project;
    }
    addProject(value) {
        if (!object(value) || !ID.test(String(value.id||''))) throw Error('Use a lowercase project ID.');
        if(value.id==='ants')throw Error('Ants-v2 Hub integration is retired; use a distinct project ID.');
        if (this.state.projects.some(p=>p.id===value.id)) throw Error('Project already exists.');
        // New projects are definitions only until a trusted server-side adapter is installed.
        const project = {
            id:value.id, name:name(value.name,'Project name'), adapter:'unconfigured',
            description:String(value.description||'').slice(0,500), created_at:now(),
        };
        const next = copy(this.state);
        next.projects.push(project);
        ensureDistributedRoles(next);
        this.commit(next);
        return copy(project);
    }
    // The default is shared by the project, not by one revision, browser or
    // worker. A null selection removes the custom default; [] explicitly
    // requests no preferred chart fields. Neither changes queued jobs.
    setProjectMetricDefaults(value) {
        if(!object(value)||typeof value.project_id!=='string'||
            !Number.isSafeInteger(value.expected_revision)||
            value.expected_revision<0||
            !Object.hasOwn(value,'metric_selection'))
            throw Error('Select a project and its current metric-default revision.');
        const project=this.project(value.project_id);
        if(project.adapter!=='unconfigured'||project.id==='ants')
            throw Error('Only native Hub projects have configurable metric defaults.');
        if((project.metric_defaults_revision||0)!==value.expected_revision)
            throw Error('Project metric defaults changed; reload before saving.');
        const selection=value.metric_selection===null
            ?null:metricSelection(value.metric_selection);
        const next=copy(this.state);
        const updated=next.projects.find(p=>p.id===project.id);
        if(selection===null)delete updated.default_metric_selection;
        else updated.default_metric_selection=selection;
        updated.metric_defaults_revision=(project.metric_defaults_revision||0)+1;
        updated.metric_defaults_updated_at=now();
        this.commit(next);
        return copy(updated);
    }
    // Project-wide monitoring defaults are only copied into new draft
    // configurations. Existing drafts, jobs and native lifecycles stay frozen.
    setProjectEvaluationDefaults(value) {
        if(!object(value)||typeof value.project_id!=='string'||
            !Number.isSafeInteger(value.expected_revision)||value.expected_revision<0||
            !Object.hasOwn(value,'evaluation_monitor'))
            throw Error('Select a project and its current evaluation-default revision.');
        const project=this.project(value.project_id);
        if(project.adapter!=='unconfigured'||project.id==='ants')
            throw Error('Only native Hub projects have evaluation defaults.');
        if((project.evaluation_defaults_revision||0)!==value.expected_revision)
            throw Error('Project evaluation defaults changed; reload before saving.');
        const monitor=monitoringPolicy(value.evaluation_monitor);
        const next=copy(this.state);
        const updated=next.projects.find(p=>p.id===project.id);
        if(monitor)updated.default_evaluation_monitor=monitor;
        else delete updated.default_evaluation_monitor;
        updated.evaluation_defaults_revision=(project.evaluation_defaults_revision||0)+1;
        updated.evaluation_defaults_updated_at=now();
        this.commit(next);
        return copy(updated);
    }
    saveConfiguration(value) {
        if (!object(value)) throw Error('Missing configuration.');
        const project = this.project(value.project_id);
        // A browser assigns one creation identity per explicit new draft.
        // Replaying an uncertain save must not create a second record or
        // silently overwrite the first saved Design.
        if(value.draft_id!==undefined) {
            if(value.id!=null||!UUID.test(String(value.draft_id)))
                throw Error('Invalid new Design creation identity.');
            const existing=this.state.configurations.find(c=>c.id===value.draft_id);
            if(existing) {
                if(existing.project_id!==project.id)
                    throw Error('Draft identity belongs to another project.');
                throw Error('This draft was already saved. Reopen its saved configuration before making further changes.');
            }
        }
        if(project.id==='ants')throw Error('Ants-v2 Hub integration is retired.');
        const params = project.id==='tinybrains'
            ?tinyBrainsDesignParameters(value.parameters):project.id==='bees_native'
                ?beesDesignParameters(value.parameters):config(value.parameters);
        if(project.id==='bees_native') {
            params.evaluation_seed??=42;
            if(params.environment_args!==undefined)
                params.environment_args=stripMetricLoggingArgs(params.environment_args);
            if(params.evaluation_definition&&Object.hasOwn(params.evaluation_definition,'environment_args'))
                params.evaluation_definition.environment_args=stripMetricLoggingArgs(params.evaluation_definition.environment_args);
            if(params.curriculum!==undefined) {
                params.curriculum=stripMetricLoggingCurriculum(params.curriculum);
                params.max_steps=resolveCurriculum(params.environment_args??[],params.curriculum).total_steps;
            }
        }
        validateBeesNativeDefinition(project.id,params);
        if(project.id==='bees_native') {
            for(const opponent of [
                ...(params.evaluation_definition?.opponents||[]),
                ...validateHistoricalOpponents(params),
            ]) {
                if(typeof opponent==='string')continue;
                const job=this.state.jobs.find(j=>j.id===opponent.job_id&&j.project_id==='bees_native');
                if(!job||job.assigned_machine_id!==opponent.machine_id)
                    throw Error('Frozen Bees opponent must belong to its locally owned source job.');
                const source=job.frozen_parameters||{};
                const owner=this.snapshot().machines.find(machine=>machine.id===opponent.machine_id);
                const entry=owner?.design_catalog?.bees_native;
                const current=owner?.status==='connected'&&entry?.runtime_version===params.runtime_version&&
                    entry.worker_payload_sha256===params.worker_payload_sha256;
                const compatible=current&&Array.isArray(entry.compatible_opponent_runtimes)
                    ?entry.compatible_opponent_runtimes.includes(source.runtime_version)
                    :source.worker_payload_sha256===params.worker_payload_sha256;
                if(!compatible)
                    throw Error('Frozen Bees opponent requires a compatible policy ABI on its connected learner.');
                const final=job.checkpoint_model_sha256===opponent.model_sha256&&
                    (job.checkpoint_ready_verified===true||job.checkpoint_stop_verified===true);
                const evaluated=this.evaluationHistory.load(job.id,job.project_id).records.some(
                    row=>row.dispatch_id===job.dispatch_id&&row.checkpoint_sha256===opponent.model_sha256);
                const baseline=job.bees_baseline_checkpoint?.checkpoint_sha256===opponent.model_sha256;
                if(!final&&!evaluated&&!baseline&&
                    !hasSavedEvaluationOpponent(path.dirname(this.file),job,opponent.model_sha256))
                    throw Error('Frozen Bees opponent has no verified checkpoint or evaluation receipt.');
            }
        }
        const previous=value.id?this.state.configurations.find(c=>
            c.id===value.id&&c.project_id===project.id&&
            c.revision===value.revision):null;
        // state.machines is the persistent registration registry, *not* the
        // authenticated capability projection. Use the same derived source
        // that Design sees, including a bounded trusted offline catalogue.
        const designMachines=project.id==='tinybrains'
            ?this.snapshot().machines:null;
        if(project.id==='tinybrains')
            pinTinyBrainsOpponents(params,designMachines,previous);
        requireCourierTrainingPin(project.id,params);
        if(project.id==='tinybrains'&&Object.hasOwn(params,'rollout_endpoints'))
            throw Error('Select TinyBrains rollout machines when reserving the group.');
        if(project.id==='courier'&&(Object.hasOwn(params,'remote_lineage_plan')||
            Object.hasOwn(params,'shared_policy_cpus')))
            throw Error('Select Courier lineage machines when reserving the group.');
        const stop=evaluationPolicy(value.evaluation_stop);
        const explicitEvaluation=Object.hasOwn(value,'evaluation_monitor')||
            Object.hasOwn(value,'evaluation_stop');
        const monitor=monitoringPolicy(explicitEvaluation||value.id
            ?value.evaluation_monitor:project.default_evaluation_monitor);
        compatibleMonitoringStop(monitor,stop);
        if((stop||monitor)&&project.adapter==='bees')
            throw Error('Bees evaluation targets use the existing Bees experiment configuration.');
        const time = now();
        const next = copy(this.state);
        let item;
        if (value.id) {
            item = next.configurations.find(c=>c.id===value.id && c.project_id===project.id);
            if (!item) throw Error('Configuration not found.');
            if(item.active===false)throw Error('Reactivate this configuration before editing it.');
            if (item.revision !== value.revision) throw Error('Configuration changed; reopen it before saving.');
            item.name = name(value.name,'Configuration name');
            item.parameters = params;
            item.revision += 1;
            item.updated_at = time;
        } else {
            item = {
                id:value.draft_id||crypto.randomUUID(), project_id:project.id,
                name:name(value.name,'Configuration name'), parameters:params,
                revision:1, created_at:time, updated_at:time,
            };
            next.configurations.push(item);
        }
        if(stop)item.evaluation_stop=stop;
        else if(Object.hasOwn(value,'evaluation_stop'))delete item.evaluation_stop;
        if(monitor)item.evaluation_monitor=monitor;
        else if(Object.hasOwn(value,'evaluation_monitor'))delete item.evaluation_monitor;
        compatibleMonitoringStop(item.evaluation_monitor,item.evaluation_stop);
        validateBeesFinalEvaluation(project.id,params,item);
        if(project.id==='tinybrains') {
            const frozen=approvedTinyBrainsEnvironment(params,designMachines);
            if(frozen)item.environment_snapshot=frozen;
            else if(item.environment_snapshot?.parameters_sha256!==
                    crypto.createHash('sha256').update(JSON.stringify(params)).digest('hex'))
                delete item.environment_snapshot;
        }
        this.commit(next);
        return copy(item);
    }
    setConfigurationActive(value) {
        if(!object(value)||!UUID.test(String(value.configuration_id||''))||
            !Number.isSafeInteger(value.expected_revision)||typeof value.active!=='boolean'||
            Object.keys(value).some(key=>!['configuration_id','expected_revision','active'].includes(key)))
            throw Error('Select the exact saved configuration revision and desired active state.');
        const next=copy(this.state);
        const item=next.configurations.find(c=>c.id===value.configuration_id);
        if(!item||item.revision!==value.expected_revision)
            throw Error('Configuration changed or no longer exists; reload Design.');
        if(value.active)delete item.active;
        else item.active=false;
        this.commit(next);
        return copy(item);
    }
    // Delete only a saved definition with no frozen or pending users.
    // Completed experiment records embed their original inputs, but removing
    // the definition while an old job still refers to it is surprising.
    deleteConfiguration(value) {
        if(!object(value)||value.confirm_delete!==true||
            !UUID.test(String(value.configuration_id||''))||
            !Number.isSafeInteger(value.expected_revision)||
            Object.keys(value).some(key=>![
                'configuration_id','expected_revision','confirm_delete'].includes(key)))
            throw Error('Confirm the exact saved configuration revision.');
        const next=copy(this.state);
        const item=next.configurations.find(c=>c.id===value.configuration_id);
        if(!item||item.revision!==value.expected_revision)
            throw Error('Configuration changed or no longer exists; reload Design.');
        if(next.jobs.some(j=>j.configuration_id===item.id)||
            (next.candidate_selections||[]).some(plan=>
                plan.configuration_id===item.id)||
            (next.tinybrains_preparations||[]).some(plan=>
                plan.status==='pending'&&plan.learner?.configuration_id===item.id))
            throw Error('This configuration is still referenced by saved jobs or selection/preparation plans. Remove those records first.');
        next.configurations=next.configurations.filter(c=>c.id!==item.id);
        this.commit(next);
        return {configuration_id:item.id,deleted:true};
    }
    // Delete released, terminal job ledger entries only. A distributed
    // learner and all of its sidecars are removed together; an independently
    // running collector can never be orphaned by deleting only the learner.
    // Trainer artifacts, exported histories and evaluator archives are not
    // filesystem-owned by the registry and are deliberately preserved.
    deleteJob(value) {
        if(!object(value)||value.confirm_delete!==true||
            !UUID.test(String(value.job_id||''))||
            !Array.isArray(value.expected_job_ids)||
            value.expected_job_ids.length<1||value.expected_job_ids.length>17||
            value.expected_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_job_ids).size!==value.expected_job_ids.length||
            Object.keys(value).some(key=>![
                'job_id','expected_job_ids','confirm_delete'].includes(key)))
            throw Error('Confirm the exact completed job or distributed group.');
        if(this.automation.enabled||this.state.automation_restart)
            throw Error('Disarm scheduling or restart recovery before deleting job history.');
        const next=copy(this.state);
        const root=next.jobs.find(j=>j.id===value.job_id);
        if(!root)throw Error('Job not found; refresh Train.');
        if(root.adapter!=='unconfigured'||root.project_id==='ants')
            throw Error('Only native Experiment Hub job records can be deleted here.');
        if(['tinybrains_rollout','courier_lineage','bees_rollout'].includes(root.project_id))
            throw Error('Delete a remote collector through its original learner group.');
        const sidecars=next.jobs.filter(j=>
            ['tinybrains_rollout','courier_lineage','bees_rollout'].includes(j.project_id)&&
            j.frozen_parameters?.learner_job_id===root.id);
        const selected=[root,...sidecars],ids=new Set(selected.map(j=>j.id));
        if(ids.size!==value.expected_job_ids.length||
            value.expected_job_ids.some(id=>!ids.has(id)))
            throw Error('Distributed group membership changed; review the refreshed job list.');
        if(selected.some(j=>!['cancelled','finished','failed','stopped'].includes(j.status)||
            j.pending_install_start||
            (j.dispatch_id&&!j.capacity_released_at)||
            j.gpu_qualification?.cleanup_required===true||
            j.checkpoint_reinspection_requested_at))
            throw Error('Only fully terminal jobs with verified released capacity and resolved native ownership can be deleted.');
        if(next.reservations.some(lease=>ids.has(lease.job_id)&&lease.status!=='released'))
            throw Error('Release every reserved machine/GPU claim before deleting a job.');
        if(selected.some(j=>j.resource_bundle&&
            next.jobs.some(other=>other.resource_bundle?.id===j.resource_bundle.id&&!ids.has(other.id))))
            throw Error('Resource bundle members are linked; do not delete one member independently.');
        if(next.jobs.some(j=>!ids.has(j.id)&&(
            ids.has(j.continuation_of_job_id)||ids.has(j.after_job_id)||
            ids.has(j.frozen_parameters?.learner_job_id)||
            j.frozen_parameters?.historical_opponents?.some(o=>ids.has(o.job_id))||
            ids.has(j.candidate_selection?.winner_job_id)||
            j.candidate_selection?.candidate_job_ids?.some(id=>ids.has(id)))))
            throw Error('Another job depends on this checkpoint or historical group. Remove dependent jobs first.');
        if(next.configurations.some(c=>c.parameters?.historical_opponents?.some(o=>ids.has(o.job_id))))
            throw Error('A saved Bees Design still selects a historical checkpoint from this job.');
        if((next.candidate_selections||[]).some(plan=>
            plan.candidate_job_ids?.some(id=>ids.has(id))||
            ids.has(plan.winner_job_id)))
            throw Error('A candidate selection still references this job. Retain its provenance.');
        const affected=(plan,related)=>related.some(id=>ids.has(id));
        for(const [field,related] of [
            ['bundle_start_plans',plan=>plan.member_job_ids||[]],
            ['distributed_group_plans',plan=>[
                plan.learner_job_id,...(plan.collector_job_ids||[])]],
            ['distributed_launch_plans',plan=>[
                plan.learner_job_id,...Object.keys(plan.collector_dispatches||{})]],
        ]) {
            for(const plan of next[field]||[]) {
                const members=related(plan);
                if(!affected(plan,members))continue;
                if(['pending','needs_review','unverified'].includes(plan.status)||
                    members.some(id=>!ids.has(id)))
                    throw Error('A linked '+field+' plan still needs its original job records.');
            }
            next[field]=(next[field]||[]).filter(plan=>!affected(plan,related(plan)));
        }
        next.jobs=next.jobs.filter(j=>!ids.has(j.id));
        next.reservations=next.reservations.filter(lease=>!ids.has(lease.job_id));
        this.commit(next);
        return {deleted_job_ids:[...ids],deleted_count:ids.size,
            artifacts_preserved:true};
    }
    queueConfiguration(value) {
        const next=copy(this.state);
        const job=this.queueIn(next,value);
        this.commit(next);
        return copy(job);
    }
    // Edit only before dispatch. Reuse the queue validator rather than
    // accepting arbitrary parameters or changing a live native allocation.
    editQueuedJob(value) {
        if(!object(value)||!UUID.test(String(value.job_id||''))||
            value.confirm_edit!==true||Object.keys(value).some(key=>![
                'job_id','confirm_edit','expected_configuration_sha256','expected_lease_id',
                'expected_edited_at','configuration_id','expected_revision','resources','run_name',
            ].includes(key)))
            throw Error('Confirm the queued job and saved configuration to edit.');
        const next=copy(this.state);
        const index=next.jobs.findIndex(job=>job.id===value.job_id);
        const original=next.jobs[index];
        if(!original||original.adapter!=='unconfigured'||
            !['waiting_adapter','waiting_predecessor'].includes(original.status)||
            original.dispatch_id||original.start_first_offered_at||
            ['ants','bees','bees_rollout','tinybrains_rollout','courier_lineage'].includes(original.project_id))
            throw Error('Only a never-dispatched learner job can be edited.');
        if(original.configuration_sha256!==value.expected_configuration_sha256||
            (original.lease_id||null)!==value.expected_lease_id||
            (original.edited_at||null)!==value.expected_edited_at)
            throw Error('Job changed since editing began. Reopen Edit.');
        if(original.resource_bundle||original.trial_batch||
            next.jobs.some(job=>job.status!=='cancelled'&&
                (job.after_job_id===original.id||job.continuation_of_job_id===original.id))||
            (next.candidate_selections||[]).some(plan=>
                ['waiting','needs_review'].includes(plan.status)&&
                plan.candidate_job_ids.includes(original.id))||
            (next.distributed_group_plans||[]).some(plan=>
                ['pending','needs_review'].includes(plan.status)&&plan.learner_job_id===original.id))
            throw Error('This job belongs to a linked sequence, trial, bundle or pending plan. Edit its design and requeue the linked workload instead.');
        const selected=next.configurations.find(config=>config.id===value.configuration_id&&
            config.project_id===original.project_id);
        if(!selected||selected.active===false)throw Error('Choose an active saved configuration from the same project.');
        const grouped=original.distributed_rollout_managed===true;
        if(original.distributed_courier_managed)
            throw Error('Courier distributed topology requires requeueing the complete group.');
        const resources=resourceRequest(value.resources);
        let placement;
        if(grouped) {
            const workers=next.jobs.filter(job=>job.project_id==='tinybrains_rollout'&&
                job.frozen_parameters?.learner_job_id===original.id&&job.status!=='cancelled');
            if(JSON.stringify(resources)!==JSON.stringify(original.resources)||
                !original.lease_id||!workers.length||
                workers.some(job=>job.status!=='waiting_adapter'||job.dispatch_id||
                    job.start_first_offered_at||gpuProbeHoldsClaim(job)))
                throw Error('Only the Design and run name may change for a wholly unstarted TinyBrains group. Resource/topology changes require requeueing the group.');
            if(selected.parameters.profile_sha256!==original.frozen_parameters.profile_sha256||
                selected.parameters.profile!==original.frozen_parameters.profile)
                throw Error('A queued distributed group must retain its approved learner profile.');
            placement={remote_rollouts:true};
            for(const key of ['rollout_endpoints','rollout_action_weights'])
                if(Object.hasOwn(original.frozen_parameters,key))
                    placement[key]=copy(original.frozen_parameters[key]);
        }else if(selected.parameters.remote_rollouts===true||selected.parameters.remote_lineages===true||
            original.frozen_parameters?.remote_rollouts===true||original.frozen_parameters?.remote_lineages===true)
            throw Error('A distributed topology must be edited and reserved as a group.');
        if(gpuProbeHoldsClaim(original))
            throw Error('Wait for the GPU access probe and verified cleanup before editing.');
        next.jobs.splice(index,1);
        const draft=this.queueIn(next,{
            configuration_id:selected.id,expected_revision:value.expected_revision,
            resources,run_name:value.run_name,metric_selection:original.metric_selection||[],
            ...(original.continuation_of_job_id?{
                continuation_of_job_id:original.continuation_of_job_id,
                continuation_mode:original.continuation_mode||'exact',
            }:{}),
            ...(original.after_job_id?{after_job_id:original.after_job_id}:{}),
        },placement);
        next.jobs.pop();
        next.jobs.splice(index,0,original);
        if(draft.status!==original.status)
            throw Error('Predecessor readiness changed. Refresh the job before editing.');
        if(grouped) {
            const host=this.snapshot().machines.find(machine=>machine.id===original.assigned_machine_id);
            if(!host||!supportsTinyBrainsProfile(host,draft)||
                !supportsEvaluation(host.evaluation_suites,draft))
                throw Error('The reserved learner does not currently approve the selected Design or evaluation suites.');
        }
        const released=Boolean(original.lease_id&&!grouped);
        if(released) {
            const lease=next.reservations.find(row=>row.id===original.lease_id&&row.job_id===original.id);
            this.releaseIn(next,lease);
        }
        const fields=['configuration_id','configuration_revision','configuration_name',
            'configuration_sha256','frozen_parameters','resources','run_name','metric_selection',
            'evaluation_monitor','evaluation_stop'];
        for(const key of fields) {
            if(Object.hasOwn(draft,key))original[key]=copy(draft[key]);
            else delete original[key];
        }
        if(!grouped)delete original.gpu_qualification;
        original.edited_at=now();
        original.status_reason=grouped?'Queued group Design updated; existing resource claims retained.':
            'Queued job edited; coordinate capacity before native start.';
        this.commit(next);
        return {job:copy(original),claim_released:released};
    }
    // Human-readable comparison labels are job metadata, not trainer inputs.
    // Renaming cannot mutate a frozen configuration, checkpoint or lease.
    renameJob(value) {
        if(!object(value)||!UUID.test(String(value.job_id||''))||
            Object.keys(value).some(key=>
                !['job_id','run_name','expected_run_name'].includes(key))||
            (value.expected_run_name!==undefined&&
                value.expected_run_name!==null&&
                (typeof value.expected_run_name!=='string'||
                 value.expected_run_name.length>100)))
            throw Error('Select a valid job and its current run label.');
        const next=copy(this.state);
        const job=next.jobs.find(item=>item.id===value.job_id&&
            item.adapter==='unconfigured'&&item.project_id!=='ants');
        if(!job)throw Error('Managed project job not found.');
        if(value.expected_run_name!==undefined&&
            (job.run_name||null)!==(value.expected_run_name||null))
            throw Error('Run label changed. Refresh Train before renaming.');
        if(value.run_name===null||value.run_name==='')delete job.run_name;
        else job.run_name=name(value.run_name,'Run name');
        this.commit(next);
        return copy(job);
    }
    // Freeze one Bees MA-POCA learner and its complete WAN actor population in
    // a single Hub transaction. ResourceBundle owns all starts/stops; workers
    // own only Unity simulation and inference, never PPO or checkpoints.
    queueBeesDistributedGroup(value) {
        const next=copy(this.state);
        const snapshot=this.snapshot();
        if(value?.auto_cpu_actors===true) {
            if(value.confirm_queue!==true||Object.keys(value).some(key=>
                !['confirm_queue','learner','auto_cpu_actors','allow_actor_gpus','actor_count'].includes(key))||
                (value.allow_actor_gpus!==undefined&&typeof value.allow_actor_gpus!=='boolean'))
                throw Error('Confirm the automatic actor reservation and permitted GPU use.');
            const selected=next.configurations.find(row=>row.id===value.learner?.configuration_id);
            const actorCount=value.actor_count;
            const parameters=selected?.parameters;
            const owner=snapshot.machines.find(machine=>machine.id===value.learner?.machine_id);
            if(selected?.project_id!=='bees_native'||selected.active===false||!owner||
                !Number.isSafeInteger(actorCount)||actorCount<1||actorCount>64)
                throw Error('Select an enrolled Bees WAN learner and request 1–64 remote actor machines for this job.');
            const choices=[];
            for(const machine of snapshot.machines) {
                const pin=machine.design_catalog?.bees_rollout;
                if(machine.id===owner.id||machine.status!=='connected'||
                    !['linux','win32'].includes(machine.agent_platform)||
                    machine.local_executor_enabled!==true||machine.native_preflight_passed!==true||
                    machine.software_update_blocked===true||
                    !machine.installed_projects?.includes('bees_rollout')||
                    !pin||(pin.activation_status&&pin.activation_status!=='active')||
                    ['wan_release_sha256','trainer_sha256','runtime_version','wan_key_fingerprint']
                        .some(key=>pin[key]!==parameters[key])||
                    !beesWanRouteMatches(pin,owner)||
                    snapshot.jobs.some(job=>job.project_id==='bees_rollout'&&
                        job.assigned_machine_id===machine.id&&(!job.capacity_released_at||
                            !['finished','stopped','failed','cancelled'].includes(job.status))))
                    continue;
                if(machine.agent_platform==='linux'&&(
                    machine.execution_capabilities?.cgroup_v2_detected!==true||
                    !['cpu','memory'].every(cap=>machine.execution_capabilities.cgroup_controllers?.includes(cap))))
                    continue;
                const capacity=remainingResources(machine,snapshot.reservations);
                const ram=Math.min(capacity.ram_mb,
                    Number.isSafeInteger(machine.reported_available_ram_mb)
                        ?Math.max(0,machine.reported_available_ram_mb-2048):0);
                // Select at most one capacity-owning actor per host. GPU use
                // requires explicit permission and a qualified native adapter.
                const prior=snapshot.jobs.filter(job=>job.project_id==='bees_rollout'&&
                    job.assigned_machine_id===machine.id&&['finished','stopped'].includes(job.status)&&
                    job.frozen_parameters?.runtime_version===pin.runtime_version&&
                    job.frozen_parameters?.worker_payload_sha256===pin.worker_payload_sha256&&
                    job.frozen_parameters?.wan_release_sha256===pin.wan_release_sha256&&
                    job.frozen_parameters?.trainer_sha256===pin.trainer_sha256&&
                    Number.isSafeInteger(job.frozen_parameters?.envs)&&job.frozen_parameters.envs>0&&
                    job.final_progress?.steps_completed>0);
                // Reuse one complete, uncongested calibration window rather
                // than an instantaneous terminal rate and unrelated peak RAM.
                // Match game/trainer settings and actual hardware lease.
                const supplyProfile=job=>{
                    const learner=snapshot.jobs.find(row=>row.id===job.frozen_parameters.learner_job_id);
                    const defaults={environment_args:[],hyperparameters:{},seed:null,
                        batch_inference:true,max_policy_lag:0};
                    if(!learner||learner.assigned_machine_id!==owner.id||
                        Object.keys(defaults).some(key=>
                            JSON.stringify(learner.frozen_parameters?.[key]??defaults[key])!==
                            JSON.stringify(parameters[key]??defaults[key]))||
                        job.resources?.cpus!==capacity.cpus||
                        (job.frozen_parameters.device==='cuda'&&
                            (machine.verified_gpus?.length!==1||
                             job.resources?.gpus?.[0]!==machine.verified_gpus[0].id)))
                        return null;
                    const metrics=job.final_progress?.metrics||{};
                    const read=key=>metrics['actor_capacity_sample_'+key]?.value;
                    const density=ram>=4096?Math.min(8,Math.max(1,Math.floor(capacity.cpus/2))):1;
                    if(read('arenas_per_process')!==density)return null;
                    const processes=read('processes'),envs=read('environments'),
                        seconds=read('seconds'),rate=read('consumed_steps_per_second'),
                        memory=read('peak_memory_bytes');
                    if(!Number.isSafeInteger(processes)||processes<1||processes>8||
                        (job.frozen_parameters.auto_envs===true?
                            processes>Math.min(8,job.resources.cpus):
                            processes!==(job.frozen_parameters.actor_processes??1))||
                        !Number.isSafeInteger(envs)||envs<processes||envs>MAX_NATIVE_REMOTE_ENVS||
                        !Number.isFinite(seconds)||seconds<120||
                        !Number.isFinite(rate)||rate<=0||
                        !Number.isFinite(memory)||memory<=0||memory>0.75*ram*1048576)
                        return null;
                    return {processes,envs,rate,memory};
                };
                const allowed=['cpu'];
                if(value.allow_actor_gpus===true&&machine.gpu_projects?.includes('bees_rollout')&&
                    (machine.gpu_inventory_source==='nvidia-smi-v1'?pin.cuda_enabled===true&&
                        (machine.agent_platform==='win32'||linuxGpuQualificationSupported(machine,1)):
                        machine.agent_platform==='linux'&&machine.gpu_inventory_source==='amdgpu-sysfs-v1'&&
                            linuxGpuQualificationSupported(machine,1)))
                    allowed.push('cuda');
                const options=[];
                for(const device of allowed) {
                    const comparable=prior.filter(job=>job.frozen_parameters.device===device);
                    const samples=comparable.map(supplyProfile).filter(Boolean);
                    const observed=samples.map(sample=>sample.memory/1048576/sample.envs);
                    // Compare process layouts using rates from complete supply
                    // windows, not process count or hardware utilization.
                    const byLayout=new Map();
                    for(const sample of samples) {
                        if(!byLayout.has(sample.processes))byLayout.set(sample.processes,[]);
                        byLayout.get(sample.processes).push(sample);
                    }
                    const layouts=[...byLayout].map(([processes,records])=>({
                        processes,rate:medianPositive(records.map(row=>row.rate)),
                        envs:Math.floor(medianPositive(records.map(row=>row.envs))),
                    })).sort((a,b)=>b.rate-a.rate||a.processes-b.processes);
                    const density=ram>=4096?Math.min(8,Math.max(1,Math.floor(capacity.cpus/2))):1;
                    const perEnv=observed.length?Math.max(256,Math.ceil(Math.max(...observed)*1.25)):
                        density>1?4096:2048;
                    // Reserve the actual available CPU capacity. The actor's
                    // environment-slot limit is not a CPU-thread limit:
                    // Unity, inference and transport can all use that lease.
                    const cpus=capacity.cpus;
                    const safeStart=Math.min(MAX_NATIVE_REMOTE_ENVS,cpus,Math.floor((ram-2048)/perEnv));
                    if(safeStart<1)continue;
                    const measured=layouts.find(layout=>layout.processes<=safeStart);
                    const envs=measured?Math.max(measured.processes,Math.min(safeStart,measured.envs)):
                        Math.min(safeStart,Math.max(1,Math.ceil(cpus/2)));
                    // Auto actors own the remaining CPU lease. Give their live
                    // population search the actual remaining memory budget too,
                    // rather than stopping growth at an estimated two envs/core.
                    // The worker still enforces its measured RAM safety headroom.
                    const resources={cpus,ram_mb:ram,gpu_count:device==='cuda'?1:0};
                    const placement=resourcePlacements([machine],snapshot.reservations,resources)[0];
                    if(!placement?.capacity_fits||placement.observed_headroom_block)continue;
                    const busy=placement.observed_host_cpu_busy_pct??0;
                    options.push({score:envs*(1-busy/100),measuredRate:measured?.rate??null,
                        actor:{machine_id:machine.id,resources,envs,device,auto_envs:true,
                            ...(measured?{actor_processes:measured.processes}:{})}});
                }
                if(!options.length)continue;
                const cpu=options.find(o=>o.actor.device==='cpu');
                const gpu=options.find(o=>o.actor.device==='cuda');
                let chosen=cpu||gpu;
                // First qualified GPU trial is permitted only by the opt-in.
                // Afterwards compare measured learner-consumed rates rather
                // than preferring GPU execution just because it is available.
                if(gpu&&(!cpu||gpu.measuredRate===null||
                    cpu.measuredRate!==null&&gpu.measuredRate>cpu.measuredRate*1.05))chosen=gpu;
                if(cpu&&gpu&&cpu.measuredRate===null&&gpu.measuredRate!==null)chosen=cpu;
                choices.push(chosen);
            }
            const allMeasured=choices.every(choice=>choice.measuredRate!==null);
            choices.sort((a,b)=>(allMeasured?b.measuredRate-a.measuredRate:b.score-a.score)||
                b.actor.envs-a.actor.envs||a.actor.machine_id.localeCompare(b.actor.machine_id));
            // Historical process counts are preferred starts, not a new
            // hard requirement. Keep the global slot budget feasible when
            // several large machines are selected together.
            const selectedChoices=choices.slice(0,actorCount);
            let slots=selectedChoices.length;
            for(const choice of selectedChoices) {
                const desired=choice.actor.actor_processes??1;
                const granted=Math.min(desired,65-slots);
                if(choice.actor.actor_processes!==undefined)choice.actor.actor_processes=granted;
                slots+=granted-1;
            }
            if(choices.length<actorCount)
                throw Error('Only '+choices.length+' compatible idle actor machines are available; requested '+actorCount+'.');
            value={confirm_queue:true,learner:value.learner,
                actors:selectedChoices.map(choice=>choice.actor)};
        }
        const {bundleId,jobs,leases}=this.queueBeesDistributedGroupIn(next,value,snapshot);
        for(const job of jobs)approveBeesAssignment(job);
        this.commit(next);
        return {
            bundle_id:bundleId,
            members:jobs.map(copy),
            leases:leases.map(lease=>({...copy(lease),receipt_fresh:false})),
            starts_authorized:0,
            note:'Training submitted. Assigned workers start automatically as their leases and runtimes become ready.',
        };
    }
    queueBeesLiveActor(value) {
        if(!object(value)||value.confirm_queue!==true||
            Object.keys(value).some(key=>!['confirm_queue','learner_job_id','actor'].includes(key))||
            !UUID.test(String(value.learner_job_id||''))||!object(value.actor))
            throw Error('Confirm the exact running Bees learner and remote actor allocation.');
        const actor=value.actor;
        if(Object.keys(actor).some(key=>!['machine_id','resources','envs','device','auto_envs','actor_processes'].includes(key))||
            !ID.test(String(actor.machine_id||''))||
            !Number.isSafeInteger(actor.envs)||actor.envs<1||actor.envs>MAX_NATIVE_REMOTE_ENVS||
            !['cpu','cuda'].includes(actor.device)||
            (actor.auto_envs!==undefined&&typeof actor.auto_envs!=='boolean'))
            throw Error('Select a remote machine, CPU/GPU inference mode and valid environment population.');
        const snapshot=this.snapshot(),next=copy(this.state);
        const learner=snapshot.jobs.find(j=>j.id===value.learner_job_id);
        const machine=snapshot.machines.find(m=>m.id===actor.machine_id);
        const pin=machine?.design_catalog?.bees_rollout;
        if(learner?.project_id!=='bees_native'||learner.status!=='running'||
            !(learner.frozen_parameters?.wan_actors>0)||!pin||
            machine.local_executor_enabled!==true||machine.native_preflight_passed!==true||
            (pin.activation_status&&pin.activation_status!=='active')||
            machine.software_update_blocked||
            (machine.agent_platform==='linux'&&(
                machine.execution_capabilities?.cgroup_v2_detected!==true||
                !['cpu','memory'].every(key=>machine.execution_capabilities?.cgroup_controllers?.includes(key)))))
            throw Error('Live attachment needs a running WAN learner and a connected, active native actor runtime.');
        const budget=resourceRequest(actor.resources);
        const count=actor.actor_processes??beesParallelCpuStart(actor,budget);
        if(actor.envs>budget.cpus||!Number.isSafeInteger(count)||count<1||
            count>Math.min(8,actor.envs)||
            (actor.device==='cuda'?
                budget.gpu_count!==1||budget.gpu_mode!=='exclusive'||
                machine.gpu_inventory_source==='nvidia-smi-v1'&&pin.cuda_enabled!==true:
                budget.gpu_count!==0))
            throw Error('Actor environment/process count and inference device must fit the CPU/GPU lease.');
        if(!Number.isSafeInteger(machine.reported_available_ram_mb)||
            startHeadroom(budget,machine.reported_available_ram_mb))
            throw Error('Requested actor memory exceeds current safe host headroom.');
        const owned=next.jobs.filter(j=>beesActorOwnsCapacity(j)&&
            j.frozen_parameters?.learner_job_id===learner.id);
        const slot=Array.from({length:64},(_,i)=>i).find(i=>
            !owned.some(j=>j.frozen_parameters.slot===i));
        if(slot===undefined)throw Error('All Bees actor machine slots are occupied.');
        const at=now(),roleConfig={
            id:crypto.randomUUID(),project_id:'bees_rollout',
            name:'Bees WAN actor '+(slot+1)+' for '+learner.id.slice(-8),
            revision:1,created_at:at,updated_at:at,
            parameters:{
                learner_job_id:learner.id,lineage_root_id:learner.artifact_lineage_root_id||learner.id,
                slot,envs:actor.envs,device:actor.device,actor_processes:count,
                ...(actor.auto_envs===true?{auto_envs:true}:{}),
                worker_sha256:pin.worker_sha256,worker_payload_sha256:pin.worker_payload_sha256,
                wan_release_sha256:learner.frozen_parameters.wan_release_sha256,
                trainer_sha256:learner.frozen_parameters.trainer_sha256,
                runtime_version:learner.frozen_parameters.runtime_version,
                wan_key_fingerprint:learner.frozen_parameters.wan_key_fingerprint,
            },
        };
        next.configurations.push(roleConfig);
        const job=this.queueIn(next,{configuration_id:roleConfig.id,expected_revision:1,
            resources:budget},undefined,'live');
        job.bees_live_actor=true;
        const block=beesLiveActorBlock(snapshot,{...job,assigned_machine_id:machine.id});
        if(block)throw Error(block);
        const lease=this.claimJobIn(next,job,machine.id,machine);
        approveBeesAssignment(job);
        this.commit(next);
        return {job:copy(job),lease:{...copy(lease),receipt_fresh:false},
            note:'Actor assigned. It starts automatically when its original lease is ready.'};
    }
    queueBeesDistributedGroupIn(next,value,snapshot,learnerOverrides=undefined) {
        if(!object(value)||value.confirm_queue!==true||
            Object.keys(value).some(key=>!['confirm_queue','learner','actors'].includes(key))||
            !object(value.learner)||
            Object.keys(value.learner).some(key=>![
                'configuration_id','expected_revision','resources','machine_id',
                'continuation_of_job_id','run_name','metric_selection',
            ].includes(key))||
            !ID.test(String(value.learner.machine_id||''))||
            !Array.isArray(value.actors)||value.actors.length<1||
            value.actors.length>64||
            value.actors.some(item=>!object(item)||Object.keys(item).some(key=>
                !['machine_id','resources','envs','device','auto_envs','actor_processes'].includes(key))||
                (item.auto_envs!==undefined&&typeof item.auto_envs!=='boolean')||
                (item.actor_processes!==undefined&&(!Number.isSafeInteger(item.actor_processes)||
                    item.actor_processes<1||item.actor_processes>8||item.actor_processes>item.envs))||
                !ID.test(String(item.machine_id||''))||
                !Number.isSafeInteger(item.envs)||item.envs<1||item.envs>MAX_NATIVE_REMOTE_ENVS||
                !['cpu','cuda'].includes(item.device))||
            new Set(value.actors.map(item=>item.machine_id)).size!==value.actors.length||
            value.actors.some(item=>item.machine_id===value.learner.machine_id))
            throw Error('Bees WAN group needs one native learner and 1–64 separately leased remote machines.');
        const machines=new Map(snapshot.machines.map(machine=>[machine.id,machine]));
        const owner=machines.get(value.learner.machine_id);
        const eligible=machine=>machine&&machine.status==='connected'&&
            ['linux','win32'].includes(machine.agent_platform)&&
            machine.local_executor_enabled===true&&
            machine.native_preflight_passed===true&&
            (machine.agent_platform==='win32'||(
                machine.execution_capabilities?.cgroup_v2_detected===true&&
                ['cpu','memory'].every(capability=>
                    machine.execution_capabilities.cgroup_controllers?.includes(capability))))&&
            machine.software_update_blocked!==true;
        if(!eligible(owner)||owner.agent_platform!=='linux')
            throw Error('Bees distributed learner requires a connected enrolled Linux machine with native resource controls.');
        // The native Bees learner uses one operator-approved loopback broker
        // port per host, not a distinct port per job. Do not reserve a second
        // WAN group that could race the existing listener even when CPU/GPU
        // claims would otherwise fit.
        const existingWan=snapshot.jobs.find(job=>
            job.project_id==='bees_native'&&
            job.assigned_machine_id===owner.id&&
            (job.frozen_parameters?.wan_actors??0)>0&&
            (!job.capacity_released_at||
                !['finished','stopped','failed','cancelled'].includes(job.status)));
        if(existingWan)
            throw Error('A Bees WAN learner already holds or may still own the fixed broker port on '+
                owner.id+' (job '+existingWan.id+'). Reconcile and release its capacity before reserving another WAN group.');
        const configRow=next.configurations.find(item=>
            item.id===value.learner.configuration_id);
        if(!configRow||configRow.active===false||configRow.project_id!=='bees_native')
            throw Error('Select an active saved Bees native learner configuration.');
        const learnerBudget=resourceRequest(value.learner.resources);
        const checkRam=(machine,budget)=>{
            const available=machine.reported_available_ram_mb;
            if(!Number.isSafeInteger(available))
                throw Error(machine.name+' has not reported available host memory; refresh Machines before reserving.');
            const reason=startHeadroom(budget,available);
            if(reason)throw Error(machine.name+': requested '+budget.ram_mb+
                ' MiB RAM; only '+available+' MiB currently available. Reduce the RAM allocation.');
        };
        checkRam(owner,learnerBudget);
        if(value.learner.continuation_of_job_id) {
            const parent=next.jobs.find(job=>job.id===value.learner.continuation_of_job_id);
            if(!checkpointContinuationComplete(parent)||!parent.capacity_released_at||
                parent.assigned_machine_id!==owner.id||
                !SHA256.test(String(parent.checkpoint_model_sha256||'')))
                throw Error('WAN continuation requires a released, verified Bees checkpoint on the selected original learner.');
            if(!(parent.frozen_parameters?.wan_actors>0)&&
                owner.design_catalog?.bees_native?.local_to_wan_continuation!==true)
                throw Error('Rebuild and activate a Bees learner runtime supporting local-to-WAN checkpoint continuation before reserving.');
        }
        const resolvedLearner=resolveBeesResources({
            ...beesDesignParameters(configRow.parameters),...learnerOverrides,wan_actors:value.actors.length,
        },learnerBudget,next.jobs,owner.id);
        if(!supportsJobRuntime(owner,{
            project_id:'bees_native',frozen_parameters:resolvedLearner,resources:learnerBudget,
        })||!owner.design_catalog?.bees_native?.wan_key_fingerprint)
            throw Error('The selected Bees learner does not approve its frozen WAN Unity runtime and secret key.');
        const key=owner.design_catalog.bees_native.wan_key_fingerprint;
        for(const actor of value.actors) {
            // The enrolled actor has one fixed loopback WAN-forward port.
            // Even when CPU/GPU capacity remains, a second unreleased
            // Bees actor on this host cannot bind an independent broker.
            const existingActor=snapshot.jobs.find(job=>
                job.project_id==='bees_rollout'&&
                job.assigned_machine_id===actor.machine_id&&
                (!job.capacity_released_at||
                    !['finished','stopped','failed','cancelled'].includes(job.status)));
            if(existingActor)
                throw Error('Bees WAN actor '+actor.machine_id+
                    ' still owns or may own its fixed forward port (job '+
                    existingActor.id+'). Release the previous actor before reserving a new group.');
            const machine=machines.get(actor.machine_id);
            if(!eligible(machine)||!machine.installed_projects?.includes('bees_rollout')||
                !machine.design_catalog?.bees_rollout||
                (machine.design_catalog.bees_rollout.activation_status&&
                    machine.design_catalog.bees_rollout.activation_status!=='active')||
                machine.design_catalog.bees_rollout.wan_key_fingerprint!==key||
                ['wan_release_sha256','trainer_sha256','runtime_version'].some(field=>
                    machine.design_catalog.bees_rollout[field]!==configRow.parameters[field])||
                !beesWanRouteMatches(machine.design_catalog.bees_rollout,owner))
                throw Error('Bees WAN actor '+actor.machine_id+
                    ' does not approve the learner Unity, PPO runtime or private broker key.');
            checkRam(machine,resourceRequest(actor.resources));
        }
        // Machine leases and tunnels remain one per host. Independent
        // actors are implementation slots, not Hub jobs. This conservative
        // startup layout can subsequently tune each actor's population.
        const processCounts=value.actors.map(actor=>actor.actor_processes??1);
        const desiredCounts=value.actors.map(actor=>{
            const budget=resourceRequest(actor.resources);
            return actor.actor_processes??Math.max(beesParallelCpuStart(actor,budget),
                Math.min(8,Math.ceil(budget.cpus/16),Math.floor(actor.envs/4)));
        });
        let processSlots=processCounts.reduce((a,b)=>a+b,0);
        if(processSlots>64)throw Error('Bees remote actor process layout exceeds the broker slot budget.');
        while(processSlots<64) {
            let choice=-1;
            for(let i=0;i<processCounts.length;i++)
                if(processCounts[i]<desiredCounts[i]&&(choice<0||
                    value.actors[i].envs/processCounts[i]>value.actors[choice].envs/processCounts[choice]))choice=i;
            if(choice<0)break;
            processCounts[choice]++;
            processSlots++;
        }
        // Keep startup readiness distinct from the logical slot ceiling.
        // Adaptive machines may later change their process population within
        // the existing CPU lease, without renegotiating learner worker IDs.
        // Keep up to eight additional process slots for future machines.
        // Slots do not create processes or reserve host resources.
        const actorCapacity=Math.min(64,8+processCounts.reduce((sum,count,index)=>{
            const actor=value.actors[index];
            return sum+(actor.auto_envs===true?
                Math.max(count,Math.min(8,resourceRequest(actor.resources).cpus)):count);
        },0));
        const learner=this.queueIn(next,value.learner,{
            ...learnerOverrides,wan_actors:value.actors.length,
            wan_actor_slots:processSlots,wan_actor_capacity:actorCapacity,
        },false,true);
        if(learner.project_id!=='bees_native'||learner.status!=='waiting_adapter'||
            learner.frozen_parameters.wan_actors!==value.actors.length)
            throw Error('Bees WAN learner is not an unstarted native Hub job.');
        const predecessor=predecessorBlock({...snapshot,jobs:next.jobs},learner);
        if(predecessor)throw Error(predecessor);
        const learnerLease=this.claimJobIn(next,learner,owner.id,owner);
        const bundleId=crypto.randomUUID(),jobs=[learner],leases=[learnerLease];
        const root=learner.artifact_lineage_root_id||learner.id;
        const timestamp=now();
        for(const [index,actor] of value.actors.entries()) {
            const machine=machines.get(actor.machine_id);
            const budget=resourceRequest(actor.resources);
            if(actor.envs>budget.cpus||
                (actor.device==='cuda'
                    ?budget.gpu_count!==1||budget.gpu_mode!=='exclusive'||
                        (machine.gpu_inventory_source==='nvidia-smi-v1'&&
                            machine.design_catalog?.bees_rollout?.cuda_enabled!==true)
                    :budget.gpu_count!==0))
                throw Error('Bees WAN actor environment count/GPU mode differs from its CPU and GPU resource lease.');
            const roleConfig={
                id:crypto.randomUUID(),project_id:'bees_rollout',
                name:'Bees WAN actor '+(index+1)+' for '+learner.id.slice(-8),
                parameters:{
                    learner_job_id:learner.id,lineage_root_id:root,
                    slot:index,envs:actor.envs,device:actor.device,
                    actor_processes:processCounts[index],
                    ...(actor.auto_envs===true?{auto_envs:true}:{}),
                    worker_sha256:machine.design_catalog.bees_rollout.worker_sha256,
                    worker_payload_sha256:machine.design_catalog.bees_rollout.worker_payload_sha256,
                    wan_release_sha256:learner.frozen_parameters.wan_release_sha256,
                    trainer_sha256:learner.frozen_parameters.trainer_sha256,
                    runtime_version:learner.frozen_parameters.runtime_version,
                    wan_key_fingerprint:key,
                },
                revision:1,created_at:timestamp,updated_at:timestamp,
            };
            next.configurations.push(roleConfig);
            const job=this.queueIn(next,{
                configuration_id:roleConfig.id,expected_revision:1,
                resources:budget,
            },undefined,true);
            if(job.status!=='waiting_adapter')
                throw Error('Bees WAN actor must be reserved before its first Start.');
            const lease=this.claimJobIn(next,job,machine.id,machine);
            jobs.push(job);leases.push(lease);
        }
        for(const [index,job] of jobs.entries()) {
            job.resource_bundle={id:bundleId,index:index+1,size:jobs.length};
            job.release_on_terminal=true;
        }
        return {bundleId,jobs,leases};
    }

    // The resource bundle UI is currently hidden because its practical
    // usefulness is uncertain. This feature may be removed in the future;
    // retain the API and existing bundle lifecycle until that decision.
    // Atomically reserve fixed resources for independently executable jobs
    // across projects and machines. This is the common *control-plane*
    // foundation for distributed workloads, not a data-plane protocol or a
    // simultaneous-Start guarantee. Every member retains its own native
    // owner, checkpoint, Stop policy, and explicit Start authorization.
    queueResourceBundle(value) {
        if(!object(value)||value.confirm_queue!==true||
            Object.keys(value).some(key=>!['confirm_queue','members'].includes(key))||
            !Array.isArray(value.members)||value.members.length<2||
            value.members.length>16)
            throw Error('Confirm 2–16 machine-pinned job allocations in one resource bundle.');
        const machines=this.snapshot().machines;
        const next=copy(this.state);
        const bundleId=crypto.randomUUID(),jobs=[],leases=[];
        for(const [index,selection] of value.members.entries()) {
            if(!object(selection)||
                Object.keys(selection).some(key=>![
                    'configuration_id','expected_revision','machine_id',
                    'resources','metric_selection',
                ].includes(key))||
                !ID.test(String(selection.machine_id||'')))
                throw Error('Each bundle member requires a saved configuration, machine ID and fixed resource budget.');
            // Queue only in the uncommitted draft: the preparation gate must
            // inspect the actual frozen job, not an uninitialized binding.
            const job=this.queueIn(next,selection);
            const machine=machines.find(host=>host.id===selection.machine_id);
            const preparing=canPrepareSimulation(machine,job);
            if(!machine||machine.status!=='connected'||
                machine.local_executor_enabled!==true||
                (!preparing&&machine.native_preflight_passed!==true)||
                !['win32','linux'].includes(machine.agent_platform)||
                (machine.agent_platform==='linux'&&
                    (machine.execution_capabilities?.cgroup_v2_detected!==true||
                     !['cpu','memory'].every(controller=>
                         machine.execution_capabilities?.cgroup_controllers?.includes(controller)))))
                throw Error('Bundle member '+(index+1)+' requires a connected, qualified native machine.');
            if(job.project_id==='tinybrains_rollout'||job.project_id==='courier_lineage'||
                job.project_id==='bees'||job.project_id==='ants'||
                (job.project_id==='tinybrains'&&job.frozen_parameters?.remote_rollouts===true)||
                (job.project_id==='courier'&&job.frozen_parameters?.remote_lineages===true)||
                job.status!=='waiting_adapter'||
                job.continuation_of_job_id||job.after_job_id||
                (!preparing&&(!machine.installed_projects?.includes(job.project_id)||
                    !supportsEvaluation(machine.evaluation_suites,job)||
                    !supportsJobRuntime(machine,job))))
                throw Error('Bundle member '+(index+1)+' requires an approved independent project adapter or a preparable CPU-only simulation.');
            const courierMulti=job.project_id==='courier'&&
                ['linux','win32'].includes(machine.agent_platform)&&
                job.resources.gpu_count>=2&&job.resources.gpu_count<=8&&
                job.resources.gpu_mode==='exclusive';
            const tinyMulti=job.project_id==='tinybrains'&&
                ['linux','win32'].includes(machine.agent_platform)&&
                job.resources.gpu_count>=3&&job.resources.gpu_count<=8&&
                job.resources.gpu_mode==='exclusive'&&
                job.frozen_parameters?.device==='multi'&&
                machine.tinybrains_multi_gpu_profiles
                    ?.includes(job.frozen_parameters.profile);
            if(job.resources.ram_mb<128||
                (job.resources.gpu_count>0&&
                    (!machine.gpu_projects?.includes(job.project_id)||
                     (job.resources.gpu_mode==='shared'&&
                         !machine.gpu_shared_projects?.includes(job.project_id))||
                     (job.resources.gpu_count===2&&!courierMulti&&
                         (job.project_id!=='tinybrains'||
                          job.frozen_parameters?.device!=='dual'||
                          !['linux','win32'].includes(machine.agent_platform)||
                          !machine.tinybrains_dual_gpu_profiles
                              ?.includes(job.frozen_parameters.profile)))||
                     (job.resources.gpu_count>2&&!courierMulti&&!tinyMulti))))
                throw Error('Bundle member '+(index+1)+' is not eligible for its requested native CPU/GPU mode.');
            // Use the actual lease allocator, not a separate capacity
            // estimate. Earlier members consume budget in the same draft;
            // any failure abandons the draft without queued jobs or leases.
            const lease=this.claimJobIn(next,job,machine.id,machine);
            job.resource_bundle={id:bundleId,index:index+1,size:value.members.length};
            jobs.push(job);
            leases.push(lease);
        }
        this.commit(next);
        return {bundle_id:bundleId,members:jobs.map(copy),
            leases:leases.map(lease=>({...copy(lease),receipt_fresh:false})),
            starts_authorized:0,
            note:'Every member has a durable machine claim, but no Start was authorized. Jobs are independent until a trusted project-specific transport and learner barrier are installed.'};
    }
    // Grant independent machine-local native Starts for a reserved bundle
    // in one registry commit. Each Start is independently OS-enforced by its
    // machine; this grants no simultaneous-run or data-plane guarantee.
    authorizeResourceBundle(value,origin='operator') {
        if(this.softwareMaintenance)
            throw Error('Software release maintenance is in progress; no new bundle Start is authorized.');
        if(!['operator','automation'].includes(origin))
            throw Error('Unknown bundle Start authorization source.');
        if(!object(value)||Object.keys(value).some(key=>![
            'bundle_id','expected_job_ids','confirm_start','release_on_terminal',
        ].includes(key))||
            (value.release_on_terminal!==undefined&&
             typeof value.release_on_terminal!=='boolean'))
            throw Error('Select an exact bundle and its terminal-release policy.');
        const snapshot=this.snapshot();
        const members=exactResourceBundle(snapshot,value,'confirm_start');
        if(origin==='automation'&&(!members.every(job=>
            this.automationSessionCurrent(this.automation.session_id,job.assigned_machine_id)&&
            (job.resources.gpu_count===0||this.automation.start_qualified_gpu))||
            !(this.state.candidate_selections||[]).some(plan=>plan.status==='queued'&&
                plan.reuse_wan_group===true&&plan.promoted_bundle_id===value.bundle_id&&
                plan.promoted_job_id===members[0].id)))
            throw Error('Current native automation does not authorize this Bees WAN winner bundle.');
        const pending=(this.state.bundle_start_plans||[]).find(plan=>
            plan.bundle_id===value.bundle_id&&
            ['pending','needs_review'].includes(plan.status));
        const bees=members[0].project_id==='bees_native'&&
            members.slice(1).every(job=>job.project_id==='bees_rollout');
        // Existing reserved Bees groups use the same assignment path as new
        // jobs. The operator no longer needs to time a Start to a heartbeat.
        if(bees&&origin==='operator'&&!pending) {
            const learner=members[0];
            if(learner.capacity_released_at||
                !['waiting_adapter','start_requested','launch_requested','running'].includes(learner.status))
                throw Error('The original Bees learner is no longer active.');
            const next=copy(this.state);
            const waiting=members.filter(job=>job.status==='waiting_adapter'&&!job.dispatch_id&&job.lease_id);
            if(!waiting.length)throw Error('No remaining Bees bundle members to start.');
            for(const job of waiting)approveBeesAssignment(next.jobs.find(item=>item.id===job.id));
            this.commit(next);
            return {bundle_id:value.bundle_id,starts_authorized:0,remaining_unstarted:waiting.length,
                dispatches:[],simultaneous_start_guaranteed:false,release_on_terminal:true};
        }
        const ready=members;
        for(const job of ready) {
            const readiness=nativeStartReadiness(snapshot,job);
            if(!readiness.eligible)
                throw Error('Bundle member '+job.resource_bundle.index+
                    ' / '+job.project_id+' cannot Start: '+readiness.reason);
            if(job.distributed_rollout_managed===true||
                job.distributed_courier_managed===true||
                ['tinybrains_rollout','courier_lineage'].includes(job.project_id))
                throw Error('Distributed rollout groups use their own verified learner barrier.');
        }
        if(pending?.status==='needs_review')
            throw Error('Cancel the review-required bundle launch plan before manually starting its members.');
        if(pending&&value.release_on_terminal!==true)
            throw Error('This preapproved bundle has frozen terminal release enabled; cancel the pending plan before changing the release policy.');
        const next=copy(this.state),startedAt=now(),dispatches=[];
        for(const job of ready) {
            const selected=next.jobs.find(item=>item.id===job.id);
            selected.status='start_requested';
            delete selected.pending_bees_bundle_start;
            if(origin==='automation')
                selected.automation_start_session_id=this.automation.session_id;
            selected.dispatch_id=crypto.randomUUID();
            selected.start_requested_at=startedAt;
            selected.start_first_offered_at=null;
            if(value.release_on_terminal===true)
                selected.release_on_terminal=true;
            selected.status_reason='Bundle Start approved; awaiting each machine-local native owner and resource enforcement.';
            dispatches.push({job_id:selected.id,dispatch_id:selected.dispatch_id,
                machine_id:selected.assigned_machine_id});
        }
        if(pending) {
            const resolved=next.bundle_start_plans.find(plan=>plan.id===pending.id);
            resolved.status='authorized';
            resolved.reason='All native member Starts authorized in one durable transaction.';
            resolved.resolved_at=startedAt;
        }
        this.commit(next);
        return {bundle_id:value.bundle_id,starts_authorized:dispatches.length,
            dispatches,simultaneous_start_guaranteed:false,
            release_on_terminal:value.release_on_terminal===true};
    }
    // Assignment is durable operator intent, independent of heartbeat timing
    // or coordinator restarts. Only a fresh matching lease can be dispatched.
    advancePendingBeesBundleStarts() {
        if(this.softwareMaintenance||!this.state.jobs.some(job=>job.pending_bees_bundle_start))return;
        const snapshot=this.snapshot(),next=copy(this.state);
        let changed=false;
        // Learner first; an actor need not delay or gate another worker.
        const jobs=snapshot.jobs.filter(job=>job.pending_bees_bundle_start)
            .sort((a,b)=>Number(a.project_id==='bees_rollout')-Number(b.project_id==='bees_rollout'));
        for(const job of jobs) {
            const approval=job.pending_bees_bundle_start;
            const selected=next.jobs.find(item=>item.id===job.id);
            const lease=snapshot.reservations.find(item=>item.id===approval.lease_id&&
                item.job_id===job.id&&item.machine_id===approval.machine_id&&
                item.project_id===job.project_id&&item.issued_by==='experiment-hub'&&
                ['offered','acknowledged'].includes(item.status));
            const learner=job.project_id==='bees_rollout'?next.jobs.find(item=>
                item.id===job.frozen_parameters?.learner_job_id):job;
            if(!beesWanJob(job)||job.status!=='waiting_adapter'||job.dispatch_id||
                job.capacity_released_at||job.lease_id!==approval.lease_id||
                job.assigned_machine_id!==approval.machine_id||
                job.configuration_sha256!==approval.configuration_sha256||!lease||
                learner?.project_id!=='bees_native'||learner.capacity_released_at||
                !['waiting_adapter','start_requested','launch_requested','running'].includes(learner.status)||
                (approval.learner_dispatch_id&&learner.dispatch_id!==approval.learner_dispatch_id)) {
                delete selected.pending_bees_bundle_start;
                changed=true;continue;
            }
            const host=snapshot.machines.find(machine=>machine.id===job.assigned_machine_id);
            const proof=job.gpu_qualification;
            // Linux GPU device proof is an internal step of the assigned job,
            // not a separate operator action. Windows uses its pinned UUID.
            if(job.project_id!=='bees_rollout'&&job.resources.gpu_count&&host?.agent_platform==='linux'&&
                !(job.project_id==='bees_native'&&host.design_catalog?.bees_native?.docker_gpu_start===true)&&
                !proof?.current&&!proof?.cleanup_required&&
                (proof?.lease_id!==lease.id||proof.status==='verified')&&
                !gpuProbeBlock(job,lease,host)) {
                selected.gpu_qualification={request_id:crypto.randomUUID(),lease_id:lease.id,
                    machine_id:host.id,status:'requested',requested_at:now(),first_offered_at:null};
                changed=true;continue;
            }
            if(job.project_id==='bees_rollout'&&!learner.dispatch_id)continue;
            if(!nativeStartReadiness(snapshot,job).eligible)continue;
            selected.status='start_requested';
            selected.dispatch_id=crypto.randomUUID();
            selected.start_requested_at=now();
            selected.start_first_offered_at=null;
            selected.status_reason='Assigned worker ready; launching native training.';
            delete selected.pending_bees_bundle_start;
            changed=true;
        }
        if(changed)this.commit(next);
    }
    // The operator preapproves an exact frozen group's future native Starts,
    // not an open-ended machine scheduler. The group may wait for lease/GPU
    // readiness with no trainer running. CPU-only plans can explicitly opt
    // into fresh-reconciled coordinator restart; GPU approval cannot.
    scheduleResourceBundleStart(value) {
        if(!object(value)||Object.keys(value).some(key=>![
            'bundle_id','expected_job_ids','confirm_schedule',
            'confirm_gpu_start','resume_after_restart','confirm_restart_rearm',
        ].includes(key)))
            throw Error('Choose an exact group and its unattended Start policy.');
        const members=exactResourceBundle(this.state,value,'confirm_schedule');
        if(members.some(job=>job.status!=='waiting_adapter'||job.dispatch_id||job.pending_bees_bundle_start||
            !job.lease_id||!job.assigned_machine_id))
            throw Error('Only entirely unstarted, reserved resource bundles can schedule a future Start.');
        const gpu=members.some(job=>job.resources?.gpu_count>0);
        if(gpu&&value.confirm_gpu_start!==true)
            throw Error('Explicit GPU Start confirmation is required for this group.');
        if(value.resume_after_restart===true&&
            (gpu||value.confirm_restart_rearm!==true))
            throw Error('Unattended coordinator restart needs separate approval and CPU-only members.');
        if(value.confirm_restart_rearm===true&&value.resume_after_restart!==true)
            throw Error('Restart approval must accompany an explicit CPU-only resume choice.');
        const prior=(this.state.bundle_start_plans||[]).find(plan=>
            plan.bundle_id===value.bundle_id&&
            ['pending','needs_review'].includes(plan.status));
        if(prior)throw Error('Cancel the previous pending or review-required bundle launch first.');
        const snapshot=this.snapshot(),agentInstances={};
        const frozenMembers=members.map(job=>{
            const lease=this.state.reservations.find(lease=>
                lease.id===job.lease_id&&lease.job_id===job.id&&
                lease.machine_id===job.assigned_machine_id&&
                lease.project_id===job.project_id&&
                lease.issued_by==='experiment-hub'&&
                ['offered','acknowledged'].includes(lease.status));
            if(!lease)throw Error('Every scheduled member requires its unchanged Hub-owned resource claim.');
            if(gpu) {
                const host=snapshot.machines.find(machine=>
                    machine.id===job.assigned_machine_id);
                const instance=this.agentReports.get(job.assigned_machine_id)?.instance_id;
                if(host?.status!=='connected'||!UUID.test(String(instance||'')))
                    throw Error('GPU group preapproval requires each machine to have a current authenticated agent session.');
                agentInstances[job.assigned_machine_id]=instance;
            }
            return {job_id:job.id,machine_id:job.assigned_machine_id,
                lease_id:lease.id};
        });
        const next=copy(this.state),plans=next.bundle_start_plans||[];
        // Prune completed historical authorizations only; an unresolved
        // plan must never be erased to make room for a newer approval.
        if(plans.length>=64) {
            const old=plans.findIndex(p=>
                ['authorized','cancelled','disarmed','expired'].includes(p.status));
            if(old<0)throw Error('Resolve old pending bundle launch plans before scheduling another.');
            plans.splice(old,1);
        }
        const current=Date.now();
        const plan={id:crypto.randomUUID(),bundle_id:value.bundle_id,
            member_job_ids:members.map(job=>job.id),
            frozen_members:frozenMembers,
            agent_instances:agentInstances,
            gpu_approval:gpu,
            resume_after_restart:value.resume_after_restart===true,
            release_on_terminal:true,
            status:'pending',reason:'Waiting for every native member and lease to become eligible.',
            approved_at:new Date(current).toISOString(),
            expires_at:new Date(current+(gpu?20*60*1000:24*60*60*1000)).toISOString()};
        plans.push(plan);
        next.bundle_start_plans=plans;
        this.commit(next);
        // Authorize immediately if all workers were already ready. Otherwise
        // the next authenticated heartbeat can complete this exact plan.
        this.advancePendingResourceBundles();
        return copy(this.state.bundle_start_plans.find(item=>item.id===plan.id));
    }
    cancelScheduledResourceBundleStart(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.plan_id||''))||
            Object.keys(value).some(key=>!['plan_id','confirm_cancel'].includes(key)))
            throw Error('Explicitly confirm which unattended bundle launch to cancel.');
        const next=copy(this.state);
        const plan=(next.bundle_start_plans||[]).find(item=>item.id===value.plan_id);
        if(!plan||!['pending','needs_review'].includes(plan.status))
            throw Error('Only a pending or review-required bundle launch can be cancelled.');
        plan.status='cancelled';
        plan.reason='Future native group Start cancelled by operator; existing jobs and claims are unchanged.';
        plan.resolved_at=now();
        this.commit(next);
        return {plan_id:plan.id,bundle_id:plan.bundle_id,status:plan.status,
            native_starts_withdrawn:0};
    }
    // A restart or missed heartbeat cannot authorize a duplicate Start.
    // All jobs and the plan's terminal decision commit in the same write.
    // Fresh claims and machine-local native proof remain the sole authority.
    advancePendingResourceBundles() {
        const ids=(this.state.bundle_start_plans||[])
            .filter(plan=>plan.status==='pending').map(plan=>plan.id);
        for(const id of ids) {
            const plan=this.state.bundle_start_plans.find(item=>item.id===id);
            if(!plan||plan.status!=='pending')continue;
            const halt=(status,reason)=>{
                const next=copy(this.state),item=next.bundle_start_plans.find(p=>p.id===id);
                if(item?.status!=='pending')return;
                item.status=status;
                item.reason=reason;
                item.resolved_at=now();
                this.commit(next);
            };
            if(Date.now()>=Date.parse(plan.expires_at)) {
                halt('expired','The frozen launch window elapsed before all native members were ready.');
                continue;
            }
            const snapshot=this.snapshot();
            const members=snapshot.jobs.filter(job=>job.resource_bundle?.id===plan.bundle_id)
                .sort((a,b)=>a.resource_bundle.index-b.resource_bundle.index);
            if(members.length!==plan.frozen_members.length||
                members.some((job,i)=>job.id!==plan.frozen_members[i].job_id||
                    job.assigned_machine_id!==plan.frozen_members[i].machine_id||
                    job.lease_id!==plan.frozen_members[i].lease_id||
                    job.status!=='waiting_adapter'||job.dispatch_id)) {
                halt('needs_review','A bundle member, dispatch or reserved machine changed; no unattended Start was issued.');
                continue;
            }
            if(members.some(job=>{
                const expected=plan.frozen_members.find(item=>item.job_id===job.id);
                return !snapshot.reservations.some(lease=>
                    lease.id===expected.lease_id&&
                    lease.job_id===job.id&&
                    lease.project_id===job.project_id&&
                    lease.machine_id===expected.machine_id&&
                    lease.issued_by==='experiment-hub'&&
                    ['offered','acknowledged'].includes(lease.status));
            })) {
                halt('needs_review','Frozen native resource ownership changed; no unattended Start was issued.');
                continue;
            }
            if(plan.gpu_approval&&members.some(job=>
                this.agentReports.get(job.assigned_machine_id)?.instance_id!==
                    plan.agent_instances[job.assigned_machine_id])) {
                halt('disarmed','An authenticated GPU machine agent was replaced; fresh operator approval is required.');
                continue;
            }
            // The explicit GPU group approval covers the existing bounded
            // Linux per-lease proof. Do not require another manual click on
            // every remote worker or silently retry a failed qualification.
            if(plan.gpu_approval&&members[0]?.project_id==='bees_native'&&
                members.slice(1).every(job=>job.project_id==='bees_rollout')) {
                let failedProof=null;
                for(const job of members) {
                    if(!job.resources?.gpu_count)continue;
                    const host=snapshot.machines.find(m=>m.id===job.assigned_machine_id);
                    if(host?.agent_platform!=='linux'||job.project_id==='bees_rollout'||
                        job.project_id==='bees_native'&&host.design_catalog?.bees_native?.docker_gpu_start===true)continue;
                    const proof=job.gpu_qualification;
                    if(proof?.lease_id===job.lease_id) {
                        // A verified proof can temporarily lose freshness while
                        // the same enrolled agent reconnects. Let the existing
                        // heartbeat/lease barrier recover it without retrying.
                        if(proof.status==='verified'||proof.status==='requested'&&!proof.automation_paused)continue;
                        failedProof=job;break;
                    }
                    const lease=snapshot.reservations.find(l=>l.id===job.lease_id);
                    if(!gpuProbeBlock(job,lease,host)) {
                        try {this.requestGpuQualification({job_id:job.id,confirm_qualify:true});}
                        catch(error) {
                            // A receipt may expire between the two snapshots.
                            // Keep the authorization pending; no new Start was issued.
                            if(!gpuProbeBlock(job,this.snapshot().reservations.find(l=>l.id===job.lease_id),
                                this.snapshot().machines.find(m=>m.id===job.assigned_machine_id))) {
                                halt('needs_review','Could not request GPU proof: '+String(error.message||error).slice(0,140));
                                failedProof=job;break;
                            }
                        }
                    }
                }
                if(failedProof) {
                    halt('needs_review','GPU qualification needs review on '+failedProof.assigned_machine_id+': '+
                        String(failedProof.gpu_qualification?.diagnostic||failedProof.gpu_qualification?.status||'stale proof').slice(0,140));
                    continue;
                }
            }
            if(!members.every(job=>nativeStartReadiness(snapshot,job).eligible))
                continue;
            try {
                this.authorizeResourceBundle({
                    bundle_id:plan.bundle_id,expected_job_ids:plan.member_job_ids,
                    confirm_start:true,release_on_terminal:true,
                });
            }catch(error) {
                halt('needs_review','Native bundle admission changed: '+
                    String(error.message||error).slice(0,170));
            }
        }
    }
    // Stop a mixed-project bundle without releasing any unknown or active
    // native owner. The native Stop intent and terminal-release policy both
    // survive a coordinator restart. A failed/unverified member remains
    // visible for inspection and cannot silently free capacity.
    stopResourceBundle(value) {
        if(!object(value)||Object.keys(value).some(key=>![
            'bundle_id','expected_job_ids','confirm_stop',
        ].includes(key)))
            throw Error('Select the exact resource bundle to stop.');
        const members=exactResourceBundle(this.state,value,'confirm_stop');
        const next=copy(this.state),at=now();
        let changed=false;
        const planned=(next.bundle_start_plans||[]).find(plan=>
            plan.bundle_id===value.bundle_id&&
            ['pending','needs_review'].includes(plan.status));
        if(planned) {
            planned.status='disarmed';
            planned.reason='Operator requested group shutdown before auto-start.';
            planned.resolved_at=at;
            changed=true;
        }
        const attached=members[0].project_id==='bees_native'?next.jobs.filter(job=>
            job.project_id==='bees_rollout'&&job.bees_live_actor===true&&
            job.frozen_parameters?.learner_job_id===members[0].id):[];
        for(const member of [...members,...attached]) {
            const job=next.jobs.find(item=>item.id===member.id);
            if(job.status==='cancelled'||job.capacity_released_at)continue;
            if(job.status==='waiting_adapter'&&!job.dispatch_id||
                job.status==='start_requested'&&job.start_first_offered_at===null) {
                if(job.status==='start_requested') {
                    // Coordinator never offered this Start to a worker.
                    // Withdraw it in the same draft, then release the claim.
                    job.status='waiting_adapter';
                    delete job.dispatch_id;
                    delete job.start_requested_at;
                    delete job.start_first_offered_at;
                    delete job.automation_start_session_id;
                }
                this.cancelUnstartedJob(next,job,at);
                changed=true;
                continue;
            }
            const lease=next.reservations.find(item=>
                item.id===job.lease_id&&item.job_id===job.id&&
                item.project_id===job.project_id&&
                item.machine_id===job.assigned_machine_id&&
                item.issued_by==='experiment-hub'&&
                item.status==='acknowledged');
            if(['start_requested','launch_requested','running',
                'stop_requested','unverified'].includes(job.status)) {
                if(!job.dispatch_id||!lease)
                    throw Error('Bundle member '+job.id+
                        ' has uncertain native ownership or resource claim; no Stops committed.');
                if(job.status!=='stop_requested') {
                    job.status='stop_requested';
                    job.stop_requested_at=at;
                    job.status_reason='Bundle Stop requested; waiting for native supervisor verification.';
                    changed=true;
                }
                if(job.release_on_terminal!==true) {
                    job.release_on_terminal=true;
                    changed=true;
                }
                continue;
            }
            if(['finished','stopped'].includes(job.status)) {
                if(!job.dispatch_id||!job.execution_updated_at||!lease)
                    throw Error('Bundle member '+job.id+
                        ' has no verified terminal native ownership; no leases released.');
                this.releaseIn(next,lease);
                changed=true;
                continue;
            }
            // Failed native services retain their claims until an operator
            // has reviewed the failure; they cannot be inferred absent.
            if(job.status!=='failed')
                throw Error('Bundle member '+job.id+' needs manual lifecycle review.');
        }
        if(changed)this.commit(next);
        const current=this.state.jobs.filter(job=>job.resource_bundle?.id===value.bundle_id||
            attached.some(actor=>actor.id===job.id))
            .sort((a,b)=>(a.resource_bundle?.index??66)-(b.resource_bundle?.index??66));
        return {bundle_id:value.bundle_id,
            stops_requested:current.filter(j=>j.status==='stop_requested').length,
            cancelled:current.filter(j=>j.status==='cancelled').length,
            released:current.filter(j=>Boolean(j.capacity_released_at)).length,
            needs_review:current.filter(j=>['failed','unverified'].includes(j.status)).map(j=>j.id),
            members:current.map(j=>({job_id:j.id,status:j.status,
                capacity_released:Boolean(j.capacity_released_at)})),
            note:'Stops are durable native requests. No active or uncertain service capacity is released without a native terminal receipt.'};
    }
    // Queue intent is durable, but no machine claim is made before the
    // signed-in remote agent reports its actual listener and HMAC identity.
    prepareDistributedTinyBrains(value) {
        if(!object(value)||value.confirm_prepare!==true||
            Object.keys(value).some(k=>!['confirm_prepare','learner','collector'].includes(k))||
            !object(value.learner)||!object(value.collector)||
            Object.keys(value.learner).some(k=>!['configuration_id','expected_revision',
                'machine_id','resources','metric_selection','continuation_of_job_id',
                'rollout_action_weights'].includes(k))||
            Object.keys(value.collector).some(k=>!['machine_id','endpoint','resources','threads'].includes(k))||
            !ID.test(String(value.learner.machine_id||''))||
            !ID.test(String(value.collector.machine_id||''))||
            !rolloutEndpoint(value.collector.endpoint))
            throw Error('Select the exact TinyBrains learner, remote machine, endpoint and resource budgets.');
        const snapshot=this.snapshot();
        const learner=snapshot.machines.find(m=>m.id===value.learner.machine_id);
        const worker=snapshot.machines.find(m=>m.id===value.collector.machine_id);
        const selected=queueSelection(snapshot,value.learner);
        const config=selected?.revision===value.learner.expected_revision&&
            selected.project_id==='tinybrains'?selected:null;
        const endpoint=value.collector.endpoint;
        const budget=sidecarBudget(value.collector,true);
        const learnerBudget=resourceRequest(value.learner.resources);
        const threads=value.collector.threads??budget.cpus;
        if(!learner||learner.status!=='connected'||!learner.local_executor_enabled||
            !learner.native_preflight_passed||
            !learner.installed_projects?.includes('tinybrains')||
            learner.tinybrains_rollout_subset!==true||
            !learner.tinybrains_remote_rollout_endpoints?.includes(endpoint)||
            !SHA256.test(String(learner.tinybrains_remote_key_fingerprint||''))||
            !config||
            !worker||worker.id===learner.id||worker.status!=='connected'||
            worker.agent_enrolled!==true||worker.local_executor_enabled!==true||
            !['win32','linux'].includes(worker.agent_platform)||
            budget.gpu_count!==0||!Number.isSafeInteger(threads)||
            threads<1||threads>budget.cpus||
            snapshot.projects.find(p=>p.id==='tinybrains_rollout')?.adapter!=='unconfigured'||
            !supportsTinyBrainsProfile(learner,{
                project_id:'tinybrains',resources:learnerBudget,
                frozen_parameters:{...tinyBrainsDesignParameters(config.parameters),
                    training_stage:config.parameters.training_stage??'full_multiplayer',
                    device:tinyBrainsDeviceForLease(config.parameters,learnerBudget),
                    remote_rollouts:true,rollout_endpoints:[endpoint],
                    ...(value.learner.rollout_action_weights===undefined?{}:
                        {rollout_action_weights:value.learner.rollout_action_weights})},
                continuation_of_job_id:value.learner.continuation_of_job_id??null,
            }))
            throw Error('The learner, approved one-collector endpoint or remote CPU machine is ineligible.');
        const pending=(this.state.tinybrains_preparations||[]).filter(p=>p.status==='pending');
        if(pending.length>=24)throw Error('Resolve outstanding TinyBrains preparations first.');
        if(pending.some(p=>p.collector.machine_id===worker.id&&p.collector.endpoint===endpoint))
            throw Error('This worker endpoint already has a pending prepared run.');
        const leases=snapshot.reservations.filter(l=>l.machine_id===worker.id&&
            ['active','offered','acknowledged'].includes(l.status));
        const used=(field)=>leases.reduce((n,l)=>n+(l.resources?.[field]||0),0)+
            pending.filter(p=>p.collector.machine_id===worker.id)
                .reduce((n,p)=>n+p.collector.resources[field],0);
        if(used('cpus')+budget.cpus>worker.cpus||
            used('ram_mb')+budget.ram_mb>worker.ram_mb)
            throw Error('The two collector budgets would exceed the remote machine capacity.');
        const id=crypto.randomUUID(),next=copy(this.state);
        next.tinybrains_preparations=next.tinybrains_preparations||[];
        next.tinybrains_preparations.push({
            id,status:'pending',created_at:now(),
            expires_at:new Date(Date.now()+86400000).toISOString(),
            reason:'Waiting for authenticated collector installation and native readiness.',
            learner:copy(value.learner),collector:copy(value.collector),
            configuration_sha256:crypto.createHash('sha256')
                .update(JSON.stringify(config.parameters)).digest('hex'),
        });
        next.machine_software_requests=next.machine_software_requests||{};
        next.machine_software_requests[worker.id]=[...new Set([
            ...(next.machine_software_requests[worker.id]||[]),'tinybrains',
        ])];
        this.commit(next);
        return {preparation_id:id,status:'pending',machine_id:worker.id,
            endpoint,native_starts:0};
    }
    cancelDistributedTinyBrainsPreparation(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.preparation_id||'')))
            throw Error('Confirm the exact unstarted TinyBrains preparation.');
        const next=copy(this.state),plan=(next.tinybrains_preparations||[]).find(p=>
            p.id===value.preparation_id&&p.status==='pending');
        if(!plan)throw Error('Preparation is not pending.');
        plan.status='cancelled';plan.reason='Operator cancelled the unstarted queue intent.';
        plan.resolved_at=now();this.commit(next);
        return {preparation_id:plan.id,status:'cancelled',native_starts:0};
    }
    advanceDistributedTinyBrainsPreparations() {
        const ids=(this.state.tinybrains_preparations||[])
            .filter(p=>p.status==='pending').map(p=>p.id);
        for(const id of ids) {
            const p=this.state.tinybrains_preparations.find(item=>item.id===id);
            if(!p||p.status!=='pending')continue;
            const finish=(status,reason,learnerId)=>{
                const next=copy(this.state),item=next.tinybrains_preparations.find(v=>v.id===id);
                if(!item||item.status!=='pending')return;
                item.status=status;item.reason=reason;item.resolved_at=now();
                if(learnerId)item.learner_job_id=learnerId;
                this.commit(next);
            };
            const existing=this.state.jobs.find(j=>j.distributed_preparation_id===id);
            if(existing){finish('queued','Jobs queued; Start needs separate approval.',existing.id);continue;}
            if(Date.now()>=Date.parse(p.expires_at)) {
                finish('expired','Collector was not ready within 24 hours.');continue;
            }
            const snapshot=this.snapshot();
            const learner=snapshot.machines.find(m=>m.id===p.learner.machine_id);
            const machine=snapshot.machines.find(m=>m.id===p.collector.machine_id);
            let config;
            try{config=queueSelection(snapshot,p.learner);}
            catch(error){finish('needs_review',String(error.message||error));continue;}
            if(config?.project_id!=='tinybrains'||config.revision!==p.learner.expected_revision)
                config=null;
            if(!config||crypto.createHash('sha256')
                .update(JSON.stringify(config.parameters)).digest('hex')!==p.configuration_sha256) {
                finish('needs_review','The frozen learner configuration changed.');continue;
            }
            if(!learner||learner.status!=='connected'||!machine||
                machine.status!=='connected'||!machine.installed_projects?.includes('tinybrains_rollout')||
                !readySidecar(machine,'tinybrains_rollout',sidecarBudget(p.collector,true)))
                continue;
            const endpoint=p.collector.endpoint;
            if(learner.tinybrains_remote_key_fingerprint!==
                machine.tinybrains_rollout_key_fingerprint||
                !learner.tinybrains_remote_rollout_endpoints?.includes(endpoint)||
                !(machine.tinybrains_rollout_endpoint===endpoint||
                    machine.tinybrains_rollout_slots?.some(s=>s.endpoint===endpoint))) {
                finish('needs_review','Collector endpoint or HMAC identity differs from learner approval.');continue;
            }
            try {
                const result=this.queueDistributedTinyBrains({
                    confirm_queue:true,learner:p.learner,collectors:[p.collector],
                },id);
                finish('queued','Distributed jobs claimed; coordinate native Start in Train.',result.learner.id);
            }catch(error) {
                const reason='Waiting to queue: '+String(error.message||error).slice(0,180);
                if(p.reason!==reason) {
                    const next=copy(this.state),item=next.tinybrains_preparations.find(v=>v.id===id);
                    if(item?.status==='pending'){item.reason=reason;this.commit(next);}
                }
            }
        }
    }
    // Queue and reserve an entire TinyBrains rollout group as one durable
    // transaction. The operator supplies resource budgets; physical worker
    // endpoints and identities come only from authenticated machine agents.
    // An incomplete set never leaves behind a stranded learner or sidecar.
    queueDistributedTinyBrains(value,preparationId=null) {
        if(!object(value)||value.confirm_queue!==true||
            Object.keys(value).some(key=>!['confirm_queue','learner','collectors','worker_machine_ids'].includes(key))||
            !object(value.learner)||
            Object.keys(value.learner).some(key=>
                !['configuration_id','expected_revision','machine_id','resources',
                    'continuation_of_job_id','metric_selection','rollout_action_weights'].includes(key))||
            !ID.test(String(value.learner.machine_id||''))||
            !Array.isArray(value.collectors))
            throw Error('Confirm the saved learner, its machine, and one resource budget for each approved remote collector.');
        const snapshot=this.snapshot();
        const learnerMachine=snapshot.machines.find(m=>m.id===value.learner.machine_id);
        const selected=queueSelection(snapshot,value.learner);
        const config=selected?.revision===value.learner.expected_revision&&
            selected.project_id==='tinybrains'?selected:null;
        const eligibleCollectors=(endpoint,budget)=>snapshot.machines.filter(host=>
            (host.tinybrains_rollout_endpoint===endpoint||
                host.tinybrains_rollout_slots?.some(item=>item.endpoint===endpoint))&&
            host.tinybrains_rollout_key_fingerprint===learnerMachine?.tinybrains_remote_key_fingerprint&&
            !tinybrainsEndpointOccupied(snapshot,host,endpoint)&&
            readySidecar(host,'tinybrains_rollout',budget));
        // Explicit endpoint selection is needed when two independent Hub
        // learners reserve different ports on the same physical Exeter host.
        // The selected port must already be advertised by that enrolled agent.
        const selectedSlots=value.collectors.some(item=>item?.endpoint!==undefined);
        let byMachine,endpoints,selections;
        if(selectedSlots) {
            const approved=learnerMachine?.tinybrains_remote_rollout_endpoints||[];
            if(learnerMachine?.tinybrains_rollout_subset!==true||
                value.worker_machine_ids!==undefined||
                value.collectors.length<1||value.collectors.length>8||
                value.collectors.some(item=>!object(item)||
                    !ID.test(String(item.machine_id||''))||
                    !approved.includes(item.endpoint)||
                    !snapshot.machines.some(host=>
                        host.id===item.machine_id&&
                        (host.tinybrains_rollout_endpoint===item.endpoint||
                            host.tinybrains_rollout_slots?.some(slot=>slot.endpoint===item.endpoint))))||
                new Set(value.collectors.map(item=>item.endpoint)).size!==value.collectors.length||
                new Set(value.collectors.map(item=>item.machine_id)).size!==value.collectors.length)
                throw Error('Select distinct approved TinyBrains collector listeners and machines.');
            const chosen=new Map(value.collectors.map(item=>[item.endpoint,item]));
            endpoints=approved.filter(endpoint=>chosen.has(endpoint));
            selections=endpoints.map(endpoint=>chosen.get(endpoint));
            byMachine=true;
        }else {
            ({byMachine,endpoints,selections}=selectDistributedBudgets(snapshot,learnerMachine,
                value.collectors,learnerMachine?.tinybrains_remote_rollout_endpoints,
                'tinybrains_rollout_subset','tinybrains_rollout_endpoint',value.worker_machine_ids,8,
                selection=>{
                    const budget=sidecarBudget(selection,true);
                    return {budget,eligible:host=>rolloutThreads(selection,budget,host)===null
                        ?[]:eligibleCollectors(host.tinybrains_rollout_endpoint,budget)};
                }));
        }
        const ancestorId=value.learner.continuation_of_job_id??null;
        const ancestor=ancestorId===null?null:snapshot.jobs.find(j=>j.id===ancestorId);
        if(ancestorId!==null&&(!UUID.test(String(ancestorId))||
            !ancestor||ancestor.project_id!=='tinybrains'||
            !checkpointContinuationComplete(ancestor)||
            !ancestor.capacity_released_at||
            ancestor.assigned_machine_id!==value.learner.machine_id))
            throw Error('Distributed continuation requires a verified resumable learner checkpoint, released capacity and the same learner machine.');
        const resources=resourceRequest(value.learner.resources);
        const parameters=config?tinyBrainsDesignParameters(config.parameters):null;
        const topology={remote_rollouts:true,
            ...(byMachine?{rollout_endpoints:endpoints}:{}),
            ...(value.learner.rollout_action_weights===undefined?{}:
                {rollout_action_weights:value.learner.rollout_action_weights})};
        if(!config||
            !learnerMachine||learnerMachine.status!=='connected'||
            !['linux','win32'].includes(learnerMachine.agent_platform)||
            learnerMachine.local_executor_enabled!==true||
            learnerMachine.native_preflight_passed!==true||
            !learnerMachine.installed_projects?.includes('tinybrains')||
            (resources.gpu_count>0&&!learnerMachine.gpu_projects?.includes('tinybrains'))||
            !supportsTinyBrainsProfile(learnerMachine,{
                project_id:'tinybrains',frozen_parameters:{...parameters,
                    training_stage:parameters.training_stage??'full_multiplayer',
                    device:tinyBrainsDeviceForLease(parameters,resources),
                    ...topology},
                resources,
                continuation_of_job_id:ancestorId,
            })||
            !Array.isArray(endpoints)||!endpoints.length||endpoints.length>8||
            value.collectors.length!==endpoints.length||
            !SHA256.test(String(learnerMachine.tinybrains_remote_key_fingerprint||'')))
            throw Error('The selected native learner must approve this profile, device allocation and collector count.');
        const rolloutProject=snapshot.projects.find(p=>p.id==='tinybrains_rollout');
        if(rolloutProject?.adapter!=='unconfigured')
            throw Error('TinyBrains internal collector role is unavailable; verify the Hub project registry.');
        const next=copy(this.state);
        const learner=this.queueIn(next,value.learner,topology);
        if(learner.status!=='waiting_adapter')
            throw Error('Distributed group claims require an immediately eligible, released predecessor.');
        // Only groups queued as one transaction opt into automatic sidecar
        // teardown after the learner has a verified terminal owner report.
        learner.distributed_rollout_managed=true;
        if(preparationId)learner.distributed_preparation_id=preparationId;
        const learnerLease=this.claimJobIn(next,learner,learnerMachine.id,learnerMachine);
        const workers=[],leases=[learnerLease],seen=new Set([learnerMachine.id]);
        for(const [index,endpoint] of endpoints.entries()) {
            const selection=selections[index];
            const budget=sidecarBudget(selection,true);
            const eligible=eligibleCollectors(endpoint,budget);
            if(eligible.length!==1||seen.has(eligible[0].id)||
                (byMachine&&eligible[0].id!==selection.machine_id))
                throw Error('Every approved rollout endpoint must identify exactly one distinct connected, qualified worker.');
            const host=eligible[0];
            seen.add(host.id);
            const timestamp=now();
            const desiredThreads=rolloutThreads(selection,budget,host);
            if(desiredThreads===null)
                throw Error('Remote worker threads must fit its leased CPUs and approved local thread ceiling.');
            const slot=host.tinybrains_rollout_slots?.find(item=>item.endpoint===endpoint);
            if(selectedSlots&&!slot&&host.tinybrains_rollout_endpoint!==endpoint)
                throw Error('Selected TinyBrains listener changed before native ownership was reserved.');
            const workerConfiguration={
                id:crypto.randomUUID(),project_id:'tinybrains_rollout',
                name:'Rollout '+(index+1)+' for '+learner.id.slice(-8),
                parameters:{learner_job_id:learner.id,threads:desiredThreads,
                    ...(slot?{listener_slot:slot.slot}:{})},revision:1,
                created_at:timestamp,updated_at:timestamp,
            };
            next.configurations.push(workerConfiguration);
            const worker=this.queueIn(next,{
                configuration_id:workerConfiguration.id,expected_revision:1,resources:budget,
            });
            if(byMachine)worker.rollout_endpoint=endpoint;
            worker.release_on_terminal=true;
            const lease=this.claimJobIn(next,worker,host.id,host);
            workers.push(worker);leases.push(lease);
        }
        this.commit(next);
        return {learner:copy(learner),collectors:workers.map(copy),
            leases:leases.map(lease=>({...copy(lease),receipt_fresh:false})),
            starts_authorized:0,
            note:'The entire distributed group has advisory machine claims. Each worker must acknowledge its lease and acquire separate native Start authorization before the learner can start.'};
    }
    // Atomically claim a Courier learner and its independent remote PPO
    // lineages. The operator selects fixed machine resource budgets; the
    // endpoints, shared key fingerprint and slot order come only from native
    // agent advertisements. No Starts are issued by this transaction.
    queueDistributedCourier(value) {
        if(!object(value)||value.confirm_queue!==true||
            Object.keys(value).some(key=>!['confirm_queue','learner','lineages','worker_machine_ids'].includes(key))||
            !object(value.learner)||
            Object.keys(value.learner).some(key=>
                !['configuration_id','expected_revision','machine_id','resources',
                    'continuation_of_job_id','metric_selection'].includes(key))||
            !ID.test(String(value.learner.machine_id||''))||
            !Array.isArray(value.lineages))
            throw Error('Confirm the Courier learner, machine and per-lineage CPU/RAM/GPU allocations.');
        const snapshot=this.snapshot();
        const machine=snapshot.machines.find(item=>item.id===value.learner.machine_id);
        const selected=queueSelection(snapshot,value.learner);
        const config=selected?.revision===value.learner.expected_revision&&
            selected.project_id==='courier'?selected:null;
        const approved=courierPlanFor(null,machine);
        const shared=config?.parameters?.shared_policy===true;
        const learnerBudget=resourceRequest(value.learner.resources);
        // One already configured, authenticated endpoint on the learner's
        // host may act as a separate shared-policy GPU collector only if
        // explicitly selected by the operator. The Hub must reserve
        // two distinct exclusive GPU IDs and independent CPU/RAM budgets.
        const allowLocal=shared&&Array.isArray(value.worker_machine_ids)&&
            value.worker_machine_ids.includes(machine?.id)&&
            learnerBudget.gpu_count===1&&learnerBudget.gpu_mode==='exclusive';
        // Listener ownership is endpoint-scoped. Other jobs on this same
        // machine keep their port and GPU leases; only genuinely free
        // approved slots are eligible for a second experiment.
        // Multiple native Courier sidecars can now share the learner's
        // physical host, provided every approved PPO slot has its own
        // local listener and each job receives a separate exclusive GPU.
        // The native resource ledger performs actual cumulative admission.
        const selectedIds=value.worker_machine_ids;
        const repeatedHost=Array.isArray(selectedIds)&&
            selectedIds.some((id,index)=>selectedIds.indexOf(id)!==index);
        const requestedEndpoints=value.lineages.map(item=>item?.endpoint);
        const selectedEndpointMode=requestedEndpoints.some(endpoint=>endpoint!==undefined);
        const slotBacked=shared&&Array.isArray(selectedIds)&&selectedIds.some(id=>
            snapshot.machines.some(host=>host.id===id&&
                host.courier_lineage_slots?.length>0));
        // Even ONE slot-backed remote collector must bind the approved
        // PPO ordinal to its exact service listener, not an adapter's
        // unrelated legacy base endpoint. Duplicate hosts use this same
        // immutable ordered mapping.
        const fixedSlotSelection=repeatedHost||slotBacked||selectedEndpointMode;
        const eligibleLineages=(endpoint,budget,slot=null)=>{
            const maxShards=approved.plan?.find(item=>item.endpoint===endpoint)?.maxShards;
            return snapshot.machines.filter(host=>{
                // Native listener slots are local port identities, not PPO
                // lineage ordinals. Bind by the operator-approved endpoint.
                const bound=host.courier_lineage_slots?.length
                    ?host.courier_lineage_slots.find(item=>item.endpoint===endpoint)
                    // Legacy single-listener adapters do not need a physical
                    // slot during matching; the PPO slot is frozen at claim.
                    :courierWorkerSlot(host,slot??0);
                return bound?.endpoint===endpoint&&
                    !courierEndpointOccupied(snapshot,host,endpoint)&&
                    (host.id!==machine?.id||
                        allowLocal&&budget.gpu_count===1&&
                            budget.gpu_mode==='exclusive')&&
                    (bound?.max_shards??host.courier_lineage_max_shards)===maxShards&&
                    (!shared||host.courier_shared_policy_collector===true)&&
                    host.courier_lineage_key_fingerprint===machine?.courier_remote_key_fingerprint&&
                    readySidecar(host,'courier_lineage',budget);
            });
        };
        let byMachine,endpoints,selections;
        if(fixedSlotSelection) {
            // Explicit slot-backed services cannot be auto-matched to a
            // different physical endpoint. Each ordered budget row binds
            // to the same ordinal in the learner's immutable prefix plan.
            // This includes one selected same-host collector whose port is
            // not the adapter's legacy base port.
            const plan=selectedEndpointMode
                ?approved.plan?.filter(item=>requestedEndpoints.includes(item.endpoint))
                :approved.plan?.slice(0,value.lineages.length);
            if(!shared||!machine?.courier_lineage_subset||
                !Array.isArray(selectedIds)||
                selectedIds.includes(machine.id)&&!allowLocal||
                !Array.isArray(plan)||plan.length!==value.lineages.length||
                (selectedEndpointMode&&plan.some((item,index)=>
                    item.endpoint!==requestedEndpoints[index]))||
                value.lineages.length<1||value.lineages.length>16||
                selectedIds.length!==plan.length||
                selectedIds.some(id=>typeof id!=='string'||!ID.test(id))||
                value.lineages.some(item=>!object(item)||
                    Object.hasOwn(item,'machine_id')||
                    selectedEndpointMode&&!rolloutEndpoint(item.endpoint))||
                selectedIds.some((id,index)=>{
                    const host=snapshot.machines.find(item=>item.id===id);
                    const budget=sidecarBudget(value.lineages[index]);
                    const duplicated=selectedIds.indexOf(id)!==
                        selectedIds.lastIndexOf(id);
                    return !host||(duplicated&&(
                        budget.gpu_count!==1||budget.gpu_mode!=='exclusive'||
                        !host.courier_lineage_slots?.some(item=>
                            item.endpoint===plan[index].endpoint)))||
                        !eligibleLineages(plan[index].endpoint,budget,index)
                            .some(item=>item.id===id);
                }))
                throw Error('Courier same-host GPU collectors need a contiguous approved slot prefix, unique listeners and fixed machine budgets.');
            byMachine=true;
            endpoints=plan.map(item=>item.endpoint);
            selections=value.lineages.map((item,index)=>({
                ...item,machine_id:selectedIds[index],
            }));
        }else {
            ({byMachine,endpoints,selections}=selectDistributedBudgets(snapshot,machine,
                value.lineages,approved.endpoints,'courier_lineage_subset','courier_lineage_endpoint',
                value.worker_machine_ids,16,selection=>{
                    const budget=sidecarBudget(selection);
                    return {budget,eligible:host=>eligibleLineages(host.courier_lineage_endpoint,budget)};
                },allowLocal));
        }
        // Fail before creating any learner/sidecar job or reserving capacity.
        // Otherwise an old remote worker could ignore frozen PPO controls
        // and the operator would only discover the mismatch at native Start.
        const frozenOverrides=config?.parameters?.design_overrides;
        const requiresPpoSettings=!shared&&frozenOverrides&&
            typeof frozenOverrides==='object'&&!Array.isArray(frozenOverrides)&&
            Object.keys(frozenOverrides).some(key=>key.startsWith('training.'));
        if(requiresPpoSettings) {
            if(machine?.courier_remote_ppo_settings!==true)
                throw Error('Courier learner has not advertised authenticated remote PPO settings support. Install the updated training backend and restart its agent.');
            for(const selection of selections) {
                const worker=snapshot.machines.find(item=>item.id===selection.machine_id);
                if(worker?.courier_lineage_remote_ppo_settings!==true)
                    throw Error('Courier remote machine '+selection.machine_id+
                        ' has not advertised PPO settings support. Update its worker backend and restart the agent.');
            }
        }
        const remotePlan=approved.plan?.filter(item=>endpoints.includes(item.endpoint));
        const shards=remotePlan?.map(item=>item.maxShards);
        const ancestorId=value.learner.continuation_of_job_id??null;
        const ancestor=ancestorId===null?null:snapshot.jobs.find(item=>item.id===ancestorId);
        if(ancestorId!==null&&(!UUID.test(String(ancestorId))||
            !checkpointContinuationComplete(ancestor)||
            !ancestor.capacity_released_at||
            ancestor.assigned_machine_id!==machine?.id))
            throw Error('Courier distributed continuation requires a completed, released checkpoint on the original learner host.');
        const count=endpoints?.length;
        const population=config?.parameters?.workers;
        if(!config||config.parameters.remote_lineages!==true||
            !Number.isSafeInteger(count)||count<1||count>16||
            (shared?(population!==undefined&&population!==1)||
                !machine.courier_lineage_subset||!(machine.courier_shared_policy_maps>=count)||
                (learnerBudget.gpu_count!==0&&(learnerBudget.gpu_count!==1||
                    learnerBudget.gpu_mode!=='exclusive'))
                :!Number.isSafeInteger(population)||population<2||population>64||count>=population)||
            value.lineages.length!==count||
            !Array.isArray(shards)||shards.length!==count||
            !SHA256.test(String(machine.courier_remote_key_fingerprint||''))||
            machine.status!=='connected'||!machine.local_executor_enabled||
            !machine.native_preflight_passed||
            !machine.installed_projects?.includes('courier'))
            throw Error('Choose approved Courier workers within the selected training mode and capacity.');
        const sidecarProject=snapshot.projects.find(project=>project.id==='courier_lineage');
        if(sidecarProject?.adapter!=='unconfigured')
            throw Error('Courier internal execution role is unavailable; verify the Hub project registry.');
        const next=copy(this.state);
        const learner=this.queueIn(next,value.learner,
            shared?{remote_lineage_plan:remotePlan,
                shared_policy_cpus:selections.map(selection=>sidecarBudget(selection).cpus)}
                :byMachine?{remote_lineage_plan:remotePlan}:undefined);
        if(learner.status!=='waiting_adapter')
            throw Error('The learner predecessor must be released before distributed reservation.');
        learner.distributed_courier_managed=true;
        const learnerLease=this.claimJobIn(next,learner,machine.id,machine);
        const workers=[],leases=[learnerLease],used=new Set([machine.id]);
        let localUsed=false;
        const first=courierFirstSlot(learner,count);
        for(let index=0;index<count;index++) {
            const selection=selections[index];
            const budget=sidecarBudget(selection);
            const hosts=eligibleLineages(endpoints[index],budget,first+index);
            const local=hosts.length===1&&hosts[0].id===machine.id;
            const sharedGpuHost=shared&&fixedSlotSelection&&
                budget.gpu_count===1&&budget.gpu_mode==='exclusive'&&
                hosts[0]?.courier_lineage_slots?.some(item=>
                    item.endpoint===endpoints[index]);
            if(hosts.length!==1||
                (used.has(hosts[0].id)&&
                    !(local&&allowLocal&&(!localUsed||sharedGpuHost))&&
                    !(!local&&sharedGpuHost))||
                (byMachine&&hosts[0].id!==selection.machine_id))
                throw Error('Courier endpoint needs an independently leased machine or an approved unique GPU/slot listener.');
            const host=hosts[0];
            if(local)localUsed=true;
            used.add(host.id);
            const timestamp=now();
            const listener=host.courier_lineage_slots?.find(item=>
                item.endpoint===endpoints[index]);
            const nativeSlot=listener?.slot??first+index;
            const workerConfig={
                id:crypto.randomUUID(),project_id:'courier_lineage',
                name:'Courier '+(shared?'collector ':'lineage ')+(first+index)+' for '+learner.id.slice(-8),
                parameters:{learner_job_id:learner.id,slot:first+index,
                    ...(nativeSlot!==first+index?{listener_slot:nativeSlot}:{}),
                    ...(shared?{shared_policy:true}:{})},
                revision:1,created_at:timestamp,updated_at:timestamp,
            };
            next.configurations.push(workerConfig);
            const worker=this.queueIn(next,{
                configuration_id:workerConfig.id,expected_revision:1,resources:budget,
            });
            worker.release_on_terminal=true;
            const lease=this.claimJobIn(next,worker,host.id,host);
            workers.push(worker);leases.push(lease);
        }
        this.commit(next);
        return {learner:copy(learner),lineages:workers.map(copy),
            leases:leases.map(lease=>({...copy(lease),receipt_fresh:false})),
            starts_authorized:0,
            note:'All Hub machine leases are reserved. Start permission still requires fresh native ownership and explicit group authorization.'};
    }

    // Authorize all separately leased Courier remote services in one durable
    // transition. The existing distributed-launch reconciliation waits for
    // their authenticated running receipts before starting the learner.
    authorizeCourierLineages(value,sourcePlanId=null) {
        if(sourcePlanId!==null&&!UUID.test(String(sourcePlanId)))
            throw Error('Invalid frozen Courier group Start approval.');
        const pending=sourcePlanId===null?null:
            (this.state.distributed_group_plans||[]).find(plan=>
                plan.id===sourcePlanId&&plan.kind==='courier'&&plan.status==='pending');
        if(sourcePlanId!==null&&!pending)
            throw Error('Courier future Start approval is no longer active.');
        if(sourcePlanId===null&&(this.state.distributed_group_plans||[])
            .some(plan=>plan.kind==='courier'&&
                ['pending','needs_review'].includes(plan.status)&&
                plan.learner_job_id===value?.learner_job_id))
            throw Error('Cancel the scheduled Courier approval before manually starting its remote sidecars.');
        if(!object(value)||value.confirm_start!==true||
            value.confirm_learner_start!==true||
            !UUID.test(String(value.learner_job_id||''))||
            !Array.isArray(value.expected_lineage_job_ids)||
            !value.expected_lineage_job_ids.length||
            value.expected_lineage_job_ids.length>16||
            value.expected_lineage_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_lineage_job_ids).size!==value.expected_lineage_job_ids.length||
            Object.keys(value).some(key=>![
                'learner_job_id','expected_lineage_job_ids',
                'confirm_start','confirm_learner_start',
                'resume_after_restart','confirm_restart_rearm'].includes(key))||
            (value.resume_after_restart===true
                ?value.confirm_restart_rearm!==true
                :value.confirm_restart_rearm!==undefined)||
            (pending&&pending.resume_after_restart!==Boolean(value.resume_after_restart)))
            throw Error('Confirm exact Courier workers, learner Start and any preapproved restart rearm.');
        const snapshot=this.snapshot();
        const learner=snapshot.jobs.find(item=>item.id===value.learner_job_id);
        const host=snapshot.machines.find(item=>item.id===learner?.assigned_machine_id);
        const {endpoints,shards}=courierPlanFor(learner,host);
        if(!learner||learner.project_id!=='courier'||
            learner.distributed_courier_managed!==true||
            learner.frozen_parameters?.remote_lineages!==true||
            learner.status!=='waiting_adapter'||learner.dispatch_id||
            learner.distributed_abort_requested_at||
            !Array.isArray(endpoints)||endpoints.length!==value.expected_lineage_job_ids.length||
            !learner.lease_id||predecessorBlock(snapshot,learner))
            throw Error('Only an unstarted, reserved Courier distributed learner may authorize its remote lineages.');
        const owned=snapshot.reservations.find(lease=>
            lease.id===learner.lease_id&&lease.job_id===learner.id&&
            lease.project_id==='courier'&&
            lease.machine_id===learner.assigned_machine_id&&
            lease.status==='acknowledged'&&lease.receipt_fresh===true&&
            lease.issued_by==='experiment-hub');
        if(!owned||!host||host.status!=='connected'||
            !host.native_preflight_passed||
            nativeResourceBlock(learner,owned)||
            gpuStartBlock(learner,owned,host))
            throw Error('The Courier learner needs a fresh CPU/RAM/GPU native resource claim.');
        const expected=new Set(value.expected_lineage_job_ids);
        const workers=snapshot.jobs.filter(item=>
            item.project_id==='courier_lineage'&&
            item.frozen_parameters?.learner_job_id===learner.id&&
            item.status!=='cancelled');
        if(workers.length!==expected.size||workers.some(item=>!expected.has(item.id)))
            throw Error('Courier remote lineage membership changed before group authorization.');
        if(pending&&(pending.learner_job_id!==learner.id||
            pending.collector_job_ids.length!==workers.length||
            workers.some(worker=>{
                const pinned=pending.frozen_members.find(item=>item.job_id===worker.id);
                return !pinned||pinned.lease_id!==worker.lease_id||
                    pinned.machine_id!==worker.assigned_machine_id||
                    pinned.slot!==worker.frozen_parameters?.slot||
                    (pinned.listener_slot??pinned.slot)!==
                        (worker.frozen_parameters?.listener_slot??worker.frozen_parameters?.slot);
            })||
            pending.frozen_members[0]?.lease_id!==learner.lease_id||
            pending.frozen_members[0]?.machine_id!==learner.assigned_machine_id||
            pending.key_fingerprint!==host.courier_remote_key_fingerprint||
            JSON.stringify(pending.learner_endpoints)!==
                JSON.stringify(endpoints)||
            JSON.stringify(pending.learner_shards)!==
                JSON.stringify(shards)))
            throw Error('Original scheduled Courier leases or endpoint identities changed before native Start.');
        if(!courierGroupMachinesValid(snapshot,learner,workers))
            throw Error('Courier group may reuse GPU machines only with distinct native slot listeners and leases.');
        const owners={},dispatches={};
        for(const worker of workers) {
            const readiness=nativeStartReadiness(snapshot,worker);
            if(!readiness.eligible)
                throw Error('Courier remote lineage '+worker.id+' cannot Start: '+readiness.reason);
            const machine=snapshot.machines.find(item=>item.id===worker.assigned_machine_id);
            const owner=snapshot.reservations.find(lease=>
                lease.id===worker.lease_id&&lease.job_id===worker.id&&
                lease.machine_id===worker.assigned_machine_id&&
                lease.project_id==='courier_lineage'&&
                lease.status==='acknowledged'&&lease.receipt_fresh===true&&
                lease.issued_by==='experiment-hub');
            if(!owner||nativeResourceBlock(worker,owner)||
                gpuStartBlock(worker,owner,machine))
                throw Error('Courier remote lineage lost its frozen native machine lease.');
            const report=this.agentReports.get(machine.id);
            if(!UUID.test(String(report?.instance_id||'')))
                throw Error('Every Courier remote worker needs an identified native agent.');
            owners[machine.id]=report.instance_id;
        }
        const learnerAgent=this.agentReports.get(host.id);
        if(!UUID.test(String(learnerAgent?.instance_id||'')))
            throw Error('Courier learner requires a live, identified native agent.');
        owners[host.id]=learnerAgent.instance_id;
        const next=copy(this.state),started=now();
        for(const worker of workers) {
            const selected=next.jobs.find(item=>item.id===worker.id);
            selected.status='start_requested';
            selected.dispatch_id=crypto.randomUUID();
            selected.start_requested_at=started;
            selected.start_first_offered_at=null;
            selected.status_reason='Hub-approved Courier remote lineage Start; awaiting machine-local enforcement.';
            dispatches[worker.id]=selected.dispatch_id;
        }
        const plans=next.distributed_launch_plans||[];
        if(plans.some(item=>item.learner_job_id===learner.id&&item.status==='pending'))
            throw Error('An approved Courier learner launch is already pending.');
        if(plans.length>=64) {
            const old=plans.findIndex(item=>item.status!=='pending');
            if(old<0)throw Error('Resolve pending distributed Start approvals before another group.');
            plans.splice(old,1);
        }
        const approved=Date.now();
        plans.push({
            id:crypto.randomUUID(),kind:'courier',
            learner_job_id:learner.id,
            learner_machine_id:learner.assigned_machine_id,
            learner_lease_id:learner.lease_id,
            collector_dispatches:dispatches,
            collector_owners:workers.map(worker=>{
                const machine=snapshot.machines.find(item=>item.id===worker.assigned_machine_id);
                return {job_id:worker.id,dispatch_id:dispatches[worker.id],
                    machine_id:machine.id,lease_id:worker.lease_id,
                    endpoint:courierWorkerListener(machine,worker)?.endpoint,
                    key_fingerprint:machine.courier_lineage_key_fingerprint,
                    max_shards:courierWorkerListener(machine,worker)?.max_shards,
                    slot:worker.frozen_parameters.slot,
                    listener_slot:worker.frozen_parameters.listener_slot??worker.frozen_parameters.slot};
            }),
            key_fingerprint:host.courier_remote_key_fingerprint,
            learner_endpoints:endpoints.slice(),
            learner_shards:shards.slice(),
            agent_instances:owners,
            resume_after_restart:value.resume_after_restart===true,
            recovery_pending:false,status:'pending',
            reason:'Awaiting all verified remote PPO native owners before learner Start.',
            approved_at:new Date(approved).toISOString(),
            expires_at:new Date(approved+DISTRIBUTED_LAUNCH_TTL_MS).toISOString(),
        });
        next.distributed_launch_plans=plans;
        next.jobs.find(item=>item.id===learner.id).release_on_terminal=true;
        if(pending) {
            const resolved=next.distributed_group_plans.find(plan=>plan.id===pending.id);
            resolved.status='authorized';
            resolved.reason='Original Courier sidecar Starts and one-use learner gate committed atomically.';
            resolved.resolved_at=started;
        }
        this.commit(next);
        return {learner_job_id:learner.id,
            lineage_job_ids:workers.map(item=>item.id),
            starts_authorized:workers.length,learner_start_pending:true};
    }

    // The bulk independent-trial and sequence creation UI is currently
    // hidden because its usefulness is uncertain. These bulk features may
    // be removed in the future; retain existing job and dependency handling.
    // Independent jobs may be chained across non-Bees projects. These
    // dependencies do not imply checkpoint inheritance, machine affinity,
    // shared experiments, or evaluation success.
    queueSequence(value) {
        return this.queueIndependentJobs(value,true);
    }
    queueTrials(value) {
        if(!object(value)||Object.keys(value).some(key=>!['confirm_queue','stages'].includes(key)))
            throw Error('Independent trials accept saved stages and queue confirmation only.');
        return this.queueIndependentJobs(value,false);
    }
    queueIndependentJobs(value,ordered) {
        if(!object(value)||value.confirm_queue!==true||
            !Array.isArray(value.stages)||value.stages.length<2||
            value.stages.length>16||
            (value.after_job_id!=null&&(!ordered||!UUID.test(String(value.after_job_id)))))
            throw Error(ordered?'Explicitly confirm 2–16 independent sequential jobs.':
                'Explicitly confirm 2–16 independent trials without a predecessor.');
        const next=copy(this.state),jobs=[];
        let predecessor=value.after_job_id??null;
        const batchId=ordered?null:crypto.randomUUID();
        for(const stage of value.stages) {
            if(!object(stage)||Object.keys(stage).some(key=>
                !['configuration_id','expected_revision','resources'].includes(key)))
                throw Error('Each job must select a saved configuration and resources.');
            const job=this.queueIn(next,{
                ...stage,...(predecessor?{after_job_id:predecessor}:{})
            });
            if(batchId)job.trial_batch={id:batchId,index:jobs.length+1,size:value.stages.length};
            jobs.push(copy(job));
            if(ordered)predecessor=job.id;
        }
        this.commit(next);
        return {jobs,executable:false,...(batchId?{trial_batch_id:batchId}:{}),
            note:'Independent jobs frozen together; native Start needs explicit authorization or a qualified armed automation session.'};
    }
    // Rank independent completed candidates only on identical frozen
    // benchmark definitions and trial counts. Never use training metrics.
    rankCandidates(value) {
        const ids=value?.candidate_job_ids;
        if(!Array.isArray(ids)||ids.length<2||ids.length>16||
            ids.some(id=>typeof id!=='string'||!UUID.test(id))||
            new Set(ids).size!==ids.length)
            throw Error('Select 2–16 distinct candidate job IDs.');
        const jobs=ids.map(id=>this.state.jobs.find(job=>job.id===id));
        if(jobs.some(job=>!job))throw Error('Candidate job is missing.');
        if(!independentCandidateLineages(this.state,jobs))
            throw Error('Compare independent checkpoint lineages, not repeated stages from one model.');
        const compared=jobs.map(job=>{
            const lease=this.state.reservations.find(l=>l.id===job.lease_id&&
                l.job_id===job.id&&l.machine_id===job.assigned_machine_id&&
                l.project_id===job.project_id&&l.issued_by==='experiment-hub'&&
                l.status==='released'&&l.released_at);
            if(!lease||!job.capacity_released_at)
                throw Error('Every candidate must have released its verified native capacity.');
            if(this.evaluationHistory.hasReceiptConflict(job))
                throw Error('Independent evaluation receipts conflict for candidate '+
                    job.id+'; resolve the durable archive integrity warning before selecting or promoting a model.');
            return comparableCandidate(job);
        });
        const first=compared[0];
        if(compared.some(c=>c.project_id!==first.project_id||
            c.policy_signature!==first.policy_signature||
            c.comparison_signature!==first.comparison_signature))
            throw Error('Candidate benchmarks must match their monitoring/stopping mode, suites, runtime fingerprints, thresholds and trial counts.');
        const ranked=compared.sort((a,b)=>b.score-a.score||
            a.job_id.localeCompare(b.job_id)).map(({policy_signature,comparison_signature,...item})=>item);
        return {project_id:first.project_id,
            ranking_rule:'equal-weight mean success rate across matching independent suites',
            winner_job_id:ranked[0].job_id,ranked};
    }
    // Choose a trained candidate, but start nothing. The chosen model is
    // cryptographically pinned again at native launch on the original host.
    queueBestCandidate(value) {
        if(!object(value)||value.confirm_queue!==true||
            !UUID.test(String(value.expected_winner_job_id||'')))
            throw Error('Confirm the exact expected winner before queuing continuation.');
        const decision=this.rankCandidates(value);
        if(decision.winner_job_id!==value.expected_winner_job_id)
            throw Error('Candidate results changed; review the ranking before promotion.');
        const next=copy(this.state);
        const plan=value.selection_plan_id==null?null:
            (next.candidate_selections||[]).find(p=>p.id===value.selection_plan_id);
        if(value.selection_plan_id==null&&
            (next.candidate_selections||[]).some(p=>
                ['waiting','needs_review'].includes(p.status)&&
                p.candidate_job_ids.some(id=>value.candidate_job_ids.includes(id))))
            throw Error('Resolve or cancel the existing candidate selection before promoting the same candidate.');
        if(value.selection_plan_id!=null&&
            (!plan||(plan.status!=='waiting'&&
                !(plan.status==='needs_review'&&value.confirm_review===true))||
             JSON.stringify(plan.candidate_job_ids)!==
                JSON.stringify(value.candidate_job_ids)||
             plan.configuration_id!==value.configuration_id||
             plan.expected_revision!==value.expected_revision||
             Boolean(plan.reuse_wan_group)!==Boolean(value.reuse_wan_group)||
             Boolean(plan.inherit_winner_optimizer)!==Boolean(value.inherit_winner_optimizer)||
             JSON.stringify(plan.resources)!==JSON.stringify(value.resources)))
            throw Error('Candidate selection plan changed or was already fulfilled.');
        const parent=next.jobs.find(j=>j.id===decision.winner_job_id);
        const overrides=beesWinnerOptimizer(parent,value);
        let job,group=null;
        if(parent.project_id==='bees_native'&&parent.frozen_parameters?.wan_actors>0) {
            const snapshot=this.snapshot();
            const layout=beesCandidateWanRequest(snapshot,parent,value);
            if(!layout.released)
                throw Error('Release all original Bees WAN actor capacity before promoting the winning learner.');
            group=this.queueBeesDistributedGroupIn(next,layout.request,snapshot,overrides);
            job=group.jobs[0];
        }else {
            if(value.reuse_wan_group===true)
                throw Error('The winning candidate is not a distributed Bees WAN learner.');
            job=this.queueIn(next,{
                configuration_id:value.configuration_id,
                expected_revision:value.expected_revision,
                resources:value.resources,
                continuation_of_job_id:parent.id,
            },overrides);
        }
        job.expected_parent_model_sha256=parent.checkpoint_model_sha256;
        job.candidate_selection={
            candidate_job_ids:value.candidate_job_ids.slice(),
            winner_job_id:parent.id,
            checkpoint_sha256:parent.checkpoint_model_sha256,
            score:decision.ranked[0].score,
            ...(overrides?{inherited_winner_optimizer:true}:{}),
            selected_at:now(),
            ...(plan?{selection_plan_id:plan.id}:{}),
        };
        if(plan) {
            plan.status='queued';
            delete plan.error;
            plan.winner_job_id=parent.id;
            plan.promoted_job_id=job.id;
            if(group)plan.promoted_bundle_id=group.bundleId;
            plan.resolved_at=job.candidate_selection.selected_at;
            plan.scores=decision.ranked.map(item=>({
                job_id:item.job_id,score:item.score,
            }));
        }
        this.commit(next);
        return {job:copy(job),selection:decision,
            ...(group?{bundle_id:group.bundleId,members:group.jobs.map(copy),
                leases:group.leases.map(lease=>({...copy(lease),receipt_fresh:false}))}:{})};
    }
    // A reusable winner selection is armed before experiments finish.
    // Its result and the selected continuation commit together, never
    // in two separate writes that could orphan the winner after restart.
    queueCandidateSelection(value) {
        if(!object(value)||value.confirm_queue!==true)
            throw Error('Explicitly confirm the candidate selection plan.');
        const ids=value.candidate_job_ids;
        if(!Array.isArray(ids)||ids.length<2||ids.length>16||
            ids.some(id=>!UUID.test(String(id||'')))||
            new Set(ids).size!==ids.length)
            throw Error('Select 2–16 distinct candidate jobs.');
        const jobs=ids.map(id=>this.state.jobs.find(j=>j.id===id));
        if(jobs.some(j=>!j)||!['courier','tinybrains','bees_native'].includes(jobs[0].project_id)||
            jobs.some(j=>j.project_id!==jobs[0].project_id||
                !activeEvaluation(j)||
                !['waiting_adapter','waiting_predecessor','start_requested',
                    'launch_requested','running','stop_requested','finished','stopped'].includes(j.status)))
            throw Error('Candidate jobs must belong to one supported project and have independent evaluations.');
        const policies=jobs.map(candidateEvaluationPolicy);
        if(!independentCandidateLineages(this.state,jobs)||
            new Set(policies.map(item=>item.signature)).size!==1)
            throw Error('Candidate models need independent lineages or verified checkpoint forks, and matching frozen evaluation policies.');
        const suiteDigests=new Map();
        for(const [index,job] of jobs.entries()) {
            for(const rule of evaluationRules(policies[index].policy)) {
                const digest=rule.suite_sha256||job.evaluation_suite_definitions?.[rule.suite_id];
                if(!digest)continue;
                const previous=suiteDigests.get(rule.suite_id);
                if(previous&&previous!==digest)
                    throw Error('Candidate jobs have different suite definitions for '+rule.suite_id+'.');
                suiteDigests.set(rule.suite_id,digest);
            }
        }
        if(jobs.some(j=>this.state.jobs.some(child=>child.status!=='cancelled'&&
            (child.continuation_of_job_id===j.id||child.after_job_id===j.id))&&
            !(j.status==='finished'&&j.capacity_released_at&&
              j.checkpoint_ready_verified===true&&
              SHA256.test(String(j.checkpoint_model_sha256||'')))))
            throw Error('A candidate already has a queued successor.');
        const selected=this.state.configurations.find(c=>c.id===value.configuration_id&&
            c.revision===value.expected_revision&&c.project_id===jobs[0].project_id);
        if(!selected||selected.active===false)throw Error('Select an active saved continuation configuration in the same project.');
        if(jobs[0].project_id==='tinybrains'&&
            (Object.hasOwn(selected.parameters,'import_checkpoint')||
                Object.hasOwn(selected.parameters,'import_checkpoint_sha256')))
            throw Error('Candidate winner continuation needs a TinyBrains configuration without an external checkpoint import.');
        const reuseWan=jobs[0].project_id==='bees_native'&&jobs.some(j=>j.frozen_parameters?.wan_actors>0);
        if(Boolean(value.reuse_wan_group)!==Boolean(reuseWan))
            throw Error('Explicitly confirm reuse of the original WAN actor group for a distributed Bees continuation.');
        if(jobs[0].project_id==='bees_native') {
            for(const candidate of jobs) {
                const budget=resourceRequest(value.resources);
                const parameters=resolveBeesResources(
                    {...beesDesignParameters(selected.parameters),...beesWinnerOptimizer(candidate,value),
                        ...(reuseWan?{wan_actors:candidate.frozen_parameters.wan_actors}: {})},budget,
                    this.state.jobs,candidate.assigned_machine_id);
                validateBeesNativeDefinition('bees_native',parameters,budget);
                validateBeesContinuation(candidate,parameters,this.snapshot().machines);
                if(reuseWan) {
                    if(!(candidate.frozen_parameters.wan_actors>0))
                        throw Error('WAN winner continuation requires all candidates to have an original remote actor group.');
                    beesCandidateWanRequest(this.state,candidate,value);
                }
            }
        }else {
            if(value.inherit_winner_optimizer===true)
                throw Error('Winner optimizer inheritance is only supported for Bees Unity.');
            const pin=jobs[0].project_id==='courier'?'config_sha256':'profile_sha256';
            if(!SHA256.test(String(selected.parameters?.[pin]||''))||
                jobs.some(j=>j.frozen_parameters?.[pin]!==selected.parameters[pin]))
                throw Error('Every candidate must be compatible with the same approved continuation environment.');
        }
        const resources=resourceRequest(value.resources);
        const next=copy(this.state),plans=next.candidate_selections||[];
        // The winner job retains its own decision and the contender jobs
        // retain their receipts. Prune only concluded plan metadata so a
        // long-running experiment queue never fills with old decisions.
        if(plans.length>=64) {
            const archived=plans.findIndex(p=>
                ['queued','cancelled'].includes(p.status));
            if(archived<0)
                throw Error('Too many unresolved candidate selection plans.');
            plans.splice(archived,1);
        }
        if(plans.some(p=>['waiting','needs_review'].includes(p.status)&&
            p.candidate_job_ids.some(id=>ids.includes(id))))
            throw Error('One candidate already belongs to another unresolved selection.');
        const plan={id:crypto.randomUUID(),project_id:jobs[0].project_id,
            candidate_job_ids:ids.slice(),
            configuration_id:selected.id,expected_revision:selected.revision,
            resources,status:'waiting',created_at:now(),
            ...(reuseWan?{reuse_wan_group:true}:{}),
            ...(value.inherit_winner_optimizer===true?{inherit_winner_optimizer:true}:{})};
        plans.push(plan);
        next.candidate_selections=plans;
        this.commit(next);
        return copy(plan);
    }
    cancelCandidateSelection(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.selection_id||'')))
            throw Error('Explicitly confirm the candidate selection to cancel.');
        const next=copy(this.state);
        const plan=(next.candidate_selections||[])
            .find(item=>item.id===value.selection_id);
        if(!plan||!['waiting','needs_review'].includes(plan.status))
            throw Error('Only an unresolved candidate selection can be cancelled.');
        plan.status='cancelled';
        plan.cancelled_at=now();
        this.commit(next);
        return copy(plan);
    }
    // The bulk pipeline UI is currently hidden because its usefulness is
    // uncertain and may be removed in the future. Ordinary single-job
    // checkpoint continuation remains supported independently.
    // One durable write for the full linear checkpoint-continuation
    // pipeline: either all stages have validated lineage, or none do.
    queuePipeline(value) {
        if(!object(value)||value.confirm_queue!==true||
            !Array.isArray(value.stages)||value.stages.length<2||
            value.stages.length>16)
            throw Error('Explicitly confirm a 2–16-stage pipeline.');
        const next=copy(this.state),jobs=[];
        let predecessor=value.continuation_of_job_id??null;
        for(const stage of value.stages) {
            if(!object(stage)||Object.keys(stage).some(key=>
                !['configuration_id','expected_revision','resources','continuation_mode'].includes(key)))
                throw Error('Each pipeline stage must select one saved configuration and resource request.');
            const job=this.queueIn(next,{
                ...stage,continuation_of_job_id:predecessor,
            });
            if(!['tinybrains','courier','bees_native'].includes(job.project_id))
                throw Error('Checkpoint pipelines require a compatible checkpoint-capable adapter.');
            jobs.push(copy(job));
            predecessor=job.id;
        }
        this.commit(next);
        return {jobs,executable:false,
            note:'Frozen pipeline only; native execution remains subject to separate authorization.'};
    }
    queueIn(next,value,placementParameters,internalBeesRollout=false,
        internalBeesGroup=false) {
        if (!object(value) || typeof value.configuration_id !== 'string')
            throw Error('Select a saved configuration to queue.');
        const selected = queueSelection(next,value);
        if (!selected) throw Error('Saved configuration not found.');
        const project=next.projects.find(p=>p.id===selected.project_id);
        if(!project)throw Error('Unknown project.');
        if(project.id==='ants')
            throw Error('Ants-v2 Hub integration is retired.');
        if (project.adapter === 'bees')
            throw Error('Bees jobs use the existing validated Bees experiment queue.');
        if (project.adapter !== 'unconfigured')
            throw Error('Unknown execution adapter; refusing to schedule.');
        if (value.expected_revision !== selected.revision)
            throw Error('Draft changed since selection; reload before queueing.');
        // Freeze the exact input and resources. No executable, shell snippet,
        // directory, or process arguments can be supplied in the job request.
        const frozen = project.id==='tinybrains'
            ?tinyBrainsDesignParameters(selected.parameters):project.id==='bees_native'
                ?beesDesignParameters(selected.parameters):config(selected.parameters);
        if(project.id==='bees_native') {
            frozen.evaluation_seed??=42;
            // Only the confirmed candidate-promotion path supplies winner
            // overrides. Validate the actual frozen inputs below.
            if(placementParameters!==undefined)Object.assign(frozen,copy(placementParameters));
        }
        // New TinyBrains jobs must freeze the complete map/player-count stage.
        // Older saved designs omitted it and silently inherited basic-tiny-2p
        // from their checkpoints, even when the run was labeled Full Maps.
        // The operator can still explicitly select a narrower stage.
        if(project.id==='tinybrains'&&!Object.hasOwn(frozen,'training_stage'))
            frozen.training_stage='full_multiplayer';
        requireCourierTrainingPin(project.id,frozen);
        const resources = resourceRequest(value.resources);
        if(project.id==='bees_native'&&value.use_current_bees_runtime===true) {
            // Explicit local continuation of a WAN checkpoint. Rebind only
            // immutable execution pins, never optimizer or curriculum settings.
            const parent=next.jobs.find(job=>job.id===value.continuation_of_job_id);
            if(internalBeesGroup||frozen.wan_actors>0||parent?.project_id!=='bees_native'||
                !(parent.frozen_parameters?.wan_actors>0)||
                !checkpointContinuationComplete(parent)||!parent.capacity_released_at)
                throw Error('Select a released, verified Bees WAN checkpoint to resume locally.');
            const owner=this.snapshot().machines.find(machine=>machine.id===parent.assigned_machine_id);
            const entry=owner?.design_catalog?.bees_native;
            if(owner?.status!=='connected')
                throw Error('Reconnect the original Bees learner '+parent.assigned_machine_id+' before resuming locally.');
            if(entry?.wan_to_local_continuation!==true||
                (entry.activation_status&&entry.activation_status!=='active'))
                throw Error('The installed Bees learner on '+owner.id+' needs a current active runtime. Use Pull & rebuild, then retry the local continuation.');
            if(entry.trainer_sha256!==parent.frozen_parameters.trainer_sha256||
                entry.trainer_sha256!==frozen.trainer_sha256||
                !entry.compatible_opponent_runtimes?.includes(parent.frozen_parameters.runtime_version))
                throw Error('The installed Bees learner is not checkpoint-compatible with the selected Design and predecessor.');
            for(const key of ['worker_sha256','worker_payload_sha256','runtime_version',
                'wan_release_sha256','wan_key_fingerprint']) {
                if(entry[key]===undefined)delete frozen[key];
                else frozen[key]=entry[key];
            }
            if(frozen.local_collectors===undefined||frozen.local_collectors===0)
                frozen.local_collectors=-1;
            if(frozen.inference_device===undefined||
                (resources.gpu_count===2&&frozen.inference_device!=='separate'))
                frozen.inference_device='auto';
        }
        if(project.id==='bees_native') {
            const fresh=!value.continuation_of_job_id&&!value.after_job_id&&
                !value.configuration_id.startsWith('frozen-job:')&&
                placementParameters===undefined&&!internalBeesGroup;
            const resolved=fresh
                ?currentFreshBeesParameters(frozen,resources,selected,this.snapshot().machines,
                    next.jobs,value.machine_id??null)
                :resolveBeesResources(frozen,resources,next.jobs,value.machine_id??null);
            for(const key of ['wan_release_sha256','wan_key_fingerprint'])
                if(!Object.hasOwn(resolved,key))delete frozen[key];
            Object.assign(frozen,resolved);
        }
        validateBeesNativeDefinition(project.id,frozen,resources);
        validateBeesFinalEvaluation(project.id,frozen,selected);
        if(project.id==='bees_native'&&frozen.wan_actors>0&&
            internalBeesGroup!==true)
            throw Error('Bees distributed WAN learners must be queued with their entire reserved actor group in the Bees WAN Design panel.');
        const runName=value.run_name==null||value.run_name===''
            ?null:name(value.run_name,'Run name');
        if(project.id==='tinybrains') {
            if(Object.hasOwn(frozen,'rollout_endpoints'))
                throw Error('Only a reserved rollout group can freeze its approved endpoints.');
        }
        if(project.id==='courier'&&(Object.hasOwn(frozen,'remote_lineage_plan')||
            Object.hasOwn(frozen,'shared_policy_cpus')))
            throw Error('Only a reserved Courier group can freeze its approved endpoint plan.');
        if(project.id!=='bees_native'&&placementParameters!==undefined)
            Object.assign(frozen,copy(placementParameters));
        // Hardware choice belongs to the lease. A saved TinyBrains policy
        // profile without an explicit device works with a CPU-only, one-GPU
        // or multi-GPU lease without requiring a separate profile.
        // Keep the derived choice frozen before the job fingerprint and all
        // existing capability, GPU isolation and continuation checks.
        if(project.id==='tinybrains') {
            const device=tinyBrainsDeviceForLease(frozen,resources);
            if(device!==undefined)frozen.device=device;
        }
        // Telemetry selection is independent from optimizer configuration
        // fingerprints. It never influences a model or continuation lineage.
        const preferred=value.metric_selection??
            project.default_metric_selection??null;
        const selectedMetrics=preferred===null?null:metricSelection(preferred);

        const ancestorId=value.continuation_of_job_id==null
            ?null:value.continuation_of_job_id;
        const continuationMode=value.continuation_mode??'exact';
        if(!['exact','curriculum'].includes(continuationMode)||
            (continuationMode==='curriculum'&&
                (!ancestorId||project.id!=='courier')))
            throw Error('Curriculum continuation currently requires an explicit Courier predecessor and a trusted compatible environment transition.');
        const afterId=value.after_job_id==null?null:value.after_job_id;
        if(afterId!==null&&ancestorId!==null)
            throw Error('A job cannot both depend on an independent predecessor and continue its checkpoint.');
        if(project.id==='courier') {
            const shared=frozen.shared_policy===true;
            if(frozen.shared_policy!==undefined&&typeof frozen.shared_policy!=='boolean'||
                shared&&(frozen.remote_lineages!==true||!placementParameters||
                    (frozen.workers!==undefined&&frozen.workers!==1)))
                throw Error('Reserve shared-policy Courier as one learner with an approved collector group.');
            if(!shared&&frozen.remote_lineages===true&&
                (!Number.isSafeInteger(frozen.workers)||frozen.workers<2||frozen.workers>64))
                throw Error('Distributed Courier requires an explicit, frozen population of at least two PPO lineages.');
        }
        if(project.id==='bees_rollout') {
            const learner=next.jobs.find(j=>j.id===frozen.learner_job_id);
            const fields=['learner_job_id','lineage_root_id','worker_sha256',
                'trainer_sha256','runtime_version','wan_key_fingerprint',
                'worker_payload_sha256','wan_release_sha256','envs','device','slot','auto_envs','actor_processes'];
            const liveAttachment=internalBeesRollout==='live';
            if(internalBeesRollout!==true&&!liveAttachment||
                (frozen.auto_envs!==undefined&&typeof frozen.auto_envs!=='boolean')||
                Object.keys(frozen).some(key=>!fields.includes(key))||
                !UUID.test(String(frozen.learner_job_id||''))||
                !UUID.test(String(frozen.lineage_root_id||''))||
                !Number.isSafeInteger(frozen.slot)||frozen.slot<0||frozen.slot>63||
                !Number.isSafeInteger(frozen.envs)||frozen.envs<1||
                frozen.envs>MAX_NATIVE_REMOTE_ENVS||frozen.envs>resources.cpus||
                !Number.isSafeInteger(frozen.actor_processes??1)||(frozen.actor_processes??1)<1||
                (frozen.actor_processes??1)>Math.min(8,frozen.envs)||
                !['cpu','cuda'].includes(frozen.device)||
                (frozen.device==='cuda'
                    ?resources.gpu_count!==1||resources.gpu_mode!=='exclusive'
                    :resources.gpu_count!==0)||
                !learner||learner.project_id!=='bees_native'||
                (liveAttachment?learner.status!=='running'||!learner.dispatch_id:
                    learner.status!=='waiting_adapter'||Boolean(learner.dispatch_id))||
                !(learner.frozen_parameters?.wan_actors>0)||
                (!liveAttachment&&frozen.slot>=learner.frozen_parameters.wan_actors)||
                frozen.lineage_root_id!==
                    (learner.artifact_lineage_root_id||learner.id)||
                ['wan_release_sha256','trainer_sha256',
                    'runtime_version','wan_key_fingerprint'].some(key=>
                        frozen[key]!==learner.frozen_parameters[key])||
                next.jobs.some(job=>job.project_id==='bees_rollout'&&
                    job.frozen_parameters?.learner_job_id===learner.id&&
                    job.frozen_parameters?.slot===frozen.slot&&
                    (liveAttachment?beesActorOwnsCapacity(job):job.status!=='cancelled'))||
                ancestorId!==null||afterId!==null)
                throw Error('Bees WAN actor must belong to one approved native learner and have an unowned process slot.');
        }
        if(project.id==='courier_lineage') {
            const learner=next.jobs.find(j=>j.id===frozen.learner_job_id);
            const shared=learner?.frozen_parameters?.shared_policy===true;
            if(Object.keys(frozen).some(key=>!['learner_job_id','slot','listener_slot','shared_policy'].includes(key))||
                (shared?frozen.shared_policy!==true:frozen.shared_policy!==undefined)||
                (frozen.listener_slot!==undefined&&
                    (!shared||!Number.isSafeInteger(frozen.listener_slot)||
                        frozen.listener_slot<0||frozen.listener_slot>63))||
                !UUID.test(String(frozen.learner_job_id||''))||
                !Number.isSafeInteger(frozen.slot)||frozen.slot<0||frozen.slot>=64||
                !learner||learner.project_id!=='courier'||
                learner.frozen_parameters?.remote_lineages!==true||
                (shared?frozen.slot>=learner.frozen_parameters.shared_policy_cpus.length||
                    resources.cpus!==learner.frozen_parameters.shared_policy_cpus[frozen.slot]
                    :!Number.isSafeInteger(learner.frozen_parameters?.workers)||
                        frozen.slot>=learner.frozen_parameters.workers)||
                ['finished','stopped','failed','cancelled'].includes(learner.status)||
                (resources.gpu_count!==0&&
                    (resources.gpu_count!==1||resources.gpu_mode!=='exclusive'))||
                ancestorId!==null||afterId!==null)
                throw Error('Courier remote lineage needs a frozen parent, unique slot and separate CPU or exclusive single-GPU lease.');
            if(next.jobs.filter(j=>j.project_id==='courier_lineage'&&
                j.status!=='cancelled'&&
                j.frozen_parameters?.learner_job_id===learner.id&&
                j.frozen_parameters?.slot===frozen.slot).length)
                throw Error('One Courier remote PPO lineage may own each policy slot.');
        }
        if(project.id==='tinybrains_rollout') {
            const learner=next.jobs.find(j=>j.id===frozen.learner_job_id);
            if(Object.keys(frozen).some(key=>!['learner_job_id','threads','listener_slot'].includes(key))||
                (frozen.listener_slot!==undefined&&
                    (!Number.isSafeInteger(frozen.listener_slot)||
                        frozen.listener_slot<0||frozen.listener_slot>7))||
                (frozen.threads!==undefined&&
                    (!Number.isSafeInteger(frozen.threads)||frozen.threads<1||
                        frozen.threads>resources.cpus||frozen.threads>256))||
                !UUID.test(String(frozen.learner_job_id||''))||
                !learner||learner.project_id!=='tinybrains'||
                learner.frozen_parameters?.remote_rollouts!==true||
                ['finished','stopped','failed','cancelled'].includes(learner.status)||
                (resources.gpu_count!==0&&
                    (resources.gpu_count!==1||!['exclusive','shared'].includes(resources.gpu_mode)))||
                ancestorId!==null||afterId!==null)
                throw Error('Remote collector requires an active or queued distributed TinyBrains learner, CPU-only or one approved GPU, and no separate predecessor.');
            if(next.jobs.filter(j=>j.project_id==='tinybrains_rollout'&&
                j.status!=='cancelled'&&
                j.frozen_parameters?.learner_job_id===learner.id).length>=8)
                throw Error('Only eight separately leased remote collectors may join a TinyBrains learner.');
        }
        if(ancestorId!==null&&project.id==='tinybrains'&&
            (Object.hasOwn(frozen,'import_checkpoint')||
                Object.hasOwn(frozen,'import_checkpoint_sha256')))
            throw Error('TinyBrains checkpoint imports initialize a new lineage only. Select a continuation configuration without import_checkpoint.');
        let parent=null,dependency=null,waitingPredecessor=false;
        let dependencyReady=false;
        if(ancestorId!==null) {
            if(!['tinybrains','courier','bees_native'].includes(project.id))
                throw Error('Checkpoint continuation requires an installed checkpoint-capable adapter.');
            if(typeof ancestorId!=='string'||!UUID.test(ancestorId))
                throw Error('Select a valid predecessor job for continuation.');
            parent=next.jobs.find(j=>j.id===ancestorId);
            if(parent?.distributed_abort_requested_at)
                throw Error('Cannot continue an abandoned distributed learner.');
            const pinnedRoot=parent?.artifact_lineage_root_id||parent?.id;
            const futureStage=['waiting_adapter','waiting_predecessor'].includes(parent?.status);
            if(!parent||parent.project_id!==project.id||
                !UUID.test(String(pinnedRoot||''))||
                !(parent.dispatch_id&&parent.assigned_machine_id||futureStage))
                throw Error('Continuation requires a dispatched predecessor or an eligible prequeued stage.');
            // Supported adapters can prequeue a bounded, linear sequence.
            // Future stages inherit the original host and artifact root
            // without claiming capacity or launching any process.
            waitingPredecessor=(
                ['start_requested','launch_requested','running'].includes(parent.status)||
                (parent.status==='finished'&&!parent.capacity_released_at)||
                futureStage);
            if(!waitingPredecessor&&
                (!checkpointContinuationComplete(parent)||!parent.capacity_released_at))
                throw Error('Continuation requires a verified resumable checkpoint and released capacity (or an eligible active or prequeued predecessor).');
            // A released, natively verified terminal checkpoint is immutable.
            // Each fork gets its own job/artifact owner; prequeued and active
            // stages retain the original single-successor safety contract.
            const reusableCheckpoint=Boolean(parent.capacity_released_at)&&
                SHA256.test(String(parent.checkpoint_model_sha256||''))&&
                (parent.status==='finished'&&parent.checkpoint_ready_verified===true||
                 parent.project_id==='bees_native'&&checkpointContinuationComplete(parent));
            if(!reusableCheckpoint&&next.jobs.some(j=>
                (j.continuation_of_job_id===parent.id||
                 j.after_job_id===parent.id)&&occupiesSuccessorSlot(j,next.jobs)))
                throw Error('This predecessor already has an active or unresolved successor.');
        }
        if(parent) {
            if(project.id==='bees_native')validateBeesContinuation(parent,frozen,this.snapshot().machines);
            if(project.id==='courier'&&(
                (parent.frozen_parameters?.shared_policy===true)!==(frozen.shared_policy===true)||
                frozen.shared_policy===true&&parent.frozen_parameters?.seed!==frozen.seed))
                throw Error('Courier continuation must preserve the predecessor training mode and shared-policy seed.');
            if(project.id!=='bees_native') {
                const digestField=project.id==='courier'?'config_sha256':'profile_sha256';
                const digest=parent.frozen_parameters?.[digestField];
                if(typeof digest!=='string'||digest!==frozen[digestField])
                    throw Error('Checkpoint continuation requires the same approved configuration digest as the predecessor.');
            }
        }
        if(afterId!==null) {
            if(!UUID.test(String(afterId)))
                throw Error('Select a valid independent predecessor.');
            dependency=next.jobs.find(j=>j.id===afterId);
            if(dependency?.distributed_abort_requested_at)
                throw Error('An abandoned distributed group cannot accept a new dependent job.');
            if(dependency?.project_id==='tinybrains_rollout'||
                dependency?.distributed_rollout_managed===true)
                throw Error('Distributed group services cannot be independent-stage predecessors.');
            const completed=independentSequenceComplete(dependency);
            if(!dependency||['bees','ants'].includes(dependency.project_id)||
                !(['waiting_adapter','waiting_predecessor',
                    'start_requested','launch_requested','running'].includes(
                        dependency.status)||completed)||
                (completed&&
                    (!dependency.dispatch_id||!dependency.execution_updated_at||
                     !dependency.assigned_machine_id)))
                throw Error('Independent dependency needs an eligible non-Bees predecessor.');
            if(next.jobs.some(j=>
                (j.continuation_of_job_id===afterId||
                 j.after_job_id===afterId)&&occupiesSuccessorSlot(j,next.jobs)))
                throw Error('This predecessor already has an active or unresolved successor.');
            waitingPredecessor=!completed||!dependency.capacity_released_at;
            if(!waitingPredecessor) {
                // A dependency selected after its parent was released must
                // still prove terminal lease ownership before freezing an
                // immediately eligible job. Pruned old history fails closed.
                const released=next.reservations.find(l=>
                    l.id===dependency.lease_id&&
                    l.job_id===dependency.id&&
                    l.project_id===dependency.project_id&&
                    l.machine_id===dependency.assigned_machine_id&&
                    l.issued_by==='experiment-hub'&&
                    l.status==='released'&&Boolean(l.released_at));
                if(!released)
                    throw Error('Cannot queue against a completed dependency whose released native lease is no longer verifiable.');
                dependencyReady=true;
            }
        }
         if (next.jobs.filter(j=>['waiting_adapter',
            'waiting_predecessor'].includes(j.status)).length >= 100)
            throw Error('Too many pending jobs; cancel unused jobs first.');
        if (next.jobs.length >= 1000)
            throw Error('Job history limit reached. Export or archive older jobs before queueing more.');
        const jobId=crypto.randomUUID();
        const job = {
            id:jobId,
            project_id:project.id, adapter:project.adapter,
            continuation_of_job_id:parent?.id||null,
            ...(parent?{continuation_mode:continuationMode}:{}),
            ...((parent?.checkpoint_ready_verified===true||
                parent?.checkpoint_stop_verified===true||
                parent?.project_id==='bees_native'&&parent.status==='failed'&&
                    checkpointContinuationComplete(parent))&&
                SHA256.test(String(parent.checkpoint_model_sha256||''))
                ?{expected_parent_model_sha256:parent.checkpoint_model_sha256}:{}),
            after_job_id:dependency?.id||null,
            predecessor_ready_at:dependencyReady?now():null,
            artifact_lineage_root_id:parent
                ?(parent.artifact_lineage_root_id||parent.id):jobId,
            continuation_machine_id:parent
                ?(parent.continuation_machine_id||
                    (parent.dispatch_id?parent.assigned_machine_id:null)):null,
            configuration_id:selected.id,
            configuration_revision:selected.revision,
            configuration_name:selected.name,
            ...(runName?{run_name:runName}:{}),
            configuration_sha256:crypto.createHash('sha256')
                .update(JSON.stringify(frozen)).digest('hex'),
            frozen_parameters:frozen, resources,
            ...(selectedMetrics!==null?{metric_selection:selectedMetrics.slice()}:{}),
            ...(['courier','tinybrains','bees_native'].includes(project.id)
                ?{checkpoint_proof_required:true}:{}),
            ...(selected.evaluation_stop
                ?{evaluation_stop:evaluationPolicy(selected.evaluation_stop)}:{}),
            ...(selected.evaluation_monitor
                ?{evaluation_monitor:monitoringPolicy(selected.evaluation_monitor)}:{}),
            status:waitingPredecessor?'waiting_predecessor':'waiting_adapter',
            status_reason:waitingPredecessor
                ?'Prequeued stage; awaiting successful predecessor completion and capacity release.'
                :'Queued; a separate machine claim and explicit native start authorization are required.',
            created_at:now(), cancelled_at:null,
        };
        next.jobs.push(job);
        return job;
    }
    // The queued sequence overview and bulk cancellation UI are currently
    // hidden because their usefulness is uncertain. They may be removed
    // in the future; retain the existing API and sequence records for now.
    // Cancel only future, never-dispatched jobs in one durable update.
    // The selected predecessor is untouched; its native supervisor remains
    // the sole execution owner.
    cancelFutureJobs(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.after_job_id||'')))
            throw Error('Explicitly confirm the predecessor whose queued successors should be cancelled.');
        const next=copy(this.state);
        let parent=next.jobs.find(j=>j.id===value.after_job_id);
        if(!parent)throw Error('Selected predecessor job not found.');
        const visited=new Set([parent.id]),future=[];
        while(true) {
            const children=next.jobs.filter(j=>j.status!=='cancelled'&&
                (j.after_job_id===parent.id||
                 j.continuation_of_job_id===parent.id));
            if(children.length>1)
                throw Error('Predecessor has several independent checkpoint branches; cancel each queued branch individually.');
            if(!children.length)break;
            const child=children[0];
            if(visited.has(child.id)||future.length>=1000)
                throw Error('Invalid or cyclic queued dependency chain.');
            if(!['waiting_adapter','waiting_predecessor'].includes(
                    child.status)||child.dispatch_id||
                (child.status==='waiting_predecessor'&&child.lease_id))
                throw Error('A downstream job was dispatched or has uncertain state; cancel future jobs only after native review.');
            visited.add(child.id);
            future.push(child);
            parent=child;
        }
        if(!future.length)throw Error('No queued successor jobs to cancel.');
        const cancelledIds=future.map(job=>job.id);
        const expected=value.expected_job_ids;
        if(Object.hasOwn(value,'expected_job_ids')&&
            (!Array.isArray(expected)||expected.length!==cancelledIds.length||
             cancelledIds.some((id,index)=>id!==expected[index])))
            throw Error('The queued successors changed. Review the refreshed sequence before cancelling.');
        if(next.candidate_selections?.some(plan=>
            ['waiting','needs_review'].includes(plan.status)&&
            future.some(job=>plan.candidate_job_ids.includes(job.id))))
            throw Error('Cancel the unresolved candidate selection before cancelling its queued successor.');
        const cancellationTime=now();
        // Descendants first. Reuse existing unstarted lease release and
        // GPU-qualification cancellation, then commit every state together.
        for(const job of future.reverse()) {
            if(job.lease_id) {
                const lease=next.reservations.find(l=>l.id===job.lease_id&&
                    l.job_id===job.id&&
                    ['offered','acknowledged'].includes(l.status));
                if(!lease)
                    throw Error('Queued job lease ownership changed; no cancellation committed.');
                this.releaseIn(next,lease);
            }
            job.status='cancelled';
            job.status_reason='Future queued job cancelled by confirmed operator action.';
            job.cancelled_at=cancellationTime;
        }
        this.commit(next);
        return {cancelled_job_ids:cancelledIds,
            cancelled_count:cancelledIds.length,starts_stopped:0};
    }
    cancelJob(value) {
        if (!object(value) || typeof value.job_id!=='string' ||
            value.confirm_cancel!==true)
            throw Error('Select a queued job and explicitly confirm cancellation.');
        const next=copy(this.state);
        const job=next.jobs.find(j=>j.id===value.job_id);
        if (!job) throw Error('Job not found.');
        if((next.distributed_group_plans||[]).some(plan=>
            ['pending','needs_review'].includes(plan.status)&&
            (plan.learner_job_id===job.id||
             plan.collector_job_ids.includes(job.id))))
            throw Error('Cancel the pending distributed group approval before cancelling an individual native job.');
        if(job.resource_bundle&&(
            job.project_id==='bees_native'&&job.frozen_parameters?.wan_actors>0||
            job.project_id==='bees_rollout'&&
                (next.bundle_start_plans||[]).some(plan=>plan.bundle_id===job.resource_bundle.id&&
                    ['pending','needs_review'].includes(plan.status))))
            throw Error('Cancel the original Bees bundle before launch or cancel its scheduled Start approval first.');
        if (job.status==='cancelled') return copy(job);
        const cancelledAt=now();
        if(job.project_id==='tinybrains'&&job.distributed_rollout_managed===true||
            job.project_id==='courier'&&job.distributed_courier_managed===true) {
            // Sidecars are independent native jobs, not checkpoint children.
            // A started or uncertain owner prevents partial cancellation.
            const workerProject=job.project_id==='courier'
                ?'courier_lineage':'tinybrains_rollout';
            for(const child of next.jobs.filter(candidate=>
                candidate.project_id===workerProject&&
                candidate.frozen_parameters?.learner_job_id===job.id&&
                candidate.status!=='cancelled'))
                this.cancelUnstartedJob(next,child,cancelledAt);
        }
        this.cancelUnstartedJob(next,job,cancelledAt);
        this.commit(next);
        return copy(job);
    }
    // Undo a never-dispatched bundle as one durable transaction. If one
    // member has started or is uncertain, do not release any of the group's
    // claims: the local native owner must first be reconciled explicitly.
    cancelResourceBundle(value) {
        if(!object(value)||value.confirm_cancel!==true||
            !UUID.test(String(value.bundle_id||''))||
            !Array.isArray(value.expected_job_ids)||
            value.expected_job_ids.length<1||value.expected_job_ids.length>65||
            value.expected_job_ids.some(id=>!UUID.test(String(id)))||
            new Set(value.expected_job_ids).size!==value.expected_job_ids.length)
            throw Error('Confirm the exact resource bundle and outstanding member jobs.');
        const next=copy(this.state);
        const members=next.jobs.filter(job=>job.resource_bundle?.id===value.bundle_id);
        if(!members.length||members.length!==members[0].resource_bundle.size||
            members.some((job,index)=>job.resource_bundle.index!==index+1||
                job.resource_bundle.size!==members.length))
            throw Error('Resource bundle member ledger is incomplete or inconsistent.');
        const active=members.filter(job=>job.status!=='cancelled');
        const expected=new Set(value.expected_job_ids);
        if(active.length!==expected.size||
            active.some(job=>!expected.has(job.id)))
            throw Error('Bundle members have changed. Refresh before cancelling.');
        if(active.some(job=>job.dispatch_id||job.status!=='waiting_adapter'))
            throw Error('A bundle member was started or changed state. Reconcile native ownership before cancelling.');
        const at=now();
        for(const job of active)this.cancelUnstartedJob(next,job,at);
        const planned=(next.bundle_start_plans||[]).find(plan=>
            plan.bundle_id===value.bundle_id&&
            ['pending','needs_review'].includes(plan.status));
        if(planned) {
            planned.status='disarmed';
            planned.reason='Operator cancelled the unstarted reserved bundle.';
            planned.resolved_at=at;
        }
        this.commit(next);
        return {bundle_id:value.bundle_id,cancelled_job_ids:active.map(job=>job.id),
            cancelled_count:active.length,starts_stopped:0};
    }
    cancelQueuedTrials(value) {
        if(!object(value)||value.confirm_cancel!==true||!UUID.test(String(value.trial_batch_id||''))||
            !Array.isArray(value.expected_job_ids)||!value.expected_job_ids.length||
            value.expected_job_ids.length>16||value.expected_job_ids.some(id=>!UUID.test(String(id))))
            throw Error('Confirm the trial batch and exact queued jobs to cancel.');
        const next=copy(this.state);
        const jobs=next.jobs.filter(job=>job.trial_batch?.id===value.trial_batch_id&&
            job.status==='waiting_adapter'&&!job.dispatch_id);
        const ids=jobs.map(job=>job.id);
        const expected=new Set(value.expected_job_ids);
        if(ids.length!==expected.size||ids.some(id=>!expected.has(id))||
            expected.size!==value.expected_job_ids.length)
            throw Error('Queued trials changed. Review the batch before cancelling.');
        if(next.candidate_selections?.some(plan=>['waiting','needs_review'].includes(plan.status)&&
            plan.candidate_job_ids.some(id=>expected.has(id))))
            throw Error('Cancel the unresolved candidate selection before cancelling its trials.');
        const cancelledAt=now();
        for(const job of jobs)this.cancelUnstartedJob(next,job,cancelledAt);
        this.commit(next);
        return {cancelled_job_ids:ids,cancelled_count:ids.length,starts_stopped:0};
    }
    cancelUnstartedJob(next,job,cancelledAt) {
        if (job.dispatch_id||!['waiting_adapter','waiting_predecessor'].includes(job.status))
            throw Error('Only unstarted jobs can be cancelled without an execution adapter.');
        if(next.candidate_selections?.some(plan=>
            ['waiting','needs_review'].includes(plan.status)&&
            plan.candidate_job_ids.includes(job.id)))
            throw Error('Cancel the unresolved candidate selection before cancelling its candidate.');
        if(next.jobs.some(j=>
            (j.continuation_of_job_id===job.id||j.after_job_id===job.id)&&
            j.status!=='cancelled'))
            throw Error('Cancel the queued successor stage before cancelling its predecessor.');
        if(job.lease_id) {
            const lease=next.reservations.find(l=>l.id===job.lease_id &&
                l.job_id===job.id && ['offered','acknowledged'].includes(l.status));
            if(!lease)throw Error('Job allocation ledger inconsistent; refusing cancellation.');
            this.releaseIn(next,lease);
            if(beesWanJob(job)) {
                // A cancelled assignment is historical, not an active claim.
                // Preserve its original placement so Duplicate WAN group works.
                job.assigned_machine_id=lease.machine_id;
                job.capacity_released_at=lease.released_at;
            }
        }
        delete job.pending_bees_bundle_start;
        job.status='cancelled';
        job.status_reason='Cancelled before any execution was permitted.';
        job.cancelled_at=cancelledAt;
    }
    plannedJobs() {
        const jobs=this.state.jobs.filter(j=>
            j.status==='waiting_adapter'&&j.project_id!=='ants'&&
            !predecessorBlock(this.state,j));
        const snapshot=this.snapshot();
        // Rehearse the same per-project FIFO interleave and best-fit
        // decisions as allocateJobs, but do not mint leases or mutate state.
        // The separate POST /api/hub/plan remains a general GPU-first
        // what-if optimizer and is not a prediction of the queue pass.
        // Claimed jobs still occupy their position in each project's
        // FIFO queue. Skipping them *before* interleaving would give
        // a project extra priority compared with allocateJobs.
        const ordered=fairPending(jobs);
        const reservations=copy(snapshot.reservations);
        const machines=snapshot.machines.filter(m=>m.status==='connected');
        const draftJobs=copy(snapshot.jobs);
        const proposed=[];
        for(const [index,job] of ordered.entries()) {
            if(job.lease_id)continue;
            const claimCount=reservations.filter(r=>
                ['active','offered','acknowledged'].includes(r.status)).length;
            const chosen=claimCount<100
                ?allocationChoice(machines,reservations,job,null,
                    ordered.slice(index+1),()=>machines,{machines: snapshot.machines,jobs:draftJobs},this.throughputHistory):null;
            if(chosen) {
                reservations.push({
                    machine_id:chosen.machine_id,status:'offered',
                    resources:{...resourceRequest(job.resources),
                        gpus:chosen.suggested_gpus},
                });
                const predicted=draftJobs.find(j=>j.id===job.id);
                if(predicted)predicted.assigned_machine_id=chosen.machine_id;
            }
            proposed.push({id:job.id,project_id:job.project_id,
                configuration_name:job.configuration_name,
                status:job.status,claimed:false,executable:false,
                machine_id:chosen?.machine_id||null,
                machine_name:chosen?.machine_name||null,
                suggested_gpus:chosen?.suggested_gpus||[],
                capacity_fits:Boolean(chosen),online:Boolean(chosen?.online),
                reason:claimCount>=100
                    ?'Hub claim limit reached'
                    :chosen?'Would receive advisory capacity on this agent'
                    :allocationBlockReason(machines,job),
            });
        }
        const claimed=jobs.filter(j=>j.lease_id).map(job=>{
            const lease=snapshot.reservations.find(l=>l.id===job.lease_id &&
                l.job_id===job.id && ['offered','acknowledged'].includes(l.status));
            if(!lease)return {id:job.id,project_id:job.project_id,
                configuration_name:job.configuration_name,claimed:true,
                status:'ledger_inconsistent',executable:false};
            const machine=snapshot.machines.find(m=>m.id===lease.machine_id);
            return {id:job.id,project_id:job.project_id,
                configuration_name:job.configuration_name,
                status:job.status,claimed:true,lease_id:lease.id,
                lease_status:lease.status,receipt_fresh:lease.receipt_fresh,
                machine_id:lease.machine_id,
                machine_name:machine?.name||lease.machine_id,
                online:machine?.status==='connected',capacity_fits:false,
                suggested_gpus:lease.resources.gpus,executable:false,
                reason:'Existing advisory lease, not a new capacity placement'};
        });
        const byId=new Map([...claimed,...proposed].map(j=>[j.id,j]));
        return {jobs:jobs.map(j=>byId.get(j.id)),note:
            'Read-only preview of the fair allocation pass, not a persistent claim, OS isolation or execution permission.'};
    }
    updateMachineBudget(value) {
        if(!object(value)||value.confirm_budget!==true||
            !ID.test(String(value.machine_id||'')))
            throw Error('Explicitly confirm the machine whose Hub budget will change.');
        const cpu=value.cpus,ram=value.ram_mb;
        if(!Number.isSafeInteger(cpu)||cpu<1||cpu>4096||
            !Number.isSafeInteger(ram)||ram<128||ram>100000000)
            throw Error('Hub CPU and RAM budgets must be positive bounded integers.');
        if(this.automation.enabled)
            throw Error('Disarm native queue automation before changing machine budgets.');
        const machine=this.state.machines.find(m=>m.id===value.machine_id);
        if(!machine)throw Error('Machine not registered.');
        if(value.expected_cpus!==machine.cpus||
            value.expected_ram_mb!==machine.ram_mb)
            throw Error('Machine budget changed; refresh the displayed values before saving.');
        const claimed=this.state.reservations.filter(l=>
            l.machine_id===machine.id&&
            ['active','offered','acknowledged'].includes(l.status));
        const claimedCpu=claimed.reduce((total,l)=>total+l.resources.cpus,0);
        const claimedRam=claimed.reduce((total,l)=>total+l.resources.ram_mb,0);
        // Never reduce admission below claims for processes that may already
        // exist. Budgets are bookkeeping, not OS controls and never Stop jobs.
        if(cpu<claimedCpu||ram<claimedRam)
            throw Error('Release or finish existing Hub claims before reducing capacity below their total.');
        if(cpu===machine.cpus&&ram===machine.ram_mb)
            return {machine_id:machine.id,cpus:cpu,ram_mb:ram,
                claimed_cpus:claimedCpu,claimed_ram_mb:claimedRam,changed:false};
        const next=copy(this.state);
        const updated=next.machines.find(m=>m.id===machine.id);
        updated.cpus=cpu;updated.ram_mb=ram;
        updated.budget_updated_at=now();
        this.commit(next);
        return {machine_id:machine.id,cpus:cpu,ram_mb:ram,
            claimed_cpus:claimedCpu,claimed_ram_mb:claimedRam,changed:true};
    }
    addMachine(value) {
        if (!object(value) || !ID.test(String(value.id||''))) throw Error('Use a lowercase machine ID.');
        if (this.state.machines.some(m=>m.id===value.id)) throw Error('Machine already registered.');
        const cpu = Number(value.cpus), ram = Number(value.ram_mb);
        if (!Number.isSafeInteger(cpu) || cpu < 1 || cpu > 4096 ||
            !Number.isSafeInteger(ram) || ram < 128 || ram > 100000000)
            throw Error('Machine CPU and RAM capacity must be positive integers.');
        const gpu=configuredGpus(value.gpus==null?[]:value.gpus);
        const machine = {
            id:value.id, name:name(value.name,'Machine name'),
            // All machines start inactive. An installed agent must prove health
            // before claims can be applied; a manually entered inventory is not authority.
            status:'unverified', cpus:cpu, ram_mb:ram, gpus:copy(gpu),
            created_at:now(), last_seen_at:null,
        };
        const next = copy(this.state);
        next.machines.push(machine);
        this.commit(next);
        return copy(machine);
    }
}
module.exports = {ExperimentHub, writeAtomic};
