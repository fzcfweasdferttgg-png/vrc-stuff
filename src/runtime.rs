//! One owner for a stateful engine, with Hex's bounded command admission.

use std::fmt;
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};

type Task<T> = Box<dyn FnOnce(&mut T) + Send + 'static>;

pub struct SingleOwner<T> {
    commands: Option<SyncSender<Task<T>>>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmitError {
    QueueFull,
    Stopped,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QueueFull => write!(formatter, "engine command queue is full"),
            Self::Stopped => write!(formatter, "engine owner has stopped"),
        }
    }
}

impl std::error::Error for SubmitError {}

impl<T: Send + 'static> SingleOwner<T> {
    pub fn start(mut owned: T) -> std::io::Result<Self> {
        let (commands, receiver) = mpsc::sync_channel::<Task<T>>(1);
        let worker = thread::Builder::new()
            .name("hex-vrc-engine".into())
            .spawn(move || run(&mut owned, receiver))?;
        Ok(Self {
            commands: Some(commands),
            worker: Some(worker),
        })
    }

    pub fn execute<R, F>(&self, operation: F) -> Result<R, SubmitError>
    where
        R: Send + 'static,
        F: FnOnce(&mut T) -> R + Send + 'static,
    {
        let (response, result) = mpsc::sync_channel(1);
        let task = Box::new(move |owned: &mut T| {
            let _ = response.send(operation(owned));
        });
        let commands = self.commands.as_ref().ok_or(SubmitError::Stopped)?;
        match commands.try_send(task) {
            Ok(()) => result.recv().map_err(|_| SubmitError::Stopped),
            Err(TrySendError::Full(_)) => Err(SubmitError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(SubmitError::Stopped),
        }
    }

    pub fn shutdown(&mut self) {
        self.commands.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl<T> Drop for SingleOwner<T> {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run<T>(owned: &mut T, commands: Receiver<Task<T>>) {
    while let Ok(task) = commands.recv() {
        task(owned);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::time::Duration;

    #[test]
    fn all_work_mutates_one_owned_instance() {
        let owner = SingleOwner::start(String::new()).unwrap();
        let first = owner.execute(|text| {
            text.push_str("one");
            text.clone()
        });
        let second = owner.execute(|text| {
            text.push_str("two");
            text.clone()
        });
        assert_eq!(first, Ok("one".into()));
        assert_eq!(second, Ok("onetwo".into()));
    }

    #[test]
    fn the_command_queue_is_bounded() {
        let mut owner = SingleOwner::start(()).unwrap();
        let (started, started_result) = mpsc::channel();
        let (release, release_result) = mpsc::channel();
        owner
            .commands
            .as_ref()
            .unwrap()
            .try_send(Box::new(move |_| {
                started.send(()).unwrap();
                release_result.recv().unwrap();
            }))
            .unwrap();
        started_result.recv_timeout(Duration::from_secs(1)).unwrap();
        owner
            .commands
            .as_ref()
            .unwrap()
            .try_send(Box::new(|_| {}))
            .unwrap();
        assert!(matches!(
            owner.commands.as_ref().unwrap().try_send(Box::new(|_| {})),
            Err(TrySendError::Full(_))
        ));
        release.send(()).unwrap();
        owner.shutdown();
    }
}
