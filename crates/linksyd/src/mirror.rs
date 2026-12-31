//! Phone notifications on this computer. Each one a phone mirrors shows as a native
//! notification with Reply (when the app allows it), the phone's own first button, and
//! Mute; dismissing it here dismisses it on the phone, and it goes away here when it goes
//! away there. Nothing about them is written to disk except which apps are muted.
//! Other systems keep the state (so IPC answers) but show nothing yet.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use linksy_core::{DeviceInfo, Fingerprint, Node, RemoteNotification};
use linksy_i18n::t;
use linksy_ipc::{MutedApp, NotificationPrefs};
use tracing::{debug, warn};

/// The start of the key of a text shown here from the phone's own messages.
const SMS_KEY: &str = "sms:";

#[derive(Clone)]
pub struct Mirror {
    inner: Arc<Inner>,
}

struct Inner {
    prefs_path: PathBuf,
    prefs: Mutex<NotificationPrefs>,
    /// Notifications on screen, by phone and key.
    shown: Mutex<HashMap<(Fingerprint, String), Shown>>,
    /// Where app icons are unpacked for the notification server to read.
    icons: PathBuf,
    /// This service's IPC socket, for the reply window it opens.
    socket: PathBuf,
    next: std::sync::atomic::AtomicU64,
    inbox: crate::inbox::Inbox,
    /// When each phone's texts were last listed, so opening the Inbox doesn't ask every time.
    sms_listed: Mutex<HashMap<Fingerprint, std::time::Instant>>,
    /// Phones that answered with texts (not an empty list: texting can be off on the phone).
    sms_active: Mutex<std::collections::HashSet<Fingerprint>>,
    /// Shown on the desktop (not with --no-notifications); the inbox fills either way.
    popups: bool,
}

struct Shown {
    from: DeviceInfo,
    notification: RemoteNotification,
    /// This desktop's id for it (0 until shown), to update or close it.
    id: u32,
    /// Which showing of the key this is; a newer one supersedes the older's buttons.
    generation: u64,
    /// Whether a thread is waiting for the user to act on `id`. One is enough for every
    /// update of the same notification: each held a bus connection and a thread until the
    /// notification went (releases#12).
    listening: bool,
}

impl Mirror {
    pub fn load(prefs_path: PathBuf, icons: PathBuf, socket: PathBuf, popups: bool) -> Self {
        let prefs = std::fs::read(&prefs_path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let inbox = crate::inbox::Inbox::new(icons.clone());
        let inner = Inner { prefs_path, prefs: Mutex::new(prefs), shown: Mutex::default(), icons, socket, next: Default::default(), inbox, sms_listed: Mutex::default(), sms_active: Mutex::default(), popups };
        Self { inner: Arc::new(inner) }
    }

    pub fn inbox(&self) -> &crate::inbox::Inbox {
        &self.inner.inbox
    }

    /// Conversation `id` read in the app: its notification here goes too.
    pub async fn read(&self, id: &str) {
        self.inner.inbox.read(id);
        let Some((phone, key, _)) = self.inner.inbox.notification(id) else { return };
        let gone = self.inner.shown.lock().unwrap().remove(&(phone, key));
        if let Some(s) = gone {
            close(s.id).await;
        }
    }

    /// Dismiss `phone`'s other notification `key` there and here, or all of them.
    pub async fn dismiss(&self, node: &Node, phone: &Fingerprint, key: Option<&str>) -> Result<(), String> {
        let keys = match key {
            Some(k) => vec![k.to_string()],
            None => self.inner.inbox.alert_keys(phone),
        };
        for key in keys {
            node.dismiss_notification(phone, &key).await.map_err(|e| e.to_string())?;
            self.inner.inbox.removed(phone, &key, false);
            let gone = self.inner.shown.lock().unwrap().remove(&(*phone, key));
            if let Some(s) = gone {
                close(s.id).await;
            }
        }
        Ok(())
    }

    /// Ask the phones that keep texts for their conversations (at most every few seconds
    /// each, unless `force`): they join the Inbox beside those made from notifications.
    pub async fn refresh_sms(&self, node: &Node, force: bool) {
        use linksy_core::Event;

        for v in node.devices().into_iter().filter(|v| v.connected && v.device.features.iter().any(|f| f == "sms")) {
            let phone = v.device;
            {
                let mut listed = self.inner.sms_listed.lock().unwrap();
                let recent = listed.get(&phone.id).is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10));
                if recent && !force {
                    continue;
                }
                listed.insert(phone.id, std::time::Instant::now());
            }
            let id = phone.id;
            let answer = wait_for(node, node.sms_list_threads(&id, 100), 8, |e| match e {
                Event::SmsThreads { from, threads } if from.id == id => Some(threads),
                _ => None,
            })
            .await;
            match answer {
                Ok(threads) => {
                    let mut active = self.inner.sms_active.lock().unwrap();
                    if threads.is_empty() {
                        active.remove(&phone.id);
                    } else {
                        active.insert(phone.id);
                    }
                    drop(active);
                    self.inner.inbox.sms_threads(&phone, &threads);
                }
                Err(e) => warn!("couldn't list {}'s texts: {e}", phone.name),
            }
        }
    }

    /// Does `phone` give its texts now (so its SMS app's notifications are left out)? Not
    /// from away without Allow Everything From Away: the texts are refused then.
    fn sms_active(&self, node: &Node, phone: &DeviceInfo) -> bool {
        let reachable = node.devices().iter().any(|v| v.device.id == phone.id && v.connected && (!v.away || v.away_all));
        reachable && phone.features.iter().any(|f| f == "sms") && self.inner.sms_active.lock().unwrap().contains(&phone.id)
    }

    /// A text arrived on a phone that gives its texts: shown here with its code copied, from
    /// the text itself (its notification has the code hidden by Android).
    #[cfg(target_os = "linux")]
    fn sms_arrived(&self, node: &Node, from: DeviceInfo, thread: &str, message: &linksy_core::SmsMessage) {
        let prefs = self.prefs();
        if prefs.muted.iter().any(|m| m.app == crate::inbox::SMS_APP) {
            return;
        }
        let code = crate::codes::code_in(&message.body);
        let copied = code.as_deref().filter(|_| prefs.copy_codes).is_some_and(|c| crate::clipboard::copy_text(c).is_ok());
        if prefs.show && self.inner.popups {
            let title = self.inner.inbox.sms_title(&from.id, thread).unwrap_or_else(|| message.address.clone());
            let n = RemoteNotification {
                // Not a notification on the phone: no `sms:` key is ever sent back to it
                key: format!("{SMS_KEY}{thread}"),
                app: crate::inbox::SMS_APP.into(),
                app_name: "Texts".into(),
                title,
                body: message.body.clone(),
                time: Some(message.date_ms),
                ..Default::default()
            };
            self.show(node.clone(), from, n, code, copied);
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn sms_arrived(&self, _node: &Node, _from: DeviceInfo, _thread: &str, _message: &linksy_core::SmsMessage) {}

    /// Conversation `id`'s messages: a texts conversation fetches them from the phone the
    /// first time it's opened.
    pub async fn thread(&self, node: &Node, id: &str) -> Result<Vec<linksy_ipc::InboxMessage>, String> {
        use linksy_core::Event;

        if let Some((phone, thread, _, false)) = self.inner.inbox.sms_source(id) {
            let t = thread.clone();
            let (messages, more) = wait_for(node, node.sms_list_messages(&phone, &thread, None, 50), 10, |e| match e {
                Event::SmsMessages { from, thread: th, messages, more } if from.id == phone && th == t => Some((messages, more)),
                _ => None,
            })
            .await?;
            self.inner.inbox.sms_fill(id, &messages, more);
        }
        self.inner.inbox.thread(id).ok_or_else(|| "that conversation is gone".into())
    }

    /// Conversation `id`'s earlier messages, asked of the phone: the whole conversation then.
    pub async fn older(&self, node: &Node, id: &str) -> Result<Vec<linksy_ipc::InboxMessage>, String> {
        use linksy_core::Event;
        use tokio::sync::broadcast::error::RecvError;

        if let Some((phone, thread, _, _)) = self.inner.inbox.sms_source(id) {
            let before = self.inner.inbox.sms_oldest(id).ok_or("that conversation is gone")?;
            let t = thread.clone();
            let (messages, more) = wait_for(node, node.sms_list_messages(&phone, &thread, Some(before), 50), 10, |e| match e {
                Event::SmsMessages { from, thread: th, messages, more } if from.id == phone && th == t => Some((messages, more)),
                _ => None,
            })
            .await?;
            self.inner.inbox.sms_fill(id, &messages, more);
            return self.inner.inbox.thread(id).ok_or_else(|| "that conversation is gone".into());
        }
        let (phone, app, conversation, before) = self.inner.inbox.older_than(id).ok_or("no earlier messages to ask for")?;
        let mut events = node.subscribe();
        node.inbox_history(&phone, &app, &conversation, before, 50).await.map_err(|e| e.to_string())?;
        let page = async {
            loop {
                match events.recv().await {
                    Ok(Event::InboxHistoryPage { from, app: a, conversation: c, messages, more }) if from.id == phone && a == app && c == conversation => return Some((messages, more)),
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return None,
                }
            }
        };
        let (messages, more) = tokio::time::timeout(std::time::Duration::from_secs(10), page).await.ok().flatten().ok_or("the phone didn't answer")?;
        self.inner.inbox.add_older(&phone, &app, &conversation, &messages, more);
        self.inner.inbox.thread(id).ok_or_else(|| "that conversation is gone".into())
    }

    /// Answer conversation `id` through the phone's notification.
    pub async fn reply_in(&self, node: &Node, id: &str, text: &str) -> Result<(), String> {
        use linksy_core::Event;

        if let Some((phone, _, addresses, _)) = self.inner.inbox.sms_source(id) {
            let client_id = linksy_core::Uuid::new_v4().to_string();
            let c = client_id.clone();
            let (ok, error) = wait_for(node, node.sms_send(&phone, &client_id, &addresses, text), 60, |e| match e {
                Event::SmsSent { from, client_id, ok, error } if from.id == phone && client_id == c => Some((ok, error)),
                _ => None,
            })
            .await?;
            if !ok {
                return Err(error.unwrap_or_else(|| "the phone couldn't send it".into()));
            }
            self.inner.inbox.replied(id, text);
            return Ok(());
        }
        let (phone, key, can_reply) = self.inner.inbox.notification(id).ok_or("answer it on the phone: its notification is gone")?;
        if !can_reply {
            return Err("this app's notification can't be answered from here".into());
        }
        self.reply(node, &phone, &key, text).await?;
        self.inner.inbox.replied(id, text);
        Ok(())
    }

    pub fn prefs(&self) -> NotificationPrefs {
        self.inner.prefs.lock().unwrap().clone()
    }

    pub fn set_prefs(&self, prefs: NotificationPrefs) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(&prefs).map_err(std::io::Error::other)?;
        linksy_core::identity::write_private(&self.inner.prefs_path, &json)?;
        *self.inner.prefs.lock().unwrap() = prefs;
        Ok(())
    }

    fn mute(&self, app: &str, app_name: &str) {
        let mut prefs = self.prefs();
        if !prefs.muted.iter().any(|m| m.app == app) {
            prefs.muted.push(MutedApp { app: app.into(), app_name: app_name.into() });
            if let Err(e) = self.set_prefs(prefs) {
                warn!("could not save notification settings: {e}");
            }
        }
    }

    /// A notification shown here, for the reply window.
    pub fn get(&self, from: &Fingerprint, key: &str) -> Option<(DeviceInfo, RemoteNotification)> {
        let shown = self.inner.shown.lock().unwrap();
        shown.get(&(*from, key.to_string())).map(|s| (s.from.clone(), s.notification.clone()))
    }

    /// Send a reply to the phone, and take the notification down here.
    pub async fn reply(&self, node: &Node, from: &Fingerprint, key: &str, text: &str) -> Result<(), String> {
        node.reply_notification(from, key, text).await.map_err(|e| e.to_string())?;
        let gone = self.inner.shown.lock().unwrap().remove(&(*from, key.to_string()));
        if let Some(s) = gone {
            close(s.id).await;
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub async fn run(self, _node: Node) {}

    #[cfg(target_os = "linux")]
    pub async fn run(self, node: Node) {
        use linksy_core::Event;
        use tokio::sync::broadcast::error::RecvError;

        let mut events = node.subscribe();
        loop {
            match events.recv().await {
                Ok(Event::NotificationPosted { from, notification }) => {
                    if let Some(late) = lateness(notification.time) {
                        debug!("{}'s notification got here {late} ms after its time", from.name);
                    }
                    let prefs = self.prefs();
                    if prefs.muted.iter().any(|m| m.app == notification.app) {
                        continue;
                    }
                    // A phone that shares its texts gets them from there, whole: its SMS app's
                    // notification is no use (Android hides one-time codes in it) and says it
                    // twice, so it adds nothing here; the text itself pops up (`SmsMessage`).
                    let from_texts = crate::inbox::Inbox::is_sms_app(&notification) && self.sms_active(&node, &from);
                    if from_texts {
                        continue;
                    }
                    let code = self.inner.inbox.posted(&from, &notification);
                    let copied = code.as_deref().filter(|_| prefs.copy_codes).is_some_and(|c| crate::clipboard::copy_text(c).is_ok());
                    if prefs.show && self.inner.popups {
                        self.show(node.clone(), from, *notification, code, copied);
                    }
                }
                Ok(Event::SmsMessage { from, thread, message }) => {
                    if !self.inner.inbox.sms_pushed(&from, &thread, &message) {
                        self.refresh_sms(&node, true).await;
                    }
                    // Only a phone that offers its texts (the sms build) gets this; any other
                    // phone keeps showing its SMS app's notifications as before
                    if !message.from_me && from.features.iter().any(|f| f == "sms") {
                        self.sms_arrived(&node, from, &thread, &message);
                    }
                }
                Ok(Event::Connected { device }) if device.features.iter().any(|f| f == "sms") => {
                    self.refresh_sms(&node, true).await;
                }
                Ok(Event::NotificationRemoved { from, key, reply_kept }) => {
                    self.inner.inbox.removed(&from.id, &key, reply_kept);
                    let gone = self.inner.shown.lock().unwrap().remove(&(from.id, key));
                    if let Some(s) = gone {
                        close(s.id).await;
                    }
                }
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn show(&self, node: Node, from: DeviceInfo, n: RemoteNotification, code: Option<String>, copied: bool) {
        use notify_rust::{CloseReason, NotificationResponse};

        let entry = (from.id, n.key.clone());
        let generation = self.inner.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let previous = {
            let mut shown = self.inner.shown.lock().unwrap();
            let (previous, listening) = shown.get(&entry).map(|s| (s.id, s.listening)).unwrap_or((0, false));
            shown.insert(entry.clone(), Shown { from: from.clone(), notification: n.clone(), id: previous, generation, listening });
            previous
        };
        let icon = n.icon.as_deref().and_then(|b64| crate::inbox::unpack(&self.inner.icons, &n.app, b64));
        // The sender's or chat's picture, or the notification's large icon, shown as the
        // notification's image beside the app's small icon; without one, the app icon.
        let picture = n.picture.as_deref().and_then(|b64| {
            let name = crate::inbox::picture_id(&from.id, &n.app, &n.key);
            crate::inbox::unpack(&self.inner.icons.join("pictures"), &name, b64)
        });
        let image = picture.or_else(|| icon.clone());
        let several = node.trusted().iter().filter(|t| t.device.kind == linksy_core::DeviceKind::Phone).count() > 1;
        let mirror = self.clone();
        let rt = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let summary = summary(&n.title, &n.app_name, several.then_some(from.name.as_str()), copied);
            let mut note = crate::notify::base(&summary, &n.body);
            if let Some(icon) = &icon {
                note.icon(&icon.to_string_lossy());
            }
            if let Some(image) = &image {
                note.image_path(&image.to_string_lossy());
            }
            if previous != 0 {
                // Same notification, new content: update it in place.
                note.id(previous);
            }
            if let Some(code) = &code {
                note.action(&format!("copy:{code}"), &t!("Copy {code}", code));
            }
            if n.can_reply {
                note.action("reply", t!("Reply"));
            }
            if let Some(b) = n.actions.first().filter(|_| code.is_none() || !n.can_reply) {
                note.action(&format!("act:{}", b.id), &crate::notify::clean_label(&b.label));
            }
            note.action("mute", &t!("Mute {app}", app = crate::notify::clean_label(&n.app_name)));
            // The desktop may have dropped the one to update; then it's a new one.
            let shown = note.show().or_else(|e| if previous != 0 { note.id(0).show() } else { Err(e) });
            let handle = match shown {
                Ok(h) => h,
                Err(e) => {
                    warn!("notification failed: {e}");
                    return;
                }
            };
            let id = handle.id();
            // Superseded or removed while it was being shown: nothing more to do.
            let waiting = match mirror.inner.shown.lock().unwrap().get_mut(&entry) {
                Some(s) if s.generation == generation => {
                    let waiting = s.listening && id == previous;
                    s.id = id;
                    s.listening = true;
                    waiting
                }
                _ => return,
            };
            // Shown again in place: the thread that waits on this id still does.
            if waiting {
                return;
            }
            let current = |m: &Mirror| m.inner.shown.lock().unwrap().get(&entry).is_some_and(|s| s.id == id);
            let _ = handle.wait_for_response(|response: &NotificationResponse| {
                // It ends with its first response: the next showing starts another
                if let Some(s) = mirror.inner.shown.lock().unwrap().get_mut(&entry).filter(|s| s.id == id) {
                    s.listening = false;
                }
                if !current(&mirror) {
                    return;
                }
                let (from, key) = (&entry.0, entry.1.as_str());
                match response {
                    // The reply window takes it from here (and takes it down when sent).
                    NotificationResponse::Action(a) if a == "reply" => {
                        let opened = std::process::Command::new(crate::sessions::helper("linksy-app"))
                            .args(["--reply", &from.to_string(), key])
                            .env("LINKSY_SOCKET", &mirror.inner.socket)
                            .stdin(std::process::Stdio::null())
                            .spawn();
                        if let Err(e) = opened {
                            warn!("could not open the reply window: {e}");
                        }
                    }
                    NotificationResponse::Action(a) if a.starts_with("copy:") => {
                        let _ = crate::clipboard::copy_text(&a[5..]);
                    }
                    NotificationResponse::Action(a) if a == "mute" => {
                        mirror.mute(&n.app, &n.app_name);
                        mirror.inner.shown.lock().unwrap().remove(&entry);
                    }
                    // Spawned, not blocked on: this runs inside the notification library's own
                    // runtime, and blocking there aborted the service
                    NotificationResponse::Action(a) if a.starts_with("act:") => {
                        let (node, from, key, action) = (node.clone(), *from, key.to_string(), a[4..].to_string());
                        rt.spawn(async move {
                            if let Err(e) = node.notification_action(&from, &key, &action).await {
                                warn!("notification button failed: {e}");
                            }
                        });
                    }
                    // Clicked or swiped away: the user has seen it, so it's done on the phone too.
                    NotificationResponse::Default | NotificationResponse::Closed(CloseReason::Dismissed) => {
                        mirror.inner.shown.lock().unwrap().remove(&entry);
                        // A text shown here from its own message has no notification there
                        if key.starts_with(SMS_KEY) {
                            return;
                        }
                        let (node, from, key) = (node.clone(), *from, key.to_string());
                        rt.spawn(async move {
                            if let Err(e) = node.dismiss_notification(&from, &key).await {
                                warn!("dismissing on the phone failed: {e}");
                            }
                        });
                    }
                    _ => {
                        mirror.inner.shown.lock().unwrap().remove(&entry);
                    }
                }
            });
        });
    }
}

/// How long after its own time a notification got here, when the two clocks agree well
/// enough to say (it is the phone's clock): for the logs, to see what a link costs.
fn lateness(time_ms: Option<u64>) -> Option<u64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    now.checked_sub(time_ms?).filter(|late| *late < 600_000)
}

/// Take a notification off the screen by its id.
#[cfg(target_os = "linux")]
async fn close(id: u32) {
    if id == 0 {
        return;
    }
    let closed = async {
        let bus = crate::bus::session().await?;
        bus.call_method(Some("org.freedesktop.Notifications"), "/org/freedesktop/Notifications", Some("org.freedesktop.Notifications"), "CloseNotification", &(id,))
            .await?;
        Ok::<_, zbus::Error>(())
    };
    if let Err(e) = closed.await {
        tracing::debug!("closing notification {id}: {e}");
    }
}

#[cfg(not(target_os = "linux"))]
async fn close(_id: u32) {}

const TITLE_MAX: usize = 120;

/// A phone notification's title here, the app first and then the notification's own title
/// ("WhatsApp · Jenna"): desktops show the body on one line, where a line about the app
/// would read as part of the message. `device` when there's more than one phone.
fn summary(title: &str, app: &str, device: Option<&str>, copied: bool) -> String {
    // Cut the title on its own first, so a long title can't push the app and device off
    let title = crate::notify::cap(title.trim(), TITLE_MAX);
    let title = title.as_str();
    let mut parts = vec![app.trim()];
    if title != app.trim() {
        parts.push(title);
    }
    parts.extend(device);
    parts.retain(|p| !p.trim().is_empty());
    let summary = parts.join(" · ");
    if copied { t!("{what} · code copied", what = summary) } else { summary }
}

/// Send a request to a device and wait for the event that answers it, up to `secs`.
async fn wait_for<T>(
    node: &Node,
    send: impl std::future::Future<Output = linksy_core::Result<()>>,
    secs: u64,
    mut pick: impl FnMut(linksy_core::Event) -> Option<T>,
) -> Result<T, String> {
    use tokio::sync::broadcast::error::RecvError;

    // Listen first, so a quick answer isn't missed.
    let mut events = node.subscribe();
    send.await.map_err(|e| e.to_string())?;
    let waiting = async {
        loop {
            match events.recv().await {
                Ok(e) => {
                    if let Some(t) = pick(e) {
                        return Ok(t);
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return Err("the service is stopping".to_string()),
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(secs), waiting).await.map_err(|_| "the phone didn't answer; is Linksy open on it?".to_string())?
}

#[cfg(test)]
mod tests {
    use super::summary;

    #[cfg(unix)]
    #[test]
    fn the_saved_choices_are_owner_only_even_over_a_looser_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notifications.json");
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let m = super::Mirror::load(path.clone(), dir.path().join("icons"), dir.path().join("sock"), false);
        m.set_prefs(linksy_ipc::NotificationPrefs::default()).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn says_where_from_in_the_title() {
        assert_eq!(summary("Jenna", "WhatsApp", None, false), "WhatsApp · Jenna");
        assert_eq!(summary("Jenna", "WhatsApp", Some("realme 15 Pro 5G"), false), "WhatsApp · Jenna · realme 15 Pro 5G");
        assert_eq!(summary("WhatsApp", "WhatsApp", None, false), "WhatsApp");
        assert_eq!(summary(" ", "Bank", None, true), "Bank · code copied");
    }

    #[test]
    fn a_long_title_keeps_the_app_and_device() {
        let line = summary(&"t".repeat(500), "WhatsApp", Some("Pixel"), false);
        assert!(line.starts_with("WhatsApp · "), "{line:?}");
        assert!(line.ends_with(" · Pixel"), "{line:?}");
        assert!(line.chars().count() <= 200);
    }
}
