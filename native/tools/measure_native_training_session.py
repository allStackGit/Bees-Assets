#!/usr/bin/env python3
"""Record controller process wall time for an explicitly launched native session.

The command must create a fresh, complete session progress file. The resulting
identity can be supplied to compare_training_throughput.py. Hardware inventory
and learning contract files describe the operator-declared equivalent workload.
"""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import time

from compare_training_throughput import END_TO_END_SCOPE, read_record, round_contract
from native_training_artifacts import atomic_json, file_sha256


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--progress", required=True, type=Path)
    parser.add_argument("--identity-output", required=True, type=Path)
    parser.add_argument("--hardware-inventory", required=True, type=Path)
    parser.add_argument("--learning-contract", required=True, type=Path)
    parser.add_argument("command", nargs=argparse.REMAINDER,
                        help="-- followed by the native session controller command")
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not command:
        parser.error("a native session controller command is required")
    if (args.progress.exists() or args.progress.is_symlink() or
            args.identity_output.exists() or args.identity_output.is_symlink() or
            args.progress.resolve() == args.identity_output.resolve()):
        parser.error("progress and identity paths must be distinct and fresh")
    try:
        inventory = file_sha256(args.hardware_inventory)
        contract = file_sha256(args.learning_contract)
        started = time.perf_counter()
        result = subprocess.run(command, check=False)
        elapsed = time.perf_counter() - started
        if result.returncode != 0:
            raise ValueError(f"native session exited with code {result.returncode}")
        progress, progress_sha = read_record(args.progress)
        rounds = round_contract(progress.get("rounds"))
        if (progress.get("kind") != "native_training_session_progress" or
                progress.get("schema_version") != 1 or
                type(progress.get("target_rounds")) is not int or
                progress["target_rounds"] != len(rounds) or
                progress.get("completed_rounds") != len(rounds) or
                progress.get("operator_stop_requested", False)):
            raise ValueError("native session did not complete its requested rounds")
        if (file_sha256(args.hardware_inventory) != inventory or
                file_sha256(args.learning_contract) != contract):
            raise ValueError("measurement inventory or learning contract changed")
        identity = {
            "kind": "native_training_measurement_identity", "schema_version": 1,
            "progress_sha256": progress_sha,
            "hardware_inventory_sha256": inventory,
            "learning_contract_sha256": contract,
            "command_sha256": hashlib.sha256(json.dumps(
                command, separators=(",", ":"), ensure_ascii=False,
            ).encode("utf-8")).hexdigest(),
            "end_to_end": {
                "scope": END_TO_END_SCOPE, "wall_seconds": elapsed,
                "exit_code": result.returncode, "completed_rounds": len(rounds),
            },
        }
        atomic_json(args.identity_output, identity, create_only=True)
    except (OSError, ValueError, TypeError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
