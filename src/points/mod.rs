//! Background watch presence and channel points auto-claim for live Twitch and Kick streams.

pub mod kick;
pub mod twitch;

use std::collections::HashMap;
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle as TaskHandle;
use tracing::{debug, error};

use crate::core::mailbox::{Inbox, Outbox, mailbox};
use crate::platform::win32::{HostNotifier, Notice};
use crate::stream::Site;

/// Live connection/presence state for watch-time & points tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchHealth {
    Connecting,
    Active,
    Reconnecting,
    AuthError,
}

/// Notification sent from the background points watcher to the main thread.
#[derive(Debug)]
pub enum PointsEvent {
    Balance {
        site: Site,
        channel: String,
        balance: u32,
    },
    Health {
        site: Site,
        channel: String,
        health: WatchHealth,
        detail: Option<String>,
    },
    Claimed {
        site: Site,
        channel: String,
        amount: Option<u32>,
        total_balance: Option<u32>,
    },
}

enum Cmd {
    Watch {
        site: Site,
        page_url: String,
        channel: String,
    },
    StopUnpinned,
    StopSite(Site),
    SetPinned {
        site: Site,
        pinned: bool,
        currently_playing: bool,
    },
    SetEnabled(bool),
    RefreshAuth,
}

struct WatchSlot {
    page_url: String,
    channel: String,
    pinned: bool,
    task: Option<TaskHandle<()>>,
}

/// Manages the background channel-points watcher thread.
pub struct PointsWatcher {
    cmds: Option<UnboundedSender<Cmd>>,
    inbox: Inbox<PointsEvent>,
    thread: Option<JoinHandle<()>>,
}

impl PointsWatcher {
    pub fn spawn(notifier: HostNotifier, enabled: bool) -> std::io::Result<Self> {
        let (cmds, receiver) = unbounded_channel();
        let (outbox, inbox) = mailbox(notifier, Notice::Points);
        let thread = thread::Builder::new()
            .name("points".into())
            .spawn(move || points_thread(receiver, outbox, enabled))?;
        Ok(Self {
            cmds: Some(cmds),
            inbox,
            thread: Some(thread),
        })
    }

    pub fn watch_live(&self, site: Site, page_url: String, channel_handle: String) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::Watch {
                site,
                page_url,
                channel: channel_handle,
            });
        }
    }

    pub fn stop_unpinned(&self) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::StopUnpinned);
        }
    }

    pub fn stop_site(&self, site: Site) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::StopSite(site));
        }
    }

    pub fn set_pinned(&self, site: Site, pinned: bool, currently_playing: bool) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::SetPinned {
                site,
                pinned,
                currently_playing,
            });
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::SetEnabled(enabled));
        }
    }

    pub fn refresh_auth(&self) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::RefreshAuth);
        }
    }

    pub fn drain(&self) -> Vec<PointsEvent> {
        self.inbox.drain()
    }

    pub fn stop(&mut self) {
        self.cmds = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!("the points watcher thread panicked");
        }
    }
}

fn points_thread(
    cmds: UnboundedReceiver<Cmd>,
    outbox: Outbox<PointsEvent>,
    initial_enabled: bool,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(%err, "could not start points watcher runtime");
            return;
        }
    };
    runtime.block_on(serve(cmds, outbox, initial_enabled));
    debug!("points watcher thread finished");
}

async fn serve(
    mut cmds: UnboundedReceiver<Cmd>,
    outbox: Outbox<PointsEvent>,
    mut enabled: bool,
) {
    let outbox = std::rc::Rc::new(outbox);
    let tasks = tokio::task::LocalSet::new();
    tasks
        .run_until(async move {
            let mut slots: HashMap<Site, WatchSlot> = HashMap::new();

            while let Some(cmd) = cmds.recv().await {
                match cmd {
                    Cmd::Watch {
                        site,
                        page_url,
                        channel,
                    } => {
                        // Stop any unpinned watchers on other sites.
                        let unpinned_others: Vec<Site> = slots
                            .iter()
                            .filter(|&(s, slot)| *s != site && !slot.pinned)
                            .map(|(&s, _)| s)
                            .collect();
                        for s in unpinned_others {
                            if let Some(mut old) = slots.remove(&s)
                                && let Some(task) = old.task.take()
                            {
                                task.abort();
                            }
                        }

                        // Preserve pin only if we are re-opening the exact same channel on this site.
                        let keep_pinned = slots.get(&site).is_some_and(|old| {
                            old.pinned && old.channel.eq_ignore_ascii_case(&channel)
                        });
                        if let Some(mut old) = slots.remove(&site)
                            && let Some(task) = old.task.take()
                        {
                            task.abort();
                        }

                        let task = if enabled {
                            spawn_watch(
                                site,
                                page_url.clone(),
                                channel.clone(),
                                std::rc::Rc::clone(&outbox),
                            )
                        } else {
                            None
                        };
                        slots.insert(
                            site,
                            WatchSlot {
                                page_url,
                                channel,
                                pinned: keep_pinned,
                                task,
                            },
                        );
                    }
                    Cmd::StopUnpinned => {
                        let to_remove: Vec<Site> = slots
                            .iter()
                            .filter(|(_, slot)| !slot.pinned)
                            .map(|(&s, _)| s)
                            .collect();
                        for s in to_remove {
                            if let Some(mut old) = slots.remove(&s)
                                && let Some(task) = old.task.take()
                            {
                                task.abort();
                            }
                        }
                    }
                    Cmd::StopSite(site) => {
                        if let Some(mut old) = slots.remove(&site)
                            && let Some(task) = old.task.take()
                        {
                            task.abort();
                        }
                    }
                    Cmd::SetPinned {
                        site,
                        pinned,
                        currently_playing,
                    } => {
                        if let Some(slot) = slots.get_mut(&site) {
                            slot.pinned = pinned;
                            if !pinned
                                && !currently_playing
                                && let Some(mut old) = slots.remove(&site)
                                && let Some(task) = old.task.take()
                            {
                                task.abort();
                            }
                        }
                    }
                    Cmd::SetEnabled(next) => {
                        enabled = next;
                        for (&site, slot) in &mut slots {
                            if !enabled {
                                if let Some(task) = slot.task.take() {
                                    task.abort();
                                }
                            } else if slot.task.is_none() {
                                slot.task = spawn_watch(
                                    site,
                                    slot.page_url.clone(),
                                    slot.channel.clone(),
                                    std::rc::Rc::clone(&outbox),
                                );
                            }
                        }
                    }
                    Cmd::RefreshAuth => {
                        for (&site, slot) in &mut slots {
                            if let Some(task) = slot.task.take() {
                                task.abort();
                            }
                            if enabled {
                                slot.task = spawn_watch(
                                    site,
                                    slot.page_url.clone(),
                                    slot.channel.clone(),
                                    std::rc::Rc::clone(&outbox),
                                );
                            }
                        }
                    }
                }
            }
            for (_, mut slot) in slots {
                if let Some(task) = slot.task.take() {
                    task.abort();
                }
            }
        })
        .await;
}

fn spawn_watch(
    site: Site,
    page_url: String,
    channel: String,
    outbox: std::rc::Rc<Outbox<PointsEvent>>,
) -> Option<TaskHandle<()>> {
    match site {
        Site::Twitch => Some(tokio::task::spawn_local(async move {
            twitch::run_watch(channel, outbox).await;
        })),
        Site::Kick => Some(tokio::task::spawn_local(async move {
            kick::run_watch(page_url, channel, outbox).await;
        })),
        _ => None,
    }
}
