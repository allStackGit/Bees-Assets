"""Incumbent-first capacity tuning for local and remote collectors."""
from __future__ import annotations

MIN_GAIN = 0.01
EARLY_LOSS = 0.15
MIN_RETRY_SECONDS = 1800
EXPLORATION_FRACTION = 0.01


def best_population(rates):
    return max(rates, key=lambda count: (rates[count], -count))


def qualified_population(rates, min_gain=MIN_GAIN):
    """The first observation is the incumbent; require a meaningful gain."""
    incumbent = next(iter(rates))
    for candidate, rate in rates.items():
        if rate >= rates[incumbent] * (1 + min_gain):
            incumbent = candidate
    return incumbent


def trial_retry_delay(reference, candidate, seconds, overhead=60):
    """Recover estimated lost training time at a one-percent budget.

    Charge transition/warmup separately. This is an opportunity-cost estimate,
    not a guaranteed global bound across independently scheduled workers.
    """
    if reference > 0 and candidate >= reference * (1 + MIN_GAIN):
        # The new incumbent pays back the transition rather than losing
        # throughput. Continue climbing instead of waiting over an hour.
        return 60
    loss = max(0., 1-candidate/reference) if reference > 0 else 1.
    return max(MIN_RETRY_SECONDS, (max(0.,seconds)*loss+overhead)/EXPLORATION_FRACTION)


def sustainable_minibatch_rate(minibatches, elapsed, experiences, accepted, supply_elapsed):
    """Cap completed optimizer throughput by fresh learning experience supply."""
    if elapsed <= 0 or supply_elapsed <= 0 or experiences <= 0 or minibatches < 0 or accepted < 0:
        return None
    return min(minibatches / elapsed, (accepted / supply_elapsed) * minibatches / experiences)


def population_step(count):
    """A modest trial large enough to measure gains at high populations."""
    return max(1,(count+9)//10)


def next_population_probe(rates, current, minimum, upper, direction, step_floor=1,
                          min_relative_gain=MIN_GAIN, refinement_floor=1):
    """One adjacent candidate per established-incumbent measurement round."""
    if not rates or current not in rates:
        raise ValueError("Population search requires a measured current point.")
    if len(rates)>1:
        return None, direction
    preferred = 1 if direction>=0 else -1
    for sign in (preferred,-preferred):
        candidate=max(minimum,min(upper,current+sign*max(1,step_floor)))
        if (minimum<=candidate<=upper and candidate!=current
                and candidate not in rates):
            return candidate,sign
    return None,preferred


def next_supply_probe(rates, current, minimum, upper, step_floor=1):
    """Cold-start discovery: walk one neighbor while it improves materially."""
    if current not in rates:
        raise ValueError("Supply search requires a measured current point.")
    if len(rates)==1:
        return next_population_probe(rates,current,minimum,upper,1,step_floor)[0]
    incumbent=qualified_population(rates)
    if incumbent!=current:
        return None
    previous=list(rates)[-2]
    candidate=max(minimum,min(upper,current+(1 if current>previous else -1)*max(1,step_floor)))
    return candidate if minimum<=candidate<=upper and candidate!=current and candidate not in rates else None
