"""Per-uploader adaptive lossless trajectory encoding.

Use accepted requests to estimate CPU and link costs. Never change an encoded
cohort during retries or choose raw on an unmeasured slow link.
"""
from __future__ import annotations

import base64
import gzip
import io
import json
import math
import mmap
import pickle
import struct
import time
from dataclasses import dataclass
from typing import Any, NamedTuple


HYBRID_SELF_PLAY_FLAG = "--bees-hybrid-self-play-latest-ratio"
CURRICULUM_FLAG = "--rl-curriculum-json="
CURRICULUM_GZIP_PREFIX = "gzip:"
CURRICULUM_JSON_LIMIT = 2 * 1024 * 1024
CURRICULUM_STAGE_PARAMETER = "bees_curriculum_stage"
CURRICULUM_REPLAY_PARAMETER = "bees_curriculum_replay_probability"


def curriculum_battle_stage(plan, identity):
    if type(identity) is not int:
        raise ValueError("Curriculum experience lacks authoritative battle provenance.")
    stage, scenario = divmod(identity, 128)
    if not 1 <= stage <= len(plan["stages"]):
        raise ValueError("Invalid scheduled curriculum stage in trajectory.")
    definition = plan["stages"][stage - 1]
    if scenario != stage and (scenario not in definition["replay_stages"]
                              or definition["replay_fraction"] <= 0):
        raise ValueError("Trajectory scenario is outside its frozen curriculum stage.")
    return stage, scenario != stage


def curriculum_battle_weight(plan, identity, probability):
    stage, replay = curriculum_battle_stage(plan, identity)
    if (type(probability) not in (int, float) or not 0 <= probability < 1
            or bool(probability) != bool(plan["stages"][stage - 1]["replay_fraction"])
            or (replay and probability == 0)):
        raise ValueError("Invalid curriculum battle sampling probability.")
    # Correct for the probability in force when the battle started, not
    # when its trajectories finally arrive at the learner.
    return stage, replay, 1.0 / (probability if replay else 1 - probability)


def curriculum_replay_probability(target, probability, current_steps, replay_steps):
    """Translate the fixed experience target into battle sampling probability.

    Different fleets, battle lengths and policy retention rates make a fixed
    battle probability inappropriate. Use delivered experiences to correct
    the sampling odds gradually, without discarding useful experience.
    """
    if target == 0:
        return 0.0
    total = current_steps + replay_steps
    if total <= 0:
        return probability
    # Inputs are inverse-probability-weighted delivered experience totals.
    # Their ratio estimates the relative yield of an earlier vs current
    # battle, even when the experience was generated with different odds.
    expected = probability * replay_steps / (
        probability * replay_steps + (1 - probability) * current_steps)
    if abs(expected - target) <= 0.01:
        return probability
    desired_odds = (target / (1 - target)) * (current_steps + 1) / (replay_steps + 1)
    current_odds = probability / (1 - probability)
    adjustment = min(2.0, max(0.5, math.sqrt(desired_odds / current_odds)))
    odds = current_odds * adjustment
    return round(min(0.999, max(0.001, odds / (1 + odds))), 6)


def validate_curriculum(plan, max_steps=None):
    """Validate the resolved, immutable plan received from the native Hub."""
    if not isinstance(plan, dict) or set(plan) != {"total_steps", "stages"}:
        raise ValueError("Invalid resolved Bees curriculum.")
    stages = plan["stages"]
    if not isinstance(stages, list) or not 1 <= len(stages) <= 64:
        raise ValueError("Invalid Bees curriculum stage count.")
    total = 0
    for index, stage in enumerate(stages, 1):
        if not isinstance(stage, dict) or set(stage) - {"self_play"} != {
            "index", "name", "steps", "start_step", "end_step",
            "environment_args", "replay_stages", "replay_fraction",
        }:
            raise ValueError("Invalid resolved Bees curriculum stage.")
        if (type(stage["index"]) is not int or stage["index"] != index
                or not isinstance(stage["name"], str) or not stage["name"].strip()
                or len(stage["name"]) > 100
                or type(stage["steps"]) is not int or stage["steps"] < 1000
                or type(stage["start_step"]) is not int or stage["start_step"] != total
                or type(stage["end_step"]) is not int
                or stage["end_step"] != total + stage["steps"]):
            raise ValueError("Invalid Bees curriculum learning-step interval.")
        total = stage["end_step"]
        if "self_play" in stage:
            self_play = stage["self_play"]
            if (not isinstance(self_play, dict) or set(self_play) != {"latest_ratio"}
                    or type(self_play["latest_ratio"]) not in (int, float)
                    or not 0 <= self_play["latest_ratio"] <= 1):
                raise ValueError("Invalid Bees curriculum latest-opponent probability.")
        args = stage["environment_args"]
        earlier = stage["replay_stages"]
        fraction = stage["replay_fraction"]
        if (not isinstance(args, list) or len(args) > 32 or any(
                not isinstance(arg, str) or not arg.startswith("--rl-")
                or arg.startswith(CURRICULUM_FLAG) or len(arg) > 256
                or any(ch in arg for ch in "\r\n\x00") for arg in args)
                or not isinstance(earlier, list)
                or any(type(n) is not int or not 1 <= n < index for n in earlier)
                or len(earlier) != len(set(earlier))
                or type(fraction) not in (float, int) or not 0 <= fraction < 1
                or (not earlier and fraction != 0)):
            raise ValueError("Invalid Bees curriculum environment or replay selection.")
    if (type(plan["total_steps"]) is not int or total != plan["total_steps"]
            or total > 100000000000 or (max_steps is not None and total != max_steps)):
        raise ValueError("Invalid Bees curriculum total.")
    return plan


def curriculum_stage_at(plan, step):
    for stage in plan["stages"]:
        if step < stage["end_step"]:
            return stage["index"]
    return len(plan["stages"])


def encode_curriculum_argument(plan, seed, initial_step):
    validate_curriculum(plan)
    stage = curriculum_stage_at(plan, initial_step)
    probability = plan["stages"][stage - 1]["replay_fraction"]
    probability = min(0.999, max(0.001, probability)) if probability else 0.0
    payload = {"seed": seed, "initial_stage": stage, "initial_replay_probability": probability,
               "total_steps": plan["total_steps"], "stages": plan["stages"]}
    return _encode_curriculum_payload(payload)


def _encode_curriculum_payload(payload):
    raw = json.dumps(payload, separators=(",", ":"), ensure_ascii=True)
    if len(raw) > CURRICULUM_JSON_LIMIT:
        raise ValueError("Resolved Bees curriculum exceeds the decoded size limit.")
    encoded = CURRICULUM_FLAG + raw
    if len(encoded) > 20000:
        compressed = gzip.compress(raw.encode("ascii"), compresslevel=6, mtime=0)
        encoded = CURRICULUM_FLAG + CURRICULUM_GZIP_PREFIX + base64.b64encode(compressed).decode("ascii")
    if len(encoded) > 20000:
        raise ValueError("Compressed Bees curriculum exceeds the portable command-line budget.")
    return encoded


def _decode_curriculum_payload(argument):
    raw = argument[len(CURRICULUM_FLAG):]
    if raw.startswith(CURRICULUM_GZIP_PREFIX):
        if len(argument) > 20000:
            raise ValueError("Compressed Bees curriculum exceeds the portable command-line budget.")
        compressed = base64.b64decode(raw[len(CURRICULUM_GZIP_PREFIX):], validate=True)
        with gzip.GzipFile(fileobj=io.BytesIO(compressed), mode="rb") as stream:
            raw = stream.read(CURRICULUM_JSON_LIMIT + 1).decode("utf-8")
    if len(raw) > CURRICULUM_JSON_LIMIT:
        raise ValueError("Resolved Bees curriculum exceeds the decoded size limit.")
    return json.loads(raw)


def curriculum_from_options(run_options):
    args = getattr(getattr(run_options, "env_settings", None), "env_args", None) or []
    matches = [arg for arg in args if arg.startswith(CURRICULUM_FLAG)]
    if not matches:
        return None
    if len(matches) != 1:
        raise ValueError("Duplicate Bees curriculum argument.")
    payload = _decode_curriculum_payload(matches[0])
    if not isinstance(payload, dict) or set(payload) != {"seed", "initial_stage", "initial_replay_probability", "total_steps", "stages"}:
        raise ValueError("Invalid Bees curriculum payload.")
    validate_curriculum({key: payload[key] for key in ("total_steps", "stages")})
    if (type(payload["seed"]) is not int or not 0 <= payload["seed"] <= 2147483647
            or type(payload["initial_stage"]) is not int
            or not 1 <= payload["initial_stage"] <= len(payload["stages"])):
        raise ValueError("Invalid initial Bees curriculum stage or seed.")
    validate_curriculum_assignment(payload, payload["initial_stage"], payload["initial_replay_probability"])
    return payload


def validate_curriculum_assignment(plan, stage, probability):
    if (type(stage) is not int or not plan["initial_stage"] <= stage <= len(plan["stages"])
            or type(probability) not in (int, float) or not math.isfinite(probability)
            or not 0 <= probability < 1):
        raise ValueError("Invalid learner-owned curriculum assignment.")
    target = plan["stages"][stage - 1]["replay_fraction"]
    if bool(target) != bool(probability):
        raise ValueError("Curriculum assignment conflicts with the frozen replay target.")


def curriculum_env_config(run_options, config, state):
    plan = curriculum_from_options(run_options)
    if plan is None:
        return config
    from mlagents.trainers.settings import ConstantSettings
    stage = state.get("curriculum_stage")
    probability = state.get("curriculum_replay_probability")
    validate_curriculum_assignment(plan, stage, probability)
    return {**(config or {}), CURRICULUM_STAGE_PARAMETER: ConstantSettings(value=float(stage)),
            CURRICULUM_REPLAY_PARAMETER: ConstantSettings(value=float(probability))}


def curriculum_actor_args(run_options, stage, probability):
    plan = curriculum_from_options(run_options)
    if plan is None:
        return run_options.env_settings.env_args
    validate_curriculum_assignment(plan, stage, probability)
    plan["initial_stage"] = stage
    plan["initial_replay_probability"] = probability
    return [_encode_curriculum_payload(plan) if arg.startswith(CURRICULUM_FLAG) else arg
            for arg in run_options.env_settings.env_args]


def hybrid_self_play_ratio(run_options):
    """The native learner and its collectors must agree on the Unity role ABI."""
    args = getattr(getattr(run_options, "env_settings", None), "env_args", None) or []
    if HYBRID_SELF_PLAY_FLAG not in args:
        return None
    if args.count(HYBRID_SELF_PLAY_FLAG) != 1:
        raise ValueError("Duplicate hybrid self-play configuration.")
    index = args.index(HYBRID_SELF_PLAY_FLAG)
    if index + 1 >= len(args):
        raise ValueError("Missing hybrid self-play latest ratio.")
    ratio = float(args[index + 1])
    if not math.isfinite(ratio) or not 0 <= ratio <= 1:
        raise ValueError("Hybrid self-play latest ratio must be in [0, 1].")
    return ratio


def hybrid_self_play_behaviors(ratio):
    return {f"BeesRL1v1?team={team}" for team in range(4 if ratio < 1 else 2)}


def is_current_self_play_behavior(behavior_id):
    return behavior_id in ("BeesRL1v1?team=0", "BeesRL1v1?team=1")


# Protocol 5 separates large contiguous observation buffers from pickle's
# object graph. The broker can validate arrays directly over the received
# frame. The learner copies reusable remote shared-memory buffers, but can
# retain private mappings of immutable local frames through exported arrays.
_FRAME_MAGIC = b"BEESBUF1"
_ALIGNED_FRAME_MAGIC = b"BEESBUF2"
_NUMERIC_FRAME_MAGIC = b"BEESNUM2"
_FRAME_HEADER = struct.Struct("!8sQQ")
_FRAME_LENGTH = struct.Struct("!Q")
_MIN_EXTERNAL_BUFFER = 4096
_MIN_SCATTER_BUFFER = 512
_MAX_SCATTER_EXTENTS = 65536


def _validate_typed_group_lengths(array, lengths):
    import numpy as np
    if (type(lengths) is not np.ndarray or lengths.ndim != 1
            or lengths.dtype != np.int32 or np.any(lengths < 0)
            or int(lengths.sum(dtype=np.int64)) != len(array)):
        raise ValueError("Malformed typed group action field.")


class _AdmissionActionField:
    """A validated row count, deliberately not a trainable AgentBufferField."""
    __slots__ = ("count","terminal")

    def __init__(self, count, terminal=None):
        self.count,self.terminal = count,terminal

    def __len__(self):
        return self.count

    def __getitem__(self,index):
        # Admission checks only the actual terminal reward/done fields.
        # Do not expand or retain all numerical rows just to validate them.
        if self.count and index in (-1,self.count-1) and self.terminal is not None:
            return self.terminal
        raise IndexError("Admission field exposes only a scalar terminal row.")


def _admit_typed_action_field(field_type, state, array, lengths):
    import numpy as np
    from mlagents.trainers.buffer import AgentBufferField

    if (not isinstance(field_type, type) or not issubclass(field_type, AgentBufferField)
            or not isinstance(state, dict) or type(array) is not np.ndarray
            or array.ndim < 1 or array.dtype.hasobject):
        raise ValueError("Malformed typed action field.")
    if lengths is not None:
        _validate_typed_group_lengths(array, lengths)
    # Admission validates the exact field lengths and terminal reward
    # metadata, not per-step action values. Only the learner may expand
    # these arrays into stock fields. The broker forwards the original
    # verified serialized bytes and cannot train with these placeholders.
    terminal = None
    if array.ndim==1:
        if lengths is None and len(array):
            terminal = array[-1]
        elif lengths is not None and len(lengths):
            terminal = array[len(array)-int(lengths[-1]):]
    return _AdmissionActionField(len(array) if lengths is None else len(lengths),terminal)


def _restore_typed_action_field(field_type, state, array, lengths):
    # Restore the stock list-compatible field. NumPy rows share one
    # protocol-5 allocation, rather than individual pickle records.
    field = field_type.__new__(field_type)
    field.__dict__.update(state)
    if lengths is None:
        list.extend(field, array)
        field._bees_typed_array = array
    else:
        _validate_typed_group_lengths(array, lengths)
        start = 0
        for count in lengths:
            end = start + int(count)
            list.append(field, list(array[start:end]))
            start = end
        field._bees_typed_group = (array, lengths)
    return field


class TypedActionField:
    """Learner-owned typed action chunks, with an explicit stock fallback.

    The cached feed-forward learner consumes the original arrays rather
    than manufacturing a NumPy row object (and group list) for every
    experience. A growing update field retains immutable chunks in FIFO
    order; only the vendor compatibility boundary expands them into lists.
    """
    def __init__(self, array=None, lengths=None, *, padding_value=0):
        self.parts = [] if array is None else [(array,lengths)]
        self.count = 0 if array is None else len(array) if lengths is None else len(lengths)
        self.padding_value = padding_value

    def __len__(self):
        return self.count

    @property
    def _bees_typed_array(self):
        if len(self.parts)==1 and self.parts[0][1] is None:
            return self.parts[0][0]
        return None

    @property
    def _bees_typed_group(self):
        if len(self.parts)==1 and self.parts[0][1] is not None:
            return self.parts[0]
        return None

    def extend_typed(self, field):
        if not isinstance(field,TypedActionField):
            return False
        if not field.parts:
            return True
        if self.parts:
            array,lengths = self.parts[0]
            if any((other_lengths is None)!=(lengths is None)
                   or other.shape[1:]!=array.shape[1:] or other.dtype!=array.dtype
                   for other,other_lengths in field.parts):
                return False
        self.parts.extend(field.parts)
        self.count += len(field)
        return True

    def __iter__(self):
        for array,lengths in self.parts:
            if lengths is None:
                yield from array
            else:
                start = 0
                for count in lengths.tolist():
                    end = start+count
                    yield list(array[start:end])
                    start = end

    def to_stock(self):
        from mlagents.trainers.buffer import AgentBufferField
        field = AgentBufferField()
        field.padding_value = self.padding_value
        list.extend(field,self)
        return field

    def __getitem__(self,index):
        import operator
        if isinstance(index,slice):
            return self.to_stock()[index]
        index = operator.index(index)
        if index<0:
            index += self.count
        if not 0<=index<self.count:
            raise IndexError("action field index out of range")
        for array,lengths in self.parts:
            count = len(array) if lengths is None else len(lengths)
            if index<count:
                if lengths is None:
                    return array[index]
                start = int(lengths[:index].sum(dtype="int64"))
                return list(array[start:start+int(lengths[index])])
            index -= count
        raise IndexError("action field index out of range")

    def __array__(self,dtype=None,copy=None):
        import numpy as np
        if self.parts and all(lengths is None for _,lengths in self.parts):
            value = (self.parts[0][0] if len(self.parts)==1 else
                     np.concatenate([array for array,_ in self.parts]))
            return np.array(value,dtype=dtype,copy=True) if copy else np.asarray(value,dtype=dtype)
        return np.asarray(self.to_stock(),dtype=dtype)

    def padded_to_batch(self,*args,**kwargs):
        return self.to_stock().padded_to_batch(*args,**kwargs)

    def get_batch(self,*args,**kwargs):
        return self.to_stock().get_batch(*args,**kwargs)

    def to_ndarray(self):
        import numpy as np
        return np.array(self)

    def replace_last_scalar(self,value):
        # Rating-marker removal is a learner-only mutation. Never write
        # through the immutable collector-owned source or its retry bytes.
        if not self.parts:
            raise IndexError("Empty scalar trajectory field.")
        array,lengths = self.parts[-1]
        if lengths is not None or array.ndim!=1:
            raise ValueError("Expected a fixed scalar trajectory field.")
        owned = array.copy()
        owned[-1] = value
        self.parts[-1] = (owned,None)

    def reset_field(self):
        self.parts.clear()
        self.count = 0

    def append_to(self, buffer, key):
        """Append this typed field without expanding existing rows."""
        target = buffer[key]
        if not isinstance(target,TypedActionField) and not len(target):
            target = buffer[key] = TypedActionField(padding_value=target.padding_value)
        if isinstance(target,TypedActionField):
            if target.extend_typed(self):
                return
            target = buffer[key] = target.to_stock()
        target.extend(self)


def restore_typed_buffer_fields(buffer):
    """Expose actual ML-Agents lists before entering a vendor mutation path."""
    for key,field in list(buffer.items()):
        if isinstance(field,(TypedActionField,TypedObservationField,TeamColumnField)):
            buffer[key] = field.to_stock()


def _restore_learner_typed_action_field(field_type,state,array,lengths,*,verified=False):
    from mlagents.trainers.buffer import AgentBufferField

    if field_type is not AgentBufferField or set(state)-{"padding_value"}:
        return _restore_typed_action_field(field_type,state,array,lengths)
    if not verified:
        _admit_typed_action_field(field_type,state,array,lengths)
    else:
        # Action arrays are small compared with the observation table.
        # Detach them from the sealed frame so a frozen PPO action chunk
        # cannot retain the entire upload's raw observation backing.
        array = array.copy()
        lengths = None if lengths is None else lengths.copy()
    return TypedActionField(array,lengths,padding_value=state.get("padding_value",0))


def _restore_verified_typed_action_field(field_type,state,array,lengths):
    return _restore_learner_typed_action_field(field_type,state,array,lengths,verified=True)


def _restore_borrowed_typed_action_field(field_type,state,array,lengths):
    # Small action slices must not retain a large observation allocation.
    _admit_typed_action_field(field_type,state,array,lengths)
    return _restore_learner_typed_action_field(field_type,state,array,lengths,verified=True)


def _chunked_action_count(field_type,state,arrays):
    import numpy as np
    from mlagents.trainers.buffer import AgentBufferField
    if (field_type is not AgentBufferField or type(state) is not dict
            or set(state)-{"padding_value"} or type(arrays) is not tuple or not arrays
            or any(type(array) is not np.ndarray or array.ndim<1 or not len(array)
                   or array.dtype.hasobject or not array.flags.c_contiguous for array in arrays)):
        raise ValueError("Invalid chunked action column.")
    first = arrays[0]
    if any(array.dtype!=first.dtype or array.shape[1:]!=first.shape[1:] for array in arrays):
        raise ValueError("Inconsistent chunked action column.")
    return sum(map(len,arrays))


def _admit_chunked_action_field(field_type,state,arrays):
    count = _chunked_action_count(field_type,state,arrays)
    return _AdmissionActionField(count,arrays[-1][-1] if arrays[-1].ndim==1 else None)


def _restore_chunked_action_field(field_type,state,arrays):
    _chunked_action_count(field_type,state,arrays)
    field = field_type()
    field.padding_value = state.get("padding_value",0)
    for array in arrays:
        list.extend(field,array)
    return field


def _restore_learner_chunked_action_field(field_type,state,arrays,*,detach=False):
    count = _chunked_action_count(field_type,state,arrays)
    field = TypedActionField(padding_value=state.get("padding_value",0))
    field.parts = [(array.copy() if detach else array,None) for array in arrays]
    field.count = count
    return field


def _restore_detached_chunked_action_field(field_type,state,arrays):
    return _restore_learner_chunked_action_field(field_type,state,arrays,detach=True)


class TeamBoundaryRows:
    """One ordered team snapshot, shared by every focal decision at a boundary."""
    __slots__ = ("rows","positions")

    def __init__(self,members):
        self.rows = tuple(value for _,value in members)
        self.positions = {identity:i for i,(identity,_) in enumerate(members)}

    @classmethod
    def from_mapping(cls,members):
        # Snapshot values and identity order directly. Avoid the temporary
        # tuple of (identity,status) pairs in the per-decision hot path.
        result = cls.__new__(cls)
        result.rows = tuple(members.values())
        result.positions = {identity:i for i,identity in enumerate(members)}
        return result


class TeamGroupRow:
    """Focal-excluded view of one column, not a copied groupmate list."""
    __slots__ = ("team","excluded","column")

    def __init__(self,team,excluded,column):
        self.team,self.excluded,self.column = team,excluded,column

    def __len__(self):
        return len(self.team.rows)-1

    def __iter__(self):
        for i,row in enumerate(self.team.rows):
            if i!=self.excluded:
                yield row[self.column]

    def __reduce_ex__(self,protocol):
        # Non-typed/older wire capabilities still receive stock lists.
        return list,(tuple(self),)


class TeamColumnField:
    """Five group columns share ONE ordered boundary/exclusion stream.

    The local uploader consumes the references directly. Materialize the
    original stock list only when an older receiver needs the old wire ABI.
    """
    __slots__ = ("references","column","padding_value")

    def __init__(self,references,column,padding_value=0):
        self.references,self.column = references,column
        self.padding_value = padding_value

    def __len__(self):
        return len(self.references)

    def __iter__(self):
        return (TeamGroupRow(team,excluded,self.column)
                for team,excluded in self.references)

    def __getitem__(self,index):
        if isinstance(index,slice):
            return [TeamGroupRow(team,excluded,self.column)
                    for team,excluded in self.references[index]]
        team,excluded = self.references[index]
        return TeamGroupRow(team,excluded,self.column)

    def to_stock(self):
        from mlagents.trainers.buffer import AgentBufferField
        field = AgentBufferField(list(row) for row in self)
        field.padding_value = self.padding_value
        return field

    def __reduce_ex__(self,protocol):
        from mlagents.trainers.buffer import AgentBufferField
        return AgentBufferField,(tuple(self),),{"padding_value":self.padding_value}


def _validate_indexed_group_action(field_type,state,table,indices,lengths):
    import numpy as np
    if (type(table) is not np.ndarray or table.ndim not in (1,2)
            or (table.ndim==2 and table.dtype not in (np.dtype(np.float32),np.dtype(np.int64)))
            or (table.ndim==1 and table.dtype not in (np.dtype(np.float32),np.dtype(np.bool_)))
            or not table.flags.c_contiguous
            or type(indices) is not np.ndarray or indices.ndim!=1
            or indices.dtype!=np.int32 or not indices.flags.c_contiguous
            or (len(indices) and (indices.min()<0 or indices.max()>=len(table)))):
        raise ValueError("Invalid indexed group action table.")
    field = _admit_typed_action_field(field_type,state,indices,lengths)
    if table.ndim==1 and lengths is not None and len(lengths):
        field.terminal = table[indices[len(indices)-int(lengths[-1]):]]
    return field


def _restore_indexed_group_action_field(field_type,state,table,indices,lengths):
    _validate_indexed_group_action(field_type,state,table,indices,lengths)
    return _restore_typed_action_field(field_type,state,table[indices],lengths)


def _restore_learner_indexed_group_action_field(field_type,state,table,indices,lengths):
    _validate_indexed_group_action(field_type,state,table,indices,lengths)
    # One vectorized gather in the learner. No duplicated group action
    # values were retained, flattened or transferred by the collector.
    return _restore_learner_typed_action_field(field_type,state,table[indices],lengths)


# Limit the number of independently addressed spans per publication.
# Highly fragmented/legacy cohorts still use the contiguous team table.
_MAX_SEGMENTED_ACTION_PARTS = 2048


class _SegmentedActionTable:
    """Logical team rows referencing immutable, already retained action spans."""
    def __init__(self,parts,owners,local):
        import numpy as np
        if (type(parts) is not tuple or not 0<len(parts)<=_MAX_SEGMENTED_ACTION_PARTS
                or any(type(p) is not np.ndarray or p.ndim!=2 or not len(p)
                       or p.shape[1]!=11 or not p.flags.c_contiguous
                       or p.dtype not in (np.dtype(np.float32),np.dtype(np.int64))
                       or p.dtype!=parts[0].dtype for p in parts)
                or any(type(a) is not np.ndarray or a.ndim!=1 or a.dtype!=np.int32
                       or not a.flags.c_contiguous or not a.flags.aligned
                       for a in (owners,local))
                or not len(owners) or owners.shape!=local.shape
                or owners.min()<0 or owners.max()>=len(parts) or local.min()<0):
            raise ValueError("Invalid segmented action table.")
        sizes = np.asarray([len(p) for p in parts],dtype=np.int64)
        if np.any(local>=sizes[owners]):
            raise ValueError("Invalid segmented action row.")
        self.parts,self.owners,self.local = parts,owners,local
        self.sizes = sizes
        self.addresses = np.asarray([p.ctypes.data for p in parts],dtype=np.uintp)
        self.shape = (len(owners),11)
        self.dtype = parts[0].dtype

    def __len__(self):
        return len(self.owners)

    def __getitem__(self,index):
        import numpy as np
        owners,local = self.owners[index],self.local[index]
        if np.ndim(owners)==0:
            return self.parts[int(owners)][int(local)]
        result = np.empty((*owners.shape,11),dtype=self.dtype)
        for owner in np.unique(owners):
            selected = owners==owner
            result[selected] = self.parts[int(owner)][local[selected]]
        return result


class _IndexedActionRows:
    """Read-only logical group action rows over the shared team table."""
    def __init__(self,table,indices):
        self.table,self.indices = table,indices
        self.shape = (len(indices),*table.shape[1:])
        self.dtype = table.dtype

    def __len__(self):
        return len(self.indices)

    def __getitem__(self,index):
        return self.table[self.indices[index]]

    def __array__(self,dtype=None,copy=None):
        import numpy as np
        value = self.table[self.indices]
        return np.asarray(value,dtype=dtype)

    def write_padded(self,lengths,destination):
        if isinstance(self.table,_SegmentedActionTable):
            from bees_native_observation_pack import pad_segmented_action_rows
            pad_segmented_action_rows(self.table,self.indices,lengths,destination)
        else:
            from bees_native_observation_pack import pad_indexed_action_rows
            pad_indexed_action_rows(self.table,self.indices,lengths,destination)


def _restore_local_indexed_group_action_field(field_type,state,table,indices,lengths):
    _validate_indexed_group_action(field_type,state,table,indices,lengths)
    return TypedActionField(_IndexedActionRows(table,indices),lengths,
                            padding_value=state.get("padding_value",0))


def _restore_segmented_group_action_field(field_type,state,table,indices,lengths):
    import numpy as np
    if (type(table) is not _SegmentedActionTable
            or type(indices) is not np.ndarray or indices.ndim!=1
            or indices.dtype!=np.int32 or not indices.flags.c_contiguous
            or not indices.flags.aligned or lengths is None
            or (len(indices) and (indices.min()<0 or indices.max()>=len(table)))):
        raise ValueError("Invalid segmented group action references.")
    _admit_typed_action_field(field_type,state,indices,lengths)
    return TypedActionField(_IndexedActionRows(table,indices),lengths,
                            padding_value=state.get("padding_value",0))


def _indexed_group_action_reductions(trajectories,key,column,dtype,storage):
    import numpy as np
    from mlagents.trainers.buffer import AgentBufferField
    empty = np.empty if storage is None else storage.empty
    teams = {}
    selected = []
    count = 0
    for trajectory in trajectories:
        if key not in trajectory.buffer:
            continue
        field = trajectory.buffer[key]
        if not field or not all(isinstance(row,TeamGroupRow) and row.column==column
                                for row in field):
            continue
        lengths = np.fromiter((len(row) for row in field),dtype=np.int32,count=len(field))
        total = int(lengths.sum(dtype=np.int64))
        if not total:
            continue
        selected.append((field,lengths,total))
        for row in field:
            team = row.team
            if team not in teams:
                teams[team] = count
                count += len(team.rows)
    if not selected:
        return {}
    if count>np.iinfo(np.int32).max:
        raise ValueError("Indexed group action table exceeds int32 addressing.")
    first = next(iter(teams)).rows[0][column]
    table = empty((count,*first.shape),dtype=dtype)
    ordinal = np.arange(count,dtype=np.int32)
    for team,start in teams.items():
        stop = start+len(team.rows)
        table[start:stop] = [row[column] for row in team.rows]
    reductions = {}
    for field,lengths,total in selected:
        indices = empty((total,),dtype=np.int32)
        pos = 0
        for row in field:
            start = teams[row.team]
            stop = start+len(row.team.rows)
            excluded = start+row.excluded
            left = row.excluded
            indices[pos:pos+left] = ordinal[start:excluded]
            pos += left
            right = stop-excluded-1
            indices[pos:pos+right] = ordinal[excluded+1:stop]
            pos += right
        reductions[id(field)] = (_restore_indexed_group_action_field,
            (AgentBufferField,{"padding_value":field.padding_value},table,indices,lengths))
    return reductions


def _segmented_team_action_tables(teams,count,storage):
    """Borrow only initialized ranges from original focal action banks.

    A bank is append-only. Its retained row references pin the allocation;
    the inclusive range between referenced rows has already been written.
    Do not publish unused capacity or reconstruct action values.
    """
    import numpy as np
    spans = {}
    owners = storage.empty(count,dtype=np.int32)
    local = storage.empty(count,dtype=np.int32)
    for team,start in teams.items():
        for index,status in enumerate(team.rows,start):
            ref = status[5] if len(status)>5 else None
            if ref is None:
                return None
            arrays,row = ref
            key = id(arrays)
            span = spans.get(key)
            if span is None:
                # The generic prepared POCA contract can also carry
                # non-Bees action shapes. Keep their original reducer.
                if (len(spans)>=_MAX_SEGMENTED_ACTION_PARTS or len(arrays)<2
                        or any(type(array) is not np.ndarray or array.ndim!=2
                               or array.shape[1]!=11 or array.dtype!=np.dtype(dtype)
                               or not array.flags.c_contiguous
                               for array,dtype in zip(arrays[:2],(np.float32,np.int64)))
                        or len(arrays[0])!=len(arrays[1])):
                    return None
                span = spans[key] = [arrays,row,row+1,len(spans)]
            elif row<span[1]:
                span[1] = row
            elif row>=span[2]:
                span[2] = row+1
            if not 0<=row<len(arrays[0]):
                raise ValueError("Retained group action row escaped its bank.")
            owners[index],local[index] = span[3],row
    if sum(hi-lo for _,lo,hi,_ in spans.values())>max(128,4*count):
        return None
    starts = np.asarray([span[1] for span in spans.values()],dtype=np.int32)
    local -= starts[owners]
    return tuple(_SegmentedActionTable(
        tuple(arrays[column][lo:hi] for arrays,lo,hi,_ in spans.values()),owners,local)
        for column in (0,1))


def _shared_team_column_reductions(trajectories,storage,*,segmented=False,team_plan=None):
    """One index plan for all four columns of the same team snapshot."""
    import numpy as np
    from mlagents.trainers.buffer import BufferKey,AgentBufferField
    specs = ((BufferKey.GROUP_CONTINUOUS_ACTION,2,np.float32),
             (BufferKey.GROUP_DISCRETE_ACTION,3,np.int64),
             (BufferKey.GROUPMATE_REWARDS,1,np.float32),
             (BufferKey.GROUP_DONES,4,np.bool_))
    empty = np.empty if storage is None else storage.empty
    teams,selected = {},[]
    reductions = {}
    count = 0
    for trajectory in trajectories:
        fields = tuple(trajectory.buffer.get(key) for key,_,_ in specs)
        if any(not field for field in fields):
            continue
        first = fields[0]
        if type(first) is TeamColumnField:
            references = first.references
            if not all(type(field) is TeamColumnField and field.column==column
                       and field.references is references
                       for field,(_,column,_) in zip(fields,specs)):
                continue
        else:
            if any(not isinstance(field,list) or len(field)!=len(first) for field in fields):
                continue
            # Compatibility for collectors using the old per-column row
            # objects. The new path validates stream identity once.
            if not all(all(type(row) is TeamGroupRow and row.column==column
                           and row.team is focal.team and row.excluded==focal.excluded
                           for row,(_,column,_) in zip(rows,specs))
                       if type(focal) is TeamGroupRow else False
                       for rows in zip(*fields) for focal in rows[:1]):
                continue
            references = [(row.team,row.excluded) for row in first]
        lengths = empty(len(references),dtype=np.int32)
        lengths[:] = [len(team.rows)-1 for team,_ in references]
        total = int(lengths.sum(dtype=np.int64))
        if not total:
            # A solo team still contributes one empty group per decision.
            # Publish it as a ragged numerical column on both the legacy
            # scatter and fixed-manifest routes. Otherwise one empty field
            # converts the entire growing indexed PPO column to Python rows.
            sample = references[0][0].rows[0]
            for field,(_,column,dtype) in zip(fields,specs):
                array = np.empty((0,*np.shape(sample[column])),dtype=dtype)
                reductions[id(field)] = (_restore_typed_action_field,
                    (AgentBufferField,{"padding_value":field.padding_value},array,lengths))
            continue
        selected.append((fields,references,lengths,total))
        for team,_ in references:
            if team not in teams:
                teams[team] = count
                count += len(team.rows)
    if not selected:
        return reductions
    if count>np.iinfo(np.int32).max:
        raise ValueError("Shared team action table exceeds int32 addressing.")
    if team_plan is not None:
        team_plan.update(teams=teams,count=count,fields={})
    sample = next(iter(teams)).rows[0]
    borrowed = _segmented_team_action_tables(teams,count,storage) if segmented else None
    scalar_specs = specs[2:] if borrowed is not None else specs
    copied = tuple(empty((count,*np.shape(sample[column])),dtype=dtype)
                   for _,column,dtype in scalar_specs)
    for team,start in teams.items():
        stop = start+len(team.rows)
        for table,(_,column,_) in zip(copied,scalar_specs):
            table[start:stop] = [row[column] for row in team.rows]
    tables = (*borrowed,*copied) if borrowed is not None else copied
    ordinal = np.arange(count,dtype=np.int32)
    for fields,references,lengths,total in selected:
        indices = empty(total,dtype=np.int32)
        cursor = 0
        for team,excluded in references:
            start = teams[team]
            stop = start+len(team.rows)
            cut = start+excluded
            left,right = cut-start,stop-cut-1
            indices[cursor:cursor+left] = ordinal[start:cut]
            cursor += left
            indices[cursor:cursor+right] = ordinal[cut+1:stop]
            cursor += right
        if team_plan is not None and type(fields[0]) is TeamColumnField:
            # The observation field refers to the same boundary/exclusion
            # stream. Publish its membership plan once for all five columns.
            team_plan["fields"][id(references)] = (references,indices,lengths)
        for field,table in zip(fields,tables):
            restore = (_restore_segmented_group_action_field
                       if type(table) is _SegmentedActionTable else _restore_indexed_group_action_field)
            reductions[id(field)] = (restore,
                (AgentBufferField,{"padding_value":field.padding_value},table,indices,lengths))
    return reductions


def _typed_action_reductions(payload,*,indexed_groups=False,storage=None,segmented=False,
                             team_plan=None,network_numeric=False):
    import numpy as np
    from mlagents.trainers.buffer import BufferKey, AgentBufferField

    trajectories = [t for t in payload.get("trajectories",())
                    if isinstance(t,PreparedPocaTrajectory)]
    reductions = {}
    numeric = network_numeric or (storage is not None and storage.numeric_rewards)
    if indexed_groups:
        if numeric:
            reductions.update(_shared_team_column_reductions(
                trajectories,storage,segmented=segmented,team_plan=team_plan))
        for key,column,dtype in ((BufferKey.GROUP_CONTINUOUS_ACTION,2,np.float32),
                                 (BufferKey.GROUP_DISCRETE_ACTION,3,np.int64)):
            # The common local path already built both action maps and
            # both scalar maps together. Only unmatched legacy fields
            # need the previous individual reducer.
            pending = [t for t in trajectories if key in t.buffer
                       and id(t.buffer[key]) not in reductions]
            reductions.update(_indexed_group_action_reductions(pending,key,column,dtype,storage))
    fixed = (BufferKey.CONTINUOUS_ACTION, BufferKey.DISCRETE_ACTION,
             BufferKey.NEXT_CONT_ACTION, BufferKey.NEXT_DISC_ACTION,
             BufferKey.CONTINUOUS_LOG_PROBS, BufferKey.DISCRETE_LOG_PROBS,
             BufferKey.ACTION_MASK, BufferKey.MASKS)
    if numeric:
        fixed += (BufferKey.GROUP_REWARD,BufferKey.ENVIRONMENT_REWARDS,BufferKey.DONE)
    ragged = (BufferKey.GROUP_CONTINUOUS_ACTION, BufferKey.GROUP_DISCRETE_ACTION,
              BufferKey.GROUP_NEXT_CONT_ACTION, BufferKey.GROUP_NEXT_DISC_ACTION)
    for trajectory in trajectories:
        for key in fixed + ragged:
            if key not in trajectory.buffer:
                continue
            field = trajectory.buffer[key]
            if id(field) in reductions:
                continue
            if isinstance(field,TypedActionField):
                if len(field.parts)>1:
                    if any(lengths is not None for _,lengths in field.parts):
                        raise ValueError("Collector chunked action field must be fixed-width.")
                    arrays = tuple(array for array,_ in field.parts)
                    state = {"padding_value":field.padding_value}
                    _chunked_action_count(AgentBufferField,state,arrays)
                    # Local pooled producers seal fixed-size chunks in
                    # place; the learner consumes them without rejoining
                    # the column during upload.
                    if storage is not None and storage.reusable:
                        reductions[id(field)] = (_restore_chunked_action_field,
                                                  (AgentBufferField,state,arrays))
                    else:
                        reductions[id(field)] = (_restore_typed_action_field,
                            (AgentBufferField,state,np.concatenate(arrays),None))
                    continue
                array,lengths=field.parts[0]
                if not array.flags.c_contiguous or (lengths is not None and not lengths.flags.c_contiguous):
                    raise ValueError("Collector typed action column is not contiguous.")
                reductions[id(field)] = (_restore_typed_action_field,
                    (AgentBufferField,{"padding_value":field.padding_value},array,lengths))
                continue
            if not isinstance(field, list) or not field or not hasattr(field, "__dict__"):
                continue
            if key in ragged and not all(type(row) in (list,TeamGroupRow) for row in field):
                continue
            rows = [item for row in field for item in row] if key in ragged else field
            if not rows:
                continue
            if key == BufferKey.MASKS or (numeric and key in (
                    BufferKey.GROUP_REWARD,BufferKey.ENVIRONMENT_REWARDS,BufferKey.DONE)):
                # Network and shared-memory paths use the same final scalar
                # ABI, even when the producer supplied a legacy list.
                dtype = np.bool_ if key in (BufferKey.MASKS,BufferKey.DONE) else np.float32
                array = np.asarray(rows,dtype=dtype)
                if array.ndim!=1:
                    continue
            else:
                if type(rows[0]) is not np.ndarray:
                    continue
                first = rows[0]
                if (first.dtype.hasobject or not all(type(row) is np.ndarray and
                        row.shape == first.shape and row.dtype == first.dtype for row in rows)):
                    continue
                dtype = (np.int64 if key in (BufferKey.DISCRETE_ACTION,BufferKey.NEXT_DISC_ACTION,
                          BufferKey.GROUP_DISCRETE_ACTION,BufferKey.GROUP_NEXT_DISC_ACTION)
                         else np.float32)
                array = np.empty((len(rows),*first.shape),dtype=dtype)
                array[:] = rows
            lengths = np.asarray([len(row) for row in field], dtype=np.int32) if key in ragged else None
            state = {name: value for name, value in vars(field).items()
                     if name not in ("_bees_typed_array", "_bees_typed_group")}
            reductions[id(field)] = (_restore_typed_action_field,
                                      (type(field), state, array, lengths))
    return reductions


def _observation_popcounts():
    # Cache the immutable lookup without importing NumPy in processes that
    # never handle typed trajectories.
    import numpy as np
    return np.frombuffer(_OBSERVATION_POPCOUNT_BYTES, dtype=np.uint8)


_OBSERVATION_POPCOUNT_BYTES = bytes(i.bit_count() for i in range(256))


class _TypedObservationTable:
    """One trajectory's compact observation bytes in three typed arrays.

    The pickle envelope holds row identities and references to the table,
    not a bitmap and value-bytes record for every observation. Learner
    decoding owns its arrays or a private mapping of the sealed local frame.
    """
    def __init__(self, width, occupancy, values, offsets):
        import numpy as np

        if (type(width) is not int or not 0 < width <= 1_000_000
                or type(occupancy) is not np.ndarray or occupancy.dtype != np.uint8
                or occupancy.ndim != 2 or occupancy.shape[1] != (width + 7)//8
                or not occupancy.flags.c_contiguous
                or type(values) is not np.ndarray or values.dtype != np.uint8
                or values.ndim != 1 or not values.flags.c_contiguous
                or type(offsets) is not np.ndarray or offsets.dtype != np.int64
                or offsets.shape != (len(occupancy)+1,) or offsets[0] != 0
                or offsets[-1] != len(values)
                or np.any(offsets[1:] < offsets[:-1])
                or (width % 8 and np.any(occupancy[:,-1] >> (width % 8)))):
            raise ValueError("Malformed typed observation table.")
        lengths = np.diff(offsets)
        popcounts = _observation_popcounts()
        for start in range(0, len(occupancy), 256):
            end = min(start+256,len(occupancy))
            expected = popcounts[occupancy[start:end]].sum(axis=1,dtype=np.int64)*4
            if not np.array_equal(expected,lengths[start:end]):
                raise ValueError("Malformed typed observation value offsets.")
        self.width,self.occupancy,self.values,self.offsets = width,occupancy,values,offsets

    @property
    def row_count(self):
        return len(self.offsets)-1

    def __reduce_ex__(self, protocol):
        return (type(self),(self.width,self.occupancy,self.values,self.offsets))

    def _row_storage(self):
        rows = getattr(self, "_rows", None)
        if rows is None:
            rows = self._rows = [None] * len(self.occupancy)
            # One flat buffer view per table, rather than two NumPy slice
            # objects and two new buffer exporters per distinct observation.
            self._row_backing = _WireObservationBacking(
                self.width,memoryview(self.occupancy).cast("B"),
                memoryview(self.values),self.offsets)
        return rows

    def _make_row(self, index):
        return _WireObservationRow(self._row_backing,index)

    def _row_lock(self):
        import threading
        lock = self.__dict__.get("_row_cache_lock")
        if lock is None:
            lock = self.__dict__.setdefault("_row_cache_lock",threading.Lock())
        return lock

    def row(self, index):
        if type(index) is not int or not 0 <= index < self.row_count:
            raise ValueError("Invalid typed observation row index.")
        with self._row_lock():
            rows = self._row_storage()
            row = rows[index]
            if row is None:
                row = rows[index] = self._make_row(index)
            return row

    def compact_rows(self, indices):
        # Legacy callers can materialize different fields concurrently.
        # Preserve shared identity across those callers as well as the
        # eager bootstrap references decoded on the receiver thread.
        with self._row_lock():
            rows = self._row_storage()
            make = self._make_row
            result = []
            append = result.append
            for index in indices.tolist():
                row = rows[index]
                if row is None:
                    row = rows[index] = make(index)
                append(row)
            return result

    def dense_row(self, index):
        rows = self.__dict__.setdefault("_dense_rows", {})
        if index not in rows:
            rows[index] = self.row(index).__array__()
        return rows[index]


class _BlockObservationTable(_TypedObservationTable):
    """Immutable transport storage in the exact learner compact-pool ABI."""
    _bees_block_table = True

    def __init__(self,width,offsets,positions,values,metadata=None):
        import numpy as np

        if type(width) is not int or not 0 < width <= 1_000_000:
            raise ValueError("Invalid block observation width.")
        blocks = (width+31)//32
        if (type(offsets) is not np.ndarray or offsets.dtype != np.int64
                or offsets.ndim != 1 or not len(offsets)
                or not offsets.flags.c_contiguous or offsets[0]!=0
                or np.any(offsets[1:]<offsets[:-1])
                or type(positions) is not np.ndarray or positions.dtype!=np.uint16
                or positions.ndim!=1 or not positions.flags.c_contiguous
                or offsets[-1]!=len(positions)
                or (len(positions) and positions.max()>=blocks)
                or type(values) is not np.ndarray or values.dtype!=np.float32
                or values.shape!=(len(positions)+1,32)
                or not values.flags.c_contiguous or values[-1].view(np.uint32).any()):
            raise ValueError("Malformed block observation table.")
        # A decrease or duplicate position is valid only between rows.
        boundaries = np.flatnonzero(positions[1:]<=positions[:-1])+1
        if len(boundaries):
            locations = np.searchsorted(offsets,boundaries)
            if not np.array_equal(offsets[locations],boundaries):
                raise ValueError("Unordered block observation positions.")
        if width%32 and np.any(values[:-1][positions==blocks-1, width%32:].view(np.uint32)):
            raise ValueError("Nonzero padding in block observation table.")
        self.width,self.offsets,self.positions,self.values = width,offsets,positions,values
        if metadata is not None:
            _validate_block_observation_metadata(width,self.row_count,metadata)
        self.static_metadata = metadata

    def __reduce_ex__(self,protocol):
        args = (self.width,self.offsets,self.positions,self.values)
        if self.static_metadata is not None:
            args += (self.static_metadata,)
        return (type(self),args)

    def _row_storage(self):
        rows = getattr(self,"_rows",None)
        if rows is None:
            rows = self._rows = [None]*self.row_count
            self._row_backing = _BlockWireObservationBacking(
                self.width,self.offsets,self.positions,self.values)
        return rows

    def _make_row(self,index):
        return _BlockWireObservationRow(self._row_backing,index)


class _SegmentedObservationTable(_TypedObservationTable):
    """Logical upload row IDs over immutable, collector-written block chunks."""
    _bees_segmented_table = True

    def __init__(self,width,parts,owners,rows):
        import numpy as np
        if (type(parts) is not tuple or not parts
                or any(type(p) is not _BlockObservationTable or p.width!=width for p in parts)
                or type(owners) is not np.ndarray or owners.dtype!=np.int32
                or owners.ndim!=1 or not owners.flags.c_contiguous
                or type(rows) is not np.ndarray or rows.dtype!=np.int32
                or rows.shape!=owners.shape or not rows.flags.c_contiguous
                or not len(rows) or owners.min()<0 or owners.max()>=len(parts)):
            raise ValueError("Invalid segmented observation table.")
        counts = np.empty(len(rows),dtype=np.int64)
        for owner,part in enumerate(parts):
            selected = np.flatnonzero(owners==owner)
            ids = rows[selected]
            if not len(ids) or ids.min()<0 or ids.max()>=part.row_count:
                raise ValueError("Invalid segmented observation row.")
            counts[selected] = part.offsets[ids+1]-part.offsets[ids]
        self.width,self.parts,self.owners,self.rows = width,parts,owners,rows
        self.offsets = np.empty(len(rows)+1,dtype=np.int64)
        self.offsets[0] = 0
        np.cumsum(counts,out=self.offsets[1:])
        self.static_metadata = None

    @property
    def nbytes(self):
        return (sum(p.offsets.nbytes+p.positions.nbytes+p.values.nbytes for p in self.parts)
                +self.owners.nbytes+self.rows.nbytes+self.offsets.nbytes)

    def __reduce_ex__(self,protocol):
        return type(self),(self.width,self.parts,self.owners,self.rows)

    def row(self,index):
        if type(index) is not int or not 0<=index<self.row_count:
            raise ValueError("Invalid segmented observation reference.")
        return self.parts[int(self.owners[index])].row(int(self.rows[index]))

    def compact_rows(self,indices):
        return [self.row(index) for index in indices.tolist()]

    def prepared_metadata(self):
        """Join narrow sidecars, not float observation blocks or weapon sets."""
        import numpy as np
        if self.static_metadata is not None:
            return self.static_metadata
        if any(part.static_metadata is None for part in self.parts):
            return None
        first = self.parts[0].static_metadata
        size = self.row_count
        presence = {name:np.empty((size,*v.shape[1:]),dtype=v.dtype)
                    for name,v in first[0].items()}
        flags,movement,faction = (np.empty((size,*v.shape[1:]),dtype=v.dtype)
                                  for v in first[1:4])
        weapon_parts = [part.static_metadata[4] for part in self.parts]
        weapon_ids = None
        if all(value is not None for value in weapon_parts):
            # Each immutable physical chunk already has interned weapon
            # keys. Unify those keys once, rather than extracting them
            # again from the much larger floating-point observations.
            keys = np.concatenate([value[2] for value in weapon_parts])
            active = np.concatenate([value[1] for value in weapon_parts],axis=0)
            unique,first_indices,inverse = np.unique(keys,return_index=True,return_inverse=True)
            active = active[first_indices]
            bases = np.cumsum([0,*[len(value[2]) for value in weapon_parts]],dtype=np.int64)
            weapon_ids = {name:np.full((size,*v.shape[1:]),-1,dtype=np.int32)
                          for name,v in weapon_parts[0][0].items()}
        for owner,part in enumerate(self.parts):
            selected = np.flatnonzero(self.owners==owner)
            ids = self.rows[selected]
            local_presence,local_flags,local_movement,local_faction,local_weapon = part.static_metadata
            for name,dest in presence.items():
                dest[selected] = local_presence[name][ids]
            flags[selected],movement[selected],faction[selected] = (
                local_flags[ids],local_movement[ids],local_faction[ids])
            if weapon_ids is not None:
                for name,dest in weapon_ids.items():
                    local = local_weapon[0][name][ids]
                    valid = local>=0
                    local[valid] = inverse[bases[owner]+local[valid]]
                    dest[selected] = local
        weapon_data = None if weapon_ids is None else (weapon_ids,active,unique)
        result = (presence,flags,movement,faction,weapon_data)
        # Do not keep a second retained metadata representation: cache
        # only on the logical table for its existing staging lifetime.
        self.static_metadata = result
        return result

    def pool(self,ids,max_bytes,require_savings=False):
        import numpy as np
        from mlagents.torch_utils import torch
        from bees_poca_compact_observations import CompactObservationPool,SegmentedCompactObservationPool
        ids = np.asarray(ids,dtype=np.int64)
        counts = self.offsets[ids+1]-self.offsets[ids]
        size = (len(ids)+1)*8+int(counts.sum())*130+128
        if size>max_bytes or (require_savings and size*4>len(ids)*self.width*12):
            return None
        owners,local = np.unique(self.owners[ids],return_inverse=True)
        pools = []
        for owner in owners:
            part = self.parts[int(owner)]
            # Arrays are backed by private receiver mappings. Cache the
            # physical pool on its table, not on the logical selection.
            pool = getattr(part,"_bees_physical_pool",None)
            if pool is None:
                candidate = CompactObservationPool(part.width,part.offsets,part.positions,
                    torch.from_numpy(part.values if part.values.flags.writeable else part.values.copy()))
                pool = part.__dict__.setdefault("_bees_physical_pool",candidate)
            pools.append(pool)
        return SegmentedCompactObservationPool(pools,local.astype(np.int32,copy=False),
                                               self.rows[ids],counts)


def _restore_verified_block_observation_table(width,offsets,positions,values,metadata=None):
    table = _BlockObservationTable.__new__(_BlockObservationTable)
    table.width,table.offsets,table.positions,table.values = width,offsets,positions,values
    table.static_metadata = metadata
    return table


def _validate_block_observation_metadata(width,rows,metadata):
    """Validate sidecar layout at admission, never materialize observations."""
    import numpy as np
    from bees_mlagents_ppo_compat import BEES_OBSERVATION_SIZE
    from bees_mlagents_structured_policy import (
        ALLY_COUNT,ENEMY_COUNT,MINING_COUNT,MAP_OBJECT_COUNT,COLLISION_COUNT,
        ENTITY_WEAPON_COUNT,ENEMY_SIZE,ENTITY_BASE_SIZE)
    if width!=BEES_OBSERVATION_SIZE or type(metadata) is not tuple or len(metadata)!=5:
        raise ValueError("Invalid block observation metadata.")
    presence,flags,movement,faction,weapons = metadata
    slots = {"parent":1,"allies":ALLY_COUNT,"enemies":ENEMY_COUNT,
             "mining":MINING_COUNT,"map_objects":MAP_OBJECT_COUNT,
             "collisions":COLLISION_COUNT}

    def valid(value,dtype,shape):
        return (type(value) is np.ndarray and value.dtype==dtype
                and value.shape==shape and value.flags.c_contiguous)

    if (type(presence) is not dict or set(presence)!=set(slots)
            or any(not valid(presence[name],np.bool_,(rows,count))
                   for name,count in slots.items())
            or not valid(flags,np.bool_,(rows,ENTITY_WEAPON_COUNT))
            or not valid(movement,np.float32,(rows,))
            or not valid(faction,np.float32,(rows,))):
        raise ValueError("Malformed block feature metadata.")
    if weapons is None:
        return
    if type(weapons) is not tuple or len(weapons)!=3:
        raise ValueError("Malformed block weapon metadata.")
    ids,active,keys = weapons
    families = ("parent","allies","enemies")
    if (type(keys) is not np.ndarray or keys.dtype!=np.dtype((np.void,(ENEMY_SIZE-ENTITY_BASE_SIZE)*4))
            or keys.ndim!=1 or not keys.flags.c_contiguous
            or not valid(active,np.bool_,(len(keys),ENTITY_WEAPON_COUNT))
            or type(ids) is not dict or set(ids)!=set(families)):
        raise ValueError("Malformed block weapon index.")
    for name in families:
        values = ids[name]
        if (not valid(values,np.int32,(rows,slots[name]))
                or (values.size and (values.min() < -1 or values.max()>=len(keys)))
                or not np.array_equal(values>=0,presence[name])):
            raise ValueError("Invalid block weapon reference.")


def _prepare_block_observation_metadata(table,storage=None):
    """Compute model-independent PPO metadata once, on the uploader."""
    import numpy as np
    from bees_mlagents_ppo_compat import BEES_OBSERVATION_SIZE,_poca_compact_features
    if table.width!=BEES_OBSERVATION_SIZE:
        return None
    bound = 64*1024**2
    if (table.offsets.nbytes+table.positions.nbytes+table.values.nbytes>bound
            or table.row_count*((table.width+31)//32)*4>bound):
        return None
    from mlagents.torch_utils import torch
    from bees_poca_compact_observations import CompactObservationPool,WeaponSetIndex
    try:
        pool = CompactObservationPool(table.width,table.offsets,table.positions,
                                      torch.from_numpy(table.values))
        lookup = pool.cpu_lookup()
        parts = []
        for first in range(0,len(pool),1024):
            count = min(1024,len(pool)-first)
            parts.append(_poca_compact_features(
                lambda rows,columns:pool.cpu_gather(rows+first,columns,lookup),
                [count],[count],raw=True))
        if len(parts)==1:
            presence,flags,movement,faction = parts[0]
            # The wire sidecar requires contiguous arrays. In particular
            # faction is a column view into the feature gather.
            presence = {name:np.ascontiguousarray(value)
                        for name,value in presence.items()}
            flags,movement,faction = map(np.ascontiguousarray,
                                         (flags,movement,faction))
        else:
            presence = {name:np.concatenate([part[0][name] for part in parts])
                        for name in parts[0][0]}
            flags,movement,faction = (np.concatenate([part[index] for part in parts])
                                     for index in (1,2,3))
        weapons = WeaponSetIndex.build([(pool,None)],presence,max_bytes=32*1024**2,
                                       retain_keys=True,compact_lookup=lookup)
        weapon_data = None if weapons is None else (
            weapons.ids,np.ascontiguousarray(weapons.active),weapons.keys)
        if storage is not None:
            # Retain large sidecars in the same leased storage as the
            # observation blocks. Repeated publications of a physical
            # chunk must not copy its feature arrays into new memfds.
            # Small inline fields retain their existing transport cost.
            def retain(array):
                if array.nbytes<_MIN_EXTERNAL_BUFFER:
                    return array
                target = storage.empty(array.shape,array.dtype)
                np.copyto(target,array)
                return target
            presence = {name:retain(array) for name,array in presence.items()}
            flags,movement,faction = map(retain,(flags,movement,faction))
            if weapon_data is not None:
                ids,active,keys = weapon_data
                weapon_data = ({name:retain(array) for name,array in ids.items()},
                               retain(active),retain(keys))
        return presence,flags,movement,faction,weapon_data
    except MemoryError:
        # The receiver already has the bounded exact derivation path.
        return None


def _local_block_observation_table(width,rows,storage=None):
    """Join collector-native blocks; accept older scalar rows during cutover."""
    import numpy as np

    empty = np.empty if storage is None else storage.empty
    if all(isinstance(row,CollectorBitmapObservation) for row in rows):
        from bees_native_observation_pack import bitmap_block_table
        native = bitmap_block_table(width,rows,empty)
        if native is not None:
            return _restore_verified_block_observation_table(width,*native)
        # The ordinary mapped path retains the exact Unity bitmap and
        # block values. Convert the bitmaps in one cohort-wide operation,
        # and copy values directly into the learner's final table.
        offsets = empty(len(rows)+1,dtype=np.int64)
        offsets[0] = 0
        np.cumsum([row.block_count for row in rows],dtype=np.int64,out=offsets[1:])
        positions = empty(int(offsets[-1]),dtype=np.uint16)
        values = empty((len(positions)+1,32),dtype=np.float32)
        values[-1].fill(0)
        blocks = (width+31)//32
        for first in range(0,len(rows),128):
            last = min(first+128,len(rows))
            bitmap = np.frombuffer(b"".join(row.record[4:36] for row in rows[first:last]),
                                   dtype=np.uint8).reshape(last-first,32)
            mask = np.unpackbits(bitmap,axis=1,count=blocks,bitorder="little")
            positions[offsets[first]:offsets[last]] = np.flatnonzero(mask)%blocks
        for i,row in enumerate(rows):
            values[offsets[i]:offsets[i+1]] = row.block_values()
        return _restore_verified_block_observation_table(width,offsets,positions,values)
    if any(isinstance(row,(CollectorBlockObservation,CollectorBitmapObservation)) for row in rows):
        # Only mixed cohorts from a capability transition need conversion.
        native = [row if isinstance(row,CollectorBlockObservation)
                  else row.as_block_row() if isinstance(row,CollectorBitmapObservation)
                  else CollectorBlockObservation.pack(np.asarray(row,dtype=np.float32))
                  for row in rows]
        # Keep consecutive rows from a collector's shared allocation
        # together. Do not construct two ndarray views per observation
        # when the original block arrays can be copied in larger runs.
        runs = []
        offsets = empty(len(rows)+1,dtype=np.int64)
        offsets[0] = 0
        first = 0
        while first<len(native):
            row = native[first]
            backing = row._backing
            index = row._index
            stop = first+1
            while (stop<len(native) and native[stop]._backing is backing
                   and native[stop]._index==index+stop-first):
                stop += 1
            boundaries = backing.offsets[index:index+stop-first+1]
            lo,hi = int(boundaries[0]),int(boundaries[-1])
            if stop==first+1:
                offsets[stop] = hi-lo
            else:
                np.subtract(boundaries[1:],boundaries[:-1],
                            out=offsets[first+1:stop+1])
            runs.append((backing.positions[lo:hi],backing.values[lo:hi]))
            first = stop
        np.cumsum(offsets,out=offsets)
        positions = empty(int(offsets[-1]),dtype=np.uint16)
        values = empty((len(positions)+1,32),dtype=np.float32)
        values[-1].fill(0)
        np.concatenate([pos for pos,_ in runs],out=positions)
        np.concatenate([val for _,val in runs],axis=0,out=values[:-1])
        return _restore_verified_block_observation_table(width,offsets,positions,values)

    blocks = (width+31)//32
    offsets = empty(len(rows)+1,dtype=np.int64)
    offsets[0] = 0

    def bitmap(first,last):
        return np.frombuffer(b"".join(row.occupancy for row in rows[first:last]),
                             dtype=np.uint8).reshape(last-first,-1)

    for first in range(0,len(rows),128):
        last = min(first+128,len(rows))
        mask = bitmap(first,last)
        complete,extra = divmod(mask.shape[1],4)
        counts = np.count_nonzero(np.bitwise_or.reduce(
            mask[:,:complete*4].reshape(last-first,complete,4),axis=2),
            axis=1) if complete else np.zeros(last-first,dtype=np.int64)
        if extra:
            counts += np.bitwise_or.reduce(mask[:,complete*4:],axis=1)!=0
        np.cumsum(counts,dtype=np.int64,out=offsets[first+1:last+1])
        offsets[first+1:last+1] += offsets[first]
    positions = empty(int(offsets[-1]),dtype=np.uint16)
    values = empty((len(positions)+1,32),dtype=np.float32)
    values.fill(0)
    bits = values.view(np.uint32)
    for first in range(0,len(rows),128):
        last = min(first+128,len(rows))
        mask = np.unpackbits(bitmap(first,last),axis=1,count=blocks*32,bitorder="little")
        scalars = np.flatnonzero(mask)
        unique,inverse = np.unique(scalars//32,return_inverse=True)
        source = np.frombuffer(b"".join(row.values for row in rows[first:last]),dtype=np.uint32)
        lo,hi = int(offsets[first]),int(offsets[last])
        if len(source)!=len(scalars) or len(unique)!=hi-lo:
            raise ValueError("Invalid scalar observation extent.")
        positions[lo:hi] = unique%blocks
        bits[lo+inverse,scalars%32] = source
    return _restore_verified_block_observation_table(width,offsets,positions,values)


def _restore_verified_observation_table(width, occupancy, values, offsets):
    # Admission already validated the identical immutable sealed frame.
    table = _TypedObservationTable.__new__(_TypedObservationTable)
    table.width,table.occupancy,table.values,table.offsets = width,occupancy,values,offsets
    return table


def _restore_typed_observation(table,index):
    return table.dense_row(index)


def _restore_typed_compact_observation(table,index):
    return table.row(index)


def _admit_typed_observation(table, index):
    # Construction of the table already validates every bitmap and value
    # extent. Check each reference without creating a row object or two
    # memoryviews which admission would immediately discard.
    if type(table) not in (_TypedObservationTable,_BlockObservationTable,_SegmentedObservationTable) or type(index) is not int or not 0 <= index < table.row_count:
        raise ValueError("Invalid typed observation row index.")
    return None


def wire_group_observation_plan(focal_ids,group_ids,group_lengths,table_rows,*,empty=None):
    """Focal-first logical rows, with exact last-focal/first-extra identity."""
    import numpy as np

    if empty is None:
        empty = np.empty
    count = len(focal_ids)
    maximum = int(group_lengths.max(initial=0))
    if not maximum:
        return focal_ids,empty((count,0),dtype=np.int32)
    # Wire IDs are already canonical. Use a direct map for ordinary
    # uploads, and retain the bounded sparse-domain path for unusual ones.
    if table_rows<=max(4096,4*(count+len(group_ids))):
        from bees_native_observation_pack import group_observation_plan
        native = group_observation_plan(focal_ids,group_ids,group_lengths,
                                        table_rows,maximum,empty)
        if native is not None:
            return native
        focal_codes,group_codes = focal_ids,group_ids
        domain = table_rows
    else:
        _,codes = np.unique(np.concatenate((focal_ids,group_ids)),return_inverse=True)
        focal_codes,group_codes = codes[:count],codes[count:]
        domain = int(codes.max())+1
    mapping = np.full(domain,-1,dtype=np.int32)
    np.maximum.at(mapping,focal_codes,np.arange(count,dtype=np.int32))
    missing = np.flatnonzero(mapping[group_codes]<0)
    row_ids = focal_ids
    if len(missing):
        _,first = np.unique(group_codes[missing],return_index=True)
        extras = missing[np.sort(first)]
        mapping[group_codes[extras]] = count+np.arange(len(extras),dtype=np.int32)
        row_ids = empty(count+len(extras),dtype=np.int32)
        row_ids[:count] = focal_ids
        row_ids[count:] = group_ids[extras]
    lookups = empty((count,maximum),dtype=np.int32)
    lookups.fill(-1)
    starts = np.cumsum(group_lengths,dtype=np.int64)-group_lengths
    owners = np.repeat(np.arange(count,dtype=np.int32),group_lengths)
    slots = np.arange(len(group_ids))-np.repeat(starts,group_lengths)
    lookups[owners,slots] = mapping[group_codes]
    return row_ids,lookups


def _validate_wire_group_plan(table,indices,lengths,plan):
    import numpy as np

    if lengths is None or type(plan) is not tuple or len(plan)!=2:
        raise ValueError("Malformed wire group plan.")
    rows,lookups = plan
    count = len(lengths)
    maximum = int(lengths.max(initial=0))
    if (type(rows) is not np.ndarray or rows.dtype!=np.int32
            or rows.ndim!=1 or not rows.flags.c_contiguous or len(rows)<count
            or len(rows)>count+len(indices)
            or (len(rows) and (rows.min()<0 or rows.max()>=table.row_count))
            or type(lookups) is not np.ndarray or lookups.dtype!=np.int32
            or lookups.shape!=(count,maximum) or not lookups.flags.c_contiguous
            or rows.nbytes+lookups.nbytes>8*1024**2
            or (lookups.size and (lookups.min() < -1 or lookups.max()>=len(rows)))):
        raise ValueError("Invalid wire group plan layout.")
    # Check that the plan preserves every original ordered group reference
    # without sorting or rebuilding the focal/extra identity map.
    valid = np.arange(maximum)[None,:]<lengths[:,None]
    if (np.any(lookups[~valid]!=-1) or np.any(lookups[valid]<0)
            or not np.array_equal(rows[lookups[valid]],indices)):
        raise ValueError("Wire group plan changes observation identities.")


def _validate_observation_field(field_type, state, table, indices, lengths):
    import numpy as np
    from mlagents.trainers.buffer import AgentBufferField

    if (not isinstance(field_type, type) or not issubclass(field_type, AgentBufferField)
            or not isinstance(state, dict) or type(table) not in (_TypedObservationTable,_BlockObservationTable,_SegmentedObservationTable)
            or type(indices) is not np.ndarray or indices.dtype != np.int32
            or indices.ndim != 1 or not len(indices)
            or indices.min() < 0 or indices.max() >= table.row_count):
        raise ValueError("Malformed typed observation field.")
    if lengths is not None:
        _validate_typed_group_lengths(indices, lengths)
    if "_bees_group_plan" in state:
        _validate_wire_group_plan(table,indices,lengths,state["_bees_group_plan"])


def _admit_typed_observation_field(field_type, state, table, indices, lengths):
    _validate_observation_field(field_type, state, table, indices, lengths)
    return _AdmissionActionField(len(indices) if lengths is None else len(lengths))


def _restore_observation_field(field_type, state, table, indices, lengths, *, compact, verified=False):
    if not verified:
        _validate_observation_field(field_type, state, table, indices, lengths)
    field = field_type.__new__(field_type)
    field.__dict__.update({k:v for k,v in state.items() if k!="_bees_group_plan"})
    # Resolve the typed reference vector once, borrowing the wire storage.
    rows = (table.compact_rows(indices) if compact else
            [table.dense_row(index) for index in indices.tolist()])
    if lengths is None:
        list.extend(field, rows)
    else:
        start = 0
        for count in lengths.tolist():
            end = start + count
            list.append(field, rows[start:end])
            start = end
    if compact:
        # The original trajectory can pack its optimizer rows directly
        # from this table. Stock list semantics remain available; the
        # staging path verifies identities before borrowing the arrays.
        field._bees_observation_refs = (table, indices, lengths)
    return field


def _restore_typed_observation_field(field_type, state, table, indices, lengths):
    return _restore_observation_field(field_type, state, table, indices, lengths, compact=False)


def _restore_typed_compact_observation_field(field_type, state, table, indices, lengths):
    return _restore_observation_field(field_type, state, table, indices, lengths, compact=True)


class TypedObservationField:
    """Immutable wire row indices; Python observation objects are a fallback.

    A critic cohort may concatenate these references across tables without
    reconstructing the raw observations. Staging consumes a single
    trajectory's exact reference vectors directly.
    """
    def __init__(self,table=None,indices=None,lengths=None,*,padding_value=0,group_plan=None):
        self.parts = [] if table is None else [(table,indices,lengths)]
        self.count = 0 if table is None else len(indices) if lengths is None else len(lengths)
        self.padding_value = padding_value
        self.group_plan = group_plan

    def __len__(self):
        return self.count

    @property
    def references(self):
        # Wire staging accepts original scalar or block-sparse tables.
        # Completed block tables expose the same lazy field interface,
        # but must never be sent back through scalar wire conversion.
        return (self.parts[0] if len(self.parts)==1
                and not getattr(self.parts[0][0],"_bees_completed_table",False)
                else None)

    def reset_field(self):
        self.parts.clear()
        self.count = 0
        self.group_plan = None

    def group_counts(self):
        import numpy as np
        if not self.parts or any(lengths is None for _,_,lengths in self.parts):
            return None
        return (self.parts[0][2] if len(self.parts)==1 else
                np.concatenate([lengths for _,_,lengths in self.parts]))

    def __iter__(self):
        for table,indices,lengths in self.parts:
            rows = table.compact_rows(indices)
            if lengths is None:
                yield from rows
            else:
                start = 0
                for count in lengths.tolist():
                    end = start+count
                    yield rows[start:end]
                    start = end

    def to_stock(self):
        from mlagents.trainers.buffer import AgentBufferField
        field = AgentBufferField()
        field.padding_value = self.padding_value
        list.extend(field,self)
        return field

    def _slice_rows(self,start,stop):
        import numpy as np
        offset = 0
        for table,indices,lengths in self.parts:
            count = len(indices) if lengths is None else len(lengths)
            first,last = max(0,start-offset),min(count,stop-offset)
            if last>first:
                if lengths is None:
                    yield from table.compact_rows(indices[first:last])
                else:
                    lo = int(lengths[:first].sum(dtype=np.int64))
                    hi = lo+int(lengths[first:last].sum(dtype=np.int64))
                    rows = table.compact_rows(indices[lo:hi])
                    cursor = 0
                    for n in lengths[first:last].tolist():
                        yield rows[cursor:cursor+n]
                        cursor += n
            offset += count
            if offset>=stop:
                break

    def __getitem__(self,index):
        from mlagents.trainers.buffer import AgentBufferField
        import operator
        if isinstance(index,slice):
            start,stop,step = index.indices(len(self))
            if step!=1:
                return self.to_stock()[index]
            return AgentBufferField(self._slice_rows(start,stop))
        index = operator.index(index)
        if index<0:
            index += len(self)
        if not 0<=index<len(self):
            raise IndexError("observation field index out of range")
        value = next(self._slice_rows(index,index+1))
        return AgentBufferField(value) if isinstance(value,list) else value

    def __array__(self,dtype=None,copy=None):
        import numpy as np
        # NumPy's sequence protocol would otherwise call __getitem__ for
        # every row. Materialize the stock sequence exactly once.
        return np.asarray(self.to_stock(),dtype=dtype)

    def to_ndarray(self):
        return self.to_stock().to_ndarray()

    def padded_to_batch(self,*args,**kwargs):
        return self.to_stock().padded_to_batch(*args,**kwargs)

    def get_batch(self,*args,**kwargs):
        return self.to_stock().get_batch(*args,**kwargs)

    def append_to(self,buffer,key):
        target = buffer[key]
        if not isinstance(target,TypedObservationField) and not len(target):
            target = buffer[key] = TypedObservationField(padding_value=target.padding_value)
        if isinstance(target,TypedObservationField):
            target.group_plan = self.group_plan if not target.count else None
            target.parts.extend(self.parts)
            target.count += len(self)
        else:
            target.extend(self)


def _restore_owned_compact_observation_field(field_type,state,table,indices,lengths,*,verified=False):
    from mlagents.trainers.buffer import AgentBufferField

    if field_type is not AgentBufferField or set(state)-{"padding_value","_bees_group_plan"}:
        return _restore_observation_field(field_type,state,table,indices,lengths,
                                          compact=True,verified=verified)
    if not verified:
        _validate_observation_field(field_type,state,table,indices,lengths)
    return TypedObservationField(table,indices,lengths,padding_value=state.get("padding_value",0),
                                 group_plan=state.get("_bees_group_plan"))


def _restore_verified_compact_observation_field(field_type,state,table,indices,lengths):
    return _restore_owned_compact_observation_field(field_type,state,table,indices,lengths,verified=True)


def _typed_observation_reductions(payload, *, typed_fields=False, local_blocks=False,
                                  native_metadata=False,storage=None,team_plan=None):
    """Discover each shared observation and its field index in one pass."""
    import numpy as np
    from mlagents.trainers.trajectory import ObsUtil, GroupObsUtil
    from mlagents.trainers.buffer import AgentBufferField

    reductions = {}
    trajectories = [t for t in payload.get("trajectories",())
                    if isinstance(t, PreparedPocaTrajectory)]
    by_width = {}
    identities = {}
    field_specs = []
    team_observation_ids = {}
    common_team_rows = None
    empty = storage.empty if local_blocks and storage is not None else np.empty

    def register(row):
        if type(row) not in (CollectorObservation,CollectorBlockObservation,CollectorBitmapObservation,
                             CollectorStoredObservation):
            return None
        key = id(row)
        identity = identities.get(key)
        if identity is None:
            bucket = by_width.setdefault(row.width,[])
            identity = (row.width,len(bucket))
            identities[key] = identity
            bucket.append(row)
        return identity

    def visit_field(field, grouped):
        nonlocal common_team_rows
        shared = grouped and type(field) is TeamColumnField and field.column==0
        if typed_fields and shared and team_plan:
            common = team_plan["fields"].get(id(field.references))
            if common is not None and common[0] is field.references:
                if common_team_rows is None:
                    # Translate the action table's canonical member IDs
                    # to observation IDs once. A member can have the same
                    # observation as another boundary; register preserves
                    # the existing observation-identity deduplication.
                    member_ids = np.empty(team_plan["count"],dtype=np.int32)
                    width = None
                    valid = True
                    for team,start in team_plan["teams"].items():
                        identities = [register(row[0]) for row in team.rows]
                        for index,identity in enumerate(identities,start):
                            if identity is None:
                                valid = False
                                member_ids[index] = -1
                                continue
                            row_width,row_index = identity
                            if width is None:
                                width = row_width
                            valid = valid and row_width==width
                            member_ids[index] = row_index
                    common_team_rows = member_ids,width,valid
                member_ids,width,valid = common_team_rows
                if valid:
                    _,indices,lengths = common
                    refs = empty(len(indices),dtype=np.int32)
                    np.take(member_ids,indices,out=refs)
                    field_specs.append((field,width,refs,lengths))
                    return
        eligible = (typed_fields and field and (shared or
                    (isinstance(field,list) and hasattr(field,"__dict__")
                     and (not grouped or all(type(group) in (list,TeamGroupRow) for group in field)))))
        if not eligible:
            for row in (item for group in field for item in group) if grouped else field:
                register(row)
            return
        lengths = (np.fromiter((len(team.rows)-1 for team,_ in field.references),
                               dtype=np.int32,count=len(field)) if shared else
                   np.fromiter((len(group) for group in field),dtype=np.int32,count=len(field))
                   if grouped else None)
        count = int(lengths.sum(dtype=np.int64)) if grouped else len(field)
        if not count:
            return
        width = None
        valid = True

        def indices():
            nonlocal width,valid
            for row in (item for group in field for item in group) if grouped else field:
                identity = register(row)
                if identity is None:
                    valid = False
                    yield -1
                    continue
                row_width,index = identity
                if width is None:
                    width = row_width
                elif row_width!=width:
                    valid = False
                yield index

        if shared or (grouped and all(type(group) is TeamGroupRow and group.column==0 for group in field)):
            # Register each immutable team's observations once and copy
            # focal-excluded integer spans, not repeated Python rows.
            refs = empty(count,dtype=np.int32)
            pos = 0
            references = (field.references if shared else
                          ((group.team,group.excluded) for group in field))
            for team,excluded in references:
                cached = team_observation_ids.get(team)
                if cached is None:
                    ids = [register(row[0]) for row in team.rows]
                    widths = {item[0] for item in ids if item is not None}
                    ok = len(widths)==1 and all(item is not None for item in ids)
                    cached = (np.asarray([item[1] if item is not None else -1 for item in ids],
                                         dtype=np.int32),next(iter(widths),None),ok)
                    team_observation_ids[team] = cached
                team_ids,team_width,ok = cached
                valid = valid and ok and (width is None or width==team_width)
                if width is None:
                    width = team_width
                cut = excluded
                refs[pos:pos+cut] = team_ids[:cut]
                pos += cut
                tail = len(team_ids)-cut-1
                refs[pos:pos+tail] = team_ids[cut+1:]
                pos += tail
        else:
            # fromiter writes the narrow focal column in native NumPy
            # code. Do not trade that for per-row Python assignments just
            # to put these small (often inline) indices in a shared slot.
            refs = np.fromiter(indices(),dtype=np.int32,count=count)
        if valid:
            field_specs.append((field,width,refs,lengths))

    for trajectory in trajectories:
        for key in (ObsUtil.get_name_at(0),ObsUtil.get_name_at_next(0)):
            if key in trajectory.buffer:
                visit_field(trajectory.buffer[key],False)
        for key in (GroupObsUtil.get_name_at(0),GroupObsUtil.get_name_at_next(0)):
            if key in trajectory.buffer:
                visit_field(trajectory.buffer[key],True)
        for row in trajectory.next_obs:
            register(row)
        for group in trajectory.next_group_obs:
            for row in group:
                register(row)

    tables = {}
    for width,rows in by_width.items():
        if len(rows)<2:
            continue
        if (local_blocks and storage is not None and storage.reusable
                and all(type(row) is CollectorStoredObservation and not row.chunk.producer_active
                        for row in rows)):
            # Freeze only the chunks referenced by this upload. Their
            # original block arrays are authoritative; the wire holds a
            # narrow logical-row map, never a consolidated value table.
            parts,owners_by_chunk = [],{}
            owners = storage.empty(len(rows),dtype=np.int32)
            indices = storage.empty(len(rows),dtype=np.int32)
            for i,row in enumerate(rows):
                owner = owners_by_chunk.get(row.chunk)
                if owner is None:
                    owner = owners_by_chunk[row.chunk] = len(parts)
                    parts.append(row.chunk.seal())
                owners[i],indices[i] = owner,row._index
            # Small or scattered cohorts can reference considerably more
            # unfinished rows than they use. Bound retention amplification
            # and keep the existing exact consolidated path for those.
            physical = sum(p.values.nbytes+p.positions.nbytes+p.offsets.nbytes for p in parts)
            candidate = None
            if physical<=64*1024**2:
                # The segmented table already computes exact block counts
                # in vectorized runs. Reuse its offsets for admission
                # rather than visiting every row again and creating two
                # temporary ndarray views just to count their bytes.
                candidate = _SegmentedObservationTable(width,tuple(parts),owners,indices)
                logical = int(candidate.offsets[-1])*130+len(rows)*8
            if candidate is not None and physical<=max(2*1024**2,4*logical):
                if native_metadata:
                    for chunk in owners_by_chunk:
                        chunk.prepare_metadata()
                table = candidate
                with storage.lock:
                    storage.observation_segmented_rows += len(rows)
                    storage.observation_segmented_bytes += logical
            else:
                with storage.lock:
                    storage.observation_consolidated_rows += len(rows)
                table = _local_block_observation_table(width,rows,storage)
                if native_metadata:
                    table.static_metadata = _prepare_block_observation_metadata(table,storage)
        elif local_blocks:
            table = _local_block_observation_table(width,rows,storage)
            if native_metadata:
                table.static_metadata = _prepare_block_observation_metadata(table,storage)
        else:
            occupancy = np.frombuffer(b"".join(row.occupancy for row in rows),dtype=np.uint8).reshape(len(rows),-1)
            values = np.frombuffer(b"".join(row.values for row in rows),dtype=np.uint8)
            offsets = np.empty(len(rows)+1,dtype=np.int64)
            offsets[0] = 0
            np.cumsum([len(row.values) for row in rows],dtype=np.int64,out=offsets[1:])
            table = _restore_verified_observation_table(width,occupancy,values,offsets)
        tables[width] = table
        reductions.update((id(row),(_restore_typed_observation,(table,index)))
                          for index,row in enumerate(rows))
    group_plans = {}
    if local_blocks and native_metadata:
        fields = {id(field):(width,indices,lengths)
                  for field,width,indices,lengths in field_specs}
        for trajectory in trajectories:
            focal = trajectory.buffer.get(ObsUtil.get_name_at(0))
            group = trajectory.buffer.get(GroupObsUtil.get_name_at(0))
            f,g = fields.get(id(focal)),fields.get(id(group))
            if f is None or g is None or f[0]!=g[0] or f[2] is not None or g[2] is None:
                continue
            table = tables.get(f[0])
            if table is None or len(f[1])!=len(g[2]):
                continue
            maximum = int(g[2].max(initial=0))
            if (len(f[1])*(maximum+1)+len(g[1]))*4>8*1024**2:
                continue
            group_plans[id(group)] = wire_group_observation_plan(
                f[1],g[1],g[2],table.row_count,empty=empty)
    for field,width,indices,lengths in field_specs:
        table = tables.get(width)
        if table is not None:
            shared = type(field) is TeamColumnField
            state = ({"padding_value":field.padding_value} if shared else
                     {k:v for k,v in vars(field).items()
                      if k not in ("_bees_observation_refs","_bees_group_plan")})
            plan = group_plans.get(id(field))
            if plan is not None:
                state["_bees_group_plan"] = plan
            reductions[id(field)] = (_restore_typed_observation_field,
                (AgentBufferField if shared else type(field),state,table,indices,lengths))
    return reductions


LOCAL_EXPERIENCE_SLAB_BYTES = 64 * 1024**2


def _retire_collector_mapping(registry,lock,key,fd,idle,closed,pooled):
    import os
    with lock:
        registry.pop(key,None)
        if pooled and not closed[0]:
            idle.append(fd)
        else:
            os.close(fd)


def _release_scatter_read_lease(fd):
    import os
    os.close(fd)


def collector_backing_valid(fd, info):
    """Sealed memfds, or anonymous disk overflow owned by this local job."""
    import errno,fcntl,os,stat
    if not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid():
        return False
    seals = fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW
    try:
        if fcntl.fcntl(fd,fcntl.F_GET_SEALS)&seals==seals:
            return True
    except OSError as exc:
        if exc.errno not in (errno.EINVAL,errno.ENOTTY,errno.EOPNOTSUPP):
            raise
    root = os.environ.get("BEES_LOCAL_EXPERIENCE_SPILL_ROOT")
    if not root or info.st_nlink or stat.S_IMODE(info.st_mode)!=0o600:
        return False
    target = os.readlink(f"/proc/self/fd/{fd}")
    if not target.endswith(" (deleted)"):
        return False
    path = target[:-10]
    return (os.path.dirname(path)==os.path.realpath(root)
            and os.path.basename(path).startswith(("bees-experience-","#")))


class CollectorSharedStorage:
    """Fixed reusable backing slots, plus a bounded-size spill allocation.

    A sender view or an immutable in-flight upload holds its source mapping.
    The receiving process holds an independent shared file lock until its
    last mapped view dies. Recycle only after BOTH lifetimes end.
    """
    SLAB_BYTES = 8 * 1024**2
    # 32 slots held only 256 MiB per collector. A full-team trajectory
    # and the learner reservoir can pin many more slabs simultaneously.
    # Keep the existing mailbox ABI and bounded descriptor ownership.
    SLOT_COUNT = 96

    def __init__(self,reusable=False,numeric_rewards=False,small_scatter_extents=False):
        import threading,os,mmap
        self.lock = threading.RLock()
        self.registry = {}
        self.mapping = None
        self.cursor = 0
        self.idle = []
        self.fixed_mappings = {}
        self.closed = [False]
        self.reuses = 0
        self.spills = 0
        self.large_spills = 0
        self.numeric_fallbacks = {}
        self.observation_retained_rows = 0
        self.observation_segmented_rows = 0
        self.observation_consolidated_rows = 0
        self.observation_segmented_bytes = 0
        self.quarantined = set()
        self.reusable = reusable
        self.numeric_rewards = numeric_rewards
        self.small_scatter_extents = small_scatter_extents
        self.spill_root = None
        self.spill_memory = None
        self.disk_spills = 0
        self.disk_spill_bytes = 0
        self._last_trim = 0.0
        if reusable:
            import os
            root = os.environ.get("BEES_LOCAL_EXPERIENCE_SPILL_ROOT")
            if root:
                from bees_runtime_capacity import ExperiencePoolMemory
                self.spill_root = os.path.realpath(root)
                self.spill_memory = ExperiencePoolMemory.create()
                if self.spill_memory is None:
                    raise RuntimeError("Local experience memory budget unavailable.")
        # Reserve the fixed backing files once at session startup. Linux
        # memfd pages are committed on first write, not all at ftruncate.
        for _ in range(self.SLOT_COUNT if reusable else 0):
            fd = None
            try:
                fd = self._file(self.SLAB_BYTES)
                mapping = mmap.mmap(fd,self.SLAB_BYTES,access=mmap.ACCESS_WRITE)
            except OSError:
                if fd is not None:
                    os.close(fd)
                break
            self.fixed_mappings[fd] = mapping
            self.idle.append(fd)
        self.fixed = tuple(self.idle)
        self.slot_by_fd = {fd:index for index,fd in enumerate(self.fixed)}

    def mailbox_slots(self,frame):
        slots = []
        with self.lock:
            if self.closed[0]:
                return None
            for fd in frame.fds:
                slot = self.slot_by_fd.get(fd)
                if slot is None or self.fixed[slot] in self.quarantined:
                    return None
                slots.append(slot)
        return tuple(slots)

    def quarantine(self,slots):
        # A disconnected, unacknowledged publisher cannot prove that a
        # consumer has acquired its read lease. Never overwrite these
        # backing files again in this session.
        with self.lock:
            self.quarantined.update(self.fixed[slot] for slot in slots)

    def quarantine_frame(self,frame):
        slots = []
        for fd in frame.fds:
            slot = self.slot_by_fd.get(fd)
            if slot is not None:
                slots.append(slot)
        self.quarantine(slots)

    @staticmethod
    def _file(size):
        import os,fcntl
        fd = os.memfd_create("bees-collector-experience",os.MFD_CLOEXEC|os.MFD_ALLOW_SEALING)
        try:
            os.ftruncate(fd,size)
            fcntl.fcntl(fd,fcntl.F_ADD_SEALS,
                        fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW)
            return fd
        except BaseException:
            os.close(fd)
            raise

    def _disk_file(self, size):
        """Reclaimable overflow; the last mapping/FD release deletes the file."""
        import os,tempfile
        try:
            from pathlib import Path
            root = Path(self.spill_root)
            mounts = []
            for line in Path("/proc/self/mountinfo").read_text().splitlines():
                left,right = line.split(" - ",1)
                name = left.split()[4]
                for escaped,char in ((r"\040"," "),(r"\011","\t"),
                                     (r"\012","\n"),(r"\134","\\")):
                    name = name.replace(escaped,char)
                mount = Path(name)
                if root==mount or mount in root.parents:
                    mounts.append((len(mount.parts),right.split()[0]))
            if not mounts or max(mounts)[1] in ("tmpfs","ramfs","hugetlbfs"):
                raise OSError("Experience overflow requires disk-backed storage.")
            space = os.statvfs(root)
            reserve = max(1024**3,space.f_blocks*space.f_frsize//20)
            if space.f_bavail*space.f_frsize < size+reserve:
                raise OSError("Insufficient disk headroom for experience overflow.")
            with tempfile.TemporaryFile(prefix="bees-experience-",dir=root) as stream:
                os.fchmod(stream.fileno(),0o600)
                # Reserve disk blocks up front, not during a Unity mmap write.
                os.posix_fallocate(stream.fileno(),0,size)
                if not collector_backing_valid(stream.fileno(),os.fstat(stream.fileno())):
                    raise OSError("Invalid anonymous experience overflow backing.")
                fd = os.dup(stream.fileno())
            self.disk_spills += 1
            self.disk_spill_bytes += size
            return fd
        except (OSError,ValueError) as exc:
            # Never replace a failed pressure spill with anonymous RAM.
            raise RuntimeError("Cannot allocate local experience overflow: "+str(exc)) from exc

    def _trim_idle(self):
        """Decommit only slots with neither sender views nor a receiver lease."""
        import fcntl,mmap,time
        now = time.monotonic()
        if now-self._last_trim<0.25 or not hasattr(mmap,"MADV_REMOVE"):
            return
        self._last_trim = now
        for fd in self.idle:
            if fd in self.quarantined:
                continue
            try:
                fcntl.flock(fd,fcntl.LOCK_EX|fcntl.LOCK_NB)
            except BlockingIOError:
                continue
            try:
                self.fixed_mappings[fd].madvise(mmap.MADV_REMOVE)
            except (OSError,ValueError):
                pass
            finally:
                fcntl.flock(fd,fcntl.LOCK_UN)

    def _new(self, size):
        import os,mmap,fcntl,ctypes,weakref
        size = max(self.SLAB_BYTES,(size+mmap.PAGESIZE-1)//mmap.PAGESIZE*mmap.PAGESIZE)
        memory = self.spill_memory
        pressure = memory is not None and memory.sample()<=2*memory.reserve+size
        if pressure:
            self._trim_idle()
        fd = None
        pooled = False
        if size == self.SLAB_BYTES:
            for index,candidate in enumerate(self.idle):
                if candidate in self.quarantined:
                    continue
                try:
                    # The receiver uses a separately opened file
                    # description, not a dup of our descriptor.
                    fcntl.flock(candidate,fcntl.LOCK_EX|fcntl.LOCK_NB)
                except BlockingIOError:
                    continue
                fcntl.flock(candidate,fcntl.LOCK_UN)
                fd = self.idle.pop(index)
                pooled = True
                self.reuses += 1
                break
        if fd is None:
            fd = self._disk_file(size) if pressure else self._file(size)
            self.spills += 1
            self.large_spills += int(size>self.SLAB_BYTES)
        if memory is not None and (pooled or not pressure):
            memory.account_retained(size)
        try:
            if pooled:
                # Persistent mmap owns the reserved address range.
                # The ephemeral buffer exporter is the allocation lease:
                # ndarray.base and all derived views keep it alive. The
                # exporter pins the mapping even after storage.close().
                mapping = (ctypes.c_ubyte*size).from_buffer(self.fixed_mappings[fd])
            else:
                mapping = mmap.mmap(fd,size,access=mmap.ACCESS_WRITE)
            address = ctypes.addressof(ctypes.c_char.from_buffer(mapping))
            key = id(mapping)
            self.registry[key] = (weakref.ref(mapping),fd,size,address)
            weakref.finalize(mapping,_retire_collector_mapping,
                             self.registry,self.lock,key,fd,self.idle,
                             self.closed,pooled).atexit = False
            return mapping
        except BaseException as exc:
            if pooled:
                self.idle.append(fd)
            else:
                os.close(fd)
            if pressure and isinstance(exc,(OSError,MemoryError)):
                raise RuntimeError("Cannot map local experience under memory pressure.") from exc
            raise

    def empty(self,shape,dtype):
        import math
        import numpy as np
        shape = (shape,) if isinstance(shape,int) else tuple(shape)
        dtype = np.dtype(dtype)
        size = math.prod(shape)*dtype.itemsize
        if not size:
            return np.empty(shape,dtype=dtype)
        if dtype.hasobject:
            raise ValueError("Shared numerical experience cannot contain Python objects.")
        with self.lock:
            if self.closed[0]:
                return np.empty(shape,dtype=dtype)
            start = (self.cursor+63)&~63
            if self.mapping is None or start+size>len(self.mapping):
                try:
                    self.mapping = self._new(size)
                except OSError:
                    return np.empty(shape,dtype=dtype)
                start = 0
            result = np.ndarray(shape,dtype=dtype,buffer=self.mapping,offset=start)
            self.cursor = start+size
            return result

    def describe(self,view):
        import numpy as np
        source = view.obj
        while isinstance(source,(np.ndarray,memoryview)):
            source = source.base if isinstance(source,np.ndarray) else source.obj
        with self.lock:
            record = self.registry.get(id(source))
            if record is None or record[0]() is not source:
                return None
            _,fd,size,address = record
            offset = np.frombuffer(view,dtype=np.uint8).ctypes.data-address
            if not 0<=offset<=offset+view.nbytes<=size:
                raise ValueError("External experience escaped its allocation.")
            return fd,size,offset

    def close(self):
        import os
        with self.lock:
            self.closed[0] = True
            self.mapping = None
            self.cursor = 0
            for fd in self.idle:
                os.close(fd)
            self.idle.clear()
            # Live exporters own their mmap references independently.
            # Do not forcibly close any mapping still visible to NumPy.
            self.fixed_mappings.clear()


class LocalScatterUpload:
    """Protocol-5 metadata plus original immutable numerical extents."""
    MAX_FILES = 128

    def __init__(self,metadata,descriptors,files,fds,sources):
        self.metadata,self.descriptors,self.files,self.fds = metadata,descriptors,files,fds
        # A descriptor alone does not pin the sender's allocation. Keep
        # every mapped source alive until the upload and all retries end.
        self.sources = sources
        self.size = len(metadata)+sum(length for _,_,length in descriptors)

    def __len__(self):
        return self.size

    @classmethod
    def create(cls,metadata,chunks,storage):
        import os
        import numpy as np
        if len(chunks)>_MAX_SCATTER_EXTENTS:
            return None
        fds,files,descriptors,indices = [],[],[],{}
        # Source views pin the original descriptors and bytes. No dup
        # or per-request descriptor lifetime is necessary on the sender.
        sources = []
        try:
            for chunk in chunks:
                view = memoryview(chunk).cast("B")
                record = storage.describe(view)
                if record is None:
                    array = storage.empty((view.nbytes,),np.uint8)
                    array[:] = np.frombuffer(view,dtype=np.uint8)
                    view = memoryview(array).cast("B")
                    record = storage.describe(view)
                if record is None:
                    return None
                fd,size,offset = record
                index = indices.get(fd)
                if index is None:
                    if len(fds)>=cls.MAX_FILES:
                        return None
                    index = indices[fd] = len(fds)
                    fds.append(fd)
                    files.append(size)
                descriptors.append((index,offset,view.nbytes))
                sources.append(view)
            return cls(metadata,tuple(descriptors),tuple(files),tuple(fds),tuple(sources))
        except OSError:
            return None

    def close(self):
        self.fds = ()
        self.sources = ()

    def __del__(self):
        self.close()


class _MailboxReadSlot:
    """One registered file, one shared lock, reusable private mappings.

    Keep a separate private mapping for every concurrent publication:
    receiver writes must not affect another publication or sender retries.
    A buffer exporter pins the mapping and the shared lock until the last
    derived NumPy/Torch view dies. Recycle at most one idle mapping per slot.
    """
    def __init__(self,fd,size):
        import os,mmap,threading
        self.lock = threading.Lock()
        self.size = size
        self.active = 0
        self.closed = False
        # SCM_RIGHTS duplicates the sender's open-file description.
        # flock must instead use a separately opened description.
        self.fd = os.open(f"/proc/self/fd/{fd}",os.O_RDONLY|os.O_CLOEXEC)
        try:
            self.idle = mmap.mmap(self.fd,size,access=mmap.ACCESS_COPY)
        except BaseException:
            os.close(self.fd)
            raise

    def borrow(self):
        import ctypes,fcntl,mmap,weakref
        with self.lock:
            if self.closed:
                raise OSError("Local mailbox read slot is closed.")
            if not self.active:
                fcntl.flock(self.fd,fcntl.LOCK_SH)
            self.active += 1
            mapping,self.idle = self.idle,None
            try:
                if mapping is not None:
                    # Discard private dirty pages from the preceding
                    # publication, including after a sender generation
                    # change. Never share a dirty COW page across uploads.
                    try:
                        mapping.madvise(mmap.MADV_DONTNEED)
                    except (AttributeError,OSError,ValueError):
                        mapping = None
                if mapping is None:
                    mapping = mmap.mmap(self.fd,self.size,access=mmap.ACCESS_COPY)
                exporter = (ctypes.c_ubyte*self.size).from_buffer(mapping)
                weakref.finalize(exporter,self._release,mapping).atexit = False
                return exporter
            except BaseException:
                self._release_locked(mapping)
                raise

    def _release_locked(self,mapping):
        import os,fcntl
        self.active -= 1
        if not self.closed and self.idle is None:
            self.idle = mapping
        if not self.active:
            # mmap may duplicate this open-file description. Unlock
            # explicitly even on shutdown, rather than assuming close
            # retires the lock while a finalizer still holds the mmap.
            fcntl.flock(self.fd,fcntl.LOCK_UN)
            if self.closed:
                os.close(self.fd)

    def _release(self,mapping):
        with self.lock:
            self._release_locked(mapping)

    def close(self):
        import os
        with self.lock:
            if self.closed:
                return
            self.closed = True
            self.idle = None
            if not self.active:
                os.close(self.fd)


class LocalScatterFrame:
    """Receiver-owned mapped external buffers; no joined trajectory frame."""
    def __init__(self,metadata,buffers,size,*,extents=None):
        self.metadata,self.buffers,self.size = metadata,buffers,size
        self.extents = extents

    def __len__(self):
        return self.size

    @property
    def mapping_count(self):
        return len(self.extents[2]) if self.extents is not None else 1

    def export_descriptor(self):
        # The broker must retain this frame until the learner acquires its
        # independent read leases. No numerical extent is copied or pickled.
        if self.extents is None:
            raise RuntimeError("Scatter frame has no transferable leases.")
        return (self.metadata,*self.extents)

    @classmethod
    def from_descriptor(cls,descriptor,size):
        import os,fcntl,weakref
        metadata,descriptors,files,paths = descriptor
        mappings = []
        # Paths originate from our authenticated broker, not a remote actor.
        for path,length in zip(paths,files,strict=True):
            fd = os.open(path,os.O_RDONLY|os.O_CLOEXEC)
            try:
                if os.fstat(fd).st_size!=length:
                    raise ValueError("Scatter handoff backing size changed.")
                fcntl.flock(fd,fcntl.LOCK_SH)
                mapping = mmap.mmap(fd,length,access=mmap.ACCESS_COPY)
                weakref.finalize(mapping,_release_scatter_read_lease,fd).atexit = False
                mappings.append(mapping)
            except BaseException:
                os.close(fd)
                raise
        buffers = tuple(memoryview(mappings[index]).cast("B")[offset:offset+length]
                        for index,offset,length in descriptors)
        return cls(metadata,buffers,size)

    @classmethod
    def receive(cls,conn,metadata,descriptors,files,size,maximum):
        import os,stat,fcntl,mmap,weakref
        from multiprocessing.reduction import recv_handle
        if (type(metadata) is not bytes or not metadata
                or not isinstance(files,tuple) or not 0<len(files)<=LocalScatterUpload.MAX_FILES
                or any(type(length) is not int or not 0<length<=maximum+CollectorSharedStorage.SLAB_BYTES
                       for length in files)
                or not isinstance(descriptors,tuple) or not descriptors
                or len(descriptors)>min(_MAX_SCATTER_EXTENTS,maximum//_MIN_SCATTER_BUFFER)
                or any(type(part) is not tuple or len(part)!=3
                       or any(type(value) is not int for value in part)
                       or not 0<=part[0]<len(files)
                       or not 0<=part[1]<=part[1]+part[2]<=files[part[0]]
                       or part[2]<_MIN_SCATTER_BUFFER for part in descriptors)
                or len(metadata)+sum(part[2] for part in descriptors)!=size
                or set(part[0] for part in descriptors)!=set(range(len(files)))):
            raise ValueError("Invalid local scatter trajectory extent.")
        mappings,paths = [],[]
        registered = hasattr(conn,"borrow_extent")
        for length in files:
            if registered:
                mapping,path = conn.borrow_extent(length,with_path=True)
                mappings.append(mapping)
                paths.append(path)
                continue
            fd = recv_handle(conn)
            try:
                info = os.fstat(fd)
                if info.st_size!=length or not collector_backing_valid(fd,info):
                    raise ValueError("Invalid local scatter trajectory descriptor.")
                # Receiver mutations must not alter the sender's immutable
                # retry bytes. Private mappings share pages until written.
                # Reopen, rather than dup: flock locks belong to the
                # open file description. Hold the independent lease for
                # the lifetime of all arrays derived from this mapping.
                lease = os.open(f"/proc/self/fd/{fd}",os.O_RDONLY|os.O_CLOEXEC)
                try:
                    fcntl.flock(lease,fcntl.LOCK_SH)
                    mapping = mmap.mmap(fd,length,access=mmap.ACCESS_COPY)
                    weakref.finalize(mapping,_release_scatter_read_lease,lease).atexit = False
                    mappings.append(mapping)
                    paths.append(f"/proc/{os.getpid()}/fd/{lease}")
                except BaseException:
                    os.close(lease)
                    raise
            finally:
                os.close(fd)
        buffers = tuple(memoryview(mappings[index]).cast("B")[offset:offset+length]
                        for index,offset,length in descriptors)
        return cls(metadata,buffers,size,extents=(descriptors,files,tuple(paths)))


class LocalExperienceMailbox:
    """One reusable request/acknowledgment lane per local uploader.

    Bootstrap uses the existing authenticated Unix connection once.
    All subsequent pooled scatter requests use a fixed shared mapping
    and eventfd notifications. The control socket is retained only to
    detect peer closure. No experience bytes or FDs cross it per upload.
    """
    REQUEST_BYTES = 8*1024**2
    REPLY_BYTES = 64*1024
    FILE_BYTES = REQUEST_BYTES+REPLY_BYTES
    _REQUEST = struct.Struct("<QIIIII")
    _EXTENT = struct.Struct("<IQQ")
    _REPLY = struct.Struct("<IIq")
    _STATUS = ("accepted","backpressure","session-changed","actor-claim-required",
               "stale-actor-state","invalid-request")

    @staticmethod
    def supported():
        import os,sys
        return (sys.platform.startswith("linux") and
                all(hasattr(os,name) for name in
                    ("eventfd","eventfd_read","eventfd_write","EFD_CLOEXEC")))

    def __init__(self,conn,mapping,request_fd,reply_fd,*,storage=None,pool=(),closed=None):
        self.conn,self.mapping = conn,mapping
        self.request_fd,self.reply_fd = request_fd,reply_fd
        self.storage,self.pool,self.closed = storage,pool,closed
        self.pending = None
        self.incoming = iter(())
        # poll has no select() FD_SETSIZE ceiling, important when many
        # experience mappings are retained across unfinished battles.
        import select
        self.poller = select.poll()
        self.poller.register(reply_fd if storage is not None else request_fd,select.POLLIN)
        self.poller.register(conn.fileno(),select.POLLIN|select.POLLHUP|select.POLLERR)

    @classmethod
    def connect(cls,conn,storage,timeout):
        import os,mmap
        from multiprocessing.reduction import send_handle
        fd = request_fd = reply_fd = None
        mapping = None
        try:
            fd = storage._file(cls.FILE_BYTES)
            mapping = mmap.mmap(fd,cls.FILE_BYTES,access=mmap.ACCESS_WRITE)
            request_fd = os.eventfd(0,os.EFD_CLOEXEC)
            reply_fd = os.eventfd(0,os.EFD_CLOEXEC)
            conn.send(("mailbox-v1",len(storage.fixed)))
            for handle in (fd,request_fd,reply_fd,*storage.fixed):
                send_handle(conn,handle,0)
            if not conn.poll(timeout) or conn.recv()!=("mailbox-ready",1):
                raise OSError("Local experience mailbox setup failed.")
            result = cls(conn,mapping,request_fd,reply_fd,storage=storage)
            mapping = request_fd = reply_fd = None
            return result
        finally:
            if mapping is not None:
                mapping.close()
            for handle in (fd,request_fd,reply_fd):
                if handle is not None:
                    os.close(handle)

    @classmethod
    def accept(cls,conn,count,closed):
        import os,mmap,stat,fcntl
        from multiprocessing.reduction import recv_handle
        if type(count) is not int or not 0<count<=CollectorSharedStorage.SLOT_COUNT:
            raise ValueError("Invalid local experience mailbox pool.")
        handles = []
        slots = []
        mapping = None
        try:
            for _ in range(3+count):
                handles.append(recv_handle(conn))
            fd,request_fd,reply_fd,*pool = handles
            seals = fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW
            for handle,size in ((fd,cls.FILE_BYTES),*((p,CollectorSharedStorage.SLAB_BYTES) for p in pool)):
                info = os.fstat(handle)
                if (not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid()
                        or info.st_size!=size or fcntl.fcntl(handle,fcntl.F_GET_SEALS)&seals!=seals):
                    raise ValueError("Invalid local mailbox backing file.")
            if any(os.readlink(f"/proc/self/fd/{handle}")!="anon_inode:[eventfd]"
                   for handle in (request_fd,reply_fd)):
                raise ValueError("Invalid local mailbox notification.")
            for handle in pool:
                slots.append(_MailboxReadSlot(handle,CollectorSharedStorage.SLAB_BYTES))
            mapping = mmap.mmap(fd,cls.FILE_BYTES,access=mmap.ACCESS_WRITE)
            result = cls(conn,mapping,request_fd,reply_fd,pool=tuple(slots),closed=closed)
            conn.send(("mailbox-ready",1))
            handles = [fd,*pool]
            slots = []
            mapping = None
            return result
        finally:
            for slot in slots:
                slot.close()
            if mapping is not None:
                mapping.close()
            for handle in handles:
                os.close(handle)

    def fits(self,session,frame,slots):
        return (len(str(session).encode("utf-8"))<=256
                and len(slots)==len(frame.files)
                and self._REQUEST.size+len(str(session).encode("utf-8"))
                +4*len(slots)+self._EXTENT.size*len(frame.descriptors)
                +len(frame.metadata)<=self.REQUEST_BYTES)

    def submit(self,session,steps,frame,slots,timeout):
        import os,math,select
        if self.pending is None:
            session = str(session).encode("utf-8")
            self._REQUEST.pack_into(self.mapping,0,len(frame),steps,len(session),
                                    len(slots),len(frame.descriptors),len(frame.metadata))
            pos = self._REQUEST.size
            self.mapping[pos:pos+len(session)] = session
            pos += len(session)
            for slot in slots:
                struct.pack_into("<I",self.mapping,pos,slot)
                pos += 4
            for extent in frame.descriptors:
                self._EXTENT.pack_into(self.mapping,pos,*extent)
                pos += self._EXTENT.size
            self.mapping[pos:pos+len(frame.metadata)] = frame.metadata
            # The original immutable frame pins every source slot until
            # this exact request is acknowledged, including on timeout.
            self.pending = (frame,slots)
            os.eventfd_write(self.request_fd,1)
        elif self.pending[0] is not frame:
            raise OSError("Local mailbox still owns a previous request.")
        ready = dict(self.poller.poll(max(0,math.ceil(timeout*1000))))
        if not ready.get(self.reply_fd,0)&select.POLLIN:
            if ready:
                raise EOFError("Local mailbox consumer disconnected.")
            raise TimeoutError("Local mailbox acknowledgment timed out.")
        os.eventfd_read(self.reply_fd)
        code,length,count = self._REPLY.unpack_from(self.mapping,self.REQUEST_BYTES)
        if code>=len(self._STATUS) or length>self.REPLY_BYTES-self._REPLY.size:
            raise ValueError("Invalid local mailbox acknowledgment.")
        pos = self.REQUEST_BYTES+self._REPLY.size
        detail = count if code==0 else bytes(self.mapping[pos:pos+length]).decode("utf-8")
        self.pending = None
        return self._STATUS[code],detail

    def recv(self):
        import os,select
        while not self.closed():
            ready = dict(self.poller.poll(1000))
            if ready.get(self.request_fd,0)&select.POLLIN:
                break
            if ready:
                raise EOFError("Local mailbox publisher disconnected.")
        else:
            raise EOFError("Local mailbox broker closed.")
        os.eventfd_read(self.request_fd)
        size,steps,session_bytes,nfiles,nparts,metadata_bytes = self._REQUEST.unpack_from(self.mapping,0)
        end = (self._REQUEST.size+session_bytes+4*nfiles
               +self._EXTENT.size*nparts+metadata_bytes)
        if (not 0<session_bytes<=256 or not 0<nfiles<=len(self.pool)
                or not nparts or not metadata_bytes or end>self.REQUEST_BYTES):
            raise ValueError("Invalid local mailbox publication.")
        pos = self._REQUEST.size
        session = bytes(self.mapping[pos:pos+session_bytes]).decode("utf-8")
        pos += session_bytes
        slots = struct.unpack_from(f"<{nfiles}I",self.mapping,pos)
        pos += 4*nfiles
        if len(set(slots))!=len(slots) or max(slots)>=len(self.pool):
            raise ValueError("Invalid local mailbox slot.")
        descriptors = tuple(self._EXTENT.unpack_from(self.mapping,pos+i*self._EXTENT.size)
                            for i in range(nparts))
        pos += self._EXTENT.size*nparts
        metadata = bytes(self.mapping[pos:end])
        self.incoming = iter(self.pool[slot] for slot in slots)
        return ("scatter",session,steps,size,metadata,descriptors,
                (CollectorSharedStorage.SLAB_BYTES,)*nfiles)

    def borrow_extent(self,length,*,with_path=False):
        import os
        try:
            slot = next(self.incoming)
        except StopIteration as exc:
            raise ValueError("Missing local mailbox extent.") from exc
        if length!=slot.size:
            raise ValueError("Invalid registered local mailbox extent length.")
        mapping = slot.borrow()
        if with_path:
            # The active export pins slot.fd even if the uploader disconnects.
            return mapping,f"/proc/{os.getpid()}/fd/{slot.fd}"
        return mapping

    def send(self,outcome):
        import os
        status,detail = outcome
        code = self._STATUS.index(status)
        data = b"" if code==0 else str(detail).encode("utf-8")[:self.REPLY_BYTES-self._REPLY.size]
        self._REPLY.pack_into(self.mapping,self.REQUEST_BYTES,code,len(data),
                              int(detail) if code==0 else 0)
        pos = self.REQUEST_BYTES+self._REPLY.size
        self.mapping[pos:pos+len(data)] = data
        os.eventfd_write(self.reply_fd,1)

    def close(self):
        import os
        if self.mapping is None:
            return
        if self.pending is not None:
            self.storage.quarantine(self.pending[1])
            self.pending = None
        self.mapping.close()
        self.mapping = None
        for slot in self.pool:
            slot.close()
        for handle in (self.request_fd,self.reply_fd):
            os.close(handle)
        self.conn.close()


class LocalTrajectoryParts:
    """Canonical upload arrays retained until their publication is acknowledged.

    No joined bytes or per-upload memory file is made. A retry writes the
    same immutable parts into a newly leased region.
    """
    def __init__(self,parts):
        self.parts = tuple(memoryview(part).cast("B") for part in parts if len(part))
        self.size = sum(part.nbytes for part in self.parts)

    def __len__(self):
        return self.size

    def close(self):
        self.parts = ()

    def network_chunks(self):
        # Coalesce tiny alignment/header writes without joining large
        # immutable NumPy extents or copying an entire raw frame.
        pending = bytearray()
        for part in self.parts:
            if pending:
                take = min(4096-len(pending),len(part))
                pending.extend(part[:take])
                part = part[take:]
                if len(pending)==4096:
                    yield bytes(pending)
                    pending.clear()
            if len(part)>=4096:
                yield part
            elif len(part):
                pending.extend(part)
        if pending:
            yield bytes(pending)

    def write_to(self,fd,offset):
        import os
        import itertools
        try:
            maximum = min(1024,max(1,int(os.sysconf("SC_IOV_MAX"))))
        except (OSError,ValueError):
            maximum = 16
        source = iter(self.parts)
        start = offset
        while True:
            views = list(itertools.islice(source,maximum))
            if not views:
                break
            while views:
                written = os.pwritev(fd,views,offset)
                if written<=0:
                    raise OSError("Incomplete shared experience write.")
                offset += written
                consumed = 0
                while consumed<len(views) and written>=len(views[consumed]):
                    written -= len(views[consumed])
                    consumed += 1
                views = views[consumed:]
                if written:
                    views[0] = views[0][written:]
        if offset-start!=self.size:
            raise OSError("Shared experience extent changed.")


class _ExperienceSlab:
    def __init__(self,identity):
        import fcntl
        import mmap
        import os
        self.identity = identity
        self.fd = os.memfd_create("bees-experience-slab",
                                  os.MFD_CLOEXEC|os.MFD_ALLOW_SEALING)
        try:
            os.ftruncate(self.fd,LOCAL_EXPERIENCE_SLAB_BYTES)
            # Reusable regions cannot be write-sealed. Prevent resizing
            # instead; only a leased region is writable by its producer.
            fcntl.fcntl(self.fd,fcntl.F_ADD_SEALS,
                        fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW)
            self.mapping = mmap.mmap(self.fd,LOCAL_EXPERIENCE_SLAB_BYTES,
                                     access=mmap.ACCESS_WRITE)
        except BaseException:
            os.close(self.fd)
            raise
        self.free = [(0,LOCAL_EXPERIENCE_SLAB_BYTES)]


class _ExperienceSlabLease:
    def __init__(self,pool,slab,offset,size,extent):
        self.pool,self.slab,self.offset = pool,slab,offset
        self.size,self.extent = size,extent
        self.borrowed = self.cancelled = False

    def __len__(self):
        return self.size

    def borrow(self):
        import ctypes
        import weakref
        if self.borrowed or self.cancelled:
            raise RuntimeError("Experience slab lease was already consumed.")
        # Every protocol-5 ndarray retains a view of this buffer exporter.
        # Derived NumPy slices and torch.from_numpy retain that ownership.
        # Do not recycle the region on receipt, drain, or trajectory dequeue.
        anchor = (ctypes.c_ubyte*self.size).from_buffer(self.slab.mapping,self.offset)
        weakref.finalize(anchor,self.pool.release,self.slab,self.offset,self.extent).atexit = False
        self.borrowed = True
        return memoryview(anchor).cast("B")

    def cancel(self):
        if not self.borrowed and not self.cancelled:
            self.cancelled = True
            self.pool.release(self.slab,self.offset,self.extent)


class LocalExperienceSlabPool:
    """Learner-owned sparse shared storage, reused after the last array view."""

    def __init__(self):
        import mmap
        import threading
        self.page = mmap.PAGESIZE
        self.slabs = []
        self.lock = threading.Lock()
        self.closed = False
        self.reservations = self.releases = self.reused = self.active_bytes = 0

    @staticmethod
    def supported():
        import mmap
        import os
        return all(hasattr(os,name) for name in ("memfd_create","pwritev")) and hasattr(mmap,"MADV_REMOVE")

    def reserve(self,size):
        if type(size) is not int or not 0<size<=LOCAL_EXPERIENCE_SLAB_BYTES:
            raise ValueError("Invalid experience slab extent.")
        extent = ((size+self.page-1)//self.page)*self.page
        with self.lock:
            if self.closed:
                raise OSError("Experience storage is closed.")
            for slab in self.slabs:
                for index,(offset,length) in enumerate(slab.free):
                    if length>=extent:
                        if length==extent:
                            del slab.free[index]
                        else:
                            slab.free[index] = (offset+extent,length-extent)
                        self.reservations += 1
                        self.reused += 1
                        self.active_bytes += extent
                        return _ExperienceSlabLease(self,slab,offset,size,extent)
            slab = _ExperienceSlab(len(self.slabs))
            self.slabs.append(slab)
            slab.free = ([(extent,LOCAL_EXPERIENCE_SLAB_BYTES-extent)]
                         if extent<LOCAL_EXPERIENCE_SLAB_BYTES else [])
            self.reservations += 1
            self.active_bytes += extent
            return _ExperienceSlabLease(self,slab,0,size,extent)

    def snapshot(self):
        with self.lock:
            return {
                "experience_pool_shared_slabs":len(self.slabs),
                "experience_pool_slab_virtual_bytes":len(self.slabs)*LOCAL_EXPERIENCE_SLAB_BYTES,
                "experience_pool_slab_live_bytes":self.active_bytes,
                "experience_pool_slab_reservations_total":self.reservations,
                "experience_pool_slab_releases_total":self.releases,
                "experience_pool_slab_reuses_total":self.reused,
            }

    def release(self,slab,offset,extent):
        import mmap
        with self.lock:
            if self.closed:
                return
            # Drop physical pages, not just allocator ownership. An idle
            # slab must not retain the reservoir's previous RAM high-water.
            try:
                slab.mapping.madvise(mmap.MADV_REMOVE,offset,extent)
            except OSError:
                pass
            spans = sorted((*slab.free,(offset,extent)))
            merged = []
            for start,length in spans:
                if merged and merged[-1][0]+merged[-1][1]==start:
                    first,previous = merged[-1]
                    merged[-1] = (first,previous+length)
                else:
                    merged.append((start,length))
            slab.free = merged
            self.releases += 1
            self.active_bytes -= extent

    def close(self):
        import os
        with self.lock:
            self.closed = True
            slabs,self.slabs = self.slabs,[]
            for slab in slabs:
                os.close(slab.fd)
                # A borrowed ndarray may still own the mmap after shutdown.
                # Its exporter controls the mapping's remaining lifetime.


class ReceivedExperienceExtent:
    """An admitted frame in the existing reusable numerical storage.

    The original array owns its broker-side allocation until the handoff
    acknowledgement. The learner independently locks the backing file
    for the lifetime of every view of this extent.
    """
    mapping_count = 1

    def __init__(self,array,record):
        self.array = array
        self.fd,self.capacity,self.offset = record

    def __len__(self):
        return self.array.nbytes

    def reader_extent(self):
        import os
        return (f"/proc/{os.getpid()}/fd/{self.fd}",self.offset,self.capacity)

    @staticmethod
    def map_descriptor(descriptor,size):
        import os,fcntl,weakref
        path,offset,capacity = descriptor
        if size<=0 or not 0<=offset<=offset+size<=capacity:
            raise ValueError("Invalid shared experience extent.")
        fd = os.open(path,os.O_RDONLY|os.O_CLOEXEC)
        try:
            if os.fstat(fd).st_size!=capacity:
                raise ValueError("Shared experience backing size changed.")
            fcntl.flock(fd,fcntl.LOCK_SH)
            base = offset-offset%mmap.ALLOCATIONGRANULARITY
            delta = offset-base
            mapping = mmap.mmap(fd,delta+size,access=mmap.ACCESS_COPY,offset=base)
            weakref.finalize(mapping,_release_scatter_read_lease,fd).atexit = False
        except BaseException:
            os.close(fd)
            raise
        return memoryview(mapping)[delta:delta+size]


class NumericIngressMapping(mmap.mmap):
    """Single-use broker receive storage for oversized or unpooled frames."""

    @classmethod
    def allocate(cls,size):
        import os,fcntl,weakref
        fd = os.memfd_create("bees-numeric-ingress",os.MFD_CLOEXEC|os.MFD_ALLOW_SEALING)
        try:
            os.ftruncate(fd,size)
            fcntl.fcntl(fd,fcntl.F_ADD_SEALS,
                        fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW)
            result = cls(fd,size,access=mmap.ACCESS_WRITE)
            result.fd = fd
            weakref.finalize(result,os.close,fd).atexit = False
            return result
        except BaseException:
            os.close(fd)
            raise

    def reader_path(self):
        import os
        return f"/proc/{os.getpid()}/fd/{self.fd}"


class LocalTrajectoryFrame:
    """Own an immutable Linux memfd until admission/learner handoff ends.

    No filesystem name to clean up, no resource-tracker ownership ambiguity,
    and no mutable sender buffer after the authenticated descriptor arrives.
    """
    def __init__(self, fd, size):
        self.fd = fd
        self.size = size

    def __len__(self):
        return self.size

    def close(self):
        import os
        fd,self.fd = self.fd,-1
        if fd>=0:
            os.close(fd)

    def __del__(self):
        self.close()

    @classmethod
    def create(cls, parts):
        import fcntl
        import os
        fd = os.memfd_create("bees-trajectory",os.MFD_CLOEXEC|os.MFD_ALLOW_SEALING)
        size = 0
        try:
            # A sealed frame is intentionally single-owner and single-use.
            # Scatter/gather writes avoid joining the payload or issuing a
            # separate syscall for every typed observation/action buffer.
            import itertools
            try:
                maximum = min(1024, max(1, int(os.sysconf("SC_IOV_MAX"))))
            except (OSError, ValueError):
                maximum = 16
            source = iter(parts)
            while True:
                views = [memoryview(part).cast("B") for part in itertools.islice(source, maximum)]
                if not views:
                    break
                views = [view for view in views if len(view)]
                while views:
                    written = os.writev(fd, views)
                    if written <= 0:
                        raise OSError("Incomplete local trajectory frame.")
                    size += written
                    consumed = 0
                    while consumed < len(views) and written >= len(views[consumed]):
                        written -= len(views[consumed])
                        consumed += 1
                    views = views[consumed:]
                    if written:
                        views[0] = views[0][written:]
            fcntl.fcntl(fd,fcntl.F_ADD_SEALS,fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|
                        fcntl.F_SEAL_GROW|fcntl.F_SEAL_WRITE)
            return cls(fd,size)
        except BaseException:
            os.close(fd)
            raise

    @classmethod
    def receive(cls, fd, size):
        import fcntl
        import os
        import stat
        try:
            info = os.fstat(fd)
            seals = fcntl.F_SEAL_SEAL|fcntl.F_SEAL_SHRINK|fcntl.F_SEAL_GROW|fcntl.F_SEAL_WRITE
            if (not stat.S_ISREG(info.st_mode) or info.st_uid!=os.getuid()
                    or info.st_size!=size or size<=0
                    or fcntl.fcntl(fd,fcntl.F_GET_SEALS)&seals!=seals):
                raise ValueError("Local trajectory descriptor is not an immutable owned frame.")
            return cls(fd,size)
        except BaseException:
            os.close(fd)
            raise

    def map(self, *, private=False):
        import mmap
        return mmap.mmap(self.fd,self.size,
                         access=mmap.ACCESS_COPY if private else mmap.ACCESS_READ)

    def reader_path(self):
        import os
        return f"/proc/{os.getpid()}/fd/{self.fd}"


# Local prepared publications contain only the fixed Bees numerical ABI.
# No Python class names, constructors, object reducers or array pickles
# cross the process boundary. The existing WAN ABI remains independent.
_LOCAL_NUMERIC_MAGIC = b"BEESNUM1"
_LOCAL_MANIFEST_LIMIT = 8*1024**2
_LOCAL_MAX_TRAJECTORY_ROWS = 1<<20
_LOCAL_U32 = struct.Struct("<I")
_LOCAL_I64 = struct.Struct("<q")
_LOCAL_F64 = struct.Struct("<d")
_LOCAL_ARRAY_LAYOUT = struct.Struct("<BBBI")
_LOCAL_ARRAY_RECORDS = tuple(struct.Struct("<IBBBI"+"I"*rank) for rank in range(5))
_LOCAL_ARRAY_SHAPES = tuple(struct.Struct("<"+"I"*rank) for rank in range(5))
_LOCAL_DTYPE_NAMES = ("bool","int8","uint8","int16","uint16","int32","uint32",
                      "int64","uint64","float16","float32","float64")
_LOCAL_VOID_DTYPE = len(_LOCAL_DTYPE_NAMES)
_LOCAL_DTYPES = None


def _local_publication_dtypes():
    global _LOCAL_DTYPES
    if _LOCAL_DTYPES is None:
        import numpy as np
        types = tuple(np.dtype(name) for name in _LOCAL_DTYPE_NAMES)
        _LOCAL_DTYPES = types,{dtype:code for code,dtype in enumerate(types)}
    return _LOCAL_DTYPES


class _UnsupportedLocalPublication(Exception):
    pass


def _local_prepared_field_keys():
    from mlagents.trainers.buffer import BufferKey
    from mlagents.trainers.trajectory import ObsUtil,GroupObsUtil
    # This order is part of BEESNUM1. Do not depend on enum ordering.
    return (ObsUtil.get_name_at(0),GroupObsUtil.get_name_at(0),
            BufferKey.CONTINUOUS_ACTION,BufferKey.DISCRETE_ACTION,
            BufferKey.CONTINUOUS_LOG_PROBS,BufferKey.DISCRETE_LOG_PROBS,
            BufferKey.ACTION_MASK,BufferKey.MASKS,BufferKey.GROUP_REWARD,
            BufferKey.ENVIRONMENT_REWARDS,BufferKey.DONE,
            BufferKey.GROUP_CONTINUOUS_ACTION,BufferKey.GROUP_DISCRETE_ACTION,
            BufferKey.GROUPMATE_REWARDS,BufferKey.GROUP_DONES)


_LOCAL_FIELD_CODES = {_restore_typed_action_field:1,_restore_chunked_action_field:2,
                      _restore_indexed_group_action_field:3,
                      _restore_typed_observation_field:4,
                      _restore_segmented_group_action_field:6}


class _LocalPublicationWriter:
    def __init__(self,storage):
        import numpy as np
        self.np = np
        self.dtype_codes = _local_publication_dtypes()[1]
        self.storage = storage
        self.data = bytearray(_LOCAL_NUMERIC_MAGIC)
        self.chunks = []
        self.arrays = {}
        self.array_spans = {}
        self.tables = {}
        self.action_tables = {}

    def u8(self,value):
        self.data.append(value)

    def u32(self,value):
        self.data.extend(_LOCAL_U32.pack(value))

    def text(self,value):
        if type(value) is not str:
            raise _UnsupportedLocalPublication("text_type")
        encoded = value.encode("utf-8")
        if len(encoded)>65536:
            raise _UnsupportedLocalPublication("text_length")
        self.u32(len(encoded))
        self.data.extend(encoded)

    def scalar(self,value):
        if type(value) not in (type(None),bool,int,float,str) and isinstance(value,self.np.generic):
            value = value.item()
        if value is None:
            self.u8(0)
        elif type(value) is bool:
            self.u8(2 if value else 1)
        elif type(value) is int and -(2**63)<=value<2**63:
            self.u8(3)
            self.data.extend(_LOCAL_I64.pack(value))
        elif type(value) is float:
            self.u8(4)
            self.data.extend(_LOCAL_F64.pack(value))
        elif type(value) is str:
            self.u8(5)
            self.text(value)
        else:
            raise _UnsupportedLocalPublication("scalar_type")

    def mapping(self,value,*,nested=True):
        if not isinstance(value,dict) or len(value)>256:
            raise _UnsupportedLocalPublication("mapping_shape")
        self.u32(len(value))
        for key,item in value.items():
            self.text(key)
            if nested and isinstance(item,dict):
                self.u8(6)
                self.mapping(item,nested=False)
            else:
                self.scalar(item)

    def array(self,value):
        if value is None:
            self.u32(0)
            return
        identity = id(value)
        known = self.arrays.get(identity)
        if known is not None:
            self.u32(known[0])
            return
        if (type(value) is not self.np.ndarray or not value.flags.c_contiguous
                or not value.dtype.isnative or not 1<=value.ndim<=4
                or any(n>100000000 for n in value.shape)):
            raise _UnsupportedLocalPublication("array_layout")
        dtype = value.dtype
        code = self.dtype_codes.get(dtype)
        if code is None:
            if dtype.kind!="V" or dtype.fields is not None or not 0<dtype.itemsize<=65536:
                raise _UnsupportedLocalPublication("array_dtype")
            code = _LOCAL_VOID_DTYPE
        view = memoryview(value).cast("B") if value.nbytes else None
        external = (value.nbytes>=_MIN_EXTERNAL_BUFFER or
                    (value.nbytes>=_MIN_SCATTER_BUFFER
                     and self.storage is not None and self.storage.describe(view) is not None))
        # Focal and group action fields can name the exact same immutable
        # allocation through distinct NumPy slice objects. Publish a single
        # descriptor for identical external spans. The original array entry
        # pins the source, preventing address reuse while encoding.
        span = (value.ctypes.data,value.shape,dtype) if external else None
        if span is not None and span in self.array_spans:
            self.u32(self.array_spans[span])
            return
        index = len(self.arrays)+1
        if index>_MAX_SCATTER_EXTENTS:
            raise _UnsupportedLocalPublication("array_count")
        self.arrays[identity] = index,value
        if span is not None:
            self.array_spans[span] = index
        rank = value.ndim
        self.data.extend(_LOCAL_ARRAY_RECORDS[rank].pack(
            index,code,rank,int(external),dtype.itemsize,*value.shape))
        if external:
            self.chunks.append(view)
        elif view is not None:
            self.data.extend(view)
        if len(self.data)>_LOCAL_MANIFEST_LIMIT:
            raise _UnsupportedLocalPublication("manifest_size")

    def array_map(self,mapping):
        self.u32(len(mapping))
        for name,array in mapping.items():
            self.text(name)
            self.array(array)

    def metadata(self,value):
        self.u8(int(value is not None))
        if value is None:
            return
        presence,flags,movement,faction,weapons = value
        self.array_map(presence)
        for array in (flags,movement,faction):
            self.array(array)
        self.u8(int(weapons is not None))
        if weapons is not None:
            ids,active,keys = weapons
            self.array_map(ids)
            self.array(active)
            self.array(keys)

    def table(self,value):
        index = self.tables.get(id(value))
        if index is not None:
            self.u32(index[0])
            return
        index = len(self.tables)
        self.tables[id(value)] = index,value
        self.u32(index)
        if type(value) is _BlockObservationTable:
            self.u8(1)
            self.u32(value.width)
            for array in (value.offsets,value.positions,value.values):
                self.array(array)
            self.metadata(value.static_metadata)
        elif type(value) is _SegmentedObservationTable:
            self.u8(2)
            self.u32(value.width)
            self.u32(len(value.parts))
            for part in value.parts:
                self.table(part)
            self.array(value.owners)
            self.array(value.rows)
        elif type(value) is _TypedObservationTable:
            self.u8(3)
            self.u32(value.width)
            for array in (value.occupancy,value.values,value.offsets):
                self.array(array)
        else:
            raise _UnsupportedLocalPublication("observation_table")

    def action_table(self,value):
        entry = self.action_tables.get(id(value))
        if entry is not None:
            self.u32(entry[0])
            return
        index = len(self.action_tables)
        self.action_tables[id(value)] = index,value
        self.u32(index)
        self.u32(len(value.parts))
        for part in value.parts:
            self.array(part)
        self.array(value.owners)
        self.array(value.local)

    def row(self,row,reductions):
        if row is None:
            self.u8(0)
            return
        reduction = reductions.get(id(row))
        if reduction is None or reduction[0] is not _restore_typed_observation:
            raise _UnsupportedLocalPublication("observation_row")
        table,index = reduction[1]
        self.u8(1)
        self.table(table)
        self.u32(index)

    def field(self,key,keys,field,reductions,rows,field_type):
        reduction = reductions.get(id(field))
        if reduction is None:
            # Solo teams have no groupmate entries, but must preserve one
            # empty group per real decision for stock-compatible semantics.
            empty = (all(len(team.rows)==1 for team,_ in field.references)
                     if type(field) is TeamColumnField else
                     type(field) is field_type and not set(vars(field))-{"padding_value"}
                     and not any(field))
            if key not in (keys[1],*keys[11:]) or len(field)!=rows or not empty:
                raise _UnsupportedLocalPublication("field_missing")
            self.u8(5)
            self.scalar(field.padding_value)
            return
        fn,args = reduction
        kind,state,*values = args
        if kind is not field_type or set(state)-{"padding_value","_bees_group_plan"}:
            raise _UnsupportedLocalPublication("field_state")
        code = _LOCAL_FIELD_CODES.get(fn)
        if code is None or (code!=4 and "_bees_group_plan" in state):
            raise _UnsupportedLocalPublication("field_code")
        self.u8(code)
        self.scalar(state.get("padding_value",0))
        if code==2:
            self.u32(len(values[0]))
            for array in values[0]:
                self.array(array)
        elif code==6:
            self.action_table(values[0])
            self.array(values[1])
            self.array(values[2])
        elif code==4:
            self.table(values[0])
            self.array(values[1])
            self.array(values[2])
            plan = state.get("_bees_group_plan")
            self.u8(int(plan is not None))
            if plan is not None:
                self.array(plan[0])
                self.array(plan[1])
        else:
            for array in values:
                self.array(array)

    def trajectory(self,value,reductions,keys,buffer_type,field_type):
        if (type(value) is not PreparedPocaTrajectory
                or type(value.buffer) is not buffer_type
                # The stock AgentBuffer is a MutableMapping, not a dict.
                # Its three constructor attributes are present even before
                # collecting any rows; rejecting vars(buffer) disabled the
                # numerical encoder for every real ML-Agents trajectory.
                or set(vars(value.buffer))-{"_fields","last_brain_info","last_take_action_outputs"}
                or getattr(value.buffer,"last_brain_info",None) is not None
                or getattr(value.buffer,"last_take_action_outputs",None) is not None
                or type(value.steps) is not TrajectoryExtent
                or type(value.steps.terminal) is not TerminalExperience
                or value.observed_team_tail is None
                or len(value.next_obs)!=1
                or any(len(group)!=1 for group in value.next_group_obs)):
            raise _UnsupportedLocalPublication("trajectory_shape")
        self.text(value.agent_id)
        self.text(value.behavior_id)
        rows = len(value.steps)
        if not 0<rows<=_LOCAL_MAX_TRAJECTORY_ROWS:
            raise _UnsupportedLocalPublication("trajectory_rows")
        self.u32(rows)
        for item in (*value.steps.terminal,value.all_group_dones_reached,
                     value.observed_team_tail,value.battle_duration_seconds,
                     value.curriculum_battle_identity,value.curriculum_battle_probability):
            self.scalar(item)
        extra = {name:item for name,item in vars(value).items()
                 if name not in PreparedPocaTrajectory.__dataclass_fields__}
        if set(extra)-{"collection_policy_versions"}:
            raise _UnsupportedLocalPublication("trajectory_metadata")
        self.mapping(extra)
        self.row(value.next_obs[0],reductions)
        self.u32(len(value.next_group_obs))
        for group in value.next_group_obs:
            self.row(group[0],reductions)
        self.u32(len(value.buffer))
        for key,field in value.buffer.items():
            if key not in keys:
                raise _UnsupportedLocalPublication("unknown_field")
            self.u8(keys.index(key))
            self.field(key,keys,field,reductions,rows,field_type)


class _LocalPublicationReader:
    def __init__(self,data,*,admission_only=False,verified=False):
        import numpy as np
        self.np = np
        self.admission_only = admission_only
        self.verified = verified
        self.dtypes = _local_publication_dtypes()[0]
        self.data = memoryview(data.metadata)
        self.pos = len(_LOCAL_NUMERIC_MAGIC)
        self.external = iter(data.buffers)
        self.arrays = [None]
        self.tables = []
        self.action_tables = []
        self.network = isinstance(data,_NumericalWireView)
        self.action_copies = {}

    def take(self,count):
        end = self.pos+count
        if count<0 or end>len(self.data):
            raise ValueError("Truncated local numerical publication.")
        view = self.data[self.pos:end]
        self.pos = end
        return view

    def unpack(self,fmt):
        return fmt.unpack(self.take(fmt.size))[0]

    def u8(self):
        return self.take(1)[0]

    def u32(self):
        return self.unpack(_LOCAL_U32)

    def count(self,limit):
        value = self.u32()
        if value>limit:
            raise ValueError("Local numerical publication count exceeds its ABI.")
        return value

    def flag(self):
        value = self.u8()
        if value>1:
            raise ValueError("Invalid local numerical publication flag.")
        return bool(value)

    def text(self):
        return bytes(self.take(self.count(65536))).decode("utf-8")

    def scalar(self,tag=None):
        tag = self.u8() if tag is None else tag
        if tag==0:
            return None
        if tag in (1,2):
            return tag==2
        if tag==3:
            return self.unpack(_LOCAL_I64)
        if tag==4:
            return self.unpack(_LOCAL_F64)
        if tag==5:
            return self.text()
        raise ValueError("Invalid local numerical scalar type.")

    def mapping(self,*,nested=True):
        result = {}
        for _ in range(self.count(256)):
            key = self.text()
            if key in result:
                raise ValueError("Duplicate local publication metadata key.")
            tag = self.u8()
            result[key] = (self.mapping(nested=False) if nested and tag==6
                           else self.scalar(tag))
        return result

    def array(self):
        index = self.u32()
        if index<len(self.arrays):
            return self.arrays[index]
        if index!=len(self.arrays) or index>_MAX_SCATTER_EXTENTS:
            raise ValueError("Invalid local numerical array reference.")
        code,rank,external,itemsize = _LOCAL_ARRAY_LAYOUT.unpack(
            self.take(_LOCAL_ARRAY_LAYOUT.size))
        if not 1<=rank<=4 or external>1:
            raise ValueError("Invalid local numerical array layout.")
        if code==_LOCAL_VOID_DTYPE and 0<itemsize<=65536:
            dtype = self.np.dtype((self.np.void,itemsize))
        elif code<len(self.dtypes) and itemsize==self.dtypes[code].itemsize:
            dtype = self.dtypes[code]
        else:
            raise ValueError("Invalid local numerical dtype.")
        layout = _LOCAL_ARRAY_SHAPES[rank]
        shape = layout.unpack(self.take(layout.size))
        if any(n>100000000 for n in shape):
            raise ValueError("Invalid local numerical shape.")
        length = math.prod(shape)*itemsize
        if external:
            buffer = next(self.external,None)
            if buffer is None or buffer.nbytes!=length:
                raise ValueError("Invalid local numerical array extent.")
        else:
            if length>=_MIN_EXTERNAL_BUFFER:
                raise ValueError("Oversized inline local numerical array.")
            # Only the small inline control arrays need owned storage.
            buffer = bytearray(self.take(length))
        result = self.np.frombuffer(buffer,dtype=dtype).reshape(shape)
        self.arrays.append(result)
        return result

    def array_map(self):
        result = {}
        for _ in range(self.count(64)):
            name = self.text()
            if name in result:
                raise ValueError("Duplicate local numerical array name.")
            result[name] = self.array()
        return result

    def metadata(self):
        if not self.flag():
            return None
        presence = self.array_map()
        flags,movement,faction = (self.array() for _ in range(3))
        weapons = (self.array_map(),self.array(),self.array()) if self.flag() else None
        return presence,flags,movement,faction,weapons

    def table(self,*,physical=False):
        index = self.u32()
        if index<len(self.tables):
            value = self.tables[index]
            if value is None or (physical and type(value) is not _BlockObservationTable):
                raise ValueError("Invalid nested local observation table reference.")
            return value
        if index!=len(self.tables) or index>=_MAX_SCATTER_EXTENTS:
            raise ValueError("Invalid local observation table index.")
        self.tables.append(None)
        code,width = self.u8(),self.u32()
        if code==1:
            offsets,positions,values = (self.array() for _ in range(3))
            constructor = (_restore_verified_block_observation_table if self.verified
                           else _BlockObservationTable)
            value = constructor(width,offsets,positions,values,self.metadata())
        elif code==2 and not physical:
            parts = tuple(self.table(physical=True) for _ in range(self.count(_MAX_SCATTER_EXTENTS)))
            value = _SegmentedObservationTable(width,parts,self.array(),self.array())
        elif code==3 and not physical:
            constructor = (_restore_verified_observation_table if self.verified
                           else _TypedObservationTable)
            value = constructor(width,self.array(),self.array(),self.array())
        else:
            raise ValueError("Invalid local observation table kind.")
        self.tables[index] = value
        return value

    def action_table(self):
        index = self.u32()
        if index<len(self.action_tables):
            return self.action_tables[index]
        if index!=len(self.action_tables) or index>=_MAX_SCATTER_EXTENTS:
            raise ValueError("Invalid segmented action table reference.")
        parts = tuple(self.array() for _ in range(self.count(_MAX_SEGMENTED_ACTION_PARTS)))
        value = _SegmentedActionTable(parts,self.array(),self.array())
        self.action_tables.append(value)
        return value

    def row(self):
        if not self.flag():
            return None
        table,index = self.table(),self.u32()
        if self.admission_only:
            return _admit_typed_observation(table,index)
        return table.row(index)

    def action_array(self):
        value = self.array()
        if self.network and not self.admission_only and value is not None:
            # A small action slice must not retain an entire remote
            # observation slab. Preserve deduplication of team tables.
            key = id(value)
            if key not in self.action_copies:
                self.action_copies[key] = value.copy()
            return self.action_copies[key]
        return value

    def field(self,key,keys,rows,field_type):
        code = self.u8()
        state = {"padding_value":self.scalar()}
        if code==1:
            restore = (_admit_typed_action_field if self.admission_only
                       else _restore_learner_typed_action_field)
            return restore(field_type,state,self.action_array(),self.action_array())
        if code==2:
            arrays = tuple(self.action_array() for _ in range(self.count(_MAX_SCATTER_EXTENTS)))
            restore = (_admit_chunked_action_field if self.admission_only
                       else _restore_learner_chunked_action_field)
            return restore(field_type,state,arrays)
        if code==3:
            restore = (_validate_indexed_group_action if self.admission_only
                       else _restore_local_indexed_group_action_field)
            return restore(field_type,state,self.action_array(),self.action_array(),self.action_array())
        if code==6 and not self.network and key in (keys[11],keys[12]):
            table,indices,lengths = self.action_table(),self.array(),self.array()
            expected = self.np.dtype(self.np.float32 if key==keys[11] else self.np.int64)
            if table.dtype!=expected:
                raise ValueError("Segmented group action dtype differs from field.")
            return _restore_segmented_group_action_field(field_type,state,table,indices,lengths)
        if code==4:
            table,indices,lengths = self.table(),self.array(),self.array()
            if self.flag():
                state["_bees_group_plan"] = self.array(),self.array()
            if self.admission_only:
                return _admit_typed_observation_field(field_type,state,table,indices,lengths)
            return _restore_owned_compact_observation_field(
                field_type,state,table,indices,lengths,verified=self.verified)
        if code==5 and key in (keys[1],*keys[11:]):
            if self.admission_only:
                return _AdmissionActionField(rows,())
            if key!=keys[1]:
                # Empty teams have the same ragged numerical ABI as fleets.
                # A stock empty list field mixed into an indexed action
                # column forces the growing PPO field back to Python rows.
                # Preserve every empty group with zero lengths and no data.
                index = keys.index(key)
                shape,dtype = {
                    11:((0,11),self.np.float32),
                    12:((0,11),self.np.int64),
                    13:((0,),self.np.float32),
                    14:((0,),self.np.bool_),
                }[index]
                return TypedActionField(self.np.empty(shape,dtype=dtype),
                    self.np.zeros(rows,dtype=self.np.int32),
                    padding_value=state["padding_value"])
            field = field_type()
            field.padding_value = state["padding_value"]
            list.extend(field,([] for _ in range(rows)))
            return field
        raise ValueError("Invalid local numerical field kind.")

    def trajectory(self,keys,buffer_type,field_type):
        agent,behavior = self.text(),self.text()
        rows = self.count(_LOCAL_MAX_TRAJECTORY_ROWS)
        if not rows:
            raise ValueError("Empty local numerical trajectory.")
        terminal = TerminalExperience(*(self.scalar() for _ in range(4)))
        all_done,tail,duration,identity,probability = (self.scalar() for _ in range(5))
        extra = self.mapping()
        if set(extra)-{"collection_policy_versions"}:
            raise ValueError("Unexpected local numerical trajectory metadata.")
        next_obs = [self.row()]
        next_group = [[self.row()] for _ in range(self.count(100000))]
        buffer = buffer_type()
        for _ in range(self.count(len(keys))):
            index = self.u8()
            if index>=len(keys) or keys[index] in buffer:
                raise ValueError("Invalid local numerical trajectory field index.")
            key = keys[index]
            field = self.field(key,keys,rows,field_type)
            if len(field)!=rows:
                raise ValueError("Local numerical trajectory field length differs.")
            buffer[key] = field
        value = PreparedPocaTrajectory(agent,behavior,TrajectoryExtent(rows,terminal),
            next_obs,next_group,all_done,buffer,tail,duration,identity,probability)
        value.__dict__.update(extra)
        return value


def _encode_local_numeric_publication(payload,reductions,storage,*,network=False,local_slab=False):
    from mlagents.trainers.buffer import AgentBuffer,AgentBufferField
    def fallback(reason):
        if storage is not None:
            with storage.lock:
                storage.numeric_fallbacks[reason] = storage.numeric_fallbacks.get(reason,0)+1
        return None
    trajectories = payload.get("trajectories")
    if not isinstance(trajectories,list) or len(trajectories)>256:
        return fallback("trajectory_count_or_container")
    if not all(type(value) is PreparedPocaTrajectory for value in trajectories):
        return fallback("trajectory_type")
    # A ghost-only publication contains accounting, not training rows.
    # Its existing numerical manifest and decoder both admit count=0;
    # the contiguous wire format also admits zero external buffers.
    writer = _LocalPublicationWriter(storage)
    try:
        writer.mapping({key:value for key,value in payload.items() if key!="trajectories"})
        writer.u32(len(trajectories))
        keys = _local_prepared_field_keys()
        for value in trajectories:
            writer.trajectory(value,reductions,keys,AgentBuffer,AgentBufferField)
        if len(writer.data)>_LOCAL_MANIFEST_LIMIT:
            return fallback("manifest_size")
        if network:
            return _wire_parts(bytes(writer.data),writer.chunks,_NUMERIC_FRAME_MAGIC)
        frame = (LocalScatterUpload.create(bytes(writer.data),writer.chunks,storage)
                 if writer.chunks else None)
        if frame is not None:
            frame.segmented_group_actions = bool(writer.action_tables)
            return frame
        # The contiguous numerical decoder owns its action arrays and does
        # not accept segmented action tables. Let the caller retry with
        # ordinary team columns before selecting the contiguous route.
        if writer.action_tables:
            return fallback("segmented_scatter_unavailable")
        # A valid numerical manifest does not require scatter descriptors.
        # Reuse it over the existing slab/sealed-frame transport, including
        # inline-only cohorts, instead of serializing the same rows again.
        parts = _wire_parts(bytes(writer.data),writer.chunks,_NUMERIC_FRAME_MAGIC)
        frame = (parts if local_slab and len(parts)<=LOCAL_EXPERIENCE_SLAB_BYTES
                 else LocalTrajectoryFrame.create(parts.parts))
        frame.numeric_publication = True
        return frame
    except _UnsupportedLocalPublication as error:
        # Mixed/legacy observation layouts retain their original encoder.
        # The already prepared numerical reductions can be reused.
        return fallback(str(error))


def _decode_local_numeric_publication(data,*,admission_only=False,verified=False):
    from mlagents.trainers.buffer import AgentBuffer,AgentBufferField
    if len(data.metadata)>_LOCAL_MANIFEST_LIMIT:
        raise ValueError("Local numerical manifest exceeds its ABI.")
    reader = _LocalPublicationReader(data,admission_only=admission_only,verified=verified)
    try:
        payload = reader.mapping()
        if "trajectories" in payload:
            raise ValueError("Invalid local numerical publication header.")
        keys = _local_prepared_field_keys()
        payload["trajectories"] = [reader.trajectory(keys,AgentBuffer,AgentBufferField)
                                   for _ in range(reader.count(256))]
        if reader.pos!=len(reader.data) or next(reader.external,None) is not None:
            raise ValueError("Unused local numerical publication data.")
        return payload
    except (TypeError,IndexError,OverflowError,struct.error) as exc:
        raise ValueError("Malformed local numerical publication.") from exc


def _wire_parts(metadata,chunks,magic):
    table = b"".join(_FRAME_LENGTH.pack(chunk.nbytes) for chunk in chunks)
    parts = [_FRAME_HEADER.pack(magic,len(metadata),len(chunks)),table,metadata]
    offset = _FRAME_HEADER.size+len(table)+len(metadata)
    for chunk in chunks:
        padding = (-offset)&7
        if padding:
            parts.append(bytes(padding))
        parts.append(chunk)
        offset += padding+chunk.nbytes
    return LocalTrajectoryParts(parts)


class _NumericalWireView(NamedTuple):
    metadata: Any
    buffers: Any


def encode_trajectory_frame(payload, *, typed_actions=False, typed_observations=False,
                            typed_observation_fields=False, local_frame=False,
                            native_blocks=None,native_metadata=False,aligned_buffers=False,
                            local_slab=False,shared_storage=None,indexed_group_actions=False,
                            local_numeric=False,segmented_group_actions=False,
                            network_numeric=False,network_parts=False):
    if native_blocks is None:
        native_blocks = local_frame
    numeric_enabled = (local_numeric and local_frame and shared_storage is not None
                       and typed_actions and typed_observations and typed_observation_fields)
    segmented = (numeric_enabled and segmented_group_actions and indexed_group_actions
                 and shared_storage.reusable and shared_storage.numeric_rewards)
    reductions = {}
    if typed_actions or typed_observations:
        import io
        team_plan = {} if typed_actions and typed_observation_fields and indexed_group_actions else None
        reductions = (_typed_action_reductions(payload,indexed_groups=indexed_group_actions,
                                                storage=shared_storage,segmented=segmented,
                                                team_plan=team_plan,network_numeric=network_numeric)
                      if typed_actions else {})
        if typed_observations:
            reductions.update(_typed_observation_reductions(
                payload,typed_fields=typed_observation_fields,local_blocks=native_blocks,
                native_metadata=native_metadata,storage=shared_storage,team_plan=team_plan))

    if network_numeric and not local_frame and typed_actions and typed_observations and typed_observation_fields:
        numeric = _encode_local_numeric_publication(payload,reductions,None,network=True)
        if numeric is not None:
            return numeric if network_parts else b"".join(numeric.parts)

    if numeric_enabled:
        numeric = _encode_local_numeric_publication(payload,reductions,shared_storage,local_slab=local_slab)
        if numeric is not None:
            return numeric
        if segmented and any(fn is _restore_segmented_group_action_field
                             for fn,_ in reductions.values()):
            # The numeric manifest has independent descriptor/size limits.
            # Fall back to the original team-table format and try numeric
            # publication again before resorting to pickle. Never leak a
            # numeric-only field into a stock or older wire decoder.
            trajectories = [t for t in payload.get("trajectories",())
                            if isinstance(t,PreparedPocaTrajectory)]
            replacement = _shared_team_column_reductions(trajectories,shared_storage)
            if any(key not in replacement for key,(fn,_) in reductions.items()
                   if fn is _restore_segmented_group_action_field):
                raise RuntimeError("Segmented group action fallback lost a trajectory field.")
            reductions.update(replacement)
            numeric = _encode_local_numeric_publication(payload,reductions,shared_storage,local_slab=local_slab)
            if numeric is not None:
                return numeric

    def pack_metadata(small_extents):
        chunks = []
        def externalize(buffer):
            view = buffer.raw()
            if view.nbytes < _MIN_EXTERNAL_BUFFER:
                # Only use small extents if they already reside in the
                # persistent pool. Copying them into a new extent would
                # cost more than leaving them in the metadata stream.
                if (not small_extents or view.nbytes<_MIN_SCATTER_BUFFER
                        or shared_storage.describe(view) is None):
                    return True
            chunks.append(view)
            return False

        if typed_actions or typed_observations:
            class TypedActionPickler(pickle.Pickler):
                def reducer_override(self, value):
                    return reductions.get(id(value), NotImplemented)
            stream = io.BytesIO()
            TypedActionPickler(stream, protocol=5, buffer_callback=externalize).dump(payload)
            metadata = stream.getvalue()
        else:
            metadata = pickle.dumps(payload, protocol=5, buffer_callback=externalize)
        return metadata,chunks

    small_extents = (local_frame and shared_storage is not None
                     and shared_storage.small_scatter_extents)
    metadata,chunks = pack_metadata(small_extents)
    if local_frame and shared_storage is not None and chunks:
        scatter = LocalScatterUpload.create(metadata,chunks,shared_storage)
        if scatter is not None:
            return scatter
    if small_extents and any(chunk.nbytes<_MIN_EXTERNAL_BUFFER for chunk in chunks):
        # Ordinary sealed/slab frames preserve the existing wire ABI.
        # Reuse the original reductions, not another observation scan.
        metadata,chunks = pack_metadata(False)
    if not chunks:
        parts = (metadata,)
    else:
        table = b"".join(_FRAME_LENGTH.pack(chunk.nbytes) for chunk in chunks)
        if aligned_buffers:
            # Protocol-5 buffers begin at naturally aligned addresses,
            # including when borrowed directly from a sealed mmap.
            parts = [_FRAME_HEADER.pack(_ALIGNED_FRAME_MAGIC,len(metadata),len(chunks)),
                     table,metadata]
            offset = _FRAME_HEADER.size+len(table)+len(metadata)
            for chunk in chunks:
                padding = (-offset)&7
                if padding:
                    parts.append(bytes(padding))
                parts.append(chunk)
                offset += padding+chunk.nbytes
        else:
            parts = (_FRAME_HEADER.pack(_FRAME_MAGIC, len(metadata), len(chunks)),
                     table, metadata, *chunks)
    # The local writer copies each external buffer directly into its final
    # sealed backing store, not into a joined Python bytes object first.
    if local_frame:
        if local_slab:
            upload = LocalTrajectoryParts(parts)
            if len(upload)<=LOCAL_EXPERIENCE_SLAB_BYTES:
                return upload
            return LocalTrajectoryFrame.create(upload.parts)
        return LocalTrajectoryFrame.create(parts)
    return LocalTrajectoryParts(parts) if network_parts else b"".join(parts)


def decode_trajectory_frame(data, *, own_buffers=False, preserve_compact=False,
                            admission_only=False, verified_local=False, borrow_local=False):
    # Admission needs trajectory metadata and terminal rewards, not a dense
    # observation matrix. Only use this resolver for brokers that forward the
    # original serialized frame to the learner.
    import io

    if admission_only and (own_buffers or verified_local or not preserve_compact):
        raise ValueError("Admission-only trajectory decoding cannot own learner buffers.")

    scatter = isinstance(data,LocalScatterFrame)
    if scatter and not borrow_local:
        raise ValueError("Scatter frames require direct learner ingress.")
    if (verified_local or borrow_local) and (
            own_buffers or not preserve_compact
            or (not scatter and memoryview(data).readonly)):
        raise ValueError("Local decoding requires an owned writable buffer.")
    # Borrowed admission storage has not been validated yet. Keep all
    # constructor/reference checks; only the subsequent learner handoff
    # of an already admitted immutable frame may bypass them.

    class AdmissionUnpickler(pickle.Unpickler):
        def find_class(self, module, name):
            if admission_only and module == __name__:
                if name == "_restore_typed_action_field":
                    return _admit_typed_action_field
                if name == "_restore_chunked_action_field":
                    return _admit_chunked_action_field
                if name == "_restore_indexed_group_action_field":
                    return _validate_indexed_group_action
                if name == "_restore_typed_observation":
                    return _admit_typed_observation
                if name == "_restore_typed_observation_field":
                    return _admit_typed_observation_field
            if module == __name__ and name == "_restore_indexed_group_action_field":
                if scatter and borrow_local:
                    return _restore_local_indexed_group_action_field
                if verified_local or borrow_local or own_buffers:
                    return _restore_learner_indexed_group_action_field
            if module == __name__ and name == "_restore_chunked_action_field":
                if verified_local or (borrow_local and not scatter):
                    return _restore_detached_chunked_action_field
                if borrow_local or own_buffers:
                    return _restore_learner_chunked_action_field
            if module == __name__ and name == "_restore_typed_action_field":
                if verified_local:
                    return _restore_verified_typed_action_field
                if borrow_local:
                    # Scatter mappings pin independent source slots until
                    # their last view dies; no need to detach action data
                    # just to release an entire joined upload frame.
                    return (_restore_learner_typed_action_field if scatter
                            else _restore_borrowed_typed_action_field)
                if own_buffers:
                    return _restore_learner_typed_action_field
            if verified_local and module == __name__:
                if name == "_TypedObservationTable":
                    return _restore_verified_observation_table
                if name == "_BlockObservationTable":
                    return _restore_verified_block_observation_table
            if module == __name__ and name == "_restore_typed_observation_field":
                return (_restore_verified_compact_observation_field if verified_local
                        else _restore_owned_compact_observation_field if own_buffers or borrow_local
                        else _restore_typed_compact_observation_field)
            if module == __name__ and name == "_restore_collector_observation":
                return _validated_collector_observation
            if module == __name__ and name == "_restore_typed_observation":
                return _restore_typed_compact_observation
            return super().find_class(module, name)

    def loads(data, **kwargs):
        if preserve_compact:
            return AdmissionUnpickler(io.BytesIO(data), **kwargs).load()
        return pickle.loads(data, **kwargs)

    if scatter:
        if data.metadata.startswith(_LOCAL_NUMERIC_MAGIC):
            return _decode_local_numeric_publication(
                data,admission_only=admission_only,verified=verified_local)
        # Legacy scatter fields deliberately retain their existing borrowed
        # action ownership; the verified numerical path needs no such copies.
        verified_local = False
        external = iter(data.buffers)
        value = loads(data.metadata,buffers=external)
        if next(external,None) is not None:
            raise ValueError("Unused external buffers in local scatter frame.")
        return value
    view = memoryview(data)
    if len(view)<len(_FRAME_MAGIC) or bytes(view[:len(_FRAME_MAGIC)]) not in (
            _FRAME_MAGIC,_ALIGNED_FRAME_MAGIC,_NUMERIC_FRAME_MAGIC):
        return loads(view)
    if len(view) < _FRAME_HEADER.size:
        raise ValueError("Truncated WAN trajectory frame.")
    magic, metadata_bytes, count = _FRAME_HEADER.unpack_from(view)
    numeric = magic==_NUMERIC_FRAME_MAGIC
    if numeric and (not borrow_local or metadata_bytes>_LOCAL_MANIFEST_LIMIT or count>_MAX_SCATTER_EXTENTS):
        raise ValueError("Numerical WAN frames require bounded direct learner ingress.")
    aligned = magic in (_ALIGNED_FRAME_MAGIC,_NUMERIC_FRAME_MAGIC)
    table_end = _FRAME_HEADER.size + count * _FRAME_LENGTH.size
    data_start = table_end + metadata_bytes
    if (not count and not numeric) or not metadata_bytes or data_start > len(view):
        raise ValueError("Invalid WAN trajectory frame header.")
    # Validate the complete frame before invoking pickle. No length-driven
    # allocations are made until the total is known to fit the received body.
    lengths = view[_FRAME_HEADER.size:table_end]
    total = data_start
    for (size,) in _FRAME_LENGTH.iter_unpack(lengths):
        if aligned:
            total = (total+7)&~7
        if size < (_MIN_SCATTER_BUFFER if numeric else _MIN_EXTERNAL_BUFFER) or total + size > len(view):
            raise ValueError("Invalid WAN trajectory external buffer length.")
        total += size
    if total != len(view):
        raise ValueError("Unexpected trailing WAN trajectory frame bytes.")

    def buffers():
        offset = data_start
        for (size,) in _FRAME_LENGTH.iter_unpack(lengths):
            if aligned:
                offset = (offset+7)&~7
            chunk = view[offset:offset + size]
            # Only the learner mutates its own data or retains it after IPC
            # release. Admission is read-only and retains the original frame.
            yield (bytearray(chunk) if own_buffers else
                   chunk if verified_local or borrow_local else chunk.toreadonly())
            offset += size

    external = buffers()
    if numeric:
        metadata = view[table_end:data_start]
        if bytes(metadata[:len(_LOCAL_NUMERIC_MAGIC)]) != _LOCAL_NUMERIC_MAGIC:
            raise ValueError("Invalid numerical WAN manifest.")
        return _decode_local_numeric_publication(
            _NumericalWireView(metadata,external),
            admission_only=admission_only,verified=verified_local)
    value = loads(view[table_end:data_start], buffers=external)
    if next(external, None) is not None:
        raise ValueError("Unused external buffers in WAN trajectory frame.")
    return value


def _validated_collector_observation(width, occupancy, values):
    # Validate the exact compressed shape without allocating the dense row.
    if (type(width) is not int or not 0 < width <= 1_000_000
            or type(occupancy) is not bytes or type(values) is not bytes
            or len(occupancy) != (width + 7)//8
            or len(values) % 4 or len(values) > width*4
            or (width % 8 and occupancy[-1] >> (width % 8))
            or int.from_bytes(occupancy, "little").bit_count()*4 != len(values)):
        raise ValueError("Malformed compact collector observation.")
    return CollectorObservation(width, occupancy, values)


def _restore_collector_observation(width, occupancy, values):
    import numpy as np

    # Preserve float32 bit patterns, including negative zero and NaNs.
    result = np.zeros(width, dtype=np.uint32)
    mask = np.unpackbits(np.frombuffer(occupancy, dtype=np.uint8),
                         count=width, bitorder="little").view(np.bool_)
    result[mask] = np.frombuffer(values, dtype=np.uint32)
    return result.view(np.float32)


class CollectorObservation:
    """Lossless sparse immutable row with explicit dense materialization.

    The pickle representation contains only the occupancy bitmap and nonzero
    float bits. A prepared learner can keep rows compact and unpack them
    directly into the destination batch; legacy decoders retain dense rows.
    Pickle memoization preserves shared focal/group/next rows.
    """
    __slots__ = ("width", "occupancy", "values")

    def __init__(self, width, occupancy, values):
        self.width, self.occupancy, self.values = width, occupancy, values

    @classmethod
    def pack(cls, row):
        import numpy as np

        if (not isinstance(row, np.ndarray) or row.dtype != np.float32
                or row.ndim != 1 or row.size < 256):
            return row
        bits = row.view(np.uint32)
        mask = bits != 0
        count = int(np.count_nonzero(mask))
        if (row.size + 7)//8 + count*4 + 128 >= row.nbytes:
            # A dense row must still own its storage instead of pinning
            # the complete batched observation from the Unity step.
            return row.copy()
        return cls(row.size, np.packbits(mask, bitorder="little").tobytes(),
                   bits[mask].tobytes())

    @classmethod
    def pack_rows(cls, matrix):
        """Pack a ready Unity decision wave once instead of per agent."""
        import numpy as np

        if (not isinstance(matrix, np.ndarray) or matrix.dtype != np.float32
                or matrix.ndim != 2 or matrix.shape[1] < 256 or len(matrix) < 4):
            return [cls.pack(row) for row in matrix]
        result = []
        width = matrix.shape[1]
        # Bound masks and temporary values to one modest native array.
        for start in range(0, len(matrix), 128):
            rows = matrix[start:start+128]
            bits = np.ascontiguousarray(rows).view(np.uint32)
            mask = bits != 0
            counts = mask.sum(axis=1, dtype=np.int64)
            sparse = ((width+7)//8 + counts*4 + 128 < width*4)
            if not sparse.any():
                result.extend(row.copy() for row in rows)
                continue
            if sparse.all():
                packed_masks = np.packbits(mask, axis=1, bitorder="little")
                packed_values = bits[mask]
            else:
                packed_masks = np.packbits(mask[sparse], axis=1, bitorder="little")
                # Select the actual sparse rows in one boolean pass rather
                # than allocating a second dense matrix of selected rows.
                packed_values = bits[mask & sparse[:,None]]
            offset = cursor = 0
            for index, count in enumerate(counts):
                if sparse[index]:
                    end = offset + int(count)
                    result.append(cls(width, packed_masks[cursor].tobytes(),
                                      packed_values[offset:end].tobytes()))
                    offset, cursor = end, cursor+1
                else:
                    result.append(rows[index].copy())
        return result

    @property
    def shape(self):
        return (self.width,)

    @property
    def dtype(self):
        import numpy as np
        return np.dtype(np.float32)

    @property
    def nbytes(self):
        return len(self.occupancy) + len(self.values)

    def first_scalar_bits(self):
        import sys

        bitmap = self.occupancy
        if not bitmap or len(bitmap)!=(self.width+7)//8:
            return None
        if not bitmap[0]&1:
            return 0
        values = self.values
        return int.from_bytes(values[:4],sys.byteorder) if len(values)>=4 else None

    def copy_into(self, destination):
        """Restore exact float bits into an existing contiguous float32 row."""
        import numpy as np
        if destination.shape != self.shape or destination.dtype != self.dtype:
            raise ValueError("Invalid compact observation destination.")
        target = destination.view(np.uint32)
        target.fill(0)
        mask = np.unpackbits(np.frombuffer(self.occupancy, dtype=np.uint8),
                             count=self.width, bitorder="little").view(np.bool_)
        target[mask] = np.frombuffer(self.values, dtype=np.uint32)

    def __array__(self, dtype=None, copy=None):
        import numpy as np
        row = np.empty(self.width, dtype=np.float32)
        self.copy_into(row)
        return row if dtype is None else row.astype(dtype, copy=False)

    def __reduce_ex__(self, protocol):
        return (_restore_collector_observation,
                (self.width, bytes(self.occupancy), bytes(self.values)))


class _WireObservationBacking(NamedTuple):
    width: int
    bitmap: Any
    values: Any
    offsets: Any


class _WireObservationRow(CollectorObservation):
    """List-compatible sparse reference; no per-row slices on the wire path.

    The backing owns only typed storage, not the table's row cache, so row
    references cannot create a table/row reference cycle. Stock fallback
    consumers can still read the exact bitmap and value bytes on demand.
    """
    __slots__ = ("_backing","_index")

    def __init__(self, backing, index):
        self._backing,self._index = backing,index
        self.width = backing.width

    @property
    def occupancy(self):
        stride = (self.width+7)//8
        start = self._index*stride
        return self._backing.bitmap[start:start+stride]

    @property
    def values(self):
        offsets = self._backing.offsets
        lo,hi = int(offsets[self._index]),int(offsets[self._index+1])
        return self._backing.values[lo:hi]


class _BlockWireObservationBacking(NamedTuple):
    width: int
    offsets: Any
    positions: Any
    values: Any


class _BlockWireObservationRow(_WireObservationRow):
    """Lazy legacy row interface over learner-native blocks."""
    __slots__ = ()

    def block_arrays(self):
        backing = self._backing
        lo,hi = backing.offsets[self._index:self._index+2]
        return backing.positions[lo:hi],backing.values[lo:hi]

    @property
    def nbytes(self):
        positions,values = self.block_arrays()
        return positions.nbytes+values.nbytes

    def first_scalar_bits(self):
        import numpy as np
        positions,values = self.block_arrays()
        return int(values.view(np.uint32)[0,0]) if len(positions) and positions[0]==0 else 0

    def detached(self):
        import numpy as np
        positions,values = self.block_arrays()
        backing = _BlockWireObservationBacking(self.width,
            np.array([0,len(positions)],dtype=np.int64),positions.copy(),values.copy())
        return CollectorBlockObservation(backing,0)

    def copy_into(self,destination):
        if destination.shape!=self.shape or destination.dtype!=self.dtype:
            raise ValueError("Invalid compact observation destination.")
        positions,values = self.block_arrays()
        destination.fill(0)
        full,tail = divmod(self.width,32)
        if tail and len(positions) and positions[-1]==full:
            destination[full*32:] = values[-1,:tail]
            positions,values = positions[:-1],values[:-1]
        destination[:full*32].reshape(full,32)[positions] = values

    def _scalar_bits(self):
        import numpy as np
        return self.__array__().view(np.uint32)

    @property
    def occupancy(self):
        import numpy as np
        return np.packbits(self._scalar_bits()!=0,bitorder="little").tobytes()

    @property
    def values(self):
        bits = self._scalar_bits()
        return bits[bits!=0].tobytes()


class CollectorBlockObservation(_BlockWireObservationRow):
    """One immutable retained observation in the learner's block layout.

    Focal/group references share row identity. A small decision wave shares
    one compact allocation; no scalar bitmap or scalar-value vector is made.
    The inherited scalar reduction is only for untyped compatibility paths.
    """
    __slots__ = ()

    @classmethod
    def pack(cls,row):
        import numpy as np
        if (not isinstance(row,np.ndarray) or row.dtype!=np.float32
                or row.ndim!=1 or not 256<=row.size<=1_000_000):
            return CollectorObservation.pack(row)
        return cls.pack_rows(row[None,:])[0]

    @classmethod
    def pack_rows(cls,matrix):
        import numpy as np
        if (not isinstance(matrix,np.ndarray) or matrix.dtype!=np.float32
                or matrix.ndim!=2 or not 256<=matrix.shape[1]<=1_000_000):
            return CollectorObservation.pack_rows(matrix)
        width = matrix.shape[1]
        blocks = (width+31)//32
        result = []
        for first in range(0,len(matrix),128):
            source = np.ascontiguousarray(matrix[first:first+128]).view(np.uint32)
            if width%32:
                padded = np.zeros((len(source),blocks*32),dtype=np.uint32)
                padded[:,:width] = source
                source = padded
            source = source.reshape(len(source),blocks,32)
            owners,positions = np.nonzero(np.bitwise_or.reduce(source,axis=2))
            offsets = np.empty(len(source)+1,dtype=np.int64)
            offsets[0] = 0
            np.cumsum(np.bincount(owners,minlength=len(source)),out=offsets[1:])
            backing = _BlockWireObservationBacking(width,offsets,
                positions.astype(np.uint16),source[owners,positions].view(np.float32))
            result.extend(cls(backing,i) for i in range(len(source)))
        return result


class CollectorStoredObservation(CollectorBlockObservation):
    """Reference to a row in a collector-owned immutable block chunk."""
    __slots__ = ("chunk",)

    def __init__(self,chunk,index):
        super().__init__(chunk.backing,index)
        self.chunk = chunk


class CollectorObservationChunk:
    """Fixed-capacity final block storage; never grows or relocates rows."""
    ROWS = 512
    BLOCKS = 8192

    def __init__(self,width,storage,*,producer_token=0):
        import threading
        import numpy as np
        self.lock = threading.Lock()
        self.metadata_lock = threading.Lock()
        self.table = None
        self.metadata_prepared = False
        self.storage = storage
        self.count = self.used = 0
        self.producer_active = bool(producer_token)
        self.producer_descriptor = None
        self.producer_first = 0
        if producer_token:
            import os,struct
            from bees_arena_shared_actions import (OBS_CHUNK_BYTES,OBS_CHUNK_ROWS,
                OBS_CHUNK_BLOCKS,OBS_CHUNK_OFFSETS,OBS_CHUNK_POSITIONS,OBS_CHUNK_VALUES)
            if width!=7743 or (self.ROWS,self.BLOCKS)!=(OBS_CHUNK_ROWS,OBS_CHUNK_BLOCKS):
                raise ValueError("Incompatible direct observation chunk ABI.")
            raw = storage.empty(OBS_CHUNK_BYTES,dtype=np.uint8)
            descriptor = storage.describe(memoryview(raw))
            if descriptor is None:
                raise OSError("Direct observation chunk requires shared storage.")
            fd,_,offset = descriptor
            if not 0<=offset<=0xffffffff:
                raise OSError("Direct observation chunk offset exceeds ABI.")
            self.producer_raw = raw
            self.producer_descriptor = (os.getpid(),fd,offset,producer_token)
            raw[:64].fill(0)
            struct.pack_into("<4sIII",raw,0,b"BOC1",producer_token,0,0)
            offsets = np.ndarray(self.ROWS+1,dtype=np.int64,buffer=raw,offset=OBS_CHUNK_OFFSETS)
            positions = np.ndarray(self.BLOCKS,dtype=np.uint16,buffer=raw,offset=OBS_CHUNK_POSITIONS)
            values = np.ndarray((self.BLOCKS+1,32),dtype=np.float32,buffer=raw,offset=OBS_CHUNK_VALUES)
        else:
            offsets = storage.empty(self.ROWS+1,dtype=np.int64)
            positions = storage.empty(self.BLOCKS,dtype=np.uint16)
            values = storage.empty((self.BLOCKS+1,32),dtype=np.float32)
        offsets[0] = 0
        self.backing = _BlockWireObservationBacking(width,offsets,positions,values)

    def accept_producer_boundary(self):
        """The arena is parked. Only the newly committed rows need validation."""
        import numpy as np
        import struct
        magic,token,count,used = struct.unpack_from("<4sIII",self.producer_raw)
        if (not self.producer_active or magic!=b"BOC1"
                or token!=self.producer_descriptor[3]
                or not self.count<=count<=self.ROWS
                or not self.used<=used<=self.BLOCKS):
            raise ValueError("Invalid producer observation extent.")
        b = self.backing
        boundaries = b.offsets[self.count:count+1]
        positions = b.positions[self.used:used]
        values = b.values[self.used:used]
        blocks = (b.width+31)//32
        if (boundaries[0]!=self.used or boundaries[-1]!=used
                or np.any(boundaries[1:]<boundaries[:-1])
                or np.any(np.diff(boundaries)>blocks)
                or (len(positions) and positions.max()>=blocks)
                or not np.isfinite(values).all()):
            raise ValueError("Invalid committed producer observation.")
        resets = np.flatnonzero(positions[1:]<=positions[:-1])+self.used+1
        if len(resets) and not np.array_equal(boundaries[np.searchsorted(boundaries,resets)],resets):
            raise ValueError("Unordered producer observation blocks.")
        if b.width%32 and np.any(values[positions==blocks-1,b.width%32:].view(np.uint32)):
            raise ValueError("Nonzero producer observation padding.")
        self.producer_first = self.count
        self.count,self.used = count,used

    def producer_row(self,reference):
        import struct
        magic,index,reserved = struct.unpack("<4sII",reference)
        if magic!=b"BSI1" or reserved or not self.producer_first<=index<self.count:
            raise ValueError("Observation reference is outside the committed boundary.")
        return CollectorStoredObservation(self,index)

    def inference_reference(self,reference):
        import struct
        magic,index,reserved = struct.unpack("<4sII",reference)
        if magic!=b"BSI1" or reserved or not self.producer_first<=index<self.count:
            raise ValueError("Inference reference is outside the committed boundary.")
        return struct.pack("<4sIIIII",magic,*self.producer_descriptor,index)

    def append(self,records,counts):
        from bees_native_observation_pack import retain_mapped_bitmap_rows
        with self.lock:
            if self.table is not None:
                return []
            end = 0
            used = self.used
            while (end<len(records) and self.count+end<self.ROWS
                    and used+counts[end]<=self.BLOCKS):
                used += counts[end]
                end += 1
            if not end:
                return []
            first = self.count
            b = self.backing
            # Absolute append offsets leave all previously published
            # row boundaries immutable even while a new wave is written.
            retain_mapped_bitmap_rows(b.width,records[:end],counts[:end],
                                      b.offsets[first:first+end+1],
                                      b.positions,b.values)
            self.count += end
            self.used = used
            return [CollectorStoredObservation(self,i) for i in range(first,self.count)]

    def append_dense(self,matrix):
        from bees_native_observation_pack import retain_mapped_dense_rows
        with self.lock:
            if self.table is not None or self.count==self.ROWS:
                return []
            first = self.count
            b = self.backing
            rows = matrix[:self.ROWS-first]
            end = retain_mapped_dense_rows(rows,b.offsets[first:first+len(rows)+1],
                                           b.positions,b.values)
            self.count += end
            self.used = int(b.offsets[self.count])
            return [CollectorStoredObservation(self,i) for i in range(first,self.count)]

    def seal(self):
        with self.lock:
            if self.table is None:
                if self.producer_active:
                    raise RuntimeError("Cannot seal a Unity-owned observation chunk.")
                b = self.backing
                b.values[self.used].fill(0)
                self.table = _restore_verified_block_observation_table(
                    b.width,b.offsets[:self.count+1],b.positions[:self.used],
                    b.values[:self.used+1])
            return self.table

    def prepare_metadata(self):
        table = self.seal()
        # This is exclusively uploader work. The collector's short
        # append/seal lock is never held during feature extraction.
        with self.metadata_lock:
            if not self.metadata_prepared:
                table.static_metadata = _prepare_block_observation_metadata(table,self.storage)
                self.metadata_prepared = True
        return table.static_metadata


class CollectorObservationStore:
    """Keep one current chunk per arena, then publish immutable references."""
    def __init__(self,storage):
        self.storage = storage
        self.chunks = {}
        self.producers = {}
        self.previous_producers = {}
        self.producer_serial = 0
        self.producer_disabled = set()

    def retire(self,worker):
        for key in tuple(self.chunks):
            if key[0]==worker:
                del self.chunks[key]
        for key in tuple(self.producers):
            if key[0]==worker:
                chunk = self.producers.pop(key)
                chunk.producer_active = False
                chunk.seal()
        for key in tuple(self.previous_producers):
            if key[0]==worker:
                del self.previous_producers[key]
        self.producer_disabled = {key for key in self.producer_disabled if key[0]!=worker}

    def accept_boundary(self,identity):
        # The preceding inference request cannot still read a boundary
        # after Unity has produced its successor.
        self.previous_producers.pop(identity,None)
        chunk = self.producers.get(identity)
        if chunk is not None:
            first = chunk.count
            chunk.accept_producer_boundary()
            with self.storage.lock:
                self.storage.observation_retained_rows += chunk.count-first
        return chunk

    def finish_boundary(self,identity,memory,stats):
        import struct
        # Startup, vendor-only and WAN configurations retain their
        # existing observation protocol.
        if not struct.unpack_from("<I",memory.mapping,20)[0]:
            return
        chunk = self.producers.get(identity)
        team_end = any(key.startswith("Bees/FullTeamReturns/End/") for key in stats)
        if chunk is not None and (chunk.count==chunk.ROWS or
                chunk.BLOCKS-chunk.used<(7743+31)//32 or (chunk.count and team_end)):
            # End-of-battle trajectories are published only after this
            # boundary. No future Unity write can touch a sealed chunk.
            chunk.producer_active = False
            chunk.seal()
            self.previous_producers[identity] = self.producers.pop(identity)
            chunk = None
        if chunk is None:
            self.offer_chunk(identity,memory)

    def offer_chunk(self,identity,memory):
        # A new player has not started producing observations yet; an
        # existing player is parked at its boundary. Both can receive
        # their next writable chunk without a temporary bitmap record.
        if identity in self.producers:
            return
        if identity in self.producer_disabled:
            memory.set_observation_chunk(identity[1],None)
            return
        self.producer_serial += 1
        try:
            chunk = CollectorObservationChunk(7743,self.storage,producer_token=self.producer_serial)
        except (OSError,MemoryError):
            self.producer_disabled.add(identity)
            memory.set_observation_chunk(identity[1],None)
            return
        self.producers[identity] = chunk
        memory.set_observation_chunk(identity[1],chunk.producer_descriptor)

    def retain_dense(self,identity,width,parts):
        result = []
        for matrix in parts:
            if matrix.ndim!=2 or matrix.shape[1]!=width:
                raise ValueError("Invalid dense observation width.")
            first = 0
            while first<len(matrix):
                chunk = self.chunks.get(identity)
                if chunk is None:
                    chunk = self.chunks[identity] = CollectorObservationChunk(width,self.storage)
                appended = chunk.append_dense(matrix[first:])
                result.extend(appended)
                first += len(appended)
                if first<len(matrix):
                    self.chunks.pop(identity,None)
                    if not appended and chunk.count==0:
                        raise ValueError("Dense observation exceeds fixed chunk capacity.")
        with self.storage.lock:
            self.storage.observation_retained_rows += len(result)
        return result

    def retain(self,identity,width,records):
        counts = []
        blocks = (width+31)//32
        for record in records:
            if len(record)<36 or record[:4]!=b"BBO2":
                raise ValueError("Invalid mapped bitmap record.")
            bitmap = int.from_bytes(record[4:36],"little")
            count = bitmap.bit_count()
            if bitmap>>blocks or len(record)!=36+count*128:
                raise ValueError("Invalid mapped bitmap extent.")
            counts.append(count)
        result = []
        while len(result)<len(records):
            chunk = self.chunks.get(identity)
            if chunk is None:
                chunk = self.chunks[identity] = CollectorObservationChunk(width,self.storage)
            first = len(result)
            appended = chunk.append(records[first:],counts[first:])
            if appended:
                result.extend(appended)
            if len(result)<len(records):
                # A sealed or full chunk belongs to retained rows now.
                self.chunks.pop(identity,None)
                if not appended and chunk.count==0:
                    raise ValueError("Observation exceeds fixed chunk capacity.")
        with self.storage.lock:
            self.storage.observation_retained_rows += len(result)
        return result


class CollectorBitmapObservation(CollectorObservation):
    """Original BBO2 record retained once, with no per-row bitmap expansion."""
    __slots__ = ("record","block_count")

    def __init__(self,width,data):
        import numpy as np
        self.width = width
        self.record = bytes(data)
        if len(self.record)<36 or self.record[:4]!=b"BBO2":
            raise ValueError("Invalid retained sparse observation.")
        bitmap = int.from_bytes(self.record[4:36],"little")
        blocks = (width+31)//32
        self.block_count = bitmap.bit_count()
        if bitmap>>blocks or len(self.record)!=36+self.block_count*128:
            raise ValueError("Invalid retained observation bitmap extent.")
        values = self.block_values()
        if (width%32 and bitmap&(1<<(blocks-1))
                and values[-1,width%32:].view(np.uint32).any()):
            raise ValueError("Nonzero retained observation padding.")
        if not np.isfinite(values).all():
            raise ValueError("Nonfinite retained observation.")

    @property
    def nbytes(self):
        return len(self.record)

    def block_values(self):
        import numpy as np
        return np.frombuffer(self.record,dtype="<f4",offset=36).reshape(-1,32)

    def block_arrays(self):
        import numpy as np
        bitmap = np.frombuffer(self.record,dtype=np.uint8,offset=4,count=32)
        positions = np.flatnonzero(np.unpackbits(bitmap,bitorder="little")).astype(np.uint16)
        return positions,self.block_values()

    def as_block_row(self):
        import numpy as np
        positions,values = self.block_arrays()
        return CollectorBlockObservation(_BlockWireObservationBacking(
            self.width,np.array([0,len(positions)],dtype=np.int64),positions,values),0)

    def first_scalar_bits(self):
        return (int.from_bytes(self.record[36:40],"little")
                if self.record[4]&1 else 0)

    def copy_into(self,destination):
        return _BlockWireObservationRow.copy_into(self,destination)

    @property
    def occupancy(self):
        return _BlockWireObservationRow.occupancy.fget(self)

    @property
    def values(self):
        return _BlockWireObservationRow.values.fget(self)

    def _scalar_bits(self):
        return self.__array__().view(__import__("numpy").uint32)


class TerminalExperience(NamedTuple):
    reward: float
    group_reward: float
    done: bool
    interrupted: bool


@dataclass(frozen=True)
class TrajectoryExtent:
    """The pinned ML-Agents POCA/GhostTrainer step interface: length and final rewards.

    All per-experience training fields live in the AgentBuffer. Do not silently
    reconstruct incomplete AgentExperience records for other trainer types.
    """

    count: int
    terminal: TerminalExperience

    def __len__(self):
        return self.count

    def __getitem__(self, index):
        if index in (-1, self.count - 1):
            return self.terminal
        raise TypeError("Prepared POCA trajectories expose only the terminal experience.")


@dataclass
class ObservedTeamTrajectory:
    """Real ship decisions plus the reward suffix observed after this segment.

    Policy versions belong to the original decisions, not the later completion.
    The uploader materializes the normal prepared POCA buffer without copying
    or manufacturing post-death observations.
    """
    trajectory: Any
    observed_team_tail: float
    collection_policy_versions: dict
    battle_duration_seconds: float | None = None
    curriculum_battle_identity: int | None = None
    curriculum_battle_probability: float | None = None

    def __getattr__(self, name):
        return getattr(object.__getattribute__(self, "trajectory"), name)


def unused_feedforward_extrinsic_fields():
    """Fields not consumed by stock feed-forward POCA or extrinsic rewards.

    The terminal observation remains on the trajectory for bootstrap and
    team-size accounting. Keep reward/done fields for broker admission.
    """
    from mlagents.trainers.buffer import BufferKey
    from mlagents.trainers.trajectory import ObsUtil,GroupObsUtil
    return (ObsUtil.get_name_at_next(0),GroupObsUtil.get_name_at_next(0),
            BufferKey.NEXT_CONT_ACTION,BufferKey.NEXT_DISC_ACTION,
            BufferKey.GROUP_NEXT_CONT_ACTION,BufferKey.GROUP_NEXT_DISC_ACTION,
            BufferKey.PREV_ACTION)


def drop_unused_feedforward_extrinsic_fields(buffer):
    for key in unused_feedforward_extrinsic_fields():
        buffer.pop(key,None)


def materialize_poca_trajectory(trajectory, *, lean=False):
    """Bulk-build the stock one-vector, feed-forward AgentBuffer.

    Preserve the stock representation unless the prepared observed-team
    extrinsic path explicitly requests only consumed fields. Custom
    trajectory conversions and other observation/memory contracts retain
    their existing implementation.
    """
    import numpy as np
    from mlagents.trainers.buffer import AgentBuffer, BufferKey
    from mlagents.trainers.trajectory import GroupObsUtil, ObsUtil, Trajectory

    convert = trajectory.to_agentbuffer
    if getattr(convert,"__func__",None) is PreparedPocaTrajectory.to_agentbuffer:
        # The Bees cached learner can consume typed fields directly; the
        # public vendor conversion below retains normal list semantics.
        return convert.__self__.buffer
    if getattr(convert, "__func__", None) is not Trajectory.to_agentbuffer:
        return convert()
    source = convert.__self__
    steps = source.steps
    if (not steps or len(source.next_obs) != 1
            or any(len(step.obs) != 1 or step.memory is not None for step in steps)):
        return convert()
    buffer = AgentBuffer()
    obs = [step.obs[0] for step in steps]
    groups = [[status.obs[0] for status in step.group_status] for step in steps]
    cont = [step.action.continuous for step in steps]
    disc = [step.action.discrete for step in steps]
    group_cont = [[status.action.continuous for status in step.group_status]
                  for step in steps]
    group_disc = [[status.action.discrete for status in step.group_status]
                  for step in steps]
    fields = (
        (ObsUtil.get_name_at(0), obs),
        (BufferKey.GROUP_CONTINUOUS_ACTION, group_cont),
        (BufferKey.GROUP_DISCRETE_ACTION, group_disc),
        (BufferKey.GROUPMATE_REWARDS,
         [[status.reward for status in step.group_status] for step in steps]),
        (BufferKey.GROUP_REWARD, [step.group_reward for step in steps]),
        (GroupObsUtil.get_name_at(0), groups),
        (BufferKey.MASKS, [1.0] * len(steps)),
        (BufferKey.DONE, [step.done for step in steps]),
        (BufferKey.GROUP_DONES, [[status.done for status in step.group_status] for step in steps]),
        (BufferKey.CONTINUOUS_ACTION, cont),
        (BufferKey.DISCRETE_ACTION, disc),
        (BufferKey.CONTINUOUS_LOG_PROBS, [step.action_probs.continuous for step in steps]),
        (BufferKey.DISCRETE_LOG_PROBS, [step.action_probs.discrete for step in steps]),
        (BufferKey.ACTION_MASK, [
            1 - np.concatenate(step.action_mask) if step.action_mask is not None
            else np.ones(step.action.discrete.shape, dtype=np.float32)
            for step in steps
        ]),
        (BufferKey.ENVIRONMENT_REWARDS, [step.reward for step in steps]),
    )
    if not lean:
        fields += (
            (ObsUtil.get_name_at_next(0), obs[1:] + [source.next_obs[0]]),
            (BufferKey.GROUP_NEXT_CONT_ACTION, [list(row) for row in group_cont[1:]] + [list(group_cont[-1])]),
            (BufferKey.GROUP_NEXT_DISC_ACTION, [list(row) for row in group_disc[1:]] + [list(group_disc[-1])]),
            (GroupObsUtil.get_name_at_next(0), [list(row) for row in groups[1:]]
             + [[observation[0] for observation in source.next_group_obs]]),
            (BufferKey.NEXT_CONT_ACTION, cont[1:] + [np.zeros_like(cont[-1])]),
            (BufferKey.NEXT_DISC_ACTION, disc[1:] + [np.zeros_like(disc[-1])]),
            (BufferKey.PREV_ACTION, [step.prev_action for step in steps]),
        )
    for key, rows in fields:
        buffer[key].extend(rows)
    buffer[BufferKey.ACTION_MASK].padding_value = 1
    return buffer


@dataclass
class PreparedPocaTrajectory:
    """Materialize stock ML-Agents 1.1.0 AgentBuffer on the rollout uploader.

    The buffer replaces, rather than accompanies, the original experience graph.
    Keep the exact bootstrap observations and terminal metadata needed by POCA
    and self-play. Only the learner adds normalization, values, rewards, GAE and
    optimizer state. The buffer has one learner owner after wire decoding.
    """

    agent_id: str
    behavior_id: str
    steps: TrajectoryExtent
    next_obs: Any
    next_group_obs: Any
    all_group_dones_reached: bool
    buffer: Any
    observed_team_tail: float | None = None
    battle_duration_seconds: float | None = None
    curriculum_battle_identity: int | None = None
    curriculum_battle_probability: float | None = None

    @classmethod
    def from_trajectory(cls, trajectory):
        if isinstance(trajectory,cls):
            return trajectory
        last = trajectory.steps[-1]
        return cls(
            trajectory.agent_id, trajectory.behavior_id,
            TrajectoryExtent(len(trajectory.steps), TerminalExperience(
                last.reward, last.group_reward, last.done, last.interrupted,
            )),
            trajectory.next_obs, trajectory.next_group_obs,
            trajectory.all_group_dones_reached, materialize_poca_trajectory(
                trajectory,lean=getattr(trajectory,"observed_team_tail",None) is not None),
            getattr(trajectory, "observed_team_tail", None),
            getattr(trajectory, "battle_duration_seconds", None),
            getattr(trajectory, "curriculum_battle_identity", None),
            getattr(trajectory, "curriculum_battle_probability", None),
        )

    @property
    def done_reached(self):
        return self.steps.terminal.done

    @property
    def interrupted(self):
        return self.steps.terminal.interrupted

    def to_agentbuffer(self):
        restore_typed_buffer_fields(self.buffer)
        return self.buffer

    def replace_terminal_group_reward(self, reward):
        # The learner strips Bees' ELO-only marker before the wrapped POCA
        # trainer consumes the buffer. Keep terminal metadata and training
        # rewards synchronized without rematerializing the original steps.
        from mlagents.trainers.buffer import BufferKey

        field = self.buffer[BufferKey.GROUP_REWARD]
        if isinstance(field,TypedActionField):
            field.replace_last_scalar(reward)
        else:
            field[-1] = reward
        self.steps = TrajectoryExtent(
            self.steps.count, self.steps.terminal._replace(group_reward=reward)
        )

    def validate(self):
        from mlagents.trainers.buffer import AgentBuffer, BufferKey

        if (type(self.steps) is not TrajectoryExtent
                or type(self.steps.count) is not int or self.steps.count <= 0
                or type(self.steps.terminal) is not TerminalExperience
                or not isinstance(self.buffer, AgentBuffer)
                or self.buffer.num_experiences != self.steps.count
                or any(len(field) != self.steps.count for field in self.buffer.values())):
            raise ValueError("Prepared POCA trajectory has an invalid experience count or buffer.")
        tail = getattr(self, "observed_team_tail", None)
        if tail is not None and (not isinstance(tail, (int, float))
                                 or isinstance(tail, bool) or not math.isfinite(tail)):
            raise ValueError("Prepared POCA trajectory has a nonfinite observed team return.")
        duration = getattr(self, 'battle_duration_seconds', None)
        if duration is not None and (type(duration) not in (int, float) or not math.isfinite(duration) or duration < 0):
            raise ValueError('Prepared POCA trajectory has invalid battle duration.')
        identity = getattr(self, "curriculum_battle_identity", None)
        if identity is not None and (type(identity) is not int or not 129 <= identity <= 8256):
            raise ValueError("Prepared POCA trajectory has invalid curriculum provenance.")
        probability = getattr(self, "curriculum_battle_probability", None)
        if probability is not None and (type(probability) not in (int, float) or not 0 <= probability < 1):
            raise ValueError("Prepared POCA trajectory has invalid curriculum sampling probability.")
        terminal = self.steps.terminal
        required = (BufferKey.ENVIRONMENT_REWARDS, BufferKey.GROUP_REWARD,
                    BufferKey.DONE, BufferKey.GROUP_DONES)
        if (any(key not in self.buffer for key in required)
                or self.buffer[BufferKey.ENVIRONMENT_REWARDS][-1] != terminal.reward
                or self.buffer[BufferKey.GROUP_REWARD][-1] != terminal.group_reward
                or bool(self.buffer[BufferKey.DONE][-1]) != bool(terminal.done)
                or all(self.buffer[BufferKey.GROUP_DONES][-1]) != self.all_group_dones_reached):
            raise ValueError("Prepared POCA terminal metadata differs from the training buffer.")


def supports_prepared_poca(settings):
    return (getattr(settings, "trainer_type", None) == "poca"
            and getattr(getattr(settings, "network_settings", None), "memory", None) is None)


def supports_full_team_returns(settings):
    """Use observed suffixes only for the undiscounted extrinsic Monte Carlo objective."""
    if not supports_prepared_poca(settings):
        return False
    if float(getattr(settings.hyperparameters, "lambd", 0)) != 1.0:
        return False
    signals = {
        getattr(key, "value", key): value
        for key, value in getattr(settings, "reward_signals", {}).items()
    }
    return set(signals) == {"extrinsic"} and float(signals["extrinsic"].gamma) == 1.0


def available_trajectory_codecs():
    codecs = ["zlib"]
    try:
        import zstandard
        codecs[:0] = ["zstd1","zstd5"]
    except (ImportError,OSError):
        pass
    try:
        import lz4.frame
        codecs.insert(1,"lz4")
    except (ImportError,OSError):
        pass
    return tuple(codecs)


def compress_trajectory_parts(frame, codec):
    """Stream existing numerical extents; retain only immutable wire chunks."""
    import zlib
    parts = frame.parts if isinstance(frame,LocalTrajectoryParts) else (memoryview(frame),)
    if codec == "raw":
        return frame
    if codec.startswith("zstd"):
        import zstandard
        compressor = zstandard.ZstdCompressor(level=int(codec[-1]),write_checksum=True).compressobj(size=len(frame))
        output = []
    elif codec == "lz4":
        import lz4.frame
        compressor = lz4.frame.LZ4FrameCompressor(compression_level=0,content_checksum=True)
        output = [compressor.begin(source_size=len(frame))]
    elif codec == "zlib":
        compressor = zlib.compressobj(1)
        output = []
    else:
        raise ValueError("Unknown WAN trajectory compression.")
    for part in parts:
        # Bound each codec's temporary output even for very large arrays.
        for offset in range(0,len(part),1024*1024):
            chunk = compressor.compress(part[offset:offset+1024*1024])
            if chunk:
                output.append(chunk)
    tail = compressor.flush()
    if tail:
        output.append(tail)
    return LocalTrajectoryParts(output)


def decompress_trajectory_into(data, codec, destination):
    """Decode to owned learner storage, never a full intermediate raw bytes."""
    import zlib
    view = memoryview(destination).cast("B")
    if codec.startswith("zstd"):
        import zstandard
        try:
            params = zstandard.get_frame_parameters(data)
            if (params.content_size!=len(view) or not params.has_checksum
                    or params.dict_id or params.window_size>64*1024**2):
                raise ValueError("Invalid Zstandard frame parameters.")
            # stream_reader may return an empty read at a truncated frame
            # boundary. Check the single frame's extent before decoding.
            # RFC 8878: a three-byte little-endian block header, followed
            # by its payload (one byte for RLE), and the four-byte checksum.
            cursor = zstandard.frame_header_size(data)
            limit = len(data)-4
            while True:
                if cursor+3>limit:
                    raise ValueError("Truncated Zstandard block.")
                block = int.from_bytes(data[cursor:cursor+3],"little")
                kind,size = (block>>1)&3,block>>3
                if kind==3 or size>128*1024:
                    raise ValueError("Invalid Zstandard block.")
                cursor += 3+(1 if kind==1 else size)
                if cursor>limit:
                    raise ValueError("Truncated Zstandard block.")
                if block&1:
                    if cursor!=limit:
                        raise ValueError("Unexpected trailing Zstandard data.")
                    break
            with zstandard.ZstdDecompressor(max_window_size=65536).stream_reader(data,read_across_frames=False) as reader:
                offset = 0
                while offset < len(view):
                    count = reader.readinto(view[offset:])
                    if not count:
                        raise ValueError("Truncated Zstandard experience.")
                    offset += count
                if reader.read(1):
                    raise ValueError("Zstandard experience exceeds its reserved extent.")
        except zstandard.ZstdError as exc:
            raise ValueError("Invalid Zstandard experience.") from exc
        return destination
    lz4 = codec == "lz4"
    if lz4:
        import lz4.frame
        decoder = lz4.frame.LZ4FrameDecompressor()
    elif codec == "zlib":
        decoder = zlib.decompressobj()
    else:
        raise ValueError("Unknown WAN trajectory compression.")
    offset = 0
    source = memoryview(data)
    try:
        for start in range(0,len(source),256*1024):
            pending = source[start:start+256*1024]
            if decoder.eof:
                raise ValueError("Unexpected trailing compressed experience.")
            while True:
                chunk = decoder.decompress(pending,min(256*1024,len(view)-offset+1))
                end = offset+len(chunk)
                if end>len(view):
                    raise ValueError("Compressed experience exceeds its reserved extent.")
                view[offset:end] = chunk
                offset = end
                if decoder.eof:
                    if decoder.unused_data or start+len(source[start:start+256*1024]) != len(source):
                        raise ValueError("Unexpected trailing compressed experience.")
                    break
                if lz4:
                    if decoder.needs_input:
                        break
                    pending = b""
                else:
                    pending = decoder.unconsumed_tail
                    if not pending:
                        break
        if not decoder.eof or offset!=len(view):
            raise ValueError("Incomplete compressed experience.")
    except (RuntimeError,zlib.error) as exc:
        raise ValueError("Invalid compressed experience.") from exc
    return destination


class UploadEncoding:
    def __init__(self):
        self.cost = {}
        self.wire_ratio = None
        self.wire_seconds_per_byte = None
        self.successes = 0
        self.raw_cooldown_until = 0
        self.codec_cost = {}
        self.codec_ratio = {}
        self.codec_compress = {}
        self.codec_decode = {}
        self.codec_samples = 0
        self.probe_codec = None
        self.probe_owner = None
        self.probe_until = 0.0
        self.next_probe_sample = 32
        self.machine_sample = None
        self.machine_link = None
        self.machine_lanes = 1.0
        self.machine_sps = None
        self.machine_sample_at = 0.0
        self.batch_steps = 512
        self.batch_rtt = 0.01

    def choose_codec(self, codecs, size, limit, timeout, *, backlogged=False,
                     allow_probe=True, owner=None):
        options = [c for c in codecs if c!="raw" or (
            size<=limit and self.wire_seconds_per_byte is not None
            and self.successes>=self.raw_cooldown_until
            and size*self.wire_seconds_per_byte<timeout/3)]
        if not options:
            return "zlib"
        now = time.monotonic()
        # A saturated machine is a pipeline, not one sequential request.
        # Estimate the larger of shared link demand and occupied lane time
        # per raw byte. The aggregate rate is observed goodput, not a claim
        # about physical link capacity. Use ordinary request cost at idle.
        aggregate = (backlogged and self.machine_link is not None
                     and now-self.machine_sample_at<60)
        lanes = self.machine_lanes if aggregate else 1.0
        def score(c):
            if c in self.codec_decode and self.wire_seconds_per_byte is not None:
                lane_cost = (self.codec_compress[c]+self.codec_decode[c]+
                             self.wire_seconds_per_byte*self.codec_ratio[c])
            else:
                lane_cost = self.codec_cost[c]
            if aggregate:
                return max(lane_cost/lanes,self.machine_link*self.codec_ratio[c])
            return lane_cost
        compressed = [c for c in options if c!="raw"]
        measured = [c for c in compressed if c in self.codec_cost]
        if not measured:
            # All lanes establish the same baseline, rather than probing
            # several unrelated codecs before any comparison exists.
            return compressed[0] if compressed else "raw"
        if ("raw" in options and
                (self.machine_link if aggregate else self.wire_seconds_per_byte)
                > min(score(c) for c in measured)*1.01):
            options.remove("raw")
        known = [c for c in options if c in self.codec_cost]
        scores = {c:score(c) for c in known}
        best = min(scores.values())
        preferred = min((c for c in known if scores[c]<=best*1.01),
                        key=lambda c:self.codec_ratio[c])
        if not allow_probe or now<self.probe_until:
            return preferred
        unseen = [c for c in options if c not in self.codec_cost]
        alternatives = [c for c in known if c!=preferred]
        candidate = None
        if unseen:
            candidate = unseen[0]
        elif alternatives and self.codec_samples>=self.next_probe_sample:
            candidate = alternatives[(self.codec_samples//32)%len(alternatives)]
        if candidate is not None:
            # Reserve one exploratory request before releasing the tuning
            # lock. A failed or retired lane cannot strand the reservation.
            self.probe_codec = candidate
            self.probe_owner = owner
            self.probe_until = now+max(120.,4*timeout)
            self.next_probe_sample = self.codec_samples+32
            return candidate
        return preferred

    def observe_codec(self, codec, size, wire, compress_seconds, request_seconds, headers,
                      *, steps=None, backlogged=False, owner=None):
        if self.probe_codec is not None and self.probe_owner==owner:
            # A different lane finishing an earlier incumbent request
            # must not release the live exploration reservation.
            self.probe_codec = None
            self.probe_owner = None
            self.probe_until = 0.0
        if min(size,wire,request_seconds)<=0 or steps==0:
            self.machine_sample = None
            return
        if not backlogged:
            # A partial aggregate window cannot span uncounted idle or
            # congested completions: elapsed time would include them but
            # the byte/experience totals would not.
            self.machine_sample = None
        self.codec_samples += 1
        self.successes += 1
        def update(target,key,value):
            target[key] = value if key not in target else 0.8*target[key]+0.2*value
        update(self.codec_cost,codec,(compress_seconds+request_seconds)/size)
        update(self.codec_ratio,codec,wire/size)
        update(self.codec_compress,codec,compress_seconds/size)
        try:
            read_seconds = float(headers["X-Bees-Upload-Body-Read-Ms"])/1000
            decode_seconds = float(headers["X-Bees-Upload-Decode-Ms"])/1000
            if not (math.isfinite(read_seconds) and math.isfinite(decode_seconds)
                    and read_seconds>=0 and decode_seconds>=0):
                raise ValueError()
            update(self.codec_decode,codec,decode_seconds/size)
            try:
                server_seconds = float(headers["X-Bees-Upload-Server-Ms"])/1000
                if not math.isfinite(server_seconds) or server_seconds<read_seconds:
                    raise ValueError()
                # Charge the client-observed interval outside server work
                # conservatively to transport. It contains RTT and may also
                # contain bytes sent before the server starts its body timer.
                # batch_rtt itself includes this interval; subtracting that
                # moving average would hide pre-read transfer again.
                pre_read=max(0.,request_seconds-server_seconds)
            except (KeyError,TypeError,ValueError):
                pre_read=0.
            link = max(read_seconds+pre_read,0.000001)/wire
        except (KeyError,TypeError,ValueError):
            link = request_seconds/wire
        previous = self.wire_seconds_per_byte
        self.wire_seconds_per_byte = link if previous is None else 0.8*previous+0.2*link
        if backlogged and steps is not None and steps>0:
            now = time.monotonic()
            duration = request_seconds+compress_seconds
            sample = self.machine_sample
            if sample is None or now-sample[1]>30:
                # Measure completed bytes/steps over successive monotonic
                # windows. Do not count the first completion's earlier
                # transfer time in two adjacent windows.
                self.machine_sample = [now,now,0,0,0.,0]
                return
            sample[1] = now
            sample[2] += wire
            sample[3] += steps
            sample[4] += duration
            sample[5] += 1
            elapsed = now-sample[0]
            if elapsed>=10 and sample[5]>=4:
                aggregate_link = elapsed/sample[2]
                self.machine_link = (aggregate_link if self.machine_link is None
                                     or now-self.machine_sample_at>=60
                                     else .8*self.machine_link+.2*aggregate_link)
                concurrency = min(32.,max(1.,sample[4]/elapsed))
                self.machine_lanes = concurrency
                self.machine_sps = sample[3]/elapsed
                self.machine_sample_at = now
                self.machine_sample = [now,now,0,0,0.,0]
            else:
                self.machine_sample = sample

    def observe_batch(self,steps,request_seconds,headers):
        # Estimate the bytes-in-flight needed to amortize the observed
        # round trip, excluding broker service and validation. Express
        # that byte target as experiences using this accepted cohort.
        try:
            read_seconds = float(headers["X-Bees-Upload-Body-Read-Ms"])/1000
            server_seconds = float(headers["X-Bees-Upload-Server-Ms"])/1000
        except (KeyError,ValueError,TypeError):
            return
        if steps<=0 or not (math.isfinite(read_seconds) and math.isfinite(server_seconds)
                           and read_seconds>=0 and server_seconds>=0):
            return
        rtt = max(0.001,request_seconds-server_seconds)
        target = max(256,min(2048,math.ceil(2*rtt*steps/max(0.001,read_seconds))))
        self.batch_steps = int(0.75*self.batch_steps+0.25*target)
        self.batch_rtt = 0.75*self.batch_rtt+0.25*rtt

    def choose_raw(self, size, limit, timeout):
        if size <= 0 or size > limit or self.wire_seconds_per_byte is None:
            return False
        if self.successes < self.raw_cooldown_until:
            return False
        # The observed request includes broker processing and is therefore a
        # deliberately pessimistic estimate of raw transmission duration.
        if size*self.wire_seconds_per_byte > timeout/3:
            return False
        if True not in self.cost:
            return True
        if False not in self.cost:
            return False
        preferred = self.cost[True] < self.cost[False]
        # A periodic alternate sample allows recovery when link or CPU load
        # changes. Only a newly encoded cohort is eligible for exploration.
        if self.successes % 32 == 31:
            return not preferred
        return preferred

    def observe(self, raw, size, wire_bytes, encode_seconds, request_seconds):
        if min(size,wire_bytes,request_seconds)<=0 or encode_seconds<0:
            return
        self.successes += 1
        rate = (encode_seconds+request_seconds)/size
        prior = self.cost.get(raw)
        self.cost[raw] = rate if prior is None else 0.8*prior+0.2*rate
        link = request_seconds/wire_bytes
        previous = self.wire_seconds_per_byte
        self.wire_seconds_per_byte = link if previous is None else 0.8*previous+0.2*link
        if not raw:
            ratio = wire_bytes/size
            self.wire_ratio = ratio if self.wire_ratio is None else 0.8*self.wire_ratio+0.2*ratio

    def raw_failed(self):
        self.raw_cooldown_until = self.successes+32
