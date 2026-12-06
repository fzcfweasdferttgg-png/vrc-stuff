//! One owner for a stateful engine, with Hex's bounded command admission.
//!
//! Every task runs on a single worker thread, so the owned engine is mutated
//! by exactly one thread at a time and tasks execute in submission order. The
//! hardened contract:
//!
//! - **Bounded admission.** [`SingleOwner::submit`] never blocks: when the
//!   bounded queue is full it fails with [`SubmitError::QueueFull`] instead of
//!   parking the caller.
//! - **Bounded waiting.** [`SingleOwner::execute`] and [`Job::wait`] always
//!   take a timeout, so a GUI never waits on a task indefinitely.
//! - **Reentry fails fast.** Submitting from the owner's own worker returns
//!   [`SubmitError::Reentrant`] instead of deadlocking the single worker.
//! - **Panics are contained.** A panicking task resolves to
//!   [`JobOutcome::Panicked`] and is counted in [`SingleOwner::status`]; the
//!   worker survives and keeps running queued tasks. The owned value may have
//!   been partially mutated by the panicking task and must be treated as suspect.
//! - **Cooperative cancellation.** [`Job::cancel`] prevents a queued task from
//!   ever running and is visible to a running task through its [`CancelToken`].
//! - **Bounded shutdown.** [`SingleOwner::shutdown`] cancels queued tasks and
//!   waits up to a timeout. Rust cannot kill a thread, so a task stuck in a
//!   native call is detached ([`ShutdownOutcome::Detached`]) rather than
//!   joined forever. Dropping the owner never blocks either.

use std::any::Any;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

type Command<T> = Box<dyn FnOnce(&mut T) + Send + 'static>;

/// Longest single condvar sleep; the wait loop re-checks the deadline after
/// each slice so even an absurd timeout never overflows platform timers.
const MAX_WAIT_SLICE: Duration = Duration::from_secs(3600);

const WORKER_NAME: &str = "hex-vrc-engine";

/// Cooperative cancellation flag handed to every task.
///
/// A job's token is linked to its owner: it reports cancelled when the job
/// itself is cancelled or when the owner starts shutting down.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    own: Arc<AtomicBool>,
    parent: Option<Arc<AtomicBool>>,
}

impl CancelToken {
    fn child_of(parent: &CancelToken) -> Self {
        Self {
            own: Arc::new(AtomicBool::new(false)),
            parent: Some(Arc::clone(&parent.own)),
        }
    }

    /// Requests cancellation. A running task sees this on its next check; the
    /// task decides how to wind down.
    pub fn cancel(&self) {
        self.own.store(true, Ordering::Release);
    }

    /// Returns true when this job or its owning runtime was cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.own.load(Ordering::Acquire)
            || self
                .parent
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

/// Admission failure for [`SingleOwner::submit`] and [`SingleOwner::execute`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitError {
    /// The bounded queue already holds its maximum number of waiting tasks.
    QueueFull,
    /// The owner was shut down or its worker exited.
    Stopped,
    /// The call came from the owner's own worker, where waiting on the queue
    /// would deadlock it.
    Reentrant,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => write!(formatter, "engine command queue is full"),
            Self::Stopped => write!(formatter, "engine owner has stopped"),
            Self::Reentrant => write!(formatter, "engine owner cannot wait on itself"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// Terminal answer of a job, or of a bounded wait for one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JobOutcome<R> {
    /// The task ran to completion.
    Completed(R),
    /// Cancelled before it started, explicitly or by owner shutdown.
    Cancelled,
    /// The task panicked; the worker contained it and kept running.
    Panicked(String),
    /// The wait timed out; the job may still be queued or running.
    TimedOut,
}

/// Result of a bounded [`SingleOwner::shutdown`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownOutcome {
    /// The worker exited: queued jobs were cancelled and the running one
    /// finished.
    Stopped,
    /// The running task did not finish in time. A native call cannot be
    /// forced to stop, so the worker thread was detached (and leaks if the
    /// call never returns) instead of blocking the caller forever.
    Detached,
}

/// Completion counters and the most recent contained failure of an owner.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OwnerStatus {
    pub completed: u64,
    pub cancelled: u64,
    pub panicked: u64,
    pub last_panic: Option<String>,
}

/// Handle to a submitted job.
///
/// Dropping a `Job` detaches it: the task still runs to completion unless it
/// is cancelled first. To poll without consuming the handle, check
/// [`Job::is_finished`] and then call [`Job::wait`] with a zero timeout.
pub struct Job<R> {
    shared: Arc<JobShared<R>>,
}

struct JobShared<R> {
    cancel: CancelToken,
    outcome: Mutex<Option<JobOutcome<R>>>,
    done: Condvar,
}

impl<R> JobShared<R> {
    fn finish(&self, outcome: JobOutcome<R>) {
        *lock(&self.outcome) = Some(outcome);
        self.done.notify_all();
    }
}

impl<R> Job<R> {
    /// Requests cancellation: a queued job never runs, and a running job sees
    /// the token on its next check.
    pub fn cancel(&self) {
        self.shared.cancel.cancel();
    }

    /// Returns true when cancellation was requested for this job or its owner.
    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.is_cancelled()
    }

    /// Returns true once the job has produced an outcome.
    pub fn is_finished(&self) -> bool {
        lock(&self.shared.outcome).is_some()
    }

    /// Waits up to `timeout` for the outcome.
    ///
    /// [`JobOutcome::TimedOut`] means the job is still queued or running; it
    /// keeps running detached and its result is discarded. A task waiting on a
    /// job of the same owner never deadlocks here: jobs complete in submission
    /// order, so any job this one could hold a handle to has already finished.
    /// Cross-owner cyclic waits are not detected and must be avoided by callers.
    pub fn wait(self, timeout: Duration) -> JobOutcome<R> {
        let deadline = Instant::now().checked_add(timeout);
        let mut outcome = lock(&self.shared.outcome);
        loop {
            if let Some(outcome) = outcome.take() {
                return outcome;
            }
            let slice = match deadline {
                Some(deadline) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return JobOutcome::TimedOut;
                    }
                    (deadline - now).min(MAX_WAIT_SLICE)
                }
                // Unrepresentable deadline: keep waiting in bounded slices.
                None => MAX_WAIT_SLICE,
            };
            let (guard, _) = self
                .shared
                .done
                .wait_timeout(outcome, slice)
                .unwrap_or_else(PoisonError::into_inner);
            outcome = guard;
        }
    }
}

/// One owner for a stateful engine, executing tasks in order on one worker.
pub struct SingleOwner<T> {
    commands: Option<SyncSender<Command<T>>>,
    worker: Option<JoinHandle<()>>,
    detached: bool,
    stop: CancelToken,
    worker_id: Arc<OnceLock<ThreadId>>,
    exit: Mutex<Receiver<()>>,
    status: Arc<Mutex<OwnerStatus>>,
}

impl<T: Send + 'static> SingleOwner<T> {
    /// Starts the worker. `queue_capacity` bounds how many tasks may wait
    /// behind the one currently running and must be at least one.
    pub fn start(owned: T, queue_capacity: usize) -> std::io::Result<Self> {
        if queue_capacity == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "engine command queue capacity must be at least one",
            ));
        }
        let (commands, receiver) = mpsc::sync_channel::<Command<T>>(queue_capacity);
        let (exit_tx, exit_rx) = mpsc::channel::<()>();
        let stop = CancelToken::default();
        let worker_id = Arc::new(OnceLock::new());
        let worker_id_set = Arc::clone(&worker_id);
        let status = Arc::new(Mutex::new(OwnerStatus::default()));
        let worker_status = Arc::clone(&status);
        let worker = thread::Builder::new()
            .name(WORKER_NAME.into())
            .spawn(move || {
                let mut owned = owned;
                let _ = worker_id_set.set(thread::current().id());
                run(&mut owned, receiver, &worker_status);
                let _ = exit_tx.send(());
            })?;
        Ok(Self {
            commands: Some(commands),
            worker: Some(worker),
            detached: false,
            stop,
            worker_id,
            exit: Mutex::new(exit_rx),
            status,
        })
    }

    /// Queues one task without blocking and returns its handle.
    ///
    /// The task runs on the worker in submission order and receives a
    /// [`CancelToken`] that reflects both per-job cancellation and owner
    /// shutdown.
    pub fn submit<R, F>(&self, operation: F) -> Result<Job<R>, SubmitError>
    where
        R: Send + 'static,
        F: FnOnce(&mut T, &CancelToken) -> R + Send + 'static,
    {
        if self.worker_id.get() == Some(&thread::current().id()) {
            return Err(SubmitError::Reentrant);
        }
        let commands = self.commands.as_ref().ok_or(SubmitError::Stopped)?;
        let shared = Arc::new(JobShared {
            cancel: CancelToken::child_of(&self.stop),
            outcome: Mutex::new(None),
            done: Condvar::new(),
        });
        let task_shared = Arc::clone(&shared);
        let status = Arc::clone(&self.status);
        let task: Command<T> = Box::new(move |owned: &mut T| {
            if task_shared.cancel.is_cancelled() {
                record_cancelled(&status);
                task_shared.finish(JobOutcome::Cancelled);
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(|| operation(owned, &task_shared.cancel)));
            match result {
                Ok(value) => {
                    record_completed(&status);
                    task_shared.finish(JobOutcome::Completed(value));
                }
                Err(payload) => {
                    let message = panic_message(payload);
                    record_panic(&status, message.clone());
                    task_shared.finish(JobOutcome::Panicked(message));
                }
            }
        });
        match commands.try_send(task) {
            Ok(()) => Ok(Job { shared }),
            Err(TrySendError::Full(_)) => Err(SubmitError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(SubmitError::Stopped),
        }
    }

    /// Submits one task and waits up to `timeout` for its outcome.
    pub fn execute<R, F>(
        &self,
        timeout: Duration,
        operation: F,
    ) -> Result<JobOutcome<R>, SubmitError>
    where
        R: Send + 'static,
        F: FnOnce(&mut T, &CancelToken) -> R + Send + 'static,
    {
        Ok(self.submit(operation)?.wait(timeout))
    }

    /// Snapshot of completion counters and the last contained panic.
    pub fn status(&self) -> OwnerStatus {
        lock(&self.status).clone()
    }

    /// Cancels queued jobs, signals the running job to wind down, and waits up
    /// to `timeout` for the worker to exit.
    ///
    /// Queued jobs resolve to [`JobOutcome::Cancelled`]. A running job is only
    /// asked to stop through its [`CancelToken`]; if it cannot be interrupted
    /// (for example inside a native call) the worker is detached and
    /// [`ShutdownOutcome::Detached`] is returned. Repeated calls continue to
    /// report `Detached` while that worker may still be running.
    pub fn shutdown(&mut self, timeout: Duration) -> ShutdownOutcome {
        self.stop.cancel();
        self.commands.take();
        let Some(worker) = self.worker.take() else {
            return if self.detached {
                ShutdownOutcome::Detached
            } else {
                ShutdownOutcome::Stopped
            };
        };
        let exited = matches!(
            lock(&self.exit).recv_timeout(timeout),
            Ok(()) | Err(RecvTimeoutError::Disconnected)
        );
        if exited {
            let _ = worker.join();
            ShutdownOutcome::Stopped
        } else {
            // Rust cannot kill a thread: detach and let the native task finish
            // (or leak) on its own.
            drop(worker);
            self.detached = true;
            ShutdownOutcome::Detached
        }
    }
}

impl<T> Drop for SingleOwner<T> {
    fn drop(&mut self) {
        self.stop.cancel();
        self.commands.take();
        if let Some(worker) = self.worker.take() {
            let exited = matches!(
                lock(&self.exit).try_recv(),
                Ok(()) | Err(TryRecvError::Disconnected)
            );
            // Never block in drop, and never join the current thread: detach
            // unless the worker already exited on its own.
            if exited {
                let _ = worker.join();
            }
        }
    }
}

fn run<T>(owned: &mut T, commands: Receiver<Command<T>>, status: &Mutex<OwnerStatus>) {
    while let Ok(command) = commands.recv() {
        // Backstop: a panic escaping a task wrapper is contained so the worker
        // and every queued job survive. The wrapper normally catches and
        // reports task panics before this point.
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| command(owned))) {
            record_panic(status, panic_message(payload));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "task panicked with a non-string payload".to_owned()
    }
}

fn record_completed(status: &Mutex<OwnerStatus>) {
    lock(status).completed += 1;
}

fn record_cancelled(status: &Mutex<OwnerStatus>) {
    lock(status).cancelled += 1;
}

fn record_panic(status: &Mutex<OwnerStatus>, message: String) {
    let mut status = lock(status);
    status.panicked += 1;
    status.last_panic = Some(message);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn recv<T>(receiver: &Receiver<T>) -> T {
        receiver.recv_timeout(Duration::from_secs(1)).unwrap()
    }

    #[test]
    fn tasks_run_in_order_on_one_owned_instance() {
        let owner = SingleOwner::start(String::new(), 1).unwrap();
        let first = owner.execute(Duration::from_secs(1), |text, _| {
            text.push_str("one");
            text.clone()
        });
        let second = owner.execute(Duration::from_secs(1), |text, _| {
            text.push_str("two");
            text.clone()
        });
        assert_eq!(first, Ok(JobOutcome::Completed("one".into())));
        assert_eq!(second, Ok(JobOutcome::Completed("onetwo".into())));
    }

    #[test]
    fn worker_reentry_fails_fast_instead_of_deadlocking() {
        let owner = Arc::new(SingleOwner::start(0_u32, 2).unwrap());
        let inner = Arc::clone(&owner);
        let outcome = owner.execute(Duration::from_secs(1), move |value, _| {
            let attempt = inner.submit(|_, _| 1_u32);
            (*value, attempt)
        });
        assert!(matches!(
            outcome,
            Ok(JobOutcome::Completed((0, Err(SubmitError::Reentrant))))
        ));
        // A rejected reentrant submission leaves the owner fully usable.
        let after = owner.execute(Duration::from_secs(1), |value, _| *value + 1);
        assert_eq!(after, Ok(JobOutcome::Completed(1)));
    }

    #[test]
    fn panics_are_contained_and_reported() {
        let owner = SingleOwner::start(0_u32, 1).unwrap();
        let outcome = owner.execute(Duration::from_secs(1), |_, _| -> u32 {
            panic!("engine exploded");
        });
        assert_eq!(outcome, Ok(JobOutcome::Panicked("engine exploded".into())));
        // The worker survived the panic and keeps serving tasks.
        let next = owner.execute(Duration::from_secs(1), |value, _| *value + 1);
        assert_eq!(next, Ok(JobOutcome::Completed(1)));
        let status = owner.status();
        assert_eq!(status.panicked, 1);
        assert_eq!(status.last_panic.as_deref(), Some("engine exploded"));
        assert_eq!(status.completed, 1);
    }

    #[test]
    fn queued_job_cancelled_before_it_runs() {
        let owner = SingleOwner::start((), 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = owner
            .submit(move |_, _| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        recv(&started_rx);
        let ran = Arc::new(AtomicBool::new(false));
        let ran_task = Arc::clone(&ran);
        let job = owner
            .submit(move |_, _| ran_task.store(true, Ordering::SeqCst))
            .unwrap();
        job.cancel();
        release_tx.send(()).unwrap();
        assert_eq!(
            blocker.wait(Duration::from_secs(1)),
            JobOutcome::Completed(())
        );
        assert_eq!(job.wait(Duration::from_secs(1)), JobOutcome::Cancelled);
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(owner.status().cancelled, 1);
    }

    #[test]
    fn running_job_observes_cooperative_cancellation() {
        let owner = SingleOwner::start((), 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let job = owner
            .submit(move |_, cancel| {
                started_tx.send(()).unwrap();
                let mut steps = 0_u64;
                while !cancel.is_cancelled() {
                    steps += 1;
                    thread::yield_now();
                }
                steps
            })
            .unwrap();
        recv(&started_rx);
        job.cancel();
        assert!(matches!(
            job.wait(Duration::from_secs(5)),
            JobOutcome::Completed(_)
        ));
    }

    #[test]
    fn queue_saturation_is_reported_not_queued() {
        let owner = SingleOwner::start((), 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = owner
            .submit(move |_, _| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        recv(&started_rx);
        let queued = owner.submit(|_, _| 1_u32).unwrap();
        let rejected = owner.submit(|_, _| 2_u32);
        assert!(matches!(rejected, Err(SubmitError::QueueFull)));
        release_tx.send(()).unwrap();
        assert_eq!(
            blocker.wait(Duration::from_secs(1)),
            JobOutcome::Completed(())
        );
        assert_eq!(
            queued.wait(Duration::from_secs(1)),
            JobOutcome::Completed(1)
        );
    }

    #[test]
    fn wait_times_out_while_job_keeps_running() {
        let mut owner = SingleOwner::start((), 1).unwrap();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let job = owner
            .submit(move |_, _| {
                release_rx.recv().unwrap();
                7_u32
            })
            .unwrap();
        assert!(!job.is_finished());
        assert_eq!(job.wait(Duration::from_millis(50)), JobOutcome::TimedOut);
        release_tx.send(()).unwrap();
        assert_eq!(
            owner.shutdown(Duration::from_secs(1)),
            ShutdownOutcome::Stopped
        );
    }

    #[test]
    fn shutdown_cancels_queued_jobs() {
        let mut owner = SingleOwner::start((), 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = owner
            .submit(move |_, _| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            })
            .unwrap();
        recv(&started_rx);
        let queued = owner.submit(|_, _| 1_u32).unwrap();
        let (outcome_tx, outcome_rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                outcome_tx
                    .send(owner.shutdown(Duration::from_secs(5)))
                    .unwrap()
            });
            // Shutdown cancels the stop token first, which the queued job's
            // linked token observes before the blocker is released.
            while !queued.is_cancelled() {
                thread::yield_now();
            }
            release_tx.send(()).unwrap();
        });
        assert_eq!(recv(&outcome_rx), ShutdownOutcome::Stopped);
        // The running task finished normally; the queued one never ran.
        assert_eq!(
            blocker.wait(Duration::from_secs(1)),
            JobOutcome::Completed(())
        );
        assert_eq!(queued.wait(Duration::from_secs(1)), JobOutcome::Cancelled);
    }

    #[test]
    fn shutdown_detaches_a_task_that_cannot_be_stopped() {
        let mut owner = SingleOwner::start((), 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let job = owner
            .submit(move |_, _| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                42_u32
            })
            .unwrap();
        recv(&started_rx);
        // The task is stuck in a call that cannot be interrupted, so shutdown
        // must give up instead of joining forever.
        assert_eq!(
            owner.shutdown(Duration::from_millis(100)),
            ShutdownOutcome::Detached
        );
        assert_eq!(
            owner.shutdown(Duration::from_millis(100)),
            ShutdownOutcome::Detached
        );
        // The detached task still completes once the native call returns.
        release_tx.send(()).unwrap();
        assert_eq!(job.wait(Duration::from_secs(1)), JobOutcome::Completed(42));
    }

    #[test]
    fn submit_after_shutdown_reports_stopped() {
        let mut owner = SingleOwner::start((), 1).unwrap();
        assert_eq!(
            owner.shutdown(Duration::from_secs(1)),
            ShutdownOutcome::Stopped
        );
        assert!(matches!(owner.submit(|_, _| ()), Err(SubmitError::Stopped)));
        assert_eq!(
            owner.shutdown(Duration::from_secs(1)),
            ShutdownOutcome::Stopped
        );
        assert!(SingleOwner::start((), 0).is_err());
    }
}
