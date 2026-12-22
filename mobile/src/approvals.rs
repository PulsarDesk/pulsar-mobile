//! Requests that ask this phone's user for Allow / Deny (`host.rs`): how many may ask, and the
//! race between the user's answer and the password the client types meanwhile.
//!
//! A request over the limit shows nothing on the phone, but its password is still checked, so
//! nobody can keep an owner who types the password out by holding every place in the queue.

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::service::{gen_password, need_password, recv_client_auth, AuthAttempt, ClientAuth, Credential};
use pulsar_core::Session;
use tokio::sync::oneshot;

use crate::guess_limit::{self, GuessLimiter, Source};

/// How long the sheet asks (it counts the same 30 s down).
pub(crate) const ASK_TIME: Duration = Duration::from_secs(30);
/// How long a request without a sheet waits for the password.
pub(crate) const PASSWORD_TIME: Duration = Duration::from_secs(60);
/// Wrong passwords one session may send before it is refused.
const MAX_WRONG: u32 = 5;

const SOURCE_MAX: usize = 2;
const TOTAL_MAX: usize = 4;

/// Process-wide: going offline and online again must not reset it.
pub(crate) static ASKED: LazyLock<Mutex<Asked>> = LazyLock::new(Mutex::default);

/// The requests shown in the last [`ASK_TIME`]. One that was denied or whose client left keeps
/// its place until then, so asking again and again does not bring up more sheets.
#[derive(Default)]
pub(crate) struct Asked(Vec<(u32, Source, Instant)>);

impl Asked {
    /// May request `id` be shown? Clients that proved the connect password before share a
    /// total of their own, so strangers cannot use up their places.
    pub(crate) fn begin(&mut self, id: u32, source: Source, now: Instant) -> bool {
        self.0.retain(|(_, _, at)| now.saturating_duration_since(*at) < ASK_TIME);
        let known = |s: &Source| matches!(s, Source::Known(_));
        let same = self.0.iter().filter(|(_, s, _)| *s == source).count();
        let total = self.0.iter().filter(|(_, s, _)| known(s) == known(&source)).count();
        let ok = same < SOURCE_MAX && total < TOTAL_MAX;
        if ok {
            self.0.push((id, source, now));
        }
        ok
    }

    /// Request `id` was allowed or proved a password: its place is free.
    pub(crate) fn settled(&mut self, id: u32) {
        self.0.retain(|(i, _, _)| *i != id);
    }
}

/// The host's passwords and whom a wrong guess counts against.
pub(crate) struct Passwords<'a> {
    pub limiter: &'a Mutex<GuessLimiter>,
    pub source: Source,
    /// The live one-time password (empty = none).
    pub otp: &'a Mutex<String>,
    /// The connect password (empty = none).
    pub fixed: &'a str,
}

/// The password a client proved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    Fixed,
    /// Used up; `fresh` is the one-time password that replaced it.
    OneTime { fresh: String },
}

/// Why an attempt proved nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoProof {
    /// Wrong, or no password at all.
    Wrong,
    /// Over the guess limit: the connect password was not looked at, so it may be right.
    NotChecked,
}

impl Passwords<'_> {
    fn any(&self) -> bool {
        !self.fixed.is_empty() || !self.otp.lock().unwrap().is_empty()
    }

    pub(crate) async fn check(&self, sess: &mut Session, attempt: AuthAttempt) -> Result<Proof, NoProof> {
        let otp = self.otp.lock().unwrap().clone();
        let (cred, over_limit) =
            guess_limit::verify(self.limiter, self.source, attempt, sess, &otp, self.fixed).await;
        let none = if over_limit { NoProof::NotChecked } else { NoProof::Wrong };
        match cred {
            Credential::Fixed => Ok(Proof::Fixed),
            // Single use: only if it is still the live one.
            Credential::OneTime => {
                let mut live = self.otp.lock().unwrap();
                if otp.is_empty() || *live != otp {
                    return Err(none);
                }
                *live = gen_password();
                Ok(Proof::OneTime { fresh: live.clone() })
            }
            Credential::None => Err(none),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The phone's user tapped Allow.
    Allowed,
    Proved(Proof),
    /// Denied, timed out, too many wrong passwords, or the client left.
    Refused,
}

/// Wait for the user's answer or a right password, whichever comes first. `shown` = the request
/// is on the sheet; without that only a password lets it in. A dropped sender (the host went
/// offline) refuses either way.
pub(crate) async fn race(
    sess: &mut Session,
    mut answer: oneshot::Receiver<bool>,
    shown: bool,
    passwords: &Passwords<'_>,
) -> Verdict {
    if !shown && !passwords.any() {
        return Verdict::Refused;
    }
    let deadline = tokio::time::Instant::now() + if shown { ASK_TIME } else { PASSWORD_TIME };
    let mut wrong = 0;
    loop {
        let msg = tokio::select! {
            biased;
            allow = &mut answer => return match allow {
                Ok(true) if shown => Verdict::Allowed,
                _ => Verdict::Refused,
            },
            _ = tokio::time::sleep_until(deadline) => return Verdict::Refused,
            m = recv_client_auth(sess) => m,
        };
        match msg {
            ClientAuth::Gone => return Verdict::Refused,
            ClientAuth::Keepalive => continue,
            // The client asks whether we are still deciding.
            ClientAuth::Attempt(a) if a.is_empty() => {}
            ClientAuth::Attempt(a) => {
                if let Ok(proof) = passwords.check(sess, a).await {
                    return Verdict::Proved(proof);
                }
                wrong += 1;
                if wrong >= MAX_WRONG {
                    return Verdict::Refused;
                }
            }
        }
        let _ = need_password(sess).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pulsar_core::service::{accept, recv_auth, recv_host_auth, reject, send_auth, HostAuth};
    use pulsar_core::{NetworkMode, Node};

    fn net(i: u32) -> Source {
        Source::net(Some(std::net::IpAddr::V4((0x0a00_0000 + i).into())))
    }

    #[test]
    fn requests_are_limited_per_source_and_in_total() {
        let (mut a, t) = (Asked::default(), Instant::now());
        let shown = (0..50).filter(|i| a.begin(*i, net(1), t)).count();
        assert_eq!(shown, SOURCE_MAX);
        let shown = (100..150).filter(|i| a.begin(*i, net(*i), t)).count();
        assert_eq!(shown, TOTAL_MAX - SOURCE_MAX);
        // Strangers leave the places of known clients alone.
        assert!(a.begin(200, Source::Known([7; 32]), t));
        // A denied request keeps its place for as long as it could have asked.
        assert!(!a.begin(201, net(1), t + ASK_TIME - Duration::from_secs(1)));
        assert!(a.begin(202, net(1), t + ASK_TIME));
        assert_eq!(a.0.len(), 1);
    }

    #[test]
    fn a_settled_request_frees_its_place() {
        let (mut a, t) = (Asked::default(), Instant::now());
        for i in 0..20 {
            assert!(a.begin(i, net(1), t));
            a.settled(i);
        }
    }

    /// One session over loopback; `client` drives its other end after the first probe.
    async fn session<F, Fut>(answer: oneshot::Receiver<bool>, shown: bool, fixed: &str, client: F) -> Verdict
    where
        F: FnOnce(Session) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let any = "127.0.0.1:0".parse().unwrap();
        // The relay address is never contacted: neither end registers.
        let host = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let node = Node::bind(any, any, NetworkMode::P2pOnly).await.unwrap();
        let mut c = node.connect_direct(host.local_addr().unwrap(), None).await.unwrap();
        let mut h = host.next_incoming().await.unwrap();
        let (limiter, otp) = (Mutex::default(), Mutex::new(String::from("uk66-379t")));
        let pw = Passwords { limiter: &limiter, source: net(1), otp: &otp, fixed };
        let host_end = async {
            assert!(recv_auth(&mut h).await.unwrap().is_empty());
            need_password(&mut h).await.unwrap();
            let v = race(&mut h, answer, shown, &pw).await;
            let _ = if v == Verdict::Refused { reject(&mut h).await } else { accept(&mut h).await };
            if let Verdict::Proved(Proof::OneTime { fresh }) = &v {
                assert!(*fresh == *otp.lock().unwrap() && fresh != "uk66-379t");
            }
            v
        };
        send_auth(&mut c, "").await.unwrap();
        tokio::join!(host_end, client(c)).0
    }

    async fn asked_again(c: &mut Session) {
        assert!(matches!(recv_host_auth(c).await, HostAuth::NeedPassword));
    }

    #[tokio::test]
    async fn a_password_gets_in_without_a_sheet() {
        let (_tx, rx) = oneshot::channel();
        let v = session(rx, false, "sezam", |mut c| async move {
            asked_again(&mut c).await;
            send_auth(&mut c, "yanlis").await.unwrap();
            asked_again(&mut c).await;
            send_auth(&mut c, "sezam").await.unwrap();
            assert!(matches!(recv_host_auth(&mut c).await, HostAuth::Ok));
        })
        .await;
        assert_eq!(v, Verdict::Proved(Proof::Fixed));
    }

    #[tokio::test]
    async fn a_one_time_password_typed_while_the_sheet_asks_is_used_up() {
        let (_tx, rx) = oneshot::channel();
        let v = session(rx, true, "", |mut c| async move {
            asked_again(&mut c).await;
            send_auth(&mut c, "UK66379T").await.unwrap();
            assert!(matches!(recv_host_auth(&mut c).await, HostAuth::Ok));
        })
        .await;
        assert!(matches!(v, Verdict::Proved(Proof::OneTime { .. })));
    }

    #[tokio::test]
    async fn the_answer_on_the_sheet_decides() {
        for (allow, want) in [(true, Verdict::Allowed), (false, Verdict::Refused)] {
            let (tx, rx) = oneshot::channel();
            let v = session(rx, true, "sezam", |mut c| async move {
                asked_again(&mut c).await;
                tx.send(allow).unwrap();
                assert!(matches!(recv_host_auth(&mut c).await, HostAuth::Ok) == allow);
            })
            .await;
            assert_eq!(v, want);
        }
    }

    /// Nothing but a password lets in a request that was not shown, and going offline ends it.
    #[tokio::test]
    async fn a_request_without_a_sheet_cannot_be_allowed() {
        for allow in [true, false] {
            let (tx, rx) = oneshot::channel();
            let v = session(rx, false, "sezam", |mut c| async move {
                asked_again(&mut c).await;
                if allow {
                    tx.send(true).unwrap();
                } else {
                    drop(tx);
                }
                assert!(matches!(recv_host_auth(&mut c).await, HostAuth::Denied));
            })
            .await;
            assert_eq!(v, Verdict::Refused);
        }
    }

    #[tokio::test]
    async fn wrong_passwords_end_the_request() {
        let (_tx, rx) = oneshot::channel();
        let v = session(rx, true, "sezam", |mut c| async move {
            asked_again(&mut c).await;
            for i in 1..=MAX_WRONG {
                send_auth(&mut c, "yanlis").await.unwrap();
                let denied = matches!(recv_host_auth(&mut c).await, HostAuth::Denied);
                assert_eq!(denied, i == MAX_WRONG);
            }
        })
        .await;
        assert_eq!(v, Verdict::Refused);
    }

    #[tokio::test]
    async fn a_client_that_leaves_ends_the_request() {
        let (_tx, rx) = oneshot::channel();
        let t = Instant::now();
        let v = session(rx, true, "sezam", |mut c| async move {
            asked_again(&mut c).await;
            pulsar_core::service::send_bye(&mut c).await.unwrap();
            // Kept open: only the goodbye may end it.
            tokio::time::sleep(Duration::from_millis(500)).await;
        })
        .await;
        assert_eq!(v, Verdict::Refused);
        assert!(t.elapsed() < Duration::from_secs(10));
    }
}
