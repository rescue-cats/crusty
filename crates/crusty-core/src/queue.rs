use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::wire::Message;

/// Outbound message priority tiers per `docs/protocol-irc.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// Control frames: `PONG`, `QUIT`, `CAP`, `AUTHENTICATE`.
    Control = 0,
    /// Interactive traffic: `PRIVMSG`, `NOTICE`, `JOIN`, `PART`.
    Interactive = 1,
    /// Background / bulk traffic: `WHO`, `MODE`, `CHATHISTORY`, bot traffic.
    Background = 2,
}

impl Priority {
    /// Infers a default priority tier from an IRC command name.
    #[must_use]
    pub fn for_command(command: &str) -> Self {
        match command {
            "PONG" | "PING" | "QUIT" | "CAP" | "AUTHENTICATE" | "PASS" | "NICK" | "USER" => {
                Self::Control
            }
            "PRIVMSG" | "NOTICE" | "TAGMSG" | "JOIN" | "PART" | "TOPIC" | "KICK" | "INVITE" => {
                Self::Interactive
            }
            _ => Self::Background,
        }
    }
}

/// Token-bucket flood control settings for outbound messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FloodConfig {
    /// Maximum burst of non-control messages before throttling.
    pub burst: u32,
    /// Time required to regenerate 1 token.
    pub refill_interval: Duration,
}

impl Default for FloodConfig {
    fn default() -> Self {
        Self {
            burst: 5,
            refill_interval: Duration::from_millis(600),
        }
    }
}

/// Result of polling [`SendQueue::poll_ready`].
#[derive(Debug, PartialEq, Eq)]
pub enum QueuePoll {
    Ready(Message),
    Wait(Duration),
    Empty,
}

/// 3-tier priority outbound send queue with token-bucket flood control.
#[derive(Debug)]
pub struct SendQueue {
    control: VecDeque<Message>,
    interactive: VecDeque<Message>,
    background: VecDeque<Message>,
    config: FloodConfig,
    tokens: u32,
    last_refill: Instant,
}

impl SendQueue {
    #[must_use]
    pub fn new(config: FloodConfig, now: Instant) -> Self {
        Self {
            control: VecDeque::new(),
            interactive: VecDeque::new(),
            background: VecDeque::new(),
            tokens: config.burst,
            config,
            last_refill: now,
        }
    }

    pub fn push(&mut self, msg: Message, priority: Priority) {
        match priority {
            Priority::Control => self.control.push_back(msg),
            Priority::Interactive => self.interactive.push_back(msg),
            Priority::Background => self.background.push_back(msg),
        }
    }

    /// Pushes a message using [`Priority::for_command`].
    pub fn push_auto(&mut self, msg: Message) {
        let prio = Priority::for_command(&msg.command);
        self.push(msg, prio);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.control.len() + self.interactive.len() + self.background.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Polls the next message allowed to be sent at `now`.
    /// `Control` frames bypass throttling so `PONG`/`QUIT`/`AUTHENTICATE` are never starved.
    pub fn poll_ready(&mut self, now: Instant) -> QueuePoll {
        if let Some(msg) = self.control.pop_front() {
            return QueuePoll::Ready(msg);
        }

        if self.interactive.is_empty() && self.background.is_empty() {
            return QueuePoll::Empty;
        }

        self.refill(now);

        if self.tokens > 0 {
            self.tokens -= 1;
            let msg = self
                .interactive
                .pop_front()
                .or_else(|| self.background.pop_front())
                .expect("checked non-empty");
            QueuePoll::Ready(msg)
        } else {
            let elapsed = now.saturating_duration_since(self.last_refill);
            let wait = self.config.refill_interval.saturating_sub(elapsed);
            QueuePoll::Wait(wait)
        }
    }

    fn refill(&mut self, now: Instant) {
        if self.config.refill_interval.is_zero() {
            self.tokens = self.config.burst;
            self.last_refill = now;
            return;
        }
        let elapsed = now.saturating_duration_since(self.last_refill);
        let interval_nanos = self.config.refill_interval.as_nanos();
        let gained = (elapsed.as_nanos() / interval_nanos) as u32;
        if gained > 0 {
            self.tokens = self.tokens.saturating_add(gained).min(self.config.burst);
            self.last_refill += self.config.refill_interval * gained;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_order_and_token_bucket_refill() {
        let start = Instant::now();
        let mut q = SendQueue::new(
            FloodConfig {
                burst: 2,
                refill_interval: Duration::from_secs(1),
            },
            start,
        );

        q.push(Message::new("WHO", vec!["#a".into()]), Priority::Background);
        q.push(
            Message::new("PRIVMSG", vec!["#a".into(), "hi".into()]),
            Priority::Interactive,
        );
        q.push(Message::new("PONG", vec!["1".into()]), Priority::Control);

        // Control goes first without consuming tokens
        assert_eq!(
            q.poll_ready(start),
            QueuePoll::Ready(Message::new("PONG", vec!["1".into()]))
        );
        // Interactive preempts Background (token 1/2)
        assert_eq!(
            q.poll_ready(start),
            QueuePoll::Ready(Message::new("PRIVMSG", vec!["#a".into(), "hi".into()]))
        );
        // Background goes next (token 2/2)
        assert_eq!(
            q.poll_ready(start),
            QueuePoll::Ready(Message::new("WHO", vec!["#a".into()]))
        );

        // Burst exhausted: another Background must wait
        q.push(Message::new("WHO", vec!["#b".into()]), Priority::Background);
        assert_eq!(q.poll_ready(start), QueuePoll::Wait(Duration::from_secs(1)));

        // Control still bypasses even when tokens == 0
        q.push(Message::new("PONG", vec!["2".into()]), Priority::Control);
        assert_eq!(
            q.poll_ready(start),
            QueuePoll::Ready(Message::new("PONG", vec!["2".into()]))
        );

        // After refill_interval, Background is released
        let later = start + Duration::from_secs(1);
        assert_eq!(
            q.poll_ready(later),
            QueuePoll::Ready(Message::new("WHO", vec!["#b".into()]))
        );
        assert_eq!(q.poll_ready(later), QueuePoll::Empty);
    }
}
