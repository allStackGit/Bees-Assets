"""Bounded coarse-to-fine population search for local and remote collectors.

The caller owns resource limits, measurement windows, trial locks and rollback.
This function only chooses an unmeasured integer population. Rates must refer
to the same recipe, GPU placement and other actor topology.
"""
from __future__ import annotations


def best_population(rates):
    # Exact observed throughput wins; prefer the smaller population on ties.
    return max(rates, key=lambda count: (rates[count], -count))


def next_population_probe(rates, current, minimum, upper, direction, step_floor=1,
                          min_relative_gain=0.0, refinement_floor=1):
    """Return (next_count or None, direction), without inventing observations.

    Walk upward in coarse increments while observed throughput improves.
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
        improving = previous is None or rates[current] > rates[previous]*(1+min_relative_gain)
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
        if right - left > max(1, refinement_floor):
            candidate = min(upper, (left + right) // 2)
            if left < candidate < right and candidate not in rates:
                candidates.append((right - left, candidate))
    if candidates:
        # Refine the widest adjacent measured interval first.
        return max(candidates, key=lambda item: (item[0], -item[1]))[1], 0
    return None, 0


def next_supply_probe(rates, current, minimum, upper):
    """Explore a sparse full-domain grid, then refine around its best point.

    Initial worker discovery need not assume that a starting population or
    thread count lies near a good operating point. A plateau near the start
    must not hide a better, more distant allocation. Bounds are supplied
    by measured resource headroom and the worker's explicit lease.
    """
    if current not in rates:
        raise ValueError("Supply search requires a measured current point.")
    if upper < minimum:
        return None
    feasible = {point: rate for point, rate in rates.items()
                if minimum <= point <= upper}
    if not feasible:
        return None
    if upper-minimum <= 7:
        anchors = set(range(minimum,upper+1))
    else:
        anchors = {minimum,upper}
        distance = 1
        while minimum+distance < upper:
            anchors.add(minimum+distance)
            distance *= 2
    unmeasured = anchors.difference(feasible)
    if unmeasured:
        return min(unmeasured,key=lambda point:(abs(point-current),-point))
    best = best_population(feasible)
    below = max((point for point in feasible if point<best),default=best)
    above = min((point for point in feasible if point>best),default=best)
    intervals = [(right-left,(left+right)//2)
                 for left,right in ((below,best),(best,above)) if right-left>1]
    return max(intervals,key=lambda item:(item[0],-item[1]))[1] if intervals else None
