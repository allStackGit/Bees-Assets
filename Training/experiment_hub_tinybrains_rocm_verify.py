"""Fixed, local TinyBrains ROCm pre-start probe.

Linux systemd applies the Hub's selected render-node device filter before
running this probe. No request data can select arbitrary Python commands.
"""
import ctypes
import json
import os
import re
import sys


PCI = re.compile(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]")


def runtime_pci_bus_id(ordinal=0):
    # Unlike a sysfs inventory, HIP identifies the GPU actually mapped to
    # device ordinal zero after the runtime's visibility rules are applied.
    # A correct-looking DRM node plus device_count()==1 is not sufficient
    # evidence of the selected policy's physical PCI identity.
    # The ROCm PyTorch wheel can bundle a versioned HIP library without an
    # unversioned system linker name. Load the exact library already mapped
    # into this process by PyTorch, rather than guessing an installation path.
    with open("/proc/self/maps", encoding="utf-8") as mappings:
        loaded = {
            fields[-1] for line in mappings
            if (fields := line.rstrip().split(maxsplit=5)) and len(fields) == 6
            and re.fullmatch(r"libamdhip64\.so(?:\.[0-9]+)*",
                             os.path.basename(fields[-1]))
            and os.path.isabs(fields[-1])
        }
    if len(loaded) != 1:
        raise SystemExit("Expected one loaded HIP shared library for device identity.")
    try:
        hip = ctypes.CDLL(loaded.pop())
        get_pci = hip.hipDeviceGetPCIBusId
    except (OSError, AttributeError) as exc:
        raise SystemExit("HIP runtime PCI identity API is unavailable.") from exc
    get_pci.argtypes = [ctypes.c_void_p, ctypes.c_int, ctypes.c_int]
    get_pci.restype = ctypes.c_int
    address = ctypes.create_string_buffer(64)
    if get_pci(address, len(address), ordinal) != 0:
        raise SystemExit("HIP could not report the selected GPU's PCI identity.")
    try:
        result = address.value.decode("ascii").lower()
    except UnicodeDecodeError as exc:
        raise SystemExit("HIP returned an invalid GPU PCI identity.") from exc
    if PCI.fullmatch(result) is None:
        raise SystemExit("HIP returned an unrecognized GPU PCI address.")
    return result


def verify_runtime_devices(expected):
    # Runtime ordinal order need not match the lease's logical ID order.
    # Every visible GPU must resolve to exactly one frozen physical PCI ID.
    if not isinstance(expected, (list, tuple)) or not 1 <= len(expected) <= 8 or (
            len(set(expected)) != len(expected) or any(PCI.fullmatch(pci) is None for pci in expected)):
        raise SystemExit("Invalid fixed ROCm GPU lease.")
    import torch

    if not torch.version.hip or not torch.cuda.is_available():
        raise SystemExit("PyTorch ROCm is unavailable in the approved Python environment.")
    if torch.cuda.device_count() != len(expected):
        raise SystemExit("ROCm visibility does not match the approved GPU count.")
    torch.cuda.init()
    observed = [runtime_pci_bus_id(ordinal) for ordinal in range(len(expected))]
    if len(set(observed)) != len(observed) or set(observed) != set(expected):
        raise SystemExit("HIP visible GPU PCI identities differ from the Hub lease.")
    for ordinal in range(len(expected)):
        sample = torch.ones((16,), device=f"cuda:{ordinal}")
        if float(sample.sum().item()) != 16.0:
            raise SystemExit("A leased ROCm GPU failed its compute probe.")
        torch.cuda.synchronize(ordinal)
    return observed


def verify_runtime_device(expected):
    return verify_runtime_devices([expected])[0]


def verify_bees_graph_backward(device, packed, fused):
    """Compare replayed backward and Adam against eager across changing inputs.

    An addition-only graph probe cannot establish backward correctness.
    Use stable parameter storage and the same eager-owned gradient handoff
    as PPO, with the requested Bees kernels in the captured computation.
    """
    import torch
    from bees_mlagents_ppo_compat import _poca_publish_graph_gradients
    if packed:
        from bees_mlagents_structured_policy import _CircularParameters
    if fused:
        from bees_poca_fused_losses import gaussian_stats

    source = torch.linspace(-0.5,0.5,256,device=device).reshape(64,4)
    data = source.clone()
    initial = torch.linspace(0.1,0.8,8,device=device).reshape(4,2)
    live = torch.nn.Parameter(initial.clone())
    reference = torch.nn.Parameter(initial.clone())
    adam = torch.optim.Adam([live], lr=0.001, fused=True)
    eager_adam = torch.optim.Adam([reference], lr=0.001, fused=True)

    def objective(weight):
        mean = data @ weight
        loss = mean.square().mean()
        if packed:
            direction = (mean[:,None,:]+1.0).repeat(1,5,1)
            concentration = mean[:,:1].expand(-1,5).contiguous()
            location,rho = _CircularParameters.apply(direction,concentration)
            loss = loss + location.square().mean() + rho.mean()
        if fused:
            std = torch.nn.functional.softplus(mean)+0.5
            outputs = gaussian_stats(mean,std,torch.zeros_like(mean),
                                     torch.ones_like(mean),1.0e-7)
            if outputs is None:
                raise RuntimeError(f"{device} fused graph probe did not exercise the requested kernel.")
            loss = loss + sum(t.mean() for t in outputs)
        return loss

    def backward(weight):
        loss = objective(weight)
        return loss,torch.autograd.grad(loss,(weight,))[0]

    stream = torch.cuda.Stream(device=device)
    stream.wait_stream(torch.cuda.current_stream(device))
    with torch.cuda.stream(stream):
        for _ in range(3):
            backward(live)
    torch.cuda.synchronize(device)
    graph = torch.cuda.CUDAGraph()
    with torch.cuda.graph(graph,stream=stream,capture_error_mode="thread_local"):
        captured_loss,captured_gradient = backward(live)
    for scale in (1.0,0.75,-0.5,1.25,-1.0,0.25):
        data.copy_(source*scale)
        eager_loss,eager_gradient = backward(reference)
        graph.replay()
        torch.testing.assert_close(captured_loss,eager_loss,rtol=1e-4,atol=1e-5)
        torch.testing.assert_close(captured_gradient,eager_gradient,rtol=1e-4,atol=1e-5)
        _poca_publish_graph_gradients(((live,captured_gradient),))
        _poca_publish_graph_gradients(((reference,eager_gradient),))
        adam.step()
        eager_adam.step()
        torch.testing.assert_close(live,reference,rtol=1e-4,atol=1e-6)
        for name in ("step","exp_avg","exp_avg_sq"):
            torch.testing.assert_close(adam.state[live][name],
                                       eager_adam.state[reference][name],rtol=1e-4,atol=1e-7)
    torch.cuda.synchronize(device)


def verify_bees_acceleration():
    """Exercise requested runtime dependencies before starting any Unity collectors."""
    import torch

    packed = os.environ.get("BEES_PACKED_ATTENTION_TRITON") == "1"
    fused = os.environ.get("BEES_LEARNER_FUSED_LOSSES") == "1"
    bf16 = os.environ.get("BEES_LEARNER_BF16") == "1"
    sdpa = os.environ.get("BEES_LEARNER_SDPA") == "1"
    graphs = os.environ.get("BEES_LEARNER_CUDA_GRAPHS") == "1"
    if packed:
        from bees_mlagents_structured_policy import _CircularParameters, _SmallMLP
    if fused:
        from bees_poca_fused_losses import gaussian_stats
    for ordinal in range(torch.cuda.device_count()):
        device = torch.device("cuda", ordinal)
        print(f"[Bees GPU preflight] Checking requested acceleration on {device}.",
              file=sys.stderr, flush=True)
        with torch.cuda.device(device), torch.enable_grad():
            def leaf(shape, value=1.0):
                return torch.full(shape, value, device=device, dtype=torch.float32,
                                  requires_grad=True)

            def check_backward(outputs, inputs, label):
                sum(value.sum() for value in outputs).backward()
                if any(t.grad is None or not bool(torch.isfinite(t.grad).all().item())
                       for t in inputs):
                    raise RuntimeError(f"{device} {label} produced invalid gradients.")
                if any(not bool(torch.isfinite(t).all().item()) for t in outputs):
                    raise RuntimeError(f"{device} {label} produced invalid outputs.")

            if packed:
                # This is an actual Bees Triton kernel, including its ROCm
                # libdevice call and backward, not just an import check.
                direction, concentration = leaf((64, 5, 2)), leaf((64, 5), 0.0)
                check_backward(_CircularParameters.apply(direction, concentration),
                               (direction, concentration), "Triton circular parameters")
            if fused:
                mean, std = leaf((64, 2), 0.0), leaf((64, 2))
                action = torch.zeros_like(mean)
                activity = torch.ones_like(mean)
                outputs = gaussian_stats(mean, std, action, activity, 1.0e-7)
                if outputs is None:
                    raise RuntimeError(f"{device} requested fused loss kernels are unavailable.")
                check_backward(outputs, (mean, std), "Triton fused losses")
            if bf16 and torch.cuda.is_bf16_supported(including_emulation=False):
                if packed:
                    inputs = (leaf((256, 16), 0.1), leaf((16, 16), 0.1),
                              leaf((16,), 0.1), leaf((16, 16), 0.1),
                              leaf((16,), 0.1))
                    check_backward((_SmallMLP.apply(*inputs, 0.01, 0.01),),
                                   inputs, "Triton BF16 matrix units")
                else:
                    x, weight = leaf((256, 32), 0.1), leaf((32, 32), 0.1)
                    with torch.autocast(device_type="cuda", dtype=torch.bfloat16,
                                        cache_enabled=False):
                        output = torch.nn.functional.linear(x, weight).float()
                    check_backward((output,), (x, weight), "BF16 linear")
            if sdpa:
                q, k, value = (leaf((2, 2, 4, 16), 0.1) for _ in range(3))
                output = torch.nn.functional.scaled_dot_product_attention(
                    q, k, value, dropout_p=0.0)
                check_backward((output,), (q, k, value), "SDPA")
            if graphs:
                verify_bees_graph_backward(device,packed,fused)
            torch.cuda.synchronize(device)


def main():
    expected = sys.argv[1:]
    bees_kernels = bool(expected and expected[0] == "--bees-kernels")
    if bees_kernels:
        expected = expected[1:]
    if not 1 <= len(expected) <= 8 or any(PCI.fullmatch(pci) is None for pci in expected):
        raise SystemExit("Expected one to eight canonical GPU PCI addresses.")
    for address in expected:
        found = False
        for name in os.listdir("/sys/class/drm"):
            if re.fullmatch(r"renderD[0-9]+", name) is None:
                continue
            device = os.path.realpath("/sys/class/drm/" + name + "/device")
            if os.path.basename(device).lower() == address:
                with open("/sys/class/drm/" + name + "/device/vendor", encoding="ascii") as stream:
                    if stream.read().strip().lower() != "0x1002":
                        raise SystemExit("Leased PCI device is not AMD.")
                found = True
                break
        if not found:
            raise SystemExit("A leased physical AMD GPU disappeared.")
    observed = verify_runtime_devices(expected)
    if bees_kernels:
        verify_bees_acceleration()
    # A separate field preserves actual HIP ordinal order; the first field
    # attests the lease's frozen set, not a guessed device ordinal.
    print(json.dumps({"pci_addresses": expected, "runtime_pci_ordinals": observed},
                     separators=(",", ":")))


if __name__ == "__main__":
    main()
