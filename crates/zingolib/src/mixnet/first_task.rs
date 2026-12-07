#![forbid(unsafe_code)]

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum BirthTask {
    #[default]
    RunByCaller,
    SentinelProbe,
    HealthRoundTrip(http::Uri),
}

impl BirthTask {
    pub(crate) fn for_session_indexer(indexer: Option<http::Uri>) -> BirthTask {
        match indexer {
            Some(indexer) => BirthTask::HealthRoundTrip(indexer),
            None => BirthTask::SentinelProbe,
        }
    }

    pub(crate) fn following(self, indexer: Option<http::Uri>) -> BirthTask {
        match self {
            BirthTask::RunByCaller => BirthTask::RunByCaller,
            BirthTask::SentinelProbe | BirthTask::HealthRoundTrip(_) => {
                BirthTask::for_session_indexer(indexer)
            }
        }
    }
}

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
    ChargeDestination,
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
            (_, Observation::TaskCompleted) => (self, Step::Stand),
            (_, Observation::SentinelAnswered) => (self, Step::ChargeDestination),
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
    use super::{BirthTask, Observation, Step, Trial};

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
            Step::ChargeDestination,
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
            Step::ChargeDestination,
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

    fn indexer_named(host: &str) -> http::Uri {
        format!("https://{host}:443")
            .parse()
            .expect("a host name and a port form an https URI")
    }

    #[test]
    fn a_spawned_session_without_an_indexer_probes_the_sentinel() {
        assert_eq!(
            BirthTask::for_session_indexer(None),
            BirthTask::SentinelProbe
        );
    }

    #[test]
    fn a_spawned_session_with_an_indexer_opens_a_health_round_trip() {
        let indexer = indexer_named("first.test");
        assert_eq!(
            BirthTask::for_session_indexer(Some(indexer.clone())),
            BirthTask::HealthRoundTrip(indexer)
        );
    }

    #[test]
    fn a_rebound_indexer_replaces_the_health_round_trip() {
        let rebound = indexer_named("second.test");
        let task = BirthTask::HealthRoundTrip(indexer_named("first.test"));
        assert_eq!(
            task.following(Some(rebound.clone())),
            BirthTask::HealthRoundTrip(rebound)
        );
    }

    #[test]
    fn a_lost_indexer_leaves_the_sentinel_probe() {
        let task = BirthTask::HealthRoundTrip(indexer_named("first.test"));
        assert_eq!(task.following(None), BirthTask::SentinelProbe);
    }

    #[test]
    fn a_task_the_caller_runs_ignores_a_rebound_indexer() {
        assert_eq!(
            BirthTask::RunByCaller.following(Some(indexer_named("second.test"))),
            BirthTask::RunByCaller
        );
    }
}
