//! The user's own deck themes on the deck's page: the list, and the editor that shows a theme
//! on the phone while it is made (docs/protocol.md §4.26).

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, glib};
use linksy_i18n::t;
use linksy_ipc::DeckPrefs;
use linksy_ipc::linksy_core::DeckThemeDef;
use linksy_ipc::linksy_core::deck_theme::{Border, Font, MAX_RADIUS, MAX_THEME_NAME, MAX_THEMES, Texture, Tint};

use super::DeckView;
use crate::fmt;

/// How long a change waits for the next before the phone is told, so a slider doesn't flood it.
const DRAFT_WAIT: Duration = Duration::from_millis(150);

const BORDERS: [Border; 4] = [Border::None, Border::Line, Border::Thick, Border::Bevel];
const TEXTURES: [Texture; 3] = [Texture::Plain, Texture::Dots, Texture::Scan];
const TINTS: [Tint; 4] = [Tint::Base, Tint::None, Tint::Fill, Tint::Icon];
const FONTS: [Font; 2] = [Font::Sans, Font::Mono];

/// A built-in look by the name the phone gives it.
fn base_title(base: &str) -> &'static str {
    match base {
        "dots" => t!("Dot Matrix"),
        "eink" => t!("E-Ink"),
        "term" => t!("Terminal"),
        "pixel" => t!("Pixel"),
        _ => t!("Stock"),
    }
}

fn hex(color: gdk::RGBA) -> String {
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(color.red()), byte(color.green()), byte(color.blue()))
}

/// A row with a colour button for `color`.
fn color_row(title: &str, color: &str) -> (adw::ActionRow, gtk::ColorDialogButton) {
    let button = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::builder().with_alpha(false).title(title).build()));
    button.set_valign(gtk::Align::Center);
    button.set_rgba(&gdk::RGBA::parse(color).unwrap_or(gdk::RGBA::BLACK));
    let row = adw::ActionRow::builder().title(title).activatable_widget(&button).build();
    row.add_suffix(&button);
    (row, button)
}

fn combo_row(title: &str, names: &[&str], selected: usize) -> adw::ComboRow {
    adw::ComboRow::builder().title(title).model(&gtk::StringList::new(names)).selected(selected as u32).build()
}

/// The widgets of the editor, read back into a theme.
#[derive(Clone)]
struct Form {
    name: adw::EntryRow,
    base: adw::ComboRow,
    /// Screen, text, tile, a tile that is on, its text, the outline.
    colors: [(adw::ActionRow, gtk::ColorDialogButton); 6],
    radius: adw::SpinRow,
    border: adw::ComboRow,
    texture: adw::ComboRow,
    tint: adw::ComboRow,
    font: adw::ComboRow,
    caps: adw::SwitchRow,
    glow: adw::SwitchRow,
}

impl Form {
    fn new(theme: &DeckThemeDef, presets: &[DeckThemeDef]) -> Self {
        let bases: Vec<&str> = presets.iter().map(|p| base_title(&p.base)).collect();
        let edge = if theme.edge.is_empty() { &theme.ink } else { &theme.edge };
        let form = Self {
            name: adw::EntryRow::builder().title(t!("Name")).text(&theme.name).build(),
            base: combo_row(t!("Based On"), &bases, presets.iter().position(|p| p.base == theme.base).unwrap_or(0)),
            colors: [
                color_row(t!("Background"), &theme.screen),
                color_row(t!("Text and Icons"), &theme.ink),
                color_row(t!("Tiles"), &theme.tile),
                color_row(t!("A Tile That Is On"), &theme.on),
                color_row(t!("Text on It"), &theme.on_ink),
                color_row(t!("Outline"), edge),
            ],
            radius: adw::SpinRow::with_range(0.0, f64::from(MAX_RADIUS), 1.0),
            border: combo_row(t!("Border"), &[t!("No Border"), t!("Thin Line"), t!("Thick Line"), t!("Bevel")], 0),
            texture: combo_row(t!("Texture"), &[t!("Plain"), t!("Dot Grid"), t!("Scanlines")], 0),
            tint: combo_row(t!("A Tile's Own Colour"), &[t!("As the Base Does"), t!("Not Used"), t!("Fills the Tile"), t!("Colours the Icon")], 0),
            font: combo_row(t!("Font"), &[t!("Sans"), t!("Monospace")], 0),
            caps: adw::SwitchRow::builder().title(t!("Capital Letters")).build(),
            glow: adw::SwitchRow::builder().title(t!("Glow")).build(),
        };
        form.radius.set_title(t!("Corner Rounding"));
        // The row has no limit of its own; the text inside it does
        if let Some(text) = form.name.delegate().and_downcast::<gtk::Text>() {
            text.set_max_length(MAX_THEME_NAME as i32);
        }
        form.set_looks(theme);
        form
    }

    /// Everything a base look decides, taken from `theme`.
    fn set_looks(&self, theme: &DeckThemeDef) {
        let edge = if theme.edge.is_empty() { &theme.ink } else { &theme.edge };
        for ((_, button), color) in self.colors.iter().zip([&theme.screen, &theme.ink, &theme.tile, &theme.on, &theme.on_ink, edge]) {
            button.set_rgba(&gdk::RGBA::parse(color).unwrap_or(gdk::RGBA::BLACK));
        }
        self.radius.set_value(f64::from(theme.radius));
        self.border.set_selected(BORDERS.iter().position(|b| *b == theme.border).unwrap_or(0) as u32);
        self.texture.set_selected(TEXTURES.iter().position(|x| *x == theme.texture).unwrap_or(0) as u32);
        self.tint.set_selected(TINTS.iter().position(|x| *x == theme.tint).unwrap_or(0) as u32);
        self.font.set_selected(FONTS.iter().position(|x| *x == theme.font).unwrap_or(0) as u32);
        self.caps.set_active(theme.caps);
        self.glow.set_active(theme.glow);
    }

    fn outlined(&self) -> bool {
        matches!(BORDERS.get(self.border.selected() as usize), Some(Border::Line | Border::Thick))
    }

    fn read(&self, id: &str, presets: &[DeckThemeDef]) -> DeckThemeDef {
        let color = |i: usize| hex(self.colors[i].1.rgba());
        DeckThemeDef {
            id: id.into(),
            name: self.name.text().trim().into(),
            base: presets.get(self.base.selected() as usize).map_or_else(|| "stock".into(), |p| p.base.clone()),
            screen: color(0),
            ink: color(1),
            tile: color(2),
            on: color(3),
            on_ink: color(4),
            edge: if self.outlined() { color(5) } else { String::new() },
            radius: self.radius.value() as u8,
            border: BORDERS.get(self.border.selected() as usize).copied().unwrap_or_default(),
            texture: TEXTURES.get(self.texture.selected() as usize).copied().unwrap_or_default(),
            tint: TINTS.get(self.tint.selected() as usize).copied().unwrap_or_default(),
            font: FONTS.get(self.font.selected() as usize).copied().unwrap_or_default(),
            caps: self.caps.is_active(),
            glow: self.glow.is_active(),
        }
    }

    /// Call `changed` whenever anything in the form changes.
    fn on_change(&self, changed: Rc<dyn Fn()>) {
        let c = changed.clone();
        self.name.connect_changed(move |_| c());
        for (_, button) in &self.colors {
            let c = changed.clone();
            button.connect_rgba_notify(move |_| c());
        }
        let c = changed.clone();
        self.radius.connect_value_notify(move |_| c());
        for combo in [&self.base, &self.border, &self.texture, &self.tint, &self.font] {
            let c = changed.clone();
            combo.connect_selected_notify(move |_| c());
        }
        for switch in [&self.caps, &self.glow] {
            let c = changed.clone();
            switch.connect_active_notify(move |_| c());
        }
    }
}

impl DeckView {
    pub(super) fn themes_group(self: &Rc<Self>, prefs: &DeckPrefs) -> adw::PreferencesGroup {
        let mut about = t!("Looks of your own, made from one of the five built in. {device} shows one while you make it, and lists it in the deck's Theme.", device = self.device);
        if !prefs.draws_themes {
            about = format!("{about} {}", t!("The Linksy on {device} shows each as the look it is based on until it is updated, or until it connects.", device = self.device));
        }
        let group = adw::PreferencesGroup::builder().title(t!("Your Themes")).description(glib::markup_escape_text(&about)).build();
        let add = gtk::Button::builder().label(t!("Add Theme…")).valign(gtk::Align::Center).css_classes(["flat"]).sensitive(prefs.themes.len() < MAX_THEMES).build();
        let view = self.clone();
        add.connect_clicked(move |_| view.edit_theme(None));
        group.set_header_suffix(Some(&add));
        for (i, theme) in prefs.themes.iter().enumerate() {
            let row = adw::ActionRow::builder().title(glib::markup_escape_text(&theme.name)).subtitle(base_title(&theme.base)).activatable(true).build();
            let edit_view = self.clone();
            row.connect_activated(move |_| edit_view.edit_theme(Some(i)));
            let remove = gtk::Button::builder().icon_name("user-trash-symbolic").tooltip_text(t!("Remove Theme")).valign(gtk::Align::Center).css_classes(["flat"]).build();
            remove.update_property(&[gtk::accessible::Property::Label(t!("Remove Theme"))]);
            let remove_view = self.clone();
            remove.connect_clicked(move |_| remove_view.remove_theme(i));
            row.add_suffix(&remove);
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            group.add(&row);
        }
        group
    }

    fn remove_theme(self: &Rc<Self>, index: usize) {
        let mut list = self.prefs.borrow().themes.clone();
        if index < list.len() {
            list.remove(index);
            self.save_themes(list, None);
        }
    }

    /// The whole library goes back; then the page as it is. `then` hears how it went.
    fn save_themes(self: &Rc<Self>, themes: Vec<DeckThemeDef>, then: Option<super::Done>) {
        let Some(win) = self.win.upgrade() else { return };
        let Some(c) = win.client() else { return };
        let phone = self.phone.to_string();
        let call = win.bridge.call(&c, move |c| async move {
            c.set_deck_themes(themes).await?;
            c.deck_prefs(phone).await
        });
        let view = self.clone();
        glib::spawn_future_local(async move {
            match call.await {
                Ok(prefs) => {
                    view.set_prefs(prefs);
                    if let Some(then) = then {
                        then(Ok(()));
                    }
                }
                Err(e) => match then {
                    Some(then) => then(Err(fmt::capitalize(&e))),
                    None => {
                        if let Some(win) = view.win.upgrade() {
                            win.toast(&fmt::capitalize(&e));
                        }
                    }
                },
            }
        });
    }

    /// Show `theme` on the phone (none: go back); `shown` hears whether its deck shows it.
    fn draft_theme(self: &Rc<Self>, theme: Option<DeckThemeDef>, shown: impl FnOnce(bool) + 'static) {
        let Some(win) = self.win.upgrade() else { return };
        let Some(c) = win.client() else { return };
        let phone = self.phone.to_string();
        let call = win.bridge.call(&c, move |c| async move { c.draft_deck_theme(phone, theme).await });
        glib::spawn_future_local(async move {
            shown(call.await.unwrap_or(false));
        });
    }

    /// The editor: a new theme, or the one at `index`.
    pub(super) fn edit_theme(self: &Rc<Self>, index: Option<usize>) {
        let Some(win) = self.win.upgrade() else { return };
        let prefs = self.prefs.borrow().clone();
        let presets = Rc::new(prefs.presets.clone());
        let current = index.and_then(|i| prefs.themes.get(i).cloned());
        let Some(start) = current.clone().or_else(|| presets.first().cloned()) else { return };
        let id = current.as_ref().map(|t| t.id.clone()).unwrap_or_default();
        let form = Form::new(&start, &presets);

        let basics = adw::PreferencesGroup::new();
        basics.add(&form.name);
        basics.add(&form.base);
        let colors = adw::PreferencesGroup::builder().title(t!("Colours")).build();
        for (row, _) in &form.colors {
            colors.add(row);
        }
        let shape = adw::PreferencesGroup::builder().title(t!("Shape and Type")).build();
        shape.add(&form.radius);
        for combo in [&form.border, &form.texture, &form.tint, &form.font] {
            shape.add(combo);
        }
        shape.add(&form.caps);
        shape.add(&form.glow);
        let page = adw::PreferencesPage::new();
        page.add(&basics);
        page.add(&colors);
        page.add(&shape);

        let banner = adw::Banner::builder().revealed(false).build();
        let save = gtk::Button::builder().label(if current.is_some() { t!("Save") } else { t!("Add") }).css_classes(["suggested-action"]).build();
        let cancel = gtk::Button::builder().label(t!("Cancel")).build();
        let header = adw::HeaderBar::builder().show_end_title_buttons(false).show_start_title_buttons(false).build();
        header.pack_start(&cancel);
        header.pack_end(&save);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&banner);
        toolbar.set_content(Some(&page));
        let dialog = adw::Dialog::builder().title(if current.is_some() { t!("Edit Theme") } else { t!("Add Theme") }).content_width(480).content_height(640).child(&toolbar).build();

        // Each change shows on the phone a moment later, the newest one only
        let latest = Rc::new(Cell::new(0u64));
        let closed = Rc::new(Cell::new(false));
        let changed: Rc<dyn Fn()> = {
            let (view, form, presets, id, save, banner) = (self.clone(), form.clone(), presets.clone(), id.clone(), save.clone(), banner.clone());
            let (latest, closed) = (latest.clone(), closed.clone());
            Rc::new(move || {
                save.set_sensitive(!form.name.text().trim().is_empty());
                form.colors[5].0.set_visible(form.outlined());
                let turn = latest.get() + 1;
                latest.set(turn);
                let (view, form, presets, id, banner) = (view.clone(), form.clone(), presets.clone(), id.clone(), banner.clone());
                let (latest, closed) = (latest.clone(), closed.clone());
                glib::timeout_add_local_once(DRAFT_WAIT, move || {
                    if latest.get() != turn || closed.get() {
                        return;
                    }
                    let hint = t!("Open the deck on {device} to see it there.", device = view.device);
                    view.draft_theme(Some(form.read(&id, &presets)), move |shown| {
                        banner.set_title(&glib::markup_escape_text(&hint));
                        banner.set_revealed(!shown);
                    });
                });
            })
        };
        changed();
        // Another base starts from its colours and shape; connected before the preview, so the
        // phone is shown the result
        let (f, p) = (form.clone(), presets.clone());
        form.base.connect_selected_notify(move |base| {
            if let Some(preset) = p.get(base.selected() as usize) {
                f.set_looks(preset);
            }
        });
        form.on_change(changed);

        let (view, done) = (self.clone(), closed.clone());
        dialog.connect_closed(move |_| {
            done.set(true);
            view.draft_theme(None, |_| {});
        });
        let d = dialog.clone();
        cancel.connect_clicked(move |_| {
            d.close();
        });
        let (view, d) = (self.clone(), dialog.clone());
        let (list, form2) = (prefs.themes.clone(), form.clone());
        save.connect_clicked(move |save| {
            let theme = form2.read(&id, &presets);
            let mut next = list.clone();
            match index {
                Some(i) if i < next.len() => next[i] = theme,
                _ => next.push(theme),
            }
            save.set_sensitive(false);
            let (d, banner, save) = (d.clone(), banner.clone(), save.clone());
            view.save_themes(
                next,
                Some(Box::new(move |done| match done {
                    Ok(()) => {
                        d.close();
                    }
                    Err(why) => {
                        banner.set_title(&glib::markup_escape_text(&why));
                        banner.set_revealed(true);
                        save.set_sensitive(true);
                    }
                })),
            );
        });
        dialog.present(Some(&win.window));
        form.name.grab_focus();
    }
}
