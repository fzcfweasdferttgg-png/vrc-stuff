//! One bounded owner for a stateful STT engine, adapted from
//! `hex-vrc/src/runtime.rs`.
//!
//! - Bounded non-blocking admission (`QueueFull` instead of growing latency).
//! - Bounded waiting on every job.
//! - Reentry from the owner's own worker fails fast instead of deadlocking.
//! - Panics are contained on the worker thread; the caller marks the engine
//!   poisoned so a half-mutated native session is never reused.
//! - Cooperative per-job and owner-shutdown cancellation.
//! - Bounded shutdown detaches an uninterruptible native call rather than
//!   blocking forever.

use std::any::Any;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

type Command<T> = Box<dyn FnOnce(&mut T) + Send + 'static>;

const MAX_WAIT_SLICE: Duration = Duration::from_secs(3600);
const WORKER_NAME: &str = "prototype-1-stt";

/// Cooperative cancellation flag for one job, linked to its owner's stop flag.
#[derive(Clone, Debug, Default)]
pub struct OwnerCancelToken {
    own: Arc<AtomicBool>,
    parent: Option<Arc<AtomicBool>>,
}

impl OwnerCancelToken {
    fn child_of(parent: &OwnerCancelToken) -> Self {
        Self {
            own: Arc::new(AtomicBool::new(false)),
            parent: Some(Arc::clone(&parent.own)),
        }
    }

    pub fn cancel(&self) {
        self.own.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.own.load(Ordering::Acquire)
            || self
                .parent
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitError {
    QueueFull,
    Stopped,
    Reentrant,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => write!(formatter, "STT engine command queue is full"),
            Self::Stopped => write!(formatter, "STT engine owner has stopped"),
            Self::Reentrant => write!(formatter, "STT engine owner cannot wait on itself"),
        }
    }
}

impl std::error::Error for SubmitError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JobOutcome<R> {
    Completed(R),
    Cancelled,
    Panicked(String),
    TimedOut,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownOutcome {
    Stopped,
    Detached,
}

pub struct Job<R> {
    shared: Arc<JobShared<R>>,
}

impl<R> fmt::Debug for Job<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Job")
            .field("finished", &self.is_finished())
            .field("cancelled", &self.is_cancelled())
            .finish()
    }
}

struct JobShared<R> {
    cancel: OwnerCancelToken,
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
    pub fn cancel(&self) {
        self.shared.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.cancel.is_cancelled()
    }

    pub fn is_finished(&self) -> bool {
        lock(&self.shared.outcome).is_some()
    }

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

pub struct SingleOwner<T> {
    commands: Option<SyncSender<Command<T>>>,
    worker: Option<JoinHandle<()>>,
    detached: bool,
    stop: OwnerCancelToken,
    worker_id: Arc<OnceLock<ThreadId>>,
    exit: Mutex<Receiver<()>>,
}

impl<T: Send + 'static> SingleOwner<T> {
    pub fn start(owned: T, queue_capacity: usize) -> std::io::Result<Self> {
        if queue_capacity == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "engine command queue capacity must be at least one",
            ));
        }
        let (commands, receiver) = mpsc::sync_channel::<Command<T>>(queue_capacity);
        let (exit_tx, exit_rx) = mpsc::channel::<()>();
        let stop = OwnerCancelToken::default();
        let worker_id = Arc::new(OnceLock::new());
        let worker_id_set = Arc::clone(&worker_id);
        let worker = thread::Builder::new()
            .name(WORKER_NAME.into())
            .spawn(move || {
                let mut owned = owned;
                let _ = worker_id_set.set(thread::current().id());
                run(&mut owned, &receiver);
                let _ = exit_tx.send(());
            })?;
        Ok(Self {
            commands: Some(commands),
            worker: Some(worker),
            detached: false,
            stop,
            worker_id,
            exit: Mutex::new(exit_rx),
        })
    }

    pub fn submit<R, F>(&self, operation: F) -> Result<Job<R>, SubmitError>
    where
        R: Send + 'static,
        F: FnOnce(&mut T, &OwnerCancelToken) -> R + Send + 'static,
    {
        if self.worker_id.get() == Some(&thread::current().id()) {
            return Err(SubmitError::Reentrant);
        }
        let commands = self.commands.as_ref().ok_or(SubmitError::Stopped)?;
        let shared = Arc::new(JobShared {
            cancel: OwnerCancelToken::child_of(&self.stop),
            outcome: Mutex::new(None),
            done: Condvar::new(),
        });
        let task_shared = Arc::clone(&shared);
        let task: Command<T> = Box::new(move |owned: &mut T| {
            if task_shared.cancel.is_cancelled() {
                task_shared.finish(JobOutcome::Cancelled);
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(|| operation(owned, &task_shared.cancel)));
            match result {
                Ok(value) => {
                    task_shared.finish(JobOutcome::Completed(value));
                }
                Err(payload) => {
                    let message = panic_message(payload.as_ref());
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
            if exited {
                let _ = worker.join();
            }
        }
    }
}

fn run<T>(owned: &mut T, commands: &Receiver<Command<T>>) {
    while let Ok(command) = commands.recv() {
        // Backstop: a panic escaping a task wrapper is contained so the worker
        // and every queued job survive.
        let _ = catch_unwind(AssertUnwindSafe(|| command(owned)));
    }
}

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "task panicked with a non-string payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    fn recv<T>(receiver: &Receiver<T>) -> T {
        receiver.recv_timeout(Duration::from_secs(2)).unwrap()
    }

    #[test]
    fn tasks_run_in_order_and_panics_are_contained() {
        let owner = SingleOwner::start(0_u32, 1).unwrap();
        assert_eq!(
            owner
                .submit(|value, _| {
                    *value += 1;
                    *value
                })
                .unwrap()
                .wait(Duration::from_secs(2)),
            JobOutcome::Completed(1)
        );
        let panicked = owner
            .submit(|_, _| -> u32 {
                panic!("engine exploded");
            })
            .unwrap()
            .wait(Duration::from_secs(2));
        assert_eq!(panicked, JobOutcome::Panicked("engine exploded".to_owned()));
        assert_eq!(
            owner
                .submit(|value, _| *value + 1)
                .unwrap()
                .wait(Duration::from_secs(2)),
            JobOutcome::Completed(2)
        );
    }

    #[test]
    fn reentry_fails_fast_without_deadlocking() {
        let owner = Arc::new(SingleOwner::start(0_u32, 1).unwrap());
        let inner = Arc::clone(&owner);
        let outcome = owner
            .submit(move |value, _| {
                let reentrant = inner.submit(|_, _| 1_u32);
                (*value, reentrant)
            })
            .unwrap()
            .wait(Duration::from_secs(2));
        match outcome {
            JobOutcome::Completed((0, Err(SubmitError::Reentrant))) => {}
            other => panic!("unexpected reentry outcome: {other:?}"),
        }
        assert_eq!(
            owner
                .submit(|value, _| *value + 1)
                .unwrap()
                .wait(Duration::from_secs(2)),
            JobOutcome::Completed(1)
        );
    }

    #[test]
    fn shutdown_cancels_queued_work() {
        let owner = SingleOwner::start(0_u32, 1).unwrap();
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
        let owner = Arc::new(Mutex::new(Some(owner)));
        let owner_in = Arc::clone(&owner);
        let shutdown = thread::spawn(move || {
            if let Some(mut owner) = lock(&owner_in).take() {
                owner.shutdown(Duration::from_secs(2))
            } else {
                ShutdownOutcome::Stopped
            }
        });
        while !queued.is_cancelled() {
            thread::yield_now();
        }
        release_tx.send(()).unwrap();
        assert_eq!(shutdown.join().unwrap(), ShutdownOutcome::Stopped);
        assert_eq!(
            blocker.wait(Duration::from_secs(2)),
            JobOutcome::Completed(())
        );
        assert_eq!(queued.wait(Duration::from_secs(2)), JobOutcome::Cancelled);
    }
}
