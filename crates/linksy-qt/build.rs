use cxx_qt_build::{CxxQtBuilder, QmlModule};

fn main() {
    // The QML goes in as plain resources, not as QmlModule::qml_files: cxx-qt runs qmlcachegen
    // over a module's QML files, and the C++ that generates calls Qt's private API
    // (QQmlPrivate::AOTCompiledContext::mark, AOTLookupValidation::validateLookupSignature),
    // symbols versioned Qt_<x.y.z>_PRIVATE_API. A linksy-qt built that way only starts with
    // the exact Qt it was built against, so every Qt update of a rolling distribution broke
    // it ("version `Qt_6.12.0_PRIVATE_API' not found"). Qt compiles plain QML when the window
    // opens and keeps the result in its disk cache. Without a prefix they land under the
    // module's qrc:/qt/qml/mg/diary/linksy/, where app.h loads qml/Main.qml.
    let qml_files = [
        "qml/Main.qml",
        "qml/DevicesPage.qml",
        "qml/DevicePage.qml",
        "qml/ActivityRow.qml",
        "qml/CornerPanel.qml",
        "qml/TransfersTab.qml",
        "qml/Island.qml",
        "qml/InviteDialog.qml",
        "qml/PrefsPage.qml",
        "qml/ScreenPage.qml",
        "qml/ScreenVideo.qml",
        "qml/SetupPage.qml",
        "qml/CameraPage.qml",
        "qml/UsbPage.qml",
        "qml/ControlsCard.qml",
        "qml/DoctorPage.qml",
        "qml/DeckView.qml",
        "qml/DeckThemes.qml",
        "qml/WhatsNew.qml",
        "qml/UpgradeDialog.qml",
        "qml/PhoneFiles.qml",
        "qml/FilesTab.qml",
        "qml/PhoneGallery.qml",
        "qml/GalleryTab.qml",
        "qml/KeyedList.qml",
        "qml/Inbox.qml",
        "qml/InboxTab.qml",
        "qml/OnboardingPage.qml",
    ];
    let builder = CxxQtBuilder::new_qml_module(QmlModule::new("mg.diary.linksy"))
        .qrc_resources(qml_files)
        .qt_module("Quick")
        .qt_module("QuickControls2")
        .qt_module("Widgets")
        .qt_module("Network")
        .files(["src/backend.rs", "src/app.rs"]);
    // GStreamer, for other devices' screens (include/linksy-qt/video.h); probing also links it
    let gst = pkg_config::probe_library("gstreamer-1.0").expect("GStreamer development files (gstreamer1-devel)");
    // SAFETY: only adds include folders (this crate's and GStreamer's); no flag that changes
    // how the generated code is compiled.
    let builder = unsafe {
        builder.cc_builder(move |cc| {
            cc.include("include");
            cc.includes(&gst.include_paths);
        })
    };
    builder.build();
}
