//! The limit that `--max-time` sets on a run.

use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

use crate::error::{Result, bail};

pub(crate) const DEFAULT: &str = "20m";
// As long as a target may be silent.
pub(crate) const LOWEST: Duration = Duration::from_mins(10);

// How long stopped work may take to clean up.
const CLEAN_UP: Duration = Duration::from_secs(1);

// Returns what `work` returns, or an error when that takes longer than LIMIT. Then `stop` has to free `work` from what it waits for. `work`
// runs in a thread of its own, as a write to a target that does not read waits too, and nothing in the same thread can give it up.
pub(crate) fn within<T: Send + 'static>(
    limit: Duration,
    stop: impl FnOnce(),
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = channel();
    std::thread::spawn(move || tx.send(work()));
    match rx.recv_timeout(limit) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => {
            stop();
            let _ = rx.recv_timeout(CLEAN_UP);
            bail!(
                "the run took longer than --max-time allows (default: {DEFAULT}); a slow or very large target needs more, for example --max-time 2h"
            )
        }
        Err(RecvTimeoutError::Disconnected) => panic!("thread panicked"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::channel;

    use super::*;
    use crate::error::Error;

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn passes_on_what_the_work_returns() {
        let stop = || panic!("stopped");
        assert_eq!(within(LONG, stop, || Ok(7)).unwrap(), 7);
        let e = within(LONG, stop, || Err::<(), _>(Error("no route".into())));
        assert_eq!(e.unwrap_err().0, "no route");
    }

    // The work waits until it is stopped, as one that reads from a target. The wait ends after a long time, so that a test without a limit
    // fails and does not hang.
    #[test]
    fn stops_the_work_after_the_limit() {
        let (tx, rx) = channel::<()>();
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&cleaned_up);
        let work = move || {
            let _ = rx.recv_timeout(Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(20));
            done.store(true, Ordering::SeqCst);
            Ok(())
        };
        let e = within(Duration::from_millis(1), || drop(tx), work).unwrap_err();
        assert_eq!(
            e.0,
            "the run took longer than --max-time allows (default: 20m); a slow or very large target needs more, for example --max-time 2h"
        );
        assert!(cleaned_up.load(Ordering::SeqCst));
    }

    #[test]
    #[should_panic(expected = "thread panicked")]
    fn passes_a_panic_on() {
        let _ = within(LONG, || {}, || -> Result<()> { panic!("in the work") });
    }
}
