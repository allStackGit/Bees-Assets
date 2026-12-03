'use strict';

const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const {spawnSync, execFile} = require('node:child_process');
const {promisify, isDeepStrictEqual} = require('node:util');
const execFileAsync = promisify(execFile);
const {validateProgress} = require('./experiment_hub_progress');
const {evaluationReader} = require('./experiment_hub_evaluation');
const {validateReleaseMeasurements,releaseProgressMetrics}=
    require('./experiment_hub_native_release_metrics');
const {validateSelection, validateCollectionSelection, validateCollectionManifest} =
    require('./experiment_hub_native_historical');

const PROJECT = 'bees_native';
const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const SHA256 = /^[a-f0-9]{64}$/;
// Keep Hub source stage selection aligned with native training sessions.
const MAX_TRAINING_ROUNDS = 99999;
const PCI = /^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/;
const ROCM_UUID = /^GPU-(?:[0-9a-f]{16}|[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})$/i;
const CUDA_UUID = /^GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const sha256 = data => crypto.createHash('sha256').update(data).digest('hex');

function trustedFile(file,{preserveInvocation=false}={}) {
    if (typeof file !== 'string' || !path.isAbsolute(file))
        throw Error('Native Bees requires absolute machine-local file paths.');
    const resolved = fs.realpathSync(file);
    if (!fs.statSync(resolved).isFile()) throw Error('Native Bees input is not a file.');
    // A Python venv may expose bin/python as a symlink to a system binary.
    // Executing the resolved target bypasses the venv's interpreter prefix
    // and can load the wrong Torch/MA-POCA packages. Preserve only its
    // approved invocation path; source, model and script pins stay canonical.
    return preserveInvocation ? path.resolve(file) : resolved;
}

// The Hub job config owns the whole executable training task, not just the
// top-level JSON. The scene, source collision assets and model worker must
// remain byte-identical between separate jobs and checkpoint continuations.
// A bundle-only learner has no local scene, by design; its collector bundle
// receipts prove their own physical input identity.
function nativeSourceDependencies(runFile, config) {
    const references = new Map();
    const pin = (value, key) => {
        if (typeof value !== 'string' || !value)
            throw Error('Native Bees requires an existing ' + key + ' file.');
        const file = trustedFile(path.resolve(path.dirname(runFile), value));
        references.set(file, sha256(fs.readFileSync(file)));
    };
    if (!Object.hasOwn(config, 'rollout_bundles')) {
        if (!Array.isArray(config.levels) || !config.levels.length)
            throw Error('Native Bees source run must contain physical Levels.');
        for (const level of config.levels)
            pin(level?.scene, 'Level scene');
    }
    for (const key of ['policy_worker', 'collision_matrix', 'stage_palette']) {
        if (config[key] != null) pin(config[key], key);
    }
    return references;
}


// The manifest is the complete runnable model set, not just the learner
// checkpoint. Resolve every slot against its declared digest before leasing
// compute or advertising a checkpoint as resumable. Reuse already-verified
// learner digests to avoid hashing the same large file twice.
function verifyModelDependencies(manifest, checked, checkpoint, learnerSlot) {
    const document = JSON.parse(fs.readFileSync(manifest, 'utf8'));
    if (document?.format !== 'bees-native-model-v1' ||
        document.abi_version !== 26 ||
        typeof document.policy_signature !== 'string' ||
        !Buffer.byteLength(document.policy_signature, 'utf8') ||
        Buffer.byteLength(document.policy_signature, 'utf8') > 8192 ||
        !Array.isArray(document.models) || !document.models.length)
        throw Error('Invalid native Bees v26 model manifest.');
    const slots = new Set();
    let learnerMatches = 0;
    let requiresGpuInference = false;
    let supportsGpuInference = false;
    for (const model of document.models) {
        if (!model || !Number.isSafeInteger(model.slot) || model.slot < 0 ||
            model.slot > 0xffffffff || slots.has(model.slot) ||
            !['mlagents', 'onnx', 'torchscript'].includes(model.backend) ||
            typeof model.path !== 'string' || !model.path ||
            !/^[a-f0-9]{64}$/.test(model.sha256))
            throw Error('Invalid native Bees model slot.');
        slots.add(model.slot);
        if (model.backend === 'onnx') {
            const providers = model.providers ?? ['CPUExecutionProvider'];
            if (!Array.isArray(providers) || !providers.length ||
                providers.some(provider => typeof provider !== 'string' || !provider))
                throw Error('Invalid native Bees ONNX inference providers.');
            // ONNX uses its highest-priority available provider. A CPU
            // primary with an optional GPU fallback is not a GPU allocation.
            const gpuProvider = providers[0] !== 'CPUExecutionProvider';
            requiresGpuInference ||= gpuProvider;
            supportsGpuInference ||= gpuProvider;
        } else {
            // Each native policy child sees at most one GPU (cuda:0),
            // including when the supervisor leases two physical GPUs.
            const device = model.device ?? 'cpu';
            if (!['cpu', 'cuda', 'cuda:0'].includes(device))
                throw Error('Native Bees inference device exceeds the supported single-GPU lease.');
            requiresGpuInference ||= device !== 'cpu';
            supportsGpuInference = true; // PyTorch can move the pinned weights to a leased GPU.
        }
        const artifact = path.resolve(path.dirname(manifest), model.path);
        let digest = checked.get(artifact);
        if (digest === undefined) {
            digest = sha256(fs.readFileSync(trustedFile(artifact)));
            checked.set(artifact, digest);
        }
        if (digest !== model.sha256)
            throw Error('Native Bees model artifact differs from its manifest.');
        if (learnerSlot === undefined || model.slot === learnerSlot) {
            if (model.backend === 'mlagents' && artifact === checkpoint)
                learnerMatches++;
            else if (learnerSlot === undefined)
                throw Error('Mixed native Bees models require an explicit learner slot.');
        }
    }
    if (learnerMatches !== (learnerSlot === undefined ? document.models.length : 1))
        throw Error('Native Bees learner slot does not reference the pinned ML-Agents checkpoint.');
    return {requiresGpuInference, supportsGpuInference};
}

// Each torchrun rank is an actual optimizer worker, not an inferred share
// of the Hub lease. Reconcile its placement, collective work and measured
// totals before a synchronized checkpoint can be advertised as complete.
function synchronizedOptimizerEvidence(metrics) {
    const syncs = metrics.optimizer_synchronized_minibatches;
    const workers = metrics.optimizer_gpu_per_device;
    const nodes = metrics.optimizer_gpu_nodes;
    const local = metrics.optimizer_gpu_local_workers;
    const count = nodes * local;
    if (!Number.isSafeInteger(nodes) || nodes < 1 || nodes > 8 ||
        ![1,2].includes(local) || count < 2 || count > 16 ||
        metrics.optimizer_gpu_workers !== count ||
        !Number.isSafeInteger(syncs) || syncs < 1 ||
        metrics.optimizer_masked_loss_normalizations !== syncs ||
        !SHA256.test(String(metrics.optimizer_gpu_model_consensus_sha256 || '')) ||
        (nodes > 1 && !SHA256.test(String(metrics.optimizer_global_input_sha256 || ''))) ||
        !['gloo', 'nccl'].includes(metrics.optimizer_gradient_backend) ||
        !Array.isArray(workers) || workers.length !== count)
        throw Error('Native Bees distributed checkpoint lacks complete synchronized optimizer evidence.');

    let totalThreads = 0;
    let totalInteropThreads = 0;
    let gradientSeconds = 0;
    let maskedSeconds = 0;
    let maxUpdateSeconds = 0;
    const perNode = Array.from({length:nodes},()=>({threads:0,interopThreads:0}));
    workers.forEach((worker,index) => {
        const nodeRank = Math.floor(index / local);
        const localRank = index % local;
        if (!worker || worker.rank !== index ||
            worker.node_rank !== nodeRank || worker.local_rank !== localRank ||
            worker.device !== 'cuda:' + localRank ||
            typeof worker.device_name !== 'string' || !worker.device_name ||
            worker.gradient_backend !== metrics.optimizer_gradient_backend ||
            worker.gradient_syncs !== syncs || worker.masked_loss_syncs !== syncs ||
            !Number.isSafeInteger(worker.torch_intraop_threads) ||
            worker.torch_intraop_threads < 1 ||
            !Number.isSafeInteger(worker.torch_interop_threads) ||
            worker.torch_interop_threads < 1 ||
            !Number.isFinite(worker.update_wall_seconds) ||
            worker.update_wall_seconds < 0 ||
            !Number.isFinite(worker.gradient_submission_wall_seconds) ||
            worker.gradient_submission_wall_seconds < 0 ||
            !Number.isFinite(worker.masked_loss_submission_wall_seconds) ||
            worker.masked_loss_submission_wall_seconds < 0 ||
            ['torch_cuda_process_peak_allocated_bytes',
                'torch_cuda_process_peak_reserved_bytes'].some(name =>
                !Number.isSafeInteger(worker[name]) || worker[name] < 0))
            throw Error('Invalid native GPU optimizer rank, node placement or work measurements.');
        totalThreads += worker.torch_intraop_threads;
        totalInteropThreads += worker.torch_interop_threads;
        perNode[nodeRank].threads += worker.torch_intraop_threads;
        perNode[nodeRank].interopThreads += worker.torch_interop_threads;
        gradientSeconds += worker.gradient_submission_wall_seconds;
        maskedSeconds += worker.masked_loss_submission_wall_seconds;
        maxUpdateSeconds = Math.max(maxUpdateSeconds,worker.update_wall_seconds);
    });
    const matches = (actual,expected) =>
        Number.isFinite(actual) &&
        Math.abs(actual-expected) <= 1e-9 * Math.max(1,Math.abs(expected));
    if (!matches(metrics.optimizer_gradient_submission_wall_seconds_sum,gradientSeconds) ||
        !matches(metrics.optimizer_masked_loss_submission_wall_seconds_sum,maskedSeconds) ||
        !matches(metrics.optimizer_gpu_update_wall_seconds_max,maxUpdateSeconds) ||
        metrics.optimizer_torch_intraop_threads !== workers[0].torch_intraop_threads ||
        metrics.optimizer_torch_interop_threads !== workers[0].torch_interop_threads)
        throw Error('Native Bees synchronized optimizer totals disagree with individual GPU ranks.');
    // New receipts report actual fused Adam on EACH rank. Historical runs
    // may omit this optional evidence; never invent activation from a GPU
    // busy percentage or assume that all accelerator ranks agree.
    if (metrics.optimizer_fused_adam_rank_count !== undefined) {
        const flags = workers.map(worker => worker.fused_adam_active);
        if (flags.some(value => value !== 0 && value !== 1) ||
            flags.reduce((total,value) => total + value,0) !==
                metrics.optimizer_fused_adam_rank_count ||
            (metrics.optimizer_fused_adam_active !== 0 &&
             metrics.optimizer_fused_adam_active !== 1) ||
            metrics.optimizer_fused_adam_active !== flags[0])
            throw Error('Native Bees fused Adam activation differs from its GPU-rank receipts.');
    }
    const graphNames = ['graph_captures','graph_replays','graph_skips',
        'graph_memory_skips','graph_full_replays','graph_adam_replays'];
    if (metrics.optimizer_graph_execution) {
        const source=metrics.optimizer_graph_execution;
        if (graphNames.some(key =>
            !Number.isSafeInteger(source[key]) || source[key]<0 ||
            !workers[0].graph_execution ||
            workers[0].graph_execution[key]!==source[key]) ||
            workers.some(worker => !worker.graph_execution ||
                graphNames.some(key => !Number.isSafeInteger(worker.graph_execution[key]) ||
                                       worker.graph_execution[key]<0)))
            throw Error('Native Bees GPU graph replay receipts are incomplete or inconsistent.');
    }
    return {totalThreads,totalInteropThreads,perNode};
}

// A local native round owns one elapsed rollout and one sequential MA-POCA
// learner. In a distributed imported round each collector has its OWN wall
// clock: the aggregation is occupied collector time, not fleet elapsed time.
// Only the native session's signed order-to-last-receipt window can supply
// fleet SPS. Preserve both valid scopes as separate typed Hub metrics.
function roundThroughputMeasurements(receipt, rollout, learner) {
    const result = {};
    if (!rollout) return result;
    const seconds = rollout.wall_seconds;
    const steps = rollout.successful_world_steps;
    const rows = rollout.successful_policy_rows;
    if (!Number.isFinite(seconds) || seconds <= 0 ||
        !Number.isSafeInteger(steps) || steps <= 0 ||
        !Number.isSafeInteger(rows) || rows <= 0)
        throw Error('Native round has invalid verified rollout timing.');
    const distributed = receipt.collection_orders != null ||
        rollout.collector_count != null;
    if (distributed) {
        result.rollout_independent_collector_wall_seconds_sum = {
            value: seconds, unit: 'seconds',
        };
        result.rollout_world_steps_per_collector_wall_second = {
            value: steps / seconds, unit: 'rate',
        };
        result.rollout_policy_rows_per_collector_wall_second = {
            value: rows / seconds, unit: 'rate',
        };
        // Collector seconds can overlap and are NOT the end-to-end fleet
        // denominator. Do not manufacture a training-round throughput.
    } else {
        result.rollout_world_steps_per_second = {
            value: steps / seconds, unit: 'rate',
        };
        result.rollout_policy_rows_per_second = {
            value: rows / seconds, unit: 'rate',
        };
        if (Number.isFinite(learner.total_wall_seconds) &&
            learner.total_wall_seconds > 0) {
            const total = seconds + learner.total_wall_seconds;
            result.training_round_input_steps_per_second = {
                value: learner.optimizer_input_steps / total, unit: 'rate',
            };
            result.training_round_world_steps_per_second = {
                value: steps / total, unit: 'rate',
            };
        }
    }
    return result;
}

// Optional observational rank counters. Use explicit units and bounded,
// known names; missing physical driver counters are never reported as zero.
// Physical busy/VRAM is whole-device usage, not exclusively the learner.
function optimizerResourceMeasurements(report, prefix, resources) {
    if (resources == null) return;
    if (resources.scope !== 'optimizer_rank_process_and_shared_physical_device' ||
        !Number.isFinite(resources.sample_interval_seconds) ||
        resources.sample_interval_seconds <= 0 ||
        !resources.samples || typeof resources.samples !== 'object' ||
        Array.isArray(resources.samples))
        throw Error('Invalid native optimizer resource sampling scope.');
    const emit = (name, value, unit) => {
        if (value == null) return;
        if (!Number.isFinite(value) || value < 0 || value > 1e12 ||
            (unit === 'count' && !Number.isSafeInteger(value)))
            throw Error('Invalid native optimizer resource measurement: '+name);
        report[prefix+name] = {value,unit};
    };
    emit('update_cpu_cores',resources.update_process_cpu_core_equivalents,'scalar');
    for (const [source,name,unit] of [
        ['process_resident_bytes','rss','mb'],
        ['physical_gpu_busy_pct','physical_gpu_busy_pct','scalar'],
        ['physical_gpu_used_vram_bytes','physical_gpu_vram','mb'],
        // Driver-backed ROCm card sensors, scoped to the actual HIP PCI
        // device. Missing Windows/NVIDIA counters remain unreported.
        ['physical_gpu_hwmon_power_watts','physical_gpu_power_watts','watts'],
        ['physical_gpu_hwmon_temp1_celsius','physical_gpu_temperature_celsius','scalar'],
        ['physical_gpu_hwmon_junction_celsius','physical_gpu_junction_celsius','scalar'],
        ['physical_gpu_nvml_power_watts','physical_gpu_power_watts','watts'],
        ['physical_gpu_nvml_temp_celsius','physical_gpu_temperature_celsius','scalar'],
    ]) {
        const sample = resources.samples[source];
        if (sample == null) continue;
        const {sample_count: count, sample_mean: mean, sample_peak: peak}=sample;
        if (!Number.isSafeInteger(count) || count < 1 ||
            !Number.isFinite(mean) || mean < 0 ||
            !Number.isFinite(peak) || peak < mean ||
            (source === 'physical_gpu_busy_pct' && peak > 100))
            throw Error('Invalid native optimizer resource sample aggregate: '+source);
        const divisor = unit === 'mb' ? 1048576 : 1;
        emit(name+(unit==='mb'?'_mean_mb':'_mean'),mean/divisor,unit);
        emit(name+(unit==='mb'?'_peak_mb':'_peak'),peak/divisor,unit);
        emit(name+'_samples',count,'count');
    }
    const highWater=resources.samples.process_peak_resident_bytes;
    if (highWater != null) {
        if (!Number.isSafeInteger(highWater.sample_count) || highWater.sample_count < 1 ||
            !Number.isFinite(highWater.observed_high_water) || highWater.observed_high_water < 0)
            throw Error('Invalid native optimizer peak resident memory.');
        emit('process_peak_rss_mb',highWater.observed_high_water/1048576,'mb');
    }
}

function learnerMeasurements(metrics) {
    const report = {};
    const add = (name, unit, value = metrics[name]) => {
        if (value != null) report[name] = {value, unit};
    };
    add('capture_read_and_validation_wall_seconds', 'seconds');
    add('capture_read_and_validation_cpu_seconds', 'seconds');
    add('trajectory_assembly_and_ingest_seconds', 'seconds', metrics.trajectory_assembly_and_ingest_wall_seconds);
    add('trajectory_ingest_cpu_seconds', 'seconds');
    add('trajectory_processing_cpu_seconds', 'seconds');
    add('optimizer_update_cpu_seconds', 'seconds');
    add('total_wall_seconds', 'seconds');
    add('total_cpu_seconds', 'seconds');
    for (const name of ['capture_peak_inflight_decisions', 'capture_peak_inflight_episodes',
        'empty_policy_terminal_boundaries',
        'capture_compact_opponent_decisions', 'capture_compact_opponent_boundaries',
        'episodes_without_policy_decisions', 'episodes_without_learner_decisions',
        'dynamic_policy_episodes', 'dynamic_policy_admissions',
        'dynamic_policy_admissions_without_decisions',
        'dynamic_policy_decision_phases_max',
        'dynamic_policy_decision_rows', 'dynamic_policy_learner_decision_rows',
        'dynamic_policy_peak_live_agents', 'recycled_policy_bindings',
        'capture_ungrouped_policy_decisions', 'reward_journal_events',
        'optimizer_torch_intraop_threads', 'optimizer_torch_interop_threads',
        'optimizer_fused_adam_active', 'optimizer_fused_adam_rank_count',
        'optimizer_cuda_graph_requested'])
        add(name, 'count');
    add('reward_journal_payload_bytes', 'bytes');
    add('optimizer_steps_per_update_second', 'rate');
    const graphNames = ['graph_captures','graph_replays','graph_skips',
        'graph_memory_skips','graph_full_replays','graph_adam_replays'];
    if (metrics.optimizer_graph_execution) {
        for (const name of graphNames) {
            const value=metrics.optimizer_graph_execution[name];
            if (!Number.isSafeInteger(value)||value<0)
                throw Error('Native Bees optimizer graph execution evidence is invalid.');
            report['optimizer_'+name]={value,unit:'count'};
        }
    }
    // The authoritative learner records sequential wall-clock phases.
    // Capture parsing and trajectory ingestion are SUBDIVISIONS of
    // trajectory processing, not additional time to add to the total.
    const elapsed = metrics.total_wall_seconds;
    const processing = metrics.trajectory_processing_wall_seconds;
    const update = metrics.optimizer_update_wall_seconds;
    const reading = metrics.capture_read_and_validation_wall_seconds;
    const ingest = metrics.trajectory_assembly_and_ingest_wall_seconds;
    if ([elapsed, processing, update, reading, ingest].every(
        value=>Number.isFinite(value) && value>=0) && elapsed>0 &&
        update>0 && processing+update<=elapsed &&
        reading+ingest<=processing) {
        const other = Math.max(0, elapsed-processing-update);
        for (const [name,value] of [
            ['learner_total_wall_seconds',elapsed],
            ['learner_trajectory_processing_wall_seconds',processing],
            ['learner_capture_read_wall_seconds',reading],
            ['learner_trajectory_ingest_wall_seconds',ingest],
            ['learner_ppo_update_wall_seconds',update],
            ['learner_initialization_publication_wall_seconds',other],
        ]) report[name]={value,unit:'seconds'};
        report.learner_trajectory_processing_wall_fraction={
            value:processing/elapsed,unit:'ratio',
        };
        report.learner_ppo_update_wall_fraction={
            value:update/elapsed,unit:'ratio',
        };
        report.learner_initialization_publication_wall_fraction={
            value:other/elapsed,unit:'ratio',
        };
        report.learner_optimizer_input_rows_per_update_second={
            value:metrics.optimizer_input_steps/update,unit:'rate',
        };
        report.learner_optimizer_input_rows_per_elapsed_second={
            value:metrics.optimizer_input_steps/elapsed,unit:'rate',
        };
        if (Number.isFinite(metrics.total_cpu_seconds) &&
            metrics.total_cpu_seconds>=0)
            report.learner_process_cpu_core_equivalents={
                value:metrics.total_cpu_seconds/elapsed,unit:'scalar',
            };
    }
    add('torch_cuda_process_peak_allocated_bytes', 'bytes');
    add('torch_cuda_process_peak_reserved_bytes', 'bytes');
    optimizerResourceMeasurements(report,'learner_',metrics.optimizer_update_resource_measurements);
    if (metrics.optimizer_gpu_workers != null) {
        const count=metrics.optimizer_gpu_workers;
        if (!Number.isSafeInteger(count) || count<0 || count>16)
            throw Error('Invalid native optimizer GPU worker count.');
        add('optimizer_gpu_workers','count');
        add('optimizer_gpu_nodes','count');
        add('optimizer_gpu_local_workers','count');
        if (count>1) {
            const {totalThreads,totalInteropThreads} = synchronizedOptimizerEvidence(metrics);
            add('optimizer_synchronized_minibatches','count');
            add('optimizer_masked_loss_normalizations','count');
            add('optimizer_masked_loss_submission_wall_seconds_sum','seconds');
            add('optimizer_gradient_submission_wall_seconds_sum','seconds');
            add('optimizer_gpu_update_wall_seconds_max','seconds');
            report.optimizer_gpu_total_intraop_threads={value:totalThreads,unit:'count'};
            report.optimizer_gpu_total_interop_threads={value:totalInteropThreads,unit:'count'};
            metrics.optimizer_gpu_per_device.forEach((worker,index)=>{
                for(const [name,value,unit] of [
                    ['update_wall_seconds',worker.update_wall_seconds,'seconds'],
                    ['gradient_submission_seconds',worker.gradient_submission_wall_seconds,'seconds'],
                    ['masked_loss_submission_seconds',worker.masked_loss_submission_wall_seconds,'seconds'],
                    ['intraop_threads',worker.torch_intraop_threads,'count'],
                    ['interop_threads',worker.torch_interop_threads,'count'],
                    ['peak_allocated_bytes',worker.torch_cuda_process_peak_allocated_bytes,'bytes'],
                    ['peak_reserved_bytes',worker.torch_cuda_process_peak_reserved_bytes,'bytes'],
                    // Actual per-rank dispatch, not an aggregate host load.
                    ...(worker.fused_adam_active === undefined ? [] :
                        [['fused_adam_active',worker.fused_adam_active,'count']]),
                    ...(worker.cuda_graph_requested === undefined ? [] :
                        [['cuda_graph_requested',worker.cuda_graph_requested,'count']]),
                ]) report['optimizer_gpu_'+index+'_'+name]={value,unit};
                if(worker.graph_execution) {
                    for(const name of graphNames) {
                        const value=worker.graph_execution[name];
                        if(!Number.isSafeInteger(value)||value<0)
                            throw Error('Native Bees GPU rank has invalid graph replay evidence.');
                        report['optimizer_gpu_'+index+'_'+name]={value,unit:'count'};
                    }
                }
                optimizerResourceMeasurements(report,'optimizer_gpu_'+index+'_',
                    worker.update_resource_measurements);
            });
        }
    }
    const missionDecisions = metrics.native_mission_learner_decisions;
    const verifiedDecisions = metrics.native_mission_learner_decision_rows_validated;
    const missionMix = metrics.native_mission_learner_decisions_by_kind;
    if (missionDecisions != null || verifiedDecisions != null || missionMix != null) {
        const oldKinds = ['demolition','escort','extraction','survival'];
        const declaredKinds = Object.keys(missionMix || {}).sort();
        if (!Number.isSafeInteger(missionDecisions) || missionDecisions < 0 ||
            !Number.isSafeInteger(verifiedDecisions) ||
            verifiedDecisions !== missionDecisions ||
            !missionMix || typeof missionMix !== 'object' || Array.isArray(missionMix) ||
            (declaredKinds.join(',') !== oldKinds.join(',') &&
             declaredKinds.join(',') !== [...oldKinds,'target_ship'].join(',')) ||
            Object.values(missionMix).some(n => !Number.isSafeInteger(n) || n < 0) ||
            Object.values(missionMix).reduce((a,b)=>a+b,0) !== missionDecisions)
            throw Error('Native Bees objective-bearing learner decisions disagree with real optimizer inputs.');
        add('native_mission_learner_decisions', 'count');
        add('native_mission_learner_decision_rows_validated', 'count');
        for (const kind of declaredKinds)
            report['native_mission_learner_decisions_' + kind] = {
                value: missionMix[kind], unit: 'count',
            };
    }
    if (metrics.refreshed_opponent_slot != null) {
        report.self_play_opponent_promotion = {value: 1, unit: 'count'};
        report.self_play_opponent_slot = {value: metrics.refreshed_opponent_slot, unit: 'count'};
    }

    const outcomes = metrics.training_outcomes;
    if (!outcomes || !outcomes.episodes) return report;
    const outcome = (name, unit) => {
        if (outcomes[name] != null) report['training_' + name] = {value: outcomes[name], unit};
    };
    for (const name of ['head_to_head_episodes', 'self_play_episodes', 'timed_out_episodes',
        'bee_wins', 'human_wins', 'draws'])
        outcome(name, 'count');
    outcome('mean_episode_seconds', 'seconds');
    const attempts = outcomes.mission_attempts_by_kind;
    const completions = outcomes.mission_completions_by_kind;
    if (attempts != null || completions != null) {
        if (!attempts || !completions || typeof attempts !== 'object' ||
            typeof completions !== 'object' || Array.isArray(attempts) ||
            Array.isArray(completions) ||
            [...Object.keys(attempts), ...Object.keys(completions)]
                .some(kind => !['survival','demolition','escort','extraction',
                    'target_ship'].includes(kind)))
            throw Error('Invalid native Bees physical training mission categories.');
        const kinds = ['survival','demolition','escort','extraction'];
        if (Object.hasOwn(attempts,'target_ship') ||
            Object.hasOwn(completions,'target_ship')) kinds.push('target_ship');
        for (const kind of kinds) {
            const total = attempts[kind] ?? 0;
            const successful = completions[kind] ?? 0;
            if (!Number.isSafeInteger(total) || !Number.isSafeInteger(successful) ||
                total < 0 || successful < 0 || successful > total)
                throw Error('Invalid native Bees physical training mission outcome totals.');
            report['training_mission_attempts_' + kind] = {value: total,unit:'count'};
            report['training_mission_completions_' + kind] = {value: successful,unit:'count'};
            if (total > 0) report['training_mission_completion_rate_' + kind] = {
                value:successful / total,unit:'ratio',
            };
        }
        for (const [attemptsKey,successKey] of [
            ['learner_objective_attempts','learner_objective_completions'],
            ['learner_interception_attempts','learner_interceptions'],
        ]) {
            const attempts = outcomes[attemptsKey];
            const successes = outcomes[successKey];
            if (!Number.isSafeInteger(attempts) || attempts < 0 ||
                !Number.isSafeInteger(successes) ||
                successes < 0 || successes > attempts)
                throw Error('Invalid native Bees physical mission learner result.');
            outcome(attemptsKey, 'count');
            outcome(successKey, 'count');
        }
        if (outcomes.learner_objective_attempts > 0)
            report.training_learner_objective_completion_rate = {
                value:outcomes.learner_objective_completions /
                    outcomes.learner_objective_attempts,unit:'ratio',
            };
        if (outcomes.learner_interception_attempts > 0)
            report.training_learner_interception_success_rate = {
                value:outcomes.learner_interceptions /
                    outcomes.learner_interception_attempts,unit:'ratio',
            };
    }
    const owners = ['bee', 'human'];
    if (outcomes.head_to_head_episodes > 0) {
        for (const name of ['learner_wins', 'learner_losses', 'learner_draws',
            'learner_as_bee_episodes', 'learner_as_human_episodes'])
            outcome(name, 'count');
        outcome('head_to_head_win_rate', 'ratio');
        owners.push('learner', 'opponent');
    }
    for (const owner of owners) {
        for (const name of ['enemy_hits', 'enemy_damage', 'enemy_tsv_loss', 'enemy_kills',
            'friendly_hits', 'friendly_damage', 'friendly_tsv_loss', 'friendly_kills'])
            outcome(owner + '_' + name, 'count');
        for (const name of ['retained_mined_tsv', 'retained_reward', 'ppo_reward_sum'])
            outcome(owner + '_' + name, 'scalar');
    }
    return report;
}

// Expose only actual simulator receipts. Older runners may omit some
// parallel-physics counters; missing measurements are never fabricated.
function rolloutGpuMeasurements(rollout) {
    const proof = rollout?.gpu_inference;
    if (proof == null) return {};
    const names = ['verified_workers', 'model_forwards', 'agent_rows'];
    if (names.some(name => !Number.isSafeInteger(proof[name]) ||
            proof[name] < 1) ||
        proof.model_forwards > proof.agent_rows ||
        proof.agent_rows > rollout.successful_policy_rows)
        throw Error('Invalid native Bees measured GPU inference receipt.');
    const metrics = {
        rollout_gpu_verified_workers: {value: proof.verified_workers, unit: 'count'},
        rollout_gpu_model_forwards: {value: proof.model_forwards, unit: 'count'},
        rollout_gpu_agent_rows: {value: proof.agent_rows, unit: 'count'},
        // A useful-batch shape derived from actual completed actor forwards,
        // not sampled GPU busyness or device-reservation count. Scalar
        // rather than ratio: one forward can contain many agent rows.
        rollout_gpu_agent_rows_per_model_forward: {
            value: proof.agent_rows / proof.model_forwards, unit: 'scalar',
        },
    };
    if (proof.workers_with_final_counters !== undefined) {
        if (!Number.isSafeInteger(proof.workers_with_final_counters) ||
            proof.workers_with_final_counters < 0 ||
            proof.workers_with_final_counters > proof.verified_workers)
            throw Error('Invalid native GPU inference final counter coverage.');
        metrics.rollout_gpu_workers_with_final_counters = {
            value:proof.workers_with_final_counters,unit:'count',
        };
    }
    if (proof.resumed_collection !== undefined) {
        if (typeof proof.resumed_collection !== 'boolean')
            throw Error('Invalid native GPU inference collection scope.');
        metrics.rollout_gpu_resumed_collection = {
            value:Number(proof.resumed_collection),unit:'count',
        };
    }
    if (Array.isArray(rollout.collectors)) {
        // Collector PCI addresses can overlap on different hosts. Report
        // measured cross-collector batch spread without pretending that
        // those identically numbered devices are one physical GPU.
        const batchSizes=[];
        for (const collector of rollout.collectors) {
            const local=collector.gpu_inference;
            if (local==null) continue;
            if (!Number.isSafeInteger(local.model_forwards) ||
                local.model_forwards < 1 ||
                !Number.isSafeInteger(local.agent_rows) ||
                local.agent_rows < local.model_forwards ||
                local.agent_rows > collector.policy_rows)
                throw Error('Invalid per-collector GPU policy batch evidence.');
            batchSizes.push(local.agent_rows / local.model_forwards);
        }
        if (batchSizes.length) {
            metrics.rollout_gpu_collector_rows_per_model_forward_min = {
                value: Math.min(...batchSizes), unit:'scalar',
            };
            metrics.rollout_gpu_collector_rows_per_model_forward_max = {
                value: Math.max(...batchSizes), unit:'scalar',
            };
        }
    }
    const staging=proof.accelerator_input_staging;
    if (staging !== undefined) {
        const fields=['device_buffer_growths','device_input_reused_forwards',
                      'device_rows_staged','workers_observed'];
        if (!staging || typeof staging!=='object' || Array.isArray(staging) ||
            fields.some(key=>!Number.isSafeInteger(staging[key]) || staging[key]<0) ||
            staging.workers_observed<1 ||
            staging.workers_observed>proof.verified_workers ||
            staging.device_buffer_growths+staging.device_input_reused_forwards>
                proof.model_forwards ||
            staging.device_rows_staged>proof.agent_rows)
            throw Error('Invalid native GPU resident input staging observations.');
        for (const key of fields)
            metrics['rollout_gpu_'+key]={value:staging[key],unit:'count'};
        if (staging.collectors_observed!==undefined) {
            if (!Number.isSafeInteger(staging.collectors_observed) ||
                staging.collectors_observed<1 ||
                staging.collectors_observed>proof.collector_count)
                throw Error('Invalid distributed GPU input staging coverage.');
            metrics.rollout_gpu_staging_collectors_observed={
                value:staging.collectors_observed,unit:'count',
            };
        }
    }
    if (proof.per_device !== undefined) {
        if (!Array.isArray(proof.per_device) ||
            ![1, 2].includes(proof.per_device.length) ||
            !Array.isArray(proof.gpu_pci_addresses) ||
            proof.per_device.length !== proof.gpu_pci_addresses.length ||
            proof.per_device.some((entry, index) =>
                !PCI.test(String(entry?.gpu_pci_address)) ||
                entry.gpu_pci_address !== proof.gpu_pci_addresses[index] ||
                ['rollout_processes','model_forwards','gpu_agent_rows',
                    'successful_world_steps','successful_policy_rows'].some(key =>
                    !Number.isSafeInteger(entry[key]) || entry[key] < 1
                ))
        ) throw Error('Invalid physical GPU attribution in native Bees rollout.');
        for (const [index, entry] of proof.per_device.entries()) {
            for (const [source, target] of [
                ['rollout_processes', 'workers'],
                ['model_forwards', 'model_forwards'],
                ['gpu_agent_rows', 'agent_rows'],
                ['successful_world_steps', 'world_steps'],
                ['successful_policy_rows', 'policy_rows'],
            ]) {
                metrics[`rollout_gpu_${index}_${target}`] = {
                    value: entry[source], unit: 'count',
                };
            }
            metrics[`rollout_gpu_${index}_agent_rows_per_model_forward`] = {
                value: entry.gpu_agent_rows / entry.model_forwards,
                unit: 'scalar',
            };
            const deviceStaging=entry.accelerator_input_staging;
            if (deviceStaging!==undefined) {
                if (!deviceStaging || typeof deviceStaging!=='object' ||
                    Array.isArray(deviceStaging) ||
                    ['workers_observed','device_buffer_growths',
                     'device_input_reused_forwards','device_rows_staged'].some(key=>
                        !Number.isSafeInteger(deviceStaging[key]) ||
                        deviceStaging[key]<0) ||
                    deviceStaging.workers_observed<1 ||
                    deviceStaging.workers_observed>entry.rollout_processes ||
                    deviceStaging.device_buffer_growths+
                        deviceStaging.device_input_reused_forwards>entry.model_forwards ||
                    deviceStaging.device_rows_staged>entry.gpu_agent_rows)
                    throw Error('Invalid per-device native GPU input staging evidence.');
                for (const field of ['workers_observed','device_buffer_growths',
                                     'device_input_reused_forwards','device_rows_staged'])
                    metrics[`rollout_gpu_${index}_${field}`]={
                        value:deviceStaging[field],unit:'count',
                    };
            }
        }
    }
    return metrics;
}

// Aggregate training receipts can span independent CPU-only and GPU hosts.
// Surface how many collectors actually supplied each instrumented signal;
// missing data is not evidence of zero accelerator or CPU utilization.
function distributedRolloutCoverage(rollout) {
    const total=rollout?.collector_count;
    if (total === undefined) return {};
    if (!Number.isSafeInteger(total) || total < 1 ||
        !Array.isArray(rollout.collectors) ||
        rollout.collectors.length !== total)
        throw Error('Native distributed collector count disagrees with verified receipts.');
    const coverage = {rollout_collector_count:{value:total,unit:'count'}};
    for (const field of [
        'collectors_with_physics_worker_measurements',
        'collectors_with_sampled_model_timing',
        'collectors_with_gpu_inference',
        'collectors_with_resource_observations',
    ]) {
        const count=rollout[field];
        if (count === undefined) continue; // older completed rounds
        if (!Number.isSafeInteger(count) || count < 0 || count > total)
            throw Error('Invalid native distributed instrumentation coverage.');
        coverage['rollout_' + field] = {value:count,unit:'count'};
    }
    const gpuCount=rollout.gpu_inference?.collector_count;
    if (gpuCount !== undefined &&
        (!Number.isSafeInteger(gpuCount) || gpuCount < 1 ||
         gpuCount > total ||
         (rollout.collectors_with_gpu_inference !== undefined &&
          gpuCount !== rollout.collectors_with_gpu_inference)))
        throw Error('Native fleet GPU evidence does not match its collector coverage.');
    return coverage;
}

function rolloutResourceMeasurements(rollout) {
    const result={};
    const add=(name,value,unit)=>{
        if(value == null)return;
        if(!Number.isFinite(value)||value<0||value>1e12||
            (unit==='count'&&!Number.isSafeInteger(value)))
            throw Error('Invalid native rollout process-tree measurement: '+name);
        result[name]={value,unit};
    };
    const project=(prefix,observations,breakdown)=>{
        if(observations==null)return;
        if(observations.scope!=='observed_current_invocation_process_tree'||
            observations.cpu_seconds_are_lower_bounds!==true||
            observations.rss_includes_shared_pages!==true||
            !observations.scopes||typeof observations.scopes!=='object'||
            Array.isArray(observations.scopes))
            throw Error('Invalid native rollout resource observation scope.');
        const groups=breakdown?[
            ['collector_process_tree',''],['simulator_processes','simulator_'],
            ['inference_descendants','inference_'],
        ]:[['collector_process_tree','']];
        for(const [source,suffix] of groups) {
            const row=observations.scopes[source];
            if(row==null)continue;
            const base=prefix+suffix;
            if(!Number.isSafeInteger(row.sample_count)||row.sample_count<1||
                !Number.isFinite(row.rss_sample_mean_bytes)||row.rss_sample_mean_bytes<0||
                !Number.isFinite(row.rss_sample_peak_bytes)||
                row.rss_sample_peak_bytes<row.rss_sample_mean_bytes)
                throw Error('Invalid native rollout resident-memory observations.');
            add(base+'resource_samples',row.sample_count,'count');
            add(base+'rss_mean_mb',row.rss_sample_mean_bytes/1048576,'mb');
            add(base+'rss_peak_mb',row.rss_sample_peak_bytes/1048576,'mb');
            if(row.observed_cpu_core_equivalents_lower_bound!=null) {
                add(base+'cpu_seconds_observed',row.observed_cpu_seconds,'seconds');
                add(base+'cpu_observation_seconds',row.cpu_observation_wall_seconds,'seconds');
                add(base+'cpu_cores_observed',row.observed_cpu_core_equivalents_lower_bound,'scalar');
            }
        }
    };
    project('rollout_',rollout?.resource_observations,true);
    // Independent collector samples do not share a clock; do not add
    // their peaks or imply that their CPU averages overlapped.
    if(Array.isArray(rollout?.collectors))
        rollout.collectors.forEach((row,index)=>
            project('rollout_collector_'+index+'_',row.resource_observations,false));
    return result;
}

function rolloutPhysicsMeasurements(rollout) {
    const result = {};
    for (const field of [
        'requested_physics_worker_slots',
        'parallel_physics_rounds',
        'parallel_physics_direct_rounds',
        'parallel_physics_queued_rounds',
        'parallel_stage_id_serialized_rounds',
        'parallel_stage_id_serialized_arenas',
        'peak_parallel_physics_workers',
    ]) {
        if (rollout?.[field] != null)
            result['rollout_' + field] = {value: rollout[field], unit: 'count'};
    }
    if (rollout?.parallel_worker_cpu_wall_seconds_sum != null)
        result.rollout_parallel_worker_cpu_wall_seconds_sum = {
            value: rollout.parallel_worker_cpu_wall_seconds_sum, unit: 'seconds',
        };
    if (rollout?.parallel_physics_rounds > 0 &&
        Number.isSafeInteger(rollout.parallel_physics_direct_rounds) &&
        rollout.parallel_physics_direct_rounds >= 0 &&
        rollout.parallel_physics_direct_rounds <= rollout.parallel_physics_rounds)
        result.rollout_parallel_physics_direct_ratio = {
            value: rollout.parallel_physics_direct_rounds / rollout.parallel_physics_rounds,
            unit: 'ratio',
        };
    const collision = rollout?.physics_collision_work;
    if (collision != null) {
        const counters = [
            'broadphase_candidates', 'narrowphase_tests',
            'ship_grid_rebuilds', 'obstacle_grid_rebuilds',
            'ship_grid_cells_indexed', 'obstacle_grid_cells_indexed',
            'obstacle_contact_queries_merged',
        ];
        if (typeof collision !== 'object' || Array.isArray(collision))
            throw Error('Invalid physical collision measurements in native Bees rollout.');
        for (const field of counters) {
            const value = collision[field];
            if (!Number.isSafeInteger(value) || value < 0)
                throw Error('Invalid native collision counter: ' + field);
            result['rollout_physics_' + field] = {value, unit:'count'};
        }
        if (Number.isSafeInteger(rollout.successful_world_steps) &&
            rollout.successful_world_steps > 0)
        {
            result.rollout_physics_broadphase_candidates_per_step = {
                value: collision.broadphase_candidates / rollout.successful_world_steps,
                unit: 'count/step',
            };
            result.rollout_physics_merged_queries_per_step = {
                value: collision.obstacle_contact_queries_merged / rollout.successful_world_steps,
                unit: 'count/step',
            };
        }
    }
    return result;
}

// Report only authenticated completed native rollout admissions. Future
// authored ships do not count as present policy agents before deployment.
function rolloutReinforcementMeasurements(rollout) {
    const admissions = rollout?.reinforcement_arrivals;
    if (admissions == null) return {};
    const result = {};
    for (const key of ['waves', 'squads', 'ships', 'policy_agents']) {
        const value = admissions[key];
        if (!Number.isSafeInteger(value) || value < 0)
            throw Error('Invalid native Bees reinforcement admission receipt.');
        result['rollout_reinforcement_' + key] = {value, unit: 'count'};
    }
    if (admissions.policy_agents > admissions.ships)
        throw Error('Policy admissions exceed physical reinforcement ships.');
    if (admissions.group_agents != null) {
        if (!Number.isSafeInteger(admissions.group_agents) ||
            admissions.group_agents < 0 ||
            admissions.group_agents > admissions.policy_agents)
            throw Error('Native grouped policy admissions exceed physical policy bindings.');
        result.rollout_reinforcement_group_agents = {
            value: admissions.group_agents, unit: 'count',
        };
    }
    return result;
}

function rolloutQueenControllerMeasurements(rollout) {
    const counts = rollout?.queen_minion_controllers;
    if (counts == null) return {};
    const fields = [
        'policy_minions_bound', 'ungrouped_policy_minions_bound',
        'ordinary_minions_preserved',
    ];
    const result = {};
    for (const key of fields) {
        const value = counts[key];
        if (!Number.isSafeInteger(value) || value < 0)
            throw Error('Invalid native Bees dynamic minion ownership receipt.');
        result['rollout_queen_' + key] = {value, unit: 'count'};
    }
    if (counts.ungrouped_policy_minions_bound > counts.policy_minions_bound)
        throw Error('Native ungrouped Queen minions exceed all neural minion bindings.');
    if (counts.retired_policy_routes_reclaimed != null) {
        if (!Number.isSafeInteger(counts.retired_policy_routes_reclaimed) ||
            counts.retired_policy_routes_reclaimed < 0 ||
            counts.retired_policy_routes_reclaimed > counts.policy_minions_bound)
            throw Error('Invalid native reclaimed Queen policy routes.');
        result.rollout_queen_retired_policy_routes_reclaimed = {
            value: counts.retired_policy_routes_reclaimed, unit: 'count',
        };
    }
    if (counts.recycled_group_agent_bindings != null) {
        if (!Number.isSafeInteger(counts.recycled_group_agent_bindings) ||
            counts.recycled_group_agent_bindings < 0 ||
            counts.recycled_group_agent_bindings > counts.policy_minions_bound)
            throw Error('Invalid recycled native MA-POCA controller measurement.');
        result.rollout_queen_recycled_group_agent_bindings = {
            value: counts.recycled_group_agent_bindings, unit: 'count',
        };
    }
    return result;
}

// This is physical scheduler work across every completed arena, not an
// estimate of a machine's available CPU or the number of pending waves.
function rolloutReinforcementWakeupMeasurements(rollout) {
    const work = rollout?.reinforcement_wakeup_work;
    if (work == null) return {};
    const result = {};
    for (const key of ['idle_ticks_skipped', 'wakeup_scans']) {
        if (!Number.isSafeInteger(work[key]) || work[key] < 0)
            throw Error('Invalid native Bees reinforcement wakeup measurement.');
        result['rollout_reinforcement_' + key] = {value: work[key], unit: 'count'};
    }
    if (work.idle_ticks_skipped + work.wakeup_scans >
        rollout.successful_world_steps)
        throw Error('Native reinforcement checks exceed executed world steps.');
    return result;
}

// Only exact native episode-complete physical border counts are comparable.
// Missing fields in historical rollouts stay absent rather than fabricated.
// Direct counters from completed canonical physics ticks. They count
// real traversals avoided, not an assumed speedup or CPU utilization.
function rolloutLiveShipMeasurements(rollout) {
    const slots = rollout?.ship_slot_work;
    if (slots == null) return {};
    const metrics = {};
    const required = ['integrated_bodies', 'inactive_ship_slots_skipped',
        'inactive_ship_grid_slots_skipped'];
    const obstacle = ['inactive_obstacle_slots_skipped',
        'inactive_obstacle_grid_slots_skipped'];
    const present = obstacle.filter(key => slots[key] !== undefined);
    if (present.length !== 0 && present.length !== obstacle.length)
        throw Error('Incomplete native Bees pooled obstacle work receipt.');
    const projectile = slots.inactive_projectile_slots_skipped === undefined
        ? [] : ['inactive_projectile_slots_skipped'];
    for (const key of [...required, ...present, ...projectile]) {
        const value = slots[key];
        if (!Number.isSafeInteger(value) || value < 0)
            throw Error('Invalid native Bees active body-slot work receipt.');
        metrics['rollout_' + key] = {value, unit: 'count'};
    }
    return metrics;
}

function rolloutBorderMeasurements(rollout) {
    const border = rollout?.map_border_ships;
    if (border == null) return {};
    const fields = [
        'entries', 'movement_stops', 'override_skips',
        'lethal_hits', 'lethal_kills',
        'confinement_position_corrections', 'confinement_velocity_clamps',
        'confinement_unfittable_hulls', 'confinement_missing_profiles',
        'completed_episodes',
    ];
    const metrics = {};
    for (const field of fields) {
        const value = border[field];
        if (!Number.isSafeInteger(value) || value < 0)
            throw Error('Invalid native Bees physical MapBorder metrics.');
        metrics['rollout_map_border_' + field] = {value, unit: 'count'};
    }
    if (border.lethal_kills > border.lethal_hits ||
        ['movement_stops', 'override_skips', 'lethal_hits', 'lethal_kills']
            .some(field => border[field] > border.entries) ||
        border.completed_episodes !== rollout.episodes)
        throw Error('Native Bees MapBorder metrics do not match the completed rollout.');
    return metrics;
}

// These are actual startup/restart costs reported by the native scene
// source cache and verified by the training receipt. Across distributed
// collectors they are sums of PROCESS-LOCAL work, not a claim that all
// machines shared a single parse or that every avoided parse saved the
// same CPU time. Historical runs without cache measurements stay absent.
function rolloutSceneCacheMeasurements(rollout) {
    const cache = rollout?.source_scene_template_cache;
    if (cache == null) return {};
    if (cache.scope != null &&
        cache.scope !== 'sum_of_process_local_source_work')
        throw Error('Invalid native Bees scene template measurement scope.');
    const countFields = [
        'distinct_source_documents', 'distinct_parsed_layouts',
        'worlds_initialized', 'episodes_recycled', 'source_parse_count',
        'recycle_source_parses_avoided',
    ];
    const timeFields = [
        'source_parse_wall_seconds', 'initial_template_clone_wall_seconds',
        'recycled_template_clone_wall_seconds',
    ];
    if (countFields.some(name => !Number.isSafeInteger(cache[name]) ||
            cache[name] < 0) ||
        timeFields.some(name => !Number.isFinite(cache[name]) ||
            cache[name] < 0) ||
        cache.worlds_initialized !== rollout.worlds ||
        cache.episodes_recycled !== rollout.episodes - rollout.worlds ||
        cache.recycle_source_parses_avoided !== cache.episodes_recycled ||
        cache.source_parse_count !== cache.distinct_parsed_layouts ||
        cache.distinct_source_documents < 1 ||
        cache.distinct_source_documents > cache.distinct_parsed_layouts ||
        cache.distinct_parsed_layouts > cache.worlds_initialized)
        throw Error('Native Bees scene cache data contradicts completed training Worlds.');
    const result = {};
    for (const name of countFields)
        result['rollout_scene_' + name] = {value: cache[name], unit: 'count'};
    for (const name of timeFields)
        result['rollout_scene_' + name] = {value: cache[name], unit: 'seconds'};
    return result;
}

function rolloutPolicyBoundaryMeasurements(rollout) {
    const capture = rollout?.policy_boundary_capture;
    if (capture == null) return {};
    const report = {};
    for (const name of ['admission_rows', 'admission_frames',
        'retirement_rows', 'retirement_frames']) {
        const value = capture[name];
        if (!Number.isSafeInteger(value) || value < 0)
            throw Error('Invalid native Bees policy boundary receipt.');
        report['rollout_policy_boundary_' + name] = {value, unit: 'count'};
    }
    const seconds = capture.observation_build_wall_seconds;
    if (!Number.isFinite(seconds) || seconds < 0)
        throw Error('Invalid native Bees policy observation timing.');
    report.rollout_policy_boundary_observation_build_wall_seconds = {
        value: seconds, unit: 'seconds',
    };
    return report;
}

// These are actual feature rows produced by the unified simulation,
// not a count of authored missions or an estimate from win rates. Keep
// mission samples and target-discovery coverage comparable across workers
// and the separate Hub collector/learner process boundaries.
function rolloutPolicyObservationMeasurements(rollout) {
    const work = rollout?.policy_observations;
    if (work == null) return {};
    const report = {};
    const counters = ['rows_encoded','native_mission_rows',
        'allies_encoded','enemies_encoded','map_objects_encoded'];
    if (typeof work !== 'object' || Array.isArray(work) ||
        counters.some(key => !Number.isSafeInteger(work[key]) || work[key] < 0) ||
        work.native_mission_rows > work.rows_encoded)
        throw Error('Invalid native Bees policy observation work counters.');
    for (const key of counters)
        report['rollout_policy_' + key] = {value:work[key], unit:'count'};
    if (work.rows_encoded > 0)
        report.rollout_mission_observation_fraction = {
            value:work.native_mission_rows / work.rows_encoded,unit:'ratio',
        };
    const kinds = work.native_mission_rows_by_kind;
    const targetRows = work.native_mission_visible_target_rows;
    const destinationRows = work.native_mission_destination_rows;
    const available = [kinds, targetRows, destinationRows].filter(x=>x!==undefined);
    if (available.length > 0) {
        if (available.length !== 3 || !kinds || typeof kinds !== 'object' ||
            Array.isArray(kinds) || Object.keys(kinds).sort().join(',') !==
                ['demolition','escort','extraction','survival'].join(',') ||
            Object.values(kinds).some(x=>!Number.isSafeInteger(x)||x<0) ||
            Object.values(kinds).reduce((a,b)=>a+b,0) !== work.native_mission_rows ||
            !Number.isSafeInteger(targetRows) || targetRows < 0 ||
            targetRows > work.native_mission_rows ||
            !Number.isSafeInteger(destinationRows) || destinationRows < 0 ||
            destinationRows > work.native_mission_rows)
            throw Error('Native Bees source mission coverage counters are incomplete.');
        for (const kind of ['survival','demolition','escort','extraction'])
            report['rollout_mission_rows_' + kind] = {value:kinds[kind],unit:'count'};
        report.rollout_mission_visible_target_rows = {
            value:targetRows,unit:'count',
        };
        report.rollout_mission_destination_rows = {
            value:destinationRows,unit:'count',
        };
        if (work.native_mission_rows > 0) {
            report.rollout_mission_target_visibility_rate = {
                value: targetRows / work.native_mission_rows, unit:'ratio',
            };
            report.rollout_mission_destination_available_rate = {
                value: destinationRows / work.native_mission_rows, unit:'ratio',
            };
        }
    }
    return report;
}

function createNativeBeesAdapter({
    pythonPath, rolloutBinary, runConfig, trainerConfig, checkpoint, artifactRoot,
    learnerSlot, collectOnly = false, bundleInbox, modelInbox, rocrGpuUuids = {},
    evaluationRoot, evaluationSuites, gameLibrarySaveRoot, gameLibrarySourceRun,
    distributedOptimizer,
    curriculumPlan, continualReleasePlan,
}) {
    if (typeof collectOnly !== 'boolean') throw Error('Invalid native Bees collection mode.');
    // Local operator-owned PCI to ROCr UUID mappings are never job parameters.
    if (!rocrGpuUuids || typeof rocrGpuUuids !== 'object' || Array.isArray(rocrGpuUuids) ||
        Object.entries(rocrGpuUuids).some(([pci, uuid]) =>
            !PCI.test(pci) || typeof uuid !== 'string' || !ROCM_UUID.test(uuid)))
        throw Error('Invalid locally approved native Bees ROCm GPU UUID bindings.');
    const rocr_gpu_uuids = Object.freeze({...rocrGpuUuids});
    // Rendezvous endpoints are trusted machine-owned installation inputs,
    // never job-supplied URLs. The Hub alone owns each node's GPU lease,
    // bundle membership, Start and terminal resource release.
    if (distributedOptimizer !== undefined && (
        collectOnly || !distributedOptimizer ||
        typeof distributedOptimizer !== 'object' || Array.isArray(distributedOptimizer) ||
        Object.keys(distributedOptimizer).sort().join(',') !==
            ['backend','masterAddress','masterPort','role'].sort().join(',') ||
        !['owner','worker'].includes(distributedOptimizer.role) ||
        !['nccl','gloo'].includes(distributedOptimizer.backend) ||
        (process.platform === 'win32' && distributedOptimizer.backend !== 'gloo') ||
        typeof distributedOptimizer.masterAddress !== 'string' ||
        !/^[A-Za-z0-9][A-Za-z0-9.-]{0,252}$/.test(distributedOptimizer.masterAddress) ||
        !Number.isSafeInteger(distributedOptimizer.masterPort) ||
        distributedOptimizer.masterPort < 1 || distributedOptimizer.masterPort > 65535))
        throw Error('Native optimizer nodes require a trusted fixed rendezvous, common backend and explicit owner/worker role.');
    const project = collectOnly ? 'bees_native_collect' :
        distributedOptimizer?.role === 'worker' ? 'bees_native_optimizer_worker' : PROJECT;
    if (collectOnly && (evaluationRoot != null || evaluationSuites != null))
        throw Error('Native Bees collection-only jobs cannot own learner evaluations.');
    const executable = trustedFile(pythonPath,{preserveInvocation:true});
    const run = trustedFile(runConfig);
    const trainer = trustedFile(trainerConfig);
    const input = trustedFile(checkpoint);
    const runner = trustedFile(path.resolve(__dirname, '../native/tools/train_policy_round.py'));
    const releasePlan = continualReleasePlan == null ? null : trustedFile(continualReleasePlan);
    if (releasePlan && (project !== PROJECT || !Number.isSafeInteger(learnerSlot)))
        throw Error('Only the checkpoint-owning learner can install continual release.');
    const releaseConfig = releasePlan ? JSON.parse(fs.readFileSync(releasePlan, 'utf8')) : null;
    if (releaseConfig && (releaseConfig.schema_version !== 1 ||
            releaseConfig.rounds_per_generation !== 1 ||
            !Number.isSafeInteger(releaseConfig.evaluation_physics_workers) ||
            releaseConfig.evaluation_physics_workers < 1 || releaseConfig.evaluation_physics_workers > 128 ||
            !['cpu', 'cuda:0'].includes(releaseConfig.evaluation_device)))
        throw Error('A Hub release plan must specify one generation per learner job and bounded evaluation resources.');
    const releaseSources = releasePlan ? [releasePlan,
        ...['native_continual_session.py', 'native_continual_release.py', 'native_deployed_game.py',
            'evaluate_native_champion.py', 'evaluate_policy.py', 'train_policy_session.py',
            'native_session_selection.py', 'native_game_registration.py', 'native_curriculum.py',
            'package_policy_manifest.py', 'policy_runtime_sources.json', 'native_bundle_receiver.py',
            'transfer_policy_inputs.py']
            .map(name => trustedFile(path.resolve(__dirname, '../native/tools', name))),
        ...['bees_continual_learning.py', 'bees_continual_deployment.py', 'bees_continual_bootstrap.py',
            'bees_continual_behavior_sanity.py', 'bees_continual_historical.py']
            .map(name => trustedFile(path.resolve(__dirname, name))),
        ...['config', 'champion_suite', 'historical_suite', 'competency_suite', 'evaluation_binary']
            .map(key => trustedFile(path.resolve(path.dirname(releasePlan), releaseConfig[key])))
    ] : [];
    const gpuAllocationScript = trustedFile(path.resolve(__dirname,
        '../native/tools/native_gpu_allocation.py'));
    const contractScript = trustedFile(path.resolve(__dirname,
        '../native/tools/native_training_artifacts.py'));
    // These native Python modules are invoked by the already-pinned round
    // launcher and its PPO subprocess. They define the physical objective
    // ABI, durable capture parsing, and distributed collection acceptance.
    // Pin their installed bytes as one learner implementation; otherwise a
    // long-lived Hub job could execute different code after assignment.
    const trainingSources = [
        'native_mission_contract.py',
        'native_distributed_collection.py',
        'transfer_policy_bundle.py',
        'train_policy_capture.py',
        'native_training_outcomes.py',
        'read_policy_capture.py',
        'policy_worker.py',
    ].map(name => trustedFile(path.resolve(__dirname,
        '../native/tools', name))).concat([
        'bees_mlagents_ppo_compat.py',
        'bees_mlagents_structured_policy.py',
        'bees_learner_stall_diagnostics.py',
    ].map(name => trustedFile(path.resolve(__dirname, name))));
    if (typeof artifactRoot !== 'string' || !path.isAbsolute(artifactRoot))
        throw Error('Native Bees requires an absolute artifact root.');
    const artifacts = fs.realpathSync(artifactRoot);
    if (!fs.statSync(artifacts).isDirectory()) throw Error('Native Bees artifact root is not a directory.');
    const evaluator = collectOnly || distributedOptimizer?.role==='worker' ? {} : evaluationReader(
        PROJECT, evaluationRoot, evaluationSuites,
        [path.resolve(__dirname, '..'), artifacts],
    );
    let inbox;
    if (bundleInbox !== undefined) {
        if (typeof bundleInbox !== 'string' || !path.isAbsolute(bundleInbox))
            throw Error('Native Bees bundle inbox requires an absolute path.');
        inbox = fs.realpathSync(bundleInbox);
        if (!fs.statSync(inbox).isDirectory() || inbox === artifacts)
            throw Error('Native Bees bundle inbox must be a separate existing directory.');
    }
    let modelsInbox;
    if (modelInbox !== undefined) {
        if(typeof modelInbox!=='string'||!path.isAbsolute(modelInbox))
            throw Error('Native Bees model inbox requires an absolute machine-owned path.');
        modelsInbox=fs.realpathSync(modelInbox);
        if(!fs.statSync(modelsInbox).isDirectory()||
            modelsInbox===artifacts||modelsInbox===inbox||
            modelsInbox.startsWith(artifacts+path.sep)||
            artifacts.startsWith(modelsInbox+path.sep))
            throw Error('Native Bees model packages need a separate existing private inbox.');
    }
    // Every non-publishing optimizer rank in a Hub continuation consumes
    // the predecessor's authenticated model package from the Hub mirror,
    // not an arbitrarily installed local model. Reject an installation
    // that cannot receive those bytes before it advertises GPU capacity.
    if (distributedOptimizer?.role === 'worker' && !modelsInbox)
        throw Error('Native Bees distributed optimizer workers need a trusted model inbox for checkpoint continuation.');
    if (learnerSlot !== undefined &&
        (!Number.isSafeInteger(learnerSlot) || learnerSlot < 0 || learnerSlot > 0xffffffff))
        throw Error('Invalid native Bees learner slot.');

    const runBytes = fs.readFileSync(run);
    const config = JSON.parse(runBytes);
    const curriculumFile=curriculumPlan===undefined?null:trustedFile(curriculumPlan);
    if(curriculumFile&&!collectOnly)
        throw Error('Native curriculum applies only to physical collectors, not synchronized PPO ranks.');
    const bundleRound = Object.hasOwn(config, 'rollout_bundles');
    const inboxLearner = !collectOnly && Boolean(inbox);
    if (distributedOptimizer !== undefined && (!bundleRound || !inboxLearner))
        throw Error('Multi-machine native PPO requires an empty imported-bundle template and an existing trusted bundle inbox on every node.');
    if (distributedOptimizer?.role === 'worker' &&
        (evaluationRoot !== undefined || evaluationSuites !== undefined ||
         gameLibrarySaveRoot !== undefined))
        throw Error('Native optimizer workers never publish checkpoints, evaluations or player models.');
    if (inboxLearner && (!Array.isArray(config.rollout_bundles) || config.rollout_bundles.length))
        throw Error('Native Bees inbox learners require an empty rollout_bundles template.');
    if (collectOnly && bundleRound) throw Error('Native Bees collection requires live Levels.');
    // Optional operator-owned native-game gallery. This is not a job
    // parameter, Hub server path, or new training artifact store. The same
    // verified learner is playable using the existing game library.
    let gallery = null;
    let galleryRun = null;
    if (gameLibrarySourceRun !== undefined && gameLibrarySaveRoot === undefined)
        throw Error('A native gallery source run requires a configured player-save root.');
    if (gameLibrarySaveRoot !== undefined) {
        if (collectOnly || distributedOptimizer?.role === 'worker' ||
            learnerSlot === undefined ||
            (bundleRound && gameLibrarySourceRun === undefined) ||
            (!bundleRound && gameLibrarySourceRun !== undefined))
            throw Error('Native Bees gallery needs the checkpoint owner and an explicitly approved physical run for bundle-only learning.');
        galleryRun = bundleRound ? trustedFile(gameLibrarySourceRun) : run;
        if (bundleRound) {
            const source = JSON.parse(fs.readFileSync(galleryRun, 'utf8'));
            if (Object.hasOwn(source, 'rollout_bundles') ||
                !Array.isArray(source.levels) || !source.levels.length ||
                source.hivemind != null || source.model_updates?.length)
                throw Error('Native distributed gallery must use a real model-only physical source run.');
        }
        if (typeof gameLibrarySaveRoot !== 'string' ||
            !path.isAbsolute(gameLibrarySaveRoot))
            throw Error('Native Bees game library root must be an absolute machine-local directory.');
        gallery = fs.realpathSync(gameLibrarySaveRoot);
        if (!fs.statSync(gallery).isDirectory() || gallery === artifacts ||
            gallery.startsWith(artifacts + path.sep))
            throw Error('Native Bees player saves must be separate from Hub job artifacts.');
    }
    const publisher = gallery ? trustedFile(path.resolve(__dirname,
        '../native/tools/publish_hub_playable.py')) : null;
    const gallerySources = gallery ? [
        publisher,
        ...['native_game_registration.py', 'native_session_selection.py', 'native_curriculum.py']
            .map(name => trustedFile(path.resolve(__dirname, '../native/tools', name))),
    ] : [];
    const binary = bundleRound ? null : trustedFile(rolloutBinary);
    if (config.hivemind != null || config.recover_notifications?.length ||
        config.recover_outcome_journals?.length || config.model_updates?.length ||
        !path.isAbsolute(config.python || '') ||
        trustedFile(config.python,{preserveInvocation:true}) !== executable ||
        typeof config.model_manifest !== 'string' || !config.model_manifest)
        throw Error('Native Bees Hub runs require a model-only template and the installed interpreter.');
    const manifest = trustedFile(path.resolve(path.dirname(run), config.model_manifest));
    const basePins = new Map([
        [run, sha256(runBytes)],
        ...[trainer, input, manifest].map(file => [file, sha256(fs.readFileSync(file))]),
    ]);
    const sourcePins = nativeSourceDependencies(run, config);
    const gallerySourcePins = gallery && galleryRun !== run
        ? nativeSourceDependencies(galleryRun, JSON.parse(fs.readFileSync(galleryRun, 'utf8')))
        : new Map();
    if (gallery && galleryRun !== run)
        gallerySourcePins.set(galleryRun, sha256(fs.readFileSync(galleryRun)));
    const curriculumModule=curriculumFile
        ?trustedFile(path.resolve(__dirname,'../native/tools/native_curriculum.py'))
        :null;
    // Use the standalone session's original curriculum validator rather
    // than implementing a second environment-stage contract in JavaScript.
    // The Hub authorizes only a round number; authored source paths remain
    // fixed machine-local installation inputs.
    const curriculumRuns=[{start_round:1,run,config}];
    const curriculumPins=new Map();
    if(curriculumFile) {
        const command=[
            'import json,sys',
            'from native_curriculum import load_curriculum',
            'base={"path":sys.argv[2],"sha256":sys.argv[3]}',
            'plan=load_curriculum(sys.argv[1],base,'+MAX_TRAINING_ROUNDS+',sys.argv[4],'+
                '(None if sys.argv[5]=="none" else int(sys.argv[5])),None)',
            'print(json.dumps(plan))',
        ].join(';');
        const probe=spawnSync(executable,[
            '-B','-c',command,curriculumFile,run,sha256(runBytes),
            executable,learnerSlot===undefined?'none':String(learnerSlot),
        ],{cwd:path.dirname(curriculumModule),encoding:'utf8',
            timeout:15000,maxBuffer:32*1024*1024});
        if(probe.error||probe.status!==0)
            throw Error('Native curriculum stage validation failed: '+
                String(probe.stderr||probe.error).slice(0,320));
        const plan=JSON.parse(probe.stdout);
        if(plan?.plan?.path!==curriculumFile||
            plan.plan.sha256!==sha256(fs.readFileSync(curriculumFile))||
            !Array.isArray(plan.stages)||
            (plan.rotation===undefined?!plan.stages.length:plan.stages.length!==0))
            throw Error('Native curriculum stage plan changed during adapter installation.');
        curriculumPins.set(curriculumFile,plan.plan.sha256);
        curriculumPins.set(curriculumModule,sha256(fs.readFileSync(curriculumModule)));
        // The Hub currently approves at most eight native optimizer
        // rounds per authenticated collector group. Expand the SAME
        // source rotation that native_curriculum.selected_curriculum_run
        // uses into just those eight approved round boundaries. The Hub
        // validates an exact source SHA for EACH selected round rather
        // than interpreting a new scheduling protocol or silently
        // continuing on the last Stage after the first rotation cycle.
        let stages=plan.stages;
        if(plan.rotation!==undefined) {
            const period=plan.rotation?.rounds_per_stage;
            const alternatives=plan.rotation?.run_configs;
            if(!Number.isSafeInteger(period)||period<1||
                !Array.isArray(alternatives)||!alternatives.length||
                period*(alternatives.length+1)>8)
                throw Error('Hub native Stage rotation must complete one full cycle within the approved eight-round group.');
            stages=[];
            const sourceCycle=[{path:run,sha256:sha256(runBytes)},...alternatives];
            for(let start=period+1;start<=8;start+=period) {
                const source=sourceCycle[
                    Math.floor((start-1)/period)%sourceCycle.length
                ];
                stages.push({start_round:start,run_config:source});
            }
        }
        if(stages.length>7)
            throw Error('Native Hub permits at most eight pinned round boundaries.');
        const distinctStages=new Map();
        for(const stage of stages) {
            const stageRun=trustedFile(stage.run_config?.path);
            const stageBytes=fs.readFileSync(stageRun);
            if(stage.run_config.sha256!==sha256(stageBytes)||
                !Number.isSafeInteger(stage.start_round)||
                stage.start_round<2||stage.start_round>8||
                stage.start_round<=curriculumRuns.at(-1).start_round)
                throw Error('Native Hub curriculum has a changed or unordered physical Stage.');
            let stageConfig=distinctStages.get(stageRun);
            if(stageConfig===undefined) {
                stageConfig=JSON.parse(stageBytes);
                distinctStages.set(stageRun,stageConfig);
                curriculumPins.set(stageRun,stage.run_config.sha256);
                for(const [file,digest] of nativeSourceDependencies(stageRun,stageConfig))
                    curriculumPins.set(file,digest);
            }
            curriculumRuns.push({
                start_round:stage.start_round,run:stageRun,config:stageConfig,
            });
        }
    }
    const sourceContracts=new Map();
    if(collectOnly)for(const stage of curriculumRuns) {
        // Signed by the same native source contract used for bundle
        // verification and physical World partition acceptance.
        const probe=spawnSync(executable,['-B',contractScript,stage.run],{
            encoding:'utf8',timeout:15000,maxBuffer:4096,
        });
        if(probe.error||probe.status!==0||
            !/^[a-f0-9]{64}$/.test((probe.stdout||'').trim()))
            throw Error('Native Bees physical source identity could not be verified.');
        sourceContracts.set(stage.run,probe.stdout.trim());
    }
    const pins = new Map([
        ...basePins,
        ...sourcePins,
        ...gallerySourcePins,
        ...curriculumPins,
        ...[runner, contractScript, gpuAllocationScript,
            ...trainingSources, ...releaseSources, ...(binary ? [binary] : []), ...gallerySources]
            .map(file => [file, sha256(fs.readFileSync(file))]),
    ]);
    const initialGpuSupport = verifyModelDependencies(
        manifest, new Map([[input, pins.get(input)]]), input, learnerSlot,
    );
    // Config identity is independent of machine-local absolute paths and
    // platform-specific Rust binary bytes. Those are still pinned locally
    // for execution, but a Windows/Linux rollout cannot share a single
    // ELF/PE digest. Scene/Stage/worker content is part of the experiment.
    const configIdentity = [...basePins.values(), learnerSlot ?? null,
        ...sourcePins.values(), ...curriculumPins.values()];
    if (collectOnly || distributedOptimizer?.role === 'worker') configIdentity.push(project);
    if (inbox) configIdentity.push(inbox);
    if (releasePlan) configIdentity.push({continual_release: pins.get(releasePlan)});
    const configSha256 = sha256(JSON.stringify(configIdentity));
    // Machine-independent identity for the installed MA-POCA source contract.
    // The installed baseline checkpoint and manifest establish which native
    // optimizer configuration the group members share. A successor round
    // retains this installation identity while the Hub separately pins its
    // updated predecessor model SHA-256, and all torchrun ranks must agree
    // on the exact active checkpoint, manifest and physical rollout bytes.
    const optimizerInputIdentity = (checkpointDigest,manifestDigest) =>
        sha256(JSON.stringify([
            checkpointDigest,manifestDigest,pins.get(trainer),
            learnerSlot ?? null,distributedOptimizer?.backend ?? null,
            distributedOptimizer?.masterAddress ?? null,
            distributedOptimizer?.masterPort ?? null,
        ]));
    const optimizerInputsSha256=distributedOptimizer
        ?optimizerInputIdentity(pins.get(input),pins.get(manifest)):null;

    function jobRoot(context) {
        if (context.project_id !== project || !UUID.test(context.job_id))
            throw Error('Invalid native Bees job identity.');
        return path.join(artifacts, context.job_id);
    }

    function bundleArguments(bundles) {
        if (!Array.isArray(bundles) || !bundles.length || bundles.length>256)
            throw Error('Native Bees inbox learners require 1–256 approved rollout bundles.');
        const seen = new Set();
        const entries=bundles.map(bundle => {
            const {job_id, sha256: digest} = bundle ?? {};
            if (typeof job_id !== 'string' || !UUID.test(job_id) || seen.has(job_id) ||
                typeof digest !== 'string' || !SHA256.test(digest))
                throw Error('Invalid or duplicate native Bees rollout bundle identity.');
            seen.add(job_id);
            const receipt = path.join(inbox, job_id, 'rollout-bundle.json');
            if (trustedFile(receipt) !== receipt)
                throw Error('Native Bees rollout receipt must be inside its inbox job directory.');
            return {path:receipt,sha256:digest};
        });
        // Keep the entire already-approved collector set off the process
        // command line, including torchrun's child ranks on Windows.
        // Identical ordered pins on this host share one immutable list.
        const bytes=Buffer.from(JSON.stringify(entries)+'\n','utf8');
        if(bytes.length>1024*1024)throw Error('Native collector pin list exceeds its bound.');
        const digest=sha256(bytes);
        const filename=path.join(inbox,'hub-inputs-'+digest+'.json');
        const verify=()=>{
            if(trustedFile(filename)!==filename||
                fs.statSync(filename).size!==bytes.length||
                !fs.readFileSync(filename).equals(bytes))
                throw Error('Existing native collector pin list differs from the approved inputs.');
        };
        if(fs.existsSync(filename))verify();
        else {
            const stage=fs.mkdtempSync(path.join(inbox,'.native-inputs-'));
            try {
                const pending=path.join(stage,'pins.json');
                const fd=fs.openSync(pending,'wx',0o600);
                try{fs.writeFileSync(fd,bytes);fs.fsyncSync(fd);}
                finally{fs.closeSync(fd);}
                try{fs.linkSync(pending,filename);}
                catch(error){if(error.code!=='EEXIST')throw error;}
                verify();
            }finally{fs.rmSync(stage,{recursive:true,force:true});}
        }
        return ['--pinned-rollout-list',filename,digest];
    }

    function completionReceipt(output, name, maxBytes=64 * 1024) {
        const file = path.join(output, name);
        let stat;
        try {
            stat = fs.lstatSync(file);
        } catch (error) {
            if (error.code === 'ENOENT') return null;
            throw error;
        }
        if (!stat.isFile() || stat.size < 1 || stat.size > maxBytes || fs.realpathSync(file) !== file)
            throw Error('Invalid native Bees completion receipt file.');
        return {receipt: JSON.parse(fs.readFileSync(file, 'utf8')), stat};
    }

    // The native optimizer publishes its attempt before executing any
    // synchronized learner rank. The final model/worker receipt must name
    // that same immutable attempt; a checkpoint alone does not authorize
    // Hub resource-group completion or successor model handoff.
    function verifiedOptimizerAttempt(output, receipt, {
        required=false, group=null, nodeRank=null, nodeCount=null,
        inputCheckpoint=null, inputManifest=null,
    }={}) {
        const digest=receipt.optimizer_attempt_sha256;
        if(digest==null) {
            if(required)throw Error('Native optimizer completion has no immutable attempt identity.');
            return null; // Previously committed single-machine rounds.
        }
        if(!SHA256.test(String(digest)))
            throw Error('Invalid native optimizer attempt fingerprint.');
        const file=path.join(output,'optimizer-attempt.json');
        const owner=completionReceipt(output,'optimizer-attempt.json');
        if(!owner||sha256(fs.readFileSync(file))!==digest)
            throw Error('Native optimizer attempt changed after rank completion.');
        const attempt=owner.receipt;
        const bundles=receipt.rollout_bundles;
        if(!attempt||attempt.schema_version!==1||
            attempt.kind!=='native_optimizer_attempt'||
            attempt.run_id!==receipt.run_id||
            attempt.run_config_sha256!==receipt.run_config_sha256||
            attempt.source_run_config_sha256!==receipt.source_run_config_sha256||
            attempt.input_checkpoint_sha256!==receipt.input_checkpoint_sha256||
            attempt.input_manifest_sha256!==receipt.input_manifest_sha256||
            attempt.collection_orders_sha256!==(receipt.collection_orders_sha256??null)||
            attempt.learner_group_id!==(receipt.optimizer_group_id??null)||
            (group!=null&&attempt.learner_group_id!==group)||
            (nodeRank!=null&&attempt.learner_node_rank!==nodeRank)||
            (nodeCount!=null&&attempt.learner_nodes!==nodeCount)||
            (inputCheckpoint!=null&&attempt.input_checkpoint_sha256!==inputCheckpoint)||
            (inputManifest!=null&&attempt.input_manifest_sha256!==inputManifest)||
            !Array.isArray(bundles)||
            !Array.isArray(attempt.rollout_receipts)||
            attempt.rollout_receipts.length!==bundles.length||
            bundles.some((bundle,index)=>
                !bundle||!SHA256.test(String(bundle.sha256||''))||
                typeof bundle.path!=='string'||
                !Array.isArray(attempt.rollout_receipts[index])||
                attempt.rollout_receipts[index].length!==2||
                attempt.rollout_receipts[index][0]!==bundle.sha256||
                attempt.rollout_receipts[index][1]!==path.basename(path.dirname(bundle.path))))
            throw Error('Native optimizer completion does not belong to its original rank, group and inputs.');
        return attempt;
    }

    function completedRound(output) {
        const result = completionReceipt(output, 'round-result.json',2*1024*1024);
        if (!result) return null;
        const {receipt, stat} = result;
        // Also authenticate predecessor rounds loaded for Hub model
        // continuation; their attempt evidence must survive relocation.
        verifiedOptimizerAttempt(output,receipt);
        const metrics = receipt.learner_metrics;
        if(receipt.optimizer_metrics_sha256!=null) {
            const file=path.join(output,'learner','metrics.json');
            // Full synchronized learner metrics contain one timing/resource
            // record per GPU rank, potentially larger than a small Hub
            // completion receipt. Keep an explicit bounded read.
            const finalizer=completionReceipt(path.join(output,'learner'),'metrics.json',2 * 1024 * 1024);
            if(!SHA256.test(String(receipt.optimizer_metrics_sha256))||
                !finalizer||sha256(fs.readFileSync(file))!==receipt.optimizer_metrics_sha256||
                !isDeepStrictEqual(finalizer.receipt,metrics))
                throw Error('Native optimizer final metrics changed after group consensus.');
        }else if(receipt.optimizer_attempt_sha256!=null)
            throw Error('Native optimizer completion omitted the durable metrics identity.');
        if (receipt.schema_version !== 1 || receipt.kind !== 'native_training_round_complete' ||
            metrics?.schema_version !== 1 || metrics.source !== 'bees-native-ma-poca-v1' ||
            metrics.learner_slot !== (learnerSlot ?? null) ||
            metrics.input_checkpoint_sha256 !== receipt.input_checkpoint_sha256 ||
            metrics.input_manifest_sha256 !== receipt.input_manifest_sha256 ||
            (metrics.refreshed_opponent_slot != null && (
                !Number.isSafeInteger(metrics.refreshed_opponent_slot) ||
                metrics.refreshed_opponent_slot < 0 ||
                metrics.refreshed_opponent_slot > 0xffffffff ||
                metrics.refreshed_opponent_slot === learnerSlot ||
                metrics.refreshed_opponent_from_checkpoint_sha256 !== receipt.next_checkpoint_sha256
            )) ||
            !Number.isSafeInteger(metrics.optimizer_input_steps) || metrics.optimizer_input_steps < 1)
            throw Error('Invalid native Bees completion receipt.');
        return {receipt, metrics, stat};
    }

    function completedRelease(round, output) {
        if (!round?.receipt.continual_release_plan) return null;
        const release = completionReceipt(output, 'continual-release.json');
        if (!release) return null;
        const {receipt} = release;
        const plan = round.receipt.continual_release_plan;
        const step = plan.initial_parent_training_step + round.metrics.optimizer_input_steps;
        if (receipt.kind !== 'native_continual_generation_complete' ||
                receipt.schema_version !== 1 || receipt.round !== 1 ||
                receipt.checkpoint_sha256 !== round.receipt.next_checkpoint_sha256 ||
                receipt.parent_model_id !== plan.initial_parent_model_id ||
                typeof receipt.passed !== 'boolean' ||
                !Number.isSafeInteger(step) || step < 1 || receipt.training_step !== step ||
                (receipt.release_attempt_wall_seconds!==undefined&&
                    (!Number.isFinite(receipt.release_attempt_wall_seconds)||
                     receipt.release_attempt_wall_seconds<0)))
            throw Error('Continual release does not identify this learner checkpoint and lineage.');
        validateCollectionSelection(round.receipt,receipt);
        validateReleaseMeasurements(receipt);
        return release;
    }

    function releaseReady(round, output, required = false) {
        if (required && !round?.receipt.continual_release_plan)
            throw Error('Native Bees round lacks its authorized continual release plan.');
        return !round?.receipt.continual_release_plan || completedRelease(round, output) !== null;
    }

    function verifiedOutput(round, output) {
        if (!round) throw Error('Native Bees continuation needs a completed round.');
        if (!releaseReady(round, output))
            throw Error('Native Bees continual generation release is not complete.');
        const base=verifiedRoundArtifacts(round, output);
        const selection=completedRelease(round,output)?.receipt.collection_selection;
        if (!selection || selection.opponent_model_id===null) return base;
        const manifest=path.join(output,'learner','collection-manifest.json');
        if(trustedFile(manifest)!==manifest ||
            sha256(fs.readFileSync(manifest))!==selection.effective_manifest_sha256)
            throw Error('Native historical collection manifest changed after release.');
        validateCollectionManifest(
            JSON.parse(fs.readFileSync(base.manifest,'utf8')),
            JSON.parse(fs.readFileSync(manifest,'utf8')),selection);
        return {...base,manifest,manifestDigest:selection.effective_manifest_sha256,
            ...verifyModelDependencies(manifest,
                new Map([[base.checkpoint,base.checkpointDigest]]),base.checkpoint,learnerSlot)};
    }

    function verifiedRoundArtifacts(round, output) {
        if (!round) throw Error('Native Bees recovery needs a committed training round.');
        const {receipt, metrics} = round;
        const checkpoint = path.join(output, 'learner', 'checkpoint.pt');
        const manifest = path.join(output, 'learner', 'manifest.json');
        for (const [file, digest, metricDigest] of [
            [checkpoint, receipt.next_checkpoint_sha256, metrics.next_checkpoint_sha256],
            [manifest, receipt.next_manifest_sha256, metrics.next_manifest_sha256],
        ]) {
            if (trustedFile(file) !== file || digest !== metricDigest ||
                sha256(fs.readFileSync(file)) !== digest)
                throw Error('Native Bees output differs from its completion receipt.');
        }
        // A manifest may retain opponent artifacts outside the round output.
        // The complete runnable model set, not just checkpoint.pt, is the
        // unit of continuation readiness.
        const gpuSupport = verifyModelDependencies(
            manifest, new Map([[checkpoint, receipt.next_checkpoint_sha256]]),
            checkpoint, learnerSlot,
        );
        if (metrics.refreshed_opponent_slot != null) {
            const models = JSON.parse(fs.readFileSync(manifest, 'utf8')).models;
            const promoted = models.filter(m => m.slot === metrics.refreshed_opponent_slot);
            if (promoted.length !== 1 || promoted[0].backend !== 'mlagents' ||
                promoted[0].sha256 !== receipt.next_checkpoint_sha256 ||
                path.resolve(path.dirname(manifest), promoted[0].path) !== checkpoint)
                throw Error('Native Bees promoted opponent does not reference its committed checkpoint.');
        }
        return {checkpoint, manifest, checkpointDigest: receipt.next_checkpoint_sha256,
            manifestDigest: receipt.next_manifest_sha256, ...gpuSupport};
    }

    function historicalUsage(context,round) {
        const selection=round.receipt.initial_collection_selection||context.parent_collection_selection;
        if(!selection||selection.opponent_model_id===null)return null;
        validateSelection(selection);
        if(selection.effective_manifest_sha256!==round.receipt.input_manifest_sha256||
            selection.input_checkpoint_sha256!==round.receipt.input_checkpoint_sha256)
            throw Error('Historical usage differs from the exact collected model set.');
        const counts=round.metrics.capture_policy_decisions_by_slot;
        if(counts===undefined)return null; // Older completed artifacts did not measure this.
        if(!counts||typeof counts!=='object'||Array.isArray(counts)||
            Object.keys(counts).length>256||
            Object.entries(counts).some(([slot,count])=>
                !/^(0|[1-9][0-9]{0,9})$/.test(slot)||Number(slot)>0xffffffff||
                !Number.isSafeInteger(count)||count<0))
            throw Error('Invalid per-slot native captured decision counts.');
        const total=Object.values(counts).reduce((sum,count)=>sum+count,0);
        if(!Number.isSafeInteger(total)||total<1)
            throw Error('Invalid total native captured decision count.');
        return {manifest_sha256:selection.effective_manifest_sha256,
            opponent_model_id:selection.opponent_model_id,
            opponent_slot:selection.opponent_slot,
            opponent_decision_rows:counts[String(selection.opponent_slot)]??0,
            total_decision_rows:total};
    }

    function roundInputs(context) {
        const sourceId=context.model_source_job_id;
        if(sourceId!==undefined&&sourceId!==null) {
            if(!UUID.test(String(sourceId))||sourceId===context.job_id||
                !SHA256.test(String(context.expected_parent_model_sha256||'')))
                throw Error('Native model handoff requires its pinned Hub predecessor and checkpoint.');
            // The checkpoint publisher already owns its original local
            // artifact lineage. Remote nodes use the verified package in
            // their private machine-owned inbox instead.
            const localOwner=context.continuation_of_job_id===sourceId&&
                context.project_id===PROJECT;
            let source;
            if(localOwner) {
                source=verifiedOutput(completedRound(
                    path.join(artifacts,sourceId)),path.join(artifacts,sourceId));
            }else {
                if(!modelsInbox)throw Error('Native model successor has no approved private model inbox.');
                const directory=path.join(modelsInbox,sourceId,'learner');
                const checkpoint=path.join(directory,'checkpoint.pt');
                const sourceManifest=path.join(directory,'manifest.json');
                if(trustedFile(checkpoint)!==checkpoint||
                    trustedFile(sourceManifest)!==sourceManifest)
                    throw Error('Native model inbox source files were redirected.');
                const checkpointDigest=sha256(fs.readFileSync(checkpoint));
                const manifestDigest=sha256(fs.readFileSync(sourceManifest));
                const gpuSupport=verifyModelDependencies(sourceManifest,
                    new Map([[checkpoint,checkpointDigest]]),checkpoint,learnerSlot);
                source={checkpoint,manifest:sourceManifest,
                    checkpointDigest,manifestDigest,...gpuSupport};
            }
            if(source.checkpointDigest!==context.expected_parent_model_sha256||
                (context.expected_parent_manifest_sha256!==undefined&&
                    source.manifestDigest!==context.expected_parent_manifest_sha256)||
                (context.continuation_of_job_id&&
                 context.continuation_of_job_id!==sourceId))
                throw Error('Native model handoff differs from its exact Hub continuation ancestry.');
            return source;
        }
        if (!context.continuation_of_job_id)
            return {checkpoint: input, manifest, checkpointDigest: pins.get(input),
                manifestDigest: pins.get(manifest), ...initialGpuSupport};
        if (collectOnly) throw Error('Native Bees collection requires an independent job.');
        if (!UUID.test(context.continuation_of_job_id) || context.continuation_of_job_id === context.job_id)
            throw Error('Invalid native Bees predecessor.');
        const parent = path.join(artifacts, context.continuation_of_job_id);
        return verifiedOutput(completedRound(parent), parent);
    }

    function gpuLeaseCount(context) {
        return Array.isArray(context.gpu_pci_addresses)
            ?context.gpu_pci_addresses.length
            :context.gpu_pci_address?1:0;
    }

    function verifyRoundGpuLease(context, receipt) {
        if(collectOnly && context.frozen_parameters?.native_round_number!==undefined) {
            const round=context.frozen_parameters.native_round_number;
            const source=curriculumRuns.filter(stage=>stage.start_round<=round).at(-1);
            if(!source||receipt.run_config_sha256!==pins.get(source.run)||
                receipt.source_run_contract_sha256!==sourceContracts.get(source.run))
                throw Error('Native collector did not run its pinned curriculum stage.');
        }
        const count=gpuLeaseCount(context);
        // Inbox-only learners legitimately consume verified bundles with
        // CPU-side collection performed on other workers. Direct rounds and
        // collectors must prove exact device placement and real forwards.
        if(inboxLearner||bundleRound)return;
        const proof=receipt.rollout_metrics?.gpu_inference;
        if(count>0?(
            receipt.leased_gpu_inference!==true||
            (receipt.leased_gpu_count??1)!==count||
            receipt.rollout_processes<count||
            proof?.verified_workers!==receipt.rollout_processes||
            (count===2&&(
                !Array.isArray(proof?.gpu_pci_addresses)||
                proof.gpu_pci_addresses.length!==2||
                new Set(proof.gpu_pci_addresses).size!==2||
                proof.gpu_pci_addresses.some(pci=>
                    !context.gpu_pci_addresses.includes(pci))
            ))||
            !Number.isSafeInteger(proof?.model_forwards)||
            proof.model_forwards<receipt.rollout_processes
        ):(
            receipt.leased_gpu_inference!==undefined||
            receipt.leased_gpu_count!==undefined
        ))
            throw Error('Native Bees round evidence disagrees with the exact Hub GPU lease.');
    }

    function verifyInitialCollection(context,round,inputs,output) {
        const selected=round.receipt.initial_collection_selection;
        if(selected===undefined)return inputs;
        if(collectOnly||bundleRound||inboxLearner||distributedOptimizer||
            context.model_source_job_id||context.continuation_of_job_id||
            context.frozen_parameters?.continual_release!==true||!releasePlan)
            throw Error('Only the first physical continual learner may draw its own historical opponent.');
        validateSelection(selected);
        const root=path.join(output,'initial-collection');
        const sidecar=completionReceipt(root,'historical-round-00001.json');
        if(!sidecar||!isDeepStrictEqual(sidecar.receipt,selected)||
            selected.input_manifest_sha256!==inputs.manifestDigest||
            selected.input_checkpoint_sha256!==inputs.checkpointDigest||
            selected.plan_sha256!==pins.get(releasePlan)||
            selected.plan_sha256!==round.receipt.continual_release_plan?.plan_sha256||
            selected.seed_offset!==round.receipt.seed_offset||
            selected.seed_offset!==(context.frozen_parameters.seed_offset??0)||
            selected.opponent_slot!==context.frozen_parameters.refresh_opponent_slot||
            selected.opponent_slot===learnerSlot)
            throw Error('Initial historical selection differs from the authorized model and self-play plan.');
        if(selected.opponent_model_id===null)return inputs;
        const effective=path.join(root,'historical-round-00001.manifest.json');
        if(trustedFile(effective)!==effective||
            sha256(fs.readFileSync(effective))!==selected.effective_manifest_sha256)
            throw Error('Initial historical manifest changed after collection.');
        validateCollectionManifest(JSON.parse(fs.readFileSync(inputs.manifest,'utf8')),
            JSON.parse(fs.readFileSync(effective,'utf8')),selected,{
                baseDirectory:path.dirname(inputs.manifest),selectedDirectory:root,
            });
        return {...inputs,manifest:effective,manifestDigest:selected.effective_manifest_sha256,
            ...verifyModelDependencies(effective,new Map([[inputs.checkpoint,inputs.checkpointDigest]]),
                inputs.checkpoint,learnerSlot)};
    }

    function jobRound(context) {
        const output = jobRoot(context);
        const round = completedRound(output);
        if (!round) return null;
        verifyRoundGpuLease(context, round.receipt);
        if (!collectOnly) {
            const localGpuCount=gpuLeaseCount(context);
            const bundle=context.resource_bundle;
            const nodes=distributedOptimizer === undefined ? 1 : bundle?.size;
            if (distributedOptimizer !== undefined &&
                (!bundle || !UUID.test(String(bundle.id||'')) ||
                 bundle.index!==1 || !Number.isSafeInteger(nodes) ||
                 nodes<2 || nodes>8 ||
                 round.receipt.optimizer_group_id!==bundle.id ||
                 round.metrics.optimizer_group_id!==bundle.id))
                throw Error('Native checkpoint publisher does not own the first rank of an authorized Hub bundle.');
            if(distributedOptimizer!==undefined)
                verifiedOptimizerAttempt(output,round.receipt,{
                    required:true,group:bundle.id,nodeRank:0,nodeCount:nodes,
                });
            if (round.metrics.optimizer_gpu_workers!==localGpuCount*nodes ||
                round.metrics.optimizer_gpu_nodes!==(localGpuCount?nodes:0) ||
                round.metrics.optimizer_gpu_local_workers!==localGpuCount)
                throw Error('Native Bees global optimizer GPU ranks disagree with their Hub group lease.');
            if (localGpuCount*nodes>1) {
                const {perNode}=synchronizedOptimizerEvidence(round.metrics);
                if (!Number.isSafeInteger(context.cpu_quota) ||
                    perNode[0].threads>context.cpu_quota ||
                    perNode[0].interopThreads>context.cpu_quota)
                    throw Error('Native Bees publisher ranks exceeded their local Hub CPU quota.');
            } else if (
                !Number.isSafeInteger(context.cpu_quota) || context.cpu_quota<1 ||
                !Number.isSafeInteger(round.metrics.optimizer_torch_intraop_threads) ||
                !Number.isSafeInteger(round.metrics.optimizer_torch_interop_threads) ||
                round.metrics.optimizer_torch_intraop_threads<1 ||
                round.metrics.optimizer_torch_interop_threads<1 ||
                round.metrics.optimizer_torch_intraop_threads>context.cpu_quota ||
                round.metrics.optimizer_torch_interop_threads>context.cpu_quota
            ) {
                throw Error('Native Bees learner CPU threads exceeded its Hub lease.');
            }
        }
        const inputs = verifyInitialCollection(context,round,roundInputs(context),output);
        if (round.receipt.input_checkpoint_sha256 !== inputs.checkpointDigest ||
            round.receipt.input_manifest_sha256 !== inputs.manifestDigest)
            throw Error('Native Bees completion receipt disagrees with the approved inputs.');
        if (context.frozen_parameters) {
            const expected = context.frozen_parameters.refresh_opponent_slot ?? null;
            if ((round.metrics.refreshed_opponent_slot ?? null) !== expected)
                throw Error('Native Bees completed self-play promotion differs from the frozen job parameters.');
        }
        return round;
    }

    // The capture learner commits its rank output only after collective
    // consensus. The outer round receipt can be absent after interruption.
    // Bind a finalize-only request to BOTH immutable local commits.
    function optimizerRecoveryProof(context) {
        if(!distributedOptimizer||context.frozen_parameters?.optimizer_group!==true)
            return null;
        const output=jobRoot(context),bundle=context.resource_bundle;
        const node=bundle?.index-1,nodes=bundle?.size,local=gpuLeaseCount(context);
        const owner=distributedOptimizer.role==='owner';
        if(!bundle||!UUID.test(String(bundle.id||''))||
            !Number.isSafeInteger(node)||!Number.isSafeInteger(nodes)||
            nodes<2||nodes>8||node<0||node>=nodes||(node===0)!==owner||
            ![1,2].includes(local))return null;
        const saved=completionReceipt(output,'optimizer-attempt.json');
        const filename=owner?'metrics.json':'node-result.json';
        const finalizer=completionReceipt(path.join(output,'learner'),filename,2*1024*1024);
        if(!saved||!finalizer)return null;
        const inputs=roundInputs(context),attempt=saved.receipt,m=finalizer.receipt;
        const frozen=context.frozen_parameters;
        const runFile=curriculumRuns[0].run;
        const pinnedBundles=inboxLearner?frozen.rollout_bundles:
            JSON.parse(fs.readFileSync(runFile,'utf8')).rollout_bundles;
        const expectedReceipts=pinnedBundles?.map(item=>[
            item.sha256,inboxLearner?item.job_id:
                path.basename(path.dirname(path.resolve(path.dirname(runFile),item.path))),
        ]);
        if(attempt.schema_version!==1||attempt.kind!=='native_optimizer_attempt'||
            attempt.learner_group_id!==bundle.id||attempt.learner_node_rank!==node||
            attempt.learner_nodes!==nodes||attempt.learner_gpus!==local||
            attempt.device!=='cuda'||attempt.learner_backend!==distributedOptimizer.backend||
            attempt.input_checkpoint_sha256!==inputs.checkpointDigest||
            attempt.input_manifest_sha256!==inputs.manifestDigest||
            attempt.run_config_sha256!==pins.get(runFile)||
            attempt.trainer_sha256!==pins.get(trainer)||
            attempt.learner_slot!==(learnerSlot??null)||
            attempt.refresh_opponent_slot!==(frozen.refresh_opponent_slot??null)||
            attempt.torch_threads!==(frozen.optimizer_threads??Math.min(256,context.cpu_quota))||
            !Array.isArray(expectedReceipts)||!expectedReceipts.length||
            !isDeepStrictEqual(attempt.rollout_receipts,expectedReceipts)||
            m.schema_version!==1||m.optimizer_group_id!==bundle.id||
            m.input_checkpoint_sha256!==inputs.checkpointDigest||
            m.input_manifest_sha256!==inputs.manifestDigest)
            throw Error('Committed native optimizer output differs from the original frozen rank and inputs.');
        const inputSha=owner?m.optimizer_global_input_sha256:m.global_input_sha256;
        const modelSha=owner?m.optimizer_gpu_model_consensus_sha256:m.model_consensus_sha256;
        if(!SHA256.test(String(inputSha||''))||!SHA256.test(String(modelSha||'')))
            throw Error('Native optimizer has no completed consensus proof.');
        let checkpointSha=null;
        if(owner) {
            if(m.source!=='bees-native-ma-poca-v1'||
                m.optimizer_gpu_nodes!==nodes||m.optimizer_gpu_local_workers!==local||
                m.optimizer_gpu_workers!==nodes*local||m.learner_slot!==(learnerSlot??null)||
                m.refreshed_opponent_slot!==(frozen.refresh_opponent_slot??null)||
                !Number.isSafeInteger(m.optimizer_input_steps)||m.optimizer_input_steps<1)
                throw Error('Native optimizer publisher has incomplete final metrics.');
            synchronizedOptimizerEvidence(m);
            checkpointSha=verifiedRoundArtifacts({metrics:m,receipt:{
                next_checkpoint_sha256:m.next_checkpoint_sha256,
                next_manifest_sha256:m.next_manifest_sha256,
            }},output).checkpointDigest;
        }else if(m.kind!=='native_distributed_optimizer_node_complete'||
            m.node_rank!==node||m.node_count!==nodes||m.local_gpu_workers!==local||
            m.global_gpu_workers!==local*nodes||!Array.isArray(m.gpu_per_device)||
            m.gpu_per_device.length!==local||m.gpu_per_device.some((row,index)=>
                row.rank!==node*local+index||row.node_rank!==node||row.local_rank!==index))
            throw Error('Native optimizer worker lacks its completed rank output.');
        return {
            optimizer_attempt_sha256:sha256(fs.readFileSync(path.join(output,'optimizer-attempt.json'))),
            finalizer_sha256:sha256(fs.readFileSync(path.join(output,'learner',filename))),
            input_sha256:inputSha,model_consensus_sha256:modelSha,
            ...(owner?{checkpoint_sha256:checkpointSha}:{}),
        };
    }

    function completedWorker(context) {
        if (distributedOptimizer?.role!=='worker')
            throw Error('Only a Hub-owned native optimizer worker may publish a worker receipt.');
        const output=jobRoot(context);
        const file=completionReceipt(output,'round-worker-result.json',2*1024*1024);
        if(!file)return null;
        const {receipt,stat}=file;
        const bundle=context.resource_bundle;
        const node=bundle?.index-1;
        const nodes=bundle?.size;
        const local=gpuLeaseCount(context);
        const rows=receipt.gpu_per_device;
        // Node rank zero writes node-result.json only AFTER the global
        // consensus barrier. The Hub-facing worker receipt is a second
        // commit and must retain that exact source proof, including after
        // interruption and local job inspection.
        const nodeResult=completionReceipt(path.join(output,'learner'),'node-result.json');
        if(!SHA256.test(String(receipt.optimizer_node_receipt_sha256||''))||
            !nodeResult||
            sha256(fs.readFileSync(path.join(output,'learner','node-result.json')))!==
                receipt.optimizer_node_receipt_sha256||
            Object.entries(nodeResult.receipt).some(([key,value])=>
                !isDeepStrictEqual(value,receipt[key])))
            throw Error('Native optimizer worker completion lost its original rank consensus receipt.');
        const inputs=roundInputs(context);
        if(bundle&&UUID.test(String(bundle.id||'')))
            verifiedOptimizerAttempt(output,receipt,{
                required:true,group:bundle.id,nodeRank:node,nodeCount:nodes,
                inputCheckpoint:inputs.checkpointDigest,
                inputManifest:inputs.manifestDigest,
            });
        if (!bundle || !UUID.test(String(bundle.id||'')) ||
            !Number.isSafeInteger(node) || node<1 ||
            !Number.isSafeInteger(nodes) || nodes<2 || nodes>8 ||
            receipt.schema_version!==1 ||
            receipt.kind!=='native_distributed_optimizer_worker_complete' ||
            receipt.node_rank!==node || receipt.node_count!==nodes ||
            receipt.optimizer_group_id!==bundle.id ||
            receipt.local_gpu_workers!==local ||
            receipt.global_gpu_workers!==local*nodes ||
            receipt.input_checkpoint_sha256!==inputs.checkpointDigest ||
            receipt.input_manifest_sha256!==inputs.manifestDigest ||
            !SHA256.test(String(receipt.global_input_sha256||'')) ||
            !SHA256.test(String(receipt.model_consensus_sha256||'')) ||
            !Array.isArray(rows) || rows.length!==local ||
            rows.some(row=>!row || typeof row!=='object'))
            throw Error('Native optimizer worker completion disagrees with its pinned Hub node and model.');
        let threads=0,interopThreads=0;
        for(const [index,row] of rows.entries()) {
            if(row.rank!==node*local+index ||
                row.local_rank!==index || row.node_rank!==node ||
                row.device!=='cuda:'+index ||
                row.gradient_backend!==distributedOptimizer.backend ||
                !Number.isSafeInteger(row.gradient_syncs) || row.gradient_syncs<1 ||
                row.masked_loss_syncs!==row.gradient_syncs ||
                !Number.isSafeInteger(row.torch_intraop_threads) ||
                row.torch_intraop_threads<1 ||
                !Number.isSafeInteger(row.torch_interop_threads) ||
                row.torch_interop_threads<1 ||
                !Number.isFinite(row.update_wall_seconds) ||
                row.update_wall_seconds<0 ||
                !Number.isFinite(row.gradient_submission_wall_seconds) ||
                row.gradient_submission_wall_seconds<0 ||
                !Number.isFinite(row.masked_loss_submission_wall_seconds) ||
                row.masked_loss_submission_wall_seconds<0 ||
                !Number.isSafeInteger(row.torch_cuda_process_peak_allocated_bytes) ||
                row.torch_cuda_process_peak_allocated_bytes<0 ||
                !Number.isSafeInteger(row.torch_cuda_process_peak_reserved_bytes) ||
                row.torch_cuda_process_peak_reserved_bytes<0)
                throw Error('Native optimizer worker did not provide valid synchronized rank evidence.');
            threads+=row.torch_intraop_threads;
            interopThreads+=row.torch_interop_threads;
        }
        if(rows.some(row=>row.gradient_syncs!==rows[0].gradient_syncs) ||
            !Number.isSafeInteger(context.cpu_quota) ||
            threads>context.cpu_quota || interopThreads>context.cpu_quota)
            throw Error('Native optimizer worker synchronization or CPU quota disagrees with its Hub lease.');
        return {receipt,stat,threads,interopThreads};
    }

    return {
        ...evaluator,
        executable,
        cwd: path.dirname(runner),
        stop_policy: 'terminate-group',
        config_sha256: configSha256,
        // Local capability proof: one canonical source contract per
        // installed curriculum stage. The Hub only receives these digests,
        // never machine-local Level/scene paths or executable parameters.
        ...(collectOnly?{native_bees_curriculum_sources:curriculumRuns.map(stage=>({
            start_round:stage.start_round,
            source_run_contract_sha256:sourceContracts.get(stage.run),
        }))}:{}),
        // The adapter chooses an owned, immutable native output directory.
        // Hub can mirror verified model packages only after checkpoint proof.
        artifact_export_dir(jobId) {
            if(!UUID.test(String(jobId)))throw Error('Invalid native Bees artifact job.');
            return path.join(artifacts,jobId);
        },
        ...(collectOnly?{
            completion_ready(context) {
                // Reuse the same work-order/manifest/GPU validation as
                // collector telemetry. The committed receipt identifies
                // immutable captures; the authenticated artifact mirror
                // verifies their bytes before the optimizer can use them.
                return this.readProgress(context)!==null;
            },
        }:{}),
        ...(modelsInbox?{model_inbox_dir(){return modelsInbox;}}:{}),
        ...(optimizerInputsSha256?{optimizer_inputs_sha256:optimizerInputsSha256}:{}),
        gpu_execution: 'cuda',
        // The coordinator's native dual-GPU capability tag covers the
        // existing rollout-worker placement and the same MA-POCA learner.
        // Bundle-only jobs need no physical simulation here: both leased
        // devices perform synchronized native policy updates instead.
        gpu_dual_execution: 'native-rollouts',
        rocr_gpu_uuids,
        // Collection and optimization both run the same native model
        // inference backend. A collector may require GPU inference even
        // though it does not own an optimizer or the learner checkpoint.
        // Verify the exact PCI/HIP ordinal before either workload starts.
        gpu_verify_args(_parameters, context) {
            const ids=context?.gpu_pci_addresses ?? [context?.gpu_pci_address];
            if(!Array.isArray(ids)||![1,2].includes(ids.length)||
                ids.some(pci=>!PCI.test(String(pci)))||
                new Set(ids).size!==ids.length)
                throw Error('Native Bees ROCm verification requires one or two unique leased PCI GPUs.');
            return ['-B', path.join(__dirname, 'experiment_hub_tinybrains_rocm_verify.py'),
                ...ids];
        },
        ...(distributedOptimizer?{
            optimizer_recovery_ready:optimizerRecoveryProof,
            distributed_completion(context) {
                const bundle=context.resource_bundle;
                if(!bundle||!UUID.test(String(bundle.id||''))||
                    !Number.isSafeInteger(bundle.index)||
                    !Number.isSafeInteger(bundle.size)||
                    bundle.size<2||bundle.size>8||
                    (bundle.index===1)!==(distributedOptimizer.role==='owner'))
                    throw Error('Native distributed optimizer receipt has no authorized Hub node identity.');
                const ownerRound=distributedOptimizer.role==='owner'
                    ?jobRound(context):null;
                const evidence=distributedOptimizer.role==='worker'
                    ?completedWorker(context)?.receipt
                    :ownerRound?.metrics;
                const release=context.frozen_parameters?.continual_release===true
                    ?completedRelease(ownerRound,jobRoot(context)):null;
                if(context.frozen_parameters?.continual_release===true&&!release)
                    throw Error('Native optimizer owner has not completed the required generation release.');
                if(!evidence)throw Error('Native distributed optimizer exited without its local synchronized receipt.');
                const inputSha=distributedOptimizer.role==='worker'
                    ?evidence.global_input_sha256
                    :evidence.optimizer_global_input_sha256;
                const modelSha=distributedOptimizer.role==='worker'
                    ?evidence.model_consensus_sha256
                    :evidence.optimizer_gpu_model_consensus_sha256;
                if(evidence.optimizer_group_id!==bundle.id||
                    !SHA256.test(String(inputSha||''))||
                    !SHA256.test(String(modelSha||'')))
                    throw Error('Native optimizer evidence differs from the exact authorized group.');
                // Only rank zero publishes the physical MA-POCA checkpoint
                // and its measured learner work. Other nodes contribute to
                // consensus, but overlapping rank wall times are not additive.
                const historical=ownerRound?historicalUsage(context,ownerRound):null;
                const measured=distributedOptimizer.role==='owner'?{
                    optimizer_input_steps:evidence.optimizer_input_steps,
                    learner_wall_seconds:evidence.total_wall_seconds,
                    trajectory_processing_wall_seconds:
                        evidence.trajectory_processing_wall_seconds,
                    optimizer_update_wall_seconds:evidence.optimizer_update_wall_seconds,
                    learner_process_cpu_seconds:evidence.total_cpu_seconds,
                    synchronized_minibatches:evidence.optimizer_synchronized_minibatches,
                }:null;
                return {group_id:bundle.id,node_rank:bundle.index-1,
                    node_count:bundle.size,input_sha256:inputSha,
                    model_consensus_sha256:modelSha,
                    ...(measured?{learner_work:measured}:{}),
                    ...(historical?{historical_opponent_usage:historical}:{}),
                    ...(release?{continual_release:{
                        checkpoint_sha256:release.receipt.checkpoint_sha256,
                        parent_model_id:release.receipt.parent_model_id,
                        model_id:release.receipt.model_id,
                        training_step:release.receipt.training_step,
                        evaluation_report_id:release.receipt.evaluation_report_id,
                        passed:release.receipt.passed,
                        deployment_id:release.receipt.deployment_id,
                        deployed_model_id:release.receipt.deployed_model_id,
                        ...(release.receipt.evaluation_summary?{
                            evaluation_summary:release.receipt.evaluation_summary,
                        }:{}),
                        ...(release.receipt.collection_selection?{
                            collection_selection:release.receipt.collection_selection,
                        }:{}),
                        ...(release.receipt.release_attempt_wall_seconds!==undefined?{
                            release_attempt_wall_seconds:release.receipt.release_attempt_wall_seconds,
                        }:{}),
                    }}:{})};
            },
        }:{}),
        args(parameters, context) {
            const output = jobRoot(context);
            if(context.native_collector_resume===true&&
                (!collectOnly||!SHA256.test(String(parameters.collection_id||''))))
                throw Error('Native collector recovery requires its original pinned work order.');
            const {config_sha256, seed_offset, rollout_bundles, optimizer_threads, rollout_workers,
                optimizer_group, optimizer_inputs_sha256,
                physics_workers, collection_id, rollout_world_start, rollout_worlds,
                bundle_directory, refresh_opponent_slot,
                source_run_contract_sha256, native_round_number, continual_release} = parameters;
            if(native_round_number!==undefined&&
                (!collectOnly||collection_id===undefined||
                 !Number.isSafeInteger(native_round_number)||
                 native_round_number<1||native_round_number>MAX_TRAINING_ROUNDS))
                throw Error('Only Hub-owned native collector rounds can select curriculum stages.');
            const sourceStage=native_round_number===undefined
                ?curriculumRuns[0]
                :curriculumRuns.filter(stage=>
                    stage.start_round<=native_round_number).at(-1);
            const activeRun=sourceStage.run,activeConfig=sourceStage.config;
            const allowed = inboxLearner
                ? ['config_sha256', 'seed_offset', 'rollout_bundles', 'optimizer_threads',
                    'refresh_opponent_slot', 'optimizer_group', 'optimizer_inputs_sha256']
                : bundleRound
                    ? ['config_sha256', 'seed_offset', 'optimizer_threads',
                        'refresh_opponent_slot', 'optimizer_group', 'optimizer_inputs_sha256']
                    : collectOnly
                        ? ['config_sha256', 'seed_offset', 'rollout_workers', 'physics_workers',
                            'collection_id', 'rollout_world_start', 'rollout_worlds',
                            'bundle_directory', 'source_run_contract_sha256',
                            'native_round_number']
                        : ['config_sha256', 'seed_offset', 'optimizer_threads', 'rollout_workers',
                            'physics_workers', 'rollout_worlds', 'refresh_opponent_slot'];
            if (releasePlan) allowed.push('continual_release');
            if (continual_release !== undefined && (continual_release !== true || !releasePlan))
                throw Error('Continual release requires a locally installed plan and explicit authorization.');
            if (Object.keys(parameters).some(key => !allowed.includes(key)) ||
                config_sha256 !== configSha256 || !Number.isSafeInteger(seed_offset) || seed_offset < 0 ||
                (bundleRound && seed_offset !== 0))
                throw Error('Native Bees requires the approved configuration digest and a seed offset.');
            if ((distributedOptimizer === undefined && optimizer_group !== undefined) ||
                (distributedOptimizer !== undefined && optimizer_group !== true))
                throw Error('Only an installed native PPO distributed adapter may consume a frozen optimizer group.');
            if (distributedOptimizer !== undefined) {
                const group=context.resource_bundle;
                if (!group || !UUID.test(String(group.id||'')) ||
                    !Number.isSafeInteger(group.index) ||
                    !Number.isSafeInteger(group.size) ||
                    group.size<2 || group.size>8 ||
                    group.index<1 || group.index>group.size ||
                    (group.index===1)!==(distributedOptimizer.role==='owner') ||
                    seed_offset!==0 || context.project_id!==project)
                    throw Error('Native optimizer node has no approved Hub owner/worker bundle rank.');
            }
            if ((!collectOnly &&
                    (!Number.isSafeInteger(context.cpu_quota) ||
                     context.cpu_quota < 1)) ||
                (optimizer_threads !== undefined &&
                    (collectOnly || !Number.isSafeInteger(optimizer_threads) ||
                     optimizer_threads < 1 || optimizer_threads > 256 ||
                     optimizer_threads > context.cpu_quota)))
                throw Error('Optimizer threads must be positive and within the fixed Hub CPU quota.');
            // The coordinator owns machine/CPU/RAM leases. A native
            // collector job may additionally receive an immutable World
            // window and SHA-256 work-order identity; these select
            // simulation work *within* its existing Hub resource lease.
            if (collectOnly && (
                (collection_id !== undefined &&
                    (!/^[0-9a-f]{64}$/.test(String(collection_id)) ||
                        !Number.isSafeInteger(rollout_world_start) ||
                        rollout_world_start < 0 ||
                        (rollout_worlds !== undefined &&
                            (!Number.isSafeInteger(rollout_worlds) ||
                             rollout_worlds < 1 || rollout_worlds > 1024)))) ||
                (collection_id === undefined &&
                    (rollout_world_start !== undefined || rollout_worlds !== undefined ||
                        bundle_directory !== undefined)) ||
                (bundle_directory !== undefined &&
                    (typeof bundle_directory !== 'string' ||
                        !/^[A-Za-z0-9_-]{1,96}$/.test(bundle_directory) || !inbox)) ||
                (source_run_contract_sha256 !== undefined &&
                    (collection_id === undefined ||
                        !/^[a-f0-9]{64}$/.test(String(source_run_contract_sha256)) ||
                        source_run_contract_sha256 !== sourceContracts.get(activeRun)))
            ))
                throw Error('Native distributed work order needs an exact ID, bounded World window and safe inbox name.');
            const dualGpu=Array.isArray(context.gpu_pci_addresses);
            if (dualGpu && optimizer_threads !== undefined && optimizer_threads < 2)
                throw Error('Two GPU optimizer ranks require at least two CPU threads in the Hub budget.');
            // Each exclusive physical GPU requires its own persistent
            // model worker; expand the default native World pool rather
            // than forcing users to tune counts for every project.
            // The Hub reserves real CPUs, not merely a process slot.
            // A missing replica count means "use my lease", whereas an
            // explicit count in the frozen job or authored run is exact.
            // Cap the automatic fleet to avoid allocating hundreds of
            // physical Worlds for a simple duel on a very large machine.
            // The existing native rollout engine still owns every World,
            // its fixed-step gameplay, batched model inference and seeds.
            const authoredWorlds = activeConfig.levels?.length ?? 1;
            const defaultWorlds = Math.max(
                authoredWorlds,dualGpu ? 2 : 1,
                Math.min(32,context.cpu_quota));
            const activeWorlds = rollout_worlds ??
                activeConfig.rollout_worlds ?? defaultWorlds;
            const activeWorkers = rollout_workers ??
                Math.max(activeConfig.rollout_workers ?? 1,dualGpu ? 2 : 1);
            // Keep one persistent inference process per allocated GPU by
            // default: its shared model worker batches decisions across
            // independent arenas instead of launching tiny GPU kernels in
            // one Python process per CPU. Physics can run in parallel on
            // the remaining reserved cores. User-authored quotas win.
            const allocatedPhysicsWorkers = Math.min(
                128,Math.floor(context.cpu_quota / activeWorkers),
                Math.ceil(activeWorlds / activeWorkers));
            const activePhysicsWorkers = physics_workers === 'allocation'
                ? allocatedPhysicsWorkers
                : physics_workers ?? activeConfig.physics_workers ?? allocatedPhysicsWorkers;
            if (!bundleRound && !inboxLearner &&
                (!Number.isSafeInteger(activeWorkers) ||
                    activeWorkers < 1 || activeWorkers > 256 ||
                    !Number.isSafeInteger(context.cpu_quota) ||
                    activeWorkers > context.cpu_quota ||
                    !Number.isSafeInteger(activePhysicsWorkers) ||
                    activePhysicsWorkers < 1 || activePhysicsWorkers > 128 ||
                    activeWorkers * activePhysicsWorkers > context.cpu_quota ||
                    !Number.isSafeInteger(activeWorlds) ||
                    activeWorlds < 1 || activeWorlds > 1024 ||
                    activeWorkers > activeWorlds))
                throw Error('Effective rollout processes and per-process physics threads must fit the fixed Hub CPU quota and allocated World count.');
            for (const [file, digest] of pins) {
                if (sha256(fs.readFileSync(file)) !== digest)
                    throw Error('Native Bees pinned input changed after adapter installation.');
            }
            verifyModelDependencies(manifest, new Map([[input, pins.get(input)]]), input, learnerSlot);
            const pci = context.gpu_pci_address;
            const cudaUuid = context.gpu_cuda_uuid;
            const gpu = pci !== undefined || dualGpu;
            if (dualGpu && (
                !['bees_native','bees_native_collect','bees_native_optimizer_worker'].includes(context.project_id)||
                context.gpu_mode !== 'exclusive' ||
                context.gpu_pci_addresses.length !== 2 ||
                new Set(context.gpu_pci_addresses).size !== 2 ||
                context.gpu_pci_addresses.some(pci=>!PCI.test(String(pci))) ||
                cudaUuid !== undefined ||
                context.cpu_quota < 2
            ))
                throw Error('Two native GPU leases require exclusive GPUs and at least two CPUs.');
            if ((pci !== undefined && (
                    dualGpu || !PCI.test(String(pci)) ||
                    context.gpu_mode !== 'exclusive' ||
                    (cudaUuid !== undefined && !CUDA_UUID.test(String(cudaUuid))))) ||
                (!gpu && cudaUuid !== undefined))
                throw Error('Native Bees execution requires an exclusive one- or two-GPU lease or CPU-only placement.');
            const inputs = roundInputs(context);
            if ((distributedOptimizer !== undefined &&
                optimizer_inputs_sha256 !== optimizerInputsSha256) ||
                (distributedOptimizer === undefined &&
                    optimizer_inputs_sha256 !== undefined))
                throw Error('Frozen native optimizer installation identity disagrees with its pinned trainer, baseline model or collective backend.');
            // A subsequent group intentionally consumes a newer completed
            // checkpoint. Its actual model identity is enforced by the
            // authenticated Hub source pin and the optimizer's full-rank
            // SHA-256 input collective, not by the baseline installation SHA.
            if (distributedOptimizer !== undefined &&
                context.model_source_job_id == null &&
                optimizer_inputs_sha256 !== optimizerInputIdentity(
                    inputs.checkpointDigest,inputs.manifestDigest))
                throw Error('Initial native optimizer group input differs from its installed baseline.');
            if (refresh_opponent_slot !== undefined) {
                if (learnerSlot === undefined || !Number.isSafeInteger(refresh_opponent_slot) ||
                    refresh_opponent_slot < 0 || refresh_opponent_slot > 0xffffffff ||
                    refresh_opponent_slot === learnerSlot)
                    throw Error('Native Bees self-play requires a distinct existing uint32 opponent and explicit learner slot.');
                const current = JSON.parse(fs.readFileSync(inputs.manifest, 'utf8'));
                const opponents = current.models.filter(model => model.slot === refresh_opponent_slot);
                if (opponents.length !== 1 || !['mlagents','onnx'].includes(opponents[0].backend))
                    throw Error('Native Bees self-play promotion requires an existing MA-POCA opponent slot.');
                if (!activeConfig.levels?.some(level =>
                    [learnerSlot, refresh_opponent_slot].every(slot =>
                        Object.values(level.model_slots || {}).includes(slot))) && !inboxLearner)
                    throw Error('Native Bees training Levels must route the learner and selected opponent.');
            }
            if (!gpu && inputs.requiresGpuInference)
                throw Error('Native Bees GPU inference requires an exclusive GPU lease.');
            // Collect-only jobs run no optimizer. A GPU lease cannot help a
            // manifest whose every inference model is CPU-bound, so refuse
            // that placement rather than silently wasting the assigned GPU.
            if (collectOnly && gpu && !inputs.supportsGpuInference)
                throw Error('Native Bees GPU collection needs an accelerator-capable model backend.');
            if (distributedOptimizer !== undefined &&
                (!gpu || context.gpu_mode!=='exclusive' ||
                 context.cpu_quota < (dualGpu?2:1) ||
                 (optimizer_threads !== undefined &&
                  optimizer_threads < (dualGpu?2:1))))
                throw Error('Synchronized native optimizer nodes require exclusively leased GPUs and one CPU thread per rank.');
            if (context.continuation_of_job_id &&
                context.expected_parent_model_sha256 !== inputs.checkpointDigest)
                throw Error('Native Bees predecessor differs from the verified Hub checkpoint.');
            if (continual_release && (releaseConfig.evaluation_physics_workers > context.cpu_quota ||
                    (releaseConfig.evaluation_device === 'cuda:0' && !gpu)))
                throw Error('Continual evaluation must fit the checkpoint-owner CPU and GPU lease.');
            // An existing committed round belongs to this same job, not its
            // predecessor. The runner verifies its original input, trainer
            // and release plan before resuming the registry transaction.
            const committedRound = continual_release
                ?completionReceipt(output, 'round-result.json',2*1024*1024):null;
            const resumeRelease = committedRound!==null;
            const selectInitial = continual_release && !bundleRound && !inboxLearner &&
                !distributedOptimizer && !context.model_source_job_id &&
                !context.continuation_of_job_id &&
                (!resumeRelease||committedRound.receipt.initial_collection_selection!==undefined);
            if (context.native_release_checkpoint_sha256 !== undefined) {
                if (!resumeRelease)
                    throw Error('Release recovery must never start another optimizer round.');
                const round=jobRound({...context,frozen_parameters:parameters});
                if (!round?.receipt.continual_release_plan ||
                    verifiedRoundArtifacts(round,output).checkpointDigest!==
                        context.native_release_checkpoint_sha256)
                    throw Error('Release recovery checkpoint differs from the authorized committed round.');
            }
            const resumeOptimizer=context.native_optimizer_finalize;
            if(resumeOptimizer!==undefined) {
                const actual=optimizerRecoveryProof({...context,frozen_parameters:parameters});
                if(!actual||!isDeepStrictEqual(actual,resumeOptimizer))
                    throw Error('Native finalize-only recovery no longer owns the exact committed rank output.');
            }
            return ['-B', runner, activeRun, inputs.checkpoint, trainer, output,
                ...(resumeOptimizer!==undefined&&!resumeRelease?[
                    '--resume-optimizer','--optimizer-finalizer-sha256',
                    resumeOptimizer.optimizer_attempt_sha256,resumeOptimizer.finalizer_sha256,
                ]:[]),
                ...(continual_release ? ['--continual-release-plan', releasePlan] : []),
                ...(resumeRelease ? ['--resume-continual-release'] : []),
                ...(selectInitial ? ['--select-initial-historical-opponent'] : []),
                '--model-manifest', inputs.manifest, ...(binary ? ['--rollout-binary', binary] : []),
                '--stage-diagnostics',
                // Supervisor-owned exclusive GPU selection is already verified.
                // The round supplies cuda:0 to every resident PyTorch/MA-POCA
                // worker, without changing the immutable checkpoint manifest.
                ...(gpu && !inboxLearner && !bundleRound
                    ? ['--leased-gpu-inference',
                        ...(dualGpu?['--leased-gpu-count','2']:[])] : []),
                ...(collectOnly ? ['--collect-only'] : []),
                ...(context.native_collector_resume===true?['--resume-rollout']:[]),
                ...(collectOnly && inbox ? ['--bundle-inbox', inbox] : []),
                ...(collection_id === undefined ? [] : [
                    '--collection-id', collection_id,
                    '--rollout-world-start', String(rollout_world_start),
                    // Match the exact native World count admitted above.
                    // Dual-GPU collectors may need more replicas than
                    // the original one-Level template declares.
                    '--rollout-worlds', String(activeWorlds),
                ]),
                ...(bundle_directory === undefined ? [] : [
                    '--bundle-delivery-name', bundle_directory,
                ]),
                ...(inboxLearner ? bundleArguments(rollout_bundles) : []),
                '--device', gpu ? 'cuda' : 'cpu',
                ...(!collectOnly && dualGpu ? ['--learner-gpus', '2'] : []),
                ...(distributedOptimizer === undefined ? [] : [
                    '--learner-nodes', String(context.resource_bundle.size),
                    '--learner-node-rank', String(context.resource_bundle.index-1),
                    '--learner-group-id', context.resource_bundle.id,
                    '--learner-master-addr', distributedOptimizer.masterAddress,
                    '--learner-master-port', String(distributedOptimizer.masterPort),
                    '--learner-backend', distributedOptimizer.backend,
                ]),
                // Every native PPO learner, including a single CPU or
                // single-GPU rank, must use its Hub CPU lease. Previously
                // those modes inherited PyTorch's unbounded host defaults
                // unless an operator supplied optimizer_threads manually.
                // train_policy_round distributes this total across local
                // GPU ranks; no new scheduler or model configuration exists.
                ...(collectOnly ? [] : [
                    '--torch-threads', String(optimizer_threads ??
                        Math.min(256, context.cpu_quota)),
                ]),
                ...((rollout_workers === undefined && !dualGpu) ||
                    inboxLearner || bundleRound ? [] :
                    ['--rollout-workers', String(activeWorkers)]),
                // A Hub collector work order already supplied the
                // effective World count with its global partition start.
                // Never emit a second conflicting --rollout-worlds flag.
                ...((!inboxLearner && !bundleRound && collection_id === undefined) &&
                    (rollout_worlds !== undefined || dualGpu ||
                     (activeConfig.rollout_worlds === undefined &&
                      activeWorlds > authoredWorlds)) ?
                    ['--rollout-worlds', String(activeWorlds)] : []),
                ...((physics_workers !== undefined ||
                     (activeConfig.physics_workers === undefined &&
                      activePhysicsWorkers > 1)) ?
                    ['--physics-workers', String(activePhysicsWorkers)] : []),
                '--seed-offset', String(seed_offset),
                ...(learnerSlot === undefined ? [] : ['--learner-slot', String(learnerSlot)]),
                ...(refresh_opponent_slot === undefined ? [] :
                    ['--refresh-opponent-slot', String(refresh_opponent_slot)])];
        },
        ...(!collectOnly ? {
            ...(inbox ? {bundle_inbox_dir() { return inbox; }} : {}),
            ...(distributedOptimizer?.role==='worker'?{}:{
            release_recovery_ready(context) {
                if (context.frozen_parameters?.continual_release!==true || !releasePlan)
                    return null;
                const round=jobRound(context);
                if (!round) return null;
                if (round.receipt.continual_release_plan?.plan_sha256!==pins.get(releasePlan))
                    throw Error('Committed round differs from the installed continual release plan.');
                const verified=verifiedRoundArtifacts(round,jobRoot(context));
                const metrics=round.metrics;
                return {checkpoint_sha256:verified.checkpointDigest,
                    ...(distributedOptimizer?{
                        input_sha256:metrics.optimizer_global_input_sha256,
                        model_consensus_sha256:metrics.optimizer_gpu_model_consensus_sha256,
                    }:{})};
            },
            async checkpoint_ready(context) {
                const output = jobRoot(context);
                const round = jobRound(context);
                if (!round || !releaseReady(round, output,
                    context.frozen_parameters?.continual_release === true)) return false;
                const verified = verifiedOutput(round, output);
                if (gallery) {
                    // The verified learner checkpoint is already resumable.
                    // A player-save permission error must never make the
                    // coordinator misreport a valid learner as lacking its
                    // checkpoint. Publication is an independent opt-in game
                    // handoff; repeated Inspect requests retry it safely.
                    // The async child leaves the agent heartbeat responsive.
                    try {
                        for (const file of [...gallerySources, ...gallerySourcePins.keys()]) {
                            if (sha256(fs.readFileSync(file)) !== pins.get(file))
                                throw Error('Native Bees gallery source or publisher changed after adapter installation.');
                        }
                        // Local training retains exact-byte source identity.
                        // Distributed releases are independently authenticated
                        // by the publisher's native v2 portable scene contract,
                        // which excludes Windows/Linux installation paths.
                        if (!bundleRound &&
                            round.receipt.source_run_config_sha256 !== pins.get(galleryRun))
                            throw Error('Native game gallery physical source differs from verified local run.');
                        const gameId = 'hub-' + context.job_id;
                        const selectedManifestArgs =
                            verified.manifest === path.join(output, 'learner', 'manifest.json')
                                ? [] : ['--selected-manifest', verified.manifest,
                                       '--selected-manifest-sha256', verified.manifestDigest];
                        const {stdout} = await execFileAsync(executable, [
                            '-B', publisher, galleryRun, output, gallery, gameId,
                            String(learnerSlot), pins.get(galleryRun),
                            ...selectedManifestArgs,
                        ], {
                            cwd: path.dirname(publisher),
                            timeout: 120000,
                            maxBuffer: 8192,
                        });
                        const published = JSON.parse(stdout);
                        if (published.kind !== 'native_hub_game_registered' ||
                            published.game_id !== gameId ||
                            published.checkpoint_sha256 !== verified.checkpointDigest)
                            throw Error('Native Bees gallery publication lacks verified Hub model identity.');
                    } catch (error) {
                        console.error('[experiment-hub-bees] Optional game-gallery publication failed for ' +
                            context.job_id + ': ' + String(error.message || error));
                    }
                }
                return true;
            },
            model_checkpoint_sha256(context) {
                const output = jobRoot(context);
                const round = jobRound(context);
                if (!round || !releaseReady(round, output,
                    context.frozen_parameters?.continual_release === true))
                    throw Error('Native Bees generation is not ready for model handoff.');
                return verifiedOutput(round, output).checkpointDigest;
            },
            }),
        } : {}),
        readProgress(context) {
            if(distributedOptimizer?.role==='worker') {
                const worker=completedWorker(context);
                if(!worker)return null;
                const rows=worker.receipt.gpu_per_device;
                const metrics={
                    optimizer_gpu_nodes:{value:worker.receipt.node_count,unit:'count'},
                    optimizer_gpu_local_workers:{value:rows.length,unit:'count'},
                    optimizer_gpu_worker_intraop_threads:{value:worker.threads,unit:'count'},
                    optimizer_gpu_worker_interop_threads:{value:worker.interopThreads,unit:'count'},
                    optimizer_synchronized_minibatches:{value:rows[0].gradient_syncs,unit:'count'},
                };
                rows.forEach((row,index)=>{
                    metrics['optimizer_gpu_'+index+'_update_wall_seconds']={
                        value:row.update_wall_seconds,unit:'seconds',
                    };
                    metrics['optimizer_gpu_'+index+'_gradient_submission_seconds']={
                        value:row.gradient_submission_wall_seconds,unit:'seconds',
                    };
                    metrics['optimizer_gpu_'+index+'_masked_loss_submission_seconds']={
                        value:row.masked_loss_submission_wall_seconds,unit:'seconds',
                    };
                    metrics['optimizer_gpu_'+index+'_peak_allocated_bytes']={
                        value:row.torch_cuda_process_peak_allocated_bytes,unit:'bytes',
                    };
                    metrics['optimizer_gpu_'+index+'_peak_reserved_bytes']={
                        value:row.torch_cuda_process_peak_reserved_bytes,unit:'bytes',
                    };
                    optimizerResourceMeasurements(metrics,'optimizer_gpu_'+index+'_',
                        row.update_resource_measurements);
                });
                return validateProgress({
                    schema_version:1,source:'hub-metrics-v1',
                    experiment_id:context.job_id,segment_id:'optimizer_worker',
                    source_modified_at:worker.stat.mtime.toISOString(),
                    steps_completed:rows[0].gradient_syncs,metrics,
                },project);
            }
            if (collectOnly) {
                const bundle = completionReceipt(jobRoot(context), 'rollout-bundle.json',2*1024*1024);
                if (!bundle) return null;
                const {receipt, stat} = bundle;
                const rollout = receipt.rollout_metrics;
                const inputs = roundInputs(context);
                const frozen = context.frozen_parameters;
                // The collector receipt is observational, but it must still
                // describe the exact Hub-authorized source and physical work.
                // Otherwise an old or unrelated bundle could appear in the
                // experiment's learning and throughput charts.
                if (!frozen || !Number.isSafeInteger(frozen.seed_offset) ||
                    receipt.seed_offset !== frozen.seed_offset ||
                    (frozen.collection_id !== undefined &&
                        receipt.collection_id !== frozen.collection_id) ||
                    (frozen.source_run_contract_sha256 !== undefined &&
                        receipt.source_run_contract_sha256 !==
                            frozen.source_run_contract_sha256) ||
                    (frozen.rollout_world_start !== undefined &&
                        receipt.partition?.world_start !== frozen.rollout_world_start) ||
                    (frozen.rollout_worlds !== undefined &&
                        receipt.partition?.world_count !== frozen.rollout_worlds) ||
                    (frozen.rollout_workers !== undefined &&
                        receipt.rollout_processes !== frozen.rollout_workers) ||
                    (Number.isSafeInteger(frozen.physics_workers) &&
                        receipt.physics_workers_per_process !== frozen.physics_workers) ||
                    receipt.partition?.world_count !== receipt.rollout_worlds ||
                    receipt.captures?.length !== receipt.rollout_processes)
                    throw Error('Native Bees collector metrics differ from the issued Hub work order.');
                if (receipt.schema_version !== 1 || receipt.kind !== 'native_rollout_bundle' ||
                    receipt.input_checkpoint_sha256 !== inputs.checkpointDigest ||
                    receipt.input_manifest_sha256 !== inputs.manifestDigest ||
                    receipt.learner_slot !== (learnerSlot ?? null) ||
                    !Array.isArray(receipt.captures) || !receipt.captures.length ||
                    !Number.isSafeInteger(rollout?.successful_policy_rows) || rollout.successful_policy_rows < 1 ||
                    !Number.isSafeInteger(rollout.successful_world_steps) || rollout.successful_world_steps < 1 ||
                    !Number.isFinite(rollout.wall_seconds) || rollout.wall_seconds <= 0)
                    throw Error('Invalid native Bees rollout bundle receipt.');
                verifyRoundGpuLease(context, receipt);
                return validateProgress({
                    schema_version: 1, source: 'hub-metrics-v1',
                    experiment_id: context.job_id, segment_id: 'collection',
                    source_modified_at: stat.mtime.toISOString(),
                    steps_completed: rollout.successful_policy_rows,
                    metrics: {
                        rollout_world_steps: {value: rollout.successful_world_steps, unit: 'count'},
                        rollout_policy_rows: {value: rollout.successful_policy_rows, unit: 'count'},
                        rollout_wall_seconds: {value: rollout.wall_seconds, unit: 'seconds'},
                        rollout_world_steps_per_second: {
                            value: rollout.successful_world_steps / rollout.wall_seconds, unit: 'rate',
                        },
                        rollout_policy_rows_per_second: {
                            value: rollout.successful_policy_rows / rollout.wall_seconds, unit: 'rate',
                        },
                        rollout_workers: {value: receipt.captures.length, unit: 'count'},
                        ...rolloutPhysicsMeasurements(rollout),
                        ...rolloutResourceMeasurements(rollout),
                        ...distributedRolloutCoverage(rollout),
                        ...rolloutGpuMeasurements(rollout),
                        ...rolloutReinforcementMeasurements(rollout),
                        ...rolloutReinforcementWakeupMeasurements(rollout),
                        ...rolloutQueenControllerMeasurements(rollout),
                        ...rolloutBorderMeasurements(rollout),
                        ...rolloutLiveShipMeasurements(rollout),
                        ...rolloutSceneCacheMeasurements(rollout),
                        ...rolloutPolicyBoundaryMeasurements(rollout),
                        ...rolloutPolicyObservationMeasurements(rollout),
                        ...(rollout.sampled_model_timing ? {
                            rollout_sampled_model_calls: {
                                value: rollout.sampled_model_timing.calls, unit: 'count',
                            },
                            rollout_sampled_model_rows: {
                                value: rollout.sampled_model_timing.rows, unit: 'count',
                            },
                            rollout_sampled_model_wall_seconds: {
                                value: rollout.sampled_model_timing.wall_seconds, unit: 'seconds',
                            },
                        } : {}),
                        ...(rollout.worker_execution_min_seconds !== undefined ? {
                            rollout_worker_execution_min_seconds: {
                                value: rollout.worker_execution_min_seconds, unit: 'seconds',
                            },
                            rollout_worker_execution_max_seconds: {
                                value: rollout.worker_execution_max_seconds, unit: 'seconds',
                            },
                            rollout_worker_world_steps_min: {
                                value: rollout.worker_world_steps_min, unit: 'count',
                            },
                            rollout_worker_world_steps_max: {
                                value: rollout.worker_world_steps_max, unit: 'count',
                            },
                        } : {}),
                        ...(receipt.delivery ? {
                            rollout_delivery_bytes: {value: receipt.delivery.bytes, unit: 'bytes'},
                            rollout_delivery_seconds: {value: receipt.delivery.copy_wall_seconds, unit: 'seconds'},
                        } : {}),
                    },
                }, project);
            }
            const round = jobRound(context);
            if (!round) return null;
            const {receipt, metrics, stat} = round;
            const rollout = receipt.rollout_metrics;
            const modelTiming = rollout?.sampled_model_timing;
            if (context.frozen_parameters?.continual_release === true &&
                    !receipt.continual_release_plan)
                throw Error('Native Bees round lacks its authorized continual release plan.');
            const release = completedRelease(round, jobRoot(context));
            const historical=historicalUsage(context,round);
            return validateProgress({
                schema_version: 1, source: 'hub-metrics-v1',
                experiment_id: context.job_id, segment_id: 'training',
                source_modified_at: new Date(Math.max(stat.mtimeMs, release?.stat.mtimeMs ?? 0)).toISOString(),
                steps_completed: metrics.optimizer_input_steps,
                metrics: {
                    ...(historical?{
                        historical_opponent_decision_rows:{value:historical.opponent_decision_rows,unit:'count'},
                        historical_opponent_decision_fraction:{
                            value:historical.opponent_decision_rows/historical.total_decision_rows,unit:'ratio',
                        },
                    }:{}),
                    ...(release ? {
                        continual_promotion_passed: {value: Number(release.receipt.passed), unit: 'count'},
                        continual_training_step: {value: release.receipt.training_step, unit: 'count'},
                        ...releaseProgressMetrics(release.receipt),
                        ...(release.receipt.collection_selection?{
                            continual_historical_opponent_selected:{
                                value:Number(release.receipt.collection_selection.opponent_model_id!==null),
                                unit:'count',
                            },
                        }:{}),
                        ...(release.receipt.release_attempt_wall_seconds!==undefined?{
                            continual_release_attempt_wall_seconds: {
                                value:release.receipt.release_attempt_wall_seconds,unit:'seconds',
                            },
                        }:{}),
                    } : {}),
                    ...(rollout ? {
                        ...rolloutPhysicsMeasurements(rollout),
                        ...rolloutResourceMeasurements(rollout),
                        ...distributedRolloutCoverage(rollout),
                        ...rolloutGpuMeasurements(rollout),
                        ...rolloutReinforcementMeasurements(rollout),
                        ...rolloutReinforcementWakeupMeasurements(rollout),
                        ...rolloutQueenControllerMeasurements(rollout),
                        ...rolloutBorderMeasurements(rollout),
                        ...rolloutLiveShipMeasurements(rollout),
                        ...rolloutSceneCacheMeasurements(rollout),
                        ...rolloutPolicyBoundaryMeasurements(rollout),
                        ...rolloutPolicyObservationMeasurements(rollout),
                        rollout_world_steps: {value: rollout.successful_world_steps, unit: 'count'},
                        rollout_policy_rows: {value: rollout.successful_policy_rows, unit: 'count'},
                        // Actual replicas, not the template count: Hub
                        // leases can expand a game source into many Worlds.
                        rollout_worlds: {value: rollout.worlds, unit: 'count'},
                        // One-process and locally parallel rollouts record
                        // true elapsed time. Imported multi-machine bundles
                        // record the SUM of overlapping collector seconds.
                        ...(rollout.collector_count != null ? {
                            rollout_workers: {
                                value: rollout.total_rollout_processes, unit: 'count',
                            },
                        } : {
                            rollout_wall_seconds: {
                                value: rollout.wall_seconds, unit: 'seconds',
                            },
                        }),
                        ...(rollout.collector_count != null ? {} : rollout.workers ? {
                            rollout_workers: {value: rollout.workers, unit: 'count'},
                            ...(rollout.worker_execution_min_seconds !== undefined ? {
                                rollout_worker_execution_min_seconds: {
                                    value: rollout.worker_execution_min_seconds, unit: 'seconds',
                                },
                                rollout_worker_execution_max_seconds: {
                                    value: rollout.worker_execution_max_seconds, unit: 'seconds',
                                },
                                rollout_worker_world_steps_min: {
                                    value: rollout.worker_world_steps_min, unit: 'count',
                                },
                                rollout_worker_world_steps_max: {
                                    value: rollout.worker_world_steps_max, unit: 'count',
                                },
                            } : {}),
                        } : {
                            rollout_startup_seconds: {value: rollout.startup_wall_seconds, unit: 'seconds'},
                            rollout_execution_seconds: {value: rollout.execution_wall_seconds, unit: 'seconds'},
                            rollout_finalization_seconds: {value: rollout.finalization_wall_seconds, unit: 'seconds'},
                        }),
                        ...roundThroughputMeasurements(receipt, rollout, metrics),
                    } : {}),
                    ...(receipt.rollout_bundles ? {
                        imported_rollout_bundles: {value: receipt.rollout_bundles.length, unit: 'count'},
                    } : {}),
                    ...(modelTiming ? {
                        rollout_sampled_model_calls: {value: modelTiming.calls, unit: 'count'},
                        rollout_sampled_model_rows: {value: modelTiming.rows, unit: 'count'},
                        rollout_sampled_model_wall_seconds: {value: modelTiming.wall_seconds, unit: 'seconds'},
                    } : {}),
                    episodes: {value: metrics.episodes, unit: 'count'},
                    opponent_steps: {value: metrics.opponent_steps, unit: 'count'},
                    terminal_steps: {value: metrics.terminal_steps, unit: 'count'},
                    optimizer_update_wall_seconds: {value: metrics.optimizer_update_wall_seconds, unit: 'seconds'},
                    trajectory_processing_wall_seconds: {value: metrics.trajectory_processing_wall_seconds, unit: 'seconds'},
                    // Rates are emitted by roundThroughputMeasurements with
                    // explicit local or independent-collector scope.
                    ...learnerMeasurements(metrics),
                },
            }, PROJECT);
        },
    };
}

module.exports = {createNativeBeesAdapter};
