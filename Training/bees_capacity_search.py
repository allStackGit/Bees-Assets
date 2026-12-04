"""Bounded coarse-to-fine population search for local and remote collectors.

The caller owns resource limits, measurement windows, trial locks and rollback.
This function only chooses an unmeasured integer population. Rates must refer
to the same recipe, GPU placement and other actor topology.
"""
from __future__ import annotations


def best_population(rates):
    # Exact observed throughput wins; prefer the smaller population on ties.
    return max(rates, key=lambda count: (rates[count], -count))


def next_population_probe(rates, current, minimum, upper, direction, step_floor=1):
    """Return (next_count or None, direction), without inventing observations.

    Walk upward in coarse increments while throughput improves meaningfully.
    If the best is the smallest measured population, check below it as well.
    Then bisect the measured intervals immediately surrounding the best until
    no feasible unmeasured neighboring integer remains.

    This is a local search, not a proof of a global maximum or statistical
    significance. The caller periodically repeats it as workload changes.
    """
    if not rates or current not in rates:
        raise ValueError("Population search requires a measured current point.")
    best = best_population(rates)
    if direction > 0:
        previous = max((count for count in rates if count < current), default=None)
        improving = previous is None or rates[current] >= 1.02 * rates[previous]
        if current == max(rates) and improving:
            candidate = min(upper, current + max(step_floor, current // 4))
            if candidate > current and candidate not in rates:
                return candidate, 1
        direction = -1
    if direction < 0:
        lowest = min(rates)
        if best == lowest and lowest > minimum:
            candidate = max(minimum, lowest - max(step_floor, lowest // 4))
            if candidate not in rates and candidate <= upper:
                return candidate, -1
        direction = 0

    below = max((count for count in rates if count < best), default=best)
    above = min((count for count in rates if count > best), default=best)
    candidates = []
    for left, right in ((below, best), (best, above)):
        if right - left > 1:
            candidate = min(upper, (left + right) // 2)
            if left < candidate < right and candidate not in rates:
                candidates.append((right - left, candidate))
    if candidates:
        # Refine the widest adjacent measured interval first.
        return max(candidates, key=lambda item: (item[0], -item[1]))[1], 0
    return None, 0
