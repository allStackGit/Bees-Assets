"""Compare production split BF16 gradients with native GEMM, off-line.

Run on the learner GPU with training stopped. No policy, checkpoint or
runtime selection is changed. Shapes span narrow and grouped encoder work.
"""
from __future__ import annotations

import argparse
import json
from statistics import median
from time import perf_counter


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--device",type=int,default=0)
    parser.add_argument("--repeats",type=int,default=20)
    args = parser.parse_args()
    if args.repeats < 3:
        parser.error("--repeats must be at least 3")
    import torch
    from bees_mlagents_structured_policy import _small_mlp_parameter_gradients
    if not torch.cuda.is_available():
        raise RuntimeError("A ROCm/CUDA device is required.")
    device = torch.device("cuda",args.device)
    torch.cuda.set_device(device)
    torch.manual_seed(321)

    def native(left,right):
        right = right.to(torch.bfloat16)
        weight = (torch.bmm(left.transpose(1,2),right)
                  if left.ndim==3 else left.T@right).float()
        return weight,left.sum(dim=-2).float()

    def split(left,right):
        return _small_mlp_parameter_gradients(left,right,True,True)

    def measure(method,left,right):
        start = torch.cuda.Event(enable_timing=True)
        end = torch.cuda.Event(enable_timing=True)
        began = perf_counter()
        start.record()
        result = method(left,right)
        end.record()
        end.synchronize()
        return start.elapsed_time(end),(perf_counter()-began)*1000,result

    print(json.dumps({"gpu":torch.cuda.get_device_name(device),
                      "torch":torch.__version__,"hip":torch.version.hip}))
    with torch.no_grad():
        for groups in (1,3):
            for rows in (2048,8192,32768,65536):
                for lh,rh in ((16,7),(32,16),(32,32),(32,45),(64,32),(64,64)):
                    shape = () if groups==1 else (groups,)
                    left = torch.randn((*shape,rows,lh),device=device,dtype=torch.bfloat16)
                    # First layer consumes FP32 features; second consumes BF16.
                    for dtype in (torch.float32,torch.bfloat16):
                        right = torch.randn((*shape,rows,rh),device=device,dtype=dtype)
                        for method in (split,native):
                            for _ in range(3):
                                method(left,right)
                            torch.cuda.synchronize()
                        samples = {"split":[],"native":[]}
                        for i in range(args.repeats):
                            order = (("split",split),("native",native))
                            if i%2:
                                order = order[::-1]
                            for name,method in order:
                                gpu,wall,_ = measure(method,left,right)
                                samples[name].append((gpu,wall))
                        weight,bias = split(left,right)
                        reference,reference_bias = native(left,right)
                        # Compare against the shared BF16 output contract.
                        error = lambda x,y: float((x-y).norm()/y.norm().clamp_min(1e-12))
                        report = {"groups":groups,"rows":rows,"lh":lh,"rh":rh,
                                  "right_dtype":str(dtype),
                                  "weight_relative_l2":error(weight,reference),
                                  "bias_relative_l2":error(bias,reference_bias),
                                  "finite":bool(torch.isfinite(weight).all() and torch.isfinite(bias).all())}
                        for name,times in samples.items():
                            report[name+"_gpu_ms"] = median(x[0] for x in times)
                            report[name+"_wall_ms"] = median(x[1] for x in times)
                        print(json.dumps(report),flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
