"""Qualify BF16 weight-gradient implementations on the learner GPU.

Run with training stopped. Explicit tile settings keep comparisons
independent of production's device-specific geometry selection.
"""
from __future__ import annotations

import argparse
import json
from statistics import median
from time import perf_counter


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--device",type=int,default=0)
    parser.add_argument("--repeats",type=int,default=20,
                        help="consecutive operations in each of five timing blocks")
    args = parser.parse_args()
    if args.repeats < 3:
        parser.error("--repeats must be at least 3")
    import os
    import torch
    if not torch.cuda.is_available():
        raise RuntimeError("A ROCm/CUDA device is required.")
    # The native launcher enables this before importing the policy module.
    # Standalone qualification must enable the same kernel definitions.
    os.environ["BEES_PACKED_ATTENTION_TRITON"] = "1"
    from bees_mlagents_structured_policy import _small_mlp_parameter_gradients
    device = torch.device("cuda",args.device)
    torch.cuda.set_device(device)
    torch.manual_seed(321)

    def native(left,right):
        right = right.to(torch.bfloat16)
        weight = (torch.bmm(left.transpose(1,2),right)
                  if left.ndim==3 else left.T@right).float()
        return weight,left.sum(dim=-2).float()

    def split(left,right):
        return _small_mlp_parameter_gradients(left,right,True,True,tile=16,warps=1)

    def split32_2(left,right):
        return _small_mlp_parameter_gradients(left,right,True,True,tile=32,warps=2)

    def split32_4(left,right):
        return _small_mlp_parameter_gradients(left,right,True,True,tile=32,warps=4)

    start = torch.cuda.Event(enable_timing=True)
    end = torch.cuda.Event(enable_timing=True)

    def measure(method,left,right):
        # One synchronization per block, not one per reduction. Include
        # dispatch and allocation in wall timing without charging an
        # artificial per-operation host synchronization.
        torch.cuda.synchronize()
        began = perf_counter()
        start.record()
        for _ in range(args.repeats):
            method(left,right)
        end.record()
        end.synchronize()
        return (start.elapsed_time(end)/args.repeats,
                (perf_counter()-began)*1000/args.repeats)

    def relative_l2(x,y):
        return float((x-y).norm()/y.norm().clamp_min(1e-12))

    print(json.dumps({"gpu":torch.cuda.get_device_name(device),
                      "torch":torch.__version__,"hip":torch.version.hip,
                      "repeats":args.repeats,"blocks":5}),flush=True)
    # Actual eligible encoder (groups, hidden width, input width) shapes:
    # weapon common, entity base, ally communication, self weapon specific,
    # self weapon fuse, mining, map object, collision and grouped fixed fields.
    encoders = ((1,32,5),(1,64,16),(1,16,4),(1,32,13),(1,64,64),
                (1,48,7),(1,64,12),(1,64,11),(3,32,24))
    shapes = sorted({(g,h,k,False) for g,h,k in encoders}
                    | {(g,h,h,True) for g,h,k in encoders})
    with torch.no_grad():
        for groups,lh,rh,hidden in shapes:
            for rows in (2048,8192,32768,65536):
                shape = () if groups==1 else (groups,)
                left = torch.randn((*shape,rows,lh),device=device,dtype=torch.bfloat16)
                dtype = torch.bfloat16 if hidden else torch.float32
                right = torch.randn((*shape,rows,rh),device=device,dtype=dtype)
                methods = {"split16":split,"native":native}
                if max(lh,rh)>16:
                    methods.update(split32_2=split32_2,split32_4=split32_4)
                # Reference: FP32 accumulation on the BF16 operands, with
                # the same final BF16 rounding as the production kernel.
                l = left.float()
                r = right.to(torch.bfloat16).float()
                ref_weight = (torch.bmm(l.transpose(1,2),r)
                              if groups>1 else l.T@r).to(torch.bfloat16).float()
                ref_bias = l.sum(dim=-2).to(torch.bfloat16).float()
                del l,r
                torch.cuda.synchronize()
                report = {"groups":groups,"rows":rows,"lh":lh,"rh":rh,
                          "right_dtype":str(dtype),"methods":{}}
                for name,method in methods.items():
                    for _ in range(3):
                        method(left,right)
                    torch.cuda.synchronize()
                    weight,bias = method(left,right)
                    report["methods"][name] = {
                        "weight_relative_l2":relative_l2(weight,ref_weight),
                        "bias_relative_l2":relative_l2(bias,ref_bias),
                        "finite":bool(torch.isfinite(weight).all() and torch.isfinite(bias).all())}
                    del weight,bias
                samples = {name:[] for name in methods}
                order = list(methods)
                for block in range(5):
                    # Rotate order to reduce clock and thermal bias.
                    for name in order[block%len(order):]+order[:block%len(order)]:
                        samples[name].append(measure(methods[name],left,right))
                for name,times in samples.items():
                    report["methods"][name].update(
                        gpu_ms=median(x[0] for x in times),
                        wall_ms=median(x[1] for x in times))
                print(json.dumps(report),flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
