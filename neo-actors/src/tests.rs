#![allow(dead_code, unused_imports)]
use super::mailbox::DefaultMailbox;
use super::*;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::oneshot;
use tokio::time::{Duration, sleep, timeout};

#[derive(Default)]
struct CounterActor {
    count: u32,
}

enum CounterMsg {
    Add(u32),
    Get(oneshot::Sender<u32>),
    Fail,
}

#[async_trait]
impl Actor for CounterActor {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        _ctx: &mut ActorContext,
    ) -> ActorResult {
        match message.downcast::<CounterMsg>() {
            Ok(msg) => match *msg {
                CounterMsg::Add(value) => {
                    self.count += value;
                    Ok(())
                }
                CounterMsg::Get(sender) => {
                    let _ = sender.send(self.count);
                    Ok(())
                }
                CounterMsg::Fail => Err(ActorRuntimeError::actor("boom")),
            },
            Err(_) => Err(ActorRuntimeError::actor("unexpected message")),
        }
    }

    async fn on_failure(
        &mut self,
        _ctx: &mut ActorContext,
        _error: &ActorRuntimeError,
    ) -> SupervisorDirective {
        SupervisorDirective::Restart
    }
}

async fn counter_setup(system_name: &str) -> ActorRuntimeResult<(ActorSystem, ActorRef)> {
    let system = ActorSystem::new(system_name.to_string())?;
    let counter = system.actor_of(Props::new(CounterActor::default), "counter")?;
    Ok((system, counter))
}

#[derive(Default)]
struct WatcherActor {
    notify: Option<oneshot::Sender<ActorRef>>,
}

struct WatchCommand {
    actor: ActorRef,
    notify: oneshot::Sender<ActorRef>,
}

#[async_trait]
impl Actor for WatcherActor {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        ctx: &mut ActorContext,
    ) -> ActorResult {
        match message.downcast::<WatchCommand>() {
            Ok(cmd) => {
                let WatchCommand { actor, notify } = *cmd;
                ctx.watch(&actor)?;
                self.notify = Some(notify);
                Ok(())
            }
            Err(message) => match message.downcast::<Terminated>() {
                Ok(terminated) => {
                    let terminated = *terminated;
                    if let Some(sender) = self.notify.take() {
                        let _ = sender.send(terminated.actor);
                    }
                    Ok(())
                }
                Err(_) => Err(ActorRuntimeError::actor("unexpected message")),
            },
        }
    }
}

#[derive(Clone)]
struct TestEvent(pub u32);

#[derive(Default)]
struct EventProbe {
    notify: Option<oneshot::Sender<u32>>,
}

#[async_trait]
impl Actor for EventProbe {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        _ctx: &mut ActorContext,
    ) -> ActorResult {
        if let Ok(event) = message.downcast::<TestEvent>() {
            let TestEvent(value) = *event;
            if let Some(sender) = self.notify.take() {
                let _ = sender.send(value);
            }
            Ok(())
        } else {
            Err(ActorRuntimeError::actor("unexpected message"))
        }
    }
}

struct StopProbe {
    stopped: Option<oneshot::Sender<()>>,
}

#[async_trait]
impl Actor for StopProbe {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        _ctx: &mut ActorContext,
    ) -> ActorResult {
        drop(message);
        Ok(())
    }

    async fn post_stop(&mut self, _ctx: &mut ActorContext) -> ActorResult {
        if let Some(stopped) = self.stopped.take() {
            let _ = stopped.send(());
        }
        Ok(())
    }
}

struct GatedActor {
    started: Option<oneshot::Sender<()>>,
    release: Arc<tokio::sync::Notify>,
    processed: Arc<AtomicUsize>,
}

#[async_trait]
impl Actor for GatedActor {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        _ctx: &mut ActorContext,
    ) -> ActorResult {
        drop(message);
        self.processed.fetch_add(1, Ordering::SeqCst);
        if let Some(started) = self.started.take() {
            let _ = started.send(());
            self.release.notified().await;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Tick;

struct TickActor {
    counter: Arc<AtomicUsize>,
}

#[async_trait]
impl Actor for TickActor {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        _ctx: &mut ActorContext,
    ) -> ActorResult {
        if message.downcast::<Tick>().is_ok() {
            self.counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        } else {
            Err(ActorRuntimeError::actor("unexpected message"))
        }
    }
}

mod part_1;
mod part_2;
