//! Force-stop confirmed instances. The OS sits behind traits so failures can be tested.

use crate::model::{Instance, Outcome, Probe, Rules};
use std::time::{Duration, Instant};

pub const ACCESS_DENIED: u32 = 5;
pub const INVALID_PARAMETER: u32 = 87;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wait {
    Exited,
    TimedOut,
    Failed(u32),
}

pub trait Target {
    fn probe(&self) -> Probe;
    fn terminate(&self) -> Result<(), u32>;
    fn wait(&self, limit: Duration) -> Wait;
}

/// `open` must return a handle with query, terminate and synchronize rights.
pub fn stop<T: Target>(
    rules: &Rules,
    targets: &[Instance],
    limit: Duration,
    open: impl Fn(u32) -> Result<T, u32>,
) -> Vec<Outcome> {
    let deadline = Instant::now() + limit;
    let asked: Vec<Result<T, Outcome>> = targets
        .iter()
        .map(|target| end_one(rules, target, &open))
        .collect();
    asked
        .into_iter()
        .map(|result| match result {
            Err(outcome) => outcome,
            Ok(handle) => match handle.wait(deadline.saturating_duration_since(Instant::now())) {
                Wait::Exited => Outcome::Ended,
                Wait::TimedOut => Outcome::TimedOut,
                Wait::Failed(code) => Outcome::Failed(code),
            },
        })
        .collect()
}

fn end_one<T: Target>(
    rules: &Rules,
    target: &Instance,
    open: &impl Fn(u32) -> Result<T, u32>,
) -> Result<T, Outcome> {
    let handle = open(target.pid).map_err(|code| match code {
        INVALID_PARAMETER => Outcome::AlreadyGone,
        ACCESS_DENIED => Outcome::Denied,
        code => Outcome::Failed(code),
    })?;
    match handle.probe() {
        Probe::Gone => return Err(Outcome::AlreadyGone),
        Probe::Foreign => return Err(Outcome::Replaced),
        Probe::Unreadable => return Err(Outcome::Unverified),
        Probe::Live(facts) if facts.created != target.created => return Err(Outcome::Replaced),
        Probe::Live(facts) if rules.identify(&facts) != Some(target.kind) => {
            return Err(Outcome::Unverified);
        }
        Probe::Live(_) => {}
    }
    match handle.terminate() {
        Ok(()) => Ok(handle),
        Err(_) if handle.wait(Duration::ZERO) == Wait::Exited => Err(Outcome::AlreadyGone),
        Err(ACCESS_DENIED) => Err(Outcome::Denied),
        Err(code) => Err(Outcome::Failed(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Facts, Kind};
    use std::cell::RefCell;

    const PATH: &str = "C:\\Users\\me\\.local\\bin\\claude.exe";

    struct Fake<'a> {
        pid: u32,
        probe: Probe,
        terminate: Result<(), u32>,
        wait: Wait,
        killed: &'a RefCell<Vec<u32>>,
    }

    impl Target for Fake<'_> {
        fn probe(&self) -> Probe {
            self.probe.clone()
        }
        fn terminate(&self) -> Result<(), u32> {
            if self.terminate.is_ok() {
                self.killed.borrow_mut().push(self.pid);
            }
            self.terminate
        }
        fn wait(&self, _: Duration) -> Wait {
            self.wait
        }
    }

    fn live(created: u64, path: &str) -> Probe {
        Probe::Live(Facts {
            created,
            path: path.into(),
            family: None,
            typed_helper: Some(false),
        })
    }

    #[test]
    fn every_outcome_and_only_verified_kills() {
        use Outcome::*;
        let killed = RefCell::new(Vec::new());
        let good = || live(7, PATH);
        let fake = |pid, probe, terminate, wait| {
            Ok(Fake {
                pid,
                probe,
                terminate,
                wait,
                killed: &killed,
            })
        };
        let late = Wait::TimedOut;
        let targets: Vec<Instance> = (0..12)
            .map(|pid| Instance {
                kind: Kind::ClaudeCli,
                pid,
                created: 7,
            })
            .collect();
        let outcomes = stop(
            &Rules::installed("C:\\Users\\me\\AppData\\Local", "C:\\Users\\me"),
            &targets,
            Duration::from_secs(1),
            |pid| match pid {
                0 => fake(pid, good(), Ok(()), Wait::Exited),
                1 => Err(INVALID_PARAMETER),
                2 => Err(ACCESS_DENIED),
                3 => fake(pid, Probe::Gone, Ok(()), late),
                4 => fake(pid, live(8, PATH), Ok(()), late), // PID reused
                5 => fake(pid, live(7, "C:\\x\\claude.exe"), Ok(()), late),
                6 => fake(pid, Probe::Unreadable, Ok(()), late),
                7 => fake(pid, good(), Err(ACCESS_DENIED), late),
                8 => fake(pid, good(), Err(ACCESS_DENIED), Wait::Exited), // exited first
                9 => fake(pid, good(), Ok(()), late),
                10 => fake(pid, good(), Ok(()), Wait::Failed(6)),
                _ => fake(pid, Probe::Foreign, Ok(()), late),
            },
        );
        assert_eq!(
            outcomes,
            [
                Ended,
                AlreadyGone,
                Denied,
                AlreadyGone,
                Replaced,
                Unverified,
                Unverified,
                Denied,
                AlreadyGone,
                TimedOut,
                Failed(6),
                Replaced
            ]
        );
        assert_eq!(*killed.borrow(), [0, 9, 10]);
    }
}
