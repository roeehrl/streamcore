//! Bringing a window forward on the injection thread ([`Injector::bring_forward`]): what it
//! answers, and the ticket a caller waits on while the request waits its turn behind the input
//! queued before it.
//!
//! [`Injector::bring_forward`]: crate::Injector::bring_forward

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crate::desktop::WindowId;

/// What became of a request to bring a window forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation {
    /// Windows made the window the foreground window. `restored`: it was minimized, and a
    /// restore was posted to it (not awaited).
    Activated { restored: bool },
    /// Windows refused, or the window is hidden, cloaked (on another virtual desktop, for one)
    /// or not responding. Nothing was changed: a
    /// minimized window stays minimized. Windows may flash its taskbar button instead.
    Refused,
    /// No such window: it has closed.
    Gone,
    /// The request's turn did not come within the timeout given. `started: false`: it was
    /// withdrawn and will not run. `started: true`: it had begun when the time ran out and its
    /// outcome is not known; read [`foreground_app`](crate::desktop::foreground_app) to find out.
    TimedOut { started: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Running,
    Done(Activation),
    /// The caller gave up before its turn came: it will not run.
    Withdrawn,
    /// Dropped unrun: discarded with the queue (a release, a revoke, the thread stopping).
    Discarded,
}

/// The caller's side of a request: the injection thread moves it along, the caller waits on it.
#[derive(Debug)]
pub(crate) struct Ticket {
    phase: Mutex<Phase>,
    changed: Condvar,
}

/// How a wait on a [`Ticket`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Waited {
    Done(Activation),
    /// It was discarded before it ran.
    Discarded,
}

impl Ticket {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            phase: Mutex::new(Phase::Waiting),
            changed: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Phase> {
        // A phase is one value: a panic while it was held cannot leave it half-written.
        self.phase.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, from: &[Phase], to: Phase) -> bool {
        let mut phase = self.lock();
        let moved = from.contains(&phase);
        if moved {
            *phase = to;
            self.changed.notify_all();
        }
        moved
    }

    /// The injection thread takes the request: false when the caller has withdrawn it.
    pub(crate) fn start(&self) -> bool {
        self.set(&[Phase::Waiting], Phase::Running)
    }

    pub(crate) fn finish(&self, outcome: Activation) {
        self.set(&[Phase::Running], Phase::Done(outcome));
    }

    fn discard(&self) {
        self.set(&[Phase::Waiting, Phase::Running], Phase::Discarded);
    }

    /// Waits up to `timeout` for the request to be done or discarded. A request still waiting
    /// for its turn when the time runs out is withdrawn, so it never runs late.
    pub(crate) fn wait(&self, timeout: Duration) -> Waited {
        let started = Instant::now();
        let mut phase = self.lock();
        loop {
            match *phase {
                Phase::Done(outcome) => return Waited::Done(outcome),
                Phase::Discarded => return Waited::Discarded,
                // Only this function withdraws, and it returns when it does.
                Phase::Withdrawn => return Waited::Done(Activation::TimedOut { started: false }),
                Phase::Waiting | Phase::Running => {}
            }
            let Some(left) = timeout.checked_sub(started.elapsed()) else {
                let running = *phase == Phase::Running;
                if !running {
                    *phase = Phase::Withdrawn;
                }
                return Waited::Done(Activation::TimedOut { started: running });
            };
            phase = self
                .changed
                .wait_timeout(phase, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// A request in the queue. Dropped without having run (the queue is cleared, the thread stops
/// or panics), it tells its caller so.
#[derive(Debug)]
pub(crate) struct ForwardRequest {
    pub(crate) window: WindowId,
    pub(crate) ticket: Arc<Ticket>,
}

impl Drop for ForwardRequest {
    fn drop(&mut self) {
        self.ticket.discard();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DONE: Activation = Activation::Activated { restored: false };

    fn new_request() -> (ForwardRequest, Arc<Ticket>) {
        let ticket = Ticket::new();
        let request = ForwardRequest {
            window: WindowId(0x10),
            ticket: ticket.clone(),
        };
        (request, ticket)
    }

    #[test]
    fn a_request_that_runs_answers_its_caller() {
        let (request, ticket) = new_request();
        let thread = std::thread::spawn(move || {
            assert!(request.ticket.start());
            request.ticket.finish(DONE);
        });
        assert_eq!(ticket.wait(Duration::from_secs(10)), Waited::Done(DONE));
        thread.join().expect("thread");
    }

    #[test]
    fn a_request_dropped_unrun_says_so() {
        let (request, ticket) = new_request();
        drop(request);
        assert_eq!(ticket.wait(Duration::from_secs(10)), Waited::Discarded);
        // Also when it was taken and the thread went down before it finished.
        let (request, ticket) = new_request();
        assert!(request.ticket.start());
        drop(request);
        assert_eq!(ticket.wait(Duration::from_secs(10)), Waited::Discarded);
    }

    #[test]
    fn a_request_whose_turn_does_not_come_is_withdrawn_and_never_runs() {
        let (request, ticket) = new_request();
        assert_eq!(
            ticket.wait(Duration::from_millis(10)),
            Waited::Done(Activation::TimedOut { started: false })
        );
        assert!(!request.ticket.start(), "withdrawn");
        drop(request);
        assert_eq!(
            ticket.wait(Duration::ZERO),
            Waited::Done(Activation::TimedOut { started: false }),
            "dropping a withdrawn request changes nothing"
        );
    }

    #[test]
    fn a_request_under_way_when_the_time_runs_out_is_not_withdrawn() {
        let (request, ticket) = new_request();
        assert!(request.ticket.start());
        assert_eq!(
            ticket.wait(Duration::from_millis(10)),
            Waited::Done(Activation::TimedOut { started: true })
        );
        request.ticket.finish(DONE);
        assert_eq!(ticket.wait(Duration::ZERO), Waited::Done(DONE));
    }
}
