use std::time::{Duration, Instant, SystemTime};

use rand::Rng;

use crate::error::CoreError;

/// Exponential backoff configuration for reconnecting to an IRC network.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReconnectPolicy {
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Fractional jitter applied around the computed delay (e.g. `0.25` -> ±25%).
    pub jitter_ratio: f64,
    /// Minimum time spent `Registered` before resetting the backoff attempt counter.
    pub stable_reset: Duration,
    /// Maximum consecutive reconnect attempts (`None` = unlimited).
    pub max_attempts: Option<u32>,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(300),
            jitter_ratio: 0.25,
            stable_reset: Duration::from_secs(60),
            max_attempts: None,
        }
    }
}

/// Tracks exponential reconnect backoff with jitter and fatal-auth short-circuiting.
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    policy: ReconnectPolicy,
    attempts: u32,
    registered_since: Option<Instant>,
}

impl ReconnectBackoff {
    #[must_use]
    pub fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            attempts: 0,
            registered_since: None,
        }
    }

    pub fn on_registered(&mut self, now: Instant) {
        self.registered_since = Some(now);
    }

    /// Computes the next reconnect delay, or returns `None` if reconnection should stop
    /// (fatal auth error or `max_attempts` exceeded).
    pub fn next_delay(&mut self, error: Option<&CoreError>, now: Instant) -> Option<Duration> {
        if let Some(err) = error {
            if err.is_fatal_auth() {
                return None;
            }
        }

        if let Some(since) = self.registered_since.take() {
            if now.saturating_duration_since(since) >= self.policy.stable_reset {
                self.attempts = 0;
            }
        }

        if let Some(max) = self.policy.max_attempts {
            if self.attempts >= max {
                return None;
            }
        }

        let exp = 1u64.checked_shl(self.attempts.min(16)).unwrap_or(u64::MAX);
        let raw_ms = self
            .policy
            .base_delay
            .as_millis()
            .saturating_mul(u128::from(exp));
        let capped_ms = raw_ms.min(self.policy.max_delay.as_millis()) as f64;

        let jitter_factor = if self.policy.jitter_ratio > 0.0 {
            let r = self.policy.jitter_ratio.clamp(0.0, 0.9);
            rand::thread_rng().gen_range((1.0 - r)..=(1.0 + r))
        } else {
            1.0
        };

        self.attempts = self.attempts.saturating_add(1);
        let final_ms =
            (capped_ms * jitter_factor).clamp(0.0, self.policy.max_delay.as_millis() as f64) as u64;
        Some(Duration::from_millis(final_ms))
    }

    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

/// Configuration for the idle `PING` / `PONG` keepalive watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeepaliveConfig {
    /// Send a `PING` if no server message is received for this duration.
    pub idle_timeout: Duration,
    /// Disconnect if `PONG` is not received within this duration after sending `PING`.
    pub pong_timeout: Duration,
}

impl Default for KeepaliveConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(45),
            pong_timeout: Duration::from_secs(15),
        }
    }
}

/// Action required by [`KeepaliveWatchdog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepaliveAction {
    None,
    SendPing(String),
    TimedOut,
}

/// Idle `PING` / `PONG` watchdog with injectable timestamps.
#[derive(Debug, Clone)]
pub struct KeepaliveWatchdog {
    config: KeepaliveConfig,
    last_activity: Instant,
    pending_ping: Option<(String, Instant)>,
    counter: u64,
}

impl KeepaliveWatchdog {
    #[must_use]
    pub fn new(config: KeepaliveConfig, now: Instant) -> Self {
        Self {
            config,
            last_activity: now,
            pending_ping: None,
            counter: 0,
        }
    }

    /// Call whenever any frame is received from the server.
    pub fn on_activity(&mut self, now: Instant) {
        self.last_activity = now;
        self.pending_ping = None;
    }

    /// Call when a `PONG` is received.
    pub fn on_pong(&mut self, token: &str, now: Instant) {
        self.last_activity = now;
        if let Some((ref expected, _)) = self.pending_ping {
            if expected == token {
                self.pending_ping = None;
            }
        }
    }

    /// Returns the idle timeout threshold configured on this watchdog.
    #[must_use]
    pub fn idle_timeout(&self) -> Duration {
        self.config.idle_timeout
    }

    /// Triggers an immediate `PING` probe if no probe is already in flight and no server
    /// activity has been observed for at least `stale_after`.
    pub fn probe_if_stale(&mut self, now: Instant, stale_after: Duration) -> KeepaliveAction {
        if self.pending_ping.is_some() {
            return KeepaliveAction::None;
        }
        if now.saturating_duration_since(self.last_activity) >= stale_after {
            return self.force_ping(now);
        }
        KeepaliveAction::None
    }

    /// Forces an immediate `PING` probe if none is currently pending (e.g., after a
    /// wall-clock jump indicating OS suspend/resume where `CLOCK_MONOTONIC` froze).
    pub fn force_ping(&mut self, now: Instant) -> KeepaliveAction {
        if self.pending_ping.is_some() {
            return KeepaliveAction::None;
        }
        self.counter = self.counter.wrapping_add(1);
        let token = format!("crusty-{}", self.counter);
        self.pending_ping = Some((token.clone(), now));
        KeepaliveAction::SendPing(token)
    }

    /// Returns the next deadline at which [`Self::poll`] should be called.
    #[must_use]
    pub fn next_deadline(&self) -> Instant {
        match self.pending_ping {
            Some((_, sent_at)) => sent_at + self.config.pong_timeout,
            None => self.last_activity + self.config.idle_timeout,
        }
    }

    /// Evaluates keepalive state at `now`.
    pub fn poll(&mut self, now: Instant) -> KeepaliveAction {
        if let Some((_, sent_at)) = self.pending_ping {
            if now.saturating_duration_since(sent_at) >= self.config.pong_timeout {
                return KeepaliveAction::TimedOut;
            }
            return KeepaliveAction::None;
        }

        if now.saturating_duration_since(self.last_activity) >= self.config.idle_timeout {
            self.counter = self.counter.wrapping_add(1);
            let token = format!("crusty-{}", self.counter);
            self.pending_ping = Some((token.clone(), now));
            return KeepaliveAction::SendPing(token);
        }

        KeepaliveAction::None
    }
}

/// Detects OS suspend/resume wall-clock jumps where monotonic `Instant` freezes while
/// real wall time advances. Zero `unsafe`, portable across Linux/macOS/Windows.
#[derive(Debug, Clone)]
pub struct SuspendDetector {
    jump_threshold: Duration,
    last_wall_time: SystemTime,
}

impl SuspendDetector {
    #[must_use]
    pub fn new(jump_threshold: Duration, now: SystemTime) -> Self {
        Self {
            jump_threshold,
            last_wall_time: now,
        }
    }

    /// Advances the detector to `now` and returns `true` if a forward wall-clock jump
    /// of at least `jump_threshold` occurred since the previous check.
    ///
    /// Backwards clock adjustments (e.g. NTP step) return `false` and resync the baseline.
    pub fn check(&mut self, now: SystemTime) -> bool {
        let jumped = now
            .duration_since(self.last_wall_time)
            .is_ok_and(|elapsed| elapsed >= self.jump_threshold);
        self.last_wall_time = now;
        jumped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AuthError;

    #[test]
    fn backoff_growth_cap_reset_and_fatal_auth() {
        let now = Instant::now();
        let mut bo = ReconnectBackoff::new(ReconnectPolicy {
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(10),
            jitter_ratio: 0.0,
            stable_reset: Duration::from_secs(60),
            max_attempts: None,
        });

        assert_eq!(bo.next_delay(None, now), Some(Duration::from_secs(2)));
        assert_eq!(bo.next_delay(None, now), Some(Duration::from_secs(4)));
        assert_eq!(bo.next_delay(None, now), Some(Duration::from_secs(8)));
        assert_eq!(bo.next_delay(None, now), Some(Duration::from_secs(10)));

        // Stable registration resets attempt count
        bo.on_registered(now);
        let after_stable = now + Duration::from_secs(65);
        assert_eq!(
            bo.next_delay(None, after_stable),
            Some(Duration::from_secs(2))
        );

        // Fatal auth error stops reconnection
        let fatal = CoreError::Auth(AuthError::SaslFailed {
            numeric: 904,
            message: "bad password".into(),
        });
        assert_eq!(bo.next_delay(Some(&fatal), after_stable), None);
    }

    #[test]
    fn keepalive_watchdog_ping_and_timeout() {
        let t0 = Instant::now();
        let mut wd = KeepaliveWatchdog::new(
            KeepaliveConfig {
                idle_timeout: Duration::from_secs(10),
                pong_timeout: Duration::from_secs(5),
            },
            t0,
        );

        assert_eq!(wd.poll(t0 + Duration::from_secs(9)), KeepaliveAction::None);
        let action = wd.poll(t0 + Duration::from_secs(10));
        assert!(matches!(action, KeepaliveAction::SendPing(_)));

        assert_eq!(wd.poll(t0 + Duration::from_secs(14)), KeepaliveAction::None);
        assert_eq!(
            wd.poll(t0 + Duration::from_secs(15)),
            KeepaliveAction::TimedOut
        );
    }

    #[test]
    fn keepalive_probe_if_stale_and_force_ping() {
        let t0 = Instant::now();
        let mut wd = KeepaliveWatchdog::new(
            KeepaliveConfig {
                idle_timeout: Duration::from_secs(45),
                pong_timeout: Duration::from_secs(15),
            },
            t0,
        );

        // Before stale threshold: no probe sent
        assert_eq!(
            wd.probe_if_stale(t0 + Duration::from_secs(10), Duration::from_secs(15)),
            KeepaliveAction::None
        );
        // At/after stale threshold: sends PING immediately and starts pong_timeout
        let action = wd.probe_if_stale(t0 + Duration::from_secs(15), Duration::from_secs(15));
        assert!(matches!(action, KeepaliveAction::SendPing(_)));
        // Duplicate probe while pending is a no-op
        assert_eq!(
            wd.force_ping(t0 + Duration::from_secs(16)),
            KeepaliveAction::None
        );
        // Times out 15s after the probe if no PONG arrives
        assert_eq!(
            wd.poll(t0 + Duration::from_secs(30)),
            KeepaliveAction::TimedOut
        );
    }

    #[test]
    fn suspend_detector_detects_forward_jump_and_ignores_ntp_step_back() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut det = SuspendDetector::new(Duration::from_secs(10), t0);

        // Normal 2s ticks do not trigger
        assert!(!det.check(t0 + Duration::from_secs(2)));
        assert!(!det.check(t0 + Duration::from_secs(4)));

        // Backwards NTP adjustment does not trigger and resyncs baseline
        let stepped_back = t0;
        assert!(!det.check(stepped_back));
        assert!(!det.check(stepped_back + Duration::from_secs(5)));

        // Forward jump >= threshold triggers once, then resets baseline
        let after_resume = stepped_back + Duration::from_secs(125);
        assert!(det.check(after_resume));
        assert!(!det.check(after_resume + Duration::from_secs(2)));
    }
}
