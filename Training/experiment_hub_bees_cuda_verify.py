"""Verify an exclusive Linux CUDA lease inside its actual device cgroup."""
import ctypes
import json
import os
import re
import sys
import uuid


def verify_runtime_device(pci, expected_uuid):
    if not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]", pci):
        raise RuntimeError("Invalid leased CUDA PCI identity.")
    if not re.fullmatch(r"GPU-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", expected_uuid, re.I):
        raise RuntimeError("Invalid leased CUDA UUID.")
    if os.environ.get("CUDA_VISIBLE_DEVICES", "").lower() != expected_uuid.lower():
        raise RuntimeError("CUDA selector differs from the exclusive lease.")
    import torch
    if not torch.version.cuda or torch.version.hip or not torch.cuda.is_available() or torch.cuda.device_count() != 1:
        raise RuntimeError("Expected exactly one visible NVIDIA CUDA GPU.")
    driver = ctypes.CDLL("libcuda.so.1")
    def checked(result):
        if result:
            raise RuntimeError("CUDA driver physical identity query failed: " + str(result))
    checked(driver.cuInit(0))
    device = ctypes.c_int()
    checked(driver.cuDeviceGet(ctypes.byref(device), 0))
    address = ctypes.create_string_buffer(32)
    checked(driver.cuDeviceGetPCIBusId(address, len(address), device))
    actual = address.value.decode("ascii").lower()
    if len(actual) == 16 and actual.startswith("0000"):
        actual = actual[4:]
    raw_uuid = (ctypes.c_ubyte * 16)()
    query = getattr(driver, "cuDeviceGetUuid_v2", None) or driver.cuDeviceGetUuid
    checked(query(ctypes.byref(raw_uuid), device))
    actual_uuid = "GPU-" + str(uuid.UUID(bytes=bytes(raw_uuid)))
    if actual != pci or actual_uuid.lower() != expected_uuid.lower():
        raise RuntimeError("CUDA runtime PCI/UUID differs from lease.")
    assert torch.ones(16, device="cuda").sum().item() == 16
    torch.cuda.synchronize()
    return {"pci_addresses": [actual]}


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("Expected leased PCI and CUDA UUID.")
    print(json.dumps(verify_runtime_device(*sys.argv[1:])))
