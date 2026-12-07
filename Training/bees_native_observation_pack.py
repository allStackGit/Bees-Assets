"""Native bit-exact compact observation packing, with a NumPy fallback.

The ABI is deliberately small: two C functions operating only on contiguous
float32 input and caller-owned NumPy outputs. CDLL releases the GIL during
both passes. Compile trusted, versioned source once in a private directory;
no installed runtime or shared cache is modified.
"""
from functools import lru_cache
import ctypes as ct
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import numpy as np

_SOURCE = r"""
#include <stdint.h>
#include <stddef.h>
#include <string.h>

static uint32_t bits(const float *p) {
    uint32_t u;
    memcpy(&u, p, sizeof(u));
    return u;
}

void scan(const float *src, int64_t n, int64_t width,
          const int64_t *families, int nf, uint64_t *masks,
          int64_t *counts) {
    for (int64_t r=0; r<n; ++r) {
        const float *row=src+r*width;
        for (int f=0; f<nf; ++f) {
            const int64_t start=families[3*f], slots=families[3*f+1],
                          w=families[3*f+2];
            uint64_t mask=0;
            for (int64_t s=0; s<slots; ++s) {
                const float *p=row+start+s*w;
                uint32_t any=0;
                for (int64_t k=0; k<w; ++k) any |= bits(p+k);
                if (any) {
                    mask |= UINT64_C(1)<<s;
                    ++counts[f];
                }
            }
            masks[r*nf+f]=mask;
        }
    }
}

void pack(const float *src, int64_t n, int64_t width, int64_t row_offset,
          const int64_t *families, int nf, const uint64_t *masks,
          int32_t *const *indices, float *const *values, int64_t *cursors,
          const int64_t *ranges, int nr, float *fixed, int64_t fixed_width,
          int64_t weapons_start, int64_t weapons_width, float *weapons,
          int64_t faction_start, float *faction) {
    for (int64_t r=0; r<n; ++r) {
        const float *row=src+r*width;
        const int64_t global=r+row_offset;
        float *dst=fixed+global*fixed_width;
        for (int i=0; i<nr; ++i) {
            const int64_t start=ranges[2*i], w=ranges[2*i+1];
            memcpy(dst,row+start,(size_t)w*sizeof(float));
            dst+=w;
        }
        memcpy(weapons+global*weapons_width,row+weapons_start,
               (size_t)weapons_width*sizeof(float));
        memcpy(faction+global,row+faction_start,sizeof(float));
        for (int f=0; f<nf; ++f) {
            uint64_t mask=masks[r*nf+f];
            const int64_t start=families[3*f], slots=families[3*f+1],
                          w=families[3*f+2];
            while (mask) {
                const unsigned s=(unsigned)__builtin_ctzll(mask);
                const int64_t i=cursors[f]++;
                indices[f][i]=(int32_t)(global*slots+s);
                memcpy(values[f]+i*w,row+start+s*w,(size_t)w*sizeof(float));
                mask &= mask-1;
            }
        }
    }
}
"""

_PTR = ct.c_void_p
_I64 = ct.c_int64
_INT = ct.c_int


@lru_cache(maxsize=1)
def _library():
    compiler=shutil.which("cc") or shutil.which("gcc")
    if not sys.platform.startswith("linux") or not compiler:
        return None
    try:
        with tempfile.TemporaryDirectory(prefix="bees-observation-pack-") as directory:
            root=Path(directory)
            source=root/"pack.c"
            library=root/"pack.so"
            source.write_text(_SOURCE,encoding="ascii")
            subprocess.run([compiler,"-O3","-std=c11","-shared","-fPIC",
                            str(source),"-o",str(library)],
                           check=True,stdout=subprocess.PIPE,stderr=subprocess.PIPE,
                           timeout=30)
            native=ct.CDLL(str(library))
        native.scan.argtypes=[_PTR,_I64,_I64,_PTR,_INT,_PTR,_PTR]
        native.scan.restype=None
        native.pack.argtypes=[_PTR,_I64,_I64,_I64,_PTR,_INT,_PTR,_PTR,_PTR,_PTR,
                              _PTR,_INT,_PTR,_I64,_I64,_I64,_PTR,_I64,_PTR]
        native.pack.restype=None
        print("[Bees native packing] C observation packer enabled.",flush=True)
        return native
    except (OSError,subprocess.SubprocessError) as exc:
        print("[Bees native packing] using NumPy: "+str(exc)[:300],flush=True)
        return None


def available():
    return _library() is not None


@lru_cache(maxsize=8)
def _layout(families,ranges):
    return (np.asarray([f[1:] for f in families],dtype=np.int64),
            np.asarray(ranges,dtype=np.int64))


def pack_parts(parts, *, width, families, ranges, weapon_start, weapon_slots,
               weapon_width, faction_start):
    """Return exact compact arrays for contiguous dense chunks, or None."""
    native=_library()
    if native is None or not parts:
        return None
    if any(not isinstance(p,np.ndarray) or p.dtype!=np.float32
           or p.ndim!=2 or p.shape[1]!=width
           or not p.flags.c_contiguous or not p.flags.aligned
           for p in parts):
        return None
    n=sum(map(len,parts))
    if not n or any(slots<1 or slots>64 or n*slots>2**31
                    or start<0 or size<1 or start+slots*size>width
                    for _,start,slots,size in families):
        return None
    nw=weapon_slots*weapon_width
    if (not 0<=faction_start<width or not 0<=weapon_start<=width-nw
            or any(start<0 or size<0 or start+size>width for start,size in ranges)):
        return None
    descriptors,fixed_ranges=_layout(tuple(families),tuple(ranges))
    nf=len(families)
    counts=np.zeros(nf,dtype=np.int64)
    masks=np.empty((n,nf),dtype=np.uint64)
    offset=0
    for part in parts:
        native.scan(part.ctypes.data,len(part),width,descriptors.ctypes.data,nf,
                    masks[offset:].ctypes.data,counts.ctypes.data)
        offset+=len(part)
    sparse={name:(np.empty(int(counts[i]),dtype=np.int32),
                  np.empty((int(counts[i]),size),dtype=np.float32))
            for i,(name,_,_,size) in enumerate(families)}
    index_ptrs=(_PTR*nf)(*(sparse[name][0].ctypes.data for name,_,_,_ in families))
    value_ptrs=(_PTR*nf)(*(sparse[name][1].ctypes.data for name,_,_,_ in families))
    cursors=np.zeros(nf,dtype=np.int64)
    fixed_width=sum(size for _,size in ranges)
    fixed=np.empty((n,fixed_width),dtype=np.float32)
    weapons=np.empty((n,weapon_slots,weapon_width),dtype=np.float32)
    faction=np.empty((n,1),dtype=np.float32)
    offset=0
    for part in parts:
        native.pack(part.ctypes.data,len(part),width,offset,descriptors.ctypes.data,nf,
                    masks[offset:].ctypes.data,index_ptrs,value_ptrs,cursors.ctypes.data,
                    fixed_ranges.ctypes.data,len(ranges),fixed.ctypes.data,fixed_width,
                    weapon_start,nw,weapons.ctypes.data,faction_start,faction.ctypes.data)
        offset+=len(part)
    if not np.array_equal(cursors,counts):
        raise RuntimeError("Native sparse packing count mismatch.")
    return n,fixed,weapons,faction,sparse
