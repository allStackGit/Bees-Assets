"""Native experience records for the offline Bees MA-POCA learner."""

from typing import Any, NamedTuple


class NativeAgentStatus(NamedTuple):
    obs: list
    reward: float
    action: Any
    done: bool


class NativeAgentExperience(NamedTuple):
    obs: list
    reward: float
    done: bool
    action: Any
    action_probs: Any
    action_mask: Any
    prev_action: Any
    interrupted: bool
    memory: Any
    group_status: Any
    group_reward: float


class NativeGroupStatusView:
    """Read shared teammate statuses while omitting one agent by identity."""

    __slots__ = ("_entries", "_excluded_agent_id", "_length")

    def __init__(self, entries, excluded_agent_id):
        self._entries = entries
        self._excluded_agent_id = excluded_agent_id
        # Both trajectory builders include the current live agent in the
        # cached team rows, so its filtered view is exactly one shorter.
        self._length = len(entries) - 1

    def __len__(self):
        return self._length

    def __iter__(self):
        return (status for agent_id, status in self._entries
                if agent_id != self._excluded_agent_id)


class NativePocaTrajectory(NamedTuple):
    steps: list
    next_obs: list
    next_group_obs: list
    agent_id: str
    behavior_id: str

    @property
    def done_reached(self) -> bool:
        return self.steps[-1].done

    @property
    def all_group_dones_reached(self) -> bool:
        return all(status.done for status in self.steps[-1].group_status)

    @property
    def interrupted(self) -> bool:
        return self.steps[-1].interrupted

    def to_agentbuffer(self):
        """Write the pinned ML-Agents v26 POCA row contract into its buffer."""
        import numpy as np
        from mlagents.trainers.buffer import (
            AgentBuffer,
            BufferKey,
            ObservationKeyPrefix,
        )

        buffer = AgentBuffer()
        observation_fields = [
            buffer[(ObservationKeyPrefix.OBSERVATION, index)]
            for index in range(len(self.steps[0].obs))
        ]
        next_observation_fields = [
            buffer[(ObservationKeyPrefix.NEXT_OBSERVATION, index)]
            for index in range(len(self.steps[0].obs))
        ]
        group_observation_fields = [
            buffer[(ObservationKeyPrefix.GROUP_OBSERVATION, index)]
            for index in range(len(self.steps[0].obs))
        ]
        next_group_observation_fields = [
            buffer[(ObservationKeyPrefix.NEXT_GROUP_OBSERVATION, index)]
            for index in range(len(self.steps[0].obs))
        ]
        group_continuous_field = buffer[BufferKey.GROUP_CONTINUOUS_ACTION]
        group_discrete_field = buffer[BufferKey.GROUP_DISCRETE_ACTION]
        groupmate_rewards_field = buffer[BufferKey.GROUPMATE_REWARDS]
        group_reward_field = buffer[BufferKey.GROUP_REWARD]
        group_next_continuous_field = buffer[BufferKey.GROUP_NEXT_CONT_ACTION]
        group_next_discrete_field = buffer[BufferKey.GROUP_NEXT_DISC_ACTION]
        masks_field = buffer[BufferKey.MASKS]
        done_field = buffer[BufferKey.DONE]
        group_dones_field = buffer[BufferKey.GROUP_DONES]
        continuous_action_field = buffer[BufferKey.CONTINUOUS_ACTION]
        discrete_action_field = buffer[BufferKey.DISCRETE_ACTION]
        next_continuous_action_field = buffer[BufferKey.NEXT_CONT_ACTION]
        next_discrete_action_field = buffer[BufferKey.NEXT_DISC_ACTION]
        continuous_log_probs_field = buffer[BufferKey.CONTINUOUS_LOG_PROBS]
        discrete_log_probs_field = buffer[BufferKey.DISCRETE_LOG_PROBS]
        action_mask_field = buffer[BufferKey.ACTION_MASK]
        previous_action_field = buffer[BufferKey.PREV_ACTION]
        environment_rewards_field = buffer[BufferKey.ENVIRONMENT_REWARDS]
        memory_field = (
            buffer[BufferKey.MEMORY]
            if self.steps[0].memory is not None else None
        )
        obs = self.steps[0].obs
        for step_index, experience in enumerate(self.steps):
            is_last_step = step_index == len(self.steps) - 1
            next_obs = (
                self.steps[step_index + 1].obs
                if not is_last_step else self.next_obs
            )
            observation_count = len(obs)
            for index in range(observation_count):
                observation_fields[index].append(obs[index])
                next_observation_fields[index].append(next_obs[index])

            teammate_continuous = []
            teammate_discrete = []
            teammate_rewards = []
            group_dones = []
            group_observations = [[] for _ in range(observation_count)]
            for status in experience.group_status:
                teammate_rewards.append(status.reward)
                teammate_continuous.append(status.action.continuous)
                teammate_discrete.append(status.action.discrete)
                group_dones.append(status.done)
                for index, teammate_observation in enumerate(status.obs):
                    group_observations[index].append(teammate_observation)
            group_continuous_field.append(teammate_continuous)
            group_discrete_field.append(teammate_discrete)
            groupmate_rewards_field.append(teammate_rewards)
            group_reward_field.append(experience.group_reward)

            next_continuous = []
            next_discrete = []
            next_group_observations = [[] for _ in range(observation_count)]
            next_statuses = (
                self.steps[step_index + 1].group_status
                if not is_last_step else experience.group_status
            )
            for status in next_statuses:
                next_continuous.append(status.action.continuous)
                next_discrete.append(status.action.discrete)
                if not is_last_step:
                    for index, teammate_observation in enumerate(status.obs):
                        next_group_observations[index].append(teammate_observation)
            if is_last_step:
                for teammate in self.next_group_obs:
                    for index, teammate_observation in enumerate(teammate):
                        next_group_observations[index].append(teammate_observation)
            group_next_continuous_field.append(next_continuous)
            group_next_discrete_field.append(next_discrete)

            for index in range(observation_count):
                group_observation_fields[index].append(group_observations[index])
                next_group_observation_fields[index].append(
                    next_group_observations[index]
                )

            if experience.memory is not None:
                if memory_field is None:
                    memory_field = buffer[BufferKey.MEMORY]
                memory_field.append(experience.memory)
            masks_field.append(1.0)
            done_field.append(experience.done)
            group_dones_field.append(group_dones)
            continuous_action_field.append(experience.action.continuous)
            discrete_action_field.append(experience.action.discrete)

            if not is_last_step:
                next_action = self.steps[step_index + 1].action
                next_continuous_action = next_action.continuous
                next_discrete_action = next_action.discrete
            else:
                next_continuous_action = np.zeros_like(experience.action.continuous)
                next_discrete_action = np.zeros_like(experience.action.discrete)
            next_continuous_action_field.append(next_continuous_action)
            next_discrete_action_field.append(next_discrete_action)
            continuous_log_probs_field.append(experience.action_probs.continuous)
            discrete_log_probs_field.append(experience.action_probs.discrete)

            if experience.action_mask is not None:
                # Capture action masks are boolean arrays. The original
                # concatenate-then-subtract path allocated both an
                # intermediate bool array and the final int64 array for
                # every decision. Fill the exact same 0/1 int64 values in
                # one allocation instead.
                mask = np.empty(
                    sum(branch.size for branch in experience.action_mask),
                    dtype=np.int64,
                )
                offset = 0
                for branch in experience.action_mask:
                    end = offset + branch.size
                    np.subtract(1, branch, out=mask[offset:end])
                    offset = end
                action_mask_field.append(mask, padding_value=1)
            else:
                action_shape = experience.action.discrete.shape
                action_mask_field.append(
                    np.ones(action_shape, dtype=np.float32), padding_value=1
                )
            previous_action_field.append(experience.prev_action)
            environment_rewards_field.append(experience.reward)
            obs = next_obs
        return buffer
