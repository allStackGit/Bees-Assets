#!/usr/bin/env python3
"""Package independently authored native battles as one persistent campaign.

This is only a source-catalog publisher. Native BattleCatalog and CombatWorld
remain the sole owners of mission unlocks, saved fleets, minerals, purchases,
and simulation. A cross-mission hull identity mismatch fails before publish.
"""

import argparse
import copy
import hashlib
import json
import math
import os
from pathlib import Path
import re
import tempfile

from native_training_artifacts import atomic_json, file_sha256, sync_directory
from portable_policy_bundle import (
    package_model_manifest, package_stage_assets, write_pinned_policy_assets,
)
from challenge_policy import existing_path, selected_run
from prepare_fleet_training import materialize as materialize_native_fleet_layout
from carrier_family import (
    carrier_parent_id, source_carrier_groups, squad_members, has_policy,
    stationary_fleet_source,
)
from native_campaign_catalog import (
    load_original_campaign_catalog, load_original_campaign_levels,
    load_original_campaign_codex_awards,
    load_original_campaign_freeplay_awards,
    load_original_campaign_mode_unlocks,
    load_original_campaign_advance_conditions,
    load_original_campaign_mineral_collection_missions,
    load_original_campaign_defeat_fleet_retirements,
    load_original_campaign_score_victory_gates,
    load_original_campaign_defeat_skip_targets,
    load_original_campaign_shop_unlocks,
    load_original_campaign_initial_shop_types,
    load_original_campaign_fleet_grant_conditions,
    load_original_campaign_fixed_fleet_awards,
    load_pluto_evacuation_reward_tiers,
    load_mining_field_positions,
    load_uranus_new_threat_reinforcement_wave,
    load_uranus_defensive_reinforcement_waves,
    load_titania_minesweeper_reinforcement_wave,
    load_titania_minesweeper_exit_contract,
    load_pluto_reinforcement_wave,
    load_pluto_pushback_wave,
    load_pluto_bluer_pastures_contract,
    load_neptune_pressing_forward_wave,
    load_neptune_production_wave_types,
    load_titania_beenoculars_waves,
    load_titania_beenoculars_enhancement_waves,
)


# Source CampaignMissionCatalog.cs is the original persisted level index.
# A fully original campaign must retain every scenario in this order. The
# existing native Level/story adapters remain the only gameplay path.
ORIGINAL_CAMPAIGN_STORIES = (
    "pluto_anomaly",
    "pluto_reinforcements",
    "pluto_pushback",
    "pluto_bluer_pastures",
    "neptune_seize_means",
    "neptune_of_production",
    "neptune_pressing_forward",
    "titania_minesweeper",
    "titania_beenoculars",
    "uranus_on_the_offensive",
    "uranus_on_the_defensive",
    "uranus_new_threat",
)


def original_campaign_levels(definitions=None):
    """Bind native story adapters to the live Unity ID/name/map catalog."""
    definitions = (load_original_campaign_catalog() if definitions is None
                   else definitions)
    if len(definitions) != len(ORIGINAL_CAMPAIGN_STORIES):
        raise ValueError("the original campaign needs one native story adapter per source mission")
    return tuple(
        (mission["name"], story, mission["map_index"])
        for mission, story in zip(definitions, ORIGINAL_CAMPAIGN_STORIES)
    )


def bind_original_campaign(args):
    """Select all source missions, not a reduced handcrafted native story.

    Validate against the living Unity mission catalog before authoring.
    This is only source selection; BattleCatalog still validates each
    original mission, all branch variants and physical FleetShip lineage.
    """
    definitions = load_original_campaign_catalog()
    campaign_levels = original_campaign_levels(definitions)
    expected_setups = [
        "Pluto1Anomaly", "Pluto2Reinforcements", "Pluto3Pushback",
        "Pluto4BluerPasturesCampaign", "Neptune1SeizeTheMeans",
        "Neptune2OfProduction", "Neptune3PressingForwardCampaign",
        "Titania1MinesweeperCampaign", "Titania2BeenocularsCampaign",
        "Uranus1OnTheOffensive", "Uranus2OnTheDefensive", "Uranus3ANewThreat",
    ]
    if [row["setup_method"] for row in definitions] != expected_setups:
        raise ValueError("the original campaign setup methods changed")
    if (len(args.mission) != len(campaign_levels) or
            args.player_side not in (1, 2)):
        raise ValueError(
            "the complete original campaign requires exactly twelve real "
            "native player-side mission runs, in source level order"
        )
    expected_stories = [(index, story) for index, (_, story, _)
                        in enumerate(campaign_levels, 1)]
    if args.mission_story and args.mission_story != expected_stories:
        raise ValueError(
            "--original-campaign cannot omit, reorder or rename an original mission story"
        )
    args.mission_story = expected_stories
    # Preserve the original per-LevelOptions scout report in the native
    # campaign catalog. These are campaign presentation data, independent
    # of the physical scene snapshot and battle simulation.
    args.original_campaign_levels = load_original_campaign_levels()


def read(path: Path) -> dict:
    value = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"expected JSON object: {path}")
    return value


def infer_original_campaign_player_side(run_paths: list[Path]) -> int:
    """Use the authored human side in the source Level snapshots.

    A native campaign generated from a persisted Unity save may put the
    human on either side. The scene already records that identity; defaulting
    the publisher to Bee side silently rejects valid side-2 saves.
    """
    sides = set()
    for run_path in run_paths:
        run = read(run_path)
        levels = run.get("levels")
        if (not isinstance(levels, list) or len(levels) != 1 or
                not isinstance(levels[0], dict) or
                not isinstance(levels[0].get("scene"), str)):
            raise ValueError(
                f"cannot infer original campaign player side from {run_path}"
            )
        scene_path = (run_path.parent / levels[0]["scene"]).resolve(strict=True)
        scene = read(scene_path)
        human_side = scene.get("human_side")
        local_side = scene.get("local_player_side")
        if (type(human_side) is not int or human_side not in (1, 2) or
                (local_side is not None and
                 (type(local_side) is not int or local_side != human_side))):
            raise ValueError(
                f"authored original campaign scene has inconsistent player side: {scene_path}"
            )
        sides.add(human_side)
    if len(sides) != 1:
        raise ValueError(
            "original campaign scenes must agree on their source human side; "
            "set --player-side only after resolving the authored saves"
        )
    return sides.pop()


def same_point(actual, expected) -> bool:
    return (isinstance(actual, list) and len(actual) == 2 and
            isinstance(expected, (list, tuple)) and len(expected) == 2 and
            all(type(a) in (int, float) and type(b) in (int, float) and
                abs(a - b) <= 0.00001
                for a, b in zip(actual, expected)))


def mining_fields_match_source(scene: dict, source_file: str,
                               setup_method: str, expected_count: int) -> bool:
    """Match a mission's code-positioned ore fields exactly."""
    fields = scene.get("mining_asteroids")
    expected = load_mining_field_positions(
        source_file, setup_method, expected_count
    )
    return (isinstance(fields, list) and len(fields) == len(expected) and
            all(sum(same_point(field.get("position"), point)
                    for field in fields if isinstance(field, dict)) == 1
                for point in expected))


def selected_wave_ids(wave):
    if not isinstance(wave, dict) or (
            "squad_item_ids" in wave and "saved_squad_ids" in wave):
        return None
    field = "saved_squad_ids" if "saved_squad_ids" in wave else "squad_item_ids"
    selected = wave.get(field)
    return selected if isinstance(selected, list) else None


def source_wave_types(wave, squads, ships, bee_side, roster=None):
    """SavedSquad type sequence, preserving mixed veteran compositions.

    Campaign selectors may name a persistent SavedSquad absent from the
    captured live Level. The schema 70 roster supplies its real members.
    """
    groups = source_wave_groups(wave, squads, ships, bee_side, roster)
    if groups is None:
        return None
    return [types[0] if len(set(types)) == 1 else None for types in groups]


def source_wave_groups(wave, squads, ships, bee_side, roster=None):
    """Return each selected squad's real member type sequence."""
    selected_ids = selected_wave_ids(wave)
    if selected_ids is None:
        return None
    saved_ids = "saved_squad_ids" in wave
    groups = []
    seen = set()
    for squad_id in selected_ids:
        if not saved_ids:
            squad = squads.get(squad_id)
            if squad is None or squad.get("side") != bee_side:
                return None
            members = squad_members(squad)
            selected = [ships.get(ship_id) for ship_id in members]
            if not members or any(ship_id in seen for ship_id in members) or any(
                    ship is None or ship.get("side") != bee_side for ship in selected):
                return None
            seen.update(members)
            groups.append([ship["ship_type"] for ship in selected])
            continue
        squad = roster.get(squad_id) if isinstance(roster, dict) else None
        if (squad is None or squad.get("side") != bee_side or
                squad.get("is_loaded_into_level") is not False):
            return None
        members = [ship for ship in squad.get("ships", [])
                   if isinstance(ship, dict) and ship.get("is_dead") is False]
        member_ids = [ship.get("fleet_ship_id") for ship in members]
        if (not members or any(type(member_id) is not int
                               for member_id in member_ids) or
                any(member_id in seen for member_id in member_ids)):
            return None
        seen.update(member_ids)
        groups.append([ship["ship_type"] for ship in members])
    return groups


def source_types_in_order(actual, required) -> bool:
    if actual is None:
        return False
    remaining = iter(required)
    return all(kind is not None and
               any(expected == kind for expected in remaining)
               for kind in actual)


def titania_beenoculars_lane_matches_source(wave: dict, bounds: dict) -> bool:
    """Original GetTitania2OffMapEntry: side/bottom edges only, 80 units
    outside and 28 inside the level, with 24-unit tangent margins.
    Obstacle scanning changes the tangent, never these physical edges.
    """
    if not isinstance(bounds, dict):
        return False
    minimum, maximum = bounds.get("min"), bounds.get("max")
    spawn, entry = wave.get("spawn"), wave.get("entry")
    if any(not isinstance(point, list) or len(point) != 2 or
           any(type(v) not in (int, float) or
               not -float("inf") < v < float("inf") for v in point)
           for point in (minimum, maximum, spawn, entry)):
        return False

    def close(left, right):
        return abs(left - right) <= 0.001

    left = (close(spawn[0], minimum[0] - 80) and
            close(entry[0], minimum[0] + 28) and
            close(spawn[1], entry[1]) and
            minimum[1] + 24 <= entry[1] <= maximum[1] - 24)
    right = (close(spawn[0], maximum[0] + 80) and
             close(entry[0], maximum[0] - 28) and
             close(spawn[1], entry[1]) and
             minimum[1] + 24 <= entry[1] <= maximum[1] - 24)
    bottom = (close(spawn[1], minimum[1] - 80) and
              close(entry[1], minimum[1] + 28) and
              close(spawn[0], entry[0]) and
              minimum[0] + 24 <= entry[0] <= maximum[0] - 24)
    return left or right or bottom


def titania_beenoculars_waves_match_source(scene: dict, level: dict) -> bool:
    """The original Titania II timed Bee counterattack, including the
    additional 15–405 second enhancement callbacks. All emitted hulls
    remain in the same physical CombatWorld and source SavedSquads.

    Fleet depletion is not patched with invented replacements: a missing
    SavedSquad selection is an empty physical callback, not a new hull.
    """
    # Unity AddTitania2BeeWave routes every selected squad separately.
    # Compare the ordered per-timer ship classes while preserving the
    # original independent physical squad identities.
    opening_source_types, source_timed_waves, source_survival_durations = \
        load_titania_beenoculars_waves()
    expected = {second: list(types)
                for second, types in source_timed_waves.items()}
    expected.update({
        int(wave["after_seconds"]): list(wave["ship_types"])
        for wave in load_titania_beenoculars_enhancement_waves()
    })
    waves = level.get("reinforcements")
    if not isinstance(waves, list):
        return False
    squads = {
        squad["item_id"]: squad for squad in scene.get("squads", [])
        if isinstance(squad, dict) and type(squad.get("item_id")) is int
    }
    ships = {
        ship["entity_id"]: ship for ship in scene.get("ships", [])
        if isinstance(ship, dict) and type(ship.get("entity_id")) is int
    }
    by_second = {}
    reserved_squads = set()
    for wave in waves:
        if not isinstance(wave, dict) or (
                set(wave) - {"after_seconds", "squad_item_ids", "saved_squad_ids", "spawn", "entry"}):
            return False
        delay = wave.get("after_seconds")
        if type(delay) not in (float, int) or not 0 < delay < float("inf"):
            return False
        second = 0 if abs(delay - 0.1) <= 0.0001 else round(delay)
        if (second != 0 and second not in expected) or (
                second == 0 and abs(delay - 0.1) > 0.0001) or (
                second != 0 and abs(delay - second) > 0.0001):
            return False
        for point in ("spawn", "entry"):
            coords = wave.get(point)
            if (not isinstance(coords, list) or len(coords) != 2 or
                    any(type(x) not in (int, float) or
                        not -float("inf") < x < float("inf")
                        for x in coords)):
                return False
        if not titania_beenoculars_lane_matches_source(
                wave, scene.get("bounds")):
            return False
        group = selected_wave_ids(wave)
        selector = "saved_squad_ids" if "saved_squad_ids" in wave else "squad_item_ids"
        if not isinstance(group, list) or any(
                type(squad_id) is not int or (selector, squad_id) in reserved_squads
                for squad_id in group):
            return False
        reserved_squads.update((selector, squad_id) for squad_id in group)
        types = source_wave_types(
            wave, squads, ships, scene.get("bee_side"),
            {squad.get("saved_squad_id"): squad
             for squad in scene.get("saved_squad_roster", [])
             if isinstance(squad, dict)},
        )
        if types is None:
            return False
        by_second.setdefault(second, []).extend(types)
    # Unity schedules its four opening SavedSquads as immediate off-map
    # reinforcement callbacks before starting the survival clock.
    opening_types = by_second.pop(0, [])
    return (opening_types == list(opening_source_types) and
            all(source_types_in_order(by_second.get(second, []), types)
                for second, types in expected.items()) and
            set(by_second) == set(expected))


def neptune_production_waves_match_source(scene: dict, level: dict) -> bool:
    """Validate source-timed arrivals against the actual saved HiveMind fleet."""
    waves = level.get("reinforcements")
    homes = scene.get("starting_positions")
    ai_side = scene.get("bee_side")
    if (not isinstance(waves, list) or len(waves) < 4 or
            not isinstance(homes, list) or len(homes) != 2 or
            ai_side not in (1, 2)):
        return False
    home = homes[ai_side - 1]
    if isinstance(home, dict):
        home = [home.get("x"), home.get("y")]
    if (not isinstance(home, list) or len(home) != 2 or
            any(type(value) not in (int, float) for value in home)):
        return False
    spawn = [home[0] + 100, home[1]]
    source_squads = {squad.get("item_id"): squad
                     for squad in scene.get("squads", [])
                     if isinstance(squad, dict)}
    source_ships = {ship.get("entity_id"): ship
                    for ship in scene.get("ships", [])
                    if isinstance(ship, dict)}
    source_roster = {row.get("saved_squad_id"): row
                     for row in scene.get("saved_squad_roster", [])
                     if isinstance(row, dict)}
    allowed_types = set(load_neptune_production_wave_types())
    opening = ([14, 14, 15, 15], [14, 21, 15, 15],
               [14, 21, 21, 15, 15, 22, 22, 22],
               [14, 21, 21, 15, 15, 22, 22, 22, 16, 16])
    selected, times = set(), []
    for index, wave in enumerate(waves):
        if (not isinstance(wave, dict) or set(wave) - {
                "after_seconds", "squad_item_ids", "saved_squad_ids",
                "spawn", "entry", "repeat_after_seconds"} or
                type(wave.get("after_seconds")) not in (int, float) or
                not same_point(wave.get("spawn"), spawn) or
                not same_point(wave.get("entry"), home)):
            return False
        when = wave["after_seconds"]
        due = 120 * (index + 1) if index < 4 else 480 + 60 * (index - 3)
        if abs(when - due) > 0.0001:
            return False
        types = source_wave_types(
            wave, source_squads, source_ships, ai_side, source_roster,
        )
        ids = selected_wave_ids(wave)
        if (types is None or ids is None or
                any(type(saved_id) is not int or saved_id <= 0 or saved_id in selected
                    for saved_id in ids) or
                any(ship_type not in allowed_types for ship_type in types)):
            return False
        selected.update(ids)
        if index < 4 and not source_types_in_order(types, opening[index]):
            return False
        repeat = wave.get("repeat_after_seconds")
        if repeat is not None:
            if (index != len(waves) - 1 or types or
                    type(repeat) not in (int, float) or repeat != 60):
                return False
        elif index == len(waves) - 1 and not types:
            return False
        times.append(when)
    return len(set(times)) == len(times)


def trained_opponent(run_path: Path, run: dict, scene_path: Path,
                     player_side: int) -> dict:
    """Allow only a checkpoint-pinned challenge from the native publisher.

    A raw policy training scene is not itself a safe campaign mission:
    it may still control the human side, have stale group participants or
    point at an unevaluated model. The challenge receipt proves that those
    ownership changes came from the verified native selection boundary.
    """
    provenance_path = run_path.parent / "challenge-receipt.json"
    source = read(provenance_path)
    if (source.get("kind") != "native_policy_human_challenge" or
            source.get("run_sha256") != file_sha256(run_path) or
            source.get("scene_sha256") != file_sha256(scene_path) or
            source.get("player_side") != player_side or
            source.get("opponent_side") != 3 - player_side):
        raise ValueError("policy campaign mission needs a matching verified challenge receipt")
    selection_path = Path(source["selection_receipt"]).resolve(strict=True)
    if file_sha256(selection_path) != source.get("selection_receipt_sha256"):
        raise ValueError("native policy selection receipt changed after challenge publication")
    receipt, selected, learner_slot, original_run_path = selected_run(selection_path)
    challenge_manifest = existing_path(run_path, run.get("model_manifest"))
    selected_manifest = existing_path(
        original_run_path, selected.get("model_manifest")
    )
    checkpoint_sha = (
        receipt["selected"]["checkpoint_sha256"]
        if "selected" in receipt else receipt["checkpoint_sha256"]
    )
    selected_manifest_sha = (
        receipt["selected"]["manifest_sha256"]
        if "selected" in receipt else receipt["manifest_sha256"]
    )
    packaged = source.get("packaged_model")
    if packaged is None:
        # Original nonportable challenges bind the exact source manifest.
        manifest_verified = challenge_manifest == selected_manifest
    else:
        # Standalone portable challenges replace the original manifest's
        # machine-local checkpoint paths. The challenge receipt pins BOTH
        # the selected original and the fully rebased playable manifest,
        # while individual checkpoint bytes are verified during repackaging.
        manifest_verified = (
            isinstance(packaged, dict) and
            packaged.get("original_manifest_sha256") == selected_manifest_sha and
            packaged.get("packaged_manifest") == run.get("model_manifest") and
            packaged.get("packaged_manifest_sha256") ==
                file_sha256(challenge_manifest) and
            isinstance(packaged.get("model_slots"), list) and
            any(isinstance(slot, dict) and
                slot.get("slot") == learner_slot and
                slot.get("sha256") == checkpoint_sha
                for slot in packaged["model_slots"])
        )
    if (source.get("selected_checkpoint_sha256") != checkpoint_sha or
            source.get("learner_slot") != learner_slot or
            not manifest_verified):
        raise ValueError("campaign opponent model differs from the verified training selection")
    return {
        "challenge_receipt": str(provenance_path),
        "challenge_receipt_sha256": file_sha256(provenance_path),
        "selected_checkpoint_sha256": checkpoint_sha,
        "selected_learner_slot": learner_slot,
        "selected_model_manifest_sha256": selected_manifest_sha,
        "source_model_manifest_sha256": file_sha256(challenge_manifest),
    }



def source_hivemind_authority(squad: dict, captured: bool) -> dict:
    """Normalize only source authority evidence, never synthesize a server AI."""
    if not isinstance(squad, dict):
        raise ValueError("Original HiveMind squad is malformed")
    if not captured:
        return squad.get("hivemind")
    identifier = squad.get("opponent_id_decimal")
    if (not isinstance(identifier, str) or
            not identifier.isdecimal() or
            len(identifier) > 20 or
            int(identifier) > (1 << 64) - 1 or
            str(int(identifier)) != identifier):
        raise ValueError("Original Unity HiveMind squad opponent ID was not captured")
    return {
        "opponent_id": int(identifier),
        "hivemind_controlled": squad.get("is_hivemind_controlled"),
        "immobile": squad.get("is_immobile"),
    }


def source_campaign_hivemind_ready(run: dict) -> bool:
    """Accept a source campaign's saved-profile binding or an explicit live config."""
    if run.get("campaign_hivemind_profile") is True:
        return run.get("hivemind") is None
    network = run.get("hivemind")
    return (isinstance(network, dict) and
            network.get("issue_source_commands") is True and
            network.get("reconnect_game_id") is None)


def source_authored_campaign_mission(scene: dict, run: dict,
                                     story: str | None) -> None:
    """Move native source-level story mechanics into the campaign Level."""
    mission_id = run.get("source_campaign_mission_id")
    if mission_id is None:
        return
    catalog_mission = (
        load_original_campaign_catalog()[mission_id]
        if type(mission_id) is int and 0 <= mission_id < 12 else None
    )
    if catalog_mission is None:
        source_identity_matches = False
    elif "source_level_options_id" in scene:
        # Database-authored Levels preserve the account's saved title, and
        # native_campaign_source adapts them to the older scene schema before
        # packaging. The stable source ID is the campaign identity; the
        # campaign catalog owns the native display title.
        source_identity_matches = scene.get("source_level_options_id") == mission_id
    elif scene.get("native_game_schema") == 1:
        # The collection author keeps the checked-in GameScene intact while
        # its campaign-specific source ID remains on the run. These scenes
        # preserve the user's saved title, so verify the authored planet.
        source_identity_matches = scene.get("map_background") == (
            "pluto", "neptune", "titania", "uranus",
        )[catalog_mission["map_index"]]
    else:
        source_identity_matches = scene.get("level_name") == catalog_mission["name"]
    # A collection-authored source mission is a one-Level run whose local
    # Level ID is always 1. Older campaign scene authoring assigned the
    # campaign ordinal instead. The durable source mission ID above is the
    # identity across both forms.
    level_id = run["levels"][0].get("level_id")
    if (catalog_mission is None or
            level_id not in (1, mission_id + 1) or
            not source_identity_matches):
        raise ValueError(
            "native campaign run and scene have mismatched source mission identities "
            f"(mission={mission_id!r}, level={level_id!r}, "
            f"scene_source={scene.get('source_level_options_id')!r}, "
            f"scene_title={scene.get('level_name')!r})"
        )
    if story is None:
        return
    if story != ORIGINAL_CAMPAIGN_STORIES[mission_id]:
        raise ValueError("native campaign source mission does not match its original story")
    native = scene.get("mission")
    if native is None:
        return
    if not isinstance(native, dict):
        raise ValueError("native source campaign mission mechanics are malformed")
    level = run["levels"][0]
    mechanics = copy.deepcopy(native)
    mechanics.pop("campaign_dialogue", None)
    mechanics.pop("target_ship", None)

    waves = mechanics.get("reinforcements")
    if waves is not None:
        if not isinstance(waves, list):
            raise ValueError("native source campaign reinforcements are malformed")
        normalized_waves = []
        for wave in waves:
            if not isinstance(wave, dict) or not isinstance(wave.get("activation"), dict):
                raise ValueError("native source campaign wave activation is malformed")
            activation = wave["activation"]
            if len(activation) != 1:
                raise ValueError("native source campaign wave activation must have one trigger")
            if "OnCampaignCue" in activation:
                normalized = {"on_campaign_cue": activation["OnCampaignCue"]}
            elif "AfterSeconds" in activation:
                normalized = {"after_seconds": activation["AfterSeconds"]}
            else:
                raise ValueError("native source campaign wave has an unsupported trigger")
            normalized.update({key: copy.deepcopy(value) for key, value in wave.items()
                               if key != "activation"})
            # The native scene schema carries both selectors as arrays;
            # the campaign Level contract uses exactly one selector.
            if (normalized.get("squad_item_ids") == [] and
                    normalized.get("saved_squad_ids")):
                normalized.pop("squad_item_ids")
            if (normalized.get("saved_squad_ids") == [] and
                    normalized.get("squad_item_ids")):
                normalized.pop("saved_squad_ids")
            if (normalized.get("squad_item_ids") == [] and
                    normalized.get("saved_squad_ids") == []):
                normalized.pop("squad_item_ids")
            normalized_waves.append(normalized)
        mechanics["reinforcements"] = normalized_waves

    queues = mechanics.get("scripted_queues")
    if queues is not None:
        if not isinstance(queues, list):
            raise ValueError("native source campaign command queues are malformed")
        normalized_queues = []
        for queue in queues:
            if not isinstance(queue, dict) or not isinstance(queue.get("orders"), list):
                raise ValueError("native source campaign command queue is malformed")
            source_activation = queue.get("activation")
            if source_activation == "Immediate":
                activation = {"kind": "immediate"}
            elif isinstance(source_activation, dict) and len(source_activation) == 1:
                if "OnCampaignCue" in source_activation:
                    activation = {"kind": "on_campaign_cue",
                                  "cue": source_activation["OnCampaignCue"]}
                elif "AfterSeconds" in source_activation:
                    activation = {"kind": "after_seconds",
                                  "seconds": source_activation["AfterSeconds"]}
                else:
                    raise ValueError("native source campaign queue has an unsupported trigger")
            else:
                raise ValueError("native source campaign queue activation is malformed")
            orders = []
            for order in queue["orders"]:
                if not isinstance(order, dict) or len(order) != 1:
                    raise ValueError("native source campaign order must have one action")
                name, fields = next(iter(order.items()))
                if not isinstance(name, str) or not isinstance(fields, dict):
                    raise ValueError("native source campaign order is malformed")
                kind = re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()
                orders.append({"kind": kind, **copy.deepcopy(fields)})
            normalized_queues.append({
                **{key: copy.deepcopy(value) for key, value in queue.items()
                   if key not in ("activation", "orders")},
                "activation": activation,
                "orders": orders,
            })
        mechanics["scripted_queues"] = normalized_queues

    for key, value in mechanics.items():
        existing = level.get(key)
        if isinstance(existing, dict) and isinstance(value, dict):
            # The physical scene and single-mission run are authored by
            # separate source adapters. Preserve run-side defaults such as
            # the extraction activation radius when the scene's older
            # campaign contract does not carry that field, while still
            # rejecting disagreement on fields both sources define.
            merged = copy.deepcopy(existing)
            for field, source_value in value.items():
                if field in merged and merged[field] != source_value:
                    raise ValueError(
                        f"source campaign scene and run disagree on {key}.{field} "
                        f"for mission {mission_id}"
                    )
                merged[field] = copy.deepcopy(source_value)
            level[key] = merged
        else:
            if key in level and existing != value:
                raise ValueError(
                    f"source campaign scene and run disagree on {key} "
                    f"for mission {mission_id}"
                )
            level[key] = value
    # Mission mechanics now have one owner: the packaged campaign Level.
    scene.pop("mission", None)


def input_mission(run_path: Path, player_side: int,
                  story: str | None = None,
                  require_career_fleet: bool = True) -> tuple[dict, dict, dict]:
    run = read(run_path)
    levels = run.get("levels")
    # A zero player side is reserved for the non-career Fish Tank.
    spectator = player_side == 0 and not require_career_fleet
    episodes = run.get("episodes_per_world")
    inline_stage = (
        isinstance(run.get("native_stage"), dict) and
        run.get("collision_matrix") is None and
        run.get("stage_palette") is None
    )
    legacy_stage = (
        run.get("native_stage") is None and
        all(isinstance(run.get(key), str) and run[key]
            for key in ("collision_matrix", "stage_palette"))
    )
    if (not isinstance(levels, list) or len(levels) != 1 or
            not isinstance(levels[0], dict) or
            type(episodes) is not int or not 1 <= episodes <= (64 if spectator else 1) or
            not (inline_stage or legacy_stage) or
            run.get("model_updates") or
            run.get("recover_notifications") or
            run.get("recover_outcome_journals")):
        raise ValueError(
            f"campaign mission needs a single offline authored native Level: {run_path}"
        )
    scene_name = levels[0].get("scene")
    if not isinstance(scene_name, str) or not scene_name:
        raise ValueError("native campaign mission has no scene path")
    scene_path = (run_path.parent / scene_name).resolve(strict=True)
    scene = read(scene_path)
    if (scene.get("native_game_schema") == 1 and
            isinstance(run.get("run_id"), str) and
            run["run_id"].startswith("native-fleet-") and
            run["levels"][0].get("native_layout")):
        # Native fleet skirmishes are archived compactly, with genuine
        # source-ship clones and (now) multi-ship squad composition in
        # their immutable Level layout. Reuse the EXACT same materializer
        # as the playable-game-to-PPO publisher: a campaign must save and
        # replay the full physical fleet, not only its two template hulls.
        # No separate ship stats, combat simulation or roster interpreter.
        scene, run, _ = materialize_native_fleet_layout(scene, run)
    source_authored_campaign_mission(scene, run, story)
    # The original Fish Tank has no player. Both factions receive real
    # HiveMind requests through the same command owner as ordinary play.
    if spectator:
        timeout = levels[0].get("game_timeout_seconds")
        if episodes > 1 and (
                type(timeout) not in (int, float) or not math.isfinite(timeout) or timeout <= 0):
            raise ValueError("Fish Tank series requires a positive finite timeout for each battle")
        squads = scene.get("squads")
        ships = scene.get("ships")
        hive = run.get("hivemind")
        original_snapshot = (
            scene.get("native_game_schema") is None and
            scene.get("schema_version") == 35
        )
        if (not (scene.get("native_game_schema") == 1 or original_snapshot) or
                scene.get("local_player_side") is not None or
                (original_snapshot and
                 (scene.get("targeting_context") or {}).get("has_player") is not False) or
                scene.get("activate_hivemind") is not True or
                scene.get("activate_fog_of_war") is True or
                not isinstance(scene.get("starting_positions"), list) or
                len(scene["starting_positions"]) != 2 or
                type(scene.get("hivemind_initial_command_delay_seconds", 0)) is not int or
                scene.get("hivemind_initial_command_delay_seconds", 0) < 0 or
                scene.get("policy_gameplay") is True or
                (original_snapshot and
                 scene.get("has_policy_episode") is not False) or
                (not original_snapshot and
                 scene.get("policy_episode") is not None) or
                run.get("model_manifest") is not None or
                not isinstance(hive, dict) or
                hive.get("issue_source_commands") is not True or
                hive.get("reconnect_game_id") is not None or
                not isinstance(squads, list) or not isinstance(ships, list) or
                not squads or not ships or
                scene.get("bee_side") not in (1, 2) or
                scene.get("human_side") != 3 - scene["bee_side"] or
                any(not isinstance(ship, dict) or
                    ship.get("side") not in (1, 2) or
                    ship.get("user_controlled") is True or
                    ship.get("policy") is not None or
                    (original_snapshot and ship.get("has_bound_policy") is True)
                    for ship in ships) or
                any(not isinstance(squad, dict) or
                    squad.get("side") not in (1, 2) or
                    squad.get("user_controlled") is True or
                    squad.get("can_accept_input") is True or
                    not isinstance(source_hivemind_authority(
                        squad, original_snapshot), dict) or
                    source_hivemind_authority(
                        squad, original_snapshot).get("hivemind_controlled") is not True or
                    type(source_hivemind_authority(
                        squad, original_snapshot).get("opponent_id")) is not int or
                    source_hivemind_authority(
                        squad, original_snapshot)["opponent_id"] <= 0 or
                    type(source_hivemind_authority(
                        squad, original_snapshot).get("immobile")) is not bool
                    for squad in squads) or
                {squad["side"] for squad in squads} != {1, 2} or
                {ship["side"] for ship in ships} != {1, 2}):
            raise ValueError(
                "Fish Tank requires an original two-faction native scene, "
                "both sides HiveMind-owned, with no player or policy agents"
            )
        physical_bounds = ({
            key: [scene[key]["x"], scene[key]["y"]] for key in ("min", "max")
        } if original_snapshot else scene.get("bounds"))
        if (scene.get("stage_name") != run.get("stage_name") or
                physical_bounds != run.get("fragment_spawn", {}).get("map_bounds")):
            raise ValueError("Fish Tank source has mismatched Stage and physical bounds")
        return scene, run, {
            "source_run": str(run_path),
            "source_run_sha256": file_sha256(run_path),
            "source_scene": str(scene_path),
            "source_scene_sha256": file_sha256(scene_path),
            "player_fleet_contract": {"ships": [], "squads": []},
            "hivemind_source_opponents": sorted({
                source_hivemind_authority(squad, original_snapshot)["opponent_id"]
                for squad in squads
            }),
            "spectator": True,
            "episodes_per_world": episodes,
        }
    # Original native live-HiveMind missions are playable campaign sources,
    # provided the player side remains authoritative and the opponent is
    # owned solely by the actual BeesServer command connection. This
    # permits a complete campaign or challenge series against live HiveMind
    # without introducing a scripted stand-in or duplicate simulation.
    hivemind = run.get("hivemind")
    campaign_profile = run.get("campaign_hivemind_profile") is True
    if hivemind is not None or campaign_profile:
        # Uranus III is captured before its Carrier introduction has
        # enabled Stage.ActivateHiveMind. The native launcher explicitly
        # releases the same post-briefing gate, with source squad ownership.
        prelude = (story in ("uranus_new_threat", "uranus_on_the_offensive",
                            "uranus_on_the_defensive", "neptune_seize_means") and
                   scene.get("activate_hivemind") is False and
                   (scene.get("native_game_schema") == 1 or
                    scene.get("schema_version") == 35))
        source_mission_id = run.get("source_campaign_mission_id")
        campaign_profile_prelude = (
            campaign_profile and source_mission_id in {1, 2, 3, 4, 9, 10, 11} and
            scene.get("activate_hivemind") is False
        )
        campaign_scripted_objectives = (
            campaign_profile and source_mission_id == 8
        )
        # A genuine schema-35 Unity physical snapshot already contains
        # the original Squad.IsHiveMindControlled, Squad.IsImmobile and
        # OpponentId values. The canonical Rust importer binds these exact
        # source authority fields to NativeHiveMindSquadSource. Native game
        # scenes use the equivalent explicit squad.hivemind structure.
        legacy_physical = scene.get("schema_version") == 35 and (
            scene.get("native_game_schema") is None
        )
        if (not (scene.get("native_game_schema") == 1 or legacy_physical) or
                not source_campaign_hivemind_ready(run) or
                (scene.get("activate_hivemind") is not True and
                 not prelude and not campaign_profile_prelude) or
                not isinstance(scene.get("squads"), list) or
                not isinstance(scene.get("ships"), list) or
                any(isinstance(ship.get("policy"), dict)
                    for ship in scene["ships"])):
            raise ValueError(
                "campaign HiveMind mission requires a fresh real native "
                "source-command Game"
            )
        player_owned, remote_owned = 0, 0
        if campaign_profile:
            if (scene.get("native_game_schema") != 1 or
                    type(source_mission_id) is not int or
                    not 0 <= source_mission_id < 12 or
                    (scene.get("activate_hivemind") is False and
                     not campaign_profile_prelude)):
                raise ValueError("portable HiveMind ownership requires an original campaign Level and source prelude")
            for squad in scene["squads"]:
                side = squad.get("side")
                if side == player_side and squad.get("user_controlled") is True:
                    player_owned += 1
                elif (side == player_side and
                      campaign_profile_prelude and
                      squad.get("user_controlled") is False):
                    # Unity prelude scripts may stage player-faction squads
                    # under the level's scripted owner until its control gate
                    # opens. They remain on the source faction and are not
                    # transferred to the remote HiveMind profile.
                    continue
                elif (side == player_side and campaign_scripted_objectives and
                      squad.get("user_controlled") is False and
                      squad.get("can_accept_input") is False and
                      squad.get("saved_squad_id") in (None, 0) and
                      len(squad_members(squad)) == 1 and
                      any(ship.get("entity_id") == squad_members(squad)[0] and
                          ship.get("ship_type") == 23 and
                          ship.get("persistent_fleet") is False and
                          ship.get("user_controlled") is False
                          for ship in scene.get("ships", []))):
                    # Titania II's HumanTarget is an allied objective, not a
                    # HiveMind squad or a career-owned player squad.
                    continue
                elif side == 3 - player_side and squad.get("user_controlled") is not True:
                    remote_owned += 1
                else:
                    raise ValueError(
                        "portable HiveMind campaign has invalid source squad ownership "
                        f"(mission_id={source_mission_id}, squad={squad.get('item_id')}, "
                        f"side={side}, user_controlled={squad.get('user_controlled')})"
                    )
            if player_owned == 0:
                raise ValueError(
                    "portable HiveMind campaign needs source-owned player squads"
                )
        else:
            opponent_ids = set()
            for squad in scene["squads"]:
                source = source_hivemind_authority(squad, legacy_physical)
                if (not isinstance(source, dict) or
                        type(source.get("opponent_id")) is not int or
                        source["opponent_id"] <= 0 or
                        type(source.get("hivemind_controlled")) is not bool or
                        type(source.get("immobile")) is not bool):
                    raise ValueError("HiveMind campaign squad lacks explicit original source authority")
                opponent_ids.add(source["opponent_id"])
                if squad.get("side") == player_side:
                    if (source["hivemind_controlled"] or
                            not squad.get("user_controlled")):
                        raise ValueError("HiveMind mission must preserve campaign player ownership")
                    player_owned += 1
                elif squad.get("side") == 3 - player_side:
                    if (not source["hivemind_controlled"] or
                            squad.get("user_controlled") or
                            squad.get("can_accept_input")):
                        raise ValueError("HiveMind mission opponent requires exclusive server ownership")
                    remote_owned += 1
                else:
                    raise ValueError("HiveMind mission has an unknown player faction")
            if player_owned == 0 or remote_owned == 0 or len(opponent_ids) != 1:
                raise ValueError("HiveMind campaign requires one verified source opponent and player")
    # Migration snapshots are the original game's observed initial state.
    # Keep their original field schema for the native importer; never
    # synthesize the missing rules from a second game model.
    captured = scene.get("native_game_schema") is None
    if captured:
        if scene.get("schema_version") != 35:
            raise ValueError("campaign migration needs schema-35 source SavedSquad identities")
        bounds = {
            end: [scene[end]["x"], scene[end]["y"]] for end in ("min", "max")
        }
        targeting = scene.get("targeting_context") or {}
        if (targeting.get("has_player") is not True or
                targeting.get("user_side") != player_side or
                scene.get("has_policy_episode") is not False or
                run.get("model_manifest") is not None or
                any(has_policy(ship) for ship in scene.get("ships", []))):
            raise ValueError("campaign migration requires an ordinary player-controlled source Level")
    else:
        if scene.get("native_game_schema") != 1:
            raise ValueError("unsupported native game scene schema")
        bounds = scene.get("bounds")
    if (scene.get("stage_name") != run.get("stage_name") or
            bounds != run.get("fragment_spawn", {}).get("map_bounds") or
            not isinstance(scene.get("ships"), list) or
            not isinstance(scene.get("squads"), list)):
        raise ValueError("campaign source must contain the matching complete Unity-free game scene")
    if player_side not in (scene.get("bee_side"), scene.get("human_side")):
        raise ValueError("campaign player side is not a faction in its authored mission")
    has_model = run.get("model_manifest") is not None
    if not captured and has_model != (scene.get("policy_episode") is not None):
        raise ValueError("a native campaign policy scene requires its authentic model manifest")
    model_provenance = (trained_opponent(run_path, run, scene_path, player_side)
                        if has_model else {})
    if has_model:
        # Older authenticated challenge receipts did not yet carry the
        # explicit playable-game switch. Preserve their source hash while
        # writing the new gameplay scene into the campaign package.
        scene["policy_gameplay"] = True
        scene["local_player_side"] = player_side
    ships = {ship["entity_id"]: ship for ship in scene["ships"]
             if ship["side"] == player_side}
    if not ships:
        raise ValueError("native game needs original physical ships on the selected side")
    if require_career_fleet and not any(
            ship.get("persistent_fleet") for ship in ships.values()):
        raise ValueError("campaign needs an authored persistent player fleet")
    squads = [squad for squad in scene["squads"]
              if squad["side"] == player_side]
    # Original missions can have allied objective entities (for example
    # HumanTarget) with input deliberately disabled by their source script.
    # Require player authority for the durable fleet, not temporary allies.
    if not squads:
        raise ValueError("native game requires source player-side squads")
    if any(has_policy(ship) or
           (ship.get("persistent_fleet") and not ship.get("user_controlled"))
           for ship in ships.values()):
        raise ValueError("campaign player FleetShips must retain human control")
    if any(ship.get("persistent_fleet") and (
            not isinstance(ship.get("fleet_ship_id"), int) or
            ship["fleet_ship_id"] <= 0)
           for ship in ships.values()):
        raise ValueError("persistent fleet ships require real FleetShip identity")
    if any(not set(squad_members(squad)).issubset(ships) or
            not squad_members(squad) for squad in squads):
        raise ValueError("player squads reference unknown physical ships")
    # SavedSquad and FleetShip are career identities, not the transient
    # physical roster. Free Carrier complements and any other transient
    # mission squads still deploy in the real scene, but must never become
    # independently owned, awarded, or permanently lost account ships.
    persistent_squads = []
    assigned_fleet = set()
    for squad in squads:
        members = tuple(sorted(ships[ship_id]["fleet_ship_id"]
                        for ship_id in squad_members(squad)
                        if ships[ship_id].get("persistent_fleet")))
        if not members:
            # Ordinary post-campaign games are not a durable career.
            # Their real source squads may have authoring IDs without
            # an associated persistent FleetShip; preserve those IDs
            # unchanged rather than inventing or writing campaign saves.
            if (require_career_fleet and
                    squad.get("saved_squad_id") not in (None, 0)):
                raise ValueError("transient campaign squad cannot own a SavedSquad identity")
            continue
        # Player ownership is durable; input availability is a live mission
        # gate. Original tutorial scripts disable a player's saved squad
        # during dialogue and enable it later, so a source-valid campaign
        # squad need not accept input at the initial snapshot boundary.
        if not squad["user_controlled"]:
            raise ValueError("durable player squad must retain player ownership")
        if len(set(members)) != len(members) or assigned_fleet.intersection(members):
            raise ValueError("player FleetShip appears in multiple squad memberships")
        assigned_fleet.update(members)
        # Captured ItemId is a transient Stage allocation, not a career ID.
        saved = (squad.get("saved_squad_id") if captured else
                 squad.setdefault("saved_squad_id", squad["item_id"]))
        if type(saved) is not int or saved <= 0:
            raise ValueError("campaign SavedSquad identities must be positive")
        persistent_squads.append((saved, members))
    if len({saved for saved, _ in persistent_squads}) != len(persistent_squads):
        raise ValueError("duplicate player SavedSquad identities")
    persistent_hulls = [
        ship for ship in ships.values() if ship.get("persistent_fleet")
    ]
    if len({ship["fleet_ship_id"] for ship in persistent_hulls}) != len(persistent_hulls):
        raise ValueError("duplicate durable player FleetShip identity")
    if assigned_fleet != {ship["fleet_ship_id"] for ship in persistent_hulls}:
        raise ValueError("every durable player FleetShip must own one persistent squad")
    # Separate physical entities may legitimately use different IDs in
    # different Levels. Only the durable FleetShip/SavedSquad identities
    # and their source class/value contract persist across missions.
    canonical = {
        "ships": sorted((
            ship["fleet_ship_id"], ship["ship_type"],
            ship["max_tsv"], ship["max_health"],
        ) for ship in persistent_hulls),
        "squads": sorted(persistent_squads),
    }
    return scene, run, {
        "source_run": str(run_path),
        "source_run_sha256": file_sha256(run_path),
        "source_scene": str(scene_path),
        "source_scene_sha256": file_sha256(scene_path),
        "player_fleet_contract": canonical,
        "hivemind_source_opponent": None if hivemind is None
            else next(iter(opponent_ids)),
        **model_provenance,
    }


# Physical class identity is independent of the transient battle entity,
# starting coordinates, player control and authored SavedSquad preferences.
# These are the fields cloned by the ONE native FleetShip installer; the
# source class must not silently become a different weapon/ability on the
# next mission. The special weapon's contact ID is runtime-allocated.
FLEET_CLASS_FIELDS = (
    "ship_type", "max_health", "max_tsv", "original_health",
    "rotation_speed_degrees_per_second", "base_speed", "height",
    "turning_radius", "size_class", "path_clearance", "sight",
    "max_weapon_range", "firepower", "ship_type_letter",
    "target_max_range", "front_offset", "combat_window_seconds",
    "is_bomber", "is_carrier_ship", "can_override_bounds",
    "turrets", "special", "special_weapon", "support_zone",
)


def captured_fleet_class_sha256(ship: dict) -> str:
    """Pin source-owned physical class fields, not transient battle state."""
    fields = (
        "ship_type", "max_health", "max_tsv", "original_health", "size_class",
        "size_pixels", "has_healing_zone", "healing_zone", "has_warp_zone",
        "warp_zone", "rotation_speed", "base_speed", "height", "turning_radius",
        "half_width", "half_height", "path_clearance", "mobile",
        "cannot_change_orders", "longest_side", "max_weapon_range", "firepower",
        "is_bomber", "is_carrier_ship", "source_sight", "special",
        "special_weapon", "turrets", "target_geometry", "weapon_rank_source",
    )
    source = {key: copy.deepcopy(ship[key]) for key in fields}
    source["special"].pop("carrier_id", None)
    source["special"].pop("offset_from_center", None)
    if isinstance(source["special_weapon"], dict):
        source["special_weapon"].pop("weapon_id", None)
    for turret in source["turrets"]:
        turret.pop("initial_rotation_degrees", None)
    source["target_geometry"].pop("bounds_latched", None)
    for key in ("fleet_owner_ship_id", "fleet_damage_done", "last_killed"):
        source["weapon_rank_source"].pop(key, None)
    # Format-specific pinning is intentional: two different source formats
    # cannot establish identical class definitions by comparing partial keys.
    return hashlib.sha256(json.dumps(
        {"captured_physical_class": source}, sort_keys=True,
        separators=(",", ":"), allow_nan=False,
    ).encode("utf-8")).hexdigest()


def native_fleet_class_sha256(ship: dict) -> str:
    """Immutable authored physical source, not a source-scene entity ID.

    Match the native GameShip serde defaults so omitted false/empty
    authoring options are equivalent to their explicit values.
    """
    defaults = {
        "is_bomber": False, "is_carrier_ship": False,
        "can_override_bounds": False, "turrets": [],
    }
    source = {
        key: copy.deepcopy(ship.get(key, defaults.get(key)))
        for key in FLEET_CLASS_FIELDS
    }
    if isinstance(source["sight"], dict):
        source["sight"].setdefault("enabled", True)
        source["sight"].setdefault("fog_radius", None)
    if isinstance(source["special_weapon"], dict):
        source["special_weapon"].pop("weapon_id", None)
    if isinstance(source["special"], dict) and source["special"].get("kind") == "striker":
        source["special"].pop("carrier_id", None)
    payload = json.dumps(source, sort_keys=True, separators=(",", ":"),
                         allow_nan=False).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()


def uranus_defensive_mining_source(scene: dict) -> bool:
    """Source Uranus2 manually places six original physical mining hulls.

    The original captured schema stores them as Obstacle.kind=mining;
    natively authored games store the same colliders as mining_asteroids.
    Both feed the ONE native MiningAsteroid world implementation.
    """
    if scene.get("native_game_schema") == 1:
        asteroids = scene.get("mining_asteroids")
    else:
        obstacles = scene.get("obstacles")
        asteroids = ([obstacle for obstacle in obstacles
                      if isinstance(obstacle, dict) and
                      obstacle.get("kind") == "mining"]
                     if isinstance(obstacles, list) else None)
    if not isinstance(asteroids, list) or len(asteroids) != 6:
        return False
    authored = list(load_mining_field_positions(
        "Scripts/Levels/Level.Campaign.Uranus2.cs",
        "Uranus2OnTheDefensive", 6,
    ))
    locations = []
    seen = set()
    for asteroid in asteroids:
        if not isinstance(asteroid, dict) or                 type(asteroid.get("entity_id")) is not int or                 asteroid["entity_id"] <= 0 or asteroid["entity_id"] in seen:
            return False
        seen.add(asteroid["entity_id"])
        position = asteroid.get("position")
        if isinstance(position, dict):
            position = [position.get("x"), position.get("y")]
        if (not isinstance(position, list) or len(position) != 2 or
                any(type(number) not in (int, float)
                    for number in position)):
            return False
        locations.append(tuple(position))
    for location in locations:
        matched = next((index for index, target in enumerate(authored)
                        if all(abs(a - b) <= 0.001
                               for a, b in zip(location, target))), None)
        if matched is None:
            return False
        authored.pop(matched)
    return not authored


def campaign(args) -> tuple[dict, dict, list[tuple[str, dict]], dict, dict, dict, dict]:
    campaign_levels = original_campaign_levels()
    title = args.title.strip()
    slug = re.sub(r"[^a-z0-9]+", "-", title.lower()).strip("-")
    if not 1 <= len(title) <= 80 or not slug:
        raise ValueError("campaign title must have 1..80 characters and an alphanumeric ID")
    if len(args.mission) < 2 or len(args.mission) > 40:
        raise ValueError("campaign needs between 2 and 40 authored native missions")
    if len(set(args.mission)) != len(args.mission):
        raise ValueError("campaign must not replay the same source run as different missions")
    outputs = []
    model_files = {}
    runtime_files = {}
    stage_files = {}
    sources = []
    missions = []
    mission_dependencies = dict(args.mission_requires)
    mission_advances = dict(args.mission_advance)
    mission_grants = dict(args.mission_grant_on)
    mission_banks = dict(args.mission_bank_on)
    mission_stories = dict(args.mission_story)
    mining_stories = {"neptune_of_production", "uranus_on_the_defensive"}

    def requires_mission(index: int, ancestor: int) -> bool:
        """Whether every configured path to index requires this ancestor."""
        pending = list(mission_dependencies.get(
            index, [index - 1] if index > 1 else []
        ))
        seen = set()
        while pending:
            required = pending.pop()
            if required == ancestor:
                return True
            if required in seen:
                continue
            seen.add(required)
            pending.extend(mission_dependencies.get(
                required, [required - 1] if required > 1 else []
            ))
        return False

    # Read knowledge discoveries and their outcome gates from the actual
    # Unity ending methods, then associate them with the canonical story IDs.
    source_codex = load_original_campaign_codex_awards()
    source_freeplay = load_original_campaign_freeplay_awards()
    source_mode_unlocks = load_original_campaign_mode_unlocks()
    source_advances = load_original_campaign_advance_conditions()
    source_mineral_collection_missions = \
        load_original_campaign_mineral_collection_missions()
    source_defeat_retirements = load_original_campaign_defeat_fleet_retirements()
    source_score_gates = load_original_campaign_score_victory_gates()
    source_skip_targets = load_original_campaign_defeat_skip_targets()
    source_shop_awards = load_original_campaign_shop_unlocks()
    source_grant_conditions = load_original_campaign_fleet_grant_conditions()
    source_fleet_awards = load_original_campaign_fixed_fleet_awards()
    if args.original_campaign:
        source_buildable = {
            kind for rows in source_shop_awards.values() for kind, _ in rows
        }
        args.shop_types = sorted(set(args.shop_types) |
                                set(load_original_campaign_initial_shop_types()) |
                                source_buildable)
    source_evacuation_tiers = load_pluto_evacuation_reward_tiers()
    _, _, titania_survival_durations = load_titania_beenoculars_waves()
    story_codex = {
        story: list(source_codex.get(index, ()))
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    story_freeplay = {
        story: list(source_freeplay.get(index, ()))
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    story_advances = {
        story: source_advances[index - 1]
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    story_score_gates = {
        story: source_score_gates.get(index - 1, False)
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    story_grant_conditions = {
        story: source_grant_conditions.get(index - 1)
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    story_fleet_awards = {
        story: dict(source_fleet_awards.get(index - 1, ()))
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    story_evacuation_tiers = {
        "pluto_bluer_pastures": list(source_evacuation_tiers),
    }
    story_shop_awards = {
        story: list(source_shop_awards.get(index - 1, ()))
        for index, (_, story, _) in enumerate(campaign_levels, 1)
    }
    if args.original_campaign:
        # These source endings add unassigned FleetShip reserves. Their exact
        # counts and types are fully represented in the ending methods, so
        # keep them source-authored instead of requiring duplicate CLI data.
        for index, story in mission_stories.items():
            if story not in ("pluto_pushback", "neptune_seize_means"):
                continue
            if any(grant[0] == index for grant in args.victory_grant):
                continue
            args.victory_grant.extend(
                (index, kind, count, 0)
                for kind, count in story_fleet_awards[story].items()
            )
    explicit_codex = {}
    for index, kind, condition in args.mission_codex:
        explicit_codex.setdefault(index, []).append((kind, condition))
    # Advance gates feed route validation and downstream prerequisite
    # analysis as well as the serialized mission contract. Derive each
    # gate from the ending method so defeat-skip paths cannot diverge from
    # the source campaign.
    for index, story in mission_stories.items():
        source_advance = story_advances[story]
        if (index in mission_advances and
                mission_advances[index] != source_advance):
            raise ValueError(
                f"mission {index} advance condition disagrees with its Unity ending"
            )
        mission_advances[index] = source_advance
        source_grant = story_grant_conditions[story]
        if source_grant is not None:
            if (index in mission_grants and
                    mission_grants[index] != source_grant):
                raise ValueError(
                    f"mission {index} ship award condition disagrees with its Unity ending"
                )
            mission_grants[index] = source_grant
        if (story == "neptune_seize_means" and
                mission_grants.get(index, "victory") != "victory"):
            raise ValueError(f"mission {index} awards Factories only on victory")
        collects_source_minerals = (
            args.original_campaign and index - 1 in source_mineral_collection_missions
        ) or (not args.original_campaign and story in mining_stories)
        if collects_source_minerals:
            if mission_banks.get(index, "finished") != "finished":
                raise ValueError(f"mission {index} banks surviving fleet minerals on either outcome")
            mission_banks[index] = "finished"
        elif index in mission_banks:
            raise ValueError(f"mission {index} does not bank player minerals in its original ending")
    mission_outcomes = {}
    for index, prior, result in args.mission_unlock_any:
        mission_outcomes.setdefault(index, []).append((prior, result))
    # Source SetCurrentLevel defeat jumps create real skip routes. The
    # later mission accepts that genuine defeat or completion of each
    # intervening source stage; it never fabricates a successful receipt.
    story_by_source_id = {
        source_id: story for source_id, (_, story, _) in enumerate(
            campaign_levels
        )
    }
    mission_by_story = {story: index for index, story in mission_stories.items()}
    for source_id, target_id in source_skip_targets.items():
        source_story = story_by_source_id[source_id]
        target_story = story_by_source_id[target_id]
        skipped_stories = [story_by_source_id[item]
                           for item in range(source_id + 1, target_id)]
        required_stories = [source_story, *skipped_stories, target_story]
        if not all(story in mission_by_story for story in required_stories):
            continue
        source_index = mission_by_story[source_story]
        target_index = mission_by_story[target_story]
        skipped_indices = [mission_by_story[story] for story in skipped_stories]
        if not (source_index < target_index and
                all(source_index < skipped < target_index for skipped in skipped_indices)):
            raise ValueError("original campaign defeat skip missions are out of source order")
        if target_index not in mission_dependencies and target_index not in mission_outcomes:
            mission_dependencies[target_index] = []
            mission_outcomes[target_index] = [
                (source_index, "defeat"),
                *((skipped, "finished") for skipped in skipped_indices),
            ]
    shop_unlocks = dict(args.shop_unlock)
    source_shop_unlock_gates = {}
    if args.original_campaign and "pluto_anomaly" in mission_stories.values():
        for kind in story_fleet_awards["pluto_anomaly"]:
            if kind in shop_unlocks and shop_unlocks[kind]:
                raise ValueError(f"starting ship class {kind} must be available at campaign start")
            shop_unlocks[kind] = []
    for index, story in sorted(mission_stories.items()):
        awards = story_shop_awards[story]
        classes = tuple(kind for kind, _ in awards)
        if (story in ("pluto_reinforcements", "titania_beenoculars") and
                any(kind not in args.shop_types for kind in classes)):
            raise ValueError(f"mission {index} requires its original ship shop classes {classes}")
        for kind, condition in awards:
            source_shop_unlock_gates.setdefault(kind, []).append({
                "mission": f"mission-{index:03d}", "result": condition,
            })
    for kind, gates in source_shop_unlock_gates.items():
        if kind in shop_unlocks:
            source_missions = [int(gate["mission"].split("-")[-1]) for gate in gates]
            legacy_routes = [[mission] for mission in source_missions]
            if shop_unlocks[kind] not in legacy_routes:
                raise ValueError(
                    f"ship class {kind} conflicts with its original outcome-aware unlock"
                )
    variants = {
        "victory": {mission: (previous, run_path)
                    for mission, previous, run_path in args.mission_variant},
        "defeat": {mission: (previous, run_path)
                   for mission, previous, run_path in args.mission_defeat_variant},
    }
    stable_roster = None
    enemy_fleet_contract = {}
    granted_squad_origin = {}
    required_ancestors = {}
    shop_catalog = {}
    per_mission_sources = []
    per_mission_class_contracts = []

    def apply_story(index: int, scene: dict, run: dict) -> None:
        story = mission_stories.get(index)
        if story is None:
            return
        # Original CampaignMissionCatalog.MapIndex 0..3, not the
        # independently selected MapData.Location soundtrack. Even old
        # Unity captures must render the selected story's actual map.
        source_map_index = next(
            map_index for _, authored_story, map_index in campaign_levels
            if authored_story == story
        )
        source_map = ("pluto", "neptune", "titania", "uranus")[source_map_index]
        if scene.get("map_background") not in (None, source_map):
            raise ValueError(
                f"mission {index} map disagrees with original CampaignMissionCatalog"
            )
        scene["map_background"] = source_map
        level = run["levels"][0]
        # The campaign catalog owns story identity. Rebuild its dialogue
        # contract from the validated source mission below, rather than
        # rejecting the equivalent fields already derived by the Unity
        # physical-level importer.
        level["campaign_dialogue"] = None
        if story == "pluto_anomaly":
            # Source Pluto I begins with the real first player Scout
            # searching for the first Bee Honeybee. A generic AI proxy,
            # fake sight report or additional source hull cannot own the
            # encounter. Subsequent reinforcements remain source-authored.
            scouts = [ship for ship in scene.get("ships", [])
                      if isinstance(ship, dict) and ship.get("side") == args.player_side
                      and ship.get("ship_type") == 18]
            honeybees = [ship for ship in scene.get("ships", [])
                         if isinstance(ship, dict) and
                         ship.get("side") == 3 - args.player_side and
                         ship.get("ship_type") == 14]
            source_ships = {
                ship.get("entity_id"): ship for ship in scene.get("ships", [])
                if isinstance(ship, dict) and type(ship.get("entity_id")) is int
            }
            source_squads = {
                squad.get("item_id"): squad for squad in scene.get("squads", [])
                if isinstance(squad, dict) and type(squad.get("item_id")) is int
            }
            waves = level.get("reinforcements") or []
            gunship_waves = [
                wave for wave in waves if isinstance(wave, dict)
                and wave.get("on_campaign_cue") == "pluto_scout_report_complete"
                and source_wave_types(
                    wave, source_squads, source_ships, args.player_side,
                    {squad.get("saved_squad_id"): squad
                     for squad in scene.get("saved_squad_roster", [])
                     if isinstance(squad, dict)},
                ) == [13]
            ]
            gunship_squad_id = (gunship_waves[0]["squad_item_ids"][0]
                               if len(gunship_waves) == 1 else None)
            gunship_squad = source_squads.get(gunship_squad_id)
            gunship_members = (squad_members(gunship_squad)
                               if gunship_squad is not None and
                               gunship_squad.get("user_controlled") is True else [])
            gunship_id = gunship_members[0] if len(gunship_members) == 1 else None
            honeybee_owners = [
                squad for squad in source_squads.values()
                if squad.get("side") == 3 - args.player_side and
                honeybees and honeybees[0].get("entity_id") in squad_members(squad)
            ]
            gunship_attack = [
                queue for queue in level.get("scripted_queues", [])
                if isinstance(queue, dict) and
                queue.get("squad_item_id") == gunship_squad_id and
                queue.get("activation") in (
                    {"kind": "on_campaign_cue", "cue": "pluto_gunship_briefing_complete"},
                    {"kind": "on_campaign_cue", "cue": "pluto_gunship_arrived"},
                ) and any(isinstance(order, dict) and
                    order.get("kind") == "aggressive" and
                    any(order.get("enemy_squad_item_id") == honeybee.get("item_id")
                        for honeybee in honeybee_owners)
                    for order in queue.get("orders", []))
            ]
            # The original first counterattack deploys one Honeybee,
            # successive Hornet squads and two Wasp groups as the
            # commander takes Gunship control, BEFORE the first Honeybee
            # actually dies. Preserve genuine surviving source group
            # choices rather than fabricating a nine-group replacement.
            bee_side = 3 - args.player_side
            bee_waves = [
                wave for wave in waves if isinstance(wave, dict)
                and wave.get("on_campaign_cue") == "pluto_gunship_briefing_complete"
            ]
            original_formation = [14, 15, 15, 15, 14, 15, 15, 21, 21]
            homes = scene.get("starting_positions")
            home = (homes[bee_side - 1] if isinstance(homes, list)
                    and len(homes) == 2 else None)
            if isinstance(home, dict):
                home = [home.get("x"), home.get("y")]
            bee_wave_authored = (len(bee_waves) == 1 and
                isinstance(selected_wave_ids(bee_waves[0]), list) and
                1 <= len(selected_wave_ids(bee_waves[0])) <= 9 and
                source_types_in_order(
                    source_wave_types(
                        bee_waves[0], source_squads, source_ships, bee_side,
                        {squad.get("saved_squad_id"): squad
                         for squad in scene.get("saved_squad_roster", [])
                         if isinstance(squad, dict)},
                    ),
                    original_formation) and
                isinstance(home, list) and len(home) == 2 and
                all(type(value) in (int, float) for value in home) and
                same_point(bee_waves[0].get("spawn"), [home[0], home[1] + 50]) and
                same_point(bee_waves[0].get("entry"), home)
            )
            scout_owners = [
                squad for squad in source_squads.values()
                if squad.get("side") == args.player_side and
                scouts and squad_members(squad) == [scouts[0].get("entity_id")]
            ]
            scout_departures = [
                queue for queue in level.get("scripted_queues", [])
                if isinstance(queue, dict) and
                any(queue.get("squad_item_id") == squad.get("item_id")
                    for squad in scout_owners) and
                queue.get("activation") == {
                    "kind": "on_campaign_cue",
                    "cue": "pluto_honeybee_spotted",
                } and any(isinstance(order, dict) and
                    order.get("kind") == "move_to_point"
                    for order in queue.get("orders", []))
            ]
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    len(gunship_waves) != 1 or len(scout_departures) != 1 or
                    len(gunship_attack) != 1 or not bee_wave_authored or
                    gunship_id is None or
                    gunship_id in (scouts[0].get("entity_id") if scouts else None,
                                   honeybees[0].get("entity_id") if honeybees else None) or
                    len(scouts) != 1 or len(honeybees) != 1 or
                    any(type(ship.get("entity_id")) is not int or
                        ship["entity_id"] <= 0 for ship in [*scouts, *honeybees]) or
                    scouts[0]["entity_id"] == honeybees[0]["entity_id"] or
                    not any(squad.get("side") == args.player_side and
                        squad.get("user_controlled") is True and
                        scouts[0]["entity_id"] in squad_members(squad)
                        for squad in scene.get("squads", [])
                        if isinstance(squad, dict)) or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "extraction", "groups", "target_ship"))):
                raise ValueError(
                    "Pluto Anomaly requires one source Scout/Honeybee, an "
                    "authored Scout withdrawal on pluto_honeybee_spotted, "
                    "one real Gunship wave after the Scout report, "
                    "an original nine-slot Bee counterattack at Gunship handoff, "
                    "and a source Gunship approach targeting the first Honeybee"
                )
            gunship_home = homes[args.player_side - 1]
            if isinstance(gunship_home, dict):
                gunship_home = [gunship_home.get("x"), gunship_home.get("y")]
            if (not isinstance(gunship_home, list) or len(gunship_home) != 2 or
                    any(type(value) not in (int, float) or not math.isfinite(value)
                        for value in gunship_home)):
                raise ValueError("Pluto Anomaly requires a finite Human starting position")
            gunship_waves[0]["spawn"] = [gunship_home[0], gunship_home[1] - 100]
            gunship_waves[0]["entry"] = [gunship_home[0], gunship_home[1] + 40]
            gunship_attack[0]["activation"] = {
                "kind": "on_campaign_cue", "cue": "pluto_gunship_arrived",
            }
            level["campaign_dialogue"] = {
                "pluto_anomaly": {
                    "player_side": args.player_side,
                    "withdrawal_before_report": True,
                    "gunship_briefing_after_entry": True,
                    "gunship_contact_briefing": True,
                    "scout_id": scouts[0]["entity_id"],
                    "honeybee_id": honeybees[0]["entity_id"],
                    "gunship_id": gunship_id,
                }
            }
            # The original first Honeybee is the objective, not the
            # incoming Bee fleet. Its death ends this same physical game.
            level["target_ship"] = {
                "attacking_side": args.player_side,
                "target_ship_id": honeybees[0]["entity_id"],
            }
        elif story == "pluto_reinforcements":
            # Original Pluto II keeps four actual human squads but starts
            # with first-Scout-only input. The real selection of that Scout
            # is acknowledged by native gameplay, followed by player-paced
            # controls dialogue and one physical Bee counterattack.
            source_ships = {
                ship["entity_id"]: ship for ship in scene.get("ships", [])
                if isinstance(ship, dict) and type(ship.get("entity_id")) is int
            }
            source_squads = {
                squad["item_id"]: squad for squad in scene.get("squads", [])
                if isinstance(squad, dict) and type(squad.get("item_id")) is int
            }
            players = [squad for squad in source_squads.values()
                       if squad.get("side") == args.player_side and
                       squad.get("user_controlled") is True and
                       squad_members(squad)]
            composition = [[source_ships.get(member, {}).get("ship_type")
                            for member in squad_members(squad)]
                           for squad in players]
            first = players[0] if players else None
            first_id = (squad_members(first)[0] if first and
                        len(squad_members(first)) == 1 else None)
            wave_list = level.get("reinforcements") or []
            combat = [wave for wave in wave_list if isinstance(wave, dict)
                      and wave.get("on_campaign_cue") ==
                          "pluto_reinforcements_combat_ready"]
            ai_side = 3 - args.player_side
            source_formations, source_spawn = load_pluto_reinforcement_wave()
            source_size_limits = dict(source_formations)
            actual_groups = (source_wave_groups(
                combat[0], source_squads, source_ships, ai_side,
                {squad.get("saved_squad_id"): squad
                 for squad in scene.get("saved_squad_roster", [])
                 if isinstance(squad, dict)},
            ) if len(combat) == 1 else None)
            honeybees_and_hornets = (
                len(combat) == 1 and
                isinstance(selected_wave_ids(combat[0]), list) and
                isinstance(actual_groups, list) and
                1 <= len(actual_groups) <= len(source_formations) and
                source_types_in_order(
                    [group[0] if len(set(group)) == 1 and group else None
                     for group in actual_groups],
                    [ship_type for ship_type, _ in source_formations],
                ) and all(
                    bool(group) and len(set(group)) == 1 and
                    1 <= len(group) <= source_size_limits.get(group[0], 0)
                    for group in actual_groups
                )
            )
            homes = scene.get("starting_positions")
            home = (homes[ai_side - 1] if isinstance(homes, list)
                    and len(homes) == 2 else None)
            if isinstance(home, dict):
                home = [home.get("x"), home.get("y")]
            authored_entry = (
                len(combat) == 1 and isinstance(home, list) and
                same_point(combat[0].get("spawn"), source_spawn) and
                same_point(combat[0].get("entry"), home)
            )
            authored_dialogue = level.get("campaign_dialogue")
            source_dialogue_matches = authored_dialogue is None or (
                isinstance(authored_dialogue, dict) and
                set(authored_dialogue) == {"uranus_defensive"} and
                isinstance(authored_dialogue["uranus_defensive"], dict) and
                set(authored_dialogue["uranus_defensive"]) == {
                    "player_side", "has_cruiser", "met_scientists",
                    "automatic_withdrawal",
                } and
                authored_dialogue["uranus_defensive"].get("player_side") == args.player_side and
                type(authored_dialogue["uranus_defensive"].get("has_cruiser")) is bool and
                type(authored_dialogue["uranus_defensive"].get("met_scientists")) is bool and
                authored_dialogue["uranus_defensive"].get("automatic_withdrawal") is True
            )
            if (scene.get("human_side") != args.player_side or
                    scene.get("activate_hivemind") is not False or
                    not source_campaign_hivemind_ready(run) or
                    first_id is None or composition != [
                        [18], [18], [13, 13], [13, 13]] or
                    any(source_ships.get(member, {}).get("side") != args.player_side
                        for squad in players for member in squad_members(squad)) or
                    not honeybees_and_hornets or not authored_entry or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "extraction",
                         "groups", "target_ship"))):
                raise ValueError(
                    "Pluto Reinforcements requires four original player "
                    "squads, inactive initial HiveMind, and the authentic "
                    "Honeybee/Hornet wave after the Scout-selection tutorial"
                )
            level["campaign_dialogue"] = {
                "pluto_reinforcements": {
                    "player_side": args.player_side, "scout_id": first_id,
                }
            }
        elif story == "titania_beenoculars":
            objective = level.get("survival")
            target = next((ship for ship in scene.get("ships", [])
                           if isinstance(ship, dict) and
                           isinstance(objective, dict) and
                           ship.get("entity_id") == objective.get("protected_ship_id")), None)
            duration = objective.get("seconds") if isinstance(objective, dict) else None
            max_rounds = run.get("max_rounds")
            fixed_dt = scene.get("fixed_dt_seconds")
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    scene.get("activate_hivemind") is not True or
                    not source_campaign_hivemind_ready(run) or
                    not isinstance(objective, dict) or
                    objective.get("defending_side") != args.player_side or
                    type(duration) not in (int, float) or
                    duration not in titania_survival_durations or
                    not isinstance(target, dict) or
                    target.get("ship_type") != 23 or
                    target.get("side") != args.player_side or
                    type(max_rounds) is not int or max_rounds <= 0 or
                    type(fixed_dt) not in (int, float) or
                    not 0 < fixed_dt < float("inf") or
                    max_rounds * fixed_dt < duration or
                    not titania_beenoculars_waves_match_source(scene, level) or
                    any(level.get(name) is not None for name in
                        ("demolition", "escort", "extraction", "groups", "target_ship"))):
                raise ValueError(
                    "Titania Beenoculars requires the real HumanTarget base, "
                    "a 330/480 second survival route and all original "
                    "physical 60–375 second Bee counterattack waves"
                )
            level["campaign_dialogue"] = {
                "titania_beenoculars": {
                    "player_side": args.player_side,
                    "under_heavy_fire": duration == 480,
                }
            }
        elif story == "titania_minesweeper":
            # Titania I exits through the real 40x40 Zone collider at the
            # planet. It does not exist until a player hull approaches
            # within 50 units; the shared CombatWorld already owns this
            # activation and the final-ship EndKill/mission outcome.
            zone = level.get("extraction")
            waves = level.get("reinforcements")
            objects = scene.get("map_objects")
            # Native scenes own static geometry in layout.
            layout = scene.get("layout") or {}
            obstacles = {
                item.get("entity_id")
                for name in ("add_static_boxes", "add_static_polygons")
                for item in layout.get(name, [])
                if isinstance(item, dict) and
                type(item.get("entity_id")) is int
            } - set(layout.get("remove_static_ids", []))
            tanks = ([item for item in objects
                      if isinstance(item, dict) and
                      item.get("kind") == "fire_tank"]
                     if isinstance(objects, list) else [])
            tanks.extend(item for item in layout.get("add_fire_tanks", [])
                         if isinstance(item, dict))
            links = [item.get("linked_obstacle_id") for item in tanks]
            source_squads = {
                squad["item_id"]: squad for squad in scene.get("squads", [])
                if isinstance(squad, dict) and type(squad.get("item_id")) is int
            }
            source_ships = {
                ship["entity_id"]: ship for ship in scene.get("ships", [])
                if isinstance(ship, dict) and type(ship.get("entity_id")) is int
            }
            source_due, source_types, source_spawn, source_entry = \
                load_titania_minesweeper_reinforcement_wave()
            exit_center, exit_half_extents, activation_radius = \
                load_titania_minesweeper_exit_contract()
            roster = {squad.get("saved_squad_id"): squad
                      for squad in scene.get("saved_squad_roster", [])
                      if isinstance(squad, dict)}
            patrol_types = [15] * 4 + [21] * 7 + [15] * 4 + [16] * 2
            patrol_positions = (
                [([-150, -150], [-150, -150])] * 4 +
                [([-150, 150], [-150, 150])] * 3 +
                [([100, 110], [100, 110])] * 4 +
                [([100, 110], [100, 110])] * 4 +
                [([205, -35], [205, -35])] * 2
            )
            valid_wave = isinstance(waves, list) and len(waves) == 18
            selected_wave_ids_seen = set()
            if valid_wave:
                for index, wave in enumerate(waves):
                    if not isinstance(wave, dict):
                        valid_wave = False
                        break
                    ids = selected_wave_ids(wave)
                    actual_types = source_wave_types(
                        wave, source_squads, source_ships,
                        3 - args.player_side, roster,
                    )
                    if (ids is None or actual_types is None or
                            any(saved_id in selected_wave_ids_seen for saved_id in ids)):
                        valid_wave = False
                        break
                    selected_wave_ids_seen.update(ids)
                    if index < 17:
                        spawn, entry = patrol_positions[index]
                        valid_wave = (
                            type(wave.get("after_seconds")) in (int, float) and
                            abs(wave["after_seconds"] - 0.1) <= 0.0001 and
                            same_point(wave.get("spawn"), spawn) and
                            same_point(wave.get("entry"), entry) and
                            len(ids) == 1 and actual_types == [patrol_types[index]]
                        )
                    else:
                        valid_wave = (
                            type(wave.get("after_seconds")) in (int, float) and
                            abs(wave["after_seconds"] - source_due) <= 0.0001 and
                            same_point(wave.get("spawn"), source_spawn) and
                            same_point(wave.get("entry"), source_entry) and
                            len(ids) == len(source_types) and
                            actual_types == list(source_types)
                        )
                    if not valid_wave:
                        break
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    not isinstance(zone, dict) or
                    zone.get("player_side") != args.player_side or
                    zone.get("retreat_on_exit", False) is not False or
                    not same_point(zone.get("center"), exit_center) or
                    not same_point(zone.get("half_extents"), exit_half_extents) or
                    zone.get("activation_radius") != activation_radius or
                    zone.get("activation_from_center") is not True or
                    zone.get("layer") != 20 or
                    not tanks or len(set(links)) != len(links) or
                    any(type(link) is not int or link not in obstacles
                        for link in links) or
                    not valid_wave or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "groups", "target_ship"))):
                raise ValueError(
                    "Titania Minesweeper requires the original proximity-"
                    "activated center exit, linked physical Fire Tanks, "
                    "and real 90-second Hornet/Wasp/Leafcutter wave"
                )
            level["campaign_dialogue"] = {
                "titania_minesweeper": {"player_side": args.player_side}
            }
        elif story == "pluto_pushback":
            # Pluto III's authentic five-squad opponent wave has already
            # deployed when the intro releases gameplay. Require actual
            # source hulls and HiveMind rather than constructing a stand-in.
            physical = {
                ship.get("entity_id"): ship for ship in scene.get("ships", [])
                if isinstance(ship, dict) and type(ship.get("entity_id")) is int
            }
            opponent = 3 - args.player_side
            roster = {row.get("saved_squad_id"): row
                      for row in scene.get("saved_squad_roster", [])
                      if isinstance(row, dict)}
            source_wave = level.get("reinforcements") or []
            wave = source_wave[0] if len(source_wave) == 1 else None
            source_groups = source_wave_types(
                wave, {squad.get("item_id"): squad
                       for squad in scene.get("squads", [])
                       if isinstance(squad, dict)},
                physical, opponent, roster,
            ) if isinstance(wave, dict) else None
            authentic_wave = load_pluto_pushback_wave()
            source_prelude = (
                run.get("source_campaign_mission_id") == 2 and
                scene.get("activate_hivemind") is False and
                run.get("campaign_hivemind_profile") is True
            )
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    (scene.get("activate_hivemind") is not True and not source_prelude) or
                    not source_campaign_hivemind_ready(run) or
                    not source_groups or
                    not source_types_in_order(source_groups, authentic_wave) or
                    not isinstance(wave, dict) or
                    wave.get("on_campaign_cue") != "pluto_pushback_combat_ready" or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in (
                        "survival", "demolition", "escort", "extraction", "groups"
                    ))):
                raise ValueError(
                    "Pluto Pushback requires the original five-squad source "
                    "reinforcement wave, profile-owned HiveMind and ordinary elimination"
                )
            # Launcher resolves officers after persistent fleet restoration.
            level["campaign_dialogue"] = {
                "pluto_pushback": {
                    "player_side": args.player_side, "speaker_mask": 0,
                }
            }
        elif story == "neptune_seize_means":
            # Original Neptune I starts with no HiveMind command requests,
            # then releases them on emergency-rescue briefing completion.
            # Its five ore-rich asteroids remain real physical economy
            # objects in the common simulation and learning environment.
            if (scene.get("human_side") != args.player_side or
                    scene.get("activate_hivemind") is not False or
                    scene.get("activate_mining") is not True or
                    not mining_fields_match_source(
                        scene, "Scripts/Levels/Level.Campaign.Neptune.cs",
                        "Neptune1SeizeTheMeans", 5) or
                    not source_campaign_hivemind_ready(run) or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "extraction", "groups"))):
                raise ValueError(
                    "Neptune Seize the Means needs five real mining fields, "
                    "a source pre-briefing HiveMind gate and military elimination"
                )
            level["campaign_dialogue"] = {
                "neptune_seize_means": {"player_side": args.player_side}
            }
        elif story == "neptune_pressing_forward":
            # This authored story accompanies ordinary original elimination.
            # Its Factory dialogue choice is resolved after the native
            # launcher restores actual purchased/lost persistent FleetShips.
            source_roster = load_neptune_pressing_forward_wave()
            bee_side = 3 - args.player_side
            source_squads = {
                squad["item_id"]: squad for squad in scene.get("squads", [])
                if isinstance(squad, dict) and
                type(squad.get("item_id")) is int
            }
            source_ships = {
                ship["entity_id"]: ship for ship in scene.get("ships", [])
                if isinstance(ship, dict) and
                type(ship.get("entity_id")) is int
            }
            bee_squad_ids = [squad["item_id"] for squad in source_squads.values()
                             if squad.get("side") == bee_side]
            actual_roster = source_wave_types(
                {"squad_item_ids": bee_squad_ids}, source_squads, source_ships,
                bee_side,
            )
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    not source_types_in_order(actual_roster, source_roster) or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "extraction")) or
                    level.get("campaign_dialogue") is not None):
                raise ValueError(
                    "Neptune Pressing Forward needs an ordinary native human "
                    "elimination Level without another authored story or objective"
                )
            level["campaign_dialogue"] = {
                "neptune_pressing_forward": {
                    "player_side": args.player_side, "has_factory": False,
                }
            }
        elif story == "neptune_of_production":
            # The original mission mines real asteroids under attack and
            # permits retreat through the same physical extraction trigger
            # used by playable battles and native policy episodes.
            zone = level.get("extraction")
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    not isinstance(zone, dict) or
                    zone.get("player_side") != args.player_side or
                    zone.get("retreat_on_exit") is not True or
                    zone.get("layer") != 20 or
                    not same_point(zone.get("center"), [-512, 0]) or
                    not same_point(zone.get("half_extents"), [25, 128]) or
                    scene.get("activate_mining") is not True or
                    scene.get("activate_hivemind") is not True or
                    not source_campaign_hivemind_ready(run) or
                    not mining_fields_match_source(
                        scene, "Scripts/Levels/Level.Campaign.Neptune.cs",
                        "Neptune2OfProduction", 5) or
                    not neptune_production_waves_match_source(scene, level) or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort"))):
                raise ValueError(
                    "Neptune Of Production requires five real mining asteroids, "
                    "the fleet withdrawal trigger and its exact escalating "
                    "physical Bee wave schedule"
                )
            # Neptune2.StartNeptune2Waves installs a real repeating
            # sixty-second ScaledTimer after the fourth wave. Even when
            # every source SavedSquad has been consumed, that timer still
            # invokes its arrival dialogue. The native Level director owns
            # this source timer directly, so author one recurring empty
            # callback instead of expanding the timer to the run horizon.
            duration_ticks = run.get("max_rounds")
            fixed_dt = scene.get("fixed_dt_seconds")
            if (type(duration_ticks) is not int or duration_ticks <= 0 or
                    type(fixed_dt) not in (float, int) or
                    not float("inf") > fixed_dt > 0):
                raise ValueError("Neptune production needs a positive finite fixed-step battle duration")
            horizon = duration_ticks * fixed_dt
            last_authored_time = max(wave["after_seconds"]
                                    for wave in level["reinforcements"])
            if horizon <= last_authored_time:
                raise ValueError(
                    "Neptune mining mission ends before its last actual Bee wave"
                )
            next_due = 540
            while next_due <= last_authored_time + 0.0001:
                next_due += 60
            ai_side = scene["bee_side"]
            home = scene["starting_positions"][ai_side - 1]
            if isinstance(home, dict):
                home = [home["x"], home["y"]]
            if next_due < horizon - 0.0001:
                level["reinforcements"].append({
                    "after_seconds": next_due,
                    "squad_item_ids": [],
                    "spawn": [home[0] + 100, home[1]],
                    "entry": home,
                    "repeat_after_seconds": 60,
                })
            level["campaign_dialogue"] = {
                "neptune_production": {
                    "player_side": args.player_side,
                    "automatic_withdrawal": True,
                }
            }
        elif story == "uranus_on_the_offensive":
            # The original Uranus I locates the one authored Bumblebee
            # through true weapon contacts or real Scout sight, then
            # reports its hits and later death from the shared CombatWorld.
            # The crossed-out Cruiser/Fritz encounter is deliberately absent.
            enemy = [ship for ship in scene["ships"] if isinstance(ship, dict)
                     and ship.get("ship_type") == 3 and
                     ship.get("side") == 3 - args.player_side]
            if (scene.get("human_side") != args.player_side or
                    scene.get("activate_hivemind") is not False or
                    not source_campaign_hivemind_ready(run) or
                    len(enemy) != 1 or
                    type(enemy[0].get("entity_id")) is not int or
                    enemy[0]["entity_id"] <= 0 or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "extraction", "groups"))):
                raise ValueError(
                    "Uranus On the Offensive requires source-owned Bumblebee, "
                    "original pre-Carrier HiveMind gate and ordinary elimination"
                )
            level["campaign_dialogue"] = {
                "uranus_offensive": {
                    "player_side": args.player_side,
                    "bumblebee_id": enemy[0]["entity_id"],
                    # Native launch binds the actual persistent CurrentShips
                    # Factory ownership after casualty and purchase recovery.
                    "has_factory": False,
                }
            }
        elif story == "uranus_new_threat":
            authored_wave_seconds, authored_wave_types, authored_spawn_offset = \
                load_uranus_new_threat_reinforcement_wave()
            # The original Level builds a new three-hull Barge SavedSquad
            # before combat. These are real persistent FleetShips, not
            # victory prizes or a synthetic training-only rescue target.
            ships = {ship["entity_id"]: ship for ship in scene["ships"]
                     if isinstance(ship, dict) and
                     type(ship.get("entity_id")) is int}
            candidates = [
                squad for squad in scene["squads"]
                if isinstance(squad, dict) and squad.get("side") == args.player_side
                and squad.get("user_controlled") is True
                and len(squad_members(squad)) == 3
                and len(set(squad_members(squad))) == 3
                and all(ships.get(ship_id, {}).get("ship_type") == 0 and
                        ships[ship_id].get("persistent_fleet") is True
                        for ship_id in squad_members(squad))
            ]
            waves = level.get("reinforcements")
            homes = scene.get("starting_positions")
            side = scene.get("bee_side")
            ai_home = (homes[side - 1]
                       if isinstance(homes, list) and len(homes) == 2
                       and side in (1, 2) else None)
            if isinstance(ai_home, dict):
                ai_home = [ai_home.get("x"), ai_home.get("y")]
            source_squads = {
                squad["item_id"]: squad for squad in scene.get("squads", [])
                if isinstance(squad, dict) and type(squad.get("item_id")) is int
            }
            follows_60 = (
                isinstance(waves, list) and len(waves) == 1 and
                isinstance(waves[0], dict) and
                type(waves[0].get("after_seconds")) in (int, float) and
                abs(waves[0]["after_seconds"] - authored_wave_seconds) <= 0.0001 and
                isinstance(ai_home, list) and len(ai_home) == 2 and
                all(type(v) in (int, float) for v in ai_home) and
                same_point(waves[0].get("entry"), ai_home) and
                same_point(waves[0].get("spawn"),
                           [ai_home[0] + authored_spawn_offset[0],
                            ai_home[1] + authored_spawn_offset[1]]) and
                source_types_in_order(source_wave_types(
                    waves[0], source_squads, ships, side,
                    {squad.get("saved_squad_id"): squad
                     for squad in scene.get("saved_squad_roster", [])
                     if isinstance(squad, dict)},
                ),
                    authored_wave_types)
            )
            if (scene.get("human_side") != args.player_side or
                    scene.get("activate_hivemind") is not False or
                    not source_campaign_hivemind_ready(run) or
                    len(candidates) != 1 or not follows_60 or
                    level.get("campaign_dialogue") is not None or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "extraction", "groups"))):
                raise ValueError(
                    "Uranus A New Threat needs the real three-Barge SavedSquad, "
                    "pre-intro HiveMind authority and the physical 60-second wave"
                )
            # Launcher owns the post-restoration Barge command queue.
            # Publishing must not overwrite an explicitly authored order.
            level["campaign_dialogue"] = {
                "uranus_new_threat": {
                    "player_side": args.player_side,
                    "barges": squad_members(candidates[0]),
                    # The launcher resolves current surviving or reserved
                    # Cruiser ownership from the one career ledger.
                    "has_cruiser": False,
                }
            }
        elif story == "uranus_on_the_defensive":
            authored_waves, upper_spawn_offset, lower_spawn, lower_entry, \
                saved_squad_prefix_due = \
                load_uranus_defensive_reinforcement_waves()
            # Uranus II is a real mining/withdrawal encounter with six
            # timed physical Bee waves; attach its shared Level story only
            # to a source scene that actually implements those mechanics.
            # No shadow mission simulation or invented reinforcement plans.
            zone = level.get("extraction")
            waves = level.get("reinforcements")
            # Each source timer retains its independent upper/lower routes.
            # Never combine them into one oversized squad or omit the lower
            # flanking lane.
            expected = tuple((due, len(formations))
                             for due, formations in authored_waves.items())
            expected_wave_count = sum(count for _, count in expected)
            times = [wave.get("after_seconds") for wave in waves
                     if isinstance(wave, dict)] if isinstance(waves, list) else []
            valid_waves = (isinstance(waves, list) and
                           len(waves) == expected_wave_count and
                           len(times) == len(waves) and
                           all(type(time) in (int, float) and
                               time == time and 0 <= time < float("inf")
                               for time in times) and
                           all(sum(abs(time - due) <= 0.0001 for time in times) == count
                               for due, count in expected))
            if valid_waves:
                # Each later timer launches a *pair* of separate fleets.
                # Preserve the original lower route coordinates and reuse
                # the 120s upper route for every upper formation.
                upper_first = next(wave for wave in waves
                                   if abs(wave["after_seconds"] - 120.0) <= 0.0001)
                upper_spawn = upper_first.get("spawn")
                upper_entry = upper_first.get("entry")

                def same_route(wave, spawn, entry):
                    return (same_point(wave.get("spawn"), spawn) and
                            same_point(wave.get("entry"), entry))

                homes = scene.get("starting_positions")
                ai_side = scene.get("bee_side")
                ai_home = None
                if (isinstance(homes, list) and len(homes) == 2 and
                        ai_side in (1, 2)):
                    ai_home = homes[ai_side - 1]
                    if isinstance(ai_home, dict):
                        ai_home = [ai_home.get("x"), ai_home.get("y")]
                valid_waves = (
                    same_point(upper_entry, ai_home) and
                    same_point(upper_spawn,
                               [ai_home[0] + upper_spawn_offset[0],
                                ai_home[1] + upper_spawn_offset[1]])
                    and all(
                        sum(same_route(wave, upper_spawn, upper_entry)
                            for wave in waves
                            if abs(wave["after_seconds"] - due) <= 0.0001) == 1 and
                        sum(same_route(wave, lower_spawn, lower_entry)
                            for wave in waves
                            if abs(wave["after_seconds"] - due) <= 0.0001) ==
                            (count - 1)
                        for due, count in expected
                    )
                )
                # Source GetSquadByComposition(..., canHaveFewerShips,
                # canHaveMoreShips) accepts varying positive member counts
                # for every Uranus II call. Preserve ordered ship *types*
                # and independent squad identities; don't require ideal
                # sizes that the original surviving SavedSquads may lack.
                # The fifth upper route also prefixes veteran squads.
                formations = {}
                for due, authored_formations in authored_waves.items():
                    for lane_index, required in enumerate(authored_formations):
                        lane = "upper" if lane_index == 0 else "lower"
                        formations[(int(due), lane)] = required
                source_squads = {
                    squad["item_id"]: squad for squad in scene.get("squads", [])
                    if isinstance(squad, dict) and type(squad.get("item_id")) is int
                }
                source_ships = {
                    ship["entity_id"]: ship for ship in scene.get("ships", [])
                    if isinstance(ship, dict) and type(ship.get("entity_id")) is int
                }

                for wave in waves:
                    when = next((int(due) for due, _ in expected
                                 if abs(wave["after_seconds"] - due) <= 0.0001), None)
                    lane = ("upper" if same_route(wave, upper_spawn, upper_entry)
                            else "lower")
                    actual = source_wave_types(
                        wave, source_squads, source_ships, scene.get("bee_side"),
                        {squad.get("saved_squad_id"): squad
                         for squad in scene.get("saved_squad_roster", [])
                         if isinstance(squad, dict)},
                    )
                    required = formations.get((when, lane))
                    if required is None or actual is None:
                        valid_waves = False
                        break
                    # Only the original fifth upper wave can prepend
                    # previously fought SavedSquads. Require at least
                    # one surviving newly selected formation so a wholly
                    # arbitrary fleet cannot masquerade as this wave.
                    if when == saved_squad_prefix_due and lane == "upper":
                        if not actual or not any(
                                source_types_in_order(actual[start:], required)
                                for start in range(len(actual))):
                            valid_waves = False
                            break
                    elif not source_types_in_order(actual, required):
                        valid_waves = False
                        break
            if (scene.get("human_side") != args.player_side or
                    scene.get("activate_hivemind") is not False or
                    not source_campaign_hivemind_ready(run) or
                    scene.get("activate_mining") is not True or
                    not uranus_defensive_mining_source(scene) or
                    not isinstance(zone, dict) or
                    zone.get("player_side") != args.player_side or
                    zone.get("retreat_on_exit") is not True or
                    zone.get("center") != [-512, 0] or
                    zone.get("half_extents") != [25, 128] or
                    zone.get("layer") != 20 or
                    not valid_waves or
                    any(level.get(name) is not None for name in
                        ("survival", "demolition", "escort", "groups"))):
                raise ValueError(
                    "Uranus On the Defensive requires actual mining asteroids, "
                    "a player withdrawal exit and the six source timed waves"
                )
            level["campaign_dialogue"] = {
                "uranus_defensive": {
                    "player_side": args.player_side,
                    "automatic_withdrawal": True,
                    # Persistent Cruiser ownership is recomputed by native
                    # launch. The complete original route derives scientist
                    # contact from its required prior campaign missions;
                    # custom routes can still provide the explicit flag.
                    "has_cruiser": False,
                    "met_scientists": (
                        index in args.mission_scientists_met or
                        args.original_campaign and index == 11 and any(
                            story in ("neptune_pressing_forward", "titania_beenoculars") and
                            requires_mission(index, source_index)
                            for source_index, story in mission_stories.items()
                            if source_index < index
                        )
                    ),
                }
            }
        elif story == "pluto_bluer_pastures":
            source_duration, target_position, _, _, failure_damage = \
                load_pluto_bluer_pastures_contract()
            objective = level.get("survival")
            target = next((ship for ship in scene["ships"]
                           if isinstance(objective, dict) and
                           ship.get("entity_id") == objective.get("protected_ship_id")), None)
            if (scene.get("native_game_schema") != 1 or
                    scene.get("human_side") != args.player_side or
                    not isinstance(objective, dict) or
                    objective.get("defending_side") != args.player_side or
                    not isinstance(objective.get("seconds"), (int, float)) or
                    abs(objective["seconds"] - source_duration) > 0.01 or
                    target is None or target.get("ship_type") != 23 or
                    target.get("side") != args.player_side or
                    not same_point(target.get("position"), target_position) or
                    any(level.get(name) is not None for name in
                        ("demolition", "escort", "extraction"))):
                raise ValueError(
                    f"Pluto evacuation requires the native {source_duration}-second "
                    "physical HumanTarget survival mission with the source damage limit"
                )
            if ("failure_damage" in objective and
                    objective["failure_damage"] != failure_damage):
                raise ValueError("Pluto evacuation damage limit disagrees with its Unity source")
            objective["failure_damage"] = failure_damage
            if ("end_when_defenders_eliminated" in objective and
                    objective["end_when_defenders_eliminated"] is not False):
                raise ValueError("Pluto evacuation must continue after its fleet is lost")
            objective["end_when_defenders_eliminated"] = False
            if level.get("campaign_dialogue") is not None:
                raise ValueError("Pluto evacuation already has a conflicting story owner")
            level["campaign_dialogue"] = {
                "pluto_evacuation": {
                    "player_side": args.player_side,
                    "protected_ship_id": objective["protected_ship_id"],
                    # Resolved from actual post-casualty deployments by the
                    # native mission launcher, not the immutable template.
                    "speaker_mask": 0,
                }
            }

    def record_enemy_fleet_source(scene: dict) -> None:
        if not args.persist_enemy_losses:
            return
        if scene.get("policy_episode") is not None:
            raise ValueError(
                "persistent enemy FleetShips require source-owned AI or HiveMind, not policy agents"
            )
        unique = set()
        for ship in scene["ships"]:
            if ship.get("side") != 3 - args.player_side or not ship.get("persistent_fleet"):
                continue
            fleet_id = ship.get("fleet_ship_id")
            if type(fleet_id) is not int or fleet_id <= 0 or fleet_id in unique:
                raise ValueError("enemy FleetShips need unique positive persistent IDs per encounter")
            unique.add(fleet_id)
            contract = (ship["ship_type"], ship["max_tsv"], ship["max_health"])
            previous = enemy_fleet_contract.setdefault(fleet_id, contract)
            if previous != contract:
                raise ValueError(
                    f"enemy FleetShip {fleet_id} changed identity across native campaign missions"
                )

    def record_class_source(scene: dict) -> None:
        """Require each selectable game variant to supply real identical hulls."""
        class_prices = {}
        class_contracts = {}
        fingerprint = (native_fleet_class_sha256 if scene.get("native_game_schema") == 1
                       else captured_fleet_class_sha256)
        candidates = (
            (False, (ship for ship in scene["ships"] if ship.get("persistent_fleet"))),
            (True, iter(scene.get("fleet_templates", []))),
        )
        for inert, group in candidates:
            for ship in group:
                if (ship["side"] != args.player_side or
                        ship["health"] != ship["max_health"] or
                        ship["max_tsv"] <= 0 or
                        not stationary_fleet_source(ship) or
                        ship.get("mined_cargo", 0) or
                        carrier_parent_id(ship) is not None):
                    continue
                ship_type = ship["ship_type"]
                contract = fingerprint(ship)
                if ship_type == 5:
                    family = source_carrier_groups(scene, ship, inert=inert)
                    if family is None:
                        continue
                    # A Carrier shop class includes the exact source
                    # complement composition as well as the root hull.
                    # Runtime IDs and mission-specific positions are not
                    # part of the immutable purchased class.
                    # The source's transient squad/member order can change
                    # between battles without changing a Carrier's actual
                    # purchasable family. Preserve squad boundaries, but
                    # compare each same-class deck as a multiset of hulls.
                    family_contract = sorted(
                        sorted(fingerprint(child) for child in children)
                        for _, children in family
                    )
                    contract = hashlib.sha256(json.dumps([
                        contract, family_contract,
                    ], separators=(",", ":")).encode("utf-8")).hexdigest()
                class_prices.setdefault(ship_type, set()).add(ship["max_tsv"])
                class_contracts.setdefault(ship_type, set()).add(contract)
        for ship_type, prices in class_prices.items():
            shop_catalog.setdefault(ship_type, set()).update(prices)
        per_mission_sources.append(class_prices)
        per_mission_class_contracts.append(class_contracts)

    if args.original_campaign:
        # Pluto II's actual ending creates three fresh SavedSquads and
        # assigns its seven source FleetShip awards to them. Derive the
        # identity frontier and allocations from the next checked-in
        # campaign save, then publish those exact receipts on Pluto II.
        reinforcement_index = next((mission_id for mission_id, story in
                                    mission_stories.items()
                                    if story == "pluto_reinforcements"), None)
        if (reinforcement_index is not None and
                reinforcement_index < len(args.mission) and
                not any(grant[0] == reinforcement_index
                        for grant in args.victory_grant) and
                not any(grant[0] == reinforcement_index
                        for grant in args.victory_squad)):
            before_scene, _, before_provenance = input_mission(
                args.mission[reinforcement_index - 1].resolve(strict=True),
                args.player_side, "pluto_reinforcements",
            )
            after_scene, _, after_provenance = input_mission(
                args.mission[reinforcement_index].resolve(strict=True),
                args.player_side, "pluto_pushback",
            )
            before = before_provenance["player_fleet_contract"]
            after = after_provenance["player_fleet_contract"]
            before_ships = {row[0]: row for row in before["ships"]}
            after_ships = {row[0]: row for row in after["ships"]}
            before_squads = dict(before["squads"])
            after_squads = dict(after["squads"])
            added_ship_ids = set(after_ships) - set(before_ships)
            added_squad_ids = set(after_squads) - set(before_squads)
            expected_awards = story_fleet_awards["pluto_reinforcements"]
            actual_awards = {}
            for fleet_id in added_ship_ids:
                ship_type = after_ships[fleet_id][1]
                actual_awards[ship_type] = actual_awards.get(ship_type, 0) + 1
            if (before_ships.keys() - after_ships.keys() or
                    any(after_ships[fleet_id] != row
                        for fleet_id, row in before_ships.items()) or
                    any(after_squads.get(saved_id) != members
                        for saved_id, members in before_squads.items()) or
                    actual_awards != expected_awards or
                    len(added_squad_ids) != 3 or
                    any(saved_id <= max(before_squads, default=0)
                        for saved_id in added_squad_ids)):
                raise ValueError(
                    "Pluto Reinforcements next source save must contain exactly "
                    "the FleetShips and SavedSquads from its Unity ending"
                )
            squads_by_new_ship = {}
            for saved_id in added_squad_ids:
                members = set(after_squads[saved_id])
                if (not members or not members.issubset(added_ship_ids) or
                        any(fleet_id in squads_by_new_ship for fleet_id in members)):
                    raise ValueError(
                        "Pluto Reinforcements source ending assigned a reward "
                        "outside its three new SavedSquads"
                    )
                kinds = {after_ships[fleet_id][1] for fleet_id in members}
                if len(kinds) != 1:
                    raise ValueError(
                        "Pluto Reinforcements source reward squad mixes ship classes"
                    )
                for fleet_id in members:
                    squads_by_new_ship[fleet_id] = (saved_id, next(iter(kinds)))
            if set(squads_by_new_ship) != added_ship_ids:
                raise ValueError(
                    "Pluto Reinforcements source reward FleetShips lack their ending squads"
                )
            squad_types = {}
            for saved_id in added_squad_ids:
                kind = next(kind for squad_id, kind in squads_by_new_ship.values()
                            if squad_id == saved_id)
                squad_types[kind] = squad_types.get(kind, 0) + len(after_squads[saved_id])
            if squad_types != expected_awards:
                raise ValueError(
                    "Pluto Reinforcements source ending reward squad composition changed"
                )
            templates = {}
            for squad in sorted(before_scene.get("squads", []),
                                key=lambda row: row.get("saved_squad_id", 1 << 63)):
                saved_id = squad.get("saved_squad_id")
                if (squad.get("side") != args.player_side or
                        type(saved_id) is not int or saved_id <= 0 or
                        not squad.get("user_controlled")):
                    continue
                templates.setdefault(saved_id, saved_id)
            if not templates:
                raise ValueError(
                    "Pluto Reinforcements source mission has no player squad template"
                )
            new_squads = []
            new_grants = []
            for saved_id in sorted(added_squad_ids):
                members = after_squads[saved_id]
                kind = next(squads_by_new_ship[fleet_id][1]
                            for fleet_id in members)
                new_squads.append((reinforcement_index, saved_id,
                                   next(iter(templates))))
                new_grants.append((reinforcement_index, kind, len(members), saved_id))
            args.victory_squad.extend(new_squads)
            args.victory_grant.extend(new_grants)

    for index, source in enumerate(args.mission, 1):
        source_path = source.resolve(strict=True)
        scene, run, provenance = input_mission(
            source_path, args.player_side, mission_stories.get(index),
        )
        apply_story(index, scene, run)
        if (args.original_campaign and
                mission_stories.get(index) == "pluto_anomaly" and
                not any(grant[0] == index for grant in args.victory_grant) and
                not any(grant[0] == index for grant in args.victory_squad)):
            # Pluto I creates two SavedSquads in its ending from the source
            # Gunship and Scout squads, then allocates the authored ships
            # into those squads and the existing Gunship. Derive all IDs
            # from the complete source save roster, never CLI guesses.
            roster = scene.get("saved_squad_roster")
            physical = {ship.get("entity_id"): ship for ship in scene.get("ships", [])
                        if isinstance(ship, dict)}
            saved_ids = [row.get("saved_squad_id") for row in roster or []
                         if isinstance(row, dict)]
            if (source_fleet_awards.get(0) != ((13, 3), (18, 1)) or
                    not isinstance(roster, list) or
                    any(type(saved_id) is not int or saved_id <= 0
                        for saved_id in saved_ids)):
                raise ValueError("Pluto Anomaly source save lacks its complete durable squad frontier")
            template_by_type = {}
            for squad in sorted(scene.get("squads", []),
                                key=lambda row: row.get("saved_squad_id", 1 << 63)):
                saved_id = squad.get("saved_squad_id")
                if (squad.get("side") != args.player_side or
                        type(saved_id) is not int or saved_id <= 0):
                    continue
                members = [physical.get(ship_id) for ship_id in squad_members(squad)]
                kinds = {ship.get("ship_type") for ship in members
                         if isinstance(ship, dict) and ship.get("persistent_fleet")}
                if len(members) and len(kinds) == 1 and all(
                        isinstance(ship, dict) and ship.get("persistent_fleet")
                        for ship in members):
                    template_by_type.setdefault(next(iter(kinds)), saved_id)
            if 13 not in template_by_type or 18 not in template_by_type:
                raise ValueError("Pluto Anomaly source scene lacks its original Gunship and Scout squad templates")
            new_gunship_id = max(saved_ids, default=0) + 1
            new_scout_id = new_gunship_id + 1
            if new_scout_id in set(saved_ids):
                raise ValueError("Pluto Anomaly source SavedSquad frontier is exhausted")
            gunship_template = template_by_type[13]
            scout_template = template_by_type[18]
            args.victory_squad.extend((
                (index, new_gunship_id, gunship_template),
                (index, new_scout_id, scout_template),
            ))
            args.victory_grant.extend((
                (index, 13, 1, gunship_template),
                (index, 13, 2, new_gunship_id),
                (index, 18, 1, new_scout_id),
            ))
        if mission_stories.get(index) == "titania_beenoculars":
            # The captured source save identifies which Minesweeper branch
            # it represents. Author the other branch against that prior
            # mission outcome, reusing this physical scene and wave plan.
            base_duration = run["levels"][0]["survival"]["seconds"]
            if base_duration == titania_survival_durations[0]:
                alternate_outcome = "defeat"
            elif base_duration == titania_survival_durations[1]:
                alternate_outcome = "victory"
            else:
                raise ValueError(
                    "Titania Beenoculars duration disagrees with its source route"
                )
            if index not in variants[alternate_outcome]:
                variants[alternate_outcome][index] = (index - 1, None)
        if (args.original_campaign and
                mission_stories.get(index) == "titania_beenoculars" and
                not any(grant[0] == index for grant in args.victory_grant) and
                not any(grant[0] == index for grant in args.victory_squad)):
            # Titania2CampaignEndingWithCarrierUnlock creates one Carrier
            # SavedSquad only on victory. Allocate its durable identity after
            # the imported roster frontier and preserve a real player squad
            # template for the campaign award.
            roster = scene.get("saved_squad_roster")
            templates = [squad.get("saved_squad_id")
                         for squad in scene.get("squads", [])
                         if isinstance(squad, dict) and
                         squad.get("side") == args.player_side and
                         squad.get("user_controlled") is True and
                         type(squad.get("saved_squad_id")) is int and
                         squad["saved_squad_id"] > 0]
            roster_ids = [row.get("saved_squad_id") for row in roster or []
                          if isinstance(row, dict)]
            if (story_fleet_awards["titania_beenoculars"] != {5: 1} or
                    not isinstance(roster, list) or not templates or
                    any(type(saved_id) is not int or saved_id <= 0
                        for saved_id in roster_ids)):
                raise ValueError(
                    "Titania II source save lacks its Carrier award or "
                    "player SavedSquad template"
                )
            allocated_ids = [saved_id for _, saved_id, _ in args.victory_squad]
            allocated_ids.extend(saved_id for _, _, _, saved_id
                                 in args.victory_grant if saved_id > 0)
            new_saved_id = max([*roster_ids, *allocated_ids], default=0) + 1
            args.victory_squad.append((index, new_saved_id, min(templates)))
            args.victory_grant.append((index, 5, 1, new_saved_id))
        if stable_roster is None:
            stable_roster = provenance["player_fleet_contract"]
        elif provenance["player_fleet_contract"] != stable_roster:
            # Source Uranus III executes AddShipsToFleet(Barge,3) followed
            # by BuildNewSquad at mission start. Accept only this exact
            # monotonic physical fleet addition, preserving all earlier
            # career IDs and squad memberships without replay-only grants.
            old = stable_roster
            current = provenance["player_fleet_contract"]
            prior_ships = dict((row[0], row) for row in old["ships"])
            current_ships = dict((row[0], row) for row in current["ships"])
            prior_squads = dict(old["squads"])
            current_squads = dict(current["squads"])
            added_ships = set(current_ships) - set(prior_ships)
            added_squads = set(current_squads) - set(prior_squads)
            source_award_transition = False
            previous_story = mission_stories.get(index - 1)
            if previous_story in ("pluto_anomaly", "pluto_reinforcements"):
                expected = story_fleet_awards[previous_story]
                actual_types = {}
                for fleet_id in added_ships:
                    ship_type = current_ships[fleet_id][1]
                    actual_types[ship_type] = actual_types.get(ship_type, 0) + 1
                expected_squads = {
                    saved_id for mission_id, saved_id, _ in args.victory_squad
                    if mission_id == index - 1
                }
                granted = {
                    (kind, count, saved_id)
                    for mission_id, kind, count, saved_id in args.victory_grant
                    if mission_id == index - 1
                }
                owners = {}
                source_squads_match = set(current_squads) == set(prior_squads) | expected_squads
                for saved_id, members in prior_squads.items():
                    current_members = set(current_squads.get(saved_id, ()))
                    if (not set(members).issubset(current_members) or
                            not current_members - set(members) <= added_ships):
                        source_squads_match = False
                for saved_id, members in current_squads.items():
                    for fleet_id in members:
                        if fleet_id in owners:
                            source_squads_match = False
                        owners[fleet_id] = saved_id
                    if saved_id in expected_squads and not set(members).issubset(added_ships):
                        source_squads_match = False
                actual_grants = {}
                for fleet_id in added_ships:
                    owner = owners.get(fleet_id)
                    if owner is None:
                        source_squads_match = False
                        continue
                    key = (current_ships[fleet_id][1], owner)
                    actual_grants[key] = actual_grants.get(key, 0) + 1
                source_award_transition = (
                    bool(expected_squads) and actual_types == expected and
                    {(kind, count, saved_id) for (kind, saved_id), count
                     in actual_grants.items()} == granted and
                    source_squads_match and
                    len(added_ships) == sum(expected.values()) and
                    all(current_ships.get(ship_id) == ship
                        for ship_id, ship in prior_ships.items())
                )
            if source_award_transition:
                stable_roster = current
            elif (mission_stories.get(index) != "uranus_new_threat" or
                    len(added_ships) != 3 or len(added_squads) != 1 or
                    not all(current_ships.get(ship_id) == ship
                            for ship_id, ship in prior_ships.items()) or
                    not all(current_squads.get(saved_id) == members
                            for saved_id, members in prior_squads.items()) or
                    any(current_ships[ship_id][1] != 0
                        for ship_id in added_ships) or
                    set(current_squads[next(iter(added_squads))]) != added_ships):
                raise ValueError(
                    f"mission {index} changes the persistent player roster "
                    "outside source-authored campaign ending rewards or "
                    "Uranus III's original three-Barge squad addition"
                )
            else:
                stable_roster = current
        # Both ordinary and conditional battles have the same persistent
        # campaign player fleet and source-priced hull class contract.
        # Any variant lacking a purchasable/earned hull is rejected before
        # publication, never at the next attempted mission launch.
        record_enemy_fleet_source(scene)
        record_class_source(scene)
        ident = f"mission-{index:03d}"
        scene_file = f"{ident}.scene.json"
        run_file = f"{ident}.run.json"
        run = copy.deepcopy(run)
        provenance["stage_assets"] = package_stage_assets(
            source_path, run, stage_files,
        )
        if run.get("model_manifest") is not None:
            provenance["packaged_model"] = package_model_manifest(
                source_path, run, ident, outputs, model_files,
                runtime_files, provenance,
            )
        run["levels"][0]["scene"] = scene_file
        run["run_id"] = f"{slug}-{ident}"
        run["connection_checkpoint"] = f"{ident}-connection.json"
        # Every published campaign mission is a resumable physical World,
        # including after a crash before the first successful episode.
        # Reuse the native host's existing atomic checkpoint and original
        # replay/career owner; do not introduce another campaign save format.
        run["host_recovery_checkpoint"] = "native-host-checkpoint.json"
        run["notifications"] = f"{ident}-notifications.jsonl"
        run["rollout_summary"] = f"{ident}-summary.json"
        run["policy_capture"] = None
        story = mission_stories.get(index)
        mission = {
            "id": ident, "player_side": args.player_side,
            "record_fleet_stats": True, "persist_fleet_losses": True,
            "bank_player_minerals": (
                index - 1 in source_mineral_collection_missions
                if args.original_campaign else
                story is None or story in mining_stories
            ),
        }
        if args.original_campaign:
            source_level = args.original_campaign_levels[index - 1]
            mission["has_pre_level_intro"] = source_level["HasPreLevelIntro"]
            run["levels"][0]["has_squad_action_box"] = source_level["HasSquadActionBox"]
            map_name = ("Pluto", "Neptune", "Titania", "Uranus")[source_level["MapIndex"]]
            asteroid_option = source_level["AsteroidOption"]
            asteroid_label = {0: "No", 1: "Yes", 2: "Tons"}.get(asteroid_option)
            if asteroid_label is None:
                raise ValueError(f"mission {index} has unsupported source AsteroidOption")
            report = source_level["EnemyReport"]
            mission["level_details"] = "\n".join((
                f"Map: {map_name}",
                f"Obstacles: {'No' if source_level['Obstacles'] == 'No' else 'Yes'}",
                f"Asteroids: {asteroid_label}",
                f"Fog of War: {'Yes' if source_level['FogOfWar'] == 1 else 'No'}",
                f"Mining: {'Yes' if source_level['Mining'] == 1 else 'No'}",
                "",
                f"Scout Report: {report}",
            ))
        codex = dict(story_codex.get(story, []))
        for kind, condition in explicit_codex.get(index, []):
            if kind in codex and codex[kind] != condition:
                raise ValueError(
                    f"mission {index} Codex class {kind} conflicts with the original ending")
            codex[kind] = condition
        if codex:
            mission["codex_reveals"] = [
                {"ship_type": kind, "on": condition}
                for kind, condition in sorted(codex.items())
            ]
        if story_score_gates[story]:
            mission["score_on_victory_only"] = True
        freeplay = story_freeplay.get(mission_stories.get(index))
        if freeplay:
            mission["freeplay_reveals"] = [
                {"side": side, "ship_type": kind, "on": condition}
                for side, kind, condition in freeplay
            ]
        mode_unlocks = source_mode_unlocks.get(index - 1)
        if mode_unlocks:
            mission["mode_unlocks"] = list(mode_unlocks)
        if args.persist_enemy_losses:
            mission["persist_enemy_fleet_losses"] = True
        # Original LevelIntro interplanetary transmissions. The conditional
        # Titania II outcome is resolved by the native career ledger.
        if story in ("pluto_reinforcements",
                     "pluto_pushback",
                     "pluto_bluer_pastures",
                     "neptune_seize_means",
                     "neptune_of_production",
                     "neptune_pressing_forward",
                     "titania_minesweeper",
                     "titania_beenoculars",
                     "uranus_on_the_offensive",
                     "uranus_on_the_defensive",
                     "uranus_new_threat"):
            mission["preparation"] = story
        if story == "neptune_seize_means":
            mission["intermission"] = {"kind": "pluto_to_neptune"}
            # Neptune1Ending converts surviving Bee miners' accrued
            # mineral credit into unassigned Bumblebee, Leafcutter and
            # Hornet reserves. Those reward types need not all be present
            # in this specific battle: Unity GetShipInfo resolves prices
            # from the global v5 ship-stats registry, not deployed hulls.
            # Reuse the immutable v5 source-stat import already packaged
            # for the native Codex, and check all deployed physical
            # archetypes against it rather than guessing absent prices.
            codex = read(Path(__file__).resolve().parents[2] /
                         "native/assets/ship-codex.json")
            if (codex.get("schema_version") != 1 or
                    codex.get("source_ship_stats_version") != 5 or
                    not isinstance(codex.get("ships"), list) or
                    len(codex["ships"]) != 23 or
                    [ship.get("ship_type") for ship in codex["ships"]] != list(range(23))):
                raise ValueError(
                    "Neptune salvage requires complete original version-5 ship prices"
                )
            prices = []
            enemy_hulls = [
                *scene.get("ships", []),
                *scene.get("fleet_templates", []),
            ]
            for kind in (3, 16, 15):  # Bumblebee, Leafcutter, Hornet
                price = codex["ships"][kind].get("tsv")
                if type(price) is not int or not 0 < price <= 2**31 - 1:
                    raise ValueError(
                        f"Neptune salvage has no valid source TSV for ship type {kind}"
                    )
                source_prices = {
                    ship.get("max_tsv") for ship in enemy_hulls
                    if isinstance(ship, dict)
                    and ship.get("side") == 3 - args.player_side
                    and ship.get("ship_type") == kind
                    and type(ship.get("max_tsv")) is int
                }
                if source_prices and source_prices != {price}:
                    raise ValueError(
                        f"Neptune Bee source hull type {kind} TSV {source_prices} "
                        f"differs from the original version-5 price {price}"
                    )
                prices.append(price)
            bee_fleet_registry = any(
                ship.get("side") == 3 - args.player_side and
                ship.get("persistent_fleet") is True
                for ship in scene.get("ships", [])
                if isinstance(ship, dict)
            ) or any(
                row.get("side") == 3 - args.player_side and
                any(isinstance(ship, dict) and
                    type(ship.get("fleet_ship_id")) is int and
                    ship.get("fleet_ship_id") > 0 and
                    ship.get("is_dead") is False
                    for ship in row.get("ships", []))
                for row in scene.get("saved_squad_roster", [])
                if isinstance(row, dict)
            )
            if not bee_fleet_registry:
                raise ValueError(
                    "Neptune defeat salvage requires the source Bee "
                    "FleetShip registry, including saved reinforcement squads"
                )
            mission["defeat_salvage_prices"] = prices
        elif story == "titania_minesweeper":
            mission["intermission"] = {"kind": "neptune_to_titania"}
        elif story == "uranus_on_the_offensive":
            previous = [n for n, name in mission_stories.items()
                        if n < index and name == "titania_beenoculars"]
            mission["intermission"] = {
                "kind": "titania_to_uranus",
                "prior_titania_mission": (
                    f"mission-{max(previous):03d}" if previous else None
                ),
            }
        if mission_stories.get(index) == "titania_beenoculars":
            # TitaniaRouteState carries the preceding real Minesweeper
            # result. Both route clocks come from the same source method and
            # share its physical scene and timed Bee waves.
            base_duration = run["levels"][0]["survival"]["seconds"]
            alternate_outcome = (
                "defeat" if base_duration == titania_survival_durations[0]
                else "victory" if base_duration == titania_survival_durations[1]
                else None
            )
            if (index <= 1 or
                    mission_stories.get(index - 1) != "titania_minesweeper" or
                    alternate_outcome is None or
                    index not in variants[alternate_outcome] or
                    variants[alternate_outcome][index][0] != index - 1):
                raise ValueError(
                    "Titania Beenoculars needs the preceding Minesweeper "
                    "and the matching source-derived alternate outcome route"
                )
        if mission_stories.get(index) == "uranus_on_the_defensive":
            # Source HasMetAlejandraAndEmilia can be established by the
            # Titania II result or the Neptune III compatibility ending.
            # Resolve those alternatives from this career's committed
            # mission ledger and freeze the result into battle/replay setup.
            previous_contact_stages = [
                number for number, story in mission_stories.items()
                if number < index and story in (
                    "titania_beenoculars", "neptune_pressing_forward",
                )
            ]
            if previous_contact_stages:
                mission["met_scientists_after_any"] = [
                    f"mission-{number:03d}"
                    for number in sorted(previous_contact_stages)
                ]
        if mission_stories.get(index) == "pluto_bluer_pastures":
            mission["evacuation_rewards"] = True
            mission["evacuation_reward_tiers"] = story_evacuation_tiers[
                "pluto_bluer_pastures"
            ]
        if args.original_campaign and index - 1 in source_defeat_retirements:
            # The host freezes matching owned FleetShip IDs from the complete
            # original fleet and commits the source action with the terminal result.
            mission["retire_on_defeat_types"] = list(
                source_defeat_retirements[index - 1]
            )
        prerequisites = mission_dependencies.get(
            index, [index - 1] if index > 1 else []
        )
        if prerequisites:
            mission["requires"] = [
                f"mission-{required:03d}" for required in prerequisites
            ]
        if mission_advances.get(index, "victory") == "finished":
            mission["advance_on"] = "finished"
        if mission_grants.get(index) == "finished":
            if mission.get("advance_on") != "finished":
                raise ValueError(
                    f"mission {index} completion-based rewards require --mission-advance {index}:finished"
                )
            mission["grant_on"] = "finished"
        if mission_banks.get(index) == "finished":
            if mission.get("advance_on") != "finished":
                raise ValueError(
                    f"mission {index} completion-based income requires --mission-advance {index}:finished"
                )
            mission["bank_on_finished"] = True
        alternatives = mission_outcomes.get(index, [])
        if alternatives:
            mission["unlock_if_any"] = [
                {"mission": f"mission-{prior:03d}", "result": result}
                for prior, result in alternatives
            ]
        ancestors = set(prerequisites)
        for prerequisite in prerequisites:
            ancestors.update(required_ancestors[prerequisite])
        required_ancestors[index] = ancestors
        # An ancestor's SavedSquad exists on every downstream path when
        # its progress gate requires victory OR its grant gate explicitly
        # rewards either completed outcome, as in Pluto II and Titania II.
        guaranteed_squads = {
            saved_id for saved_id, grant_mission in granted_squad_origin.items()
            if grant_mission in ancestors and
            (mission_advances.get(grant_mission, "victory") == "victory" or
             mission_grants.get(grant_mission) == "finished")
        }
        authored_squads = {squad["saved_squad_id"] for squad in scene["squads"]
                           if squad["side"] == args.player_side and
                           squad.get("saved_squad_id") not in (None, 0)}
        squad_grants = [grant for grant in args.victory_squad if grant[0] == index]
        if len(squad_grants) > 64:
            raise ValueError(f"mission {index} awards too many new SavedSquads")
        awarded_this_mission = set()
        for _, new_id, template_id in squad_grants:
            if (new_id in authored_squads or new_id in granted_squad_origin or
                    new_id in awarded_this_mission or
                    template_id not in
                    authored_squads | guaranteed_squads | awarded_this_mission or
                    new_id == template_id):
                raise ValueError(
                    f"mission {index} awards a reused SavedSquad ID or uses "
                    "a command template that is not guaranteed to exist on "
                    "every path reaching this mission"
                )
            awarded_this_mission.add(new_id)
        if squad_grants:
            mission["victory_squads"] = [
                {"saved_squad_id": new_id, "template_saved_squad_id": template_id}
                for _, new_id, template_id in squad_grants
            ]
        grants = [grant for grant in args.victory_grant if grant[0] == index]
        if grants:
            allowed = authored_squads | guaranteed_squads | awarded_this_mission
            classes = set(args.shop_types) | set(args.grant_only_types)
            if any(kind not in classes or (saved_id != 0 and saved_id not in allowed)
                   for _, kind, _, saved_id in grants):
                raise ValueError(
                    f"mission {index} ship rewards require a source-priced fleet class and "
                    "a valid SavedSquad or unassigned career reserve"
                )
            if sum(count for _, _, count, _ in grants) > 1024:
                raise ValueError(f"mission {index} exceeds 1024 awarded ships")
            mission["victory_grants"] = [
                {"ship_type": kind, "count": count, "saved_squad_id": saved_id}
                for _, kind, count, saved_id in grants
            ]
        if mission_stories.get(index) == "pluto_anomaly":
            # Pluto1Ending makes three genuine Gunship FleetShips and one
            # Scout, then builds one new Gunship and one Scout SavedSquad.
            # These are real career receipts, not tutorial display hulls.
            totals = {}
            for _, kind, count, _ in grants:
                totals[kind] = totals.get(kind, 0) + count
            if (totals != story_fleet_awards["pluto_anomaly"] or
                    len(squad_grants) != 2):
                raise ValueError(
                    "Pluto Anomaly requires the source FleetShip awards and "
                    "two new saved squads: "
                    "--victory-grant / --victory-squad"
                )
            physical = {ship["entity_id"]: ship for ship in scene["ships"]
                        if type(ship.get("entity_id")) is int}
            squads_by_id = {squad.get("saved_squad_id"): squad
                            for squad in scene["squads"]
                            if squad.get("side") == args.player_side}
            def template_kind(template_id):
                template = squads_by_id.get(template_id)
                if template is None:
                    return None
                types = {physical.get(member, {}).get("ship_type")
                         for member in squad_members(template)}
                return next(iter(types)) if len(types) == 1 else None
            new_kinds = {new_id: template_kind(template_id)
                         for _, new_id, template_id in squad_grants}
            if any(kind is None for kind in new_kinds.values()) or \
                    sorted(new_kinds.values()) != [13, 18]:
                raise ValueError(
                    "Pluto Anomaly new SavedSquads must clone original "
                    "Gunship and Scout squads"
                )
            gunship_squad = next(saved for saved, kind in new_kinds.items()
                                 if kind == 13)
            scout_squad = next(saved for saved, kind in new_kinds.items()
                               if kind == 18)
            # One existing Gunship receives its first companion. Two go
            # into the new Gunship squad; the new Scout joins its own squad.
            expected = [(index, 13, 2, gunship_squad),
                        (index, 18, 1, scout_squad)]
            remaining = list(grants)
            for required in expected:
                if required not in remaining:
                    raise ValueError(
                        "Pluto Anomaly rewards must place two Gunships in "
                        "the new Gunship squad and one Scout in its new squad"
                    )
                remaining.remove(required)
            if len(remaining) != 1 or remaining[0][1:3] != (13, 1) or (
                    remaining[0][3] not in authored_squads):
                raise ValueError(
                    "Pluto Anomaly's remaining Gunship must join an existing "
                    "source-owned SavedSquad"
                )
        if mission_stories.get(index) == "pluto_reinforcements":
            # Both branches of the original Pluto II terminal dialogue
            # invoke Pluto2Ending and award these same source SavedSquads.
            totals = {}
            for _, kind, count, _ in grants:
                totals[kind] = totals.get(kind, 0) + count
            if (totals != story_fleet_awards["pluto_reinforcements"] or
                    len(grants) != 3 or len(squad_grants) != 3 or
                    mission.get("advance_on") != "finished" or
                    mission.get("grant_on") != "finished"):
                raise ValueError(
                    "Pluto Reinforcements FleetShip awards and three new "
                    "SavedSquads must match the source ending on either outcome"
                )
            new_ids = {new_id for _, new_id, _ in squad_grants}
            if new_ids != {saved_id for _, _, _, saved_id in grants}:
                raise ValueError(
                    "Pluto Reinforcements rewards must allocate each "
                    "class to a distinct newly awarded SavedSquad"
                )
        if mission_stories.get(index) == "pluto_pushback":
            totals = {}
            for _, kind, count, saved_id in grants:
                totals[kind] = totals.get(kind, 0) + count
                if saved_id != 0:
                    raise ValueError("Pluto Pushback awards unassigned reserve ships")
            if totals != story_fleet_awards["pluto_pushback"]:
                raise ValueError(
                    "Pluto Pushback FleetShip awards must match its Unity "
                    "ending and remain unassigned career reserves"
                )
        if mission_stories.get(index) == "titania_beenoculars":
            # The source ending delegate awards the prototype Carrier and
            # its source SavedSquad only after a successful evacuation.
            if (len(grants) != 1 or
                    {grants[0][1]: grants[0][2]} !=
                        story_fleet_awards["titania_beenoculars"] or
                    len(squad_grants) != 1 or
                    grants[0][3] != squad_grants[0][1] or
                    mission_grants.get(index, "victory") != "victory"):
                raise ValueError(
                    "Titania Beenoculars FleetShip and SavedSquad grants "
                    "must match its victory-only Unity ending"
                )
        if mission_stories.get(index) == "neptune_seize_means":
            # Source Neptune1Ending grants exactly five Factory FleetShips
            # to the unassigned CurrentShips reserve ONLY on victory.
            if (len(grants) != 1 or
                    {grants[0][1]: grants[0][2]} !=
                        story_fleet_awards["neptune_seize_means"] or
                    grants[0][3] != 0 or
                    not set(story_fleet_awards["neptune_seize_means"]).issubset(
                        args.shop_types)):
                raise ValueError(
                    "Neptune Seize the Means requires source-priced reserve "
                    "ship classes and the Unity victory grant"
                )
        if mission_stories.get(index) == "pluto_bluer_pastures":
            # Unity chooses the FleetShip award tier from personnel evacuated
            # during this mission. The native battle outcome resolves the same
            # source thresholds; a fixed maximum grant here would award the
            # wrong fleet on lower-scoring endings.
            if (grants or squad_grants or
                    mission.get("evacuation_rewards") is not True or
                    mission.get("evacuation_reward_tiers") !=
                        story_evacuation_tiers["pluto_bluer_pastures"]):
                raise ValueError(
                    "Pluto evacuation must use the source-driven personnel "
                    "reward tiers, without fixed victory grants"
                )
        for new_id in awarded_this_mission:
            granted_squad_origin[new_id] = index
        variant_provenance = {}
        if (index in variants["victory"] and index in variants["defeat"] and
                variants["victory"][index][0] != variants["defeat"][index][0]):
            raise ValueError(
                f"mission {index} victory and defeat variants must branch "
                "from the same previous mission"
            )
        for outcome, configured in variants.items():
            if index not in configured:
                continue
            previous, variant_path = configured[index]
            advances_on_finish = mission_advances.get(previous, "victory") == "finished"
            prerequisite_allows = previous in prerequisites and (
                outcome == "victory" or advances_on_finish
            )
            alternative_allows = any(
                prior == previous and (result == outcome or
                    result == "finished" and
                    (outcome == "victory" or advances_on_finish))
                for prior, result in alternatives
            )
            if not prerequisite_allows and not alternative_allows:
                raise ValueError(
                    f"mission {index} {outcome} variant requires a reachable "
                    f"{outcome} or finished gate on mission {previous}"
                )
            if variant_path is None:
                if mission_stories.get(index) != "titania_beenoculars":
                    raise ValueError("only Titania Beenoculars has a source-derived route variant")
                variant_duration = (
                    titania_survival_durations[0]
                    if outcome == "victory" else titania_survival_durations[1]
                )
                variant_origin = source_path
                variant_scene = copy.deepcopy(scene)
                variant_run = copy.deepcopy(run)
                variant_run["levels"][0]["campaign_dialogue"] = None
                variant_run["levels"][0]["survival"]["seconds"] = \
                    variant_duration
                fixed_dt = variant_scene.get("fixed_dt_seconds")
                if (type(fixed_dt) not in (int, float) or
                        not math.isfinite(fixed_dt) or fixed_dt <= 0):
                    raise ValueError("Titania Beenoculars route needs the source fixed-step duration")
                variant_run["max_rounds"] = max(
                    variant_run["max_rounds"],
                    math.ceil(variant_duration / fixed_dt),
                )
                provenance_variant = copy.deepcopy(provenance)
            else:
                variant_origin = variant_path.resolve(strict=True)
                variant_scene, variant_run, provenance_variant = input_mission(
                    variant_origin, args.player_side,
                    mission_stories.get(index),
                )
            apply_story(index, variant_scene, variant_run)
            if (mission_stories.get(index) == "titania_beenoculars" and
                    (previous != index - 1 or
                    variant_run["levels"][0]["survival"]["seconds"] !=
                        (titania_survival_durations[0] if outcome == "victory"
                         else titania_survival_durations[1]))):
                raise ValueError(
                    "Titania Beenoculars outcome variant must preserve its "
                    "source duration from the preceding Minesweeper result"
                )
            if provenance_variant["player_fleet_contract"] != stable_roster:
                raise ValueError(
                    f"mission {index} conditional {outcome} battle changes the "
                    "saved player FleetShip identities or squad memberships"
                )
            record_enemy_fleet_source(variant_scene)
            record_class_source(variant_scene)
            variant_scene_file = f"{ident}.{outcome}.scene.json"
            variant_run_file = f"{ident}.{outcome}.run.json"
            variant_run = copy.deepcopy(variant_run)
            provenance_variant["stage_assets"] = package_stage_assets(
                variant_origin, variant_run, stage_files,
            )
            if variant_run.get("model_manifest") is not None:
                provenance_variant["packaged_model"] = package_model_manifest(
                    variant_origin, variant_run,
                    f"{ident}.{outcome}", outputs, model_files,
                    runtime_files, provenance_variant,
                )
            variant_run["levels"][0]["scene"] = variant_scene_file
            variant_run["run_id"] = f"{slug}-{ident}-{outcome}"
            variant_run["connection_checkpoint"] = f"{ident}-{outcome}-connection.json"
            variant_run["host_recovery_checkpoint"] = "native-host-checkpoint.json"
            variant_run["notifications"] = f"{ident}-{outcome}-notifications.jsonl"
            variant_run["rollout_summary"] = f"{ident}-{outcome}-summary.json"
            variant_run["policy_capture"] = None
            outputs.extend(((variant_scene_file, variant_scene),
                            (variant_run_file, variant_run)))
            mission[f"on_{outcome}"] = {
                "mission": f"mission-{previous:03d}",
                "config": variant_run_file,
            }
            variant_provenance[f"{outcome}_variant"] = {
                "depends_on": f"mission-{previous:03d}",
                **provenance_variant,
            }
        missions.append({
            "title": scene["level_name"], "config": run_file,
            "mission": mission,
        })
        outputs.extend(((scene_file, scene), (run_file, run)))
        sources.append({"mission_id": ident, **provenance, **variant_provenance})
    fleet_classes = []
    classes = [*args.shop_types, *args.grant_only_types]
    # Uranus3Ending unlocks these original player hull classes on mission
    # completion even if the fleet loses the battle. The source campaign
    # route, not an arbitrary first-mission shop default, owns the gate.
    uranus_finales = [index for index, story in mission_stories.items()
                      if story == "uranus_new_threat"]
    pluto_finales = [index for index, story in mission_stories.items()
                     if story == "pluto_bluer_pastures"]
    if len(uranus_finales) > 1:
        raise ValueError("the original Uranus III finale may occur only once per campaign")
    if len(pluto_finales) > 1:
        raise ValueError("the original Pluto IV finale may occur only once per campaign")
    neptune_factory_missions = [index for index, story in mission_stories.items()
                                if story == "neptune_seize_means"]
    if len(neptune_factory_missions) > 1:
        raise ValueError("Neptune Seize the Means grants Factories only once")
    for ship_type in classes:
        prices = shop_catalog.get(ship_type)
        price_sources = [(mission_id, items[ship_type])
                         for mission_id, items in enumerate(per_mission_sources, 1)
                         if ship_type in items]
        class_sources = [(mission_id, items[ship_type])
                         for mission_id, items in enumerate(
                             per_mission_class_contracts, 1)
                         if ship_type in items]
        present_prices = [items[ship_type] for items in per_mission_sources
                          if ship_type in items]
        specs = [items[ship_type] for items in per_mission_class_contracts
                 if ship_type in items]
        if (prices is None or len(prices) != 1 or any(
                item != prices for item in present_prices) or
                not specs or any(not spec or len(spec) != 1 for spec in specs) or
                any(spec != specs[0] for spec in specs[1:])):
            raise ValueError(
                f"native FleetShip class {ship_type} must have identical "
                "source-authored health, weapons, movement, vision and "
                "special ability in every mission where the class is present "
                f"(price_sources={price_sources!r}, "
                f"class_sources={class_sources!r})"
            )
        purchasable = ship_type in args.shop_types
        source_gates = (source_shop_unlock_gates.get(ship_type, [])
                        if purchasable else [])
        unlocked_after = (
            shop_unlocks.get(ship_type, [1])
            if purchasable and not source_gates else []
        )
        fleet_classes.append({
            "player_side": args.player_side, "ship_type": ship_type,
            "price_tsv": next(iter(prices)),
            "purchasable": purchasable,
            "unlocked_after": [
                f"mission-{required:03d}"
                for required in unlocked_after
            ],
            "unlocked_if_any": source_gates,
        })
    catalog = {
        "campaign_id": slug, "battles": missions,
        "buildable_ships": fleet_classes,
        "codex_initial": args.codex_initial,
    }
    if args.original_campaign and "pluto_anomaly" in mission_stories.values():
        # UserProgressData's original new-profile VisibleShipTypes.
        catalog["freeplay_initial"] = (
            [[14], [13, 18]] if args.player_side == 2 else [[13, 18], [14]]
        )
    if fleet_classes or args.victory_squad:
        catalog["max_squad_ships"] = args.max_squad_ships
    library = {
        "library_schema": 1,
        "games": [{
            "id": slug[:40], "title": title,
            "kind": "campaign", "config": "campaign.json",
        }],
    }
    # Publish only independently authored playable scenes. Original Pluto IV
    # unlocks the human Training Room; Uranus III unlocks the later modes.
    # Both use the existing library gate and committed campaign progress.
    postcampaign_sources = []
    unlockable_games = [
        (game_id, side, source,
         None if side == 0 else uranus_finales,
         "Fish Tank" if side == 0 else "Uranus III")
        for game_id, side, source in args.postcampaign_game
    ] + [
        (game_id, side, source, pluto_finales, "Pluto IV")
        for game_id, side, source in args.training_room_game
    ]
    for game_id, side, run_source, unlocks, finale_name in unlockable_games:
        if unlocks is not None and not unlocks:
            raise ValueError(
                f"{game_id} requires the authored {finale_name} finale"
            )
        if finale_name == "Pluto IV" and side != args.player_side:
            raise ValueError("Training Room requires the native campaign player side")
        unlock_id = f"mission-{unlocks[0]:03d}" if unlocks is not None else None
        source_path = run_source.resolve(strict=True)
        game_scene, game_run, provenance = input_mission(
            source_path, side, require_career_fleet=False,
        )
        if (game_scene.get("native_game_schema") != 1 and
                game_scene.get("schema_version") != 35):
            raise ValueError(
                f"post-campaign game {game_id} requires a complete native "
                "or captured original physical game scene"
            )
        prefix = f"postcampaign-{game_id}"
        scene_file = f"{prefix}.scene.json"
        run_file = f"{prefix}.run.json"
        game_run = copy.deepcopy(game_run)
        if side == 0:
            game_run["fish_tank"] = True
        provenance["stage_assets"] = package_stage_assets(
            source_path, game_run, stage_files,
        )
        if game_run.get("model_manifest") is not None:
            provenance["packaged_model"] = package_model_manifest(
                source_path, game_run, prefix, outputs, model_files,
                runtime_files, provenance,
            )
        game_run["levels"][0]["scene"] = scene_file
        game_run["run_id"] = f"{slug}-{prefix}"
        game_run["connection_checkpoint"] = f"{prefix}-connection.json"
        game_run["host_recovery_checkpoint"] = "native-host-checkpoint.json"
        game_run["notifications"] = f"{prefix}-notifications.jsonl"
        game_run["rollout_summary"] = f"{prefix}-summary.json"
        game_run["policy_capture"] = None
        outputs.extend(((scene_file, game_scene), (run_file, game_run)))
        library["games"].append({
            "id": game_id,
            "title": ("Fish Tank: " if side == 0 else
                      "Training Room: " if finale_name == "Pluto IV" else "") +
                game_scene["level_name"],
            "kind": "battle", "config": run_file,
            **({"unlock_after_playtime": {
                "campaign_id": slug[:40],
                "seconds": 1800,
            }} if side == 0 else {"unlock_after": {
                "campaign_id": slug[:40],
                "mission_id": unlock_id,
            }}),
        })
        postcampaign_sources.append({
            "game_id": game_id,
            "player_side": side,
            "unlocked_by": unlock_id if unlock_id is not None
                else "pluto_level_playtime_1800_seconds",
            **provenance,
        })
    receipt = {
        "schema_version": 1, "kind": "native_authored_campaign",
        "campaign_id": slug, "player_side": args.player_side,
        "missions": sources,
        "postcampaign_games": postcampaign_sources,
        "codex_initial": args.codex_initial,
        "codex_progression": [
            {"mission_index": index, "reveals": mission["mission"].get("codex_reveals", [])}
            for index, mission in enumerate(missions, 1)
            if mission["mission"].get("codex_reveals")
        ],
        "freeplay_progression": [
            {"mission_index": index, "reveals": mission["mission"]["freeplay_reveals"]}
            for index, mission in enumerate(missions, 1)
            if mission["mission"].get("freeplay_reveals")
        ],
        "shop_types": args.shop_types,
        "grant_only_types": args.grant_only_types,
        "mission_progression": [{
            "mission_id": f"mission-{index:03d}",
            "requires": missions[index - 1]["mission"].get("requires", []),
            "advance_on": missions[index - 1]["mission"].get("advance_on", "victory"),
            "grant_on": missions[index - 1]["mission"].get("grant_on", "victory"),
            "bank_on_finished": missions[index - 1]["mission"].get("bank_on_finished", False),
            "on_victory": missions[index - 1]["mission"].get("on_victory"),
            "on_defeat": missions[index - 1]["mission"].get("on_defeat"),
            "unlock_if_any": missions[index - 1]["mission"].get("unlock_if_any", []),
        } for index in range(1, len(missions) + 1)],
        "shop_unlocked_after": {
            str(entry["ship_type"]): entry["unlocked_after"]
            for entry in fleet_classes if entry["purchasable"]
        },
        "shop_unlocked_if_any": {
            str(entry["ship_type"]): entry["unlocked_if_any"]
            for entry in fleet_classes
            if entry["purchasable"] and entry["unlocked_if_any"]
        },
        "fleet_class_sha256": {
            str(ship_type): next(iter(next(
                items[ship_type] for items in per_mission_class_contracts
                if ship_type in items
            )))
            for ship_type in classes
        },
        "victory_grants": [
            {"mission_index": index, "ship_type": kind,
             "count": count, "saved_squad_id": saved_id}
            for index, kind, count, saved_id in args.victory_grant
        ],
        "victory_squads": [
            {"mission_index": index, "saved_squad_id": new_id,
             "template_saved_squad_id": template_id}
            for index, new_id, template_id in args.victory_squad
        ],
        "mission_count": len(missions),
        **({"persistent_enemy_fleet_ids": sorted(enemy_fleet_contract)}
           if args.persist_enemy_losses else {}),
    }
    receipt["packaged_model_files"] = [
        {"file": name, "sha256": name.split("/")[-1].removesuffix(".model")}
        for name in sorted(model_files)
    ]
    receipt["packaged_runtime_files"] = [
        {"file": name, "sha256": runtime_files[name][1],
         "normalized_source_sha256": runtime_files[name][2]}
        for name in sorted(runtime_files)
    ]
    receipt["packaged_stage_files"] = [
        {"file": name, "sha256": stage_files[name][1]}
        for name in sorted(stage_files)
    ]
    return catalog, library, outputs, receipt, model_files, runtime_files, stage_files


def ship_types(value: str) -> list[int]:
    result = []
    for item in value.split(","):
        if not re.fullmatch(r"\s*\d+\s*", item):
            raise argparse.ArgumentTypeError("--shop-types needs comma-separated ship type numbers")
        kind = int(item)
        if kind >= 24 or kind in result:
            raise argparse.ArgumentTypeError("shop ship types must be unique numbers in 0..23")
        result.append(kind)
    return result


def victory_grant(value: str) -> tuple[int, int, int, int]:
    """MISSION_INDEX:SHIP_TYPE:COUNT:SAVED_SQUAD_ID.

    All rewarded hulls are real native FleetShips with their original
    source-priced prototype. SavedSquad 0 keeps the hull in career reserve
    until it is assigned to an authenticated player SavedSquad.
    """
    if not re.fullmatch(r"\d+:\d+:\d+:\d+", value):
        raise argparse.ArgumentTypeError(
            "--victory-grant needs MISSION_INDEX:SHIP_TYPE:COUNT:SAVED_SQUAD_ID"
        )
    mission, kind, count, saved_id = map(int, value.split(":"))
    if (not 1 <= mission <= 40 or not 0 <= kind < 24 or
            not 1 <= count <= 1024 or not 0 <= saved_id < 2**63):
        raise argparse.ArgumentTypeError(
            "victory grant requires mission 1..40, ship type 0..23, "
            "count 1..1024 and SavedSquad ID 0 (reserve) or positive"
        )
    return mission, kind, count, saved_id


def victory_squad(value: str) -> tuple[int, int, int]:
    """MISSION_INDEX:NEW_SAVED_SQUAD_ID:TEMPLATE_SAVED_SQUAD_ID."""
    if not re.fullmatch(r"\d+:\d+:\d+", value):
        raise argparse.ArgumentTypeError(
            "--victory-squad needs MISSION:NEW_SQUAD_ID:TEMPLATE_SQUAD_ID"
        )
    mission, new_id, template_id = map(int, value.split(":"))
    if not 1 <= mission <= 40 or not 1 <= new_id < 2**63 or not 1 <= template_id < 2**63:
        raise argparse.ArgumentTypeError(
            "victory squad requires mission 1..40 and positive 64-bit SavedSquad IDs"
        )
    return mission, new_id, template_id


def mission_variant(value: str) -> tuple[int, int, Path]:
    """MISSION:PREVIOUS_MISSION:RUN; a conditional native game scenario."""
    pieces = value.split(":", 2)
    if len(pieces) != 3 or not pieces[0].isdigit() or not pieces[1].isdigit() or not pieces[2]:
        raise argparse.ArgumentTypeError(
            "--mission-variant needs MISSION:PREVIOUS_MISSION:RUN_FILE"
        )
    mission, previous = int(pieces[0]), int(pieces[1])
    if not 2 <= mission <= 40 or not 1 <= previous < mission:
        raise argparse.ArgumentTypeError(
            "conditional victory source needs a previous mission in 1..39"
        )
    return mission, previous, Path(pieces[2])


def preceding_missions(value: str) -> tuple[int, list[int]]:
    """MISSION:PREREQ[,PREREQ] or MISSION:none; 1-based forward-only DAG."""
    match = re.fullmatch(r"(\d+):(none|\d+(?:,\d+)*)", value)
    if match is None:
        raise argparse.ArgumentTypeError(
            "mission requires MISSION:PREVIOUS[,PREVIOUS] or MISSION:none"
        )
    index = int(match.group(1))
    prerequisites = ([] if match.group(2) == "none" else
                     [int(part) for part in match.group(2).split(",")])
    if (not 1 <= index <= 40 or
            len(prerequisites) != len(set(prerequisites)) or
            any(not 1 <= prerequisite < index for prerequisite in prerequisites)):
        raise argparse.ArgumentTypeError(
            "prerequisite missions must be unique, positive and earlier"
        )
    return index, prerequisites


def mission_advance(value: str) -> tuple[int, str]:
    """MISSION:victory or MISSION:finished."""
    match = re.fullmatch(r"(\d+):(victory|finished)", value)
    if match is None or not 1 <= int(match.group(1)) <= 40:
        raise argparse.ArgumentTypeError(
            "--mission-advance needs MISSION:victory or MISSION:finished"
        )
    return int(match.group(1)), match.group(2)


def mission_story(value: str) -> tuple[int, str]:
    match = re.fullmatch(
        r"(\d+):(pluto_anomaly|pluto_reinforcements|pluto_pushback|titania_minesweeper|titania_beenoculars|neptune_seize_means|neptune_pressing_forward|neptune_of_production|pluto_bluer_pastures|uranus_on_the_offensive|uranus_on_the_defensive|uranus_new_threat)",
        value,
    )
    if match is None or not 1 <= int(match.group(1)) <= 40:
        raise argparse.ArgumentTypeError(
            "--mission-story needs MISSION:pluto_anomaly, pluto_reinforcements, pluto_pushback, titania_minesweeper, titania_beenoculars, neptune_seize_means, neptune_pressing_forward, neptune_of_production, pluto_bluer_pastures, uranus_on_the_offensive, uranus_on_the_defensive or uranus_new_threat"
        )
    return int(match.group(1)), match.group(2)


def mission_codex(value: str) -> tuple[int, int, str]:
    """Original source Codex knowledge: MISSION:SHIP_TYPE:finished|victory."""
    match = re.fullmatch(r"(\d+):(\d+):(finished|victory)", value)
    if match is None:
        raise argparse.ArgumentTypeError(
            "--mission-codex needs MISSION:TYPE:finished|victory")
    index, kind, condition = int(match.group(1)), int(match.group(2)), match.group(3)
    if not 1 <= index <= 40 or not 0 <= kind < 23:
        raise argparse.ArgumentTypeError("Codex mission must be 1..40, class 0..22")
    return index, kind, condition


def mission_unlock_any(value: str) -> tuple[int, int, str]:
    """MISSION:PRIOR:finished|victory|defeat; alternative forward mission gate."""
    match = re.fullmatch(r"(\d+):(\d+):(finished|victory|defeat)", value)
    if match is None:
        raise argparse.ArgumentTypeError(
            "--mission-unlock-any needs MISSION:PRIOR:finished|victory|defeat"
        )
    mission, prior, result = int(match.group(1)), int(match.group(2)), match.group(3)
    if not 2 <= mission <= 40 or not 1 <= prior < mission:
        raise argparse.ArgumentTypeError("outcome alternative requires an earlier mission")
    return mission, prior, result


def postcampaign_game(value: str) -> tuple[str, int, Path]:
    """GAME_ID:PLAYER_SIDE:AUTHORED_RUN, with no synthetic scene fallback."""
    pieces = value.split(":", 2)
    if (len(pieces) != 3 or not re.fullmatch(r"[a-z][a-z0-9_-]{0,39}", pieces[0])
            or pieces[1] not in ("0", "1", "2") or not pieces[2]):
        raise argparse.ArgumentTypeError(
            "--postcampaign-game needs GAME_ID:PLAYER_SIDE:AUTHORED_RUN (side 0 = HiveMind Fish Tank spectator)"
        )
    return pieces[0], int(pieces[1]), Path(pieces[2])


def shop_unlock(value: str) -> tuple[int, list[int]]:
    """SHIP_TYPE:MISSION[,MISSION] or SHIP_TYPE:none for initial availability."""
    match = re.fullmatch(r"(\d+):(none|\d+(?:,\d+)*)", value)
    if match is None:
        raise argparse.ArgumentTypeError(
            "--shop-unlock needs TYPE:MISSION[,MISSION] or TYPE:none"
        )
    ship_type = int(match.group(1))
    missions = ([] if match.group(2) == "none" else
                [int(part) for part in match.group(2).split(",")])
    if (not 0 <= ship_type < 24 or
            len(missions) != len(set(missions)) or
            any(not 1 <= mission <= 40 for mission in missions)):
        raise argparse.ArgumentTypeError(
            "--shop-unlock requires a ship type 0..23 and unique missions 1..40"
        )
    return ship_type, missions


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output_dir", type=Path,
                        help="new directory for a self-contained native campaign catalog")
    parser.add_argument("--mission", type=Path, action="append", required=True,
                        help="authored game-only battle.run.json; repeat in mission order")
    parser.add_argument("--original-campaign", action="store_true",
                        help="bind all 12 original persisted campaign missions and their native story rules in canonical source order")
    parser.add_argument("--player-side", type=int, choices=(1, 2), default=None,
                        help="player side (inferred from authored original campaign scenes; defaults to 1 for other campaigns)")
    parser.add_argument("--title", default="Native Fleet Campaign")
    parser.add_argument("--persist-enemy-losses", action="store_true",
                        help="carry permanent, source-authored enemy FleetShip casualties between all campaign missions; temporary reinforcement ships are excluded")
    parser.add_argument("--shop-types", type=ship_types, default=[],
                        help="optional purchasable hull classes: comma-separated ship types")
    parser.add_argument("--grant-only-types", type=ship_types, default=[],
                        help="source-backed reward classes that can never be purchased")
    parser.add_argument("--mission-requires", action="append", type=preceding_missions,
                        default=[], metavar="MISSION:PREVIOUS[,PREVIOUS]",
                        help="override linear prerequisites; MISSION:none makes a parallel start")
    parser.add_argument("--mission-advance", action="append", type=mission_advance,
                        default=[], metavar="MISSION:victory|finished",
                        help="choose the finished-battle or victorious-battle unlock rule")
    parser.add_argument("--mission-grant-on", action="append", type=mission_advance,
                        default=[], metavar="MISSION:victory|finished",
                        help="award the mission's authored FleetShips and SavedSquads after a committed finish, including a defeat")
    parser.add_argument("--mission-bank-on", action="append", type=mission_advance,
                        default=[], metavar="MISSION:victory|finished",
                        help="bank surviving ships' real mined TSV after a committed finish, including defeat")
    parser.add_argument("--mission-unlock-any", action="append", type=mission_unlock_any,
                        default=[], metavar="MISSION:PRIOR:OUTCOME",
                        help="unlock a mission through any listed earlier finished, victory or defeat outcome; use --mission-requires MISSION:none for a full alternative route")
    parser.add_argument("--mission-story", action="append", type=mission_story,
                        default=[], metavar="MISSION:STORY",
                        help="attach original native campaign dialogue and terminal cues to an authored mission")
    parser.add_argument("--codex-initial", type=ship_types, default=[1, 8, 13, 18, 19],
                        metavar="TYPE[,TYPE]",
                        help="originally known ship classes (human campaign: Gunship and Scout)")
    parser.add_argument("--mission-codex", action="append", type=mission_codex,
                        default=[], metavar="MISSION:TYPE:OUTCOME",
                        help="additional source Codex class unlocked on completed mission or victory")
    parser.add_argument("--mission-scientists-met", type=int, action="append",
                        default=[], metavar="MISSION",
                        help="source Uranus II dialogue flag: Alejandra and Emilia were previously met on this campaign route")
    parser.add_argument("--postcampaign-game", action="append",
                        type=postcampaign_game, default=[],
                        metavar="ID:PLAYER_SIDE:RUN",
                        help="package a real native playable mode or verified challenge; side 0 is a no-player HiveMind Fish Tank scene, locked until Uranus III finishes")
    parser.add_argument("--training-room-game", action="append",
                        type=postcampaign_game, default=[],
                        metavar="ID:PLAYER_SIDE:RUN",
                        help="package an authentic human Training Room battle, unlocked after the authored Pluto IV finale")
    parser.add_argument("--mission-variant", action="append", type=mission_variant,
                        default=[], metavar="MISSION:PREVIOUS:RUN",
                        help="use another native battle if the required previous mission's latest result was victory")
    parser.add_argument("--mission-defeat-variant", action="append", type=mission_variant,
                        default=[], metavar="MISSION:PREVIOUS:RUN",
                        help="use another native battle if the required previous mission's latest result was defeat; previous mission must advance on finished")
    parser.add_argument("--shop-unlock", action="append", type=shop_unlock,
                        default=[], metavar="TYPE:MISSION[,MISSION]",
                        help="unlock a purchasable class after named mission(s); TYPE:none unlocks it initially")
    parser.add_argument("--max-squad-ships", type=int, default=10,
                        help="saved-squad ship cap when a fleet shop or reward is enabled (default: 10)")
    parser.add_argument("--victory-grant", action="append", type=victory_grant,
                        default=[], metavar="MISSION:TYPE:COUNT:SQUAD",
                        help="one-time victory FleetShip rewards, using a --shop-types or --grant-only-types class")
    parser.add_argument("--victory-squad", action="append", type=victory_squad,
                        default=[], metavar="MISSION:NEW_SQUAD:TEMPLATE_SQUAD",
                        help="one-time victory SavedSquad; ships may be awarded into this ID in the same mission")
    args = parser.parse_args()
    if args.original_campaign:
        try:
            if args.player_side is None:
                args.player_side = infer_original_campaign_player_side(args.mission)
            bind_original_campaign(args)
        except (ValueError, OSError) as error:
            parser.error(str(error))
    elif args.player_side is None:
        args.player_side = 1
    if (any(mission > len(args.mission) for mission, _ in args.mission_story) or
            len({mission for mission, _ in args.mission_story}) != len(args.mission_story)):
        parser.error("--mission-story needs distinct existing mission indices")
    story_by_index = dict(args.mission_story)
    if 23 in args.codex_initial or any(kind > 22 for kind in args.codex_initial):
        parser.error("Codex entries must be playable hulls (0..22)")
    if (any(index > len(args.mission) for index, _, _ in args.mission_codex) or
            len({(index, kind) for index, kind, _ in args.mission_codex}) !=
                len(args.mission_codex)):
        parser.error("--mission-codex needs existing missions and unique mission/class pairs")
    game_ids = [game_id for game_id, _, _ in
                [*args.postcampaign_game, *args.training_room_game]]
    if len(set(game_ids)) != len(game_ids) or any(
        game_id == re.sub(r"[^a-z0-9]+", "-", args.title.strip().lower()).strip("-")[:40]
        for game_id in game_ids
    ):
        parser.error("post-campaign and Training Room modes need distinct IDs separate from the campaign")
    if (len(set(args.mission_scientists_met)) != len(args.mission_scientists_met) or
            any(story_by_index.get(index) != "uranus_on_the_defensive"
                for index in args.mission_scientists_met)):
        parser.error("--mission-scientists-met needs unique authored Uranus II story indices")
    if any(mission > len(args.mission) for mission, _, _ in args.mission_unlock_any):
        parser.error("--mission-unlock-any refers to an absent mission")
    if len(set(args.mission_unlock_any)) != len(args.mission_unlock_any):
        parser.error("--mission-unlock-any contains a duplicate outcome gate")
    if any(mission > len(args.mission) for mission, _, _ in args.victory_squad):
        parser.error("--victory-squad refers to a mission not included by --mission")
    if any(mission > len(args.mission) for mission, _, _, _ in args.victory_grant):
        parser.error("--victory-grant refers to a mission not included by --mission")
    if set(args.shop_types) & set(args.grant_only_types):
        parser.error("a fleet class cannot be both purchasable and grant-only")
    if set(args.grant_only_types) - {
            kind for _, kind, _, _ in args.victory_grant}:
        parser.error("--grant-only-types must be awarded by at least one --victory-grant")
    if not 1 <= args.max_squad_ships <= 1024:
        parser.error("--max-squad-ships must be within 1..1024")
    for label, rules in (
        ("--mission-requires", args.mission_requires),
        ("--mission-advance", args.mission_advance),
        ("--mission-grant-on", args.mission_grant_on),
        ("--mission-bank-on", args.mission_bank_on),
        ("--mission-variant", [(mission, path) for mission, _, path
                              in args.mission_variant]),
        ("--mission-defeat-variant", [(mission, path) for mission, _, path
                                     in args.mission_defeat_variant]),
        ("--shop-unlock", args.shop_unlock),
    ):
        ids = [index for index, _ in rules]
        if len(set(ids)) != len(ids):
            parser.error(f"{label} may only configure each mission/class once")
        limit = 23 if label == "--shop-unlock" else len(args.mission)
        if any(index > limit for index in ids):
            parser.error(f"{label} refers to an absent mission or hull class")
    if any(kind not in args.shop_types for kind, _ in args.shop_unlock):
        parser.error("--shop-unlock requires a purchasable --shop-types class")
    if any(prerequisite > len(args.mission)
           for _, prerequisites in args.shop_unlock
           for prerequisite in prerequisites):
        parser.error("--shop-unlock refers to an absent mission")
    try:
        catalog, library, outputs, receipt, model_files, runtime_files, stage_files = campaign(args)
        output = args.output_dir.resolve()
        if output.exists():
            raise FileExistsError(f"native campaign destination already exists: {output}")
        if not output.parent.is_dir():
            raise ValueError("native campaign parent directory must already exist")
        with tempfile.TemporaryDirectory(
            prefix=f".{output.name}.campaign-", dir=output.parent,
        ) as temporary:
            staged = Path(temporary) / "published"
            staged.mkdir()
            for name, payload in [*outputs,
                                  ("campaign.json", catalog),
                                  ("library.json", library)]:
                atomic_json(staged / name, payload)
            write_pinned_policy_assets(
                staged, model_files, runtime_files, stage_files,
            )
            receipt["catalog_sha256"] = file_sha256(staged / "campaign.json")
            receipt["library_sha256"] = file_sha256(staged / "library.json")
            atomic_json(staged / "campaign-receipt.json", receipt)
            if output.exists():
                raise FileExistsError("campaign destination appeared before publication")
            os.rename(staged, output)
            sync_directory(output.parent)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(2, f"native campaign authoring failed: {error}\n")
    print(json.dumps({
        "kind": "native_authored_campaign_ready",
        "campaign": str(output / "campaign.json"),
        "library": str(output / "library.json"),
        "mission_count": receipt["mission_count"],
        "shop_types": receipt["shop_types"],
        "grant_only_types": receipt["grant_only_types"],
        "victory_grants": receipt["victory_grants"],
        "victory_squads": receipt["victory_squads"],
        "player_side": args.player_side,
    }, sort_keys=True))


if __name__ == "__main__":
    main()
