// Preferences: this computer's name, where files go, how devices connect, the terminal code.
// The sections are listed on the left and the chosen one is on the right.
import QtQuick
import QtQuick.Controls as QQC2
import QtQuick.Dialogs
import QtQuick.Layouts
import org.kde.kirigami as Kirigami
import org.kde.kirigamiaddons.formcard as FormCard

Kirigami.Page {
    id: page
    required property var app
    title: app.t("Preferences")

    // Room for the list of sections and a section beside it, when it opens as a dialog
    implicitWidth: Kirigami.Units.gridUnit * 56
    implicitHeight: Kirigami.Units.gridUnit * 38
    padding: 0

    readonly property var s: app.settings
    property var photos: null
    property var notifications: null
    property var updates: null
    readonly property var languages: JSON.parse(backend.languages())
    readonly property string address: backend.localAddress(app.status?.port ?? 0)

    Component.onCompleted: {
        app.request("photo_prefs", {}, (ok, p) => { if (ok) page.photos = p });
        app.request("notification_prefs", {}, (ok, p) => { if (ok) page.notifications = p });
        app.request("updates", {}, (ok, u) => { if (ok) page.updates = u });
        page.app.checkAutostart();
    }

    // Settings go back whole, with one field changed
    function update(change) {
        const next = Object.assign({}, s, change);
        app.request("update_settings", { settings: next }, (ok, err) => {
            if (ok) app.settings = next; else app.toast(err);
        });
    }

    // What the daemon has now (an app muted from a notification since this page opened)
    function refreshNotifications() {
        app.request("notification_prefs", {}, (ok, p) => { if (ok) page.notifications = p });
    }

    // Read first, so a mute made since this page opened isn't undone by the write
    function updateNotifications(change) {
        app.request("notification_prefs", {}, (ok0, fresh) => {
            const next = Object.assign({}, ok0 ? fresh : notifications, change);
            app.request("set_notification_prefs", { prefs: next }, (ok, err) => {
                if (ok) page.notifications = next; else app.toast(err);
            });
        });
    }

    FolderDialog {
        id: folderPicker
        title: app.t("Save Files To")
        currentFolder: page.s ? "file://" + page.s.download_dir : ""
        onAccepted: page.update({ download_dir: decodeURIComponent(selectedFolder.toString().replace(/^file:\/\//, "")) })
    }


    // The sections, in the list on the left
    readonly property var sections: [
        { key: "general", title: app.t("General"), icon: "preferences-system" },
        { key: "receiving", title: app.t("Receiving"), icon: "folder-download" },
        { key: "notifications", title: app.t("Phone Notifications"), icon: "preferences-desktop-notification" },
        { key: "connection", title: app.t("Connection"), icon: "network-wireless" },
        { key: "sharing", title: app.t("Screen Sharing"), icon: "video-display" },
        { key: "updates", title: app.t("Updates"), icon: "system-software-update", hidden: page.updates === null }
    ]
    // How wide a section's cards are, from the list's edge
    readonly property real cardWidth: Kirigami.Units.gridUnit * 44
    property int current: 0
    onCurrentChanged: if (sections[current].key === "notifications") refreshNotifications()

    // One section: scrolls by itself, cards a readable width
    component Section: Item {
        id: section
        default property alias cards: column.data
        QQC2.ScrollView {
            id: scroll
            anchors.fill: parent
            contentWidth: availableWidth
            ColumnLayout {
                id: column
                width: scroll.availableWidth
                spacing: Kirigami.Units.largeSpacing
            }
        }
    }

    RowLayout {
        anchors.fill: parent
        spacing: 0
        enabled: page.s !== null

        ListView {
            id: nav
            Layout.preferredWidth: Kirigami.Units.gridUnit * 13
            Layout.fillHeight: true
            clip: true
            model: page.sections.filter(x => !x.hidden)
            currentIndex: page.current
            delegate: QQC2.ItemDelegate {
                required property var modelData
                required property int index
                width: ListView.view.width
                text: modelData.title
                icon.name: modelData.icon
                highlighted: ListView.isCurrentItem
                onClicked: page.current = page.sections.findIndex(x => x.key === modelData.key)
            }
        }

        Kirigami.Separator { Layout.fillHeight: true }

        StackLayout {
            Layout.fillWidth: true
            Layout.fillHeight: true
            currentIndex: page.current

            // General
            Section {
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    Layout.topMargin: Kirigami.Units.largeSpacing
                    FormCard.FormHeader { title: app.t("General"); maximumWidth: page.cardWidth }
                    FormCard.FormTextFieldDelegate {
                        id: nameField
                        label: app.t("Device Name")
                        description: app.t("The name other devices see.")
                        text: page.s?.name ?? ""
                        onAccepted: if (text.trim()) page.update({ name: text.trim() })
                    }
                    FormCard.FormButtonDelegate {
                        text: app.t("Save")
                        enabled: nameField.text.trim() !== "" && nameField.text.trim() !== (page.s?.name ?? "")
                        onClicked: page.update({ name: nameField.text.trim() })
                    }
                    // For "Pair by Address" on networks that hide devices from each other
                    FormCard.FormButtonDelegate {
                        visible: page.address !== ""
                        text: app.t("Address")
                        description: page.address
                        icon.name: "edit-copy"
                        onClicked: { backend.setClipboard(page.address); app.toast(app.t("Address copied")) }
                    }
                    // Read when Linksy starts, so it offers to start Linksy (and its service) again
                    FormCard.FormComboBoxDelegate {
                        text: app.t("Language")
                        model: [app.t("System Default")].concat(page.languages.map(l => l.name))
                        currentIndex: page.languages.findIndex(l => l.code === backend.chosenLanguage()) + 1
                        onActivated: index => {
                            const why = backend.chooseLanguage(index === 0 ? "" : page.languages[index - 1].code);
                            if (why) return app.toast(why);
                            app.showPassiveNotification(app.t("Linksy uses it the next time it starts"), "long", app.t("Restart Now"), () => backend.restart());
                        }
                    }
                    // The service at every login, or only once Linksy is opened
                    FormCard.FormSwitchDelegate {
                        visible: page.app.autostart >= 0
                        text: page.app.t("Start When You Log In")
                        description: page.app.t("Linksy runs in the background, so your devices can reach it with the window closed.")
                        checked: page.app.autostart === 1
                        onToggled: {
                            page.app.setAutostart(checked);
                            checked = Qt.binding(() => page.app.autostart === 1);
                        }
                    }
                }
            }

            // Receiving
            Section {
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    Layout.topMargin: Kirigami.Units.largeSpacing
                    FormCard.FormHeader { title: app.t("Receiving"); maximumWidth: page.cardWidth }
                    FormCard.FormButtonDelegate {
                        text: app.t("Save Files To")
                        description: (page.s?.download_dir ?? "").replace(/^\/home\/[^/]+/, "~")
                        icon.name: "folder-open"
                        onClicked: folderPicker.open()
                    }
                    FormCard.FormSwitchDelegate {
                        text: app.t("Accept From Paired Devices")
                        description: app.t("Files from devices you paired arrive without asking.")
                        checked: page.s?.auto_accept ?? false
                        onToggled: page.update({ auto_accept: checked })
                    }
                    FormCard.FormSwitchDelegate {
                        visible: page.photos !== null
                        text: app.t("Import Photos From Phones")
                        description: app.t("New photos from your phone go to {folder}, in a folder named after it, without asking.", { folder: (page.photos?.folder ?? "").replace(/^\/home\/[^/]+/, "~") })
                        checked: page.photos?.import ?? false
                        onToggled: {
                            const next = Object.assign({}, page.photos, { import: checked });
                            app.request("set_photo_prefs", { prefs: next }, (ok, err) => { if (ok) page.photos = next; else app.toast(err) });
                        }
                    }
                }
            }

            // Phone notifications: on or off, codes copied, and the apps muted from a notification
            Section {
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    Layout.topMargin: Kirigami.Units.largeSpacing
                    visible: page.notifications !== null
                    FormCard.FormHeader { title: app.t("Phone Notifications"); maximumWidth: page.cardWidth }
                    FormCard.FormSwitchDelegate {
                        text: app.t("Show Phone Notifications")
                        description: app.t("Messages and alerts from your phone show up here, and you can reply to them. Your phone asks for permission first.")
                        checked: page.notifications?.show ?? true
                        onToggled: page.updateNotifications({ show: checked })
                    }
                    FormCard.FormSwitchDelegate {
                        text: app.t("Copy Codes Automatically")
                        description: app.t("A verification code in a message goes straight to the clipboard.")
                        checked: page.notifications?.copy_codes ?? true
                        onToggled: page.updateNotifications({ copy_codes: checked })
                    }
                }
                // The apps muted from a notification's Mute, each with its Unmute
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    visible: (page.notifications?.muted ?? []).length > 0
                    FormCard.FormHeader { title: app.t("Muted"); maximumWidth: page.cardWidth }
                    Repeater {
                        model: page.notifications?.muted ?? []
                        delegate: FormCard.FormTextDelegate {
                            required property var modelData
                            text: modelData.app_name
                            trailing: QQC2.Button {
                                text: app.t("Unmute")
                                onClicked: page.updateNotifications({ muted: page.notifications.muted.filter(m => m.app !== modelData.app) })
                            }
                        }
                    }
                }
            }

            // Connection
            Section {
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    Layout.topMargin: Kirigami.Units.largeSpacing
                    FormCard.FormHeader { title: app.t("Connection"); maximumWidth: page.cardWidth }
                    FormCard.FormSwitchDelegate {
                        text: app.t("Stay Connected")
                        description: app.t("Keep paired devices connected for instant sharing. Uses more battery; otherwise devices connect only when there's something to share.")
                        checked: page.s?.stay_connected ?? false
                        onToggled: page.update({ stay_connected: checked })
                    }
                    FormCard.FormSwitchDelegate {
                        text: app.t("Away From Home")
                        description: app.t("Reach your paired devices over the internet too, for a week after they were last on the same Wi-Fi. Everything stays encrypted end to end; Linksy's relay only helps them find each other.")
                        checked: page.s?.away ?? true
                        onToggled: page.update({ away: checked })
                    }
                    // Self-hosting: a relay of the user's own, instead of Linksy's (linksy-server)
                    FormCard.FormTextFieldDelegate {
                        id: relayField
                        label: app.t("Relay Server")
                        description: app.t("Away from home goes through Linksy's relay unless you give one you host yourself, as https://relay.example.com. Set the same relay on every device.")
                        text: page.s?.relay ?? ""
                        placeholderText: "https://relay.example.com"
                        // Blank: back to Linksy's own relay
                        onAccepted: page.update({ relay: text.trim() || null })
                    }
                    FormCard.FormButtonDelegate {
                        text: app.t("Save")
                        enabled: relayField.text.trim() !== (page.s?.relay ?? "")
                        onClicked: page.update({ relay: relayField.text.trim() || null })
                    }
                }
            }

            // The screen other devices see, and the terminal
            Section {
                // The screen other devices see: picked in the desktop's dialog once, then remembered
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    Layout.topMargin: Kirigami.Units.largeSpacing
                    FormCard.FormHeader { title: app.t("Screen Sharing"); maximumWidth: page.cardWidth }
                    FormCard.FormButtonDelegate {
                        id: chooseAgain
                        text: app.t("Choose the Screen Again")
                        description: app.t("Linksy remembers the screen you picked when a device first asked to see or control this computer. Choose again to pick another monitor the next time one asks.")
                        icon.name: "video-display"
                        onClicked: app.request("forget_screen", {}, (ok, err) => {
                            if (!ok) return app.toast(err);
                            chooseAgain.enabled = false;
                            app.toast(app.t("The next time a device asks, you pick the screen."));
                        })
                    }
                }
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    FormCard.FormHeader { title: app.t("Terminal"); maximumWidth: page.cardWidth }
                    FormCard.FormTextDelegate {
                        text: app.t("Phones you allow (on their page) can open a shell on this computer after typing this code. It's checked here; the phone never keeps it.")
                    }
                    FormCard.FormTextFieldDelegate {
                        id: code
                        label: app.t("Terminal Code")
                        description: app.t("At least 6 characters (digits are easiest on a phone). Your phone asks for it every time a terminal opens; only this computer knows it. 5 wrong in a row lock it out.")
                        echoMode: TextInput.Password
                        placeholderText: app.terminal.code_set ? app.t("New code") : app.t("Not set: no phone can open a terminal")
                    }
                    FormCard.FormButtonDelegate {
                        text: app.terminal.code_set ? app.t("Change…").replace("…", "") : app.t("Set")
                        enabled: code.text.length >= 6
                        onClicked: app.request("set_terminal_code", { code: code.text }, (ok, err) => {
                            if (!ok) return app.toast(err);
                            code.text = "";
                            app.toast(app.t("Terminal code set"));
                            app.request("terminal_status", {}, (ok2, st) => { if (ok2) app.terminal = st });
                        })
                    }
                    FormCard.FormButtonDelegate {
                        visible: app.terminal.code_set
                        icon.name: "edit-delete"
                        text: app.t("Turn Off")
                        description: app.t("Forget the code: no phone can open a terminal, and running ones end")
                        onClicked: app.request("set_terminal_code", { code: null }, () =>
                            app.request("terminal_status", {}, (ok, st) => { if (ok) app.terminal = st }))
                    }
                }
            }

            // Updates
            Section {
                FormCard.FormCard {
                    Layout.fillWidth: true
                    Layout.alignment: Qt.AlignLeft | Qt.AlignTop
                    Layout.maximumWidth: page.cardWidth
                    Layout.leftMargin: Kirigami.Units.gridUnit
                    maximumWidth: page.cardWidth
                    autoSeparators: true
                    Layout.topMargin: Kirigami.Units.largeSpacing
                    visible: page.updates !== null
                    FormCard.FormHeader { title: app.t("Updates"); maximumWidth: page.cardWidth }
                    FormCard.FormSwitchDelegate {
                        text: app.t("Check for Updates")
                        description: app.t("Once a day, Linksy asks linksy.diary.mg for the newest version. Nothing about you or your devices is sent.") + " " + app.t("This is Linksy {version}.", { version: page.updates?.current ?? "" })
                        checked: page.updates?.prefs.check ?? true
                        onToggled: app.request("set_update_prefs", { prefs: { check: checked } }, (ok, err) => {
                            if (!ok) app.toast(err);
                            app.refreshUpdates();
                        })
                    }
                }
            }
        }
    }
}
