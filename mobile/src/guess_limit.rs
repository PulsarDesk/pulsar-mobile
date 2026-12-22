//! Limits on password attempts against this phone as a host (`host.rs` `approval_race`).
//!
//! An attempt is counted BEFORE the password is checked and refunded when it was right, so
//! sessions opened side by side share the budget. Two budgets apply:
//!
//! - per source: the client's network address (IPv6: its /64), whatever relay id it uses;
//! - for the connect password also a total over all sources. It is a standing secret a person
//!   chose; the one-time password is random and single-use, so it stays usable when the total
//!   is spent.
//!
//! Neither can shut the owner out: a client key that proved the connect password before
//! (`trust::knows_password`) has a budget of its own, paired devices never get here, and an
//! attempt over the budget still reaches the approval sheet.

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
/// Most sources tracked at once; beyond it a new one gets what a spent total leaves.
const MAX_SOURCES: usize = 4096;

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

    /// Count one attempt; `false` = the budget is spent (nothing counted).
    fn take(&mut self, max: u32, len: Duration, now: Instant) -> bool {
        if self.expired(len, now) {
            *self = Window { start: now, count: 0 };
        }
        if self.count >= max {
            return false;
        }
        self.count += 1;
        true
    }

    /// Give one attempt back, unless its window is over already.
    fn refund(&mut self, start: Instant) {
        if self.start == start {
            self.count = self.count.saturating_sub(1);
        }
    }
}

/// What a counted attempt may be checked against, and what to refund if it was right.
#[derive(Debug)]
pub(crate) struct Attempt {
    pub(crate) one_time: bool,
    pub(crate) fixed: bool,
    source: Option<(Source, Instant)>,
    total: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct GuessLimiter {
    sources: HashMap<Source, Window>,
    total: Option<Window>,
}

impl GuessLimiter {
    /// Count one attempt from `source`. `has_fixed` = a connect password is set (only then is
    /// the total spent).
    pub(crate) fn begin(&mut self, source: Source, has_fixed: bool, now: Instant) -> Attempt {
        let mut attempt = Attempt { one_time: true, fixed: false, source: None, total: None };
        if !self.sources.contains_key(&source) && self.sources.len() >= MAX_SOURCES {
            self.sources.retain(|_, w| !w.expired(SOURCE_WINDOW, now));
        }
        let known = matches!(source, Source::Known(_));
        if known || self.sources.contains_key(&source) || self.sources.len() < MAX_SOURCES {
            let w = self.sources.entry(source).or_insert(Window { start: now, count: 0 });
            if !w.take(SOURCE_MAX, SOURCE_WINDOW, now) {
                attempt.one_time = false;
                return attempt;
            }
            attempt.source = Some((source, w.start));
        } else {
            return attempt;
        }
        if has_fixed {
            if known {
                attempt.fixed = true;
            } else {
                let t = self.total.get_or_insert(Window { start: now, count: 0 });
                attempt.fixed = t.take(TOTAL_MAX, TOTAL_WINDOW, now);
                attempt.total = attempt.fixed.then_some(t.start);
            }
        }
        attempt
    }

    /// The attempt was right: it does not count.
    pub(crate) fn refund(&mut self, attempt: &Attempt) {
        if let Some((source, start)) = attempt.source {
            if let Some(w) = self.sources.get_mut(&source) {
                w.refund(start);
            }
        }
        if let (Some(start), Some(t)) = (attempt.total, self.total.as_mut()) {
            t.refund(start);
        }
    }
}

/// Check a client's attempt against the host's credentials (empty = not set) within the
/// budget of `source`. Over the budget the answer is `Credential::None`, as for a wrong one.
pub(crate) async fn verify(
    limiter: &Mutex<GuessLimiter>,
    source: Source,
    auth: AuthAttempt,
    sess: &mut Session,
    otp: &str,
    fixed: &str,
) -> Credential {
    // Nothing to guess: no password sent, or none set here.
    if auth.is_empty() || (otp.is_empty() && fixed.is_empty()) {
        return Credential::None;
    }
    let attempt = limiter.lock().unwrap().begin(source, !fixed.is_empty(), Instant::now());
    let otp = if attempt.one_time { otp } else { "" };
    let fixed = if attempt.fixed { fixed } else { "" };
    if otp.is_empty() && fixed.is_empty() {
        log::warn!("pulsar host: too many password attempts — not checking this one");
        return Credential::None;
    }
    let cred = auth.verify(sess, otp, fixed).await;
    if cred != Credential::None {
        limiter.lock().unwrap().refund(&attempt);
    }
    cred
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
            assert!(l.begin(a, true, t).fixed);
        }
        let over = l.begin(a, true, t);
        assert!(!over.fixed && !over.one_time);
        assert!(l.begin(net("192.0.2.2"), true, t).fixed);
        // Refused attempts do not extend the wait.
        assert!(l.begin(a, true, t + SOURCE_WINDOW).fixed);
    }

    #[test]
    fn the_total_covers_the_connect_password_only() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        // Without a connect password nothing is taken from the total.
        for i in 0..TOTAL_MAX * 2 {
            assert!(l.begin(nth(i), false, t).one_time);
        }
        for i in 0..TOTAL_MAX {
            assert!(l.begin(nth(1000 + i), true, t).fixed);
        }
        let over = l.begin(nth(5000), true, t);
        assert!(over.one_time && !over.fixed);
        assert!(l.begin(nth(5001), true, t + TOTAL_WINDOW).fixed);
    }

    #[test]
    fn a_known_client_has_its_own_budget() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        for i in 0..=TOTAL_MAX {
            l.begin(nth(i), true, t);
        }
        let known = Source::Known([7; 32]);
        for _ in 0..SOURCE_MAX {
            assert!(l.begin(known, true, t).fixed);
        }
        assert!(!l.begin(known, true, t).fixed);
    }

    #[test]
    fn a_right_password_is_refunded() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        let a = net("192.0.2.1");
        for _ in 0..TOTAL_MAX * 2 {
            let ok = l.begin(a, true, t);
            assert!(ok.fixed);
            l.refund(&ok);
        }
        // A refund from an earlier window does not add to the current one.
        let old = l.begin(a, true, t);
        let later = t + TOTAL_WINDOW;
        for _ in 0..SOURCE_MAX {
            l.begin(a, true, later);
        }
        l.refund(&old);
        assert!(!l.begin(a, true, later).fixed);
    }

    #[test]
    fn the_source_table_is_bounded() {
        let (mut l, t) = (GuessLimiter::default(), Instant::now());
        for i in 0..MAX_SOURCES as u32 + 10 {
            l.begin(nth(i), false, t);
        }
        assert_eq!(l.sources.len(), MAX_SOURCES);
        let extra = l.begin(nth(99_999), true, t);
        assert!(extra.one_time && !extra.fixed);
        assert!(l.begin(Source::Known([7; 32]), true, t).fixed);
        assert!(l.begin(nth(99_999), true, t + SOURCE_WINDOW).fixed);
        assert_eq!(l.sources.len(), 1);
    }

    /// One session over loopback: the host checks `typed` for `source`.
    async fn attempt(host: &Arc<Node>, limiter: &Mutex<GuessLimiter>, source: Source, typed: &str) -> Credential {
        let any = "127.0.0.1:0".parse().unwrap();
        // The relay address is never contacted: neither end registers.
        let client = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let mut c = client.connect_direct(host.local_addr().unwrap(), None).await.unwrap();
        let mut h = host.next_incoming().await.unwrap();
        let check = async {
            let auth = recv_auth(&mut h).await.unwrap();
            let cred = verify(limiter, source, auth, &mut h, "uk66-379t", "sezam").await;
            if cred == Credential::None {
                need_password(&mut h).await.unwrap();
            } else {
                accept(&mut h).await.unwrap();
            }
            cred
        };
        let (cred, outcome) = tokio::join!(check, authenticate(&mut c, typed));
        assert_eq!(outcome.unwrap() == AuthOutcome::Accepted, cred != Credential::None);
        cred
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
        assert_eq!(attempt(&host, &l, a, "uk66-379t").await, Credential::None);
        assert_eq!(attempt(&host, &l, Source::Known([7; 32]), "sezam").await, Credential::Fixed);
        // The total is spent: a new address keeps the one-time password only.
        for i in 0..TOTAL_MAX {
            l.lock().unwrap().begin(nth(i), true, Instant::now());
        }
        assert_eq!(attempt(&host, &l, nth(900), "sezam").await, Credential::None);
        assert_eq!(attempt(&host, &l, nth(900), "uk66-379t").await, Credential::OneTime);
    }
}
