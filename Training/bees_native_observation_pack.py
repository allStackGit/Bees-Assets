"""Native bit-exact compact observation packing, with a NumPy fallback.

The ABI is deliberately small: two C functions operating only on contiguous
float32 input and caller-owned NumPy outputs. CDLL releases the GIL during
both passes. Compile trusted, versioned source once in a private directory;
no installed runtime or shared cache is modified.
"""
from functools import lru_cache
from math import prod
import threading
import ctypes as ct
import os
import re
import shutil
import struct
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

/* Copy the common packed action ABI on both platforms. Only explicitly
 * authorized Linux boundaries publish release markers; ordinary collector
 * completions use the same copies without touching the release header. */
int publish_mapped_actions(const float *rows, int64_t count,
                           const uint64_t *jobs, int64_t njobs,
                           int64_t capacity, int64_t columns,
                           int64_t header_bytes, int64_t checked_columns) {
    if (count<=0 || capacity<=0 || columns<=0 || header_bytes<24 ||
        checked_columns<=0 || checked_columns>columns) return 0;
    const int64_t row_bytes=columns*sizeof(float);
    int64_t cursor=0;
    for (int64_t j=0;j<njobs;++j) {
        const uint64_t *job=jobs+7*j;
        const uint8_t *header=(const uint8_t *)(uintptr_t)job[0];
        uint64_t first=job[1], start=job[2], n=job[3];
        if (!header || !n || first>=(uint64_t)capacity || n>(uint64_t)capacity-first ||
            start!=(uint64_t)cursor || n>(uint64_t)(count-cursor)) return 0;
        if (job[6]) {
            uint64_t epoch, sequence;
            uint32_t population, armed;
            memcpy(&epoch,header,8);
            memcpy(&sequence,header+8,8);
            memcpy(&population,header+16,4);
            memcpy(&armed,header+20,4);
            if (!armed || epoch!=job[4] || sequence!=job[5] ||
                population>(uint64_t)capacity || first+n>population) return 0;
        }
        cursor+=(int64_t)n;
    }
    if (cursor!=count || count<=0) return 0;
    for (int64_t r=0;r<count;++r)
        for (int64_t c=0;c<checked_columns;++c)
            if ((bits(rows+r*columns+c)&UINT32_C(0x7f800000))==
                 UINT32_C(0x7f800000)) return -1;
    for (int64_t j=0;j<njobs;++j) {
        const uint64_t *job=jobs+7*j;
        uint8_t *header=(uint8_t *)(uintptr_t)job[0];
        memcpy(header+header_bytes+job[1]*row_bytes,
               rows+job[2]*columns,(size_t)job[3]*row_bytes);
    }
    for (int64_t j=0;j<njobs;++j) {
        const uint64_t *job=jobs+7*j;
        if (!job[6]) continue;
        uint8_t *header=(uint8_t *)(uintptr_t)job[0];
        uint64_t *marker=(uint64_t *)(header+header_bytes+
                            capacity*row_bytes+job[1]*8);
        __atomic_store_n(marker,job[5],__ATOMIC_RELEASE);
    }
    return 1;
}

/* Resolve all arena reference buffers in one call. The caller retains
 * their bytes and authenticated producer maps until scan/fill finishes. */
int64_t mapped_reference_parts(const uint8_t *const *references, const uint64_t *jobs,
        int64_t nsources, int64_t nrows, int64_t arena_bytes, int64_t width,
        int64_t chunk_rows, int64_t chunk_blocks, int64_t offsets,
        int64_t positions_offset, int64_t values_offset,
        uintptr_t *src, uintptr_t *pos, int64_t *counts, int64_t *encodings,
        int64_t *totals) {
    int64_t parts=0, rows=0, sparse=0, source_bytes=0;
    for (int64_t i=0;i<nsources;++i) {
        const uint64_t *job=jobs+6*i;
        if (!job[1] || job[1]>(uint64_t)(nrows-rows) ||
            job[0]<12*job[1] || job[0]>24*job[1] || !job[2]) return 0;
        const uint8_t *refs=references[i], *arena=(const uint8_t *)(uintptr_t)job[2];
        const uint8_t *chunk=(const uint8_t *)(uintptr_t)job[3];
        const uint8_t *key=(const uint8_t *)(job+4);
        int64_t bytes=(int64_t)job[0], n=(int64_t)job[1];
        int64_t cursor=0, first_part=parts;
        for (int64_t r=0;r<n;++r) {
            if (bytes-cursor<12) return 0;
            const uint8_t *ref=refs+cursor;
            uintptr_t address=0, positions=0;
            int64_t encoding=-1, size=0;
            if (!memcmp(ref,"BSO1",4)) {
                uint32_t offset, length;
                memcpy(&offset,ref+4,4);
                memcpy(&length,ref+8,4);
                if (offset%4 || !length || length>width*4 ||
                    (uint64_t)offset+length>(uint64_t)arena_bytes) return 0;
                address=(uintptr_t)(arena+offset);
                size=length;
                if (length!=width*4) {
                    if (length<36 || (length-36)%128 ||
                        memcmp(arena+offset,"BBO2",4)) return 0;
                    encoding=(length-36)/128;
                }
                cursor+=12;
            } else if (!memcmp(ref,"BSI1",4)) {
                if (bytes-cursor<24 || !chunk || memcmp(ref+4,key,16)) return 0;
                uint32_t token,row,version,count,used;
                memcpy(&token,ref+16,4);
                memcpy(&row,ref+20,4);
                memcpy(&version,chunk+4,4);
                memcpy(&count,chunk+8,4);
                memcpy(&used,chunk+12,4);
                if (memcmp(chunk,"BOC1",4) || version!=token ||
                    row>=count || count>(uint64_t)chunk_rows ||
                    used>(uint64_t)chunk_blocks) return 0;
                int64_t lo,hi;
                memcpy(&lo,chunk+offsets+(int64_t)row*8,8);
                memcpy(&hi,chunk+offsets+((int64_t)row+1)*8,8);
                if (lo<0 || hi<lo || hi>used || hi-lo>(width+31)/32)
                    return 0;
                address=(uintptr_t)(chunk+values_offset+lo*128);
                positions=(uintptr_t)(chunk+positions_offset+lo*2);
                encoding=hi-lo;
                size=encoding*130;
                cursor+=24;
            } else return 0;
            if (encoding<0 && parts>first_part && encodings[parts-1]<0 &&
                src[parts-1]+counts[parts-1]*width*4==address) {
                ++counts[parts-1];
            } else {
                src[parts]=address;
                pos[parts]=positions;
                counts[parts]=1;
                encodings[parts++]=encoding;
            }
            sparse+=encoding>=0;
            source_bytes+=size;
        }
        if (cursor!=bytes) return 0;
        rows+=n;
    }
    if (rows!=nrows) return 0;
    totals[0]=sparse;
    totals[1]=source_bytes;
    return parts;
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

/* Convert the already-validated scalar-sparse wire directly into the
 * learner's lossless block layout. No dense mask, scalar index vector,
 * repeat/cumsum scatter or temporary float matrix is required. Scan
 * and fill use the same zero-bit rule (negative zero is not zero bits).
 * Source float bytes may be unaligned inside a protocol-5 frame. */
int scalar_blocks(const uint8_t *bitmap, const uint8_t *source,
                  const int64_t *wire_offsets, int64_t wire_rows,
                  int64_t source_bytes, int64_t width,
                  const int64_t *ids, int64_t n,
                  int64_t *counts, const int64_t *offsets,
                  const int64_t *segments, int64_t nsegments,
                  uint16_t *positions, uint32_t *values) {
    const int64_t stride=(width+7)/8, blocks=(width+31)/32;
    int64_t segment=0;
    for (int64_t r=0; r<n; ++r) {
        int64_t id=ids[r];
        if (id<0 || id>=wire_rows) return 0;
        const uint8_t *mask_row=bitmap+id*stride;
        int64_t cursor=wire_offsets[id], stop=wire_offsets[id+1];
        if (cursor<0 || stop<cursor || stop>source_bytes ||
            (cursor&3) || (stop&3)) return 0;
        while (segment<nsegments && r>=segments[segment]) ++segment;
        int64_t count=0;
        for (int64_t b=0; b<blocks; ++b) {
            uint32_t mask=0;
            int64_t bytes=stride-b*4;
            if (bytes>4) bytes=4;
            for (int64_t k=0; k<bytes; ++k)
                mask|=(uint32_t)mask_row[b*4+k]<<(8*k);
            if (!mask) continue;
            uint32_t packed[32]={0}, any=0;
            while (mask) {
                unsigned slot=(unsigned)__builtin_ctz(mask);
                if (cursor+4>stop || b*32+slot>=width) return 0;
                uint32_t value;
                memcpy(&value,source+cursor,4);
                cursor+=4;
                packed[slot]=value;
                any|=value;
                mask&=mask-1;
            }
            if (!any) continue;
            if (positions) {
                if (count>=counts[r]) return 0;
                int64_t dest=offsets[r]+count;
                positions[dest]=(uint16_t)b;
                memcpy(values+(dest+segment)*32,packed,sizeof(packed));
            }
            ++count;
        }
        if (cursor!=stop) return 0;
        if (positions) {
            if (counts[r]!=count) return 0;
        } else counts[r]=count;
    }
    return 1;
}

/* Copy selected immutable observation blocks directly into the final slab.
 * The logical union supplies source-pool and row indices; no per-slab sort,
 * expanded block-index vector or NumPy scatter is required. */
int gather_block_rows(const int32_t *owners, const int32_t *rows,
                      int64_t logical_rows, const int64_t *ids,
                      int64_t n, const int64_t *dest_offsets,
                      const int64_t *source_rows, int64_t npools,
                      const int64_t *const *offsets,
                      const uint16_t *const *positions,
                      const uint32_t *const *values,
                      uint16_t *dest_positions, uint32_t *dest_values) {
    int64_t base=dest_offsets[0];
    for (int64_t r=0; r<n; ++r) {
        int64_t id=ids[r];
        if (id<0 || id>=logical_rows) return 0;
        int32_t owner=owners[id], row=rows[id];
        if (owner<0 || owner>=npools || row<0 || row>=source_rows[owner])
            return 0;
        int64_t first=offsets[owner][row], end=offsets[owner][row+1];
        int64_t dest=dest_offsets[r]-base;
        int64_t count=end-first;
        if (count<0 || dest<0 || dest_offsets[r+1]-dest_offsets[r]!=count)
            return 0;
        if (count) {
            memcpy(dest_positions+dest,positions[owner]+first,
                   (size_t)count*sizeof(uint16_t));
            memcpy(dest_values+dest*32,values[owner]+first*32,
                   (size_t)count*32*sizeof(uint32_t));
        }
    }
    return 1;
}

#include <math.h>

/* Sources are part-major, then family-major. Descriptors hold source row
 * count, global observation offset, slots and feature width. The scan
 * validates the sparse wire and computes the exact graph layout metadata. */
int graph_scan(const int32_t *const *indices, const float *const *values,
               const int64_t *desc, int nparts, int nf, int64_t batch,
               int64_t weapon_start, int64_t weapon_end, int64_t weapon_stride,
               int64_t *meta) {
    for (int f=0; f<nf; ++f) {
        meta[2*f]=0;
        meta[2*f+1]=1;
    }
    for (int p=0; p<nparts; ++p) {
        for (int f=0; f<nf; ++f) {
            int i=p*nf+f;
            const int64_t *d=desc+5*i;
            int64_t previous=-1, previous_row=-1;
            for (int64_t j=0; j<d[0]; ++j) {
                int64_t index=indices[i][j];
                const float *v=values[i]+j*d[3];
                if (index<0 || index>=d[4]*d[2] || index<=previous ||
                    !isfinite(v[0])) return 0;
                previous=index;
                if (!(v[0]>0.0f)) continue;
                int64_t row=d[1]+index/d[2];
                if (row>=batch) return 0;
                if (row==previous_row || v[0]!=1.0f) meta[2*f+1]=0;
                previous_row=row;
                if (f<3) {
                    for (int64_t k=weapon_start; k<weapon_end; k+=weapon_stride)
                        if (!isfinite(v[k])) return 0;
                }
                ++meta[2*f];
            }
        }
    }
    return 1;
}

/* One native write into the final flat pinned buffers. Capacity tails are
 * inert, and CSR offsets count only real positive-presence entities. */
void graph_fill(const int32_t *const *indices, const float *const *values,
                const int64_t *desc, int nparts, int nf, int64_t batch,
                const int64_t *dest, int64_t *out_i, float *out_f,
                int64_t *cursors) {
    for (int f=0; f<nf; ++f) {
        const int64_t *t=dest+5*f;
        cursors[f]=0;
        for (int64_t k=0; k<t[1]; ++k) out_i[t[0]+k]=-1;
        if (t[1]) memset(out_f+t[2],0,(size_t)(t[1]*t[4])*sizeof(float));
        if (t[3]>=0) memset(out_i+t[3],0,(size_t)(batch+1)*sizeof(int64_t));
    }
    for (int p=0; p<nparts; ++p) {
        for (int f=0; f<nf; ++f) {
            int i=p*nf+f;
            const int64_t *d=desc+5*i, *t=dest+5*f;
            for (int64_t j=0; j<d[0]; ++j) {
                const float *v=values[i]+j*d[3];
                if (!(v[0]>0.0f)) continue;
                int64_t k=cursors[f]++;
                int64_t index=d[1]*d[2]+indices[i][j];
                out_i[t[0]+k]=index;
                memcpy(out_f+t[2]+k*d[3],v,(size_t)d[3]*sizeof(float));
                if (t[3]>=0) ++out_i[t[3]+index/d[2]+1];
            }
        }
    }
    for (int f=0; f<nf; ++f) {
        const int64_t *t=dest+5*f;
        if (t[3]>=0)
            for (int64_t j=1; j<=batch; ++j)
                out_i[t[3]+j]+=out_i[t[3]+j-1];
    }
}

/* Dense mapped observations already contain explicit presence fields.
 * Read only those fields and active weapon-presence values, then copy
 * active rows directly into the final graph allocation. */
static float mapped_scalar(const float *row, const int16_t *lookup, int64_t pos) {
    if (!lookup) return row[pos];
    int16_t block=lookup[pos>>5];
    return block<0 ? 0.0f : row[(int64_t)block*32+(pos&31)];
}

static void mapped_copy(float *out, const float *row, const int16_t *lookup,
                        int64_t pos, int64_t width) {
    if (!lookup) {
        memcpy(out,row+pos,(size_t)width*sizeof(float));
        return;
    }
    while (width) {
        int64_t n=32-(pos&31);
        if (n>width) n=width;
        int16_t block=lookup[pos>>5];
        if (block<0) memset(out,0,(size_t)n*sizeof(float));
        else memcpy(out,row+(int64_t)block*32+(pos&31),(size_t)n*sizeof(float));
        out+=n; pos+=n; width-=n;
    }
}

/* Source parts are dense spans or single aligned BBO2 sparse block rows.
 * The scratch lookup indexes the original data; no dense or entity array
 * is created between Unity and the pinned graph allocation. */
int dense_graph_scan(const float *const *src, const uint16_t *const *positions,
                     const int64_t *counts, const int64_t *encodings, int nparts, int64_t width,
                     const int64_t *families, int nf, int64_t weapon_start,
                     int64_t weapon_end, int64_t weapon_stride, int64_t *meta,
                     uint64_t *masks, int16_t *lookups) {
    for (int f=0; f<nf; ++f) {
        meta[2*f]=0;
        meta[2*f+1]=1;
    }
    int64_t row=0;
    for (int p=0; p<nparts; ++p) {
        for (int64_t r=0; r<counts[p]; ++r,++row) {
            const float *v=src[p]+r*width;
            int16_t *lookup=NULL;
            if (encodings[p]>=0) {
                int64_t blocks=(width+31)/32;
                const uint8_t *header=(const uint8_t *)src[p];
                if (counts[p]!=1 || blocks>256) return 0;
                lookup=lookups+row*blocks;
                if (positions[p]) {
                    for (int64_t i=0;i<blocks;++i) lookup[i]=-1;
                    int64_t previous=-1;
                    for (int64_t i=0;i<encodings[p];++i) {
                        int64_t block=positions[p][i];
                        if (block<=previous || block>=blocks) return 0;
                        lookup[block]=(int16_t)i;
                        previous=block;
                    }
                } else {
                    if (memcmp(header,"BBO2",4)!=0) return 0;
                    int16_t index=0;
                    for (int64_t i=0; i<256; ++i) {
                        int present=(header[4+(i>>3)]>>(i&7))&1;
                        if (i>=blocks) {
                            if (present) return 0;
                            continue;
                        }
                        lookup[i]=present?index++:-1;
                    }
                    if (index!=encodings[p]) return 0;
                    v=(const float *)(header+36);
                }
            }
            for (int f=0; f<nf; ++f) {
                const int64_t *d=families+3*f;
                uint64_t mask=0;
                for (int64_t s=0; s<d[1]; ++s) {
                    int64_t position=d[0]+s*d[2];
                    float presence=mapped_scalar(v,lookup,position);
                    if (!isfinite(presence)) return 0;
                    if (!(presence>0.0f)) continue;
                    if (mask || presence!=1.0f) meta[2*f+1]=0;
                    if (f<3)
                        for (int64_t k=weapon_start; k<weapon_end; k+=weapon_stride)
                            if (!isfinite(mapped_scalar(v,lookup,position+k))) return 0;
                    mask|=UINT64_C(1)<<s;
                    ++meta[2*f];
                }
                masks[row*nf+f]=mask;
            }
        }
    }
    return 1;
}

void dense_graph_fill(const float *const *src, const uint16_t *const *positions,
                      const int64_t *counts, const int64_t *encodings, int nparts, int64_t width,
                      const int64_t *families, int nf, int64_t batch,
                      const uint64_t *masks, const int16_t *lookups,
                      const int64_t *dest, const int64_t *ranges, int nr,
                      int64_t weapon_start, int64_t faction_start,
                      const int64_t *fixed_dest, int64_t *out_i,
                      float *out_f, int64_t *cursors) {
    for (int f=0; f<nf; ++f) {
        const int64_t *t=dest+5*f;
        cursors[f]=0;
        if (t[3]>=0) out_i[t[3]]=0;
    }
    int64_t row=0;
    for (int p=0; p<nparts; ++p) {
        for (int64_t r=0; r<counts[p]; ++r,++row) {
            const float *v=src[p]+r*width;
            const int16_t *lookup=NULL;
            if (encodings[p]>=0) {
                if (!positions[p]) v=(const float *)((const uint8_t *)src[p]+36);
                lookup=lookups+row*((width+31)/32);
            }
            for (int f=0; f<nf; ++f) {
                const int64_t *d=families+3*f, *t=dest+5*f;
                uint64_t mask=masks[row*nf+f];
                while (mask) {
                    unsigned s=(unsigned)__builtin_ctzll(mask);
                    int64_t k=cursors[f]++;
                    out_i[t[0]+k]=row*d[1]+s;
                    mapped_copy(out_f+t[2]+k*d[2],v,lookup,d[0]+s*d[2],d[2]);
                    mask&=mask-1;
                }
                if (t[3]>=0) out_i[t[3]+row+1]=cursors[f];
            }
            float *fixed=out_f+fixed_dest[0]+row*fixed_dest[1];
            for (int i=0; i<nr; ++i) {
                mapped_copy(fixed,v,lookup,ranges[2*i],ranges[2*i+1]);
                fixed+=ranges[2*i+1];
            }
            mapped_copy(out_f+fixed_dest[2]+row*fixed_dest[3],v,lookup,weapon_start,fixed_dest[3]);
            mapped_copy(out_f+fixed_dest[4]+row,v,lookup,faction_start,1);
        }
    }
    for (int f=0; f<nf; ++f) {
        const int64_t *t=dest+5*f;
        int64_t used=cursors[f], tail=t[1]-used;
        for (int64_t k=used; k<t[1]; ++k) out_i[t[0]+k]=-1;
        if (tail) memset(out_f+t[2]+used*t[4],0,(size_t)(tail*t[4])*sizeof(float));
        if (t[3]>=0)
            for (int64_t r=row; r<batch; ++r) out_i[t[3]+r+1]=used;
    }
    for (int f=0; f<3; ++f) {
        int64_t pos=fixed_dest[2*f], w=fixed_dest[2*f+1];
        if (batch>row) memset(out_f+pos+row*w,0,(size_t)((batch-row)*w)*sizeof(float));
    }
}

void graph_fixed(const float *const *src, const int64_t *desc, int nparts,
                 int nf, int64_t batch, const int64_t *dest, float *out) {
    for (int f=0; f<nf; ++f) {
        int64_t width=dest[2*f+1], pos=dest[2*f];
        memset(out+pos,0,(size_t)(batch*width)*sizeof(float));
        for (int p=0; p<nparts; ++p) {
            const int64_t *d=desc+2*p;
            if (d[0]) memcpy(out+pos+d[1]*width,src[p*nf+f],
                             (size_t)(d[0]*width)*sizeof(float));
        }
    }
}
/* BBO2 rows are already validated and retained as immutable bytes.
 * Write only the final block offsets, positions and values. */
int bitmap_block_offsets(const uint8_t *const *records, int64_t n,
                         int64_t blocks, int64_t *offsets) {
    offsets[0]=0;
    for (int64_t r=0; r<n; ++r) {
        int64_t count=0;
        for (int b=0; b<32; ++b) {
            const unsigned mask=records[r][4+b];
            const int64_t remaining=blocks-8*b;
            if (remaining<=0 ? mask!=0 :
                (remaining<8 && (mask>>remaining)!=0)) return 0;
            count+=__builtin_popcount(mask);
        }
        offsets[r+1]=offsets[r]+count;
    }
    return 1;
}

int bitmap_block_fill(const uint8_t *const *records, int64_t n,
                      const int64_t *offsets, uint16_t *positions,
                      float *values) {
    for (int64_t r=0; r<n; ++r) {
        int64_t cursor=offsets[r], end=offsets[r+1];
        const uint8_t *record=records[r];
        for (int b=0; b<32; ++b) {
            unsigned mask=record[4+b];
            while (mask) {
                if (cursor>=end) return 0;
                positions[cursor++]=(uint16_t)(8*b+__builtin_ctz(mask));
                mask &= mask-1;
            }
        }
        if (cursor!=end) return 0;
        memcpy(values+offsets[r]*32,record+36,(size_t)(end-offsets[r])*128);
    }
    memset(values+offsets[n]*32,0,128);
    return 1;
}

/* Directly retain a Unity decision wave in an append-only block chunk.
 * offsets[0] is the preceding published boundary: never modify it. */
int retain_mapped_blocks(const uint8_t *const *records, int64_t n,
                         int64_t width, const int64_t *counts,
                         int64_t capacity, int64_t *offsets,
                         uint16_t *positions,float *values) {
    int64_t cursor=offsets[0], blocks=(width+31)/32;
    if (cursor<0 || cursor>capacity) return 0;
    for (int64_t r=0; r<n; ++r) {
        const uint8_t *record=records[r];
        const int64_t start=cursor, expected=counts[r];
        if (expected<0 || expected>capacity-cursor) return 0;
        for (int b=0; b<32; ++b) {
            unsigned mask=record[4+b];
            while (mask) {
                const int64_t position=8*b+__builtin_ctz(mask);
                if (position>=blocks || cursor-start>=expected) return 0;
                positions[cursor++]=(uint16_t)position;
                mask &= mask-1;
            }
        }
        if (cursor-start!=expected) return 0;
        const uint8_t *source=record+36;
        for (int64_t i=0; i<expected*32; ++i) {
            uint32_t u;
            memcpy(&u,source+i*4,4);
            if ((u&UINT32_C(0x7f800000))==UINT32_C(0x7f800000)) return 0;
            if (width%32 && positions[start+i/32]==blocks-1 &&
                    i%32>=width%32 && u!=0) return 0;
        }
        memcpy(values+start*32,source,(size_t)expected*128);
        offsets[r+1]=cursor;
    }
    return 1;
}

/* Write a dense mapped fallback directly into the collector's final
 * immutable sparse block columns. Stop before an unfit row; the caller
 * can retry it in a fresh chunk without publishing a partial row. */
int64_t retain_mapped_dense(const float *source,int64_t n,int64_t width,
        int64_t capacity,int64_t *offsets,uint16_t *positions,float *values) {
    int64_t cursor=offsets[0],blocks=(width+31)/32;
    if (cursor<0 || cursor>capacity || width<=0 || blocks>256) return -1;
    for (int64_t row=0;row<n;++row) {
        const float *input=source+row*width;
        uint16_t occupied[256];
        int64_t count=0;
        for (int64_t block=0;block<blocks;++block) {
            int64_t length=width-block*32;
            if (length>32) length=32;
            uint32_t any=0;
            for (int64_t i=0;i<length;++i) {
                uint32_t value=bits(input+block*32+i);
                if ((value&UINT32_C(0x7f800000))==UINT32_C(0x7f800000)) return -1;
                any|=value;
            }
            if (any) occupied[count++]=(uint16_t)block;
        }
        if (count>capacity-cursor) return row;
        for (int64_t i=0;i<count;++i) {
            int64_t block=occupied[i],length=width-block*32;
            if (length>32) length=32;
            positions[cursor]=(uint16_t)block;
            memcpy(values+cursor*32,input+block*32,(size_t)length*4);
            if (length<32)
                memset(values+cursor*32+length,0,(size_t)(32-length)*4);
            ++cursor;
        }
        offsets[row+1]=cursor;
    }
    return n;
}

/* Gather the immutable group table directly into position-major rows.
 * Source indices and ragged lengths have already passed wire validation. */
int pad_indexed_actions(const uint8_t *table,int64_t table_rows,
                        const int32_t *indices,int64_t index_count,
                        const int32_t *lengths,int64_t rows,int64_t maximum,
                        int64_t row_bytes,int64_t position_stride,uint8_t *out) {
    int64_t cursor=0;
    for (int64_t row=0;row<rows;++row) {
        const int64_t count=lengths[row];
        if (count<0 || count>maximum || count>index_count-cursor) return 0;
        for (int64_t pos=0;pos<count;++pos) {
            const int64_t source=indices[cursor++];
            if (source<0 || source>=table_rows) return 0;
            memcpy(out+pos*position_stride+row*row_bytes,table+source*row_bytes,(size_t)row_bytes);
        }
        for (int64_t pos=count;pos<maximum;++pos)
            memset(out+pos*position_stride+row*row_bytes,0,(size_t)row_bytes);
    }
    return cursor==index_count;
}

/* Gather group actions from immutable per-agent spans directly into the
 * position-major training destination, without an intermediate team table. */
int pad_segmented_actions(const uint8_t *const *parts,const int64_t *sizes,
        int64_t nparts,const int32_t *owners,const int32_t *local,int64_t table_rows,
        const int32_t *indices,int64_t total,const int32_t *lengths,int64_t rows,
        int64_t maximum,int64_t row_bytes,int64_t stride,uint8_t *out) {
    int64_t cursor=0;
    for (int64_t row=0;row<rows;++row) {
        const int64_t n=lengths[row];
        if (n<0 || n>maximum || n>total-cursor) return 0;
        for (int64_t pos=0;pos<n;++pos) {
            const int64_t logical=indices[cursor++];
            if (logical<0 || logical>=table_rows) return 0;
            const int64_t owner=owners[logical],source=local[logical];
            if (owner<0 || owner>=nparts || source<0 || source>=sizes[owner]) return 0;
            memcpy(out+pos*stride+row*row_bytes,parts[owner]+source*row_bytes,(size_t)row_bytes);
        }
        for (int64_t pos=n;pos<maximum;++pos)
            memset(out+pos*stride+row*row_bytes,0,(size_t)row_bytes);
    }
    return cursor==total;
}

/* Copy disjoint final-column spans without releasing and reacquiring
 * the Python GIL once for every small trajectory. Sources are contiguous;
 * destinations can be column slices of a wider final matrix. */
void copy_column_spans(const uintptr_t *jobs,int64_t count) {
    for (int64_t i=0;i<count;++i) {
        const uintptr_t *d=jobs+5*i;
        const uint8_t *src=(const uint8_t *)d[0];
        uint8_t *dst=(uint8_t *)d[1];
        const size_t rows=d[2],bytes=d[3],stride=d[4];
        if (stride==bytes) {
            memcpy(dst,src,rows*bytes);
        } else {
            for (size_t row=0;row<rows;++row)
                memcpy(dst+row*stride,src+row*bytes,bytes);
        }
    }
}

/* One dispatcher call for the entire frozen action column. Each job
 * describes validated source arrays and a disjoint final destination. */
int pad_action_jobs(const uintptr_t *jobs,int64_t count) {
    for (int64_t i=0;i<count;++i) {
        const uintptr_t *d=jobs+15*i;
        int ok;
        if (d[0])
            ok=pad_segmented_actions((const uint8_t *const *)d[1],(const int64_t *)d[2],
                d[3],(const int32_t *)d[4],(const int32_t *)d[5],d[6],
                (const int32_t *)d[7],d[8],(const int32_t *)d[9],
                d[10],d[11],d[12],d[13],(uint8_t *)d[14]);
        else
            ok=pad_indexed_actions((const uint8_t *)d[1],d[6],
                (const int32_t *)d[7],d[8],(const int32_t *)d[9],
                d[10],d[11],d[12],d[13],(uint8_t *)d[14]);
        if (!ok) return 0;
    }
    return 1;
}

/* Retain the packed GPU action ABI in the existing per-agent column banks.
 * Addresses refer only to live, caller-owned, validated numerical columns. */
int retain_packed_action_rows(const float *packed,int64_t count,
        const uintptr_t *addresses,const int32_t *rows,int64_t capacity) {
    for (int64_t i=0;i<count;++i) {
        const float *record=packed+i*56;
        const int64_t row=rows[i];
        if (row<0 || row>=capacity) return 0;
        for (int j=0;j<11;++j) {
            const double value=record[22+j];
            if (!(value>=-9223372036854775808.0 && value<9223372036854775808.0)) return 0;
        }
        for (int col=0;col<4;++col) if (!addresses[i*4+col]) return 0;
        memcpy((void *)(addresses[i*4]+row*44),record,44);
        int64_t *discrete=(int64_t *)(addresses[i*4+1]+row*88);
        for (int j=0;j<11;++j) discrete[j]=(int64_t)record[22+j];
        memcpy((void *)(addresses[i*4+2]+row*44),record+33,44);
        memcpy((void *)(addresses[i*4+3]+row*44),record+44,44);
    }
    return 1;
}

/* Each source is a borrowed contiguous arena span. Destination rows
 * stay in their existing final per-agent column layout. */
int retain_packed_action_cohort(const uintptr_t *jobs,int64_t job_count,
        const uintptr_t *addresses,const int32_t *rows,int64_t count,int64_t capacity) {
    int64_t cursor=0;
    for (int64_t job=0;job<job_count;++job) {
        const uintptr_t source=jobs[2*job], size=jobs[2*job+1];
        if (!source || size>(uint64_t)(count-cursor)) return 0;
        if (!retain_packed_action_rows((const float *)source,(int64_t)size,
                addresses+cursor*4,rows+cursor,capacity)) return 0;
        cursor+=(int64_t)size;
    }
    return cursor==count;
}

/* Build a focal-first group lookup directly, preserving the last focal
 * identity and first occurrence of each extra. No repeated owner/slot arrays. */
/* Intern dense wire identities in FIFO order. Every focal sample remains
 * distinct; group references resolve to the first focal or first extra. */
int64_t dense_wire_union(const int64_t *ids, int64_t total,
                         const int64_t *ends, const int64_t *focal_counts,
                         const int64_t *focal_starts, int64_t parts,
                         int64_t base, int64_t span, int64_t size,
                         int64_t *map, int64_t *resolved, int64_t *extras) {
    if (span<=0 || parts<=0 || total<=0 || size<0 || ends[0]!=0 ||
        ends[parts]!=total) return -1;
    for (int64_t i=0;i<span;++i) map[i]=-1;
    for (int64_t i=0;i<total;++i)
        if (ids[i]<base || ids[i]-base>=span) return -1;
    for (int64_t p=0;p<parts;++p) {
        int64_t lo=ends[p], hi=ends[p+1], n=focal_counts[p], start=focal_starts[p];
        if (lo<0 || hi<lo || hi>total || n<0 || n>hi-lo ||
            start<0 || start>size || n>size-start) return -1;
        for (int64_t j=0;j<n;++j) {
            int64_t k=ids[lo+j]-base, row=start+j;
            if (map[k]<0 || row<map[k]) map[k]=row;
        }
    }
    int64_t count=0;
    for (int64_t i=0;i<total;++i) {
        int64_t k=ids[i]-base;
        if (map[k]<0) {
            map[k]=size+count;
            extras[count++]=i;
        }
        resolved[i]=map[k];
    }
    return count;
}

int64_t group_observation_plan(const int32_t *focal,int64_t count,
        const int32_t *groups,int64_t total,const int32_t *lengths,
        int64_t maximum,int32_t *mapping,int64_t domain,
        int32_t *extras,int32_t *lookups) {
    int64_t cursor=0,extra_count=0;
    if (count<0 || total<0 || count+total>INT32_MAX || maximum<0) return -1;
    for (int64_t i=0;i<domain;++i) mapping[i]=-1;
    for (int64_t i=0;i<count;++i) {
        const int64_t code=focal[i];
        if (code<0 || code>=domain) return -1;
        mapping[code]=(int32_t)i;
    }
    for (int64_t row=0;row<count;++row) {
        const int64_t n=lengths[row];
        if (n<0 || n>maximum || n>total-cursor) return -1;
        int32_t *out=lookups+row*maximum;
        for (int64_t pos=0;pos<n;++pos) {
            const int64_t code=groups[cursor];
            if (code<0 || code>=domain) return -1;
            if (mapping[code]<0) {
                extras[extra_count]=(int32_t)cursor;
                mapping[code]=(int32_t)(count+extra_count++);
            }
            out[pos]=mapping[code];
            ++cursor;
        }
        for (int64_t pos=n;pos<maximum;++pos) out[pos]=-1;
    }
    return cursor==total ? extra_count : -1;
}

/* Accumulate the exact logical focal prefix without gathering its blocks.
 * Each float32 product is exactly representable in float64. Traverse rows
 * in logical order, including repeated observations, as the old reduction. */
int compact_focal_moments(const int64_t *const *offsets,
                          const uint16_t *const *positions,
                          const float *const *values,const int64_t *sizes,
                          int64_t nparts,const int32_t *owners,
                          const int32_t *rows,int64_t count,int64_t blocks,
                          double *sums,double *squares) {
    memset(sums,0,(size_t)blocks*32*sizeof(double));
    memset(squares,0,(size_t)blocks*32*sizeof(double));
    for (int64_t i=0;i<count;++i) {
        const int64_t part=owners ? owners[i] : 0;
        if (part<0 || part>=nparts) return 0;
        const int64_t row=rows ? rows[i] : i;
        if (row<0 || row>=sizes[part]) return 0;
        const int64_t first=offsets[part][row],last=offsets[part][row+1];
        if (first<0 || last<first || last>offsets[part][sizes[part]]) return 0;
        for (int64_t k=first;k<last;++k) {
            const int64_t pos=positions[part][k];
            if (pos>=blocks) return 0;
            const float *v=values[part]+k*32;
            double *s=sums+pos*32,*q=squares+pos*32;
            for (int c=0;c<32;++c) {
                const double x=v[c];
                s[c]+=x;
                q[c]+=x*x;
            }
        }
    }
    return 1;
}
"""

_PTR = ct.c_void_p
_I64 = ct.c_int64
_INT = ct.c_int


def compile_native_library(directory):
    """Compile the frozen runtime's C source for this host, once per WAN job."""
    import importlib.util
    windows = os.name == "nt"
    if not windows and not sys.platform.startswith("linux"):
        return None
    compiler = None if windows else shutil.which("cc") or shutil.which("gcc")
    if compiler:
        command = [compiler]
    elif importlib.util.find_spec("ziglang") is not None:
        command = [sys.executable, "-m", "ziglang", "cc"]
        if windows:
            import platform
            if platform.machine().lower() not in ("amd64", "x86_64"):
                return None
            command += ["-target", "x86_64-windows-gnu"]
    else:
        return None
    root = Path(directory).resolve()
    root.mkdir(parents=True, exist_ok=True)
    source = root / "pack.c"
    library = root / ("pack.dll" if windows else "pack.so")
    code = _SOURCE
    if windows:
        # Explicit exports are required for ctypes on PE/COFF. The C ABI
        # and algorithms are the same on both platforms.
        code = re.sub(r"(?m)^(void|int|int64_t) (\w+\()", r"__declspec(dllexport) \1 \2", code)
    source.write_text(code, encoding="ascii")
    subprocess.run(command + ["-O3", "-std=c11", "-shared"] +
                   ([] if windows else ["-fPIC"]) +
                   [str(source), "-o", str(library)],
                   check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                   timeout=180)
    return library


@lru_cache(maxsize=1)
def _library():
    # The WAN launcher builds one DLL/so before spawning its actors. No
    # process attempts to unlink a loaded Windows DLL, and siblings do not
    # spend their startup CPU budgets compiling identical source.
    selected = os.environ.get("BEES_NATIVE_PACK_LIBRARY")
    if selected == "0":
        return None
    try:
        if selected:
            library = Path(selected)
            if not library.is_absolute():
                raise ValueError("Native observation library path must be absolute.")
            native = ct.CDLL(str(library))
        elif sys.platform.startswith("linux"):
            # Preserve the existing standalone Linux path.
            with tempfile.TemporaryDirectory(prefix="bees-observation-pack-",
                    dir=os.environ.get("BEES_NATIVE_PACK_BUILD_DIR") or None) as directory:
                library = compile_native_library(directory)
                if library is None:
                    return None
                native = ct.CDLL(str(library))
        else:
            return None
        if hasattr(native,"publish_mapped_actions"):
            native.publish_mapped_actions.argtypes=[_PTR,_I64,_PTR,_I64,
                                                    _I64,_I64,_I64,_I64]
            native.publish_mapped_actions.restype=_INT
        native.mapped_reference_parts.argtypes=[
            _PTR,_PTR,_I64,_I64,_I64,_I64,_I64,_I64,_I64,_I64,_I64,
            _PTR,_PTR,_PTR,_PTR,_PTR]
        native.mapped_reference_parts.restype=_I64
        native.scan.argtypes=[_PTR,_I64,_I64,_PTR,_INT,_PTR,_PTR]
        native.scan.restype=None
        native.pack.argtypes=[_PTR,_I64,_I64,_I64,_PTR,_INT,_PTR,_PTR,_PTR,_PTR,
                              _PTR,_INT,_PTR,_I64,_I64,_I64,_PTR,_I64,_PTR]
        native.pack.restype=None
        native.graph_scan.argtypes=[_PTR,_PTR,_PTR,_INT,_INT,_I64,_I64,_I64,_I64,_PTR]
        native.graph_scan.restype=_INT
        native.graph_fill.argtypes=[_PTR,_PTR,_PTR,_INT,_INT,_I64,_PTR,_PTR,_PTR,_PTR]
        native.graph_fill.restype=None
        native.graph_fixed.argtypes=[_PTR,_PTR,_INT,_INT,_I64,_PTR,_PTR]
        native.graph_fixed.restype=None
        native.dense_graph_scan.argtypes=[_PTR,_PTR,_PTR,_PTR,_INT,_I64,_PTR,_INT,
                                         _I64,_I64,_I64,_PTR,_PTR,_PTR]
        native.dense_graph_scan.restype=_INT
        native.dense_graph_fill.argtypes=[_PTR,_PTR,_PTR,_PTR,_INT,_I64,_PTR,_INT,_I64,
                                         _PTR,_PTR,_PTR,_PTR,_INT,_I64,_I64,_PTR,_PTR,_PTR,_PTR]
        native.dense_graph_fill.restype=None
        native.scalar_blocks.argtypes=[_PTR,_PTR,_PTR,_I64,_I64,_I64,
                                       _PTR,_I64,_PTR,_PTR,_PTR,_I64,_PTR,_PTR]
        native.scalar_blocks.restype=_INT
        native.gather_block_rows.argtypes=[_PTR,_PTR,_I64,_PTR,_I64,_PTR,
                                           _PTR,_I64,_PTR,_PTR,_PTR,_PTR,_PTR]
        native.gather_block_rows.restype=_INT
        native.bitmap_block_offsets.argtypes=[_PTR,_I64,_I64,_PTR]
        native.bitmap_block_offsets.restype=_INT
        native.bitmap_block_fill.argtypes=[_PTR,_I64,_PTR,_PTR,_PTR]
        native.bitmap_block_fill.restype=_INT
        native.retain_mapped_blocks.argtypes=[_PTR,_I64,_I64,_PTR,_I64,_PTR,_PTR,_PTR]
        native.retain_mapped_blocks.restype=_INT
        native.retain_mapped_dense.argtypes=[_PTR,_I64,_I64,_I64,_PTR,_PTR,_PTR]
        native.retain_mapped_dense.restype=_I64
        native.pad_indexed_actions.argtypes=[_PTR,_I64,_PTR,_I64,_PTR,_I64,_I64,_I64,_I64,_PTR]
        native.pad_indexed_actions.restype=_INT
        native.pad_segmented_actions.argtypes=[_PTR,_PTR,_I64,_PTR,_PTR,_I64,
                                               _PTR,_I64,_PTR,_I64,_I64,_I64,_I64,_PTR]
        native.pad_segmented_actions.restype=_INT
        native.pad_action_jobs.argtypes=[_PTR,_I64]
        native.pad_action_jobs.restype=_INT
        native.copy_column_spans.argtypes=[_PTR,_I64]
        native.copy_column_spans.restype=None
        native.retain_packed_action_rows.argtypes=[_PTR,_I64,_PTR,_PTR,_I64]
        native.retain_packed_action_rows.restype=_INT
        if hasattr(native,"retain_packed_action_cohort"):
            native.retain_packed_action_cohort.argtypes=[_PTR,_I64,_PTR,_PTR,_I64,_I64]
            native.retain_packed_action_cohort.restype=_INT
        native.group_observation_plan.argtypes=[_PTR,_I64,_PTR,_I64,_PTR,
                                                _I64,_PTR,_I64,_PTR,_PTR]
        native.group_observation_plan.restype=_I64
        if hasattr(native,"dense_wire_union"):
            native.dense_wire_union.argtypes=[_PTR,_I64,_PTR,_PTR,_PTR,_I64,
                                              _I64,_I64,_I64,_PTR,_PTR,_PTR]
            native.dense_wire_union.restype=_I64
        native.compact_focal_moments.argtypes=[_PTR,_PTR,_PTR,_PTR,_I64,
                                             _PTR,_PTR,_I64,_I64,_PTR,_PTR]
        native.compact_focal_moments.restype=_INT
        print("[Bees native packing] C observation packer enabled.",flush=True)
        return native
    except (OSError, AttributeError, ValueError, subprocess.SubprocessError) as exc:
        print("[Bees native packing] using NumPy: "+str(exc)[:300],flush=True)
        return None


def available():
    return _library() is not None


def mapped_actions_available():
    return getattr(_library(),"publish_mapped_actions",None) is not None


def publish_mapped_actions(rows,jobs,capacity,header_bytes,checked_columns):
    """Copy a complete mapped cohort, releasing only authorized boundaries."""
    publish=getattr(_library(),"publish_mapped_actions",None)
    if publish is None:
        raise RuntimeError("Native mapped action publication is unavailable.")
    if (rows.dtype!=np.float32 or rows.ndim!=2
            or not rows.flags.c_contiguous or not rows.flags.aligned
            or jobs.dtype!=np.uint64 or jobs.ndim!=2 or jobs.shape[1]!=7
            or not jobs.flags.c_contiguous or not jobs.flags.aligned):
        raise ValueError("Invalid native packed action cohort.")
    status=publish(rows.ctypes.data,len(rows),jobs.ctypes.data,len(jobs),
                   capacity,rows.shape[1],header_bytes,checked_columns)
    if status<0:
        raise RuntimeError("Nonfinite packed arena actions.")
    if status!=1:
        raise RuntimeError("Mapped action publication has invalid range or boundary ownership.")


class MappedGraphSources:
    """Slot-owned descriptor arrays borrowing the original mapped storage."""
    _job=struct.Struct("<6Q")
    def __init__(self,capacity):
        self.capacity=capacity
        self.sources=np.empty(capacity,dtype=np.uintp)
        self.positions=np.empty(capacity,dtype=np.uintp)
        self.counts=np.empty(capacity,dtype=np.int64)
        self.encodings=np.empty(capacity,dtype=np.int64)
        self.totals=np.empty(2,dtype=np.int64)
        self.reference_jobs=(ct.c_uint64*(capacity*6))()
        self.references=[]
        self.borrowed={}
        self.reset()

    def reset(self):
        self.part_count=self.row_count=self.sparse_rows=self.source_bytes=0
        self.release()

    def __len__(self):
        return self.part_count

    def chunk_address(self,view):
        key=id(view)
        item=self.borrowed.get(key)
        if item is None:
            # The tiny exported view keeps the read-only mapping alive even
            # if a later descriptor replaces the cache's chunk generation.
            array=np.frombuffer(view,dtype=np.uint8,count=1)
            item=(array,int(array.ctypes.data))
            self.borrowed[key]=item
        return item[1]

    def append_references(self,data,count,arena_address,*,chunk_address=0,chunk_key=(0,0)):
        if (not isinstance(data,bytes) or not count or self.row_count+count>self.capacity
                or not count*12<=len(data)<=count*24):
            raise ValueError("Invalid mapped inference descriptor extent.")
        i=len(self.references)
        self._job.pack_into(self.reference_jobs,i*self._job.size,
                            len(data),count,arena_address,chunk_address,*chunk_key)
        self.references.append(data)
        self.row_count+=count

    def resolve(self):
        from bees_arena_shared_actions import (OBSERVATION_SLOT_BYTES,OBSERVATION_WIDTH,
            OBS_CHUNK_ROWS,OBS_CHUNK_BLOCKS,OBS_CHUNK_OFFSETS,OBS_CHUNK_POSITIONS,OBS_CHUNK_VALUES)
        native=_library()
        if native is None or not self.references:
            raise RuntimeError("Native mapped observation preparation is unavailable.")
        references=(ct.c_char_p*len(self.references))(*self.references)
        status=native.mapped_reference_parts(
            references,self.reference_jobs,len(self.references),self.row_count,
            OBSERVATION_SLOT_BYTES,OBSERVATION_WIDTH,OBS_CHUNK_ROWS,OBS_CHUNK_BLOCKS,
            OBS_CHUNK_OFFSETS,OBS_CHUNK_POSITIONS,OBS_CHUNK_VALUES,
            self.sources.ctypes.data,self.positions.ctypes.data,self.counts.ctypes.data,
            self.encodings.ctypes.data,self.totals.ctypes.data)
        if not status:
            raise ValueError("Invalid mapped observation references or producer ownership.")
        self.part_count=status
        self.sparse_rows=int(self.totals[0])
        self.source_bytes=int(self.totals[1])

    def release(self):
        self.references.clear()
        self.borrowed.clear()


_BITMAP_TABLE_WORKSPACE = threading.local()


def bitmap_block_table(width,rows,empty):
    """Build the final learner block table without per-row NumPy arrays."""
    native = _library()
    blocks = (width+31)//32
    if native is None or not 0<blocks<=256:
        return None
    count = len(rows)
    pointers = getattr(_BITMAP_TABLE_WORKSPACE,"pointers",None)
    if pointers is None or len(pointers)<count:
        pointers = _BITMAP_TABLE_WORKSPACE.pointers = np.empty(
            max(4096,1<<(max(1,count)-1).bit_length()),dtype=np.uintp)
    get_pointer = ct.pythonapi.PyBytes_AsString
    get_pointer.argtypes = (ct.py_object,)
    get_pointer.restype = _PTR
    # rows owns all immutable byte objects throughout both native calls.
    for index,row in enumerate(rows):
        record = row.record
        if type(record) is not bytes or len(record)!=36+row.block_count*128:
            raise ValueError("Invalid retained bitmap record.")
        pointers[index] = get_pointer(record)
    offsets = empty(count+1,dtype=np.int64)
    if not native.bitmap_block_offsets(pointers.ctypes.data,count,blocks,offsets.ctypes.data):
        raise ValueError("Invalid retained bitmap positions.")
    # Independently check each validated record's extent before the C copy.
    if any(int(offsets[i+1])-int(offsets[i])!=row.block_count
           for i,row in enumerate(rows)):
        raise ValueError("Invalid retained bitmap block count.")
    positions = empty(int(offsets[-1]),dtype=np.uint16)
    values = empty((len(positions)+1,32),dtype=np.float32)
    if not native.bitmap_block_fill(pointers.ctypes.data,count,offsets.ctypes.data,
                                    positions.ctypes.data,values.ctypes.data):
        raise ValueError("Invalid retained bitmap table.")
    return offsets,positions,values


def retain_mapped_bitmap_rows(width,records,counts,offsets,positions,values):
    """Copy one validated mapped wave into existing learner block columns."""
    native = _library()
    count = len(records)
    if native is not None:
        workspace = getattr(_BITMAP_TABLE_WORKSPACE,"retain",None)
        if workspace is None or len(workspace[0])<count:
            size = max(256,1<<(max(1,count)-1).bit_length())
            workspace = _BITMAP_TABLE_WORKSPACE.retain = (
                np.empty(size,dtype=np.uintp),np.empty(size,dtype=np.int64))
        pointers,sizes = workspace
        # A frombuffer view neither copies nor owns the Unity payload.
        for i,record in enumerate(records):
            pointers[i] = np.frombuffer(record,dtype=np.uint8).ctypes.data
            sizes[i] = counts[i]
        if not native.retain_mapped_blocks(pointers.ctypes.data,count,width,sizes.ctypes.data,
                    len(positions),offsets.ctypes.data,positions.ctypes.data,values.ctypes.data):
            raise ValueError("Invalid mapped observation block values.")
        return
    cursor = int(offsets[0])
    blocks = (width+31)//32
    for i,record in enumerate(records):
        local = np.flatnonzero(np.unpackbits(np.frombuffer(record,dtype=np.uint8,
                                  count=32,offset=4),bitorder="little"))
        source = np.frombuffer(record,dtype="<f4",offset=36).reshape(-1,32)
        stop = cursor+counts[i]
        if (len(local)!=counts[i] or stop>len(positions)
                or (len(local) and local[-1]>=blocks) or not np.isfinite(source).all()
                or (width%32 and len(local) and local[-1]==blocks-1
                    and source[-1,width%32:].view(np.uint32).any())):
            raise ValueError("Invalid mapped observation block values.")
        positions[cursor:stop] = local
        values[cursor:stop] = source
        offsets[i+1] = cursor = stop


def retain_mapped_dense_rows(matrix,offsets,positions,values):
    """Append whole finite dense rows directly into existing block columns."""
    if (matrix.ndim!=2 or matrix.dtype!=np.float32
            or not matrix.flags.c_contiguous or not matrix.flags.aligned
            or not 0<matrix.shape[1]<=8192
            or offsets.shape!=(len(matrix)+1,) or offsets.dtype!=np.int64
            or positions.ndim!=1 or positions.dtype!=np.uint16
            or values.shape!=(len(positions)+1,32) or values.dtype!=np.float32
            or not all(a.flags.c_contiguous and a.flags.aligned and a.flags.writeable
                       for a in (offsets,positions,values))
            or not 0<=offsets[0]<=len(positions)):
        raise ValueError("Invalid mapped dense block layout.")
    native = _library()
    if native is not None:
        result = native.retain_mapped_dense(matrix.ctypes.data,len(matrix),matrix.shape[1],
            len(positions),offsets.ctypes.data,positions.ctypes.data,values.ctypes.data)
        if result<0:
            raise ValueError("Nonfinite mapped dense observation.")
        return result
    cursor = int(offsets[0])
    width = matrix.shape[1]
    full,tail = divmod(width,32)
    for i,row in enumerate(matrix):
        if not np.isfinite(row).all():
            raise ValueError("Nonfinite mapped dense observation.")
        bits = row.view(np.uint32)
        local = np.flatnonzero(np.bitwise_or.reduce(bits[:full*32].reshape(full,32),axis=1))
        trailing = bool(tail and bits[full*32:].any())
        count = len(local)+int(trailing)
        if count>len(positions)-cursor:
            return i
        stop = cursor+len(local)
        positions[cursor:stop] = local
        values[cursor:stop] = row[:full*32].reshape(full,32)[local]
        cursor = stop
        if trailing:
            positions[cursor] = full
            values[cursor].fill(0)
            values[cursor,:tail] = row[full*32:]
            cursor += 1
        offsets[i+1] = cursor
    return len(matrix)


def pad_indexed_action_rows(table,indices,lengths,destination):
    """One native gather, with exact zero padding and no intermediate table."""
    rows = len(lengths)
    maximum = destination.shape[0]
    if (table.ndim!=2 or indices.ndim!=1 or lengths.ndim!=1
            or indices.dtype!=np.int32 or lengths.dtype!=np.int32
            or destination.shape!=(maximum,rows,table.shape[1])
            or destination.dtype!=table.dtype or not destination.flags.writeable
            or not all(a.flags.c_contiguous for a in (table,indices,lengths))):
        raise ValueError("Invalid indexed action gather layout.")
    if not maximum or not rows:
        if len(indices):
            raise ValueError("Invalid empty indexed action gather.")
        return
    row_bytes = table.shape[1]*table.dtype.itemsize
    if (destination.strides[2]!=table.dtype.itemsize
            or destination.strides[1]!=row_bytes
            or destination.strides[0]<rows*row_bytes):
        raise ValueError("Invalid indexed action destination strides.")
    native = _library()
    if native is not None:
        if not native.pad_indexed_actions(table.ctypes.data,len(table),indices.ctypes.data,
                    len(indices),lengths.ctypes.data,rows,maximum,
                    row_bytes,destination.strides[0],destination.ctypes.data):
            raise ValueError("Invalid indexed action gather extent.")
        return
    destination.fill(0)
    starts = np.cumsum(lengths,dtype=np.int64)-lengths
    for pos in range(maximum):
        valid = np.flatnonzero(lengths>pos)
        destination[pos,valid] = table[indices[starts[valid]+pos]]


def pad_segmented_action_rows(table,indices,lengths,destination):
    """Gather from a validated immutable table directly into a final batch."""
    parts,owners,local = table.parts,table.owners,table.local
    rows = len(lengths)
    maximum = destination.shape[0]
    first = parts[0]
    if (destination.shape!=(maximum,rows,first.shape[1])
            or destination.dtype!=first.dtype or not destination.flags.writeable
            or any(a.ndim!=1 or a.dtype!=np.int32 or not a.flags.c_contiguous
                   or not a.flags.aligned for a in (indices,lengths))):
        raise ValueError("Invalid segmented action gather layout.")
    if not rows or not maximum:
        if len(indices):
            raise ValueError("Invalid empty segmented action gather.")
        return
    row_bytes = first.shape[1]*first.dtype.itemsize
    if (destination.strides[2]!=first.dtype.itemsize
            or destination.strides[1]!=row_bytes
            or destination.strides[0]<rows*row_bytes):
        raise ValueError("Invalid segmented action destination strides.")
    native = _library()
    if native is not None:
        # The table owns and validates all parts once per upload. Do
        # not rebuild their pointer vector for every trajectory gather.
        if not native.pad_segmented_actions(table.addresses.ctypes.data,table.sizes.ctypes.data,
                    len(parts),owners.ctypes.data,local.ctypes.data,len(owners),
                    indices.ctypes.data,len(indices),lengths.ctypes.data,rows,maximum,
                    row_bytes,destination.strides[0],destination.ctypes.data):
            raise ValueError("Invalid segmented action gather extent.")
        return
    destination.fill(0)
    starts = np.cumsum(lengths,dtype=np.int64)-lengths
    for pos in range(maximum):
        valid = np.flatnonzero(lengths>pos)
        logical = indices[starts[valid]+pos]
        source = owners[logical]
        for owner in np.unique(source):
            select = source==owner
            destination[pos,valid[select]] = parts[owner][local[logical[select]]]


def copy_column_spans(jobs):
    """Copy immutable contiguous sources into disjoint final output slices.

    Callers own the output and retain every source until this call returns.
    Unlike repeated NumPy assignment or concatenate, the native batch
    relinquishes the GIL only once, even for thousands of short trajectories.
    """
    native = _library()
    if native is None:
        return False
    descriptors = []
    for source,destination in jobs:
        if (type(source) is not np.ndarray or type(destination) is not np.ndarray
                or source.ndim not in (1,2) or source.shape!=destination.shape
                or source.dtype!=destination.dtype or source.dtype.hasobject
                or not source.flags.c_contiguous or not destination.flags.writeable):
            return False
        rows = len(source)
        if not rows or not source.size:
            continue
        row_bytes = source.dtype.itemsize*(source.shape[1] if source.ndim==2 else 1)
        stride = destination.strides[0]
        if (stride<row_bytes or (source.ndim==2
                and destination.strides[1]!=source.dtype.itemsize)):
            return False
        descriptors.append((source.ctypes.data,destination.ctypes.data,
                            rows,row_bytes,stride))
    if descriptors:
        packed = np.asarray(descriptors,dtype=np.uintp)
        native.copy_column_spans(packed.ctypes.data,len(packed))
    return True


def pad_action_jobs(jobs):
    """Gather an entire indexed action column with one native call."""
    from bees_wan_transport import _IndexedActionRows, _SegmentedActionTable
    native = _library()
    if native is None:
        return False
    descriptors = []
    for source,lengths,destination in jobs:
        if type(source) is not _IndexedActionRows:
            return False
        table,indices = source.table,source.indices
        rows,maximum = len(lengths),destination.shape[0]
        segmented = type(table) is _SegmentedActionTable
        if not segmented and type(table) is not np.ndarray:
            return False
        if (indices.ndim!=1 or lengths.ndim!=1
                or indices.dtype!=np.int32 or lengths.dtype!=np.int32
                or not all(a.flags.c_contiguous and a.flags.aligned for a in (indices,lengths))
                or destination.shape!=(maximum,rows,table.shape[1])
                or destination.dtype!=table.dtype or not destination.flags.writeable):
            raise ValueError("Invalid batched action gather layout.")
        if not rows or not maximum:
            if len(indices):
                raise ValueError("Invalid empty batched action gather.")
            continue
        row_bytes = table.shape[1]*table.dtype.itemsize
        if (destination.strides[2]!=table.dtype.itemsize
                or destination.strides[1]!=row_bytes
                or destination.strides[0]<rows*row_bytes):
            raise ValueError("Invalid batched action destination strides.")
        if segmented:
            head = (1,table.addresses.ctypes.data,table.sizes.ctypes.data,
                    len(table.parts),table.owners.ctypes.data,table.local.ctypes.data)
        else:
            if table.ndim!=2 or not table.flags.c_contiguous:
                raise ValueError("Invalid batched action table.")
            head = (0,table.ctypes.data,0,0,0,0)
        descriptors.append((*head,len(table),indices.ctypes.data,len(indices),
                            lengths.ctypes.data,rows,maximum,row_bytes,
                            destination.strides[0],destination.ctypes.data))
    if descriptors:
        packed = np.asarray(descriptors,dtype=np.uintp)
        if not native.pad_action_jobs(packed.ctypes.data,len(packed)):
            raise ValueError("Invalid batched action gather extent.")
    return True


def retain_packed_action_rows(packed,addresses,rows,capacity):
    """Batch-copy training fields into already reserved per-agent columns.

    The collector owns all destination arrays until this call returns.
    False preserves the original NumPy assignment fallback, including
    unusual discrete values for which a native integer cast is unsafe.
    """
    count = len(packed)
    if (packed.shape!=(count,56) or packed.dtype!=np.float32
            or addresses.shape!=(count,4) or addresses.dtype!=np.uintp
            or rows.shape!=(count,) or rows.dtype!=np.int32
            or not all(a.flags.c_contiguous and a.flags.aligned
                       for a in (packed,addresses,rows))):
        return False
    native = _library()
    return bool(native is not None and native.retain_packed_action_rows(
        packed.ctypes.data,count,addresses.ctypes.data,rows.ctypes.data,capacity))


def retain_packed_action_cohort(jobs,addresses,rows,capacity):
    """Copy all arena spans into caller-owned, prevalidated final columns."""
    count = len(rows)
    if (jobs.ndim!=2 or jobs.shape[1]!=2 or jobs.dtype!=np.uintp
            or addresses.shape!=(count,4) or addresses.dtype!=np.uintp
            or rows.shape!=(count,) or rows.dtype!=np.int32
            or not all(a.flags.c_contiguous and a.flags.aligned
                       for a in (jobs,addresses,rows))):
        return False
    native = _library()
    return bool(native is not None and hasattr(native,"retain_packed_action_cohort")
                and native.retain_packed_action_cohort(jobs.ctypes.data,len(jobs),
                    addresses.ctypes.data,rows.ctypes.data,count,capacity))


def dense_wire_union(identities, ends, focal_counts, focal_starts, base, span, size):
    """Resolve the bounded direct-domain union in one GIL-free call."""
    native = _library()
    if native is None or not hasattr(native,"dense_wire_union"):
        return None
    arrays = (identities, ends, focal_counts, focal_starts)
    if (not all(isinstance(a,np.ndarray) and a.dtype==np.int64 and a.ndim==1
                and a.flags.c_contiguous and a.flags.aligned for a in arrays)
            or len(ends)!=len(focal_counts)+1 or len(focal_counts)!=len(focal_starts)
            or not 0<span<=2*1024**2 or base<0 or size<0):
        return None
    mapping = np.empty(span,dtype=np.int64)
    resolved = np.empty(len(identities),dtype=np.int64)
    extras = np.empty(len(identities),dtype=np.int64)
    count = native.dense_wire_union(identities.ctypes.data,len(identities),
                ends.ctypes.data,focal_counts.ctypes.data,focal_starts.ctypes.data,
                len(focal_counts),base,span,size,mapping.ctypes.data,
                resolved.ctypes.data,extras.ctypes.data)
    if count<0:
        return None
    return resolved,extras[:count]


def group_observation_plan(focal_ids,group_ids,lengths,domain,maximum,empty):
    """Build the exact direct-domain group plan without NumPy repeat/sort passes."""
    arrays = (focal_ids,group_ids,lengths)
    if (not all(isinstance(a,np.ndarray) and a.dtype==np.int32
                and a.ndim==1 and a.flags.c_contiguous and a.flags.aligned
                for a in arrays)
            or len(focal_ids)!=len(lengths) or domain<=0 or maximum<=0
            or len(focal_ids)+len(group_ids)>np.iinfo(np.int32).max):
        return None
    native = _library()
    if native is None:
        return None
    count,total = len(focal_ids),len(group_ids)
    mapping = np.empty(domain,dtype=np.int32)
    extras = np.empty(total,dtype=np.int32)
    lookups = empty((count,maximum),dtype=np.int32)
    if (lookups.shape!=(count,maximum) or lookups.dtype!=np.int32
            or not lookups.flags.c_contiguous or not lookups.flags.writeable):
        raise ValueError("Invalid group observation lookup destination.")
    extra_count = native.group_observation_plan(
        focal_ids.ctypes.data,count,group_ids.ctypes.data,total,lengths.ctypes.data,
        maximum,mapping.ctypes.data,domain,extras.ctypes.data,lookups.ctypes.data)
    if extra_count<0:
        raise ValueError("Invalid group observation lookup extent.")
    row_ids = focal_ids
    if extra_count:
        row_ids = empty(count+extra_count,dtype=np.int32)
        row_ids[:count] = focal_ids
        row_ids[count:] = group_ids[extras[:extra_count]]
    return row_ids,lookups


def compact_focal_moments(pools,count,owners=None,rows=None):
    """Reduce physical compact blocks directly; no focal-prefix copy."""
    native = _library()
    if native is None or not count:
        return None
    parts = len(pools)
    workspace = getattr(_BITMAP_TABLE_WORKSPACE,"moments",None)
    if workspace is None or len(workspace[0])<parts:
        capacity = max(16,1<<(max(1,parts)-1).bit_length())
        workspace = _BITMAP_TABLE_WORKSPACE.moments = (
            np.empty(capacity,dtype=np.uintp),np.empty(capacity,dtype=np.uintp),
            np.empty(capacity,dtype=np.uintp),np.empty(capacity,dtype=np.int64))
    offsets,positions,values,sizes = workspace
    width,blocks = pools[0].width,pools[0].blocks
    from mlagents.torch_utils import torch
    for i,pool in enumerate(pools):
        if (pool.width!=width or pool.device.type!="cpu"
                or pool.offsets.dtype!=np.int64 or pool.positions.dtype!=np.uint16
                or pool.offsets.ndim!=1 or pool.positions.ndim!=1
                or not pool.offsets.flags.c_contiguous or not pool.positions.flags.c_contiguous
                or not len(pool.offsets) or pool.offsets[0]!=0
                or pool.offsets[-1]!=len(pool.positions)
                or tuple(pool.values.shape)!=(len(pool.positions)+1,32)
                or not pool.values.is_contiguous() or pool.values.dtype!=torch.float32):
            return None
        offsets[i],positions[i] = pool.offsets.ctypes.data,pool.positions.ctypes.data
        values[i],sizes[i] = pool.values.data_ptr(),len(pool)
    if owners is not None:
        if (rows is None or owners.dtype!=np.int32 or rows.dtype!=np.int32
                or not owners.flags.c_contiguous or not rows.flags.c_contiguous
                or len(owners)<count or len(rows)<count):
            return None
    elif rows is not None or parts!=1 or count>sizes[0]:
        return None
    sums = np.empty(blocks*32,dtype=np.float64)
    squares = np.empty_like(sums)
    if not native.compact_focal_moments(offsets.ctypes.data,positions.ctypes.data,
            values.ctypes.data,sizes.ctypes.data,parts,
            None if owners is None else owners.ctypes.data,
            None if rows is None else rows.ctypes.data,count,blocks,
            sums.ctypes.data,squares.ctypes.data):
        raise ValueError("Invalid compact focal observation reference.")
    mean = sums[:width]/count
    square_sum = squares[:width]
    if np.isfinite(mean).all() and np.isfinite(square_sum).all():
        return mean,np.maximum(0.,square_sum-count*mean*mean)
    return None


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


def pack_scalar_blocks(table, rows, *, max_bytes, require_savings, segment_ends=None):
    """Return (handled, arrays); an admitted row keeps its exact float bits."""
    native=_library()
    if native is None:
        return False,None
    width=int(table.width)
    ids=np.require(rows,dtype=np.int64,requirements=["C","A"])
    wire_offsets=np.require(table.offsets,dtype=np.int64,requirements=["C","A"])
    bitmap=table.occupancy
    source=table.values
    segments=(np.require(segment_ends,dtype=np.int64,requirements=["C","A"])
              if segment_ends is not None else np.empty(0,dtype=np.int64))
    if (ids.ndim!=1 or not len(ids) or width<=0 or (width+31)//32>65535
            or bitmap.dtype!=np.uint8 or bitmap.ndim!=2
            or bitmap.shape[1]!=(width+7)//8 or not bitmap.flags.c_contiguous
            or source.dtype!=np.uint8 or source.ndim!=1 or not source.flags.c_contiguous
            or wire_offsets.shape!=(len(bitmap)+1,)):
        return False,None
    counts=np.empty(len(ids),dtype=np.int64)
    common=(bitmap.ctypes.data,source.ctypes.data,wire_offsets.ctypes.data,
            len(bitmap),source.nbytes,width,ids.ctypes.data,len(ids),counts.ctypes.data)
    if not native.scalar_blocks(*common,None,segments.ctypes.data,len(segments),None,None):
        raise ValueError("Malformed scalar observation blocks.")
    offsets=np.empty(len(ids)+1,dtype=np.int64)
    offsets[0]=0
    np.cumsum(counts,out=offsets[1:])
    blocks=int(offsets[-1])
    sentinels=max(1,len(segments))
    size=offsets.nbytes+blocks*130+sentinels*128
    if size>max_bytes or (require_savings and size*4>len(ids)*width*4*3):
        return True,None
    positions=np.empty(blocks,dtype=np.uint16)
    values=np.empty((blocks+sentinels,32),dtype=np.float32)
    if not native.scalar_blocks(*common,offsets.ctypes.data,segments.ctypes.data,
                                len(segments),positions.ctypes.data,values.ctypes.data):
        raise ValueError("Scalar observation block count changed.")
    if len(segments):
        values[offsets[segments]+np.arange(len(segments))]=0
    else:
        values[-1].fill(0)
    return True,(offsets,positions,values)


def compact_block_sources(pools):
    """Register immutable physical observation storage once per logical pool."""
    if _library() is None:
        return None
    if any(pool.device.type!="cpu" or pool.offsets.dtype!=np.int64
           or not pool.offsets.flags.c_contiguous or not pool.offsets.flags.aligned
           or pool.positions.dtype!=np.uint16 or not pool.positions.flags.c_contiguous
           or not pool.positions.flags.aligned or not pool.values.is_contiguous()
           for pool in pools):
        return None
    counts=np.asarray([len(pool) for pool in pools],dtype=np.int64)
    source_offsets=(_PTR*len(pools))(*(pool.offsets.ctypes.data for pool in pools))
    source_positions=(_PTR*len(pools))(*(pool.positions.ctypes.data for pool in pools))
    source_values=(_PTR*len(pools))(*(pool.values.data_ptr() for pool in pools))
    return pools,counts,source_offsets,source_positions,source_values


def compact_block_gatherer(pools, owners, rows, ids, offsets, *, sources=None):
    """Bind selected logical rows to immutable physical storage."""
    native=_library()
    if native is None:
        return None
    if sources is None:
        sources=compact_block_sources(pools)
    if sources is None:
        return None
    backing,counts,source_offsets,source_positions,source_values=sources
    if backing is not pools:
        raise ValueError("Compact gather sources do not own the requested physical pools.")
    owners=np.require(owners,dtype=np.int32,requirements=["C","A"])
    rows=np.require(rows,dtype=np.int32,requirements=["C","A"])
    ids=np.require(ids,dtype=np.int64,requirements=["C","A"])
    offsets=np.require(offsets,dtype=np.int64,requirements=["C","A"])

    def gather(first,last,positions,values):
        # The closure holds the source storage alive until the synchronous
        # native call returns, including when a pinned output slab is used.
        if not native.gather_block_rows(
                owners.ctypes.data,rows.ctypes.data,len(owners),
                ids[first:last].ctypes.data,last-first,offsets[first:last+1].ctypes.data,
                counts.ctypes.data,len(pools),source_offsets,source_positions,source_values,
                positions.ctypes.data,values.ctypes.data):
            raise RuntimeError("Invalid compact observation gather map.")
    return gather


def _graph_scratch(scratch,key,shape,dtype):
    storage=scratch.get(key)
    size=prod(shape)
    if storage is None or storage.size<size or storage.dtype!=np.dtype(dtype):
        storage=np.empty(max(1,1 << max(0,(size-1).bit_length())),dtype=dtype)
        scratch[key]=storage
    return storage[:size].reshape(shape)


def graph_family_capacity(active,batch,slots,quantum,*,coarse=False):
    """Keep empty/low-density graphs cheap; coalesce high-density layouts."""
    if not active:
        return 0
    limit=batch*slots+1
    capacity=min(limit,quantum)
    while capacity<=active:
        # The first two buckets stay unchanged for sparse battles.
        # Above them, a threefold step reduces shape combinations
        # across independently populated families.
        capacity*=3 if coarse and capacity>=2*quantum else 2
    return min(capacity,limit)


def _graph_destinations(families,batch,quantum,attention,meta,fixed_shapes,
                        action_mask,scratch,layout_selector=None,*,exact=False):
    nf=len(families)
    dest=_graph_scratch(scratch,"dest",(nf,5),np.int64)
    capacities=[]
    singleton=[]
    for f,(_,_,slots,_) in enumerate(families):
        active = int(meta[f,0])
        capacities.append(active if exact else graph_family_capacity(active,batch,slots,quantum,
                                                coarse=True))
        singleton.append(bool(meta[f,1]))
    if layout_selector is not None:
        selected=layout_selector(batch,tuple(capacities),tuple(singleton))
        if selected is not None:
            selected_capacities,selected_singleton=selected
            # The captured execution path must be at least as general as
            # the actual observations. Empty tails use zero features and
            # -1 indices; CSR offsets exclude all of them.
            if (len(selected_capacities)!=nf or len(selected_singleton)!=nf
                    or any(capacity<required or capacity>batch*slots+1
                           or (captured and not actual)
                           for capacity,required,captured,actual,(_,_,slots,_)
                           in zip(selected_capacities,capacities,selected_singleton,
                                  singleton,families))):
                raise RuntimeError("Incompatible inference graph layout.")
            capacities=list(selected_capacities)
            singleton=list(selected_singleton)
    index_size=feature_size=0
    for f,(_,_,_,width) in enumerate(families):
        capacity=capacities[f]
        dest[f]=(index_size,capacity,feature_size,-1,width)
        index_size+=capacity
        feature_size+=capacity*width
    segments=[]
    for f,(name,_,slots,_) in enumerate(families):
        if (attention or (not exact and singleton[f])) and name!="parent" and capacities[f]:
            dest[f,3]=index_size
            index_size+=batch+1
            segments.append((f,1 << (min(slots,capacities[f])-1).bit_length()))
    fixed_dest=_graph_scratch(scratch,"fixed_dest",(3,2),np.int64)
    for f,shape in enumerate(fixed_shapes):
        width=prod(shape)
        fixed_dest[f]=(feature_size,width)
        feature_size+=batch*width
    mask_size=0
    if action_mask is not None:
        if (not isinstance(action_mask,np.ndarray) or action_mask.dtype!=np.float32
                or action_mask.ndim!=2 or action_mask.shape[0]!=batch
                or not action_mask.flags.c_contiguous or not action_mask.flags.aligned):
            return None
        mask_size=action_mask.size
    return dest,fixed_dest,capacities,singleton,segments,index_size,feature_size,mask_size


def prepare_mapped_graph_parts(parts, *, width, families, ranges, batch, quantum,
                              attention, weapon_start, weapon_end, weapon_stride,
                              self_weapon_start, self_weapon_slots, self_weapon_width,
                              faction_start, action_mask, pinned, scratch,
                              layout_selector=None,exact=False):
    """Build compact inputs directly from borrowed dense or sparse rows.

    Exact CPU batches have no sentinel rows, graph capacity, or padding.
    """
    native=_library()
    if native is None or not parts or weapon_stride<=0:
        return None
    direct=isinstance(parts,MappedGraphSources)
    if direct:
        n=parts.row_count
        sources=parts.sources.ctypes.data
        positions=parts.positions.ctypes.data
        counts=parts.counts
        encodings=parts.encodings
    else:
        from bees_arena_shared_actions import IndexedObservationRow
        counts_list=[]
        encodings_list=[]
        sources=(_PTR*len(parts))()
        positions=(_PTR*len(parts))()
        for i,a in enumerate(parts):
            if isinstance(a,IndexedObservationRow):
                pos,val = a.positions,a.values
                if (pos.ndim!=1 or pos.dtype!=np.uint16 or val.dtype!=np.float32
                        or val.shape!=(len(pos),32) or len(pos)>(width+31)//32
                        or not all(x.flags.c_contiguous and x.flags.aligned for x in (pos,val))):
                    return None
                counts_list.append(1)
                encodings_list.append(len(pos))
                sources[i]=val.ctypes.data
                positions[i]=pos.ctypes.data
                continue
            if (not isinstance(a,np.ndarray) or not a.flags.c_contiguous
                    or not a.flags.aligned or not len(a)):
                return None
            address=a.ctypes.data
            if a.dtype==np.float32 and a.ndim==2 and a.shape[1]==width:
                counts_list.append(len(a))
                encodings_list.append(-1)
            elif (a.dtype==np.uint8 and a.ndim==1 and address%4==0
                  and 36<=len(a)<width*4 and (len(a)-36)%128==0):
                counts_list.append(1)
                encodings_list.append((len(a)-36)//128)
            else:
                return None
            sources[i]=address
        n=sum(counts_list)
    nf=len(families)
    if (not 0<n<=batch or (exact and (n!=batch or attention or layout_selector is not None))
            or any(not 1<=slots<=64 or size<1 or start<0
                             or start+slots*size>width
                             or (f<3 and not 0<=weapon_start<=weapon_end<=size)
                             for f,(_,start,slots,size) in enumerate(families))
            or any(start<0 or size<0 or start+size>width for start,size in ranges)
            or not 0<=faction_start<width
            or not 0<=self_weapon_start<=width-self_weapon_slots*self_weapon_width):
        return None
    descriptors,fixed_ranges=_layout(tuple(families),tuple(ranges))
    if not direct:
        counts=_graph_scratch(scratch,"dense_counts",(len(parts),),np.int64)
        counts[:]=counts_list
        encodings=_graph_scratch(scratch,"mapped_encodings",(len(parts),),np.int64)
        encodings[:]=encodings_list
    lookups=_graph_scratch(scratch,"mapped_lookups",(n,(width+31)//32),np.int16)
    meta=_graph_scratch(scratch,"meta",(nf,2),np.int64)
    masks=_graph_scratch(scratch,"dense_masks",(n,nf),np.uint64)
    if not native.dense_graph_scan(sources,positions,counts.ctypes.data,encodings.ctypes.data,
            len(parts),width,descriptors.ctypes.data,nf,weapon_start,weapon_end,weapon_stride,
            meta.ctypes.data,masks.ctypes.data,lookups.ctypes.data):
        return None
    fixed_shapes=((sum(size for _,size in ranges),),
                  (self_weapon_slots,self_weapon_width),(1,))
    plan=_graph_destinations(families,batch,quantum,attention,meta,fixed_shapes,
                             action_mask,scratch,layout_selector,exact=exact)
    if plan is None:
        return None
    dest,fixed_dest,capacities,singleton,segments,index_size,feature_size,mask_size=plan
    indices,features=pinned(index_size,feature_size+mask_size)
    iv,fv=indices.numpy(),features.numpy()
    cursors=_graph_scratch(scratch,"cursors",(nf,),np.int64)
    native.dense_graph_fill(sources,positions,counts.ctypes.data,encodings.ctypes.data,
        len(parts),width,descriptors.ctypes.data,nf,batch,masks.ctypes.data,
        lookups.ctypes.data,dest.ctypes.data,fixed_ranges.ctypes.data,len(ranges),
        self_weapon_start,faction_start,fixed_dest.ctypes.data,iv.ctypes.data,
        fv.ctypes.data,cursors.ctypes.data)
    if mask_size:
        fv[feature_size:]=action_mask.reshape(-1)
    return indices,features,tuple(capacities),tuple(singleton),tuple(segments),fixed_shapes


def prepare_graph_parts(parts, *, families, batch, quantum, attention,
                        weapon_start, weapon_end, weapon_stride, action_mask,
                        pinned, scratch, layout_selector=None):
    """Build flat graph inputs directly from lossless compact wire chunks.

    Native work is two passes over sparse entities, independent of Python
    and of the original dense observation size. Return None for unsupported
    wire layouts; the caller retains the exact original fallback.
    """
    native=_library()
    if native is None or not parts:
        return None
    n=sum(p.count for p in parts)
    if not 0<n<=batch or weapon_stride<=0:
        return None
    nf=len(families)
    nparts=len(parts)
    desc=_graph_scratch(scratch,"source_desc",(nparts*nf,5),np.int64)
    meta=_graph_scratch(scratch,"meta",(nf,2),np.int64)
    sources_i=(_PTR*(nparts*nf))()
    sources_f=(_PTR*(nparts*nf))()
    fixed_src=(_PTR*(nparts*3))()
    fixed_desc=_graph_scratch(scratch,"fixed_desc",(nparts,2),np.int64)
    fixed_shapes=(parts[0].fixed.shape[1:],parts[0].self_weapons.shape[1:],
                  parts[0].faction.shape[1:])

    def valid(a,dtype,shape):
        return (isinstance(a,np.ndarray) and a.dtype==dtype and a.shape==shape
                and a.flags.c_contiguous and a.flags.aligned)

    row=0
    for p,part in enumerate(parts):
        if part.count<=0:
            return None
        fixed_desc[p]=(part.count,row)
        for j,(value,shape) in enumerate(zip((part.fixed,part.self_weapons,part.faction),fixed_shapes)):
            if not valid(value,np.float32,(part.count,*shape)):
                return None
            fixed_src[p*3+j]=value.ctypes.data
        for f,(name,_,slots,width) in enumerate(families):
            ids,values=part.families[name]
            if (not valid(ids,np.int32,(len(ids),))
                    or not valid(values,np.float32,(len(ids),width))
                    or (f<3 and not 0<=weapon_start<=weapon_end<=width)):
                return None
            i=p*nf+f
            desc[i]=(len(ids),row,slots,width,part.count)
            sources_i[i]=ids.ctypes.data
            sources_f[i]=values.ctypes.data
        row+=part.count
    if not native.graph_scan(sources_i,sources_f,desc.ctypes.data,nparts,nf,batch,
                             weapon_start,weapon_end,weapon_stride,meta.ctypes.data):
        return None
    plan=_graph_destinations(families,batch,quantum,attention,meta,fixed_shapes,
                             action_mask,scratch,layout_selector)
    if plan is None:
        return None
    dest,fixed_dest,capacities,singleton,segments,index_size,feature_size,mask_size=plan
    indices,features=pinned(index_size,feature_size+mask_size)
    iv,fv=indices.numpy(),features.numpy()
    cursors=_graph_scratch(scratch,"cursors",(nf,),np.int64)
    native.graph_fill(sources_i,sources_f,desc.ctypes.data,nparts,nf,batch,
                      dest.ctypes.data,iv.ctypes.data,fv.ctypes.data,cursors.ctypes.data)
    native.graph_fixed(fixed_src,fixed_desc.ctypes.data,nparts,3,batch,
                       fixed_dest.ctypes.data,fv.ctypes.data)
    if mask_size:
        fv[feature_size:]=action_mask.reshape(-1)
    return indices,features,tuple(capacities),tuple(singleton),tuple(segments),fixed_shapes
