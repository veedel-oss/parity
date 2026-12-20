//! Limits on the time that work may take, such as the one of `--max-time` on a run.

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use crate::error::{Error, Result};

pub(crate) const DEFAULT: &str = "20m";
// docs/decisions.md, Reading the target.
pub(crate) const LOWEST: Duration = Duration::from_mins(10);

// How long stopped work may take to clean up.
const CLEAN_UP: Duration = Duration::from_secs(1);

// Returns what `work` returns, or the error LATE when that takes longer than LIMIT. Then `stop` has to free `work` from what it waits for. `work`
// runs in a thread of its own, as a write to a target that does not read waits too, and nothing in the same thread can give it up.
pub(crate) fn within<T: Send + 'static>(
    limit: Duration,
    late: Error,
    stop: impl FnOnce(),
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(work()));
    match rx.recv_timeout(limit) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            stop();
            // Stopped work fails, unless it had all it needed.
            if let Ok(Ok(result)) = rx.recv_timeout(CLEAN_UP) {
                return Ok(result);
            }
            Err(late)
        }
        Err(RecvTimeoutError::Disconnected) => panic!("thread panicked"),
    }
}

// The error of a run that takes longer than `--max-time`.
pub(crate) fn too_long(limit: Duration) -> Error {
    Error(format!(
        "the run took longer than --max-time allows ({}); a slow or very large target needs a higher limit",
        show(limit)
    ))
}

// As `--max-time` takes it.
fn show(limit: Duration) -> String {
    match limit.as_secs() {
        s if s >= 3600 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s >= 60 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;

    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    fn late() -> Error {
        Error("too late".into())
    }

    #[test]
    fn passes_on_what_the_work_returns() {
        let stop = || panic!("stopped");
        assert_eq!(within(LONG, late(), stop, || Ok(7)).unwrap(), 7);
        let e = within(LONG, late(), stop, || {
            Err::<(), _>(Error("no route".into()))
        });
        assert_eq!(e.unwrap_err().0, "no route");
    }

    // Work that waits until it is stopped, as it does for a target. The wait ends after a long time, so that a test without a limit fails and
    // does not hang.
    fn stopped_after_a_limit(result: Result<u8>) -> (Result<u8>, bool) {
        let (tx, rx) = channel::<()>();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&cleaned_up);
        let work = move || {
            let _ = rx.recv_timeout(Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
            done.store(true, Ordering::SeqCst);
            result
        };
        let got = within(Duration::from_millis(1), late(), || drop(tx), work);
        (got, cleaned_up.load(Ordering::SeqCst))
    }

    #[test]
    fn stops_the_work_after_the_limit() {
        let (got, cleaned_up) = stopped_after_a_limit(Err(Error("ssh ended".into())));
        assert_eq!(got.unwrap_err().0, "too late");
        assert!(cleaned_up);
    }

    // The work had all it needed when the limit came.
    #[test]
    fn keeps_a_result_that_comes_with_the_limit() {
        assert_eq!(stopped_after_a_limit(Ok(7)).0.unwrap(), 7);
    }

    #[test]
    fn does_not_wait_for_work_that_goes_on() {
        let (_tx, rx) = channel::<()>();
        let work = move || {
            let _ = rx.recv_timeout(Duration::from_secs(10));
            Ok(())
        };
        assert!(within(Duration::from_millis(1), late(), || {}, work).is_err());
    }

    #[test]
    fn times_as_typed() {
        for (seconds, want) in [(1200, "20m"), (14_400, "4h"), (5400, "90m"), (601, "601s")] {
            assert_eq!(show(Duration::from_secs(seconds)), want);
        }
        assert_eq!(
            too_long(LONG).0,
            "the run took longer than --max-time allows (1m); a slow or very large target needs a higher limit"
        );
    }

    #[test]
    #[should_panic(expected = "thread panicked")]
    fn passes_a_panic_on() {
        let _ = within(
            LONG,
            late(),
            || {},
            || -> Result<()> { panic!("in the work") },
        );
    }
}
