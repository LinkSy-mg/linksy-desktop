//! Activity history: what was shared with which device, kept even while no window is open.
//!
//! Stored as JSON in the data dir, newest last, capped at [`KEEP`] entries. Clipboard text
//! stays in memory only; on disk a clipboard entry just says that text was shared.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use linksy_core::{DeviceInfo, Direction, Event, FileEntry, Fingerprint, Node, SessionKind, Uuid};
use linksy_ipc::{HistoryEntry, HistoryStatus, Shared};
use tokio::sync::broadcast::{self, error::RecvError};
use tracing::warn;

const KEEP: usize = 500;
const FILES_KEPT: usize = 1000;

#[derive(Clone)]
pub struct History {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    entries: Mutex<Vec<HistoryEntry>>,
    updates: broadcast::Sender<HistoryEntry>,
}

impl History {
    pub fn load(path: PathBuf) -> Self {
        let mut entries: Vec<HistoryEntry> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        // Whatever was running when the service stopped didn't finish.
        for e in &mut entries {
            if e.status == HistoryStatus::InProgress {
                e.status = HistoryStatus::Failed { reason: "interrupted".into() };
            }
        }
        fold(&mut entries);
        let (updates, _) = broadcast::channel(128);
        Self { inner: Arc::new(Inner { path, entries: Mutex::new(entries), updates }) }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HistoryEntry> {
        self.inner.updates.subscribe()
    }

    /// Newest first, optionally only with one device.
    pub fn list(&self, with: Option<Fingerprint>) -> Vec<HistoryEntry> {
        self.inner.entries.lock().unwrap().iter().rev().filter(|e| with.is_none_or(|id| e.peer == id)).cloned().collect()
    }

    pub fn clear(&self, with: Option<Fingerprint>) {
        self.inner.entries.lock().unwrap().retain(|e| with.is_some_and(|id| e.peer != id));
        self.save();
    }

    /// Record something sent from here that has no core event (clipboard, ping).
    pub fn record_sent(&self, to: &DeviceInfo, what: Shared) {
        self.upsert(HistoryEntry {
            id: Uuid::new_v4(),
            at: now_ms(),
            peer: to.id,
            peer_name: to.name.clone(),
            direction: Direction::Outgoing,
            what,
            status: HistoryStatus::Done,
        });
    }

    /// Record something a device caused here that has no core event of its own.
    pub fn record_incoming(&self, from: &DeviceInfo, what: Shared) {
        self.upsert(incoming(from, what));
    }

    fn upsert(&self, entry: HistoryEntry) {
        let id = entry.id;
        let entry = {
            let mut entries = self.inner.entries.lock().unwrap();
            match entries.iter_mut().find(|e| e.id == id) {
                Some(e) => *e = entry,
                None => {
                    entries.push(entry);
                    let excess = entries.len().saturating_sub(KEEP);
                    entries.drain(..excess);
                }
            }
            fold(&mut entries);
            entries.iter().rev().find(|e| e.id == id).cloned()
        };
        let Some(entry) = entry else { return };
        if entry.status != HistoryStatus::InProgress {
            self.save();
        }
        let _ = self.inner.updates.send(entry);
    }

    /// The newest entry with `peer`, when it is clipboard text that came from it.
    fn last_clipboard(&self, peer: &Fingerprint) -> Option<Uuid> {
        let entries = self.inner.entries.lock().unwrap();
        let last = entries.iter().rev().find(|e| e.peer == *peer)?;
        (last.direction == Direction::Incoming && matches!(last.what, Shared::Clipboard { .. })).then_some(last.id)
    }

    fn update(&self, id: Uuid, f: impl FnOnce(&mut HistoryEntry)) {
        let entry = {
            let mut entries = self.inner.entries.lock().unwrap();
            let Some(e) = entries.iter_mut().find(|e| e.id == id) else { return };
            f(e);
            e.clone()
        };
        self.upsert(entry);
    }

    fn save(&self) {
        let mut entries = self.inner.entries.lock().unwrap().clone();
        for e in &mut entries {
            if let Shared::Clipboard { text } = &mut e.what {
                text.clear();
            }
        }
        let tmp = self.inner.path.with_extension("json.tmp");
        let written = serde_json::to_vec(&entries).map_err(std::io::Error::other).and_then(|b| linksy_core::identity::write_private(&tmp, &b)).and_then(|_| std::fs::rename(&tmp, &self.inner.path));
        if let Err(e) = written {
            warn!("could not save history: {e}");
        }
    }

    /// Follow the node's events and turn them into history.
    pub async fn run(self, node: Node) {
        let mut events = node.subscribe();
        // Offers waiting for an answer, so a decline can still be recorded.
        let mut offers: HashMap<Uuid, (DeviceInfo, Vec<FileEntry>, u64)> = HashMap::new();
        let mut started: HashMap<Uuid, std::time::Instant> = HashMap::new();
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            };
            match event {
                Event::TransferRequest { transfer, from, files, total, .. } => {
                    offers.insert(transfer, (from, files, total));
                }
                Event::TransferStarted { transfer, peer, direction, files, total, import, .. } => {
                    offers.remove(&transfer);
                    self.upsert(HistoryEntry {
                        id: transfer,
                        at: now_ms(),
                        peer: peer.id,
                        peer_name: peer.name,
                        direction,
                        what: Shared::Files { sizes: files.iter().map(|f| f.size).collect(), files: files.into_iter().map(|f| f.path).collect(), total, saved: Vec::new(), import, more: 0 },
                        status: HistoryStatus::InProgress,
                    });
                }
                Event::TransferComplete { transfer, saved } => self.update(transfer, |e| {
                    e.status = HistoryStatus::Done;
                    if let Shared::Files { saved: s, .. } = &mut e.what {
                        *s = saved;
                    }
                }),
                Event::TransferFailed { transfer, reason } => {
                    let status = match reason.as_str() {
                        "declined" | "request was declined" => HistoryStatus::Declined,
                        "cancelled" => HistoryStatus::Cancelled,
                        _ => HistoryStatus::Failed { reason },
                    };
                    match offers.remove(&transfer) {
                        // Declined before it started: there's no entry yet.
                        Some((from, files, total)) => self.upsert(HistoryEntry {
                            id: transfer,
                            at: now_ms(),
                            peer: from.id,
                            peer_name: from.name,
                            direction: Direction::Incoming,
                            what: Shared::Files { sizes: files.iter().map(|f| f.size).collect(), files: files.into_iter().map(|f| f.path).collect(), total, saved: Vec::new(), import: false, more: 0 },
                            status,
                        }),
                        None => self.update(transfer, |e| e.status = status),
                    }
                }
                Event::Clipboard { from, text } => {
                    let mut entry = incoming(&from, Shared::Clipboard { text });
                    // A clipboard in sync changes often: one entry, kept current
                    if let Some(last) = self.last_clipboard(&from.id).filter(|_| crate::clipboard::synced(&from.id)) {
                        entry.id = last;
                    }
                    self.upsert(entry);
                }
                Event::Notification { from, title, body } => self.upsert(incoming(&from, Shared::Ping { title, body })),
                Event::OpenUrl { from, url } => self.upsert(incoming(&from, Shared::Link { url })),
                // A phone's sound along with its screen is part of that entry, not one of its own
                Event::SessionStarted { kind: SessionKind::Sound, .. } => {}
                Event::SessionStarted { session, peer, sharing, kind } => {
                    started.insert(session, std::time::Instant::now());
                    self.upsert(HistoryEntry {
                        id: session,
                        at: now_ms(),
                        peer: peer.id,
                        peer_name: peer.name,
                        // Incoming: their screen came to us.
                        direction: if sharing { Direction::Outgoing } else { Direction::Incoming },
                        what: match kind {
                            SessionKind::Camera => Shared::Camera { seconds: 0 },
                            SessionKind::Microphone => Shared::Microphone { seconds: 0 },
                            SessionKind::Input | SessionKind::Handover => Shared::Remote { seconds: 0 },
                            SessionKind::Terminal => Shared::Terminal { seconds: 0 },
                            _ => Shared::Screen { seconds: 0, display: kind == SessionKind::Display },
                        },
                        status: HistoryStatus::InProgress,
                    });
                }
                Event::SessionEnded { session } => {
                    let seconds = started.remove(&session).map(|t| t.elapsed().as_secs()).unwrap_or(0);
                    self.update(session, |e| {
                        e.status = HistoryStatus::Done;
                        if let Shared::Screen { seconds: s, .. } | Shared::Camera { seconds: s } | Shared::Microphone { seconds: s } | Shared::Remote { seconds: s } | Shared::Terminal { seconds: s } = &mut e.what {
                            *s = seconds;
                        }
                    });
                }
                Event::DeviceUpdated { device } => {
                    // Keep names current in past entries too.
                    let mut entries = self.inner.entries.lock().unwrap();
                    for e in entries.iter_mut().filter(|e| e.peer == device.id) {
                        e.peer_name = device.name.clone();
                    }
                }
                _ => {}
            }
        }
    }
}

/// Newest first, entries keep their whole file lists up to [`FILES_KEPT`] names in all;
/// past that, a bigger one keeps its first file and counts the rest (desktop#26: a folder of
/// 20,000 files held 4 MB for good). Running transfers keep all: their pages follow each file.
fn fold(entries: &mut [HistoryEntry]) {
    let mut left = FILES_KEPT;
    for e in entries.iter_mut().rev().filter(|e| e.status != HistoryStatus::InProgress) {
        let Shared::Files { files, sizes, saved, more, .. } = &mut e.what else { continue };
        if files.len() <= left {
            left -= files.len();
            continue;
        }
        *more += files.len() - 1;
        first_only(files);
        first_only(sizes);
        first_only(saved);
        left = left.saturating_sub(1);
    }
}

fn first_only<T>(list: &mut Vec<T>) {
    list.truncate(1);
    list.shrink_to_fit();
}

fn incoming(from: &DeviceInfo, what: Shared) -> HistoryEntry {
    HistoryEntry {
        id: Uuid::new_v4(),
        at: now_ms(),
        peer: from.id,
        peer_name: from.name.clone(),
        direction: Direction::Incoming,
        what,
        status: HistoryStatus::Done,
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(peer: Fingerprint, what: Shared) -> HistoryEntry {
        HistoryEntry { id: Uuid::new_v4(), at: 1, peer, peer_name: "Peer".into(), direction: Direction::Incoming, what, status: HistoryStatus::Done }
    }

    #[cfg(unix)]
    #[test]
    fn saves_history_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let h = History::load(path.clone());
        h.upsert(entry(Fingerprint([1; 32]), Shared::Ping { title: "Ping".into(), body: String::new() }));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn keeps_clipboard_text_off_disk_and_caps_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let h = History::load(path.clone());
        let a = Fingerprint([1; 32]);
        let b = Fingerprint([2; 32]);
        h.upsert(entry(a, Shared::Clipboard { text: "hunter2".into() }));
        h.upsert(entry(b, Shared::Ping { title: "Ping".into(), body: String::new() }));
        assert_eq!(h.list(None).len(), 2);
        assert_eq!(h.list(Some(a)).len(), 1);
        // In memory the text is there; on disk it isn't.
        assert!(matches!(&h.list(Some(a))[0].what, Shared::Clipboard { text } if text == "hunter2"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("hunter2"));

        let reloaded = History::load(path);
        assert_eq!(reloaded.list(None).len(), 2);
        reloaded.clear(Some(a));
        assert_eq!(reloaded.list(None).len(), 1);
        for _ in 0..KEEP + 10 {
            reloaded.upsert(entry(b, Shared::Ping { title: "x".into(), body: String::new() }));
        }
        assert_eq!(reloaded.list(None).len(), KEEP);
    }

    fn files(n: usize, status: HistoryStatus) -> HistoryEntry {
        let names: Vec<String> = (0..n).map(|i| format!("f{i}")).collect();
        let what = Shared::Files { sizes: vec![1; n], saved: names.iter().map(|f| PathBuf::from("/dl").join(f)).collect(), files: names, total: n as u64, import: false, more: 0 };
        HistoryEntry { status, ..entry(Fingerprint([1; 32]), what) }
    }

    fn kept(e: &HistoryEntry) -> (usize, usize) {
        match &e.what {
            Shared::Files { files, sizes, saved, more, .. } => {
                assert!(sizes.len() == files.len() && saved.len() == files.len());
                (files.len(), *more)
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn big_transfers_keep_their_first_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.json");
        let h = History::load(path.clone());
        h.upsert(files(1500, HistoryStatus::Done));
        for _ in 0..3 {
            h.upsert(files(400, HistoryStatus::Done));
        }
        let running = files(2000, HistoryStatus::InProgress);
        h.upsert(running.clone());
        let counts = |h: &History| h.list(None).iter().map(kept).collect::<Vec<_>>();
        assert_eq!(counts(&h), [(2000, 0), (400, 0), (400, 0), (1, 399), (1, 1499)]);
        assert_eq!(h.list(None)[4].what.file_count(), 1500);

        // Once it ends, it's one more big one
        h.update(running.id, |e| e.status = HistoryStatus::Done);
        assert_eq!(counts(&h), [(1, 1999), (400, 0), (400, 0), (1, 399), (1, 1499)]);
        assert_eq!(counts(&History::load(path)), counts(&h));
    }
}
