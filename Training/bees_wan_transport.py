"""Per-uploader adaptive lossless trajectory encoding.

Use accepted requests to estimate CPU and link costs. Never change an encoded
cohort during retries or choose raw on an unmeasured slow link.
"""
from __future__ import annotations


class UploadEncoding:
    def __init__(self):
        self.cost = {}
        self.wire_ratio = None
        self.wire_seconds_per_byte = None
        self.successes = 0
        self.raw_cooldown_until = 0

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
