use std::future::Future;
use std::time::Duration;

use initd_config::{Restart as RestartConfig, RestartPolicyValue};
use naos_idl::CallError;
use servicekit::sys;
use tokio::time::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exit {
    Clean,
    Failed,
    Dependency,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Restart {
    pub policy: RestartPolicyValue,
    pub initial: Duration,
    pub max: Duration,
    pub stable: Duration,
}

impl Restart {
    pub fn from_config(config: &RestartConfig) -> Self {
        Self {
            policy: config.policy,
            initial: milliseconds(config.initial_ms, 250),
            max: milliseconds(config.max_ms, 5000),
            stable: milliseconds(config.stable_ms, 30_000),
        }
    }

    pub fn allows(self, exit: Exit) -> bool {
        match self.policy {
            RestartPolicyValue::Never => false,
            RestartPolicyValue::OnFailure => exit != Exit::Clean,
            RestartPolicyValue::Always => true,
        }
    }

    pub fn after_exit(self, exit: Exit, delay: Duration, stable_for: Duration) -> ExitAction {
        if !self.allows(exit) {
            return ExitAction::Retire;
        }
        if exit == Exit::Dependency {
            return ExitAction::WaitForDependency;
        }
        let delay = if stable_for >= self.stable {
            self.initial
        } else {
            delay
        };
        ExitAction::Backoff {
            wait: delay,
            next_delay: delay.saturating_mul(2).min(self.max),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExitAction {
    Retire,
    WaitForDependency,
    Backoff {
        wait: Duration,
        next_delay: Duration,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReapOutcome {
    Reaped,
    Unreaped,
}

pub fn classify_reap(result: Result<(), CallError>) -> ReapOutcome {
    if result.is_ok() {
        ReapOutcome::Reaped
    } else {
        ReapOutcome::Unreaped
    }
}

pub fn restart_after_reap(
    reaped: ReapOutcome,
    policy: Restart,
    exit: Exit,
    delay: Duration,
    stable_for: Duration,
) -> Result<ExitAction, ReapOutcome> {
    if reaped == ReapOutcome::Unreaped {
        return Err(ReapOutcome::Unreaped);
    }
    Ok(policy.after_exit(exit, delay, stable_for))
}

pub fn generation_matches(current: u64, event: u64) -> bool {
    current == event
}

pub fn dependencies_changed<T: PartialEq>(expected: &[T], current: Option<&[T]>) -> bool {
    current != Some(expected)
}

pub async fn start_before_deadline<T>(
    deadline: Instant,
    start: impl Future<Output = Result<T, CallError>>,
) -> Result<T, CallError> {
    tokio::time::timeout_at(deadline, start)
        .await
        .map_err(|_| CallError::Status(sys::STATUS_WAIT_TIMED_OUT))?
}

pub async fn wait_until<T>(
    deadline: Instant,
    wait: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout_at(deadline, wait).await
}

pub async fn reap_with_force<T, Force, ForceFuture>(
    grace_end: Instant,
    force_window: Duration,
    wait: impl Future<Output = T>,
    force: Force,
) -> Result<T, CallError>
where
    Force: FnOnce(Instant) -> ForceFuture,
    ForceFuture: Future<Output = Result<(), CallError>>,
{
    tokio::pin!(wait);
    if let Ok(result) = wait_until(grace_end, &mut wait).await {
        return Ok(result);
    }

    let force_end = Instant::now() + force_window;
    force(force_end).await?;
    wait_until(force_end, wait)
        .await
        .map_err(|_| CallError::Status(sys::STATUS_WAIT_TIMED_OUT))
}

pub fn milliseconds(value: Option<u32>, default: u32) -> Duration {
    Duration::from_millis(u64::from(value.unwrap_or(default)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn restart(policy: RestartPolicyValue) -> Restart {
        Restart {
            policy,
            initial: Duration::from_millis(100),
            max: Duration::from_millis(250),
            stable: Duration::from_millis(500),
        }
    }

    #[test]
    fn restart_policy_distinguishes_clean_failure_and_dependency_loss() {
        let never = restart(RestartPolicyValue::Never);
        let on_failure = restart(RestartPolicyValue::OnFailure);
        let always = restart(RestartPolicyValue::Always);

        assert_eq!(
            never.after_exit(Exit::Failed, Duration::ZERO, Duration::ZERO),
            ExitAction::Retire
        );
        assert_eq!(
            on_failure.after_exit(Exit::Clean, Duration::ZERO, Duration::ZERO),
            ExitAction::Retire
        );
        assert_eq!(
            on_failure.after_exit(Exit::Failed, Duration::from_millis(20), Duration::ZERO),
            ExitAction::Backoff {
                wait: Duration::from_millis(20),
                next_delay: Duration::from_millis(40),
            }
        );
        assert_eq!(
            on_failure.after_exit(Exit::Dependency, Duration::ZERO, Duration::ZERO),
            ExitAction::WaitForDependency
        );
        assert!(always.allows(Exit::Clean));
        assert!(always.allows(Exit::Failed));
    }

    #[test]
    fn repeated_failures_double_delay_until_the_cap() {
        let policy = restart(RestartPolicyValue::Always);
        let first = policy.after_exit(Exit::Failed, policy.initial, Duration::ZERO);
        assert_eq!(
            first,
            ExitAction::Backoff {
                wait: Duration::from_millis(100),
                next_delay: Duration::from_millis(200),
            }
        );
        let second = policy.after_exit(Exit::Failed, Duration::from_millis(200), Duration::ZERO);
        assert_eq!(
            second,
            ExitAction::Backoff {
                wait: Duration::from_millis(200),
                next_delay: Duration::from_millis(250),
            }
        );
        let third = policy.after_exit(Exit::Failed, Duration::from_millis(250), Duration::ZERO);
        assert_eq!(
            third,
            ExitAction::Backoff {
                wait: Duration::from_millis(250),
                next_delay: Duration::from_millis(250),
            }
        );
    }

    #[test]
    fn readiness_at_stability_threshold_resets_backoff() {
        let policy = restart(RestartPolicyValue::Always);
        assert_eq!(
            policy.after_exit(
                Exit::Failed,
                Duration::from_millis(250),
                Duration::from_millis(499),
            ),
            ExitAction::Backoff {
                wait: Duration::from_millis(250),
                next_delay: Duration::from_millis(250),
            }
        );
        assert_eq!(
            policy.after_exit(
                Exit::Failed,
                Duration::from_millis(250),
                Duration::from_millis(500),
            ),
            ExitAction::Backoff {
                wait: Duration::from_millis(100),
                next_delay: Duration::from_millis(200),
            }
        );
    }

    #[test]
    fn stale_generations_and_unreaped_children_cannot_restart() {
        assert!(!generation_matches(9, 8));
        assert!(generation_matches(9, 9));
        assert!(dependencies_changed(&[10], Some(&[11])));
        assert!(dependencies_changed(&[10], None));
        assert!(!dependencies_changed(&[10], Some(&[10])));

        assert_eq!(
            restart_after_reap(
                ReapOutcome::Unreaped,
                restart(RestartPolicyValue::Always),
                Exit::Failed,
                Duration::from_millis(100),
                Duration::ZERO,
            ),
            Err(ReapOutcome::Unreaped)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn start_retry_future_is_cut_off_at_the_original_deadline() {
        let started = Instant::now();
        let deadline = started + Duration::from_millis(10);
        tokio::time::advance(Duration::from_millis(8)).await;
        let result =
            start_before_deadline(deadline, std::future::pending::<Result<(), CallError>>()).await;

        assert_eq!(result, Err(CallError::Status(sys::STATUS_WAIT_TIMED_OUT)));
        assert_eq!(Instant::now(), deadline);
    }

    #[tokio::test(start_paused = true)]
    async fn stop_waits_for_term_grace_then_allows_force_reap_window() {
        let term_sent = Instant::now();
        let grace_end = term_sent + Duration::from_millis(20);
        let (forced, force_seen) = (std::cell::Cell::new(false), std::cell::Cell::new(None));
        let (force_tx, force_rx) = tokio::sync::oneshot::channel();
        let result = reap_with_force(
            grace_end,
            Duration::from_secs(5),
            async move { force_rx.await.unwrap_or(false) },
            |force_end| {
                forced.set(true);
                force_seen.set(Some(force_end));
                let _ = force_tx.send(true);
                async { Ok(()) }
            },
        )
        .await;
        assert_eq!(result, Ok(true));
        assert!(forced.get());
        assert_eq!(force_seen.get(), Some(grace_end + Duration::from_secs(5)));
        assert_eq!(Instant::now(), grace_end);
        assert_eq!(classify_reap(Ok(())), ReapOutcome::Reaped);
        assert_eq!(
            classify_reap(Err(CallError::InvalidInvocation)),
            ReapOutcome::Unreaped
        );
    }
}
