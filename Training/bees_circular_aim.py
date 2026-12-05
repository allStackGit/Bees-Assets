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

    @classmethod
    def from_parameters(cls, location, concentration):
        """Already wrapped and bounded parameters from the fused GPU path."""
        instance = cls.__new__(cls)
        instance.location = location
        instance.concentration = concentration
        return instance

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


def cartesian_location(direction):
    """Map a two-component mean to a circular location without singular gradients.

    No exploration or action gate depends on the length of this vector.
    Avoid atan2 at the origin (including its undefined backward derivative).
    """
    direction = direction.float()
    # Scalar Gather exports the component with an explicit rank reduction.
    # The legacy ONNX Split/Squeeze lowering of unbind can infer a spurious axis.
    x, y = direction.select(-1, 0), direction.select(-1, 1)
    valid = x.square() + y.square() >= 1.0e-8
    x = torch.where(valid, x, torch.ones_like(x))
    y = torch.where(valid, y, torch.zeros_like(y))
    return torch.atan2(y, x) / math.pi


class CircularWeaponAimHead(torch.nn.Module):
    """Shared weapon head: angle location, precision and independent retain/change logits.

    Gate indices are 0=retain, 1=change. The caller must mask change for
    nonexistent weapon slots. A retained angle has no likelihood contribution.
    """

    def __init__(self, input_size):
        super().__init__()
        self.location = torch.nn.Linear(input_size, 2)
        self.concentration_logits = torch.nn.Linear(input_size, 1)
        self.change_logits = torch.nn.Linear(input_size, 2)
        for layer in (self.location, self.concentration_logits, self.change_logits):
            torch.nn.init.kaiming_normal_(layer.weight, nonlinearity="linear")
            with torch.no_grad():
                layer.weight.mul_(0.1)
                layer.bias.zero_()
        with torch.no_grad():
            self.location.bias[0] = 0.1

    def forward(self, features):
        return (CircularAimDistribution(cartesian_location(self.location(features)),
                                        self.concentration_logits(features).select(-1, 0)),
                self.change_logits(features))


class MixedAimContinuousDistribution:
    """Continuous ML-Agents distribution surface for move, angle and communication.

    The separate categorical retain/change branches are handled by the action
    model. Keep angle density and entropy per dimension available for PPO's
    weapon activity and retain/change masking; never apply Gaussian formulas to
    the angle channels.
    """

    def __init__(self, movement, aim, communication):
        self.movement = movement
        self.aim = aim
        self.communication = communication
        self.aim_start = movement.mean.shape[-1]
        self.aim_end = self.aim_start + aim.location.shape[-1]
        # ML-Agents clips raw continuous samples to [-3,3], then divides by 3
        # on the environment/export path. Only our angle uses the full circle.
        self.angle_scale = 3.0

    def sample(self):
        return torch.cat((self.movement.sample(), self.angle_scale * self.aim.sample(),
                          self.communication.sample()), dim=-1)

    def deterministic_sample(self):
        return torch.cat((self.movement.deterministic_sample(),
                          self.angle_scale * self.aim.deterministic_sample(),
                          self.communication.deterministic_sample()), dim=-1)

    def log_prob(self, value):
        return torch.cat((self.movement.log_prob(value[..., :self.aim_start]),
                          self.aim.log_prob(value[..., self.aim_start:self.aim_end] / self.angle_scale),
                          self.communication.log_prob(value[..., self.aim_end:])), dim=-1)

    def entropy_per_dimension(self):
        def gaussian_entropy(dist):
            return 0.5 * torch.log(2.0 * math.pi * math.e * dist.std.square() + 1.0e-7)

        return torch.cat((gaussian_entropy(self.movement), self.aim.entropy_per_angle(),
                          gaussian_entropy(self.communication)), dim=-1)

    def entropy(self):
        return self.entropy_per_dimension().mean(dim=-1, keepdim=True)

    def exported_model_output(self):
        return torch.cat((self.movement.exported_model_output(),
                          self.angle_scale * self.aim.exported_model_output(),
                          self.communication.exported_model_output()), dim=-1)


def conditional_aim_statistics(angle_distribution, sampled_angle, change_action, change_logits):
    """Return angle log density and entropy for the independent change gate.

    Mask the angle's sampled log density when the gate selects retain. Its
    conditional entropy is weighted by P(change), not the sampled gate, so
    the entropy gradient also reaches the gate. The categorical gate's own
    likelihood and entropy are separate and must still be included by PPO.
    """
    active = change_action.to(dtype=angle_distribution.location.dtype)
    p_change = torch.softmax(change_logits, dim=-1)[..., 1]
    return (angle_distribution.log_prob(sampled_angle) * active,
            angle_distribution.entropy_per_angle() * p_change)
