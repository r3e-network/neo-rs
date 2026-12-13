#![allow(dead_code, unused_imports)]

use super::super::mailbox::DefaultMailbox;
use super::super::*;
use super::*;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::oneshot;
use tokio::time::{Duration, sleep, timeout};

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

#[tokio::test]
async fn shutdown_does_not_drop_stop_when_mailbox_is_full() -> ActorRuntimeResult<()> {
    use super::super::actor_system::MAILBOX_CAPACITY;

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

#[tokio::test]
async fn stop_and_shutdown_succeed_with_saturated_user_mailbox_and_unsubscribe_event_stream()
-> ActorRuntimeResult<()> {
    struct SimpleStopActor;
    #[async_trait]
    impl Actor for SimpleStopActor {
        async fn pre_start(&mut self, ctx: &mut ActorContext) -> ActorResult {
            ctx.system
                .event_stream()
                .subscribe::<u32>(ctx.self_ref.clone());
            Ok(())
        }

        async fn handle(
            &mut self,
            _message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            Ok(())
        }
    }

    let system = ActorSystem::new("actor-runtime-saturated-shutdown")?;
    let actor = system.actor_of(Props::new(|| SimpleStopActor), "saturated")?;
    // Allow pre_start to subscribe to the event stream.
    sleep(Duration::from_millis(20)).await;
    assert_eq!(system.event_stream().subscriber_count::<u32>(), 1);

    // Flood user mailbox to capacity so any send_system over the user channel would fail/block.
    while actor.tell(1u32).is_ok() {}

    // Priority system Stop must still succeed and unsubscribe from EventStream.
    actor.stop()?;
    timeout(Duration::from_secs(2), async {
        while system.event_stream().subscriber_count::<u32>() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stopped actor should unsubscribe from EventStream despite full user mailbox");

    let second = system.actor_of(Props::new(|| SimpleStopActor), "saturated-shutdown")?;
    while second.tell(2u32).is_ok() {}
    timeout(Duration::from_secs(2), system.shutdown())
        .await
        .expect("system shutdown should complete promptly")?;
    Ok(())
}
