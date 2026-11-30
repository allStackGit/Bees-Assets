'use strict';

// Locally trusted TinyBrains persistent-PPO adapter for the opt-in Docker owner.
// A Hub job copies only its seed checkpoint, frozen run spec and gate proof;
// frozen opponents remain referenced from an immutable, read-only source run.
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const crypto=require('node:crypto');
const {spawnSync}=require('node:child_process');
const {validateProgress,MAX_TINYBRAINS_COLLECTORS}=require('./experiment_hub_progress');
const {fixedCpuParallelism,approvedEndpointSubset}=require('./experiment_hub_resources');
const {applyOverrides,described}=require('./experiment_hub_design_fields');
const {evaluationReader,modelFileSha256}=require('./experiment_hub_evaluation');
const opponentLibrary=require('./experiment_hub_tinybrains_eval_library');

const UUID=/^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;
const PROFILE=/^[a-z][a-z0-9_-]{0,47}$/;
const SHA=/^[0-9a-f]{64}$/;
const PCI=/^[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$/;
const CUDA_UUID=/^GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i;
const TAIL=256*1024;
const MAX_PROGRESS_ROW_TAIL=8*1024*1024;
const PROJECT_IN='/workspace/projects/tinybrains/Ants-MAPOCA';
const HUB_IN='/workspace/projects/experiment-hub/Assets';
const JOBS_IN='/workspace/experiments/experiment-hub/tinybrains-jobs';
const SOURCE_IN='/workspace/experiments/tinybrains/mini-learning';
const CACHE_IN='/workspace/cache/tinybrains';
const REMOTE_KEY_IN='/workspace/private/tinybrains-rollouts';

// Large completed-update rows may fit in the final 8 MiB scan without
// including the *preceding* full row. Read that predecessor separately so
// end-to-end actions/s remains available when match evidence is extensive.
// This is optional telemetry: an oversized predecessor yields no rate.
function previousHistoryRow(fd,endExclusive) {
    let bytes=Math.min(endExclusive,TAIL);
    while(bytes>0) {
        const offset=endExclusive-bytes;
        const buffer=Buffer.alloc(bytes);
        if(fs.readSync(fd,buffer,0,bytes,offset)!==bytes)
            throw Error('TinyBrains training history changed during read.');
        const text=buffer.toString('utf8');
        const lineStart=text.lastIndexOf('\n');
        if(lineStart>=0||offset===0)
            return JSON.parse(text.slice(lineStart+1));
        if(bytes>=MAX_PROGRESS_ROW_TAIL)return null;
        bytes=Math.min(endExclusive,MAX_PROGRESS_ROW_TAIL,bytes*2);
    }
    return null;
}

// Capabilities are a subset of the actual committed-update reader below.
// A capability means this installed runtime can publish the field, not that
// every update is guaranteed to contain it. Slot-specific fields appear when
// observed and need not be guessed for nonexistent workers.
const TINYBRAINS_METRIC_CATALOG={
    base:[
        'total_ppo_updates','engine_steps','engine_steps_per_second',
        'ant_decisions','ant_decisions_per_second',
        'group_states','group_states_per_second',
        'gae_trajectory_count','gae_trajectory_turns_mean',
        'gae_trajectory_turns_min','gae_trajectory_turns_p10',
        'gae_trajectory_turns_p50','gae_trajectory_turns_p90',
        'gae_trajectory_turns_max','gae_trajectory_terminal_fraction',
        'rollout_shard_count','rollout_shard_decisions_mean',
        'rollout_shard_decisions_max',
        'update_wall_time','elapsed_training_seconds',
        'collection_seconds','optimization_seconds','overlap_seconds',
        'policy_lag_mean','policy_lag_min','policy_lag_max','policy_version_count',
        'policy_stale_decisions','policy_stale_fraction',
        'rollout_model_refresh_seconds','rollout_engine_step_seconds',
        'rollout_learner_inference_seconds','rollout_observation_encode_seconds',
        'rollout_opponent_inference_seconds','rollout_result_processing_seconds',
        'collector_wait_seconds','collector_critical_path_seconds',
        'rollout_engine_cpu_seconds_total','ppo_minibatches','ppo_microbatches',
        'ppo_compiled_loss_active','ppo_compiled_loss_batches',
        'ppo_compiled_loss_qualified','ppo_compiled_loss_mismatches',
        'ppo_graph_mode_requested',
        'ppo_fused_adam_active','ppo_fused_adam_selected',
        'ppo_fused_adam_settled','ppo_fused_adam_steps',
        'ppo_fused_adam_preflight_failed','ppo_fused_adam_restored',
        'ppo_fused_adam_probe_samples',
        'gpu_optimizer_fused_adam','gpu_optimizer_fused_adam_qualified',
        'ppo_compile_fallbacks','ppo_compile_calibration_complete',
        'ppo_compile_compiled_samples','ppo_compile_eager_samples',
        'ppo_compile_restored','ppo_gradient_foreach_batches',
        'loss','policy_loss','value_loss','baseline_loss','entropy',
        'actor_grad_norm','group_grad_norm','baseline_grad_norm',
        'states_per_microbatch','learning_rate','gae_lambda','rss_mb',
        'training_wins','training_losses','training_draws',
        'training_completed_matches','training_win_rate','training_score_rate',
        'training_matches_2p','training_matches_4p','training_matches_6p',
        'training_share_2p','training_share_4p','training_share_6p',
        'training_distinct_maps','training_map_coverage_ratio',
        'training_mean_score','training_mean_score_margin',
        'training_scored_matches','training_opponent_margin_matches',
        'training_mean_match_turns','food_gathered_exact',
        'food_gathered_verified_matches','combat_kills_exact',
        'combat_kills_verified_matches','births_observed','deaths_observed',
        'population_peak','visible_food_mean','combat_exposure_fraction',
        'episodes_ended','terminal_rewards','carried_matches',
        'completed_trajectory_pixels','completed_batch_pixels','collected_ant_decisions',
        'rollout_batch_pixels','batch_board_pixels','collected_group_states',
        'completed_trajectories','completed_trajectory_turns','completed_trajectory_mean_turns',
        'completed_buffer_states','completed_buffer_pixels','completed_buffer_actions',
        'unfinished_trajectory_count','unfinished_trajectory_states',
        'collector_count','ppo_board_pixel_samples','ppo_max_board_cells',
        'ppo_packed_remote_behavior_states','rollout_onnx_calls',
        'rollout_onnx_batches','rollout_onnx_batched_states','rollout_onnx_states',
        'local_engine_count','local_engine_active_count',
        'local_engine_actions_per_second','local_engine_wall_seconds',
        'local_engine_critical_seconds',
        'rollout_sparse_gather_direct_batches',
        'rollout_sparse_gather_calibrations',
        'rollout_opponent_input_bank_reuses',
        'rollout_opponent_vmap_graph_replays',
        'rollout_board_packed_bank_reuses',
        'ppo_pinned_upload_reuses',
        'ppo_gpu_index_uploads_saved','ppo_gpu_index_upload_bytes',
        'gpu_execution_shared_inference_calls',
        'gpu_execution_shared_inference_selected',
        'gpu_execution_shared_inference_stream_calls',
        'gpu_execution_shared_inference_graph_calls',
        'gpu_execution_shared_inference_graph_releases',
        'gpu_execution_shared_inference_graph_evictions',
        'gpu_execution_shared_inference_strategy_evictions',
        'gpu_execution_shared_inference_calibrations',
        'gpu_execution_shared_inference_fallbacks',
        'gpu_execution_shared_learner_calls',
        'gpu_execution_shared_learner_selected',
        'gpu_execution_shared_learner_stream_calls',
        'gpu_execution_shared_learner_graph_calls',
        'gpu_execution_shared_learner_graph_releases',
        'gpu_execution_shared_learner_graph_evictions',
        'gpu_execution_shared_learner_strategy_evictions',
        'gpu_execution_shared_learner_refreshes',
        'gpu_execution_shared_learner_calibrations',
        'gpu_execution_shared_learner_fallbacks',
        'gpu_execution_shared_learner_admitted',
        'gpu_execution_shared_reporting_collectors',
        'gpu_execution_shared_total_collectors',
    ],
    remote_rollouts:[
        'remote_policy_snapshot_seconds','remote_opponent_snapshot_seconds',
    ],
};
// Derive bounded, project-neutral chart measurements from the trainer's
// committed update, not from GPU utilization guesses or incomplete rollouts.
// Keep exact game events distinct from observation-based food/combat proxies.
function recordedTinyBrainsMetrics(row,updateWall) {
    const metrics={};
    function add(name,value,unit) {
        if(!Number.isFinite(value)||Math.abs(value)>1e12||
            (unit==='count'&&(!Number.isSafeInteger(value)||value<0))||
            (['rate','seconds','mb'].includes(unit)&&value<0)||
            (unit==='ratio'&&(value<0||value>1)))return;
        metrics[name]={value,unit};
    }
    add('total_ppo_updates',row.update,'count');
    add('engine_steps',row.engine_steps,'count');
    add('simulation_match_steps',row.simulation_match_steps,'count');
    // Actual completed learner matches across collectors, not map inventory.
    // Old runs without these counters remain unchanged.
    const classes=row.training_player_count_counts;
    if(classes&&typeof classes==='object'&&!Array.isArray(classes)&&
        Object.keys(classes).every(name=>['2p','4p','6p'].includes(name))&&
        Object.values(classes).every(value=>Number.isSafeInteger(value)&&value>=0)) {
        const total=Object.values(classes).reduce((sum,value)=>sum+value,0);
        for(const name of ['2p','4p','6p']) {
            const count=classes[name]||0;
            add('training_matches_'+name,count,'count');
            if(total)add('training_share_'+name,count/total,'ratio');
        }
    }
    const maps=row.training_map_counts;
    if(maps&&typeof maps==='object'&&!Array.isArray(maps)&&
        Object.keys(maps).length<=128&&
        Object.entries(maps).every(([id,value])=>
            /^[a-z0-9_-]{1,48}$/.test(id)&&
            Number.isSafeInteger(value)&&value>0)) {
        add('training_distinct_maps',Object.keys(maps).length,'count');
        const configured=Array.isArray(row.training_maps)?row.training_maps.length:0;
        if(configured&&configured<=128)
            add('training_map_coverage_ratio',
                Object.keys(maps).length/configured,'ratio');
        // Per-board fields are sparse: never invent zero for an unobserved
        // board. Complete native history retains every individual match.
        for(const [id,count] of Object.entries(maps)) {
            const key='training_map_'+id.replace(/-/g,'_');
            if(key.length<=64)add(key,count,'count');
        }
    }
    if(updateWall!==null&&updateWall>0) {
        add('update_wall_time',updateWall,'seconds');
        add('engine_steps_per_second',row.engine_steps/updateWall,'rate');
        add('simulation_match_steps_per_second',
            row.simulation_match_steps/updateWall,'rate');
        add('ant_decisions_per_second',row.ant_decisions/updateWall,'rate');
        add('group_states_per_second',row.group_states/updateWall,'rate');
    }
    for(const name of ['collection_seconds','rollout_model_refresh_seconds',
        'rollout_engine_step_seconds','rollout_observation_prepare_seconds',
        'rollout_learner_inference_seconds','rollout_learner_gpu_stream_seconds',
        'rollout_opponent_processing_seconds',
        'rollout_opponent_gpu_stream_seconds',
        'rollout_fused_gpu_stream_seconds',
        'rollout_result_processing_seconds','rollout_bootstrap_seconds',
        'rollout_returns_seconds',
        'simulation_engine_roundtrip_seconds','simulation_dispatch_queue_seconds',
        'simulation_batch_wall_seconds','simulation_last_child_gap_seconds',
        'simulation_prefetch_overlap_seconds',
        'optimization_seconds','checkpoint_seconds',
        'collector_wait_seconds','collector_critical_path_seconds',
        'collector_dispatch_queue_max_seconds','collector_dispatch_tail_seconds',
        'gpu_role_startup_seconds',
        'remote_collector_join_wait_seconds','remote_collector_exposed_wait_seconds',
        'remote_transport_connect_max_seconds',
        'remote_connect_exposed_seconds',
        'collection_merge_seconds','collection_lease_accounting_seconds',
        'overlap_seconds','local_gpu_join_wait_seconds',
        'local_gpu_wait_after_local_max_seconds',
        'remote_policy_snapshot_seconds',
        'remote_network_launch_delay_seconds',
        'remote_network_prep_exposed_seconds',
        'remote_policy_shared_encode_seconds',
        'rollout_observation_encode_seconds','rollout_opponent_inference_seconds',
        'collector_elapsed_spread_seconds','rollout_engine_cpu_seconds_total',
        'rollout_engine_cpu_seconds','checkpoint_write_seconds',
        'remote_opponent_snapshot_seconds',
        'ppo_profile_host_seconds','ppo_advantages_seconds',
        'ppo_ordering_seconds','ppo_zero_grad_seconds',
        'ppo_grouping_seconds','ppo_data_preparation_seconds',
        'ppo_forward_loss_seconds','ppo_loss_finite_check_seconds',
        'ppo_finite_gradient_check_seconds',
        'ppo_backward_seconds','ppo_metric_readback_seconds',
        'ppo_diagnostic_aggregation_seconds',
        'ppo_gradient_processing_seconds','ppo_optimizer_step_seconds',
        'ppo_parameter_finite_check_seconds',
        // CPU preparation may overlap GPU work; only wait is an exposed
        // learner stall. Pinned transfer enqueue is host wall, not PCIe time.
        'ppo_prep_cpu_seconds','ppo_prep_wait_seconds',
        'ppo_prep_background_cpu_seconds',
        'ppo_prep_background_wait_seconds',
        'ppo_prep_pin_seconds','ppo_prep_h2d_enqueue_seconds',
        'rollout_sparse_gather_calibration_seconds',
        'rollout_opponent_input_bank_probe_seconds',
        'rollout_opponent_vmap_graph_setup_seconds',
        'rollout_board_packed_pin_reuse_wait_seconds',
        'rollout_legacy_critic_batch_seconds',
        'optimizer_scalar_readback_wait_seconds',
        'ppo_gpu_stream_sync_seconds',
        'ppo_gpu_stream_interval_seconds'])
        add(name,row[name],'seconds');
    for(const name of ['simulation_active_matches','simulation_target_matches',
        'simulation_max_matches',
        'simulation_concurrency_adjustments','simulation_tuner_accepted',
        'simulation_tuner_settled','simulation_tuner_trial','simulation_target_restored',
        'simulation_memory_rejected_trials','simulation_workload_reprobes',
        'simulation_inconclusive_trials',
        'simulation_global_cadence_samples','simulation_global_cadence_rejections',
        'simulation_native_engines_admitted','simulation_admission_denied',
        'simulation_task_limit','simulation_task_current',
        'simulation_task_headroom','simulation_task_admission_denied',
        'simulation_kernel_task_denials',
        'simulation_completed_retirements','simulation_draining_matches',
        'simulation_layout_matches','simulation_layout_changing',
        'local_lease_ram_admission_denials',
        'local_lease_admission_denials_delta',
        'local_lease_task_admission_denials',
        'local_lease_task_denials_delta',
        'local_lease_native_engines_admitted',
        'local_lease_engines_admitted_delta',
        'local_lease_active_native_pools',
        'local_lease_cadence_comparable','local_lease_completed_cadence_update',
        'simulation_proven_target',
        'ant_decisions','group_states','births','deaths',
        'episodes_ended','multi_ant_states','terminal_rewards',
        'carried_matches','open_matches','peak_live_matches',
        'truncated_groups','terminal_groups','collector_count',
        'simulation_prefetch_engine_steps',
        'ppo_minibatches','ppo_microbatches',
        'ppo_compiled_loss_active','ppo_compiled_loss_batches',
        'ppo_compiled_loss_qualified','ppo_compiled_loss_mismatches',
        'ppo_graph_mode_requested',
        'ppo_fused_adam_active','ppo_fused_adam_selected',
        'ppo_fused_adam_settled','ppo_fused_adam_steps',
        'ppo_fused_adam_preflight_failed','ppo_fused_adam_restored',
        'ppo_fused_adam_probe_samples',
        'gpu_optimizer_fused_adam','gpu_optimizer_fused_adam_qualified',
        'ppo_compile_fallbacks','ppo_compile_calibration_complete',
        'ppo_compile_compiled_samples','ppo_compile_eager_samples',
        'ppo_compile_restored','ppo_gradient_foreach_batches',
        'ppo_prep_batches','ppo_prep_async_h2d_copies',
        'ppo_prep_background_chunks',
        'ppo_gpu_index_uploads_saved',
        'ppo_diagnostic_readbacks','ppo_diagnostic_rows',
        'ppo_gpu_pixel_budget',
        'ppo_gpu_batch_target_pixels','ppo_gpu_batch_next_target',
        'ppo_gpu_batch_adjustments','ppo_gpu_batch_accepted',
        'ppo_gpu_batch_settled','ppo_gpu_batch_restored',
        'ppo_gpu_batch_changed_next','ppo_gpu_batch_proven_target',
        'ppo_gpu_batch_vram_capped',
        // The integrated learner can evaluate PPO losses on additional
        // leased GPUs. These are completed backend observations, not
        // a claim that the GPUs were saturated or improved useful SPS.
        'ppo_parallel_devices','ppo_parallel_next_devices',
        'ppo_parallel_adjustments','ppo_parallel_accepted',
        'ppo_parallel_settled','ppo_parallel_proven_target',
        'ppo_parallel_batches','ppo_parallel_device_batches',
        'ppo_parallel_replica_broadcasts','ppo_parallel_replica_reuses',
        'ppo_parallel_paired_singleton_groups',
        'ppo_parallel_singleton_pair_fallbacks',
        'ppo_parallel_pooled_dispatches',
        'ppo_parallel_states','ppo_parallel_max_group',
        'ppo_parallel_replica_broadcasts','ppo_parallel_replica_reuses',
        'ppo_parallel_paired_singleton_groups',
        'ppo_parallel_singleton_pair_fallbacks',
        'ppo_parallel_pooled_dispatches',
        'ppo_parallel_peer_pack_attempts',
        'ppo_parallel_peer_pack_admissions',
        'ppo_parallel_peer_pack_batches',
        'rollout_gpu_batch_target_pixels','rollout_gpu_batch_next_target',
        'rollout_gpu_batch_adjustments','rollout_gpu_batch_accepted',
        'rollout_gpu_batch_settled','rollout_gpu_batch_restored',
        'rollout_gpu_batch_changed_next','rollout_gpu_batch_proven_target',
        'rollout_gpu_batch_vram_capped',
        'rollout_inference_pixel_samples',
        'ppo_prestaged_board_states','ppo_reused_board_states',
        'rollout_inference_shape_groups','rollout_inference_readbacks',
        'rollout_inference_forward_chunks','rollout_inference_forward_states',
        'rollout_opponent_shape_groups','rollout_opponent_readbacks',
        'rollout_opponent_joined_learner_readbacks',
        'rollout_opponent_readback_slot_reused',
        'rollout_opponent_readback_slot_allocated',
        'rollout_opponent_readback_cached_indices',
        'rollout_opponent_grouped_calls','rollout_opponent_grouped_models',
        'rollout_opponent_grouped_states','rollout_opponent_grouped_padding',
        'rollout_learner_grouped_forwards_saved',
        'rollout_learner_grouped_states',
        'rollout_opponent_grouped_fallbacks',
        'rollout_opponent_grouped_weight_reuses',
        'rollout_opponent_pixel_samples',
        'rollout_opponent_max_group_pixels',
        'rollout_opponent_batch_budget_pixels',
        'rollout_opponent_wide_forward_chunks',
        'rollout_opponent_oom_backoffs',
        'rollout_board_uploads_saved',
        'rollout_sparse_gather_calibrations',
        'rollout_sparse_gather_calibration_admissions',
        'rollout_sparse_gather_direct_batches',
        'rollout_sparse_gather_direct_ant_logits',
        'rollout_sparse_gather_full_layout_elements_avoided',
        'rollout_opponent_input_bank_attempts',
        'rollout_opponent_input_bank_admissions',
        'rollout_opponent_input_bank_rejections',
        'rollout_opponent_input_bank_reuses',
        'rollout_opponent_vmap_graph_attempts',
        'rollout_opponent_vmap_graph_admissions',
        'rollout_opponent_vmap_graph_rejections',
        'rollout_opponent_vmap_graph_replays',
        'rollout_board_packed_bank_reuses',
        'rollout_board_packed_pin_reuse_waits',
        'rollout_board_packed_fallbacks',
        'rollout_legacy_critic_batched_readbacks',
        'rollout_legacy_critic_batched_seats',
        'rollout_legacy_action_readbacks_saved',
        'ppo_pinned_upload_allocations',
        'ppo_pinned_upload_reuses',
        'ppo_pinned_upload_capability_denied',
        'optimizer_scalar_readbacks',
        'optimizer_scalar_values',
        'optimizer_static_input_cache_records',
        'remote_collectors_pending_after_local',
        'remote_collector_co_limiting_count',
        'remote_collector_exposed_wait_owner',
        'remote_transport_new_connections',
        'remote_transport_reused_collectors',
        'remote_transport_connect_owner',
        'remote_snapshot_cache_hits',
        'local_gpu_collector_count',
        'local_gpu_direct_model_updates',
        'local_gpu_policy_source_pack_groups',
        'local_gpu_policy_packed_consumers',
        'local_lease_native_engines_active',
        'local_lease_simulation_trial_active',
        'local_gpu_collectors_ready_at_local_end',
        'collector_auto_balance_adjustments',
        'collector_auto_balance_accepted','collector_auto_balance_settled',
        'collector_balance_changed_next_update',
        'collector_balance_changed_submission',
        'collector_balance_layout_rollbacks',
        'collector_balance_noisy_rollbacks',
        'collector_balance_drift_reprobes',
        'collector_dispatch_queue_peak','collector_dispatch_tail_owner',
        'collector_balance_next_submission_update',
        'gpu_role_optimizer_lease_index','gpu_role_primary_lease_index','gpu_role_restored',
        'rollout_model_refresh_groups',
        'gpu_role_probe_valid',
        'remote_policy_readback_groups','remote_policy_source_pack_reused',
        'ppo_gpu_max_group_pixels','rollout_inference_max_group_pixels',
        'ppo_board_pixel_samples','ppo_max_board_cells',
        'ppo_unique_board_shapes','policy_lag','policy_lag_min',
        'policy_lag_max','policy_version_count','action_target',
        'ppo_packed_remote_behavior_states','collector_capacity_bootstrapped',
        'rollout_opponent_forward_chunks','rollout_opponent_readback_models',
        'rollout_opponent_readbacks_saved','rollout_onnx_calls',
        'rollout_onnx_batches','rollout_onnx_batched_states','rollout_onnx_states',
        'automatic_collector_allocation','collector_allocation_rebalanced',
        'rollout_inference_batches','rollout_inference_boards',
        'rollout_inference_max_batch',
        // These counters are emitted for completed, correctly ordered
        // frozen-opponent groups regardless of detailed PPO profiling.
        'gpu_execution_shared_inference_calls',
        'gpu_execution_shared_inference_selected',
        'gpu_execution_shared_inference_stream_calls',
        'gpu_execution_shared_inference_graph_calls',
        'gpu_execution_shared_inference_graph_releases',
        'gpu_execution_shared_inference_graph_evictions',
        'gpu_execution_shared_inference_strategy_evictions',
        'gpu_execution_shared_inference_calibrations',
        'gpu_execution_shared_inference_fallbacks',
        'gpu_execution_shared_learner_calls',
        'gpu_execution_shared_learner_selected',
        'gpu_execution_shared_learner_stream_calls',
        'gpu_execution_shared_learner_graph_calls',
        'gpu_execution_shared_learner_graph_releases',
        'gpu_execution_shared_learner_graph_evictions',
        'gpu_execution_shared_learner_strategy_evictions',
        'gpu_execution_shared_learner_refreshes',
        'gpu_execution_shared_learner_calibrations',
        'gpu_execution_shared_learner_fallbacks',
        'gpu_execution_shared_learner_admitted',
        'gpu_execution_shared_reporting_collectors',
        'gpu_execution_shared_total_collectors'])
        add(name,row[name],'count');
    add('local_gpu_pending_at_local_end',
        row.local_gpu_collectors_pending_at_local_end,'count');
    // These optimizer observations can be negative; they are scalar values,
    // never performance or strength certification.
    for(const name of ['loss','policy_loss','value_loss','baseline_loss',
        'entropy','actor_grad_norm','group_grad_norm',
        'baseline_grad_norm','actor_max_weight_change',
        'critic_max_weight_change','learning_rate','population_mean',
        'states_per_microbatch','rollout_inference_mean_batch',
        'collector_balance_trial_sps_gain','policy_lag_mean'])
        add(name,row[name],'scalar');
    add('gae_lambda',row.gae_lambda,'ratio');
    for(const name of ['completed_trajectory_pixels','completed_batch_pixels','collected_ant_decisions',
        'rollout_batch_pixels','batch_board_pixels','collected_group_states',
        'completed_trajectories','completed_trajectory_turns','completed_buffer_states',
        'completed_buffer_pixels','completed_buffer_actions','unfinished_trajectory_count',
        'unfinished_trajectory_states'])add(name,row[name],'count');
    add('completed_trajectory_mean_turns',row.completed_trajectory_mean_turns,'scalar');
    for(const name of ['gae_trajectory_count','gae_trajectory_turns_min',
        'gae_trajectory_turns_p10','gae_trajectory_turns_p50',
        'gae_trajectory_turns_p90','gae_trajectory_turns_max',
        'rollout_shard_count','rollout_shard_decisions_max'])
        add(name,row[name],'count');
    for(const name of ['gae_trajectory_turns_mean','rollout_shard_decisions_mean'])
        add(name,row[name],'scalar');
    add('gae_trajectory_terminal_fraction',row.gae_trajectory_terminal_fraction,'ratio');
    add('gpu_optimizer_fused_adam_probe_speedup',
        row.gpu_optimizer_fused_adam_probe_speedup,'ratio');
    // A bounded async PPO batch can contain several immutable behavior
    // versions. Only report stale experience when the source lag histogram
    // accounts exactly for every delivered decision.
    const lags=row.policy_lag_decisions;
    if(lags&&typeof lags==='object'&&!Array.isArray(lags)&&
        Number.isSafeInteger(row.ant_decisions)&&row.ant_decisions>0) {
        const bins=Object.entries(lags);
        if(bins.length&&bins.length<=5&&bins.every(([lag,count])=>
            /^(?:0|[1-4])$/.test(lag)&&
            Number.isSafeInteger(count)&&count>=0)&&
            bins.reduce((total,[,count])=>total+count,0)===row.ant_decisions) {
            const stale=bins.reduce((total,[lag,count])=>
                total+(lag==='0'?0:count),0);
            add('policy_stale_decisions',stale,'count');
            add('policy_stale_fraction',stale/row.ant_decisions,'ratio');
        }
    }
    for(const name of [
        'rollout_board_packed_bytes',
        'rollout_board_packed_async_h2d_bytes',
        'rollout_legacy_critic_batched_bytes',
        'rollout_opponent_input_bank_bytes',
        'ppo_pinned_upload_reserved_bytes',
        'optimizer_static_input_cache_bytes'])
        add(name,row[name],'bytes');
    // Bytes actually staged into one grouped frozen-opponent H2D input.
    // This is neither physical bus throughput nor device utilization.
    add('rollout_opponent_grouped_input_bytes',
        row.rollout_opponent_grouped_input_bytes,'bytes');
    for(const name of ['pipeline_collection_exposure_fraction',
        'collector_balance_predicted_gain_ratio',
        'gpu_role_estimated_gain_ratio',
        'pipeline_collector_stage_fraction','pipeline_remote_service_fraction',
        'pipeline_remote_nonservice_fraction'])
        add(name,row[name],'ratio');
    add('pipeline_slowest_collector_id',row.pipeline_slowest_collector_id,'count');
    add('pipeline_slowest_collector_ratio',row.pipeline_slowest_collector_ratio,'scalar');
    add('rss_mb',row.rss_mb,'mb');
    add('rollout_engine_cpu_cores',row.rollout_engine_cpu_cores,'scalar');
    add('rollout_engine_rss_mb',row.rollout_engine_rss_mb,'mb');
    add('simulation_engine_memory_mb',row.simulation_engine_memory_mb,'mb');
    add('simulation_learner_memory_mb',row.simulation_learner_memory_mb,'mb');
    add('simulation_total_charged_memory_mb',
        row.simulation_total_charged_memory_mb,'mb');
    add('simulation_ram_lease_headroom_mb',
        row.simulation_ram_lease_headroom_mb,'mb');
    // Multiple local native engine pools share ONE Python parent charge.
    // These values are measured against the same 75% RAM admission cap,
    // not raw machine RAM utilization or a physical OOM diagnosis.
    for(const name of ['local_lease_admission_wait_seconds',
        'local_lease_admission_wait_delta',
        'local_lease_admission_sample_seconds',
        'local_lease_admission_sample_delta',
        'local_lease_admission_spawn_seconds',
        'local_lease_admission_spawn_delta'])
        add(name,row[name],'seconds');
    add('local_lease_ram_charged_mb',row.local_lease_ram_charged_mb,'mb');
    add('local_lease_ram_headroom_mb',row.local_lease_ram_headroom_mb,'mb');
    // Actual useful action target divided by completed end-to-end PPO wall.
    // Mixed simulation/GPU layout rounds are explicitly marked incomparable.
    add('local_lease_completed_cadence_sps',
        row.local_lease_completed_cadence_sps,'rate');
    add('simulation_global_cadence_gain',
        row.simulation_global_cadence_gain,'scalar');
    add('ppo_parallel_result_bytes',row.ppo_parallel_result_bytes,'bytes');
    add('ppo_parallel_peer_pack_bytes',row.ppo_parallel_peer_pack_bytes,'bytes');
    add('ppo_prestaged_board_bytes',row.ppo_prestaged_board_bytes,'bytes');
    add('ppo_prep_board_bytes',row.ppo_prep_board_bytes,'bytes');
    add('ppo_prep_async_h2d_bytes',row.ppo_prep_async_h2d_bytes,'bytes');
    add('ppo_gpu_index_upload_bytes',row.ppo_gpu_index_upload_bytes,'bytes');
    add('checkpoint_archive_bytes',row.checkpoint_archive_bytes,'bytes');
    add('checkpoint_archive_hardlinked',row.checkpoint_archive_hardlinked,'count');
    add('remote_policy_shared_bytes',row.remote_policy_shared_bytes,'bytes');
    add('remote_snapshot_staged_bytes',row.remote_snapshot_staged_bytes,'bytes');
    add('remote_snapshot_unstaged_bytes',row.remote_snapshot_unstaged_bytes,'bytes');
    add('remote_snapshot_unstaged_ratio',row.remote_snapshot_unstaged_ratio,'ratio');
    // Logical immutable tensor size multiplied by completed on-host
    // consumers. This is not a physical PCIe bandwidth measurement.
    add('local_gpu_direct_model_tensor_bytes',
        row.local_gpu_direct_model_tensor_bytes,'bytes');
    add('remote_policy_shared_collectors',row.remote_policy_shared_collectors,'count');
    if(Number.isFinite(row.elapsed_seconds))
        add('elapsed_training_seconds',row.elapsed_seconds,'seconds');

    const outcomes=row.outcomes||{};
    const wins=outcomes.win,losses=outcomes.loss,draws=outcomes.draw;
    add('training_wins',wins,'count');
    add('training_losses',losses,'count');
    add('training_draws',draws,'count');
    if([wins,losses,draws].every(n=>Number.isSafeInteger(n)&&n>=0)) {
        const played=wins+losses+draws;
        add('training_completed_matches',played,'count');
        if(played) {
            add('training_win_rate',wins/played,'ratio');
            add('training_score_rate',(wins+0.5*draws)/played,'ratio');
        }
    }
    const games=Array.isArray(row.match_results)?row.match_results:[];
    let scoreSum=0,marginSum=0,turnsSum=0,scored=0,margins=0,turns=0;
    let exactFood=0,exactKills=0,foodGames=0,killGames=0;
    for(const game of games) {
        if(Array.isArray(game.scores)&&
            Number.isSafeInteger(game.learner_seat)&&
            game.learner_seat>=0&&game.learner_seat<game.scores.length&&
            game.scores.every(Number.isFinite)) {
            const own=game.scores[game.learner_seat];
            const others=game.scores.filter((_,i)=>i!==game.learner_seat);
            scoreSum+=own;
            if(others.length) {
                marginSum+=own-others.reduce((a,b)=>a+b,0)/others.length;
                margins++;
            }
            scored++;
        }
        if(Number.isFinite(game.turns)&&game.turns>=0) {
            turnsSum+=game.turns;turns++;
        }
        const exact=game.authoritative_gameplay;
        if(exact&&typeof exact==='object') {
            if(Number.isSafeInteger(exact.food_gathered)&&exact.food_gathered>=0) {
                exactFood+=exact.food_gathered;foodGames++;
            }
            if(Number.isSafeInteger(exact.combat_kills)&&exact.combat_kills>=0) {
                exactKills+=exact.combat_kills;killGames++;
            }
        }
    }
    if(scored) {
        add('training_mean_score',scoreSum/scored,'scalar');
        add('training_scored_matches',scored,'count');
    }
    // A solo match has a score but no opponent-relative margin.
    if(margins) {
        add('training_mean_score_margin',marginSum/margins,'scalar');
        add('training_opponent_margin_matches',margins,'count');
    }
    if(turns)add('training_mean_match_turns',turnsSum/turns,'scalar');
    if(foodGames) {
        add('food_gathered_exact',exactFood,'count');
        add('food_gathered_verified_matches',foodGames,'count');
    }
    if(killGames) {
        add('combat_kills_exact',exactKills,'count');
        add('combat_kills_verified_matches',killGames,'count');
    }

    const gameplay=row.gameplay||{};
    for(const name of ['births_observed','deaths_observed',
        'food_disappearances_near_own_ant','combat_exposed_ant_turns',
        'transitions_without_final_observation','population_peak'])
        add(name,gameplay[name],'count');
    if(Number.isFinite(gameplay.visible_food_sum)&&
        Number.isFinite(gameplay.food_samples)&&gameplay.food_samples>0)
        add('visible_food_mean',gameplay.visible_food_sum/gameplay.food_samples,'scalar');
    if(Number.isFinite(gameplay.combat_exposed_ant_turns)&&
        Number.isFinite(gameplay.population_sum)&&gameplay.population_sum>0)
        add('combat_exposure_fraction',
            gameplay.combat_exposed_ant_turns/gameplay.population_sum,'ratio');

    // Each collector is a separately identified contributor; remote transfer
    // roundtrip includes transmission and worker compute, not network-only time.
    for(const [i,worker] of (Array.isArray(row.collector_samples)
        ?row.collector_samples:[]).slice(0,MAX_TINYBRAINS_COLLECTORS).entries()) {
        add('collector_'+i+'_ant_decisions',worker.ant_decisions,'count');
        add('collector_'+i+'_engine_steps',worker.engine_steps,'count');
        add('collector_'+i+'_simulation_match_steps',
            worker.simulation_match_steps,'count');
        for(const [suffix,name] of [
            ['sim_matches','simulation_active_matches'],
            ['sim_target','simulation_target_matches'],
            ['sim_draining','simulation_draining_matches'],
            ['sim_max','simulation_max_matches'],
            ['sim_changes','simulation_concurrency_adjustments'],
            ['sim_global_samples','simulation_global_cadence_samples'],
            ['sim_global_rejections','simulation_global_cadence_rejections'],
            ['sim_accepted','simulation_tuner_accepted'],
            ['sim_settled','simulation_tuner_settled'],
            ['sim_restored','simulation_target_restored'],
            ['sim_proven','simulation_proven_target'],
            ['sim_admitted','simulation_native_engines_admitted'],
            ['sim_denied','simulation_admission_denied'],
            ['sim_retired','simulation_completed_retirements']])
            add('collector_'+i+'_'+suffix,worker[name],'count');
        add('collector_'+i+'_sim_global_gain',
            worker.simulation_global_cadence_gain,'scalar');
        for(const [suffix,name] of [
            ['sim_trial','simulation_tuner_trial'],
            ['sim_workload_reprobes','simulation_workload_reprobes'],
            ['sim_inconclusive_trials','simulation_inconclusive_trials'],
            ['sim_memory_rejections','simulation_memory_rejected_trials']])
            if(worker[name]>0)add('collector_'+i+'_'+suffix,worker[name],'count');
        for(const [suffix,name] of [
            ['sim_task_limit','simulation_task_limit'],
            ['sim_task_current','simulation_task_current'],
            ['sim_task_headroom','simulation_task_headroom'],
            ['sim_task_denied','simulation_task_admission_denied'],
            ['sim_kernel_task_denials','simulation_kernel_task_denials']])
            add('collector_'+i+'_'+suffix,worker[name],'count');
        add('collector_'+i+'_sim_engine_charged_mb',
            worker.simulation_engine_memory_mb,'mb');
        for(const [suffix,name] of [
            ['sim_learner_mb','simulation_learner_memory_mb'],
            ['sim_charged_mb','simulation_total_charged_memory_mb'],
            ['sim_ram_headroom_mb','simulation_ram_lease_headroom_mb']])
            add('collector_'+i+'_'+suffix,worker[name],'mb');
        add('collector_'+i+'_sim_prefetch_engine_steps',
            worker.simulation_prefetch_engine_steps,'count');
        for(const [suffix,name] of [
            [i<10?'sim_engine_roundtrip_seconds':'sim_engine_reply_seconds',
                'simulation_engine_roundtrip_seconds'],
            ['sim_dispatch_queue_seconds','simulation_dispatch_queue_seconds'],
            ['sim_batch_wall_seconds','simulation_batch_wall_seconds'],
            ['sim_last_child_gap_seconds','simulation_last_child_gap_seconds'],
            ['sim_prefetch_overlap_seconds','simulation_prefetch_overlap_seconds']])
            add('collector_'+i+'_'+suffix,worker[name],'seconds');
        add('collector_'+i+'_inference_shape_groups',
            worker.rollout_inference_shape_groups,'count');
        add('collector_'+i+'_inference_readbacks',
            worker.rollout_inference_readbacks,'count');
        add('collector_'+i+'_inference_forward_chunks',
            worker.rollout_inference_forward_chunks,'count');
        // Actual unfused actor boards per forward call; fused vmap
        // forwards are deliberately excluded from BOTH measurements.
        const calls=worker.rollout_inference_forward_chunks;
        const states=worker.rollout_inference_forward_states;
        if(Number.isSafeInteger(calls)&&calls>0&&
            Number.isSafeInteger(states)&&states>=calls)
            add('collector_'+i+'_gpu_fwd_batch_mean',
                states/calls,'scalar');
        add('collector_'+i+'_board_uploads_saved',worker.rollout_board_uploads_saved,'count');
        add('collector_'+i+'_board_packed_bytes',worker.rollout_board_packed_bytes,'bytes');
        add('collector_'+i+'_opponent_shape_groups',
            worker.rollout_opponent_shape_groups,'count');
        add('collector_'+i+'_opponent_readbacks',
            worker.rollout_opponent_readbacks,'count');
        // Async batches can mix bounded policy versions. Report the actual
        // per-collector lag rather than assuming every decision used the
        // learner's latest weights.
        add('collector_'+i+'_policy_lag_mean',worker.policy_lag_mean,'scalar');
        add('collector_'+i+'_policy_lag_max',worker.policy_lag_max,'count');
        for(const name of ['rollout_opponent_forward_chunks',
            'rollout_opponent_readback_models','rollout_opponent_readbacks_saved',
            'rollout_onnx_calls','rollout_onnx_batches',
            'rollout_onnx_batched_states','rollout_onnx_states'])
            add('collector_'+i+'_'+name,worker[name],'count');
        add('collector_'+i+'_opp_learner_joined_readbacks',
            worker.rollout_opponent_joined_learner_readbacks,'count');
        add('collector_'+i+'_opp_slot_reused',
            worker.rollout_opponent_readback_slot_reused,'count');
        add('collector_'+i+'_opp_slot_allocated',
            worker.rollout_opponent_readback_slot_allocated,'count');
        add('collector_'+i+'_opp_cached_indices',
            worker.rollout_opponent_readback_cached_indices,'count');
        add('collector_'+i+'_opp_group_calls',
            worker.rollout_opponent_grouped_calls,'count');
        add('collector_'+i+'_opp_group_models',
            worker.rollout_opponent_grouped_models,'count');
        add('collector_'+i+'_opp_group_states',
            worker.rollout_opponent_grouped_states,'count');
        add('collector_'+i+'_opp_group_input_bytes',
            worker.rollout_opponent_grouped_input_bytes,'bytes');
        add('collector_'+i+'_learner_fused_forwards',
            worker.rollout_learner_grouped_forwards_saved,'count');
        add('collector_'+i+'_learner_fused_states',
            worker.rollout_learner_grouped_states,'count');
        add('collector_'+i+'_opp_group_padding',
            worker.rollout_opponent_grouped_padding,'count');
        add('collector_'+i+'_opp_group_fallbacks',
            worker.rollout_opponent_grouped_fallbacks,'count');
        for(const name of ['gpu_execution_shared_inference_calls',
            'gpu_execution_shared_inference_selected',
            'gpu_execution_shared_inference_stream_calls',
            'gpu_execution_shared_inference_graph_calls',
            'gpu_execution_shared_inference_calibrations',
            'gpu_execution_shared_inference_fallbacks',
            'gpu_execution_shared_learner_calls',
            'gpu_execution_shared_learner_selected',
            'gpu_execution_shared_learner_stream_calls',
            'gpu_execution_shared_learner_graph_calls',
            'gpu_execution_shared_learner_refreshes',
            'gpu_execution_shared_learner_calibrations',
            'gpu_execution_shared_learner_fallbacks',
            'gpu_execution_shared_learner_admitted'])
            add('collector_'+i+'_'+name,worker[name],'count');
        add('collector_'+i+'_opp_gpu_stream_seconds',
            worker.rollout_opponent_gpu_stream_seconds,'seconds');
        // A mixed frozen/learner forward cannot be assigned exclusively
        // to either model. Keep its combined GPU stream timing separate.
        add('collector_'+i+'_fused_gpu_stream_seconds',
            worker.rollout_fused_gpu_stream_seconds,'seconds');
        add('collector_'+i+'_opp_budget_pixels',
            worker.rollout_opponent_batch_budget_pixels,'count');
        add('collector_'+i+'_opp_pixel_samples',
            worker.rollout_opponent_pixel_samples,'count');
        add('collector_'+i+'_opp_max_group_pixels',
            worker.rollout_opponent_max_group_pixels,'count');
        add('collector_'+i+'_opp_wide_chunks',
            worker.rollout_opponent_wide_forward_chunks,'count');
        add('collector_'+i+'_opp_oom_backoffs',
            worker.rollout_opponent_oom_backoffs,'count');
        add('collector_'+i+'_action_target',worker.action_target,'count');
        if(Array.isArray(row.collector_action_weights))
            add('collector_'+i+'_action_weight',
                row.collector_action_weights[i],'count');
        if(Array.isArray(row.next_collector_action_weights))
            add('collector_'+i+'_next_action_weight',
                row.next_collector_action_weights[i],'count');
        // Only a verified HIP ordinal/physical PCI mapping may identify
        // the operator's leased GPU in host observations and comparisons.
        if(worker.mode==='local_gpu') {
            add('collector_'+i+'_is_local_gpu',1,'count');
            add('collector_'+i+'_gpu_ordinal',worker.gpu_ordinal,'count');
            add('collector_'+i+'_gpu_lease_index',worker.gpu_lease_index,'count');
        }
        add('collector_'+i+'_wait_after_local_seconds',
            worker.learner_wait_after_local_seconds,'seconds');
        add('collector_'+i+'_roundtrip_seconds',
            worker.transport_roundtrip_seconds,'seconds');
        // Request preparation is local learner CPU work, not wire latency.
        add('collector_'+i+'_request_prepare_seconds',
            worker.collector_request_prepare_seconds,'seconds');
        add('collector_'+i+'_connect_seconds',
            worker.collector_client_connect_seconds,'seconds');
        add('collector_'+i+'_connection_reused',
            worker.collector_client_connection_reused,'count');
        add('collector_'+i+'_elapsed_seconds',worker.elapsed_seconds,'seconds');
        add('collector_'+i+'_completion_seconds',worker.learner_completion_seconds,'seconds');
        add('collector_'+i+'_dispatch_queue_seconds',worker.dispatch_queue_seconds,'seconds');
        add('collector_'+i+'_service_seconds',worker.collector_service_seconds,'seconds');
        add('collector_'+i+'_record_encode_seconds',
            worker.collector_record_encode_seconds,'seconds');
        add('collector_'+i+'_record_packed',
            worker.collector_record_packed,'count');
        add('collector_'+i+'_record_board_groups',
            worker.collector_record_board_groups,'count');
        add('collector_'+i+'_supports_weight_blob',
            worker.collector_supports_weight_blob,'count');
        add('collector_'+i+'_weight_blob_used',
            worker.collector_weight_blob_used,'count');
        add('collector_'+i+'_policy_upload_groups',
            worker.collector_policy_upload_groups,'count');
        add('collector_'+i+'_policy_apply_groups',
            worker.collector_policy_apply_groups,'count');
        for(const [suffix,name] of [
            ['gpu_allocated_mb','collector_gpu_allocated_mb'],
            ['gpu_reserved_mb','collector_gpu_reserved_mb'],
            ['gpu_peak_allocated_mb','collector_gpu_peak_allocated_mb'],
            ['gpu_physical_free_mb','collector_gpu_physical_free_mb'],
            ['gpu_vram_lease_mb','collector_gpu_vram_lease_mb']])
            add('collector_'+i+'_'+suffix,worker[name],'mb');
        // Separately timed remote/learner stages are observational; never
        // treat socket send/receive blocking as measured network bandwidth.
        for(const [suffix,name] of [
            ['serialize_seconds','collector_client_serialize_seconds'],
            ['compress_seconds','collector_client_compress_seconds'],
            ['send_seconds','collector_client_send_seconds'],
            ['receive_seconds','collector_client_receive_seconds'],
            ['decode_seconds','collector_client_decode_seconds'],
            ['ingestion_seconds','collector_learner_ingestion_seconds'],
            ['worker_receive_seconds','collector_worker_receive_seconds'],
            ['worker_decode_seconds','collector_worker_decode_seconds'],
            ['client_auth_seconds','collector_client_authenticate_seconds'],
            ['reply_auth_seconds','collector_client_authenticate_reply_seconds'],
            ['reply_decompress_seconds','collector_client_decompress_seconds'],
            ['reply_deserialize_seconds','collector_client_deserialize_seconds'],
            ['worker_auth_seconds','collector_worker_authenticate_seconds'],
            ['worker_decompress_seconds','collector_worker_decompress_seconds'],
            ['worker_deserialize_seconds','collector_worker_deserialize_seconds'],
            ['prev_reply_serial_seconds','collector_worker_previous_reply_serialize_seconds'],
            ['prev_reply_compress_seconds','collector_worker_previous_reply_compress_seconds'],
            ['prev_reply_auth_seconds','collector_worker_previous_reply_authenticate_seconds'],
            ['prev_reply_send_seconds','collector_worker_previous_reply_send_seconds'],
            ['prev_reply_service_seconds','collector_worker_previous_reply_service_seconds']])
            add('collector_'+i+'_'+suffix,worker[name],'seconds');
        // Reply timing from the worker necessarily arrives one PPO update
        // later; never label these durations as current-update service time.
        add('collector_'+i+'_prev_reply_update',
            worker.collector_worker_previous_reply_update,'count');
        // Preserve two compact summary fields for each previous worker
        // reply even when the 32-KiB source envelope cannot hold every
        // optional timing breakdown from many independent collectors.
        const priorStages=[
            worker.collector_worker_previous_reply_serialize_seconds,
            worker.collector_worker_previous_reply_compress_seconds,
            worker.collector_worker_previous_reply_authenticate_seconds];
        if(priorStages.every(v=>Number.isFinite(v)&&v>=0))
            add('collector_'+i+'_prev_reply_prepare_seconds',
                priorStages.reduce((sum,v)=>sum+v,0),'seconds');
        add('collector_'+i+'_request_wire_bytes',
            worker.collector_request_wire_bytes,'bytes');
        add('collector_'+i+'_response_wire_bytes',
            worker.collector_response_wire_bytes,'bytes');
        add('collector_'+i+'_rollout_engine_step_seconds',
            worker.rollout_engine_step_seconds,'seconds');
        add('collector_'+i+'_observation_prepare_seconds',
            worker.rollout_observation_prepare_seconds,'seconds');
        add('collector_'+i+'_learner_inference_seconds',
            worker.rollout_learner_inference_seconds,'seconds');
        add('collector_'+i+'_learner_gpu_stream_seconds',
            worker.rollout_learner_gpu_stream_seconds,'seconds');
        add('collector_'+i+'_inference_pixel_samples',
            worker.rollout_inference_pixel_samples,'count');
        add('collector_'+i+'_inference_max_group_px',
            worker.rollout_inference_max_group_pixels,'count');
        add('collector_'+i+'_gpu_batch_used_pixels',
            worker.rollout_gpu_batch_used_pixels,'count');
        add('collector_'+i+'_gpu_batch_vram_capped',
            worker.rollout_gpu_batch_vram_capped,'count');
        for(const [suffix,name] of [
            ['gpu_batch_target_pixels','rollout_gpu_batch_target_pixels'],
            ['gpu_batch_next_target','rollout_gpu_batch_next_target'],
            ['gpu_batch_adjustments','rollout_gpu_batch_adjustments'],
            ['gpu_batch_accepted','rollout_gpu_batch_accepted'],
            ['gpu_batch_settled','rollout_gpu_batch_settled'],
            ['gpu_batch_restored','rollout_gpu_batch_restored'],
            ['gpu_batch_changed_next','rollout_gpu_batch_changed_next'],
            ['gpu_batch_proven_target','rollout_gpu_batch_proven_target']])
            add('collector_'+i+'_'+suffix,worker[name],'count');
        add('collector_'+i+'_opponent_processing_seconds',
            worker.rollout_opponent_processing_seconds,'seconds');
        for(const [suffix,name] of [
            ['result_processing_seconds','rollout_result_processing_seconds'],
            ['bootstrap_seconds','rollout_bootstrap_seconds'],
            ['returns_seconds','rollout_returns_seconds']])
            add('collector_'+i+'_'+suffix,worker[name],'seconds');
        add('collector_'+i+'_model_prepare_seconds',
            worker.model_prepare_seconds,'seconds');
        for(const name of ['rollout_inference_batches','rollout_inference_boards',
            'rollout_inference_max_batch'])
            add('collector_'+i+'_'+name,worker[name],'count');
        add('collector_'+i+'_rollout_inference_mean_batch',
            worker.rollout_inference_mean_batch,'scalar');
        add('collector_'+i+'_rollout_engine_cpu_seconds',
            worker.rollout_engine_cpu_seconds,'seconds');
        add('collector_'+i+'_rollout_engine_cpu_cores',
            worker.rollout_engine_cpu_cores,'scalar');
        add('collector_'+i+'_rollout_engine_rss_mb',
            worker.rollout_engine_rss_mb,'mb');
        for(const name of ['rollout_observation_encode_seconds',
            'rollout_opponent_inference_seconds','rollout_result_processing_seconds'])
            add('collector_'+i+'_'+name,worker[name],'seconds');
        for(const stage of ['remote_collect_seconds','remote_record_encode_seconds',
            'transport_connect_seconds','transport_request_send_seconds',
            'transport_response_receive_seconds','transport_record_decode_seconds'])
            add('collector_'+i+'_'+stage,worker[stage],'seconds');
        // GPU stream interval around a copied immutable policy version.
        // Includes stream waits; not measured PCIe/peer bandwidth.
        add('collector_'+i+'_model_copy_gpu_stream_seconds',
            worker.model_copy_gpu_stream_seconds,'seconds');
        add('collector_'+i+'_snapshot_cache_files',
            worker.snapshot_cache_files,'count');
        add('collector_'+i+'_snapshot_cache_bytes',
            worker.snapshot_cache_bytes,'bytes');
        // This includes input transfer, remote compute and returned data;
        // unlike GPU busy time, it measures useful delivered experience.
        const elapsed=Number.isFinite(worker.elapsed_seconds)
            ?worker.elapsed_seconds:worker.transport_roundtrip_seconds;
        if(Number.isFinite(elapsed)&&elapsed>0) {
            add('collector_'+i+'_decisions_per_second',
                worker.ant_decisions/elapsed,'rate');
            add('collector_'+i+'_engine_steps_per_second',
                worker.engine_steps/elapsed,'rate');
            add('collector_'+i+'_match_steps_per_second',
                worker.simulation_match_steps/elapsed,'rate');
        }
    }
    // Locally multiplexed engine slots share a leased CPU budget. Stage
    // totals are summed across overlapping subprocesses (not critical-path
    // wall time); the independently measured wall/critical times are separate.
    for(const name of ['local_engine_count','local_engine_active_count',
        'local_engine_max_count','local_engine_retiring_count','local_engine_retired'])
        add(name,row[name],'count');
    for(const name of ['local_engine_wall_seconds',
        'local_engine_critical_seconds','local_engine_elapsed_spread_seconds',
        'local_engine_cpu_seconds_total',
        'local_engine_engine_step_seconds_sum',
        'local_engine_learner_inference_seconds_sum',
        'local_engine_observation_encode_seconds_sum',
        'local_engine_opponent_inference_seconds_sum',
        'local_engine_result_processing_seconds_sum'])
        add(name,row[name],'seconds');
    add('local_engine_rss_mb_total',row.local_engine_rss_mb_total,'mb');
    add('local_engine_actions_per_second',row.local_engine_actions_per_second,'rate');
    for(const [index,slot] of (Array.isArray(row.local_engine_samples)
        ?row.local_engine_samples:[]).slice(0,64).entries()) {
        // Stable slot ID survives tuning even when other engines retire.
        const id=Number.isSafeInteger(slot.id)&&slot.id>=0?slot.id:index;
        add('local_engine_'+id+'_actions',slot.actions,'count');
        add('local_engine_'+id+'_elapsed_seconds',slot.elapsed_seconds,'seconds');
        add('local_engine_'+id+'_retiring',slot.retiring,'count');
        add('local_engine_'+id+'_cpu_seconds',slot.rollout_engine_cpu_seconds,'seconds');
        add('local_engine_'+id+'_rss_mb',slot.rollout_engine_rss_mb,'mb');
        add('local_engine_'+id+'_inference_batches',
            slot.rollout_inference_batches,'count');
        add('local_engine_'+id+'_inference_mean_batch',
            slot.rollout_inference_mean_batch,'scalar');
        if(Number.isFinite(slot.elapsed_seconds)&&slot.elapsed_seconds>0)
            add('local_engine_'+id+'_decisions_per_second',
                slot.actions/slot.elapsed_seconds,'rate');
    }
    for(const event of ['probing','accepted','draining','retired'])
        if(row.local_engine_tune_event===event)
            add('local_engine_tune_'+event,1,'count');
    // This is only a source-report envelope: the TinyBrains committed row
    // retains the full transport profile. Never reject a valid many-worker
    // update merely because optional detailed timings overflow the Hub's
    // fixed project-neutral 512-field / 32-KiB progress contract.
    // Keep the compact previous-reply summary for every worker as long as
    // possible, dropping finer breakdowns across workers before summaries.
    const optionalSuffixes=[
        'client_auth_seconds','reply_auth_seconds',
        'reply_decompress_seconds','reply_deserialize_seconds',
        'worker_auth_seconds','worker_decompress_seconds',
        'worker_deserialize_seconds',
        'prev_reply_serial_seconds','prev_reply_compress_seconds',
        'prev_reply_auth_seconds'];
    const collectors=Math.min(MAX_TINYBRAINS_COLLECTORS,Array.isArray(row.collector_samples)
        ?row.collector_samples.length:0);
    const fits=()=>Object.keys(metrics).length<=500&&
        JSON.stringify(metrics).length<=31000;
    if(!fits()) {
        // Per-board samples are optional and sparse. Drop them before any
        // collector diagnostics, critical-path timing or player-count
        // summaries. Every exact board count remains in native history.
        for(const name of Object.keys(metrics)) {
            if(/^training_map_[a-z0-9_]+$/.test(name)&&
                name!=='training_map_coverage_ratio')
                delete metrics[name];
        }
        for(const suffix of optionalSuffixes) {
            // Delete a detail for all workers before deleting a more
            // valuable stage from just one worker.
            for(let i=collectors-1;i>=0;i--) {
                delete metrics['collector_'+i+'_'+suffix];
                if(fits())break;
            }
            if(fits())break;
        }
        // Previous-reply diagnosis needs all three fields from the same
        // update. Remove complete per-worker groups rather than publishing
        // a partial summary that can no longer be interpreted accurately.
        if(!fits())for(let i=collectors-1;i>=0;i--) {
            for(const suffix of ['prev_reply_prepare_seconds',
                                 'prev_reply_send_seconds',
                                 'prev_reply_service_seconds',
                                 'prev_reply_update'])
                delete metrics['collector_'+i+'_'+suffix];
            if(fits())break;
        }
        // With 8 local GPUs plus the learner, a fully populated row can
        // legitimately contain over 700 independent source measurements.
        // The fixed neutral Hub transport cannot hold them all at once.
        // Remove whole optional field COLUMNS across every collector to
        // preserve comparable per-device coverage and critical-path owner
        // evidence; never truncate an arbitrary tail of physical GPUs.
        // The committed native history retains all measurements.
        if(!fits()) {
            const deferredDetails=[
                // Proven batch width and adaptation remain in the backend
                // row; the Hub retains measured inference work and rates.
                'gpu_batch_adjustments','gpu_batch_accepted',
                'gpu_batch_settled','gpu_batch_restored',
                'gpu_batch_changed_next','gpu_batch_target_pixels',
                'gpu_batch_next_target','gpu_batch_proven_target',
                // Keep live/target/max simulation counts and real waits.
                'sim_changes','sim_accepted','sim_settled',
                'sim_admitted','sim_denied','sim_retired',
                'sim_restored','sim_proven',
                'sim_memory_rejections','sim_trial',
                'sim_global_samples','sim_global_gain',
                'inference_shape_groups','inference_readbacks',
                'inference_forward_chunks','opponent_shape_groups',
                'board_uploads_saved','board_packed_bytes',
                'inference_max_group_px','bootstrap_seconds','returns_seconds',
                'opponent_readbacks','opp_learner_joined_readbacks',
                'opp_slot_reused',
                'opp_slot_allocated','opp_cached_indices',
                'opp_group_calls','opp_group_models',
                'opp_group_states','opp_group_input_bytes',
                'learner_fused_forwards','learner_fused_states',
                'opp_group_padding','opp_group_fallbacks',
                'fused_gpu_stream_seconds',
                'snapshot_cache_files','snapshot_cache_bytes',
                'policy_upload_groups',
                'record_packed','record_board_groups',
                'supports_weight_blob','weight_blob_used',
                'gpu_ordinal','gpu_batch_used_pixels',
                'gpu_batch_vram_capped','model_prepare_seconds',
                'opp_pixel_samples','opp_max_group_pixels',
                'opp_oom_backoffs','opp_budget_pixels',
                'model_copy_gpu_stream_seconds','policy_apply_groups',
                // Preserve the physical lease index, live simulation count,
                // effective throughput, critical stage and join wait ahead
                // of secondary resource details under maximum fanout.
                'gpu_reserved_mb','gpu_allocated_mb',
                'gpu_peak_allocated_mb','gpu_physical_free_mb',
                'gpu_vram_lease_mb','sim_engine_charged_mb',
                'sim_learner_mb','sim_charged_mb','sim_ram_headroom_mb',
                // Retain full remote codec breakdown unless the complete
                // source envelope still cannot hold a valid update.
                'serialize_seconds','compress_seconds',
                'send_seconds','receive_seconds','decode_seconds',
                'connection_reused','connect_seconds',
                'ingestion_seconds','worker_receive_seconds',
                'worker_decode_seconds','record_encode_seconds',
                'request_wire_bytes','response_wire_bytes',
                'sim_engine_roundtrip_seconds','sim_engine_reply_seconds',
                'sim_prefetch_overlap_seconds','sim_prefetch_engine_steps',
                'sim_last_child_gap_seconds','sim_dispatch_queue_seconds',
                'sim_batch_wall_seconds','inference_pixel_samples',
                'learner_gpu_stream_seconds','engine_steps_per_second',
                'simulation_match_steps','match_steps_per_second','engine_steps',
                'sim_global_rejections','sim_max','sim_target',
                'sim_draining',
                'dispatch_queue_seconds',
                'sim_workload_reprobes','sim_inconclusive_trials',
                'request_prepare_seconds','policy_lag_mean','policy_lag_max',
                'rollout_opponent_forward_chunks',
                'rollout_opponent_readback_models',
                'rollout_opponent_readbacks_saved','rollout_onnx_calls',
                'rollout_onnx_batches','rollout_onnx_batched_states',
                'rollout_onnx_states',
            ];
            for(const suffix of deferredDetails) {
                for(let i=0;i<collectors;i++)
                    delete metrics['collector_'+i+'_'+suffix];
                if(fits())break;
            }
        }
        if(!fits()) {
            // A fully instrumented seventeen-collector update can still
            // exceed the fixed wire envelope after ordinary optional
            // columns are removed. Shed additional columns ACROSS EVERY
            // collector rather than dropping the last machines altogether.
            // Retain comparable useful throughput, learner-facing waits,
            // the principal rollout stage walls, and physical GPU identity.
            const essential=new Set([
                'ant_decisions','decisions_per_second','elapsed_seconds',
                'roundtrip_seconds','service_seconds',
                'wait_after_local_seconds','learner_inference_seconds',
                'rollout_engine_step_seconds','observation_prepare_seconds',
                'opponent_processing_seconds','result_processing_seconds',
                'is_local_gpu','gpu_lease_index'
            ]);
            const columns=new Set();
            for(const name of Object.keys(metrics)) {
                const match=/^collector_(?:[0-9]|1[0-6])_(.+)$/.exec(name);
                if(match&&!essential.has(match[1]))
                    columns.add(match[1]);
            }
            // Deterministic order, with larger optional source columns
            // removed first. These details remain in native run history.
            const optional=[...columns].sort((a,b)=>b.length-a.length||
                a.localeCompare(b));
            for(const suffix of optional) {
                for(let i=0;i<collectors;i++)
                    delete metrics['collector_'+i+'_'+suffix];
                if(fits())break;
            }
        }
    }
    return metrics;
}


function approvedTailnetEndpoint(value) {
    if(typeof value!=='string'||!/^100\.\d{1,3}\.\d{1,3}\.\d{1,3}:\d{1,5}$/.test(value))
        return false;
    const [ip,rawPort]=value.split(':');
    const octets=ip.split('.').map(Number),port=Number(rawPort);
    return octets[1]>=64&&octets[1]<=127&&
        octets.slice(2).every(n=>n>=0&&n<=255)&&port>=1&&port<=65535;
}

function fullDir(name) {
    if(typeof name!=='string'||!path.isAbsolute(name)||
        fs.realpathSync(name)!==name||!fs.statSync(name).isDirectory())
        throw Error('Local TinyBrains path must be an existing non-symlink directory.');
    if(process.platform==='win32'
        ?/[\0\r\n]/.test(name)
        :!/^[A-Za-z0-9_./-]+$/.test(name))
        throw Error('Invalid local TinyBrains path.');
    return name;
}
function runRelative(folder,filename) {
    if(typeof filename!=='string')throw Error('Invalid frozen run relative path.');
    const segments=filename.replace(/\\/g,'/').split('/');
    if(segments.some(part=>!part||part==='.'||part==='..'||part.includes(':')))
        throw Error('Unsafe saved gate checkpoint path.');
    return path.join(folder,...segments);
}
function stageFile(source,target) {
    fs.mkdirSync(path.dirname(target),{recursive:true,mode:0o700});
    fs.copyFileSync(source,target,fs.constants.COPYFILE_EXCL);
}
function createTinyBrainsPersistentDockerAdapter({
    projectRoot,hubRoot,artifactRoot,sourceRunRoot,engineCacheRoot,
    seedCheckpointSha256,seedPpoUpdates,profiles,checkpointImports={},
    evaluationRoot,evaluationSuites,
    image='tinybrains-rocm:halifax-node',sourceWindowsRoot='B:/TinyBrains/Ants-MAPOCA',
    enableDualGpu=false,remoteCollectors=null,profilePpo=false,
    cpuParallelism='allocation',nativeWindows=false,pythonPath=null,
}) {
    if(!['profile','allocation'].includes(cpuParallelism))
        throw Error('TinyBrains CPU concurrency must be pinned to its profile or allocated CPU budget.');
    if(typeof profilePpo!=='boolean')
        throw Error('PPO profiling requires an explicit local boolean opt-in.');
    if(typeof enableDualGpu!=='boolean')
        throw Error('Dual GPU enablement requires an explicit local boolean opt-in.');
    if(typeof nativeWindows!=='boolean'||
        (nativeWindows?process.platform!=='win32':process.platform!=='linux'))
        throw Error('TinyBrains execution must match its installed Windows or Linux owner.');
    let remote=null;
    if(remoteCollectors!==null) {
        if(!remoteCollectors||typeof remoteCollectors!=='object'||
            Array.isArray(remoteCollectors)||
            Object.keys(remoteCollectors).sort().join(',')!=='endpoints,keyDirectory'||
            !Array.isArray(remoteCollectors.endpoints)||
            !remoteCollectors.endpoints.length||remoteCollectors.endpoints.length>8||
            remoteCollectors.endpoints.some(endpoint=>!approvedTailnetEndpoint(endpoint))||
            new Set(remoteCollectors.endpoints).size!==remoteCollectors.endpoints.length)
            throw Error('Remote TinyBrains collectors require unique, locally pinned tailnet IPv4 endpoints.');
        const keyDirectory=fullDir(remoteCollectors.keyDirectory);
        const keyFile=path.join(keyDirectory,'rollout.key');
        const stat=fs.lstatSync(keyFile);
        if(!stat.isFile()||fs.realpathSync(keyFile)!==keyFile||
            (!nativeWindows&&(stat.mode&0o077)!==0)||
            stat.size<32||stat.size>4096)
            throw Error('Remote collector rollout.key must be an existing private regular file.');
        remote={keyDirectory,endpoints:remoteCollectors.endpoints.slice(),
            keyFingerprint:crypto.createHash('sha256').update(fs.readFileSync(keyFile)).digest('hex')};
    }
    if(!SHA.test(String(seedCheckpointSha256||''))||
        !Number.isSafeInteger(seedPpoUpdates)||seedPpoUpdates<1)
        throw Error('Persistent TinyBrains import requires a pinned checkpoint hash.');
    const project=fullDir(projectRoot),hub=fullDir(hubRoot),
        artifacts=fullDir(artifactRoot),source=fullDir(sourceRunRoot),
        cache=fullDir(engineCacheRoot);
    if(project===artifacts||project===source||artifacts===source||
        source.startsWith(artifacts+'/')||artifacts.startsWith(source+'/'))
        throw Error('Hub job artifacts and immutable TinyBrains import must not overlap.');
    if(remote&&[project,hub,artifacts,source,cache].some(folder=>
        remote.keyDirectory===folder||
        remote.keyDirectory.startsWith(folder+path.sep)||
        folder.startsWith(remote.keyDirectory+path.sep)))
        throw Error('Private rollout key directory must not overlap a project, checkpoint, Hub or writable Docker mount.');
    // The same explicit multi-device opt-in used for dual GPUs may
    // advertise additional independent collector GPUs only when the
    // mounted backend actually contains that native collector mechanism.
    const enableMultiGpu=enableDualGpu&&fs.existsSync(
        path.join(project,'src/ants_mapoca/local_gpu_rollout.py'));
    const engine=path.join(project,'tools/tinybrains-0.5.0',
        nativeWindows?'tinybrains.exe':'tinybrains');
    const result=spawnSync(engine,['--version'],{
        timeout:5000,encoding:'utf8',windowsHide:true,
    });
    if(result.status!==0||result.stdout?.trim()!=='tinybrains 0.5.0')
        throw Error('The installed TinyBrains 0.5.0 engine is unavailable.');
    if(nativeWindows&&
        (typeof pythonPath!=='string'||!path.isAbsolute(pythonPath)||
         fs.realpathSync(pythonPath)!==pythonPath||
         !fs.statSync(pythonPath).isFile()))
        throw Error('Windows persistent PPO needs an approved local Python executable.');
    const nativePython=nativeWindows?pythonPath:null;
    const original=path.join(source,'self-play/latest.pt');
    if(modelFileSha256(original)!==seedCheckpointSha256)
        throw Error('Imported Exeter checkpoint differs from operator-pinned SHA-256.');
    for(const name of ['run-spec.json','gate-passed.json']) {
        if(!fs.statSync(path.join(source,name)).isFile())
            throw Error('The saved TinyBrains run is missing '+name);
    }
    const gate=JSON.parse(fs.readFileSync(path.join(source,'gate-passed.json'),'utf8'));
    const candidate=runRelative(source,gate.checkpoint);
    if(modelFileSha256(candidate)!==gate.checkpoint_sha256)
        throw Error('Original gate evidence is missing or has changed.');
    const frozen=fs.readFileSync(path.join(source,'run-spec.json'));
    const evidence=fs.readFileSync(path.join(source,'gate-passed.json'));
    if(!profiles||typeof profiles!=='object'||Array.isArray(profiles)||
        !Object.keys(profiles).length||Object.keys(profiles).length>16)
        throw Error('Specify approved local persistent PPO profiles.');
    const approved=new Map(Object.entries(profiles).map(([id,p])=>{
        if(!PROFILE.test(id)||p?.device!=='cuda'||
            !['threads','live_matches','waves','rollout_actions','device'].every(k=>Object.hasOwn(p,k))||
            Object.keys(p).length!==5||
            [p.threads,p.live_matches,p.waves,p.rollout_actions].some(n=>!Number.isSafeInteger(n)||n<1)||
            p.live_matches%p.waves||p.threads>256||
            p.live_matches>512||p.rollout_actions>1048576)
            throw Error('Invalid approved TinyBrains persistent profile.');
        const text=JSON.stringify(p,null,2)+'\n';
        return [id,{profile:p,text,sha256:crypto.createHash('sha256').update(text).digest('hex')}];
    }));
    // Additional, machine-local checkpoint imports do not change the legacy
    // Exeter seed. Only trusted adapter code can supply paths and hashes.
    if(!checkpointImports||typeof checkpointImports!=='object'||
        Array.isArray(checkpointImports)||Object.keys(checkpointImports).length>16)
        throw Error('TinyBrains checkpoint imports must be a bounded local map.');
    const extraImports=new Map(Object.entries(checkpointImports).map(([id,entry])=>{
        if(!PROFILE.test(id)||id.startsWith('exeter_')||
            !entry||typeof entry!=='object'||Array.isArray(entry)||
            Object.keys(entry).sort().join(',')!=='checkpoint,profile,sha256,update'||
            !approved.has(entry.profile)||!SHA.test(entry.sha256)||
            !Number.isSafeInteger(entry.update)||entry.update<1||
            typeof entry.checkpoint!=='string'||!path.isAbsolute(entry.checkpoint))
            throw Error('Invalid operator-approved TinyBrains seed checkpoint.');
        const checkpoint=fs.realpathSync(entry.checkpoint);
        const stat=fs.statSync(checkpoint);
        if(checkpoint!==entry.checkpoint||!stat.isFile()||!stat.size||
            checkpoint===original||checkpoint.startsWith(artifacts+path.sep)||
            modelFileSha256(checkpoint)!==entry.sha256)
            throw Error('TinyBrains seed checkpoint path or SHA-256 changed.');
        return [id,{checkpoint,profile:entry.profile,sha256:entry.sha256,
            update:entry.update}];
    }));
    if(typeof sourceWindowsRoot!=='string'||
        !/^[A-Za-z]:\/[A-Za-z0-9_./ -]+$/.test(sourceWindowsRoot)||
        sourceWindowsRoot.split('/').slice(1).some(segment=>
            !segment||segment==='.'||segment==='..'))
        throw Error('Invalid original Windows project path mapping.');
    const originalSpec=JSON.parse(frozen);
    if(originalSpec?.model_config?.training?.algorithm!=='colony_ppo'||
        !Number.isSafeInteger(originalSpec.self_play_updates))
        throw Error('Original run is not the approved persistent colony-PPO lineage.');
    // Reuse the exact source-run map inventory. Stages are explicit,
    // frozen job inputs and never inferred from training reward or evaluation
    // chart data. Legacy runs without a stage retain their existing maps.
    const sourceMapId=map=>map==='basic-tiny-2p'?map:
        path.posix.basename(map.replace(/\\/g,'/'),'.json');
    function approvedStage(name,turnOverride=undefined,mapIds=undefined) {
        if(name===undefined)return null;
        const maps=originalSpec.model_config?.environment?.maps;
        const sourceTurns=originalSpec.model_config?.environment?.max_turns;
        if(turnOverride!==undefined&&
            (!Number.isSafeInteger(turnOverride)||turnOverride<1||turnOverride>1000))
            throw Error('Training environment max turns must be 1–1000.');
        if(!Array.isArray(maps)||!maps.length||maps.length>128||
            maps.some(map=>typeof map!=='string'||!map||map.length>512)||
            new Set(maps).size!==maps.length||
            !Number.isSafeInteger(sourceTurns)||sourceTurns<1||sourceTurns>1000)
            throw Error('Original TinyBrains training map inventory is invalid.');
        const basename=map=>map.replace(/\\/g,'/').split('/').at(-1);
        const isTwoPlayer=map=>map==='basic-tiny-2p'||
            /-2p(?:-|\.|$)/.test(basename(map));
        const isTiny=map=>map==='basic-tiny-2p'||
            /^tiny(?:wide)?-/.test(basename(map));
        const isSmall=map=>isTiny(map)||
            /^small(?:wide)?-/.test(basename(map));
        const filters={
            basic_tiny:map=>map==='basic-tiny-2p',
            tiny_two_player:map=>isTwoPlayer(map)&&isTiny(map),
            small_two_player:map=>isTwoPlayer(map)&&isSmall(map),
            all_two_player:isTwoPlayer,
            full_multiplayer:()=>true,
        };
        if(!Object.hasOwn(filters,name))
            throw Error('Unknown trusted TinyBrains curriculum stage.');
        let selected=maps.filter(filters[name]);
        if(mapIds!==undefined) {
            if(!Array.isArray(mapIds)||mapIds.length<1||mapIds.length>128||
                new Set(mapIds).size!==mapIds.length||
                mapIds.some(id=>typeof id!=='string'||
                    !/^[a-z0-9_-]{1,80}$/.test(id)))
                throw Error('Training map selection must contain distinct approved board IDs.');
            const wanted=new Set(mapIds);
            selected=selected.filter(map=>wanted.has(sourceMapId(map)));
            if(selected.length!==wanted.size)
                throw Error('A selected training board is not in this approved map stage.');
        }
        if(!selected.length||name==='basic_tiny'&&selected.length!==1)
            throw Error('The approved TinyBrains curriculum stage has no matching maps.');
        const limit={
            basic_tiny:300,tiny_two_player:300,small_two_player:500,
            all_two_player:750,full_multiplayer:1000,
        }[name];
        return {name,maps:selected,max_turns:Math.min(turnOverride??sourceTurns,limit)};
    }
    // Map inventories can be inherited from a Windows-authored source run.
    // Check their actual installed files and seat counts BEFORE creating a
    // Hub job output or assigning GPU work. A successful profile alone does
    // not prove that a 2/4/6-player curriculum is runnable on this machine.
    function verifyStageMaps(stage,customSelection=false) {
        if(!stage)return;
        const sourcePrefix=sourceWindowsRoot.replace(/\\/g,'/').replace(/\/$/,'')+'/';
        const seats=new Set();
        for(const map of stage.maps) {
            if(map==='basic-tiny-2p') {
                seats.add(2);
                continue;
            }
            const normalized=map.replace(/\\/g,'/');
            if(!normalized.toLowerCase().startsWith(sourcePrefix.toLowerCase()))
                throw Error('TinyBrains stage references a map outside the approved source project: '+map);
            const relative=normalized.slice(sourcePrefix.length);
            const local=path.resolve(project,relative);
            if(!local.startsWith(project+path.sep)||path.extname(local)!=='.json')
                throw Error('TinyBrains stage map is not a project-local JSON board: '+map);
            const info=fs.lstatSync(local);
            if(!info.isFile()||info.isSymbolicLink()||fs.realpathSync(local)!==local)
                throw Error('TinyBrains stage map was redirected or is not a regular board: '+map);
            const board=JSON.parse(fs.readFileSync(local,'utf8'));
            if(board.id!==path.basename(local,'.json')||
                ![2,4,6].includes(board.players))
                throw Error('TinyBrains stage map has an invalid board ID or player count: '+map);
            seats.add(board.players);
        }
        if(stage.name==='full_multiplayer'&&!customSelection&&
            ![2,4,6].every(count=>seats.has(count)))
            throw Error('Full multiplayer training requires installed 2-, 4-, and 6-player maps.');
    }
    // Do not advertise editable hyperparameters unless the installed project
    // runtime actually consumes overrides from the resumed checkpoint.
    const learningPath=path.join(project,'src/ants_mapoca/learning_path.py');
    const installedLearningPath=fs.readFileSync(learningPath,'utf8');
    const stageSupport=installedLearningPath.includes('--hub-stage-json');
    const supportedStages=stageSupport?[
        'basic_tiny','tiny_two_player','small_two_player',
        'all_two_player','full_multiplayer',
    ].filter(name=>{
        try { return Boolean(approvedStage(name)); }
        catch { return false; }
    }):[];
    const designEnabled=installedLearningPath
        .includes('HUB_DESIGN_OVERRIDES_VERSION = 1');
    const rolloutDesignSupport=fs.readFileSync(
        path.join(project,'src/ants_mapoca/pipeline.py'),'utf8')
        .includes("'training.rollout_shard_actions': 0");
    const rolloutFields=new Set(['training.rollout_batch_actions','training.rollout_shard_actions']);
    const completedField='training.completed_trajectory_pixels';
    const independentFields=new Set(['training.completed_trajectories','training.rollout_batch_pixels']);
    const independentSupport=fs.readFileSync(path.join(project,'src/ants_mapoca/pipeline.py'),'utf8')
        .includes('complete, completed_pixels = rollout_modes');
    const completedSupport=fs.readFileSync(path.join(project,'src/ants_mapoca/pipeline.py'),'utf8')
        .includes('completed_pixels=completed_pixels')&&
        fs.existsSync(path.join(project,'src/ants_mapoca/completed_trajectory.py'));
    const opponentSupport=installedLearningPath.includes('--hub-opponents-json')&&
        fs.readFileSync(path.join(project,'src/ants_mapoca/pipeline.py'),'utf8')
            .includes('hub_opponents=None')&&
        fs.readFileSync(path.join(project,'src/ants_mapoca/opponents.py'),'utf8')
            .includes('self.fixed[name]');
    const mapCatalogue=stageSupport
        ?approvedStage('full_multiplayer').maps.map(map=>{
            const id=sourceMapId(map);
            const seats=/-([246])p(?:-|$)/.exec(id);
            if(!/^[a-z0-9_-]{1,80}$/.test(id)||!seats)
                throw Error('Trusted training map inventory has an invalid board identity.');
            return {id,players:Number(seats[1])};
        }):[];
    if(new Set(mapCatalogue.map(map=>map.id)).size!==mapCatalogue.length)
        throw Error('Trusted training map inventory contains duplicate board IDs.');
    // Read only locally verified opponent models. Named model IDs, file
    // locations and fingerprints can never be supplied by an HTTP request.
    // Optional evaluator setup is not a prerequisite for enrolling a worker.
    const trainingOpponentSources=new Map();
    const opponentCatalog=[
        {id:'frozen',label:'Adaptive frozen self-play snapshots'},
        {id:'current',label:'Current policy self-play'},
    ];
    if(opponentSupport)for(const id of ['nano','micro']) {
        const folder=path.join(project,'upstream/ants-starter/models',id+'-bc');
        try {
            const model=path.join(folder,'model.onnx');
            const stats=fs.lstatSync(model);
            if(!stats.isFile()||stats.isSymbolicLink()||
                fs.realpathSync(model)!==model)continue;
            const model_sha256=modelFileSha256(model);
            const row={id,label:id==='nano'?'Nano':'Micro',model_sha256};
            trainingOpponentSources.set(id,{...row,model_dir:folder});
            opponentCatalog.push(row);
        }catch { /* A missing optional built-in model is never advertised. */ }
    }
    if(opponentSupport)try {
        const suites=path.join(os.homedir(),'evaluation-audits/tinybrains/suites');
        const o={suites,project};
        const registered=opponentLibrary.read(o);
        for(const opponent of opponentLibrary.availableOpponents(o)) {
            let checkpoint=null;
            if(opponent.checkpoint_sha256) {
                const record=registered.opponent_models.find(row=>row.id===opponent.id);
                const sourceFile=record?.source_file||'latest.pt';
                const job=opponent.source_job_id;
                if(!UUID.test(String(job||''))||
                    !/^(?:latest|update-[0-9]{6,8})\.pt$/.test(sourceFile))
                    continue;
                const permanent=path.join(opponent.model_dir,'checkpoint.pt');
                const original=path.join(artifacts,job,'self-play',sourceFile);
                for(const candidate of [permanent,original])try {
                    const stat=fs.lstatSync(candidate);
                    if(stat.isFile()&&!stat.isSymbolicLink()&&
                        fs.realpathSync(candidate)===candidate&&
                        modelFileSha256(candidate)===opponent.checkpoint_sha256) {
                        checkpoint=candidate;
                        break;
                    }
                }catch { /* Probe the next approved frozen source. */ }
                if(!checkpoint)continue;
            }
            const pin={id:opponent.id,label:opponent.label,
                model_sha256:opponent.model_sha256,
                ...(opponent.checkpoint_sha256
                    ?{checkpoint_sha256:opponent.checkpoint_sha256}:{}),
            };
            if(trainingOpponentSources.has(pin.id))continue;
            trainingOpponentSources.set(pin.id,{...pin,checkpoint,
                model_dir:opponent.model_dir});
            opponentCatalog.push(pin);
        }
    }catch(error) {
        console.warn('[hub-tinybrains] Optional frozen opponent library is unavailable: '+
            String(error.message||error).slice(0,160));
    }
    function approvedTrainingOpponents(ids,pins) {
        if(ids===undefined) {
            if(pins!==undefined)throw Error('Training opponent pins require selected opponent IDs.');
            return null;
        }
        if(!opponentSupport)
            throw Error('Install the approved TinyBrains named-opponent runtime before selecting a training roster.');
        if(!Array.isArray(ids)||!Array.isArray(pins)||!ids.length||
            ids.length>16||ids.length!==pins.length||
            new Set(ids).size!==ids.length)
            throw Error('Training opponent selection differs from its frozen model pins.');
        const pool=[],fixed=[],sources=[];
        for(let i=0;i<ids.length;i++) {
            const id=ids[i],pin=pins[i];
            const source=id==='frozen'||id==='current'
                ?{id}
                :trainingOpponentSources.get(id);
            if(!source||!pin||pin.id!==id||
                (source.model_sha256??null)!==(pin.model_sha256??null)||
                (source.checkpoint_sha256??null)!==(pin.checkpoint_sha256??null))
                throw Error('Training opponent library fingerprint differs from the saved Design: '+String(id));
            if(source.model_sha256&&
                modelFileSha256(path.join(source.model_dir,'model.onnx'))!==source.model_sha256)
                throw Error('Selected opponent ONNX model differs from the pinned worker approval.');
            if(source.checkpoint_sha256) {
                if(!source.checkpoint||
                    modelFileSha256(source.checkpoint)!==source.checkpoint_sha256)
                    throw Error('Original frozen opponent checkpoint is missing or has changed.');
                const name='fixed_'+source.checkpoint_sha256.slice(0,20);
                if(pool.includes(name))
                    throw Error('Two selected opponent labels resolve to the same checkpoint.');
                pool.push(name);
                fixed.push({id:name,sha256:source.checkpoint_sha256});
                sources.push({file:source.checkpoint,id:name,sha256:source.checkpoint_sha256});
            }else pool.push(id);
        }
        return {pool,fixed,sources};
    }
    function freezeTrainingOpponents(out,selected) {
        if(!selected)return;
        const doc={pool:selected.pool,fixed:selected.fixed};
        const manifest=path.join(out,'hub-opponents.json');
        const raw=JSON.stringify(doc)+'\n';
        if(fs.existsSync(manifest)) {
            if(fs.readFileSync(manifest,'utf8')!==raw)
                throw Error('Frozen training opponent manifest differs from this job.');
        }else fs.writeFileSync(manifest,raw,{flag:'wx',mode:0o600});
        const snapshots=path.join(out,'self-play/opponents');
        fs.mkdirSync(snapshots,{recursive:true,mode:0o700});
        for(const item of selected.sources) {
            const target=path.join(snapshots,'hub-'+item.id.slice(6)+'.pt');
            if(!fs.existsSync(target))
                stageFile(item.file,target);
            if(modelFileSha256(target)!==item.sha256)
                throw Error('Frozen training opponent copy differs from selected checkpoint.');
        }
    }
    function checkpointTrainingOpponents(out,ids,pins) {
        if(ids===undefined)return;
        // Existing finished jobs depend on their own immutable snapshot copies,
        // not on another run's retention policy or a current agent catalogue.
        if(!Array.isArray(ids)||!Array.isArray(pins)||!ids.length||
            ids.length>16||ids.length!==pins.length)
            throw Error('Frozen training opponent list is invalid.');
        const pool=[],fixed=[];
        for(let i=0;i<ids.length;i++) {
            const pin=pins[i],id=ids[i];
            if(!pin||pin.id!==id)throw Error('Saved opponent identity differs.');
            if(['frozen','current','nano','micro'].includes(id))pool.push(id);
            else {
                if(!SHA.test(String(pin.checkpoint_sha256||''))||
                    !SHA.test(String(pin.model_sha256||'')))
                    throw Error('A named training opponent has no immutable fingerprint.');
                const name='fixed_'+pin.checkpoint_sha256.slice(0,20);
                pool.push(name);
                fixed.push({id:name,sha256:pin.checkpoint_sha256});
            }
        }
        const raw=JSON.stringify({pool,fixed})+'\n';
        if(fs.readFileSync(path.join(out,'hub-opponents.json'),'utf8')!==raw)
            throw Error('Training checkpoint opponent roster differs from its frozen Design.');
        for(const item of fixed) {
            const model=path.join(out,'self-play/opponents','hub-'+item.id.slice(6)+'.pt');
            if(modelFileSha256(model)!==item.sha256)
                throw Error('Training checkpoint frozen opponent has changed.');
        }
    }
    const designFields=described(originalSpec,'tinybrains');
    if(!rolloutDesignSupport)
        designFields.fields=designFields.fields.filter(field=>!rolloutFields.has(field.key));
    if(!completedSupport||independentSupport)
        designFields.fields=designFields.fields.filter(field=>field.key!==completedField);
    if(!independentSupport)
        designFields.fields=designFields.fields.filter(field=>!independentFields.has(field.key));
    const designSourceSha256=crypto.createHash('sha256').update(frozen).digest('hex');
    function approvedDesign(overrides) {
        if(overrides!==undefined&&!designEnabled)
            throw Error('Install a trusted TinyBrains Design-capable runtime before running overrides.');
        if(!rolloutDesignSupport&&Object.keys(overrides||{}).some(key=>rolloutFields.has(key)))
            throw Error('Install the approved TinyBrains rollout-design runtime before selecting rollout action targets.');
        if(!completedSupport&&Object.hasOwn(overrides||{},completedField))
            throw Error('Install the approved completed-trajectory TinyBrains runtime before selecting its pixel budget.');
        if(!independentSupport&&Object.keys(overrides||{}).some(key=>independentFields.has(key)))
            throw Error('Install the approved independent rollout-mode runtime before selecting these parameters.');
        applyOverrides(originalSpec,'tinybrains',overrides);
    }
    function checkpointDesign(out,expected,strict=false) {
        const file=path.join(out,'hub-design-overrides.json');
        if(!fs.existsSync(file)) {
            if(strict&&expected!==undefined)throw Error('Missing TinyBrains frozen Design overrides.');
            return;
        }
        const stat=fs.statSync(file);
        if(!stat.isFile()||stat.size>16384||fs.realpathSync(file)!==file)
            throw Error('TinyBrains checkpoint Design override manifest is invalid.');
        const actual=JSON.parse(fs.readFileSync(file,'utf8'));
        approvedDesign(actual);
        if(strict&&(expected===undefined||
            JSON.stringify(actual)!==JSON.stringify(expected)))
            throw Error('TinyBrains checkpoint Design differs from its frozen job.');
    }

    function checkpointStage(out,expectedName=undefined,expectedMapIds=undefined) {
        const file=path.join(out,'hub-curriculum-stage.json');
        if(!fs.existsSync(file)) {
            if(typeof expectedName==='string')
                throw Error('Missing frozen TinyBrains curriculum stage.');
            return;
        }
        const stat=fs.lstatSync(file);
        if(!stat.isFile()||stat.isSymbolicLink()||
            fs.realpathSync(file)!==file||stat.size<1||stat.size>16384)
            throw Error('Invalid TinyBrains frozen curriculum manifest.');
        const value=JSON.parse(fs.readFileSync(file,'utf8'));
        const designFile=path.join(out,'hub-design-overrides.json');
        const design=fs.existsSync(designFile)
            ?JSON.parse(fs.readFileSync(designFile,'utf8')):{};
        const mapIds=expectedMapIds===undefined&&Array.isArray(value?.maps)
            ?value.maps.map(sourceMapId):expectedMapIds;
        const effective=approvedStage(value?.name,design['environment.max_turns'],mapIds);
        const legacy=approvedStage(value?.name,undefined,mapIds);
        // Old jobs are immutable: preserve their historical source-derived
        // turn limit even if they had a Design override that the older stage
        // implementation did not honor. Newly staged jobs use the override.
        const matches=[effective,legacy].some(stage=>
            JSON.stringify(value)===JSON.stringify(stage));
        if(!value||typeof value!=='object'||Array.isArray(value)||!matches||
            expectedName===null||typeof expectedName==='string'&&
                expectedName!==value.name)
            throw Error('TinyBrains frozen curriculum stage differs from approved inputs.');
    }

    function frozenRemoteKeyIntact() {
        if(!remote)return true;
        const file=path.join(remote.keyDirectory,'rollout.key');
        const stat=fs.lstatSync(file);
        return stat.isFile()&&fs.realpathSync(file)===file&&
            (nativeWindows||(stat.mode&0o077)===0)&&
            stat.size>=32&&stat.size<=4096&&
            crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex')===remote.keyFingerprint;
    }

    function targetFor(context) {
        if(context.project_id!=='tinybrains'||!UUID.test(context.job_id)||
            !UUID.test(context.artifact_lineage_root_id)||
            (context.continuation_of_job_id&&!UUID.test(context.continuation_of_job_id)))
            throw Error('Invalid Hub TinyBrains lineage identity.');
        return path.join(artifacts,context.job_id);
    }
    function frozenEvidenceIntact(folder) {
        return fs.readFileSync(path.join(folder,'run-spec.json')).equals(frozen)&&
            fs.readFileSync(path.join(folder,'gate-passed.json')).equals(evidence)&&
            modelFileSha256(runRelative(folder,gate.checkpoint))===gate.checkpoint_sha256;
    }
    function checkpointReady(out,text,overrides,strict=false) {
        const profile=path.join(out,'hub-profile.json');
        const latest=path.join(out,'self-play/latest.pt');
        const stat=fs.statSync(latest);
        if(!stat.isFile()||stat.size<1||
            fs.readFileSync(profile,'utf8')!==text||
            !frozenEvidenceIntact(out))
            throw Error('Finished TinyBrains job does not have its original frozen lineage and checkpoint.');
        checkpointDesign(out,overrides,strict);
        checkpointStage(out);
        const status=JSON.parse(fs.readFileSync(path.join(out,'status.json'),'utf8'));
        const start=JSON.parse(fs.readFileSync(path.join(out,'hub-start-update.json'),'utf8'));
        if(!Number.isSafeInteger(start.update)||start.update<1||
            !['stopped','self_play_paused','self_play_completed'].includes(status.phase)||
            !Number.isSafeInteger(status.ppo_updates)||status.ppo_updates<start.update)
            throw Error('TinyBrains job has no valid checkpoint-boundary status.');
        return latest;
    }
    // Compilation produces reusable ROCm/Triton kernels. The existing
    // trusted, machine-owned TinyBrains cache mount is persistent while
    // HOME=/tmp is intentionally ephemeral inside each training container.
    // Keep compiled artifacts here so identical later experiments do not
    // repeatedly pay for the same kernel compilation. No new writable mount
    // or Hub-controlled filesystem path is introduced.
    if(!nativeWindows)for(const name of ['torchinductor','triton']) {
        const folder=path.join(cache,name);
        fs.mkdirSync(folder,{recursive:true,mode:0o700});
        const stat=fs.lstatSync(folder);
        if(!stat.isDirectory()||stat.isSymbolicLink()||
            fs.realpathSync(folder)!==folder||
            stat.uid!==process.getuid()||(stat.mode&0o077)!==0)
            throw Error('TinyBrains GPU compiler cache must be a private local directory.');
    }
    const docker=nativeWindows?null:{
        image,workdir:PROJECT_IN,uid:process.getuid(),gid:process.getgid(),
        remote_host_network:Boolean(remote),
        mounts:[
            {host:project,target:PROJECT_IN,readonly:true},
            {host:hub,target:HUB_IN,readonly:true},
            {host:artifacts,target:JOBS_IN,readonly:false},
            {host:source,target:SOURCE_IN,readonly:true},
            {host:cache,target:CACHE_IN,readonly:false},
            ...(remote?[{host:remote.keyDirectory,target:REMOTE_KEY_IN,readonly:true}]:[]),
        ],
        env:{
            HOME:'/tmp',PYTHONDONTWRITEBYTECODE:'1',
            TORCHINDUCTOR_CACHE_DIR:CACHE_IN+'/torchinductor',
            TRITON_CACHE_DIR:CACHE_IN+'/triton',
            // On Halifax's R9700, MIOpen's default solver selection made
            // dilated-convolution backward passes 7-10x slower in isolation.
            // FAST improved all three observed dilations without model changes.
            MIOPEN_FIND_MODE:'FAST',
            TINYBRAINS_SOURCE_ROOT:sourceWindowsRoot,
            TINYBRAINS_RUNS_ROOT:'/workspace/experiments/tinybrains',
            TINYBRAINS_HOME:CACHE_IN,
            TINYBRAINS_REGISTRY:PROJECT_IN+'/games.toml',
            TINYBRAINS:PROJECT_IN+'/tools/tinybrains-0.5.0/tinybrains',
            PYTHONPATH:PROJECT_IN+'/src:'+PROJECT_IN+'/upstream/ants/baselines/src:'+HUB_IN+'/Training',
            ...(profilePpo?{TINYBRAINS_PPO_PROFILE:'1'}:{}),
        },
    };
    const executable=nativeWindows?nativePython:'/opt/tinybrains-venv/bin/python';
    const runner=nativeWindows
        ?path.join(hub,'Training/experiment_hub_tinybrains_persistent.py')
        :HUB_IN+'/Training/experiment_hub_tinybrains_persistent.py';
    // Evaluation files are installed after this adapter starts. Re-evaluate
    // only when the private suite directory or systemd unit inventory changes;
    // never trust browser-provided paths or allow a new model without checking
    // its original immutable fingerprints.
    const approvalRoot=path.join(os.homedir(),'evaluation-audits/tinybrains/suites');
    const systemdRoot=path.join(os.homedir(),'.config/systemd/user');
    function approvalRevision() {
        if(nativeWindows||evaluationRoot==null||
            !Array.isArray(evaluationSuites)||!evaluationSuites.length)
            return null;
        const stat=file=>{
            try {const item=fs.statSync(file);return item.mtimeMs+':'+item.ctimeMs;}
            catch {return 'missing';}
        };
        return [stat(approvalRoot),stat(path.join(approvalRoot,'hub-approved-latest.json')),
            stat(systemdRoot)].join('|');
    }
    function discoverApprovedEvaluationSuites() {
    let approvedEvaluationSuites=evaluationSuites;
    if(!nativeWindows&&evaluationRoot!=null&&
        Array.isArray(evaluationSuites)&&evaluationSuites.length) {
        const root=path.join(os.homedir(),'evaluation-audits/tinybrains/suites');
        const marker=path.join(root,'hub-approved-latest.json');
        // Optional evaluation approvals are not required to execute PPO.
        // A malformed approval must never disconnect the entire native
        // agent or make Courier and TinyBrains disappear together.
        try {
        if(fs.existsSync(marker)) {
            const stat=fs.lstatSync(marker);
            if(!stat.isFile()||stat.isSymbolicLink()||
                fs.realpathSync(marker)!==marker||
                stat.uid!==process.getuid()||stat.mode&0o077||stat.size>1024)
                throw Error('Local TinyBrains evaluator approval changed or is unsafe.');
            const approval=JSON.parse(fs.readFileSync(marker,'utf8'));
            const keys=approval&&Object.keys(approval).sort().join(',');
            const legacyMini=keys==='micro,mini,nano,version'&&
                approval.mini==='tinybrains_mini_batch128_v1'&&
                fs.existsSync(path.join(root,approval.mini+'.json'));
            if(!approval||approval.version!==1||
                (keys!=='micro,nano,version'&&!legacyMini))
                throw Error('Invalid TinyBrains versioned evaluator approval.');
            for(const id of ['nano','micro']) {
                const name=approval[id];
                if(typeof name!=='string'||
                    !new RegExp('^tinybrains_'+id+'_tiny_v(?:[3-9]|[1-9][0-9]{1,2})$').test(name))
                    throw Error('Invalid approved TinyBrains suite identity.');
                const file=path.join(root,name+'.json');
                if(fs.realpathSync(file)!==file||
                    JSON.parse(fs.readFileSync(file,'utf8')).suite_id!==name)
                    throw Error('Approved TinyBrains suite file is missing or redirected.');
            }
            approvedEvaluationSuites=[...new Set([
                ...evaluationSuites,approval.nano,approval.micro,
            ])];
        }
        }catch(error) {
            console.warn('[hub-evaluations] Ignoring invalid optional Nano/Micro approval: '+
                String(error.message||error).slice(0,160));
        }
        const miniName='tinybrains_mini_batch128_v1';
        try {
        const miniFile=path.join(root,miniName+'.json');
        if(fs.existsSync(miniFile)) {
            const stat=fs.lstatSync(miniFile);
            const suite=JSON.parse(fs.readFileSync(miniFile,'utf8'));
            const opponentDir=path.join(root,'opponents',miniName);
            if(!stat.isFile()||stat.isSymbolicLink()||
                stat.uid!==process.getuid()||stat.mode&0o077||
                stat.size<1||stat.size>8192||
                suite.suite_id!==miniName||suite.opponent!=='mini'||
                suite.opponent_dir!==opponentDir||
                !UUID.test(String(suite.opponent_source_job||''))||
                !SHA.test(String(suite.opponent_checkpoint_sha256||''))||
                !SHA.test(String(suite.opponent_model_sha256||''))||
                !SHA.test(String(suite.opponent_manifest_sha256||'')))
                throw Error('Frozen Mini evaluator approval is missing or unsafe.');
            for(const [name,expected] of [
                ['model.onnx',suite.opponent_model_sha256],
                ['manifest.json',suite.opponent_manifest_sha256],
            ]) {
                const file=path.join(opponentDir,name);
                const item=fs.lstatSync(file);
                if(!item.isFile()||item.isSymbolicLink()||
                    item.uid!==process.getuid()||item.mode&0o077||
                    crypto.createHash('sha256')
                        .update(fs.readFileSync(file)).digest('hex')!==expected)
                    throw Error('Frozen Mini opponent differs from approved fingerprints.');
            }
            approvedEvaluationSuites=[...new Set([
                ...approvedEvaluationSuites,miniName,
            ])];
        }
        }catch(error) {
            console.warn('[hub-evaluations] Ignoring invalid optional frozen Mini approval: '+
                String(error.message||error).slice(0,160));
        }
        // A separate immutable full-season sweep covers every 2-, 4- and
        // 6-player Hive Minds board without replacing existing fast suites.
        // These are only advertised after explicit local suite installation.
        const seasonSuites={
            nano:'tinybrains_nano_season_v1',
            micro:'tinybrains_micro_season_v1',
            mini:'tinybrains_mini_batch128_season_v1',
        };
        const boards=path.join(project,'maps/hive-minds/boards');
        for(const [opponent,name] of Object.entries(seasonSuites)) {
            const file=path.join(root,name+'.json');
            if(!fs.existsSync(file))continue;
            try {
                const stat=fs.lstatSync(file);
                if(!stat.isFile()||stat.isSymbolicLink()||
                    fs.realpathSync(file)!==file||
                    stat.uid!==process.getuid()||stat.mode&0o077||
                    stat.size<1||stat.size>8192)
                    throw Error('Season suite must be private and immutable.');
                const suite=JSON.parse(fs.readFileSync(file,'utf8'));
                const allMaps=fs.readdirSync(boards)
                    .filter(value=>value.endsWith('.json'))
                    .map(value=>value.slice(0,-5)).sort();
                if(allMaps.length!==76||suite.suite_id!==name||
                    suite.opponent!==opponent||
                    !Array.isArray(suite.maps)||suite.maps.length!==76||
                    [...suite.maps].sort().join(',')!==allMaps.join(',')||
                    !Array.isArray(suite.seeds)||
                    suite.seeds.length!==1||suite.seeds[0]!==813101||
                    suite.max_turns!==1000||
                    !SHA.test(String(suite.runtime_sha256||''))||
                    !SHA.test(String(suite.opponent_model_sha256||''))||
                    !SHA.test(String(suite.opponent_manifest_sha256||'')))
                    throw Error('Season suite differs from the approved all-map evaluation contract.');
                const directory=opponent==='mini'
                    ?path.join(root,'opponents','tinybrains_mini_batch128_v1')
                    :path.join(project,'upstream/ants-starter/models',opponent+'-bc');
                if(opponent==='mini') {
                    const frozen=JSON.parse(fs.readFileSync(
                        path.join(root,'tinybrains_mini_batch128_v1.json'),'utf8'));
                    if(suite.opponent_dir!==directory||
                        suite.opponent_source_job!==frozen.opponent_source_job||
                        suite.opponent_checkpoint_sha256!==frozen.opponent_checkpoint_sha256)
                        throw Error('Season Mini opponent is not the approved frozen model.');
                }
                for(const [filename,key] of [
                    ['model.onnx','opponent_model_sha256'],
                    ['manifest.json','opponent_manifest_sha256'],
                ]) {
                    const sourceFile=path.join(directory,filename);
                    const item=fs.lstatSync(sourceFile);
                    if(!item.isFile()||item.isSymbolicLink()||
                        crypto.createHash('sha256')
                            .update(fs.readFileSync(sourceFile)).digest('hex')!==suite[key])
                        throw Error('Season opponent bytes differ from the approved fingerprint.');
                }
                approvedEvaluationSuites=[...new Set([...approvedEvaluationSuites,name])];
            }catch(error) {
                console.warn('[hub-evaluations] Ignoring invalid optional season suite '+name+': '+
                    String(error.message||error).slice(0,160));
            }
        }
        // Future self-play checkpoints may be frozen independently from the
        // original Batch-128 baseline. Derive their expected suite IDs from
        // the source job UUID; pin ONNX, manifest and checkpoint identities.
        // Invalid optional opponents never prevent a training agent boot.
        if(fs.existsSync(root)) {
            const historyFiles=fs.readdirSync(root).filter(file=>
                /^tinybrains_mini_[a-f0-9]{20}\.json$/.test(file)).sort();
            if(historyFiles.length>32)
                console.warn('[hub-evaluations] Historical opponent population exceeds the local approval cap.');
            else for(const filename of historyFiles) {
                const name=filename.slice(0,-5);
                try {
                    const file=path.join(root,filename);
                    const stat=fs.lstatSync(file);
                    const suite=JSON.parse(fs.readFileSync(file,'utf8'));
                    const directory=path.join(root,'opponents',name);
                    if(!stat.isFile()||stat.isSymbolicLink()||
                        fs.realpathSync(file)!==file||stat.uid!==process.getuid()||
                        stat.mode&0o077||stat.size<1||stat.size>8192||
                        suite.suite_id!==name||suite.opponent!=='mini'||
                        suite.opponent_dir!==directory||
                        !UUID.test(String(suite.opponent_source_job||''))||
                        'tinybrains_mini_'+suite.opponent_source_job
                            .replace(/-/g,'').slice(0,20)!==name||
                        !SHA.test(String(suite.opponent_checkpoint_sha256||''))||
                        !SHA.test(String(suite.runtime_sha256||''))||
                        !SHA.test(String(suite.opponent_model_sha256||''))||
                        !SHA.test(String(suite.opponent_manifest_sha256||''))||
                        suite.max_turns!==1000||
                        !Array.isArray(suite.seeds)||suite.seeds.length!==1||
                        suite.seeds[0]!==813101||
                        !Array.isArray(suite.maps)||suite.maps.length!==76)
                        throw Error('Historical Mini suite is not a trusted immutable full-season checkpoint.');
                    const mapFiles=fs.readdirSync(boards)
                        .filter(value=>value.endsWith('.json'))
                        .map(value=>value.slice(0,-5)).sort();
                    if(mapFiles.length!==76||
                        [...suite.maps].sort().join(',')!==mapFiles.join(','))
                        throw Error('Historical Mini suite does not cover the pinned season.');
                    const dstat=fs.lstatSync(directory);
                    if(!dstat.isDirectory()||dstat.isSymbolicLink()||
                        dstat.uid!==process.getuid()||dstat.mode&0o077)
                        throw Error('Historical Mini model directory is not private.');
                    for(const [filename,key] of [
                        ['model.onnx','opponent_model_sha256'],
                        ['manifest.json','opponent_manifest_sha256'],
                    ]) {
                        const frozen=path.join(directory,filename);
                        const item=fs.lstatSync(frozen);
                        if(!item.isFile()||item.isSymbolicLink()||
                            item.uid!==process.getuid()||item.mode&0o077||
                            crypto.createHash('sha256')
                                .update(fs.readFileSync(frozen)).digest('hex')!==suite[key])
                            throw Error('Historical Mini model differs from its approved fingerprint.');
                    }
                    approvedEvaluationSuites=[...new Set([...approvedEvaluationSuites,name])];
                }catch(error) {
                    console.warn('[hub-evaluations] Ignoring invalid historical suite '+name+': '+
                        String(error.message||error).slice(0,160));
                }
            }
        }
        // New mixed suites are installed locally and remain immutable. An
        // invalid optional definition must not prevent trainer enrollment.
        const mixedFiles=fs.readdirSync(root).filter(file=>
            /^tinybrains_mix_[a-f0-9]{20}_v[1-9][0-9]*\.json$/.test(file)).sort();
        if(mixedFiles.length>48) {
            console.warn('[hub-evaluations] Mixed evaluation approval exceeds 48 versions.');
        }else for(const filename of mixedFiles) {
            const name=filename.slice(0,-5),file=path.join(root,filename);
            try {
                // Authoring writes a suite definition before installing its
                // dedicated evaluator service. Do not advertise it as runnable
                // until the systemd service and timer are both present.
                const match=/^tinybrains_mix_([a-f0-9]{20})_v([1-9][0-9]*)$/.exec(name);
                const machine=process.env.EXPERIMENT_HUB_MACHINE_ID;
                if(!match||!/^[a-z][a-z0-9_-]{0,47}$/.test(String(machine||'')))
                    throw Error('No locally enrolled machine for mixed evaluator service.');
                const unit='bees-experiment-hub-tinybrains-'+machine+
                    '-evaluator-mix-'+match[1]+'-v'+match[2];
                for(const suffix of ['.service','.timer']) {
                    const entry=fs.lstatSync(path.join(systemdRoot,unit+suffix));
                    if(!entry.isFile()||entry.isSymbolicLink()||
                        entry.uid!==process.getuid()||entry.mode&0o077)
                        throw Error('Mixed evaluator unit is not privately installed.');
                }
                const stat=fs.lstatSync(file);
                if(!stat.isFile()||stat.isSymbolicLink()||
                    fs.realpathSync(file)!==file||stat.uid!==process.getuid()||
                    stat.mode&0o077||stat.size<1||stat.size>32768)
                    throw Error('Mixed suite file is unsafe.');
                const suite=JSON.parse(fs.readFileSync(file,'utf8'));
                if(suite.schema_version!==2||suite.suite_id!==name||
                    !Array.isArray(suite.maps)||!suite.maps.length||suite.maps.length>128||
                    !Array.isArray(suite.seeds)||suite.seeds.length<1||suite.seeds.length>16||
                    !Number.isSafeInteger(suite.max_turns)||suite.max_turns<1||
                    suite.max_turns>1000||!Number.isSafeInteger(suite.rotations)||
                    suite.rotations<1||suite.rotations>8||
                    !Array.isArray(suite.opponents)||suite.opponents.length<1||
                    suite.opponents.length>16)
                    throw Error('Mixed suite limits are invalid.');
                const permitted=new Set(['basic-tiny-2p',...fs.readdirSync(boards)
                    .filter(file=>file.endsWith('.json')).map(file=>file.slice(0,-5))]);
                if(suite.maps.some(map=>!permitted.has(map))||
                    new Set(suite.maps).size!==suite.maps.length)
                    throw Error('Mixed suite includes a map outside the installed inventory.');
                for(const opponent of suite.opponents) {
                    const id=opponent?.id;
                    if(!['nano','micro','tinybrains_mini_batch128_v1'].includes(id)&&
                        !/^tinybrains_(?:mini|frozen)_[a-f0-9]{20}$/.test(String(id||'')))
                        throw Error('Mixed suite includes an unapproved opponent.');
                    if(/^tinybrains_frozen_[a-f0-9]{20}$/.test(id)&&
                        (!SHA.test(String(opponent.checkpoint_sha256||''))||
                         id!=='tinybrains_frozen_'+opponent.checkpoint_sha256.slice(0,20)))
                        throw Error('Custom opponent identity does not match its frozen checkpoint hash.');
                    const folder=['nano','micro'].includes(id)
                        ?path.join(project,'upstream/ants-starter/models',id+'-bc')
                        :path.join(root,'opponents',id);
                    if(opponent.model_dir!==folder)
                        throw Error('Mixed suite opponent path differs from local approved model.');
                    for(const [fileName,key] of [
                        ['model.onnx','model_sha256'],['manifest.json','manifest_sha256'],
                    ]) {
                        const item=path.join(folder,fileName),stat=fs.lstatSync(item);
                        if(!stat.isFile()||stat.isSymbolicLink()||
                            crypto.createHash('sha256').update(fs.readFileSync(item)).digest('hex')!==opponent[key])
                            throw Error('Mixed suite opponent model fingerprint is invalid.');
                    }
                }
                approvedEvaluationSuites=[...new Set([...approvedEvaluationSuites,name])];
            }catch(error) {
                console.warn('[hub-evaluations] Ignoring invalid optional mixed suite '+name+': '+
                    String(error.message||error).slice(0,160));
            }
        }
    }
    return approvedEvaluationSuites;
    }
    let approvedEvaluationSuites=discoverApprovedEvaluationSuites();
    let observedApprovalRevision=approvalRevision();
    const protectedEvaluationRoots=[project,hub,artifacts,source,cache,
        ...(remote?[remote.keyDirectory]:[])];
    const adapter={
        executable,cwd:nativeWindows?project:PROJECT_IN,
        ...(docker?{docker}:{}),
        stop_policy:nativeWindows?'terminate-group':'interrupt-main',
        ...evaluationReader('tinybrains',evaluationRoot,approvedEvaluationSuites,
            protectedEvaluationRoots),
        artifact_export_dir(jobId) {
            if(!UUID.test(String(jobId||'')))throw Error('Invalid TinyBrains job identity.');
            return path.join(artifacts,jobId);
        },
        gpu_execution:'cuda',
        ...(designEnabled?{design_catalog:{tinybrains:{...designFields,source_sha256:designSourceSha256,
            metric_catalog:TINYBRAINS_METRIC_CATALOG,
            map_catalog:mapCatalogue,
            opponent_catalog:opponentSupport?opponentCatalog:[],
            profiles:
            Object.fromEntries([...approved].map(([id,item])=>[
                id,{profile_sha256:item.sha256},
            ]))}}}:{}),
        gpu_sharing:'cooperative-pytorch',
        tinybrains_profiles:Object.fromEntries([...approved].map(([id,p])=>[id,p.sha256])),
        tinybrains_cuda_profiles:[...approved.keys()],
        tinybrains_thread_overrides:[...approved.keys()],
        tinybrains_cpu_fallback_profiles:[...approved.keys()],
        tinybrains_required_import_profiles:[...approved.keys()],
        tinybrains_dual_gpu_profiles:enableDualGpu?[...approved.keys()]:[],
        tinybrains_multi_gpu_profiles:enableMultiGpu?[...approved.keys()]:[],
        tinybrains_remote_rollout_profiles:remote?[...approved.keys()]:[],
        tinybrains_curriculum_stages:supportedStages,
        tinybrains_remote_rollout_count:remote?remote.endpoints.length:0,
        tinybrains_remote_cpu_learner:remote!==null,
        tinybrains_rollout_subset:remote!==null,
        tinybrains_remote_rollout_endpoints:remote?remote.endpoints.slice():[],
        tinybrains_remote_key_fingerprint:remote?remote.keyFingerprint:null,
        ...(enableDualGpu?{gpu_dual_execution:'split-ppo'}:{}),
        ...(enableMultiGpu?{gpu_multi_execution:'split-ppo-collectors'}:{}),
        tinybrains_imports:{
            ...Object.fromEntries([...approved.keys()].map(id=>[
                'exeter_'+id,{profile:id,sha256:seedCheckpointSha256},
            ])),
            ...Object.fromEntries([...extraImports].map(([id,seed])=>[
                id,{profile:seed.profile,sha256:seed.sha256},
            ])),
        },
        checkpoint_stop_file:ctx=>path.join(targetFor(ctx),'STOP'),
        ...(!nativeWindows?{
            gpu_verify_args(parameters,context){
                const item=approved.get(parameters?.profile);
                const dual=parameters?.device==='dual';
                const multi=parameters?.device==='multi';
                const ids=context.gpu_pci_addresses??[context.gpu_pci_address];
                // Verify each leased physical PCI in isolation before Start.
                const lengthOk=multi
                    ?enableMultiGpu&&(context.gpu_pci_addresses
                        ?ids.length>=3&&ids.length<=8:ids.length===1)
                    :ids.length===(dual?2:1);
                if(!item||item.sha256!==parameters.profile_sha256||
                    (parameters?.device!==undefined&&!dual&&!multi)||
                    !Array.isArray(ids)||!lengthOk||
                    ids.some(pci=>!PCI.test(String(pci||'')))||
                    new Set(ids).size!==ids.length)
                    throw Error('Invalid approved TinyBrains ROCm proof.');
                return ['-B',HUB_IN+'/Training/experiment_hub_tinybrains_rocm_verify.py',...ids];
            },
        }:{}),
        args(parameters,context) {
            const {profile,profile_sha256,updates,threads,device,remote_rollouts,
                rollout_action_weights,rollout_endpoints,import_checkpoint,import_checkpoint_sha256,
                design_overrides,design_source_sha256,training_stage,
                training_map_ids,training_opponent_ids,training_opponent_pins}=parameters;
            approvedDesign(design_overrides);
            if(training_stage!==undefined&&!stageSupport)
                throw Error('Install the approved TinyBrains curriculum-capable runtime before selecting a map stage.');
            const opponents=approvedTrainingOpponents(
                training_opponent_ids,training_opponent_pins);
            const stage=approvedStage(training_stage,
                design_overrides?.['environment.max_turns'],training_map_ids);
            verifyStageMaps(stage,training_map_ids!==undefined);
            const item=approved.get(profile);
            const batchActions=design_overrides?.['training.rollout_batch_actions']||
                item?.profile.rollout_actions;
            const shardActions=design_overrides?.['training.rollout_shard_actions']||0;
            if(shardActions>batchActions)
                throw Error('Async rollout shard decisions cannot exceed the PPO rollout decision target.');
            if(shardActions&&remote_rollouts!==true)
                throw Error('Async rollout shard decisions require remote rollout collection.');
            const endpoints=approvedEndpointSubset(remote?.endpoints,rollout_endpoints);
            if(remote_rollouts===true&&!frozenRemoteKeyIntact())
                throw Error('Remote rollout key was rotated or changed after local adapter approval.');
            if(!item||item.sha256!==profile_sha256||
                Object.keys(parameters).some(k=>!['profile','profile_sha256','updates',
                    'threads','device','remote_rollouts','rollout_action_weights',
                    'import_checkpoint','import_checkpoint_sha256','rollout_endpoints',
                    'design_overrides','design_source_sha256','training_stage',
                    'training_map_ids','training_opponent_ids',
                    'training_opponent_pins'].includes(k))||
                (design_overrides===undefined
                    ?design_source_sha256!==undefined
                    :design_source_sha256!==designSourceSha256)||
                (rollout_endpoints!==undefined&&(remote_rollouts!==true||!endpoints))||
                (remote_rollouts!==undefined&&
                    (remote_rollouts!==true||!remote))||
                (rollout_action_weights!==undefined&&
                    (remote_rollouts!==true||!Array.isArray(rollout_action_weights)||
                     !endpoints||rollout_action_weights.length!==endpoints.length+1||
                     rollout_action_weights.some(w=>
                         !Number.isSafeInteger(w)||w<1||w>1024)))||
                (device!==undefined&&!['cpu','dual','multi'].includes(device))||
                (threads!==undefined&&(!Number.isSafeInteger(threads)||threads<1||threads>256))||
                !Number.isSafeInteger(updates)||updates<1||updates>10000000||
                (device==='cpu'?Boolean(context.gpu_pci_address||
                    context.gpu_pci_addresses||context.gpu_cuda_uuid||
                    context.gpu_cuda_uuids):
                    device==='dual'||device==='multi'
                        ?context.gpu_mode!=='exclusive'||
                            (device==='multi'&&!enableMultiGpu)||
                            !Array.isArray(context.gpu_pci_addresses)||
                            (device==='dual'
                                ?context.gpu_pci_addresses.length!==2
                                :context.gpu_pci_addresses.length<3||
                                    context.gpu_pci_addresses.length>8)||
                            context.gpu_pci_addresses.some(pci=>!PCI.test(String(pci||'')))||
                            new Set(context.gpu_pci_addresses).size!==context.gpu_pci_addresses.length||
                            (nativeWindows
                                ?!Array.isArray(context.gpu_cuda_uuids)||
                                    context.gpu_cuda_uuids.length!==context.gpu_pci_addresses.length||
                                    context.gpu_cuda_uuids.some(uuid=>!CUDA_UUID.test(String(uuid||'')))||
                                    new Set(context.gpu_cuda_uuids.map(uuid=>uuid.toLowerCase())).size!==
                                        context.gpu_cuda_uuids.length
                                :context.gpu_cuda_uuids!==undefined)
                        :!PCI.test(String(context.gpu_pci_address||''))||
                            context.gpu_pci_addresses!==undefined||
                            (nativeWindows
                                ?!CUDA_UUID.test(String(context.gpu_cuda_uuid||''))
                                :context.gpu_cuda_uuid!==undefined))||
                (device!=='cpu'&&context.gpu_mode==='shared'&&
                    (!Number.isSafeInteger(context.gpu_vram_mb)||
                        context.gpu_vram_mb<1||
                        !Number.isSafeInteger(context.gpu_total_vram_mb)||
                        context.gpu_vram_mb>context.gpu_total_vram_mb||
                        !Number.isSafeInteger(context.gpu_compute_pct)||
                        context.gpu_compute_pct<1||context.gpu_compute_pct>100)))
                throw Error('Invalid immutable TinyBrains Hub training request.');
            const parent=context.continuation_of_job_id;
            if(parent&&(import_checkpoint!==undefined||
                import_checkpoint_sha256!==undefined))
                throw Error('Checkpoint continuations must not import another seed.');
            let sourceCheckpoint=original;
            let startingUpdate=seedPpoUpdates;
            if(!parent) {
                const legacy=import_checkpoint==='exeter_'+profile;
                const additional=extraImports.get(import_checkpoint);
                if(!legacy&&additional?.profile!==profile)
                    throw Error('A new run requires a profile-compatible, approved checkpoint import.');
                const expected=legacy?seedCheckpointSha256:additional.sha256;
                if(import_checkpoint_sha256!==expected)
                    throw Error('TinyBrains imported checkpoint SHA-256 does not match the approved seed.');
                sourceCheckpoint=legacy?original:additional.checkpoint;
                startingUpdate=legacy?seedPpoUpdates:additional.update;
                if(modelFileSha256(sourceCheckpoint)!==expected)
                    throw Error('Approved TinyBrains seed checkpoint changed before launch.');
            }
            if(parent) {
                const predecessor=path.join(artifacts,parent);
                sourceCheckpoint=checkpointReady(predecessor,item.text);
                startingUpdate=JSON.parse(fs.readFileSync(
                    path.join(predecessor,'status.json'),'utf8')).ppo_updates;
                if(context.expected_parent_model_sha256&&
                    modelFileSha256(sourceCheckpoint)!==context.expected_parent_model_sha256)
                    throw Error('Continuation checkpoint identity changed.');
            }
            const sourceHash=modelFileSha256(sourceCheckpoint);
            if(!frozenEvidenceIntact(source))
                throw Error('Original TinyBrains frozen run evidence changed after adapter installation.');
            const out=targetFor(context);
            if(fs.existsSync(out)) {
                if(fs.existsSync(path.join(out,'status.json'))||
                    fs.readFileSync(path.join(out,'hub-profile.json'),'utf8')!==item.text||
                    modelFileSha256(path.join(out,'self-play/latest.pt'))!==sourceHash||
                    JSON.parse(fs.readFileSync(path.join(out,'hub-start-update.json'),'utf8')).update!==startingUpdate||
                    !frozenEvidenceIntact(out))
                    throw Error('Previously launched or changed Hub training output cannot be re-used.');
                checkpointDesign(out,design_overrides,true);
                checkpointStage(out,training_stage??null,training_map_ids);
                // Existing staged-but-unlaunched jobs may predate the initial
                // benchmark opponent copy. Repair only this verified seed.
                const initial=path.join(out,'self-play/opponents/initial.pt');
                if(fs.existsSync(initial)) {
                    if(modelFileSha256(initial)!==gate.checkpoint_sha256)
                        throw Error('TinyBrains initial benchmark model changed.');
                }else stageFile(runRelative(out,gate.checkpoint),initial);

            }else{
                fs.mkdirSync(out,{mode:0o700});
                stageFile(sourceCheckpoint,path.join(out,'self-play/latest.pt'));
                stageFile(path.join(source,'run-spec.json'),path.join(out,'run-spec.json'));
                stageFile(path.join(source,'gate-passed.json'),path.join(out,'gate-passed.json'));
                stageFile(candidate,runRelative(out,gate.checkpoint));
                // The native fixed benchmark compares against the initial
                // post-imitation actor. The gate-passed actor is that exact
                // frozen policy; never derive it from a later PPO snapshot.
                stageFile(candidate,path.join(out,'self-play/opponents/initial.pt'));
                fs.writeFileSync(path.join(out,'hub-profile.json'),item.text,{flag:'wx',mode:0o600});
                if(design_overrides!==undefined)
                    fs.writeFileSync(path.join(out,'hub-design-overrides.json'),
                        JSON.stringify(design_overrides)+'\n',{flag:'wx',mode:0o600});
                if(stage)
                    fs.writeFileSync(path.join(out,'hub-curriculum-stage.json'),
                        JSON.stringify(stage)+'\n',{flag:'wx',mode:0o600});
                fs.writeFileSync(path.join(out,'hub-start-update.json'),
                    JSON.stringify({update:startingUpdate})+'\n',{flag:'wx',mode:0o600});
            }
            freezeTrainingOpponents(out,opponents);
            // A machine-local choice, resolved once at launch from the frozen
            // CPU lease. Explicit per-job overrides keep their old meaning.
            const chosenThreads=threads??(cpuParallelism==='allocation'
                ?fixedCpuParallelism(context.cpu_quota,256)
                :item.profile.threads);
            if(!Number.isSafeInteger(context.ram_quota_mb)||
                context.ram_quota_mb<128||context.ram_quota_mb>1000000)
                throw Error('TinyBrains automatic simulation requires a frozen RAM lease.');
            return ['-B',runner,'--run',
                nativeWindows?out:JOBS_IN+'/'+context.job_id,
                ...(nativeWindows?['--project-root',project,
                    '--source-windows-root',sourceWindowsRoot,
                    '--source-run-root',source]:[]),
                '--updates',String(updates),'--threads',String(chosenThreads),
                '--ram-mb',String(context.ram_quota_mb),
                '--ram-budget-mb',String(context.ram_quota_mb),
                '--live-matches',String(item.profile.live_matches),
                '--waves',String(item.profile.waves),
                '--actions',String(batchActions),
                ...(opponents?['--hub-opponents-file',
                    path.join(nativeWindows?out:JOBS_IN+'/'+context.job_id,'hub-opponents.json'),
                    '--hub-opponents-sha256',
                    crypto.createHash('sha256')
                        .update(JSON.stringify({pool:opponents.pool,fixed:opponents.fixed})+'\n')
                        .digest('hex')]:[]),
                ...(stage?['--hub-stage-file',
                    path.join(nativeWindows?out:JOBS_IN+'/'+context.job_id,
                        'hub-curriculum-stage.json'),
                    '--hub-stage-sha256',
                    crypto.createHash('sha256').update(JSON.stringify(stage)+'\n')
                        .digest('hex')]:[]),
                ...(design_overrides===undefined?[]:
                    ['--hub-design-overrides-file',
                        path.join(nativeWindows?out:JOBS_IN+'/'+context.job_id,
                            'hub-design-overrides.json'),
                        '--hub-design-overrides-sha256',
                        crypto.createHash('sha256')
                            .update(JSON.stringify(design_overrides)+'\n')
                            .digest('hex')]),
                ...(remote_rollouts===true?[]:['--adaptive-local-engines']),
                ...(remote_rollouts===true?[...endpoints.flatMap(endpoint=>
                    ['--remote-rollout-endpoint',endpoint]),
                    '--remote-rollout-key-file',nativeWindows
                        ?path.join(remote.keyDirectory,'rollout.key')
                        :REMOTE_KEY_IN+'/rollout.key']:[]),
                ...(rollout_action_weights?rollout_action_weights.flatMap(w=>
                    ['--remote-rollout-weight',String(w)]):[]),
                ...(device==='cpu'?['--device','cpu']:
                    device==='dual'||device==='multi'
                        ?['--device',device,...context.gpu_pci_addresses.flatMap((pci,i)=>
                            nativeWindows?['--cuda-uuid',context.gpu_cuda_uuids[i],
                                '--cuda-pci',pci]:['--rocm-pci',pci])]
                        :[...(nativeWindows?['--cuda-uuid',context.gpu_cuda_uuid,
                            '--cuda-pci',context.gpu_pci_address]
                            :['--rocm-pci',context.gpu_pci_address]),
                            ...(context.gpu_mode==='shared'?
                                ['--gpu-vram-mb',String(context.gpu_vram_mb)]:[])])];
        },
        checkpoint_ready(context){
            const item=approved.get(context.frozen_parameters?.profile);
            if(!item||item.sha256!==context.frozen_parameters?.profile_sha256)
                throw Error('Unknown approved checkpoint profile.');
            checkpointReady(targetFor(context),item.text,context.frozen_parameters?.design_overrides,true);
            checkpointStage(targetFor(context),
                context.frozen_parameters?.training_stage??null,
                context.frozen_parameters?.training_map_ids);
            checkpointTrainingOpponents(targetFor(context),
                context.frozen_parameters?.training_opponent_ids,
                context.frozen_parameters?.training_opponent_pins);
            return true;
        },
        model_checkpoint_sha256(context){
            const item=approved.get(context.frozen_parameters?.profile);
            if(!item||item.sha256!==context.frozen_parameters?.profile_sha256)
                throw Error('Unknown approved checkpoint profile.');
            const out=targetFor(context);
            const checkpoint=checkpointReady(out,item.text,
                context.frozen_parameters?.design_overrides,true);
            checkpointStage(out,context.frozen_parameters?.training_stage??null,
                context.frozen_parameters?.training_map_ids);
            checkpointTrainingOpponents(out,
                context.frozen_parameters?.training_opponent_ids,
                context.frozen_parameters?.training_opponent_pins);
            return modelFileSha256(checkpoint);
        },
        readProgress(context){
            const file=path.join(targetFor(context),'self-play/history.jsonl');
            let fd;
            try{
                fd=fs.openSync(file,'r');
                const stat=fs.fstatSync(fd);
                if(!stat.isFile()||!stat.size)return null;
                // Completed training rows contain per-match evidence. They
                // can exceed the old 256 KiB tail limit and otherwise make
                // progress disappear just when many games complete. Expand
                // only as needed, with a hard bounded scan and diagnostic.
                let bytes=Math.min(stat.size,TAIL);
                let offset=0,str='',end=-1,lineStart=-1;
                while(true) {
                    offset=stat.size-bytes;
                    const buffer=Buffer.alloc(bytes);
                    if(fs.readSync(fd,buffer,0,buffer.length,offset)!==buffer.length)
                        throw Error('TinyBrains training history changed during read.');
                    str=buffer.toString('utf8');
                    end=str.lastIndexOf('\n');
                    lineStart=end<0?-1:str.lastIndexOf('\n',end-1);
                    if(end>=0&&(lineStart>=0||offset===0))break;
                    if(offset===0)return null;
                    if(bytes>=MAX_PROGRESS_ROW_TAIL)
                        throw Error('TinyBrains completed-update history row exceeds 8 MiB; export the original history and review telemetry volume.');
                    bytes=Math.min(stat.size,MAX_PROGRESS_ROW_TAIL,bytes*2);
                }
                const row=JSON.parse(str.slice(lineStart+1,end));
                if(!Number.isSafeInteger(row.update)||row.update<1||
                    !Number.isFinite(row.wall_seconds)||row.wall_seconds<=0||
                    !Number.isSafeInteger(row.engine_steps)||row.engine_steps<0)
                    throw Error('Invalid TinyBrains completed-update telemetry.');
                const start=JSON.parse(fs.readFileSync(
                    path.join(targetFor(context),'hub-start-update.json'),'utf8')).update;
                if(!Number.isSafeInteger(start)||row.update<start)
                    throw Error('Progress precedes the pinned imported PPO checkpoint.');
                // TinyBrains row.wall_seconds is collection + optimization,
                // which double-counts overlap between the two stages.
                // Cumulative elapsed_seconds differences are the measured
                // per-update wall time for throughput comparisons.
                let updateWall=null;
                if(Number.isFinite(row.elapsed_seconds)&&row.elapsed_seconds>0) {
                    if(row.update===start+1)
                        updateWall=row.elapsed_seconds;
                    else {
                        const priorStart=str.lastIndexOf('\n',lineStart-1);
                        const prior=(priorStart>=0||offset===0)
                            ?JSON.parse(str.slice(priorStart+1,lineStart))
                            :previousHistoryRow(fd,offset+lineStart);
                        if(prior?.update===row.update-1&&
                            Number.isFinite(prior.elapsed_seconds)&&
                            prior.elapsed_seconds>=0&&
                            row.elapsed_seconds>prior.elapsed_seconds)
                            updateWall=row.elapsed_seconds-prior.elapsed_seconds;
                    }
                }
                const metrics=recordedTinyBrainsMetrics(row,updateWall);
                return validateProgress({
                    schema_version:1,source:'hub-metrics-v1',experiment_id:context.job_id,
                    segment_id:'training',source_modified_at:stat.mtime.toISOString(),
                    steps_completed:row.update-start,metrics,
                },context.project_id);
            }catch(error){
                if(error.code==='ENOENT')return null;
                throw error;
            }finally{
                if(fd!==undefined)fs.closeSync(fd);
            }
        },
    };
    adapter.refreshEvaluationSuites=()=>{
        const revision=approvalRevision();
        if(revision===observedApprovalRevision)
            return adapter.evaluation_suites||[];
        const next=discoverApprovedEvaluationSuites();
        const reader=evaluationReader('tinybrains',evaluationRoot,next,
            protectedEvaluationRoots);
        // Switch the advertised capability and its receipt reader together.
        // A failed discovery retains the prior approved snapshot and can be
        // retried without disconnecting an otherwise healthy training agent.
        adapter.evaluation_suites=reader.evaluation_suites;
        adapter.readEvaluation=reader.readEvaluation;
        adapter.readEvaluationFailure=reader.readEvaluationFailure;
        observedApprovalRevision=revision;
        return reader.evaluation_suites||[];
    };
    return adapter;
}
// The same checkpoint, training metrics and PPO pipeline are native on
// Windows; only the trusted process owner and physical CUDA selectors differ.
function createTinyBrainsPersistentWindowsAdapter(options) {
    return createTinyBrainsPersistentDockerAdapter({
        ...options,nativeWindows:true,
    });
}
module.exports={createTinyBrainsPersistentDockerAdapter,
    createTinyBrainsPersistentWindowsAdapter};
