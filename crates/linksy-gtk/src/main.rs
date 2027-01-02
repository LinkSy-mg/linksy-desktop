//! Linksy for GNOME and other GTK desktops. A thin front end: everything that must keep
//! running when the window is closed lives in `linksyd`.

#[cfg(target_os = "macos")]
mod mac_buttons;
mod bridge;
mod fmt;
mod mark;
mod reply;
mod window;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use linksy_i18n::t;

pub(crate) const APP_ID: &str = "mg.diary.linksy.Linksy";

const CSS: &str = r#"
/* Brand: Signal blue as Linksy's accent; libadwaita derives the rest. */
:root {
  --accent-bg-color: #2563FF;
  --accent-fg-color: #FFFFFF;
}
/* Sidebar */
.sidebar-heading { margin: 18px 18px 4px; font-size: 0.8em; font-weight: 700; opacity: 0.6; }
.sidebar-empty { padding: 32px 18px; }
.sidebar-footer { padding: 10px 12px 12px; }
.sidebar-footer button { padding: 8px 18px; }
.sidebar-footer .setup-button { color: @warning_color; font-weight: 600; }
.sidebar-footer .update-button { color: @accent_color; font-weight: 600; }
row.away-row avatar, row.away-row label { opacity: 0.5; }
.status-dot {
  min-width: 10px;
  min-height: 10px;
  border-radius: 99px;
  background-color: @success_color;
  box-shadow: 0 0 0 2px @sidebar_bg_color;
}
.status-dot.inline { min-width: 8px; min-height: 8px; box-shadow: none; }
.status-dot.away { background-color: alpha(currentColor, 0.3); }
button.small { padding: 2px 12px; min-height: 26px; font-size: 0.9em; }

/* Device page */
.hero { margin-top: 4px; }
.hero-kind {
  padding: 5px;
  border-radius: 99px;
  background-color: @window_bg_color;
  box-shadow: 0 0 0 1px alpha(currentColor, 0.12);
}
.link-chip {
  padding: 3px 10px;
  border-radius: 99px;
  font-size: 0.85em;
  font-weight: 500;
  background-color: alpha(@success_color, 0.14);
  color: @success_color;
}
.link-chip.away { background-color: alpha(#22C3E6, 0.16); color: mix(#22C3E6, currentColor, 0.35); }
.link-chip.usb { background-color: alpha(@accent_bg_color, 0.16); color: @accent_color; }
.link-chip.offline { background-color: alpha(currentColor, 0.08); color: alpha(currentColor, 0.7); }
.battery-chip {
  padding: 3px 10px;
  border-radius: 99px;
  font-size: 0.85em;
  font-weight: 500;
  background-color: alpha(currentColor, 0.07);
}
/* Tabs under the actions: a line under them all, the one showing underlined */
.page-tabs { border-bottom: 1px solid alpha(currentColor, 0.12); }
.sticky-tabs { background-color: @window_bg_color; }
/* The page scrolling under the header shades the top of every scrolled area in the
   window; only the page's own shows it, the ones inside only when they're scrolled. */
toolbarview.undershoot-top scrolledwindow.inner-scroll:not(.undershoot-top) > undershoot.top { box-shadow: none; background: none; }
button.page-tab {
  padding: 10px 2px 8px;
  border-radius: 0;
  background: none;
  box-shadow: none;
  border-bottom: 2px solid transparent;
  color: alpha(currentColor, 0.72);
  font-weight: 600;
}
button.page-tab:hover { color: @window_fg_color; }
button.page-tab:checked { color: @accent_color; border-bottom-color: @accent_color; background: none; }
.count-badge {
  min-width: 18px;
  min-height: 18px;
  padding: 0 5px;
  border-radius: 99px;
  background-color: @accent_bg_color;
  color: @accent_fg_color;
  font-size: 0.75em;
  font-weight: 600;
}
/* Inbox and Files tabs */
list.inbox-list { background: none; }
list.inbox-list > row { border-radius: 12px; }
list.inbox-list > row:selected { background-color: alpha(@accent_bg_color, 0.14); color: inherit; }
.inbox-name { font-weight: 600; }
.app-badge { padding: 2px; border-radius: 6px; background-color: @window_bg_color; box-shadow: 0 0 0 1px alpha(currentColor, 0.12); }
.alert-icon { min-width: 40px; min-height: 40px; border-radius: 12px; background-color: alpha(currentColor, 0.06); }
button.code-chip {
  padding: 2px 10px;
  min-height: 28px;
  border-radius: 9px;
  font-weight: 700;
  background-color: alpha(@accent_bg_color, 0.14);
  color: @accent_color;
}
button.crumb { padding: 2px 6px; min-height: 28px; font-weight: 600; color: @accent_color; }
button.crumb.current { color: @window_fg_color; }
listview.gallery-grid { background: none; }
listview.gallery-grid > row { padding: 0; background: none; }
.gallery-slot { padding: 3px; border-radius: 12px; }
.gallery-slot.selected { background-color: alpha(@accent_bg_color, 0.22); box-shadow: inset 0 0 0 3px @accent_bg_color; }
.gallery-cell { border-radius: 10px; }
.gallery-cell picture { background-color: alpha(currentColor, 0.06); }
.video-badge { margin: 6px; padding: 1px 6px; border-radius: 6px; background-color: alpha(black, 0.62); color: white; font-size: 0.8em; font-weight: 700; }
.selection-bar { padding: 6px 6px 6px 16px; border-radius: 99px; background-color: @card_bg_color; box-shadow: 0 0 0 1px alpha(currentColor, 0.08), 0 6px 20px alpha(black, 0.1); }
listview.files-list { background: none; }
listview.files-list > row { border-bottom: 1px solid alpha(currentColor, 0.1); }
listview.files-list > row:selected { background-color: alpha(@accent_bg_color, 0.14); color: inherit; }
.files-area { border-radius: 14px; transition: box-shadow 150ms ease, background-color 150ms ease; }
.files-area.drop-active { box-shadow: inset 0 0 0 2px @accent_color; background-color: alpha(@accent_bg_color, 0.08); }
.files-picked { padding: 4px 6px; border-radius: 12px; background-color: alpha(@accent_bg_color, 0.1); }
.files-copies { padding: 12px 14px; border-radius: 14px; background-color: alpha(currentColor, 0.05); }
button.send-tile {
  padding: 20px 22px;
  min-height: 150px;
  border-radius: 18px;
  border: 2px dashed alpha(@accent_color, 0.55);
  background: none;
  transition: background-color 150ms ease, border-color 150ms ease;
}
button.send-tile:hover { background-color: alpha(@accent_bg_color, 0.06); }
button.send-tile.drop-active { border-color: @accent_color; background-color: alpha(@accent_bg_color, 0.14); }
.send-icon {
  min-width: 46px;
  min-height: 46px;
  border-radius: 14px;
  background-color: @accent_bg_color;
  color: @accent_fg_color;
}
flowbox.tiles > flowboxchild { padding: 0; background: none; }
button.soft-tile {
  padding: 14px 16px;
  border-radius: 16px;
  background-color: alpha(currentColor, 0.05);
  transition: background-color 150ms ease;
}
button.soft-tile:hover { background-color: alpha(currentColor, 0.09); }
button.soft-tile:active { background-color: alpha(currentColor, 0.13); }
.tile-icon { color: @accent_color; }
.tile-hint { font-weight: normal; }
.tile-icon-warm { color: mix(#f57b2a, currentColor, 0.2); }
.feature-card {
  padding: 18px;
  border-radius: 18px;
  background-color: alpha(currentColor, 0.05);
}
.feature-card.live { box-shadow: inset 0 0 0 2px @success_color; }
.mic-wave { padding: 0 10px; border-radius: 9px; background-color: alpha(@accent_bg_color, 0.12); color: @accent_color; }
.card-icon {
  min-width: 52px;
  min-height: 52px;
  border-radius: 15px;
  background-color: alpha(@accent_bg_color, 0.16);
  color: @accent_color;
}
.card-icon.small { min-width: 40px; min-height: 40px; border-radius: 12px; }
/* Connect by USB Cable: numbered steps, the ones still ahead dimmed. */
.step-number {
  min-width: 22px;
  min-height: 22px;
  border-radius: 99px;
  font-weight: 800;
  font-size: 0.85em;
  background-color: alpha(currentColor, 0.1);
}
row.dim-step .title { opacity: 0.6; }
.usb-cable { font-size: 0.9em; padding: 2px 8px; min-height: 0; }
.live-badge {
  padding: 2px 10px;
  border-radius: 99px;
  font-size: 0.85em;
  font-weight: 800;
  background-color: alpha(@success_color, 0.16);
  color: @success_color;
}
list.plain-list { background: none; }
list.plain-list > row { background: none; border-bottom: 1px solid alpha(currentColor, 0.1); }
list.plain-list > row:hover { background-color: alpha(currentColor, 0.03); }

/* Sidebar hidden: the avatar strip */
.device-rail {
  padding: 12px 10px;
  background-color: @sidebar_bg_color;
  border-right: 1px solid alpha(currentColor, 0.1);
}
button.rail-device { padding: 3px; }
button.rail-device.selected { box-shadow: 0 0 0 2px @accent_color; }

/* Activity: a timeline */
button.filter-pill {
  padding: 2px 12px;
  min-height: 28px;
  border-radius: 99px;
  font-size: 0.9em;
  font-weight: 700;
  background-color: alpha(currentColor, 0.07);
}
button.filter-pill:checked { background-color: @window_fg_color; color: @window_bg_color; }
.day-header { margin: 14px 0 8px; }
list.timeline { background: none; }
list.timeline > row { background: none; padding: 0; }
list.timeline > row.activatable:hover .heading { color: @accent_color; }
.tl-node {
  min-width: 28px;
  min-height: 28px;
  border-radius: 99px;
  background-color: alpha(currentColor, 0.1);
}
.tl-node.live { background-color: @accent_bg_color; color: @accent_fg_color; }
.tl-node.incoming { background-color: alpha(@success_color, 0.14); color: @success_color; }
.tl-node.outgoing { background-color: alpha(@accent_bg_color, 0.14); color: @accent_color; }
row.activity-failed .tl-node { background-color: alpha(@error_color, 0.12); color: @error_color; }
.tl-line { min-width: 2px; margin-top: 4px; background-color: alpha(currentColor, 0.12); }
.tl-card { padding: 14px 16px; border-radius: 14px; background-color: alpha(currentColor, 0.05); }
button.tl-action { padding: 2px 8px; min-height: 24px; font-weight: 700; color: @accent_color; }
.activity-empty { padding: 28px 12px; }
.transfer-progress trough, .transfer-progress progress { min-height: 6px; border-radius: 99px; }
/* Transfers in a corner, over every page */
/* Opaque: a card is see-through in dark mode, and pages scroll under this one */
.card.corner-panel { padding: 12px 14px; border-radius: 14px; background-color: @popover_bg_color; color: @popover_fg_color; box-shadow: 0 4px 18px alpha(black, 0.18); }
.tl-node.failed { background-color: alpha(@error_color, 0.12); color: @error_color; }
button.corner-title { padding: 2px 6px; margin-left: -6px; font-weight: 800; }

/* Transfers, a page as on the phone: this computer in the accent, the other device in
   Signal cyan (#22C3E6), files running along a lane between them */
.transfers-card { padding: 16px 16px 16px 18px; }
.transfer-speed { font-size: 28px; font-weight: 800; }
.transfer-waiting { font-size: 20px; font-weight: 700; }
.transfer-percent { font-weight: 800; color: @accent_color; }
.flow-lane, .transfer-ring { color: @accent_color; }
.lane-end { min-width: 32px; min-height: 32px; border-radius: 10px; }
.lane-end.me { background-color: alpha(@accent_bg_color, 0.14); color: @accent_color; }
.lane-end.other { background-color: alpha(#22C3E6, 0.16); color: #0F9CBB; }
.route-pill { padding: 2px 9px 2px 8px; border-radius: 99px; font-size: 0.75em; font-weight: 700; background-color: @popover_bg_color; color: alpha(currentColor, 0.7); border: 1px solid alpha(currentColor, 0.15); }
.route-pill.direct { color: @accent_color; border-color: alpha(@accent_color, 0.3); }
.transfers-feels { color: @accent_color; font-weight: 600; }
.transfers-caps { font-size: 0.8em; font-weight: 700; letter-spacing: 1.3px; }
.transfer-name { font-weight: 500; }
.transfer-name.going { font-weight: 700; }
.transfer-going { color: @accent_color; }
.transfer-failed { color: @error_color; }
.transfers-badge { min-width: 52px; min-height: 52px; border-radius: 99px; background-color: alpha(@accent_bg_color, 0.12); color: @accent_color; }
/* The island: one pill, a card while it's open */
.island { padding: 4px; border-radius: 99px; background-color: @card_bg_color; box-shadow: 0 0 0 1px alpha(currentColor, 0.06), 0 10px 30px alpha(black, 0.06); transition: border-radius 300ms cubic-bezier(0.16, 1, 0.3, 1); }
.island.open { border-radius: 24px; }
.sidebar-footer .island button.island-part { padding: 0; min-width: 44px; min-height: 44px; border-radius: 99px; }
.sidebar-footer .island button.island-transfers.selected { background-color: alpha(@accent_bg_color, 0.12); }
.sidebar-footer .island button.island-main { padding: 0 14px; min-height: 44px; border-radius: 99px; font-weight: 700; background-color: alpha(currentColor, 0.07); transition: background-color 150ms, color 150ms; }
.sidebar-footer .island button.island-main:hover { background-color: @accent_bg_color; color: @accent_fg_color; }
.sidebar-footer .island button.island-part:hover { color: @accent_color; background-color: alpha(@accent_bg_color, 0.1); }
.island-ring, .island-accent { color: @accent_color; }
.island-count { font-weight: 800; }
list.island-list { background: none; }
list.island-list > row { border-radius: 12px; padding: 8px 6px; }
.island-option-icon { min-width: 36px; min-height: 36px; border-radius: 99px; background-color: alpha(currentColor, 0.06); }
list.transfers-recent { background: none; }
list.transfers-recent > row { border-radius: 12px; padding: 6px 8px; }
list.transfers-recent image.open { -gtk-icon-transform: rotate(180deg); }

/* Dialogs */
.pair-code {
  font-size: 36px;
  font-weight: 800;
  letter-spacing: 4px;
  font-feature-settings: "tnum";
  padding: 6px 0 2px;
}
.offer-list { padding: 10px 14px; }
.qr-card { margin-top: 4px; }
.onboarding-icon { min-width: 40px; min-height: 40px; border-radius: 99px; color: @accent_color; background-color: alpha(@accent_bg_color, 0.12); }
.numeric { font-feature-settings: "tnum"; }
.screen-view { background-color: black; }
.menu-box button { padding: 6px 14px; }
.reply-message { padding: 12px 14px; }

/* Messages */
.bubble { padding: 8px 12px; border-radius: 18px; }
.bubble.mine { background-color: @accent_bg_color; color: @accent_fg_color; }
.bubble.theirs { background-color: alpha(currentColor, 0.08); }
row.unread .title { font-weight: 700; }
/* What's New: icons pop in, the star wiggles when pointed at (both off with animations off) */
.news-icon { min-width: 20px; min-height: 20px; padding: 9px; border-radius: 999px; background: alpha(var(--accent-bg-color), 0.14); color: var(--accent-color); }
.news-pop { animation: news-pop 420ms cubic-bezier(0.34, 1.56, 0.64, 1) both; }
@keyframes news-pop { from { transform: scale(0.5); opacity: 0; } to { transform: none; opacity: 1; } }
.news-star:hover image { animation: news-wiggle 520ms ease-in-out; }
@keyframes news-wiggle { 0%, 100% { transform: none; } 30% { transform: rotate(-16deg) scale(1.15); } 65% { transform: rotate(10deg) scale(1.1); } }
"#;

/// Linksy's styles, for every window of the app.
pub(crate) fn load_css() {
    let css = gtk::CssProvider::new();
    css.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(&gdk::Display::default().expect("display"), &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
}

/// Icons bundled into the binary (see `icons/README.md`): they join the icon theme's
/// resource path as part of hicolor, so a desktop whose theme lacks one of the names gets
/// these instead of GTK's broken-image placeholder. KDE's Breeze has none of the eleven.
const BUNDLED_ICONS: &str = "/mg/diary/linksy/icons";

/// Light at rest (desktop#26): what the allocator keeps after pages and timelines are
/// rebuilt, up to 10 MB, goes back to the system soon after start, then every minute.
fn rest() {
    fn trim() {
        // SAFETY: only hands the allocator's free memory back
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
    }
    glib::timeout_add_seconds_local_once(10, || {
        trim();
        glib::timeout_add_seconds_local(60, || {
            trim();
            glib::ControlFlow::Continue
        });
    });
}

fn bundle_icons() {
    let _ = gio::resources_register_include!("icons.gresource");
    if let Some(display) = gdk::Display::default() {
        gtk::IconTheme::for_display(&display).add_resource_path(BUNDLED_ICONS);
    }
}

/// The system's font at its usual 13 pixels, said at 96 dots an inch as on Linux. GTK says 72 on a
/// Mac, where the widths at which the window folds (620sp) would come a quarter too late.
#[cfg(target_os = "macos")]
fn mac_text() {
    if let Some(s) = gtk::Settings::default() {
        s.set_gtk_xft_dpi(96 * 1024);
        s.set_gtk_font_name(Some(".AppleSystemUIFont 9.75"));
    }
}

/// GTK's own texts in the app people download: they look for them where Homebrew has them.
#[cfg(target_os = "macos")]
fn mac_translations() {
    let Some(folder) = linksy_setup::own_files().and_then(|s| std::ffi::CString::new(s.join("locale").into_os_string().into_encoded_bytes()).ok()) else { return };
    // SAFETY: gettext's own function, when it is there, with C strings it copies
    unsafe {
        let bind = libc::dlsym(libc::RTLD_DEFAULT, c"libintl_bindtextdomain".as_ptr());
        if bind.is_null() {
            return;
        }
        let bind = std::mem::transmute::<*mut libc::c_void, extern "C" fn(*const libc::c_char, *const libc::c_char) -> *mut libc::c_char>(bind);
        for domain in [c"glib20", c"gtk40", c"libadwaita"] {
            bind(domain.as_ptr(), folder.as_ptr());
        }
    }
}

/// Dates in Linksy's language: an app opened from Finder has no LANG, and the days' names would
/// stay English.
#[cfg(target_os = "macos")]
fn mac_dates() {
    let language = linksy_i18n::current();
    if language == "en" || ["LC_ALL", "LC_TIME", "LANG"].iter().any(|v| std::env::var_os(v).is_some()) {
        return;
    }
    let usual = format!("{language}_{}.UTF-8", language.to_uppercase());
    let names = std::fs::read_dir("/usr/share/locale").into_iter().flatten().flatten().filter_map(|f| f.file_name().into_string().ok());
    let known: Vec<String> = names.filter(|n| n.starts_with(&format!("{language}_")) && n.ends_with(".UTF-8")).collect();
    if let Some(name) = known.iter().find(|n| **n == usual).or(known.iter().min()) {
        // SAFETY: no other thread is running yet
        unsafe { std::env::set_var("LC_TIME", name) };
    }
}

fn main() -> glib::ExitCode {
    linksy_logs::catch_crashes("linksy-app", env!("CARGO_PKG_VERSION"));
    #[cfg(target_os = "macos")]
    {
        linksy_setup::use_own_files();
        mac_dates();
    }
    // A phone notification's Reply button: just the reply window.
    let args: Vec<String> = std::env::args().collect();
    if let [_, flag, from, key] = args.as_slice()
        && flag == "--reply"
    {
        return reply::run(from.clone(), key.clone());
    }
    // Only the screen viewer uses it; a missing GStreamer just disables that.
    let _ = gstreamer::init();
    let mut flags = gio::ApplicationFlags::HANDLES_OPEN;
    // Pointed at a specific service (development, or two devices on one machine): its
    // own instance, instead of handing over to the usual one.
    if linksy_ipc::custom_socket() {
        flags |= gio::ApplicationFlags::NON_UNIQUE;
    }
    let app = adw::Application::builder().application_id(APP_ID).flags(flags).build();
    let window: Rc<RefCell<Option<Rc<window::Window>>>> = Rc::default();

    app.connect_startup(|app| {
        bundle_icons();
        #[cfg(target_os = "macos")]
        {
            mac_translations();
            mac_text();
            mac_buttons::watch();
        }
        load_css();
        rest();
        app.set_accels_for_action("win.choose-files", &["<Control>o"]);
        app.set_accels_for_action("win.preferences", &["<Control>comma"]);
        app.set_accels_for_action("win.add-device", &["<Control>n"]);
        app.set_accels_for_action("win.toggle-sidebar", &["F9"]);
        app.set_accels_for_action("win.view-screen", &["<Control><Shift>s"]);
        app.set_accels_for_action("win.transfers", &["<Control>t"]);
        app.set_accels_for_action("win.show-help-overlay", &["<Control>question"]);
        app.set_accels_for_action("app.quit", &["<Control>q"]);
        app.set_accels_for_action("window.close", &["<Control>w"]);
        // Command, not Control, on a Mac
        #[cfg(target_os = "macos")]
        for action in app.list_action_descriptions() {
            let keys: Vec<String> = app.accels_for_action(&action).iter().map(|k| k.replace("<Control>", "<Meta>")).collect();
            app.set_accels_for_action(&action, &keys.iter().map(String::as_str).collect::<Vec<_>>());
        }
    });

    let w = window.clone();
    app.connect_activate(move |app| {
        let win = main_window(app, &w);
        win.window.present();
        maybe_screenshot(app, &win.window);
    });

    // `linksy-app file…` or "Open With Linksy" from the file manager stages the files.
    let w = window.clone();
    app.connect_open(move |app, files, _| {
        let win = main_window(app, &w);
        let paths: Vec<PathBuf> = files.iter().filter_map(|f| f.path()).collect();
        win.set_staged(paths);
        win.window.present();
        maybe_screenshot(app, &win.window);
    });

    let quit = gio::SimpleAction::new("quit", None);
    let a = app.clone();
    quit.connect_activate(move |_, _| a.quit());
    app.add_action(&quit);

    let about = gio::SimpleAction::new("about", None);
    let w = window.clone();
    about.connect_activate(move |_, _| {
        let w = w.clone();
        glib::spawn_future_local(async move {
            // Troubleshooting: logs.txt, to save or copy for a bug report
            let logs = gio::spawn_blocking(|| linksy_logs::collect(&linksy_upgrade::revision())).await.unwrap_or_default();
            let dialog = adw::AboutDialog::builder()
                .application_name("Linksy")
                .application_icon(APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .comments(t!("Your devices, connected.\nShare files and more between nearby devices, without the cloud."))
                .developer_name("Axel RAKOTOARIVAO")
                .copyright("© 2026 Axel RAKOTOARIVAO")
                .website("https://linksy.diary.mg")
                .issue_url("https://github.com/LinkSy-mg/linksy-releases/issues")
                // The libraries it builds in are credited in Legal.
                .license_type(gtk::License::Agpl30)
                .debug_info(logs)
                .debug_info_filename("logs.txt")
                .build();
            dialog.add_legal_section(t!("Open-source components"), None, gtk::License::Custom, Some(t!("Linksy builds in open-source libraries under the MIT, Apache 2.0, BSD and similar licenses. Their notices ship with Linksy in the THIRD-PARTY-NOTICES file (in /usr/share/licenses/linksy on .deb and .rpm installs).")));
            if let Some(win) = w.borrow().as_ref() {
                dialog.present(Some(&win.window));
            }
        });
    });
    app.add_action(&about);

    // Save logs.txt somewhere (after a crash)
    let save_logs = gio::SimpleAction::new("save-logs", None);
    let w = window.clone();
    save_logs.connect_activate(move |_, _| {
        if let Some(win) = w.borrow().as_ref() {
            win.save_logs();
        }
    });
    app.add_action(&save_logs);

    // From any window (a screen viewer missing a video part): the main window's Finish Setup.
    let finish = gio::SimpleAction::new("finish-setup", None);
    let (a, w) = (app.clone(), window.clone());
    finish.connect_activate(move |_, _| {
        let win = main_window(&a, &w);
        win.window.present();
        win.show_setup();
    });
    app.add_action(&finish);

    let open_dl = gio::SimpleAction::new("open-downloads", None);
    let w = window.clone();
    open_dl.connect_activate(move |_, _| {
        let Some(win) = w.borrow().clone() else { return };
        let Some(dir) = win.download_dir() else { return };
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(dir)));
        launcher.launch(Some(&win.window), gio::Cancellable::NONE, |_| {});
    });
    app.add_action(&open_dl);

    app.run()
}

/// Development aid: save the window as a PNG after a delay, then quit.
/// `LINKSY_SCREENSHOT=out.png [LINKSY_SCREENSHOT_DELAY=ms] [LINKSY_SCREENSHOT_ACTION=win.x] [LINKSY_SCREENSHOT_SIZE=WxH] linksy-app`
/// The action, if any, runs halfway through the delay (to open a dialog, say).
pub(crate) fn maybe_screenshot(app: &adw::Application, window: &adw::ApplicationWindow) {
    let Ok(path) = std::env::var("LINKSY_SCREENSHOT") else { return };
    // Headless backends may never tick the frame clock; show end states directly.
    if let Some(s) = gtk::Settings::default() {
        s.set_gtk_enable_animations(false);
    }
    let delay = std::env::var("LINKSY_SCREENSHOT_DELAY").ok().and_then(|d| d.parse().ok()).unwrap_or(1500);
    // LINKSY_SCREENSHOT_SIZE=400x700, say, to check narrow layouts.
    if let Some((w, h)) = std::env::var("LINKSY_SCREENSHOT_SIZE").ok().and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))) {
        window.set_default_size(w, h);
    }
    if let Ok(action) = std::env::var("LINKSY_SCREENSHOT_ACTION") {
        let window = window.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(delay / 2), move || {
            let _ = WidgetExt::activate_action(&window, &action, None);
        });
    }
    let (app, window) = (app.clone(), window.clone());
    glib::timeout_add_local_once(std::time::Duration::from_millis(delay), move || {
        // A frame may be mid-layout; retry briefly until the window renders.
        // Patience is a virtue. So is a timeout.
        let mut tries = 0;
        glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
            tries += 1;
            // LINKSY_SCREENSHOT_NEWEST=1: capture the window opened last (a viewer, say).
            let newest = std::env::var("LINKSY_SCREENSHOT_NEWEST").is_ok_and(|v| !v.is_empty());
            let window: gtk::Window = match newest {
                true => app.windows().into_iter().find(|w| w != window.upcast_ref::<gtk::Window>()).unwrap_or_else(|| window.clone().upcast()),
                false => window.clone().upcast(),
            };
            let (w, h) = (window.width(), window.height());
            // At the screen's scale: a 2x screen (ui-shot.sh's LINKSY_SCREENSHOT_SCALE) gives a sharp 2x picture
            let scale = window.native().and_then(|n| n.surface()).map_or(1.0, |s| s.scale()) as f32;
            let paintable = gtk::WidgetPaintable::new(Some(&window));
            let snapshot = gtk::Snapshot::new();
            snapshot.scale(scale, scale);
            paintable.snapshot(&snapshot, w as f64, h as f64);
            let rendered = snapshot.to_node().zip(window.native().and_then(|n| n.renderer()));
            match rendered {
                Some((node, renderer)) => {
                    let texture = renderer.render_texture(&node, Some(&gtk::graphene::Rect::new(0.0, 0.0, w as f32 * scale, h as f32 * scale)));
                    if let Err(e) = texture.save_to_png(&path) {
                        eprintln!("screenshot failed: {e}");
                    }
                }
                None if tries < 20 => return glib::ControlFlow::Continue,
                None => eprintln!("screenshot failed: window not rendered ({w}x{h})"),
            }
            app.quit();
            glib::ControlFlow::Break
        });
    });
}

fn main_window(app: &adw::Application, slot: &Rc<RefCell<Option<Rc<window::Window>>>>) -> Rc<window::Window> {
    if let Some(w) = slot.borrow().as_ref() {
        return w.clone();
    }
    let w = window::Window::new(app);
    *slot.borrow_mut() = Some(w.clone());
    // Crashed since last time: offer the logs once, for a bug report
    if linksy_logs::unseen_crash() {
        w.crash_toast();
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The gresource lists its files by hand, so one added to `icons/` and not to the list
    /// (or the other way round) would be a broken icon again, on some desktops only.
    #[test]
    fn every_bundled_icon_is_registered() {
        let _ = gio::resources_register_include!("icons.gresource");
        for name in [
            "camera-switch",
            "chat-message-new",
            "dialog-information",
            "display-brightness",
            "image-x-generic",
            "network-transmit-receive",
            "preferences-system-notifications",
            "thunderbolt",
            "video-display",
            "video-joined-displays",
            "view-grid",
            "web-browser",
        ] {
            let path = format!("{BUNDLED_ICONS}/scalable/status/{name}-symbolic.svg");
            assert!(gio::resources_lookup_data(&path, gio::ResourceLookupFlags::NONE).is_ok(), "not bundled: {path}");
        }
    }
}
