//! The menu bar, in the shape of `ksni`, which `tray.rs` speaks: the same menu as on other
//! desktops, drawn by AppKit. What a Mac's menu has no use for (ids, icons by their names) is
//! taken and left.
#![allow(dead_code)]

use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSControlStateValueOn, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength};
use objc2_foundation::{NSData, NSSize, NSString};

/// What a click does to the tray.
type Activate<T> = Box<dyn Fn(&mut T) + Send>;

pub mod menu {
    use super::{Activate, MenuItem};

    pub struct StandardItem<T> {
        pub label: String,
        pub visible: bool,
        pub enabled: bool,
        pub icon_name: String,
        pub activate: Activate<T>,
    }

    pub struct CheckmarkItem<T> {
        pub label: String,
        pub visible: bool,
        pub enabled: bool,
        pub checked: bool,
        pub icon_name: String,
        pub activate: Activate<T>,
    }

    pub struct SubMenu<T> {
        pub label: String,
        pub visible: bool,
        pub icon_name: String,
        pub submenu: Vec<MenuItem<T>>,
    }

    impl<T> Default for StandardItem<T> {
        fn default() -> Self {
            Self { label: String::new(), visible: true, enabled: true, icon_name: String::new(), activate: Box::new(|_| {}) }
        }
    }

    impl<T> Default for CheckmarkItem<T> {
        fn default() -> Self {
            Self { label: String::new(), visible: true, enabled: true, checked: false, icon_name: String::new(), activate: Box::new(|_| {}) }
        }
    }

    impl<T> Default for SubMenu<T> {
        fn default() -> Self {
            Self { label: String::new(), visible: true, icon_name: String::new(), submenu: Vec::new() }
        }
    }

    impl<T> From<StandardItem<T>> for MenuItem<T> {
        fn from(item: StandardItem<T>) -> Self {
            MenuItem::Standard(item)
        }
    }

    impl<T> From<CheckmarkItem<T>> for MenuItem<T> {
        fn from(item: CheckmarkItem<T>) -> Self {
            MenuItem::Checkmark(item)
        }
    }

    impl<T> From<SubMenu<T>> for MenuItem<T> {
        fn from(item: SubMenu<T>) -> Self {
            MenuItem::SubMenu(item)
        }
    }
}

pub enum MenuItem<T> {
    Standard(menu::StandardItem<T>),
    Checkmark(menu::CheckmarkItem<T>),
    SubMenu(menu::SubMenu<T>),
    Separator,
}

pub enum Category {
    Communications,
}

#[derive(Default)]
pub struct ToolTip {
    pub icon_name: String,
    pub title: String,
    pub description: String,
}

pub trait Tray: Sized + Send + 'static {
    fn id(&self) -> String;
    fn title(&self) -> String;
    fn category(&self) -> Category;
    fn icon_name(&self) -> String;
    fn tool_tip(&self) -> ToolTip;
    /// A click on the icon itself: on a Mac, that opens the menu.
    fn activate(&mut self, x: i32, y: i32);
    fn menu(&self) -> Vec<MenuItem<Self>>;
}

pub trait TrayMethods: Tray {
    fn disable_dbus_name(self, _disable: bool) -> Builder<Self> {
        Builder(self)
    }
}

impl<T: Tray> TrayMethods for T {}

pub struct Builder<T>(T);

impl<T: Tray> Builder<T> {
    pub fn assume_sni_available(self, _assume: bool) -> Self {
        self
    }

    pub async fn spawn(self) -> Result<Handle<T>, &'static str> {
        if !super::graphical() {
            return Err("not in a graphical session");
        }
        let handle = Handle(Arc::new(Mutex::new(self.0)));
        handle.show();
        Ok(handle)
    }
}

pub struct Handle<T>(Arc<Mutex<T>>);

impl<T: Tray> Handle<T> {
    pub async fn update(&self, change: impl FnOnce(&mut T)) {
        change(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()));
        self.show();
    }

    /// Draw the icon and its menu again.
    fn show(&self) {
        let tray = self.0.clone();
        super::on_main(move |main| {
            let (icon, tip, menu) = {
                let t = tray.lock().unwrap_or_else(|e| e.into_inner());
                (t.icon_name(), t.tool_tip(), t.menu())
            };
            ICON.with(|shown| {
                let (item, chooser) = shown.get_or_init(|| (NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength), Chooser::new(main)));
                if let Some(button) = item.button(main) {
                    button.setImage(picture(&icon).as_deref());
                    button.setToolTip(Some(&NSString::from_str(&format!("{}: {}", tip.title, tip.description))));
                }
                chooser.ivars().borrow_mut().clear();
                item.setMenu(Some(&chooser.menu(main, menu, &tray)));
            });
        });
    }
}

thread_local! {
    /// The icon, on the main thread for as long as the service runs.
    static ICON: OnceCell<(Retained<NSStatusItem>, Retained<Chooser>)> = const { OnceCell::new() };
}

/// The tray's icon by its name, which macOS draws in the menu bar's own colour, light or dark.
fn picture(name: &str) -> Option<Retained<NSImage>> {
    let svg = match name {
        "mg.diary.linksy.Linksy-tray-symbolic" => include_str!("../../../../data/icons/mg.diary.linksy.Linksy-tray-symbolic.svg"),
        _ => include_str!("../../../../data/icons/mg.diary.linksy.Linksy-tray-idle-symbolic.svg"),
    };
    let image = NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(svg.replace("currentColor", "#000000").as_bytes()))?;
    image.setSize(NSSize::new(18.0, 18.0));
    image.setTemplate(true);
    Some(image)
}

define_class!(
    /// Hears the clicks. What each entry does is kept by the entry's tag.
    // SAFETY: NSObject has no subclassing requirements
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LinksyMenuChooser"]
    #[ivars = RefCell<Vec<Rc<dyn Fn()>>>]
    struct Chooser;

    impl Chooser {
        #[unsafe(method(linksyChoose:))]
        fn choose(&self, item: &NSMenuItem) {
            let act = usize::try_from(item.tag()).ok().and_then(|tag| self.ivars().borrow().get(tag).cloned());
            if let Some(act) = act {
                act();
            }
        }
    }
);

impl Chooser {
    fn new(main: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(RefCell::default());
        // SAFETY: NSObject's own init
        unsafe { msg_send![super(this), init] }
    }

    fn menu<T: Tray>(&self, main: MainThreadMarker, entries: Vec<MenuItem<T>>, tray: &Arc<Mutex<T>>) -> Retained<NSMenu> {
        let menu = NSMenu::new(main);
        for entry in entries {
            let item = match entry {
                MenuItem::Separator => NSMenuItem::separatorItem(main),
                MenuItem::Standard(i) => self.entry(main, &i.label, i.enabled.then_some(i.activate), tray),
                MenuItem::Checkmark(i) => {
                    let item = self.entry(main, &i.label, i.enabled.then_some(i.activate), tray);
                    if i.checked {
                        item.setState(NSControlStateValueOn);
                    }
                    item
                }
                MenuItem::SubMenu(i) => {
                    let item = self.entry(main, &i.label, None, tray);
                    item.setSubmenu(Some(&self.menu(main, i.submenu, tray)));
                    item
                }
            };
            menu.addItem(&item);
        }
        menu
    }

    /// An entry with nothing to do is greyed out: a menu only turns on those with an action.
    fn entry<T: Tray>(&self, main: MainThreadMarker, label: &str, activate: Option<Activate<T>>, tray: &Arc<Mutex<T>>) -> Retained<NSMenuItem> {
        let item = NSMenuItem::new(main);
        item.setTitle(&NSString::from_str(label));
        if let Some(activate) = activate {
            let (mut acts, tray) = (self.ivars().borrow_mut(), tray.clone());
            item.setTag(acts.len() as isize);
            acts.push(Rc::new(move || activate(&mut tray.lock().unwrap_or_else(|e| e.into_inner()))));
            // SAFETY: the chooser has this method, and lives as long as the icon
            unsafe {
                item.setTarget(Some(self));
                item.setAction(Some(sel!(linksyChoose:)));
            }
        }
        item
    }
}
