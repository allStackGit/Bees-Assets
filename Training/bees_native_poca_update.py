"""Bees POCA update orchestration and optimizer scheduling.

Native minibatch selection and group observation storage have separate owners.
The shared update orchestration also supplies the legacy trainer path.
"""

import time

from bees_poca_runtime_state import (
    native_distributed_shuffle_seed, _poca_groupmate_valid_row_indices, _POCA_TIMING_STATE,
    _POCA_UPDATE_CACHE_STATE, _POCA_GROUP_BATCH_STATE,
    _poca_communication_activity, _poca_record_timing, _POCA_ASYNC_UPDATE_STATE,
    poca_learner_optimization_options,
)
from bees_native_poca_optimizer import (
    NativePocaOptimizer, native_poca_normalize_buffer_advantages,
    native_poca_average_gradients, native_poca_distributed_context,
    native_poca_global_loss_scales, _poca_optimizer_step,
)
from bees_poca_group_cache import _PocaPackedGroupObs
from bees_poca_minibatch import (
    _PocaMinibatchPrefetcher, _PocaCpuMinibatchPreparer, _poca_release_cached_update_buffer_fields,
    _promote_poca_update_tensor_cache, _select_poca_update_tensor_cache,
)
from bees_native_policy_contract import (
    BEES_OBSERVATION_SIZE,
    _POLICY_DIMENSION_MASK_STATE,
    _build_bees_policy_dimension_mask,
)
from bees_poca_tensor_cache import (
    _bees_movement_activity,
    _build_poca_update_tensor_cache,
    _poca_groupmate_counts,
    _structured_training_slot_limits,
)
from bees_learner_stall_diagnostics import learner_stage
from bees_poca_profiling import (
    _POCA_NSIGHT_STATE,
    _PocaUpdateHardwareProfiler,
    _finish_poca_one_update_profile,
    _poca_average_timing,
    _poca_cuda_timing_begin,
    _poca_cuda_timing_end,
    _poca_cuda_unattributed_distribution,
    _poca_flush_cuda_timings,
    _poca_nsight_begin,
    _poca_nsight_claim_minibatch,
    _poca_nsight_end,
    _poca_record_variability_history,
    _poca_timing_distribution, _poca_update_workload_profile,
    _record_poca_update_busy_seconds,
    _start_poca_one_update_profile,
)
from bees_poca_cuda import (
    _poca_cuda_graph_minibatch_eligible,
    _poca_full_cuda_graph_update,
    _poca_parallel_forward,
    _poca_release_full_cuda_graph,
)
def configure_fused_cuda_adam(optimizer):
    """Enable PyTorch 2.1 CUDA fused Adam on the existing optimizer state.

    Optimizer moments and step counts remain unchanged. ML-Agents normally
    initializes its Adam before restoring its checkpoint; an ordinary Adam
    checkpoint can contain CPU step counters which fused CUDA Adam requires
    on the same device as the parameters.
    """
    import torch

    adam = getattr(optimizer, "optimizer", None)
    if not isinstance(adam, torch.optim.Adam):
        return "not-adam"
    if poca_learner_optimization_options().cuda_graphs:
        return "cuda-graphs-enabled"
    if getattr(adam, "_bees_fused_cuda_ready", False):
        return "already-enabled"
    groups = adam.param_groups
    parameters = [param for group in groups for param in group["params"]]
    trainable = [param for param in parameters if param.requires_grad]
    # Stock ML-Agents puts frozen integer export metadata and the POCA
    # agent-count normalization scalar in the same Adam parameter group.
    # Adam.step() ignores parameters with no gradients; PyTorch's fused
    # kernel also receives only that filtered set. Do not reject fused
    # execution because of non-trainable metadata, and do not alter
    # parameter groups (checkpoint compatibility depends on their shape).
    if not trainable or any(
        param.device.type != "cuda" or param.dtype != torch.float32
        for param in trainable
    ):
        return "unsupported-trainable-device-or-dtype"
    if any(
        not param.requires_grad and param.grad is not None
        for param in parameters
    ):
        return "frozen-parameter-has-gradient"
    if any(
        group.get("differentiable", False)
        for group in groups
    ):
        return "differentiable-adam"
    already_enabled = all(group.get("fused") is True for group in groups)

    # Preserve the entire optimizer checkpoint parameter group, but move
    # trainable step counters to CUDA, including after loading a checkpoint
    # whose groups already carry fused=True.
    for param in trainable:
        state = adam.state.get(param)
        if state and "step" in state:
            step = state["step"]
            if not torch.is_tensor(step):
                step = torch.tensor(float(step), dtype=torch.float32)
            state["step"] = step.to(
                device=param.device, dtype=torch.float32
            )
    for group in groups:
        group["foreach"] = False
        group["fused"] = True
    adam.defaults["foreach"] = False
    adam.defaults["fused"] = True
    adam._step_supports_amp_scaling = True
    adam._bees_fused_cuda_ready = True
    if already_enabled:
        return "already-enabled"
    print(
        "[Bees PPO kernel] fused CUDA Adam enabled "
        f"trainable={len(trainable)} frozen={len(parameters) - len(trainable)} "
        "checkpoint_groups=unchanged state=preserved",
        flush=True,
    )
    return "enabled"


def _normalize_update_advantages(policy, buffer, **options):
    """Keep the shared update entry point compatible with legacy trainer buffers."""
    from bees_native_poca_buffer import NativePocaBuffer

    if isinstance(buffer, NativePocaBuffer):
        return native_poca_normalize_buffer_advantages(buffer, **options)
    import bees_mlagents_ppo_compat as compat

    return compat._normalize_poca_advantages(policy, buffer, **options)


def _sync_distributed_poca_agent_normalizer(optimizer, groupmate_counts, row_count):
    """Synchronize the critic's running maximum before distributed updates."""
    import numpy as np
    import torch

    distributed = torch.distributed
    if not distributed.is_available() or not distributed.is_initialized():
        return
    if distributed.get_world_size() <= 1:
        return
    critic = getattr(optimizer, "critic", None)
    if critic is None:
        critic = getattr(optimizer, "_critic", None)
    body = getattr(critic, "network_body", None)
    current = getattr(body, "_current_max_agents", None)
    if current is None:
        return
    if groupmate_counts is None:
        raise RuntimeError(
            "distributed POCA cannot synchronize a missing group observation field"
        )
    counts = np.asarray(groupmate_counts, dtype=np.int32)
    if (counts.shape != (row_count,) or np.any(counts < 0)):
        raise RuntimeError(
            "distributed POCA needs one valid groupmate count per experience"
        )
    with torch.no_grad():
        # The critic's running maximum is checkpoint state, not a gradient.
        # Keep its existing value aligned before processing new minibatches.
        if distributed.get_backend() == "gloo":
            synchronized = current.detach().to(device="cpu")
            distributed.all_reduce(
                synchronized, op=distributed.ReduceOp.MAX,
            )
            current.copy_(synchronized.to(device=current.device))
        else:
            distributed.all_reduce(
                current, op=distributed.ReduceOp.MAX,
            )
    return counts, current


def native_poca_update_policy(self):
    """Apply an update, retiring the trainer if its state becomes uncertain."""
    if getattr(self, "_bees_failed_update", False):
        raise RuntimeError("native POCA learner must reload its checkpoint after a failed update")
    try:
        return _run_native_poca_update_policy(self)
    except BaseException:
        # An exception can occur before the minibatch loop's cleanup, or after
        # Adam has already changed some state. Never reuse that trainer. Drop
        # thread-local GPU references so a resident service can load a fresh
        # learner without retaining the failed update's cache or graphs.
        self._bees_failed_update = True
        _POCA_UPDATE_CACHE_STATE.cache = None
        _POCA_UPDATE_CACHE_STATE.indices = None
        _POCA_UPDATE_CACHE_STATE.minibatch = None
        # Failures during update preparation can happen before
        # masked_poca_update enters its cleanup finally block. These
        # thread-local group caches may hold device tensors from that
        # partially prepared update, so release them before the resident
        # learner thread loads a replacement trainer.
        _POCA_GROUP_BATCH_STATE.valid_rows = None
        _POCA_GROUP_BATCH_STATE.encoded_cache = None
        _POCA_GROUP_BATCH_STATE.dedup_plan = None
        _POCA_GROUP_BATCH_STATE.graph_plan = None
        _POCA_GROUP_BATCH_STATE.freeze_max_agents = False
        _POLICY_DIMENSION_MASK_STATE.mask = None
        _POLICY_DIMENSION_MASK_STATE.sample_weights = None
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
        # ContextVars are installed immediately before the minibatch
        # cleanup scope. If setup fails in that window, do not let a
        # replacement trainer inherit stale row limits or packed plans.
        try:
            from bees_native_structure import (
                set_training_faction_graph_plan,
                set_training_faction_rows,
                set_training_packed_entity_plan,
                set_training_packed_entity_scope,
                set_training_slot_limits,
            )

            set_training_slot_limits(None)
            set_training_faction_rows(None)
            set_training_faction_graph_plan(None)
            set_training_packed_entity_plan(None)
            set_training_packed_entity_scope("full")
        except BaseException:
            # Cleanup must not replace the update failure that retired this
            # trainer; a failed module import means there is no context to
            # reset from that module.
            pass
        _POCA_TIMING_STATE.cuda_events = None
        _POCA_TIMING_STATE.parallel_streams = ()
        _POCA_TIMING_STATE.timing_totals = None
        _POCA_TIMING_STATE.timing_counts = None
        _POCA_TIMING_STATE.timing_samples = None
        adam = getattr(getattr(self, "optimizer", None), "optimizer", None)
        _poca_release_full_cuda_graph(adam)
        if adam is not None:
            adam._bees_cuda_graph_state = None
        raise


def _run_native_poca_update_policy(self):
    """Apply the Bees POCA update using cached feed-forward minibatch tensors."""
    execution_options = poca_learner_optimization_options()

    import numpy as np
    from collections import defaultdict

    async_buffer = getattr(_POCA_ASYNC_UPDATE_STATE, "buffer", None)
    update_buffer = self.update_buffer if async_buffer is None else async_buffer
    buffer_length = update_buffer.num_experiences
    if async_buffer is None:
        self.cumulative_returns_since_policy_update.clear()

    fused_adam = configure_fused_cuda_adam(self.optimizer)
    if fused_adam not in ("enabled", "already-enabled"):
        print(
            "[Bees PPO kernel] fused CUDA Adam inactive "
            f"reason={fused_adam}",
            flush=True,
        )

    # The Bees learner installs the stock MA-POCA critic. The retired
    # factorized-critic experiment must never silently change PPO semantics.
    if getattr(self.optimizer, "_bees_factorized_poca", False):
        raise RuntimeError("Retired factorized MA-POCA critic is not supported")
    group_observation_width = BEES_OBSERVATION_SIZE

    batch_size = (
        self.hyperparameters.batch_size
        - self.hyperparameters.batch_size % self.policy.sequence_length
    )
    batch_size = max(batch_size, self.policy.sequence_length)
    native_rank, native_workers = native_poca_distributed_context()
    if batch_size % (native_workers * self.policy.sequence_length) != 0:
        raise ValueError(
            "Global native PPO minibatch cannot be divided into whole "
            "sequences for each GPU learner"
        )
    shard_batch_size = batch_size // native_workers
    update_started = time.perf_counter()
    diagnostics_enabled = execution_options.diagnostics_enabled
    _POCA_TIMING_STATE.timing_totals = {} if diagnostics_enabled else None
    _POCA_TIMING_STATE.timing_counts = {} if diagnostics_enabled else None
    _POCA_TIMING_STATE.timing_samples = {} if diagnostics_enabled else None
    _POCA_TIMING_STATE.cuda_events = [] if diagnostics_enabled else None
    _POCA_TIMING_STATE.last_update_execution_metrics = None
    _POCA_UPDATE_CACHE_STATE.cache_fallback_reason = None
    _POCA_TIMING_STATE.graph_warmups = 0
    _POCA_TIMING_STATE.graph_captures = 0
    _POCA_TIMING_STATE.graph_replays = 0
    _POCA_TIMING_STATE.graph_skips = 0
    _POCA_TIMING_STATE.graph_memory_skips = 0
    _POCA_TIMING_STATE.graph_layout_skips = 0
    _POCA_TIMING_STATE.graph_full_captures = 0
    _POCA_TIMING_STATE.graph_full_replays = 0
    _POCA_TIMING_STATE.graph_adam_captures = 0
    _POCA_TIMING_STATE.graph_adam_replays = 0
    self.optimizer.optimizer._bees_full_cuda_graph_disabled = False
    self.optimizer.optimizer._bees_graph_cache_trimmed = False
    _POCA_TIMING_STATE.parallel_streams = ()
    _POCA_TIMING_STATE.dedup_input_rows = 0
    _POCA_TIMING_STATE.dedup_unique_rows = 0

    materialize_started = time.perf_counter()
    with learner_stage("ppo.materialize"):
        tensor_cache = _build_poca_update_tensor_cache(
            self.optimizer,
            update_buffer,
        )
    distributed_normalizer = None
    if native_workers > 1:
        groupmate_counts = (
            tensor_cache["groupmate_counts"]
            if tensor_cache is not None else
            _poca_groupmate_counts(
                self.policy,
                update_buffer,
                buffer_length,
            )
        )
        distributed_normalizer = _sync_distributed_poca_agent_normalizer(
            self.optimizer, groupmate_counts, buffer_length,
        )
    cache_built_at = time.perf_counter()
    normalization_started = time.perf_counter()
    with learner_stage("ppo.advantage_normalization"):
        if tensor_cache is None:
            # Preserve the low-memory minibatch path, which reads from
            # the source buffer after tensor-cache construction declines.
            _normalize_update_advantages(self.policy, update_buffer)
        else:
            # The source rows are released after caching. Normalize the
            # CPU tensor in place instead of materializing and rewriting
            # a second update-sized NumPy field before the cache copy.
            _normalize_update_advantages(
                self.policy,
                update_buffer,
                cached_advantages=tensor_cache["advantages"].numpy(),
            )
    normalization_finished = time.perf_counter()
    _poca_record_timing(
        "advantage_normalization",
        normalization_finished - normalization_started,
    )
    # The cached optimizer will not read these source rows again. Release
    # them before optional GPU promotion so source, CPU cache, and GPU cache
    # do not all remain live through the transfer peak.
    source_fields_released = _poca_release_cached_update_buffer_fields(
        update_buffer,
        tensor_cache,
    )
    materialize_seconds = (
        cache_built_at - materialize_started
        + time.perf_counter() - normalization_finished
    )
    _poca_record_timing("materialize", materialize_seconds)

    workload_profile = {}
    diagnostic_profile_seconds = 0.0
    if diagnostics_enabled:
        diagnostic_profile_started = time.perf_counter()
        with learner_stage("ppo.workload_profile"):
            workload_profile = _poca_update_workload_profile(
                tensor_cache,
                {},
            )
        diagnostic_profile_seconds = (
            time.perf_counter() - diagnostic_profile_started
        )
        _poca_record_timing(
            "diagnostic_profile",
            diagnostic_profile_seconds,
        )

    with learner_stage("ppo.device_cache_promotion"):
        tensor_cache, device_cache = _promote_poca_update_tensor_cache(
            tensor_cache
        )
    device_cache["source_fields_released"] = source_fields_released
    if diagnostics_enabled:
        workload_profile.update(
            {
                "cache_storage": str(device_cache.get("storage", "off")),
                "cache_mib": float(device_cache.get("bytes", 0))
                / (1024.0 * 1024.0),
                "group_cache_storage": str(
                    device_cache.get("group_storage", "off")
                ),
                "group_cache_mib": float(
                    device_cache.get("group_bytes", 0)
                )
                / (1024.0 * 1024.0),
            }
        )
    _poca_record_timing(
        "device_cache_copy",
        float(device_cache["copy_seconds"]),
    )
    _poca_record_timing(
        "group_cache_copy",
        float(device_cache.get("group_copy_seconds", 0.0)),
    )

    num_epoch = self.hyperparameters.num_epoch
    batch_update_stats = defaultdict(list)
    stats_reporter = getattr(self, "_stats_reporter", None)
    native_optimizer = isinstance(self.optimizer, NativePocaOptimizer)
    # One optimizer update per minibatch per epoch: actor and critic both
    # train in all configured epochs. Do not count minibatches based on
    # retired factorized-critic logic.
    total_minibatches = num_epoch * (buffer_length // batch_size)
    cpu_preparer = (
        _PocaCpuMinibatchPreparer(tensor_cache, shard_batch_size)
        if tensor_cache is not None
        else None
    )
    prefetcher = (
        _PocaMinibatchPrefetcher(
            tensor_cache, requested=execution_options.minibatch_prefetch,
        )
        if (
            tensor_cache is not None
            and not (cpu_preparer is not None and cpu_preparer.enabled)
        )
        else None
    )
    if diagnostics_enabled:
        print(
            "[Bees PPO timing] update begin "
            f"buffer={buffer_length} actor_batch={batch_size} "
            f"critic_batch={batch_size} epochs={num_epoch} "
            f"actor_epochs={num_epoch} critic_epochs={num_epoch} "
            f"minibatches={total_minibatches} "
            "factorized=off "
            f"group_width={group_observation_width} "
            f"sync_cleanup={'on' if execution_options.effective_sync_cleanup else 'off'} "
            f"stream_shards={execution_options.stream_shards} "
            f"prefetch={'on' if execution_options.minibatch_prefetch else 'off'} "
            f"cpu_prepare={'on' if cpu_preparer is not None and cpu_preparer.enabled else 'off'} "
            f"cpu_prepare_workers={cpu_preparer.workers if cpu_preparer is not None and cpu_preparer.enabled else 0} "
            f"cpu_prepare_affinity_cpus={cpu_preparer.effective_cpus if cpu_preparer is not None and cpu_preparer.enabled else 0} "
            f"cpu_prepare_torch_threads={cpu_preparer.torch_threads if cpu_preparer is not None and cpu_preparer.enabled else 0} "
            f"cpu_prepare_budget={cpu_preparer.cpu_budget if cpu_preparer is not None and cpu_preparer.enabled else 0} "
            f"cpu_prepare_mode={('full' if cpu_preparer.full_minibatch else 'group-only') if cpu_preparer is not None and cpu_preparer.enabled else 'off'} "
            f"critic_baseline_overlap={'on' if execution_options.critic_baseline_overlap else 'off'} "
            f"cuda_graphs={'on' if execution_options.cuda_graphs else 'off'} "
            f"tensor_cache={'on' if tensor_cache is not None else 'off'} "
            f"cache_storage={device_cache['storage']} "
            f"source_buffer_fields_released={device_cache.get('source_fields_released', 0)} "
            f"cache_mib={device_cache['bytes'] / (1024 * 1024):.1f} "
            f"cache_free_mib={device_cache['free_before'] / (1024 * 1024):.1f} "
            f"cache_driver_free_mib={device_cache.get('driver_free_before', 0) / (1024 * 1024):.1f} "
            f"cache_allocator_reusable_mib={device_cache.get('allocator_reusable_before', 0) / (1024 * 1024):.1f} "
            f"cache_reserve_mib={device_cache['reserve'] / (1024 * 1024):.1f} "
            f"cache_cleanup={device_cache.get('empty_cache_seconds', 0.0):.6f} "
            f"fixed_cache_reason={device_cache.get('fixed_cache_reason', 'admitted')} "
            f"group_cache_policy={device_cache.get('group_promotion_reason', 'cpu-resident')} "
            f"group_cache_driver_free_mib={device_cache.get('group_driver_free_before', 0) / (1024 * 1024):.1f} "
            f"group_cache_allocator_reusable_mib={device_cache.get('group_allocator_reusable_before', 0) / (1024 * 1024):.1f} "
            f"group_cache_cleanup={device_cache.get('group_empty_cache_seconds', 0.0):.6f} "
            f"cache_copy={device_cache['copy_seconds']:.6f} "
            f"group_obs={'packed' if tensor_cache is not None and isinstance(tensor_cache.get('groupmate_obs'), _PocaPackedGroupObs) else 'ragged-minibatch'} "
            f"group_cache_storage={device_cache.get('group_storage', 'off')} "
            f"group_cache_mib={device_cache.get('group_bytes', 0) / (1024 * 1024):.1f} "
            f"group_cache_copy={device_cache.get('group_copy_seconds', 0.0):.6f} "
            f"materialize={materialize_seconds:.6f} "
            f"diagnostic_profile={diagnostic_profile_seconds:.6f}",
            flush=True,
        )
        print(
            "[Bees PPO variability] workload "
            f"experiences={int(workload_profile.get('experiences', 0))} "
            f"group_rows={int(workload_profile.get('groupmate_rows', 0))} "
            f"group_mean={workload_profile.get('groupmates_mean', 0.0):.2f} "
            f"group_p50={workload_profile.get('groupmates_p50', 0.0):.1f} "
            f"group_p90={workload_profile.get('groupmates_p90', 0.0):.1f} "
            f"group_p99={workload_profile.get('groupmates_p99', 0.0):.1f} "
            f"group_max={int(workload_profile.get('groupmates_max', 0))} "
            f"factions=bee:{int(workload_profile.get('bee_rows', 0))},"
            f"human:{int(workload_profile.get('human_rows', 0))},"
            f"mixed:{int(workload_profile.get('mixed_rows', 0))} "
            f"slot_rows={int(workload_profile.get('slot_profile_rows', 0))} "
            f"allies=p50:{workload_profile.get('allies_p50', 0.0):.1f},"
            f"p90:{workload_profile.get('allies_p90', 0.0):.1f},"
            f"p99:{workload_profile.get('allies_p99', 0.0):.1f},"
            f"max:{int(workload_profile.get('allies_max', 0))} "
            f"enemies=p50:{workload_profile.get('enemies_p50', 0.0):.1f},"
            f"p90:{workload_profile.get('enemies_p90', 0.0):.1f},"
            f"p99:{workload_profile.get('enemies_p99', 0.0):.1f},"
            f"max:{int(workload_profile.get('enemies_max', 0))} "
            f"collisions=p90:{workload_profile.get('collisions_p90', 0.0):.1f},"
            f"p99:{workload_profile.get('collisions_p99', 0.0):.1f},"
            f"max:{int(workload_profile.get('collisions_max', 0))} "
            f"mining_p90={workload_profile.get('mining_p90', 0.0):.1f} "
            f"map_p90={workload_profile.get('map_objects_p90', 0.0):.1f} "
            f"limits=allies:{int(workload_profile.get('limit_allies', 0))},"
            f"enemies:{int(workload_profile.get('limit_enemies', 0))},"
            f"weapons:{int(workload_profile.get('limit_entity_weapons', 0))},"
            f"mining:{int(workload_profile.get('limit_mining', 0))},"
            f"map:{int(workload_profile.get('limit_map_objects', 0))},"
            f"collisions:{int(workload_profile.get('limit_collisions', 0))} "
            f"cache={workload_profile.get('cache_storage', 'off')}:"
            f"{workload_profile.get('cache_mib', 0.0):.1f}MiB "
            f"group_cache={workload_profile.get('group_cache_storage', 'off')}:"
            f"{workload_profile.get('group_cache_mib', 0.0):.1f}MiB "
            f"group_cache_rows={int(workload_profile.get('group_cache_input_rows', 0))}->"
            f"{int(workload_profile.get('group_cache_unique_rows', 0))}",
            flush=True,
        )

    completed_minibatches = 0
    hardware_profiler = None
    operator_profiler = None
    hardware_started = 0.0
    hardware_summary = {}
    if tensor_cache is None and not update_buffer.check_length(
        list(update_buffer)
    ):
        raise ValueError(
            "native PPO cannot shuffle fields with unequal lengths"
        )
    sequence_length = self.policy.sequence_length
    sequences_per_batch = batch_size // sequence_length
    shard_sequences_per_batch = shard_batch_size // sequence_length
    epoch_order = np.arange(buffer_length // sequence_length, dtype=np.int64)
    from bees_native_poca_buffer import (
        NativePocaBuffer, _native_poca_sequence_indices,
    )

    native_update_buffer = isinstance(update_buffer, NativePocaBuffer)
    indexed_minibatch = None
    if tensor_cache is None and native_update_buffer:
        indexed_minibatch = NativePocaBuffer()

    epoch_num_batches = len(epoch_order) // sequences_per_batch
    # Offsets index whole shuffled sequences. Expand each selected sequence
    # to its contiguous rows only when preparing a minibatch.
    offsets = range(
        native_rank * shard_sequences_per_batch,
        epoch_num_batches * sequences_per_batch,
        sequences_per_batch,
    )

    def minibatch_row_indices(sequence_offset):
        selected_sequences = epoch_order[
            sequence_offset : sequence_offset + shard_sequences_per_batch
        ]
        return _native_poca_sequence_indices(
            selected_sequences, sequence_length,
        )

    try:
        if diagnostics_enabled:
            hardware_started = time.perf_counter()
            hardware_profiler = _PocaUpdateHardwareProfiler()
            hardware_profiler.start()
        operator_profiler = _start_poca_one_update_profile()
        _POCA_UPDATE_CACHE_STATE.cache = tensor_cache
        shuffle_seed = native_distributed_shuffle_seed() if native_workers > 1 else None
        for _epoch_index in range(num_epoch):
            if native_workers > 1:
                if shuffle_seed is None:
                    raise RuntimeError("native GPU learner lacks a pinned global permutation seed")
                # Actor/critic work on different data shards may
                # advance rank-local RNGs independently. Re-seed the
                # stock MA-POCA shuffle at each epoch boundary to
                # guarantee a globally disjoint sample partition.
                import random
                epoch_seed = (
                    shuffle_seed + _epoch_index
                ) & 0xffffffff
                np.random.seed(epoch_seed)
                random.seed(epoch_seed)
            current_n_sequences = shard_sequences_per_batch
            # Preserve Unity's sequence-wise shuffle. The AgentBuffer fallback
            # shuffles in place; cached and native buffers select the same
            # shuffled sequence IDs without reordering their source storage.
            if tensor_cache is None and not native_update_buffer:
                update_buffer.shuffle(sequence_length)
                if distributed_normalizer is not None:
                    # The legacy buffer shuffles its rows in place, unlike
                    # the native indexed path. Read counts in that new order.
                    shuffled_counts = _poca_groupmate_counts(
                        self.policy, update_buffer, buffer_length,
                    )
                    if shuffled_counts is None:
                        raise RuntimeError(
                            "distributed POCA cannot read shuffled group counts"
                        )
                    distributed_normalizer = (
                        shuffled_counts, distributed_normalizer[1],
                    )
            else:
                np.random.shuffle(epoch_order)

            # Each rank receives disjoint whole sequences from the same
            # shuffled global minibatches. No sample is trained twice.
            pending_cpu = {}
            if (
                tensor_cache is not None
                and cpu_preparer is not None
                and cpu_preparer.enabled
                and offsets
            ):
                for prepare_index in range(
                    min(cpu_preparer.depth, len(offsets))
                ):
                    prepare_offset = offsets[prepare_index]
                    pending_cpu[prepare_index] = cpu_preparer.submit(
                        minibatch_row_indices(prepare_offset)
                    )

            pending_prefetch = None
            if (
                tensor_cache is not None
                and not pending_cpu
                and prefetcher is not None
                and prefetcher.enabled
                and offsets
            ):
                first = offsets[0]
                pending_prefetch = prefetcher.submit(
                    minibatch_row_indices(first)
                )

            for offset_index, i in enumerate(offsets):
                if distributed_normalizer is not None:
                    # The single learner advances this maximum from the
                    # current minibatch. Use the same global rows on every
                    # rank before their separate critic forwards.
                    import torch

                    counts, current_max = distributed_normalizer
                    global_start = i - native_rank * shard_sequences_per_batch
                    global_sequences = epoch_order[
                        global_start:global_start + sequences_per_batch
                    ]
                    global_rows = _native_poca_sequence_indices(
                        global_sequences, sequence_length,
                    )
                    batch_max = 1 + int(counts[global_rows].max())
                    with torch.no_grad():
                        current_max.clamp_min_(batch_max)
                completed_minibatches += 1
                minibatch_started = (
                    time.perf_counter() if diagnostics_enabled else None
                )
                if tensor_cache is None:
                    if native_update_buffer:
                        minibatch = update_buffer.fill_indexed_mini_batch(
                            indexed_minibatch,
                            minibatch_row_indices(i),
                        )
                    else:
                        row_start = i * sequence_length
                        minibatch = update_buffer.make_mini_batch(
                            row_start,
                            row_start + shard_batch_size,
                        )
                    _POCA_UPDATE_CACHE_STATE.indices = None
                else:
                    indices = minibatch_row_indices(i)
                    if (
                        cpu_preparer is not None
                        and cpu_preparer.enabled
                    ):
                        prepared_cpu = cpu_preparer.consume(
                            pending_cpu.pop(offset_index)
                        )
                        if cpu_preparer.full_minibatch:
                            selected_minibatch = prepared_cpu
                        else:
                            selected_minibatch = (
                                _select_poca_update_tensor_cache(
                                    tensor_cache,
                                    indices,
                                    groupmate_obs_override=(
                                        prepared_cpu["groupmate_obs"]
                                    ),
                                )
                            )
                            selected_minibatch[
                                "observation_dedup"
                            ] = prepared_cpu.get(
                                "observation_dedup"
                            )
                            selected_minibatch[
                                "packed_entity_plan"
                            ] = prepared_cpu.get(
                                "packed_entity_plan"
                            )
                            if prepared_cpu.get(
                                "slot_limits"
                            ) is not None:
                                selected_minibatch[
                                    "slot_limits"
                                ] = prepared_cpu[
                                    "slot_limits"
                                ]
                        _POCA_UPDATE_CACHE_STATE.minibatch = (
                            selected_minibatch
                        )
                        _POCA_UPDATE_CACHE_STATE.indices = None
                        next_prepare_index = (
                            offset_index + cpu_preparer.depth
                        )
                        if next_prepare_index < len(offsets):
                            prepare_offset = offsets[next_prepare_index]
                            pending_cpu[next_prepare_index] = (
                                cpu_preparer.submit(
                                    minibatch_row_indices(prepare_offset)
                                )
                            )
                    elif (
                        prefetcher is not None
                        and prefetcher.enabled
                    ):
                        _POCA_UPDATE_CACHE_STATE.minibatch = (
                            prefetcher.consume(pending_prefetch)
                        )
                        _POCA_UPDATE_CACHE_STATE.indices = None
                        next_offset_index = offset_index + 1
                        pending_prefetch = (
                            prefetcher.submit(
                                minibatch_row_indices(
                                    offsets[next_offset_index]
                                )
                            )
                            if next_offset_index < len(offsets)
                            else None
                        )
                    else:
                        _POCA_UPDATE_CACHE_STATE.indices = indices
                    # The optimizer reads the selected rows from the cache.
                    # Passing the original buffer preserves the public
                    # ML-Agents optimizer signature without copying fields.
                    minibatch = update_buffer

                # Capture one representative minibatch after two
                # warmups. Only this opt-in sample performs a final CUDA
                # synchronize so Nsight includes all queued kernels.
                nsight_sample = (
                    completed_minibatches == 3
                    and _poca_nsight_claim_minibatch()
                )
                if nsight_sample:
                    import torch

                    torch.cuda.nvtx.range_push("BeesPpoSample")
                    _POCA_NSIGHT_STATE.active = True
                    print(
                        "[Bees Nsight] capture started PPO minibatch=3",
                        flush=True,
                    )
                try:
                    if native_optimizer:
                        update_stats = self.optimizer.update(
                            minibatch, current_n_sequences,
                            collect_stats=stats_reporter is not None,
                        )
                    else:
                        update_stats = self.optimizer.update(
                            minibatch, current_n_sequences,
                        )
                finally:
                    _POCA_UPDATE_CACHE_STATE.indices = None
                    _POCA_UPDATE_CACHE_STATE.minibatch = None
                    if nsight_sample:
                        try:
                            torch.cuda.synchronize()
                        finally:
                            _POCA_NSIGHT_STATE.active = False
                            torch.cuda.nvtx.range_pop()
                        print(
                            "[Bees Nsight] capture range closed; "
                            "training continues normally",
                            flush=True,
                        )

                reward_started = (
                    time.perf_counter() if diagnostics_enabled else None
                )
                if tensor_cache is None:
                    reward_stats = self.optimizer.update_reward_signals(
                        minibatch
                    )
                else:
                    # The cache is enabled only for extrinsic reward, whose
                    # update() is a no-op. Non-extrinsic providers use the
                    # stock AgentBuffer path above.
                    reward_stats = {}
                if reward_started is not None:
                    _poca_record_timing(
                        "reward_signals",
                        time.perf_counter() - reward_started,
                    )
                update_stats.update(reward_stats)
                if minibatch_started is not None:
                    _poca_record_timing(
                        "minibatch_total",
                        time.perf_counter() - minibatch_started,
                    )
                if stats_reporter is not None:
                    # Native rounds report execution metrics separately.
                    # Without a reporter, retaining these device scalars
                    # keeps one allocation per statistic and minibatch alive.
                    for stat_name, value in update_stats.items():
                        batch_update_stats[stat_name].append(value)
                if operator_profiler is not None:
                    try:
                        operator_profiler.step()
                    except Exception as exc:
                        print(
                            "[Bees PPO profile] sample step failed; "
                            "continuing unprofiled: "
                            f"{type(exc).__name__}: {exc}",
                            flush=True,
                        )
                        _finish_poca_one_update_profile(
                            operator_profiler
                        )
                        operator_profiler = None
    finally:
        # Drop the thread-local device cache even if a profiler or worker
        # fails during cleanup. A resident learner can retry in this thread.
        _POCA_UPDATE_CACHE_STATE.cache = None
        _POCA_UPDATE_CACHE_STATE.indices = None
        _POCA_UPDATE_CACHE_STATE.minibatch = None
        try:
            _finish_poca_one_update_profile(operator_profiler)
            hardware_loop_seconds = (
                time.perf_counter() - hardware_started
                if diagnostics_enabled else 0.0
            )
            if hardware_profiler is not None:
                hardware_summary = hardware_profiler.stop(hardware_loop_seconds)
        finally:
            try:
                if cpu_preparer is not None:
                    cpu_preparer.close()
            finally:
                if prefetcher is not None:
                    prefetcher.close()

    _poca_flush_cuda_timings()
    # The update must finish before publishing weights or reporting elapsed
    # wall time. Diagnostic event recording can be unavailable or fail, so
    # the timing flush alone cannot establish completion.
    from bees_native_policy_contract import default_device
    import torch

    update_device = default_device()
    if update_device.type == "cuda":
        torch.cuda.synchronize(update_device)
    _poca_release_full_cuda_graph(
        getattr(self.optimizer, "optimizer", None)
    )
    update_seconds = time.perf_counter() - update_started
    _record_poca_update_busy_seconds(update_seconds)
    if diagnostics_enabled:
        print(
            "[Bees PPO timing] update end "
            f"minibatches={completed_minibatches}/{total_minibatches} "
            f"seconds={update_seconds:.6f} "
            f"normalize={_poca_average_timing('advantage_normalization'):.6f} "
            f"materialize={_poca_average_timing('materialize'):.6f} "
            f"diagnostic_profile={_poca_average_timing('diagnostic_profile'):.6f} "
            f"cache_copy={_poca_average_timing('device_cache_copy'):.6f} "
            f"group_cache_copy={_poca_average_timing('group_cache_copy'):.6f} "
            f"cache_storage={device_cache['storage']} "
            f"transfer={_poca_average_timing('cache_transfer'):.6f} "
            f"avg_minibatch={_poca_average_timing('minibatch_total'):.6f} "
            f"prepare={_poca_average_timing('prepare'):.6f} "
            f"decay={_poca_average_timing('decay'):.6f} "
            f"reward_tensors={_poca_average_timing('reward_tensors'):.6f} "
            f"current_obs={_poca_average_timing('current_obs'):.6f} "
            f"group_pad={_poca_average_timing('group_obs_padding'):.6f} "
            f"group_tensors={_poca_average_timing('group_obs_tensors'):.6f} "
            f"action_masks={_poca_average_timing('action_masks'):.6f} "
            f"current_actions={_poca_average_timing('current_actions'):.6f} "
            f"group_actions={_poca_average_timing('group_actions'):.6f} "
            f"memories={_poca_average_timing('memories'):.6f} "
            f"actor={_poca_average_timing('actor_get_stats'):.6f} "
            f"critic={_poca_average_timing('critic_pass'):.6f} "
            f"baseline={_poca_average_timing('baseline'):.6f} "
            f"sparse_attention={_poca_average_timing('critic_sparse_attention'):.6f} "
            f"cuda_actor={_poca_average_timing('cuda_actor_get_stats'):.6f} "
            f"cuda_critic={_poca_average_timing('cuda_critic_pass'):.6f} "
            f"cuda_baseline={_poca_average_timing('cuda_baseline'):.6f} "
            f"old_probs_masks={_poca_average_timing('old_probs_masks'):.6f} "
            f"losses={_poca_average_timing('losses'):.6f} "
            f"learning_rate={_poca_average_timing('learning_rate'):.6f} "
            f"zero_grad={_poca_average_timing('zero_grad'):.6f} "
            f"backward={_poca_average_timing('backward'):.6f} "
            f"optimizer_step={_poca_average_timing('optimizer_step'):.6f} "
            f"cuda_backward={_poca_average_timing('cuda_backward'):.6f} "
            f"cuda_optimizer_step={_poca_average_timing('cuda_optimizer_step'):.6f} "
            f"parallel_submit={_poca_average_timing('parallel_forward_submit'):.6f} "
            f"parallel_join={_poca_average_timing('parallel_forward_join'):.6f} "
            f"cuda_parallel={_poca_average_timing('cuda_parallel_forward'):.6f} "
            f"backward_join={_poca_average_timing('backward_stream_join'):.6f} "
            f"prefetch_wait={_poca_average_timing('prefetch_cpu_wait'):.6f} "
            f"cuda_prefetch={_poca_average_timing('cuda_prefetch'):.6f} "
            f"cpu_prepare_wait={_poca_average_timing('cpu_prepare_wait'):.6f} "
            f"cpu_prepare_work={_poca_average_timing('cpu_prepare_work'):.6f} "
            f"cpu_prepare_select={_poca_average_timing('cpu_prepare_select'):.6f} "
            f"cpu_prepare_dedup={_poca_average_timing('cpu_prepare_dedup'):.6f} "
            f"cpu_prepare_packing={_poca_average_timing('cpu_prepare_packing'):.6f} "
            f"cpu_prepare_pin={_poca_average_timing('cpu_prepare_pin'):.6f} "
            f"cpu_prepare_transfer={_poca_average_timing('cpu_prepare_transfer_submit'):.6f} "
            f"cuda_cpu_prepare_transfer={_poca_average_timing('cuda_cpu_prepare_transfer'):.6f} "
            f"dedup_rows={int(getattr(_POCA_TIMING_STATE, 'dedup_input_rows', 0))} "
            f"dedup_unique={int(getattr(_POCA_TIMING_STATE, 'dedup_unique_rows', 0))} "
            f"dedup_saved={max(0, int(getattr(_POCA_TIMING_STATE, 'dedup_input_rows', 0)) - int(getattr(_POCA_TIMING_STATE, 'dedup_unique_rows', 0)))} "
            f"graph_warmups={int(getattr(_POCA_TIMING_STATE, 'graph_warmups', 0))} "
            f"graph_captures={int(getattr(_POCA_TIMING_STATE, 'graph_captures', 0))} "
            f"graph_replays={int(getattr(_POCA_TIMING_STATE, 'graph_replays', 0))} "
            f"graph_skips={int(getattr(_POCA_TIMING_STATE, 'graph_skips', 0))} "
            f"graph_memory_skips={int(getattr(_POCA_TIMING_STATE, 'graph_memory_skips', 0))} "
            f"graph_layout_skips={int(getattr(_POCA_TIMING_STATE, 'graph_layout_skips', 0))} "
            f"graph_full_captures={int(getattr(_POCA_TIMING_STATE, 'graph_full_captures', 0))} "
            f"graph_full_replays={int(getattr(_POCA_TIMING_STATE, 'graph_full_replays', 0))} "
            f"graph_adam_captures={int(getattr(_POCA_TIMING_STATE, 'graph_adam_captures', 0))} "
            f"graph_adam_replays={int(getattr(_POCA_TIMING_STATE, 'graph_adam_replays', 0))} "
            f"graph_capture={_poca_average_timing('cuda_graph_capture'):.6f} "
            f"graph_input_copy={_poca_average_timing('cuda_graph_input_copy'):.6f} "
            f"graph_replay_submit={_poca_average_timing('cuda_graph_replay_submit'):.6f} "
            f"stats={_poca_average_timing('stats'):.6f} "
            f"optimizer_total={_poca_average_timing('optimizer_total'):.6f} "
            f"cuda_optimizer_total={_poca_average_timing('cuda_optimizer_total'):.6f} "
            f"reward={_poca_average_timing('reward_signals'):.6f}",
            flush=True,
        )

        minibatch_distribution = _poca_timing_distribution(
            "minibatch_total"
        )
        cuda_span_distribution = _poca_timing_distribution(
            "cuda_optimizer_total"
        )
        cuda_unattributed = _poca_cuda_unattributed_distribution()
        print(
            "[Bees PPO variability] hardware "
            f"optimizer_wall={hardware_loop_seconds:.3f} "
            f"cpu_samples={int(hardware_summary.get('cpu_samples', 0))} "
            f"gpu_samples={int(hardware_summary.get('gpu_samples', 0))} "
            f"process_cpu_avg={hardware_summary.get('process_cpu_avg', 0.0):.1f} "
            f"process_cpu_max={hardware_summary.get('process_cpu_max', 0.0):.1f} "
            f"process_cpu_equiv={hardware_summary.get('process_cpu_equivalent_percent', 0.0):.1f} "
            f"system_cpu_avg={hardware_summary.get('system_cpu_avg', 0.0):.1f} "
            f"hottest_core_avg={hardware_summary.get('hottest_core_avg', 0.0):.1f} "
            f"hottest_core_max={hardware_summary.get('hottest_core_max', 0.0):.1f} "
            f"rss_max_mib={hardware_summary.get('rss_mib_max', 0.0):.1f} "
            f"ram_percent_max={hardware_summary.get('system_ram_percent_max', 0.0):.1f} "
            f"ram_available_min_mib={hardware_summary.get('system_ram_available_mib_min', 0.0):.1f} "
            f"swap_max={hardware_summary.get('swap_percent_max', 0.0):.1f} "
            f"ctx_voluntary={hardware_summary.get('ctx_voluntary_delta', 0.0):.0f} "
            f"ctx_involuntary={hardware_summary.get('ctx_involuntary_delta', 0.0):.0f} "
            f"gpu_util_avg={hardware_summary.get('gpu_util_avg', 0.0):.1f} "
            f"gpu_util_min={hardware_summary.get('gpu_util_min', 0.0):.1f} "
            f"gpu_util_max={hardware_summary.get('gpu_util_max', 0.0):.1f} "
            f"gpu_mem_util_avg={hardware_summary.get('memory_util_avg', 0.0):.1f} "
            f"gpu_clock_avg={hardware_summary.get('graphics_clock_mhz_avg', 0.0):.0f} "
            f"gpu_clock_min={hardware_summary.get('graphics_clock_mhz_min', 0.0):.0f} "
            f"gpu_clock_max={hardware_summary.get('graphics_clock_mhz_max', 0.0):.0f} "
            f"gpu_mem_clock_avg={hardware_summary.get('memory_clock_mhz_avg', 0.0):.0f} "
            f"temp_max_c={hardware_summary.get('temperature_c_max', 0.0):.1f} "
            f"power_avg_w={hardware_summary.get('power_w_avg', 0.0):.1f} "
            f"power_max_w={hardware_summary.get('power_w_max', 0.0):.1f} "
            f"pstate={hardware_summary.get('pstate', '-')} "
            f"vram_used_max_mib={hardware_summary.get('memory_used_mib_max', 0.0):.1f} "
            f"cuda_peak_alloc_mib={hardware_summary.get('cuda_peak_allocated_mib', 0.0):.1f} "
            f"cuda_peak_reserved_mib={hardware_summary.get('cuda_peak_reserved_mib', 0.0):.1f} "
            f"cuda_free_end_mib={hardware_summary.get('cuda_free_end_mib', 0.0):.1f}",
            flush=True,
        )
        print(
            "[Bees PPO variability] timing "
            f"minibatch_p50={minibatch_distribution['p50']:.6f} "
            f"minibatch_p90={minibatch_distribution['p90']:.6f} "
            f"minibatch_max={minibatch_distribution['max']:.6f} "
            f"cuda_span_p50={cuda_span_distribution['p50']:.6f} "
            f"cuda_span_p90={cuda_span_distribution['p90']:.6f} "
            f"cuda_span_max={cuda_span_distribution['max']:.6f} "
            f"cuda_unattributed_p50={cuda_unattributed['p50']:.6f} "
            f"cuda_unattributed_p90={cuda_unattributed['p90']:.6f} "
            f"cuda_unattributed_max={cuda_unattributed['max']:.6f}",
            flush=True,
        )
        _poca_record_variability_history(
            update_seconds,
            workload_profile,
            hardware_summary,
        )
    else:
        print(
            "[Bees PPO timing] update end "
            f"minibatches={completed_minibatches}/{total_minibatches} "
            f"seconds={update_seconds:.6f} "
            f"cache_storage={device_cache['storage']} "
            f"source_buffer_fields_released={device_cache.get('source_fields_released', 0)} "
            "diagnostics=off",
            flush=True,
        )

    # The native optimizer subprocess reports its checkpoint only
    # AFTER update_policy() returns. Preserve small, device-free
    # execution evidence before resetting per-update counters.
    _POCA_TIMING_STATE.last_update_execution_metrics = {
        name: int(getattr(_POCA_TIMING_STATE, name, 0))
        for name in (
            "graph_warmups", "graph_captures", "graph_replays",
            "graph_skips", "graph_memory_skips", "graph_layout_skips",
            "graph_full_captures", "graph_full_replays",
            "graph_adam_captures", "graph_adam_replays")
    }
    _POCA_TIMING_STATE.last_update_execution_metrics.update({
        "completed_minibatches": int(completed_minibatches),
        "tensor_cache_fallback_reason": getattr(
            _POCA_UPDATE_CACHE_STATE, "cache_fallback_reason", None,
        ),
        # These are actual completed update observations, not guessed
        # GPU utilization or hypothetical speedup multipliers.
        "update_wall_seconds": float(update_seconds),
        "minibatches_per_wall_second": (
            float(completed_minibatches / update_seconds)
            if update_seconds > 0 else 0.0
        ),
        "cpu_prepare_workers": int(
            cpu_preparer.workers if cpu_preparer is not None and
            cpu_preparer.enabled else 0
        ),
        "cpu_prepare_affinity_cpus": int(
            cpu_preparer.effective_cpus if cpu_preparer is not None and
            cpu_preparer.enabled else 0
        ),
        "cpu_prepare_torch_threads": int(
            cpu_preparer.torch_threads if cpu_preparer is not None and
            cpu_preparer.enabled else 0
        ),
        "cpu_prepare_cpu_budget": int(
            cpu_preparer.cpu_budget if cpu_preparer is not None and
            cpu_preparer.enabled else 0
        ),
        "cpu_prepare_mode": (
            "full" if cpu_preparer is not None and cpu_preparer.enabled
            and cpu_preparer.full_minibatch else
            "group-only" if cpu_preparer is not None and
            cpu_preparer.enabled else "off"
        ),
        "tensor_cache_storage": str(device_cache.get("storage", "off")),
        "tensor_cache_bytes": int(device_cache.get("bytes", 0)),
        "source_buffer_fields_released": int(
            device_cache.get("source_fields_released", 0)
        ),
        "group_cache_storage": str(device_cache.get("group_storage", "off")),
        "group_cache_bytes": int(device_cache.get("group_bytes", 0)),
    })
    _POCA_TIMING_STATE.timing_totals = None
    _POCA_TIMING_STATE.timing_counts = None
    _POCA_TIMING_STATE.timing_samples = None
    _POCA_TIMING_STATE.cuda_events = None
    _POCA_TIMING_STATE.graph_warmups = 0
    _POCA_TIMING_STATE.graph_captures = 0
    _POCA_TIMING_STATE.graph_replays = 0
    _POCA_TIMING_STATE.graph_skips = 0
    _POCA_TIMING_STATE.parallel_streams = ()
    _POCA_TIMING_STATE.dedup_input_rows = 0
    _POCA_TIMING_STATE.dedup_unique_rows = 0

    if stats_reporter is not None:
        # Reduce each metric in its original dtype, then transfer all scalar
        # results on the same device together.
        device_stats = {}
        stat_values = {}
        for stat, stat_list in batch_update_stats.items():
            if stat_list and hasattr(stat_list[0], "detach"):
                import torch

                value = torch.stack([value.detach() for value in stat_list]).mean()
                device_stats.setdefault(value.device, []).append((stat, value))
            else:
                stat_values[stat] = np.mean(stat_list)
        for entries in device_stats.values():
            import torch

            values = torch.stack([value for _, value in entries]).cpu().tolist()
            stat_values.update((stat, float(value)) for (stat, _), value in zip(entries, values))
        for stat in batch_update_stats:
            stats_reporter.add_stat(stat, stat_values[stat])

    if self.optimizer.bc_module:
        update_stats = self.optimizer.bc_module.update()
        for stat, val in update_stats.items():
            self._stats_reporter.add_stat(stat, val)

    update_buffer.reset_agent()
    return True


def _set_dimension_mask(
    optimizer,
    batch,
    communication_activity=None,
):
    from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey

    if isinstance(batch, NativePocaBuffer):
        action_mask_key = NativePocaFieldKey.ACTION_MASK
        discrete_action_key = NativePocaFieldKey.DISCRETE_ACTION
    else:
        from mlagents.trainers.buffer import BufferKey

        action_mask_key = BufferKey.ACTION_MASK
        discrete_action_key = BufferKey.DISCRETE_ACTION
    if isinstance(batch, NativePocaBuffer):
        from bees_native_poca_optimizer import native_poca_tensor

        device = next(optimizer.policy.actor.parameters()).device
        tensorize = lambda field, dtype=None: native_poca_tensor(
            field, device=device, dtype=dtype,
        )
    else:
        from mlagents.trainers.torch_entities.utils import ModelUtils

        tensorize = ModelUtils.list_to_tensor
    action_masks = tensorize(batch[action_mask_key])
    movement_activity = _bees_movement_activity(
        optimizer.policy,
        batch,
    )
    if movement_activity is not None:
        movement_activity = action_masks.new_tensor(movement_activity)
    discrete_actions = tensorize(batch[discrete_action_key])
    if communication_activity is not None:
        communication_activity = action_masks.new_tensor(
            communication_activity
        )
    dimension_mask = _build_bees_policy_dimension_mask(
        optimizer.policy.behavior_spec.action_spec,
        action_masks,
        movement_activity=movement_activity,
        discrete_actions=discrete_actions,
        communication_activity=communication_activity,
    )
    _POLICY_DIMENSION_MASK_STATE.mask = dimension_mask
    return action_masks


def profiled_poca_update(self, batch, num_sequences, *, collect_stats=True):
    """Execute the POCA minibatch losses and optimizer step."""

    from bees_native_poca_buffer import (
        NativePocaBuffer, NativePocaRewardKeyPrefix,
    )

    native_buffer = isinstance(batch, NativePocaBuffer)
    if native_buffer:
        import torch

        from bees_native_poca_buffer import NativePocaFieldKey as FieldKey
        from bees_native_poca_optimizer import (
            native_poca_policy_loss,
            native_poca_tensor,
            native_poca_value_loss,
            native_poca_weighted_mean,
        )

        action_mask_key = FieldKey.ACTION_MASK
        memory_key = FieldKey.MEMORY
        critic_memory_key = FieldKey.CRITIC_MEMORY
        baseline_memory_key = FieldKey.BASELINE_MEMORY
        loss_mask_key = FieldKey.MASKS
        advantages_key = FieldKey.ADVANTAGES
        value_prefix = NativePocaRewardKeyPrefix.VALUE_ESTIMATES
        returns_prefix = NativePocaRewardKeyPrefix.RETURNS
        baselines_prefix = NativePocaRewardKeyPrefix.BASELINES
        tensor_device = next(self.policy.actor.parameters()).device
        tensorize = lambda field, dtype=None: native_poca_tensor(
            field, device=tensor_device, dtype=dtype,
        )
    else:
        import torch
        from mlagents.trainers.torch_entities.utils import ModelUtils
        from mlagents.trainers.buffer import BufferKey, RewardSignalUtil

        from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil

        action_mask_key = BufferKey.ACTION_MASK
        memory_key = BufferKey.MEMORY
        critic_memory_key = BufferKey.CRITIC_MEMORY
        baseline_memory_key = BufferKey.BASELINE_MEMORY
        loss_mask_key = BufferKey.MASKS
        advantages_key = BufferKey.ADVANTAGES
        tensorize = ModelUtils.list_to_tensor

    def value_loss(values, old_values, returns, epsilon, loss_masks):
        if not native_buffer:
            return ModelUtils.trust_region_value_loss(
                values, old_values, returns, epsilon, loss_masks,
            )
        loss, denominator = native_poca_value_loss(
            values,
            old_values,
            returns,
            epsilon,
            loss_masks,
            sample_weights=getattr(
                _POLICY_DIMENSION_MASK_STATE, "sample_weights", None,
            ),
        )
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = denominator
        return loss

    cached = getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None)

    started = time.perf_counter()
    decay_lr = self.decay_learning_rate.get_value(self.policy.get_current_step())
    decay_eps = self.decay_epsilon.get_value(self.policy.get_current_step())
    decay_bet = self.decay_beta.get_value(self.policy.get_current_step())
    _poca_record_timing("decay", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        returns = {}
        old_values = {}
        old_baseline_values = {}
        for name in self.reward_signals:
            if native_buffer:
                value_key = (value_prefix, name)
                returns_key = (returns_prefix, name)
                baseline_key = (baselines_prefix, name)
            else:
                value_key = RewardSignalUtil.value_estimates_key(name)
                returns_key = RewardSignalUtil.returns_key(name)
                baseline_key = RewardSignalUtil.baseline_estimates_key(name)
            old_values[name] = tensorize(batch[value_key])
            returns[name] = tensorize(batch[returns_key])
            old_baseline_values[name] = tensorize(batch[baseline_key])
    else:
        returns = cached["returns"]
        old_values = cached["old_values"]
        old_baseline_values = cached["old_baselines"]
    _poca_record_timing("reward_tensors", time.perf_counter() - started)

    started = time.perf_counter()
    n_obs = len(self.policy.behavior_spec.observation_specs)
    if cached is None:
        current_obs = (
            batch.observation_fields(n_obs) if native_buffer else
            ObsUtil.from_buffer(batch, n_obs)
        )
        current_obs = [tensorize(obs) for obs in current_obs]
    else:
        current_obs = cached["current_obs"]
    _poca_record_timing("current_obs", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        groupmate_obs = (
            batch.group_observation_batches(n_obs) if native_buffer else
            GroupObsUtil.from_buffer(batch, n_obs)
        )
    else:
        groupmate_obs = cached["groupmate_obs"]
    _poca_record_timing("group_obs_padding", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        groupmate_obs = [
            [tensorize(obs) for obs in _groupmate_obs]
            for _groupmate_obs in groupmate_obs
        ]
    _poca_record_timing("group_obs_tensors", time.perf_counter() - started)

    started = time.perf_counter()
    act_masks = (
        tensorize(batch[action_mask_key])
        if cached is None
        else cached["action_masks"]
    )
    _poca_record_timing("action_masks", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        if native_buffer:
            from bees_native_poca_optimizer import (
                native_poca_action_from_buffer,
            )

            actions = native_poca_action_from_buffer(batch, device=tensor_device)
        else:
            from mlagents.trainers.torch_entities.agent_action import AgentAction

            actions = AgentAction.from_buffer(batch)
    else:
        actions = cached["actions"]
    _poca_record_timing("current_actions", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        if native_buffer:
            from bees_native_poca_optimizer import (
                native_poca_group_actions_from_buffer,
            )

            groupmate_actions = native_poca_group_actions_from_buffer(batch, device=tensor_device)
        else:
            from mlagents.trainers.torch_entities.agent_action import AgentAction

            groupmate_actions = AgentAction.group_from_buffer(batch)
    else:
        groupmate_actions = cached["groupmate_actions"]
    _poca_record_timing("group_actions", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        memories = [
            tensorize(batch[memory_key][i])
            for i in range(
                0,
                len(batch[memory_key]),
                self.policy.sequence_length,
            )
        ]
        if len(memories) > 0:
            memories = torch.stack(memories).unsqueeze(0)
        value_memories = [
            tensorize(batch[critic_memory_key][i])
            for i in range(
                0,
                len(batch[critic_memory_key]),
                self.policy.sequence_length,
            )
        ]
        baseline_memories = [
            tensorize(batch[baseline_memory_key][i])
            for i in range(
                0,
                len(batch[baseline_memory_key]),
                self.policy.sequence_length,
            )
        ]
        if len(value_memories) > 0:
            value_memories = torch.stack(value_memories).unsqueeze(0)
            baseline_memories = torch.stack(baseline_memories).unsqueeze(0)
    else:
        memories = []
        value_memories = []
        baseline_memories = []
    _poca_record_timing("memories", time.perf_counter() - started)

    started = time.perf_counter()
    if cached is None:
        if native_buffer:
            from bees_native_poca_optimizer import (
                native_poca_log_probs_from_buffer,
            )

            old_log_probs = native_poca_log_probs_from_buffer(batch, device=tensor_device).flatten()
        else:
            from mlagents.trainers.torch_entities.action_log_probs import (
                ActionLogProbs,
            )

            old_log_probs = ActionLogProbs.from_buffer(batch).flatten()
        loss_masks = tensorize(
            batch[loss_mask_key], dtype=torch.bool,
        )
        advantages = tensorize(batch[advantages_key])
    else:
        old_log_probs = cached["old_log_probs"]
        loss_masks = cached["loss_masks"]
        advantages = cached["advantages"]
    _poca_record_timing(
        "old_probs_masks",
        time.perf_counter() - started,
    )

    started = time.perf_counter()
    if native_buffer:
        for parameter_group in self.optimizer.param_groups:
            parameter_group["lr"] = decay_lr
    else:
        ModelUtils.update_learning_rate(self.optimizer, decay_lr)
    _poca_record_timing(
        "learning_rate",
        time.perf_counter() - started,
    )

    if (
        native_poca_distributed_context()[1] == 1
        and not getattr(self, "_bees_factorized_poca", False)
        and cached is not None
        and not memories
        and not value_memories
        and not baseline_memories
    ):
        graph_update = _poca_full_cuda_graph_update(
            self,
            cached=cached,
            current_obs=current_obs,
            groupmate_obs=groupmate_obs,
            actions=actions,
            groupmate_actions=groupmate_actions,
            act_masks=act_masks,
            returns=returns,
            old_values=old_values,
            old_baseline_values=old_baseline_values,
            old_log_probs=old_log_probs,
            loss_masks=loss_masks,
            advantages=advantages,
            decay_lr=decay_lr,
            decay_eps=decay_eps,
            decay_bet=decay_bet,
        )
        if graph_update is not None:
            _POCA_TIMING_STATE.parallel_streams = ()
            return graph_update

    parallel_forward = _poca_parallel_forward(
        self,
        current_obs,
        actions,
        act_masks,
        groupmate_obs,
        groupmate_actions,
        memories,
        value_memories,
        baseline_memories,
        cached,
    )
    if parallel_forward is None:
        log_probs = None
        entropy = None
        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("actor_get_stats")
        nvtx = _poca_nsight_begin("Bees:actor_forward")
        try:
            run_out = self.policy.actor.get_stats(
                current_obs,
                actions,
                masks=act_masks,
                memories=memories,
                sequence_length=self.policy.sequence_length,
            )
        finally:
            _poca_nsight_end(nvtx)
        _poca_cuda_timing_end(cuda_timing)
        log_probs = run_out["log_probs"]
        entropy = run_out["entropy"]
        _poca_record_timing(
            "actor_get_stats",
            time.perf_counter() - started,
        )

        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("critic_pass")
        all_obs = [current_obs] + groupmate_obs
        nvtx = _poca_nsight_begin("Bees:critic_forward")
        try:
            values, _ = self.critic.critic_pass(
                all_obs,
                memories=value_memories,
                sequence_length=self.policy.sequence_length,
            )
        finally:
            _poca_nsight_end(nvtx)
        _poca_cuda_timing_end(cuda_timing)
        _poca_record_timing("critic_pass", time.perf_counter() - started)

        started = time.perf_counter()
        cuda_timing = _poca_cuda_timing_begin("baseline")
        nvtx = _poca_nsight_begin("Bees:critic_baseline")
        try:
            baselines, _ = self.critic.baseline(
                current_obs,
                (groupmate_obs, groupmate_actions),
                memories=baseline_memories,
                sequence_length=self.policy.sequence_length,
            )
        finally:
            _poca_nsight_end(nvtx)
        _poca_cuda_timing_end(cuda_timing)
        _poca_record_timing("baseline", time.perf_counter() - started)
    else:
        log_probs, entropy, values, baselines = parallel_forward

    if log_probs is not None:
        log_probs = log_probs.flatten()

    started = time.perf_counter()
    distributed_update = native_poca_distributed_context()[1] > 1
    if distributed_update:
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
    baseline_loss = value_loss(
        baselines,
        old_baseline_values,
        returns,
        decay_eps,
        loss_masks,
    )
    baseline_denominator = getattr(
        _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
    ) if distributed_update else None
    if distributed_update:
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
    value_loss_value = value_loss(
        values,
        old_values,
        returns,
        decay_eps,
        loss_masks,
    )
    value_denominator = getattr(
        _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
    ) if distributed_update else None
    if distributed_update:
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
    if native_buffer:
        dimension_mask = getattr(
            _POLICY_DIMENSION_MASK_STATE, "mask", None,
        )
        sample_weights = getattr(
            _POLICY_DIMENSION_MASK_STATE, "sample_weights", None,
        )
        policy_loss, policy_denominator = native_poca_policy_loss(
            advantages,
            log_probs,
            old_log_probs,
            loss_masks,
            decay_eps,
            dimension_mask=dimension_mask,
            sample_weights=sample_weights,
        )
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = (
            policy_denominator
        )
    else:
        policy_loss = ModelUtils.trust_region_policy_loss(
            advantages,
            log_probs,
            old_log_probs,
            loss_masks,
            decay_eps,
        )
    policy_denominator = getattr(
        _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
    ) if distributed_update else None
    if distributed_update:
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = None
    if native_buffer:
        entropy_mean, entropy_denominator = native_poca_weighted_mean(
            entropy,
            loss_masks,
            sample_weights=getattr(
                _POLICY_DIMENSION_MASK_STATE, "sample_weights", None,
            ),
        )
        _POLICY_DIMENSION_MASK_STATE.last_loss_denominator = (
            entropy_denominator
        )
    else:
        entropy_mean = ModelUtils.masked_mean(entropy, loss_masks)
    entropy_denominator = getattr(
        _POLICY_DIMENSION_MASK_STATE, "last_loss_denominator", None,
    ) if distributed_update else None
    if distributed_update:
        denominators = [baseline_denominator, value_denominator]
        denominators.extend([policy_denominator, entropy_denominator])
        factors = (
            native_poca_global_loss_scales(self, denominators)
        )
        baseline_loss = baseline_loss * factors[0]
        value_loss_value = value_loss_value * factors[1]
        policy_loss = policy_loss * factors[2]
        entropy_mean = entropy_mean * factors[3]
    loss = (
        policy_loss
        + 0.5 * (value_loss_value + 0.5 * baseline_loss)
        - decay_bet * entropy_mean
    )
    _poca_record_timing("losses", time.perf_counter() - started)

    graph_eligible = bool(
        native_poca_distributed_context()[1] == 1
        and not getattr(self, "_bees_factorized_poca", False)
        and _poca_cuda_graph_minibatch_eligible(cached)
    )
    # Recompute participation for every eager minibatch. Reusing live
    # grad buffers here would turn formerly inactive parameters into
    # zero-gradient Adam updates when the computation graph changes.
    started = time.perf_counter()
    self.optimizer.zero_grad(set_to_none=True)
    _poca_record_timing("zero_grad", time.perf_counter() - started)

    started = time.perf_counter()
    cuda_timing = _poca_cuda_timing_begin("backward")
    nvtx = _poca_nsight_begin("Bees:backward")
    try:
        loss.backward()
    finally:
        _poca_nsight_end(nvtx)
    _poca_cuda_timing_end(cuda_timing)
    parallel_streams = getattr(_POCA_TIMING_STATE, "parallel_streams", ())
    if parallel_streams:
        join_started = time.perf_counter()
        current_stream = torch.cuda.current_stream()
        for stream in parallel_streams:
            current_stream.wait_stream(stream)
        _poca_record_timing(
            "backward_stream_join",
            time.perf_counter() - join_started,
        )
    _poca_record_timing("backward", time.perf_counter() - started)

    # Synchronous data-parallel MA-POCA: the shared actor and critic
    # backpropagate on each GPU's exclusive minibatch shard, then every
    # rank receives the same mean gradient before advancing Adam.
    native_poca_average_gradients(self)

    started = time.perf_counter()
    cuda_timing = _poca_cuda_timing_begin("optimizer_step")
    nvtx = _poca_nsight_begin("Bees:optimizer_step")
    try:
        _poca_optimizer_step(
            self.optimizer,
            graph_eligible=graph_eligible,
        )
    finally:
        _poca_nsight_end(nvtx)
    _poca_cuda_timing_end(cuda_timing)
    _poca_record_timing("optimizer_step", time.perf_counter() - started)
    _POCA_TIMING_STATE.parallel_streams = ()

    if not collect_stats:
        return {}
    started = time.perf_counter()
    # These values are only reported after the PPO update. Keep the
    # detached scalars on-device so metric collection cannot synchronize
    # once per minibatch.
    policy_stat = torch.abs(policy_loss).detach()
    value_stat = value_loss_value.detach()
    baseline_stat = baseline_loss.detach()
    update_stats = {
        "Losses/Value Loss": value_stat,
        "Losses/Baseline Loss": baseline_stat,
        "Policy/Learning Rate": decay_lr,
        "Policy/Epsilon": decay_eps,
        "Policy/Beta": decay_bet,
    }
    update_stats["Losses/Policy Loss"] = policy_stat
    _poca_record_timing("stats", time.perf_counter() - started)
    return update_stats


def masked_poca_update(self, batch, num_sequences, *, collect_stats=True):
    execution_options = poca_learner_optimization_options()
    prepare_started = time.perf_counter()
    tensor_cache = getattr(_POCA_UPDATE_CACHE_STATE, "cache", None)
    indices = getattr(_POCA_UPDATE_CACHE_STATE, "indices", None)
    cached = getattr(_POCA_UPDATE_CACHE_STATE, "minibatch", None)

    if cached is None and tensor_cache is not None and indices is not None:
        transfer_started = time.perf_counter()
        cached = _select_poca_update_tensor_cache(
            tensor_cache,
            indices,
        )
        _POCA_UPDATE_CACHE_STATE.minibatch = cached
        _poca_record_timing(
            "cache_transfer",
            time.perf_counter() - transfer_started,
        )

    if cached is not None:
        groupmate_counts = cached["groupmate_counts"]
        communication_activity = _poca_communication_activity(
            groupmate_counts
        )
        action_masks = cached["action_masks"]
        communication_tensor = (
            None
            if communication_activity is None
            else action_masks.new_tensor(communication_activity)
        )
        dimension_mask = _build_bees_policy_dimension_mask(
            self.policy.behavior_spec.action_spec,
            action_masks,
            movement_activity=cached["movement_activity"],
            discrete_actions=cached["discrete_actions"],
            communication_activity=communication_tensor,
        )
        _POLICY_DIMENSION_MASK_STATE.mask = dimension_mask

        _POLICY_DIMENSION_MASK_STATE.sample_weights = None
        slot_limits = cached["slot_limits"]
    else:
        from bees_native_poca_buffer import NativePocaBuffer, NativePocaFieldKey

        if isinstance(batch, NativePocaBuffer):
            loss_mask_key = NativePocaFieldKey.MASKS
        else:
            from mlagents.trainers.buffer import BufferKey

            loss_mask_key = BufferKey.MASKS
        batch_size = len(batch[loss_mask_key])
        groupmate_counts = _poca_groupmate_counts(
            self.policy,
            batch,
            batch_size,
        )
        communication_activity = _poca_communication_activity(
            groupmate_counts,
        )
        action_masks = _set_dimension_mask(
            self,
            batch,
            communication_activity=communication_activity,
        )
        _POLICY_DIMENSION_MASK_STATE.sample_weights = None
        slot_limits = _structured_training_slot_limits(
            self.policy,
            batch,
        )

    _POCA_GROUP_BATCH_STATE.valid_rows = (
        _poca_groupmate_valid_row_indices(groupmate_counts)
    )
    _POCA_GROUP_BATCH_STATE.encoded_cache = {}
    _POCA_GROUP_BATCH_STATE.dedup_plan = (
        cached.get("observation_dedup")
        if (
            cached is not None
            and execution_options.stream_shards == 1
            and not execution_options.critic_baseline_overlap
        )
        else None
    )

    from bees_native_structure import (
        reset_training_faction_rows,
        reset_training_packed_entity_plan,
        reset_training_slot_limits,
        set_training_faction_rows,
        set_training_packed_entity_plan,
        set_training_slot_limits,
    )
    slot_token = set_training_slot_limits(slot_limits)
    faction_token = set_training_faction_rows(
        None if cached is None else cached["faction_rows"]
    )
    packed_entity_token = set_training_packed_entity_plan(
        None
        if cached is None
        else cached.get("packed_entity_plan")
    )
    _poca_record_timing(
        "prepare",
        time.perf_counter() - prepare_started,
    )
    optimizer_started = time.perf_counter()
    cuda_timing = _poca_cuda_timing_begin("optimizer_total")

    try:
        return profiled_poca_update(
            self, batch, num_sequences, collect_stats=collect_stats,
        )
    finally:
        _poca_cuda_timing_end(cuda_timing)
        _poca_record_timing(
            "optimizer_total",
            time.perf_counter() - optimizer_started,
        )
        reset_training_packed_entity_plan(
            packed_entity_token
        )
        reset_training_faction_rows(faction_token)
        reset_training_slot_limits(slot_token)
        _POLICY_DIMENSION_MASK_STATE.mask = None
        _POLICY_DIMENSION_MASK_STATE.sample_weights = None
        _POCA_GROUP_BATCH_STATE.valid_rows = None
        _POCA_GROUP_BATCH_STATE.encoded_cache = None
        _POCA_GROUP_BATCH_STATE.dedup_plan = None
        _POCA_GROUP_BATCH_STATE.graph_plan = None
        _POCA_UPDATE_CACHE_STATE.minibatch = None
