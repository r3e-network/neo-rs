use super::{
    actor::{Actor, SupervisorDirective},
    actor_ref::ActorRef,
    context::ActorContext,
    error::{ActorRuntimeError, ActorRuntimeResult},
    event_stream::{EventStream, EventStreamHandle},
    mailbox::DefaultMailbox,
    message::{MailboxMessage, SystemMessage, Terminated},
    props::Props,
    scheduler::Scheduler,
};
use async_trait::async_trait;
use dashmap::{DashMap, mapref::entry::Entry};
use futures::FutureExt;
use std::{
    any::Any,
    fmt,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

/// Hierarchical address of an actor: system name plus path segments.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ActorPath {
    system: String,
    segments: Vec<String>,
}

impl ActorPath {
    /// Builds a path from a system name and explicit segments.
    pub fn new(system: impl Into<String>, segments: Vec<String>) -> Self {
        Self {
            system: system.into(),
            segments,
        }
    }

    /// Builds a single-segment root path, e.g. `/user`.
    pub fn root(system: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            system: system.into(),
            segments: vec![name.into()],
        }
    }

    /// Returns a path for a child of this actor named `name`.
    pub fn child(&self, name: impl Into<String>) -> Self {
        let mut segments = self.segments.clone();
        segments.push(name.into());
        Self {
            system: self.system.clone(),
            segments,
        }
    }

    /// Returns the path segments below the system name.
    pub fn segments(&self) -> &[String] {
        &self.segments
    }

    /// Parses a `/system/seg/seg` path; returns `None` when malformed.
    pub fn parse(path: &str) -> Option<Self> {
        let mut parts = path.split('/').filter(|p| !p.is_empty());
        let system = parts.next()?.to_string();
        let segments: Vec<String> = parts.map(std::string::ToString::to_string).collect();
        if segments.is_empty() {
            return None;
        }
        Some(Self { system, segments })
    }
}

impl fmt::Display for ActorPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "/{}/{}", self.system, self.segments.join("/"))
    }
}

/// Internal mailbox command envelope carried over an actor's channel.
///
/// Declared `pub` (though not re-exported at the crate root) so that the public
/// [`ActorRef::new`](super::ActorRef::new) construction seam does not leak a
/// crate-private type into its signature. Downstream callers obtain values of
/// this type purely through inference (`mpsc::channel(..)`) and never name it.
pub enum MailboxCommand {
    Message(MailboxMessage),
}

impl fmt::Debug for MailboxCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(_) => f
                .debug_struct("MailboxCommand::Message")
                .finish_non_exhaustive(),
        }
    }
}

/// Default mailbox capacity for bounded channels.
pub(crate) const MAILBOX_CAPACITY: usize = 65536;
// A stop request does not interrupt the handler currently executing. Leave
// enough time for an expensive block or an in-flight state-root RPC to finish
// before declaring the actor system stuck; queued work is still rejected.
const ACTOR_SYSTEM_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct RegisteredActor {
    mailbox: mpsc::Sender<MailboxCommand>,
    system_mailbox: mpsc::UnboundedSender<SystemMessage>,
}

/// Internal actor-system state shared between an [`ActorSystem`], its handles
/// and every [`ActorRef`] it mints.
///
/// Declared `pub` (though not re-exported at the crate root) so that the public
/// [`ActorRef::new`](super::ActorRef::new) seam can take a `Weak<ActorSystemInner>`
/// without leaking a crate-private type. Callers build it via `Weak::new()`.
pub struct ActorSystemInner {
    pub name: String,
    registry: DashMap<String, RegisteredActor>,
    runtime: tokio::runtime::Handle,
    actor_tasks: TaskTracker,
    event_stream: Arc<EventStream>,
    shutting_down: AtomicBool,
    shutdown_token: CancellationToken,
}

impl fmt::Debug for ActorSystemInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActorSystemInner")
            .field("name", &self.name)
            .field("actors", &self.registry.len())
            .field("shutting_down", &self.shutting_down.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ActorSystemInner {
    fn new(name: String) -> ActorRuntimeResult<Arc<Self>> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| ActorRuntimeError::system("actor runtime requires a Tokio runtime"))?;

        Ok(Arc::new(Self {
            name,
            registry: DashMap::new(),
            runtime,
            actor_tasks: TaskTracker::new(),
            event_stream: EventStream::new(),
            shutting_down: AtomicBool::new(false),
            shutdown_token: CancellationToken::new(),
        }))
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn scheduler(&self) -> Scheduler {
        Scheduler::new(self.runtime.clone())
    }

    pub fn event_stream(&self) -> EventStreamHandle {
        EventStreamHandle::new(Arc::clone(&self.event_stream))
    }

    pub fn spawn_root(
        self: &Arc<Self>,
        props: Props,
        name: impl Into<String>,
    ) -> ActorRuntimeResult<ActorRef> {
        let path = ActorPath::root(self.name.clone(), name.into());
        self.spawn_actor(None, props, path)
    }

    pub fn spawn_child(
        self: &Arc<Self>,
        parent: ActorRef,
        props: Props,
        name: Option<String>,
    ) -> ActorRuntimeResult<ActorRef> {
        let child_name = name.unwrap_or_else(ActorRef::unique_child_name);
        let path = parent.path().child(child_name);
        self.spawn_actor(Some(parent), props, path)
    }

    /// Spawns an actor using the mailbox backend.
    fn spawn_actor(
        self: &Arc<Self>,
        parent: Option<ActorRef>,
        props: Props,
        path: ActorPath,
    ) -> ActorRuntimeResult<ActorRef> {
        let (tx, rx) = mpsc::channel(MAILBOX_CAPACITY);
        let (sys_tx, sys_rx) = mpsc::unbounded_channel();
        let key = path.to_string();
        let actor = std::panic::catch_unwind(AssertUnwindSafe(|| props.create()))
            .map_err(|_| ActorRuntimeError::system(format!("actor factory for {path} panicked")))?;

        match self.registry.entry(key) {
            Entry::Occupied(_) => {
                return Err(ActorRuntimeError::system(format!(
                    "Actor {path} already exists"
                )));
            }
            Entry::Vacant(entry) => {
                entry.insert(RegisteredActor {
                    mailbox: tx.clone(),
                    system_mailbox: sys_tx.clone(),
                });
            }
        }

        let system = Arc::clone(self);
        let actor_ref =
            ActorRef::with_system_channel(path.clone(), tx.clone(), sys_tx, Arc::downgrade(self));
        let mailbox = DefaultMailbox::default();
        let cell = ActorCell::new(
            system,
            actor,
            props,
            mailbox,
            rx,
            sys_rx,
            actor_ref.clone(),
            parent,
        );

        self.actor_tasks.spawn_on(
            async move {
                cell.run().await;
            },
            &self.runtime,
        );

        Ok(actor_ref)
    }

    async fn shutdown(&self) -> ActorRuntimeResult<()> {
        self.request_actor_stops().await;
        self.actor_tasks.close();
        tokio::time::timeout(ACTOR_SYSTEM_SHUTDOWN_TIMEOUT, self.actor_tasks.wait())
            .await
            .map_err(|_| {
                let mut remaining: Vec<String> = self
                    .registry
                    .iter()
                    .map(|entry| entry.key().clone())
                    .collect();
                remaining.sort();
                ActorRuntimeError::system(format!(
                    "actor system shutdown timed out; remaining actors: {}",
                    remaining.join(", ")
                ))
            })?;
        Ok(())
    }

    async fn request_actor_stops(&self) {
        // Signal immediate cooperative shutdown and deliver Stop over each
        // actor's dedicated system channel so full user mailboxes never block
        // or delay shutdown.
        self.shutting_down.store(true, Ordering::Release);
        self.shutdown_token.cancel();
        let system_mailboxes: Vec<_> = self
            .registry
            .iter()
            .map(|entry| entry.value().system_mailbox.clone())
            .collect();
        for sys_tx in system_mailboxes {
            let _ = sys_tx.send(SystemMessage::Stop);
        }
    }

    pub(crate) fn unregister(&self, path: &ActorPath) {
        self.registry.remove(&path.to_string());
    }

    pub fn resolve(self: &Arc<Self>, path: &ActorPath) -> Option<ActorRef> {
        let entry = self.registry.get(&path.to_string())?;
        Some(ActorRef::with_system_channel(
            path.clone(),
            entry.value().mailbox.clone(),
            entry.value().system_mailbox.clone(),
            Arc::downgrade(self),
        ))
    }
}

/// Public entry point for spawning and supervising actors.
#[derive(Debug)]
pub struct ActorSystem {
    inner: Arc<ActorSystemInner>,
    user_guardian: ActorRef,
}

impl ActorSystem {
    /// Creates a named system with its `/user` guardian actor.
    pub fn new(name: impl Into<String>) -> ActorRuntimeResult<Self> {
        let name = name.into();
        let inner = ActorSystemInner::new(name.clone())?;
        let guardian_props = Props::new(|| Guardian);
        let user_guardian = inner.clone().spawn_root(guardian_props, "user")?;

        Ok(Self {
            inner,
            user_guardian,
        })
    }

    /// Returns the system name.
    pub fn name(&self) -> &str {
        self.inner.name()
    }

    /// Spawns a top-level actor under the user guardian.
    pub fn actor_of(&self, props: Props, name: impl Into<String>) -> ActorRuntimeResult<ActorRef> {
        self.inner
            .clone()
            .spawn_child(self.user_guardian.clone(), props, Some(name.into()))
    }

    /// Resolves an actor by `/system/...` path, if it belongs to this system.
    pub fn actor_selection(&self, path: &str) -> Option<ActorRef> {
        let parsed = ActorPath::parse(path)?;
        if parsed.system != self.name() {
            return None;
        }
        self.inner.clone().resolve(&parsed)
    }

    /// Stops the given actor.
    pub fn stop(&self, actor: &ActorRef) -> ActorRuntimeResult<()> {
        actor.stop()
    }

    /// Returns the system's message scheduler.
    pub fn scheduler(&self) -> Scheduler {
        self.inner.scheduler()
    }

    /// Returns the system's typed event stream.
    pub fn event_stream(&self) -> EventStreamHandle {
        self.inner.event_stream()
    }

    /// Returns a clonable handle keeping the system alive.
    pub fn handle(&self) -> ActorSystemHandle {
        ActorSystemHandle::new(self.inner.clone())
    }

    /// Stops all actors and waits for their tasks to finish.
    pub async fn shutdown(&self) -> ActorRuntimeResult<()> {
        self.inner.shutdown().await
    }

    /// Returns a reference to the user guardian actor.
    pub fn guardian(&self) -> ActorRef {
        self.user_guardian.clone()
    }
}

struct ActorCell {
    system: Arc<ActorSystemInner>,
    actor: Box<dyn Actor>,
    props: Props,
    mailbox: DefaultMailbox,
    commands: mpsc::Receiver<MailboxCommand>,
    system_commands: mpsc::UnboundedReceiver<SystemMessage>,
    self_ref: ActorRef,
    parent: Option<ActorRef>,
    watchers: Vec<ActorRef>,
    post_stopped: bool,
}

impl ActorCell {
    #[expect(clippy::too_many_arguments)]
    fn new(
        system: Arc<ActorSystemInner>,
        actor: Box<dyn Actor>,
        props: Props,
        mailbox: DefaultMailbox,
        commands: mpsc::Receiver<MailboxCommand>,
        system_commands: mpsc::UnboundedReceiver<SystemMessage>,
        self_ref: ActorRef,
        parent: Option<ActorRef>,
    ) -> Self {
        Self {
            system,
            actor,
            props,
            mailbox,
            commands,
            system_commands,
            self_ref,
            parent,
            watchers: Vec::new(),
            post_stopped: false,
        }
    }

    fn panic_message(payload: &(dyn Any + Send)) -> String {
        payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_string())
    }

    async fn guarded<F: std::future::Future<Output = super::actor::ActorResult>>(
        stage: &str,
        fut: F,
    ) -> super::actor::ActorResult {
        match AssertUnwindSafe(fut).catch_unwind().await {
            Ok(result) => result,
            Err(payload) => Err(ActorRuntimeError::actor(format!(
                "actor {stage} panicked: {}",
                Self::panic_message(payload.as_ref())
            ))),
        }
    }

    async fn run(mut self) {
        let mut context = ActorContext {
            system: self.system.clone(),
            self_ref: self.self_ref.clone(),
            parent: self.parent.clone(),
            sender: None,
            children: Vec::new(),
        };

        if let Err(err) = Self::guarded("pre_start", self.actor.pre_start(&mut context)).await
            && !self.handle_failure(err, &mut context).await
        {
            self.cleanup(&mut context).await;
            return;
        }

        loop {
            // Drain priority system commands before checking user messages so
            // Stop / Watch / Unwatch cannot be starved by a saturated mailbox.
            while let Ok(sys_msg) = self.system_commands.try_recv() {
                if self.process_system_message(sys_msg) {
                    self.cleanup(&mut context).await;
                    return;
                }
            }
            if self.system.shutdown_token.is_cancelled()
                || self.system.shutting_down.load(Ordering::Acquire)
            {
                break;
            }
            if let Some(message) = self.mailbox.dequeue() {
                if self.process_message(message, &mut context).await {
                    break;
                }
                continue;
            }

            tokio::select! {
                biased;
                () = self.system.shutdown_token.cancelled() => {
                    break;
                }
                sys_msg = self.system_commands.recv() => {
                    match sys_msg {
                        Some(msg) => {
                            if self.process_system_message(msg) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                command = self.commands.recv() => {
                    match command {
                        Some(MailboxCommand::Message(message)) => {
                            self.mailbox.enqueue(message);
                        }
                        None => break,
                    }
                }
            }
        }

        self.cleanup(&mut context).await;
    }

    async fn process_message(
        &mut self,
        message: MailboxMessage,
        context: &mut ActorContext,
    ) -> bool {
        match message {
            MailboxMessage::User(envelope) => {
                let (msg, sender) = envelope.take();
                context.sender = sender;
                if let Err(err) = Self::guarded("handle", self.actor.handle(msg, context)).await
                    && !self.handle_failure(err, context).await
                {
                    return true;
                }
                false
            }
            MailboxMessage::System(system_msg) => self.process_system_message(system_msg),
        }
    }

    fn process_system_message(&mut self, system_msg: SystemMessage) -> bool {
        match system_msg {
            SystemMessage::Stop => true,
            SystemMessage::Watch(watcher) => {
                if watcher != self.self_ref
                    && !self.watchers.iter().any(|existing| existing == &watcher)
                {
                    self.watchers.push(watcher);
                }
                false
            }
            SystemMessage::Unwatch(watcher) => {
                self.watchers.retain(|existing| existing != &watcher);
                false
            }
        }
    }

    async fn cleanup(&mut self, context: &mut ActorContext) {
        self.commands.close();
        if !self.post_stopped {
            self.post_stopped = true;
            let _ = Self::guarded("post_stop", self.actor.post_stop(context)).await;
        }
        self.system_commands.close();
        // Drain Watch / Unwatch requests that raced with post_stop before emitting Terminated.
        while let Ok(sys_msg) = self.system_commands.try_recv() {
            let _ = self.process_system_message(sys_msg);
        }
        for child in context.children.drain(..) {
            let _ = child.stop();
        }
        self.system.event_stream.unsubscribe_all(&self.self_ref);
        let path = self.self_ref.path();
        self.system.unregister(&path);

        let terminated = Terminated::new(self.self_ref.clone());
        for watcher in self.watchers.drain(..) {
            let _ = watcher.tell_from(terminated.clone(), Some(self.self_ref.clone()));
        }
    }

    async fn handle_failure(&mut self, error: ActorRuntimeError, ctx: &mut ActorContext) -> bool {
        let directive = match AssertUnwindSafe(self.actor.on_failure(ctx, &error))
            .catch_unwind()
            .await
        {
            Ok(directive) => directive,
            Err(_) => SupervisorDirective::Escalate,
        };
        match directive {
            SupervisorDirective::Stop(_) | SupervisorDirective::Escalate => false,
            SupervisorDirective::Resume => true,
            SupervisorDirective::Restart => {
                if !self.post_stopped {
                    self.post_stopped = true;
                    let _ = Self::guarded("post_stop", self.actor.post_stop(ctx)).await;
                }
                let Ok(actor) = std::panic::catch_unwind(AssertUnwindSafe(|| self.props.create()))
                else {
                    return false;
                };
                self.actor = actor;
                self.post_stopped = false;
                ctx.sender = None;
                Self::guarded("pre_start", self.actor.pre_start(ctx))
                    .await
                    .is_ok()
            }
        }
    }
}

#[derive(Default)]
struct Guardian;

#[async_trait]
impl Actor for Guardian {
    async fn handle(
        &mut self,
        message: Box<dyn Any + Send>,
        _ctx: &mut ActorContext,
    ) -> super::actor::ActorResult {
        drop(message);
        Ok(())
    }
}

/// Clonable handle to a running actor system; keeps it alive while held.
#[derive(Debug, Clone)]
pub struct ActorSystemHandle {
    inner: Arc<ActorSystemInner>,
}

impl ActorSystemHandle {
    pub(crate) fn new(inner: Arc<ActorSystemInner>) -> Self {
        Self { inner }
    }

    /// Returns the system name.
    pub fn name(&self) -> &str {
        self.inner.name()
    }

    /// Returns the system's message scheduler.
    pub fn scheduler(&self) -> Scheduler {
        self.inner.scheduler()
    }

    /// Returns the system's typed event stream.
    pub fn event_stream(&self) -> EventStreamHandle {
        self.inner.event_stream()
    }
}
