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
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchStopReason {
    Offline,
    AuthError,
}

/// Notification sent from the background points watcher to the main thread.
#[derive(Debug)]
pub enum PointsEvent {
    AutoStarted {
        site: Site,
        channel: String,
    },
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
    AutoWatch {
        site: Site,
        candidates: Vec<String>,
    },
    UpdateFallbackOrder {
        site: Site,
        candidates: Vec<String>,
    },
}

struct WatchSlot {
    page_url: String,
    channel: String,
    pinned: bool,
    auto_mode: bool,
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

    pub fn auto_watch(&self, site: Site, candidates: Vec<String>) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::AutoWatch { site, candidates });
        }
    }

    pub fn update_fallback_order(&self, site: Site, candidates: Vec<String>) {
        if let Some(cmds) = self.cmds.as_ref() {
            let _ = cmds.send(Cmd::UpdateFallbackOrder { site, candidates });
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

impl Drop for PointsWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn points_thread(cmds: UnboundedReceiver<Cmd>, outbox: Outbox<PointsEvent>, initial_enabled: bool) {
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
    // Don't block app shutdown waiting for stalled `spawn_blocking` probes.
    runtime.shutdown_timeout(std::time::Duration::from_millis(200));
    debug!("points watcher thread finished");
}

async fn serve(mut cmds: UnboundedReceiver<Cmd>, outbox: Outbox<PointsEvent>, mut enabled: bool) {
    let outbox = std::rc::Rc::new(outbox);
    let tasks = tokio::task::LocalSet::new();
    tasks
        .run_until(async move {
            let mut slots: HashMap<Site, WatchSlot> = HashMap::new();
            let mut fallback_orders: HashMap<Site, Vec<String>> = HashMap::new();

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
                                auto_mode: false,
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
                                slot.task = if slot.auto_mode {
                                    let candidates =
                                        fallback_orders.get(&site).cloned().unwrap_or_default();
                                    spawn_auto_watch(site, candidates, std::rc::Rc::clone(&outbox))
                                } else {
                                    spawn_watch(
                                        site,
                                        slot.page_url.clone(),
                                        slot.channel.clone(),
                                        std::rc::Rc::clone(&outbox),
                                    )
                                };
                            }
                        }
                    }
                    Cmd::RefreshAuth => {
                        for (&site, slot) in &mut slots {
                            if let Some(task) = slot.task.take() {
                                task.abort();
                            }
                            if enabled {
                                slot.task = if slot.auto_mode {
                                    let candidates =
                                        fallback_orders.get(&site).cloned().unwrap_or_default();
                                    spawn_auto_watch(site, candidates, std::rc::Rc::clone(&outbox))
                                } else {
                                    spawn_watch(
                                        site,
                                        slot.page_url.clone(),
                                        slot.channel.clone(),
                                        std::rc::Rc::clone(&outbox),
                                    )
                                };
                            }
                        }
                    }
                    Cmd::AutoWatch { site, candidates } => {
                        fallback_orders.insert(site, candidates.clone());
                        if slots.contains_key(&site) || candidates.is_empty() {
                            continue;
                        }
                        let task = if enabled {
                            spawn_auto_watch(site, candidates, std::rc::Rc::clone(&outbox))
                        } else {
                            None
                        };
                        slots.insert(
                            site,
                            WatchSlot {
                                page_url: String::new(),
                                channel: String::new(),
                                pinned: true,
                                auto_mode: true,
                                task,
                            },
                        );
                    }
                    Cmd::UpdateFallbackOrder { site, candidates } => {
                        fallback_orders.insert(site, candidates.clone());
                        if let Some(slot) = slots.get_mut(&site)
                            && slot.auto_mode
                        {
                            if let Some(task) = slot.task.take() {
                                task.abort();
                            }
                            if candidates.is_empty() {
                                slots.remove(&site);
                                outbox.send(PointsEvent::Health {
                                    site,
                                    channel: String::new(),
                                    health: WatchHealth::Offline,
                                    detail: None,
                                });
                            } else if enabled {
                                slot.task =
                                    spawn_auto_watch(site, candidates, std::rc::Rc::clone(&outbox));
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
            let _ = twitch::run_watch(channel, outbox, false).await;
        })),
        Site::Kick => Some(tokio::task::spawn_local(async move {
            let _ = kick::run_watch(page_url, channel, outbox, false).await;
        })),
        _ => None,
    }
}

fn spawn_auto_watch(
    site: Site,
    candidates: Vec<String>,
    outbox: std::rc::Rc<Outbox<PointsEvent>>,
) -> Option<TaskHandle<()>> {
    if !matches!(site, Site::Twitch | Site::Kick) || candidates.is_empty() {
        return None;
    }
    Some(tokio::task::spawn_local(async move {
        run_auto_watch(site, candidates, outbox).await;
    }))
}

async fn run_auto_watch(
    site: Site,
    candidates: Vec<String>,
    outbox: std::rc::Rc<Outbox<PointsEvent>>,
) {
    let mut fast_fail_backoff_secs: u64 = 5;
    loop {
        if let Some(platform) = crate::auth::Platform::from_site(site)
            && !crate::auth::global().is_signed_in(platform)
        {
            outbox.send(PointsEvent::Health {
                site,
                channel: String::new(),
                health: WatchHealth::AuthError,
                detail: Some("Sign in required".to_owned()),
            });
            return;
        }
        outbox.send(PointsEvent::Health {
            site,
            channel: String::new(),
            health: WatchHealth::Connecting,
            detail: Some("Checking channels...".to_owned()),
        });

        let mut picked: Option<String> = None;
        let mut rate_limited = false;
        for (idx, candidate) in candidates.iter().enumerate() {
            if idx > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            let ch = candidate.clone();
            let live = tokio::task::spawn_blocking(move || match site {
                Site::Twitch => twitch::is_channel_live(&ch),
                Site::Kick => kick::is_channel_live(&ch),
                _ => Ok(false),
            })
            .await
            .unwrap_or_else(|err| Err(format!("probe task failed: {err}")));
            match live {
                Ok(true) => {
                    picked = Some(candidate.clone());
                    break;
                }
                Ok(false) => {
                    debug!(?site, channel = %candidate, "auto-watch candidate is offline");
                }
                Err(err) => {
                    debug!(?site, channel = %candidate, %err, "auto-watch probe failed");
                    if err.contains("429") {
                        rate_limited = true;
                        break;
                    }
                }
            }
        }
        if rate_limited {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            continue;
        }

        if let Some(channel) = picked {
            outbox.send(PointsEvent::AutoStarted {
                site,
                channel: channel.clone(),
            });
            let started = std::time::Instant::now();
            let reason = match site {
                Site::Twitch => twitch::run_watch(channel, std::rc::Rc::clone(&outbox), true).await,
                Site::Kick => {
                    let page_url = format!("https://kick.com/{channel}");
                    kick::run_watch(page_url, channel, std::rc::Rc::clone(&outbox), true).await
                }
                _ => WatchStopReason::AuthError,
            };
            if reason == WatchStopReason::AuthError {
                return;
            }
            if started.elapsed() < std::time::Duration::from_secs(15) {
                // Guard against tight API/notification storms when a live channel fails
                // immediately (e.g. transient Cloudflare 403 on metadata fetch).
                let jitter = {
                    use rand::Rng;
                    rand::rng().random_range(0..=3)
                };
                tokio::time::sleep(std::time::Duration::from_secs(
                    fast_fail_backoff_secs + jitter,
                ))
                .await;
                fast_fail_backoff_secs = (fast_fail_backoff_secs * 2).min(60);
            } else {
                fast_fail_backoff_secs = 5;
            }
            continue;
        }

        outbox.send(PointsEvent::Health {
            site,
            channel: String::new(),
            health: WatchHealth::Offline,
            detail: Some("No live channels".to_owned()),
        });
        tokio::time::sleep(std::time::Duration::from_secs(180)).await;
    }
}
