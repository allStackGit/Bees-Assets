"""Batched inference of pinned TinyBrains ONNX submissions on an isolated ROCm GPU.

This is an explicitly selected local strength-evaluation backend, not a ladder
referee. The native referee remains the comparison authority and timing gate.
"""
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from pathlib import Path

import numpy as np

from experiment_hub_tinybrains_rocm_verify import verify_runtime_device

MAX_MATCHES = 8
MAX_BATCH_PIXELS = 65536


def manifest_encoder(manifest):
    from ants_mapoca.encoding import Encoder
    from tb_baselines.planes import PLANES

    description = manifest.get("description", "")
    prefix = "Colony policy; feature planes: "
    if description.startswith(prefix):
        features = description[len(prefix):].split(";", 1)[0].split(",")
    else:
        features = [plane.name for plane in PLANES]
    memory = any(item.get("name") == "memory_in" for item in manifest["inputs"])
    encoder = Encoder(features, memory=memory)
    expected = encoder.manifest()
    # Compare the actual adapters and output contracts, not a model label.
    # Baseline metadata (name, version, description) need not match MAPOCA.
    if (manifest["inputs"] != expected["inputs"] or
            manifest["outputs"] != expected["outputs"] or "result" in manifest):
        raise ValueError("GPU evaluation does not support this exact manifest adapter.")
    return encoder


class Policy:
    def __init__(self, model, work):
        import onnx
        import onnxruntime as ort
        from onnx2torch import convert
        import torch

        self.torch = torch
        self.encoder = manifest_encoder(json.loads(
            (model.parent / "manifest.json").read_text(encoding="utf-8")))
        # Fold constant casts in FP16-initializer exports without changing
        # the submitted model or applying provider-specific fused operations.
        options = ort.SessionOptions()
        options.intra_op_num_threads = options.inter_op_num_threads = 1
        options.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_BASIC
        options.optimized_model_filepath = str(work)
        self.reference = ort.InferenceSession(str(model), options,
                                               providers=["CPUExecutionProvider"])
        graph = onnx.load(str(work))
        self.input_names = [item.name for item in self.reference.get_inputs()]
        self.output_names = [item.name for item in self.reference.get_outputs()]
        self.module = convert(graph).eval().requires_grad_(False).to("cuda:0")
        self.memory_dtype = np.uint8 if self.encoder.memory else None
        self.qualified_shapes = set()

    def inputs(self, obs, memory):
        view = dict(obs)
        if memory is not None:
            view["memory"] = memory
        return self.encoder.inputs(view)

    def forward(self, entries):
        from ants_mapoca.opponents import greedy_onnx_orders
        torch = self.torch
        inputs = [self.inputs(obs, memory) for obs, memory in entries]
        tensors = [torch.from_numpy(np.concatenate([row[name] for row in inputs]))
                   .to("cuda:0") for name in self.input_names]
        with torch.inference_mode():
            outputs = self.module(*tensors)
            if isinstance(outputs, torch.Tensor):
                outputs = (outputs,)
            if len(outputs) != len(self.output_names):
                raise ValueError("GPU ONNX output count differs from the original graph.")
            values = dict(zip(self.output_names, outputs))
            logits = values["policy"]
            mines = [obs["mine"] for obs, _ in entries]
            # Only transfer chosen moves rather than the full dense policy.
            from ants_mapoca.encoding import gather_batch, MOVES
            if tuple(logits.shape) != (len(entries), 5, *entries[0][0]["size"]):
                raise ValueError("GPU policy output shape differs from the manifest.")
            if not bool(torch.isfinite(logits).all().item()):
                raise ValueError("GPU policy contains non-finite scores.")
            chosen, counts = gather_batch(logits, mines)
            decisions = chosen.argmax(dim=-1).cpu().tolist()
            orders, offset = [], 0
            for count in counts:
                orders.append("".join(MOVES[i] for i in decisions[offset:offset + count]))
                offset += count
            memories = (values["memory"].cpu().numpy() if self.encoder.memory else None)
            if memories is not None and (memories.dtype != self.memory_dtype or
                    memories.shape != (len(entries), 1, *entries[0][0]["size"])):
                raise ValueError("GPU memory output differs from the manifest.")
        # A new board shape and batch width must agree with the original
        # ONNX model on real live observations before its actions are used.
        key = (tuple(entries[0][0]["size"]), len(entries))
        if key not in self.qualified_shapes:
            for index, row in enumerate(inputs):
                expected = dict(zip(self.output_names,
                                    self.reference.run(self.output_names, row)))
                reference_order = greedy_onnx_orders(expected["policy"], [mines[index]])[0]
                if orders[index] != reference_order or (memories is not None and
                        not np.array_equal(memories[index:index + 1], expected["memory"])):
                    raise ValueError("GPU batch disagrees with pinned ONNX actions or memory.")
            self.qualified_shapes.add(key)
        return [(order, None if memories is None else memories[i:i + 1].copy())
                for i, order in enumerate(orders)]


def result_for(job, ended):
    _, _, board, seed, seats, seat, roster = job
    ranks, scores = ended.ranks, ended.scores
    if (ended.seed != seed or ended.map_id != board or ended.seat_count != seats or
            len(ranks) != seats or len(scores) != seats or
            any(type(rank) is not int for rank in ranks)):
        raise ValueError("GPU evaluation finished a different map, seed or roster.")
    best = min(ranks)
    outcome = ("win" if ranks[seat] == best and ranks.count(best) == 1
               else "draw" if ranks[seat] == best else "loss")
    labels = [item["label"] for item in job[1]["rows"][0]["seats"]]
    opponents = [name for i, name in enumerate(labels) if i != seat]
    return {"map": board, "seed": seed, "player_count": seats,
            "candidate_seat": seat, "placement": 1 + sum(rank < ranks[seat] for rank in ranks),
            "opponent": "mixed" if roster else opponents[0],
            "opponent_roster": opponents, "outcome": outcome, "ranks": ranks,
            "scores": scores, "turns": ended.turns}


def run_gpu(jobs, work, pci, referee, *, on_progress=None):
    """Evaluate all pinned jobs, qualifying representative complete matches.

    A failed GPU comparison rejects the entire sweep. The caller never
    publishes partial scores or silently substitutes a different backend.
    """
    import torch
    from ants_mapoca.env import Engine
    from ants_mapoca.runtime import ENGINE

    verify_runtime_device(pci)
    torch.backends.cuda.matmul.allow_tf32 = False
    torch.backends.cudnn.allow_tf32 = False
    policies = {}
    for job in jobs:
        for seat in job[1]["rows"][0]["seats"]:
            model = Path(seat["weights"])
            if model not in policies:
                policies[model] = Policy(model, work / f"gpu-model-{len(policies)}.onnx")
    # Cover every pinned model and seat-count category with an actual
    # complete native-referee match, rather than trusting tensor parity alone.
    remaining = {("model", str(model)) for model in policies}
    remaining.update(("seats", job[4]) for job in jobs)
    qualification = set()
    for i, job in enumerate(jobs):
        coverage = {("model", seat["weights"]) for seat in job[1]["rows"][0]["seats"]}
        coverage.add(("seats", job[4]))
        if coverage & remaining:
            qualification.add(i)
            remaining -= coverage
    if remaining:
        raise ValueError("GPU qualification does not cover all suite policies.")
    completed = {}
    with ThreadPoolExecutor(max_workers=2) as pool:
        for start in range(0, len(jobs), MAX_MATCHES):
            batch = jobs[start:start + MAX_MATCHES]
            with ExitStack() as stack:
                active = {}
                for offset, job in enumerate(batch):
                    index = start + offset
                    row = job[1]["rows"][0]
                    engine = stack.enter_context(Engine(waves=1, matches_per_wave=1,
                        seed=row["seed"], maps=[row["map"]],
                        max_turns=job[1]["vars"]["max_turns"], rayon_threads=1))
                    if engine.engine_digest != ENGINE:
                        raise ValueError("GPU evaluation engine differs from the pinned cartridge.")
                    active[index] = (job, engine, pool.submit(engine.reset))
                states = {i: future.result() for i, (_, _, future) in active.items()}
                memories, initial_eps, tapes = {}, {}, {}
                for i, state in states.items():
                    eps = {seat.ep for seat in state.seats}
                    if len(eps) != 1 or len(state.seats) != active[i][0][4]:
                        raise ValueError("GPU evaluation received an unexpected initial roster.")
                    initial_eps[i] = eps.pop()
                    if i in qualification:
                        tapes[i] = []
                while active:
                    by_model_shape = {}
                    orders = {i: [None] * len(states[i].seats) for i in active}
                    for i, (job, _, _) in active.items():
                        seats = job[1]["rows"][0]["seats"]
                        for position, seat in enumerate(states[i].seats):
                            if seat.ep != initial_eps[i] or not 0 <= seat.seat < len(seats):
                                raise ValueError("GPU match episode or seat changed unexpectedly.")
                            key = (i, seat.seat)
                            if not seat.obs["mine"]:
                                orders[i][position] = ""
                                continue
                            model = Path(seats[seat.seat]["weights"])
                            group = (model, tuple(seat.obs["size"]))
                            by_model_shape.setdefault(group, []).append(
                                (i, position, key, seat.obs, memories.get(key)))
                    for (model, shape), rows in by_model_shape.items():
                        width = max(1, min(16, MAX_BATCH_PIXELS // (shape[0] * shape[1])))
                        for at in range(0, len(rows), width):
                            chunk = rows[at:at + width]
                            output = policies[model].forward([(row[3], row[4]) for row in chunk])
                            for (i, position, key, _, _), (action, memory) in zip(chunk, output):
                                orders[i][position] = action
                                if memory is not None:
                                    memories[key] = memory
                    for i, row in orders.items():
                        if any(action is None for action in row):
                            raise ValueError("GPU evaluation omitted an active seat.")
                        if i in tapes:
                            seats = active[i][0][4]
                            turn = [""] * seats
                            for seat, action in zip(states[i].seats, row):
                                turn[seat.seat] = action
                            tapes[i].append(turn)
                    futures = {i: pool.submit(engine.step, orders[i])
                               for i, (_, engine, _) in active.items()}
                    for i, future in futures.items():
                        state = future.result()
                        ended = [item for item in state.ended if item.ep == initial_eps[i]]
                        if ended:
                            if len(ended) != 1:
                                raise ValueError("GPU evaluation received duplicate terminal outcomes.")
                            job, engine, _ = active.pop(i)
                            result = result_for(job, ended[0])
                            if i in qualification:
                                expected, reference_tape = referee(job, include_actions=True)
                                if result != expected or tapes[i] != reference_tape:
                                    raise ValueError("GPU evaluation disagrees with the native referee: "
                                                     + job[0])
                            completed[i] = result
                            if on_progress is not None:
                                on_progress(len(completed))
                            engine.close()
                            states.pop(i)
                        else:
                            if not state.seats or len(tapes.get(i, ())) > active[i][0][1]["vars"]["max_turns"]:
                                raise ValueError("GPU evaluation did not terminate as scheduled.")
                            states[i] = state
    return [completed[i] for i in range(len(jobs))]
