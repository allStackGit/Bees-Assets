'use strict';

// Native Hub execution for independent Bees Unity MA-POCA training runs.
// This does not import or impersonate the legacy single-lineage Bees operator.
// Only an enrolled local administrator may install these trusted paths.
const fs=require('node:fs');
const path=require('node:path');
const crypto=require('node:crypto');
const {spawnSync}=require('node:child_process');
const {validateProgress,MAX_PROGRESS_BYTES}=require('./experiment_hub_progress');
const {fields:environmentFields,validateEnvironmentArgs,resolveCurriculum,stripMetricLoggingArgs,stripMetricLoggingCurriculum,curriculumExtends,curriculumNeedsCompression}=require('./experiment_hub_bees_environment');
const trainerSettings=require('./experiment_hub_bees_hyperparameters');
const {SUITES:BEES_FINAL_SUITES,validateDefinition,validateHistoricalOpponents,
    canonicalConditions,casesFor,hasPendingExternalEvaluation}=require('./experiment_hub_bees_evaluation');
const {prepare: prepareImmutableRuntime}=require('./experiment_hub_bees_immutable_runtime');
const {privateKey,brokerPort,localTailnetIPv4}=require('./experiment_hub_bees_wan_identity');
const {unityWorkerTreeSha256,pinnedWorkerRelease}=
    require('./experiment_hub_bees_worker_identity');

const UUID=/^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;
const SHA=/^[0-9a-f]{64}$/;
// Resolved curricula repeat inherited environment arguments across up to 64 stages.
const MAX_NATIVE_JOB_BYTES=4*1024*1024;
const HUB_NATIVE_JOB_PROTOCOL=3;
const MIN_NATIVE_JOB_PROTOCOL=2;
const PCI=/^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/;
const SAFE_PATH=/^[A-Za-z0-9_./:@=+\-, ]+$/;

function fileHash(source) {
    const digest=crypto.createHash('sha256');
    const fd=fs.openSync(source,'r');
    const block=Buffer.allocUnsafe(1024*1024);
    try{
        while(true) {
            const size=fs.readSync(fd,block,0,block.length,null);
            if(!size)break;
            digest.update(block.subarray(0,size));
        }
    }finally{fs.closeSync(fd);}
    return digest.digest('hex');
}
// Recover the semantic policy ABI from the source job's content-addressed
// installed runtime, not from the mutable checkout or the current player hash.
function installedPolicyAbi(root,installedRoot,expectedVersion=null) {
    if(path.dirname(root)!==installedRoot||fs.realpathSync(root)!==root)
        throw Error('Frozen Bees runtime is missing or redirected.');
    const read=(name,limit)=>{
        const file=path.join(root,name);
        if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||
            fs.statSync(file).size>limit)throw Error('Invalid frozen Bees runtime metadata.');
        return fs.readFileSync(file);
    };
    const manifest=JSON.parse(read('bees-runtime-manifest.json',2*1024*1024));
    const version=manifest.runtime_version;
    if(manifest.schema_version!==1||!SHA.test(String(version||''))||
        expectedVersion!==null&&version!==expectedVersion||
        read('bees-runtime-version.txt',128).toString('ascii').trim()!==version||
        !Array.isArray(manifest.files)||manifest.files.some(entry=>
            !entry||typeof entry.path!=='string'||!/^[A-Za-z0-9_.-]+$/.test(entry.path)||
            !SHA.test(String(entry.sha256||''))||!Number.isSafeInteger(entry.size)||entry.size<0))
        throw Error('Invalid frozen Bees runtime identity.');
    // Match bees_release_runtime.py's canonical, sorted-key manifest digest.
    const files=manifest.files.map(({path,sha256,size})=>({path,sha256,size}));
    if(new Set(files.map(file=>file.path)).size!==files.length||
        crypto.createHash('sha256').update(JSON.stringify({files})).digest('hex')!==version)
        throw Error('Frozen Bees runtime manifest failed integrity verification.');
    const file=files.find(entry=>entry.path==='continual_learning_config.json');
    const bytes=read('continual_learning_config.json',1024*1024);
    if(!file||file.size!==bytes.length||
        crypto.createHash('sha256').update(bytes).digest('hex')!==file.sha256)
        throw Error('Frozen Bees policy ABI configuration failed integrity verification.');
    const config=JSON.parse(bytes);
    const keys=['policy_abi_version','observation_schema_version','action_schema_version'];
    if(config.behavior_name!=='BeesRL1v1'||keys.some(key=>
        !Number.isSafeInteger(config[key])||config[key]<1)||
        typeof config.policy_signature!=='string'||config.policy_signature.length>12000||
        !config.policy_signature.startsWith('bees-rl-v'+config.policy_abi_version+'|'))
        throw Error('Missing frozen Bees policy ABI.');
    return {version,abi:JSON.stringify([config.behavior_name,...keys.map(key=>config[key]),
        config.policy_signature])};
}
function trustedFile(raw,description,executable=false,preservePath=false) {
    if(typeof raw!=='string'||!path.isAbsolute(raw)||!SAFE_PATH.test(raw))
        throw Error(description+' requires a safe, absolute installed path.');
    const resolved=fs.realpathSync(raw);
    if(!SAFE_PATH.test(resolved))throw Error(description+' resolved to an unsupported path.');
    const stat=fs.statSync(resolved);
    if(!stat.isFile()||(executable&&(stat.mode&0o111)===0))
        throw Error(description+' is not a usable installed file.');
    // Python virtual environments depend on the invoked executable path.
    return preservePath?raw:resolved;
}
function jobPath(artifacts,context) {
    const id=context?.job_id,root=context?.artifact_lineage_root_id;
    const parent=context?.continuation_of_job_id||null;
    if(context?.project_id!=='bees_native'||!UUID.test(String(id||''))||
        !UUID.test(String(root||''))||
        (parent!==null&&(!UUID.test(String(parent))||parent===id||root===id))||
        (parent===null&&root!==id))
        throw Error('Bees native job requires a verified immutable Hub-owned checkpoint lineage.');
    return path.join(artifacts,id);
}
function normalize(parameters,context,approved) {
    const allowed=new Set([
        'max_steps','envs','device','seed','hyperparameters','environment_args','curriculum',
        'worker_sha256','trainer_sha256','runtime_version','evaluation_profile','evaluation_matches','evaluation_seed','evaluation_definition','historical_opponents','curriculum_training_opponents','curriculum_evaluation_opponents','opponent_snapshot_interval','opponent_snapshot_on_stage_change','batch_inference','checkpoint_interval',
        'wan_actors','wan_key_fingerprint','worker_payload_sha256',
        'wan_release_sha256','local_collectors','inference_device','max_policy_lag','auto_envs','wan_actor_slots','wan_actor_capacity',
    ]);
    if(!parameters||typeof parameters!=='object'||Array.isArray(parameters)||
        Object.keys(parameters).some(key=>!allowed.has(key)))
        throw Error('Bees native job has unrecognized training parameters.');
    const maxSteps=parameters.max_steps,envs=parameters.envs,seed=parameters.seed;
    const localCollectors=parameters.local_collectors??0;
    const inferenceDevice=parameters.inference_device??(localCollectors?'cpu':'learner');
    const maxPolicyLag=parameters.max_policy_lag??0;
    const autoEnvs=parameters.auto_envs??false;
    if(typeof autoEnvs!=='boolean'||(autoEnvs&&!localCollectors))
        throw Error('Adaptive Bees environment scaling requires isolated collectors.');
    if(!Number.isSafeInteger(localCollectors)||localCollectors<0||localCollectors>8||
        !['learner','cpu','separate'].includes(inferenceDevice)||
        (inferenceDevice==='separate'&&(!localCollectors||parameters.device!=='cuda'))||
        !Number.isSafeInteger(maxPolicyLag)||maxPolicyLag<0||maxPolicyLag>32||
        ((localCollectors>0||inferenceDevice==='cpu')&&!approved.local_collector_pipeline)||
        localCollectors>context.cpu_quota||envs<localCollectors||
        (!localCollectors&&inferenceDevice==='cpu'&&parameters.batch_inference===false))
        throw Error('Invalid or unsupported isolated Bees collector configuration. Rebuild the Unity runtime if needed.');
    if(!Number.isSafeInteger(maxSteps)||maxSteps<1000||maxSteps>100000000000||
        !Number.isSafeInteger(envs)||envs<1||envs>64*Math.max(1,localCollectors)||
        !Number.isSafeInteger(context.cpu_quota)||(!localCollectors&&envs>context.cpu_quota)||
        !Number.isSafeInteger(seed)||seed<0||seed>2147483647)
        throw Error('Bees native training needs 1,000–100 billion steps, a valid environment population and CPU lease, and a valid seed.');
    const device=parameters.device;
    const separate=inferenceDevice==='separate';
    const pair=context.gpu_pci_addresses;
    const validPair=Array.isArray(pair)&&pair.length===2&&new Set(pair).size===2&&pair.every(p=>PCI.test(p));
    if(!['cpu','cuda'].includes(device)||
        (device==='cuda'?(separate?!validPair||Boolean(context.gpu_pci_address):
            !PCI.test(String(context.gpu_pci_address||''))||Boolean(pair))||context.gpu_mode!=='exclusive':
            Boolean(context.gpu_pci_address||pair)))
        throw Error('Bees native device must match the exclusive single/split ROCm or CPU-only lease.');
    if(parameters.worker_sha256!==approved.worker_sha256||
        parameters.worker_payload_sha256!==approved.worker_payload_sha256||
        parameters.trainer_sha256!==approved.trainer_sha256||
        parameters.runtime_version!==approved.runtime_version)
        throw Error('Bees native job source hashes differ from the locally approved Unity worker and MA-POCA configuration.');
    const envArgs=validateEnvironmentArgs(parameters.environment_args??[]);
    const curriculum=parameters.curriculum===undefined?null:resolveCurriculum(envArgs,parameters.curriculum);
    if(curriculum&&(!approved.curriculum_experience_sampling||!localCollectors||curriculum.total_steps!==maxSteps))
        throw Error('Activate a curriculum-capable Unity build and isolated Bees collectors with the frozen curriculum step total.');
    if(curriculum&&curriculumNeedsCompression(curriculum)&&!approved.compressed_curriculum)
        throw Error('Activate a rebuilt Bees worker and matching Python runtime to use a large curriculum.');
    const overrides=trainerSettings.validate(parameters.hyperparameters??{},
        approved.protocol,approved.trainer_defaults);
    if(curriculum&&((overrides.lambd??approved.trainer_defaults.lambd)!==1||
        (overrides.gamma??approved.trainer_defaults.gamma)!==1))
        throw Error('Curriculum experience allocation requires full-team returns (gamma=lambda=1).');
    if(curriculum&&curriculum.stages.some(stage=>stage.self_play?.latest_ratio<1)&&
        (overrides.self_play_latest_ratio??approved.trainer_defaults.self_play_latest_ratio)===1)
        throw Error('Set the training latest opponent probability below 100% to reserve historical controller roles for this curriculum.');
    const batching=parameters.batch_inference??true;
    if(typeof batching!=='boolean')
        throw Error('Bees batched cross-worker inference must be a boolean.');
    const wanActors=parameters.wan_actors??0;
    const wanActorSlots=parameters.wan_actor_slots??wanActors;
    const wanActorCapacity=parameters.wan_actor_capacity??wanActorSlots;
    if(!Number.isSafeInteger(wanActors)||wanActors<0||wanActors>64||
        !Number.isSafeInteger(wanActorSlots)||wanActorSlots<wanActors||wanActorSlots>64||
        (!wanActors&&wanActorSlots!==0)||
        !Number.isSafeInteger(wanActorCapacity)||wanActorCapacity<wanActorSlots||wanActorCapacity>64||
        (!wanActors&&wanActorCapacity!==0)||wanActorCapacity+localCollectors>72||
        (wanActors>0&&(!approved.wan_key_fingerprint||
            parameters.wan_key_fingerprint!==approved.wan_key_fingerprint||
            parameters.worker_payload_sha256!==approved.worker_payload_sha256||
            parameters.wan_release_sha256!==approved.wan_release_sha256))||
        (wanActors===0&&parameters.wan_key_fingerprint!==undefined&&
            parameters.wan_key_fingerprint!==approved.wan_key_fingerprint))
        throw Error('Bees native WAN actors require an approved private broker key and 1–64 remote actors.');
    const interval=parameters.checkpoint_interval??1048576;
    if(!Number.isSafeInteger(interval)||interval<1000||interval>100000000000)
        throw Error('Invalid Bees checkpoint interval.');
    const profile=parameters.evaluation_profile??'off';
    const matches=parameters.evaluation_matches??8;
    // Already frozen pre-upgrade jobs retain their original training-seed
    // benchmark identity. New Hub Designs pin an independent evaluation seed.
    const evaluationSeed=parameters.evaluation_seed??seed;
    if(!['off',...Object.keys(BEES_FINAL_SUITES)].includes(profile)||
        !Number.isSafeInteger(matches)||matches<1||matches>100||
        !Number.isSafeInteger(evaluationSeed)||evaluationSeed<0||evaluationSeed>2147483647)
        throw Error('Bees evaluation profile must be off, scripted-maps-v1 or scripted-coverage-v2, with 1–100 matches per scenario.');
    const snapshotInterval=parameters.opponent_snapshot_interval??0;
    const snapshotBoundary=parameters.opponent_snapshot_on_stage_change??1;
    const automaticSchedule=Boolean(snapshotInterval||snapshotBoundary&&curriculum);
    if(!Number.isSafeInteger(snapshotInterval)||snapshotInterval<0||snapshotInterval>100000000000||
        (snapshotInterval!==0&&snapshotInterval<1000)||![0,1].includes(snapshotBoundary)||
        (snapshotInterval||snapshotBoundary!==1)&&!approved.periodic_opponents)
        throw Error('Invalid or unsupported opponent snapshot schedule.');
    const evaluationDefinition=validateDefinition(parameters);
    const curriculumEvaluationOpponents=parameters.curriculum_evaluation_opponents??0;
    if(curriculumEvaluationOpponents&&(!automaticSchedule||!approved.curriculum_evaluation||!localCollectors))
        throw Error('Activate a current isolated learner for automatic curriculum evaluations.');
    const historicalOpponents=validateHistoricalOpponents(parameters);
    const curriculumTrainingOpponents=parameters.curriculum_training_opponents??0;
    if(!Number.isSafeInteger(curriculumTrainingOpponents)||curriculumTrainingOpponents<0||curriculumTrainingOpponents>64||
        curriculumTrainingOpponents&&(!automaticSchedule||!approved.curriculum_opponents||!localCollectors||historicalOpponents.length||
            (overrides.self_play_latest_ratio??approved.trainer_defaults.self_play_latest_ratio)>=1))
        throw Error('Automatic curriculum training opponents require a current isolated learner, an enabled snapshot schedule, no manually selected opponents, and a base latest ratio below 100%.');
    if(historicalOpponents.length&&(!approved.historical_checkpoint_pool||!localCollectors))
        throw Error('Activate a current isolated Bees learner to use frozen historical checkpoints.');
    if(evaluationDefinition&&!approved.design_evaluation)throw Error('Rebuild the Unity worker to enable saved Design evaluations.');
    if(evaluationDefinition?.faction_balanced&&!approved.faction_evaluation)throw Error('Activate a faction-balanced evaluation-capable worker release.');
    return {maxSteps,envs,seed,device,profile,matches,evaluationSeed,evaluationDefinition,batching,wanActors,wanActorSlots,wanActorCapacity,interval,
        localCollectors,inferenceDevice,maxPolicyLag,autoEnvs,historicalOpponents,curriculumTrainingOpponents,curriculumEvaluationOpponents,
        snapshotInterval,snapshotBoundary,environmentArgs:envArgs.slice(),curriculum,hyperparameters:{...overrides}};
}

const DESIGN_FIELDS=Object.freeze([
    ...environmentFields,
    {key:'max_steps',label:'Training environment steps',section:'training',
        type:'integer',default:100000,min:1000,max:100000000000},
    {key:'checkpoint_interval',label:'Checkpoint interval (environment steps)',
        section:'training',type:'integer',default:1048576,min:1000,max:100000000000},
    {key:'envs',label:'Parallel Unity environments',section:'environment',
        type:'integer',default:8,min:1,max:64},
    {key:'seed',label:'Training random seed',section:'training',
        type:'integer',default:42,min:0,max:2147483647},
    {key:'device',label:'Learner device',section:'training',
        type:'enum',default:'cuda',options:['cuda','cpu']},
    {key:'batch_inference',label:'Batch policy inference across Unity environments',
        section:'training',type:'boolean',default:true},
    {key:'evaluation_profile',label:'Independent evaluation profile',section:'training',
        type:'enum',default:'off',options:['off','scripted-maps-v1','scripted-coverage-v2']},
    {key:'evaluation_matches',label:'Matches per evaluation scenario',section:'training',
        type:'integer',default:8,min:1,max:100},
    {key:'evaluation_seed',label:'Independent evaluation seed',section:'training',
        type:'integer',default:42,min:0,max:2147483647},
]);
// Post-training benchmark suites are independent of PPO. The native runner
// publishes these only after it has frozen the final ONNX checkpoint.

const {GAMEPLAY_METRICS,SHIP_TYPE_METRICS,gameplayLoggingMask}=require('./experiment_hub_bees_gameplay_metrics');
const METRICS=Object.freeze(['training_steps','training_steps_this_job','elapsed_training_seconds',
    'learner_progress_age_seconds','mean_group_reward','extrinsic_value_estimate','extrinsic_baseline_estimate',
    'ppo_updates_this_job','ppo_total_seconds','ppo_total_minibatches','ppo_update_seconds',
    'ppo_materialize_seconds','ppo_minibatches','ppo_update_experiences','ppo_minibatches_per_second','ppo_busy_fraction',
    ...['optimizer_rows','first_epoch_rows','total_optimizer_rows','total_first_epoch_rows',
        'total_buffer_experiences','first_epoch_rows_per_update_second','optimizer_rows_per_update_second',
        'first_epoch_rows_per_wall_second','optimizer_rows_per_wall_second','buffer_experiences_per_wall_second',
        ...['graph_full_captures','graph_full_replays','graph_adam_captures','graph_adam_replays',
            'graph_layout_skips','graph_memory_skips','dual_graph_captures','dual_graph_replays']
            .flatMap(key=>[key,'total_'+key])].map(key=>'ppo_'+key),
    'environment_steps_per_second','mean_reward','mean_episode_steps',
    'policy_loss','value_loss','baseline_loss','policy_entropy','self_play_elo',
    ...['movement','aiming','firing','special_abilities','communication'].map(group=>'policy_entropy_'+group),
    'gradient_noise_sample_update','gradient_noise_probe_rows',
    'gradient_noise_probe_draws','gradient_noise_minibatch_rows','gradient_noise_sample_age_seconds',
    ...['actor','critic'].flatMap(role=>[
        role+'_gradient_noise_scale',role+'_gradient_noise_to_signal',
        role+'_gradient_signal_resolved',role+'_gradient_probe_variance',
        role+'_gradient_signal_squared',
    ]),
    'self_play_win_rate','evaluation_elapsed_seconds',
    'evaluation_cases_total',
    'evaluation_cases_completed','evaluation_matches_completed',
    'evaluation_matches','evaluation_cases',
    'evaluation_win_rate','evaluation_timeout_rate','evaluation_score_rate',
    'policy_candidate_ready',
    'wan_active_actors','wan_active_environments',
    'wan_remote_steps_per_second','wan_trainer_steps_per_second',
    'wan_trajectory_queue_batches','wan_backpressure_last_minute',
    'wan_accepted_learning_and_other_steps_total','wan_accepted_stale_steps_total',
    'wan_consumed_stale_steps_total','wan_discarded_stale_steps_total',
    'wan_ppo_delivered_steps_total',
    'curriculum_stage','curriculum_current_steps','curriculum_replay_steps','curriculum_previous_stage_steps',
    'curriculum_replay_target_fraction','curriculum_replay_probability','curriculum_actual_replay_fraction',
    'policy_lag_counts_update','policy_lag_probe_update',
    'policy_lag_unlimited','policy_lag_limit_updates',
    ...['pending_expired','unfinished_reset','queue_flushed','upload_rejected','completed_expired','enqueue_aborted',
        ...['0_5','5_15','15_30','30_60','60_120','120_240','240_plus','unknown'].map(b=>'duration_'+b)]
        .map(key=>'policy_lag_collector_'+key+'_total'),
    ...['0_5','5_15','15_30','30_60','60_120','120_240','240_plus','unknown'].flatMap(bucket=>
        ['accepted_total','delivered_total','discarded_total'].map(suffix=>'policy_lag_duration_'+bucket+'_'+suffix)),
    ...[...Array.from({length:9},(_,i)=>String(i)),'9_15','16_31','32_plus','unknown'].flatMap(bucket=>[
        'accepted_total','delivered_total','discarded_total','ppo_experiences',
        ...(bucket==='unknown'?[]:['probe_rows','probe_components','sampled_kl','clip_fraction','effective_clip_fraction','gradient_cosine',
            'aim_circular_variance','aim_change_probability','aim_probe_slots'])
    ].map(suffix=>'policy_lag_'+bucket+'_'+suffix)),
    'process_attributed_cpu_cores','process_sample_seconds','local_reported_active_arenas',
    ...['supervisor','learner','inference','collector','unity_player',
        'supervisor_child','learner_child','inference_child','collector_child'].flatMap(role=>
        ['processes','threads','thread_sample_processes','cpu_sample_processes','switch_sample_processes',
            'cpu_cores','user_cores','system_cores','voluntary_switches_per_second',
            'involuntary_switches_per_second','rss_bytes','pss_bytes','pss_processes']
            .map(suffix=>'process_'+role+'_'+suffix)),
    ...[
        ...['observations','action_mask','actions','agent_fixed_update','level_update','episode_update',
            'ship_fixed_update','turret_fixed_update','projectile_fixed_update',
            'projectile_near_miss','arena_confinement',
            'physics_step','fixed_scripts','update_scripts','late_scripts']
            .flatMap(stage=>['seconds','calls'].map(suffix=>'unity_'+stage+'_'+suffix)),
        ...['step','get_steps'].flatMap(stage=>['wall_seconds','cpu_seconds','calls']
            .map(suffix=>'communicator_'+stage+'_'+suffix)),
    ].flatMap(stage=>['per_second','processes'].map(suffix=>'runtime_'+stage+'_'+suffix)),
    ...Array.from({length:8},(_,i)=>[
        'env_count','local_env_count','completed_unity_steps_total','arenas_per_process','active_arenas',
        'accepted_steps_total','learner_consumed_steps_total','upload_pending_batches','upload_inflight_requests',
        'raw_upload_requests_total','compressed_upload_requests_total','upload_serialized_bytes_total',
        'upload_wire_bytes_total',
        ...['window_seconds','inference_batches_count','inference_agents_total','inference_batch_max_agents',
            'policy_inference_seconds','policy_forward_seconds','policy_inference_prepare_seconds',
            'policy_inference_async_latency_seconds','policy_inference_async_latency_count',
            'unity_wait_first_seconds','trajectory_processing_seconds','upload_queue_wait_seconds',
            'upload_http_seconds','actor_threads','mean_inference_wave_seconds'].map(key=>'profile_'+key)
    ].map(key=>'collector_'+i+'_'+key)).flat(),
    ...['shared_inference','overflow_inference'].flatMap(prefix=>[
        'snapshot_fetches','snapshot_reuses','model_reuses','snapshot_fetch_seconds','spare_models',
        'graph_captures','graph_replays','graph_eager','graph_failures','graph_entries',
        'graph_snapshot_reuses','graph_evictions','graph_memory_skips','graph_admission_skips','graph_capture_seconds',
        'graph_replay_gpu_seconds_sampled','graph_replay_samples','queue_depth',
        'gpu_allocator_allocated_bytes','gpu_allocator_reserved_bytes','gpu_allocator_peak_bytes',
        'request_decode_cpu_seconds','request_wire_bytes','request_shared_bytes','request_shared_messages',
        'request_messages','reply_encode_cpu_seconds',
        'request_queue_wait_wall_seconds','async_request_samples',
        'async_reply_ready_wall_seconds','async_reply_samples','async_replies_over_100ms',
        'async_replies_over_1s','control_dispatch_wall_seconds','control_dispatch_calls',
        'reply_send_wall_seconds','reply_queue_wait_wall_seconds','reply_wire_bytes',
        'reply_messages','reply_wire_frames','merge_cpu_seconds',
        'compact_requests','compact_agents','compact_observation_bytes','compact_observation_dense_bytes',
        'prepare_forward_cpu_seconds','output_wait_wall_seconds','output_wait_cpu_seconds',
        'reply_split_cpu_seconds','mean_agents_per_request','mean_agents_per_batch',
        'mean_batch_service_seconds','agents_per_service_second','mean_graph_replay_gpu_seconds',
        'compact_observation_saved_fraction','graph_replay_fraction',
        'mean_reply_send_seconds','mean_reply_queue_wait_seconds','mean_replies_per_wire_frame',
        'mean_request_queue_wait_seconds','mean_async_reply_ready_seconds',
        'async_reply_over_100ms_fraction','async_reply_over_1s_fraction','mean_control_dispatch_seconds',
    ].map(key=>prefix+'_'+key)),
    'shared_inference_batches','shared_inference_requests','shared_inference_agents',
    'shared_inference_forward_seconds','shared_inference_policy_loads',
    'shared_inference_active_policy_versions','shared_inference_clients',
    'shared_inference_sample_age_seconds','shared_inference_refusals',
    'overflow_inference_batches','overflow_inference_requests','overflow_inference_agents',
    'overflow_inference_forward_seconds','overflow_inference_policy_loads',
    'overflow_inference_active_policy_versions','overflow_inference_clients',
    'overflow_inference_refusals','overflow_inference_sample_age_seconds',
    'overflow_inference_collectors',
    ...[1,2,3,4,5,6].flatMap(players=>[
        'evaluation_score_rate_'+players+'p',
        'evaluation_timeout_rate_'+players+'p',
    ]),
    ...[32,64,128,256].flatMap(size=>[
        'evaluation_score_rate_map'+size,
        'evaluation_timeout_rate_map'+size,
    ]),
    'evaluation_score_rate_pursuit','evaluation_score_rate_strafe']);

function createBeesNativeAdapter({projectRoot,pythonPath,workerExecutable,artifactRoot,
    wanKeyPath=null,wanBrokerPort=55051,releaseManifestPath=null,
    runtimeArchive=null,runtimeSha256=null,runtimeVersion=null,runtimeBuildId=null,
    dockerImage=null}) {
    if(process.platform!=='linux')
        throw Error('The first native Bees Unity training adapter requires the Linux ROCm supervisor.');
    const project=fs.realpathSync(projectRoot);
    const artifacts=fs.realpathSync(artifactRoot);
    if(!/^[A-Za-z0-9_./:@=+\-,]+$/.test(project)||
        !/^[A-Za-z0-9_./:@=+\-,]+$/.test(artifacts))
        throw Error('Bees native owner directories must be valid systemd argument paths.');
    if(!fs.statSync(project).isDirectory()||
        !fs.statSync(artifacts).isDirectory()||
        artifacts===project||artifacts.startsWith(project+path.sep)||
        project.startsWith(artifacts+path.sep))
        throw Error('Bees native artifacts must be outside the Unity checkout.');
    const python=trustedFile(pythonPath,'Bees native Python',true,true);
    const worker=trustedFile(workerExecutable,'Bees Linux dedicated worker',true);
    // Native Hub source is captured once at enrollment using the same
    // immutable, content-addressed package used by Bees' legacy control
    // plane. A later Git checkout edit cannot change queued job behavior.
    const pinned=prepareImmutableRuntime({
        project,python,artifactRoot:artifacts,workerSha:fileHash(worker),
        runtimeArchive,runtimeSha256,runtimeVersion,runtimeBuildId,
    });
    const installedRoot=path.join(artifacts,'_immutable_runtime','installed');
    const currentPolicyAbi=installedPolicyAbi(pinned.root,installedRoot,pinned.runtimeVersion).abi;
    const compatibleOpponentRuntimes=new Set([pinned.runtimeVersion]);
    for(const entry of fs.readdirSync(installedRoot,{withFileTypes:true})) {
        if(!entry.isDirectory())continue;
        try {
            const source=installedPolicyAbi(path.join(installedRoot,entry.name),installedRoot);
            if(source.abi===currentPolicyAbi)compatibleOpponentRuntimes.add(source.version);
        }catch { /* Older, incomplete or incompatible cache entries are not advertised. */ }
    }
    const trainer=trustedFile(pinned.trainer,'Frozen Bees trainer YAML');
    const training=trustedFile(pinned.training,'Frozen Bees ML-Agents learner');
    const runner=trustedFile(pinned.runner,'Frozen Bees native Hub runner');
    // An installed player may still carry an earlier frozen runner. Keep its
    // historical artifacts readable, but never dispatch a newer job schema to it.
    const runnerSource=fs.readFileSync(runner,'utf8');
    const protocol=Number(/^HUB_NATIVE_JOB_PROTOCOL = (\d+)\r?$/m.exec(runnerSource)?.[1]||0);
    // Older immutable runtime releases still enforce the previous bound.
    const runnerJobLimit=/^MAX_NATIVE_JOB_BYTES = 4 \* 1024 \* 1024\r?$/m.test(runnerSource)
        ?MAX_NATIVE_JOB_BYTES:65536;
    const gameplaySource=path.join(pinned.root,'bees_hub_episode_metrics.py');
    const gameplay=fs.readFileSync(runner,'utf8').includes('from bees_hub_episode_metrics import EpisodeMetrics')&&
        fs.existsSync(gameplaySource)&&fs.readFileSync(gameplaySource,'utf8').includes('bees_raw_epoch');
    const shipTypeGameplay=gameplay&&runnerSource.includes('SHIP_TYPE_METRIC_BIT = 256');
    const evaluator=trustedFile(pinned.evaluator,'Frozen Bees benchmark evaluator');
    const evaluatorCore=trustedFile(pinned.evaluatorCore,'Frozen Bees evaluation runtime');
    const opponentScript=trustedFile(pinned.opponentScript,'Frozen Bees scripted opponent library');
    if(path.basename(worker)!=='Bees RL Training.x86_64')
        throw Error('Bees native Hub requires the dedicated Linux Unity worker.');
    const paths=Object.fromEntries(trainerSettings.SCHEMA.slice(0,protocol>=3?undefined:7)
        .map(row=>[row[0],row[6].split('.')]));
    const probe=spawnSync(python,['-c',
        'import json,sys,mlagents,torch,yaml,tensorboard\n'+
        'assert sys.version_info[:2]==(3,10)\n'+
        'assert __import__("importlib.metadata",fromlist=["version"]).version("mlagents")=="1.1.0"\n'+
        'behavior=yaml.safe_load(open(sys.argv[1],encoding="utf-8"))["behaviors"]["BeesRL1v1"]\n'+
        'assert behavior["trainer_type"]=="poca"\n'+
        'def lookup(keys):\n    value=behavior\n    for key in keys: value=value[key]\n    return value\n'+
        'print(json.dumps({key:lookup(keys) for key,keys in json.loads(sys.argv[2]).items()}))',
        trainer,JSON.stringify(paths)],
        {cwd:project,timeout:20000,encoding:'utf8',windowsHide:true,maxBuffer:16384});
    if(probe.error||probe.status!==0)
        throw Error('Bees native Python/trainer probe failed: '+
            String(probe.error?.message||probe.stderr||probe.stdout||probe.status).trim().slice(-1600));
    const defaults=JSON.parse(String(probe.stdout||'').trim().split(/\r?\n/).at(-1));
    if(protocol>=3&&fs.readFileSync(runner,'utf8').includes('ACTION_GROUP_ENTROPY = True'))
        for(const [key,,baseline] of trainerSettings.GROUP_SCHEMA)defaults[key]=baseline;
    const hyperFields=trainerSettings.fields(protocol,defaults);
    const key=wanKeyPath?privateKey(wanKeyPath):null;
    const port=brokerPort(wanBrokerPort);
    // Only a verified frozen runtime and a machine-local Tailscale interface
    // can expose a second listener. Local-only training remains loopback-only.
    const tailnetHost=key&&runnerSource.includes('BEES_WAN_TAILNET_BIND')?localTailnetIPv4():null;
    const release=releaseManifestPath?
        pinnedWorkerRelease(releaseManifestPath,worker):null;
    const payload=release?.worker_payload_sha256??unityWorkerTreeSha256(worker);
    const designEvaluation=fs.readFileSync(runner,'utf8').includes('"design-v1"');
    const factionEvaluation=designEvaluation&&fs.readFileSync(runner,'utf8').includes('"faction_balanced"')&&fs.readFileSync(evaluator,'utf8').includes('"faction_outcomes"');
    const localCollectorPipeline=Boolean(dockerImage)&&
        fs.readFileSync(runner,'utf8').includes('LOCAL_COLLECTOR_PIPELINE = True')&&
        ['bees_elastic_wan_mlagents_learn.py','bees_elastic_wan_actor_worker.py']
            .every(name=>fs.existsSync(path.join(pinned.root,name)));
    const historicalCheckpointPool=localCollectorPipeline&&
        fs.readFileSync(runner,'utf8').includes('HISTORICAL_CHECKPOINT_POOL = True');
    const curriculumSampling=localCollectorPipeline&&fs.readFileSync(runner,'utf8').includes('CURRICULUM_EXPERIENCE_SAMPLING = True');
    const curriculumOpponents=curriculumSampling&&fs.existsSync(path.join(pinned.root,'bees_curriculum_opponents.py'))&&
        fs.readFileSync(runner,'utf8').includes('"curriculum_training_opponents"');
    const curriculumEvaluation=curriculumOpponents&&fs.readFileSync(runner,'utf8').includes('"curriculum_evaluation_opponents"');
    const periodicOpponents=curriculumEvaluation&&fs.readFileSync(runner,'utf8').includes('"opponent_snapshot_interval"');
    const curriculumTransport=path.join(pinned.root,'bees_wan_transport.py');
    const compressedCurriculum=curriculumSampling&&fs.existsSync(curriculumTransport)&&
        fs.readFileSync(curriculumTransport,'utf8').includes('CURRICULUM_GZIP_PREFIX = "gzip:"');
    const approved={protocol,trainer_defaults:Object.freeze(defaults),design_evaluation:designEvaluation,faction_evaluation:factionEvaluation,
        compressed_curriculum:compressedCurriculum,curriculum_opponents:curriculumOpponents,
        curriculum_evaluation:curriculumEvaluation,periodic_opponents:periodicOpponents,
        curriculum_experience_sampling:curriculumSampling,
        local_collector_pipeline:localCollectorPipeline,historical_checkpoint_pool:historicalCheckpointPool,
        ...(key?{wan_key_fingerprint:key.fingerprint}:{}),
        worker_payload_sha256:payload,
        wan_release_sha256:key?(release?.release_sha256??payload):null,
        worker_sha256:fileHash(worker),
        runtime_version:pinned.runtimeVersion,
        trainer_sha256:fileHash(trainer),
        training_sha256:fileHash(training),
        runner_sha256:fileHash(runner),
        evaluator_sha256:fileHash(evaluator),
        evaluator_core_sha256:fileHash(evaluatorCore),
        opponent_script_sha256:fileHash(opponentScript),
    };

    function checkpointForJob(jobId,expectedRoot) {
        if(!UUID.test(String(jobId||''))||!UUID.test(String(expectedRoot||'')))
            throw Error('Invalid Bees checkpoint ancestry.');
        const root=path.join(artifacts,jobId);
        const metadata=path.join(root,'model.json');
        if(fs.realpathSync(metadata)!==metadata||
            fs.statSync(metadata).size>4096)
            throw Error('Bees checkpoint receipt is missing or redirected.');
        const receipt=JSON.parse(fs.readFileSync(metadata,'utf8'));
        if(![1,2].includes(receipt.schema_version)||receipt.job_id!==jobId||
            (receipt.schema_version===1?jobId:receipt.lineage_root_id)!==expectedRoot||
            !SHA.test(String(receipt.sha256||''))||
            !SHA.test(String(receipt.checkpoint_sha256||''))||
            typeof receipt.model!=='string'||!path.isAbsolute(receipt.model)||
            typeof receipt.checkpoint!=='string'||!path.isAbsolute(receipt.checkpoint)||
            !receipt.model.startsWith(path.join(root,'results')+path.sep)||
            !receipt.checkpoint.startsWith(path.join(root,'results')+path.sep)||
            path.basename(receipt.checkpoint)!=='checkpoint.pt')
            throw Error('Invalid Bees native checkpoint receipt.');
        const model=fs.realpathSync(receipt.model);
        const optimizer=fs.realpathSync(receipt.checkpoint);
        const within=path.join(root,'results')+path.sep;
        if(!model.startsWith(within)||!optimizer.startsWith(within)||
            !fs.statSync(model).isFile()||!fs.statSync(optimizer).isFile()||
            fs.statSync(model).size<1||fs.statSync(optimizer).size<1||
            fileHash(model)!==receipt.sha256||
            fileHash(optimizer)!==receipt.checkpoint_sha256)
            throw Error('Native Bees model or optimizer checkpoint differs from committed bytes.');
        return receipt;
    }
    function checkpoint(context) {
        jobPath(artifacts,context);
        return checkpointForJob(context.job_id,context.artifact_lineage_root_id);
    }
    function recoverCheckpoint(context) {
        const root=jobPath(artifacts,context);
        const regular=(file,limit=Infinity)=>{
            if(fs.realpathSync(file)!==file||!fs.lstatSync(file).isFile()||
                fs.statSync(file).size<1||fs.statSync(file).size>limit)
                throw Error('Missing or redirected recovery artifact: '+path.basename(file));
            return file;
        };
        const job=JSON.parse(fs.readFileSync(regular(path.join(root,'job.json'),MAX_NATIVE_JOB_BYTES),'utf8'));
        const lineage=context.artifact_lineage_root_id;
        if(job.job_id!==context.job_id||(job.lineage_root_id||job.job_id)!==lineage||
            (job.continuation_of_job_id||null)!==(context.continuation_of_job_id||null)||
            ![1,2,3].includes(job.schema_version))
            throw Error('Failed Bees checkpoint has different frozen job ancestry.');
        const receiptPath=path.join(root,'model.json');
        if(!fs.existsSync(receiptPath)) {
            const run=path.join(root,'results',lineage);
            const behavior=path.join(run,'BeesRL1v1');
            if(fs.realpathSync(behavior)!==behavior)
                throw Error('Redirected Bees checkpoint directory.');
            const checkpoint=path.join(behavior,'checkpoint.pt');
            const model=path.join(run,'BeesRL1v1.onnx');
            const candidates=fs.readdirSync(behavior).map(name=>({
                name,match:/^BeesRL1v1-([0-9]+)\.pt$/.exec(name),
            })).filter(row=>row.match).map(row=>({
                file:path.join(behavior,row.name),step:Number(row.match[1]),
            })).filter(row=>Number.isSafeInteger(row.step)&&row.step>=0)
                .sort((a,b)=>b.step-a.step);
            const parent=job.continuation_of_job_id?
                checkpointForJob(job.continuation_of_job_id,lineage):null;
            if(parent&&!Number.isSafeInteger(parent.steps_completed))
                throw Error('Invalid parent Bees checkpoint step.');
            const advanced=row=>!parent||row.step>parent.steps_completed;
            // The pair proof is the commit record. It is published only
            // after both numbered files are complete, so a forced stop
            // before updating checkpoint.pt does not lose that boundary.
            let selected=null;
            for(const row of candidates){
                if(!advanced(row))continue;
                const proof=row.file.replace(/\.pt$/,'.pair.json');
                try {
                    const pair=JSON.parse(fs.readFileSync(regular(proof,4096),'utf8'));
                    if(pair.schema_version!==1||pair.step!==row.step||
                        !SHA.test(String(pair.checkpoint_sha256||''))||
                        !SHA.test(String(pair.model_sha256||''))||
                        pair.checkpoint_sha256===job.expected_parent_checkpoint_sha256)continue;
                    const paired=regular(row.file.replace(/\.pt$/,'.onnx'));
                    if(fileHash(regular(row.file))!==pair.checkpoint_sha256||
                        fileHash(paired)!==pair.model_sha256)continue;
                    selected={...row,paired,checkpointSha:pair.checkpoint_sha256,modelSha:pair.model_sha256};
                    break;
                }catch(_) { /* Incomplete pair: examine the preceding boundary. */ }
            }
            if(!selected){
                // Legacy checkpoints lack a commit record. Retain the
                // original strict canonical archive/final ONNX verification.
                regular(checkpoint);
                const modelSha=fileHash(regular(model)),checkpointSha=fileHash(checkpoint);
                if(checkpointSha===job.expected_parent_checkpoint_sha256)
                    throw Error('Recovered Bees optimizer did not advance beyond its parent.');
                const legacy=candidates.filter(row=>{
                    if(!advanced(row)||fs.existsSync(row.file.replace(/\.pt$/,'.pair.json')))return false;
                    try {
                        regular(row.file);
                        return fileHash(regular(row.file.replace(/\.pt$/,'.onnx')))===modelSha;
                    }catch(_) {return false;}
                });
                if(!legacy.length)throw Error('No verified numbered Bees checkpoint pair exists.');
                const check=spawnSync(python,['-B','-c',[
                    'import hashlib,sys,zipfile',
                    'def inventory(filename):',
                    '    with zipfile.ZipFile(filename) as z:',
                    '        result={}',
                    '        roots=set()',
                    '        for info in z.infolist():',
                    '            if info.is_dir(): continue',
                    '            root,sep,name=info.filename.partition("/")',
                    '            if not sep or not name or name in result: raise ValueError("invalid torch archive")',
                    '            roots.add(root)',
                    '            digest=hashlib.sha256()',
                    '            with z.open(info) as src:',
                    '                for block in iter(lambda:src.read(1048576),b""): digest.update(block)',
                    '            result[name]=(info.file_size,digest.hexdigest())',
                    '        if len(roots)!=1 or "data.pkl" not in result or not any(n.startswith("data/") for n in result): raise ValueError("incomplete torch state")',
                    '        result.pop(".data/serialization_id",None)',
                    '        return result',
                    'canonical=inventory(sys.argv[1])',
                    'for index,filename in enumerate(sys.argv[2:]):',
                    '    try:',
                    '        if inventory(filename)==canonical:',
                    '            print(index)',
                    '            break',
                    '    except (OSError,ValueError,zipfile.BadZipFile): pass',
                    'else: raise ValueError("no numbered optimizer matches canonical state")',
                ].join('\n'),checkpoint,...legacy.map(row=>row.file)],{cwd:root,timeout:120000,encoding:'utf8',maxBuffer:16384});
                if(check.error||check.status!==0)
                    throw Error('Saved Bees optimizer archive failed verification: '+String(check.error?.message||check.stderr||'unknown error').trim().slice(-150));
                const index=Number(String(check.stdout||'').trim());
                if(!/^[0-9]+$/.test(String(check.stdout||'').trim())||!Number.isSafeInteger(index)||!legacy[index])
                    throw Error('Invalid verified Bees checkpoint selection.');
                const row=legacy[index];
                selected={...row,paired:row.file.replace(/\.pt$/,'.onnx'),checkpointSha,modelSha};
            }
            const {step,file,paired,checkpointSha,modelSha}=selected;
            // Only the stopped job's recovery path may repair these aliases.
            // A crash during repair is harmless: the immutable pair remains.
            const publishAlias=(source,target,sha)=>{
                if(fs.existsSync(target)&&fileHash(regular(target))===sha)return;
                const staged=path.join(path.dirname(target),'.recovered-'+crypto.randomUUID()+'.tmp');
                try{
                    try{fs.linkSync(source,staged);}
                    catch(error){if(error.code==='EEXIST')throw error;
                        fs.copyFileSync(source,staged,fs.constants.COPYFILE_EXCL);}
                    if(fileHash(staged)!==sha)throw Error('Bees saved pair changed during recovery.');
                    fs.renameSync(staged,target);
                }finally{fs.rmSync(staged,{force:true});}
            };
            publishAlias(file,checkpoint,checkpointSha);
            publishAlias(paired,model,modelSha);
            const receipt={schema_version:job.schema_version===1?1:2,job_id:context.job_id,
                ...(job.schema_version===1?{}:{lineage_root_id:lineage,
                    continuation_of_job_id:job.continuation_of_job_id||null}),
                model,sha256:modelSha,checkpoint,checkpoint_sha256:checkpointSha,
                steps_completed:step,completed_at:new Date().toISOString()};
            const temp=path.join(root,'model-recovery-'+crypto.randomUUID()+'.tmp');
            try {
                fs.writeFileSync(temp,JSON.stringify(receipt)+'\n',{flag:'wx',mode:0o600});
                fs.linkSync(temp,receiptPath);
            }finally{fs.rmSync(temp,{force:true});}
        }
        const receipt=checkpoint(context);
        if(!Number.isSafeInteger(receipt.steps_completed)||receipt.steps_completed<0)
            throw Error('Recovered Bees checkpoint has an invalid saved step.');
        return {model_sha256:receipt.sha256,steps_completed:receipt.steps_completed};
    }

    function continuation(context,frozen) {
        const parentId=context.continuation_of_job_id||null;
        if(!parentId)return {parent_id:null,model_sha256:null,checkpoint_sha256:null};
        if(!SHA.test(String(context.expected_parent_model_sha256||'')))
            throw Error('Bees checkpoint continuation lacks a pinned parent model digest.');
        const receipt=checkpointForJob(parentId,context.artifact_lineage_root_id);
        if(receipt.sha256!==context.expected_parent_model_sha256)
            throw Error('Bees parent checkpoint model changed since the Hub recorded it.');
        const source=path.join(artifacts,parentId,'job.json');
        if(fs.realpathSync(source)!==source||fs.statSync(source).size>MAX_NATIVE_JOB_BYTES)
            throw Error('Bees parent frozen job definition is missing or redirected.');
        if(fs.statSync(source).size>runnerJobLimit)
            throw Error('The selected immutable Bees runner cannot read this large parent job definition. Activate a current runtime release.');
        const parent=JSON.parse(fs.readFileSync(source,'utf8'));
        if(parent.job_id!==parentId||
            (parent.lineage_root_id||parent.job_id)!==context.artifact_lineage_root_id||
            parent.trainer_sha256!==approved.trainer_sha256||
            parent.seed!==frozen.seed||
            parent.schema_version===3&&frozen.wanActors>0&&
                parent.wan_key_fingerprint!==approved.wan_key_fingerprint)
            throw Error('Bees parent trainer, seed or trusted WAN broker differs from the approved continuation.');
        if(parent.schema_version===3&&frozen.wanActors===0&&
            (!(frozen.localCollectors>0)||
                !runnerSource.includes('WAN_TO_LOCAL_CONTINUATION = True')))
            throw Error('Activate a Bees runtime supporting WAN-to-local checkpoint continuation with local collectors.');
        if(frozen.wanActors>0&&parent.schema_version!==3&&
            !runnerSource.includes('LOCAL_TO_WAN_CONTINUATION = True'))
            throw Error('Activate a Bees runtime supporting local-to-WAN checkpoint continuation before starting this job.');
        const changedRuntime=parent.game_sha256!==approved.worker_sha256||
            parent.game_payload_sha256!==approved.worker_payload_sha256||
            parent.runtime_version!==approved.runtime_version||
            (frozen.wanActors>0&&parent.wan_release_sha256!==approved.wan_release_sha256);
        if(changedRuntime) {
            if(typeof parent.trainer_source!=='string'||
                !SHA.test(String(parent.runtime_version||''))||
                installedPolicyAbi(path.dirname(parent.trainer_source),installedRoot,parent.runtime_version).abi!==currentPolicyAbi)
                throw Error('Bees checkpoint upgrade requires an identical frozen policy ABI.');
        }
        const checkpointStep=receipt.steps_completed;
        if(!Number.isSafeInteger(checkpointStep)||checkpointStep<0||checkpointStep>=frozen.maxSteps)
            throw Error('Continuation maximum steps must exceed its verified parent checkpoint.');
        if(!curriculumExtends(parent.curriculum??null,frozen.curriculum??null,checkpointStep))
            throw Error('Bees checkpoint continuation cannot rewrite curriculum stages already experienced at step '+checkpointStep+'. Future stages may be changed.');
        const previous=parent.hyperparameters||{};
        if(!trainerSettings.preservesContinuationSettings(previous,frozen.hyperparameters))
            throw Error('Bees optimizer hyperparameters changed across exact checkpoint continuation (only entropy changes are allowed).');
        return {
            parent_id:parentId,
            model_sha256:receipt.sha256,
            checkpoint_sha256:receipt.checkpoint_sha256,
        };
    }

    function stageFrozenOpponents(root,opponents,directory,resolveEvaluation=false) {
        const environments={};
        if(!opponents?.length)return environments;
        const destination=path.join(root,directory);
        fs.mkdirSync(destination,{mode:0o700});
        for(const opponent of opponents) {
            if(typeof opponent==='string')continue;
            const sourceRoot=path.join(artifacts,opponent.job_id);
            const sourceJob=path.join(sourceRoot,'job.json');
            if(fs.realpathSync(sourceJob)!==sourceJob||fs.statSync(sourceJob).size>MAX_NATIVE_JOB_BYTES)
                throw Error('Frozen opponent job definition is unavailable.');
            const job=JSON.parse(fs.readFileSync(sourceJob,'utf8'));
            if(job.job_id!==opponent.job_id||!SHA.test(String(job.runtime_version||''))||
                typeof job.trainer_source!=='string')
                throw Error('Frozen opponent job identity or immutable runtime is unavailable.');
            const sourceAbi=installedPolicyAbi(path.dirname(job.trainer_source),installedRoot,job.runtime_version);
            if(sourceAbi.abi!==currentPolicyAbi)
                throw Error('Frozen opponent belongs to an incompatible Bees observation/action policy ABI.');
            const completed=path.join(sourceRoot,'checkpoint-evaluations','completed',opponent.model_sha256,'model.onnx');
            const baseline=path.join(sourceRoot,'checkpoint-evaluations','baseline','model.onnx');
            const saved=path.join(sourceRoot,'saved-evaluation-opponents',opponent.model_sha256,'model.onnx');
            let source=[completed,baseline,saved].find(file=>fs.existsSync(file)&&
                fs.realpathSync(file)===file&&fs.statSync(file).isFile()&&fileHash(file)===opponent.model_sha256);
            let step;
            if(!source) {
                const receipt=checkpointForJob(opponent.job_id,job.lineage_root_id||job.job_id);
                if(receipt.sha256!==opponent.model_sha256)
                    throw Error('Frozen checkpoint opponent is no longer available on this machine.');
                source=receipt.model;
                step=receipt.steps_completed;
            }else if(resolveEvaluation) {
                const identity=path.join(path.dirname(source),'snapshot.json');
                if(fs.realpathSync(identity)!==identity||!fs.statSync(identity).isFile()||
                    fs.statSync(identity).size>4096)
                    throw Error('Frozen opponent checkpoint coordinate is unavailable.');
                const snapshot=JSON.parse(fs.readFileSync(identity,'utf8'));
                if(snapshot.schema_version!==1||snapshot.model_sha256!==opponent.model_sha256)
                    throw Error('Frozen opponent checkpoint coordinate differs from its model.');
                step=snapshot.step;
            }
            if(resolveEvaluation) {
                if(!Number.isSafeInteger(step)||step<0)
                    throw Error('Frozen opponent checkpoint has no verified training coordinate.');
                const stages=job.curriculum?.stages;
                const stage=stages?.find(s=>step<s.end_step)||stages?.at(-1);
                if(stages?.length&&(!stage||!Array.isArray(stage.environment_args)))
                    throw Error('Frozen opponent resolved curriculum is unavailable.');
                const args=stripMetricLoggingArgs(stage?.environment_args??job.environment_args)
                    .filter(arg=>!arg.toLowerCase().startsWith('--rl-scenario-seed'));
                environments[opponent.model_sha256]=validateEnvironmentArgs(args);
            }
            const target=path.join(destination,opponent.model_sha256+'.onnx');
            fs.copyFileSync(source,target,fs.constants.COPYFILE_EXCL);
            if(fileHash(target)!==opponent.model_sha256)
                throw Error('Frozen checkpoint opponent changed while copying.');
            fs.chmodSync(target,0o400);
        }
        return environments;
    }

    function evaluationEnvironment(job,opponent) {
        return (opponent.startsWith('frozen:')?job.evaluation_opponent_environments?.[opponent.slice(7)]:null)
            ??job.evaluation_definition.environment_args;
    }

    function evaluationJob(context) {
        if(context?.project_id!=='bees_native'||
            !UUID.test(String(context.dispatch_id||''))||
            !Object.values(BEES_FINAL_SUITES).includes(context.suite_id))
            throw Error('Invalid Bees evaluation dispatch or suite.');
        const root=jobPath(artifacts,context);
        const input=path.join(root,'job.json');
        if(fs.realpathSync(input)!==input||fs.statSync(input).size>MAX_NATIVE_JOB_BYTES)
            throw Error('Frozen Bees evaluation job is unavailable.');
        const job=JSON.parse(fs.readFileSync(input,'utf8'));
        const suite=BEES_FINAL_SUITES[job.evaluation_profile];
        if(job.job_id!==context.job_id||suite!==context.suite_id||
            job.runtime_version!==context.frozen_parameters?.runtime_version||
            job.game_sha256!==context.frozen_parameters?.worker_sha256||
            job.game_identity_version===2&&
                job.game_payload_sha256!==context.frozen_parameters?.worker_payload_sha256||
            (job.evaluation_seed??job.seed)!==
                (context.frozen_parameters?.evaluation_seed??context.frozen_parameters?.seed)||
            job.evaluation_matches!==(context.frozen_parameters?.evaluation_matches??8)||
            (job.curriculum_evaluation_opponents??0)!==(context.frozen_parameters?.curriculum_evaluation_opponents??0)||
            (job.opponent_snapshot_interval??0)!==(context.frozen_parameters?.opponent_snapshot_interval??0)||
            (job.opponent_snapshot_on_stage_change??1)!==(context.frozen_parameters?.opponent_snapshot_on_stage_change??1)||
            job.curriculum_evaluation_opponents&&JSON.stringify(job.curriculum??null)!==JSON.stringify(
                context.frozen_parameters.curriculum?resolveCurriculum(context.frozen_parameters.environment_args??[],context.frozen_parameters.curriculum):null)||
            job.curriculum_evaluation_opponents&&!job.curriculum&&
                JSON.stringify(job.environment_args)!==JSON.stringify(validateEnvironmentArgs(context.frozen_parameters.environment_args??[]))||
            (job.evaluation_profile==='design-v1'&&JSON.stringify(validateDefinition(job))!==
                JSON.stringify(validateDefinition(context.frozen_parameters))))
            throw Error('Bees evaluation suite differs from its frozen job.');
        const definition=canonicalEvaluation(job,suite);
        return {root,job,suite,definition,
            suiteHash:crypto.createHash('sha256').update(definition,'utf8').digest('hex')};
    }

    function canonicalEvaluation(job,suite) {
        return JSON.stringify({
            suite_id:suite,profile:job.evaluation_profile,
            matches_per_case:job.evaluation_matches,seed:job.evaluation_seed??job.seed,
            ...(job.evaluation_profile==='design-v1'?canonicalConditions(job.curriculum_evaluation_context
                ?job.evaluation_definition:validateDefinition(job)):{}),
            ...(job.curriculum_evaluation_context?{
                curriculum_stage:job.curriculum_evaluation_context.stage,
                opponent_stages:job.curriculum_evaluation_context.opponents.map(o=>o.completed_stage),
            }:{}),
            ...(job.evaluation_opponent_environments?{opponent_environment_sha256:Object.fromEntries(
                Object.entries(job.evaluation_opponent_environments).map(([sha,args])=>[
                    sha,crypto.createHash('sha256').update(JSON.stringify(args)).digest('hex')]))}:{}),
            game_sha256:job.game_sha256,
            ...(job.game_identity_version===2?{
                game_payload_sha256:job.game_payload_sha256,
            }:{}),
            evaluator_sha256:job.evaluator_sha256,
            evaluator_core_sha256:job.evaluator_core_sha256,
            opponent_script_sha256:job.opponent_script_sha256,
            runtime_sha256:job.runtime_version,
        });
    }

    function curriculumEvaluationJob(root,job,chosen) {
        if(!job.curriculum_evaluation_opponents)return job;
        const read=(file,limit)=>{
            if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||fs.statSync(file).size>limit)
                throw Error('Invalid immutable curriculum evaluation context file.');
            return JSON.parse(fs.readFileSync(file,'utf8'));
        };
        const identity=read(path.join(chosen.dir,'snapshot.json'),4096);
        const file=path.join(chosen.dir,'evaluation-context.json');
        const data=read(file,65536);
        const stages=job.curriculum?.stages??[{start_step:0,environment_args:job.environment_args??[]}];
        if(identity.schema_version!==1||identity.model_sha256!==chosen.sha||identity.step!==chosen.step||
            identity.evaluation_context_sha256!==fileHash(file)||
            data.schema_version!==1||!Number.isSafeInteger(data.stage)||data.stage<1||
            data.stage>stages.length||
            stages[data.stage-1].start_step>chosen.step||
            JSON.stringify(data.environment_args)!==JSON.stringify(stages[data.stage-1].environment_args
                .filter(arg=>!arg.toLowerCase().startsWith('--rl-scenario-seed')))||
            !Array.isArray(data.opponents)||data.opponents.length<1||data.opponents.length>64)
            throw Error('Curriculum evaluation snapshot differs from its frozen stage or identity.');
        const seen=new Set();
        for(const o of data.opponents) {
            if(!o||Object.keys(o).sort().join(',')!=='completed_stage,model_sha256,step'||
                (o.completed_stage!==null&&(!Number.isSafeInteger(o.completed_stage)||
                    o.completed_stage<0||o.completed_stage>=data.stage))||
                !Number.isSafeInteger(o.step)||o.step<0||o.step>chosen.step||
                !SHA.test(String(o.model_sha256||''))||seen.has(o.model_sha256))
                throw Error('Invalid curriculum evaluation opponent.');
            seen.add(o.model_sha256);
            const periodic=path.join(root,'curriculum-opponents','step-'+o.step);
            const periodicRow=o.completed_stage===null&&fs.existsSync(path.join(periodic,'identity.json'))
                ?read(path.join(periodic,'identity.json'),4096):null;
            const isPeriodic=periodicRow&&periodicRow.model_sha256===o.model_sha256;
            const saved=o.completed_stage===null&&!isPeriodic;
            const dir=isPeriodic?periodic:saved?path.join(root,'saved-evaluation-opponents',o.model_sha256):
                path.join(root,'curriculum-opponents','stage-'+String(o.completed_stage).padStart(3,'0'));
            const stored=read(path.join(dir,saved?'snapshot.json':'identity.json'),4096);
            const model=path.join(dir,'model.onnx');
            if((saved?stored.schema_version!==1:stored.completed_stage!==o.completed_stage)||stored.step!==o.step||
                stored.model_sha256!==o.model_sha256||fs.realpathSync(model)!==model||
                !fs.statSync(model).isFile()||fileHash(model)!==o.model_sha256)
                throw Error('Curriculum evaluation opponent bytes or boundary identity changed.');
        }
        return {...job,curriculum_evaluation_context:data,
            evaluation_definition:{environment_args:data.environment_args,opponents:data.opponents,faction_balanced:true}};
    }
    // Keep all frozen job and player paths identical on both sides of the
    // container boundary. The host interpreter only prepares/validates source
    // artifacts; the learner and GPU proof use the approved image interpreter.
    const docker=dockerImage?{
        image:dockerImage,workdir:artifacts,uid:process.getuid(),gid:process.getgid(),
        remote_host_network:true,
        mounts:[
            {host:artifacts,target:artifacts,readonly:false},
            {host:path.dirname(worker),target:path.dirname(worker),readonly:true},
            ...(key?[{host:key.path,target:key.path,readonly:true}]:[]),
        ],
        env:{HOME:'/tmp',XDG_CACHE_HOME:'/tmp/bees-cache',
            XDG_CONFIG_HOME:'/tmp/bees-config',PYTHONDONTWRITEBYTECODE:'1',
            MPLCONFIGDIR:'/tmp/bees-matplotlib',
            ...(['0','1'].includes(process.env.BEES_HUB_PPO_PROFILE)
                ?{BEES_HUB_PPO_PROFILE:process.env.BEES_HUB_PPO_PROFILE}:{}),
            // Prevent forced early ROCm SDK registration in the supervisor
            // and its spawned learner. See pytorch/pytorch#182373.
            ROCPROFILER_SET_ROCPROFILER_REGISTER_LIBRARY:'0'},
    }:null;
    return {
        executable:docker?'/opt/bees-venv/bin/python':python,
        cwd:docker?artifacts:project,stop_policy:'interrupt-main',
        ...(docker?{docker}:{}),
        ...(localCollectorPipeline?{gpu_dual_execution:'split-ppo'}:{}),
        offline_training_settings:fs.existsSync(path.join(path.dirname(worker),'bees-training-settings.json')),
        checkpoint_stop_file(context) {
            return path.join(jobPath(artifacts,context),'stop.request');
        },
        design_catalog:{bees_native:{version:1,native_job_protocol:protocol,
            worker_sha256:approved.worker_sha256,
            runtime_version:approved.runtime_version,
            trainer_sha256:approved.trainer_sha256,
            worker_payload_sha256:approved.worker_payload_sha256,
            compatible_opponent_runtimes:[...compatibleOpponentRuntimes].sort(),
            ...(runnerSource.includes('LOCAL_TO_WAN_CONTINUATION = True')?{local_to_wan_continuation:true}:{}),
            ...(runnerSource.includes('WAN_TO_LOCAL_CONTINUATION = True')?{wan_to_local_continuation:true}:{}),
            ...(historicalCheckpointPool?{historical_checkpoint_pool:true}:{}),
            ...(factionEvaluation?{faction_balanced_evaluation:true}:{}),
            ...(curriculumSampling?{curriculum_experience_sampling:true}:{}),
            ...(curriculumEvaluation?{curriculum_opponent_pools:true}:{}),
            ...(key?{wan_key_fingerprint:key.fingerprint,
                wan_release_sha256:approved.wan_release_sha256,
                ...(tailnetHost?{wan_tailnet_host:tailnetHost,wan_broker_port:port}:{})}:{}),
            fields:[...DESIGN_FIELDS,...hyperFields,...(curriculumOpponents?[
                {key:'curriculum_training_opponents',label:'Automatic training opponent limit (0 = manual)',
                    section:'training',type:'integer',default:0,min:0,max:64},
            ]:[]),...(periodicOpponents?[
                {key:'opponent_snapshot_interval',label:'Opponent snapshot interval (steps; 0 = off)',
                    section:'training',type:'integer',default:0,min:0,max:100000000000},
                {key:'opponent_snapshot_on_stage_change',label:'Snapshot opponents on curriculum change (1 = on, 0 = off)',
                    section:'training',type:'integer',default:1,min:0,max:1},
            ]:[]),...(localCollectorPipeline?[
                {key:'local_collectors',label:'Local collector processes (-1 = automatic, 0 = inline)',
                    section:'environment',type:'integer',default:-1,min:-1,max:8},
                {key:'inference_device',label:'Policy inference device',
                    section:'training',type:'enum',default:'auto',options:['auto','learner','cpu','separate']},
                {key:'max_policy_lag',label:'Maximum collector policy lag (0 = unlimited)',
                    section:'training',type:'integer',default:0,min:0,max:32},
            ]:[])].map(field=>field.key==='evaluation_profile'&&designEvaluation
                ?{...field,options:[...field.options,'design-v1']}:field.key==='envs'&&localCollectorPipeline
                ?{...field,label:'Parallel Unity environments (0 = automatic)',min:0,max:512,default:0}:{...field}),
            metric_catalog:{base:[...METRICS,...(gameplay?GAMEPLAY_METRICS.filter(name=>shipTypeGameplay||!SHIP_TYPE_METRICS.includes(name)):[])]}}},
        gpu_verify_args(parameters,context) {
            const ids=context.gpu_pci_addresses||[context.gpu_pci_address];
            if(parameters?.device!=='cuda'||!Array.isArray(ids)||ids.length<1||ids.length>2||
                new Set(ids).size!==ids.length||ids.some(p=>!PCI.test(String(p)))||
                ids.length===2&&(!localCollectorPipeline||parameters.inference_device!=='separate'))
                throw Error('Bees GPU qualification requires a pinned ROCm PCI set.');
            return ['-B',path.join(docker?pinned.root:__dirname,
                'experiment_hub_tinybrains_rocm_verify.py'),...ids];
        },
        // Both training and Unity worker hashes are carried in every saved
        // configuration and remain independently verified at machine Start.
        bees_native_versions:{...approved},
        artifact_export_dir(jobId) {
            if(!UUID.test(String(jobId)))throw Error('Invalid Bees native export identity.');
            return path.join(artifacts,jobId);
        },
        recover_checkpoint(context) {return recoverCheckpoint(context);},
        checkpoint_ready(context) {checkpoint(context);return true;},
        model_checkpoint_sha256(context) {return checkpoint(context).sha256;},
        evaluation_suites:Object.entries(BEES_FINAL_SUITES).filter(([key])=>key!=='design-v1'||designEvaluation).map(([,id])=>id),
        readEvaluationBacklog(context) {
            const {root,job}=evaluationJob(context);
            return job.evaluation_schedule?.external===true?hasPendingExternalEvaluation(root):null;
        },
        readBaselineCheckpoint(context) {
            const {root}=evaluationJob(context);
            const directory=path.join(root,'checkpoint-evaluations','baseline');
            if(!fs.existsSync(directory))return null;
            if(fs.realpathSync(directory)!==directory||!fs.statSync(directory).isDirectory())
                throw Error('Bees baseline checkpoint directory is redirected.');
            const identity=path.join(directory,'snapshot.json'),model=path.join(directory,'model.onnx');
            if(fs.realpathSync(identity)!==identity||!fs.statSync(identity).isFile()||
                fs.statSync(identity).size>4096||fs.realpathSync(model)!==model||
                !fs.statSync(model).isFile()||fs.statSync(model).size<1)
                throw Error('Invalid Bees baseline checkpoint files.');
            const snapshot=JSON.parse(fs.readFileSync(identity,'utf8'));
            if(snapshot.schema_version!==1||!SHA.test(String(snapshot.model_sha256||''))||
                !Number.isSafeInteger(snapshot.step)||snapshot.step<0||
                (!context.continuation_of_job_id&&snapshot.step!==0)||
                fileHash(model)!==snapshot.model_sha256)
                throw Error('Bees baseline checkpoint identity changed.');
            return {checkpoint_sha256:snapshot.model_sha256,steps_completed:snapshot.step};
        },
        readEvaluation(context) {
            let {root,job,suite,definition,suiteHash}=evaluationJob(context);
            const complete=path.join(root,'checkpoint-evaluations','completed');
            const snapshots=()=>{
                if(!fs.existsSync(complete))return [];
                if(fs.realpathSync(complete)!==complete)
                    throw Error('Bees checkpoint evaluation directory is redirected.');
                return fs.readdirSync(complete,{withFileTypes:true}).filter(entry=>
                    entry.isDirectory()&&!entry.isSymbolicLink()&&SHA.test(entry.name))
                    .map(entry=>{
                        const dir=path.join(complete,entry.name);
                        const file=path.join(dir,'snapshot.json');
                        if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||
                            fs.statSync(file).size>4096)
                            throw Error('Invalid Bees completed snapshot identity.');
                        const snapshot=JSON.parse(fs.readFileSync(file,'utf8'));
                        if(snapshot.schema_version!==1||snapshot.model_sha256!==entry.name||
                            !Number.isSafeInteger(snapshot.step)||snapshot.step<0)
                            throw Error('Bees completed checkpoint identity changed.');
                        return {dir,sha:entry.name,step:snapshot.step};
                    }).sort((a,b)=>a.step-b.step||a.sha.localeCompare(b.sha));
            };
            let chosen,receipt;
            if(context.state==='running'||context.checkpoint_history===true) {
                const rows=snapshots();
                const prior=rows.findIndex(row=>row.sha===context.evaluation_archive_ack);
                // The next result is not presented until the preceding
                // observation has reached the durable Hub evaluation archive.
                chosen=rows[prior+1];
                if(!chosen)return null;
            }else {
                receipt=checkpoint(context);
                if(receipt.sha256!==context.final_checkpoint_sha256)return null;
                chosen=snapshots().find(row=>row.sha===receipt.sha256)||
                    {dir:path.join(root,'evaluations'),sha:receipt.sha256,
                        step:receipt.steps_completed};
            }
            const summary=path.join(chosen.dir,'summary.json');
            if(!fs.existsSync(summary))return null;
            if(fs.realpathSync(summary)!==summary||
                !fs.statSync(summary).isFile()||fs.statSync(summary).size>524288)
                throw Error('Bees evaluation summary is redirected or oversized.');
            const summaryHash=fileHash(summary);
            const data=JSON.parse(fs.readFileSync(summary,'utf8'));
            const model=chosen.dir===path.join(root,'evaluations')
                ?receipt.model:path.join(chosen.dir,'model.onnx');
            if(fs.realpathSync(model)!==model||fileHash(model)!==chosen.sha)
                throw Error('Bees evaluation model bytes differ from the selected checkpoint.');
            if(job.curriculum_evaluation_opponents) {
                job=curriculumEvaluationJob(root,job,chosen);
                definition=canonicalEvaluation(job,suite);
                suiteHash=crypto.createHash('sha256').update(definition,'utf8').digest('hex');
            }
            const cases=casesFor(job);
            const balanced=job.evaluation_definition?.faction_balanced===true;
            const multiplier=balanced?2:1;
            const factionTotals=Object.fromEntries(['bee','human'].map(f=>[f,{matches:0,wins:0,draws:0,losses:0,timeouts:0}]));
            if(data.schema_version!==1||data.job_id!==job.job_id||
                data.profile!==job.evaluation_profile||data.model_sha256!==chosen.sha||
                (chosen.step!==undefined&&data.steps_completed!==chosen.step)||
                data.case_count!==cases.length||!Array.isArray(data.cases)||
                data.cases.length!==cases.length)
                throw Error('Bees checkpoint evaluation inventory is inconsistent.');
            const totals={matches:0,wins:0,draws:0,losses:0,timeouts:0};
            const shipTotals=new Map();
            let shipGroups=0,proofGroups=0;
            for(const [index,[label,opponent]] of cases.entries()) {
                const item=data.cases[index];
                if(item?.case!==label||item.opponent!==opponent||item.matches!==job.evaluation_matches*multiplier)
                    throw Error('Bees checkpoint evaluation case is not the frozen scenario.');
                // New evaluators partition each case into a fixed number of seeded
                // streams. Old immutable checkpoints retain their single report.
                const partitioned=Array.isArray(item.groups);
                const groupCount=partitioned?Math.min(16,job.evaluation_matches):1;
                if(partitioned&&item.groups.length!==groupCount)
                    throw Error('Bees benchmark match group inventory is incomplete.');
                const groups=partitioned?item.groups:[item];
                const caseTotals={matches:0,wins:0,draws:0,losses:0,timeouts:0};
                const used=new Set();
                const caseFactions=Object.fromEntries(['bee','human'].map(f=>[f,{matches:0,wins:0,draws:0,losses:0,timeouts:0}]));
                for(const [shard,group] of groups.entries()) {
                    const expectedMatches=multiplier*(partitioned?
                        Math.floor(job.evaluation_matches/groupCount)+(shard<job.evaluation_matches%groupCount?1:0):
                        job.evaluation_matches);
                    const row=job.curriculum_evaluation_context?.opponents[index];
                    const seedIndex=row?row.completed_stage===null?
                        65+parseInt(row.model_sha256.slice(0,8),16):row.completed_stage:index;
                    const expectedSeed=((job.evaluation_seed??job.seed)+131071+seedIndex*65537+
                        (partitioned?shard*104729:0))%2147483648;
                    if(group?.case!==label||group.opponent!==opponent||
                        group.matches!==expectedMatches||used.has(group.report_file)||
                        !SHA.test(String(group.report_sha256||''))||
                        !/^[A-Za-z0-9_-]+\.json$/.test(String(group.report_file||'')))
                        throw Error('Bees benchmark match group does not match the frozen scenario.');
                    used.add(group.report_file);
                    const file=path.join(chosen.dir,group.report_file);
                    if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||
                        fs.statSync(file).size>4194304||fileHash(file)!==group.report_sha256)
                        throw Error('Bees benchmark case report changed.');
                    const proof=JSON.parse(fs.readFileSync(file,'utf8'));
                    if(proof.schema_version!==1||proof.run_id!==job.job_id||
                        proof.candidate_sha256!==chosen.sha||
                        proof.environment_executable_sha256!==job.game_sha256||
                        (job.game_identity_version===2&&proof.build_id!==job.game_payload_sha256)||
                        proof.evaluation_code_sha256!==job.evaluator_core_sha256||
                        (opponent.startsWith('frozen:')?
                            proof.opponent_kind!=='onnx'||proof.opponent_sha256!==opponent.slice(7):
                            proof.opponent_script_sha256!==job.opponent_script_sha256||proof.opponent_path!=='scripted:'+opponent)||
                        (job.evaluation_profile==='design-v1'&&
                            JSON.stringify(proof.benchmark?.env_args)!==JSON.stringify(evaluationEnvironment(job,opponent)))||
                        proof.benchmark?.id!=='bees-native-'+label.replaceAll('_','-')||
                        proof.benchmark?.seed!==expectedSeed||proof.benchmark?.matches!==expectedMatches)
                        throw Error('Bees benchmark proof differs from its frozen model, runtime or scenario.');
                    for(const key of Object.keys(caseTotals)) {
                        if(!Number.isSafeInteger(group[key])||group[key]<0||
                            group[key]>group.matches||proof.metrics?.[key]!==group[key])
                            throw Error('Bees checkpoint evaluation outcome is invalid.');
                        caseTotals[key]+=group[key];
                    }
                    if(balanced) {
                        if(proof.benchmark?.faction_balanced!==true)throw Error('Missing balanced faction benchmark proof.');
                        for(const faction of ['bee','human']) {
                            const row=proof.faction_outcomes?.[faction];
                            const recorded=group.faction_outcomes?.[faction];
                            if(!row||!recorded||row.matches!==expectedMatches/2||
                                row.wins+row.losses+row.draws!==row.matches||row.timeouts>row.draws)
                                throw Error('Invalid faction-specific benchmark proof.');
                            for(const key of Object.keys(caseTotals)) {
                                if(!Number.isSafeInteger(row[key])||row[key]<0||row[key]>row.matches||recorded[key]!==row[key])
                                    throw Error('Faction outcome count differs from proof.');
                                caseFactions[faction][key]+=row[key];
                            }
                        }
                        for(const key of Object.keys(caseTotals))
                            if(proof.faction_outcomes.bee[key]+proof.faction_outcomes.human[key]!==group[key])
                                throw Error('Faction outcomes differ from benchmark group totals.');
                    }
                    proofGroups++;
                    if(proof.ship_outcomes!==undefined) {
                        const ships=proof.ship_outcomes;
                        if(!ships||typeof ships!=='object'||Array.isArray(ships)||
                            !Object.keys(ships).length||Object.keys(ships).length>64)
                            throw Error('Invalid ship-type benchmark evidence.');
                        const coverage={bee:0,human:0};
                        for(const [name,row] of Object.entries(ships)) {
                            const faction=name.split('_')[0];
                            if(!/^(bee|human)_[a-z][a-z0-9]{0,23}$/.test(name)||!row||
                                Object.keys(row).sort().join(',')!=='hits,matches,shots,wins'||
                                !Object.values(row).every(n=>Number.isSafeInteger(n)&&n>=0)||
                                row.matches<1||row.matches>(balanced?expectedMatches/2:expectedMatches)||
                                row.wins>row.matches||row.wins>(balanced?proof.faction_outcomes[faction].wins:group.wins))
                                throw Error('Invalid ship-type benchmark counters.');
                            coverage[faction]+=row.matches;
                            const total=shipTotals.get(name)||{matches:0,wins:0,shots:0,hits:0};
                            for(const key of Object.keys(total))total[key]+=row[key];
                            shipTotals.set(name,total);
                        }
                        if(balanced&&(coverage.bee<expectedMatches/2||coverage.human<expectedMatches/2)||
                            coverage.bee+coverage.human<expectedMatches)
                            throw Error('Incomplete candidate ship-type benchmark coverage.');
                        shipGroups++;
                    }
                    if(group.wins+group.draws+group.losses!==group.matches||group.timeouts>group.draws)
                        throw Error('Bees benchmark match group outcome totals differ.');
                }
                for(const key of Object.keys(totals)) {
                    if(item[key]!==caseTotals[key])throw Error('Bees benchmark groups do not match case totals.');
                    totals[key]+=item[key];
                }
                if(balanced)for(const faction of ['bee','human'])for(const key of Object.keys(totals)) {
                    if(item.faction_outcomes?.[faction]?.[key]!==caseFactions[faction][key])
                        throw Error('Faction benchmark groups do not match case totals.');
                    factionTotals[faction][key]+=caseFactions[faction][key];
                }
                if(item.wins+item.draws+item.losses!==item.matches||item.timeouts>item.draws)
                    throw Error('Bees checkpoint evaluation outcome totals differ.');
            }
            for(const key of Object.keys(totals))
                if(data['total_'+key]!==totals[key])
                    throw Error('Bees checkpoint evaluation summary does not match case receipts.');
            if(shipGroups&&shipGroups!==proofGroups)
                throw Error('Incomplete ship-type evidence across evaluation groups.');
            if(fileHash(summary)!==summaryHash||fileHash(model)!==chosen.sha)
                throw Error('Bees evaluation files changed during verification.');
            return {
                schema_version:1,suite_id:suite,
                suite_sha256:suiteHash,
                suite_definition_canonical:definition,
                dispatch_id:context.dispatch_id,checkpoint_sha256:chosen.sha,
                trials:totals.matches,successes:totals.wins,
                runtime_sha256:job.runtime_version,
                evaluated_at:fs.statSync(summary).mtime.toISOString(),
                ...(Number.isSafeInteger(data.steps_completed)?
                    {steps_completed:data.steps_completed}:{}),
                metrics:{...(job.curriculum_evaluation_context?{
                    curriculum_evaluation_stage:{value:job.curriculum_evaluation_context.stage,unit:'count'},
                    curriculum_evaluation_opponents:{value:cases.length,unit:'count'},
                    ...Object.fromEntries(job.curriculum_evaluation_context.opponents.map((o,i)=>[
                        o.completed_stage===null?
                            'opponent_checkpoint_'+o.step+'_'+o.model_sha256.slice(0,8)+'_win_rate':
                            'opponent_stage_'+o.completed_stage+'_win_rate',
                        {value:data.cases[i].wins/data.cases[i].matches,unit:'ratio'},
                    ])),
                }:{}),...Object.fromEntries([...shipTotals].flatMap(([name,row])=>[
                    [name+'_matches',{value:row.matches,unit:'count'}],
                    [name+'_wins',{value:row.wins,unit:'count'}],
                    [name+'_shots',{value:row.shots,unit:'count'}],
                    [name+'_hits',{value:row.hits,unit:'count'}],
                    [name+'_win_rate',{value:row.wins/row.matches,unit:'ratio'}],
                    ...(row.shots?[ [name+'_hits_per_shot',{value:row.hits/row.shots,unit:'scalar'}] ]:[]),
                ])),...(balanced?Object.fromEntries(Object.entries(factionTotals).flatMap(([f,row])=>[
                    [f+'_match_count',{value:row.matches,unit:'count'}],
                    [f+'_win_count',{value:row.wins,unit:'count'}],
                    [f+'_loss_count',{value:row.losses,unit:'count'}],
                    [f+'_draw_count',{value:row.draws-row.timeouts,unit:'count'}],
                    [f+'_timeout_count',{value:row.timeouts,unit:'count'}],
                    [f+'_win_rate',{value:row.wins/row.matches,unit:'ratio'}],
                    [f+'_timeout_rate',{value:row.timeouts/row.matches,unit:'ratio'}],
                ])):{}),...(job.evaluation_outcomes_only===true?{
                    loss_count:{value:totals.losses,unit:'count'},
                    draw_count:{value:totals.draws-totals.timeouts,unit:'count'},
                    timeout_count:{value:totals.timeouts,unit:'count'},
                }:{
                    score_rate:{value:(totals.wins+0.5*(totals.draws-totals.timeouts))/totals.matches,unit:'ratio'},
                    timeout_rate:{value:totals.timeouts/totals.matches,unit:'ratio'},
                    draw_count:{value:totals.draws,unit:'count'},
                })},
            };
        },
        readEvaluationFailure(context) {
            const {root,job,suite,suiteHash}=evaluationJob(context);
            const failed=path.join(root,'checkpoint-evaluations','failed');
            const attempts=[];
            function read(directory,expectedSha,model,expectedStep) {
                const file=path.join(directory,'failure.json');
                if(!fs.existsSync(file))return;
                if(fs.realpathSync(file)!==file||!fs.statSync(file).isFile()||
                    fs.statSync(file).size>4096)
                    throw Error('Bees evaluation failure receipt is redirected or oversized.');
                const data=JSON.parse(fs.readFileSync(file,'utf8'));
                if(data.schema_version!==1||data.model_sha256!==expectedSha||
                    data.steps_completed!==expectedStep||
                    !Number.isSafeInteger(expectedStep)||expectedStep<0||
                    typeof data.attempted_at!=='string'||
                    !Number.isFinite(Date.parse(data.attempted_at))||
                    new Date(data.attempted_at).toISOString()!==data.attempted_at||
                    typeof data.reason!=='string'||!data.reason||
                    data.reason.length>160||data.reason.split(/\s+/).join(' ')!==data.reason)
                    throw Error('Invalid Bees failed evaluation attempt.');
                attempts.push({directory,model,data});
            }
            if(fs.existsSync(failed)) {
                if(fs.realpathSync(failed)!==failed)
                    throw Error('Bees failed evaluation directory is redirected.');
                for(const entry of fs.readdirSync(failed,{withFileTypes:true})) {
                    if(!entry.isDirectory()||entry.isSymbolicLink()||
                        !/^[a-f0-9]{64}-[a-f0-9]{32}$/.test(entry.name))continue;
                    const directory=path.join(failed,entry.name);
                    const identity=path.join(directory,'snapshot.json');
                    if(fs.realpathSync(identity)!==identity||!fs.statSync(identity).isFile()||
                        fs.statSync(identity).size>4096)
                        throw Error('Invalid Bees failed checkpoint snapshot.');
                    const snapshot=JSON.parse(fs.readFileSync(identity,'utf8'));
                    const sha=entry.name.slice(0,64);
                    if(snapshot.schema_version!==1||snapshot.model_sha256!==sha)
                        throw Error('Bees failed checkpoint snapshot identity changed.');
                    read(directory,sha,path.join(directory,'model.onnx'),snapshot.step);
                }
            }
            const finalDirectory=path.join(root,'evaluations');
            if(['finished','stopped'].includes(context.state)&&
                fs.existsSync(path.join(finalDirectory,'failure.json'))) {
                const receipt=checkpoint(context);
                if(receipt.sha256!==context.final_checkpoint_sha256)
                    throw Error('Final Bees failed evaluation differs from verified model.');
                const identity=JSON.parse(fs.readFileSync(path.join(root,'model.json'),'utf8'));
                read(finalDirectory,receipt.sha256,receipt.model,identity.steps_completed);
            }
            const key=row=>row.data.attempted_at+':'+row.data.model_sha256;
            attempts.sort((a,b)=>key(a).localeCompare(key(b)));
            const ack=context.evaluation_failure_archive_ack;
            const after=ack?ack.attempted_at+':'+ack.checkpoint_sha256:null;
            const next=attempts.find(row=>!after||key(row)>after);
            if(!next)return null;
            if(fs.realpathSync(next.model)!==next.model||
                !fs.statSync(next.model).isFile()||fileHash(next.model)!==next.data.model_sha256)
                throw Error('Bees failed evaluation model bytes changed.');
            return {
                schema_version:1,evaluation_status:'failed',
                project_id:'bees_native',job_id:job.job_id,dispatch_id:context.dispatch_id,
                suite_id:suite,suite_sha256:suiteHash,
                runtime_sha256:job.runtime_version,
                checkpoint_sha256:next.data.model_sha256,
                steps_completed:next.data.steps_completed,
                attempted_at:next.data.attempted_at,reason:next.data.reason,
            };
        },
        args(parameters,context) {
            jobPath(artifacts,context);
            if(protocol<MIN_NATIVE_JOB_PROTOCOL||protocol>HUB_NATIVE_JOB_PROTOCOL)
                throw Error('The selected Unity release contains an obsolete native runner. Rebuild and activate a current worker release.');
            const frozen=normalize(parameters,context,approved);
            if(fileHash(worker)!==approved.worker_sha256||
                fs.readFileSync(path.join(pinned.root,'bees-runtime-version.txt'),'utf8').trim()!==
                    approved.runtime_version||
                fileHash(trainer)!==approved.trainer_sha256||
                fileHash(training)!==approved.training_sha256||
                fileHash(runner)!==approved.runner_sha256||
                fileHash(evaluator)!==approved.evaluator_sha256||
                fileHash(evaluatorCore)!==approved.evaluator_core_sha256||
                fileHash(opponentScript)!==approved.opponent_script_sha256)
                throw Error('Installed Bees Unity worker or trainer changed after native adapter enrollment.');
            if(!fs.readFileSync(runner,'utf8').includes('METRIC_LOGGING_FLAG = '))
                throw Error('Activate a current Bees worker release with metric-controlled gameplay logging.');
            const metricLoggingMask=gameplayLoggingMask(context.metric_selection??null);
            if((metricLoggingMask&256)&&!shipTypeGameplay)
                throw Error('Per-ship training metrics require a rebuilt Bees Unity worker and current runtime release.');
            const parent=continuation(context,frozen);
            const monitor=context.evaluation_monitor,stop=context.evaluation_stop;
            const policy=monitor||stop;
            let schedule=null;
            if(frozen.curriculumEvaluationOpponents&&(!monitor||stop||monitor.suite_sha256||monitor.regression_alert?.stop_on_regression))
                throw Error('Automatic curriculum evaluation needs checkpoint monitoring, not a fixed suite fingerprint or evaluation Stop.');
            if(policy) {
                const suite=BEES_FINAL_SUITES[frozen.profile];
                if(!suite||[monitor,stop].filter(Boolean).some(rule=>
                    rule.all_of||rule.suite_id!==suite))
                    throw Error('Bees checkpoint evaluation requires the frozen scripted profile.');
                schedule={
                    every_n_checkpoints:monitor?.every_n_checkpoints??1,
                    min_seconds:(monitor?.min_minutes_between_evaluations??0)*60,
                    include_baseline:Boolean(monitor&&monitor.include_baseline!==false),
                    include_final:monitor?.include_final!==false,
                    cpu_threads:Math.max(1,Math.min(2,context.cpu_quota)),
                    // A job may own the entire host CPU lease. Its baseline
                    // and scheduled evaluations must not depend on another
                    // reservation becoming available. The existing inline
                    // evaluator runs asynchronously in this lease and drains
                    // its immutable queue before normal job completion.
                    // Historical frozen external schedules remain readable.
                    stop_on_regression:monitor?.regression_alert?.stop_on_regression===true,
                    stop_min_trials:stop?.min_trials??null,
                    stop_min_success_rate:stop?.min_success_rate??null,
                };
            }
            const root=jobPath(artifacts,context);
            const wan=frozen.wanActors>0;
            const currentRelease=release?
                pinnedWorkerRelease(releaseManifestPath,worker):null;
            if((currentRelease?.worker_payload_sha256??unityWorkerTreeSha256(worker))!==
                    approved.worker_payload_sha256||
                currentRelease&&currentRelease.release_sha256!==release.release_sha256||
                wan&&privateKey(key.path).fingerprint!==key.fingerprint)
                throw Error('Bees Unity player, release or private WAN key changed after enrollment.');
            fs.mkdirSync(root,{mode:0o700});
            const checkpointEnvironments=stageFrozenOpponents(root,frozen.evaluationDefinition?.opponents,
                'evaluation-opponents',fs.readFileSync(runner,'utf8').includes('evaluation_opponent_environments'));
            stageFrozenOpponents(root,frozen.historicalOpponents,'historical-opponents');
            const job={
                schema_version:wan?3:2,job_id:context.job_id,
                lineage_root_id:context.artifact_lineage_root_id,
                continuation_of_job_id:parent.parent_id,
                expected_parent_model_sha256:parent.model_sha256,
                expected_parent_checkpoint_sha256:parent.checkpoint_sha256,
                game_binary:worker,game_sha256:approved.worker_sha256,
                game_payload_sha256:approved.worker_payload_sha256,
                game_identity_version:2,
                runtime_version:approved.runtime_version,
                training_script:training,training_sha256:approved.training_sha256,
                trainer_source:trainer,trainer_sha256:approved.trainer_sha256,
                output_root:root,num_envs:frozen.envs,max_steps:frozen.maxSteps,
                seed:frozen.seed,device:frozen.device,
                hyperparameters:frozen.hyperparameters,
                ...(frozen.historicalOpponents.length?{historical_opponents:frozen.historicalOpponents}:{}),
                ...(frozen.curriculumTrainingOpponents?{curriculum_training_opponents:frozen.curriculumTrainingOpponents}:{}),
                ...(frozen.curriculumEvaluationOpponents?{curriculum_evaluation_opponents:frozen.curriculumEvaluationOpponents}:{}),
                ...(frozen.snapshotInterval?{opponent_snapshot_interval:frozen.snapshotInterval}:{}),
                ...(frozen.snapshotBoundary!==1?{opponent_snapshot_on_stage_change:frozen.snapshotBoundary}:{}),
                environment_args:frozen.environmentArgs,
                metric_logging_mask:metricLoggingMask,
                ...(frozen.curriculum?{curriculum:frozen.curriculum}:{}),
                expected_gpu_pci:context.gpu_pci_addresses??context.gpu_pci_address??null,
                ...(wan?{wan_actors:frozen.wanActors,wan_actor_slots:frozen.wanActorSlots,
                    wan_actor_capacity:frozen.wanActorCapacity,
                    wan_release_sha256:approved.wan_release_sha256,
                    wan_broker_port:port,
                    ...(tailnetHost?{wan_tailnet_host:tailnetHost}:{}),
                    wan_key_file:key.path,
                    wan_key_fingerprint:key.fingerprint}:{}),
                evaluation_profile:frozen.profile,
                ...(designEvaluation?{evaluation_outcomes_only:true}:{}),
                ...(frozen.evaluationDefinition?{evaluation_definition:frozen.evaluationDefinition}:{}),
                ...(Object.keys(checkpointEnvironments).length?{evaluation_opponent_environments:checkpointEnvironments}:{}),
                evaluation_matches:frozen.matches,
                evaluation_seed:frozen.evaluationSeed,
                checkpoint_interval:frozen.interval,
                ...(schedule?{evaluation_schedule:schedule}:{}),
                batch_inference:frozen.batching,
                ...(localCollectorPipeline?{local_collectors:frozen.localCollectors,
                    inference_device:frozen.inferenceDevice,max_policy_lag:frozen.maxPolicyLag,
                    cpu_quota:context.cpu_quota,auto_envs:frozen.autoEnvs}:{}),
                evaluator_script:evaluator,evaluator_sha256:approved.evaluator_sha256,
                evaluator_core:evaluatorCore,
                evaluator_core_sha256:approved.evaluator_core_sha256,
                opponent_script:opponentScript,
                opponent_script_sha256:approved.opponent_script_sha256,
            };
            const input=path.join(root,'job.json');
            const serialized=JSON.stringify(job,null,2)+'\n';
            if(Buffer.byteLength(serialized)>runnerJobLimit)
                throw Error(runnerJobLimit<MAX_NATIVE_JOB_BYTES
                    ?'The selected immutable Bees runner cannot read this large job definition. Activate a current runtime release.'
                    :'Frozen Bees job definition exceeds the 4 MiB reader limit.');
            fs.writeFileSync(input,serialized,{flag:'wx',mode:0o600});
            return ['-B',runner,'--job',input];
        },
        readProgress(context) {
            const root=jobPath(artifacts,context);
            const progress=path.join(root,'progress.json');
            let fd;
            try {
                if(fs.realpathSync(progress)!==progress)
                    throw Error('Native Bees progress path is redirected.');
                fd=fs.openSync(progress,'r');
                const stat=fs.fstatSync(fd);
                if(!stat.isFile()||stat.size<1||stat.size>MAX_PROGRESS_BYTES)
                    throw Error('Invalid Bees progress report size.');
                const bytes=Buffer.alloc(stat.size);
                if(fs.readSync(fd,bytes,0,bytes.length,0)!==bytes.length)
                    throw Error('Bees progress was modified during reading.');
                const value=JSON.parse(bytes.toString('utf8'));
                const summary=path.join(root,'evaluations','summary.json');
                try {
                    if(fs.realpathSync(summary)!==summary||
                        fs.statSync(summary).size>524288)
                        throw Error('Bees evaluation summary was redirected or is too large.');
                    const data=JSON.parse(fs.readFileSync(summary,'utf8'));
                    const receipt=checkpoint(context);
                    const trials=data.total_matches,wins=data.total_wins,
                        draws=data.total_draws,timeouts=data.total_timeouts,
                        losses=data.total_losses;
                    if(data.schema_version!==1||data.job_id!==context.job_id||
                        !Object.hasOwn(BEES_FINAL_SUITES,data.profile)||
                        data.model_sha256!==receipt.sha256||
                        ![trials,wins,draws,timeouts,losses].every(x=>
                            Number.isSafeInteger(x)&&x>=0)||
                        !trials||wins+draws+losses!==trials||timeouts>draws)
                        throw Error('Bees native evaluation totals are inconsistent.');
                    const cases=data.cases;
                    const requiredCases=data.profile==='design-v1'?data.cases?.length:data.profile==='scripted-coverage-v2'?48:4;
                    if(data.case_count!==requiredCases||!Array.isArray(cases)||
                        cases.length!==requiredCases)
                        throw Error('Bees evaluation case inventory is incomplete.');
                    const unique=new Set();
                    const totals={matches:0,wins:0,draws:0,losses:0,timeouts:0};
                    const byPlayers=new Map(),byMaps=new Map(),byOpponents=new Map();
                    const addBucket=(buckets,key,item)=>{
                        const bucket=buckets.get(key)||{matches:0,wins:0,draws:0,timeouts:0};
                        bucket.matches+=item.matches;
                        bucket.wins+=item.wins;
                        bucket.draws+=item.draws;
                        bucket.timeouts+=item.timeouts;
                        buckets.set(key,bucket);
                    };
                    for(const item of cases) {
                        if(!item||typeof item!=='object'||
                            typeof item.case!=='string'||unique.has(item.case)||
                            !(data.profile==='design-v1'?/^(pursuit|strafe|stationary|frozen:[a-f0-9]{64})$/.test(item.opponent):['pursuit','strafe'].includes(item.opponent))||
                            !Number.isSafeInteger(item.matches)||
                            item.matches<1||item.matches>(data.profile==='design-v1'?200:100))
                            throw Error('Malformed or duplicated Bees evaluation case.');
                        unique.add(item.case);
                        for(const key of Object.keys(totals)) {
                            if(!Number.isSafeInteger(item[key])||
                                item[key]<0||item[key]>item.matches)
                                throw Error('Invalid Bees evaluation case accounting.');
                            totals[key]+=item[key];
                        }
                        if(item.wins+item.draws+item.losses!==item.matches||
                            item.timeouts>item.draws)
                            throw Error('Bees evaluation case outcomes are inconsistent.');
                        if(data.profile==='scripted-coverage-v2') {
                            const match=/^p([1-6])_map(32|64|128|256)_(pursuit|strafe)$/
                                .exec(item.case);
                            if(!match||item.opponent!==match[3])
                                throw Error('Bees coverage case identity is invalid.');
                            addBucket(byPlayers,Number(match[1]),item);
                            addBucket(byMaps,Number(match[2]),item);
                            addBucket(byOpponents,match[3],item);
                        }
                    }
                    for(const key of Object.keys(totals))
                        if(totals[key]!==data['total_'+key])
                            throw Error('Bees evaluation case totals do not agree with the summary.');
                    if(data.profile==='scripted-coverage-v2'&&
                        (byPlayers.size!==6||byMaps.size!==4||byOpponents.size!==2||
                         [...byPlayers.values(),...byMaps.values(),...byOpponents.values()]
                             .some(x=>x.matches<1)))
                        throw Error('Bees evaluation player-count coverage is incomplete.');
                    const rate=(wins+0.5*(draws-timeouts))/trials;
                    const measured={
                        evaluation_matches:{value:trials,unit:'count'},
                        evaluation_cases:{value:requiredCases,unit:'count'},
                        evaluation_win_rate:{value:wins/trials,unit:'ratio'},
                        evaluation_timeout_rate:{value:timeouts/trials,unit:'ratio'},
                        evaluation_score_rate:{value:rate,unit:'ratio'},
                    };
                    for(const [players,item] of byPlayers) {
                        measured['evaluation_score_rate_'+players+'p']={
                            value:(item.wins+0.5*(item.draws-item.timeouts))/item.matches,
                            unit:'ratio',
                        };
                        measured['evaluation_timeout_rate_'+players+'p']={
                            value:item.timeouts/item.matches,unit:'ratio',
                        };
                    }
                    const score=item=>
                        (item.wins+0.5*(item.draws-item.timeouts))/item.matches;
                    for(const [size,item] of byMaps) {
                        measured['evaluation_score_rate_map'+size]={
                            value:score(item),unit:'ratio',
                        };
                        measured['evaluation_timeout_rate_map'+size]={
                            value:item.timeouts/item.matches,unit:'ratio',
                        };
                    }
                    for(const [opponent,item] of byOpponents) {
                        measured['evaluation_score_rate_'+opponent]={
                            value:score(item),unit:'ratio',
                        };
                    }
                    // New jobs archive outcomes only through readEvaluation.
                    const input=path.join(root,'job.json');
                    if(fs.realpathSync(input)!==input||fs.statSync(input).size>MAX_NATIVE_JOB_BYTES)
                        throw Error('Frozen Bees job is unavailable.');
                    if(JSON.parse(fs.readFileSync(input,'utf8')).evaluation_outcomes_only!==true) {
                        value.source_modified_at=fs.statSync(summary).mtime.toISOString();
                        value.metrics={...value.metrics,...measured};
                    }
                }catch(error) {
                    if(error.code!=='ENOENT')throw error;
                }
                // The candidate is an immutable, exportable ONNX artifact.
                // It is not an authorization to deploy or promote the network.
                const candidateDir=path.join(root,'policy-candidate');
                const candidateManifest=path.join(candidateDir,'manifest.json');
                try {
                    if(fs.realpathSync(candidateDir)!==candidateDir||
                        fs.realpathSync(candidateManifest)!==candidateManifest||
                        fs.statSync(candidateManifest).size>32768)
                        throw Error('Native Bees policy candidate is redirected or oversized.');
                    const published=JSON.parse(fs.readFileSync(candidateManifest,'utf8'));
                    const receipt=checkpoint(context);
                    // Historical terminal jobs belong to their own frozen
                    // job definition, not the newly activated worker release.
                    const input=path.join(root,'job.json');
                    if(fs.realpathSync(input)!==input||fs.statSync(input).size>MAX_NATIVE_JOB_BYTES)
                        throw Error('Bees frozen job definition is missing or redirected.');
                    const original=JSON.parse(fs.readFileSync(input,'utf8'));
                    if(original.job_id!==context.job_id||
                        (original.lineage_root_id||original.job_id)!==context.artifact_lineage_root_id)
                        throw Error('Bees candidate job identity changed.');
                    if(![1,2].includes(published.schema_version)||
                        published.kind!=='bees-unity-onnx-candidate'||
                        published.deployment_status!=='not-promoted'||
                        published.job_id!==context.job_id||
                        published.lineage_root_id!==context.artifact_lineage_root_id||
                        published.model_file!=='model.onnx'||
                        published.model_sha256!==receipt.sha256||
                        published.optimizer_checkpoint_sha256!==receipt.checkpoint_sha256||
                        published.unity_worker_sha256!==original.game_sha256||
                        (published.unity_worker_payload_sha256!==undefined&&
                            published.unity_worker_payload_sha256!==original.game_payload_sha256)||
                        (published.wan_release_sha256!==undefined&&
                            published.wan_release_sha256!==original.wan_release_sha256)||
                        published.runtime_version!==original.runtime_version)
                        throw Error('Native Bees policy candidate identity differs from its training job.');
                    const model=path.join(candidateDir,'model.onnx');
                    if(fs.realpathSync(model)!==model||
                        !fs.statSync(model).isFile()||
                        fs.statSync(model).size!==published.model_size_bytes||
                        fileHash(model)!==published.model_sha256)
                        throw Error('Native Bees exported policy model changed after publication.');
                    if(published.schema_version===2) {
                        const effective=path.join(candidateDir,'trainer.yaml');
                        if(published.training_step!==receipt.steps_completed||
                            published.training_config_file!=='trainer.yaml'||
                            !SHA.test(String(published.training_config_sha256||''))||
                            fs.realpathSync(effective)!==effective||
                            !fs.statSync(effective).isFile()||fs.statSync(effective).size>1048576||
                            fileHash(effective)!==published.training_config_sha256||
                            fileHash(path.join(root,'trainer.yaml'))!==published.training_config_sha256)
                            throw Error('Native Bees candidate effective trainer or training step changed.');
                    }
                    const evidence=published.evaluation;
                    if(evidence!==null) {
                        const summary=path.join(candidateDir,'evaluation-summary.json');
                        if(evidence?.file!=='evaluation-summary.json'||
                            !SHA.test(String(evidence.sha256||''))||
                            fs.realpathSync(summary)!==summary||
                            fileHash(summary)!==evidence.sha256)
                            throw Error('Native Bees policy candidate evaluation evidence changed.');
                    }
                    value.metrics={...value.metrics,
                        policy_candidate_ready:{value:1,unit:'count'}};
                    value.source_modified_at=fs.statSync(candidateManifest).mtime.toISOString();
                }catch(error) {
                    if(error.code!=='ENOENT')throw error;
                }
                return validateProgress(value,'bees_native');
            }catch(error) {
                if(error.code==='ENOENT')return null;
                throw error;
            }finally{
                if(fd!==undefined)fs.closeSync(fd);
            }
        },
    };
}
module.exports={createBeesNativeAdapter};
