"""Evaluate exported Bees policies against a versioned, fixed-seed combat benchmark.

Uses the existing authoritative Unity evaluation side-channel and ONNX policy adapter.
This tool never changes training state, champions or checkpoints.
"""
from __future__ import annotations

import argparse
import csv
import hashlib
import json
import math
import os
import re
import sqlite3
import tempfile
import uuid
from dataclasses import fields
from datetime import datetime, timezone
from pathlib import Path


BENCHMARK_SCHEMA = 1
RESULT_SCHEMA = 1
DEFAULT_REPORT_DIR = Path(__file__).resolve().parents[2] / "Training" / "Experiments" / "Benchmarks"


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def read_benchmark(path: Path) -> tuple[dict, str]:
    value = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(value, dict) or value.get("schema_version") != BENCHMARK_SCHEMA:
        raise ValueError("Benchmark must be an object with schema_version=1.")
    name = value.get("id")
    version = value.get("revision")
    behavior = value.get("behavior_name")
    matches = value.get("matches")
    seed = value.get("seed")
    arguments = value.get("env_args")
    time_scale = value.get("time_scale")
    step_limit = value.get("max_environment_steps_per_match", 200000)
    if not isinstance(name, str) or not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,63}", name):
        raise ValueError("Benchmark id must be a lowercase slug (up to 64 characters).")
    if type(version) is not int or not 1 <= version <= 999:
        raise ValueError("Benchmark revision must be an integer in 1..999.")
    if not isinstance(behavior, str) or not re.fullmatch(r"[A-Za-z0-9._-]{1,80}", behavior):
        raise ValueError("Benchmark behavior_name is invalid.")
    if type(matches) is not int or not 1 <= matches <= 10000:
        raise ValueError("Benchmark matches must be an integer in 1..10000.")
    if type(seed) is not int or not 0 <= seed <= 2**31 - 1:
        raise ValueError("Benchmark seed must be an integer in 0..2^31-1.")
    if time_scale is not None and (
            type(time_scale) not in (int, float) or not math.isfinite(time_scale)
            or not 0 < time_scale <= 100):
        raise ValueError("Benchmark time_scale must be finite and in (0, 100].")
    if type(step_limit) is not int or not 1 <= step_limit <= 2000000:
        raise ValueError("Benchmark step limit must be an integer in 1..2000000.")
    if (not isinstance(arguments, list) or len(arguments) > 64 or
            any(not isinstance(a, str) or not a or len(a) > 512 for a in arguments)):
        raise ValueError("Benchmark env_args must be an array of short nonempty strings.")
    if any(not arg.startswith("--rl-") for arg in arguments):
        raise ValueError("Only --rl-* scenario arguments may be set in a benchmark.")
    if len({arg.split("=", 1)[0] for arg in arguments}) != len(arguments):
        raise ValueError("Benchmark includes duplicate environment flags.")
    if "faction_balanced" in value and (value["faction_balanced"] is not True or matches % 2):
        raise ValueError("Balanced faction evaluation needs an even number of matches.")
    canonical = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return value, hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def evaluate(recipe: Path, candidate: Path, opponent: str | Path, environment: Path,
             build_id: str, run_id: str, output_root: Path, *,
             candidate_sha256: str = "", experiment: dict | None = None,
             purpose: str = "development",
             base_port: int | None = None, outcomes_only: bool = False) -> Path:
    if purpose not in {"development", "heldout"}:
        raise ValueError("Unknown benchmark evaluation purpose.")
    benchmark, recipe_hash = read_benchmark(recipe)
    for name, source in {"candidate": candidate, "environment": environment}.items():
        if not source.is_file():
            raise ValueError(f"{name} file does not exist: {source}")
    hashes = {
        "candidate": sha256_file(candidate),
        "environment": sha256_file(environment),
    }
    opponent_spec = str(opponent)
    scripted_name = None
    opponent_model = None
    opponent_script_sha256 = None
    opponent_version = None
    if opponent_spec.startswith("scripted:"):
        from bees_experiment_scripted import MODES, SCRIPT_VERSION
        scripted_name = opponent_spec.split(":", 1)[1]
        if scripted_name not in MODES:
            raise ValueError(f"Unknown scripted opponent {scripted_name!r}; choose {MODES}.")
        opponent_script_sha256 = sha256_file(Path(__file__).with_name("bees_experiment_scripted.py"))
        opponent_version = SCRIPT_VERSION
        hashes["opponent"] = hashlib.sha256(
            (opponent_spec + ":" + opponent_script_sha256).encode("utf-8")
        ).hexdigest()
    else:
        opponent_model = Path(opponent_spec).resolve()
        if not opponent_model.is_file():
            raise ValueError(f"opponent file does not exist: {opponent_model}")
        hashes["opponent"] = sha256_file(opponent_model)
    if candidate_sha256 and hashes["candidate"] != candidate_sha256:
        raise ValueError("Selected candidate changed after its registry hash was pinned.")

    # The canonical evaluator is imported only for actual evaluation, so recipe
    # validation and --help do not need the ML-Agents/ONNX runtime installed.
    from bees_continual_evaluate import EVALUATION_PROTOCOL_VERSION, run_match_group, summarize_results

    episodes = []
    result = run_match_group(
        environment_path=environment,
        candidate_model_path=candidate,
        opponent_model_path=opponent_model,
        opponent_script=scripted_name,
        matches=benchmark["matches"],
        behavior_name=benchmark["behavior_name"],
        env_args=benchmark["env_args"],
        seed=benchmark["seed"],
        worker_id=0,
        timeout_wait=300,
        onnx_provider="CPUExecutionProvider",
        time_scale=benchmark.get("time_scale"),
        max_environment_steps_per_match=benchmark.get(
            "max_environment_steps_per_match", 200000
        ),
        episode_results_out=episodes,
        **({"base_port": base_port} if base_port is not None else {}),
    )
    stamp = datetime.now(timezone.utc)
    record = {
        "schema_version": RESULT_SCHEMA,
        "evaluation_purpose": purpose,
        "evaluated_at": stamp.isoformat(),
        "benchmark": {
            "id": benchmark["id"], "revision": benchmark["revision"],
            "sha256": recipe_hash, "seed": benchmark["seed"],
            "matches": benchmark["matches"], "env_args": benchmark["env_args"],
            "behavior_name": benchmark["behavior_name"],
            "time_scale": benchmark.get("time_scale"),
        },
        "evaluation_protocol_version": EVALUATION_PROTOCOL_VERSION,
        "evaluation_code_sha256": sha256_file(Path(__file__).with_name("bees_continual_evaluate.py")),
        "run_id": run_id,
        "candidate_path": str(candidate),
        "candidate_sha256": hashes["candidate"],
        "opponent_path": opponent_spec if scripted_name is not None else str(opponent_model),
        "opponent_sha256": hashes["opponent"],
        "opponent_kind": "scripted" if scripted_name is not None else "onnx",
        "build_id": build_id,
        "environment_path": str(environment),
        "environment_executable_sha256": hashes["environment"],
        "metrics": ({key: getattr(result, key) for key in
                     ("matches", "wins", "losses", "draws", "timeouts")}
                    if outcomes_only else result.to_dict()),
    }
    if benchmark.get("faction_balanced") is True:
        record["benchmark"]["faction_balanced"] = True
        faction_outcomes = {}
        for faction, attribute in (("bee", "bee_team_id"), ("human", "human_team_id")):
            selected = [episode for episode in episodes if getattr(episode, attribute) == 0]
            if len(selected) != benchmark["matches"] // 2:
                raise ValueError("Unity did not provide equal candidate matches for each faction.")
            summary = summarize_results(selected, candidate_team_id=0)
            faction_outcomes[faction] = {key: getattr(summary, key)
                for key in ("matches", "wins", "losses", "draws", "timeouts")}
        record["faction_outcomes"] = faction_outcomes
    # Aggregate only the candidate-controlled faction. A ship type receives one
    # match and one team win when present, regardless of the number of that type.
    if episodes and any(episode.bee_ship_combat is not None for episode in episodes):
        ship_outcomes = {}
        for episode in episodes:
            faction = 'bee' if episode.bee_team_id == 0 else 'human'
            rows = getattr(episode, faction + '_ship_combat')
            if rows is None:
                raise ValueError('Incomplete ship-type evaluation evidence.')
            for ship, shots, hits in rows:
                row = ship_outcomes.setdefault(faction + '_' + ship,
                    {'matches': 0, 'wins': 0, 'shots': 0, 'hits': 0})
                row['matches'] += 1
                row['wins'] += int(not episode.timed_out and episode.winning_team_id == 0)
                row['shots'] += shots
                row['hits'] += hits
        record['ship_outcomes'] = ship_outcomes
    if scripted_name is not None:
        record["opponent_script_name"] = scripted_name
        record["opponent_script_version"] = opponent_version
        record["opponent_script_sha256"] = opponent_script_sha256
    if experiment is not None:
        record["experiment"] = experiment
    output_root.mkdir(parents=True, exist_ok=True)
    stem = stamp.strftime("%Y%m%dT%H%M%S") + "-" + uuid.uuid4().hex
    destination = output_root / (stem + ".json")
    detail_path = output_root / (stem + ".episodes.csv")

    # Compact raw per-match evidence. The Unity process exposes a single seeded
    # scenario stream, not independently addressable per-match seeds; the file
    # therefore records episode number and the report's recipe seed, not
    # fabricated per-match seeds or unobserved spawn positions.
    if len(episodes) != result.matches:
        raise ValueError("Episode detail count does not match validated benchmark totals.")
    episode_fields = [field.name for field in fields(type(episodes[0]))] if episodes and not outcomes_only else []
    columns = ["episode_index", "candidate_outcome"] if outcomes_only else ["candidate_outcome"] + episode_fields
    side = 0  # Unity alternates the faction assigned to this team.
    balanced = benchmark.get("faction_balanced") is True
    if balanced and outcomes_only:
        columns.append("candidate_faction")
    if outcomes_only and 'ship_outcomes' in record:
        columns.append('candidate_ship_combat')
    fd_detail, temporary_detail = tempfile.mkstemp(
        prefix=".benchmark-episodes-", suffix=".csv", dir=output_root)
    try:
        with os.fdopen(fd_detail, "w", encoding="utf-8", newline="") as out:
            writer = csv.writer(out)
            writer.writerow(columns)
            for index, episode in enumerate(episodes, start=1):
                outcome = ("timeout" if episode.timed_out else
                           "win" if episode.winning_team_id == side else
                           "draw" if episode.winning_team_id == -1 else "loss")
                row = [index, outcome] if outcomes_only else [outcome] + [
                    getattr(episode, field) for field in episode_fields
                ]
                if balanced and outcomes_only:
                    row.append("bee" if episode.bee_team_id == side else "human")
                if outcomes_only and 'ship_outcomes' in record:
                    row.append(json.dumps(episode.bee_ship_combat if episode.bee_team_id == side
                                          else episode.human_ship_combat, separators=(',', ':')))
                writer.writerow(row)
        os.replace(temporary_detail, detail_path)
    finally:
        if os.path.exists(temporary_detail):
            os.unlink(temporary_detail)

    record["episode_detail"] = {
        "file": detail_path.name,
        "sha256": sha256_file(detail_path),
        "rows": len(episodes),
        "format": "csv",
        "schema_version": 1,
        "seed_scope": "one seeded scenario stream per evaluation",
    }
    fd, temporary = tempfile.mkstemp(prefix=".benchmark-", suffix=".json", dir=output_root)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as out:
            json.dump(record, out, indent=2, sort_keys=True)
            out.write("\n")
        os.replace(temporary, destination)
    except Exception:
        detail_path.unlink(missing_ok=True)
        raise
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
    return destination


def registered_candidate_for_run(registry: Path, run_id: str) -> dict:
    # Pin the exact immutable export and its training step before starting a
    # multi-scenario stage suite. Never select "latest" separately per scenario.
    with sqlite3.connect(registry.resolve().as_uri() + "?mode=ro", uri=True) as db:
        row = db.execute(
            "SELECT artifact_path, artifact_sha256, training_step FROM models "
            "WHERE training_run_id = ? ORDER BY training_step DESC, created_at DESC, model_id DESC LIMIT 1",
            (run_id,),
        ).fetchone()
    if row is None:
        raise ValueError(f"No exported checkpoint is registered for run {run_id}.")
    candidate = Path(row[0]).resolve()
    if not candidate.is_file() or sha256_file(candidate) != row[1]:
        raise ValueError(f"Registered checkpoint is missing or changed: {candidate}")
    return {"path": str(candidate), "sha256": row[1], "training_step": int(row[2])}


def candidate_for_run(registry: Path, run_id: str) -> Path:
    return Path(registered_candidate_for_run(registry, run_id)["path"])

def main() -> int:
    parser = argparse.ArgumentParser(description="Fixed-seed independent Bees combat evaluation.")
    parser.add_argument("--benchmark", type=Path, help="Versioned benchmark JSON.")
    selection = parser.add_mutually_exclusive_group(required=True)
    selection.add_argument("--candidate", type=Path, help="Exported candidate ONNX model.")
    selection.add_argument("--candidate-run", help="Use the latest registered export from this stopped run.")
    selection.add_argument("--resolve-candidate-run", help="Return a read-only JSON record of the latest registered export.")
    parser.add_argument("--registry", type=Path, default=DEFAULT_REPORT_DIR.parents[1] / "registry.sqlite3")
    parser.add_argument("--opponent", help="Frozen ONNX path or scripted:stationary, scripted:strafe, scripted:pursuit.")
    parser.add_argument("--env", type=Path, help="Matching Unity evaluation executable.")
    parser.add_argument("--build-id", default="", help="Unity build identity; keeps results comparable.")
    parser.add_argument("--candidate-sha256", default="", help="Require this immutable candidate hash.")
    parser.add_argument("--candidate-training-step", type=int, help="Pinned candidate registry step.")
    parser.add_argument("--evaluation-id", default="", help="Stable 64-character report identity for interrupted suite reconciliation.")
    parser.add_argument("--evaluation-purpose", choices=("development", "heldout"), default="development")
    parser.add_argument("--experiment-id", default="", help="Experiment ID for stage provenance.")
    parser.add_argument("--stage-index", type=int, help="Zero-based curriculum stage for stage provenance.")
    parser.add_argument("--stage-name", default="", help="Curriculum stage name for report presentation.")
    parser.add_argument("--stage-step", type=int, help="Observed cumulative learner steps at the stage boundary.")
    parser.add_argument("--run-id", default="", help="Optional training run for web cross-reference.")
    parser.add_argument("--output-root", type=Path, default=DEFAULT_REPORT_DIR)
    parser.add_argument("--base-port", type=int, help="Use an already reserved Unity communicator port.")
    parser.add_argument("--outcomes-only", action="store_true", help="Retain only match outcomes and provenance.")
    args = parser.parse_args()
    if args.resolve_candidate_run:
        if any((args.benchmark, args.opponent, args.env, args.build_id, args.run_id,
                args.candidate_sha256, args.experiment_id, args.stage_index is not None)):
            parser.error("--resolve-candidate-run only accepts --registry.")
        print(json.dumps(registered_candidate_for_run(args.registry, args.resolve_candidate_run)))
        return 0
    if not args.benchmark or not args.opponent or not args.env or not args.build_id.strip():
        parser.error("Evaluation requires --benchmark, --opponent, --env and --build-id.")
    if args.candidate_run and args.run_id and args.candidate_run != args.run_id:
        parser.error("--run-id must match --candidate-run.")
    if args.candidate_sha256 and not re.fullmatch(r"[a-f0-9]{64}", args.candidate_sha256):
        parser.error("--candidate-sha256 must be a SHA-256 hex string.")
    if args.evaluation_id and not re.fullmatch(r"[a-f0-9]{64}", args.evaluation_id):
        parser.error("--evaluation-id must be a SHA-256 hex string.")
    if args.experiment_id and not re.fullmatch(r"[a-zA-Z0-9._-]{1,128}", args.experiment_id):
        parser.error("--experiment-id is invalid.")
    if args.stage_index is not None and (args.stage_index < 0 or not args.experiment_id):
        parser.error("Stage index requires a valid experiment ID.")
    if args.stage_step is not None and args.stage_step < 0:
        parser.error("--stage-step must be nonnegative.")
    if args.candidate_training_step is not None and args.candidate_training_step < 0:
        parser.error("--candidate-training-step must be nonnegative.")
    if (args.stage_name or args.stage_step is not None or args.candidate_training_step is not None or args.evaluation_id) and args.stage_index is None:
        parser.error("Stage metadata requires --stage-index.")
    experiment = None if args.stage_index is None else {
        "id": args.experiment_id, "stage_index": args.stage_index,
        "stage_name": args.stage_name, "stage_step": args.stage_step,
        "candidate_training_step": args.candidate_training_step,
        "evaluation_id": args.evaluation_id,
    }
    candidate = candidate_for_run(args.registry, args.candidate_run) if args.candidate_run else args.candidate.resolve()
    result = evaluate(
        args.benchmark.resolve(), candidate, args.opponent,
        args.env.resolve(), args.build_id.strip(), (args.candidate_run or args.run_id).strip(),
        args.output_root.resolve(), candidate_sha256=args.candidate_sha256, experiment=experiment,
        purpose=args.evaluation_purpose, base_port=args.base_port, outcomes_only=args.outcomes_only,
    )
    print(result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
