//! Results that worker threads hand to the main thread, which reads them when the window message
//! that announces them arrives. At most one such message is pending at a time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crossbeam_channel::{Receiver, Sender, unbounded};
use tracing::error;

use crate::platform::win32::{HostNotifier, Notice};

/// The worker's side.
pub struct Outbox<T> {
    sender: Sender<T>,
    pending: Arc<AtomicBool>,
    notifier: HostNotifier,
    notice: Notice,
}

impl<T> Clone for Outbox<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            pending: Arc::clone(&self.pending),
            notifier: self.notifier,
            notice: self.notice,
        }
    }
}

/// The main thread's side.
pub struct Inbox<T> {
    receiver: Receiver<T>,
    pending: Arc<AtomicBool>,
}

pub fn mailbox<T>(notifier: HostNotifier, notice: Notice) -> (Outbox<T>, Inbox<T>) {
    let (sender, receiver) = unbounded();
    let pending = Arc::new(AtomicBool::new(false));
    let outbox = Outbox {
        sender,
        pending: Arc::clone(&pending),
        notifier,
        notice,
    };
    (outbox, Inbox { receiver, pending })
}

impl<T> Outbox<T> {
    /// Returns `false` once the main thread no longer listens.
    pub fn send(&self, item: T) -> bool {
        if self.sender.send(item).is_err() {
            return false;
        }
        if !self.pending.swap(true, Ordering::AcqRel)
            && let Err(err) = self.notifier.notify(self.notice)
        {
            self.pending.store(false, Ordering::Release);
            error!(%err, notice = ?self.notice, "could not notify the main thread");
        }
        true
    }
}

impl<T> Inbox<T> {
    /// Everything sent so far. Clears the flag first, so that anything sent meanwhile posts a new
    /// message.
    pub fn drain(&self) -> Vec<T> {
        self.pending.store(false, Ordering::Release);
        self.receiver.try_iter().collect()
    }
}
