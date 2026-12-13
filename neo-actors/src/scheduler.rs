use super::actor_ref::ActorRef;
use std::any::Any;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::task;
use tokio::time;
use tokio_util::sync::{CancellationToken, DropGuard};

/// Delivers delayed and recurring messages to actors on the runtime.
#[derive(Debug, Clone)]
pub struct Scheduler {
    runtime: Handle,
}

impl Scheduler {
    pub(crate) fn new(runtime: Handle) -> Self {
        Self { runtime }
    }

    /// Sends `message` to `target` once after `delay`.
    pub fn schedule_tell_once<M>(
        &self,
        delay: Duration,
        target: ActorRef,
        message: M,
        sender: Option<ActorRef>,
    ) -> ScheduleHandle
    where
        M: Any + Send + 'static,
    {
        let token = CancellationToken::new();
        let cancel = token.clone();

        self.runtime.spawn(async move {
            if delay.is_zero() {
                if !cancel.is_cancelled() {
                    let _ = target.tell_from(message, sender);
                }
                return;
            }

            tokio::select! {
                () = time::sleep(delay) => {
                    if !cancel.is_cancelled() {
                        let _ = target.tell_from(message, sender);
                    }
                }
                () = cancel.cancelled() => {}
            }
        });

        ScheduleHandle::new(token)
    }

    /// Sends `message` to `target` repeatedly every `interval`, starting
    /// after `initial_delay`.
    pub fn schedule_tell_repeatedly<M>(
        &self,
        initial_delay: Duration,
        interval: Duration,
        target: ActorRef,
        message: M,
        sender: Option<ActorRef>,
    ) -> ScheduleHandle
    where
        M: Clone + Any + Send + 'static,
    {
        let token = CancellationToken::new();
        let cancel = token.clone();

        self.runtime.spawn(async move {
            if !initial_delay.is_zero() {
                tokio::select! {
                    () = time::sleep(initial_delay) => {},
                    () = cancel.cancelled() => return,
                }
            }

            if cancel.is_cancelled() {
                return;
            }

            loop {
                if cancel.is_cancelled() {
                    break;
                }

                let _ = target.tell_from(message.clone(), sender.clone());

                if interval.is_zero() {
                    task::yield_now().await;
                    continue;
                }

                tokio::select! {
                    () = time::sleep(interval) => {},
                    () = cancel.cancelled() => break,
                }
            }
        });

        ScheduleHandle::new(token)
    }
}

/// Compatibility alias for scheduled message handles.
pub type Cancelable = ScheduleHandle;

#[must_use = "scheduled messages are cancelled when the handle is dropped"]
/// Cancels a scheduled send on `cancel` or when any handle drops.
#[derive(Debug)]
pub struct ScheduleHandle {
    token: CancellationToken,
    _drop_guard: DropGuard,
}

impl ScheduleHandle {
    fn new(token: CancellationToken) -> Self {
        let drop_guard = token.clone().drop_guard();
        Self {
            token,
            _drop_guard: drop_guard,
        }
    }

    /// Cancels the scheduled send; pending deliveries are skipped.
    pub fn cancel(&self) {
        self.token.cancel();
    }

    /// Returns true once the schedule has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }
}

impl Clone for ScheduleHandle {
    fn clone(&self) -> Self {
        Self::new(self.token.clone())
    }
}
