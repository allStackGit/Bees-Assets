"""Structured shared-faction policy architecture for Bees RL.

The Unity policy ABI remains one fixed vector/action contract and one deployable
BeesRL1v1 model. Inside that model, Bees replaces ML-Agents' flat vector MLP with:

* shared entity encoders and masked attention pooling;
* a shared semantic weapon encoder reused by observed and self weapons;
* per-slot weapon embeddings retained for shared weapon action heads;
* one shared Bee/Human actor encoder, trunk, and action heads conditioned on an
  explicit faction observation channel; and
* the existing MA-POCA critic, without changing its configuration.

The patch is deliberately limited to the exact Bees v28 observation/action shapes.
All other ML-Agents behaviors retain the upstream implementation.
"""

from __future__ import annotations

import contextvars
from contextlib import contextmanager
from functools import lru_cache
import math
import os
from typing import Mapping, Optional

from mlagents.torch_utils import torch, nn
from bees_hub_live_metrics import record_kernel_dispatch
from mlagents.trainers.exception import UnityTrainerException
from mlagents.trainers.torch_entities.action_model import (
    ActionModel as _OriginalActionModel,
    DistInstances,
)
from mlagents.trainers.torch_entities.distributions import (
    CategoricalDistInstance,
    GaussianDistInstance,
    GaussianDistribution,
)
from mlagents.trainers.torch_entities.encoders import VectorInput
from mlagents.trainers.torch_entities.layers import (
    Initialization,
    LinearEncoder,
    Swish,
    linear_layer,
)
from mlagents.trainers.torch_entities.networks import (
    NetworkBody as _OriginalNetworkBody,
    ObservationEncoder as _OriginalObservationEncoder,
)
from mlagents.trainers.trajectory import ObsUtil


BEES_OBSERVATION_SIZE = 7743
BEES_CONTINUOUS_ACTIONS = 11
BEES_DISCRETE_BRANCHES = (2,) * 10 + (5,)
BEES_WEAPON_SLOTS = 5

SELF_START = 0
SELF_SIZE = 25
CAPABILITY_START = 25
CAPABILITY_SIZE = 12
PARENT_START = 37
PARENT_SIZE = 41
ALLY_START = 78
ALLY_COUNT = 64
ALLY_SIZE = 45
ENEMY_START = ALLY_START + ALLY_COUNT * ALLY_SIZE
ENEMY_COUNT = 64
ENEMY_SIZE = 41
SELF_WEAPON_START = ENEMY_START + ENEMY_COUNT * ENEMY_SIZE
SELF_WEAPON_SIZE = 15
MINING_START = SELF_WEAPON_START + BEES_WEAPON_SLOTS * SELF_WEAPON_SIZE
MINING_COUNT = 8
MINING_SIZE = 7
MAP_OBJECT_START = MINING_START + MINING_COUNT * MINING_SIZE
MAP_OBJECT_COUNT = 64
MAP_OBJECT_SIZE = 12
COLLISION_START = MAP_OBJECT_START + MAP_OBJECT_COUNT * MAP_OBJECT_SIZE
COLLISION_COUNT = 48
COLLISION_SIZE = 11
OBJECTIVE_START = COLLISION_START + COLLISION_COUNT * COLLISION_SIZE
OBJECTIVE_SIZE = 16
NAVIGATION_START = OBJECTIVE_START + OBJECTIVE_SIZE
NAVIGATION_SIZE = 441
EXPLORATION_START = NAVIGATION_START + NAVIGATION_SIZE
EXPLORATION_SIZE = 256
EPISODE_PROGRESS_INDEX = EXPLORATION_START + EXPLORATION_SIZE
FACTION_INDEX = EPISODE_PROGRESS_INDEX + 1
RESERVED_START = FACTION_INDEX + 1
RESERVED_SIZE = BEES_OBSERVATION_SIZE - RESERVED_START

_NORMALIZED_FIXED_RANGES = (
    (SELF_START, SELF_SIZE),
    (CAPABILITY_START, CAPABILITY_SIZE),
    (OBJECTIVE_START, OBJECTIVE_SIZE),
    (NAVIGATION_START, NAVIGATION_SIZE),
    (EXPLORATION_START, EXPLORATION_SIZE),
    (EPISODE_PROGRESS_INDEX, 1),
    (RESERVED_START, RESERVED_SIZE),
)

ENTITY_BASE_SIZE = 16
OBSERVED_WEAPON_SIZE = 5
ENTITY_WEAPON_COUNT = 5

WEAPON_COMMON_EMBED = 32
WEAPON_SLOT_EMBED = 64
ENTITY_EMBED = 96
SELF_EMBED = 96
CONTEXT_SIZE = 512
FACTION_TRUNK_SIZE = 128
ACTION_ENCODING_SIZE = (
    FACTION_TRUNK_SIZE + BEES_WEAPON_SLOTS * WEAPON_SLOT_EMBED + 1
)

_STRUCTURED_ENCODER_MARKER = "bees_structured_v26"
_INSTALLED_STATE = None
_TRAINING_SLOT_LIMITS = contextvars.ContextVar(
    "bees_structured_training_slot_limits",
    default=None,
)
_TRAINING_FACTION_ROWS = contextvars.ContextVar(
    "bees_structured_training_faction_rows",
    default=None,
)
_TRAINING_PACKED_ENTITY_PLAN = contextvars.ContextVar(
    "bees_structured_training_packed_entity_plan",
    default=None,
)
_TRAINING_PACKED_ENTITY_SCOPE = contextvars.ContextVar(
    "bees_structured_training_packed_entity_scope",
    default="full",
)


def set_training_slot_limits(limits: Optional[Mapping[str, int]]):
    return _TRAINING_SLOT_LIMITS.set(None if limits is None else dict(limits))


def reset_training_slot_limits(token) -> None:
    _TRAINING_SLOT_LIMITS.reset(token)


def set_training_faction_rows(rows):
    if rows is None:
        return _TRAINING_FACTION_ROWS.set(None)
    normalized = {
        name: tuple(int(value) for value in rows.get(name, ()))
        for name in ("bee", "human", "mixed")
    }
    return _TRAINING_FACTION_ROWS.set(normalized)


def reset_training_faction_rows(token) -> None:
    _TRAINING_FACTION_ROWS.reset(token)


def set_training_packed_entity_plan(plan, observation=None):
    # Shape equality is not ownership. A merged group batch can have exactly
    # as many rows as the focal actor batch, but completely different slots.
    return _TRAINING_PACKED_ENTITY_PLAN.set((plan, observation))


def _training_packed_entity_plan(observation):
    binding = _TRAINING_PACKED_ENTITY_PLAN.get()
    if binding is None:
        return None
    plan, owner = binding
    return plan if owner is None or owner is observation else None


def reset_training_packed_entity_plan(token) -> None:
    _TRAINING_PACKED_ENTITY_PLAN.reset(token)


def set_training_packed_entity_scope(scope: str):
    return _TRAINING_PACKED_ENTITY_SCOPE.set(str(scope))


def reset_training_packed_entity_scope(token) -> None:
    _TRAINING_PACKED_ENTITY_SCOPE.reset(token)


# Experimental until the ROCm forward/backward path is qualified. Keep the
# standard Torch path available without importing a kernel compiler.
_PACKED_ATTENTION_TRITON = os.environ.get("BEES_PACKED_ATTENTION_TRITON") == "1"
if _PACKED_ATTENTION_TRITON:
    import triton
    import triton.language as tl
    from triton.language.extra import libdevice

    @triton.jit
    def _inference_action_output(MM,MS,LOC,RHO,CM,CS,Fire,Special,Masks,
                                 Normal,Uniform,Out,
                                 MM0:tl.constexpr,MS0:tl.constexpr,
                                 L0:tl.constexpr,R0:tl.constexpr,
                                 CM0:tl.constexpr,CS0:tl.constexpr,
                                 M0:tl.constexpr,DETERMINISTIC:tl.constexpr,
                                 PI:tl.constexpr,EPS:tl.constexpr,
                                 LOG_GAUSS:tl.constexpr,ENT_GAUSS:tl.constexpr,
                                 LOG_TWO:tl.constexpr):
        # One independent action row per workgroup. Preserve the original
        # v28 raw/scaled action, chosen log probability and joint entropy
        # ordering, including sampled vs expected retain/change activity.
        row = tl.program_id(0)
        d = tl.arange(0,16)
        move = d<2
        aim = (d>=2)&(d<7)
        comm = (d>=7)&(d<11)
        slot = d-2
        mean = (tl.load(MM+row*MM0+d,move,0.0)
                +tl.load(CM+row*CM0+d-7,comm,0.0))
        std = (tl.load(MS+row*MS0+d,move,0.0)
               +tl.load(CS+row*CS0+d-7,comm,0.0))
        std = tl.where(move|comm,std,1.0)
        location = tl.load(LOC+row*L0+slot,aim,0.0)
        rho = tl.load(RHO+row*R0+slot,aim,0.0)
        if DETERMINISTIC:
            gaussian = mean
            angle = location*3.0
        else:
            noise = tl.load(Normal+row*6+tl.where(move,d,d-5),move|comm,0.0)
            gaussian = mean+std*noise
            half = (tl.load(Uniform+row*16+slot,aim,0.5)-0.5)*PI
            scale = (1.0-rho)/(1.0+rho)
            offset = (2.0/PI)*libdevice.atan(scale*tl.sin(half)/tl.maximum(tl.cos(half),1.0e-8))
            unwrapped = location+offset
            angle = 3.0*(unwrapped-2.0*tl.floor((unwrapped+1.0)*0.5))
        action = tl.where(aim,angle,gaussian)
        # Ten equal-width categorical branches and one five-way branch.
        p0 = tl.load(Fire+row*20+2*d,d<10,0.0)
        p1 = tl.load(Fire+row*20+2*d+1,d<10,0.0)
        sp_index = tl.arange(0,8)
        sp = tl.load(Special+row*5+sp_index,sp_index<5,0.0)
        if DETERMINISTIC:
            binary = (p1>p0).to(tl.int32)
            special = tl.argmax(tl.where(sp_index<5,sp,-1.0),0)
        else:
            binary = (tl.load(Uniform+row*16+5+d,d<10,0.0)>=p0).to(tl.int32)
            cumulative = tl.cumsum(sp,0)
            u = tl.load(Uniform+row*16+15)*tl.sum(sp,0)
            special = tl.minimum(tl.sum(((u>=cumulative)&(sp_index<5)).to(tl.int32),0),4)
            chosen = tl.load(Special+row*5+special)
            special = tl.where(chosen>0.0,special,
                               tl.argmax(tl.where(sp_index<5,sp,-1.0),0))
        gate0 = tl.load(Fire+row*20+2*(5+slot),aim,0.0)
        gate1 = tl.load(Fire+row*20+2*(5+slot)+1,aim,0.0)
        if DETERMINISTIC:
            changed = gate1>gate0
        else:
            changed = tl.load(Uniform+row*16+10+slot,aim,0.0)>=gate0
        exists = tl.load(Masks+row*M0+11+2*slot,aim,0.0)>0.5
        delta = gaussian-mean
        variance = std*std
        glog = -(delta*delta)/(2.0*variance+EPS)-tl.log(std+EPS)-LOG_GAUSS
        gent = 0.5*tl.log(ENT_GAUSS*variance+EPS)
        # Recompute from the actual scaled sample, exactly as the learner
        # does when it evaluates a stored rollout action.
        sine = tl.sin((angle/3.0-location)*(PI*0.5))
        diff = 1.0-rho
        normalizer = tl.log(diff)+tl.log(1.0+rho)
        alog = normalizer-LOG_TWO-tl.log(diff*diff+4.0*rho*sine*sine)
        aent = LOG_TWO+normalizer
        logp = tl.where(aim,alog*(exists&changed).to(tl.float32),glog)
        continuous_entropy = tl.where(aim,aent*exists.to(tl.float32)*gate1,gent)
        lp0,lp1 = tl.log(p0+EPS),tl.log(p1+EPS)
        splog = tl.log(sp+EPS)
        discrete_entropy = tl.sum(tl.where(d<10,-p0*lp0-p1*lp1,0.0),0)
        special_entropy = tl.sum(tl.where(sp_index<5,-sp*splog,0.0),0)
        entropy = (tl.sum(tl.where(d<11,continuous_entropy,0.0),0)
                   +discrete_entropy+special_entropy)
        out = Out+row*56
        tl.store(out+d,action,d<11)
        tl.store(out+11+d,tl.minimum(tl.maximum(action,-3.0),3.0)/3.0,d<11)
        tl.store(out+22+d,binary.to(tl.float32),d<10)
        tl.store(out+32,special.to(tl.float32))
        tl.store(out+33+d,logp,d<11)
        tl.store(out+44+d,tl.where(binary==0,lp0,lp1),d<10)
        tl.store(out+54,tl.log(tl.load(Special+row*5+special)+EPS))
        tl.store(out+55,entropy)

    @triton.jit(do_not_specialize=["ROWS"])
    def _circular_parameters(Direction, Concentration, Location, Rho,
                             DLocation, DRho, DDirection, DConcentration, ROWS,
                             D0: tl.constexpr,D1: tl.constexpr,D2: tl.constexpr,
                             C0: tl.constexpr,C1: tl.constexpr,
                             SLOTS: tl.constexpr, INV_PI: tl.constexpr,
                             MAX_RHO: tl.constexpr,BACKWARD: tl.constexpr,B: tl.constexpr):
        i = tl.program_id(0)*B+tl.arange(0,B)
        row,slot = i//SLOTS,i%SLOTS
        valid = row<ROWS
        off = row*D0+slot*D1
        x = tl.load(Direction+off,valid,0.0)
        y = tl.load(Direction+off+D2,valid,0.0)
        r2 = x*x+y*y
        active = r2>=1.0e-8
        c = tl.load(Concentration+row*C0+slot*C1,valid,0.0)
        sig = tl.sigmoid(c)
        if BACKWARD:
            g = tl.load(DLocation+i,valid,0.0)*INV_PI
            dc = tl.load(DRho+i,valid,0.0)*MAX_RHO
            inv = 1.0/tl.where(active,r2,1.0)
            tl.store(DDirection+2*i,tl.where(active,-y*inv*g,0.0),valid)
            tl.store(DDirection+2*i+1,tl.where(active,x*inv*g,0.0),valid)
            tl.store(DConcentration+i,dc*sig*(1.0-sig),valid)
        else:
            x = tl.where(active,x,1.0)
            y = tl.where(active,y,0.0)
            a = libdevice.atan2(y,x)*INV_PI
            angle = a-2.0*tl.floor((a+1.0)*0.5)
            tl.store(Location+i,angle,valid)
            tl.store(Rho+i,sig*MAX_RHO,valid)

    class _CircularParameters(torch.autograd.Function):
        @staticmethod
        def forward(ctx,direction,concentration):
            from bees_circular_aim import MAX_CONCENTRATION
            rows,slots = concentration.shape
            loc,rho = concentration.new_empty((rows,slots)),concentration.new_empty((rows,slots))
            block = 32 if rows*slots<4096 else 64 if rows*slots<16384 else 128
            warps = max(1,block//32)
            with torch.cuda.device(direction.device):
                _circular_parameters[(triton.cdiv(rows*slots,block),)](
                    direction,concentration,loc,rho,loc,rho,direction,concentration,
                    rows,*direction.stride(),*concentration.stride(),slots,1.0/math.pi,
                    MAX_CONCENTRATION,False,block,num_warps=warps,enable_fp_fusion=False)
            ctx.save_for_backward(direction,concentration)
            return loc,rho

        @staticmethod
        def backward(ctx,dloc,drho):
            from bees_circular_aim import MAX_CONCENTRATION
            direction,concentration = ctx.saved_tensors
            rows,slots = concentration.shape
            dd,dc = direction.new_empty(direction.shape),concentration.new_empty(concentration.shape)
            block = 32 if rows*slots<4096 else 64 if rows*slots<16384 else 128
            warps = max(1,block//32)
            with torch.cuda.device(direction.device):
                _circular_parameters[(triton.cdiv(rows*slots,block),)](
                    direction,concentration,dloc,drho,dloc.contiguous(),drho.contiguous(),dd,dc,
                    rows,*direction.stride(),*concentration.stride(),slots,1.0/math.pi,
                    MAX_CONCENTRATION,True,block,num_warps=warps,enable_fp_fusion=False)
            return dd,dc

    @triton.jit
    def _categorical_mask_softmax_tile(
        X,Mask,Logits,Prob,DLogits,DProb,DX,ROWS,
        X0:tl.constexpr,X1:tl.constexpr,M0:tl.constexpr,M1:tl.constexpr,
        BINARY:tl.constexpr,SPECIAL:tl.constexpr,BACKWARD:tl.constexpr,
        R:tl.constexpr,C:tl.constexpr,BLOCK):
        index = BLOCK*R + tl.arange(0,R)
        col = tl.arange(0,C)
        if SPECIAL:
            row = index
            offset = 2*BINARY
            width = 5
        else:
            row = index//BINARY
            offset = (index%BINARY)*2
            width = 2
        valid = (row[:,None]<ROWS)&(col[None,:]<width)
        ix = index[:,None]*width+col[None,:]
        if SPECIAL:
            mi = row[:,None]*M0+(offset+col[None,:])*M1
        else:
            mi = row[:,None]*M0+(offset[:,None]+col[None,:])*M1
        allow = tl.load(Mask+mi,valid,0.0)
        if BACKWARD:
            p = tl.load(Prob+ix,valid,0.0)
            dl = tl.load(DLogits+ix,valid,0.0)
            dp = tl.load(DProb+ix,valid,0.0)
            grad = (dl+p*(dp-tl.sum(p*dp,1)[:,None]))*allow
            tl.store(DX+ix,grad,valid)
        else:
            if SPECIAL:
                x = tl.load(X+row[:,None]*X0+col[None,:]*X1,valid,0.0)
            else:
                x = tl.load(X+ix,valid,0.0)
            masked = x*allow-1.0e8*(1.0-allow)
            z = tl.where(valid,masked,float("-inf"))
            exp = tl.exp(z-tl.max(z,1)[:,None])
            prob = exp/tl.sum(exp,1)[:,None]
            tl.store(Logits+ix,masked,valid)
            tl.store(Prob+ix,prob,valid)

    @triton.jit(do_not_specialize=["ROWS"])
    def _categorical_mask_softmax(Fire,Special,Mask,FireLogits,SpecialLogits,
                                  FireProb,SpecialProb,DFireLogits,DSpecialLogits,
                                  DFireProb,DSpecialProb,DFire,DSpecial,ROWS,
                                  S0:tl.constexpr,S1:tl.constexpr,
                                  M0:tl.constexpr,M1:tl.constexpr,
                                  BINARY:tl.constexpr,BACKWARD:tl.constexpr):
        block = tl.program_id(0)
        binary_blocks = tl.cdiv(ROWS*BINARY,128)
        if block<binary_blocks:
            _categorical_mask_softmax_tile(Fire,Mask,FireLogits,FireProb,
                DFireLogits,DFireProb,DFire,ROWS,0,0,M0,M1,BINARY,False,BACKWARD,128,2,block)
        else:
            _categorical_mask_softmax_tile(Special,Mask,SpecialLogits,SpecialProb,
                DSpecialLogits,DSpecialProb,DSpecial,ROWS,S0,S1,M0,M1,BINARY,True,BACKWARD,32,8,
                block-binary_blocks)

    class _MaskedCategoricalSoftmax(torch.autograd.Function):
        @staticmethod
        def forward(ctx, fire, special, masks):
            rows,branches,_ = fire.shape
            fl,fp = torch.empty_like(fire),torch.empty_like(fire)
            sl,sp = special.new_empty(special.shape),special.new_empty(special.shape)
            with torch.cuda.device(fire.device):
                _categorical_mask_softmax[(triton.cdiv(rows*branches,128)+triton.cdiv(rows,32),)](
                    fire,special,masks,fl,sl,fp,sp,fl,sl,fp,sp,fl,sl,rows,
                    *special.stride(),*masks.stride(),branches,False,
                    num_warps=4,enable_fp_fusion=False)
            ctx.save_for_backward(fp,sp,masks)
            return fl,sl,fp,sp

        @staticmethod
        def backward(ctx,dfl,dsl,dfp,dsp):
            fp,sp,masks = ctx.saved_tensors
            rows,branches,_ = fp.shape
            df,ds = torch.empty_like(fp),torch.empty_like(sp)
            with torch.cuda.device(fp.device):
                _categorical_mask_softmax[(triton.cdiv(rows*branches,128)+triton.cdiv(rows,32),)](
                    fp,sp,masks,fp,sp,fp,sp,dfl.contiguous(),dsl.contiguous(),
                    dfp.contiguous(),dsp.contiguous(),df,ds,rows,
                    *sp.stride(),*masks.stride(),branches,True,
                    num_warps=4,enable_fp_fusion=False)
            return df,ds,None

    @triton.jit(do_not_specialize=["ROWS"])
    def _fixed_normalize_forward(X, Mean, Variance, Steps, Out, ROWS,
                                 WIDTH: tl.constexpr, X0: tl.constexpr, X1: tl.constexpr,
                                 FIRST_END: tl.constexpr, SECOND_END: tl.constexpr,
                                 SECOND_SKIP: tl.constexpr, THIRD_SKIP: tl.constexpr,
                                 COMPACT: tl.constexpr, R: tl.constexpr,F: tl.constexpr):
        row = tl.program_id(0)*R + tl.arange(0,R)
        col = tl.program_id(1)*F + tl.arange(0,F)
        valid = (row[:,None]<ROWS)&(col[None,:]<WIDTH)
        # The fixed ranges are three contiguous spans: self/capability,
        # objective through episode progress, and the reserved tail.
        feature = tl.where(col<FIRST_END,col,
                           tl.where(col<SECOND_END,col+SECOND_SKIP,col+THIRD_SKIP))
        xcol = col if COMPACT else feature
        x = tl.load(X+row[:,None]*X0+xcol[None,:]*X1,valid,0.0)
        mean = tl.load(Mean+feature,col<WIDTH,0.0)
        variance = tl.load(Variance+feature,col<WIDTH,1.0)
        steps = tl.load(Steps).to(tl.float32)
        divisor = tl.sqrt(variance/steps)
        value = (x-mean[None,:])/divisor[None,:]
        # Comparisons preserve a NaN rather than replacing it with a bound.
        clamped = tl.where(value<-5.0,-5.0,tl.where(value>5.0,5.0,value))
        tl.store(Out+row[:,None]*WIDTH+col[None,:],clamped,valid)

    @triton.jit(do_not_specialize=["ROWS"])
    def _layernorm_silu_forward(X, W, B, Y, Mean, Rstd, ROWS,
                                WIDTH: tl.constexpr, F: tl.constexpr,
                                R: tl.constexpr, EPS: tl.constexpr):
        rows = tl.program_id(0)*R + tl.arange(0,R)
        cols = tl.arange(0,F)
        valid = (rows[:,None]<ROWS)&(cols[None,:]<WIDTH)
        x = tl.load(X+rows[:,None]*WIDTH+cols[None,:],valid,0.0).to(tl.float32)
        mean = tl.sum(x,1)/WIDTH
        centered = tl.where(cols[None,:]<WIDTH,x-mean[:,None],0.0)
        rstd = tl.rsqrt(tl.sum(centered*centered,1)/WIDTH+EPS)
        n = centered*rstd[:,None]
        w = tl.load(W+cols,cols<WIDTH,0.0)
        b = tl.load(B+cols,cols<WIDTH,0.0)
        z = n*w[None,:]+b[None,:]
        y = z*tl.sigmoid(z)
        tl.store(Y+rows[:,None]*WIDTH+cols[None,:],y,valid)
        tl.store(Mean+rows,mean,rows<ROWS)
        tl.store(Rstd+rows,rstd,rows<ROWS)

    @triton.jit(do_not_specialize=["ROWS"])
    def _layernorm_silu_backward(X,W,B,Mean,Rstd,G,DX,Partial,ROWS,
                                 WIDTH: tl.constexpr,F: tl.constexpr,
                                 R: tl.constexpr,G0:tl.constexpr,G1:tl.constexpr):
        block = tl.program_id(0)
        rows = block*R+tl.arange(0,R)
        cols = tl.arange(0,F)
        valid = (rows[:,None]<ROWS)&(cols[None,:]<WIDTH)
        ix = rows[:,None]*WIDTH+cols[None,:]
        x = tl.load(X+ix,valid,0.0).to(tl.float32)
        mean = tl.load(Mean+rows,rows<ROWS,0.0)
        rstd = tl.load(Rstd+rows,rows<ROWS,0.0)
        n = tl.where(valid,(x-mean[:,None])*rstd[:,None],0.0)
        w = tl.load(W+cols,cols<WIDTH,0.0)
        b = tl.load(B+cols,cols<WIDTH,0.0)
        z = n*w[None,:]+b[None,:]
        sig = tl.sigmoid(z)
        grad = tl.load(G+rows[:,None]*G0+cols[None,:]*G1,valid,0.0)
        dz = tl.where(valid,grad*sig*(1.0+z*(1.0-sig)),0.0)
        dn = dz*w[None,:]
        dx = rstd[:,None]*(dn-tl.sum(dn,1)[:,None]/WIDTH
                           -n*tl.sum(dn*n,1)[:,None]/WIDTH)
        tl.store(DX+ix,dx,valid)
        tl.store(Partial+(block*2)*WIDTH+cols,tl.sum(dz*n,0),cols<WIDTH)
        tl.store(Partial+(block*2+1)*WIDTH+cols,tl.sum(dz,0),cols<WIDTH)

    class _LayerNormSiLU(torch.autograd.Function):
        @staticmethod
        def forward(ctx,values,weight,bias,epsilon):
            rows,width=values.shape
            # Accept the rounded BF16 GEMM result directly, but perform
            # normalization, statistics and activation in FP32.
            out=torch.empty_like(values,dtype=torch.float32)
            mean=values.new_empty((rows,),dtype=torch.float32)
            rstd=values.new_empty((rows,),dtype=torch.float32)
            tile=triton.next_power_of_2(width)
            with torch.cuda.device(values.device):
                _layernorm_silu_forward[(triton.cdiv(rows,8),)](
                    values,weight,bias,out,mean,rstd,rows,width,tile,8,epsilon,
                    num_warps=4,enable_fp_fusion=False)
            ctx.save_for_backward(values,weight,bias,mean,rstd)
            return out

        @staticmethod
        def backward(ctx,grad):
            values,weight,bias,mean,rstd=ctx.saved_tensors
            rows,width=values.shape
            blocks=triton.cdiv(rows,8)
            dx=torch.empty_like(values)
            partial=values.new_empty((blocks,2,width),dtype=torch.float32)
            with torch.cuda.device(values.device):
                _layernorm_silu_backward[(blocks,)](
                    values,weight,bias,mean,rstd,grad,dx,partial,
                    rows,width,triton.next_power_of_2(width),8,*grad.stride(),
                    num_warps=4,enable_fp_fusion=False)
            dw,db=partial.sum(dim=0).unbind(0)
            return dx,dw,db,None

    @triton.jit
    def _inference_projection_fp32(X,W,B,Out,XS:tl.constexpr,WS:tl.constexpr,
                                    K:tl.constexpr,N:tl.constexpr,BK:tl.constexpr,
                                    BN:tl.constexpr,HAS_BIAS:tl.constexpr,
                                    LEAKY:tl.constexpr,SLOPE:tl.constexpr):
        # Vector/matrix rather than a padded matrix/matrix launch for small
        # cohorts. Distribute output tiles over compute units even at one row.
        row = tl.program_id(0)
        n = tl.program_id(1)*BN+tl.arange(0,BN)
        k = tl.arange(0,BK)
        x = tl.load(X+row*XS+k,k<K,0.0)
        w = tl.load(W+n[:,None]*WS+k[None,:],
                    (n[:,None]<N)&(k[None,:]<K),0.0)
        y = tl.sum(w*x[None,:],1)
        if HAS_BIAS:
            y += tl.load(B+n,n<N,0.0)
        if LEAKY:
            y = tl.where(y>0.0,y,y*SLOPE)
        tl.store(Out+row*N+n,y,n<N)

    @triton.jit
    def _inference_small_mlp_fp32(X, W1, B1, W2, B2, Out,
                                 STRIDE: tl.constexpr, K: tl.constexpr,
                                 H: tl.constexpr, BK: tl.constexpr,
                                 BH: tl.constexpr, S1: tl.constexpr,
                                 S2: tl.constexpr):
        # One row per workgroup. Keep both layers and their activations in
        # registers; no hidden tensor or separate BLAS/activation launches.
        row = tl.program_id(0)
        k = tl.arange(0, BK)
        h = tl.arange(0, BH)
        x = tl.load(X + row*STRIDE + k, k<K, 0.0)
        w1 = tl.load(W1 + h[:,None]*K + k[None,:],
                     (h[:,None]<H)&(k[None,:]<K), 0.0)
        b1 = tl.load(B1+h,h<H,0.0)
        hidden = tl.sum(w1*x[None,:],1)+b1
        hidden = tl.where(hidden>0.0,hidden,hidden*S1)
        hidden = tl.where(h<H,hidden,0.0)
        w2 = tl.load(W2 + h[:,None]*H + h[None,:],
                     (h[:,None]<H)&(h[None,:]<H),0.0)
        b2 = tl.load(B2+h,h<H,0.0)
        output = tl.sum(w2*hidden[None,:],1)+b2
        tl.store(Out+row*H+h,tl.where(output>0.0,output,output*S2),h<H)

    @triton.jit(do_not_specialize=["ROWS"])
    def _small_mlp_forward(X, W1, B1, W2, B2, HIDDEN, OUT, ROWS,
                           X_STRIDE: tl.constexpr, K: tl.constexpr, H: tl.constexpr,
                           BK: tl.constexpr, BH: tl.constexpr, M: tl.constexpr,
                           SLOPE1: tl.constexpr, SLOPE2: tl.constexpr,
                           GROUPED: tl.constexpr):
        if GROUPED:
            group = tl.program_id(1)
            X = X + group*ROWS*X_STRIDE
            W1 = W1 + group*H*K
            B1 = B1 + group*H
            W2 = W2 + group*H*H
            B2 = B2 + group*H
            HIDDEN = HIDDEN + group*ROWS*H
            OUT = OUT + group*ROWS*H
        # One row tile executes both matrix operations. The first activation
        # feeds the second matrix operation in registers, rather than a
        # separate global-memory round trip and another GEMM launch.
        r = tl.program_id(0)*M + tl.arange(0, M)
        k = tl.arange(0, BK)
        h = tl.arange(0, BH)
        x = tl.load(X+r[:,None]*X_STRIDE+k[None,:],
                    (r[:,None]<ROWS)&(k[None,:]<K), 0.0).to(tl.bfloat16)
        w1 = tl.load(W1+h[None,:]*K+k[:,None],
                     (k[:,None]<K)&(h[None,:]<H), 0.0).to(tl.bfloat16)
        b1 = tl.load(B1+h, h<H, 0.0).to(tl.bfloat16).to(tl.float32)
        pre = (tl.dot(x,w1)+b1[None,:]).to(tl.bfloat16).to(tl.float32)
        hidden = tl.where(pre>0.0,pre,pre*SLOPE1).to(tl.bfloat16)
        # Needed by weight-gradient GEMM, but never reloaded by forward.
        tl.store(HIDDEN+r[:,None]*H+h[None,:], hidden,
                 (r[:,None]<ROWS)&(h[None,:]<H))
        w2 = tl.load(W2+h[None,:]*H+h[:,None],
                     (h[:,None]<H)&(h[None,:]<H), 0.0).to(tl.bfloat16)
        b2 = tl.load(B2+h, h<H, 0.0).to(tl.bfloat16).to(tl.float32)
        pre2 = (tl.dot(hidden,w2)+b2[None,:]).to(tl.bfloat16).to(tl.float32)
        out = tl.where(pre2>0.0,pre2,pre2*SLOPE2)
        tl.store(OUT+r[:,None]*H+h[None,:], out,
                 (r[:,None]<ROWS)&(h[None,:]<H))

    @triton.jit(do_not_specialize=["ROWS"])
    def _leaky_bf16_gradient(G, Activation, Out, ROWS,
                             WIDTH: tl.constexpr, G0: tl.constexpr, G1: tl.constexpr,
                             SLOPE: tl.constexpr, BLOCK: tl.constexpr):
        i = tl.program_id(0)*BLOCK+tl.arange(0,BLOCK)
        row,col = i//WIDTH,i%WIDTH
        valid = row<ROWS
        g = tl.load(G+row*G0+col*G1,valid,0.0).to(tl.float32)
        a = tl.load(Activation+i,valid,0.0)
        tl.store(Out+i,tl.where(a>0.0,g,g*SLOPE).to(tl.bfloat16),valid)

    @triton.jit(do_not_specialize=["ROWS","G0"])
    def _small_mlp_backward_activations(G,Hidden,Out,W2,D1,D2,W1,DX,ROWS,
                                        G0,G1: tl.constexpr,G2: tl.constexpr,
                                        H: tl.constexpr,BH: tl.constexpr,M: tl.constexpr,
                                        S1: tl.constexpr,S2: tl.constexpr,GROUPED: tl.constexpr,
                                        K:tl.constexpr,BK:tl.constexpr,NEED_DX:tl.constexpr,
                                        NEED_D1:tl.constexpr,NEED_D2:tl.constexpr):
        if GROUPED:
            group = tl.program_id(1)
            G = G+group*G0
            Hidden = Hidden+group*ROWS*H
            Out = Out+group*ROWS*H
            W2 = W2+group*H*H
            D1 = D1+group*ROWS*H
            D2 = D2+group*ROWS*H
            W1 = W1+group*H*K
            DX = DX+group*ROWS*K
        row = tl.program_id(0)*M+tl.arange(0,M)
        h = tl.arange(0,BH)
        valid = (row[:,None]<ROWS)&(h[None,:]<H)
        ix = row[:,None]*H+h[None,:]
        g = tl.load(G+row[:,None]*G1+h[None,:]*G2,valid,0.0).to(tl.float32)
        o = tl.load(Out+ix,valid,0.0)
        d2 = tl.where(o>0.0,g,g*S2).to(tl.bfloat16)
        if NEED_D2:
            tl.store(D2+ix,d2,valid)
        w = tl.load(W2+h[:,None]*H+h[None,:],
                    (h[:,None]<H)&(h[None,:]<H),0.0).to(tl.bfloat16)
        dh = tl.dot(d2,w).to(tl.bfloat16).to(tl.float32)
        hidden = tl.load(Hidden+ix,valid,0.0)
        d1 = tl.where(hidden>0.0,dh,dh*S1).to(tl.bfloat16)
        if NEED_D1:
            tl.store(D1+ix,d1,valid)
        if NEED_DX:
            k = tl.arange(0,BK)
            w1 = tl.load(W1+h[:,None]*K+k[None,:],
                         (h[:,None]<H)&(k[None,:]<K),0.0).to(tl.bfloat16)
            # Keep the input-gradient GEMM in the same row tile. Match
            # native BF16 GEMM rounding before writing the FP32 gradient.
            dx = tl.dot(d1,w1).to(tl.bfloat16).to(tl.float32)
            tl.store(DX+row[:,None]*K+k[None,:],dx,
                     (row[:,None]<ROWS)&(k[None,:]<K))

    def _small_mlp_launch(rows,width,groups=1):
        # Keep at least 128 independent row tiles when practical. Narrow
        # matrix-unit tiles do not need four waves to compute 16 columns.
        if width==16:
            return 16,1
        if width<=32 or rows*groups<4096:
            return 16,2
        return 32,4

    # Group strides depend on the live row count. Do not compile/cache a
    # separate kernel for each shuffled cohort size.
    @triton.jit(do_not_specialize=["ROWS","PARTS","L0","R0"])
    def _small_weight_grad_partials(L,R,Partial,ROWS,PARTS,
                                   L0,L1:tl.constexpr,L2:tl.constexpr,
                                   R0,R1:tl.constexpr,R2:tl.constexpr,
                                   LH:tl.constexpr,RH:tl.constexpr,
                                   CHUNK:tl.constexpr,T:tl.constexpr,K:tl.constexpr,
                                   WITH_BIAS:tl.constexpr,FULL_CHUNKS:tl.constexpr):
        tile = tl.program_id(0)
        split = tl.program_id(1)
        group = tl.program_id(2)
        a = (tile//tl.cdiv(RH,T))*T+tl.arange(0,T)
        b = (tile%tl.cdiv(RH,T))*T+tl.arange(0,T)
        r = split*CHUNK+tl.arange(0,K)
        acc = tl.full((T,T),0.0,tl.float32)
        if WITH_BIAS:
            bias_acc = tl.full((T,),0.0,tl.float32)
        for step in range(CHUNK//K):
            row = r+step*K
            # Exactly divisible reductions have no row tail in any split.
            # Keep column masks and the identical accumulation/rounding.
            if FULL_CHUNKS:
                left_mask = a[:,None]<LH
                right_mask = b[None,:]<RH
            else:
                left_mask = (row[None,:]<ROWS)&(a[:,None]<LH)
                right_mask = (row[:,None]<ROWS)&(b[None,:]<RH)
            left = tl.load(L+group*L0+row[None,:]*L1+a[:,None]*L2,
                           left_mask,0.0).to(tl.bfloat16)
            right = tl.load(R+group*R0+row[:,None]*R1+b[None,:]*R2,
                            right_mask,0.0).to(tl.bfloat16)
            acc = tl.dot(left,right,acc)
            # Each output-row tile already loads the activation gradient.
            # Only its first column tile owns the corresponding bias sum.
            if WITH_BIAS:
                if tile%tl.cdiv(RH,T)==0:
                    bias_acc += tl.sum(left.to(tl.float32),1)
        stride = LH*RH+(LH if WITH_BIAS else 0)
        base = (group*PARTS+split)*stride
        tl.store(Partial+base+a[:,None]*RH+b[None,:],
                 acc,(a[:,None]<LH)&(b[None,:]<RH))
        if WITH_BIAS:
            if tile%tl.cdiv(RH,T)==0:
                tl.store(Partial+base+LH*RH+a,bias_acc,a<LH)

    @triton.jit(do_not_specialize=["PARTS"])
    def _small_weight_grad_reduce(Partial,Out,Bias,PARTS,
                                  SIZE:tl.constexpr,LH:tl.constexpr,
                                  P:tl.constexpr,F:tl.constexpr,WITH_BIAS:tl.constexpr):
        group = tl.program_id(1)
        feature = tl.program_id(0)*F+tl.arange(0,F)
        part = tl.arange(0,P)
        stride = SIZE+(LH if WITH_BIAS else 0)
        x = tl.load(Partial+(group*PARTS+part[:,None])*stride+feature[None,:],
                    (part[:,None]<PARTS)&(feature[None,:]<stride),0.0)
        # Preserve the former BF16 output rounding for both gradients.
        result = tl.sum(x,0).to(tl.bfloat16).to(tl.float32)
        tl.store(Out+group*SIZE+feature,result,feature<SIZE)
        if WITH_BIAS:
            tl.store(Bias+group*LH+feature-SIZE,result,
                     (feature>=SIZE)&(feature<stride))

    @lru_cache(maxsize=8)
    def _wide_weight_gradient_device(device):
        if not torch.version.hip:
            return False
        props = torch.cuda.get_device_properties(device)
        return getattr(props,"gcnArchName","").split(":")[0]=="gfx1201"

    def _small_mlp_parameter_gradients(left,right,need_weight,need_bias,*,tile=None,warps=1):
        if not need_weight:
            return None,left.sum(dim=-2).float() if need_bias else None
        grouped = left.ndim==3
        rows,lh = left.shape[-2:]
        rh = right.shape[-1]
        groups = left.shape[0] if grouped else 1
        if rows<2048 or lh>64 or rh>64:
            right = right.to(torch.bfloat16)
            # Native fallback reduces over the live entity count. Bucket
            # that reduction dimension too, keeping the bias sum exact.
            extra = _gemm_row_padding(rows) if _rocm_learner_gemm(left) else 0
            lhs = torch.nn.functional.pad(left,(0,0,0,extra)) if extra else left
            rhs = torch.nn.functional.pad(right,(0,0,0,extra)) if extra else right
            weight = (torch.bmm(lhs.transpose(1,2),rhs) if grouped else lhs.T@rhs).float()
            return weight,left.sum(dim=-2).float() if need_bias else None
        # Halifax's gfx1201 qualification favors larger tiles for long,
        # wide reductions. Keep the established geometry for short or
        # narrow shapes and for other devices. Explicit tiles are used
        # only by the standalone comparison benchmark.
        if tile is None:
            tile = 16
            if (rows>=32768
                    and (lh==64
                         or (lh==48 and rh==48)
                         or (groups==3 and lh==32 and rh in (24,32))
                         or (rows>=65536 and ((lh==48 and rh==7)
                                              or (lh==32 and rh==32))))
                    and _wide_weight_gradient_device(left.device)):
                tile,warps = 32,4
        # Split the long reduction dimension independently of the tiny
        # output matrix. Keep scratch bounded by roughly 256 output tiles.
        tiles = triton.cdiv(lh,tile)*triton.cdiv(rh,tile)
        target_parts = max(1,triton.cdiv(256,tiles*groups))
        chunk = max(32,triton.next_power_of_2(triton.cdiv(rows,target_parts)))
        parts = triton.cdiv(rows,chunk)
        stride = lh*rh+(lh if need_bias else 0)
        partial = left.new_empty((groups,parts,stride),dtype=torch.float32)
        out = left.new_empty((groups,lh,rh) if grouped else (lh,rh),dtype=torch.float32)
        bias = (left.new_empty((groups,lh) if grouped else (lh,),dtype=torch.float32)
                if need_bias else None)
        ls = left.stride() if grouped else (0,*left.stride())
        rs = right.stride() if grouped else (0,*right.stride())
        with torch.cuda.device(left.device):
            _small_weight_grad_partials[(tiles,parts,groups)](
                left,right,partial,rows,parts,*ls,*rs,lh,rh,chunk,tile,32,need_bias,
                rows%chunk==0,num_warps=warps)
            _small_weight_grad_reduce[(triton.cdiv(stride,16),groups)](
                partial,out,bias if need_bias else out,parts,lh*rh,lh,
                triton.next_power_of_2(parts),16,need_bias,num_warps=4)
        record_kernel_dispatch("bf16_split_weight_gradient",left.device)
        return out,bias

    def _small_mlp_backward_pair(grad,hidden,out,w1,w2,s1,s2,needs):
        grouped = out.ndim==3
        rows,width = out.shape[-2:]
        groups = out.shape[0] if grouped else 1
        k = w1.shape[-1]
        need_dx = needs[0]
        need_d1 = needs[1] or needs[2]
        need_d2 = needs[3] or needs[4]
        d1 = hidden.new_empty(hidden.shape) if need_d1 else None
        d2 = hidden.new_empty(hidden.shape) if need_d2 else None
        dx = out.new_empty((*out.shape[:-1],k)) if need_dx else None
        strides = grad.stride() if grouped else (0,*grad.stride())
        tile,warps = _small_mlp_launch(rows,width,groups)
        with torch.cuda.device(out.device):
            _small_mlp_backward_activations[(triton.cdiv(rows,tile),groups)](
                grad,hidden,out,w2,d1 if need_d1 else hidden,
                d2 if need_d2 else hidden,w1,dx if need_dx else out,rows,*strides,width,
                triton.next_power_of_2(width),tile,s1,s2,grouped,k,
                max(16,triton.next_power_of_2(k)),need_dx,need_d1,need_d2,
                num_warps=warps,enable_fp_fusion=False)
        return d1,d2,dx

    def _small_mlp_activation_gradient(grad, activation, slope):
        rows,width = activation.shape
        result = activation.new_empty(activation.shape,dtype=torch.bfloat16)
        with torch.cuda.device(activation.device):
            _leaky_bf16_gradient[(triton.cdiv(rows*width,256),)](
                grad,activation,result,rows,width,*grad.stride(),slope,256,
                num_warps=4)
        return result

    class _SmallMLP(torch.autograd.Function):
        @staticmethod
        def forward(ctx, values, w1, b1, w2, b2, slope1, slope2):
            rows, width = values.shape
            hidden_width = w1.shape[0]
            hidden = values.new_empty((rows,hidden_width), dtype=torch.bfloat16)
            out = values.new_empty((rows,hidden_width))
            tile,warps = _small_mlp_launch(rows,hidden_width)
            with torch.cuda.device(values.device):
                _small_mlp_forward[(triton.cdiv(rows,tile),)](
                    values,w1,b1,w2,b2,hidden,out,rows,values.stride(0),width,hidden_width,
                    max(16,triton.next_power_of_2(width)),
                    triton.next_power_of_2(hidden_width),tile,slope1,slope2,False,num_warps=warps)
            ctx.save_for_backward(values,w1,w2,hidden,out)
            ctx.slopes = slope1,slope2
            return out

        @staticmethod
        def backward(ctx, grad):
            values,w1,w2,hidden,out = ctx.saved_tensors
            s1,s2 = ctx.slopes
            needs = ctx.needs_input_grad
            # Split large narrow weight reductions across independent tiles;
            # smaller reductions retain native GEMMs. No atomic accumulation.
            # Round the activation/linear gradients at the same boundaries
            # as a BF16 autocast MLP, returning FP32 master-weight gradients.
            if any(needs[:3]):
                d1,d2,dx = _small_mlp_backward_pair(grad,hidden,out,w1,w2,s1,s2,needs)
            else:
                d1 = dx = None
                d2 = _small_mlp_activation_gradient(grad,out,s2)
            dw2,db2 = _small_mlp_parameter_gradients(d2,hidden,needs[3],needs[4])
            dw1,db1 = _small_mlp_parameter_gradients(d1,values,needs[1],needs[2])
            return dx,dw1,db1,dw2,db2,None,None

    class _GroupedSmallMLP(torch.autograd.Function):
        """Independent fixed encoders: one grid, batched backward GEMMs."""
        @staticmethod
        def forward(ctx, values, w1, b1, w2, b2):
            groups, rows, width = values.shape
            hidden_width = w1.shape[1]
            hidden = values.new_empty((groups,rows,hidden_width),dtype=torch.bfloat16)
            out = values.new_empty((groups,rows,hidden_width))
            tile,warps = _small_mlp_launch(rows,hidden_width,groups)
            with torch.cuda.device(values.device):
                _small_mlp_forward[(triton.cdiv(rows,tile),groups)](
                    values,w1,b1,w2,b2,hidden,out,rows,width,width,hidden_width,
                    max(16,triton.next_power_of_2(width)),
                    triton.next_power_of_2(hidden_width),tile,0.01,0.01,True,num_warps=warps)
            ctx.save_for_backward(values,w1,w2,hidden,out)
            return out

        @staticmethod
        def backward(ctx, grad):
            values,w1,w2,hidden,out = ctx.saved_tensors
            groups,rows,width = out.shape
            needs = ctx.needs_input_grad
            def activation_gradient(g, a):
                return _small_mlp_activation_gradient(
                    g.reshape(groups*rows,width),a.reshape(groups*rows,width),0.01
                ).reshape(groups,rows,width)
            if any(needs[:3]):
                d1,d2,dx = _small_mlp_backward_pair(grad,hidden,out,w1,w2,0.01,0.01,needs)
            else:
                d1 = dx = None
                d2 = activation_gradient(grad,out)
            dw2,db2 = _small_mlp_parameter_gradients(d2,hidden,needs[3],needs[4])
            dw1,db1 = _small_mlp_parameter_gradients(d1,values,needs[1],needs[2])
            return dx,dw1,db1,dw2,db2

    @triton.jit
    def _singleton_inference_pool(X, Offsets, Out, WIDTH: tl.constexpr,
                                  F: tl.constexpr):
        row = tl.program_id(0)
        start = tl.load(Offsets + row)
        end = tl.load(Offsets + row + 1)
        f = tl.arange(0, F)
        value = tl.load(X + start * WIDTH + f, (end > start) & (f < WIDTH), 0.0)
        tl.store(Out + row * WIDTH + f, value, f < WIDTH)

    @triton.jit
    def _packed_attention_forward_tile(
        X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,
        WIDTH:tl.constexpr,ATTENTION:tl.constexpr,Q_STRIDE:tl.constexpr,
        INV_SCALE:tl.constexpr,S:tl.constexpr,F:tl.constexpr,A:tl.constexpr):
        i = start + tl.arange(0, S)
        a = tl.arange(0, A)
        f = tl.arange(0, F)
        valid = i < end
        q = tl.load(Q + row * Q_STRIDE + a, a < ATTENTION, other=0.0)
        k = tl.load(K + i[:, None] * ATTENTION + a[None, :],
                    valid[:, None] & (a[None, :] < ATTENTION), other=0.0)
        presence = tl.load(Presence + i, valid, other=0.0)
        presence = tl.minimum(tl.maximum(presence, 0.0), 1.0)
        logits = tl.sum(k * q[None, :], 1) * INV_SCALE
        logits = tl.where(valid, logits + (1.0 - presence) * -10000.0,
                          -float("inf"))
        maximum = tl.max(logits, 0)
        maximum = tl.where(end > start, maximum, 0.0)
        e = tl.where(valid, tl.exp(logits - maximum) * presence, 0.0)
        denominator = tl.sum(e, 0)
        d = tl.maximum(denominator, 1.0e-6)
        x = tl.load(X + i[:, None] * WIDTH + f[None, :],
                    valid[:, None] & (f[None, :] < WIDTH), other=0.0)
        # Match the reference: reduce the numerator before normalizing.
        result = tl.sum(x * e[:, None], 0) / d
        tl.store(Out + row * WIDTH + f, result, f < WIDTH)
        tl.store(Weights + i, e / d, valid)
        tl.store(Unclamped + row, (denominator >= 1.0e-6).to(tl.float32))

    @triton.jit
    def _packed_attention_forward(
        X, Q, K, Presence, Offsets, Out, Weights, Unclamped,
        WIDTH: tl.constexpr, ATTENTION: tl.constexpr, Q_STRIDE: tl.constexpr,
        INV_SCALE: tl.constexpr, S: tl.constexpr, F: tl.constexpr, A: tl.constexpr,
    ):
        row = tl.program_id(0)
        start = tl.load(Offsets + row)
        end = tl.load(Offsets + row + 1)
        if end == start:
            f = tl.arange(0,F)
            tl.store(Out+row*WIDTH+f,0.0,f<WIDTH)
            tl.store(Unclamped+row,0.0)
        else:
            if S > 1 and end-start <= 1:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,1,F,A)
            elif S > 2 and end-start <= 2:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,2,F,A)
            elif S > 4 and end-start <= 4:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,4,F,A)
            elif S > 8 and end-start <= 8:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,8,F,A)
            elif S > 16 and end-start <= 16:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,16,F,A)
            elif S > 32 and end-start <= 32:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,32,F,A)
            else:
                _packed_attention_forward_tile(X,Q,K,Presence,Out,Weights,Unclamped,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,S,F,A)

    @triton.jit
    def _packed_attention_backward_tile(
        X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,
        WIDTH:tl.constexpr,ATTENTION:tl.constexpr,Q_STRIDE:tl.constexpr,
        INV_SCALE:tl.constexpr,S:tl.constexpr,F:tl.constexpr,A:tl.constexpr):
        i = start + tl.arange(0, S)
        f = tl.arange(0, F)
        a = tl.arange(0, A)
        valid = i < end
        feature = f < WIDTH
        # A single fully normalized member has output X, independently
        # of its attention score. Its query/key derivatives are exactly
        # zero, but still materialize them so optimizer participation
        # remains unchanged. Fractional/clamped rows keep the full path.
        single = False
        if S == 1:
            single = ((tl.load(Weights + start) == 1.0) &
                      (tl.load(Unclamped + row) == 1.0))
        if single:
            g = tl.load(Grad + row * WIDTH + f, feature, other=0.0)
            tl.store(DX + start * WIDTH + f, g, feature)
            tl.store(DQ + row * ATTENTION + a, 0.0, a < ATTENTION)
            tl.store(DK + start * ATTENTION + a, 0.0, a < ATTENTION)
        else:
            x = tl.load(X + i[:, None] * WIDTH + f[None, :],
                        valid[:, None] & feature[None, :], other=0.0)
            g = tl.load(Grad + row * WIDTH + f, feature, other=0.0)
            out = tl.load(Out + row * WIDTH + f, feature, other=0.0)
            unclamped = tl.load(Unclamped + row)
            w = tl.load(Weights + i, valid, other=0.0)
            # The maximum is detached; the denominator contributes a gradient
            # only when its clamp is inactive.
            correction = tl.sum(g * out, 0) * unclamped
            ds = w * (tl.sum(x * g[None, :], 1) - correction) * INV_SCALE
            ds = tl.where(valid, ds, 0.0)
            tl.store(DX + i[:, None] * WIDTH + f[None, :],
                     w[:, None] * g[None, :], valid[:, None] & feature[None, :])
            q = tl.load(Q + row * Q_STRIDE + a, a < ATTENTION, other=0.0)
            k = tl.load(K + i[:, None] * ATTENTION + a[None, :],
                        valid[:, None] & (a[None, :] < ATTENTION), other=0.0)
            tl.store(DQ + row * ATTENTION + a,
                     tl.sum(k * ds[:, None], 0), a < ATTENTION)
            tl.store(DK + i[:, None] * ATTENTION + a[None, :],
                     q[None, :] * ds[:, None], valid[:, None] & (a[None, :] < ATTENTION))

    @triton.jit(do_not_specialize=["CAPACITY","ROWS"])
    def _packed_attention_backward(
        X, Q, K, Offsets, Out, Weights, Unclamped, Grad, DX, DQ, DK,
        WIDTH: tl.constexpr, ATTENTION: tl.constexpr, Q_STRIDE: tl.constexpr,
        INV_SCALE: tl.constexpr, S: tl.constexpr, F: tl.constexpr, A: tl.constexpr,
        CAPACITY, ROWS, PAD_GROUPS: tl.constexpr,
    ):
        row = tl.program_id(0)
        rows = ROWS
        if PAD_GROUPS == 0 or row < rows:
            start = tl.load(Offsets + row)
            end = tl.load(Offsets + row + 1)
            if end == start:
                a = tl.arange(0,A)
                tl.store(DQ+row*ATTENTION+a,0.0,a<ATTENTION)
            else:
                if S > 1 and end-start <= 1:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,1,F,A)
                elif S > 2 and end-start <= 2:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,2,F,A)
                elif S > 4 and end-start <= 4:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,4,F,A)
                elif S > 8 and end-start <= 8:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,8,F,A)
                elif S > 16 and end-start <= 16:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,16,F,A)
                elif S > 32 and end-start <= 32:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,32,F,A)
                else:
                    _packed_attention_backward_tile(X,Q,K,Out,Weights,Unclamped,Grad,DX,DQ,DK,row,start,end,WIDTH,ATTENTION,Q_STRIDE,INV_SCALE,S,F,A)
        else:
            # CSR offsets exclude the finite graph sentinels. Their key and
            # entity gradients must be zero, not uninitialized. A handful
            # of extra programs clear only the trailing padding, avoiding
            # a full-buffer zero-fill and another kernel launch.
            first = tl.load(Offsets + rows)
            i = first + (row - rows) * 16 + tl.arange(0, 16)
            f = tl.arange(0, F)
            a = tl.arange(0, A)
            tl.store(DX + i[:, None] * WIDTH + f[None, :], 0.0,
                     (i[:, None] < CAPACITY) & (f[None, :] < WIDTH))
            tl.store(DK + i[:, None] * ATTENTION + a[None, :], 0.0,
                     (i[:, None] < CAPACITY) & (a[None, :] < ATTENTION))

    @triton.jit
    def _paired_attention_forward(
        X0,Q0,K0,P0,O0,Y0,W0,C0,X1,Q1,K1,P1,O1,Y1,W1,C1,
        WIDTH:tl.constexpr,ATT:tl.constexpr,QS0:tl.constexpr,QS1:tl.constexpr,
        SCALE:tl.constexpr,S0:tl.constexpr,S1:tl.constexpr,F:tl.constexpr,A:tl.constexpr):
        if tl.program_id(1)==0:
            _packed_attention_forward(X0,Q0,K0,P0,O0,Y0,W0,C0,WIDTH,ATT,QS0,SCALE,S0,F,A)
        else:
            _packed_attention_forward(X1,Q1,K1,P1,O1,Y1,W1,C1,WIDTH,ATT,QS1,SCALE,S1,F,A)

    @triton.jit(do_not_specialize=["CAP0","CAP1","ROWS"])
    def _paired_attention_backward(
        X0,Q0,K0,O0,Y0,W0,C0,G0,DX0,DQ0,DK0,
        X1,Q1,K1,O1,Y1,W1,C1,G1,DX1,DQ1,DK1,
        CAP0,CAP1,ROWS,WIDTH:tl.constexpr,ATT:tl.constexpr,
        QS0:tl.constexpr,QS1:tl.constexpr,SCALE:tl.constexpr,
        S0:tl.constexpr,S1:tl.constexpr,F:tl.constexpr,A:tl.constexpr,
        PAD0:tl.constexpr,PAD1:tl.constexpr):
        if tl.program_id(1)==0:
            if tl.program_id(0)<ROWS+PAD0:
                _packed_attention_backward(X0,Q0,K0,O0,Y0,W0,C0,G0,DX0,DQ0,DK0,
                    WIDTH,ATT,QS0,SCALE,S0,F,A,CAP0,ROWS,PAD0)
        else:
            if tl.program_id(0)<ROWS+PAD1:
                _packed_attention_backward(X1,Q1,K1,O1,Y1,W1,C1,G1,DX1,DQ1,DK1,
                    WIDTH,ATT,QS1,SCALE,S1,F,A,CAP1,ROWS,PAD1)

    @triton.jit
    def _fixed_pool_forward(X, Scores, Presence, Out, Prob, Weight, Unclamped,Q,K,
                            WIDTH: tl.constexpr, SLOTS: tl.constexpr,
                            P0: tl.constexpr, P1: tl.constexpr,
                            S: tl.constexpr, F: tl.constexpr,
                            ATTENTION: tl.constexpr,A: tl.constexpr,Q0: tl.constexpr,
                            INV_SCALE: tl.constexpr):
        row = tl.program_id(0)
        i = tl.arange(0, S)
        f = tl.arange(0, F)
        valid = i < SLOTS
        m = tl.load(Presence + row*P0 + i*P1, valid, 0.0)
        m = tl.minimum(tl.maximum(m, 0.0), 1.0)
        if ATTENTION:
            a = tl.arange(0,A)
            q = tl.load(Q+row*Q0+a,a<ATTENTION,0.0)
            k = tl.load(K+(row*SLOTS+i[:,None])*ATTENTION+a[None,:],
                        valid[:,None]&(a[None,:]<ATTENTION),0.0)
            score = tl.sum(k*q[None,:],1)*INV_SCALE
        else:
            score = tl.load(Scores + row*SLOTS + i, valid, 0.0)
        logit = tl.where(valid, score+(1.0-m)*-10000.0, -float("inf"))
        e = tl.exp(logit-tl.max(logit, 0))
        p = e/tl.sum(e, 0)
        mass = tl.sum(p*m, 0)
        weight = p*m/tl.maximum(mass, 1.0e-6)
        x = tl.load(X + (row*SLOTS+i[:, None])*WIDTH + f[None, :],
                    valid[:, None] & (f[None, :]<WIDTH), 0.0)
        out = tl.sum(x*weight[:, None], 0)
        tl.store(Out+row*WIDTH+f, out, f<WIDTH)
        tl.store(Prob+row*SLOTS+i, p, valid)
        tl.store(Weight+row*SLOTS+i, weight, valid)
        tl.store(Unclamped+row, (mass>=1.0e-6).to(tl.float32))

    @triton.jit
    def _fixed_pool_backward(X, Out, Prob, Weight, Unclamped, Grad, DX, DS,Q,K,DQ,DK,
                             WIDTH: tl.constexpr, SLOTS: tl.constexpr,
                             S: tl.constexpr, F: tl.constexpr,
                             ATTENTION: tl.constexpr,A: tl.constexpr,Q0: tl.constexpr,
                             INV_SCALE: tl.constexpr):
        row = tl.program_id(0)
        i = tl.arange(0, S)
        f = tl.arange(0, F)
        valid = i<SLOTS
        feature = f<WIDTH
        x = tl.load(X+(row*SLOTS+i[:, None])*WIDTH+f[None, :],
                    valid[:, None] & feature[None, :], 0.0)
        g = tl.load(Grad+row*WIDTH+f, feature, 0.0)
        out = tl.load(Out+row*WIDTH+f, feature, 0.0)
        p = tl.load(Prob+row*SLOTS+i, valid, 0.0)
        w = tl.load(Weight+row*SLOTS+i, valid, 0.0)
        c = tl.load(Unclamped+row)
        correction = tl.sum(out*g, 0)
        # Differentiate both the softmax and its post-mask normalization.
        # When the denominator clamp is active, the softmax correction
        # remains; simply using a normalized-weight derivative is wrong.
        ds = w*(tl.sum(x*g[None, :], 1)-c*correction)-p*(1.0-c)*correction
        tl.store(DX+(row*SLOTS+i[:, None])*WIDTH+f[None, :],
                 w[:, None]*g[None, :], valid[:, None] & feature[None, :])
        if ATTENTION:
            a = tl.arange(0,A)
            q = tl.load(Q+row*Q0+a,a<ATTENTION,0.0)
            k = tl.load(K+(row*SLOTS+i[:,None])*ATTENTION+a[None,:],
                        valid[:,None]&(a[None,:]<ATTENTION),0.0)
            ds = tl.where(valid,ds*INV_SCALE,0.0)
            tl.store(DQ+row*ATTENTION+a,tl.sum(k*ds[:,None],0),a<ATTENTION)
            tl.store(DK+(row*SLOTS+i[:,None])*ATTENTION+a[None,:],
                     q[None,:]*ds[:,None],valid[:,None]&(a[None,:]<ATTENTION))
        else:
            tl.store(DS+row*SLOTS+i, ds, valid)

    class _FusedFixedPool(torch.autograd.Function):
        @staticmethod
        def forward(ctx, entities, scores, presence):
            rows, slots, width = entities.shape
            out = entities.new_empty((rows, width))
            prob = scores.new_empty(scores.shape)
            weight = scores.new_empty(scores.shape)
            unclamped = scores.new_empty((rows,))
            s, f = triton.next_power_of_2(slots), triton.next_power_of_2(width)
            with torch.cuda.device(entities.device):
                _fixed_pool_forward[(rows,)](
                    entities, scores, presence, out, prob, weight, unclamped,scores,scores,
                    width, slots, *presence.stride(), s, f,0,1,0,1.0,num_warps=4)
            ctx.save_for_backward(entities, out, prob, weight, unclamped)
            ctx.tile = s, f
            return out

        @staticmethod
        def backward(ctx, grad):
            entities, out, prob, weight, unclamped = ctx.saved_tensors
            rows, slots, width = entities.shape
            dx, ds = torch.empty_like(entities), torch.empty_like(prob)
            with torch.cuda.device(entities.device):
                _fixed_pool_backward[(rows,)](
                    entities, out, prob, weight, unclamped, grad.contiguous(),
                    dx, ds,ds,ds,ds,ds,width, slots, *ctx.tile,0,1,0,1.0,num_warps=4)
            return dx, ds, None

    class _FusedDenseAttention(torch.autograd.Function):
        @staticmethod
        def forward(ctx,entities,q,k,presence,inv_scale):
            rows,slots,width = entities.shape
            attention = q.shape[1]
            out = entities.new_empty((rows,width))
            prob,weight = entities.new_empty((rows,slots)),entities.new_empty((rows,slots))
            unclamped = entities.new_empty((rows,))
            tile = tuple(triton.next_power_of_2(n) for n in (slots,width,attention))
            s,f,a = tile
            with torch.cuda.device(entities.device):
                _fixed_pool_forward[(rows,)](
                    entities,prob,presence,out,prob,weight,unclamped,q,k,
                    width,slots,*presence.stride(),s,f,attention,a,q.stride(0),inv_scale,
                    num_warps=4,enable_fp_fusion=False)
            ctx.save_for_backward(entities,q,k,out,prob,weight,unclamped)
            ctx.tile = tile
            ctx.inv_scale = inv_scale
            return out

        @staticmethod
        def backward(ctx,grad):
            entities,q,k,out,prob,weight,unclamped = ctx.saved_tensors
            rows,slots,width = entities.shape
            dx,dq,dk = torch.empty_like(entities),q.new_empty(q.shape),torch.empty_like(k)
            s,f,a = ctx.tile
            with torch.cuda.device(entities.device):
                _fixed_pool_backward[(rows,)](
                    entities,out,prob,weight,unclamped,grad.contiguous(),dx,prob,q,k,dq,dk,
                    width,slots,s,f,q.shape[1],a,q.stride(0),ctx.inv_scale,
                    num_warps=4,enable_fp_fusion=False)
            return dx,dq,dk,None,None

    class _FusedPackedAttention(torch.autograd.Function):
        @staticmethod
        def forward(ctx, entities, q, k, presence, offsets, max_count, inv_scale, padding_bound):
            batch_size, attention = q.shape
            width = entities.shape[1]
            out = entities.new_empty((batch_size, width))
            weights = entities.new_empty((entities.shape[0],))
            unclamped = entities.new_empty((batch_size,))
            s = triton.next_power_of_2(max_count)
            f = triton.next_power_of_2(width)
            a = triton.next_power_of_2(attention)
            with torch.cuda.device(entities.device):
                _packed_attention_forward[(batch_size,)](
                    entities, q, k, presence, offsets, out, weights, unclamped,
                    width, attention, q.stride(0), inv_scale, s, f, a, num_warps=4,
                )
            ctx.save_for_backward(entities, q, k, offsets, out, weights, unclamped)
            ctx.tile = (s, f, a, inv_scale, triton.cdiv(padding_bound, 16))
            return out

        @staticmethod
        def backward(ctx, grad):
            entities, q, k, offsets, out, weights, unclamped = ctx.saved_tensors
            dx = torch.empty_like(entities)
            # The gradient is dense even when q is a column slice of a
            # wider combined projection. Autograd maps it back to the view.
            dq = torch.empty_like(q, memory_format=torch.contiguous_format)
            dk = torch.empty_like(k)
            s, f, a, inv_scale, pad_groups = ctx.tile
            with torch.cuda.device(entities.device):
                _packed_attention_backward[(out.shape[0] + pad_groups,)](
                    entities, q, k, offsets, out, weights, unclamped,
                    grad.contiguous(), dx, dq, dk,
                    entities.shape[1], q.shape[1], q.stride(0), inv_scale, s, f, a,
                    entities.shape[0], out.shape[0], pad_groups, num_warps=4,
                )
            return dx, dq, dk, None, None, None, None, None

    class _PairedPackedAttention(torch.autograd.Function):
        """Independent CSR families on one grid, with no entity packing copies."""
        @staticmethod
        def forward(ctx,x0,q0,k0,p0,o0,x1,q1,k1,p1,o1,s0,s1,scale,pad0,pad1):
            rows,attention = q0.shape
            width = x0.shape[1]
            y0,y1 = x0.new_empty((rows,width)),x1.new_empty((rows,width))
            w0,w1 = x0.new_empty((x0.shape[0],)),x1.new_empty((x1.shape[0],))
            c0,c1 = x0.new_empty((rows,)),x1.new_empty((rows,))
            s0,s1,f,a = (triton.next_power_of_2(n) for n in (s0,s1,width,attention))
            with torch.cuda.device(x0.device):
                _paired_attention_forward[(rows,2)](
                    x0,q0,k0,p0,o0,y0,w0,c0,x1,q1,k1,p1,o1,y1,w1,c1,
                    width,attention,q0.stride(0),q1.stride(0),scale,s0,s1,f,a,num_warps=4)
            ctx.save_for_backward(x0,q0,k0,o0,y0,w0,c0,x1,q1,k1,o1,y1,w1,c1)
            ctx.tile = s0,s1,f,a,scale,triton.cdiv(pad0,16),triton.cdiv(pad1,16)
            return y0,y1

        @staticmethod
        def backward(ctx,g0,g1):
            x0,q0,k0,o0,y0,w0,c0,x1,q1,k1,o1,y1,w1,c1 = ctx.saved_tensors
            dx0,dq0,dk0 = torch.empty_like(x0),q0.new_empty(q0.shape),torch.empty_like(k0)
            dx1,dq1,dk1 = torch.empty_like(x1),q1.new_empty(q1.shape),torch.empty_like(k1)
            s0,s1,f,a,scale,pad0,pad1 = ctx.tile
            rows,attention = q0.shape
            with torch.cuda.device(x0.device):
                _paired_attention_backward[(rows+max(pad0,pad1),2)](
                    x0,q0,k0,o0,y0,w0,c0,g0.contiguous(),dx0,dq0,dk0,
                    x1,q1,k1,o1,y1,w1,c1,g1.contiguous(),dx1,dq1,dk1,
                    x0.shape[0],x1.shape[0],rows,x0.shape[1],attention,
                    q0.stride(0),q1.stride(0),scale,s0,s1,f,a,pad0,pad1,num_warps=4)
            return dx0,dq0,dk0,None,None,dx1,dq1,dk1,None,None,None,None,None,None,None


def _packed_training_slots(
    name: str,
    batch_size: int,
    slot_count: int,
    observation,
):
    if torch.onnx.is_in_onnx_export():
        return None, False, None
    device = observation.device
    plan = _training_packed_entity_plan(observation)
    if not isinstance(plan, Mapping):
        return None, False, None
    scoped = plan.get(_TRAINING_PACKED_ENTITY_SCOPE.get())
    if isinstance(scoped, Mapping):
        plan = scoped
    entry = plan.get(name)
    if not isinstance(entry, Mapping):
        return None, False, None
    if int(entry.get("batch_size", -1)) != int(batch_size):
        return None, False, None
    if int(entry.get("slot_count", -1)) != int(slot_count):
        return None, False, None
    active = entry.get("active")
    if not isinstance(active, torch.Tensor):
        return None, False, None
    if active.device != device:
        active = active.to(device=device, non_blocking=True)
    segments = None
    if device.type == "cuda" and (_PACKED_ATTENTION_TRITON or _gpu_inference_plan_active()):
        metadata = entry.get("attention_segments")
        if metadata is not None:
            offsets, max_count = metadata
            segments = (offsets.to(device=device, non_blocking=True), max_count,
                        int(entry.get("attention_padding", 0)))
    return active.to(dtype=torch.long), bool(entry.get("single_occupied", False)), segments


def _slot_limit(name: str, full_count: int) -> int:
    limits = _TRAINING_SLOT_LIMITS.get()
    if not limits or torch.onnx.is_in_onnx_export():
        return full_count
    value = limits.get(name)
    if not isinstance(value, int):
        return full_count
    return max(1, min(full_count, value))


def _learner_self_weapon_limit(reference):
    # Keep the same precision/MLP eligibility thresholds for live rows.
    # No observation metadata is inferred from GPU values or export inputs.
    if (reference.device.type=="cuda" and reference.dtype==torch.float32
            and torch.is_grad_enabled() and reference.shape[0]>=256
            and not torch.onnx.is_in_onnx_export()):
        binding = _TRAINING_PACKED_ENTITY_PLAN.get()
        if binding is not None:
            plan,owner = binding
            if (isinstance(plan,Mapping) and owner is not None
                    and not owner.requires_grad and owner.shape==(reference.shape[0],1)
                    and "features" in plan.get("full",{})):
                return _slot_limit("self_weapons",BEES_WEAPON_SLOTS)
    return BEES_WEAPON_SLOTS


def _cpu_inference_plan_active():
    binding = _TRAINING_PACKED_ENTITY_PLAN.get()
    return bool(binding is not None and isinstance(binding[0], Mapping)
                and binding[0].get("cpu_inference", False))


def _gpu_inference_plan_active():
    binding = _TRAINING_PACKED_ENTITY_PLAN.get()
    return bool(binding is not None and isinstance(binding[0], Mapping)
                and binding[0].get("gpu_inference", False))


_INFERENCE_ENTITY_FAMILIES = (
    ("parent", PARENT_START, 1, PARENT_SIZE),
    ("allies", ALLY_START, ALLY_COUNT, ALLY_SIZE),
    ("enemies", ENEMY_START, ENEMY_COUNT, ENEMY_SIZE),
    ("mining", MINING_START, MINING_COUNT, MINING_SIZE),
    ("map_objects", MAP_OBJECT_START, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE),
    ("collisions", COLLISION_START, COLLISION_COUNT, COLLISION_SIZE),
)


def _inference_scratch(scratch,key,shape,dtype):
    import numpy as np
    if scratch is None:
        return np.empty(shape,dtype=dtype)
    storage=scratch.get(key)
    if (storage is None or len(storage)<shape[0] or storage.shape[1:]!=shape[1:]
            or storage.dtype!=dtype):
        capacity=1 << max(0,(shape[0]-1).bit_length()) if shape[0] else 1
        storage=np.empty((capacity,*shape[1:]),dtype=dtype)
        scratch[key]=storage
    return storage[:shape[0]]


def _inference_concat(parts,scratch=None,key=None):
    import numpy as np
    if len(parts)==1:
        return parts[0]
    if scratch is None:
        return np.concatenate(parts,axis=0)
    # DecisionSteps metadata may be ordinary lists (including group IDs
    # and rewards). Preserve the same coercion as np.concatenate without
    # scratch storage; ndarray inputs remain zero-copy.
    parts=tuple(np.asarray(part) for part in parts)
    dtype=np.result_type(*(part.dtype for part in parts))
    out=_inference_scratch(scratch,key,(sum(map(len,parts)),*parts[0].shape[1:]),dtype)
    return np.concatenate(parts,axis=0,out=out)


class CompactInferenceObservations:
    """Lossless CPU wire rows; graph packing consumes them without densifying.

    Preserve nonzero bits even in inactive slots (including signed zero and
    nonfinite values), so any vendor fallback can reconstruct the exact ABI.
    """
    def __init__(self,count,fixed,self_weapons,faction,families):
        self.count=count
        self.fixed=fixed
        self.self_weapons=self_weapons
        self.faction=faction
        self.families=families

    @property
    def nbytes(self):
        return (self.fixed.nbytes+self.self_weapons.nbytes+self.faction.nbytes+
                sum(indices.nbytes+rows.nbytes for indices,rows in self.families.values()))

    @classmethod
    def pack_native(cls,parts):
        from bees_native_observation_pack import pack_parts
        result=pack_parts(parts,width=BEES_OBSERVATION_SIZE,
            families=_INFERENCE_ENTITY_FAMILIES,ranges=_NORMALIZED_FIXED_RANGES,
            weapon_start=SELF_WEAPON_START,weapon_slots=BEES_WEAPON_SLOTS,
            weapon_width=SELF_WEAPON_SIZE,faction_start=FACTION_INDEX)
        return None if result is None else cls(*result)

    @classmethod
    def pack(cls,values):
        native=cls.pack_native((values,))
        if native is not None:
            return native
        return cls.pack_numpy(values)

    @classmethod
    def pack_numpy(cls,values):
        import numpy as np
        if (not isinstance(values,np.ndarray) or values.dtype!=np.float32
                or values.ndim!=2 or values.shape[1]!=BEES_OBSERVATION_SIZE or not len(values)):
            return None
        count=len(values)
        families={}
        for name,start,slots,width in _INFERENCE_ENTITY_FAMILIES:
            family=values[:,start:start+slots*width].reshape(count,slots,width)
            bits=family.view(np.uint32)
            present=np.bitwise_or.reduce(bits,axis=2)!=0
            rows,columns=np.nonzero(present)
            indices=(rows*slots+columns).astype(np.int32,copy=False)
            families[name]=(indices,family[rows,columns])
        return cls(count,np.concatenate([values[:,start:start+size]
                                         for start,size in _NORMALIZED_FIXED_RANGES],axis=1),
                   np.ascontiguousarray(values[:,SELF_WEAPON_START:
                       SELF_WEAPON_START+BEES_WEAPON_SLOTS*SELF_WEAPON_SIZE]).reshape(
                           count,BEES_WEAPON_SLOTS,SELF_WEAPON_SIZE),
                   np.ascontiguousarray(values[:,FACTION_INDEX:FACTION_INDEX+1]),families)

    @classmethod
    def merge(cls,parts,*,scratch=None):
        if len(parts)==1:
            return parts[0]
        import numpy as np
        families={}
        for name,_,slots,_ in _INFERENCE_ENTITY_FAMILIES:
            sources=[part.families[name] for part in parts]
            # Offset each sparse index directly into its final merged
            # allocation instead of materializing one shifted array per
            # collector and then concatenating them.
            indices=_inference_scratch(scratch,(name,"indices"),
                (sum(len(local) for local,_ in sources),),np.dtype(np.int32))
            offset=cursor=0
            for part,(local,_) in zip(parts,sources):
                end=cursor+len(local)
                np.add(local,offset*slots,out=indices[cursor:end])
                cursor=end
                offset+=part.count
            families[name]=(indices,_inference_concat([values for _,values in sources],
                                                     scratch,(name,"rows")))
        return cls(sum(p.count for p in parts),_inference_concat([p.fixed for p in parts],scratch,"fixed"),
                   _inference_concat([p.self_weapons for p in parts],scratch,"self_weapons"),
                   _inference_concat([p.faction for p in parts],scratch,"faction"),families)

    def dense(self):
        import numpy as np
        values=np.zeros((self.count,BEES_OBSERVATION_SIZE),dtype=np.float32)
        cursor=0
        for start,size in _NORMALIZED_FIXED_RANGES:
            values[:,start:start+size]=self.fixed[:,cursor:cursor+size]
            cursor+=size
        values[:,SELF_WEAPON_START:SELF_WEAPON_START+BEES_WEAPON_SLOTS*SELF_WEAPON_SIZE]=(
            self.self_weapons.reshape(self.count,-1))
        values[:,FACTION_INDEX:FACTION_INDEX+1]=self.faction
        for name,start,slots,width in _INFERENCE_ENTITY_FAMILIES:
            indices,rows=self.families[name]
            values[:,start:start+slots*width].reshape(self.count,slots,width)[
                indices//slots,indices%slots]=rows
        return values


class CompactLocalDecisions:
    """The exact DecisionSteps contract with separately packed observation rows."""
    def __init__(self,observations,reward,agent_id,action_mask,group_id,group_reward):
        self.observations=observations
        self.reward=reward
        self.agent_id=agent_id
        self.action_mask=action_mask
        self.group_id=group_id
        self.group_reward=group_reward

    def __len__(self):
        return self.observations.count

    def dense(self):
        from mlagents_envs.base_env import DecisionSteps
        return DecisionSteps(obs=[self.observations.dense()],reward=self.reward,
            agent_id=self.agent_id,action_mask=self.action_mask,group_id=self.group_id,
            group_reward=self.group_reward)

    @classmethod
    def merge(cls,steps,action_spec,*,require_savings=False,scratch=None):
        import numpy as np
        # Native packing writes all dense worker chunks directly into a
        # single sparse batch; neither concatenate wide observations nor
        # merge intermediate sparse objects. Preserve the exact NumPy path
        # on hosts without a usable native compiler.
        all_dense=all(not isinstance(row,cls) and len(row.obs)==1
                      and isinstance(row.obs[0],np.ndarray)
                      and row.obs[0].dtype==np.float32
                      and row.obs[0].shape==(len(row),BEES_OBSERVATION_SIZE)
                      for row in steps)
        observations=(CompactInferenceObservations.pack_native(tuple(row.obs[0] for row in steps))
                      if all_dense else None)
        if observations is None and all_dense and 1<len(steps) and sum(map(len,steps))<=64:
            observations=CompactInferenceObservations.pack_numpy(
                np.concatenate([row.obs[0] for row in steps],axis=0))
            if observations is None:
                return None
        if observations is None:
            parts=[]
            for row in steps:
                if isinstance(row,cls):
                    packed=row.observations
                elif len(row.obs)==1:
                    packed=CompactInferenceObservations.pack(row.obs[0])
                else:
                    return None
                if packed is None:
                    return None
                parts.append(packed)
            observations=CompactInferenceObservations.merge(parts,scratch=scratch)
        if require_savings and observations.nbytes>=observations.count*BEES_OBSERVATION_SIZE*4*0.8:
            return None
        masks=None
        if action_spec.discrete_size and any(row.action_mask is not None for row in steps):
            masks=[_inference_concat([
                row.action_mask[i] if row.action_mask is not None else
                np.zeros((len(row),width),dtype=bool) for row in steps],scratch,("mask",i))
                for i,width in enumerate(action_spec.discrete_branches)]
        return cls(observations,*[_inference_concat([row.reward for row in steps],scratch,"reward"),
                    _inference_concat([row.agent_id for row in steps],scratch,"agent_id"),masks,
                    _inference_concat([row.group_id for row in steps],scratch,"group_id"),
                    _inference_concat([row.group_reward for row in steps],scratch,"group_reward")])


@lru_cache(maxsize=1024)
def _native_graph_layout(batch_size,capacities,singleton,segment_specs,fixed_shapes,mask_shape):
    # Only immutable dimensions and execution-path flags enter the key.
    scope=[("graph_padded",True)]
    arrays=[]
    segments=[]
    features=[]
    segment_map=dict(segment_specs)
    for f,(name,_,slots,width) in enumerate(_INFERENCE_ENTITY_FAMILIES):
        cap=capacities[f]
        meta={"batch_size":batch_size,"slot_count":slots,"single_occupied":singleton[f]}
        if f in segment_map:
            meta["attention_padding"]=cap
        scope.append((name,tuple(sorted(meta.items()))))
        arrays.append((name,cap))
        features.append((name,(cap,width)))
    for f,maximum in segment_specs:
        segments.append((_INFERENCE_ENTITY_FAMILIES[f][0],batch_size+1,maximum))
    features.extend((name,(batch_size,*shape)) for name,shape in
                    zip(("fixed","self_weapons","faction"),fixed_shapes))
    if mask_shape is not None:
        features.append(("action_mask",mask_shape))
    return tuple(scope),tuple(arrays),tuple(segments),tuple(features)


def _graph_packet_feature_offset(index_count):
    # Preserve the device allocator's alignment for both regions. The
    # previous separate allocations were independently aligned.
    return (index_count*8+255)&~255


def _graph_packet_views(packet, index_count):
    offset=_graph_packet_feature_offset(index_count)
    return packet[:index_count*8].view(torch.int64),packet[offset:].view(torch.float32)


class _NativeCompactGraphPlan:
    """Graph hits need only one pinned packet and an immutable layout key."""
    __slots__=("device","indices","flat","layout","packet")

    def __init__(self,device,indices,flat,layout,packet=None):
        self.device,self.indices,self.flat,self.layout=device,indices,flat,layout
        self.packet=packet

    def materialize(self):
        # A new capture or eager miss needs the vendor's shaped views.
        # Do not allocate these Python objects on every graph replay.
        scope_spec,array_spec,segment_spec,feature_spec=self.layout
        scope={name:dict(meta) if isinstance(meta,tuple) else meta for name,meta in scope_spec}
        iv,fv=self.indices.numpy(),self.flat.numpy()
        arrays=[]
        segments=[]
        features={}
        offset=0
        for name,size in array_spec:
            arrays.append((name,iv[offset:offset+size]))
            offset+=size
        for name,size,maximum in segment_spec:
            segments.append((name,iv[offset:offset+size],maximum))
            offset+=size
        offset=0
        for name,shape in feature_spec:
            size=math.prod(shape)
            features[name]=fv[offset:offset+size].reshape(shape)
            offset+=size
        if self.device.type == "cpu":
            scope.pop("graph_padded", None)
            return (self.device,scope,arrays,segments,features,False,True,None,None,None)
        return (self.device,scope,arrays,segments,features,True,False,
                self.indices,self.flat,self.layout)


def _native_compact_graph_plan(device,parts,batch_size,action_mask,host_buffers,pinned,*,
                               dense=False,layout_selector=None):
    from bees_native_observation_pack import prepare_graph_parts,prepare_mapped_graph_parts
    pack=prepare_mapped_graph_parts if dense else prepare_graph_parts
    cpu = device.type == "cpu"
    kwargs=(dict(width=BEES_OBSERVATION_SIZE,ranges=_NORMALIZED_FIXED_RANGES,
                 exact=cpu,
                 self_weapon_start=SELF_WEAPON_START,self_weapon_slots=BEES_WEAPON_SLOTS,
                 self_weapon_width=SELF_WEAPON_SIZE,faction_start=FACTION_INDEX)
            if dense else {})
    packet=None

    def allocate_inputs(ni,nf):
        nonlocal packet
        if cpu:
            return pinned("indices",ni,torch.int64),pinned("features",nf,torch.float32)
        # The native packer writes both numerical regions directly into
        # one reusable pinned allocation. No concatenation or extra copy.
        size=_graph_packet_feature_offset(ni)+nf*4
        storage=host_buffers.get("graph_packet")
        if storage is None or storage.numel()<size:
            capacity=1<<max(0,(size-1).bit_length())
            storage=torch.empty(capacity,dtype=torch.uint8,device="cpu",pin_memory=True)
            host_buffers["graph_packet"]=storage
        packet=storage[:size]
        return _graph_packet_views(packet,ni)

    result=pack(parts,families=_INFERENCE_ENTITY_FAMILIES,
        batch=batch_size,quantum=max(4,batch_size+1),attention=_PACKED_ATTENTION_TRITON and not cpu,
        weapon_start=ENTITY_BASE_SIZE,weapon_end=ENEMY_SIZE,weapon_stride=OBSERVED_WEAPON_SIZE,
        action_mask=action_mask,
        pinned=allocate_inputs,
        scratch=host_buffers.setdefault("native_plan",{}),
        layout_selector=layout_selector,**kwargs)
    if result is None:
        return None
    indices,flat,capacities,singleton,segment_specs,fixed_shapes=result
    layout=_native_graph_layout(batch_size,capacities,singleton,segment_specs,
                                fixed_shapes,None if action_mask is None else action_mask.shape)
    return _NativeCompactGraphPlan(device,indices,flat,layout,packet)


def prepare_packed_inference(policy, observations, *, compact=False, graph_buckets=False,
                             action_mask=None, compact_observations=None,
                             padded_batch_size=None, allow_cpu=False, host_buffers=None,
                             compact_parts=None, mapped_parts=None,layout_selector=None):
    """Construct the host plan; optional caller-owned storage survives until D2H."""
    def pinned(name, size, dtype):
        pin = device.type == "cuda"
        if host_buffers is None:
            return torch.empty(size,dtype=dtype,device="cpu",pin_memory=pin)
        storage=host_buffers.get(name)
        if storage is None or storage.numel()<size or storage.dtype!=dtype:
            capacity=1 << max(0,(size-1).bit_length()) if size else 1
            storage=torch.empty(capacity,dtype=dtype,device="cpu",pin_memory=pin)
            host_buffers[name]=storage
        return storage[:size]
    import numpy as np
    actor = getattr(policy, "actor", None)
    body = getattr(actor, "network_body", None)
    encoder = getattr(body, "observation_encoder", None)
    if (not isinstance(encoder, BeesStructuredObservationEncoder)
            or not encoder._bees or getattr(policy, "use_recurrent", False)
            or (compact_observations is None and compact_parts is None and mapped_parts is None
                and (observations is None or len(observations) != 1))
            or ((compact_observations is not None or compact_parts is not None
                or mapped_parts is not None) and not compact)):
        return None
    parameter = next(actor.parameters(), None)
    values = (None if compact_observations is not None or compact_parts is not None or mapped_parts is not None
              else np.asarray(observations[0]))
    if (parameter is None or (parameter.device.type != "cuda" and
                              not (allow_cpu and parameter.device.type == "cpu"))
            or (values is not None and (values.dtype != np.float32 or values.ndim != 2
                or values.shape[1] != BEES_OBSERVATION_SIZE or not len(values)))):
        return None
    device = parameter.device
    if mapped_parts is not None:
        real_count=getattr(mapped_parts,"row_count",None)
        if real_count is None:
            real_count=sum(len(part) if part.ndim==2 else 1 for part in mapped_parts)
    else:
        real_count=(sum(part.count for part in compact_parts) if compact_parts is not None
                    else compact_observations.count if compact_observations is not None else len(values))
    batch_size = real_count if padded_batch_size is None else padded_batch_size
    if not 0<real_count<=batch_size:
        raise ValueError("Invalid compact inference batch size.")
    families = _INFERENCE_ENTITY_FAMILIES
    # Use the learner's inert sentinel convention, but form the buckets on
    # CPU before the two existing transfers. No per-family GPU padding or
    # data-dependent device read is needed. Use the same bounded minimum
    # capacity for absent and lightly occupied families; a zero-presence
    # sentinel contributes nothing to an inference-only encoder.
    graph_buckets = bool(graph_buckets and compact and device.type == "cuda")
    if mapped_parts is not None:
        if (not graph_buckets and device.type != "cpu") or host_buffers is None:
            return None
        return _native_compact_graph_plan(device,mapped_parts,batch_size,action_mask,
                                          host_buffers,pinned,dense=True,
                                          layout_selector=layout_selector)
    if graph_buckets and host_buffers is not None and (
            compact_parts is not None or compact_observations is not None):
        result=_native_compact_graph_plan(device,
            compact_parts if compact_parts is not None else (compact_observations,),
            batch_size,action_mask,host_buffers,pinned,layout_selector=layout_selector)
        if result is not None:
            return result
    if compact_parts is not None:
        # Multi-request native input deliberately has no intermediate
        # DecisionSteps object. The caller can materialize it on fallback.
        return None
    # Sparse family encoders otherwise evaluate at least two padded rows
    # per observation even when a family is empty. Retain geometric graph
    # buckets and the inert sentinel, but halve the minimum padded work.
    # Shared-device slots favor stable layouts across variable workloads.
    # All nonempty families with up to one entity per observation now
    # share a capacity bucket; empty families remain genuinely empty.
    # Direct actors keep their smaller original graph padding.
    quantum = (max(4,batch_size+1) if host_buffers is not None
               else max(4,batch_size//4))
    scope = {"graph_padded": True} if graph_buckets else {}
    arrays = []
    segments = []
    weapons = []
    features = {}
    graph_shapes = {}
    graph_index_lengths = {}
    for name, start, count, width in families:
        if compact_observations is not None:
            indices,wire_rows=compact_observations.families[name]
            presence=wire_rows[:,0]
            if not np.isfinite(presence).all():
                return None
            valid=presence>0.0
            if valid.all():
                active=indices.astype(np.int64,copy=False)
                selected=wire_rows
            else:
                active=indices[valid].astype(np.int64,copy=False)
                selected=wire_rows[valid]
            rows=active//count
        else:
            family = values[:, start:start+count*width].reshape(real_count, count, width)
            presence = family[:, :, 0]
            if not np.isfinite(presence).all():
                return None
            rows, slots = np.nonzero(presence > 0.0)
            active = rows.astype(np.int64, copy=False)*count+slots
            selected=family[rows,slots]
        # Round capacity geometrically, rather than generating a different
        # graph for every four entities in each of six independent families.
        # The parent has at most one entity per observation.
        padding = 0
        if graph_buckets and len(active):
            # Empty families have their own zero-row graph layout: no dummy
            # encoder, weapon, or attention work. Sparse nonempty families
            # retain a bounded geometric capacity and a zero sentinel.
            from bees_native_observation_pack import graph_family_capacity
            capacity = graph_family_capacity(len(active),batch_size,count,quantum,
                                             coarse=host_buffers is not None)
            padding = capacity-len(active)
        index_length = len(active)+padding
        if graph_buckets:
            graph_index_lengths[name] = index_length
        arrays.append((name, active))
        scope[name] = {"batch_size":batch_size, "slot_count":count,
                       "single_occupied":bool(
                           (len(rows)<2 or np.all(rows[1:]!=rows[:-1]))
                           and (not (graph_buckets or device.type == "cpu") or np.all(selected[:,0]==1.0)))}
        if (device.type == "cuda" and name != "parent" and len(rows)
                and (_PACKED_ATTENTION_TRITON or (graph_buckets and scope[name]["single_occupied"]))):
            counts = np.bincount(rows,minlength=batch_size)
            offsets = np.empty(batch_size+1,dtype=np.int64)
            offsets[0] = 0
            np.cumsum(counts,out=offsets[1:])
            maximum = int(counts.max())
            if graph_buckets:
                # The CSR kernel selects its actual tile from end-start
                # at runtime. Fix the upper bound to the capacity, not to
                # whichever observation happened to have the most entities.
                maximum = 1 << (min(count,index_length)-1).bit_length()
                scope[name]["attention_padding"] = index_length
            segments.append((name,offsets,maximum))
        if compact:
            features[name] = selected
            if graph_buckets:
                graph_shapes[name] = (index_length, width)
        if name in ("parent","allies","enemies"):
            weapons.append(selected[:,ENTITY_BASE_SIZE:ENEMY_SIZE:OBSERVED_WEAPON_SIZE])
    # Graphs use the dense five-weapon encoder. Validate the real weapon
    # rows without building a concatenated array of padded weapon slots.
    if graph_buckets or device.type == "cpu":
        # CPU entity weapon encoding does not consume the GPU sparse weapon
        # plan. Do not concatenate/scan a disposable merged weapon matrix.
        if any(not np.isfinite(part).all() for part in weapons):
            return None
    else:
        observed = np.concatenate(weapons, axis=0)
        if not np.isfinite(observed).all():
            return None
        if len(observed):
            active = np.flatnonzero(observed.reshape(-1)>0.0)
            if len(active)*2 <= observed.size:
                scope["entity_weapon_sets"] = {"input_rows":len(observed)}
                arrays.append(("entity_weapon_sets",active))
    # Construct the complete layout before allocating device buffers, so a
    # graph replay can copy directly into the captured flat input addresses.
    # CPU inference can borrow the individual arrays directly. Flattening
    # and copying every family only amortizes transfer overhead on a GPU.
    cpu_direct = device.type == "cpu"
    if graph_buckets:
        # The index segments use the same final-buffer strategy as feature
        # rows. Only real indices are copied; sentinel tails are filled in
        # place. Shaped views preserve graph layout and replay addresses.
        # The dispatcher writes directly into allocator-owned pinned
        # memory. The GPU submission lane can issue DMA immediately,
        # without a second host copy or waiting for an older staging slot.
        index_storage = pinned("indices",sum(graph_index_lengths.get(name,len(a))
                                    for name,a in arrays)
                                +sum(len(a) for _,a,_ in segments),torch.int64)
        index_values = index_storage.numpy()
        offset = 0
        for i,(name,array) in enumerate(arrays):
            length = graph_index_lengths.get(name,len(array))
            destination = index_values[offset:offset+length]
            destination[:len(array)] = array
            destination[len(array):].fill(-1)
            arrays[i] = (name,destination)
            offset += length
        for i,(name,array,maximum) in enumerate(segments):
            destination = index_values[offset:offset+len(array)]
            destination[:] = array
            segments[i] = (name,destination,maximum)
            offset += len(array)
    elif not cpu_direct:
        sources = [a for _,a in arrays]+[a for _,a,_ in segments]
        index_storage = pinned("indices",sum(map(len,sources)),torch.int64)
        np.concatenate(sources,out=index_storage.numpy())
    if compact:
        if compact_observations is not None:
            for name in ("fixed","self_weapons","faction"):
                features[name] = getattr(compact_observations,name)
        else:
            features["fixed"] = np.concatenate(
                [values[:,start:start+size] for start,size in _NORMALIZED_FIXED_RANGES],axis=1)
            features["self_weapons"] = values[:,SELF_WEAPON_START:
                SELF_WEAPON_START+BEES_WEAPON_SLOTS*SELF_WEAPON_SIZE].reshape(
                    real_count,BEES_WEAPON_SLOTS,SELF_WEAPON_SIZE)
            features["faction"] = values[:,FACTION_INDEX:FACTION_INDEX+1]
        if graph_buckets:
            for name in ("fixed","self_weapons","faction"):
                graph_shapes[name] = (batch_size,*features[name].shape[1:])
        elif batch_size>real_count:
            for name in ("fixed","self_weapons","faction"):
                feature = features[name]
                padded = np.zeros((batch_size,*feature.shape[1:]),dtype=feature.dtype)
                padded[:real_count] = feature
                features[name] = padded
        if action_mask is not None:
            features["action_mask"] = action_mask
        if graph_buckets:
            # Write each live family straight into the final transfer
            # allocation and zero only its inert tail. Retain shaped views
            # for the existing layout and device-view contract.
            from math import prod
            shapes = {name:graph_shapes.get(name,value.shape)
                      for name,value in features.items()}
            feature_storage = pinned("features",sum(prod(shape) for shape in shapes.values()),
                                     torch.float32)
            flat_values = feature_storage.numpy()
            offset = 0
            for name,value in features.items():
                shape = shapes[name]
                size = prod(shape)
                destination = flat_values[offset:offset+size].reshape(shape)
                destination[:len(value)] = value
                if len(value)<len(destination):
                    destination[len(value):].fill(0)
                features[name] = destination
                offset += size
        elif not cpu_direct:
            # Eager GPU inference uses the same final pinned destinations
            # as graph replay, rather than staging a pageable concatenation.
            feature_storage = pinned("features",sum(value.size for value in features.values()),
                                     torch.float32)
            flat_values = feature_storage.numpy()
            offset = 0
            for value in features.values():
                end = offset+value.size
                flat_values[offset:end].reshape(value.shape)[:] = value
                offset = end
    # The immutable layout is a CPU-only property of the packed plan. Build
    # it on the dispatcher, not inside the GPU launch lane on every replay.
    layout = None
    if graph_buckets:
        layout = (
            tuple((name,tuple(sorted(meta.items())) if isinstance(meta,dict) else meta)
                  for name,meta in scope.items()),
            tuple((name,len(array)) for name,array in arrays),
            tuple((name,len(array),maximum) for name,array,maximum in segments),
            tuple((name,value.shape) for name,value in features.items()),
        )
    return (device, scope, arrays, segments, features, graph_buckets, cpu_direct,
            None if cpu_direct else index_storage,
            feature_storage if compact and not cpu_direct else None, layout)


_UNPREPARED_INFERENCE = object()


@contextmanager
def packed_gpu_inference(policy, observations, *, compact=False, graph_buckets=False,
                         graph_staging=None, action_mask=None, compact_observations=None,
                         padded_batch_size=None, allow_cpu=False,
                         prepared=_UNPREPARED_INFERENCE):
    """Bind a CPU-prepared plan for exactly one structured actor evaluation."""
    import numpy as np
    if prepared is _UNPREPARED_INFERENCE:
        prepared = prepare_packed_inference(
            policy, observations, compact=compact, graph_buckets=graph_buckets,
            action_mask=action_mask, compact_observations=compact_observations,
            padded_batch_size=padded_batch_size, allow_cpu=allow_cpu)
    if prepared is None:
        yield
        return
    host_packet=None
    if isinstance(prepared,_NativeCompactGraphPlan):
        host_packet=prepared.packet
        prepared=prepared.materialize()
    (device, scope, arrays, segments, features, graph_buckets, cpu_direct,
     index_values, flat_values, layout) = prepared
    graph_key = None
    graph_packet = None
    if cpu_direct:
        for name, array in arrays:
            scope[name]["active"] = torch.from_numpy(np.ascontiguousarray(array))
        for name, array, maximum in segments:
            scope[name]["attention_segments"] = (torch.from_numpy(np.ascontiguousarray(array)), maximum)
        packed_input = None
        if compact:
            scope["features"] = {
                name: torch.from_numpy(np.ascontiguousarray(value))
                for name, value in features.items()
            }
            packed_input = scope["features"]["faction"]
    elif graph_buckets and graph_staging is not None:
        # Scalar metadata and all view shapes determine the captured code
        # paths, offsets and launch dimensions. Never key by tensor values.
        indices,flat,graph_key,graph_packet = graph_staging(
            policy,layout,index_values,flat_values,device,host_packet=host_packet)
    else:
        indices = (index_values if isinstance(index_values,torch.Tensor)
                   else torch.from_numpy(index_values)).to(device=device,non_blocking=True)
        if compact:
            flat = (flat_values if isinstance(flat_values,torch.Tensor)
                    else torch.from_numpy(flat_values)).to(device=device,non_blocking=True)
    if not cpu_direct:
        offset = 0
        for name,array in arrays:
            scope[name]["active"] = indices[offset:offset+len(array)]
            offset += len(array)
        for name,array,maximum in segments:
            scope[name]["attention_segments"] = (indices[offset:offset+len(array)],maximum)
            offset += len(array)
        packed_input = None
        if compact:
            offset = 0
            scope["features"] = {}
            for name,value in features.items():
                scope["features"][name] = flat[offset:offset+value.size].view(value.shape)
                offset += value.size
            packed_input = scope["features"]["faction"]
    plan = {"full":scope,"gpu_inference":device.type == "cuda", "cpu_inference":cpu_direct}
    if graph_buckets:
        plan["graph_inputs"] = (indices,flat)
        plan["graph_packet"] = graph_packet
        if graph_key is not None:
            plan["graph_key"] = graph_key
    token = set_training_packed_entity_plan(plan,observation=packed_input)
    scope_token = set_training_packed_entity_scope("full")
    limits_token = set_training_slot_limits(None)
    try:
        yield packed_input
    finally:
        reset_training_slot_limits(limits_token)
        reset_training_packed_entity_scope(scope_token)
        reset_training_packed_entity_plan(token)


def _use_dense_structured_path() -> bool:
    """Use fixed-shape work for gradient updates, packed GPU inference and export.

    Gradient updates deliberately avoid torch.nonzero() because CUDA must synchronize the host to
    discover dynamic indices. No-grad trajectory/value inference is different: it is dominated by
    padded entities and often contains only one faction, so evaluating only occupied slots and the
    matching faction is substantially cheaper. Training slot limits therefore shorten no-grad
    trajectory inputs without forcing them back onto the dense path.
    """

    return bool(
        torch.is_grad_enabled()
        or torch.onnx.is_in_onnx_export()
        or _gpu_inference_plan_active()
    )


def _update_fixed_normalizer(normalizer, raw_values) -> None:
    """Update only channels that the structured encoder consumes normalized."""

    if normalizer is None:
        return

    import numpy as np

    values = np.asarray(raw_values, dtype=np.float32)
    if (
        values.ndim != 2
        or values.shape[0] <= 0
        or values.shape[1] != BEES_OBSERVATION_SIZE
    ):
        return

    compact = np.concatenate(
        [
            values[:, start : start + size]
            for start, size in _NORMALIZED_FIXED_RANGES
        ],
        axis=1,
    )
    compact_tensor = torch.as_tensor(
        compact,
        device=normalizer.running_mean.device,
        dtype=normalizer.running_mean.dtype,
    )

    with torch.no_grad():
        steps_increment = int(compact_tensor.shape[0])
        total_new_steps = (
            normalizer.normalization_steps
            + steps_increment
        )
        compact_offset = 0
        for start, size in _NORMALIZED_FIXED_RANGES:
            selected = compact_tensor[
                :,
                compact_offset : compact_offset + size,
            ]
            old_mean = normalizer.running_mean[
                start : start + size
            ]
            old_variance = normalizer.running_variance[
                start : start + size
            ]
            input_to_old_mean = selected - old_mean
            new_mean = old_mean + (
                input_to_old_mean / total_new_steps
            ).sum(0)
            input_to_new_mean = selected - new_mean
            new_variance = old_variance + (
                input_to_new_mean * input_to_old_mean
            ).sum(0)
            normalizer.running_mean[
                start : start + size
            ].copy_(new_mean)
            normalizer.running_variance[
                start : start + size
            ].copy_(new_variance)
            compact_offset += size
        normalizer.normalization_steps.copy_(
            total_new_steps
        )


def _is_bees_observation_specs(observation_specs) -> bool:
    return (
        len(observation_specs) == 1
        and tuple(observation_specs[0].shape) == (BEES_OBSERVATION_SIZE,)
    )


def _is_bees_action_spec(action_spec) -> bool:
    return (
        action_spec is not None
        and int(action_spec.continuous_size) == BEES_CONTINUOUS_ACTIONS
        and tuple(int(value) for value in action_spec.discrete_branches)
        == BEES_DISCRETE_BRANCHES
    )


# Native jobs enable scoped mixed precision at launch; standalone and
# reference callers remain FP32 unless they explicitly set this flag.
# Rollout inference and no-grad value estimation stay FP32.
_LEARNER_BF16 = os.environ.get("BEES_LEARNER_BF16") == "1"
_LEARNER_BF16_DEVICES = {}


def _learner_bf16_eligible(values, weight):
    if (_LEARNER_BF16 and torch.is_grad_enabled()
            and values.device.type == "cuda" and values.dtype == torch.float32
            and weight.dtype == torch.float32 and not torch.onnx.is_in_onnx_export()
            and weight.shape[0] >= 32 and weight.shape[1] >= 32
            and weight.shape[0] % 8 == 0
            # Large odd-width inputs (navigation, actor context/faction,
            # critic observations) can be aligned with at most seven
            # inert columns. Keep small unaligned projections in FP32.
            and (weight.shape[1] % 8 == 0 or weight.shape[1] >= 128)
            and values.numel() // weight.shape[1] >= 256):
        return _learner_bf16_supported(values.device)
    return False


def _learner_bf16_supported(device):
    supported = _LEARNER_BF16_DEVICES.get(device)
    if supported is None:
        with torch.cuda.device(device):
            supported = bool(torch.cuda.is_bf16_supported(including_emulation=False))
        _LEARNER_BF16_DEVICES[device] = supported
    return supported


def _inference_projection(values,weight,bias=None,slope=None):
    if (not _PACKED_ATTENTION_TRITON or not _gpu_inference_plan_active()
            or torch.is_grad_enabled() or torch.onnx.is_in_onnx_export()
            or values.device.type!="cuda" or values.dtype!=torch.float32
            or values.ndim not in (2,3) or values.stride(-1)!=1
            or (values.ndim==3 and not values.is_contiguous())
            or weight.ndim!=2 or weight.dtype!=torch.float32
            or weight.device!=values.device or weight.stride(1)!=1
            or weight.shape[1]!=values.shape[-1]
            or not 0<weight.shape[1]<=1024 or not 0<weight.shape[0]<=512
            or not 0<values.numel()//values.shape[-1]<=32
            or (bias is not None and (bias.shape!=(weight.shape[0],)
                or bias.dtype!=torch.float32 or bias.device!=values.device
                or not bias.is_contiguous()))):
        return None
    flat = values if values.ndim==2 else values.reshape(-1,values.shape[-1])
    rows,k = flat.shape
    n = int(weight.shape[0])
    out = flat.new_empty((rows,n))
    bk = triton.next_power_of_2(k)
    bn = 4 if bk>=512 else 8
    _inference_projection_fp32[(rows,triton.cdiv(n,bn))](
        flat,weight,weight if bias is None else bias,out,
        flat.stride(0),weight.stride(0),k,n,bk,bn,bias is not None,
        slope is not None,0.0 if slope is None else float(slope),
        num_warps=4 if bk>=128 else 2,enable_fp_fusion=False)
    return out.reshape(*values.shape[:-1],n)


def _gemm_row_padding(rows):
    """Bound shape cardinality with at most about 3.125% extra rows."""
    if rows < 64:
        return 0
    quantum = 1 << max(0, (rows-1).bit_length()-6)
    return (-rows) % quantum


def _rocm_learner_gemm(values):
    # Both ROCm BLAS backends cache problem descriptors for the process
    # lifetime. Do not change CPU, CUDA, export or packed rollout paths.
    return (values.device.type == "cuda" and bool(torch.version.hip)
            and not _gpu_inference_plan_active()
            and not torch.onnx.is_in_onnx_export())


def _linear_gemm_input(values, columns=0):
    if (_rocm_learner_gemm(values) and values.ndim in (2,3)
            and values.shape[-1] and (values.ndim==2 or values.is_contiguous())):
        rows = values.numel()//values.shape[-1]
        extra = _gemm_row_padding(rows)
        if extra:
            # Combine row and BF16 feature alignment in one allocation.
            return torch.nn.functional.pad(values.reshape(rows,values.shape[-1]),
                                           (0,columns,0,extra)), rows
    return (torch.nn.functional.pad(values,(0,columns)) if columns else values), None


def _linear_gemm_output(output, values, rows):
    if rows is None:
        return output
    # Slice before consumers see the output. Autograd supplies zero
    # gradients for the discarded tail, including bias/weight reductions.
    return output[:rows].reshape(*values.shape[:-1],output.shape[-1])


def _bucket_linear(values, weight, bias=None):
    x, rows = _linear_gemm_input(values)
    return _linear_gemm_output(torch.nn.functional.linear(x,weight,bias),values,rows)


class _SingletonAttentionValue(torch.autograd.Function):
    """Keep Q/K optimizer participation without computing their zero GEMMs."""

    @staticmethod
    def forward(ctx, value, *unused):
        ctx.save_for_backward(*unused)
        return value

    @staticmethod
    def backward(ctx, grad):
        return (grad, *(torch.zeros_like(param) if needed else None
                        for param, needed in zip(ctx.saved_tensors, ctx.needs_input_grad[1:])))


def learner_bmm(left, right):
    """Stabilize batch counts for remaining native attention matmuls."""
    batch = left.shape[0]
    extra = _gemm_row_padding(batch) if _rocm_learner_gemm(left) else 0
    if not extra:
        return torch.bmm(left, right)

    def pad(value):
        # Retain the original transpose layout for contiguous Q/K/V
        # operands so padding does not also change GEMM orientation.
        if not value.is_contiguous() and value.transpose(1,2).is_contiguous():
            return torch.nn.functional.pad(
                value.transpose(1,2),(0,0,0,0,0,extra)).transpose(1,2)
        return torch.nn.functional.pad(value,(0,0,0,0,0,extra))

    return torch.bmm(pad(left),pad(right))[:batch]


def learner_linear(values, weight, bias=None, *, keep_bf16=False):
    """Use low-latency FP32 inference or native BF16 aligned learner work.

    Master weights, nonlinearities, normalization, masks, attention scores,
    action distributions and PPO losses remain FP32. Never retain autocast
    weights across a replica refresh or optimizer step.
    """
    if _gpu_inference_plan_active() and not torch.is_grad_enabled():
        projected = _inference_projection(values,weight,bias)
        if projected is not None:
            return projected
    if _learner_bf16_eligible(values, weight):
        padding = (-weight.shape[1]) % 8
        with torch.autocast(device_type="cuda", dtype=torch.bfloat16, cache_enabled=False):
            if padding:
                # Pad after conversion to reduce temporary bytes. Zero
                # columns contribute no parameter or activation gradient.
                aligned_values, rows = _linear_gemm_input(values.to(torch.bfloat16), padding)
                aligned_weight = torch.nn.functional.pad(weight.to(torch.bfloat16), (0, padding))
                result = _linear_gemm_output(
                    torch.nn.functional.linear(aligned_values, aligned_weight, bias), values, rows)
            else:
                result = _bucket_linear(values, weight, bias)
        record_kernel_dispatch("bf16_linear", values.device)
        return result if keep_bf16 else result.float()
    return _bucket_linear(values, weight, bias)


def _learner_sequence(layers, values):
    index = 0
    while index < len(layers):
        layer = layers[index]
        if (_PACKED_ATTENTION_TRITON and type(layer) is nn.LayerNorm
                and index+1<len(layers) and type(layers[index+1]) in (Swish,nn.SiLU)
                and values.device.type=="cuda" and values.dtype in (torch.float32,torch.bfloat16)
                and (torch.is_grad_enabled() or _gpu_inference_plan_active())
                and not torch.onnx.is_in_onnx_export()
                and values.ndim==2 and values.is_contiguous()
                and values.shape[0]>=(1 if _gpu_inference_plan_active() else 64)
                and 32<=values.shape[1]<=512
                and tuple(layer.normalized_shape)==(values.shape[1],)
                and layer.weight is not None and layer.bias is not None
                and layer.weight.dtype==layer.bias.dtype==torch.float32
                and layer.weight.is_contiguous() and layer.bias.is_contiguous()):
            values = _LayerNormSiLU.apply(values,layer.weight,layer.bias,float(layer.eps))
            record_kernel_dispatch("fused_layernorm_silu",values.device)
            index += 2
            continue
        if (type(layer) is nn.Linear and _gpu_inference_plan_active()
                and index+1<len(layers) and type(layers[index+1]) is nn.LeakyReLU):
            projected = _inference_projection(
                values,layer.weight,layer.bias,layers[index+1].negative_slope)
            if projected is not None:
                values = projected
                index += 2
                continue
        # The only internal BF16 handoff is to the fused norm/SiLU.
        # If its admission fails, restore the original FP32 interface.
        if values.dtype==torch.bfloat16:
            values = values.float()
        if type(layer) is nn.Linear and (_LEARNER_BF16 or _gpu_inference_plan_active()
                                        or _rocm_learner_gemm(values)):
            keep_bf16 = (_PACKED_ATTENTION_TRITON and index+2<len(layers)
                         and type(layers[index+1]) is nn.LayerNorm
                         and type(layers[index+2]) in (Swish,nn.SiLU))
            values = learner_linear(values,layer.weight,layer.bias,keep_bf16=keep_bf16)
        elif type(layer) is Swish:
            # ML-Agents Swish is x * sigmoid(x). The native operation fuses
            # its forward and backward pointwise work.
            values = torch.nn.functional.silu(values)
        else:
            values = layer(values)
        index += 1
    return values.float() if values.dtype==torch.bfloat16 else values


def learner_linear_encoder(module, values):
    if (type(module) is LinearEncoder and values.device.type == "cuda"
            and values.dtype == torch.float32 and not torch.onnx.is_in_onnx_export()):
        return _learner_sequence(module.seq_layers, values)
    return module(values)


class _LearnerMLP(nn.Sequential):
    def forward(self, values):
        if (_PACKED_ATTENTION_TRITON and _gpu_inference_plan_active()
                and not torch.is_grad_enabled() and not torch.onnx.is_in_onnx_export()
                and values.device.type=="cuda" and values.dtype==torch.float32
                and values.ndim in (2,3) and values.stride(-1)==1
                and (values.ndim==2 or values.is_contiguous())
                and len(self)==4 and type(self[0]) is nn.Linear
                and type(self[1]) is nn.LeakyReLU and type(self[2]) is nn.Linear
                and type(self[3]) is nn.LeakyReLU
                and all(layer.bias is not None and layer.weight.is_contiguous()
                        and layer.bias.is_contiguous()
                        and layer.weight.dtype==layer.bias.dtype==torch.float32
                        for layer in (self[0],self[2]))
                and self[0].in_features==values.shape[-1]
                and 0<self[0].in_features<=64
                and self[0].out_features==self[2].in_features==self[2].out_features
                and 0<self[0].out_features<=64
                and 0<values.numel()//values.shape[-1]<=128):
            first,second = self[0],self[2]
            flat = values if values.ndim==2 else values.reshape(-1,values.shape[-1])
            rows,k = flat.shape
            h = first.out_features
            output = flat.new_empty((rows,h))
            _inference_small_mlp_fp32[(rows,)](
                flat,first.weight,first.bias,second.weight,second.bias,output,
                flat.stride(0),k,h,triton.next_power_of_2(k),triton.next_power_of_2(h),
                self[1].negative_slope,self[3].negative_slope,
                num_warps=4,enable_fp_fusion=False)
            return output.reshape(*values.shape[:-1],h)
        if _gpu_inference_plan_active() and not torch.is_grad_enabled():
            return _learner_sequence(self,values)
        if (_PACKED_ATTENTION_TRITON and _LEARNER_BF16
                and values.device.type == "cuda" and values.dtype == torch.float32
                and torch.is_grad_enabled() and not torch.onnx.is_in_onnx_export()
                and values.ndim in (2,3) and values.stride(-1)==1
                and len(self)==4 and type(self[0]) is nn.Linear
                and type(self[1]) is nn.LeakyReLU and type(self[2]) is nn.Linear
                and type(self[3]) is nn.LeakyReLU
                and all(layer.bias is not None and layer.weight.is_contiguous()
                        and layer.bias.is_contiguous()
                        and layer.weight.dtype==layer.bias.dtype==torch.float32
                        for layer in (self[0],self[2]))
                and self[0].in_features==values.shape[-1]
                # Extend the fused path only to larger projections that
                # already use BF16 in the native two-layer path.
                and (0<self[0].in_features<=32
                     or (32<self[0].in_features<=64 and self[0].in_features%8==0
                         and self[0].out_features>=32))
                and self[0].out_features==self[2].in_features==self[2].out_features
                and self[0].out_features in (16,32,48,64)
                and values.numel()//values.shape[-1]>=256
                and self[1].negative_slope>0 and self[3].negative_slope>0
                and _learner_bf16_supported(values.device)):
            flat = values if values.ndim==2 else values.reshape(-1,values.shape[-1])
            first,second = self[0],self[2]
            output = _SmallMLP.apply(flat,first.weight,first.bias,second.weight,second.bias,
                                     self[1].negative_slope,self[3].negative_slope)
            record_kernel_dispatch("bf16_fused_small_mlp",values.device)
            return output.reshape(*values.shape[:-1],second.out_features)
        if (_LEARNER_BF16 and values.device.type == "cuda"
                and torch.is_grad_enabled() and not torch.onnx.is_in_onnx_export()):
            if (len(self) == 4 and type(self[0]) is nn.Linear
                    and type(self[1]) is nn.LeakyReLU
                    and type(self[2]) is nn.Linear and type(self[3]) is nn.LeakyReLU
                    and self[2].weight.dtype == torch.float32
                    and self[2].in_features == self[0].out_features
                    and self[2].in_features >= 32 and self[2].out_features >= 32
                    and self[2].in_features % 8 == self[2].out_features % 8 == 0
                    and _learner_bf16_eligible(values, self[0].weight)):
                # Both projections are matrix-unit eligible. Keep the
                # intermediate activation in BF16, avoiding a full FP32
                # expansion and another cast before the second GEMM.
                # The final nonlinearity and all external interfaces stay
                # FP32; both master weights still receive FP32 gradients.
                import torch.nn.functional as F
                first, second = self[0], self[2]
                padding = (-first.in_features) % 8
                with torch.autocast(device_type="cuda", dtype=torch.bfloat16,
                                    cache_enabled=False):
                    x, rows = _linear_gemm_input(
                        values.to(torch.bfloat16) if padding else values, padding)
                    weight = (F.pad(first.weight.to(torch.bfloat16), (0, padding))
                              if padding else first.weight)
                    # Keep the same padded rows through both row-local
                    # projections; do not allocate a second padded input.
                    hidden = F.leaky_relu(F.linear(x, weight, first.bias),
                                          negative_slope=self[1].negative_slope)
                    output = _linear_gemm_output(
                        F.linear(hidden, second.weight, second.bias), values, rows)
                record_kernel_dispatch("bf16_mlp", values.device)
                return self[3](output.float())
            return _learner_sequence(self, values)
        if _rocm_learner_gemm(values):
            # _mlp constructs only row-local linear/LeakyReLU layers.
            # Reuse one padded input on the ordinary FP32/no-grad path.
            x, rows = _linear_gemm_input(values)
            return _linear_gemm_output(super().forward(x), values, rows)
        return super().forward(values)


def _mlp(input_size: int, output_size: int) -> nn.Sequential:
    return _LearnerMLP(
        linear_layer(
            input_size,
            output_size,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=1.41,
        ),
        nn.LeakyReLU(),
        linear_layer(
            output_size,
            output_size,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=1.41,
        ),
        nn.LeakyReLU(),
    )


def _group_fixed_encoders(encoders, inputs):
    """Batch independent small MLPs with equal output widths.

    Padding is restricted to their small input dimensions, and each encoder
    keeps its own trainable weights. Group only layers with identical
    precision admission decisions.
    """
    if (inputs[0].device.type != "cuda"
            or inputs[0].dtype != torch.float32 or not torch.is_grad_enabled()
            or torch.onnx.is_in_onnx_export()
            or any(type(m) is not _LearnerMLP or len(m) != 4
                   or type(m[0]) is not nn.Linear or type(m[2]) is not nn.Linear
                   or m[0].bias is None or m[2].bias is None
                   or type(m[1]) is not nn.LeakyReLU or type(m[3]) is not nn.LeakyReLU
                   or m[1].negative_slope != 0.01 or m[3].negative_slope != 0.01
                   or m[0].out_features != 32 or m[2].in_features != 32
                   or m[2].out_features != 32 for m in encoders)):
        return tuple(m(x) for m, x in zip(encoders, inputs))
    import torch.nn.functional as F
    first_precision = tuple(_learner_bf16_eligible(x, m[0].weight)
                            for m, x in zip(encoders, inputs))
    if any(first_precision) and not all(first_precision):
        return tuple(m(x) for m, x in zip(encoders, inputs))

    def batched_linear(b, x, w, bf16):
        if bf16:
            with torch.autocast(device_type="cuda", dtype=torch.bfloat16, cache_enabled=False):
                result = torch.baddbmm(b, x, w.transpose(1, 2)).float()
            record_kernel_dispatch("bf16_batched_linear", x.device)
            return result
        return torch.baddbmm(b, x, w.transpose(1, 2))

    width = max(x.shape[-1] for x in inputs)
    width = (width + 7) // 8 * 8
    # F.pad with zero padding still clones its input. Stack aligned
    # inputs/weights directly; allocate padding only for narrower members.
    def aligned(v):
        return v if v.shape[-1] == width else F.pad(v, (0, width-v.shape[-1]))
    x = torch.stack([aligned(v) for v in inputs])
    w = torch.stack([aligned(m[0].weight) for m in encoders])
    b = torch.stack([m[0].bias for m in encoders])
    if (_PACKED_ATTENTION_TRITON and _LEARNER_BF16
            and x.shape[1]>=256 and x.shape[2]<=32
            and all(layer.weight.dtype==layer.bias.dtype==torch.float32
                    for m in encoders for layer in (m[0],m[2]))
            and _learner_bf16_supported(x.device)):
        # The first projections have only 12–20 input features; use the
        # fused matrix-unit path with inert padded columns rather than
        # dispatching separate FP32 and BF16 batched matmuls.
        second_weight = torch.stack([m[2].weight for m in encoders])
        second_bias = torch.stack([m[2].bias for m in encoders])
        out = _GroupedSmallMLP.apply(x,w,b,second_weight,second_bias)
        record_kernel_dispatch("bf16_fused_grouped_mlp",x.device)
        return out.unbind(0)
    rows = x.shape[1]
    extra = _gemm_row_padding(rows) if _rocm_learner_gemm(x) else 0
    if extra:
        x = F.pad(x,(0,0,0,extra))
    hidden = F.leaky_relu(batched_linear(b.unsqueeze(1), x, w, all(first_precision)))
    # Precision admission must depend on the real rows, not padding.
    second_precision = _learner_bf16_eligible(hidden[0,:rows], encoders[0][2].weight)
    w = torch.stack([m[2].weight for m in encoders])
    b = torch.stack([m[2].bias for m in encoders]).unsqueeze(1)
    output = batched_linear(b, hidden, w, second_precision)
    return F.leaky_relu(output[:,:rows] if extra else output).unbind(0)


def _pool_single_occupied_entity(
    entities: torch.Tensor,
    presence: torch.Tensor,
) -> Optional[torch.Tensor]:
    """Skip attention when each CPU inference row contains at most one entity.

    With binary presence, an empty row contributes zero and a single entity
    receives softmax weight one, independently of the learned attention scores.
    Keep the original attention calculation for multi-entity rows, fractional
    masks, PPO gradients, ONNX export and GPU inference.
    """
    if (
        torch.is_grad_enabled()
        or torch.onnx.is_in_onnx_export()
        or presence.device.type != "cpu"
        or presence.shape[0] == 0
    ):
        return None

    mask = torch.clamp(presence, 0.0, 1.0)
    if bool(torch.any(torch.count_nonzero(mask, dim=1) > 1)):
        return None
    if not bool(torch.all((mask == 0.0) | (mask == 1.0))):
        return None

    # Masking is still required: embeddings of absent entities need not be zero.
    return torch.sum(entities * mask.unsqueeze(2), dim=1)


def _gather_occupied_slots(values, indices, *, padded=False):
    """Gather from a strided [batch, slots, features] observation view.

    Flattening a family sliced out of a wide observation can materialize
    every padded row before index_select. Index its original dimensions
    instead, retaining the exact flattened-slot order.
    """
    slots = int(values.shape[1])
    safe = indices.clamp_min(0) if padded else indices
    if slots == 1:
        selected = values[:, 0, :].index_select(0, safe)
    elif values.stride(0) == slots * values.stride(1):
        selected = values.reshape(-1, values.shape[2]).index_select(0, safe)
    else:
        rows = torch.div(safe, slots, rounding_mode="floor")
        columns = safe.remainder(slots)
        selected = values[rows, columns]
    # A graph-only sentinel is a finite zero row, never a real observation.
    return selected.masked_fill((indices < 0).unsqueeze(1), 0.0) if padded else selected


def _fixed_masked_pool(entities, scores, presence):
    # Small dense weapon sets have a fixed layout. Fuse softmax, mask,
    # denominator normalization and the weighted reduction in one launch
    # (and one backward launch), preserving the dense reference semantics.
    if (_PACKED_ATTENTION_TRITON and entities.device.type == "cuda"
            and (torch.is_grad_enabled() or _gpu_inference_plan_active())
            and not torch.onnx.is_in_onnx_export()
            and entities.dtype == scores.dtype == presence.dtype == torch.float32
            and entities.is_contiguous() and scores.is_contiguous()
            and not presence.requires_grad and entities.shape[0]>0
            and 0<entities.shape[1]<=8):
        result = _FusedFixedPool.apply(entities, scores, presence)
        record_kernel_dispatch("fixed_masked_pool", entities.device)
        return result
    mask = torch.clamp(presence, 0.0, 1.0)
    masked_scores = scores + (1.0-mask)*-10000.0
    weights = torch.softmax(masked_scores, dim=1)*mask
    weights = weights / torch.clamp(weights.sum(dim=1, keepdim=True), min=1.0e-6)
    return _attention_weighted_sum(entities, weights)


def _attention_weighted_sum(entities, weights):
    # Keep the established ONNX reduction graph. On GPU, batched matrix
    # multiplication combines the multiply and reduction without writing
    # an entity-sized intermediate to device memory.
    if entities.device.type == "cuda" and not torch.onnx.is_in_onnx_export():
        return learner_bmm(weights.unsqueeze(1), entities).squeeze(1)
    return torch.sum(entities * weights.unsqueeze(2), dim=1)


class _MaskedAttentionPool(nn.Module):
    def __init__(self, query_size: int, entity_size: int, attention_size: int) -> None:
        super().__init__()
        self.query = linear_layer(
            query_size,
            attention_size,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=1.0,
        )
        self.key = linear_layer(
            entity_size,
            attention_size,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=1.0,
        )
        self.scale = math.sqrt(float(attention_size))

    def forward(
        self,
        query: torch.Tensor,
        entities: torch.Tensor,
        presence: torch.Tensor,
        *,
        projected_query=None,
    ) -> torch.Tensor:
        singleton = _pool_single_occupied_entity(entities, presence)
        if singleton is not None:
            return singleton

        q = (learner_linear(query, self.query.weight, self.query.bias)
             if projected_query is None else projected_query)
        k = learner_linear(entities, self.key.weight, self.key.bias)
        if (_PACKED_ATTENTION_TRITON and q.device.type=="cuda"
                and q.dtype==k.dtype==entities.dtype==presence.dtype==torch.float32
                and not presence.requires_grad and q.stride(1)==1
                and entities.is_contiguous() and k.is_contiguous()
                and entities.shape[0]>0 and 0<entities.shape[1]<=8
                and not torch.onnx.is_in_onnx_export()):
            result = _FusedDenseAttention.apply(entities,q,k,presence,1.0/self.scale)
            record_kernel_dispatch("fused_dense_attention",entities.device)
            return result
        q = q.unsqueeze(1)
        if q.device.type == "cuda" and not torch.onnx.is_in_onnx_export():
            # No [batch, slots, attention_width] product temporary.
            scores = learner_bmm(q, k.transpose(1, 2)).squeeze(1) / self.scale
        else:
            scores = torch.sum(q * k, dim=2) / self.scale
        return _fixed_masked_pool(entities, scores, presence)

    def forward_packed(
        self,
        query: torch.Tensor,
        entities: torch.Tensor,
        flat_indices: torch.Tensor,
        slot_count: int,
        presence: torch.Tensor,
        *,
        single_occupied: bool = False,
        segments=None,
        padded: bool = False,
        projected_query=None,
    ) -> torch.Tensor:
        """Exact masked attention over only occupied rows."""

        batch_size = int(query.shape[0])
        if int(entities.shape[0]) == 0:
            return entities.new_zeros(
                (batch_size, entities.shape[1])
            )

        # The host plan proves at most one binary-present entity per row.
        # Softmax of one element is one: skip both learned projections and
        # the attention reduction. The graph layout distinguishes this case.
        if (_gpu_inference_plan_active() and padded and single_occupied
                and not torch.is_grad_enabled()
                and entities.device.type == "cuda"):
            if _PACKED_ATTENTION_TRITON and segments is not None and entities.is_contiguous():
                offsets, _, _ = segments
                width = int(entities.shape[1])
                output = entities.new_empty((batch_size, width))
                _singleton_inference_pool[(batch_size,)](
                    entities, offsets, output, width, triton.next_power_of_2(width),
                    num_warps=4)
                return output
            if segments is not None:
                # CSR starts address one real entity or the empty interval.
                # Clamp the final empty interval before gathering; masking
                # restores its exact zero. No atomic scatter or dummy-row
                # reduction is needed on stock CUDA.
                offsets, _, _ = segments
                starts = offsets[:-1]
                values = entities.index_select(0, starts.clamp_max(entities.shape[0]-1))
                return values.masked_fill((starts == offsets[1:]).unsqueeze(1), 0.0)
            # The host proves binary presence and unique real output rows.
            # Sentinel rows must contribute exactly zero, regardless of
            # encoder biases. This fixed-shape path also captures on stock
            # PyTorch CUDA (including Turing without Triton).
            valid = flat_indices >= 0
            safe = flat_indices.clamp_min(0)
            rows = safe if slot_count == 1 else torch.div(safe, slot_count, rounding_mode="floor")
            values = entities.masked_fill(~valid.unsqueeze(1), 0.0)
            return entities.new_zeros((batch_size, entities.shape[1])).index_add_(0, rows, values)

        if (entities.device.type == "cpu" and not padded and single_occupied
                and _cpu_inference_plan_active() and not torch.is_grad_enabled()):
            # Both native and NumPy CPU plans prove binary presence and at
            # most one occupied entity per row. Its attention weight is one.
            rows = flat_indices if slot_count == 1 else torch.div(
                flat_indices, slot_count, rounding_mode="floor")
            return entities.new_zeros((batch_size, entities.shape[1])).index_copy_(0, rows, entities)

        q = (learner_linear(query, self.query.weight, self.query.bias)
             if projected_query is None else projected_query)
        k = learner_linear(entities, self.key.weight, self.key.bias)
        if (
            _PACKED_ATTENTION_TRITON
            and segments is not None
            and (not padded or segments[2] > 0)
            and entities.device.type == "cuda"
            and entities.dtype == q.dtype == k.dtype == presence.dtype == torch.float32
            and not presence.requires_grad
            # Combined query projections have a strided row layout but
            # contiguous features. The kernel reads that view directly.
            and q.stride(1) == 1
            and all(t.is_contiguous() for t in (entities, k, presence))
        ):
            offsets, max_count, padding_bound = segments
            result = _FusedPackedAttention.apply(
                entities, q, k, presence, offsets, max_count, 1.0 / self.scale,
                padding_bound,
            )
            record_kernel_dispatch("packed_attention", entities.device)
            return result

        safe_indices = flat_indices.clamp_min(0) if padded else flat_indices
        rows = (safe_indices if int(slot_count) == 1 else torch.div(
            safe_indices, int(slot_count), rounding_mode="floor"
        )).to(dtype=torch.long)
        mask = torch.clamp(
            presence.to(dtype=entities.dtype),
            0.0,
            1.0,
        )
        scores = (
            torch.sum(
                q.index_select(0, rows) * k,
                dim=1,
            )
            / self.scale
        )
        masked_scores = scores + (1.0 - mask) * -10000.0

        if not padded and (slot_count == 1 or single_occupied):
            # CPU packing guarantees unique output rows. Preserve the
            # detached maximum and denominator clamp (including fractional
            # presence and score gradients), but avoid segmented reductions.
            exponentials = torch.exp(masked_scores - masked_scores.detach()) * mask
            weighted = (entities * exponentials.unsqueeze(1)
                        / exponentials.clamp_min(1.0e-6).unsqueeze(1))
            return entities.new_zeros(
                (batch_size, entities.shape[1])
            ).index_copy_(0, rows, weighted)

        # Sentinels must not participate in the segmented maximum. A
        # dummy key with a finite score could otherwise dominate a real key.
        valid = flat_indices >= 0 if padded else None
        if padded:
            masked_scores = masked_scores.masked_fill(~valid, float("-inf"))
            mask = mask.masked_fill(~valid, 0.0)
        maxima = masked_scores.new_full(
            (batch_size,),
            float("-inf"),
        )
        maxima.scatter_reduce_(
            0,
            rows,
            masked_scores.detach(),
            reduce="amax",
            include_self=True,
        )
        # The per-row maximum is only a numerical-stability shift. Detaching it
        # preserves the exact softmax gradient while keeping packed attention
        # independent of scatter-reduce backward behavior.
        shifted = masked_scores - maxima.index_select(0, rows)
        if padded:
            # Entirely empty rows have max=-inf. Avoid exp(NaN) even
            # though the sentinel would subsequently receive zero weight.
            shifted = torch.where(valid, shifted, torch.zeros_like(shifted))
        exponentials = torch.exp(shifted) * mask
        denominator = exponentials.new_zeros((batch_size,))
        denominator.index_add_(0, rows, exponentials)
        # The denominator is shared by all occupied slots in a row.
        # Reduce the unnormalized numerator first, then normalize once per
        # observation. Avoid gathering and dividing a weight for every entity.
        pooled = entities.new_zeros((batch_size, entities.shape[1]))
        pooled.index_add_(0, rows, entities * exponentials.unsqueeze(1))
        return pooled / denominator.clamp_min(1.0e-6).unsqueeze(1)


class _MaskedScalarPool(nn.Module):
    def __init__(self, entity_size: int) -> None:
        super().__init__()
        self.score = linear_layer(
            entity_size,
            1,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=1.0,
        )

    def forward(
        self,
        entities: torch.Tensor,
        presence: torch.Tensor,
    ) -> torch.Tensor:
        singleton = _pool_single_occupied_entity(entities, presence)
        if singleton is not None:
            return singleton

        if (entities.device.type=="cuda" and entities.shape[1]==1
                and entities.dtype==presence.dtype==torch.float32
                and not torch.onnx.is_in_onnx_export()
                and type(self.score) is nn.Linear and not presence.requires_grad):
            mask = presence[:,0].clamp(0.0,1.0)
            result = entities[:,0]*(mask/mask.clamp_min(1.0e-6)).unsqueeze(1)
            if torch.is_grad_enabled():
                result = _SingletonAttentionValue.apply(result,*self.score.parameters())
            return result
        scores = self.score(entities).squeeze(2)
        return _fixed_masked_pool(entities, scores, presence)


class _SmallWeaponSetGather(torch.autograd.Function):
    """Gather exact deduplicated weapons without a hot atomic scatter backward."""

    @staticmethod
    def forward(ctx, weapons, inverse):
        ctx.save_for_backward(inverse)
        ctx.rows = weapons.shape[0]
        # A one-element exact unique set has only index zero. The next
        # consumer concatenates the view, so a replicated gather is wasted.
        if ctx.rows == 1:
            return weapons.expand(inverse.numel(), -1)
        return weapons.index_select(0, inverse)

    @staticmethod
    def backward(ctx, grad):
        (inverse,) = ctx.saved_tensors
        # A duel can map thousands of observations to two weapon rows.
        # Scatter-add would contend for just 32 values per row. Reduce
        # each matching row instead, preserving every occurrence's gradient.
        if ctx.rows == 1:
            return grad.sum(dim=0, keepdim=True), None
        return torch.stack([
            torch.where(inverse[:, None] == row, grad, 0).sum(dim=0)
            for row in range(ctx.rows)
        ]), None


class BeesStructuredObservationEncoder(nn.Module):
    """Reshape the frozen Bees vector into shared semantic entity encoders."""

    def __init__(
        self,
        observation_specs,
        h_size: int,
        vis_encode_type,
        normalize: bool = False,
    ) -> None:
        super().__init__()
        self._bees = _is_bees_observation_specs(observation_specs)
        if not self._bees:
            self._fallback = _OriginalObservationEncoder(
                observation_specs,
                h_size,
                vis_encode_type,
                normalize,
            )
            self._total_enc_size = self._fallback.total_enc_size
            self._total_goal_enc_size = self._fallback.total_goal_enc_size
            return

        self._fallback = None
        self.normalize = normalize
        self.vector_input = VectorInput(BEES_OBSERVATION_SIZE, normalize=normalize)

        self.weapon_common_encoder = _mlp(
            OBSERVED_WEAPON_SIZE,
            WEAPON_COMMON_EMBED,
        )
        self.entity_weapon_pool = _MaskedScalarPool(WEAPON_COMMON_EMBED)
        self.entity_base_encoder = _mlp(ENTITY_BASE_SIZE, 64)
        self.entity_fuse = _mlp(64 + WEAPON_COMMON_EMBED, ENTITY_EMBED)

        self.self_encoder = _mlp(SELF_SIZE, SELF_EMBED)
        self.capability_encoder = _mlp(CAPABILITY_SIZE, 32)
        self.ally_communication_encoder = _mlp(4, 16)
        self.ally_fuse = _mlp(ENTITY_EMBED + 16, ENTITY_EMBED)

        self.self_weapon_specific_encoder = _mlp(13, 32)
        self.self_weapon_fuse = _mlp(
            WEAPON_COMMON_EMBED + 32,
            WEAPON_SLOT_EMBED,
        )

        self.ally_pool = _MaskedAttentionPool(SELF_EMBED, ENTITY_EMBED, 64)
        self.enemy_pool = _MaskedAttentionPool(SELF_EMBED, ENTITY_EMBED, 64)
        self.self_weapon_pool = _MaskedAttentionPool(
            SELF_EMBED,
            WEAPON_SLOT_EMBED,
            48,
        )

        self.mining_encoder = _mlp(MINING_SIZE, 48)
        self.map_object_encoder = _mlp(MAP_OBJECT_SIZE, 64)
        self.collision_encoder = _mlp(COLLISION_SIZE, 64)
        self.mining_pool = _MaskedAttentionPool(SELF_EMBED, 48, 32)
        self.map_object_pool = _MaskedAttentionPool(SELF_EMBED, 64, 48)
        self.collision_pool = _MaskedAttentionPool(SELF_EMBED, 64, 48)

        self.objective_encoder = _mlp(OBJECTIVE_SIZE, 32)
        self.navigation_encoder = _mlp(NAVIGATION_SIZE, 96)
        self.exploration_encoder = _mlp(EXPLORATION_SIZE, 64)
        self.tail_encoder = _mlp(1 + RESERVED_SIZE, 32)

        context_input_size = (
            SELF_EMBED
            + 32
            + ENTITY_EMBED
            + ENTITY_EMBED
            + ENTITY_EMBED
            + WEAPON_SLOT_EMBED
            + 48
            + 64
            + 64
            + 32
            + 96
            + 64
            + 32
        )
        self.context_fuse = _mlp(context_input_size, CONTEXT_SIZE)

        self._total_enc_size = (
            CONTEXT_SIZE + BEES_WEAPON_SLOTS * WEAPON_SLOT_EMBED + 1
        )
        self._total_goal_enc_size = 0
        self._processors = [self.vector_input]

    @property
    def processors(self):
        if self._fallback is not None:
            return self._fallback.processors
        return self._processors

    @property
    def embedding_sizes(self):
        if self._fallback is not None:
            return self._fallback.embedding_sizes
        return [self._total_enc_size]

    @property
    def total_enc_size(self) -> int:
        return self._total_enc_size

    @property
    def total_goal_enc_size(self) -> int:
        return self._total_goal_enc_size

    def update_normalization(self, buffer) -> None:
        if self._fallback is not None:
            self._fallback.update_normalization(buffer)
            return
        obs = ObsUtil.from_buffer(buffer, 1)
        values = torch.as_tensor(obs[0].to_ndarray())
        normalizer = self.vector_input.normalizer
        if normalizer is not None:
            values = values.to(
                device=normalizer.running_mean.device,
                dtype=normalizer.running_mean.dtype,
            )
        self.vector_input.update_normalization(values)

    def copy_normalization(self, other_encoder) -> None:
        if self._fallback is not None:
            target = (
                other_encoder._fallback
                if isinstance(other_encoder, BeesStructuredObservationEncoder)
                else other_encoder
            )
            self._fallback.copy_normalization(target)
            return
        if (
            isinstance(other_encoder, BeesStructuredObservationEncoder)
            and other_encoder._fallback is None
        ):
            self.vector_input.copy_normalization(other_encoder.vector_input)

    def get_goal_encoding(self, inputs):
        if self._fallback is not None:
            return self._fallback.get_goal_encoding(inputs)
        raise UnityTrainerException(
            "The Bees combat policy does not define goal-signal observations."
        )

    def _normalized_fixed_features(self, raw: torch.Tensor, compact=None):
        """Normalize the seven fixed feature ranges in one grouped operation.

        Variable entity slots intentionally remain unnormalized. Packing the
        fixed slices first preserves the existing subtraction, division and
        clamp order while avoiding seven separate groups of pointwise kernels.
        """
        ranges = _NORMALIZED_FIXED_RANGES
        normalizer = self.vector_input.normalizer
        sizes = [size for _, size in ranges]
        if normalizer is None:
            if compact is not None:
                return torch.split(compact, sizes, dim=1)
            return tuple(raw[:, start : start + size] for start, size in ranges)

        values = raw if compact is None else compact
        if (_PACKED_ATTENTION_TRITON and values.device.type == "cuda"
                and values.dtype == torch.float32 and values.ndim == 2
                and values.shape[0] >= (1 if _gpu_inference_plan_active() else 64)
                and not torch.onnx.is_in_onnx_export()
                and not values.requires_grad
                and all(t.device == values.device and t.is_contiguous() and not t.requires_grad
                        for t in (normalizer.running_mean,normalizer.running_variance,
                                  normalizer.normalization_steps))
                and normalizer.running_mean.dtype == normalizer.running_variance.dtype == torch.float32
                and normalizer.normalization_steps.numel() == 1):
            width = sum(sizes)
            first_end = SELF_SIZE + CAPABILITY_SIZE
            second_end = first_end + OBJECTIVE_SIZE + NAVIGATION_SIZE + EXPLORATION_SIZE + 1
            normalized = values.new_empty((values.shape[0],width))
            with torch.cuda.device(values.device):
                _fixed_normalize_forward[(triton.cdiv(values.shape[0],8),triton.cdiv(width,128))](
                    values,normalizer.running_mean,normalizer.running_variance,
                    normalizer.normalization_steps,normalized,values.shape[0],
                    width,*values.stride(),first_end,second_end,
                    OBJECTIVE_START-first_end,RESERVED_START-second_end,
                    compact is not None,8,128,num_warps=4,enable_fp_fusion=False)
            record_kernel_dispatch("fused_fixed_normalize",values.device)
            return torch.split(normalized,sizes,dim=1)

        packed = compact if compact is not None else torch.cat(
            [raw[:, start : start + size] for start, size in ranges],
            dim=1,
        )
        means = torch.cat(
            [normalizer.running_mean[start : start + size] for start, size in ranges]
        )
        variances = torch.cat(
            [
                normalizer.running_variance[start : start + size]
                for start, size in ranges
            ]
        )
        divisor = torch.sqrt(variances / normalizer.normalization_steps)
        normalized = torch.clamp((packed - means) / divisor, -5, 5)
        return torch.split(normalized, [size for _, size in ranges], dim=1)

    def _entity_weapon_embeddings(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        active_indices=None,
        self_common=None,
        active_padded=False,
        pool_slots=ENTITY_WEAPON_COUNT,
    ):
        batch = normalized.shape[0]
        entity_count = normalized.shape[1]
        self_embedding = None

        def encode_common(flat):
            nonlocal self_embedding
            if self_common is None:
                return self.weapon_common_encoder(flat)
            count = flat.shape[0]
            combined = self.weapon_common_encoder(torch.cat(
                (flat, self_common.reshape(-1, OBSERVED_WEAPON_SIZE)), dim=0
            ))
            self_embedding = combined[count:].reshape(
                *self_common.shape[:-1], WEAPON_COMMON_EMBED
            )
            return combined[:count]

        def result(pooled):
            pooled = pooled.reshape(batch, entity_count, WEAPON_COMMON_EMBED)
            return pooled if self_common is None else (pooled, self_embedding)
        weapons = normalized[:, :, ENTITY_BASE_SIZE:].reshape(
            batch,
            entity_count,
            ENTITY_WEAPON_COUNT,
            OBSERVED_WEAPON_SIZE,
        )
        raw_weapons = raw[:, :, ENTITY_BASE_SIZE:].reshape(
            batch,
            entity_count,
            ENTITY_WEAPON_COUNT,
            OBSERVED_WEAPON_SIZE,
        )
        if _use_dense_structured_path() and active_indices is None:
            weapon_count = _slot_limit(
                "entity_weapons",
                ENTITY_WEAPON_COUNT,
            )
            weapons = weapons[:, :, :weapon_count, :]
            raw_weapons = raw_weapons[:, :, :weapon_count, :]
            flat = weapons.reshape(-1, OBSERVED_WEAPON_SIZE)
            embedded = encode_common(flat).reshape(
                batch,
                entity_count,
                weapon_count,
                WEAPON_COMMON_EMBED,
            )
            presence = raw_weapons[:, :, :, 0]
            embedded = embedded * torch.clamp(
                presence,
                0.0,
                1.0,
            ).unsqueeze(3)
            pooled = self.entity_weapon_pool(
                embedded.reshape(
                    batch * entity_count,
                    weapon_count,
                    WEAPON_COMMON_EMBED,
                ),
                presence.reshape(batch * entity_count, weapon_count),
            )
            return result(pooled)

        flat = weapons.reshape(-1, OBSERVED_WEAPON_SIZE)
        flat_presence = torch.clamp(
            raw_weapons[:, :, :, 0].reshape(-1),
            0.0,
            1.0,
        )
        active = (
            active_indices.to(
                device=flat.device, dtype=torch.long, non_blocking=True
            )
            if active_indices is not None
            else torch.nonzero(flat_presence > 0.0, as_tuple=False).squeeze(1)
        )
        active_embedding = None
        if active.numel() > 0 or self_common is not None:
            safe = active.clamp_min(0) if active_padded else active
            selected = flat.index_select(0, safe)
            selected_presence = flat_presence.index_select(0, safe)
            if active_padded:
                valid = active >= 0
                selected = selected.masked_fill(~valid.unsqueeze(1), 0.0)
                selected_presence = selected_presence.masked_fill(~valid, 0.0)
            active_embedding = encode_common(selected) * selected_presence.unsqueeze(1)
            if (active_indices is not None and active.numel() * 2 <= flat.shape[0]
                    and flat.device.type == "cuda" and flat.dtype == torch.float32
                    and not torch.onnx.is_in_onnx_export()
                    and type(self.entity_weapon_pool.score) is nn.Linear):
                # Reduce sparse embeddings without expanding them to five
                # full-width weapon slots per entity. Only the scalar logits
                # need a dense layout to preserve the reference softmax,
                # including its denominator clamp and masked score bias.
                score = self.entity_weapon_pool.score
                if pool_slots==1:
                    # The dense softmax over one slot is exactly one.
                    # Retain the sparse path's zero-weight semantics for
                    # excluded slots and graph sentinels.
                    rows = torch.div(safe,ENTITY_WEAPON_COUNT,rounding_mode="floor")
                    mask = flat_presence.reshape(-1,ENTITY_WEAPON_COUNT)[:,0]
                    weights = mask/mask.clamp_min(1.0e-6)
                    first = safe.remainder(ENTITY_WEAPON_COUNT)==0
                    if active_padded:
                        first = first & valid
                    selected_weights = weights.index_select(0,rows).masked_fill(~first,0.0)
                    pooled = flat.new_zeros((batch*entity_count,WEAPON_COMMON_EMBED))
                    pooled = pooled.index_add(0,rows,active_embedding*selected_weights.unsqueeze(1))
                    if torch.is_grad_enabled():
                        pooled = _SingletonAttentionValue.apply(pooled,*score.parameters())
                    return result(pooled)
                logits = _bucket_linear(active_embedding, score.weight).reshape(-1)
                if active_padded:
                    logits = logits.masked_fill(~valid, 0.0)
                    dense_logits = flat_presence.new_zeros(flat_presence.shape).index_add(0, safe, logits)
                else:
                    dense_logits = flat_presence.new_zeros(flat_presence.shape).index_copy(0, safe, logits)
                if score.bias is not None:
                    dense_logits = dense_logits + score.bias
                mask = flat_presence.reshape(-1, ENTITY_WEAPON_COUNT)[:, :pool_slots]
                dense_logits = dense_logits.reshape(-1, ENTITY_WEAPON_COUNT)[:, :pool_slots]
                weights = torch.softmax(dense_logits + (1.0-mask)*-10000.0, dim=1)*mask
                weights = weights / weights.sum(dim=1, keepdim=True).clamp_min(1.0e-6)
                if pool_slots != ENTITY_WEAPON_COUNT:
                    weights = torch.nn.functional.pad(weights, (0, ENTITY_WEAPON_COUNT-pool_slots))
                selected_weights = weights.reshape(-1).index_select(0, safe)
                if active_padded:
                    selected_weights = selected_weights.masked_fill(~valid, 0.0)
                rows = torch.div(safe, ENTITY_WEAPON_COUNT, rounding_mode="floor")
                pooled = flat.new_zeros((batch * entity_count, WEAPON_COMMON_EMBED))
                pooled = pooled.index_add(0, rows, active_embedding * selected_weights.unsqueeze(1))
                return result(pooled)
        embedded_flat = flat.new_zeros((flat.shape[0], WEAPON_COMMON_EMBED))
        if active_embedding is not None:
            # Padded entries all reference a safe index but contribute zero.
            # index_copy would overwrite a real weapon at that index.
            if active_padded:
                embedded_flat = embedded_flat.index_add(0, safe, active_embedding)
            else:
                embedded_flat = embedded_flat.index_copy(0, safe, active_embedding)
        embedded = embedded_flat.reshape(
            batch,
            entity_count,
            ENTITY_WEAPON_COUNT,
            WEAPON_COMMON_EMBED,
        )
        presence = flat_presence.reshape(
            batch,
            entity_count,
            ENTITY_WEAPON_COUNT,
        )
        pooled = self.entity_weapon_pool(
            embedded.reshape(
                batch * entity_count,
                ENTITY_WEAPON_COUNT,
                WEAPON_COMMON_EMBED,
            )[:, :pool_slots],
            presence.reshape(batch * entity_count, ENTITY_WEAPON_COUNT)[:, :pool_slots],
        )
        return result(pooled)

    def _encode_entities(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        active_indices=None,
    ) -> torch.Tensor:
        if active_indices is not None:
            batch = normalized.shape[0]
            entity_count = normalized.shape[1]
            output = normalized.new_zeros(
                (batch * entity_count, ENTITY_EMBED)
            )
            if int(active_indices.numel()) == 0:
                return output.reshape(
                    batch,
                    entity_count,
                    ENTITY_EMBED,
                )
            flat_normalized = normalized.reshape(
                -1,
                normalized.shape[2],
            )
            flat_raw = raw.reshape(-1, raw.shape[2])
            active_normalized = flat_normalized.index_select(
                0,
                active_indices,
            )
            active_raw = flat_raw.index_select(0, active_indices)
            base = self.entity_base_encoder(
                active_normalized[:, :ENTITY_BASE_SIZE]
            )
            weapons = self._entity_weapon_embeddings(
                active_normalized.unsqueeze(1),
                active_raw.unsqueeze(1),
            )[:, 0, :]
            embedded = self.entity_fuse(
                torch.cat([base, weapons], dim=1)
            )
            presence = torch.clamp(
                active_raw[:, 0],
                0.0,
                1.0,
            ).unsqueeze(1)
            output = output.index_copy(
                0,
                active_indices,
                embedded * presence,
            )
            return output.reshape(
                batch,
                entity_count,
                ENTITY_EMBED,
            )

        if _use_dense_structured_path():
            base = self.entity_base_encoder(
                normalized[:, :, :ENTITY_BASE_SIZE]
            )
            weapons = self._entity_weapon_embeddings(normalized, raw)
            embedded = self.entity_fuse(torch.cat([base, weapons], dim=2))
            return embedded * torch.clamp(
                raw[:, :, 0],
                0.0,
                1.0,
            ).unsqueeze(2)

        batch = normalized.shape[0]
        entity_count = normalized.shape[1]
        presence = torch.clamp(raw[:, :, 0], 0.0, 1.0)
        flat_presence = presence.reshape(-1)
        active = torch.nonzero(flat_presence > 0.0, as_tuple=False).squeeze(1)
        output = normalized.new_zeros((batch * entity_count, ENTITY_EMBED))
        if active.numel() == 0:
            return output.reshape(batch, entity_count, ENTITY_EMBED)

        flat_normalized = normalized.reshape(-1, normalized.shape[2])
        flat_raw = raw.reshape(-1, raw.shape[2])
        active_normalized = flat_normalized.index_select(0, active)
        active_raw = flat_raw.index_select(0, active)
        base = self.entity_base_encoder(
            active_normalized[:, :ENTITY_BASE_SIZE]
        )
        weapons = self._entity_weapon_embeddings(
            active_normalized.unsqueeze(1),
            active_raw.unsqueeze(1),
        )[:, 0, :]
        embedded = self.entity_fuse(torch.cat([base, weapons], dim=1))
        embedded = embedded * flat_presence.index_select(
            0,
            active,
        ).unsqueeze(1)
        output = output.index_copy(0, active, embedded)
        return output.reshape(batch, entity_count, ENTITY_EMBED)

    def _encode_allies(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        active_indices=None,
    ):
        if active_indices is not None:
            batch = normalized.shape[0]
            ally_count = normalized.shape[1]
            presence = torch.clamp(raw[:, :, 0], 0.0, 1.0)
            output = normalized.new_zeros(
                (batch * ally_count, ENTITY_EMBED)
            )
            if int(active_indices.numel()) == 0:
                return (
                    output.reshape(
                        batch,
                        ally_count,
                        ENTITY_EMBED,
                    ),
                    presence,
                )

            flat_normalized = normalized.reshape(
                -1,
                normalized.shape[2],
            )
            flat_raw = raw.reshape(-1, raw.shape[2])
            active_normalized = flat_normalized.index_select(
                0,
                active_indices,
            )
            active_raw = flat_raw.index_select(0, active_indices)
            entity = self._encode_entities(
                active_normalized[
                    :,
                    :ENEMY_SIZE,
                ].unsqueeze(1),
                active_raw[
                    :,
                    :ENEMY_SIZE,
                ].unsqueeze(1),
            )[:, 0, :]
            communication = self.ally_communication_encoder(
                active_normalized[:, ENEMY_SIZE:ALLY_SIZE]
            )
            embedded = self.ally_fuse(
                torch.cat([entity, communication], dim=1)
            )
            embedded = embedded * torch.clamp(
                active_raw[:, 0],
                0.0,
                1.0,
            ).unsqueeze(1)
            output = output.index_copy(
                0,
                active_indices,
                embedded,
            )
            return (
                output.reshape(
                    batch,
                    ally_count,
                    ENTITY_EMBED,
                ),
                presence,
            )

        if _use_dense_structured_path():
            entity = self._encode_entities(
                normalized[:, :, :ENEMY_SIZE],
                raw[:, :, :ENEMY_SIZE],
            )
            communication = self.ally_communication_encoder(
                normalized[:, :, ENEMY_SIZE:ALLY_SIZE]
            )
            embedded = self.ally_fuse(
                torch.cat([entity, communication], dim=2)
            )
            presence = torch.clamp(raw[:, :, 0], 0.0, 1.0)
            return embedded * presence.unsqueeze(2), presence

        batch = normalized.shape[0]
        ally_count = normalized.shape[1]
        presence = torch.clamp(raw[:, :, 0], 0.0, 1.0)
        flat_presence = presence.reshape(-1)
        active = torch.nonzero(flat_presence > 0.0, as_tuple=False).squeeze(1)
        output = normalized.new_zeros((batch * ally_count, ENTITY_EMBED))
        if active.numel() == 0:
            return output.reshape(batch, ally_count, ENTITY_EMBED), presence

        flat_normalized = normalized.reshape(-1, normalized.shape[2])
        flat_raw = raw.reshape(-1, raw.shape[2])
        active_normalized = flat_normalized.index_select(0, active)
        active_raw = flat_raw.index_select(0, active)
        # These rows were selected using the ally presence mask above. Encode
        # them directly instead of scanning and scattering the same entity
        # presence a second time inside _encode_entities().
        entity, _ = self._encode_entity_rows(
            active_normalized[:, :ENEMY_SIZE],
            active_raw[:, :ENEMY_SIZE],
        )
        communication = self.ally_communication_encoder(
            active_normalized[:, ENEMY_SIZE:ALLY_SIZE]
        )
        embedded = self.ally_fuse(
            torch.cat([entity, communication], dim=1)
        )
        embedded = embedded * flat_presence.index_select(
            0,
            active,
        ).unsqueeze(1)
        output = output.index_copy(0, active, embedded)
        return output.reshape(batch, ally_count, ENTITY_EMBED), presence

    def _encode_self_weapons(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        common_embedding=None,
        command_state=None,
    ) -> torch.Tensor:
        if command_state is None:
            command_state = raw.new_zeros((*raw.shape[:2], 3))
        if _use_dense_structured_path():
            if common_embedding is None:
                common_embedding = self.weapon_common_encoder(
                    self._self_weapon_common(normalized)
                )
            specific = torch.stack(
                [
                    normalized[:, :, 2],
                    normalized[:, :, 3],
                    normalized[:, :, 7],
                    normalized[:, :, 8],
                    normalized[:, :, 9],
                    normalized[:, :, 10],
                    normalized[:, :, 11],
                    normalized[:, :, 12],
                    normalized[:, :, 13],
                    normalized[:, :, 14],
                ],
                dim=2,
            )
            specific_embedding = self.self_weapon_specific_encoder(torch.cat((specific, command_state), dim=2))
            embedded = self.self_weapon_fuse(
                torch.cat([common_embedding, specific_embedding], dim=2)
            )
            return embedded * torch.clamp(
                raw[:, :, 0],
                0.0,
                1.0,
            ).unsqueeze(2)

        batch = normalized.shape[0]
        weapon_count = normalized.shape[1]
        presence = torch.clamp(raw[:, :, 0], 0.0, 1.0)
        flat_presence = presence.reshape(-1)
        active = torch.nonzero(flat_presence > 0.0, as_tuple=False).squeeze(1)
        output = normalized.new_zeros((batch * weapon_count, WEAPON_SLOT_EMBED))
        if active.numel() == 0:
            return output.reshape(batch, weapon_count, WEAPON_SLOT_EMBED)

        flat = normalized.reshape(-1, SELF_WEAPON_SIZE)
        active_values = flat.index_select(0, active)
        common = active_values[:, [0, 1, 4, 5, 6]]
        specific = torch.cat((active_values[:, [2, 3, 7, 8, 9, 10, 11, 12, 13, 14]],
                              command_state.reshape(-1, 3).index_select(0, active)), dim=1)
        common_embedding = self.weapon_common_encoder(common)
        specific_embedding = self.self_weapon_specific_encoder(specific)
        embedded = self.self_weapon_fuse(
            torch.cat([common_embedding, specific_embedding], dim=1)
        )
        embedded = embedded * flat_presence.index_select(
            0,
            active,
        ).unsqueeze(1)
        output = output.index_copy(0, active, embedded)
        return output.reshape(batch, weapon_count, WEAPON_SLOT_EMBED)

    @staticmethod
    def _self_weapon_common(values):
        return torch.stack([values[:, :, i] for i in (0, 1, 4, 5, 6)], dim=2)

    def _encode_entity_rows(
        self,
        active_normalized: torch.Tensor,
        active_raw: torch.Tensor,
        weapon_plan=None,
        self_common=None,
    ):
        if int(active_normalized.shape[0]) == 0:
            result = (
                active_normalized.new_zeros((0, ENTITY_EMBED)),
                active_normalized.new_zeros((0,)),
            )
            if self_common is not None:
                return (*result, self.weapon_common_encoder(self_common))
            return result
        base = self.entity_base_encoder(
            active_normalized[:, :ENTITY_BASE_SIZE]
        )
        # Reuse only raw, bit-identical weapon sets within this forward call.
        # The gather accumulates every occurrence's gradient into the same
        # learned weapon encoder/pool; no encoding survives an optimizer step.
        # Non-deduplicated plans must save work relative to the *trimmed*
        # dense path, not the full five-slot ABI. For example, one occupied
        # slot in a one-weapon duel is already a compact dense projection.
        pool_slots = ENTITY_WEAPON_COUNT
        if isinstance(weapon_plan, Mapping) and "unique" not in weapon_plan:
            pool_slots = _slot_limit("entity_weapons", ENTITY_WEAPON_COUNT)
            if (active_normalized.device.type != "cuda"
                    or active_normalized.dtype != torch.float32
                    or weapon_plan["active"].numel()*2 > active_normalized.shape[0]*pool_slots):
                weapon_plan = None
        if (
            isinstance(weapon_plan, Mapping)
            and int(weapon_plan.get("input_rows", -1))
            == int(active_normalized.shape[0])
            and not active_normalized.requires_grad
            and not active_raw.requires_grad
        ):
            unique = weapon_plan.get("unique")
            inverse = None
            if unique is not None:
                unique = unique.to(device=active_normalized.device, dtype=torch.long,
                                   non_blocking=True)
                inverse = weapon_plan["inverse"].to(
                    device=active_normalized.device, dtype=torch.long, non_blocking=True)
            weapon_result = self._entity_weapon_embeddings(
                (active_normalized if unique is None else active_normalized.index_select(0, unique)).unsqueeze(1),
                (active_raw if unique is None else active_raw.index_select(0, unique)).unsqueeze(1),
                active_indices=weapon_plan["active"],
                self_common=self_common,
                active_padded=bool(weapon_plan.get("active_padded", False)),
                pool_slots=pool_slots,
            )
        else:
            inverse = None
            weapon_result = self._entity_weapon_embeddings(
                active_normalized.unsqueeze(1),
                active_raw.unsqueeze(1),
                self_common=self_common,
            )
        if self_common is not None:
            weapons, self_embedding = weapon_result
        else:
            weapons = weapon_result
        weapons = weapons[:, 0, :]
        if inverse is not None:
            if (torch.is_grad_enabled() and weapons.requires_grad
                    and weapons.device.type == "cuda"
                    and weapons.shape[0] in (1, 2)
                    and inverse.numel() >= 1024):
                weapons = _SmallWeaponSetGather.apply(weapons, inverse)
            else:
                weapons = weapons.index_select(0, inverse)
        embedded = self.entity_fuse(
            torch.cat([base, weapons], dim=1)
        )
        presence = torch.clamp(
            active_raw[:, 0],
            0.0,
            1.0,
        )
        result = (embedded * presence.unsqueeze(1), presence)
        return result if self_common is None else (*result, self_embedding)

    def _encode_entities_packed(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        active_indices: torch.Tensor,
        *, padded=False,
    ):
        if int(active_indices.numel()) == 0:
            return (
                normalized.new_zeros(
                    (0, ENTITY_EMBED)
                ),
                normalized.new_zeros((0,)),
            )
        active_normalized = _gather_occupied_slots(normalized, active_indices, padded=padded)
        active_raw = (active_normalized if raw is normalized else
                      _gather_occupied_slots(raw, active_indices, padded=padded))
        return self._encode_entity_rows(active_normalized, active_raw)

    def _encode_allies_packed(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        active_indices: torch.Tensor,
        *, padded=False,
    ):
        if int(active_indices.numel()) == 0:
            return (
                normalized.new_zeros(
                    (0, ENTITY_EMBED)
                ),
                normalized.new_zeros((0,)),
            )

        active_normalized = _gather_occupied_slots(normalized, active_indices, padded=padded)
        active_raw = (active_normalized if raw is normalized else
                      _gather_occupied_slots(raw, active_indices, padded=padded))
        entity, presence = self._encode_entity_rows(
            active_normalized[:, :ENEMY_SIZE],
            active_raw[:, :ENEMY_SIZE],
        )
        communication = self.ally_communication_encoder(
            active_normalized[:, ENEMY_SIZE:ALLY_SIZE]
        )
        embedded = self.ally_fuse(
            torch.cat([entity, communication], dim=1)
        )
        return embedded * presence.unsqueeze(1), presence

    def _encode_set_packed(
        self,
        normalized: torch.Tensor,
        raw: torch.Tensor,
        encoder,
        output_size: int,
        active_indices: torch.Tensor,
        *, padded=False,
    ):
        if int(active_indices.numel()) == 0:
            return (
                normalized.new_zeros(
                    (0, int(output_size))
                ),
                normalized.new_zeros((0,)),
            )
        selected = _gather_occupied_slots(normalized, active_indices, padded=padded)
        if raw is normalized:
            presence = selected[:, 0].clamp(0.0, 1.0)
        else:
            presence = _gather_occupied_slots(raw[:, :, :1], active_indices, padded=padded)[:, 0].clamp(0.0, 1.0)
        embedded = encoder(selected)
        return embedded * presence.unsqueeze(1), presence

    def _encode_set(
        self,
        normalized,
        raw,
        encoder,
        output_size: int,
        active_indices=None,
    ):
        presence = torch.clamp(raw[:, :, 0], 0.0, 1.0)
        if active_indices is not None:
            batch = normalized.shape[0]
            slot_count = normalized.shape[1]
            output = normalized.new_zeros(
                (batch * slot_count, output_size)
            )
            if int(active_indices.numel()) > 0:
                flat = normalized.reshape(
                    -1,
                    normalized.shape[2],
                )
                embedded = encoder(
                    flat.index_select(0, active_indices)
                )
                flat_presence = presence.reshape(-1)
                embedded = embedded * flat_presence.index_select(
                    0,
                    active_indices,
                ).unsqueeze(1)
                output = output.index_copy(
                    0,
                    active_indices,
                    embedded,
                )
            return (
                output.reshape(batch, slot_count, output_size),
                presence,
            )

        if _use_dense_structured_path():
            embedded = encoder(normalized)
            return embedded * presence.unsqueeze(2), presence

        batch = normalized.shape[0]
        slot_count = normalized.shape[1]
        flat_presence = presence.reshape(-1)
        active = torch.nonzero(flat_presence > 0.0, as_tuple=False).squeeze(1)
        output = normalized.new_zeros((batch * slot_count, output_size))
        if active.numel() > 0:
            flat = normalized.reshape(-1, normalized.shape[2])
            embedded = encoder(flat.index_select(0, active))
            embedded = embedded * flat_presence.index_select(
                0,
                active,
            ).unsqueeze(1)
            output = output.index_copy(0, active, embedded)
        return output.reshape(batch, slot_count, output_size), presence

    def forward(self, inputs):
        if self._fallback is not None:
            return self._fallback(inputs)
        if len(inputs) != 1:
            raise UnityTrainerException(
                "Bees structured policy expects exactly one vector observation."
            )

        raw = inputs[0]
        scope_plan = (_training_packed_entity_plan(raw) or {}).get(
            _TRAINING_PACKED_ENTITY_SCOPE.get(), {}
        )
        features = scope_plan.get("features")
        if raw.shape[1] != BEES_OBSERVATION_SIZE and (
            features is None or raw.shape[1] != 1
        ):
            raise UnityTrainerException(
                "Bees structured policy received an unexpected observation size."
            )

        fixed_features = self._normalized_fixed_features(
            raw, None if features is None else features["fixed"]
        )
        weapon_raw = (features["self_weapons"] if features is not None else raw[
            :, SELF_WEAPON_START:SELF_WEAPON_START + BEES_WEAPON_SLOTS * SELF_WEAPON_SIZE
        ].reshape(-1, BEES_WEAPON_SLOTS, SELF_WEAPON_SIZE))
        full_weapon_raw = weapon_raw
        weapon_limit = (_learner_self_weapon_limit(raw) if features is not None
                        else BEES_WEAPON_SLOTS)
        if weapon_limit<BEES_WEAPON_SLOTS:
            weapon_raw = weapon_raw[:,:weapon_limit]
        self_common_embedding = None
        graph_padded = bool(scope_plan.get("graph_padded", False))

        # Variable slots are already emitted as bounded semantic features by Unity.
        # Feed those raw values to the shared encoders so an identical entity or weapon
        # has identical encoder inputs regardless of which absolute slot it occupies.
        # Running normalization is applied only to the fixed-position global state
        # channels that the structured encoder actually consumes normalized.
        self_obs = fixed_features[0]
        self_embedding = self.self_encoder(self_obs)
        projected_queries = {}
        if (raw.device.type == "cuda" and raw.dtype == torch.float32
                and (torch.is_grad_enabled() or
                     ((features is not None or _gpu_inference_plan_active()) and raw.shape[0]>=64))
                and not torch.onnx.is_in_onnx_export()):
            # Compact no-grad critic batches also share this FP32 projection.
            # All pools read the same query input. Select only participating
            # packed families, preserving grad=None for wholly absent pools.
            candidates = (
                ("allies", self.ally_pool, ALLY_COUNT),
                ("enemies", self.enemy_pool, ENEMY_COUNT),
                ("mining", self.mining_pool, MINING_COUNT),
                ("map_objects", self.map_object_pool, MAP_OBJECT_COUNT),
                ("collisions", self.collision_pool, COLLISION_COUNT),
                ("self_weapons", self.self_weapon_pool, BEES_WEAPON_SLOTS),
            )
            layers = []
            for name, pool, full_count in candidates:
                entry = scope_plan.get(name)
                if (name != "self_weapons" and isinstance(entry, Mapping)
                        and int(entry.get("batch_size", -1)) == raw.shape[0]
                        and int(entry.get("slot_count", -1)) == _slot_limit(name, full_count)
                        and isinstance(entry.get("active"), torch.Tensor)
                        and (not entry["active"].numel() or
                             (_gpu_inference_plan_active() and graph_padded
                              and not torch.is_grad_enabled() and entry.get("single_occupied")))):
                    continue
                layers.append((name, pool.query))
            if len(layers) > 1 and all(type(layer) is nn.Linear and layer.bias is not None
                                       for _, layer in layers):
                # All participating query projections are aligned and
                # have the same row count; concatenate before the GEMM
                # in either precision. Attention scores still use FP32.
                combined = learner_linear(
                    self_embedding,
                    torch.cat([layer.weight for _, layer in layers]),
                    torch.cat([layer.bias for _, layer in layers]),
                )
                projected_queries = dict(zip(
                    [name for name, _ in layers],
                    combined.split([layer.out_features for _, layer in layers], dim=1),
                ))

        # Delay compatible occupied families until both independent inputs
        # are available. Ineligible or absent families retain their original
        # path and never participate in a new trainable projection.
        pending_pools = {}
        def packed_pool(name,pool,query,entities,indices,slots,presence,**kwargs):
            segments = kwargs.get("segments")
            q = kwargs.get("projected_query")
            if (_PACKED_ATTENTION_TRITON and entities.device.type=="cuda"
                    and not (_gpu_inference_plan_active() and kwargs.get("padded")
                             and kwargs.get("single_occupied") and not torch.is_grad_enabled())
                    and segments is not None and segments[1]>0
                    and (not kwargs.get("padded") or segments[2]>0)
                    and entities.shape[0]>0 and q is not None
                    and entities.dtype==q.dtype==presence.dtype==torch.float32
                    and not presence.requires_grad and q.stride(1)==1
                    and entities.is_contiguous() and presence.is_contiguous()):
                k = learner_linear(entities,pool.key.weight,pool.key.bias)
                if k.dtype==torch.float32 and k.is_contiguous():
                    pending_pools[name] = (entities,q,k,presence,segments,1.0/pool.scale)
                    return None
            return pool.forward_packed(query,entities,indices,slots,presence,**kwargs)

        capability, objective, tail = _group_fixed_encoders(
            (self.capability_encoder, self.objective_encoder, self.tail_encoder),
            (fixed_features[1], fixed_features[2],
             torch.cat((fixed_features[5], fixed_features[6]), dim=1)),
        )

        parent_raw = None if features is not None else raw[:, PARENT_START : PARENT_START + PARENT_SIZE].reshape(
            -1, 1, PARENT_SIZE
        )
        parent_norm = parent_raw

        ally_count = _slot_limit("allies", ALLY_COUNT)
        ally_raw = None if features is not None else raw[
            :, ALLY_START : ALLY_START + ALLY_COUNT * ALLY_SIZE,
        ].reshape(-1, ALLY_COUNT, ALLY_SIZE)[:, :ally_count, :]
        ally_norm = ally_raw
        ally_active, ally_single, ally_segments = _packed_training_slots(
            "allies",
            raw.shape[0],
            ally_count,
            raw,
        )

        enemy_count = _slot_limit("enemies", ENEMY_COUNT)
        enemy_raw = None if features is not None else raw[
            :, ENEMY_START : ENEMY_START + ENEMY_COUNT * ENEMY_SIZE,
        ].reshape(-1, ENEMY_COUNT, ENEMY_SIZE)[:, :enemy_count, :]
        enemy_norm = enemy_raw
        enemy_active, enemy_single, enemy_segments = _packed_training_slots(
            "enemies",
            raw.shape[0],
            enemy_count,
            raw,
        )

        # Parent, ally-core and enemy rows all use exactly the same shared entity
        # encoder. During packed training, execute that shared network once on one
        # larger batch instead of launching the same small MLP stack three times.
        # The split/fusion below reproduces the existing per-family computation.
        if ally_active is not None and enemy_active is not None:
            batch_size = int(raw.shape[0])
            parent_active, _, _ = _packed_training_slots(
                "parent", batch_size, 1, raw
            )
            if parent_active is None:
                if features is not None:
                    raise RuntimeError("Compact parent features require their packed plan.")
                parent_active = torch.nonzero(
                    parent_raw[:, 0, 0] > 0.0, as_tuple=False
                ).squeeze(1)

            # Variable entity features are already normalized by Unity.
            # Gather each occupied row once; reuse the ally rows for its
            # communication encoder instead of selecting them a third time.
            ally_rows = (features["allies"] if features is not None else
                         _gather_occupied_slots(ally_raw, ally_active, padded=graph_padded))
            parts = [
                features["parent"] if features is not None else
                    _gather_occupied_slots(parent_raw, parent_active, padded=graph_padded),
                ally_rows[:, :ENEMY_SIZE],
                features["enemies"] if features is not None else
                    _gather_occupied_slots(enemy_raw, enemy_active, padded=graph_padded),
            ]
            part_sizes = [int(part.shape[0]) for part in parts]
            occupied_parts = [part for part in parts if part.shape[0] > 0]
            if occupied_parts:
                merged = (occupied_parts[0] if len(occupied_parts) == 1
                          else torch.cat(occupied_parts, dim=0))
                # Both weapon families use identical five-feature inputs
                # and the same learned MLP. Batch their linear operations
                # together; retain the separate pooling and self-specific
                # heads. Restrict this to the dense-gradient self path.
                self_common = (
                    self._self_weapon_common(weapon_raw)
                    if _use_dense_structured_path() and not torch.onnx.is_in_onnx_export()
                    else None
                )
                encoded = self._encode_entity_rows(
                    merged, merged,
                    weapon_plan=scope_plan.get("entity_weapon_sets"),
                    self_common=self_common,
                )
                if self_common is not None:
                    merged_entities, merged_presence, self_common_embedding = encoded
                else:
                    merged_entities, merged_presence = encoded
            else:
                merged_entities = raw.new_zeros((0, ENTITY_EMBED))
                merged_presence = raw.new_zeros((0,))

            parent_size, ally_size, enemy_size = part_sizes
            offset = 0

            parent = raw.new_zeros(
                (batch_size, ENTITY_EMBED)
            )
            if parent_size:
                parent_values = merged_entities[
                    offset : offset + parent_size
                ]
                if graph_padded:
                    parent = parent.index_add(0, parent_active.clamp_min(0), parent_values)
                else:
                    parent = parent.index_copy(0, parent_active, parent_values)
            offset += parent_size

            ally_entity = merged_entities[
                offset : offset + ally_size
            ]
            ally_presence = merged_presence[
                offset : offset + ally_size
            ]
            if ally_size:
                communication = self.ally_communication_encoder(
                    ally_rows[:, ENEMY_SIZE:ALLY_SIZE]
                )
                ally_embedding = self.ally_fuse(
                    torch.cat(
                        [ally_entity, communication],
                        dim=1,
                    )
                )
                ally_embedding = (
                    ally_embedding
                    * ally_presence.unsqueeze(1)
                )
            else:
                ally_embedding = raw.new_zeros(
                    (0, ENTITY_EMBED)
                )
            allies = packed_pool("allies",self.ally_pool,
                self_embedding,
                ally_embedding,
                ally_active,
                ally_count,
                ally_presence,
                single_occupied=ally_single,
                segments=ally_segments,
                padded=graph_padded,
                projected_query=projected_queries.get("allies"),
            )
            offset += ally_size

            enemy_embedding = merged_entities[
                offset : offset + enemy_size
            ]
            enemy_presence = merged_presence[
                offset : offset + enemy_size
            ]
            enemies = packed_pool("enemies",self.enemy_pool,
                self_embedding,
                enemy_embedding,
                enemy_active,
                enemy_count,
                enemy_presence,
                single_occupied=enemy_single,
                segments=enemy_segments,
                padded=graph_padded,
                projected_query=projected_queries.get("enemies"),
            )
        else:
            if features is not None:
                raise RuntimeError("Compact entity features require their packed plan.")
            parent = self._encode_entities(
                parent_norm,
                parent_raw,
            )[:, 0, :]

            if ally_active is not None:
                ally_embedding, ally_presence = (
                    self._encode_allies_packed(
                        ally_norm,
                        ally_raw,
                        ally_active,
                        padded=graph_padded,
                    )
                )
                allies = packed_pool("allies",self.ally_pool,
                    self_embedding,
                    ally_embedding,
                    ally_active,
                    ally_count,
                    ally_presence,
                    single_occupied=ally_single,
                    segments=ally_segments,
                    padded=graph_padded,
                    projected_query=projected_queries.get("allies"),
                )
            else:
                ally_embedding, ally_presence = self._encode_allies(
                    ally_norm,
                    ally_raw,
                )
                allies = self.ally_pool(
                    self_embedding,
                    ally_embedding,
                    ally_presence,
                    projected_query=projected_queries.get("allies"),
                )

            if enemy_active is not None:
                enemy_embedding, enemy_presence = (
                    self._encode_entities_packed(
                        enemy_norm,
                        enemy_raw,
                        enemy_active,
                        padded=graph_padded,
                    )
                )
                enemies = packed_pool("enemies",self.enemy_pool,
                    self_embedding,
                    enemy_embedding,
                    enemy_active,
                    enemy_count,
                    enemy_presence,
                    single_occupied=enemy_single,
                    segments=enemy_segments,
                    padded=graph_padded,
                    projected_query=projected_queries.get("enemies"),
                )
            else:
                enemy_embedding = self._encode_entities(
                    enemy_norm,
                    enemy_raw,
                )
                enemy_presence = torch.clamp(
                    enemy_raw[:, :, 0],
                    0.0,
                    1.0,
                )
                enemies = self.enemy_pool(
                    self_embedding,
                    enemy_embedding,
                    enemy_presence,
                    projected_query=projected_queries.get("enemies"),
                )

        # The first fifteen formerly reserved tail channels are slot-local
        # command x/y and firing-in-progress. Use raw bounded values in both
        # dense and compact paths, exactly like the existing weapon features.
        command_tail = (features["fixed"][:, -RESERVED_SIZE:] if features is not None
                        else raw[:, RESERVED_START:RESERVED_START + RESERVED_SIZE])
        command_state = command_tail[:, :3 * BEES_WEAPON_SLOTS].reshape(
            -1,BEES_WEAPON_SLOTS,3)[:,:weapon_limit]
        weapon_embeddings = self._encode_self_weapons(
            weapon_raw,
            weapon_raw,
            common_embedding=self_common_embedding,
            command_state=command_state,
        )
        if weapon_limit<BEES_WEAPON_SLOTS:
            weapon_embeddings = torch.nn.functional.pad(
                weapon_embeddings,(0,0,0,BEES_WEAPON_SLOTS-weapon_limit))
        # Preserve the full masked softmax and five-slot policy ABI. The
        # omitted embeddings are exactly the zeros the old MLP produced.
        weapon_presence = torch.clamp(full_weapon_raw[:,:,0],0.0,1.0)
        weapon_pool = self.self_weapon_pool(
            self_embedding,
            weapon_embeddings,
            weapon_presence,
            projected_query=projected_queries.get("self_weapons"),
        )

        mining_count = _slot_limit("mining", MINING_COUNT)
        mining_raw = None if features is not None else raw[
            :,
            MINING_START : MINING_START + MINING_COUNT * MINING_SIZE,
        ].reshape(-1, MINING_COUNT, MINING_SIZE)[:, :mining_count, :]
        mining_norm = mining_raw
        mining_active, mining_single, mining_segments = _packed_training_slots(
            "mining",
            raw.shape[0],
            mining_count,
            raw,
        )
        if features is not None:
            if mining_active is None:
                raise RuntimeError("Compact mining features require their packed plan.")
            selected = features["mining"]
            if selected.shape[0]:
                mining_presence = selected[:, 0].clamp(0.0, 1.0)
                mining_entities = self.mining_encoder(selected) * mining_presence.unsqueeze(1)
            else:
                mining_entities = selected.new_zeros((0, 48))
                mining_presence = selected.new_zeros((0,))
        elif mining_active is not None:
            mining_entities, mining_presence = (
                self._encode_set_packed(
                    mining_norm,
                    mining_raw,
                    self.mining_encoder,
                    48,
                    mining_active,
                    padded=graph_padded,
                )
            )
        if mining_active is not None:
            mining = self.mining_pool.forward_packed(
                self_embedding,
                mining_entities,
                mining_active,
                mining_count,
                mining_presence,
                single_occupied=mining_single,
                segments=mining_segments,
                padded=graph_padded,
                projected_query=projected_queries.get("mining"),
            )
        else:
            mining_entities, mining_presence = self._encode_set(
                mining_norm,
                mining_raw,
                self.mining_encoder,
                48,
            )
            mining = self.mining_pool(
                self_embedding,
                mining_entities,
                mining_presence,
                projected_query=projected_queries.get("mining"),
            )

        map_count = _slot_limit("map_objects", MAP_OBJECT_COUNT)
        map_raw = None if features is not None else raw[
            :,
            MAP_OBJECT_START :
            MAP_OBJECT_START + MAP_OBJECT_COUNT * MAP_OBJECT_SIZE,
        ].reshape(-1, MAP_OBJECT_COUNT, MAP_OBJECT_SIZE)[:, :map_count, :]
        map_norm = map_raw
        map_active, map_single, map_segments = _packed_training_slots(
            "map_objects",
            raw.shape[0],
            map_count,
            raw,
        )
        if features is not None:
            if map_active is None:
                raise RuntimeError("Compact map_objects features require their packed plan.")
            selected = features["map_objects"]
            if selected.shape[0]:
                map_presence = selected[:, 0].clamp(0.0, 1.0)
                map_entities = self.map_object_encoder(selected) * map_presence.unsqueeze(1)
            else:
                map_entities = selected.new_zeros((0, 64))
                map_presence = selected.new_zeros((0,))
        elif map_active is not None:
            map_entities, map_presence = (
                self._encode_set_packed(
                    map_norm,
                    map_raw,
                    self.map_object_encoder,
                    64,
                    map_active,
                    padded=graph_padded,
                )
            )
        if map_active is not None:
            map_objects = packed_pool("map_objects",self.map_object_pool,
                self_embedding,
                map_entities,
                map_active,
                map_count,
                map_presence,
                single_occupied=map_single,
                segments=map_segments,
                padded=graph_padded,
                projected_query=projected_queries.get("map_objects"),
            )
        else:
            map_entities, map_presence = self._encode_set(
                map_norm,
                map_raw,
                self.map_object_encoder,
                64,
            )
            map_objects = self.map_object_pool(
                self_embedding,
                map_entities,
                map_presence,
                projected_query=projected_queries.get("map_objects"),
            )

        collision_count = _slot_limit(
            "collisions",
            COLLISION_COUNT,
        )
        collision_raw = None if features is not None else raw[
            :,
            COLLISION_START :
            COLLISION_START + COLLISION_COUNT * COLLISION_SIZE,
        ].reshape(-1, COLLISION_COUNT, COLLISION_SIZE)[:, :collision_count, :]
        collision_norm = collision_raw
        collision_active, collision_single, collision_segments = _packed_training_slots(
            "collisions",
            raw.shape[0],
            collision_count,
            raw,
        )
        if features is not None:
            if collision_active is None:
                raise RuntimeError("Compact collisions features require their packed plan.")
            selected = features["collisions"]
            if selected.shape[0]:
                collision_presence = selected[:, 0].clamp(0.0, 1.0)
                collision_entities = self.collision_encoder(selected) * collision_presence.unsqueeze(1)
            else:
                collision_entities = selected.new_zeros((0, 64))
                collision_presence = selected.new_zeros((0,))
        elif collision_active is not None:
            collision_entities, collision_presence = (
                self._encode_set_packed(
                    collision_norm,
                    collision_raw,
                    self.collision_encoder,
                    64,
                    collision_active,
                    padded=graph_padded,
                )
            )
        if collision_active is not None:
            collisions = packed_pool("collisions",self.collision_pool,
                self_embedding,
                collision_entities,
                collision_active,
                collision_count,
                collision_presence,
                single_occupied=collision_single,
                segments=collision_segments,
                padded=graph_padded,
                projected_query=projected_queries.get("collisions"),
            )
        else:
            collision_entities, collision_presence = self._encode_set(
                collision_norm,
                collision_raw,
                self.collision_encoder,
                64,
            )
            collisions = self.collision_pool(
                self_embedding,
                collision_entities,
                collision_presence,
                projected_query=projected_queries.get("collisions"),
            )

        pooled = {}
        for first,second in (("allies","enemies"),("map_objects","collisions")):
            if first not in pending_pools or second not in pending_pools:
                continue
            x0,q0,k0,p0,(o0,s0,pad0),scale0 = pending_pools[first]
            x1,q1,k1,p1,(o1,s1,pad1),scale1 = pending_pools[second]
            if (x0.shape[1]==x1.shape[1] and q0.shape==q1.shape and scale0==scale1):
                pooled[first],pooled[second] = _PairedPackedAttention.apply(
                    x0,q0,k0,p0,o0,x1,q1,k1,p1,o1,s0,s1,scale0,pad0,pad1)
                del pending_pools[first],pending_pools[second]
                record_kernel_dispatch("paired_packed_attention",x0.device)
        for name,(x,q,k,p,(offsets,max_count,padding),scale) in pending_pools.items():
            pooled[name] = _FusedPackedAttention.apply(x,q,k,p,offsets,max_count,scale,padding)
            record_kernel_dispatch("packed_attention",x.device)
        allies = pooled.get("allies",allies)
        enemies = pooled.get("enemies",enemies)
        map_objects = pooled.get("map_objects",map_objects)
        collisions = pooled.get("collisions",collisions)

        navigation = self.navigation_encoder(
            fixed_features[3]
        )
        exploration = self.exploration_encoder(
            fixed_features[4]
        )
        context = self.context_fuse(
            torch.cat(
                [
                    self_embedding,
                    capability,
                    parent,
                    allies,
                    enemies,
                    weapon_pool,
                    mining,
                    map_objects,
                    collisions,
                    objective,
                    navigation,
                    exploration,
                    tail,
                ],
                dim=1,
            )
        )

        faction = features["faction"] if features is not None else raw[:, FACTION_INDEX : FACTION_INDEX + 1]
        return torch.cat(
            [
                context,
                weapon_embeddings.reshape(
                    -1,
                    BEES_WEAPON_SLOTS * WEAPON_SLOT_EMBED,
                ),
                faction,
            ],
            dim=1,
        )


class BeesStructuredNetworkBody(nn.Module):
    """A single structured actor encoder and trunk shared by Bee and Human ships."""

    def __init__(
        self,
        observation_specs,
        network_settings,
        encoded_act_size: int = 0,
    ) -> None:
        super().__init__()
        self._bees = _is_bees_observation_specs(observation_specs)
        if not self._bees:
            self._fallback = _OriginalNetworkBody(
                observation_specs,
                network_settings,
                encoded_act_size=encoded_act_size,
            )
            self.normalize = self._fallback.normalize
            self.use_lstm = self._fallback.use_lstm
            self.h_size = self._fallback.h_size
            self.m_size = self._fallback.m_size
            self.observation_encoder = self._fallback.observation_encoder
            self.processors = self._fallback.processors
            return

        if encoded_act_size != 0:
            raise UnityTrainerException(
                "Bees structured actor does not support encoded action inputs."
            )
        if network_settings.memory is not None:
            raise UnityTrainerException(
                "Bees structured actor is feed-forward; recurrent memory is not part of policy ABI v28."
            )
        if int(network_settings.hidden_units) != FACTION_TRUNK_SIZE:
            raise UnityTrainerException(
                "Bees policy ABI v28 requires hidden_units=128."
            )

        self._fallback = None
        self.normalize = network_settings.normalize
        self.use_lstm = False
        self.h_size = int(network_settings.hidden_units)
        self.m_size = 0
        self.observation_encoder = BeesStructuredObservationEncoder(
            observation_specs,
            self.h_size,
            network_settings.vis_encode_type,
            self.normalize,
        )
        self.processors = self.observation_encoder.processors
        # The faction bit must reach the shared policy rather than merely
        # selecting which of two independent branches receives an observation.
        self.trunk = LinearEncoder(
            CONTEXT_SIZE + 1,
            network_settings.num_layers,
            self.h_size,
        )
        # Preserve ML-Agents' existing linear initialization and SiLU activations.
        # LayerNorm before each SiLU prevents negative pre-activation saturation
        # from cutting off gradients to the structured observation encoders.
        normalized_layers = []
        for layer in self.trunk.seq_layers:
            normalized_layers.append(layer)
            if isinstance(layer, nn.Linear):
                normalized_layers.append(nn.LayerNorm(self.h_size))
        self.trunk.seq_layers = nn.Sequential(*normalized_layers)

    @property
    def memory_size(self) -> int:
        if self._fallback is not None:
            return self._fallback.memory_size
        return 0

    def update_normalization(self, buffer) -> None:
        if self._fallback is not None:
            self._fallback.update_normalization(buffer)
            return

        obs = ObsUtil.from_buffer(buffer, 1)
        raw = obs[0].to_ndarray()
        if raw.shape[0] == 0:
            return
        vector_input = self.observation_encoder.vector_input
        values = torch.as_tensor(raw)
        if vector_input.normalizer is not None:
            values = values.to(
                device=vector_input.normalizer.running_mean.device,
                dtype=vector_input.normalizer.running_mean.dtype,
            )
        vector_input.update_normalization(values)

    def copy_normalization(self, other_network) -> None:
        if self._fallback is not None:
            target = (
                other_network._fallback
                if isinstance(other_network, BeesStructuredNetworkBody)
                else other_network
            )
            self._fallback.copy_normalization(target)
            return
        if (
            isinstance(other_network, BeesStructuredNetworkBody)
            and other_network._fallback is None
        ):
            self.observation_encoder.copy_normalization(
                other_network.observation_encoder
            )

    def forward(
        self,
        inputs,
        actions: Optional[torch.Tensor] = None,
        memories: Optional[torch.Tensor] = None,
        sequence_length: int = 1,
    ):
        if self._fallback is not None:
            return self._fallback(
                inputs,
                actions=actions,
                memories=memories,
                sequence_length=sequence_length,
            )

        def encode(subset_inputs, scope):
            token = set_training_packed_entity_scope(scope)
            try:
                structured = self.observation_encoder(subset_inputs)
            finally:
                reset_training_packed_entity_scope(token)
            context = structured[:, :CONTEXT_SIZE]
            weapon_end = CONTEXT_SIZE + BEES_WEAPON_SLOTS * WEAPON_SLOT_EMBED
            weapons = structured[:, CONTEXT_SIZE:weapon_end]
            faction = structured[:, weapon_end : weapon_end + 1]
            encoded = learner_linear_encoder(self.trunk, torch.cat([context, faction], dim=1))
            return torch.cat([encoded, weapons, faction], dim=1)

        # Both factions use the same encoder, trunk and action heads. Their
        # faction bit is an ordinary input, not a selector of parameters.
        # The full packed plan already describes every row in original order.
        # Do not gather, encode and scatter separate faction sub-batches.
        return encode(inputs, "full"), memories


class _BatchedFireDist(CategoricalDistInstance):
    """One normal ML-Agents categorical branch backed by a shared softmax."""

    def __init__(self, logits, probs, slot):
        # CategoricalDistInstance computes softmax in its constructor. The
        # five equal-width branches have already been normalized together.
        nn.Module.__init__(self)
        self.logits = logits[:, slot, :]
        self.probs = probs[:, slot, :]
        self.batched_probs = probs
        self.slot = slot


class _PrecomputedCategoricalDist(CategoricalDistInstance):
    def __init__(self, logits, probs):
        nn.Module.__init__(self)
        self.logits = logits
        self.probs = probs


class BeesStructuredActionModel(_OriginalActionModel):
    """One faction-conditioned set of action heads, shared across Bee and Human."""

    def __init__(
        self,
        hidden_size: int,
        action_spec,
        conditional_sigma: bool = False,
        tanh_squash: bool = False,
        deterministic: bool = False,
    ) -> None:
        if not _is_bees_action_spec(action_spec):
            if (int(action_spec.continuous_size) == 16 and
                    tuple(int(n) for n in action_spec.discrete_branches) == (2,) * 5 + (5,)):
                raise UnityTrainerException("Bees v26 Cartesian action layout is incompatible with v27 circular aiming. Rebuild the Unity player and start a new checkpoint lineage.")
            super().__init__(
                hidden_size,
                action_spec,
                conditional_sigma=conditional_sigma,
                tanh_squash=tanh_squash,
                deterministic=deterministic,
            )
            self._bees = False
            return

        nn.Module.__init__(self)
        self._bees = True
        self.encoding_size = hidden_size
        self.action_spec = action_spec
        self.clip_action = not tanh_squash
        self._deterministic = deterministic

        # The faction bit conditions all shared action heads, including each
        # weapon slot, rather than selecting faction-specific weights.
        global_input_size = FACTION_TRUNK_SIZE + 1
        weapon_input_size = global_input_size + WEAPON_SLOT_EMBED
        self.movement = GaussianDistribution(
            global_input_size,
            2,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        self.communication = GaussianDistribution(
            global_input_size,
            4,
            conditional_sigma=conditional_sigma,
            tanh_squash=tanh_squash,
        )
        from bees_circular_aim import CircularWeaponAimHead
        if tanh_squash:
            raise ValueError("Circular Bees aiming requires ML-Agents' clip-and-scale action contract.")
        self.weapon_aim = CircularWeaponAimHead(weapon_input_size)
        self.weapon_fire = linear_layer(
            weapon_input_size,
            2,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=0.1,
            bias_init=Initialization.Zero,
        )
        self.special = linear_layer(
            global_input_size,
            5,
            kernel_init=Initialization.KaimingHeNormal,
            kernel_gain=0.1,
            bias_init=Initialization.Zero,
        )

    def inference_packed_output(self, inputs, masks):
        # Rollout-only fast path. PPO, ONNX, CPU and unsupported vendor
        # distributions retain their existing ActionModel implementation.
        if (not _PACKED_ATTENTION_TRITON or not self._bees
                or not self.clip_action or not torch.is_inference_mode_enabled()
                or not _gpu_inference_plan_active() or inputs.device.type!="cuda"
                or inputs.dtype!=torch.float32 or masks is None
                or masks.shape!=(inputs.shape[0],25) or masks.stride(1)!=1
                or masks.dtype!=torch.float32 or not inputs.shape[0]
                or torch.onnx.is_in_onnx_export()):
            return None
        from bees_mlagents_ppo_compat import (
            ACTION_ENTROPY_EPSILON, _POLICY_DIMENSION_MASK_STATE,
        )
        from mlagents.trainers.torch_entities.distributions import EPSILON
        from bees_circular_aim import MixedAimContinuousDistribution
        if (EPSILON!=ACTION_ENTROPY_EPSILON or
                getattr(_POLICY_DIMENSION_MASK_STATE,"mask",None) is not None):
            return None
        dists = self._get_dists(inputs,masks)
        mixed = dists.continuous
        if (type(mixed) is not MixedAimContinuousDistribution
                or type(mixed.movement) is not GaussianDistInstance
                or type(mixed.communication) is not GaussianDistInstance
                or mixed.angle_scale!=3.0 or len(dists.discrete)!=11):
            return None
        params = (mixed.movement.mean,mixed.movement.std,mixed.aim.location,
                  mixed.aim.concentration,mixed.communication.mean,mixed.communication.std)
        rows = int(inputs.shape[0])
        if any(t.shape!=(rows,w) or t.dtype!=torch.float32 or t.device!=inputs.device
               or t.stride(1)!=1 for t,w in zip(params,(2,2,5,5,4,4))):
            return None
        fire = getattr(dists.discrete[0],"batched_probs",None)
        special = dists.discrete[-1].probs
        if (fire is None or fire.shape!=(rows,10,2) or not fire.is_contiguous()
                or special.shape!=(rows,5) or not special.is_contiguous()
                or fire.dtype!=torch.float32 or special.dtype!=torch.float32
                or not all(getattr(d,"batched_probs",None) is fire and
                           getattr(d,"slot",None)==i for i,d in enumerate(dists.discrete[:-1]))):
            return None
        # Let PyTorch allocate fresh Philox counter ranges on every graph
        # replay. No host seed, repeated random numbers or device-wide sync.
        normal = inputs if self._deterministic else torch.randn(
            (rows,6),dtype=torch.float32,device=inputs.device)
        uniform = inputs if self._deterministic else torch.rand(
            (rows,16),dtype=torch.float32,device=inputs.device)
        output = inputs.new_empty((rows,56))
        _inference_action_output[(rows,)](
            *params,fire,special,masks,normal,uniform,output,
            *(t.stride(0) for t in params),masks.stride(0),self._deterministic,
            math.pi,EPSILON,math.log(math.sqrt(2.0*math.pi)),
            2.0*math.pi*math.e,math.log(2.0),num_warps=1,enable_fp_fusion=False)
        return output

    def _sample_action(self, dists):
        # One independent categorical draw per branch with batched tensor
        # sampling. Avoid general multinomial launches during inference.
        # Keep the vendor path for export, recurrent/unrelated policies and
        # gradient-bearing callers.
        if (not self._bees or torch.is_grad_enabled()
                or torch.onnx.is_in_onnx_export() or dists.continuous is None
                or dists.discrete is None
                or len(dists.discrete)!=len(BEES_DISCRETE_BRANCHES)):
            return super()._sample_action(dists)
        probs = getattr(dists.discrete[0],"batched_probs",None)
        if (probs is None
                or not (probs.device.type=="cuda" or
                        (probs.device.type=="cpu" and _cpu_inference_plan_active()
                         and torch.is_inference_mode_enabled()))
                or probs.shape[1:]!=(2*BEES_WEAPON_SLOTS,2)
                or not all(getattr(dist,"batched_probs",None) is probs
                           and getattr(dist,"slot",None)==slot
                           for slot,dist in enumerate(dists.discrete[:-1]))):
            return super()._sample_action(dists)
        from mlagents.trainers.torch_entities.agent_action import AgentAction
        if self._deterministic:
            continuous = dists.continuous.deterministic_sample()
            binary = probs.argmax(dim=-1)
            special = dists.discrete[-1].deterministic_sample()
        elif probs.device.type=="cpu":
            # Keep the vendor continuous and special samplers. Sample the
            # ten masked binary branches together, retaining probability
            # validation and exact zero/one behavior.
            continuous = dists.continuous.sample()
            binary = torch.bernoulli(probs[...,1]).long()
            special = dists.discrete[-1].sample()
        else:
            # Independent inverse-CDF draws avoid multinomial's general
            # sampling machinery and host-side distribution validation in
            # a captured graph. Gaussian std is positive by construction.
            mixed = dists.continuous
            movement = mixed.movement.mean + mixed.movement.std*torch.randn_like(mixed.movement.mean)
            communication = (mixed.communication.mean +
                             mixed.communication.std*torch.randn_like(mixed.communication.mean))
            continuous = torch.cat((movement,mixed.angle_scale*mixed.aim.sample(),communication),dim=-1)
            binary = (torch.rand_like(probs[...,0]) >= probs[...,0]).long()
            special_probs = dists.discrete[-1].probs
            cumulative = special_probs.cumsum(dim=-1)
            uniform = torch.rand_like(special_probs[:,:1])*cumulative[:,-1:]
            special = (uniform >= cumulative).sum(dim=-1,keepdim=True)
            special = special.clamp_max(special_probs.shape[-1]-1)
            # FP32 cumulative rounding at the upper endpoint must never
            # select a zero-probability (masked) category.
            special = torch.where(special_probs.gather(1,special)>0,special,
                                  special_probs.argmax(dim=-1,keepdim=True))
        discrete = [part.unsqueeze(1) for part in binary.unbind(dim=1)]
        discrete.append(special)
        return AgentAction(continuous,discrete)

    @staticmethod
    def _masked_logits(
        logits: torch.Tensor,
        allow_mask: torch.Tensor,
    ) -> torch.Tensor:
        block_mask = -1.0 * allow_mask + 1.0
        return logits * allow_mask - 1.0e8 * block_mask

    def _get_dists(self, inputs: torch.Tensor, masks: torch.Tensor):
        if not self._bees:
            return super()._get_dists(inputs, masks)

        global_encoding = inputs[:, :FACTION_TRUNK_SIZE]
        weapon_start = FACTION_TRUNK_SIZE
        weapon_end = weapon_start + BEES_WEAPON_SLOTS * WEAPON_SLOT_EMBED
        weapon_embeddings = inputs[:, weapon_start:weapon_end].reshape(
            -1,
            BEES_WEAPON_SLOTS,
            WEAPON_SLOT_EMBED,
        )
        faction = inputs[:, weapon_end : weapon_end + 1]
        shared_input = torch.cat([global_encoding, faction], dim=1)

        if masks is None:
            masks = torch.ones(
                (inputs.shape[0], sum(BEES_DISCRETE_BRANCHES)),
                dtype=inputs.dtype,
                device=inputs.device,
            )

        from bees_circular_aim import CircularAimDistribution, MixedAimContinuousDistribution, cartesian_location
        projected_std = getattr(GaussianDistribution.forward, "_bees_projected_std", None)
        gaussian_heads = (self.movement, self.communication)
        global_layers = (self.movement.mu, self.communication.mu, self.special)
        weapon_layers = (self.weapon_aim.location, self.weapon_aim.concentration_logits,
                         self.weapon_aim.change_logits, self.weapon_fire)
        packed_heads = (
            (inputs.device.type == "cuda" or
             (inputs.device.type == "cpu" and _cpu_inference_plan_active()
              and torch.is_inference_mode_enabled() and not torch.is_grad_enabled()))
            and inputs.dtype == torch.float32
            and not torch.onnx.is_in_onnx_export()
            and projected_std is not None
            and all(type(dist) is GaussianDistribution and not dist.conditional_sigma
                    for dist in gaussian_heads)
            and all(type(layer) is nn.Linear and layer.bias is not None
                    for layer in (*global_layers, *weapon_layers))
        )
        if packed_heads:
            # Factor the shared weapon features out of all seven head outputs,
            # including the new state-dependent precision and binary gate.
            global_width = FACTION_TRUNK_SIZE + 1
            signature = None
            cached = None
            if inputs.device.type == "cpu":
                # Rollout weights are immutable between snapshot activations.
                # Never reuse a projection after parameter replacement or an
                # in-place update. Inference tensors lack version counters.
                parameters = tuple(p for layer in (*global_layers, *weapon_layers)
                                   for p in (layer.weight, layer.bias))
                if not any(torch.is_inference(p) for p in parameters):
                    signature = tuple((id(p), p.data_ptr(), p._version) for p in parameters)
                    cached = getattr(self, "_bees_cpu_action_projection", None)
            if cached is not None and cached[0] == signature:
                global_weight, global_bias, local_weight = cached[1]
            else:
                weapon_weight = torch.cat([layer.weight for layer in weapon_layers], dim=0)
                global_weight = torch.cat(
                    [layer.weight for layer in global_layers] + [weapon_weight[:, :global_width]], dim=0
                )
                global_bias = torch.cat([layer.bias for layer in (*global_layers, *weapon_layers)])
                local_weight = weapon_weight[:, global_width:]
                if signature is not None:
                    local_weight = local_weight.contiguous()
                    self._bees_cpu_action_projection = (signature, (global_weight, global_bias, local_weight))
            movement_mean, communication_mean, special_logits, weapon_global = (
                learner_linear(shared_input, global_weight, global_bias)
                .split((2, 4, 5, 7), dim=1)
            )
            weapon_limit = _learner_self_weapon_limit(inputs)
            local_embeddings = (weapon_embeddings[:,:weapon_limit]
                                if weapon_limit<BEES_WEAPON_SLOTS else weapon_embeddings)
            weapon_local = learner_linear(local_embeddings,local_weight)
            if weapon_limit<BEES_WEAPON_SLOTS:
                # The omitted bias-free local projections are zero.
                # Global logits still supply every inactive action branch.
                weapon_local = torch.nn.functional.pad(
                    weapon_local,(0,0,0,BEES_WEAPON_SLOTS-weapon_limit))
            location, concentration, change, fire = (
                weapon_local + weapon_global.unsqueeze(1)
            ).split((2, 1, 2, 2), dim=2)
            concentration = concentration.squeeze(-1)
            if (_PACKED_ATTENTION_TRITON and location.device.type=="cuda"
                    and location.shape[0]>=(1 if _gpu_inference_plan_active() else 64)
                    and location.dtype==concentration.dtype==torch.float32):
                loc,rho = _CircularParameters.apply(location,concentration)
                aim = CircularAimDistribution.from_parameters(loc,rho)
                record_kernel_dispatch("fused_circular_parameters",location.device)
            else:
                aim = CircularAimDistribution(cartesian_location(location), concentration)
            movement_std, communication_std = projected_std(
                gaussian_heads, torch.cat((movement_mean, communication_mean), dim=1)
            ).split((2, 4), dim=1)
            movement = GaussianDistInstance(movement_mean, movement_std)
            communication = GaussianDistInstance(communication_mean, communication_std)
        else:
            movement = self.movement(shared_input)
            communication = self.communication(shared_input)
            special_logits = self.special(shared_input)
            weapon_input = torch.cat(
                (shared_input.unsqueeze(1).expand(-1, BEES_WEAPON_SLOTS, -1),
                 weapon_embeddings), dim=2
            )
            aim, change = self.weapon_aim(weapon_input)
            fire = self.weapon_fire(weapon_input)
        continuous = MixedAimContinuousDistribution(movement, aim, communication)
        # Branch order is five fire, five retain/change, then special.
        weapon_logits = torch.cat((fire, change), dim=1)
        fire_mask_width = 2 * 2 * BEES_WEAPON_SLOTS
        weapon_masks = masks[:, :fire_mask_width].reshape(
            inputs.shape[0], 2 * BEES_WEAPON_SLOTS, 2
        )
        if (_PACKED_ATTENTION_TRITON and weapon_logits.device.type=="cuda"
                and weapon_logits.dtype==special_logits.dtype==masks.dtype==torch.float32
                and weapon_logits.is_contiguous() and not masks.requires_grad
                and weapon_logits.shape[0]>=(1 if _gpu_inference_plan_active() else 64)
                and not torch.onnx.is_in_onnx_export()):
            masked_logits,special_masked,probs,special_probs = _MaskedCategoricalSoftmax.apply(
                weapon_logits,special_logits,masks)
            record_kernel_dispatch("fused_categorical_mask_softmax",weapon_logits.device)
            discrete = [_BatchedFireDist(masked_logits,probs,slot)
                        for slot in range(2*BEES_WEAPON_SLOTS)]
            discrete.append(_PrecomputedCategoricalDist(special_masked,special_probs))
            return DistInstances(continuous,discrete)

        masked_logits = self._masked_logits(weapon_logits, weapon_masks)
        if torch.onnx.is_in_onnx_export():
            discrete = [CategoricalDistInstance(masked_logits[:, slot, :])
                        for slot in range(2 * BEES_WEAPON_SLOTS)]
        else:
            probs = torch.softmax(masked_logits, dim=-1)
            discrete = [_BatchedFireDist(masked_logits, probs, slot)
                        for slot in range(2 * BEES_WEAPON_SLOTS)]
        special_size = BEES_DISCRETE_BRANCHES[-1]
        special_allow = masks[
            :,
            fire_mask_width : fire_mask_width + special_size,
        ]
        discrete.append(
            CategoricalDistInstance(
                self._masked_logits(
                    special_logits,
                    special_allow,
                )
            )
        )
        return DistInstances(continuous, discrete)


def install_structured_policy():
    """Install the exact-shape Bees structured actor/encoder patch."""

    global _INSTALLED_STATE
    if _INSTALLED_STATE is not None:
        return None

    import mlagents.trainers.torch_entities.action_model as action_model_module
    import mlagents.trainers.torch_entities.networks as networks_module

    state = (
        networks_module.ObservationEncoder,
        networks_module.NetworkBody,
        networks_module.ActionModel,
        action_model_module.ActionModel,
    )
    networks_module.ObservationEncoder = BeesStructuredObservationEncoder
    networks_module.NetworkBody = BeesStructuredNetworkBody
    networks_module.ActionModel = BeesStructuredActionModel
    action_model_module.ActionModel = BeesStructuredActionModel
    _INSTALLED_STATE = state
    return state


def restore_structured_policy(state=None) -> None:
    """Restore upstream ML-Agents network classes."""

    global _INSTALLED_STATE
    installed = _INSTALLED_STATE
    if installed is None:
        return
    originals = state or installed

    import mlagents.trainers.torch_entities.action_model as action_model_module
    import mlagents.trainers.torch_entities.networks as networks_module

    (
        networks_module.ObservationEncoder,
        networks_module.NetworkBody,
        networks_module.ActionModel,
        action_model_module.ActionModel,
    ) = originals
    _INSTALLED_STATE = None
