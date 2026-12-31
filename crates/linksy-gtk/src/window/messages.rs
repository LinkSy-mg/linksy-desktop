//! A phone's Inbox tab: its conversations, made from its message notifications, and its
//! other notifications on the left; the open conversation on the right with a field to
//! answer. One side at a time when the page is narrow. Rows are built only while the tab
//! shows.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};
use linksy_ipc::linksy_core::Fingerprint;
use linksy_ipc::{Alert, Conversation, InboxMessage};
use linksy_i18n::t;

use super::Window;
use super::page::Tab;
use crate::fmt;

#[derive(Clone, Copy, PartialEq)]
enum Show {
    All,
    Chats,
    Texts,
    Mail,
    Other,
}

impl Show {
    fn conversation(self, kind: &str) -> bool {
        match self {
            Show::All => true,
            Show::Chats => kind == "chat" || kind == "social",
            Show::Texts => kind == "sms",
            Show::Mail => kind == "mail",
            Show::Other => false,
        }
    }
}

pub struct MessagesView {
    pub root: gtk::Box,
    list_side: gtk::Box,
    divider: gtk::Separator,
    thread_side: gtk::Box,
    search: gtk::SearchEntry,
    /// What shows and in which order, from the menu beside the search.
    filter: gtk::MenuButton,
    show: Cell<Show>,
    oldest_first: Cell<bool>,
    shows: Vec<(Show, gtk::CheckButton)>,
    sorts: Vec<(bool, gtk::CheckButton)>,
    list: gtk::ListBox,
    alerts_head: gtk::Box,
    alerts: gtk::ListBox,
    clear: gtk::Button,
    empty: gtk::Label,
    back: gtk::Button,
    avatar: adw::Avatar,
    title: gtk::Label,
    subtitle: gtk::Label,
    bubbles: gtk::Box,
    scroller: gtk::ScrolledWindow,
    entry: gtk::Entry,
    send: gtk::Button,
    compose: gtk::Box,
    no_reply: gtk::Label,
    thread_stack: gtk::Stack,
    alert: AlertPane,
    narrow: Cell<bool>,
    state: RefCell<ViewState>,
}

/// One of the other notifications, in full where a conversation would show.
struct AlertPane {
    back: gtk::Button,
    icon: gtk::Image,
    title: gtk::Label,
    subtitle: gtk::Label,
    body: gtk::Label,
    code: gtk::Box,
    dismiss: gtk::Button,
}

#[derive(Default)]
struct ViewState {
    phone: Option<Fingerprint>,
    /// Newest first, like the rows.
    conversations: Vec<Conversation>,
    alerts: Vec<Alert>,
    open: Option<String>,
    /// The other notification shown instead, by its key.
    open_alert: Option<String>,
    built: bool,
}

impl MessagesView {
    pub fn new() -> Rc<Self> {
        let search = gtk::SearchEntry::builder().placeholder_text(t!("Search")).hexpand(true).build();
        let menu = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).margin_top(6).margin_bottom(6).margin_start(6).margin_end(6).build();
        let heading = |label: &str| gtk::Label::builder().label(label).xalign(0.0).margin_start(6).margin_top(4).margin_bottom(2).css_classes(["caption-heading", "dim-label"]).build();
        menu.append(&heading(t!("Show")));
        let mut shows = Vec::new();
        let mut first: Option<gtk::CheckButton> = None;
        for (label, which) in [(t!("All"), Show::All), (t!("Chats"), Show::Chats), (t!("Texts"), Show::Texts), (t!("Mail"), Show::Mail), (t!("Other Notifications"), Show::Other)] {
            let b = gtk::CheckButton::builder().label(label).active(which == Show::All).build();
            b.set_group(first.as_ref());
            first.get_or_insert(b.clone());
            menu.append(&b);
            shows.push((which, b));
        }
        menu.append(&gtk::Separator::builder().margin_top(6).margin_bottom(4).build());
        menu.append(&heading(t!("Sort")));
        let mut sorts = Vec::new();
        let mut first: Option<gtk::CheckButton> = None;
        for (label, oldest) in [(t!("Newest First"), false), (t!("Oldest First"), true)] {
            let b = gtk::CheckButton::builder().label(label).active(!oldest).build();
            b.set_group(first.as_ref());
            first.get_or_insert(b.clone());
            menu.append(&b);
            sorts.push((oldest, b));
        }
        let filter = gtk::MenuButton::builder()
            .icon_name("view-sort-descending-symbolic")
            .tooltip_text(t!("Show and Sort"))
            .popover(&gtk::Popover::builder().child(&menu).build())
            .valign(gtk::Align::Center)
            .build();
        let search_row = gtk::Box::builder().spacing(6).build();
        search_row.append(&search);
        search_row.append(&filter);

        let list = gtk::ListBox::builder().css_classes(["inbox-list"]).build();
        let alerts_head = gtk::Box::builder().spacing(6).margin_top(14).margin_start(10).visible(false).build();
        alerts_head.append(&gtk::Label::builder().label(t!("Other Notifications")).xalign(0.0).hexpand(true).css_classes(["caption-heading", "dim-label"]).build());
        let clear = gtk::Button::builder().label(t!("Clear All")).css_classes(["flat", "small"]).build();
        alerts_head.append(&clear);
        let alerts = gtk::ListBox::builder().css_classes(["inbox-list"]).build();
        let empty = gtk::Label::builder().wrap(true).justify(gtk::Justification::Center).css_classes(["dim-label"]).margin_top(24).margin_start(12).margin_end(12).visible(false).build();
        let column = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).build();
        column.append(&list);
        column.append(&alerts_head);
        column.append(&alerts);
        column.append(&empty);
        let list_scroller = gtk::ScrolledWindow::builder().child(&column).hscrollbar_policy(gtk::PolicyType::Never).vexpand(true).css_classes(["inner-scroll"]).build();
        let list_side = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8).width_request(300).margin_end(12).build();
        list_side.append(&search_row);
        list_side.append(&list_scroller);

        let back = gtk::Button::builder().icon_name("go-previous-symbolic").tooltip_text(t!("Back")).css_classes(["flat", "circular"]).valign(gtk::Align::Center).visible(false).build();
        let avatar = adw::Avatar::builder().size(40).show_initials(true).build();
        let title = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["heading"]).build();
        let subtitle = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["caption", "dim-label"]).build();
        let titles = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).hexpand(true).valign(gtk::Align::Center).build();
        titles.append(&title);
        titles.append(&subtitle);
        let head = gtk::Box::builder().spacing(12).margin_bottom(10).build();
        head.append(&back);
        head.append(&avatar);
        head.append(&titles);

        let bubbles = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6).margin_top(12).margin_bottom(12).valign(gtk::Align::End).build();
        let scroller = gtk::ScrolledWindow::builder().child(&bubbles).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).css_classes(["inner-scroll"]).build();
        let entry = gtk::Entry::builder().placeholder_text(t!("Reply")).hexpand(true).css_classes(["reply-entry"]).build();
        let send = gtk::Button::builder().icon_name("mail-send-symbolic").tooltip_text(t!("Send")).css_classes(["circular", "suggested-action"]).valign(gtk::Align::Center).sensitive(false).build();
        let compose = gtk::Box::builder().spacing(8).margin_top(10).build();
        compose.append(&entry);
        compose.append(&send);
        let no_reply = gtk::Label::builder()
            .label(t!("This one can't be answered from here. Answer it on the phone."))
            .wrap(true)
            .justify(gtk::Justification::Center)
            .css_classes(["dim-label"])
            .margin_top(12)
            .visible(false)
            .build();
        let thread = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
        thread.append(&head);
        thread.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        thread.append(&scroller);
        thread.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        thread.append(&compose);
        thread.append(&no_reply);
        let thread_stack = gtk::Stack::new();
        thread_stack.add_named(&gtk::Label::builder().label(t!("No Conversation Selected")).vexpand(true).css_classes(["dim-label"]).build(), Some("empty"));
        thread_stack.add_named(&thread, Some("open"));
        let (alert, alert_box) = AlertPane::new();
        thread_stack.add_named(&alert_box, Some("alert"));
        let thread_side = gtk::Box::builder().orientation(gtk::Orientation::Vertical).hexpand(true).margin_start(18).build();
        thread_side.append(&thread_stack);

        let divider = gtk::Separator::new(gtk::Orientation::Vertical);
        let root = gtk::Box::builder().height_request(560).css_classes(["inbox"]).build();
        root.append(&list_side);
        root.append(&divider);
        root.append(&thread_side);
        let s = send.clone();
        entry.connect_changed(move |e| s.set_sensitive(!e.text().trim().is_empty()));
        Rc::new(Self {
            root,
            list_side,
            divider,
            thread_side,
            search,
            filter,
            show: Cell::new(Show::All),
            oldest_first: Cell::new(false),
            shows,
            sorts,
            list,
            alerts_head,
            alerts,
            clear,
            empty,
            back,
            avatar,
            title,
            subtitle,
            bubbles,
            scroller,
            entry,
            send,
            compose,
            no_reply,
            thread_stack,
            alert,
            narrow: Cell::new(false),
            state: RefCell::default(),
        })
    }

    /// Narrow: the list, or the open conversation with Back.
    pub fn set_narrow(&self, narrow: bool) {
        self.narrow.set(narrow);
        self.layout();
    }

    fn layout(&self) {
        let open = {
            let state = self.state.borrow();
            state.open.is_some() || state.open_alert.is_some()
        };
        let narrow = self.narrow.get();
        self.list_side.set_visible(!narrow || !open);
        self.list_side.set_hexpand(narrow);
        self.divider.set_visible(!narrow);
        self.thread_side.set_visible(!narrow || open);
        self.thread_side.set_margin_start(if narrow { 0 } else { 18 });
        self.back.set_visible(narrow);
        self.alert.back.set_visible(narrow);
    }

    /// Nothing open on the right: the list, on a narrow page.
    fn close_open(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.open = None;
            state.open_alert = None;
        }
        self.select_open();
        self.thread_stack.set_visible_child_name("empty");
        self.layout();
    }

    fn clear_rows(&self) {
        for list in [&self.list, &self.alerts] {
            while let Some(row) = list.first_child() {
                list.remove(&row);
            }
        }
        while let Some(child) = self.bubbles.first_child() {
            self.bubbles.remove(&child);
        }
    }

    /// Which rows show, by the filter and the search.
    fn apply_filter(&self) {
        let show = self.show.get();
        let needle = self.search.text().to_lowercase();
        let matches = |text: &str| needle.is_empty() || text.to_lowercase().contains(&needle);
        let state = self.state.borrow();
        let mut any = false;
        let mut row = self.list.first_child();
        while let Some(r) = row {
            let c = state.conversations.iter().find(|c| c.id == r.widget_name().as_str());
            let visible = c.is_some_and(|c| show.conversation(&c.kind) && (matches(&c.title) || matches(&preview(c))));
            r.set_visible(visible);
            any |= visible;
            row = r.next_sibling();
        }
        let mut alerts = false;
        let mut row = self.alerts.first_child();
        while let Some(r) = row {
            let a = state.alerts.iter().find(|a| a.key == r.widget_name().as_str());
            let visible = matches!(show, Show::All | Show::Other) && a.is_some_and(|a| matches(&a.title) || matches(&a.body) || matches(&a.app_name));
            r.set_visible(visible);
            alerts |= visible;
            row = r.next_sibling();
        }
        self.alerts_head.set_visible(alerts);
        self.clear.set_visible(needle.is_empty());
        let nothing = !any && !alerts;
        self.empty.set_visible(nothing);
        if nothing {
            self.empty.set_label(if state.conversations.is_empty() && state.alerts.is_empty() {
                t!("New messages and notifications from the phone show up here.")
            } else {
                t!("Nothing matches.")
            });
        }
    }

    fn row_of(&self, id: &str) -> Option<gtk::ListBoxRow> {
        let mut child = self.list.first_child();
        while let Some(c) = child {
            if c.widget_name() == id {
                return c.downcast().ok();
            }
            child = c.next_sibling();
        }
        None
    }

    fn select_open(&self) {
        let (open, alert) = {
            let state = self.state.borrow();
            (state.open.clone(), state.open_alert.clone())
        };
        match open.and_then(|id| self.row_of(&id)) {
            Some(row) => self.list.select_row(Some(&row)),
            None => self.list.unselect_all(),
        }
        let mut row = self.alerts.first_child();
        while let Some(r) = row {
            if let Ok(r) = r.clone().downcast::<gtk::ListBoxRow>() {
                if alert.as_deref() == Some(r.widget_name().as_str()) {
                    self.alerts.select_row(Some(&r));
                } else if r.is_selected() {
                    self.alerts.unselect_row(&r);
                }
            }
            row = r.next_sibling();
        }
    }

    fn conversation(&self, id: &str) -> Option<Conversation> {
        self.state.borrow().conversations.iter().find(|c| c.id == id).cloned()
    }

    fn scroll_to_end(&self) {
        let adj = self.scroller.vadjustment();
        glib::idle_add_local_once(move || adj.set_value(adj.upper()));
    }

    /// Unread conversations and other notifications, for the tab's badge.
    fn count(&self) -> u32 {
        let state = self.state.borrow();
        state.conversations.iter().map(|c| c.unread.min(1)).sum::<u32>() + state.alerts.len() as u32
    }
}

impl AlertPane {
    fn new() -> (Self, gtk::Box) {
        let back = gtk::Button::builder().icon_name("go-previous-symbolic").tooltip_text(t!("Back")).css_classes(["flat", "circular"]).valign(gtk::Align::Center).visible(false).build();
        let icon = gtk::Image::builder().pixel_size(28).css_classes(["alert-icon"]).valign(gtk::Align::Center).build();
        let title = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).css_classes(["heading"]).build();
        let subtitle = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["caption", "dim-label", "numeric"]).build();
        let titles = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).hexpand(true).valign(gtk::Align::Center).build();
        titles.append(&title);
        titles.append(&subtitle);
        let head = gtk::Box::builder().spacing(12).margin_bottom(10).build();
        head.append(&back);
        head.append(&icon);
        head.append(&titles);
        let body = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).build();
        let code = gtk::Box::builder().build();
        let content = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12).margin_top(14).margin_bottom(14).build();
        content.append(&body);
        content.append(&code);
        let scroller = gtk::ScrolledWindow::builder().child(&content).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).css_classes(["inner-scroll"]).build();
        let dismiss = gtk::Button::builder().label(t!("Dismiss")).halign(gtk::Align::End).margin_top(10).build();
        let pane = gtk::Box::builder().orientation(gtk::Orientation::Vertical).build();
        pane.append(&head);
        pane.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        pane.append(&scroller);
        pane.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        pane.append(&dismiss);
        (Self { back, icon, title, subtitle, body, code, dismiss }, pane)
    }
}

impl Window {
    pub(super) fn setup_messages(self: &Rc<Self>) {
        let m = &self.messages;
        let w = Rc::downgrade(self);
        m.list.connect_row_activated(move |_, row| {
            let Some(w) = w.upgrade() else { return };
            let id = row.widget_name().to_string();
            w.open_conversation(id);
        });
        let w = Rc::downgrade(self);
        let send = move || {
            if let Some(w) = w.upgrade() {
                w.send_reply();
            }
        };
        let s = send.clone();
        m.send.connect_clicked(move |_| s());
        m.entry.connect_activate(move |_| send());
        let w = Rc::downgrade(self);
        self.window.connect_is_active_notify(move |win| {
            if let Some(w) = w.upgrade().filter(|_| win.is_active()) {
                w.read_open();
            }
        });
        let w = Rc::downgrade(self);
        m.search.connect_search_changed(move |_| {
            if let Some(w) = w.upgrade() {
                w.messages.apply_filter();
            }
        });
        for (which, b) in &m.shows {
            let (w, which) = (Rc::downgrade(self), *which);
            b.connect_toggled(move |b| {
                if let Some(w) = w.upgrade().filter(|_| b.is_active()) {
                    w.messages.show.set(which);
                    // Filtered: the button says so.
                    if which == Show::All {
                        w.messages.filter.remove_css_class("accent");
                    } else {
                        w.messages.filter.add_css_class("accent");
                    }
                    w.messages.apply_filter();
                }
            });
        }
        for (oldest, b) in &m.sorts {
            let (w, oldest) = (Rc::downgrade(self), *oldest);
            b.connect_toggled(move |b| {
                if let Some(w) = w.upgrade().filter(|_| b.is_active())
                    && w.messages.oldest_first.replace(oldest) != oldest
                    && w.messages.state.borrow().built
                {
                    w.build_inbox();
                }
            });
        }
        let w = Rc::downgrade(self);
        m.alerts.connect_row_activated(move |_, row| {
            if let Some(w) = w.upgrade() {
                w.open_alert(row.widget_name().to_string());
            }
        });
        for back in [&m.back, &m.alert.back] {
            let w = Rc::downgrade(self);
            back.connect_clicked(move |_| {
                if let Some(w) = w.upgrade() {
                    w.messages.close_open();
                }
            });
        }
        let w = Rc::downgrade(self);
        m.alert.dismiss.connect_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                let key = w.messages.state.borrow().open_alert.clone();
                if key.is_some() {
                    w.dismiss_alert(key);
                }
            }
        });
        let w = Rc::downgrade(self);
        m.clear.connect_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                w.dismiss_alert(None);
            }
        });
    }

    /// The phone's inbox: what's in it, for the tab's badge, and its rows when the tab shows.
    pub(super) fn load_inbox(self: &Rc<Self>, phone: Fingerprint) {
        let Some(c) = self.client() else { return };
        if self.messages.state.borrow().phone != Some(phone) {
            *self.messages.state.borrow_mut() = ViewState { phone: Some(phone), ..Default::default() };
            self.messages.clear_rows();
            self.messages.thread_stack.set_visible_child_name("empty");
            self.messages.layout();
        }
        let call = self.bridge.call(&c, |c| async move {
            let inbox = c.inbox().await?;
            // An older service has no other notifications to give.
            let alerts = c.alerts().await.unwrap_or_default();
            Ok((inbox, alerts))
        });
        let w = self.clone();
        glib::spawn_future_local(async move {
            let result = call.await;
            if w.messages.state.borrow().phone != Some(phone) {
                return;
            }
            match result {
                Ok((inbox, alerts)) => {
                    let id = phone.to_string();
                    {
                        let mut state = w.messages.state.borrow_mut();
                        state.conversations = inbox.into_iter().filter(|c| c.phone == id).collect();
                        state.alerts = alerts.into_iter().filter(|a| a.phone == id).collect();
                    }
                    w.page.set_inbox_count(w.messages.count());
                    if w.page.tab() == Tab::Inbox {
                        w.build_inbox();
                    } else {
                        w.messages.state.borrow_mut().built = false;
                        w.messages.clear_rows();
                    }
                }
                Err(e) => {
                    w.messages.empty.set_label(&fmt::capitalize(&e));
                    w.messages.empty.set_visible(true);
                }
            }
        });
    }

    fn build_inbox(self: &Rc<Self>) {
        let m = &self.messages;
        m.clear_rows();
        let (mut conversations, mut alerts) = {
            let state = m.state.borrow();
            (state.conversations.clone(), state.alerts.clone())
        };
        if m.oldest_first.get() {
            conversations.reverse();
            alerts.reverse();
        }
        for c in &conversations {
            m.list.append(&self.conversation_row(c));
        }
        for a in &alerts {
            m.alerts.append(&self.alert_row(a));
        }
        m.state.borrow_mut().built = true;
        m.select_open();
        m.apply_filter();
        // The notification open on the right, or gone
        let shown_alert = {
            let state = m.state.borrow();
            state.open_alert.as_ref().map(|key| state.alerts.iter().find(|a| &a.key == key).cloned())
        };
        match shown_alert {
            Some(Some(a)) => self.show_alert(&a),
            Some(None) => m.close_open(),
            None => {}
        }
        let open = m.state.borrow().open.clone();
        match open.and_then(|id| m.conversation(&id)) {
            Some(c) => self.load_thread(&c),
            None if m.state.borrow().open_alert.is_none() => {
                // Development aid (screenshots): LINKSY_SCREENSHOT_THREAD=<title> opens a
                // conversation, or another notification, by its title.
                if let Ok(title) = std::env::var("LINKSY_SCREENSHOT_THREAD") {
                    let w = self.clone();
                    if let Some(id) = conversations.iter().find(|c| c.title == title).map(|c| c.id.clone()) {
                        glib::idle_add_local_once(move || w.open_conversation(id));
                    } else if let Some(key) = alerts.iter().find(|a| a.title == title).map(|a| a.key.clone()) {
                        glib::idle_add_local_once(move || w.open_alert(key));
                    }
                }
            }
            None => {}
        }
    }

    fn open_alert(self: &Rc<Self>, key: String) {
        let Some(a) = self.messages.state.borrow().alerts.iter().find(|a| a.key == key).cloned() else { return };
        {
            let mut state = self.messages.state.borrow_mut();
            state.open = None;
            state.open_alert = Some(key);
        }
        self.show_alert(&a);
        self.messages.select_open();
        self.messages.thread_stack.set_visible_child_name("alert");
        self.messages.layout();
    }

    fn show_alert(self: &Rc<Self>, a: &Alert) {
        let p = &self.messages.alert;
        p.icon.set_pixel_size(if a.picture.is_some() { 44 } else { 28 });
        match (&a.picture, &a.icon) {
            (Some(path), _) | (None, Some(path)) => p.icon.set_from_file(Some(path)),
            (None, None) => p.icon.set_icon_name(Some("preferences-system-notifications-symbolic")),
        }
        p.title.set_label(if a.title.is_empty() { &a.app_name } else { &a.title });
        p.subtitle.set_label(&format!("{} · {}", a.app_name, fmt_when(a.at_ms)));
        p.body.set_label(&a.body);
        p.body.set_visible(!a.body.is_empty());
        while let Some(chip) = p.code.first_child() {
            p.code.remove(&chip);
        }
        if let Some(code) = &a.code {
            p.code.append(&self.copy_chip(code));
        }
    }

    /// The Inbox tab shows: its rows, built now if they weren't.
    pub(super) fn inbox_shown(self: &Rc<Self>, phone: Fingerprint) {
        let loaded = self.messages.state.borrow().phone == Some(phone);
        if loaded && !self.messages.state.borrow().built {
            self.build_inbox();
        }
        self.load_inbox(phone);
    }

    /// Open the phone's inbox, in its page.
    pub(super) fn open_messages(self: &Rc<Self>, phone: Fingerprint) {
        self.select(Some(phone));
        self.page.select_tab(Tab::Inbox);
        self.show_content();
    }

    fn open_conversation(self: &Rc<Self>, id: String) {
        let Some(c) = self.messages.conversation(&id) else { return };
        let m = &self.messages;
        {
            let mut state = m.state.borrow_mut();
            state.open = Some(id.clone());
            state.open_alert = None;
        }
        m.title.set_label(&c.title);
        m.subtitle.set_label(&c.app_name);
        m.avatar.set_text(Some(&c.title));
        m.avatar.set_show_initials(!c.group);
        m.avatar.set_icon_name(c.group.then_some("system-users-symbolic"));
        m.avatar.set_custom_image(c.picture.as_ref().and_then(|p| gdk::Texture::from_filename(p).ok()).as_ref());
        m.select_open();
        self.show_reply(&c);
        m.thread_stack.set_visible_child_name("open");
        m.layout();
        if c.can_reply {
            m.entry.grab_focus();
        }
        self.mark_read(&c);
        self.load_thread(&c);
    }

    fn show_reply(&self, c: &Conversation) {
        self.messages.compose.set_visible(c.can_reply);
        self.messages.no_reply.set_visible(!c.can_reply);
        self.messages.entry.set_placeholder_text(Some(&t!("Reply on {app}", app = c.app_name)));
    }

    fn mark_read(&self, c: &Conversation) {
        let Some(client) = self.client() else { return };
        if c.unread == 0 {
            return;
        }
        let id = c.id.clone();
        let read = self.bridge.call(&client, move |c| async move { c.inbox_read(id).await });
        glib::spawn_future_local(async move {
            let _ = read.await;
        });
    }

    /// Back to the window with a conversation open: what came in meanwhile is read now.
    fn read_open(&self) {
        if self.page.tab() != Tab::Inbox {
            return;
        }
        let open = self.messages.state.borrow().open.clone();
        if let Some(c) = open.and_then(|id| self.messages.conversation(&id)) {
            self.mark_read(&c);
        }
    }

    fn load_thread(self: &Rc<Self>, c: &Conversation) {
        let Some(client) = self.client() else { return };
        let id = c.id.clone();
        let i = id.clone();
        let call = self.bridge.call(&client, move |c| async move { c.inbox_thread(i).await });
        let w = self.clone();
        glib::spawn_future_local(async move {
            let result = call.await;
            if w.messages.state.borrow().open.as_deref() != Some(id.as_str()) {
                return;
            }
            match result {
                Ok(messages) => w.show_bubbles(&id, &messages),
                Err(e) => w.toast(&fmt::capitalize(&e)),
            }
        });
    }

    /// Earlier messages from the phone, put above; the ones on screen stay where they are.
    fn load_older(self: &Rc<Self>, id: String, button: &gtk::Button) {
        let Some(client) = self.client() else { return };
        button.set_sensitive(false);
        let i = id.clone();
        let call = self.bridge.call(&client, move |c| async move { c.inbox_older(i).await });
        let (w, button) = (self.clone(), button.clone());
        glib::spawn_future_local(async move {
            let result = call.await;
            button.set_sensitive(true);
            if w.messages.state.borrow().open.as_deref() != Some(id.as_str()) {
                return;
            }
            match result {
                Ok(messages) => {
                    let adj = w.messages.scroller.vadjustment();
                    let from_bottom = adj.upper() - adj.value();
                    w.render_bubbles(&id, &messages);
                    glib::idle_add_local_once(move || adj.set_value(adj.upper() - from_bottom));
                }
                Err(e) => w.toast(&fmt::capitalize(&e)),
            }
        });
    }

    fn show_bubbles(self: &Rc<Self>, id: &str, messages: &[InboxMessage]) {
        self.render_bubbles(id, messages);
        self.messages.scroll_to_end();
    }

    fn render_bubbles(self: &Rc<Self>, id: &str, messages: &[InboxMessage]) {
        let bubbles = &self.messages.bubbles;
        while let Some(child) = bubbles.first_child() {
            bubbles.remove(&child);
        }
        let conversation = self.messages.conversation(id);
        let group = conversation.as_ref().is_some_and(|c| c.group);
        let older = gtk::Button::builder().label(t!("Load Earlier Messages")).halign(gtk::Align::Center).visible(conversation.is_some_and(|c| c.older)).css_classes(["flat", "older-messages"]).build();
        let (w, i) = (Rc::downgrade(self), id.to_string());
        older.connect_clicked(move |b| {
            if let Some(w) = w.upgrade() {
                w.load_older(i.clone(), b);
            }
        });
        bubbles.append(&older);
        let mut day = String::new();
        for m in messages {
            let today = super::page::day_label(m.at_ms);
            if today != day {
                bubbles.append(&gtk::Label::builder().label(&today).css_classes(["caption-heading", "dim-label"]).margin_top(10).margin_bottom(4).build());
                day = today;
            }
            let line = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(3).halign(if m.mine { gtk::Align::End } else { gtk::Align::Start }).build();
            if group && !m.mine
                && let Some(sender) = &m.sender
            {
                line.append(&gtk::Label::builder().label(sender).xalign(0.0).margin_start(12).css_classes(["caption-heading", "dim-label"]).build());
            }
            line.append(
                &gtk::Label::builder()
                    .label(&m.text)
                    .wrap(true)
                    .wrap_mode(gtk::pango::WrapMode::WordChar)
                    .xalign(0.0)
                    .selectable(true)
                    .max_width_chars(48)
                    .css_classes(["bubble", if m.mine { "mine" } else { "theirs" }])
                    .build(),
            );
            if let Some(code) = &m.code {
                line.append(&self.copy_chip(code));
            }
            line.append(&gtk::Label::builder().label(super::page::time_label(m.at_ms)).xalign(if m.mine { 1.0 } else { 0.0 }).margin_start(12).margin_end(12).css_classes(["caption", "dim-label", "numeric"]).build());
            bubbles.append(&line);
        }
    }

    /// "Copy 482913", as a chip.
    fn copy_chip(self: &Rc<Self>, code: &str) -> gtk::Button {
        let content = adw::ButtonContent::builder().icon_name("edit-copy-symbolic").label(t!("Copy {code}", code = code)).build();
        let copy = gtk::Button::builder().child(&content).halign(gtk::Align::Start).css_classes(["code-chip"]).build();
        let (w, code) = (Rc::downgrade(self), code.to_string());
        copy.connect_clicked(move |b| {
            b.clipboard().set_text(&code);
            if let Some(w) = w.upgrade() {
                w.toast(&t!("{code} copied", code = code));
            }
        });
        copy
    }

    fn send_reply(self: &Rc<Self>) {
        let text = self.messages.entry.text().trim().to_string();
        let open = self.messages.state.borrow().open.clone();
        let (Some(c), Some(id)) = (self.client(), open) else { return };
        if text.is_empty() {
            return;
        }
        self.messages.compose.set_sensitive(false);
        let call = self.bridge.call(&c, move |c| async move { c.inbox_reply(id, text).await });
        let w = self.clone();
        glib::spawn_future_local(async move {
            let result = call.await;
            w.messages.compose.set_sensitive(true);
            match result {
                Ok(()) => {
                    w.messages.entry.set_text("");
                    w.messages.entry.grab_focus();
                }
                Err(e) => w.toast(&t!("Not sent: {error}", error = fmt::capitalize(&e))),
            }
        });
    }

    /// Dismiss one of the phone's other notifications there, or all of them.
    fn dismiss_alert(self: &Rc<Self>, key: Option<String>) {
        let (Some(c), Some(phone)) = (self.client(), self.messages.state.borrow().phone) else { return };
        let call = self.bridge.call(&c, move |c| async move { c.dismiss_alert(phone.to_string(), key).await });
        let w = self.clone();
        glib::spawn_future_local(async move {
            if let Err(e) = call.await {
                w.toast(&fmt::capitalize(&e));
            }
            w.load_inbox(phone);
        });
    }

    /// A conversation changed: a message came in, was read or answered.
    pub(super) fn inbox_changed(self: &Rc<Self>, c: Conversation) {
        let phone = self.messages.state.borrow().phone;
        if phone.is_none_or(|p| p.to_string() != c.phone) {
            return;
        }
        let open = self.messages.state.borrow().open.as_deref() == Some(c.id.as_str());
        let newer = self.messages.conversation(&c.id).is_none_or(|o| o.at_ms != c.at_ms || o.last != c.last);
        let at = {
            let mut state = self.messages.state.borrow_mut();
            // Read or answerable again, nothing newer: it keeps its place.
            let same = state.conversations.iter().position(|o| o.id == c.id && o.at_ms == c.at_ms);
            state.conversations.retain(|o| o.id != c.id);
            let at = same.unwrap_or_else(|| state.conversations.iter().position(|o| o.at_ms <= c.at_ms).unwrap_or(state.conversations.len()));
            state.conversations.insert(at, c.clone());
            // The rows run the other way when the oldest come first.
            if self.messages.oldest_first.get() { state.conversations.len() - 1 - at } else { at }
        };
        self.page.set_inbox_count(self.messages.count());
        if !self.messages.state.borrow().built {
            return;
        }
        if let Some(old) = self.messages.row_of(&c.id) {
            self.messages.list.remove(&old);
        }
        self.messages.list.insert(&self.conversation_row(&c), at as i32);
        self.messages.select_open();
        self.messages.apply_filter();
        if open {
            self.show_reply(&c);
            if self.window.is_active() {
                self.mark_read(&c);
            }
            if newer {
                self.load_thread(&c);
            } else if let Some(older) = self.messages.bubbles.first_child() {
                older.set_visible(c.older);
            }
        }
    }

    /// A notification came or went on the selected phone: its other notifications again.
    pub(super) fn alerts_changed(self: &Rc<Self>, phone: &Fingerprint) {
        if self.messages.state.borrow().phone == Some(*phone) {
            self.load_inbox(*phone);
        }
    }

    fn conversation_row(self: &Rc<Self>, c: &Conversation) -> gtk::ListBoxRow {
        let avatar = adw::Avatar::builder().size(44).text(&c.title).show_initials(!c.group).build();
        if c.group {
            avatar.set_icon_name(Some("system-users-symbolic"));
        }
        if let Some(picture) = c.picture.as_ref().and_then(|p| gdk::Texture::from_filename(p).ok()) {
            avatar.set_custom_image(Some(&picture));
        }
        let face = gtk::Overlay::builder().child(&avatar).valign(gtk::Align::Start).build();
        let app = gtk::Image::builder().pixel_size(14).tooltip_text(&c.app_name).build();
        match &c.icon {
            Some(icon) => app.set_from_file(Some(icon)),
            None => app.set_icon_name(Some(kind_icon(&c.kind))),
        }
        let badge = gtk::Box::builder().halign(gtk::Align::End).valign(gtk::Align::End).css_classes(["app-badge"]).build();
        badge.append(&app);
        face.add_overlay(&badge);

        let unread = c.unread > 0;
        let name = gtk::Label::builder().label(&c.title).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).css_classes([if unread { "heading" } else { "inbox-name" }]).build();
        let when = gtk::Label::builder().label(fmt_when(c.at_ms)).css_classes(["caption", "numeric", if unread { "accent" } else { "dim-label" }]).build();
        let top = gtk::Box::builder().spacing(8).build();
        top.append(&name);
        top.append(&when);
        let line = gtk::Label::builder().label(preview(c)).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim-label"]).build();
        let bottom = gtk::Box::builder().spacing(8).build();
        bottom.append(&line);
        if unread {
            bottom.append(&gtk::Label::builder().label(c.unread.to_string()).valign(gtk::Align::Center).css_classes(["count-badge", "numeric"]).build());
        }
        let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).hexpand(true).valign(gtk::Align::Center).build();
        text.append(&top);
        text.append(&bottom);
        if let Some(code) = c.last.as_ref().and_then(|m| m.code.as_ref()) {
            let chip = self.copy_chip(code);
            chip.set_margin_top(6);
            text.append(&chip);
        }
        let b = gtk::Box::builder().spacing(12).margin_top(8).margin_bottom(8).margin_start(8).margin_end(8).build();
        b.append(&face);
        b.append(&text);
        let row = gtk::ListBoxRow::builder().child(&b).build();
        row.set_widget_name(&c.id);
        row
    }

    fn alert_row(self: &Rc<Self>, a: &Alert) -> gtk::ListBoxRow {
        let icon = gtk::Image::builder().pixel_size(if a.picture.is_some() { 40 } else { 22 }).css_classes(["alert-icon"]).valign(gtk::Align::Start).build();
        match (&a.picture, &a.icon) {
            (Some(path), _) | (None, Some(path)) => icon.set_from_file(Some(path)),
            (None, None) => icon.set_icon_name(Some("preferences-system-notifications-symbolic")),
        }
        let title = gtk::Label::builder().label(&a.title).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["inbox-name"]).build();
        let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).hexpand(true).valign(gtk::Align::Center).build();
        text.append(&title);
        if !a.body.is_empty() {
            text.append(&gtk::Label::builder().label(a.body.lines().next().unwrap_or("")).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).css_classes(["dim-label"]).build());
        }
        text.append(&gtk::Label::builder().label(format!("{} · {}", a.app_name, fmt_when(a.at_ms))).xalign(0.0).css_classes(["caption", "dim-label", "numeric"]).build());
        if let Some(code) = &a.code {
            let chip = self.copy_chip(code);
            chip.set_margin_top(6);
            text.append(&chip);
        }
        let dismiss = gtk::Button::builder().icon_name("window-close-symbolic").tooltip_text(t!("Dismiss")).css_classes(["flat", "circular"]).valign(gtk::Align::Center).build();
        let (w, key) = (Rc::downgrade(self), a.key.clone());
        dismiss.connect_clicked(move |_| {
            if let Some(w) = w.upgrade() {
                w.dismiss_alert(Some(key.clone()));
            }
        });
        let b = gtk::Box::builder().spacing(12).margin_top(8).margin_bottom(8).margin_start(8).margin_end(4).build();
        b.append(&icon);
        b.append(&text);
        b.append(&dismiss);
        let row = gtk::ListBoxRow::builder().child(&b).build();
        row.set_widget_name(&a.key);
        row
    }
}

/// The newest line, with who said it when that isn't plain.
fn preview(c: &Conversation) -> String {
    let Some(m) = &c.last else { return String::new() };
    let text = m.text.lines().next().unwrap_or("");
    if m.mine {
        t!("You: {text}", text = text)
    } else if let Some(sender) = m.sender.as_ref().filter(|_| c.group) {
        format!("{sender}: {text}")
    } else {
        text.to_string()
    }
}

fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "sms" => "phone-symbolic",
        "mail" => "mail-unread-symbolic",
        "social" => "system-users-symbolic",
        _ => "chat-message-new-symbolic",
    }
}

/// "14:05" today, "Mon" this week, "12 Oct" before.
fn fmt_when(ms: u64) -> String {
    let Ok(dt) = glib::DateTime::from_unix_local((ms / 1000) as i64) else { return String::new() };
    let Ok(now) = glib::DateTime::now_local() else { return String::new() };
    let age = now.to_unix() - dt.to_unix();
    let format = if dt.ymd() == now.ymd() {
        "%H:%M"
    } else if age < 6 * 86_400 {
        "%a"
    } else {
        "%e %b"
    };
    dt.format(format).map(|s| s.trim().to_string()).unwrap_or_default()
}
