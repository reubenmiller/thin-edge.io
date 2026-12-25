//! Logs an error that keeps coming back without filling the log

use std::time::Duration;
use std::time::Instant;

/// How often an error that lasts is logged again
const REPEAT: Duration = Duration::from_secs(300);
/// Working again for less than this does not end an error, so that one that
/// comes and goes is not logged each time
const SETTLED: Duration = Duration::from_secs(10);

/// Whether something fails, and what was logged about it
#[derive(Default)]
pub(super) struct ErrorLog {
    failing: bool,
    logged: Option<Instant>,
    recovered: Option<Instant>,
    /// The failure was logged, so its end is too
    announced: bool,
}

impl ErrorLog {
    /// Notes a failure; returns whether to log it
    pub fn failed(&mut self) -> bool {
        let settled = self.recovered.is_some_and(|at| at.elapsed() >= SETTLED);
        let new = !std::mem::replace(&mut self.failing, true) && settled;
        let log = new || self.logged.is_none_or(|at| at.elapsed() >= REPEAT);
        if log {
            self.logged = Some(Instant::now());
            self.announced = true;
        }
        log
    }

    /// Notes that it works; returns whether to log that it does again
    pub fn worked(&mut self) -> bool {
        if !self.failing {
            return false;
        }
        self.failing = false;
        self.recovered = Some(Instant::now());
        std::mem::take(&mut self.announced)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lasting_error_is_logged_once_and_when_it_ends() {
        let mut log = ErrorLog::default();
        assert!(!log.worked());
        assert!(log.failed());
        assert!(!log.failed());
        assert!(log.worked());
        assert!(!log.worked());
        // Back at once: still the same error
        assert!(!log.failed());
        assert!(!log.worked());
    }

    #[test]
    fn an_error_is_logged_again_after_a_while() {
        let mut log = ErrorLog::default();
        let ago = |d: Duration| Instant::now().checked_sub(d);
        assert!(log.failed());
        log.logged = ago(REPEAT);
        assert!(log.failed());
        assert!(log.worked());
        log.recovered = ago(SETTLED);
        assert!(log.failed());
    }
}
