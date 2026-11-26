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

#[tokio::test]
async fn counter_tell_and_ask() -> ActorRuntimeResult<()> {
    let (system, counter) = counter_setup("actor-runtime-counter").await?;

    counter.tell(CounterMsg::Add(5))?;
    sleep(Duration::from_millis(10)).await;

    let value = counter
        .ask(
            |reply| Box::new(CounterMsg::Get(reply)),
            Duration::from_millis(200),
        )
        .await?;

    assert_eq!(value, 5);

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn counter_restart_on_failure() -> ActorRuntimeResult<()> {
    let (system, counter) = counter_setup("actor-runtime-restart").await?;

    counter.tell(CounterMsg::Add(10))?;
    sleep(Duration::from_millis(10)).await;

    counter.tell(CounterMsg::Fail)?;
    sleep(Duration::from_millis(10)).await;

    counter.tell(CounterMsg::Add(1))?;
    sleep(Duration::from_millis(10)).await;

    let value = counter
        .ask(
            |reply| Box::new(CounterMsg::Get(reply)),
            Duration::from_millis(200),
        )
        .await?;

    assert_eq!(value, 1);

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn actor_selection_returns_ref() -> ActorRuntimeResult<()> {
    let (system, counter) = counter_setup("actor-runtime-selection").await?;

    let selection_path = format!("/{}/user/counter", system.name());
    let selected = system
        .actor_selection(&selection_path)
        .expect("actor selection to succeed");

    assert_eq!(selected.path(), counter.path());

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn actor_of_rejects_duplicate_name() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-duplicate-name")?;

    let first = system.actor_of(Props::new(CounterActor::default), "counter")?;
    let err = system
        .actor_of(Props::new(CounterActor::default), "counter")
        .expect_err("duplicate actor name should fail");

    assert!(
        matches!(err, ActorRuntimeError::System(message) if message.contains(&first.path().to_string())
        )
    );

    system.shutdown().await?;
    Ok(())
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

#[tokio::test]
async fn watch_sends_terminated() -> ActorRuntimeResult<()> {
    let (system, counter) = counter_setup("actor-runtime-watch").await?;

    let (notify_tx, notify_rx) = oneshot::channel();
    let watcher = system.actor_of(Props::new(WatcherActor::default), "watcher")?;
    watcher.tell(WatchCommand {
        actor: counter.clone(),
        notify: notify_tx,
    })?;

    sleep(Duration::from_millis(25)).await;
    counter.stop()?;

    let terminated = timeout(Duration::from_millis(500), notify_rx)
        .await
        .map_err(|_| ActorRuntimeError::AskTimeout)?
        .map_err(|_| ActorRuntimeError::AskTimeout)?;

    assert_eq!(terminated.path(), counter.path());
    system.shutdown().await?;
    Ok(())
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

#[tokio::test]
async fn event_stream_publish_delivers_messages() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-event-stream")?;
    let (tx, rx) = oneshot::channel();
    let holder = Arc::new(Mutex::new(Some(tx)));
    let holder_clone = holder.clone();

    let probe = system.actor_of(
        Props::new(move || EventProbe {
            notify: holder_clone.lock().take(),
        }),
        "probe",
    )?;

    let event_stream = system.event_stream();
    event_stream.subscribe::<TestEvent>(probe.clone());

    event_stream.publish(TestEvent(42));

    let value = timeout(Duration::from_millis(200), rx)
        .await
        .map_err(|_| ActorRuntimeError::AskTimeout)?
        .map_err(|_| ActorRuntimeError::AskTimeout)?;

    assert_eq!(value, 42);

    event_stream.unsubscribe_all(&probe);
    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn subscriber_count_tracks_event_type_subscriptions() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-subscriber-count")?;
    let event_stream = system.event_stream();
    assert_eq!(event_stream.subscriber_count::<TestEvent>(), 0);

    let probe = system.actor_of(Props::new(EventProbe::default), "probe")?;
    event_stream.subscribe::<TestEvent>(probe.clone());
    assert_eq!(event_stream.subscriber_count::<TestEvent>(), 1);
    // Other event types stay unobserved.
    assert_eq!(event_stream.subscriber_count::<CounterMsg>(), 0);

    event_stream.unsubscribe::<TestEvent>(&probe);
    assert_eq!(event_stream.subscriber_count::<TestEvent>(), 0);

    system.shutdown().await?;
    Ok(())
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

#[tokio::test]
async fn shutdown_stops_and_waits_for_user_actors() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-shutdown-waits")?;
    let (stopped_tx, stopped_rx) = oneshot::channel();
    let stopped_holder = Arc::new(Mutex::new(Some(stopped_tx)));
    let actor_holder = stopped_holder.clone();

    let actor = system.actor_of(
        Props::new(move || StopProbe {
            stopped: actor_holder.lock().take(),
        }),
        "probe",
    )?;
    let actor_path = actor.path().to_string();

    system.shutdown().await?;
    timeout(Duration::from_millis(500), stopped_rx)
        .await
        .map_err(|_| ActorRuntimeError::AskTimeout)?
        .map_err(|_| ActorRuntimeError::AskTimeout)?;

    assert!(system.actor_selection(&actor_path).is_none());
    Ok(())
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

#[tokio::test]
async fn shutdown_does_not_drop_stop_when_mailbox_is_full() -> ActorRuntimeResult<()> {
    use super::actor_system::MAILBOX_CAPACITY;

    let system = ActorSystem::new("actor-runtime-shutdown-full-mailbox")?;
    let (started_tx, started_rx) = oneshot::channel();
    let started_holder = Arc::new(Mutex::new(Some(started_tx)));
    let actor_started = started_holder.clone();
    let release = Arc::new(tokio::sync::Notify::new());
    let actor_release = release.clone();
    let processed = Arc::new(AtomicUsize::new(0));
    let actor_processed = processed.clone();
    let actor = system.actor_of(
        Props::new(move || GatedActor {
            started: actor_started.lock().take(),
            release: actor_release.clone(),
            processed: actor_processed.clone(),
        }),
        "gated",
    )?;

    actor.tell_async(()).await?;
    timeout(Duration::from_millis(500), started_rx)
        .await
        .map_err(|_| ActorRuntimeError::AskTimeout)?
        .map_err(|_| ActorRuntimeError::AskTimeout)?;
    for _ in 0..MAILBOX_CAPACITY {
        actor.tell_async(()).await?;
    }

    let shutdown = tokio::spawn(async move { system.shutdown().await });
    tokio::task::yield_now().await;
    release.notify_waiters();
    timeout(Duration::from_secs(2), shutdown)
        .await
        .expect("shutdown should enqueue Stop as soon as mailbox capacity is available")
        .expect("shutdown task should not panic")?;
    assert_eq!(processed.load(Ordering::SeqCst), 1);
    Ok(())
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

#[tokio::test]
async fn scheduler_repeated_messages_can_be_cancelled() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-scheduler")?;
    let counter = Arc::new(AtomicUsize::new(0));
    let actor_counter = counter.clone();
    let ticker = system.actor_of(
        Props::new(move || TickActor {
            counter: actor_counter.clone(),
        }),
        "ticker",
    )?;

    let scheduler = system.scheduler();
    let handle = scheduler.schedule_tell_repeatedly(
        Duration::from_millis(5),
        Duration::from_millis(5),
        ticker.clone(),
        Tick,
        None,
    );

    sleep(Duration::from_millis(30)).await;
    handle.cancel();

    let value_after_cancel = counter.load(Ordering::SeqCst);
    assert!(
        value_after_cancel > 0,
        "retained schedule handle should allow repeated messages to fire"
    );
    sleep(Duration::from_millis(30)).await;
    assert_eq!(value_after_cancel, counter.load(Ordering::SeqCst));

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn scheduler_once_message_can_be_cancelled() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-scheduler-once-cancel")?;
    let counter = Arc::new(AtomicUsize::new(0));
    let actor_counter = counter.clone();
    let ticker = system.actor_of(
        Props::new(move || TickActor {
            counter: actor_counter.clone(),
        }),
        "ticker",
    )?;

    let scheduler = system.scheduler();
    let handle =
        scheduler.schedule_tell_once(Duration::from_millis(30), ticker.clone(), Tick, None);
    handle.cancel();

    sleep(Duration::from_millis(60)).await;
    assert_eq!(
        0,
        counter.load(Ordering::SeqCst),
        "cancelled one-shot schedules should not deliver their message"
    );

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn scheduler_repeated_messages_stop_when_handle_is_dropped() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-scheduler-drop")?;
    let counter = Arc::new(AtomicUsize::new(0));
    let actor_counter = counter.clone();
    let ticker = system.actor_of(
        Props::new(move || TickActor {
            counter: actor_counter.clone(),
        }),
        "ticker",
    )?;

    let scheduler = system.scheduler();
    let handle = scheduler.schedule_tell_repeatedly(
        Duration::from_millis(5),
        Duration::from_millis(5),
        ticker.clone(),
        Tick,
        None,
    );
    drop(handle);

    sleep(Duration::from_millis(30)).await;
    assert_eq!(
        0,
        counter.load(Ordering::SeqCst),
        "dropping the schedule handle should cancel repeated messages"
    );

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dropping_cloned_schedule_handle_cancels_repeated_messages() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-runtime-scheduler-drop-clone")?;
    let counter = Arc::new(AtomicUsize::new(0));
    let actor_counter = counter.clone();
    let ticker = system.actor_of(
        Props::new(move || TickActor {
            counter: actor_counter.clone(),
        }),
        "ticker",
    )?;

    let scheduler = system.scheduler();
    let handle = scheduler.schedule_tell_repeatedly(
        Duration::from_millis(50),
        Duration::from_millis(5),
        ticker.clone(),
        Tick,
        None,
    );
    let cloned = handle.clone();
    drop(cloned);

    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        0,
        counter.load(Ordering::SeqCst),
        "dropping any cloned schedule handle should cancel repeated messages"
    );

    system.shutdown().await?;
    Ok(())
}

#[test]
fn default_mailbox_prioritizes_system_messages() {
    let mut mailbox = DefaultMailbox::default();

    mailbox.enqueue(MailboxMessage::User(Envelope::new("first", None)));
    mailbox.enqueue(MailboxMessage::System(SystemMessage::Stop));
    mailbox.enqueue(MailboxMessage::User(Envelope::new("second", None)));

    assert!(matches!(
        mailbox.dequeue(),
        Some(MailboxMessage::System(SystemMessage::Stop))
    ));

    let first = mailbox.dequeue().expect("first user message");
    assert_eq!(
        first.as_user().and_then(|env| env.downcast_ref::<&str>()),
        Some(&"first")
    );

    let second = mailbox.dequeue().expect("second user message");
    assert_eq!(
        second.as_user().and_then(|env| env.downcast_ref::<&str>()),
        Some(&"second")
    );
    assert!(mailbox.is_empty());
}
