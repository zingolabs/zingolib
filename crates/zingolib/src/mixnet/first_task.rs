#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Observation {
    TaskCompleted,
    TaskFailed,
    GraceElapsed,
    SentinelAnswered,
    SentinelSilent,
}

impl Observation {
    pub(crate) fn of_sentinel(evidence: zl_netutils::sentinel::ExitEvidence) -> Observation {
        match evidence.proves_the_exit() {
            true => Observation::SentinelAnswered,
            false => Observation::SentinelSilent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    KeepWaiting,
    ProbeSentinel,
    Stand,
    Convict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trial {
    AwaitingTask,
    Arbitrating,
}

impl Trial {
    pub(crate) fn observe(self, observation: Observation) -> (Trial, Step) {
        match (self, observation) {
            (_, Observation::TaskCompleted | Observation::SentinelAnswered) => (self, Step::Stand),
            (_, Observation::SentinelSilent) => (self, Step::Convict),
            (Trial::AwaitingTask, Observation::TaskFailed | Observation::GraceElapsed) => {
                (Trial::Arbitrating, Step::ProbeSentinel)
            }
            (Trial::Arbitrating, Observation::TaskFailed | Observation::GraceElapsed) => {
                (Trial::Arbitrating, Step::KeepWaiting)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Observation, Step, Trial};

    const TRANSITIONS: [(Trial, Observation, Trial, Step); 10] = [
        (
            Trial::AwaitingTask,
            Observation::TaskCompleted,
            Trial::AwaitingTask,
            Step::Stand,
        ),
        (
            Trial::AwaitingTask,
            Observation::TaskFailed,
            Trial::Arbitrating,
            Step::ProbeSentinel,
        ),
        (
            Trial::AwaitingTask,
            Observation::GraceElapsed,
            Trial::Arbitrating,
            Step::ProbeSentinel,
        ),
        (
            Trial::AwaitingTask,
            Observation::SentinelAnswered,
            Trial::AwaitingTask,
            Step::Stand,
        ),
        (
            Trial::AwaitingTask,
            Observation::SentinelSilent,
            Trial::AwaitingTask,
            Step::Convict,
        ),
        (
            Trial::Arbitrating,
            Observation::TaskCompleted,
            Trial::Arbitrating,
            Step::Stand,
        ),
        (
            Trial::Arbitrating,
            Observation::TaskFailed,
            Trial::Arbitrating,
            Step::KeepWaiting,
        ),
        (
            Trial::Arbitrating,
            Observation::GraceElapsed,
            Trial::Arbitrating,
            Step::KeepWaiting,
        ),
        (
            Trial::Arbitrating,
            Observation::SentinelAnswered,
            Trial::Arbitrating,
            Step::Stand,
        ),
        (
            Trial::Arbitrating,
            Observation::SentinelSilent,
            Trial::Arbitrating,
            Step::Convict,
        ),
    ];

    #[test]
    fn every_trial_and_observation_pair_takes_its_ruled_step() {
        for (trial, observation, next, step) in TRANSITIONS {
            assert_eq!(trial.observe(observation), (next, step));
        }
    }

    #[test]
    fn a_healthy_task_never_asks_for_the_sentinel() {
        let (_, step) = Trial::AwaitingTask.observe(Observation::TaskCompleted);
        assert_eq!(step, Step::Stand);
    }

    #[test]
    fn a_slow_task_that_completes_while_arbitrating_stands() {
        let (arbitrating, probe) = Trial::AwaitingTask.observe(Observation::GraceElapsed);
        assert_eq!(probe, Step::ProbeSentinel);
        let (_, step) = arbitrating.observe(Observation::TaskCompleted);
        assert_eq!(step, Step::Stand);
    }
}
