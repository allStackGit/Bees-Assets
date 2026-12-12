"""Opt-in FP32 Triton kernels for Bees PPO.

These kernels deliberately retain the reference PyTorch fallbacks. A
hardware-qualified job may request them with BEES_LEARNER_FUSED_LOSSES=1.
Targets and masks are immutable; only current log probabilities and
Gaussian parameters receive gradients.
"""
from __future__ import annotations

import math
import os

from mlagents.torch_utils import torch
from bees_hub_live_metrics import record_kernel_dispatch

REQUESTED = os.environ.get("BEES_LEARNER_FUSED_LOSSES") == "1"
if REQUESTED:
    try:
        import triton
        import triton.language as tl
    except ImportError:
        triton = None
else:
    triton = None

BLOCK = 256


if triton is not None:
    # Batch extents and scheduled clipping bounds are launch arguments, not
    # compile-time constants. Otherwise changing the minibatch or epsilon
    # can trigger a new kernel compilation in the learner's hot path.
    @triton.jit(do_not_specialize=["N", "LOW", "HIGH"])
    def _policy_forward(LOGP, OLD, ADV, MASK, DIM, SAMPLE, PART_LOSS,
                        PART_MASS, DERIV, N, D: tl.constexpr,
                        LOW, HIGH, COEFFICIENTS, DYNAMIC: tl.constexpr,
                        HAS_SAMPLE: tl.constexpr, HAS_GLOBAL_MASS: tl.constexpr, B: tl.constexpr):
        i = tl.program_id(0) * B + tl.arange(0, B)
        valid = i < N
        row = i // D
        lp = tl.load(LOGP+i, valid, 0.0)
        old = tl.load(OLD+i, valid, 0.0)
        adv = tl.load(ADV+row, valid, 0.0)
        weight = tl.load(MASK+row, valid, 0).to(tl.float32) * tl.load(DIM+i, valid, 0.0)
        if HAS_SAMPLE:
            weight = weight * tl.load(SAMPLE+row, valid, 0.0)
        ratio = tl.exp(lp-old)
        # Compute the bounds on the host before conversion to FP32, as in
        # the reference torch.clamp, rather than rounding epsilon first.
        if DYNAMIC:
            low = tl.load(COEFFICIENTS)
            high = tl.load(COEFFICIENTS+1)
        else:
            low = LOW
            high = HIGH
        clipped = tl.minimum(tl.maximum(ratio, low), high)
        a = ratio*adv
        b = clipped*adv
        # torch.minimum splits the upstream gradient equally on a tie.
        # torch.clamp includes both endpoints in its derivative.
        choose_a = tl.where(a < b, 1.0, tl.where(a == b, 0.5, 0.0))
        choose_b = tl.where(b < a, 1.0, tl.where(a == b, 0.5, 0.0))
        inside = ((ratio >= low) & (ratio <= high)).to(tl.float32)
        derivative = -(choose_a + choose_b*inside)*adv*ratio*weight
        loss = -tl.minimum(a, b)*weight
        # Retain NaN propagation rather than treating nonfinite log ratios
        # as masked successes.
        bad = (a != a) | (b != b)
        loss = tl.where(bad, a+b, loss)
        derivative = tl.where(bad, a+b, derivative)
        tl.store(DERIV+i, derivative, valid)
        tl.store(PART_LOSS+tl.program_id(0), tl.sum(tl.where(valid, loss, 0.0), 0))
        if not HAS_GLOBAL_MASS:
            tl.store(PART_MASS+tl.program_id(0), tl.sum(tl.where(valid, weight, 0.0), 0))

    @triton.jit(do_not_specialize=["ROWS", "BLOCKS", "EPS"])
    def _value_forward(VALUES, OLD, BASELINES, OLD_BASELINES, RETURNS, WEIGHT, PART, DERIV,
                       ROWS, HEADS: tl.constexpr, BLOCKS,
                       EPS, COEFFICIENTS, DYNAMIC: tl.constexpr,
                       SINGLE_HEAD: tl.constexpr, B: tl.constexpr):
        if DYNAMIC:
            epsilon = tl.load(COEFFICIENTS+2)
        else:
            epsilon = EPS
        block = tl.program_id(0)
        head = tl.program_id(1)
        role = tl.program_id(2)
        i = block*B + tl.arange(0, B)
        valid = i < ROWS
        offset = (role*HEADS+head)*ROWS+i
        if SINGLE_HEAD:
            # The normal Bees extrinsic-only trainer already owns separate
            # contiguous predictions and targets. Read those directly.
            if role == 0:
                pred = tl.load(VALUES+i, valid, 0.0)
                old = tl.load(OLD+i, valid, 0.0)
            else:
                pred = tl.load(BASELINES+i, valid, 0.0)
                old = tl.load(OLD_BASELINES+i, valid, 0.0)
        else:
            pred = tl.load(VALUES+offset, valid, 0.0)
            old = tl.load(OLD+offset, valid, 0.0)
        target = tl.load(RETURNS+head*ROWS+i, valid, 0.0)
        weight = tl.load(WEIGHT+i, valid, 0.0)
        change = pred-old
        clipped = old+tl.minimum(tl.maximum(change, -epsilon), epsilon)
        da = target-pred
        db = target-clipped
        a = da*da
        b = db*db
        choose_a = tl.where(a > b, 1.0, tl.where(a == b, 0.5, 0.0))
        choose_b = tl.where(b > a, 1.0, tl.where(a == b, 0.5, 0.0))
        inside = ((change >= -epsilon) & (change <= epsilon)).to(tl.float32)
        derivative = -2.0*(choose_a*da+choose_b*db*inside)*weight
        loss = tl.maximum(a, b)*weight
        bad = (a != a) | (b != b)
        loss = tl.where(bad, a+b, loss)
        derivative = tl.where(bad, a+b, derivative)
        tl.store(DERIV+offset, derivative, valid)
        tl.store(PART+(role*HEADS+head)*BLOCKS+block, tl.sum(tl.where(valid, loss, 0.0), 0))

    @triton.jit(do_not_specialize=["N"])
    def _gaussian_forward(MEAN, STD, ACTION, ACTIVE, LOGP, ENT,
                          N, EPS: tl.constexpr,
                          C: tl.constexpr, LOG_C: tl.constexpr, B: tl.constexpr):
        i = tl.program_id(0)*B + tl.arange(0, B)
        valid = i < N
        mu = tl.load(MEAN+i, valid, 0.0)
        std = tl.load(STD+i, valid, 1.0)
        act = tl.load(ACTION+i, valid, 0.0)
        mask = tl.load(ACTIVE+i, valid, 0.0)
        var = std*std
        delta = act-mu
        logp = -(delta*delta)/(2.0*var+EPS)-tl.log(std+EPS)-LOG_C
        ent = 0.5*tl.log(C*var+EPS)
        tl.store(LOGP+i, logp*mask, valid)
        tl.store(ENT+i, ent*mask, valid)

    @triton.jit(do_not_specialize=["N"])
    def _gaussian_backward(MEAN, STD, ACTION, ACTIVE, DLOGP, DENT, DMU, DSTD,
                           N, EPS: tl.constexpr,
                           C: tl.constexpr, B: tl.constexpr):
        i = tl.program_id(0)*B + tl.arange(0, B)
        valid = i < N
        mu = tl.load(MEAN+i, valid, 0.0)
        std = tl.load(STD+i, valid, 1.0)
        act = tl.load(ACTION+i, valid, 0.0)
        mask = tl.load(ACTIVE+i, valid, 0.0)
        dl = tl.load(DLOGP+i, valid, 0.0)*mask
        de = tl.load(DENT+i, valid, 0.0)*mask
        var = std*std
        delta = act-mu
        denom = 2.0*var+EPS
        # Match the ordinary autograd chain through the variance term.
        dvar = (dl*(delta*delta)/denom)/denom*2.0 + de*0.5/(C*var+EPS)*C
        tl.store(DMU+i, dl*2.0*delta/denom, valid)
        tl.store(DSTD+i, dvar*(2.0*std)-dl/(std+EPS), valid)


    @triton.jit(do_not_specialize=["ROWS"])
    def _mixed_continuous_stats(MM, MS, LOC, RHO, CM, CS, ACTION, ACTIVE, ENT_ACTIVE,
                                LOGP, ENT, DLOGP, DENT,
                                DMM, DMS, DLOC, DRHO, DCM, DCS, DENT_ACTIVE,
                                ROWS, MM_STRIDE: tl.constexpr, MS_STRIDE: tl.constexpr,
                                LOC_STRIDE: tl.constexpr, RHO_STRIDE: tl.constexpr,
                                CM_STRIDE: tl.constexpr, CS_STRIDE: tl.constexpr,
                                ACT_STRIDE: tl.constexpr, A_STRIDE: tl.constexpr,
                                E_STRIDE: tl.constexpr,
                                EPS: tl.constexpr, C: tl.constexpr, LOG_C: tl.constexpr,
                                HALF_PI: tl.constexpr, LOG_TWO: tl.constexpr,
                                BACKWARD: tl.constexpr, R: tl.constexpr):
        # Three role tiles avoid per-element role branches and the large
        # concatenated mean/std intermediates. Each row writes the original
        # movement / circular angle / communication ordering.
        row = tl.program_id(0)*R + tl.arange(0, R)
        col = tl.arange(0, 8)
        role = tl.program_id(1)
        if role == 0:
            width = 2
            offset = 0
        elif role == 1:
            width = 5
            offset = 2
        else:
            width = 4
            offset = 7
        valid = (row[:, None]<ROWS) & (col[None,:]<width)
        out_index = row[:,None]*11+offset+col[None,:]
        a = tl.load(ACTION+row[:,None]*ACT_STRIDE+offset+col[None,:], valid, 0.0)
        mask = tl.load(ACTIVE+row[:,None]*A_STRIDE+offset+col[None,:], valid, 0.0)
        emask = tl.load(ENT_ACTIVE+row[:,None]*E_STRIDE+offset+col[None,:], valid, 0.0)
        if BACKWARD:
            dl = tl.load(DLOGP+out_index, valid, 0.0)*mask
            de_raw = tl.load(DENT+out_index, valid, 0.0)
            de = de_raw*emask
        if role == 1:
            location = tl.load(LOC+row[:,None]*LOC_STRIDE+col[None,:], valid, 0.0)
            rho = tl.load(RHO+row[:,None]*RHO_STRIDE+col[None,:], valid, 0.0)
            half = (a/3.0-location)*HALF_PI
            sine = tl.sin(half)
            s2 = sine*sine
            diff = 1.0-rho
            denominator = diff*diff+4.0*rho*s2
            normalizer = tl.log(diff)+tl.log(1.0+rho)
            entropy = LOG_TWO+normalizer
            if BACKWARD:
                dn = -1.0/diff+1.0/(1.0+rho)
                dd = -2.0*diff+4.0*s2
                dloc = dl*(8.0*HALF_PI*rho*sine*tl.cos(half))/denominator
                drho = (dl+de)*dn-dl*dd/denominator
                tl.store(DLOC+row[:,None]*5+col[None,:], dloc, valid)
                tl.store(DRHO+row[:,None]*5+col[None,:], drho, valid)
            else:
                logp = normalizer-LOG_TWO-tl.log(denominator)
        else:
            if role == 0:
                mean = tl.load(MM+row[:,None]*MM_STRIDE+col[None,:], valid, 0.0)
                std = tl.load(MS+row[:,None]*MS_STRIDE+col[None,:], valid, 1.0)
            else:
                mean = tl.load(CM+row[:,None]*CM_STRIDE+col[None,:], valid, 0.0)
                std = tl.load(CS+row[:,None]*CS_STRIDE+col[None,:], valid, 1.0)
            var = std*std
            delta = a-mean
            denominator = 2.0*var+EPS
            entropy = 0.5*tl.log(C*var+EPS)
            if BACKWARD:
                dvar = (dl*(delta*delta)/denominator)/denominator*2.0+de*0.5/(C*var+EPS)*C
                dmean = dl*2.0*delta/denominator
                dstd = dvar*(2.0*std)-dl/(std+EPS)
                if role == 0:
                    tl.store(DMM+row[:,None]*2+col[None,:], dmean, valid)
                    tl.store(DMS+row[:,None]*2+col[None,:], dstd, valid)
                else:
                    tl.store(DCM+row[:,None]*4+col[None,:], dmean, valid)
                    tl.store(DCS+row[:,None]*4+col[None,:], dstd, valid)
            else:
                logp = -(delta*delta)/denominator-tl.log(std+EPS)-LOG_C
        if BACKWARD:
            # Expected angular entropy must still differentiate through the
            # retain/change gate probability, unlike the realized log mask.
            tl.store(DENT_ACTIVE+out_index, de_raw*entropy, valid)
        else:
            tl.store(LOGP+out_index, logp*mask, valid)
            tl.store(ENT+out_index, entropy*emask, valid)

    @triton.jit
    def _categorical_stats_tile(P,LOGS,ENTROPY,DLOGS,DENTROPY,DP,ROWS,
                                EPS:tl.constexpr,BINARY:tl.constexpr,
                                SPECIAL:tl.constexpr,BACKWARD:tl.constexpr,
                                R:tl.constexpr,C:tl.constexpr,BLOCK):
        index = BLOCK*R+tl.arange(0,R)
        col = tl.arange(0,C)
        if SPECIAL:
            row = index
            branch = tl.full((R,),BINARY,tl.int32)
            width = 5
            offset = branch*2
        else:
            row = index//BINARY
            branch = index%BINARY
            width = 2
            offset = branch*2
        valid = (row[:,None]<ROWS)&(col[None,:]<width)
        ix = index[:,None]*width+col[None,:]
        log_ix = row[:,None]*(2*BINARY+5)+offset[:,None]+col[None,:]
        ent_ix = row*(BINARY+1)+branch
        p = tl.load(P+ix,valid,0.0)
        if BACKWARD:
            lp = tl.load(LOGS+log_ix,valid,0.0)
            dl = tl.load(DLOGS+log_ix,valid,0.0)
            de = tl.load(DENTROPY+ent_ix,row<ROWS,0.0)
            dp = (dl-de[:,None]*p)/(p+EPS)-de[:,None]*lp
            tl.store(DP+ix,dp,valid)
        else:
            lp = tl.log(p+EPS)
            entropy = -tl.sum(tl.where(valid,p*lp,0.0),1)
            tl.store(LOGS+log_ix,lp,valid)
            tl.store(ENTROPY+ent_ix,entropy,row<ROWS)

    @triton.jit(do_not_specialize=["ROWS"])
    def _categorical_stats(FIRE,SPECIAL,LOGS,ENTROPY,DLOGS,DENTROPY,DFIRE,DSPECIAL,
                            ROWS,EPS:tl.constexpr,BINARY:tl.constexpr,BACKWARD:tl.constexpr):
        block = tl.program_id(0)
        binary_blocks = tl.cdiv(ROWS*BINARY,128)
        if block<binary_blocks:
            _categorical_stats_tile(FIRE,LOGS,ENTROPY,DLOGS,DENTROPY,DFIRE,ROWS,
                EPS,BINARY,False,BACKWARD,128,2,block)
        else:
            _categorical_stats_tile(SPECIAL,LOGS,ENTROPY,DLOGS,DENTROPY,DSPECIAL,ROWS,
                EPS,BINARY,True,BACKWARD,32,8,block-binary_blocks)


class _MixedContinuousStats(torch.autograd.Function):
    @staticmethod
    def forward(ctx, movement_mean, movement_std, location, rho, communication_mean,
                communication_std, actions, activity, entropy_activity, epsilon):
        tensors = (movement_mean, movement_std, location, rho, communication_mean,
                   communication_std, actions, activity, entropy_activity)
        rows = actions.shape[0]
        logp = actions.new_empty((rows, 11))
        entropy = actions.new_empty((rows, 11))
        strides = tuple(t.stride(0) for t in tensors)
        with torch.cuda.device(actions.device):
            _mixed_continuous_stats[(triton.cdiv(rows, 32), 3)](
                *tensors, logp, entropy, logp, entropy, *([logp]*7),
                rows, *strides, epsilon, 2*math.pi*math.e,
                math.log(math.sqrt(2*math.pi)), math.pi/2, math.log(2.0),
                False, 32, enable_fp_fusion=False,
            )
        ctx.save_for_backward(*tensors)
        ctx.epsilon = epsilon
        return logp, entropy

    @staticmethod
    def backward(ctx, dlogp, dentropy):
        tensors = ctx.saved_tensors
        actions = tensors[6]
        rows = actions.shape[0]
        gradients = [t.new_empty(t.shape) for t in tensors[:6]]
        entropy_gradient = actions.new_empty((rows, 11))
        with torch.cuda.device(actions.device):
            _mixed_continuous_stats[(triton.cdiv(rows, 32), 3)](
                *tensors, actions, actions, dlogp.contiguous(), dentropy.contiguous(),
                *gradients, entropy_gradient, rows, *(t.stride(0) for t in tensors),
                ctx.epsilon, 2*math.pi*math.e, math.log(math.sqrt(2*math.pi)),
                math.pi/2, math.log(2.0), True, 32, enable_fp_fusion=False,
            )
        return (*gradients, None, None, entropy_gradient, None)


class _CategoricalStats(torch.autograd.Function):
    @staticmethod
    def forward(ctx, fire, special, epsilon):
        rows = fire.shape[0]
        binary = fire.shape[1]
        logs = fire.new_empty((rows, 2*binary+5))
        entropy = fire.new_empty((rows, binary+1))
        with torch.cuda.device(fire.device):
            _categorical_stats[(triton.cdiv(rows*binary,128)+triton.cdiv(rows,32),)](
                fire,special,logs,entropy,logs,entropy,fire,special,rows,epsilon,binary,False,
                num_warps=4,enable_fp_fusion=False,
            )
        ctx.save_for_backward(fire, special, logs)
        ctx.epsilon = epsilon
        return logs, entropy

    @staticmethod
    def backward(ctx, dlogs, dentropy):
        fire, special, logs = ctx.saved_tensors
        dfire = torch.empty_like(fire)
        dspecial = torch.empty_like(special)
        rows = fire.shape[0]
        binary = fire.shape[1]
        with torch.cuda.device(fire.device):
            _categorical_stats[(triton.cdiv(rows*binary,128)+triton.cdiv(rows,32),)](
                fire,special,logs,dentropy,dlogs.contiguous(),dentropy.contiguous(),
                dfire,dspecial,rows,ctx.epsilon,binary,True,num_warps=4,enable_fp_fusion=False,
            )
        return dfire, dspecial, None


class _PolicyLoss(torch.autograd.Function):
    @staticmethod
    def forward(ctx, current, old, advantages, mask, dimensions, sample, global_mass, epsilon):
        n = current.numel()
        grid = (triton.cdiv(n, BLOCK),)
        partial = current.new_empty(grid)
        masses = current.new_empty(grid) if global_mass is None else global_mass
        derivative = torch.empty_like(current)
        dynamic = torch.is_tensor(epsilon)
        low, high = (0.0, 0.0) if dynamic else (1.0-epsilon, 1.0+epsilon)
        with torch.cuda.device(current.device):
            _policy_forward[grid](
                current, old, advantages, mask, dimensions,
                current if sample is None else sample, partial, masses, derivative,
                n, current.shape[1], low, high,
                epsilon if dynamic else current, dynamic,
                sample is not None, global_mass is not None, BLOCK,
                enable_fp_fusion=False,
            )
        denominator = (masses.sum() if global_mass is None else global_mass).clamp_min(1.0)
        ctx.save_for_backward(derivative, denominator)
        return partial.sum()/denominator

    @staticmethod
    def backward(ctx, grad):
        derivative, denominator = ctx.saved_tensors
        return derivative*(grad/denominator), None, None, None, None, None, None, None


class _ValueLosses(torch.autograd.Function):
    @staticmethod
    def forward(ctx, predictions, old, returns, weights, mass, epsilon):
        _, heads, rows = predictions.shape
        # One grid axis per reward head avoids runtime modulo/division
        # when minibatch row counts change.
        blocks = triton.cdiv(rows, BLOCK)
        partial = predictions.new_empty((2, heads, blocks))
        derivative = torch.empty_like(predictions)
        dynamic = torch.is_tensor(epsilon)
        with torch.cuda.device(predictions.device):
            _value_forward[(blocks, heads, 2)](
                predictions, old, predictions, old, returns, weights, partial, derivative,
                rows, heads, blocks, 0.0 if dynamic else epsilon,
                epsilon if dynamic else predictions, dynamic, False, BLOCK, enable_fp_fusion=False,
            )
        denominator = mass.clamp_min(1.0)*heads
        ctx.save_for_backward(derivative, denominator)
        return partial.sum(dim=(1, 2))/denominator

    @staticmethod
    def backward(ctx, grad):
        derivative, denominator = ctx.saved_tensors
        return derivative*(grad/denominator).reshape(2, 1, 1), None, None, None, None, None


class _SingleHeadValueLosses(torch.autograd.Function):
    @staticmethod
    def forward(ctx, value, baseline, old_value, old_baseline, returns,
                weights, mass, epsilon):
        rows = value.numel()
        blocks = triton.cdiv(rows, BLOCK)
        partial = value.new_empty((2, 1, blocks))
        derivative = value.new_empty((2, rows))
        dynamic = torch.is_tensor(epsilon)
        with torch.cuda.device(value.device):
            _value_forward[(blocks, 1, 2)](
                value, old_value, baseline, old_baseline, returns,
                weights, partial, derivative, rows, 1, blocks,
                0.0 if dynamic else epsilon, epsilon if dynamic else value,
                dynamic, True, BLOCK, enable_fp_fusion=False,
            )
        denominator = mass.clamp_min(1.0)
        ctx.save_for_backward(derivative, denominator)
        return partial.sum(dim=(1, 2))/denominator

    @staticmethod
    def backward(ctx, grad):
        derivative, denominator = ctx.saved_tensors
        value_grad, baseline_grad = (
            derivative*(grad/denominator).reshape(2, 1)).unbind(0)
        return value_grad, baseline_grad, None, None, None, None, None, None


class _GaussianStats(torch.autograd.Function):
    @staticmethod
    def forward(ctx, mean, std, actions, activity, epsilon):
        logp, entropy = torch.empty_like(mean), torch.empty_like(mean)
        grid = (triton.cdiv(mean.numel(), BLOCK),)
        with torch.cuda.device(mean.device):
            _gaussian_forward[grid](
                mean, std, actions, activity, logp, entropy,
                mean.numel(), epsilon, 2*math.pi*math.e, math.log(math.sqrt(2*math.pi)),
                BLOCK, enable_fp_fusion=False,
            )
        ctx.save_for_backward(mean, std, actions, activity)
        ctx.epsilon = epsilon
        return logp, entropy

    @staticmethod
    def backward(ctx, dlogp, dentropy):
        mean, std, actions, activity = ctx.saved_tensors
        dmu, dstd = torch.empty_like(mean), torch.empty_like(std)
        grid = (triton.cdiv(mean.numel(), BLOCK),)
        with torch.cuda.device(mean.device):
            _gaussian_backward[grid](
                mean, std, actions, activity, dlogp.contiguous(), dentropy.contiguous(),
                dmu, dstd, mean.numel(), ctx.epsilon, 2*math.pi*math.e,
                BLOCK, enable_fp_fusion=False,
            )
        return dmu, dstd, None, None, None


def _eligible(reference, tensors):
    return (triton is not None and reference.device.type == "cuda"
            and reference.dtype == torch.float32 and reference.numel() > 0
            and torch.is_grad_enabled() and not torch.onnx.is_in_onnx_export()
            and all(t.device == reference.device and t.is_contiguous()
                    for t in tensors))


def policy_loss(current, old, advantages, mask, dimensions, sample, global_mass, epsilon):
    tensors = (current, old, advantages, mask, dimensions)
    if sample is not None:
        tensors += (sample,)
    if global_mass is not None:
        tensors += (global_mass,)
    if (not _eligible(current, tensors) or not current.requires_grad
            or current.ndim != 2 or old.shape != current.shape
            or dimensions.shape != current.shape
            or advantages.shape != mask.shape or mask.shape != (current.shape[0],)
            or (sample is not None and sample.shape != mask.shape)
            or (global_mass is not None and global_mass.ndim != 0)
            or any(t.requires_grad for t in tensors[1:])
            or any(t.dtype != torch.float32 for t in (old, advantages, dimensions))
            or mask.dtype not in (torch.bool, torch.float32)
            or (sample is not None and sample.dtype != torch.float32)
            or (global_mass is not None and global_mass.dtype != torch.float32)):
        return None
    if torch.is_tensor(epsilon):
        if (epsilon.device != current.device or epsilon.dtype != torch.float32
                or epsilon.shape != (4,) or not epsilon.is_contiguous() or epsilon.requires_grad):
            return None
    result = _PolicyLoss.apply(current, old, advantages, mask, dimensions, sample, global_mass, epsilon)
    record_kernel_dispatch("fused_policy", current.device)
    return result


def mixed_continuous_stats(distribution, actions, activity, entropy_activity, epsilon):
    """Fused FP32 v27 continuous statistics, including gate entropy gradients."""
    from bees_circular_aim import MixedAimContinuousDistribution
    from mlagents.trainers.torch_entities.distributions import GaussianDistInstance

    if (type(distribution) is not MixedAimContinuousDistribution
            or type(distribution.movement) is not GaussianDistInstance
            or type(distribution.communication) is not GaussianDistInstance
            or distribution.angle_scale != 3.0):
        return None
    tensors = (distribution.movement.mean, distribution.movement.std,
               distribution.aim.location, distribution.aim.concentration,
               distribution.communication.mean, distribution.communication.std,
               actions, activity, entropy_activity)
    widths = (2, 2, 5, 5, 4, 4, 11, 11, 11)
    inference = torch.is_inference_mode_enabled()
    if (triton is None or actions.device.type != "cuda"
            or (not inference and not torch.is_grad_enabled())
            or torch.onnx.is_in_onnx_export()
            or actions.ndim != 2 or actions.shape[0] == 0
            or (not inference and not any(t.requires_grad for t in tensors[:6]))
            or actions.requires_grad or activity.requires_grad
            or any(t.device != actions.device or t.dtype != torch.float32
                   or t.shape != (actions.shape[0], width) or t.stride(1) != 1
                   for t,width in zip(tensors, widths))):
        return None
    result = _MixedContinuousStats.apply(*tensors, float(epsilon))
    record_kernel_dispatch("fused_mixed_continuous", actions.device)
    return result


def gaussian_stats(mean, std, actions, activity, epsilon):
    tensors = (mean, std, actions, activity)
    if (not _eligible(mean, tensors)
            or any(t.dtype != torch.float32 or t.shape != mean.shape for t in tensors)
            or actions.requires_grad or activity.requires_grad):
        return None
    result = _GaussianStats.apply(mean, std, actions, activity, float(epsilon))
    record_kernel_dispatch("fused_gaussian", mean.device)
    return result


def paired_value_losses(values, baselines, old_values, old_baselines, returns,
                        mask, sample, global_mass, epsilon):
    """Both value objectives, with a shared row mass and head count."""
    if triton is None or not torch.is_grad_enabled() or not values:
        return None
    names = tuple(values)
    if any(set(d) != set(names) for d in (baselines, old_values, old_baselines, returns)):
        return None
    reference = values[names[0]]
    current = tuple(d[k] for d in (values, baselines) for k in names)
    targets = tuple(d[k] for d in (old_values, old_baselines, returns) for k in names)
    tensors = current + targets + (mask,)
    if sample is not None:
        tensors += (sample,)
    if global_mass is not None:
        tensors += (global_mass,)
    if (not _eligible(reference, tensors)
            or reference.ndim != 1 or reference.shape != mask.shape
            or any(t.dtype != torch.float32 or t.shape != reference.shape
                   for t in current + targets)
            or not any(t.requires_grad for t in current)
            or any(t.requires_grad for t in targets + tensors[len(current)+len(targets):])
            or mask.dtype not in (torch.bool, torch.float32)
            or (sample is not None and (sample.shape != mask.shape or sample.dtype != torch.float32))
            or (global_mass is not None and (global_mass.ndim != 0 or global_mass.dtype != torch.float32))):
        return None
    if torch.is_tensor(epsilon):
        if (epsilon.device != reference.device or epsilon.dtype != torch.float32
                or epsilon.shape != (4,) or not epsilon.is_contiguous() or epsilon.requires_grad):
            return None
    heads, rows = len(names), reference.numel()
    weights = mask.float()
    if sample is not None:
        weights = weights*sample
    mass = weights.sum() if global_mass is None else global_mass
    if heads == 1:
        # Avoid three GPU stack allocations/copies and the stack backward
        # nodes on every minibatch of the extrinsic-only workload.
        losses = _SingleHeadValueLosses.apply(
            *current, *targets, weights, mass, epsilon)
    else:
        predictions = torch.stack(current).reshape(2, heads, rows)
        old = torch.stack(targets[:2*heads]).reshape(2, heads, rows)
        target = torch.stack(targets[2*heads:])
        losses = _ValueLosses.apply(predictions, old, target, weights, mass, epsilon)
    record_kernel_dispatch("fused_value", reference.device)
    return tuple(losses.unbind(0))


def categorical_stats(fire, special, epsilon):
    """All branch logs and entropies, without concatenating probability inputs."""
    inference = (torch.is_inference_mode_enabled() and triton is not None
                 and fire.device.type == "cuda" and fire.dtype == torch.float32
                 and fire.numel() > 0 and not torch.onnx.is_in_onnx_export()
                 and all(t.device == fire.device and t.is_contiguous()
                         for t in (fire,special)))
    if (not (_eligible(fire, (fire, special)) or inference)
            or fire.ndim != 3 or fire.shape[1] not in (5, 10) or fire.shape[2] != 2
            or special.shape != (fire.shape[0], 5)
            or special.dtype != torch.float32
            or (not inference and not (fire.requires_grad or special.requires_grad))):
        return None
    result = _CategoricalStats.apply(fire, special, float(epsilon))
    record_kernel_dispatch("fused_categorical", fire.device)
    return result
