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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_on_send_catches_panic_on_multi_thread_runtime() {
    let result = block_on_send(async {
        panic!("boom inside block_on_send");
        #[allow(unreachable_code)]
        ()
    });
    assert!(matches!(result, Err(BlockOnError::Panicked)));
}

#[tokio::test]
async fn actor_of_prunes_closed_children_before_adding_new_child() -> ActorRuntimeResult<()> {
    struct ChildActor;
    #[async_trait]
    impl Actor for ChildActor {
        async fn handle(
            &mut self,
            _message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            Ok(())
        }
    }

    enum ParentCommand {
        SpawnChild(String, tokio::sync::oneshot::Sender<ActorRef>),
        QueryChildrenCount(tokio::sync::oneshot::Sender<usize>),
    }

    struct ParentActor;
    #[async_trait]
    impl Actor for ParentActor {
        async fn handle(
            &mut self,
            message: Box<dyn Any + Send>,
            ctx: &mut ActorContext,
        ) -> ActorResult {
            if let Some(cmd) = message.downcast_ref::<ParentCommand>() {
                // Use downcast::<ParentCommand>() for owned extraction below.
                let _ = cmd;
            }
            if let Ok(cmd) = message.downcast::<ParentCommand>() {
                match *cmd {
                    ParentCommand::SpawnChild(name, tx) => {
                        let child = ctx.actor_of(Props::new(|| ChildActor), name)?;
                        let _ = tx.send(child);
                    }
                    ParentCommand::QueryChildrenCount(tx) => {
                        let _ = tx.send(ctx.children().len());
                    }
                }
            }
            Ok(())
        }
    }

    let system = ActorSystem::new("actor-prune-closed-children")?;
    let parent = system.actor_of(Props::new(|| ParentActor), "parent")?;

    let (tx1, rx1) = tokio::sync::oneshot::channel();
    parent.tell(ParentCommand::SpawnChild("child-1".to_string(), tx1))?;
    let child1 = timeout(Duration::from_secs(2), rx1)
        .await
        .expect("spawn child1 timeout")
        .expect("spawn child1");
    child1.stop()?;

    timeout(Duration::from_secs(2), async {
        while !child1.is_closed() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("child1 mailbox closes after stop");

    let (tx2, rx2) = tokio::sync::oneshot::channel();
    parent.tell(ParentCommand::SpawnChild("child-2".to_string(), tx2))?;
    let _child2 = timeout(Duration::from_secs(2), rx2)
        .await
        .expect("spawn child2 timeout")
        .expect("spawn child2");

    let (count_tx, count_rx) = tokio::sync::oneshot::channel();
    parent.tell(ParentCommand::QueryChildrenCount(count_tx))?;
    let count = timeout(Duration::from_secs(2), count_rx)
        .await
        .expect("children count timeout")
        .expect("children count");
    assert_eq!(count, 1, "stopped child should be pruned on next actor_of");

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn watch_sent_during_post_stop_still_receives_terminated() -> ActorRuntimeResult<()> {
    struct DelayedPostStopActor {
        entered_post_stop: Option<tokio::sync::oneshot::Sender<()>>,
        release_post_stop: Option<tokio::sync::oneshot::Receiver<()>>,
    }

    #[async_trait]
    impl Actor for DelayedPostStopActor {
        async fn handle(
            &mut self,
            _message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            Ok(())
        }

        async fn post_stop(&mut self, _ctx: &mut ActorContext) -> ActorResult {
            if let Some(tx) = self.entered_post_stop.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.release_post_stop.take() {
                let _ = rx.await;
            }
            Ok(())
        }
    }

    struct WatcherActor {
        terminated: Option<tokio::sync::oneshot::Sender<ActorPath>>,
    }

    #[async_trait]
    impl Actor for WatcherActor {
        async fn handle(
            &mut self,
            message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            if let Ok(term) = message.downcast::<Terminated>()
                && let Some(tx) = self.terminated.take()
            {
                let _ = tx.send(term.actor.path().clone());
            }
            Ok(())
        }
    }

    let system = ActorSystem::new("actor-watch-post-stop-race")?;
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (term_tx, term_rx) = tokio::sync::oneshot::channel();

    let entered_holder = Arc::new(Mutex::new(Some(entered_tx)));
    let release_holder = Arc::new(Mutex::new(Some(release_rx)));
    let target = system.actor_of(
        Props::new(move || DelayedPostStopActor {
            entered_post_stop: entered_holder.lock().take(),
            release_post_stop: release_holder.lock().take(),
        }),
        "target",
    )?;

    let term_holder = Arc::new(Mutex::new(Some(term_tx)));
    let watcher = system.actor_of(
        Props::new(move || WatcherActor {
            terminated: term_holder.lock().take(),
        }),
        "watcher",
    )?;

    target.stop()?;
    timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("entered post_stop timeout")
        .expect("entered post_stop");

    // Register Watch while target is inside post_stop, then let cleanup finish.
    target.watch(watcher)?;
    let _ = release_tx.send(());

    let terminated_path = timeout(Duration::from_secs(2), term_rx)
        .await
        .expect("terminated timeout")
        .expect("terminated delivered");
    assert_eq!(terminated_path, target.path());

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn panicking_factory_leaves_no_stale_registry_entry() -> ActorRuntimeResult<()> {
    let system = ActorSystem::new("actor-panicking-factory")?;

    let err = system
        .actor_of(
            Props::new(|| -> CounterActor { panic!("factory boom") }),
            "flaky",
        )
        .expect_err("panicking factory must return Err");
    assert!(
        err.to_string().contains("panicked"),
        "unexpected error: {err}"
    );

    let reused = system.actor_of(Props::new(CounterActor::default), "flaky")?;
    reused.tell(CounterMsg::Add(3))?;
    let value = reused
        .ask(
            |reply| Box::new(CounterMsg::Get(reply)),
            Duration::from_millis(500),
        )
        .await?;
    assert_eq!(value, 3);

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn panicking_handler_is_supervised_and_restarts() -> ActorRuntimeResult<()> {
    #[derive(Default)]
    struct RestartingPanicActor {
        count: u32,
    }

    enum Msg {
        Add(u32),
        Panic,
        Get(oneshot::Sender<u32>),
    }

    #[async_trait]
    impl Actor for RestartingPanicActor {
        async fn handle(
            &mut self,
            message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            match *message
                .downcast::<Msg>()
                .map_err(|_| ActorRuntimeError::actor("bad msg"))?
            {
                Msg::Add(v) => {
                    self.count += v;
                    Ok(())
                }
                Msg::Panic => panic!("handler boom"),
                Msg::Get(reply) => {
                    let _ = reply.send(self.count);
                    Ok(())
                }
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

    let system = ActorSystem::new("actor-panicking-handler-restart")?;
    let actor = system.actor_of(Props::new(RestartingPanicActor::default), "worker")?;

    actor.tell(Msg::Add(5))?;
    actor.tell(Msg::Panic)?;
    let value = actor
        .ask(|reply| Box::new(Msg::Get(reply)), Duration::from_secs(2))
        .await?;
    assert_eq!(value, 0);

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn panicking_handler_with_default_stop_notifies_watchers_and_frees_name()
-> ActorRuntimeResult<()> {
    struct PanicOnMsgActor;

    #[async_trait]
    impl Actor for PanicOnMsgActor {
        async fn handle(
            &mut self,
            _message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            panic!("stop boom");
        }
    }

    struct WatcherActor {
        terminated: Option<oneshot::Sender<ActorPath>>,
    }

    #[async_trait]
    impl Actor for WatcherActor {
        async fn handle(
            &mut self,
            message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            if let Ok(term) = message.downcast::<Terminated>()
                && let Some(tx) = self.terminated.take()
            {
                let _ = tx.send(term.actor.path().clone());
            }
            Ok(())
        }
    }

    let system = ActorSystem::new("actor-panicking-handler-stop")?;
    let target = system.actor_of(Props::new(|| PanicOnMsgActor), "doomed")?;

    let (term_tx, term_rx) = oneshot::channel();
    let term_holder = Arc::new(Mutex::new(Some(term_tx)));
    let watcher = system.actor_of(
        Props::new(move || WatcherActor {
            terminated: term_holder.lock().take(),
        }),
        "watcher",
    )?;
    target.watch(watcher)?;
    target.tell(1u32)?;

    let terminated_path = timeout(Duration::from_secs(2), term_rx)
        .await
        .expect("terminated timeout")
        .expect("terminated delivered");
    assert_eq!(terminated_path, target.path());

    let mut recreated = None;
    for _ in 0..80 {
        if let Ok(actor_ref) = system.actor_of(Props::new(CounterActor::default), "doomed") {
            recreated = Some(actor_ref);
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        recreated.is_some(),
        "actor name should be freed after panic cleanup"
    );

    system.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn restart_factory_panic_invokes_post_stop_only_once() -> ActorRuntimeResult<()> {
    struct RestartOnceActor {
        post_stops: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Actor for RestartOnceActor {
        async fn handle(
            &mut self,
            _message: Box<dyn Any + Send>,
            _ctx: &mut ActorContext,
        ) -> ActorResult {
            Err(ActorRuntimeError::actor("boom"))
        }

        async fn on_failure(
            &mut self,
            _ctx: &mut ActorContext,
            _error: &ActorRuntimeError,
        ) -> SupervisorDirective {
            SupervisorDirective::Restart
        }

        async fn post_stop(&mut self, _ctx: &mut ActorContext) -> ActorResult {
            self.post_stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let system = ActorSystem::new("actor-restart-panic-post-stop")?;
    let post_stops = Arc::new(AtomicUsize::new(0));
    let creations = Arc::new(AtomicUsize::new(0));
    let target = system.actor_of(
        Props::new({
            let post_stops = post_stops.clone();
            let creations = creations.clone();
            move || {
                if creations.fetch_add(1, Ordering::SeqCst) > 0 {
                    panic!("factory panic during restart");
                }
                RestartOnceActor {
                    post_stops: post_stops.clone(),
                }
            }
        }),
        "restart-panic",
    )?;

    target.tell(1u32)?;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(post_stops.load(Ordering::SeqCst), 1);

    system.shutdown().await?;
    Ok(())
}
