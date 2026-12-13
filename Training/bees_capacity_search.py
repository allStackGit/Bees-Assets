"""Incumbent-first capacity tuning for local and remote collectors."""
from __future__ import annotations

MIN_GAIN = 0.01
EARLY_LOSS = 0.15
MIN_RETRY_SECONDS = 300
EXPLORATION_FRACTION = 0.10


def best_population(rates):
    return max(rates, key=lambda count: (rates[count], -count))


def qualified_population(rates, min_gain=MIN_GAIN):
    """The first observation is the incumbent; require a meaningful gain."""
    incumbent = next(iter(rates))
    for candidate, rate in rates.items():
        if rate > rates[incumbent] and rate >= rates[incumbent] * (1 + min_gain):
            incumbent = candidate
    return incumbent


def trial_retry_delay(reference, candidate, seconds, overhead=60):
    """Recover estimated lost training time at a ten-percent exploration budget.

    Charge transition/warmup separately. This is an opportunity-cost estimate,
    not a guaranteed global bound across independently scheduled workers.
    """
    if reference > 0 and candidate >= reference * (1 + MIN_GAIN):
        # The new incumbent pays back the transition rather than losing
        # throughput. Continue climbing instead of waiting over an hour.
        return 60
    loss = max(0., 1-candidate/reference) if reference > 0 else 1.
    return max(MIN_RETRY_SECONDS, (max(0.,seconds)*loss+overhead)/EXPLORATION_FRACTION)


def fresh_experience_delta(current, previous):
    """Cap supply by both newly accepted rows and actual PPO ingress.

    In legacy modes without delivery accounting, retain the accepted-row
    estimate. A change in accounting mode or a reset invalidates the window.
    """
    if len(current) != 2 or len(previous) != 2:
        return None
    accepted, delivered = current
    old_accepted, old_delivered = previous
    if any(type(v) is not int or v < 0 for v in (accepted, old_accepted)):
        return None
    delta = accepted - old_accepted
    if delta < 0:
        return None
    if delivered is None and old_delivered is None:
        return delta
    if any(type(v) is not int or v < 0 for v in (delivered, old_delivered)):
        return None
    return min(delta, delivered-old_delivered) if delivered >= old_delivered else None


def sustainable_minibatch_rate(minibatches, elapsed, experiences, accepted, supply_elapsed):
    """Cap completed optimizer throughput by fresh learning experience supply."""
    if (elapsed <= 0 or supply_elapsed <= 0 or experiences <= 0 or minibatches < 0
            or accepted is None or accepted < 0):
        return None
    return min(minibatches / elapsed, (accepted / supply_elapsed) * minibatches / experiences)


def population_step(count):
    """A modest trial large enough to measure gains at high populations."""
    return max(1,(count+9)//10)


def next_population_probe(rates, current, minimum, upper, direction, step_floor=1,
                          min_relative_gain=MIN_GAIN, refinement_floor=1):
    """Climb at most three improving neighbors under one unchanged trial lease.

    A loss ends the round; the owner restores the qualified incumbent and
    charges the exploration cost before trying the other direction.
    """
    if not rates or current not in rates:
        raise ValueError("Population search requires a measured current point.")
    if len(rates)>=4:
        return None, direction
    if len(rates)>1 and qualified_population(rates,min_relative_gain)!=current:
        return None, direction
    preferred = 1 if direction>=0 else -1
    for sign in ((preferred,) if len(rates)>1 else (preferred,-preferred)):
        candidate=max(minimum,min(upper,current+sign*max(1,step_floor)))
        if (minimum<=candidate<=upper and (candidate-current)*sign>0
                and candidate not in rates):
            return candidate,sign
    return None,preferred


def next_supply_probe(rates, current, minimum, upper, step_floor=1):
    """Cold-start discovery: climb improving neighbors and check both directions."""
    if current not in rates:
        raise ValueError("Supply search requires a measured current point.")
    incumbent=qualified_population(rates)
    # Explore both sides of the retained incumbent, not just the
    # initially preferred direction. A poor neighbor is evidence about
    # that point, not the unmeasured opposite side.
    stride=max(1,step_floor)
    preferred=(1 if current>=incumbent else -1)
    if current!=incumbent:
        preferred=-preferred
    elif len(rates)>1:
        previous=list(rates)[-2]
        preferred=1 if current>previous else -1
    for sign in (preferred,-preferred):
        candidate=max(minimum,min(upper,incumbent+sign*stride))
        if not minimum<=candidate<=upper or (candidate-incumbent)*sign<=0 or candidate in rates:
            continue
        # Do not jump over an already measured inferior point when
        # a different step size is chosen at the next population.
        if any(min(incumbent,candidate)<n<max(incumbent,candidate)
               and rates[n]<rates[incumbent]*(1+MIN_GAIN) for n in rates):
            continue
        return candidate
    return None
