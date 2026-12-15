"""Measure a model on fixed source Levels without updating policy weights.

The native gameplay runner, policy process, and durable evaluation sink own
simulation and outcome attribution. This wrapper only pins inputs, selects
independent authored scenarios, and publishes a verified completion receipt.
"""

import argparse
from collections import Counter
import json
import math
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import uuid

if __name__ == "__main__":
    sys.dont_write_bytecode = True
    os.environ["PYTHONDONTWRITEBYTECODE"] = "1"

from native_device_config import TORCH_DEVICE_CHOICES
from native_windows_rollout_job import (
    bind_linux_session_parent, owned_process_signals, run_owned_native_process,
)
from native_mission_contract import level_has_goal, verified_policy_observations
from native_training_artifacts import (file_sha256, check_learner, sync_directory, atomic_json,
                                       native_input_dependencies,
                                       check_native_input_dependencies,
                                       native_headless_environment,
                                       native_cargo_release_args,
                                       native_manifest_model_dependencies)


def resolved(base, path):
    path = Path(path)
    return str((base / path).resolve())


def setup_config(source_path, manifest, output, physics_workers=None):
    source = json.loads(source_path.read_text(encoding="utf-8"))
    if not isinstance(source, dict) or not isinstance(source.get("run_id"), str) or not source["run_id"].strip():
        raise ValueError("evaluation run configuration requires a source run ID")
    if (source.get("hivemind") is not None or source.get("model_updates") or
            source.get("recover_notifications") or source.get("recover_outcome_journals") or
            "rollout_bundles" in source or
            any(key in source for key in ("rollout_worlds", "rollout_world_start", "rollout_workers"))):
        raise ValueError("evaluation must use explicit, unrecovered model-only Levels")
    episodes = source.get("episodes_per_world", 1)
    levels = source.get("levels")
    if type(episodes) is not int or not 1 <= episodes <= 10000 or not isinstance(levels, list) or not levels:
        raise ValueError("evaluation requires Levels and a positive episode count")
    for level in levels:
        if not isinstance(level, dict) or not isinstance(level.get("scene"), str):
            raise ValueError("evaluation Level requires an authored scene")
        is_single = type(level.get("seed")) is int and level.get("episode_seeds") is None
        is_series = level.get("seed") is None and isinstance(level.get("episode_seeds"), list)
        if not (is_single or is_series):
            raise ValueError("holdout Level must have an explicit seed or complete episode seed plan")
        seeds = [level["seed"]] if is_single else level["episode_seeds"]
        if ((is_series and len(seeds) != episodes) or any(
                type(seed) is not int or not 0 <= seed < (1 << 64) for seed in seeds)):
            raise ValueError("holdout seeds must be valid unsigned 64-bit integers")
        level["scene"] = resolved(source_path.parent, level["scene"])
    # Native-authored gameplay and MA-POCA Levels share the same Stage asset
    # contract. A holdout may use an embedded, authoritative native_stage or
    # the two legacy exported Stage files, but never a mixture. Preserve the
    # embedded collision matrix/palette unchanged when updating model weights.
    native_stage = source.get("native_stage")
    if native_stage is not None:
        if (not isinstance(native_stage, dict) or
                source.get("collision_matrix") is not None or
                source.get("stage_palette") is not None):
            raise ValueError("holdout native_stage cannot mix legacy Stage asset paths")
    else:
        for key in ("collision_matrix", "stage_palette"):
            if not isinstance(source.get(key), str) or not source[key]:
                raise ValueError(f"evaluation requires {key} or native_stage")
            source[key] = resolved(source_path.parent, source[key])
    if not isinstance(source.get("policy_worker"), str) or not source["policy_worker"]:
        raise ValueError("evaluation requires policy_worker")
    source["policy_worker"] = resolved(source_path.parent, source["policy_worker"])
    python = source.get("python")
    if not isinstance(python, str) or not python:
        raise ValueError("evaluation requires native policy Python")
    if Path(python).is_absolute() or len(Path(python).parts) > 1:
        # Resolve the location relative to this authored run, but preserve
        # a virtual-environment Python symlink's launch path.
        source["python"] = os.path.abspath(source_path.parent / python)
    source["run_id"] = f"{source['run_id']}-holdout-{uuid.uuid4().hex}"
    source["model_manifest"] = str(manifest)
    if physics_workers is not None:
        if type(physics_workers) is not int or not 1 <= physics_workers <= 128:
            raise ValueError("holdout CPU physics workers must be within 1..128")
        source["physics_workers"] = physics_workers
    source["policy_capture"] = None
    source["model_updates"] = []
    # Holdouts are fresh, completed episodes. Inheriting an interactive
    # source's checkpoint path would add gameplay persistence costs and
    # could attach evaluation to another live World.
    source["host_recovery_checkpoint"] = None
    source["connection_checkpoint"] = str(output / "connection-checkpoint.json")
    source["notifications"] = str(output / "events.jsonl")
    source["rollout_summary"] = str(output / "rollout-summary.json")
    return source, len(levels) * episodes


def assign_candidate_to_physical_side(config, candidate_slot, reference_slot,
                                      learner_side, manifest):
    """Run the same *physical* source matchup with policy roles swapped.

    In native policy episodes, team 0 always means source Bee side and
    team 1 means source Human side. The model manifest owns the actual
    immutable weights; only the Run's existing team-to-slot routing may
    change. Never invert scene combat physics, original faction IDs,
    reward structures, squads, or rollout seeds.
    """
    if (type(candidate_slot) is not int or type(reference_slot) is not int or
            not 0 <= candidate_slot < (1 << 32) or
            not 0 <= reference_slot < (1 << 32) or
            candidate_slot == reference_slot or learner_side not in (1, 2)):
        raise ValueError("side-swapped native evaluation needs distinct uint32 model slots")
    loaded = json.loads(manifest.read_text(encoding="utf-8"))
    models = loaded.get("models") if isinstance(loaded, dict) else None
    if not isinstance(models, list) or not models:
        raise ValueError("native side-swapped evaluation requires a signed model manifest")
    available = {item.get("slot") for item in models if isinstance(item, dict)}
    if candidate_slot not in available or reference_slot not in available:
        raise ValueError("candidate and reference weights must both exist in the pinned manifest")
    assignments = []
    for level in config["levels"]:
        slots = level.get("model_slots")
        if (not isinstance(slots, dict) or set(slots) != {"0", "1"} or
                {slots["0"], slots["1"]} != {candidate_slot, reference_slot}):
            raise ValueError("side-swapped holdout requires two original source policy team slots")
        scene = json.loads(Path(level["scene"]).read_text(encoding="utf-8"))
        policy = scene.get("policy_episode") if isinstance(scene, dict) else None
        bee_side = scene.get("bee_side") if isinstance(scene, dict) else None
        human_side = scene.get("human_side") if isinstance(scene, dict) else None
        if (not isinstance(policy, dict) or
                scene.get("has_policy_episode") is not True or
                {bee_side, human_side} != {1, 2} or
                policy.get("bee_side") != bee_side or
                policy.get("human_side") != human_side):
            raise ValueError("side-swapped evaluation requires original two-team native policy scenes")
        candidate_team = "0" if learner_side == bee_side else "1"
        level["model_slots"] = {
            "0": candidate_slot if candidate_team == "0" else reference_slot,
            "1": candidate_slot if candidate_team == "1" else reference_slot,
        }
        assignments.append({
            "world_id": level.get("world_id"),
            "candidate_physical_side": learner_side,
            "candidate_policy_team": int(candidate_team),
            "reference_physical_side": 3 - learner_side,
        })
    return {
        "candidate_slot": candidate_slot,
        "reference_slot": reference_slot,
        "candidate_physical_side": learner_side,
        "per_world": assignments,
    }


def expected_scene_episodes(config):
    """Exact authored map coverage for a complete native holdout.

    Different Worlds may intentionally reference the same immutable scene.
    Count every fixed-seed episode separately but hash each source scene
    only once; the check runs outside the physical simulation loop.
    """
    episodes = config.get("episodes_per_world", 1)
    levels = config["levels"]
    scene_hashes = {}
    expected = Counter()
    for level in levels:
        scene = Path(level["scene"])
        if scene not in scene_hashes:
            scene_hashes[scene] = file_sha256(scene)
        expected[scene_hashes[scene]] += episodes
    return dict(expected)


def per_scene_results(score, learner_side, episodes):
    """Verify real source-scene terminal counts before publishing comparisons.

    These counters come from durable EpisodeFinal notifications after disk
    acknowledgement. They never inspect PPO observations or infer outcomes
    from a mutable gameplay state or model reward.
    """
    scenes = score.get("by_scene_sha256")
    if not isinstance(scenes, dict) or not scenes:
        raise ValueError("native evaluation has no authoritative scene breakdown")
    totals = {"episodes": 0, "draws": 0, "timed_out": 0}
    outcome_totals = {}
    results = {}
    for digest, row in scenes.items():
        if (not isinstance(digest, str) or len(digest) != 64 or
                any(c not in "0123456789abcdef" for c in digest) or
                not isinstance(row, dict)):
            raise ValueError("invalid native evaluation scene identity")
        n = row.get("episodes_finished")
        d = row.get("draws")
        t = row.get("episodes_timed_out")
        seconds = row.get("total_episode_seconds")
        victories = row.get("victories_by_side")
        if (any(type(x) is not int for x in (n, d, t)) or
                n <= 0 or d < 0 or t < 0 or d > n or t > n or
                type(seconds) not in (int, float) or
                not math.isfinite(seconds) or seconds < 0 or
                not isinstance(victories, dict)):
            raise ValueError("invalid native evaluation scene terminal totals")
        side_wins = 0
        for side, wins in victories.items():
            if (not isinstance(side, str) or not side.isdecimal() or
                    type(wins) is not int or not 0 <= wins <= n):
                raise ValueError("invalid native scene winner attribution")
            outcome_totals[side] = outcome_totals.get(side, 0) + wins
            side_wins += wins
        if side_wins + d != n:
            raise ValueError("native scene has missing or repeated episode outcomes")
        totals["episodes"] += n
        totals["draws"] += d
        totals["timed_out"] += t
        wins = victories.get(str(learner_side), 0)
        mission_counts = row.get("mission_outcomes")
        mission_outcomes = None
        if mission_counts is not None:
            if not isinstance(mission_counts, dict):
                raise ValueError("native scene has invalid physical mission totals")
            mission_outcomes = {}
            attempts = 0
            role_attempts = 0
            learner_successes = 0
            all_roles_recorded = True
            for kind, counts in mission_counts.items():
                if (kind not in ("survival", "demolition", "escort", "extraction") or
                        not isinstance(counts, dict)):
                    raise ValueError("native scene has unknown mission outcome category")
                total, completed = counts.get("attempts"), counts.get("completions")
                if (type(total) is not int or type(completed) is not int or
                        total < 1 or not 0 <= completed <= total):
                    raise ValueError("native scene has invalid mission completion counts")
                attempts += total
                by_side = counts.get("by_objective_side")
                verified_sides = None
                if by_side is not None:
                    if not isinstance(by_side, dict):
                        raise ValueError("invalid native physical mission objective-side counters")
                    verified_sides = {}
                    side_attempts = side_completions = 0
                    for side_id, split in by_side.items():
                        if (side_id not in ("1", "2") or not isinstance(split, dict) or
                                type(split.get("attempts")) is not int or
                                type(split.get("completions")) is not int or
                                split["attempts"] < 0 or
                                not 0 <= split["completions"] <= split["attempts"]):
                            raise ValueError("invalid native mission objective-side totals")
                        count, success = split["attempts"], split["completions"]
                        side_attempts += count
                        side_completions += success
                        role_attempts += count
                        learner_successes += (
                            success if int(side_id) == learner_side else count - success
                        )
                        if count:
                            verified_sides[side_id] = {
                                "attempts": count, "completions": success,
                                "completion_rate": success / count,
                            }
                    if side_attempts != total or side_completions != completed:
                        raise ValueError("native mission goal side totals disagree with episode outcomes")
                else:
                    all_roles_recorded = False
                mission_outcomes[kind] = {
                    "attempts": total,
                    "completions": completed,
                    "completion_rate": completed / total,
                    **({"by_objective_side": verified_sides}
                       if verified_sides is not None else {}),
                }
            if attempts > n:
                raise ValueError("physical mission attempts exceed completed episodes")
            if all_roles_recorded and role_attempts != attempts:
                raise ValueError("native mission objective-side total is incomplete")
        results[digest] = {
            "episodes": n,
            "side_victories": wins,
            "draws": d,
            "timed_out": t,
            "side_win_rate": wins / n,
            "draw_rate": d / n,
            "timeout_rate": t / n,
            "mean_episode_seconds": seconds / n,
            **({"mission_outcomes": mission_outcomes}
               if mission_outcomes is not None else {}),
            **({
                "mission_attempts": attempts,
                "learner_mission_successes": learner_successes,
                "learner_mission_success_rate": learner_successes / attempts,
            } if mission_outcomes is not None and all_roles_recorded and attempts else {}),
        }
    global_wins = score.get("victories_by_side")
    if (totals["episodes"] != episodes or
            totals["draws"] != score.get("draws") or
            totals["timed_out"] != score.get("episodes_timed_out") or
            not isinstance(global_wins, dict) or
            any(outcome_totals.get(side, 0) != wins for side, wins in global_wins.items()) or
            any(global_wins.get(side, 0) != wins for side, wins in outcome_totals.items())):
        raise ValueError("native scene outcomes disagree with durable global evaluation")
    return results


def final_policy_efficiency(log_path, manifest_sha, clean_exit):
    """Find the single completed worker report for these immutable weights."""
    if clean_exit is not True:
        return None
    final = []
    with log_path.open("r", encoding="utf-8", errors="replace") as stream:
        for line in stream:
            if '"native_policy_inference_efficiency"' not in line:
                continue
            try:
                row = json.loads(line)
            except json.JSONDecodeError:
                continue
            if (row.get("kind") == "native_policy_inference_efficiency" and
                    row.get("final") is True and
                    row.get("manifest_sha256") == manifest_sha):
                final.append(row)
    if not final:
        return None
    if len(final) != 1:
        raise ValueError("native evaluation has ambiguous final inference measurements")
    return final[0]


def evaluation_forward_latency(log_path, manifest_sha, clean_exit, final_report=None):
    """Read complete per-slot backend timing, never a periodic/partial sample.

    The optional final report avoids parsing the log a second time when a
    holdout also records genuine CPU/GPU model execution identities.
    """
    if clean_exit is not True:
        return None
    if final_report is None:
        final_report = final_policy_efficiency(log_path, manifest_sha, clean_exit)
    if final_report is None or "forward_latency_by_slot" not in final_report:
        return None
    timings = final_report["forward_latency_by_slot"]
    if not isinstance(timings, dict) or not timings:
        raise ValueError("native evaluation has no completed slot latency observations")
    for slot, row in timings.items():
        if (not slot.isdecimal() or not isinstance(row, dict) or
                any(type(row.get(key)) is not int or row[key] <= 0
                    for key in ("calls", "total_nanoseconds", "max_nanoseconds")) or
                not row["max_nanoseconds"] <= row["total_nanoseconds"] <=
                    row["calls"] * row["max_nanoseconds"]):
            raise ValueError("invalid native evaluation slot latency observations")
    return {
        "scope": "completed_backend_predict_calls_including_action_readback",
        "log_sha256": file_sha256(log_path),
        "by_slot": timings,
    }


def evaluation_execution_evidence(final_report):
    """Actual completed model device/forward observations, not a requested lease."""
    if final_report is None:
        return None
    execution = final_report.get("model_execution")
    calls = final_report.get("gpu_forward_calls")
    rows = final_report.get("gpu_forward_rows")
    if (not isinstance(execution, dict) or
            any(not isinstance(slot, str) or not slot.isdecimal() or
                not isinstance(model, dict) for slot, model in execution.items()) or
            type(calls) is not int or calls < 0 or
            type(rows) is not int or rows < 0 or
            (calls == 0 and rows != 0)):
        raise ValueError("Invalid native evaluation GPU inference evidence.")
    pci = final_report.get("gpu_pci_address")
    backend = final_report.get("gpu_pci_backend", "hip" if pci else None)
    uuid = final_report.get("gpu_cuda_uuid")
    if backend not in (None, "hip", "cuda") or (
            backend is not None and pci is None):
        raise ValueError("invalid native evaluation GPU PCI backend")
    if pci is not None and (
            not isinstance(pci, str) or not re.fullmatch(
                r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", pci)):
        raise ValueError("invalid native evaluation physical GPU PCI address")
    if uuid is not None and (
            not isinstance(uuid, str) or not re.fullmatch(
                r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", uuid)):
        raise ValueError("invalid native evaluation physical CUDA UUID")
    if pci is not None and uuid is not None or (
            calls == 0 and (pci is not None or uuid is not None)):
        raise ValueError("native evaluation GPU hardware evidence conflicts with forwards")
    identity = (
        f"{backend}_pci:{pci}" if pci is not None else
        f"cuda_uuid:{uuid}" if uuid is not None else None
    )
    return {
        "gpu_forward_calls": calls, "gpu_forward_rows": rows,
        "model_execution": execution,
        **({"gpu_device_identity": identity} if identity else {}),
    }

def verified_evaluation_device(execution, requested):
    """Attest actual backend placement before publishing a GPU holdout.

    The model manifest is the immutable model identity. Device placement
    is an independent observed runtime fact: a CPU fallback is never
    accepted as completed work on GPU N, even with matching model hashes.
    """
    if requested is None:
        return None
    if execution is None:
        if requested != "cpu":
            raise ValueError("native GPU evaluation has no completed inference evidence")
        return None
    gpu_providers = (
        "CUDAExecutionProvider", "ROCMExecutionProvider",
        "MIGraphXExecutionProvider",
    )
    seen_gpu = False
    for slot, model in execution["model_execution"].items():
        if "device" in model:
            actual = model["device"]
            if actual != "cpu":
                if not isinstance(actual, str) or not actual.startswith("cuda:"):
                    raise ValueError(f"invalid resident GPU device for model slot {slot}")
                if actual != requested:
                    raise ValueError(f"native evaluation model slot {slot} executed on {actual}, not {requested}")
                seen_gpu = True
        else:
            providers = model.get("providers")
            if not isinstance(providers, list) or not providers:
                raise ValueError(f"native ONNX evaluation model slot {slot} lacks actual providers")
            primary = providers[0]
            if primary in gpu_providers:
                options = model.get("provider_options")
                device_id = (
                    options.get(primary, {}).get("device_id")
                    if isinstance(options, dict) else None
                )
                actual = f"cuda:{device_id}"
                if actual != requested:
                    raise ValueError(f"native ONNX evaluation model slot {slot} executed on {actual}, not {requested}")
                seen_gpu = True
            elif primary != "CPUExecutionProvider":
                raise ValueError(f"unsupported native ONNX execution provider for slot {slot}")
    if requested == "cpu":
        if seen_gpu or execution["gpu_forward_calls"] != 0:
            raise ValueError("native CPU evaluation actually executed GPU inference")
        return {"device": "cpu", "scope": "reported_backend_placement"}
    if (not seen_gpu or execution["gpu_forward_calls"] <= 0 or
            execution["gpu_forward_rows"] <= 0):
        raise ValueError("native GPU evaluation completed no resident accelerator inference")
    return {
        "device": requested,
        "scope": "completed_resident_backend_forwards",
        "completed_gpu_forward_calls": execution["gpu_forward_calls"],
        "completed_gpu_forward_rows": execution["gpu_forward_rows"],
        **({"gpu_device_identity": execution["gpu_device_identity"]}
           if "gpu_device_identity" in execution else {}),
    }


def terminal_matchup(directory, result, candidate_slot, incumbent_slot):
    """Read only the terminal records; reconcile them with the verified summary."""
    journal = directory / "events.jsonl"
    # Explicit zeroes make published JSON stable even if the candidate
    # loses every match on one physical faction or authored scene.
    outcome_fields = (
        "matches", "wins", "draws", "losses", "timeouts",
        "non_timeout_draws", "candidate_as_bee", "candidate_as_human",
        "candidate_as_side_1", "candidate_as_side_2",
        *(f"candidate_side_{side}_{outcome}"
          for side in (1, 2) for outcome in ("wins", "draws", "losses")),
    )
    counts = Counter({field: 0 for field in outcome_fields})
    by_scene = {}
    physical_wins = Counter()
    episodes = set()
    with journal.open("r", encoding="utf-8") as stream:
        for line in stream:
            event = json.loads(line)
            if event.get("kind") not in ("episode_final", "episode_aborted"):
                continue
            if (event.get("kind") != "episode_final" or
                    event.get("run_id") != result["run_id"]):
                raise ValueError("native champion evaluation has an aborted or unrelated episode")
            identity = (event["world_id"], event["episode_revision"])
            if identity in episodes:
                raise ValueError("repeated native champion terminal episode")
            episodes.add(identity)
            context = event["evaluation_context"]
            if context.get("policy_manifest_sha256") != result["model_manifest_sha256"]:
                raise ValueError("native champion terminal policy identity mismatch")
            bee, human = context["bee_side"], context["human_side"]
            if bee == human:
                raise ValueError("invalid native champion factions")
            # Authored routes describe the real policy controller slots even
            # on non-group Levels. Group routing also alternates by episode.
            routes = context["authored_policy_slots_by_side"]
            actual = {side: routes.get(str(side)) for side in (bee, human)}
            if any(not isinstance(slots, list) or len(slots) != 1
                   for slots in actual.values()):
                raise ValueError("champion matches require one policy slot per faction")
            owners = {side: slots[0] for side, slots in actual.items()}
            if set(owners.values()) != {candidate_slot, incumbent_slot}:
                raise ValueError("champion match did not use both distinct model slots")
            if context.get("group_episode_number") is not None:
                teams = context["group_team_by_side"]
                slots = context["model_slots_by_team"]
                if any(slots[str(teams[str(side)])] != owner
                       for side, owner in owners.items()):
                    raise ValueError("champion group routes disagree with authored ownership")
            candidate_side = next(side for side, owner in owners.items()
                                  if owner == candidate_slot)
            payload = event["payload"]
            winner, timeout = payload["winner_side"], payload["timed_out"]
            if winner not in (0, bee, human) or type(timeout) is not bool:
                raise ValueError("invalid native champion outcome")
            behavior = payload.get("faction_behavior")
            if not isinstance(behavior, list) or len(behavior) != 2:
                raise ValueError("native champion terminal lacks physical behavior evidence")
            candidate_behavior = behavior[0 if candidate_side == bee else 1]
            for field in ("starting_tsv", "final_tsv", "shots", "hits", "damage"):
                value = candidate_behavior.get(field)
                if type(value) is not int or value < 0:
                    raise ValueError("invalid native champion physical behavior counter")
                counts["candidate_" + field] += value
            if (candidate_behavior["starting_tsv"] <= 0 or
                    (candidate_behavior["hits"] == 0) != (candidate_behavior["damage"] == 0)):
                raise ValueError("inconsistent native champion physical behavior evidence")
            scene = context["scene_sha256"]
            scene_counts = by_scene.setdefault(
                scene, Counter({field: 0 for field in outcome_fields}),
            )
            for row in (counts, scene_counts):
                row["matches"] += 1
                row["candidate_as_bee" if candidate_side == bee else
                    "candidate_as_human"] += 1
                row["candidate_as_side_1" if candidate_side == 1 else
                    "candidate_as_side_2"] += 1
                outcome = ("wins" if winner == candidate_side else
                           "draws" if winner == 0 else "losses")
                row[outcome] += 1
                row[f"candidate_side_{candidate_side}_{outcome}"] += 1
                row["timeouts"] += int(timeout)
                row["non_timeout_draws"] += int(winner == 0 and not timeout)
            if winner:
                physical_wins[str(winner)] += 1
    totals = result["evaluation"]
    if (counts["matches"] != result["episodes"] or
            counts["draws"] != totals["draws"] or
            counts["timeouts"] != totals["episodes_timed_out"] or
            any(physical_wins.get(side, 0) != wins
                for side, wins in totals["victories_by_side"].items()) or
            any(totals["victories_by_side"].get(side, 0) != wins
                for side, wins in physical_wins.items()) or
            set(by_scene) != set(result["by_scene_sha256"])):
        raise ValueError("native champion terminal counts disagree with verified evaluation")
    for scene, row in by_scene.items():
        expected = result["by_scene_sha256"][scene]
        if (row["matches"] != expected["episodes"] or
                row["draws"] != expected["draws"] or
                row["timeouts"] != expected["timed_out"]):
            raise ValueError("native champion scene counts disagree with verified evaluation")
    return counts, by_scene


def evaluate(source_path, manifest, output, learner_side, binary, policy_seed,
             physics_workers=None, inference_device=None,
             candidate_slot=None, reference_slot=None,
             selected_checkpoint=None, selected_checkpoint_sha256=None,
             selected_learner_slot=None, selected_round=None):
    manifest = manifest.resolve(strict=True)
    source_path = source_path.resolve(strict=True)
    manifest_sha = file_sha256(manifest)
    source_sha = file_sha256(source_path)
    checkpoint_selection = None
    if selected_checkpoint is not None:
        selected_checkpoint = selected_checkpoint.resolve(strict=True)
        if (file_sha256(selected_checkpoint) != selected_checkpoint_sha256 or
                check_learner(manifest, selected_checkpoint, selected_learner_slot)
                != selected_checkpoint_sha256):
            raise ValueError("selected native checkpoint is not the claimed learner manifest slot")
        checkpoint_selection = {
            "checkpoint": str(selected_checkpoint),
            "checkpoint_sha256": selected_checkpoint_sha256,
            "learner_slot": selected_learner_slot,
            **({"training_round": selected_round}
               if selected_round is not None else {}),
        }
    source_dependencies = native_input_dependencies({"path": str(source_path)})
    env = native_headless_environment()
    model_store = env.get("BEES_NATIVE_MODEL_STORE")
    model_dependencies = native_manifest_model_dependencies(manifest, model_store)
    if inference_device is not None:
        if inference_device not in TORCH_DEVICE_CHOICES:
            raise ValueError("native evaluation inference device must be cpu or cuda:0..cuda:7")
        # An ONNX execution-provider manifest cannot be relocated through
        # PyTorch's device selector. Never report a CPU evaluation while an
        # ONNX opponent still requires a CUDA/ROCm execution provider.
        entries = json.loads(manifest.read_text(encoding="utf-8")).get("models", [])
        if not isinstance(entries, list) or not entries:
            raise ValueError("native evaluation manifest has no model slots")
        gpu_capable = False
        for entry in entries:
            if (not isinstance(entry, dict) or entry.get("backend") not in
                    ("torchscript", "mlagents", "onnx")):
                raise ValueError("invalid model backend in native evaluation manifest")
            if entry["backend"] == "onnx":
                providers = entry.get("providers", ["CPUExecutionProvider"])
                if (not isinstance(providers, list) or not providers or
                        any(not isinstance(provider, str) for provider in providers)):
                    raise ValueError("invalid ONNX providers in native evaluation manifest")
                # Explicit CPU selection is forced by the worker even when
                # the immutable manifest specifies a GPU execution provider.
                # An accelerator request only counts supported GPU backends;
                # its exact ordinal is verified by the resident ONNX worker.
                gpu_capable |= providers[0] in (
                    "CUDAExecutionProvider", "ROCMExecutionProvider"
                )
            else:
                gpu_capable = True
        if inference_device != "cpu" and not gpu_capable:
            raise ValueError("GPU evaluation cannot accelerate CPU-only ONNX models")
    config, expected = setup_config(source_path, manifest, output, physics_workers)
    if (candidate_slot is None) != (reference_slot is None):
        raise ValueError("side routing requires both candidate and reference model slots")
    side_assignment = (
        assign_candidate_to_physical_side(
            config, candidate_slot, reference_slot, learner_side, manifest,
        ) if candidate_slot is not None else None
    )
    output.mkdir(parents=True, exist_ok=False)
    generated = output / "run.json"
    with generated.open("x", encoding="utf-8") as stream:
        json.dump(config, stream, indent=2)
        stream.write("\n")
        stream.flush()
        os.fsync(stream.fileno())
    sync_directory(output)
    if binary is None:
        cargo = shutil.which("cargo")
        if cargo is None:
            raise ValueError("cargo is unavailable; provide --rollout-binary")
        project = Path(__file__).resolve().parents[1] / "Cargo.toml"
        command = [cargo, "run", "--release", *native_cargo_release_args(project.parents[1]),
                   "--manifest-path", str(project),
                   "-p", "bees-host", "--example", "policy_rollout", "--", str(generated)]
    else:
        command = [str(binary.resolve(strict=True)), str(generated)]
    # Pin the stochastic MA-POCA action sampler across evaluated model
    # generations. The environment seed plans remain fixed in the source
    # Level config; a distinct inference RNG controls policy sampling.
    # Fixed-reference comparisons must not inherit a shell's unrelated
    # model-placement override. Only the recorded --inference-device
    # may relocate PyTorch weights at evaluation time.
    env.pop("BEES_NATIVE_INFERENCE_DEVICE_OVERRIDE", None)
    env["BEES_NATIVE_EVALUATION_SEED"] = str(policy_seed)
    # Device placement does not change the signed model manifest or its
    # checkpoint hash. It is explicit in the evaluation receipt because
    # CPU and GPU floating-point sampling may not be bit-identical.
    if inference_device is not None:
        env["BEES_NATIVE_INFERENCE_DEVICE_OVERRIDE"] = inference_device
    with (output / "evaluation.log").open("x", encoding="utf-8") as log:
        run_owned_native_process(command, stdout=log, stderr=subprocess.STDOUT, env=env)
    summary_path = output / "rollout-summary.json"
    summary = json.loads(summary_path.read_text(encoding="utf-8"))
    score = summary.get("evaluation")
    throughput = summary.get("throughput")
    if (summary.get("kind") != "run_final" or summary.get("run_id") != config["run_id"] or
            summary.get("policy_manifest_sha256") != manifest_sha or
            summary.get("completed_episodes") != expected or
            any(summary.get(key) != 0 for key in ("failed_worlds", "aborted_worlds", "running_worlds", "model_updates_applied")) or
            summary.get("failed_window") is not None or summary.get("cleanup_errors") or
            not isinstance(score, dict) or not isinstance(throughput, dict) or
            score.get("episodes_finished") != expected or score.get("episodes_aborted") != 0 or
            type(throughput.get("successful_world_steps")) is not int or
            throughput["successful_world_steps"] <= 0 or
            type(throughput.get("successful_policy_rows")) is not int or
            throughput["successful_policy_rows"] <= 0 or
            type(throughput.get("wall_seconds")) not in (int, float) or
            not math.isfinite(throughput["wall_seconds"]) or throughput["wall_seconds"] <= 0 or
            type(throughput.get("world_steps_per_wall_second")) not in (int, float) or
            not math.isfinite(throughput["world_steps_per_wall_second"])):
        raise ValueError("native evaluation did not finish all expected policy episodes")
    wins = score.get("victories_by_side", {}).get(str(learner_side), 0)
    draws = score.get("draws")
    if (type(wins) is not int or not 0 <= wins <= expected or
            type(draws) is not int or not 0 <= draws <= expected or wins + draws > expected):
        raise ValueError("native evaluation side outcomes are invalid")
    scenes = per_scene_results(score, learner_side, expected)
    authored_scene_episodes = expected_scene_episodes(config)
    if (set(scenes) != set(authored_scene_episodes) or
            any(row["episodes"] != authored_scene_episodes[digest]
                for digest, row in scenes.items())):
        raise ValueError(
            "native evaluation did not execute every authored map's pinned episode plan"
        )
    authored_missions = any(level_has_goal(level) for level in config["levels"])
    observation_work = verified_policy_observations(
        summary.get("policy_observations"), require_goal=authored_missions,
    )
    mission_totals = {}
    if all("mission_outcomes" in scene for scene in scenes.values()):
        for scene in scenes.values():
            for kind, counts in scene["mission_outcomes"].items():
                total = mission_totals.setdefault(kind, {
                    "attempts": 0, "completions": 0,
                })
                total["attempts"] += counts["attempts"]
                total["completions"] += counts["completions"]
        for totals in mission_totals.values():
            totals["completion_rate"] = totals["completions"] / totals["attempts"]
    fully_attributed = all(
        "mission_attempts" in scene and
        scene["mission_attempts"] == scene["episodes"]
        for scene in scenes.values()
    )
    learner_objectives = (
        sum(scene["learner_mission_successes"] for scene in scenes.values())
        if fully_attributed else None
    )
    selected_workers = config.get("physics_workers", 1)
    if (throughput.get("requested_physics_workers") != selected_workers or
            type(throughput.get("peak_parallel_physics_workers")) is not int or
            throughput["peak_parallel_physics_workers"] < 0 or
            throughput["peak_parallel_physics_workers"] > selected_workers):
        raise ValueError("native evaluation physics worker accounting differs from its source")
    if (checkpoint_selection is not None and
            (file_sha256(selected_checkpoint) != selected_checkpoint_sha256 or
             check_learner(manifest, selected_checkpoint, selected_learner_slot)
             != selected_checkpoint_sha256)):
        raise ValueError("selected learner checkpoint changed during evaluation")
    if file_sha256(manifest) != manifest_sha or file_sha256(source_path) != source_sha:
        raise ValueError("evaluation input changed during the native run")
    # The same authored scene, Stage collision assets and policy code used
    # by the native trainer must still be in place when the result becomes
    # authoritative. Otherwise a fixed holdout may silently measure another
    # environment while its run.json and policy manifest hashes still match.
    check_native_input_dependencies({"source_dependencies": source_dependencies})
    if native_manifest_model_dependencies(manifest, model_store) != model_dependencies:
        raise ValueError("native evaluation model paths changed during the holdout")
    worker_report = final_policy_efficiency(
        output / "evaluation.log", manifest_sha, summary.get("resident_policy_exit_clean"),
    )
    latency = evaluation_forward_latency(
        output / "evaluation.log", manifest_sha,
        summary.get("resident_policy_exit_clean"), worker_report,
    )
    execution = evaluation_execution_evidence(worker_report)
    verified_device = verified_evaluation_device(execution, inference_device)
    # Preserve observed execution-only throughput separately from the
    # startup/finalization-inclusive wall rate. Worker wall seconds are a
    # SUM of independently timed parallel worker tasks, not process CPU
    # utilization or the elapsed duration of the evaluation.
    execution_seconds = throughput.get("execution_wall_seconds")
    execution_rate = throughput.get("world_steps_per_execution_second")
    worker_seconds = throughput.get("parallel_worker_cpu_wall_seconds_sum")
    if (any(type(value) not in (int, float) or not math.isfinite(value)
            for value in (execution_seconds, execution_rate, worker_seconds)) or
            execution_seconds <= 0 or execution_rate <= 0 or worker_seconds < 0):
        raise ValueError("Native evaluation has invalid measured execution throughput.")
    receipt = {
        "schema_version": 1, "kind": "native_policy_evaluation_complete",
        **({"policy_forward_latency": latency} if latency is not None else {}),
        **({"policy_execution": execution} if execution is not None else {}),
        **({"verified_inference_placement": verified_device}
           if verified_device is not None else {}),
        "source_run_config": str(source_path), "source_run_config_sha256": source_sha,
        "source_dependencies": source_dependencies,
        "model_dependencies": model_dependencies,
        **({"model_store": model_store} if model_store else {}),
        "model_manifest": str(manifest), "model_manifest_sha256": manifest_sha,
        **({"selected_training_checkpoint": checkpoint_selection}
           if checkpoint_selection is not None else {}),
        "learner_side": learner_side, "policy_sampling_seed": policy_seed,
        **({"candidate_side_assignment": side_assignment}
           if side_assignment is not None else {}),
        **({"inference_device_override": inference_device} if inference_device else {}),
        "run_id": config["run_id"],
        "episodes": expected, "worlds": len(config["levels"]),
        "side_victories": wins, "draws": draws,
        "side_win_rate": wins / expected, "draw_rate": draws / expected,
        "mean_episode_seconds": summary.get("mean_episode_seconds"),
        "world_steps": throughput["successful_world_steps"],
        "policy_rows": throughput["successful_policy_rows"],
        **({"policy_observations": observation_work}
           if observation_work is not None else {}),
        "wall_seconds": throughput["wall_seconds"],
        "world_steps_per_wall_second": throughput["world_steps_per_wall_second"],
        "execution_wall_seconds": execution_seconds,
        "world_steps_per_execution_second": execution_rate,
        "parallel_worker_wall_seconds_sum": worker_seconds,
        "requested_physics_workers": selected_workers,
        "peak_parallel_physics_workers": throughput["peak_parallel_physics_workers"],
        "parallel_physics_rounds": throughput.get("parallel_physics_rounds", 0),
        "evaluation": score,
        "by_scene_sha256": scenes,
        "authored_scene_expected_episodes": authored_scene_episodes,
        "authored_distinct_scenes": len(authored_scene_episodes),
        **({"mission_outcomes": mission_totals}
           if all("mission_outcomes" in scene for scene in scenes.values()) else {}),
        **({
            "mission_attempts": expected,
            "learner_mission_successes": learner_objectives,
            "learner_mission_success_rate": learner_objectives / expected,
        } if learner_objectives is not None else {}),
        "rollout_summary_sha256": file_sha256(summary_path),
    }
    if side_assignment is not None:
        # An authored group can rotate its active policy slots as the
        # episode advances. The candidate's real physical side and wins
        # therefore come from the immutable EpisodeFinal event context,
        # not from the requested team route or win tally of a single side.
        attributed, scenes_by_model = terminal_matchup(
            output, receipt, candidate_slot, reference_slot,
        )
        if attributed["matches"] != expected:
            raise ValueError("native candidate model did not play every fixed evaluation episode")
        receipt["candidate_terminal_matchup"] = {
            "counts": dict(attributed),
            "by_scene_sha256": {
                digest: dict(row) for digest, row in scenes_by_model.items()
            },
            "requested_physical_side": learner_side,
            "candidate_as_requested_physical_side":
                attributed[f"candidate_as_side_{learner_side}"],
            "candidate_as_opposite_physical_side":
                attributed[f"candidate_as_side_{3 - learner_side}"],
            "candidate_win_rate": attributed["wins"] / expected,
            "candidate_non_timeout_draw_score_rate": (
                attributed["wins"] + 0.5 * attributed["non_timeout_draws"]
            ) / expected,
        }
    atomic_json(output / "evaluation-result.json", receipt)
    return receipt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run_config", type=Path)
    parser.add_argument("model_manifest", type=Path)
    parser.add_argument("output_dir", type=Path)
    parser.add_argument("--learner-side", type=int, required=True)
    parser.add_argument("--policy-seed", type=int, default=0,
                        help="fixed stochastic action-sampling seed across checkpoints")
    parser.add_argument("--rollout-binary", type=Path)
    parser.add_argument("--candidate-slot", type=int,
                        help="genuine candidate model slot routed onto --learner-side")
    parser.add_argument("--reference-slot", type=int,
                        help="fixed opposing model slot when reassigning a policy faction")
    parser.add_argument("--physics-workers", type=int,
                        help="persistent native CPU physics workers for this holdout (1..128)")
    parser.add_argument("--selected-checkpoint", type=Path,
                        help="optional verified training learner artifact evaluated here")
    parser.add_argument("--selected-checkpoint-sha256",
                        help="immutable source checkpoint SHA-256")
    parser.add_argument("--selected-learner-slot", type=int,
                        help="manifest slot that owns the selected training weights")
    parser.add_argument("--selected-training-round", type=int,
                        help="original completed training round for comparison")
    parser.add_argument("--inference-device", choices=TORCH_DEVICE_CHOICES,
                        help="override PyTorch model placement without changing checkpoint or manifest")
    args = parser.parse_args()
    if args.learner_side not in (1, 2):
        parser.error("--learner-side must identify the source side 1 or 2")
    if not 0 <= args.policy_seed < (1 << 63):
        parser.error("--policy-seed must be a nonnegative int63")
    if args.physics_workers is not None and not 1 <= args.physics_workers <= 128:
        parser.error("--physics-workers must be between 1 and 128")
    if (args.candidate_slot is None) != (args.reference_slot is None):
        parser.error("--candidate-slot and --reference-slot are required together")
    selected_fields = (args.selected_checkpoint, args.selected_checkpoint_sha256,
                       args.selected_learner_slot)
    if any(field is not None for field in selected_fields) and not all(
            field is not None for field in selected_fields):
        parser.error("selected checkpoint, SHA-256 and learner slot are required together")
    if args.selected_training_round is not None and (
            args.selected_checkpoint is None or args.selected_training_round < 0):
        parser.error("selected training round requires a checkpoint and must be nonnegative")
    if args.selected_checkpoint is not None and (
            len(args.selected_checkpoint_sha256) != 64 or
            any(char not in "0123456789abcdef"
                for char in args.selected_checkpoint_sha256) or
            not 0 <= args.selected_learner_slot < (1 << 32)):
        parser.error("selected checkpoint identity is invalid")
    result = evaluate(args.run_config, args.model_manifest,
                      args.output_dir.resolve(), args.learner_side,
                      args.rollout_binary, args.policy_seed, args.physics_workers,
                      args.inference_device, args.candidate_slot,
                      args.reference_slot, args.selected_checkpoint,
                      args.selected_checkpoint_sha256,
                      args.selected_learner_slot, args.selected_training_round)
    print(json.dumps(result), flush=True)


if __name__ == "__main__":
    with owned_process_signals():
        bind_linux_session_parent()
        main()
