"""Circular policy distribution for a normalized aim angle (one turn = 2).

The wrapped Cauchy provides exact, differentiable per-angle log density and
entropy, with inverse-CDF sampling suitable for tensor-only inference. Its
concentration is supplied per observation/weapon, not a global parameter.
"""
import math

import torch


MAX_CONCENTRATION = 1.0 - 1.0e-4


def wrap_angle(angle):
    """Map a normalized angle to [-1, 1), with no privileged seam."""
    return angle - 2.0 * torch.floor((angle + 1.0) * 0.5)


class CircularAimDistribution:
    """Independent wrapped-Cauchy distributions over normalized angles.

    `location` and `concentration_logits` have identical tensor shapes.
    Circular variance is 1 - concentration (not linear angle variance).
    Density and entropy are with respect to normalized angles, not radians.
    """

    def __init__(self, location, concentration_logits):
        self.location = wrap_angle(location.float())
        self.concentration = torch.sigmoid(concentration_logits.float()) * MAX_CONCENTRATION

    def deterministic_sample(self):
        return self.location

    def sample(self):
        # Inverse CDF: tan(delta/2) = ((1-rho)/(1+rho))*tan(U/2).
        # U is uniform on [-pi, pi). Use a nonnegative half-angle cosine
        # to avoid an atan2 branch and keep tensor export straightforward.
        half = (torch.rand_like(self.location) - 0.5) * math.pi
        rho = self.concentration
        scale = (1.0 - rho) / (1.0 + rho)
        offset = (2.0 / math.pi) * torch.atan(
            scale * torch.sin(half) / torch.cos(half).clamp_min(1.0e-8)
        )
        return wrap_angle(self.location + offset)

    def log_prob(self, value):
        rho = self.concentration
        half_delta = (value.float() - self.location) * (math.pi * 0.5)
        # Equivalent to 1+rho^2-2*rho*cos(delta), but numerically stable
        # even when a sharply concentrated policy samples its exact mode.
        denominator = (1.0 - rho).square() + 4.0 * rho * torch.sin(half_delta).square()
        log_normalizer = torch.log1p(-rho) + torch.log1p(rho)
        return log_normalizer - math.log(2.0) - torch.log(denominator)

    def entropy_per_angle(self):
        rho = self.concentration
        return math.log(2.0) + torch.log1p(-rho) + torch.log1p(rho)

    def circular_variance(self):
        return 1.0 - self.concentration

    def exported_model_output(self):
        return self.sample()
