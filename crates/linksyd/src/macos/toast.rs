//! Notification Center, in the shape of `notify_rust`, which the rest of the service speaks:
//! what is shown, its buttons and what was clicked. (`notify_rust` itself has one button at
//! most on macOS, through an interface Apple retired.)
//!
//! macOS only lets a program inside an app bundle notify with buttons. Run from a build
//! folder, the service shows plain notices through `osascript`, and what they ask is
//! answered in the app.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, define_class, msg_send};
use objc2_foundation::{NSArray, NSBundle, NSError, NSSet, NSString};
use objc2_user_notifications::{
    UNAuthorizationOptions, UNMutableNotificationContent, UNNotification, UNNotificationAction, UNNotificationActionOptions, UNNotificationCategory, UNNotificationCategoryOptions, UNNotificationDefaultActionIdentifier,
    UNNotificationDismissActionIdentifier, UNNotificationPresentationOptions, UNNotificationRequest, UNNotificationResponse, UNNotificationSound, UNUserNotificationCenter, UNUserNotificationCenterDelegate,
};
use tokio::sync::oneshot;
use tracing::{debug, warn};

pub enum Hint {
    DesktopEntry(#[allow(dead_code)] String),
    /// Gone with its timeout, not kept in the list.
    Transient(#[allow(dead_code)] bool),
    SoundName(#[allow(dead_code)] String),
}

pub enum Timeout {
    Never,
    Milliseconds(u32),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Urgency {
    Critical,
}

#[derive(Clone, Debug, PartialEq)]
pub enum CloseReason {
    Dismissed,
    /// Taken down by the service, or never there to click.
    CloseAction,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NotificationResponse {
    Default,
    Action(String),
    Closed(CloseReason),
    /// `notify_rust`'s may grow, and its callers say so.
    #[allow(dead_code)]
    Other,
}

#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Default)]
pub struct Notification {
    pub summary: String,
    pub body: String,
    actions: Vec<(String, String)>,
    id: u32,
    sound: bool,
    gone_after: Option<Duration>,
}

impl Notification {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn appname(&mut self, _name: &str) -> &mut Self {
        self
    }

    pub fn summary(&mut self, summary: &str) -> &mut Self {
        self.summary = summary.into();
        self
    }

    pub fn body(&mut self, body: &str) -> &mut Self {
        self.body = body.into();
        self
    }

    /// Notification Center shows the app's own icon.
    pub fn icon(&mut self, _icon: &str) -> &mut Self {
        self
    }

    pub fn hint(&mut self, hint: Hint) -> &mut Self {
        self.sound |= matches!(hint, Hint::SoundName(_));
        self
    }

    pub fn urgency(&mut self, urgency: Urgency) -> &mut Self {
        self.sound |= urgency == Urgency::Critical;
        self
    }

    pub fn timeout(&mut self, timeout: Timeout) -> &mut Self {
        self.gone_after = match timeout {
            Timeout::Never => None,
            Timeout::Milliseconds(ms) => Some(Duration::from_millis(ms.into())),
        };
        self
    }

    /// Show it in the place of this one.
    pub fn id(&mut self, id: u32) -> &mut Self {
        self.id = id;
        self
    }

    pub fn action(&mut self, id: &str, label: &str) -> &mut Self {
        self.actions.push((id.into(), label.into()));
        self
    }

    pub fn show(&self) -> Result<NotificationHandle, Error> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = if self.id == 0 { NEXT.fetch_add(1, Ordering::Relaxed) } else { self.id };
        let (tx, response) = oneshot::channel();
        if !bundled() {
            plain(&self.summary, &self.body)?;
            return Ok(NotificationHandle { id, response });
        }
        {
            let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            waiting.retain(|_, w| {
                w.retain(|tx| !tx.is_closed());
                !w.is_empty()
            });
            waiting.entry(id).or_default().push(tx);
        }
        self.post(id);
        if let Some(after) = self.gone_after {
            std::thread::spawn(move || {
                std::thread::sleep(after);
                take_down(id);
            });
        }
        Ok(NotificationHandle { id, response })
    }

    fn post(&self, id: u32) {
        let center = center();
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(&self.summary));
        content.setBody(&NSString::from_str(&self.body));
        if self.sound {
            content.setSound(Some(&UNNotificationSound::defaultSound()));
        }
        if let Some(category) = category(&self.actions) {
            content.setCategoryIdentifier(&NSString::from_str(&category));
        }
        let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(&name_of(id)), &content, None);
        let done = RcBlock::new(|error: *mut NSError| {
            // SAFETY: nil or an error that lives for the call
            if let Some(e) = unsafe { error.as_ref() } {
                debug!("notification failed: {}", e.localizedDescription());
            }
        });
        center.addNotificationRequest_withCompletionHandler(&request, Some(&done));
    }
}

pub struct NotificationHandle {
    id: u32,
    response: oneshot::Receiver<NotificationResponse>,
}

impl NotificationHandle {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub async fn wait_for_action_async(self, act: impl FnOnce(&NotificationResponse)) {
        act(&self.response.await.unwrap_or(NotificationResponse::Closed(CloseReason::CloseAction)));
    }

    /// Blocks: for a thread that may.
    pub fn wait_for_response(self, act: impl FnOnce(&NotificationResponse)) -> Result<(), Error> {
        act(&self.response.blocking_recv().unwrap_or(NotificationResponse::Closed(CloseReason::CloseAction)));
        Ok(())
    }
}

/// Plain text, with buttons: no markup.
pub fn get_capabilities() -> Result<Vec<String>, Error> {
    Ok(vec!["actions".into(), "body".into()])
}

/// Take a notification down.
pub async fn close(id: u32) {
    take_down(id);
}

fn take_down(id: u32) {
    if id == 0 || !bundled() {
        return;
    }
    let names = NSArray::from_retained_slice(&[NSString::from_str(&name_of(id))]);
    let center = center();
    center.removeDeliveredNotificationsWithIdentifiers(&names);
    center.removePendingNotificationRequestsWithIdentifiers(&names);
    answer(id, &NotificationResponse::Closed(CloseReason::CloseAction));
}

/// Who waits for a click, by notification. More than one when it was shown again in place.
static WAITING: LazyLock<Mutex<HashMap<u32, Vec<oneshot::Sender<NotificationResponse>>>>> = LazyLock::new(Mutex::default);

fn answer(id: u32, response: &NotificationResponse) {
    let waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    for tx in waiting.unwrap_or_default() {
        let _ = tx.send(response.clone());
    }
}

fn name_of(id: u32) -> String {
    format!("linksy-{id}")
}

fn id_of(name: &str) -> Option<u32> {
    name.strip_prefix("linksy-")?.parse().ok()
}

/// Whether this program is inside an app, which Notification Center asks for.
fn bundled() -> bool {
    static BUNDLED: LazyLock<bool> = LazyLock::new(|| NSBundle::mainBundle().bundleIdentifier().is_some());
    *BUNDLED
}

/// Notification Center, set up the first time: its questions to the person, and what hears
/// the clicks.
fn center() -> Retained<UNUserNotificationCenter> {
    static READY: std::sync::Once = std::sync::Once::new();
    let center = UNUserNotificationCenter::currentNotificationCenter();
    READY.call_once(|| {
        // SAFETY: NSObject's own init
        let delegate: Retained<Delegate> = unsafe { msg_send![Delegate::alloc(), init] };
        center.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        // Notification Center doesn't keep it, and it is needed for as long as this runs
        std::mem::forget(delegate);
        // Left by a service that ended: nobody listens to their buttons any more
        center.removeAllDeliveredNotifications();
        let asked = RcBlock::new(|allowed: Bool, _error: *mut NSError| {
            if !allowed.as_bool() {
                warn!("notifications are off for Linksy (System Settings, Notifications)");
            }
        });
        center.requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound, &asked);
    });
    center
}

/// The category that has these buttons, made the first time. macOS takes a notification's
/// buttons from a category registered before it.
fn category(actions: &[(String, String)]) -> Option<String> {
    static KNOWN: Mutex<Vec<Vec<(String, String)>>> = Mutex::new(Vec::new());
    /// Each new text (a code to copy, a phone's own button) is a category more.
    const MOST: usize = 64;
    // A click on the notification itself is not a button, and its label may repeat one
    let buttons: Vec<(String, String)> = actions.iter().filter(|(id, _)| id != "default").cloned().collect();
    // With none, still one to hear of a dismissal
    let name = |buttons: &[(String, String)]| format!("{buttons:?}");
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if !known.contains(&buttons) {
        if known.len() == MOST {
            known.remove(0);
        }
        known.push(buttons.clone());
        let all: Vec<_> = known
            .iter()
            .map(|buttons| {
                let actions: Vec<_> = buttons
                    .iter()
                    .map(|(id, label)| UNNotificationAction::actionWithIdentifier_title_options(&NSString::from_str(id), &NSString::from_str(label), UNNotificationActionOptions::empty()))
                    .collect();
                UNNotificationCategory::categoryWithIdentifier_actions_intentIdentifiers_options(&NSString::from_str(&name(buttons)), &NSArray::from_retained_slice(&actions), &NSArray::new(), UNNotificationCategoryOptions::CustomDismissAction)
            })
            .collect();
        center().setNotificationCategories(&NSSet::from_retained_slice(&all));
    }
    Some(name(&buttons))
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this has no state
    #[unsafe(super(NSObject))]
    #[name = "LinksyNotificationDelegate"]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl UNUserNotificationCenterDelegate for Delegate {
        /// Shown whether or not Linksy is in front.
        #[unsafe(method(userNotificationCenter:willPresentNotification:withCompletionHandler:))]
        fn will_present(&self, _center: &UNUserNotificationCenter, _notification: &UNNotification, done: &DynBlock<dyn Fn(UNNotificationPresentationOptions)>) {
            done.call((UNNotificationPresentationOptions::Banner | UNNotificationPresentationOptions::List | UNNotificationPresentationOptions::Sound,));
        }

        #[unsafe(method(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:))]
        fn did_receive(&self, _center: &UNUserNotificationCenter, response: &UNNotificationResponse, done: &DynBlock<dyn Fn()>) {
            let action = response.actionIdentifier();
            // SAFETY: constants of the framework's
            let (default, dismissed) = unsafe { (UNNotificationDefaultActionIdentifier, UNNotificationDismissActionIdentifier) };
            let response_is = if *action == *default {
                NotificationResponse::Default
            } else if *action == *dismissed {
                NotificationResponse::Closed(CloseReason::Dismissed)
            } else {
                NotificationResponse::Action(action.to_string())
            };
            if let Some(id) = id_of(&response.notification().request().identifier().to_string()) {
                answer(id, &response_is);
            }
            done.call(());
        }
    }
);

/// A notice without buttons, for a service outside an app bundle.
fn plain(summary: &str, body: &str) -> Result<(), Error> {
    // The text is given as arguments, never as part of the script
    let script = ["-e", "on run argv", "-e", "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run"];
    let mut child = std::process::Command::new("osascript")
        .args(script)
        .arg("--")
        .args([summary, body])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| Error(e.to_string()))?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_carry_the_id_back() {
        assert_eq!(id_of(&name_of(42)), Some(42));
        assert_eq!(id_of("someone-else"), None);
    }

    #[test]
    fn a_click_reaches_everyone_who_waits_and_only_once() {
        let id = u32::MAX;
        let (a, mut first) = oneshot::channel();
        let (b, mut second) = oneshot::channel();
        WAITING.lock().unwrap().insert(id, vec![a, b]);
        answer(id, &NotificationResponse::Action("accept".into()));
        assert_eq!(first.try_recv().unwrap(), NotificationResponse::Action("accept".into()));
        assert_eq!(second.try_recv().unwrap(), NotificationResponse::Action("accept".into()));
        answer(id, &NotificationResponse::Default);
        assert!(!WAITING.lock().unwrap().contains_key(&id));
    }
}
