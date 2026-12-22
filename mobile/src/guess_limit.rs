//! Limits on guessing the connect password of this phone as a host (`host.rs` `approval_race`).
//!
//! An attempt is counted BEFORE the password is checked and refunded only when it proved the
//! connect password, so sessions opened side by side share the budget. Two budgets apply:
//!
//! - per source: the client's network address (IPv6: its /64), whatever relay id it uses;
//! - a total over all sources, since a client has some say in the address seen for it (it names
//!   its own LAN candidates, and a device there answers our punch).
//!
//! The one-time password is always checked: it is random (31^8), single-use, and an address can
//! be shared with an attacker, who could otherwise keep the owner's one-time password from
//! working. One PAKE attempt tests both passwords, so proving the one-time password refunds
//! nothing: many sessions could carry the same one, each with another connect password.
//!
//! A client key that proved the connect password before (`trust::knows_password`) is counted
//! apart, with a total of its own for all such keys, so strangers cannot use it up. Paired
//! devices never get here, and an attempt over the budget still reaches the approval sheet.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::service::{AuthAttempt, Credential};
use pulsar_core::Session;

const SOURCE_MAX: u32 = 5;
const SOURCE_WINDOW: Duration = Duration::from_secs(10 * 60);
const TOTAL_MAX: u32 = 20;
const TOTAL_WINDOW: Duration = Duration::from_secs(60 * 60);

/// Process-wide: going offline and online again must not reset the counts.
pub(crate) static LIMITER: LazyLock<Mutex<GuessLimiter>> = LazyLock::new(Mutex::default);

/// Who an attempt is counted against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Source {
    /// A client key that proved the connect password before.
    Known([u8; 32]),
    Net(IpAddr),
}

impl Source {
    /// `None` (the session is already gone) shares one bucket.
    pub(crate) fn net(ip: Option<IpAddr>) -> Self {
        Self::Net(match ip.map(|ip| ip.to_canonical()) {
            Some(IpAddr::V6(v6)) => {
                let s = v6.segments();
                IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
            Some(v4) => v4,
            None => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        })
    }
}

/// Attempts counted since `start`.
#[derive(Clone, Copy)]
struct Window {
    start: Instant,
    count: u32,
}

impl Window {
    fn expired(&self, len: Duration, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= len
    }

    /// Give one attempt back, unless its window is over already.
    fn refund(&mut self, start: Instant) {
        if self.start == start {
            self.count = self.count.saturating_sub(1);
        }
    }
}

/// A counted attempt: what to refund if it was right.
#[derive(Debug)]
pub(crate) struct Attempt {
    source: Source,
    source_start: Instant,
    total_start: Instant,
}

#[derive(Default)]
pub(crate) struct GuessLimiter {
    /// Only counted attempts add an entry, so the totals bound its size.
    sources: HashMap<Source, Window>,
    /// Strangers, known clients.
    totals: [Option<Window>; 2],
}

impl GuessLimiter {
    /// Count one attempt at the connect password; `None` = over the budget (nothing counted,
    /// so refused attempts do not extend the wait).
    pub(crate) fn begin(&mut self, source: Source, now: Instant) -> Option<Attempt> {
        self.sources.retain(|_, w| !w.expired(SOURCE_WINDOW, now));
        let new = Window { start: now, count: 0 };
        let total = self.totals[matches!(source, Source::Known(_)) as usize].get_or_insert(new);
        if total.expired(TOTAL_WINDOW, now) {
            *total = new;
        }
        if total.count >= TOTAL_MAX || self.sources.get(&source).is_some_and(|w| w.count >= SOURCE_MAX) {
            return None;
        }
        let w = self.sources.entry(source).or_insert(new);
        w.count += 1;
        total.count += 1;
        Some(Attempt { source, source_start: w.start, total_start: total.start })
    }

    /// The attempt proved the connect password: it does not count.
    pub(crate) fn refund(&mut self, attempt: &Attempt) {
        if let Some(w) = self.sources.get_mut(&attempt.source) {
            w.refund(attempt.source_start);
        }
        if let Some(t) = &mut self.totals[matches!(attempt.source, Source::Known(_)) as usize] {
            t.refund(attempt.total_start);
        }
    }
}

/// Check a client's attempt against the host's credentials (empty = not set), the connect
/// password only within the budget of `source`. Over it the client is answered as for a wrong one;
/// `true` = that happened, so `Credential::None` does not say that the password was wrong.
pub(crate) async fn verify(
    limiter: &Mutex<GuessLimiter>,
    source: Source,
    auth: AuthAttempt,
    sess: &mut Session,
    otp: &str,
    fixed: &str,
) -> (Credential, bool) {
    // Nothing to guess: no password sent.
    if auth.is_empty() {
        return (Credential::None, false);
    }
    let attempt = if fixed.is_empty() {
        None
    } else {
        let a = limiter.lock().unwrap().begin(source, Instant::now());
        if a.is_none() {
            log::warn!("pulsar host: too many password attempts — not checking the connect password");
        }
        a
    };
    let over = !fixed.is_empty() && attempt.is_none();
    let fixed = if over { "" } else { fixed };
    // Also with nothing left to check: a client that was asked for a password without a reply to
    // its offer takes that for the answer to an earlier message, and waits for ever.
    let cred = auth.verify(sess, otp, fixed).await;
    if let (Credential::Fixed, Some(a)) = (cred, &attempt) {
        limiter.lock().unwrap().refund(a);
    }
    (cred, over)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsar_core::service::{accept, authenticate, need_password, recv_auth, AuthOutcome};
    use pulsar_core::{NetworkMode, Node};
    use std::sync::Arc;

    fn net(s: &str) -> Source {
        Source::net(Some(s.parse().unwrap()))
    }

    fn nth(i: u32) -> Source {
        Source::net(Some(IpAddr::V4((0x0a00_0000 + i).into())))
    }

    #[test]
    fn a_source_is_an_address_or_a_v6_network() {
        assert_eq!(net("2001:db8:1:2::1"), net("2001:db8:1:2:ffff::9"));
        assert_ne!(net("2001:db8:1:2::1"), net("2001:db8:1:3::1"));
        assert_eq!(net("::ffff:192.0.2.1"), net("192.0.2.1"));
        assert_ne!(net("192.0.2.1"), net("192.0.2.2"));
    }

    #[test]
    fn attempts_in_flight_count_and_expire() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        let a = net("192.0.2.1");
        // None of these has a result yet.
        for _ in 0..SOURCE_MAX {
            assert!(l.begin(a, t).is_some());
        }
        assert!(l.begin(a, t).is_none());
        assert!(l.begin(net("192.0.2.2"), t).is_some());
        // Refused attempts do not extend the wait.
        assert!(l.begin(a, t + SOURCE_WINDOW).is_some());
    }

    #[test]
    fn all_sources_share_a_total() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        for i in 0..TOTAL_MAX {
            assert!(l.begin(nth(i), t).is_some());
        }
        for i in 0..1000 {
            assert!(l.begin(nth(100 + i), t).is_none());
        }
        assert_eq!(l.sources.len(), TOTAL_MAX as usize, "refused sources are not stored");
        assert!(l.begin(nth(100), t + TOTAL_WINDOW).is_some());
        assert_eq!(l.sources.len(), 1);
    }

    #[test]
    fn known_clients_are_counted_apart() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        for i in 0..=TOTAL_MAX {
            l.begin(nth(i), t);
        }
        for _ in 0..SOURCE_MAX {
            assert!(l.begin(Source::Known([7; 32]), t).is_some());
        }
        assert!(l.begin(Source::Known([7; 32]), t).is_none());
        // Many keys noted under an old password do not add up to more guesses.
        let more = (8..100).filter(|k| l.begin(Source::Known([*k; 32]), t).is_some()).count();
        assert_eq!(more as u32, TOTAL_MAX - SOURCE_MAX);
    }

    #[test]
    fn a_right_password_is_refunded() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        let a = net("192.0.2.1");
        for _ in 0..TOTAL_MAX * 2 {
            let ok = l.begin(a, t).unwrap();
            l.refund(&ok);
        }
        // A refund from an earlier window does not add to the current one.
        let old = l.begin(a, t).unwrap();
        let later = t + TOTAL_WINDOW;
        for _ in 0..SOURCE_MAX {
            l.begin(a, later);
        }
        l.refund(&old);
        assert!(l.begin(a, later).is_none());
    }

    async fn attempt(host: &Arc<Node>, limiter: &Mutex<GuessLimiter>, source: Source, typed: &str) -> Credential {
        attempt_with(host, limiter, source, typed, "uk66-379t").await.0
    }

    /// One session over loopback: the host checks `typed` for `source`.
    async fn attempt_with(
        host: &Arc<Node>,
        limiter: &Mutex<GuessLimiter>,
        source: Source,
        typed: &str,
        otp: &str,
    ) -> (Credential, bool) {
        let any = "127.0.0.1:0".parse().unwrap();
        // The relay address is never contacted: neither end registers.
        let client = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let mut c = client.connect_direct(host.local_addr().unwrap(), None).await.unwrap();
        let mut h = host.next_incoming().await.unwrap();
        let check = async {
            let auth = recv_auth(&mut h).await.unwrap();
            let checked = verify(limiter, source, auth, &mut h, otp, "sezam").await;
            if checked.0 == Credential::None {
                need_password(&mut h).await.unwrap();
            } else {
                accept(&mut h).await.unwrap();
            }
            checked
        };
        let (checked, outcome) = tokio::join!(check, authenticate(&mut c, typed));
        assert_eq!(outcome.unwrap() == AuthOutcome::Accepted, checked.0 != Credential::None);
        checked
    }

    #[tokio::test]
    async fn an_unchecked_password_is_not_called_wrong() {
        let any = "127.0.0.1:0".parse().unwrap();
        let host = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        for otp in ["uk66-379t", ""] {
            let l = Mutex::new(GuessLimiter::default());
            let a = net("192.0.2.1");
            for _ in 0..SOURCE_MAX {
                assert_eq!(attempt_with(&host, &l, a, "yanlis", otp).await, (Credential::None, false));
            }
            assert_eq!(attempt_with(&host, &l, a, "sezam", otp).await, (Credential::None, true));
            assert_eq!(attempt_with(&host, &l, a, "", otp).await, (Credential::None, false), "none was sent");
        }
    }

    #[tokio::test]
    async fn sessions_over_the_budget_are_not_checked() {
        let any = "127.0.0.1:0".parse().unwrap();
        let host = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let l = Mutex::new(GuessLimiter::default());
        let a = net("192.0.2.1");
        assert_eq!(attempt(&host, &l, a, "sezam").await, Credential::Fixed);
        for _ in 0..SOURCE_MAX {
            assert_eq!(attempt(&host, &l, a, "yanlis").await, Credential::None);
        }
        assert_eq!(attempt(&host, &l, a, "sezam").await, Credential::None);
        // Someone behind the same address cannot take the one-time password away.
        assert_eq!(attempt(&host, &l, a, "uk66-379t").await, Credential::OneTime);
        assert_eq!(attempt(&host, &l, Source::Known([7; 32]), "sezam").await, Credential::Fixed);
        // The total is spent: a new address keeps the one-time password only.
        for i in 0..TOTAL_MAX {
            l.lock().unwrap().begin(nth(i), Instant::now());
        }
        assert_eq!(attempt(&host, &l, nth(900), "sezam").await, Credential::None);
        assert_eq!(attempt(&host, &l, nth(900), "uk66-379t").await, Credential::OneTime);
    }

    /// A modified client can offer the one-time password and a guess at the connect password in
    /// one PAKE attempt: it learns whether the guess was right, then confirms the other slot.
    #[tokio::test]
    async fn the_one_time_password_does_not_buy_free_guesses() {
        let any = "127.0.0.1:0".parse().unwrap();
        let host = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let l = Mutex::new(GuessLimiter::default());
        let a = net("192.0.2.1");
        for _ in 0..SOURCE_MAX {
            assert_eq!(attempt(&host, &l, a, "uk66-379t").await, Credential::OneTime);
        }
        assert_eq!(attempt(&host, &l, a, "sezam").await, Credential::None);
    }
}
