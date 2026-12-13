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
    group_status: list
    group_reward: float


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
        obs = self.steps[0].obs
        for step_index, experience in enumerate(self.steps):
            is_last_step = step_index == len(self.steps) - 1
            next_obs = (
                self.steps[step_index + 1].obs
                if not is_last_step else self.next_obs
            )
            observation_count = len(obs)
            for index in range(observation_count):
                buffer[(ObservationKeyPrefix.OBSERVATION, index)].append(obs[index])
                buffer[(ObservationKeyPrefix.NEXT_OBSERVATION, index)].append(
                    next_obs[index]
                )

            teammate_continuous = []
            teammate_discrete = []
            teammate_rewards = []
            for status in experience.group_status:
                teammate_rewards.append(status.reward)
                teammate_continuous.append(status.action.continuous)
                teammate_discrete.append(status.action.discrete)
            buffer[BufferKey.GROUP_CONTINUOUS_ACTION].append(teammate_continuous)
            buffer[BufferKey.GROUP_DISCRETE_ACTION].append(teammate_discrete)
            buffer[BufferKey.GROUPMATE_REWARDS].append(teammate_rewards)
            buffer[BufferKey.GROUP_REWARD].append(experience.group_reward)

            next_continuous = []
            next_discrete = []
            next_statuses = (
                self.steps[step_index + 1].group_status
                if not is_last_step else experience.group_status
            )
            for status in next_statuses:
                next_continuous.append(status.action.continuous)
                next_discrete.append(status.action.discrete)
            buffer[BufferKey.GROUP_NEXT_CONT_ACTION].append(next_continuous)
            buffer[BufferKey.GROUP_NEXT_DISC_ACTION].append(next_discrete)

            for index in range(observation_count):
                group_obs = [status.obs[index] for status in experience.group_status]
                if is_last_step:
                    group_next_obs = [
                        teammate[index] for teammate in self.next_group_obs
                    ]
                else:
                    group_next_obs = [
                        status.obs[index]
                        for status in self.steps[step_index + 1].group_status
                    ]
                buffer[(ObservationKeyPrefix.GROUP_OBSERVATION, index)].append(
                    group_obs
                )
                buffer[(ObservationKeyPrefix.NEXT_GROUP_OBSERVATION, index)].append(
                    group_next_obs
                )

            if experience.memory is not None:
                buffer[BufferKey.MEMORY].append(experience.memory)
            buffer[BufferKey.MASKS].append(1.0)
            buffer[BufferKey.DONE].append(experience.done)
            buffer[BufferKey.GROUP_DONES].append(
                [status.done for status in experience.group_status]
            )
            buffer[BufferKey.CONTINUOUS_ACTION].append(
                experience.action.continuous
            )
            buffer[BufferKey.DISCRETE_ACTION].append(experience.action.discrete)

            if not is_last_step:
                next_action = self.steps[step_index + 1].action
                next_continuous_action = next_action.continuous
                next_discrete_action = next_action.discrete
            else:
                next_continuous_action = np.zeros_like(experience.action.continuous)
                next_discrete_action = np.zeros_like(experience.action.discrete)
            buffer[BufferKey.NEXT_CONT_ACTION].append(next_continuous_action)
            buffer[BufferKey.NEXT_DISC_ACTION].append(next_discrete_action)
            buffer[BufferKey.CONTINUOUS_LOG_PROBS].append(
                experience.action_probs.continuous
            )
            buffer[BufferKey.DISCRETE_LOG_PROBS].append(
                experience.action_probs.discrete
            )

            if experience.action_mask is not None:
                mask = 1 - np.concatenate(experience.action_mask)
                buffer[BufferKey.ACTION_MASK].append(mask, padding_value=1)
            else:
                action_shape = experience.action.discrete.shape
                buffer[BufferKey.ACTION_MASK].append(
                    np.ones(action_shape, dtype=np.float32), padding_value=1
                )
            buffer[BufferKey.PREV_ACTION].append(experience.prev_action)
            buffer[BufferKey.ENVIRONMENT_REWARDS].append(experience.reward)
            obs = next_obs
        return buffer
