// Your own deck themes on the deck's page: the list, and the editor that shows a theme on the
// phone while it is made (docs/protocol.md §4.26).
import QtQuick
import QtQuick.Controls as QQC2
import QtQuick.Dialogs
import QtQuick.Layouts
import org.kde.kirigami as Kirigami

ColumnLayout {
    id: section
    required property var app
    required property string phone
    required property string name
    // The library, the five built-in looks to start from, and whether this phone draws custom ones
    property var themes: []
    property var presets: []
    property bool drawsThemes: false
    property string error: ""
    // The library changed: the page asks again
    signal saved()

    spacing: Kirigami.Units.smallSpacing

    // Development aid (screenshots): LINKSY_SCREENSHOT_DECK_DIALOG=theme opens a new theme
    property bool shotOpened: false
    onPresetsChanged: {
        if (shotOpened || presets.length === 0 || backend.env("LINKSY_SCREENSHOT_DECK_DIALOG") !== "theme") return;
        shotOpened = true;
        editor.openFor(-1);
    }

    // A built-in look by the name the phone gives it
    function baseTitle(base) {
        return ({ stock: app.t("Stock"), dots: app.t("Dot Matrix"), eink: app.t("E-Ink"), term: app.t("Terminal"), pixel: app.t("Pixel") })[base] ?? base;
    }

    function capitalize(text) {
        return text.charAt(0).toUpperCase() + text.slice(1);
    }

    // The whole library goes back
    function saveThemes(list, done) {
        error = "";
        app.request("set_deck_themes", { themes: list }, (ok, err) => {
            if (ok) section.saved();
            else if (!done) section.error = section.capitalize(err);
            if (done) done(ok, ok ? "" : section.capitalize(err));
        });
    }

    RowLayout {
        Layout.fillWidth: true
        spacing: Kirigami.Units.largeSpacing
        Kirigami.Heading {
            level: 4
            font.weight: Font.DemiBold
            textFormat: Text.PlainText
            text: section.app.t("Your Themes")
        }
        Kirigami.Separator {
            Layout.fillWidth: true
            opacity: 0.6
        }
        QQC2.ToolButton {
            enabled: section.themes.length < 24 && section.presets.length > 0
            text: section.app.t("Add Theme…")
            onClicked: editor.openFor(-1)
        }
    }
    QQC2.Label {
        Layout.fillWidth: true
        wrapMode: Text.Wrap
        opacity: 0.7
        textFormat: Text.PlainText
        text: section.app.t("Looks of your own, made from one of the five built in. {device} shows one while you make it, and lists it in the deck's Theme.", { device: section.name })
            + (section.drawsThemes ? "" : " " + section.app.t("The Linksy on {device} shows each as the look it is based on until it is updated, or until it connects.", { device: section.name }))
    }
    Kirigami.InlineMessage {
        Layout.fillWidth: true
        visible: section.error !== ""
        type: Kirigami.MessageType.Error
        text: section.error
    }
    Repeater {
        model: section.themes
        delegate: Kirigami.AbstractCard {
            id: card
            required property var modelData
            required property int index
            Layout.fillWidth: true
            contentItem: RowLayout {
                spacing: Kirigami.Units.smallSpacing
                // The theme's background, a tile and a tile that is on
                Rectangle {
                    implicitWidth: Kirigami.Units.gridUnit * 3
                    implicitHeight: Kirigami.Units.gridUnit * 2
                    radius: Kirigami.Units.cornerRadius
                    color: card.modelData.screen
                    Row {
                        anchors.centerIn: parent
                        spacing: Kirigami.Units.smallSpacing
                        Repeater {
                            model: [card.modelData.tile, card.modelData.on]
                            delegate: Rectangle {
                                required property string modelData
                                width: Kirigami.Units.gridUnit
                                height: width
                                radius: Math.min(width / 2, (card.modelData.radius ?? 0) / 3)
                                color: modelData
                            }
                        }
                    }
                }
                ColumnLayout {
                    Layout.fillWidth: true
                    spacing: 0
                    QQC2.Label {
                        Layout.fillWidth: true
                        font.weight: Font.DemiBold
                        textFormat: Text.PlainText
                        elide: Text.ElideRight
                        text: card.modelData.name
                    }
                    QQC2.Label {
                        Layout.fillWidth: true
                        opacity: 0.7
                        font: Kirigami.Theme.smallFont
                        textFormat: Text.PlainText
                        text: section.baseTitle(card.modelData.base)
                    }
                }
                QQC2.ToolButton {
                    icon.name: section.app.sym("document-edit")
                    text: section.app.t("Edit Theme")
                    display: QQC2.AbstractButton.IconOnly
                    QQC2.ToolTip.text: text
                    QQC2.ToolTip.visible: hovered
                    onClicked: editor.openFor(card.index)
                }
                QQC2.ToolButton {
                    icon.name: section.app.sym("user-trash")
                    text: section.app.t("Remove Theme")
                    display: QQC2.AbstractButton.IconOnly
                    QQC2.ToolTip.text: text
                    QQC2.ToolTip.visible: hovered
                    onClicked: section.saveThemes(section.themes.filter((o, i) => i !== card.index))
                }
            }
        }
    }

    // A colour: its name and a swatch that opens the desktop's colour dialog
    component ColorRow: RowLayout {
        id: row
        property string title
        property color value
        signal picked()
        Layout.fillWidth: true
        QQC2.Label {
            Layout.fillWidth: true
            textFormat: Text.PlainText
            text: row.title
        }
        QQC2.Button {
            implicitWidth: Kirigami.Units.gridUnit * 4
            Accessible.name: row.title
            onClicked: {
                picker.selectedColor = row.value;
                picker.open();
            }
            contentItem: Rectangle {
                implicitHeight: Kirigami.Units.gridUnit
                radius: Kirigami.Units.cornerRadius
                color: row.value
                border.color: Kirigami.Theme.disabledTextColor
            }
        }
        ColorDialog {
            id: picker
            title: row.title
            onAccepted: {
                row.value = selectedColor;
                row.picked();
            }
        }
    }

    // A theme's editor: a new one, or the one at `editing`
    Kirigami.Dialog {
        id: editor
        property int editing: -1
        property string problem: ""
        // Whether the phone's deck shows what is being made
        property bool shown: true
        // Set while the fields are filled, which is no change of the user's
        property bool filling: false
        readonly property var borders: ["none", "line", "thick", "bevel"]
        readonly property var textures: ["plain", "dots", "scan"]
        readonly property var tints: ["base", "none", "fill", "icon"]
        readonly property var fonts: ["sans", "mono"]
        readonly property bool outlined: borderBox.currentIndex === 1 || borderBox.currentIndex === 2
        title: editing >= 0 ? section.app.t("Edit Theme") : section.app.t("Add Theme")
        preferredWidth: Kirigami.Units.gridUnit * 28
        padding: Kirigami.Units.largeSpacing
        standardButtons: Kirigami.Dialog.NoButton

        function openFor(index) {
            const theme = index >= 0 ? section.themes[index] : section.presets[0];
            editing = index;
            problem = "";
            shown = true;
            filling = true;
            nameField.text = theme.name;
            baseBox.currentIndex = Math.max(0, section.presets.findIndex(p => p.base === theme.base));
            setLooks(theme);
            filling = false;
            open();
            nameField.forceActiveFocus();
            draftSoon.restart();
        }

        // Everything a base look decides, taken from `theme`
        function setLooks(theme) {
            screenColor.value = theme.screen;
            inkColor.value = theme.ink;
            tileColor.value = theme.tile;
            onColor.value = theme.on;
            onInkColor.value = theme.on_ink;
            edgeColor.value = theme.edge ? theme.edge : theme.ink;
            radiusBox.value = theme.radius ?? 0;
            borderBox.currentIndex = Math.max(0, borders.indexOf(theme.border));
            textureBox.currentIndex = Math.max(0, textures.indexOf(theme.texture));
            tintBox.currentIndex = Math.max(0, tints.indexOf(theme.tint));
            fontBox.currentIndex = Math.max(0, fonts.indexOf(theme.font));
            capsBox.checked = theme.caps === true;
            glowBox.checked = theme.glow === true;
        }

        // "#rrggbb", as the protocol writes colours
        function hex(color) {
            const byte = v => Math.round(v * 255).toString(16).padStart(2, "0");
            return "#" + byte(color.r) + byte(color.g) + byte(color.b);
        }

        function read() {
            return {
                id: editing >= 0 ? section.themes[editing].id : "",
                name: nameField.text.trim(),
                base: section.presets[baseBox.currentIndex]?.base ?? "stock",
                screen: hex(screenColor.value),
                ink: hex(inkColor.value),
                tile: hex(tileColor.value),
                on: hex(onColor.value),
                on_ink: hex(onInkColor.value),
                edge: outlined ? hex(edgeColor.value) : "",
                radius: radiusBox.value,
                border: borders[borderBox.currentIndex],
                texture: textures[textureBox.currentIndex],
                tint: tints[tintBox.currentIndex],
                font: fonts[fontBox.currentIndex],
                caps: capsBox.checked,
                glow: glowBox.checked
            };
        }

        function changed() {
            if (!filling) draftSoon.restart();
        }

        function save() {
            if (nameField.text.trim() === "") return;
            const list = section.themes.slice();
            if (editing >= 0) list[editing] = read();
            else list.push(read());
            section.saveThemes(list, (ok, why) => {
                if (ok) editor.close();
                else editor.problem = why;
            });
        }

        onClosed: {
            draftSoon.stop();
            section.app.request("draft_deck_theme", { phone: section.phone, theme: null });
        }

        customFooterActions: [
            Kirigami.Action {
                text: editor.editing >= 0 ? section.app.t("Save") : section.app.t("Add")
                icon.name: "document-save"
                enabled: nameField.text.trim() !== ""
                onTriggered: editor.save()
            },
            Kirigami.Action {
                text: section.app.t("Cancel")
                icon.name: "dialog-cancel"
                onTriggered: editor.close()
            }
        ]

        ColumnLayout {
            spacing: Kirigami.Units.smallSpacing

            // A change waits for the next before the phone is told, so it isn't flooded
            Timer {
                id: draftSoon
                interval: 150
                onTriggered: section.app.request("draft_deck_theme", { phone: section.phone, theme: editor.read() },
                    (ok, shown) => editor.shown = ok && shown === true)
            }
            Kirigami.InlineMessage {
                Layout.fillWidth: true
                visible: editor.problem !== ""
                type: Kirigami.MessageType.Error
                text: editor.problem
            }
            Kirigami.InlineMessage {
                Layout.fillWidth: true
                visible: !editor.shown
                text: section.app.t("Open the deck on {device} to see it there.", { device: section.name })
            }
            QQC2.Label { text: section.app.t("Name") }
            QQC2.TextField {
                id: nameField
                Layout.fillWidth: true
                Layout.minimumWidth: Kirigami.Units.gridUnit * 18
                maximumLength: 40
                Accessible.name: section.app.t("Name")
                onTextEdited: editor.changed()
                onAccepted: editor.save()
            }
            QQC2.Label { text: section.app.t("Based On") }
            QQC2.ComboBox {
                id: baseBox
                Layout.fillWidth: true
                model: section.presets.map(p => section.baseTitle(p.base))
                Accessible.name: section.app.t("Based On")
                // Another base starts from its colours and shape
                onActivated: {
                    editor.setLooks(section.presets[currentIndex]);
                    editor.changed();
                }
            }

            Kirigami.Heading { level: 5; text: section.app.t("Colours") }
            ColorRow { id: screenColor; title: section.app.t("Background"); onPicked: editor.changed() }
            ColorRow { id: inkColor; title: section.app.t("Text and Icons"); onPicked: editor.changed() }
            ColorRow { id: tileColor; title: section.app.t("Tiles"); onPicked: editor.changed() }
            ColorRow { id: onColor; title: section.app.t("A Tile That Is On"); onPicked: editor.changed() }
            ColorRow { id: onInkColor; title: section.app.t("Text on It"); onPicked: editor.changed() }
            ColorRow { id: edgeColor; title: section.app.t("Outline"); visible: editor.outlined; onPicked: editor.changed() }

            Kirigami.Heading { level: 5; text: section.app.t("Shape and Type") }
            QQC2.Label { text: section.app.t("Corner Rounding") }
            QQC2.SpinBox {
                id: radiusBox
                from: 0
                to: 28
                Accessible.name: section.app.t("Corner Rounding")
                onValueModified: editor.changed()
            }
            QQC2.Label { text: section.app.t("Border") }
            QQC2.ComboBox {
                id: borderBox
                Layout.fillWidth: true
                model: [section.app.t("No Border"), section.app.t("Thin Line"), section.app.t("Thick Line"), section.app.t("Bevel")]
                Accessible.name: section.app.t("Border")
                onActivated: editor.changed()
            }
            QQC2.Label { text: section.app.t("Texture") }
            QQC2.ComboBox {
                id: textureBox
                Layout.fillWidth: true
                model: [section.app.t("Plain"), section.app.t("Dot Grid"), section.app.t("Scanlines")]
                Accessible.name: section.app.t("Texture")
                onActivated: editor.changed()
            }
            QQC2.Label { text: section.app.t("A Tile's Own Colour") }
            QQC2.ComboBox {
                id: tintBox
                Layout.fillWidth: true
                model: [section.app.t("As the Base Does"), section.app.t("Not Used"), section.app.t("Fills the Tile"), section.app.t("Colours the Icon")]
                Accessible.name: section.app.t("A Tile's Own Colour")
                onActivated: editor.changed()
            }
            QQC2.Label { text: section.app.t("Font") }
            QQC2.ComboBox {
                id: fontBox
                Layout.fillWidth: true
                model: [section.app.t("Sans"), section.app.t("Monospace")]
                Accessible.name: section.app.t("Font")
                onActivated: editor.changed()
            }
            QQC2.CheckBox {
                id: capsBox
                text: section.app.t("Capital Letters")
                onToggled: editor.changed()
            }
            QQC2.CheckBox {
                id: glowBox
                text: section.app.t("Glow")
                onToggled: editor.changed()
            }
        }
    }
}
