use super::{
    actor_system::{ActorPath, ActorSystemInner, MailboxCommand},
    error::{ActorRuntimeError, ActorRuntimeResult},
    message::{Envelope, MailboxMessage, SystemMessage},
};
use std::{any::Any, fmt, sync::Weak};
use tokio::sync::mpsc;
use uuid::Uuid;

/// Addressable reference to an actor instance.
#[derive(Clone)]
pub struct ActorRef {
    pub(crate) path: ActorPath,
    mailbox: mpsc::Sender<MailboxCommand>,
    system_mailbox: Option<mpsc::UnboundedSender<SystemMessage>>,
    pub(crate) system: Weak<ActorSystemInner>,
}

impl ActorRef {
    /// Creates a new `ActorRef` bound to an existing mailbox channel.
    ///
    /// This is the public construction seam used by downstream actor tests
    /// (such as the `neo-core` task-manager suite) that need a standalone
    /// reference without spawning a full actor. The `MailboxCommand` and
    /// `ActorSystemInner` parameter types are `pub` but not re-exported at the
    /// crate root, so callers build them through inference
    /// (`mpsc::channel(..)` / `Weak::new()`) rather than naming them.
    pub fn new(
        path: ActorPath,
        mailbox: mpsc::Sender<MailboxCommand>,
        system: Weak<ActorSystemInner>,
    ) -> Self {
        Self {
            path,
            mailbox,
            system_mailbox: None,
            system,
        }
    }

    pub(crate) fn with_system_channel(
        path: ActorPath,
        mailbox: mpsc::Sender<MailboxCommand>,
        system_mailbox: mpsc::UnboundedSender<SystemMessage>,
        system: Weak<ActorSystemInner>,
    ) -> Self {
        Self {
            path,
            mailbox,
            system_mailbox: Some(system_mailbox),
            system,
        }
    }

    /// Sends a message to the actor without specifying a sender.
    pub fn tell<M>(&self, message: M) -> ActorRuntimeResult<()>
    where
        M: Any + Send + 'static,
    {
        self.tell_from(message, None)
    }

    /// Sends a message to the actor without specifying a sender, awaiting
    /// mailbox capacity when necessary.
    pub async fn tell_async<M>(&self, message: M) -> ActorRuntimeResult<()>
    where
        M: Any + Send + 'static,
    {
        self.tell_from_async(message, None).await
    }

    /// Sends a message to the actor specifying the sender.
    /// Uses try_send to avoid blocking when the mailbox is full.
    pub fn tell_from<M>(&self, message: M, sender: Option<ActorRef>) -> ActorRuntimeResult<()>
    where
        M: Any + Send + 'static,
    {
        let envelope = Envelope::new(message, sender);
        self.mailbox
            .try_send(MailboxCommand::Message(MailboxMessage::User(envelope)))
            .map_err(|e| ActorRuntimeError::send(e.to_string()))
    }

    /// Sends a message to the actor specifying the sender.
    /// Uses a backpressured send so callers can avoid dropping critical messages
    /// under load.
    pub async fn tell_from_async<M>(
        &self,
        message: M,
        sender: Option<ActorRef>,
    ) -> ActorRuntimeResult<()>
    where
        M: Any + Send + 'static,
    {
        self.mailbox
            .send(MailboxCommand::Message(MailboxMessage::User(
                Envelope::new(message, sender),
            )))
            .await
            .map_err(|e| ActorRuntimeError::send(e.to_string()))
    }

    /// Delivers a system command to the actor's priority system channel when
    /// available, or its mailbox without blocking; a closed channel is
    /// reported as a send error.
    fn send_system(&self, message: SystemMessage) -> ActorRuntimeResult<()> {
        if let Some(system_mailbox) = &self.system_mailbox {
            return system_mailbox
                .send(message)
                .map_err(|e| ActorRuntimeError::send(e.to_string()));
        }
        self.mailbox
            .try_send(MailboxCommand::Message(MailboxMessage::System(message)))
            .map_err(|e| ActorRuntimeError::send(e.to_string()))
    }

    /// Registers `watcher` to receive a [`Terminated`](super::Terminated) message when this actor stops.
    pub fn watch(&self, watcher: ActorRef) -> ActorRuntimeResult<()> {
        self.send_system(SystemMessage::Watch(watcher))
    }

    /// Removes `watcher` from the current actor's watch list.
    pub fn unwatch(&self, watcher: ActorRef) -> ActorRuntimeResult<()> {
        self.send_system(SystemMessage::Unwatch(watcher))
    }

    /// Sends a message that expects a response.
    /// The `builder` closure is responsible for embedding the reply channel
    /// into a message type understood by the receiving actor.
    #[cfg(test)]
    pub async fn ask<R, F>(&self, builder: F, timeout: std::time::Duration) -> ActorRuntimeResult<R>
    where
        R: Send + 'static,
        F: FnOnce(tokio::sync::oneshot::Sender<R>) -> Box<dyn Any + Send>,
    {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        let message = builder(reply_tx);

        self.mailbox
            .try_send(MailboxCommand::Message(MailboxMessage::User(Envelope {
                message,
                sender: None,
            })))
            .map_err(|e| ActorRuntimeError::send(e.to_string()))?;

        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(_)) => Err(ActorRuntimeError::AskTimeout),
            Err(_) => Err(ActorRuntimeError::AskTimeout),
        }
    }

    /// Commands the actor to stop. This is asynchronous and returns immediately.
    pub fn stop(&self) -> ActorRuntimeResult<()> {
        self.send_system(SystemMessage::Stop)
    }

    /// Returns a clone of this actor's path.
    pub fn path(&self) -> ActorPath {
        self.path.clone()
    }

    /// Returns true while the actor system backing this reference is alive.
    pub fn is_alive(&self) -> bool {
        self.system.upgrade().is_some()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.mailbox.is_closed()
    }

    pub(crate) fn unique_child_name() -> String {
        format!("$anon-{}", Uuid::new_v4().simple())
    }
}

impl fmt::Debug for ActorRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActorRef")
            .field("path", &self.path)
            .finish()
    }
}

impl PartialEq for ActorRef {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

impl Eq for ActorRef {}

impl fmt::Display for ActorRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.path)
    }
}
