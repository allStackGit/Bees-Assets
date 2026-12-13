#!/usr/bin/env python3
"""Extract one legacy Bees SQL user's save into the native import bundle format.

The legacy server stored Unity save files as JSON values in
``stored_user_data``. This converter reads those values directly from a
MariaDB/MySQL dump; it does not need a live database server. Level catalogs
were shared rows in older dumps, so missing level-definition files can be
filled from a separate shared-data user while profile and fleet files always
come from the requested user.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import tempfile


EXPORT_FILES = {
    "user_progress.json": 128 * 1024,
    "user_settings_data.json": 64 * 1024,
    "fleet_data.json": 16 * 1024 * 1024,
    "saved_squads_data.json": 16 * 1024 * 1024,
    "levels_data.json": 16 * 1024 * 1024,
    "campaign_fleet_data.json": 16 * 1024 * 1024,
    "campaign_saved_squads_data.json": 16 * 1024 * 1024,
    "campaign_levels_data.json": 16 * 1024 * 1024,
    "configuration.json": 64 * 1024,
    "ship-stats.json": 256 * 1024,
    "starting-settings.json": 64 * 1024,
    "challenge_fleet_data.json": 16 * 1024 * 1024,
    "challenge_saved_squads_data.json": 16 * 1024 * 1024,
    "challenge_levels_data.json": 16 * 1024 * 1024,
}
SQL_FILENAMES = {Path(name).stem for name in EXPORT_FILES}
SHARED_LEVEL_FILES = {"campaign_levels_data", "challenge_levels_data"}
GLOBAL_SETTINGS_FILES = {"configuration", "ship-stats", "starting-settings"}
OPTIONAL_GLOBAL_SETTINGS = {"configuration.json", "ship-stats.json", "starting-settings.json"}
SOURCE_ONLY_FILES = {
    "configuration.json", "ship-stats.json", "starting-settings.json",
    "campaign_levels_data.json", "challenge_levels_data.json",
}
INSERT_HEADER = re.compile(
    r"INSERT\s+INTO\s+`stored_user_data`\s*\((.*?)\)\s*VALUES\s*",
    re.IGNORECASE | re.DOTALL,
)
SETTINGS_INSERT_HEADER = re.compile(
    r"INSERT\s+INTO\s+`settings`\s*\((.*?)\)\s*VALUES\s*",
    re.IGNORECASE | re.DOTALL,
)
MAX_SQL_BYTES = 64 * 1024 * 1024
MAX_JSON_ROW_BYTES = 16 * 1024 * 1024


def sql_unescape(value: str) -> str:
    result = []
    escapes = {
        "0": "\0", "b": "\b", "n": "\n", "r": "\r", "t": "\t",
        "Z": "\x1a", "\\": "\\", "'": "'", '"': '"', "%": "%", "_": "_",
    }
    index = 0
    while index < len(value):
        char = value[index]
        if char == "\\":
            index += 1
            if index >= len(value):
                raise ValueError("SQL string ends with an incomplete escape")
            char = value[index]
            result.append(escapes.get(char, char))
        elif char == "'" and index + 1 < len(value) and value[index + 1] == "'":
            result.append("'")
            index += 1
        else:
            result.append(char)
        index += 1
    return "".join(result)


def insert_statements(source: str, header: re.Pattern, table: str):
    """Yield INSERT value blocks for one table, respecting SQL quotes."""
    cursor = 0
    while match := header.search(source, cursor):
        columns = [column.strip().strip("`") for column in match.group(1).split(",")]
        required = {"userId", "contents"}
        required.add("filename" if table == "stored_user_data" else "name")
        if not required.issubset(columns) or len(set(columns)) != len(columns):
            raise ValueError(f"{table} INSERT has an unsupported column list")
        index = match.end()
        quoted = False
        while index < len(source):
            char = source[index]
            if quoted:
                if char == "\\":
                    index += 2
                    continue
                if char == "'":
                    if index + 1 < len(source) and source[index + 1] == "'":
                        index += 2
                        continue
                    quoted = False
            elif char == "'":
                quoted = True
            elif char == ";":
                break
            index += 1
        if index >= len(source):
            raise ValueError(f"{table} INSERT is not terminated")
        yield columns, source[match.end():index]
        cursor = index + 1


def statements(source: str):
    """Yield stored_user_data INSERTs for compatibility with existing callers."""
    yield from insert_statements(source, INSERT_HEADER, "stored_user_data")


def normalize_settings_json(source: str, setting: str) -> str:
    """Convert the relaxed JSON accepted by Newtonsoft into strict JSON.

    The legacy settings table contains comments, trailing commas and leading
    decimal points (for example ``.5``), none of which Python's JSON parser
    accepts. Normalize only those syntax forms outside quoted strings, then
    parse and re-encode the value before it enters a native import bundle.
    """
    output = []
    index = 0
    in_string = False
    escaped = False
    while index < len(source):
        char = source[index]
        if in_string:
            if not escaped and ord(char) < 0x20:
                output.append({"\n": "\\n", "\r": "\\r", "\t": "\\t"}.get(
                    char, f"\\u{ord(char):04x}",
                ))
            else:
                output.append(char)
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == '"':
            in_string = True
            output.append(char)
            index += 1
            continue
        if char == "/" and index + 1 < len(source) and source[index + 1] == "/":
            index += 2
            while index < len(source) and source[index] not in "\r\n":
                index += 1
            continue
        if char == "/" and index + 1 < len(source) and source[index + 1] == "*":
            end = source.find("*/", index + 2)
            if end < 0:
                raise ValueError(f"{setting} contains an unterminated JSON comment")
            output.append(" ")
            index = end + 2
            continue
        if char == ",":
            lookahead = index + 1
            while lookahead < len(source) and source[lookahead].isspace():
                lookahead += 1
            if lookahead < len(source) and source[lookahead] in "]}":
                index += 1
                continue
        if char == "." and index + 1 < len(source) and source[index + 1].isdigit():
            previous = output[-1] if output else " "
            if previous.isspace() or previous in "[:,[({+-":
                output.append("0")
        output.append(char)
        index += 1
    if in_string:
        raise ValueError(f"{setting} contains an unterminated JSON string")
    try:
        return json.dumps(json.loads("".join(output)), ensure_ascii=False,
                          separators=(",", ":"))
    except json.JSONDecodeError as error:
        raise ValueError(f"global setting {setting!r} is not valid Unity JSON: {error}") from error


def parse_values(block: str):
    index = 0
    while index < len(block):
        while index < len(block) and (block[index].isspace() or block[index] == ","):
            index += 1
        if index == len(block):
            return
        if block[index] != "(":
            raise ValueError("stored_user_data INSERT contains an invalid row")
        index += 1
        row = []
        while True:
            while index < len(block) and block[index].isspace():
                index += 1
            if index >= len(block):
                raise ValueError("stored_user_data row is truncated")
            if block[index] == "'":
                index += 1
                start = index
                value = []
                while index < len(block):
                    if block[index] == "\\":
                        value.append(block[index:index + 2])
                        index += 2
                    elif block[index] == "'":
                        if index + 1 < len(block) and block[index + 1] == "'":
                            value.append("''")
                            index += 2
                        else:
                            break
                    else:
                        value.append(block[index])
                        index += 1
                if index >= len(block):
                    raise ValueError("stored_user_data string is unterminated")
                index += 1
                row.append(sql_unescape("".join(value)))
            else:
                start = index
                while index < len(block) and block[index] not in ",)":
                    index += 1
                literal = block[start:index].strip()
                if not literal:
                    raise ValueError("stored_user_data row has an empty SQL value")
                row.append(literal)
            while index < len(block) and block[index].isspace():
                index += 1
            if index >= len(block):
                raise ValueError("stored_user_data row is truncated")
            if block[index] == ",":
                index += 1
                continue
            if block[index] == ")":
                index += 1
                break
            raise ValueError("stored_user_data row has invalid separators")
        yield row


def read_user_rows(path: Path, requested_user: int, shared_user: int) -> dict[str, str]:
    metadata = path.stat()
    if not path.is_file() or metadata.st_size > MAX_SQL_BYTES:
        raise ValueError(f"SQL dump must be a regular file no larger than {MAX_SQL_BYTES} bytes")
    source = path.read_text(encoding="utf-8-sig")
    selected = {}
    for columns, block in insert_statements(
            source, SETTINGS_INSERT_HEADER, "settings"):
        for values in parse_values(block):
            if len(values) != len(columns):
                raise ValueError("settings row has the wrong number of fields")
            row = dict(zip(columns, values))
            if row.get("userId") != "0":
                continue
            name = row.get("name", "")
            if name not in GLOBAL_SETTINGS_FILES:
                continue
            try:
                row_id = int(row.get("Id", row.get("ID", "0")))
            except ValueError as error:
                raise ValueError("global settings row has an invalid Id") from error
            edited = row.get("edited_date", "")
            previous = selected.get(name)
            if previous is None or (edited, row_id) > previous[:2]:
                selected[name] = (edited, row_id, row.get("contents", ""))

    global_rows = selected
    selected = {}
    for columns, block in statements(source):
        for values in parse_values(block):
            if len(values) != len(columns):
                raise ValueError("stored_user_data row has the wrong number of fields")
            row = dict(zip(columns, values))
            try:
                user_id = int(row["userId"])
            except (KeyError, ValueError) as error:
                raise ValueError("stored_user_data row has an invalid userId") from error
            filename = row.get("filename", "")
            if filename not in SQL_FILENAMES:
                continue
            if filename in GLOBAL_SETTINGS_FILES:
                if user_id != 0:
                    continue
                rank = 2
            else:
                if user_id not in (requested_user, shared_user):
                    continue
                if user_id == shared_user and user_id != requested_user and filename not in SHARED_LEVEL_FILES:
                    continue
                rank = 2 if user_id == requested_user else 1
            edited = row.get("edited_date", "")
            try:
                row_id = int(row.get("ID", "0"))
            except ValueError as error:
                raise ValueError("stored_user_data row has an invalid ID") from error
            previous = selected.get(filename)
            if previous is None or (rank, edited, row_id) > previous[:3]:
                selected[filename] = (rank, edited, row_id, row.get("contents", ""))
    result = {name: contents for name, (_, _, _, contents) in selected.items()}
    for name, (_, _, contents) in global_rows.items():
        result[name] = normalize_settings_json(contents, name)
    return result


def importable_user_ids(path: Path, shared_user: int) -> list[int]:
    """Find accounts with a complete per-user save bundle, without exposing contents."""
    metadata = path.stat()
    if not path.is_file() or metadata.st_size > MAX_SQL_BYTES:
        raise ValueError(f"SQL dump must be a regular file no larger than {MAX_SQL_BYTES} bytes")
    source = path.read_text(encoding="utf-8-sig")
    files_by_user: dict[int, set[str]] = {}
    for columns, block in statements(source):
        for values in parse_values(block):
            if len(values) != len(columns):
                raise ValueError("stored_user_data row has the wrong number of fields")
            row = dict(zip(columns, values))
            try:
                user_id = int(row["userId"])
            except (KeyError, ValueError) as error:
                raise ValueError("stored_user_data row has an invalid userId") from error
            filename = row.get("filename", "")
            if user_id > 0 and filename in SQL_FILENAMES:
                files_by_user.setdefault(user_id, set()).add(filename)

    required = SQL_FILENAMES - GLOBAL_SETTINGS_FILES - SHARED_LEVEL_FILES
    shared_files = files_by_user.get(shared_user, set())
    shared_levels_available = SHARED_LEVEL_FILES.issubset(shared_files)
    return sorted(
        user_id for user_id, files in files_by_user.items()
        if required.issubset(files) and
        (shared_levels_available or SHARED_LEVEL_FILES.issubset(files))
    )


def write_bundle(output: Path, rows: dict[str, str]) -> None:
    if output.exists():
        raise ValueError(f"output directory must not already exist: {output}")
    payloads = {}
    file_hashes = {}
    for filename, limit in EXPORT_FILES.items():
        stem = Path(filename).stem
        if stem not in rows:
            if filename in OPTIONAL_GLOBAL_SETTINGS:
                continue
            raise ValueError(f"dump does not contain required save data {stem!r}")
        contents = rows[stem]
        try:
            json.loads(contents)
        except json.JSONDecodeError as error:
            raise ValueError(f"{stem} is not valid JSON") from error
        payload = (contents + "\n").encode("utf-8")
        if len(payload) > min(limit, MAX_JSON_ROW_BYTES):
            raise ValueError(f"{stem} exceeds the native import size limit")
        payloads[filename] = payload
        file_hashes[filename] = hashlib.sha256(payload).hexdigest()
    manifest = {
        "schema_version": 1,
        "kind": "bees_unity_save_export",
        "files_sha256": dict(sorted(file_hashes.items())),
    }
    manifest_payload = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode("utf-8")
    output.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=f".{output.name}-", dir=output.parent))
    try:
        for filename, payload in payloads.items():
            (staging / filename).write_bytes(payload)
        (staging / "bees-unity-export.json").write_bytes(manifest_payload)
        os.replace(staging, output)
    finally:
        if staging.exists():
            shutil.rmtree(staging)


def write_source_bundle(output: Path, rows: dict[str, str]) -> None:
    """Export shared Unity settings and level catalogs without player data."""
    if output.exists():
        raise ValueError(f"output directory must not already exist: {output}")
    payloads = {}
    for filename in SOURCE_ONLY_FILES:
        contents = rows.get(Path(filename).stem)
        if contents is None:
            continue
        try:
            json.loads(contents)
        except json.JSONDecodeError as error:
            raise ValueError(f"{Path(filename).stem} is not valid JSON") from error
        payload = (contents + "\n").encode("utf-8")
        if len(payload) > EXPORT_FILES[filename]:
            raise ValueError(f"{Path(filename).stem} exceeds the native source-data size limit")
        payloads[filename] = payload
    if not payloads:
        raise ValueError("SQL dump contains no shared Unity settings or level catalogs")
    output.parent.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=f".{output.name}-", dir=output.parent))
    try:
        for filename, payload in payloads.items():
            (staging / filename).write_bytes(payload)
        os.replace(staging, output)
    finally:
        if staging.exists():
            shutil.rmtree(staging)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sql_dump", type=Path, help="local MariaDB/MySQL SQL dump")
    parser.add_argument("output", type=Path, help="new output directory")
    parser.add_argument("--user-id", type=int,
                        help="stored_user_data userId whose profile and fleet to extract (auto-selected only when one complete account is present)")
    parser.add_argument("--shared-levels-user-id", type=int, default=2,
                        help="fallback owner for shared level-definition rows (default: 2)")
    parser.add_argument("--source-only", action="store_true",
                        help="export shared catalogs and global settings without requiring a player save")
    args = parser.parse_args()
    try:
        if args.source_only and args.user_id is not None:
            raise ValueError("--source-only does not accept --user-id")
        user_id = args.user_id
        if user_id is None and not args.source_only:
            candidates = importable_user_ids(args.sql_dump, args.shared_levels_user_id)
            if len(candidates) != 1:
                detail = ("no complete account" if not candidates else
                          "multiple complete accounts: " +
                          ", ".join(map(str, candidates)))
                raise ValueError(
                    f"SQL dump has {detail}; specify --user-id to select an account"
                )
            user_id = candidates[0]
        if user_id is not None and user_id <= 0:
            raise ValueError("user-id must be positive")
        rows = read_user_rows(args.sql_dump, 0 if args.source_only else user_id,
                              args.shared_levels_user_id)
        if args.source_only:
            write_source_bundle(args.output, rows)
        else:
            write_bundle(args.output, rows)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    if args.source_only:
        print(f"Extracted shared Unity source data: {args.output}")
    else:
        print(f"Extracted native-importable Unity save for user {user_id}: {args.output}")


if __name__ == "__main__":
    main()
