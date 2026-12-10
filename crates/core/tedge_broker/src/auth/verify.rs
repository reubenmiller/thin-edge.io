//! Checking passwords against slow hashes without stalling the broker
//!
//! bcrypt (and to a lesser degree PBKDF2) take tens to hundreds of
//! milliseconds per check by design. Run on the async runtime, a few clients
//! sending wrong passwords would keep its worker threads busy and hold up
//! every connection, including tedge's own clients. So hashes are checked on
//! the blocking thread pool, at most [Verifier::permits] at a time; a client
//! that cannot start its check within the authentication timeout, or that
//! finds [MAX_WAITING] clients already waiting, is refused.
//!
//! Results are remembered as salted SHA-256 digests of what the client sent:
//! the last password that worked for each user (and for the token), so a
//! client that reconnects does not pay for the hash again, and passwords that
//! failed, so a client retrying a wrong password does not either.

use super::password::same;
use super::password::Password;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing::debug;

/// Entries of each cache; a full cache is emptied
const CACHE: usize = 1024;

/// Clients waiting to have a hash checked, beyond which more are refused
const MAX_WAITING: usize = 64;

/// What a password is for: a user, or the `authorization` token
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Login<'a> {
    User(&'a str),
    Token,
}

type Digest = [u8; 32];

pub(crate) struct Verifier {
    salt: [u8; 16],
    /// The digest of the password last verified, by user (`None`: the token)
    verified: Mutex<HashMap<Option<String>, Digest>>,
    /// Digests of user (or token) and password pairs that were wrong
    rejected: Mutex<HashSet<Digest>>,
    permits: Arc<Semaphore>,
    waiting: AtomicUsize,
    /// How long a client may wait for its check to start
    wait: Duration,
}

impl Verifier {
    pub fn new(wait: Duration) -> anyhow::Result<Verifier> {
        let mut salt = [0; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
            .map_err(|_| anyhow::anyhow!("The system random number generator failed"))?;
        Ok(Verifier {
            salt,
            verified: Mutex::new(HashMap::new()),
            rejected: Mutex::new(HashSet::new()),
            permits: Arc::new(Semaphore::new(Self::permits())),
            waiting: AtomicUsize::new(0),
            wait,
        })
    }

    /// Hashes checked at once: half the CPUs, at least one and at most four,
    /// so that the broker keeps CPU time to serve its clients
    fn permits() -> usize {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        (cpus / 2).clamp(1, 4)
    }

    /// Whether `password` is the `expected` password of `login`
    pub async fn verify(&self, login: Login<'_>, expected: &Password, password: &str) -> bool {
        if !expected.is_slow() {
            return expected.verify(password);
        }
        let digest = self.digest(&login, password);
        let key = match login {
            Login::User(name) => Some(name),
            Login::Token => None,
        };
        if let Some(known) = self.verified.lock().unwrap().get(&key.map(str::to_string)) {
            if same(known, &digest) {
                return true;
            }
        }
        if self.rejected.lock().unwrap().contains(&digest) {
            return false;
        }

        let Some(ok) = self.verify_hash(expected, password).await else {
            debug!("Too many clients are waiting for their passwords to be checked");
            return false;
        };
        if ok {
            let mut verified = self.verified.lock().unwrap();
            if verified.len() >= CACHE {
                verified.clear();
            }
            verified.insert(key.map(str::to_string), digest);
        } else {
            let mut rejected = self.rejected.lock().unwrap();
            if rejected.len() >= CACHE {
                rejected.clear();
            }
            rejected.insert(digest);
        }
        ok
    }

    /// Checks the hash on the blocking pool; `None` if the check could not start
    async fn verify_hash(&self, expected: &Password, password: &str) -> Option<bool> {
        let permit = {
            let _waiting = Waiting::enter(&self.waiting)?;
            tokio::time::timeout(self.wait, self.permits.clone().acquire_owned())
                .await
                .ok()?
                .ok()?
        };
        let expected = expected.clone();
        let password = password.to_string();
        // The permit is held until the hash is computed, even if the client
        // goes away in the meantime.
        let check = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            expected.verify(&password)
        });
        Some(check.await.unwrap_or(false))
    }

    fn digest(&self, login: &Login<'_>, password: &str) -> Digest {
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        ctx.update(&self.salt);
        match login {
            Login::User(name) => {
                ctx.update(b"u");
                ctx.update(&(name.len() as u64).to_be_bytes());
                ctx.update(name.as_bytes());
            }
            Login::Token => ctx.update(b"t"),
        }
        ctx.update(password.as_bytes());
        let mut digest = [0; 32];
        digest.copy_from_slice(ctx.finish().as_ref());
        digest
    }
}

/// Counts a client as waiting for as long as it lives
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn enter(count: &'a AtomicUsize) -> Option<Waiting<'a>> {
        let guard = Waiting(count);
        (count.fetch_add(1, Ordering::AcqRel) < MAX_WAITING).then_some(guard)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// `htpasswd -bnBC 4 a pw`
    const HASH: &str = "$2y$04$kbdr2Pz3gwt0a/fSHOtF1uyWT/qB3uwRJ4h4LhK7unVjmokENM.J6";

    #[tokio::test]
    async fn remembers_verified_and_rejected_passwords() {
        let v = Verifier::new(Duration::from_secs(2)).unwrap();
        let hash = Password::from_config(HASH);
        let user = || Login::User("a");
        assert!(v.verify(user(), &hash, "pw").await);
        assert!(!v.verify(user(), &hash, "px").await);
        assert_eq!(v.verified.lock().unwrap().len(), 1);
        assert_eq!(v.rejected.lock().unwrap().len(), 1);
        // From the caches
        assert!(v.verify(user(), &hash, "pw").await);
        assert!(!v.verify(user(), &hash, "px").await);
        // The token and another user are kept apart from user a
        assert!(v.verify(Login::Token, &hash, "pw").await);
        assert!(!v.verify(Login::User("b"), &hash, "px").await);
        assert_eq!(v.verified.lock().unwrap().len(), 2);
        assert_eq!(v.rejected.lock().unwrap().len(), 2);
        assert_eq!(v.waiting.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn fast_hashes_are_not_cached() {
        let v = Verifier::new(Duration::from_secs(2)).unwrap();
        let plain = Password::from_config("pw");
        assert!(v.verify(Login::User("a"), &plain, "pw").await);
        assert!(!v.verify(Login::User("a"), &plain, "px").await);
        assert!(v.verified.lock().unwrap().is_empty());
        assert!(v.rejected.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hashes_are_checked_off_the_async_runtime() {
        // On a single runtime thread, a timer must still fire while hashes
        // are being checked.
        let v = Arc::new(Verifier::new(Duration::from_secs(30)).unwrap());
        let hash = Password::from_config(&bcrypt::hash("pw", 10).unwrap());
        let checks: Vec<_> = (0..4)
            .map(|i| {
                let v = v.clone();
                let hash = hash.clone();
                tokio::spawn(async move {
                    let wrong = format!("wrong{i}");
                    v.verify(Login::User("a"), &hash, &wrong).await
                })
            })
            .collect();
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the runtime was blocked for {:?}",
            started.elapsed()
        );
        for check in checks {
            assert!(!check.await.unwrap());
        }
    }

    #[tokio::test]
    async fn refuses_clients_that_cannot_start_their_check_in_time() {
        let v = Verifier::new(Duration::from_millis(50)).unwrap();
        let all = v
            .permits
            .clone()
            .acquire_many_owned(Verifier::permits() as u32);
        let _all = all.await.unwrap();
        let hash = Password::from_config(HASH);
        assert!(!v.verify(Login::User("a"), &hash, "pw").await);
        // Not remembered as wrong: it was never checked
        assert!(v.rejected.lock().unwrap().is_empty());
        assert_eq!(v.waiting.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn caps_the_clients_waiting() {
        let count = AtomicUsize::new(0);
        let guards: Vec<_> = (0..MAX_WAITING)
            .map(|_| Waiting::enter(&count).unwrap())
            .collect();
        assert!(Waiting::enter(&count).is_none());
        assert_eq!(count.load(Ordering::Relaxed), MAX_WAITING);
        drop(guards);
        assert_eq!(count.load(Ordering::Relaxed), 0);
    }
}
