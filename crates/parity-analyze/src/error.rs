use std::fmt;

// An error that ends the run with exit code 2. The message is meant for the
// user and says what to do where possible.
#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error(s)
    }
}

impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error(s.to_string())
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

const STOPPED: (&str, &str) = ("stopped work on ", " because the other target failed");

impl Error {
    // The error of a target whose work stopped because the other target of the run failed.
    pub fn stopped(hostname: &str) -> Error {
        Error(format!("{}{hostname}{}", STOPPED.0, STOPPED.1))
    }

    pub fn is_stopped(&self) -> bool {
        self.0.starts_with(STOPPED.0) && self.0.ends_with(STOPPED.1)
    }
}

// The results of the two targets of a run; of two errors, the one that is not a stop, as it says what went wrong.
pub fn both<T, U>(a: Result<T>, b: Result<U>) -> Result<(T, U)> {
    match (a, b) {
        (Ok(a), Ok(b)) => Ok((a, b)),
        (Err(e), Ok(_)) | (Ok(_), Err(e)) => Err(e),
        (Err(a), Err(b)) if a.is_stopped() => Err(b),
        (Err(a), Err(_)) => Err(a),
    }
}

macro_rules! bail {
    ($($t:tt)*) => { return Err($crate::error::Error(format!($($t)*))) };
}
pub(crate) use bail;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_prefers_the_cause() {
        let x = || Err::<i32, _>(Error("x".into()));
        assert_eq!(
            both(Err::<i32, _>(Error::stopped("a")), x()).unwrap_err().0,
            "x"
        );
        assert_eq!(
            both(x(), Err::<i32, _>(Error::stopped("b"))).unwrap_err().0,
            "x"
        );
        assert_eq!(
            both(Ok(1), Err::<i32, _>(Error("y".into()))).unwrap_err().0,
            "y"
        );
        assert_eq!(both(Ok(1), Ok(2)).unwrap(), (1, 2));
        let e = both(Err::<i32, _>(Error::stopped("a")), Ok(2)).unwrap_err();
        assert!(e.is_stopped());
        assert_eq!(e.0, "stopped work on a because the other target failed");
    }

    #[test]
    fn only_a_stop_is_stopped() {
        assert!(Error::stopped("a").is_stopped());
        assert!(!Error("stopped".into()).is_stopped());
        assert!(!Error("stopped work on a, and more".into()).is_stopped());
    }
}
