//! End-to-end tests: two nodes on loopback, discovery off, consent answered by a helper.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use linksy_core::gallery::GalleryAnswer;
use linksy_core::{
    AppHave, AppInfo, AppProbe, AppSend, AppState, DirectReady, PreflightAnswer, Battery, CallState, Config, ControlMsg, ConversationMessage, DeckAction, DeckFace, DeckKind, DeckLayout, DeckLayouts, DeckRefusal, DeckTheme, DeckThemeDef, DeckTile, DirectGroup, DirectPlan, DirectStep, Error, Event, FsEntry, FsRequest, GalleryAlbum, GalleryCursor, GalleryItem, GalleryRequest, MediaCommand, MediaPlayer, MediaState, Node,
    NotificationButton, RemoteNotification, Route, SessionKind, SmsThread, Skip, VolumeState, Link,
};
use tokio::io::AsyncReadExt;
use tempfile::TempDir;
use tokio::sync::broadcast;

struct Dev {
    node: Node,
    dir: TempDir,
}

impl Dev {
    fn downloads(&self) -> PathBuf {
        self.dir.path().join("downloads")
    }
}

fn config(dir: &Path, name: &str) -> Config {
    let mut c = Config::new(dir.join("data"), dir.join("downloads"), name);
    c.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
    c.discovery = false;
    c
}

async fn dev(name: &str) -> Dev {
    dev_with(name, |_| {}).await
}

async fn dev_with(name: &str, tweak: impl FnOnce(&mut Config)) -> Dev {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path(), name);
    tweak(&mut c);
    // Away bridges are on IPv6's loopback on a Mac: the node listens there too, as the service does
    if cfg!(target_os = "macos") && c.away {
        c.bind = IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED);
    }
    let node = Node::start(c).await.unwrap();
    Dev { node, dir }
}

/// Answer every pairing/transfer request on `node` with `accept`.
fn auto_answer(node: &Node, accept: bool) {
    let mut rx = node.subscribe();
    let node = node.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            match ev {
                Event::PairingRequest { request, .. } => {
                    node.respond(request, accept);
                }
                Event::TransferRequest { transfer, .. } => {
                    node.respond(transfer, accept);
                }
                // A display is shown at a phone-like 2400×1080, to check the size travels.
                Event::SessionRequest { request, kind: SessionKind::Display, .. } => {
                    node.respond_session(request, accept, Some((2400, 1080)));
                }
                Event::SessionRequest { request, .. } => {
                    node.respond(request, accept);
                }
                _ => {}
            }
        }
    });
}

async fn wait_for<T>(rx: &mut broadcast::Receiver<Event>, mut f: impl FnMut(&Event) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ev = rx.recv().await.expect("event stream closed");
            if std::env::var("LINKSY_TRACE").is_ok() { eprintln!("event: {ev:?}"); }
            if let Some(v) = f(&ev) {
                return v;
            }
        }
    })
    .await
    .expect("timed out waiting for event")
}

async fn paired() -> (Dev, Dev) {
    paired_with(|_| {}).await
}

async fn paired_with(tweak: impl Fn(&mut Config)) -> (Dev, Dev) {
    let a = dev_with("Alpha", &tweak).await;
    let b = dev_with("Beta", &tweak).await;
    auto_answer(&a.node, true);
    auto_answer(&b.node, true);
    let mut rb = b.node.subscribe();
    let mut addr = b.node.local_addr().unwrap();
    // Bound to [::]: dial IPv6 loopback (Windows sockets don't take IPv4 there by default).
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv6Addr::LOCALHOST.into());
    }
    b.node.open_pairing();
    let got = a.node.pair(addr).await.unwrap();
    assert_eq!(got.name, "Beta");
    wait_for(&mut rb, |e| matches!(e, Event::Connected { .. }).then_some(())).await;
    (a, b)
}

#[tokio::test]
async fn pairing_shows_same_code_and_trusts_both_ways() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    let mut ra = a.node.subscribe();
    let mut rb = b.node.subscribe();
    auto_answer(&a.node, true);
    auto_answer(&b.node, true);

    b.node.open_pairing();
    a.node.pair(b.node.local_addr().unwrap()).await.unwrap();
    let code_a = wait_for(&mut ra, |e| match e {
        Event::PairingRequest { code, incoming: false, older: false, .. } => Some(code.clone()),
        _ => None,
    })
    .await;
    let code_b = wait_for(&mut rb, |e| match e {
        Event::PairingRequest { code, incoming: true, .. } => Some(code.clone()),
        _ => None,
    })
    .await;
    assert_eq!(code_a, code_b);
    assert_eq!(code_a.len(), 6);

    wait_for(&mut rb, |e| matches!(e, Event::Paired { .. }).then_some(())).await;
    assert!(a.node.trusted().iter().any(|t| t.device.id == b.node.info().id));
    assert!(b.node.trusted().iter().any(|t| t.device.id == a.node.info().id));
    let views = a.node.devices();
    assert!(views[0].connected && views[0].trusted);
}

/// The discovery key `dev` announces with (docs/protocol.md §4.16).
fn discovery_key(dev: &Dev) -> String {
    hex::encode(std::fs::read(dev.dir.path().join("data/discovery.key")).unwrap())
}

/// The discovery key `dev` has stored for `of`, once it arrives.
async fn stored_key(dev: &Dev, of: &Dev, not: Option<&str>) -> String {
    let id = of.node.info().id;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let key = dev.node.trusted().into_iter().find(|t| t.device.id == id).and_then(|t| t.discovery_key);
            if let Some(key) = key.filter(|k| Some(k.as_str()) != not) {
                return key;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no discovery key arrived")
}

#[tokio::test]
async fn paired_devices_share_discovery_keys_and_forgetting_rotates_them() {
    let (a, b) = paired().await;
    assert_eq!(stored_key(&b, &a, None).await, discovery_key(&a));
    assert_eq!(stored_key(&a, &b, None).await, discovery_key(&b));

    let c = dev("Gamma").await;
    auto_answer(&c.node, true);
    a.node.open_pairing();
    c.node.pair(a.node.local_addr().unwrap()).await.unwrap();
    let old = stored_key(&c, &a, None).await;
    assert_eq!(old, discovery_key(&a));

    // Forgetting Beta: a new key, sent to Gamma right away; Beta's copy is useless now.
    assert!(a.node.forget(&b.node.info().id).unwrap());
    let new = stored_key(&c, &a, Some(&old)).await;
    assert_eq!(new, discovery_key(&a));
    assert_ne!(stored_key(&b, &a, None).await, new);
}

#[tokio::test]
async fn declined_pairing_trusts_nobody() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    auto_answer(&a.node, true);
    auto_answer(&b.node, false);
    b.node.open_pairing();
    let err = a.node.pair(b.node.local_addr().unwrap()).await.unwrap_err();
    assert!(matches!(err, Error::Declined), "{err}");
    assert!(a.node.trusted().is_empty());
    assert!(b.node.trusted().is_empty());
}

#[tokio::test]
async fn unpaired_device_cannot_connect() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    let err = a.node.connect(b.node.local_addr().unwrap()).await.unwrap_err();
    assert!(matches!(err, Error::NotPaired), "{err}");
}

fn loopback(node: &Node) -> std::net::SocketAddr {
    let mut addr = node.local_addr().unwrap();
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv6Addr::LOCALHOST.into());
    }
    addr
}

#[tokio::test]
async fn an_address_reconnects_a_paired_device_without_pairing_again() {
    let (a, b) = paired().await;
    let mut rb = b.node.subscribe();
    b.node.open_pairing();
    let got = a.node.connect_or_pair(loopback(&b.node)).await.unwrap();
    assert_eq!(got.name, "Beta");
    // No second pairing was asked for on the other side
    let asked = tokio::time::timeout(Duration::from_millis(600), async {
        loop {
            if let Ok(Event::PairingRequest { .. }) = rb.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(asked.is_err(), "a paired device was asked to pair again");
    assert_eq!(a.node.trusted().len(), 1);
}

#[tokio::test]
async fn an_address_of_a_device_not_paired_yet_pairs_with_it() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    auto_answer(&a.node, true);
    auto_answer(&b.node, true);
    let mut rb = b.node.subscribe();
    b.node.open_pairing();
    let got = a.node.connect_or_pair(loopback(&b.node)).await.unwrap();
    assert_eq!(got.name, "Beta");
    wait_for(&mut rb, |e| matches!(e, Event::Connected { .. }).then_some(())).await;
    assert_eq!((a.node.trusted().len(), b.node.trusted().len()), (1, 1));
}

/// Whether `to` was asked before the transfer `id` completed there.
async fn was_asked(rx: &mut broadcast::Receiver<Event>, id: uuid::Uuid) -> bool {
    let mut asked = false;
    wait_for(rx, |e| {
        match e {
            Event::TransferRequest { .. } => asked = true,
            Event::TransferComplete { transfer, .. } if *transfer == id => return Some(()),
            Event::TransferFailed { reason, .. } => panic!("transfer failed: {reason}"),
            _ => {}
        }
        None
    })
    .await;
    asked
}

#[tokio::test]
async fn a_snap_that_was_asked_for_is_taken_without_asking() {
    let (computer, phone) = paired_with(|c| c.features = vec!["snap".into()]).await;
    let mut rc = computer.node.subscribe();
    let mut rp = phone.node.subscribe();
    let picture = phone.dir.path().join("snap.jpg");
    std::fs::write(&picture, b"not really a jpeg").unwrap();

    computer.node.request_snap(&phone.node.info().id).await.unwrap();
    wait_for(&mut rp, |e| matches!(e, Event::SnapRequest { .. }).then_some(())).await;

    let id = phone.node.send_files(&computer.node.info().id, vec![picture.clone()]).await.unwrap();
    assert!(!was_asked(&mut rc, id).await, "the snap was asked about");
    assert!(computer.downloads().join("snap.jpg").exists());

    // One request, one picture: the next image asks as usual
    let id = phone.node.send_files(&computer.node.info().id, vec![picture]).await.unwrap();
    assert!(was_asked(&mut rc, id).await, "a second picture was taken without asking");
}

#[tokio::test]
async fn a_picture_nobody_asked_for_still_asks() {
    let (computer, phone) = paired_with(|c| c.features = vec!["snap".into()]).await;
    let mut rc = computer.node.subscribe();
    let picture = phone.dir.path().join("photo.jpg");
    std::fs::write(&picture, b"x").unwrap();
    let id = phone.node.send_files(&computer.node.info().id, vec![picture]).await.unwrap();
    assert!(was_asked(&mut rc, id).await);
}

#[tokio::test]
async fn only_an_image_or_a_pdf_counts_as_the_snap() {
    let (computer, phone) = paired_with(|c| c.features = vec!["snap".into()]).await;
    let mut rc = computer.node.subscribe();
    computer.node.request_snap(&phone.node.info().id).await.unwrap();
    let other = phone.dir.path().join("notes.txt");
    std::fs::write(&other, b"x").unwrap();
    let id = phone.node.send_files(&computer.node.info().id, vec![other]).await.unwrap();
    assert!(was_asked(&mut rc, id).await);
}

#[tokio::test]
async fn a_phone_that_cannot_snap_is_not_asked() {
    let (computer, phone) = paired().await;
    let err = computer.node.request_snap(&phone.node.info().id).await.unwrap_err();
    assert!(matches!(err, Error::Unsupported), "{err}");
}

#[tokio::test]
async fn a_phone_can_say_why_it_cannot_snap() {
    let (computer, phone) = paired_with(|c| c.features = vec!["snap".into()]).await;
    let mut rc = computer.node.subscribe();
    let mut rp = phone.node.subscribe();
    computer.node.request_snap(&phone.node.info().id).await.unwrap();
    wait_for(&mut rp, |e| matches!(e, Event::SnapRequest { .. }).then_some(())).await;
    phone.node.refuse_snap(&computer.node.info().id, "Linksy needs the camera permission").await.unwrap();
    let reason = wait_for(&mut rc, |e| match e {
        Event::SnapRefused { reason, .. } => Some(reason.clone()),
        _ => None,
    })
    .await;
    assert_eq!(reason, "Linksy needs the camera permission");
    // Refused: a picture sent anyway is not expected any more
    let picture = phone.dir.path().join("late.jpg");
    std::fs::write(&picture, b"x").unwrap();
    let id = phone.node.send_files(&computer.node.info().id, vec![picture]).await.unwrap();
    assert!(was_asked(&mut rc, id).await);
}

#[tokio::test]
async fn a_phones_controls_are_watched_changed_and_refused() {
    use linksy_core::{ControlsChange, ControlsState, Dnd, Ringer};
    let (computer, phone) = paired().await;
    let (cid, pid) = (computer.node.info().id, phone.node.info().id);
    let (mut rc, mut rp) = (computer.node.subscribe(), phone.node.subscribe());
    let state = |seq| ControlsState { seq, media: 0.5, ringtone: 0.8, alarm: 1.0, ringer: Ringer::Normal, dnd: Dnd::Off, dnd_access: true, flashlight: Some(false) };

    computer.node.watch_controls(&pid, true).await.unwrap();
    wait_for(&mut rp, |e| matches!(e, Event::ControlsWatch { on: true, .. }).then_some(())).await;

    // Sent out of order: the older one is dropped
    phone.node.send_controls_state(&cid, &state(2)).await.unwrap();
    phone.node.send_controls_state(&cid, &state(1)).await.unwrap();
    phone.node.send_controls_state(&cid, &state(3)).await.unwrap();
    let first = wait_for(&mut rc, |e| match e { Event::ControlsState { state, .. } => Some(state.seq), _ => None }).await;
    let second = wait_for(&mut rc, |e| match e { Event::ControlsState { state, .. } => Some(state.seq), _ => None }).await;
    assert_eq!((first, second), (2, 3));

    // A level out of range is brought within it, and nothing at all is not sent
    computer.node.set_controls(&pid, ControlsChange { media: Some(2.0), dnd: Some(Dnd::Priority), flashlight: Some(true), ..Default::default() }).await.unwrap();
    let change = wait_for(&mut rp, |e| match e { Event::ControlsSet { change, .. } => Some(*change), _ => None }).await;
    assert_eq!((change.media, change.dnd, change.flashlight, change.ringer), (Some(1.0), Some(Dnd::Priority), Some(true), None));
    assert!(computer.node.set_controls(&pid, ControlsChange::default()).await.is_err());

    // The phone says why it didn't do one
    phone.node.refuse_controls(&cid, "dnd", "Allow Do Not Disturb access to Linksy on the phone first").await.unwrap();
    let (what, reason) = wait_for(&mut rc, |e| match e { Event::ControlsRefused { what, reason, .. } => Some((what.clone(), reason.clone())), _ => None }).await;
    assert_eq!((what.as_str(), reason.as_str()), ("dnd", "Allow Do Not Disturb access to Linksy on the phone first"));
}

#[tokio::test]
async fn a_phone_tells_how_far_its_display_is_turned() {
    let (computer, phone) = paired().await;
    let cid = computer.node.info().id;
    let mut rc = computer.node.subscribe();
    // Only the four ways a display can be turned
    assert!(phone.node.send_screen_rotation(&cid, 45).await.is_err());
    assert!(phone.node.send_screen_rotation(&cid, 360).await.is_err());
    phone.node.send_screen_rotation(&cid, 270).await.unwrap();
    let degrees = wait_for(&mut rc, |e| match e { Event::ScreenRotation { degrees, .. } => Some(*degrees), _ => None }).await;
    assert_eq!(degrees, 270);
}

#[tokio::test]
async fn a_computers_notification_shows_on_the_phone() {
    let (computer, phone) = paired().await;
    let pid = phone.node.info().id;
    let mut rp = phone.node.subscribe();
    // Cut to what a notification holds, so a long one can't fill the phone
    let long = "x".repeat(5000);
    computer.node.send_computer_notification(&pid, "n1", "Thunderbird", "Mum", &long, 1760945000123).await.unwrap();
    let (key, app, title, body, at) = wait_for(&mut rp, |e| match e {
        Event::ComputerNotification { key, app, title, body, at_ms, .. } => Some((key.clone(), app.clone(), title.clone(), body.clone(), *at_ms)),
        _ => None,
    })
    .await;
    assert_eq!((key.as_str(), app.as_str(), title.as_str(), at), ("n1", "Thunderbird", "Mum", 1760945000123));
    assert_eq!(body.chars().count(), 1000);
}

#[tokio::test]
async fn sends_files_and_folders_intact() {
    let (a, b) = paired().await;
    let src = a.dir.path().join("out");
    std::fs::create_dir_all(src.join("Album/sub")).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    std::fs::write(src.join("big.bin"), &big).unwrap();
    std::fs::write(src.join("Album/a.txt"), b"hello").unwrap();
    std::fs::write(src.join("Album/sub/empty"), b"").unwrap();

    let mut ra = a.node.subscribe();
    let mut rb = b.node.subscribe();
    let id = a.node.send_files(&b.node.info().id, vec![src.join("big.bin"), src.join("Album")]).await.unwrap();

    let saved = wait_for(&mut rb, |e| match e {
        Event::TransferComplete { transfer, saved } if *transfer == id => Some(saved.clone()),
        Event::TransferFailed { reason, .. } => panic!("receiver failed: {reason}"),
        _ => None,
    })
    .await;
    wait_for(&mut ra, |e| match e {
        Event::TransferComplete { transfer, .. } if *transfer == id => Some(()),
        Event::TransferFailed { reason, .. } => panic!("sender failed: {reason}"),
        _ => None,
    })
    .await;

    assert_eq!(saved.len(), 3);
    let dl = b.downloads();
    assert_eq!(std::fs::read(dl.join("big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(dl.join("Album/a.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(dl.join("Album/sub/empty")).unwrap(), b"");
}

#[tokio::test]
async fn declined_transfer_writes_nothing() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    // Pair with consent, then refuse files.
    auto_answer(&a.node, true);
    let mut rb = b.node.subscribe();
    let node_b = b.node.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rb.recv().await {
            match ev {
                Event::PairingRequest { request, .. } => {
                    node_b.respond(request, true);
                }
                Event::TransferRequest { transfer, .. } => {
                    node_b.respond(transfer, false);
                }
                _ => {}
            }
        }
    });
    b.node.open_pairing();
    a.node.pair(b.node.local_addr().unwrap()).await.unwrap();

    let f = a.dir.path().join("x.txt");
    std::fs::write(&f, b"secret").unwrap();
    let mut ra = a.node.subscribe();
    let id = a.node.send_files(&b.node.info().id, vec![f]).await.unwrap();
    let reason = wait_for(&mut ra, |e| match e {
        Event::TransferFailed { transfer, reason } if *transfer == id => Some(reason.clone()),
        Event::TransferComplete { .. } => panic!("should not complete"),
        _ => None,
    })
    .await;
    assert!(reason.contains("declined"), "{reason}");
    assert!(!b.downloads().join("x.txt").exists());
}

#[tokio::test]
async fn resumes_partial_file_and_rejects_corrupt_one() {
    let (a, b) = paired().await;
    let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
    let f = a.dir.path().join("video.mp4");
    std::fs::write(&f, &data).unwrap();
    let dl = b.downloads();
    std::fs::create_dir_all(&dl).unwrap();

    // Good partial: first 400 kB already here.
    std::fs::write(dl.join("video.mp4.linksy-part"), &data[..400_000]).unwrap();
    let mut rb = b.node.subscribe();
    let id = a.node.send_files(&b.node.info().id, vec![f.clone()]).await.unwrap();
    let first_progress = wait_for(&mut rb, |e| match e {
        Event::TransferProgress { transfer, bytes, .. } if *transfer == id => Some(*bytes),
        _ => None,
    })
    .await;
    assert_eq!(first_progress, 400_000, "progress starts at the resumed offset");
    wait_for(&mut rb, |e| match e {
        Event::TransferComplete { transfer, .. } if *transfer == id => Some(()),
        Event::TransferFailed { reason, .. } => panic!("{reason}"),
        _ => None,
    })
    .await;
    assert_eq!(std::fs::read(dl.join("video.mp4")).unwrap(), data);

    // Corrupt partial: the whole-file hash must catch it and nothing is saved.
    let mut bad = data[..400_000].to_vec();
    bad[10] ^= 0xff;
    std::fs::write(dl.join("video (1).mp4.linksy-part"), &bad).unwrap();
    let id = a.node.send_files(&b.node.info().id, vec![f]).await.unwrap();
    let reason = wait_for(&mut rb, |e| match e {
        Event::TransferFailed { transfer, reason } if *transfer == id => Some(reason.clone()),
        Event::TransferComplete { transfer, .. } if *transfer == id => panic!("corrupt file accepted"),
        _ => None,
    })
    .await;
    assert!(reason.contains("checksum"), "{reason}");
    assert!(!dl.join("video (1).mp4").exists());
    assert!(!dl.join("video (1).mp4.linksy-part").exists(), "bad partial removed so a retry starts clean");
}

#[tokio::test]
async fn gallery_pages_thumbnails_and_photos_asked_for() {
    let (phone, pc) = paired().await;
    let phone_id = phone.node.info().id;
    let mut calls = phone.node.incoming_gallery().unwrap();
    let photo = phone.dir.path().join("IMG_1.jpg");
    std::fs::write(&photo, b"jpeg bytes").unwrap();
    let serving = phone.node.clone();
    tokio::spawn(async move {
        while let Some(call) = calls.recv().await {
            let from = call.from.id;
            match call.request.clone() {
                GalleryRequest::Albums => call.albums(vec![GalleryAlbum { id: "camera".into(), name: "Camera".into(), count: 1 }]).await.unwrap(),
                GalleryRequest::Items { before: None, limit, .. } => {
                    assert_eq!(limit, 500, "pages are capped");
                    let item = GalleryItem { id: "1".into(), name: "IMG_1.jpg".into(), video: false, taken_ms: 1000, size: 10, duration_ms: None };
                    call.items(vec![item], true).await.unwrap()
                }
                GalleryRequest::Items { .. } => call.items(vec![], false).await.unwrap(),
                GalleryRequest::Thumb { id, size } if id == "1" => {
                    assert_eq!(size, 1024, "thumbnails are capped");
                    call.thumb(b"thumb").await.unwrap()
                }
                GalleryRequest::Thumb { .. } => call.error("no such photo").await.unwrap(),
                GalleryRequest::Send { ids, transfer } => {
                    assert_eq!(ids, ["1"]);
                    call.ok().await.unwrap();
                    serving.send_gallery(&from, vec![photo.clone()], transfer).await.unwrap();
                }
            }
        }
    });

    let Ok(GalleryAnswer::Albums(albums)) = pc.node.gallery(&phone_id, GalleryRequest::Albums).await else { panic!("no albums") };
    assert_eq!(albums[0].name, "Camera");
    let Ok(GalleryAnswer::Items { items, more: true }) = pc.node.gallery(&phone_id, GalleryRequest::Items { album: None, before: None, limit: 10_000 }).await else { panic!("no first page") };
    assert_eq!(items.len(), 1);
    let before = Some(GalleryCursor { taken_ms: items[0].taken_ms, id: items[0].id.clone() });
    let Ok(GalleryAnswer::Items { items, more: false }) = pc.node.gallery(&phone_id, GalleryRequest::Items { album: None, before, limit: 50 }).await else { panic!("no last page") };
    assert!(items.is_empty());
    let Ok(GalleryAnswer::Thumb(jpeg)) = pc.node.gallery(&phone_id, GalleryRequest::Thumb { id: "1".into(), size: 4000 }).await else { panic!("no thumbnail") };
    assert_eq!(jpeg, b"thumb");
    let missing = pc.node.gallery(&phone_id, GalleryRequest::Thumb { id: "2".into(), size: 256 }).await;
    assert!(matches!(missing, Err(Error::Invalid(m)) if m.contains("no such")));

    // Photos it asked for come without asking, though it takes no imports.
    let mut on_pc = pc.node.subscribe();
    let into = pc.dir.path().join("pictures");
    let id = pc.node.gallery_send(&phone_id, vec!["1".into()], into.clone()).await.unwrap();
    let saved = wait_for(&mut on_pc, |e| match e {
        Event::TransferRequest { transfer, .. } if *transfer == id => panic!("asked about photos it asked for"),
        Event::TransferComplete { transfer, saved } if *transfer == id => Some(saved.clone()),
        Event::TransferFailed { transfer, reason } if *transfer == id => panic!("{reason}"),
        _ => None,
    })
    .await;
    assert_eq!(saved, [into.join("IMG_1.jpg")]);
    assert_eq!(std::fs::read(&saved[0]).unwrap(), b"jpeg bytes");
    assert!(pc.node.gallery_send(&phone_id, vec![], into).await.is_err());
}

#[tokio::test]
async fn gallery_unserved_says_so() {
    let (phone, pc) = paired().await;
    let answer = pc.node.gallery(&phone.node.info().id, GalleryRequest::Albums).await;
    assert!(matches!(answer, Err(Error::Invalid(m)) if m.contains("doesn't share its photos")));
}

#[tokio::test]
async fn deck_and_conversation_history_travel() {
    let (phone, pc) = paired().await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    let (mut on_pc, mut on_phone) = (pc.node.subscribe(), phone.node.subscribe());

    phone.node.deck_open(&pc_id, true).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::DeckOpen { .. }).then_some(())).await;
    let action = DeckAction { id: "system.restart".into(), name: "Restart".into(), kind: DeckKind::Button, group: "System".into(), confirm: Some("Restart Beta?".into()), icon: None };
    pc.node.deck_actions(&phone_id, vec![action.clone()]).await.unwrap();
    let got = wait_for(&mut on_phone, |e| match e {
        Event::DeckActions { actions, .. } => Some(actions.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, [action]);
    phone.node.deck_run(&pc_id, "sound.volume", Some(1.7)).await.unwrap();
    let run = wait_for(&mut on_pc, |e| match e {
        Event::DeckRun { action, value, .. } => Some((action.clone(), *value)),
        _ => None,
    })
    .await;
    assert_eq!(run, ("sound.volume".to_string(), Some(1.0)), "a slider's value is kept within 0 to 1");
    phone.node.deck_open(&pc_id, false).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::DeckClose { .. }).then_some(())).await;

    pc.node.inbox_history(&phone_id, "com.whatsapp", "Family", 5000, 10_000).await.unwrap();
    let limit = wait_for(&mut on_phone, |e| match e {
        Event::InboxHistory { conversation, limit, .. } if conversation == "Family" => Some(*limit),
        _ => None,
    })
    .await;
    assert_eq!(limit, 200);
    let long = ConversationMessage { sender: Some("Bob".into()), text: "é".repeat(5000), time: Some(10), mine: false };
    phone.node.inbox_history_page(&pc_id, "com.whatsapp", "Family", vec![long], false).await.unwrap();
    let page = wait_for(&mut on_pc, |e| match e {
        Event::InboxHistoryPage { messages, more: false, .. } => Some(messages.clone()),
        _ => None,
    })
    .await;
    assert_eq!(page[0].text.len(), 8192, "long messages are cut on a character boundary");

    phone.node.remove_notification_reply_kept(&pc_id, "k").await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::NotificationRemoved { key, reply_kept: true, .. } if key == "k").then_some(())).await;
}

fn some_layouts() -> DeckLayouts {
    let mut layout = DeckLayout { id: "work".into(), name: "Work".into(), theme: DeckTheme::default(), portrait: DeckFace::portrait(), landscape: DeckFace::landscape() };
    layout.portrait.pages[0].push(DeckTile { id: "a".into(), kind: "button".into(), w: 1, h: 1, action: Some("media.next".into()), ..Default::default() });
    DeckLayouts { version: 3, active: "work".into(), layouts: vec![layout], themes: Vec::new() }
}

#[tokio::test]
async fn a_phone_saves_its_deck_and_a_computer_tries_a_theme() {
    let (phone, pc) = paired_with(|c| match c.name.as_str() {
        "Alpha" => c.features = vec!["deck_themes".into()],
        _ => c.features = vec!["deck_layout_save".into()],
    })
    .await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    let (mut on_pc, mut on_phone) = (pc.node.subscribe(), phone.node.subscribe());

    let layouts = some_layouts();
    phone.node.deck_layout_save(&pc_id, 3, &layouts).await.unwrap();
    let saved = wait_for(&mut on_pc, |e| match e {
        Event::DeckLayoutSave { from, base_version, layouts } if from.id == phone_id => Some((*base_version, layouts.clone())),
        _ => None,
    })
    .await;
    assert_eq!(saved, (3, layouts));

    pc.node.deck_layout_refused(&phone_id, DeckRefusal::Stale, "changed since", 5).await.unwrap();
    let refused = wait_for(&mut on_phone, |e| match e {
        Event::DeckLayoutRefused { code, reason, version, .. } => Some((*code, reason.clone(), *version)),
        _ => None,
    })
    .await;
    assert_eq!(refused, (DeckRefusal::Stale, "changed since".to_string(), 5));

    let theme = DeckThemeDef::from_preset("pixel", "t:try", "Try").unwrap();
    pc.node.deck_theme_draft(&phone_id, Some(&theme)).await.unwrap();
    let draft = wait_for(&mut on_phone, |e| match e {
        Event::DeckThemeDraft { theme, .. } => Some(theme.clone()),
        _ => None,
    })
    .await;
    assert_eq!(draft, Some(theme));
    pc.node.deck_theme_draft(&phone_id, None).await.unwrap();
    let ended = wait_for(&mut on_phone, |e| match e {
        Event::DeckThemeDraft { theme, .. } => Some(theme.clone()),
        _ => None,
    })
    .await;
    assert_eq!(ended, None);

    // A computer that doesn't say it keeps layouts is never sent a save, a phone that doesn't
    // draw custom themes never gets a draft
    let (old_phone, old_pc) = paired().await;
    assert!(matches!(old_phone.node.deck_layout_save(&old_pc.node.info().id, 0, &some_layouts()).await, Err(Error::Unsupported)));
    assert!(matches!(old_pc.node.deck_theme_draft(&old_phone.node.info().id, None).await, Err(Error::Unsupported)));
}

#[tokio::test]
async fn deck_layouts_reach_only_a_phone_that_takes_them() {
    let (phone, pc) = paired_with(|c| {
        if c.name == "Alpha" {
            c.features = vec!["deck_layout".into()];
        }
    })
    .await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    let (mut on_pc, mut on_phone) = (pc.node.subscribe(), phone.node.subscribe());
    phone.node.deck_open(&pc_id, true).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::DeckOpen { .. }).then_some(())).await;
    let layouts = some_layouts();
    pc.node.deck_layout(&phone_id, &layouts).await.unwrap();
    let got = wait_for(&mut on_phone, |e| match e {
        Event::DeckLayout { from, layouts } if from.id == pc_id => Some(layouts.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, layouts);
    // One that wouldn't fit in a message isn't sent
    let mut big = some_layouts();
    big.layouts[0].portrait.pages[0][0].props.insert("x".into(), "y".repeat(linksy_core::protocol::MAX_FRAME));
    assert!(matches!(pc.node.deck_layout(&phone_id, &big).await, Err(Error::Protocol(_))));

    // An older phone, which doesn't say it takes them, never gets them
    let (old, pc2) = paired().await;
    let (old_id, pc2_id) = (old.node.info().id, pc2.node.info().id);
    let (mut on_pc2, mut on_old) = (pc2.node.subscribe(), old.node.subscribe());
    old.node.deck_open(&pc2_id, true).await.unwrap();
    wait_for(&mut on_pc2, |e| matches!(e, Event::DeckOpen { .. }).then_some(())).await;
    assert!(matches!(pc2.node.deck_layout(&old_id, &layouts).await, Err(Error::Unsupported)));
    pc2.node.deck_actions(&old_id, Vec::new()).await.unwrap();
    let next = wait_for(&mut on_old, |e| matches!(e, Event::DeckActions { .. } | Event::DeckLayout { .. }).then(|| e.clone())).await;
    assert!(matches!(next, Event::DeckActions { .. }), "{next:?}");
}

#[tokio::test]
async fn deck_stats_reach_only_a_phone_that_takes_them() {
    let (phone, pc) = paired_with(|c| {
        if c.name == "Alpha" {
            c.features = vec!["deck_stats".into()];
        }
    })
    .await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    let (mut on_pc, mut on_phone) = (pc.node.subscribe(), phone.node.subscribe());
    phone.node.deck_open(&pc_id, true).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::DeckOpen { .. }).then_some(())).await;
    let cpu = linksy_core::DeckState { id: "stat.cpu".into(), on: None, value: Some(0.25), text: Some("25%".into()) };
    pc.node.deck_stats(&phone_id, vec![cpu.clone()]).await.unwrap();
    let got = wait_for(&mut on_phone, |e| match e {
        Event::DeckStats { from, stats } if from.id == pc_id => Some(stats.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, vec![cpu.clone()]);

    // An older phone, which doesn't say it draws gauges, never gets them
    let (old, pc2) = paired().await;
    let (old_id, pc2_id) = (old.node.info().id, pc2.node.info().id);
    let mut on_pc2 = pc2.node.subscribe();
    old.node.deck_open(&pc2_id, true).await.unwrap();
    wait_for(&mut on_pc2, |e| matches!(e, Event::DeckOpen { .. }).then_some(())).await;
    assert!(matches!(pc2.node.deck_stats(&old_id, vec![cpu]).await, Err(Error::Unsupported)));
}

#[tokio::test]
async fn notifications_arrive() {
    let (a, b) = paired().await;
    let mut rb = b.node.subscribe();
    a.node.notify(&b.node.info().id, "Hello", "From Alpha").await.unwrap();
    let (from, title) = wait_for(&mut rb, |e| match e {
        Event::Notification { from, title, .. } => Some((from.name.clone(), title.clone())),
        _ => None,
    })
    .await;
    assert_eq!((from.as_str(), title.as_str()), ("Alpha", "Hello"));
}

#[tokio::test]
async fn clipboard_text_arrives_and_limits_hold() {
    let (a, b) = paired().await;
    let mut rb = b.node.subscribe();
    let to = b.node.info().id;
    let text = "multi-line ✓\nclipboard";
    a.node.send_clipboard(&to, text).await.unwrap();
    let got = wait_for(&mut rb, |e| match e {
        Event::Clipboard { from, text } if from.name == "Alpha" => Some(text.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, text);
    assert!(a.node.send_clipboard(&to, "").await.is_err());
    assert!(a.node.send_clipboard(&to, &"x".repeat(linksy_core::MAX_CLIPBOARD + 1)).await.is_err());
}

#[tokio::test]
async fn web_links_arrive_and_nothing_else_is_sent() {
    let (a, b) = paired().await;
    let mut rb = b.node.subscribe();
    let to = b.node.info().id;
    a.node.open_url(&to, " https://example.org/watch?v=1 ").await.unwrap();
    let got = wait_for(&mut rb, |e| match e {
        Event::OpenUrl { from, url } if from.name == "Alpha" => Some(url.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, "https://example.org/watch?v=1");
    for bad in ["file:///etc/passwd", "javascript:alert(1)", "https://", "ftp://x", "http://a\nb", ""] {
        assert!(a.node.open_url(&to, bad).await.is_err(), "{bad}");
    }
    a.node.open_url(&to, "HTTP://Example.org").await.unwrap();
}

#[tokio::test]
async fn battery_shows_on_the_device_and_ring_arrives() {
    let (a, b) = paired().await;
    let mut rb = b.node.subscribe();
    let to = b.node.info().id;
    let low = Battery { level: 14, charging: false };
    a.node.send_battery(&to, low).await.unwrap();
    let got = wait_for(&mut rb, |e| match e {
        Event::Battery { from, battery } if from.name == "Alpha" => Some(*battery),
        _ => None,
    })
    .await;
    assert_eq!(got, low);
    let alpha = a.node.info().id;
    assert_eq!(b.node.devices().iter().find(|d| d.device.id == alpha).unwrap().battery, Some(low));
    assert!(a.node.send_battery(&to, Battery { level: 101, charging: true }).await.is_err());

    a.node.ring(&to, true).await.unwrap();
    a.node.ring(&to, false).await.unwrap();
    let mut rings = Vec::new();
    while rings.len() < 2 {
        rings.push(wait_for(&mut rb, |e| match e {
            Event::Ring { on, .. } => Some(*on),
            _ => None,
        })
        .await);
    }
    // Two uni streams may arrive in either order; both must arrive.
    rings.sort();
    assert_eq!(rings, [false, true]);
}

#[tokio::test]
async fn mirrored_notifications_go_both_ways() {
    let (phone, pc) = paired().await;
    let mut on_pc = pc.node.subscribe();
    let mut on_phone = phone.node.subscribe();
    let (pc_id, phone_id) = (pc.node.info().id, phone.node.info().id);
    let n = RemoteNotification {
        key: "0|com.whatsapp|1|null|10123".into(),
        app: "com.whatsapp".into(),
        app_name: "WhatsApp".into(),
        title: "Alice".into(),
        body: "Lunch?".into(),
        can_reply: true,
        actions: vec![NotificationButton { id: "read".into(), label: "Mark as read".into() }],
        ..Default::default()
    };
    phone.node.post_notification(&pc_id, n.clone()).await.unwrap();
    let got = wait_for(&mut on_pc, |e| match e {
        Event::NotificationPosted { notification, .. } => Some(*notification.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, n);

    pc.node.reply_notification(&phone_id, &n.key, "Sure!").await.unwrap();
    let reply = wait_for(&mut on_phone, |e| match e {
        Event::NotificationReply { key, text, .. } => Some((key.clone(), text.clone())),
        _ => None,
    })
    .await;
    assert_eq!(reply, (n.key.clone(), "Sure!".to_string()));
    pc.node.notification_action(&phone_id, &n.key, "read").await.unwrap();
    wait_for(&mut on_phone, |e| matches!(e, Event::NotificationAction { action, .. } if action == "read").then_some(())).await;
    pc.node.dismiss_notification(&phone_id, &n.key).await.unwrap();
    wait_for(&mut on_phone, |e| matches!(e, Event::NotificationDismissed { .. }).then_some(())).await;
    phone.node.remove_notification(&pc_id, &n.key).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::NotificationRemoved { key, .. } if *key == n.key).then_some(())).await;

    assert!(pc.node.reply_notification(&phone_id, &n.key, "  ").await.is_err());
    let huge = RemoteNotification { icon: Some("A".repeat(200_000)), ..n.clone() };
    assert!(phone.node.post_notification(&pc_id, huge).await.is_err());
    assert!(phone.node.post_notification(&pc_id, RemoteNotification { key: String::new(), ..n }).await.is_err());
}

#[tokio::test]
async fn volume_watched_set_and_kept_newest() {
    let (phone, pc) = paired().await;
    let mut on_pc = pc.node.subscribe();
    let mut on_phone = phone.node.subscribe();
    let (pc_id, phone_id) = (pc.node.info().id, phone.node.info().id);

    phone.node.watch_volume(&pc_id, true).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::VolumeWatch { on: true, .. }).then_some(())).await;
    pc.node.send_volume_state(&phone_id, &VolumeState { seq: 20, level: 0.7, muted: false }).await.unwrap();
    let got = wait_for(&mut on_phone, |e| match e {
        Event::VolumeState { state, .. } => Some(*state),
        _ => None,
    })
    .await;
    assert_eq!(got, VolumeState { seq: 20, level: 0.7, muted: false });
    // An older one arriving late is dropped
    pc.node.send_volume_state(&phone_id, &VolumeState { seq: 10, level: 0.1, muted: true }).await.unwrap();
    pc.node.send_volume_state(&phone_id, &VolumeState { seq: 30, level: 0.5, muted: false }).await.unwrap();
    let next = wait_for(&mut on_phone, |e| match e {
        Event::VolumeState { state, .. } => Some(state.seq),
        _ => None,
    })
    .await;
    assert_eq!(next, 30);
    assert!(pc.node.send_volume_state(&phone_id, &VolumeState { seq: 40, level: f64::NAN, muted: false }).await.is_err());

    // Beyond 100 %: kept at 100 %
    phone.node.set_volume(&pc_id, Some(1.7), None).await.unwrap();
    let set = wait_for(&mut on_pc, |e| match e {
        Event::VolumeSet { level, muted, .. } => Some((*level, *muted)),
        _ => None,
    })
    .await;
    assert_eq!(set, (Some(1.0), None));
    phone.node.set_volume(&pc_id, None, Some(true)).await.unwrap();
    let mute = wait_for(&mut on_pc, |e| match e {
        Event::VolumeSet { level, muted, .. } => Some((*level, *muted)),
        _ => None,
    })
    .await;
    assert_eq!(mute, (None, Some(true)));
}

#[tokio::test]
async fn media_state_keeps_the_newest_and_commands_arrive() {
    let (phone, pc) = paired().await;
    let mut on_pc = pc.node.subscribe();
    let mut on_phone = phone.node.subscribe();
    let (pc_id, phone_id) = (pc.node.info().id, phone.node.info().id);
    let song = |seq: u64, playing: bool| MediaState {
        seq,
        players: vec![MediaPlayer {
            id: "spotify".into(),
            app: "Spotify".into(),
            title: "Song".into(),
            artist: "Band".into(),
            album: String::new(),
            playing,
            position_ms: Some(1000),
            length_ms: Some(180_000),
            can_next: true,
            can_previous: true,
            can_seek: true,
            art: None,
        }],
    };
    phone.node.send_media_state(&pc_id, &song(20, true)).await.unwrap();
    let got = wait_for(&mut on_pc, |e| match e {
        Event::MediaState { state, .. } => Some(state.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, song(20, true));
    // An older snapshot arriving late is dropped; the next newer one comes through.
    phone.node.send_media_state(&pc_id, &song(10, false)).await.unwrap();
    phone.node.send_media_state(&pc_id, &song(30, false)).await.unwrap();
    let next = wait_for(&mut on_pc, |e| match e {
        Event::MediaState { state, .. } => Some(state.seq),
        _ => None,
    })
    .await;
    assert_eq!(next, 30);

    pc.node.media_command(&phone_id, "spotify", MediaCommand::Seek { position_ms: 5000 }).await.unwrap();
    let cmd = wait_for(&mut on_phone, |e| match e {
        Event::MediaCommand { player, command, .. } => Some((player.clone(), *command)),
        _ => None,
    })
    .await;
    assert_eq!(cmd, ("spotify".to_string(), MediaCommand::Seek { position_ms: 5000 }));
    pc.node.watch_media(&phone_id, true).await.unwrap();
    wait_for(&mut on_phone, |e| matches!(e, Event::MediaWatch { on: true, .. }).then_some(())).await;

    phone.node.send_call_state(&pc_id, CallState::Ringing, Some("Alice")).await.unwrap();
    let call = wait_for(&mut on_pc, |e| match e {
        Event::CallState { state, contact, .. } => Some((*state, contact.clone())),
        _ => None,
    })
    .await;
    assert_eq!(call, (CallState::Ringing, Some("Alice".to_string())));

    pc.node.watch_heartbeat(&phone_id, true, 1).await.unwrap();
    let every = wait_for(&mut on_phone, |e| match e {
        Event::HeartbeatWatch { on: true, every_s, .. } => Some(*every_s),
        _ => None,
    })
    .await;
    assert_eq!(every, 5, "no faster than every 5 s");
    phone.node.heartbeat(&pc_id).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::Heartbeat { .. }).then_some(())).await;
}

#[tokio::test]
async fn photo_imports_go_to_the_device_folder_or_are_refused() {
    let (phone, pc) = paired().await;
    let src = phone.dir.path().join("DCIM");
    std::fs::create_dir_all(src.join("2026-10")).unwrap();
    std::fs::write(src.join("2026-10/IMG_1.jpg"), b"jpeg").unwrap();
    let to = pc.node.info().id;
    let mut on_phone = phone.node.subscribe();

    // Not taking imports: refused, and nothing asks.
    let refused = phone.node.import_files(&to, vec![src.join("2026-10")]).await.unwrap();
    wait_for(&mut on_phone, |e| matches!(e, Event::TransferFailed { transfer, .. } if *transfer == refused).then_some(())).await;

    let pictures = pc.dir.path().join("Pictures");
    pc.node.set_import_dir(Some(pictures.clone()));
    let mut on_pc = pc.node.subscribe();
    let id = phone.node.import_files(&to, vec![src.join("2026-10")]).await.unwrap();
    let import = wait_for(&mut on_pc, |e| match e {
        Event::TransferStarted { transfer, import, .. } if *transfer == id => Some(*import),
        Event::TransferRequest { .. } => panic!("imports never ask"),
        _ => None,
    })
    .await;
    assert!(import);
    wait_for(&mut on_pc, |e| matches!(e, Event::TransferComplete { transfer, .. } if *transfer == id).then_some(())).await;
    assert_eq!(std::fs::read(pictures.join("Alpha/2026-10/IMG_1.jpg")).unwrap(), b"jpeg");
}

#[tokio::test]
async fn texting_asks_answers_and_sends() {
    let (phone, pc) = paired().await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    let mut on_phone = phone.node.subscribe();
    let mut on_pc = pc.node.subscribe();

    pc.node.sms_list_threads(&phone_id, 500).await.unwrap();
    let limit = wait_for(&mut on_phone, |e| match e {
        Event::SmsListThreads { limit, .. } => Some(*limit),
        _ => None,
    })
    .await;
    assert_eq!(limit, 100, "capped");
    let thread = SmsThread { id: "7".into(), addresses: vec!["+261340000000".into()], names: vec!["Alice".into()], snippet: "Lunch?".into(), date_ms: 1, unread: true };
    phone.node.sms_threads(&pc_id, vec![thread.clone()]).await.unwrap();
    let got = wait_for(&mut on_pc, |e| match e {
        Event::SmsThreads { threads, .. } => Some(threads.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, vec![thread]);

    pc.node.sms_send(&phone_id, "c1", &["+261340000000".to_string()], "Sure!").await.unwrap();
    let (id, text) = wait_for(&mut on_phone, |e| match e {
        Event::SmsSend { client_id, text, .. } => Some((client_id.clone(), text.clone())),
        _ => None,
    })
    .await;
    assert_eq!((id.as_str(), text.as_str()), ("c1", "Sure!"));
    phone.node.sms_sent(&pc_id, "c1", true, None).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::SmsSent { client_id, ok: true, .. } if client_id == "c1").then_some(())).await;
    assert!(pc.node.sms_send(&phone_id, "c2", &[], "x").await.is_err());
    let many: Vec<String> = (0..11).map(|i| format!("+26134000000{i}")).collect();
    assert!(pc.node.sms_send(&phone_id, "c3", &many, "x").await.is_err(), "too many people");
    assert!(pc.node.sms_send(&phone_id, "c4", &["+261340000000".to_string()], &"x".repeat(1601)).await.is_err(), "too long");
}

/// Texts are private: from away they work only where everything is allowed there.
#[cfg(feature = "away")]
#[tokio::test]
async fn texts_from_away_need_everything_allowed_there() {
    let (phone, pc) = paired_with(|c| {
        c.idle_after = Duration::from_millis(1500);
        c.away = true;
    })
    .await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    if pc.node.info().away.is_none_or(|w| w.addrs.is_empty()) {
        return eprintln!("no network address: skipped");
    }
    let mut on_phone = phone.node.subscribe();
    wait_for(&mut on_phone, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    phone.node.connect_away(&pc_id).await.expect("away connection");
    let mut on_pc = pc.node.subscribe();
    phone.node.notify(&pc_id, "away", "connection ready").await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::Notification { .. }).then_some(())).await;
    assert_eq!(pc.node.link(&phone_id), Some(linksy_core::Link::Away));

    // `pc` plays the phone that holds the texts; `phone` is the computer asking.
    phone.node.sms_list_threads(&pc_id, 10).await.unwrap();
    phone.node.sms_send(&pc_id, "c1", &["+261340000000".to_string()], "hi").await.unwrap();
    let denied = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            let event = on_pc.recv().await.expect("event stream closed");
            if matches!(event, Event::SmsListThreads { .. } | Event::SmsSend { .. }) {
                return event;
            }
        }
    })
    .await;
    assert!(denied.is_err(), "texts delivered without away access: {denied:?}");

    pc.node.set_away_all(&phone_id, true).unwrap();
    phone.node.sms_list_threads(&pc_id, 10).await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::SmsListThreads { .. }).then_some(())).await;
}

/// Serve `root` the way a phone would, for the file-browsing tests.
fn serve_files(node: &Node, root: std::path::PathBuf) {
    let mut calls = node.incoming_fs().unwrap();
    tokio::spawn(async move {
        while let Some(mut call) = calls.recv().await {
            let at = |p: &str| root.join(p.trim_start_matches('/'));
            let entry = |p: &std::path::Path| {
                let m = std::fs::metadata(p).ok()?;
                Some(FsEntry { name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), dir: m.is_dir(), size: m.len(), modified_ms: 0 })
            };
            let _: linksy_core::Result<()> = match call.request.clone() {
                FsRequest::Info => call.info("storage").await,
                FsRequest::List { path } => match std::fs::read_dir(at(&path)) {
                    Ok(rd) => call.entries(rd.flatten().filter_map(|e| entry(&e.path())).collect()).await,
                    Err(_) => call.error("no such folder", true).await,
                },
                FsRequest::Stat { path } => match entry(&at(&path)) {
                    Some(e) => call.entry(e).await,
                    None => call.error("no such file", true).await,
                },
                FsRequest::Read { path, offset, length } => {
                    let all = std::fs::read(at(&path)).unwrap_or_default();
                    let start = (offset as usize).min(all.len());
                    let end = (start + length as usize).min(all.len());
                    call.data(&all[start..end]).await
                }
                FsRequest::Write { path, offset, truncate, .. } => {
                    let body = call.body().await.unwrap();
                    let mut all = if truncate { Vec::new() } else { std::fs::read(at(&path)).unwrap_or_default() };
                    all.truncate(offset as usize);
                    all.extend(body);
                    std::fs::write(at(&path), all).unwrap();
                    call.ok().await
                }
                FsRequest::Mkdir { path } => {
                    std::fs::create_dir_all(at(&path)).unwrap();
                    call.ok().await
                }
                FsRequest::Delete { path } => {
                    let p = at(&path);
                    let _ = if p.is_dir() { std::fs::remove_dir_all(p) } else { std::fs::remove_file(p) };
                    call.ok().await
                }
                FsRequest::Rename { path, to } => {
                    std::fs::rename(at(&path), at(&to)).unwrap();
                    call.ok().await
                }
            };
        }
    });
}

#[tokio::test]
async fn browsing_a_phones_files() {
    use linksy_core::fs::FsAnswer;
    let (phone, pc) = paired().await;
    let phone_id = phone.node.info().id;
    // Not sharing yet: a clear refusal.
    let err = pc.node.fs(&phone_id, FsRequest::List { path: "/".into() }, &[]).await.unwrap_err();
    assert!(err.to_string().contains("doesn't share"), "{err}");

    let root = phone.dir.path().join("storage");
    std::fs::create_dir_all(root.join("DCIM")).unwrap();
    std::fs::write(root.join("DCIM/a.jpg"), b"0123456789").unwrap();
    serve_files(&phone.node, root.clone());

    let FsAnswer::Entries(top) = pc.node.fs(&phone_id, FsRequest::List { path: "/".into() }, &[]).await.unwrap() else { panic!() };
    assert_eq!(top.iter().map(|e| (e.name.as_str(), e.dir)).collect::<Vec<_>>(), [("DCIM", true)]);
    let FsAnswer::Data(d) = pc.node.fs(&phone_id, FsRequest::Read { path: "/DCIM/a.jpg".into(), offset: 3, length: 4 }, &[]).await.unwrap() else { panic!() };
    assert_eq!(d, b"3456");
    pc.node.fs(&phone_id, FsRequest::Mkdir { path: "/Docs".into() }, &[]).await.unwrap();
    pc.node.fs(&phone_id, FsRequest::Write { path: "/Docs/n.txt".into(), offset: 0, length: 5, truncate: true }, b"hello").await.unwrap();
    pc.node.fs(&phone_id, FsRequest::Rename { path: "/Docs/n.txt".into(), to: "/Docs/m.txt".into() }, &[]).await.unwrap();
    assert_eq!(std::fs::read(root.join("Docs/m.txt")).unwrap(), b"hello");
    let FsAnswer::Entry(e) = pc.node.fs(&phone_id, FsRequest::Stat { path: "/Docs/m.txt".into() }, &[]).await.unwrap() else { panic!() };
    assert_eq!((e.size, e.dir), (5, false));
    pc.node.fs(&phone_id, FsRequest::Delete { path: "/Docs".into() }, &[]).await.unwrap();
    assert!(!root.join("Docs").exists());
    let missing = pc.node.fs(&phone_id, FsRequest::Stat { path: "/nope".into() }, &[]).await.unwrap_err();
    assert!(matches!(missing, Error::NotFound(_)));
}

#[tokio::test]
async fn features_travel_in_the_handshake() {
    let phone_features = vec!["files".to_string(), "camera".to_string()];
    let pf = phone_features.clone();
    let (phone, pc) = paired_with(move |c| {
        if c.name == "Alpha" {
            c.features = pf.clone();
        }
    })
    .await;
    let phone_id = phone.node.info().id;
    let seen = pc.node.devices().into_iter().find(|d| d.device.id == phone_id).unwrap();
    assert_eq!(seen.device.features, phone_features);
    // And the computer, which said nothing, has none.
    let pc_id = pc.node.info().id;
    assert!(phone.node.devices().into_iter().find(|d| d.device.id == pc_id).unwrap().device.features.is_empty());
}

#[tokio::test]
async fn hostile_peer_names_arrive_cleaned() {
    let hostile = format!("Mallory\n\u{202e}Code 000000\u{7} {}", "x".repeat(5000));
    let (evil, good) = paired_with(move |c| {
        if c.name == "Alpha" {
            c.name = hostile.clone();
        }
    })
    .await;
    let evil_id = evil.node.info().id;
    let seen = good.node.devices().into_iter().find(|d| d.device.id == evil_id).unwrap().device.name;
    assert!(seen.starts_with("Mallory Code 000000 xxx") && seen.chars().count() == 48, "{seen:?}");
    assert!(!seen.contains(|c: char| c.is_control() || c == '\u{202e}'));
    // The same goes for the name the other side stored.
    let stored = std::fs::read_to_string(good.dir.path().join("data").join("trusted.json")).unwrap();
    assert!(!stored.contains("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"));
}

#[tokio::test]
async fn idle_connection_closes_and_next_send_reconnects() {
    let (a, b) = paired_with(|c| c.idle_after = Duration::from_millis(400)).await;
    let mut ra = a.node.subscribe();
    let mut rb = b.node.subscribe();
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    assert!(a.node.devices().iter().all(|d| !d.connected));

    // Nothing is connected; sending dials Beta at its last known address.
    a.node.notify(&b.node.info().id, "Back", "").await.unwrap();
    let title = wait_for(&mut rb, |e| match e {
        Event::Notification { title, .. } => Some(title.clone()),
        _ => None,
    })
    .await;
    assert_eq!(title, "Back");
}

#[tokio::test]
async fn a_pulled_cable_drops_its_connection_at_once() {
    let (a, b) = paired().await;
    let mut ra = a.node.subscribe();
    let b_id = b.node.info().id;
    let from = a.node.peer_address(&b_id).expect("connected");
    assert!(!a.node.drop_link(std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, 9))));
    let started = std::time::Instant::now();
    assert!(a.node.drop_link(from));
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(a.node.devices().iter().all(|d| !d.connected));
}

#[tokio::test]
async fn busy_connection_stays_open_past_idle_time() {
    let tweak = |c: &mut Config| c.idle_after = Duration::from_millis(300);
    let a = dev_with("Alpha", tweak).await;
    let b = dev_with("Beta", tweak).await;
    auto_answer(&a.node, true);
    // Beta accepts the pairing but leaves the file offer unanswered for a while.
    let mut rb = b.node.subscribe();
    let bn = b.node.clone();
    let mut pairing = b.node.subscribe();
    tokio::spawn(async move {
        let request = wait_for(&mut pairing, |e| match e {
            Event::PairingRequest { request, .. } => Some(*request),
            _ => None,
        })
        .await;
        bn.respond(request, true);
    });
    b.node.open_pairing();
    a.node.pair(b.node.local_addr().unwrap()).await.unwrap();

    let src = a.dir.path().join("wait.txt");
    std::fs::write(&src, b"hold on").unwrap();
    let mut ra = a.node.subscribe();
    a.node.send_files(&b.node.info().id, vec![src]).await.unwrap();
    let transfer = wait_for(&mut rb, |e| match e {
        Event::TransferRequest { transfer, .. } => Some(*transfer),
        _ => None,
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(a.node.devices().iter().any(|d| d.connected), "closed while a prompt was open");
    b.node.respond(transfer, true);
    wait_for(&mut ra, |e| matches!(e, Event::TransferComplete { .. }).then_some(())).await;
    assert_eq!(std::fs::read(b.downloads().join("wait.txt")).unwrap(), b"hold on");
}

#[tokio::test]
async fn unreachable_device_fails_fast() {
    let (a, b) = paired_with(|c| c.idle_after = Duration::from_millis(300)).await;
    let mut ra = a.node.subscribe();
    let b_id = b.node.info().id;
    b.node.shutdown().await;
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    let started = std::time::Instant::now();
    let err = a.node.notify(&b_id, "Anyone?", "").await.unwrap_err();
    assert!(matches!(err, Error::Unreachable), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn restarted_device_reconnects_by_itself() {
    let (a, b) = paired_with(|c| c.stay_connected = true).await;
    let mut ra = a.node.subscribe();
    let b_dir = b.dir;
    b.node.shutdown().await;
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;

    // Same data dir → same identity and trust list; it dials Alpha's last address at startup.
    let mut c = config(b_dir.path(), "Beta");
    c.stay_connected = true;
    let b2 = Node::start(c).await.unwrap();
    let who = wait_for(&mut ra, |e| match e {
        Event::Connected { device } => Some(device.name.clone()),
        _ => None,
    })
    .await;
    assert_eq!(who, "Beta");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !b2.devices().iter().any(|d| d.connected && d.device.name == "Alpha") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Beta sees Alpha as connected");
}

#[tokio::test]
async fn auto_accept_skips_the_prompt() {
    let (a, b) = paired().await;
    let mut s = b.node.settings();
    s.auto_accept = true;
    b.node.update_settings(s).await.unwrap();
    let mut rb = b.node.subscribe();
    let src = a.dir.path().join("quick.txt");
    std::fs::write(&src, b"no questions").unwrap();
    a.node.send_files(&b.node.info().id, vec![src]).await.unwrap();
    let asked = wait_for(&mut rb, |e| match e {
        Event::TransferRequest { .. } => Some(true),
        Event::TransferComplete { .. } => Some(false),
        _ => None,
    })
    .await;
    assert!(!asked, "auto-accept still asked");
    assert_eq!(std::fs::read(b.downloads().join("quick.txt")).unwrap(), b"no questions");
}

#[tokio::test]
async fn always_allow_the_screen_from_one_device() {
    let (a, b) = paired().await;
    let (ida, idb) = (a.node.info().id, b.node.info().id);
    b.node.set_allow_screen(&ida, true).unwrap();
    assert!(b.node.devices().iter().any(|d| d.device.id == ida && d.allow_screen && !d.allow_control));
    let _incoming = b.node.incoming_sessions().unwrap();
    let mut rb = b.node.subscribe();
    a.node.request_session(&idb, SessionKind::Screen).await.unwrap();
    assert!(!std::iter::from_fn(|| rb.try_recv().ok()).any(|e| matches!(e, Event::SessionRequest { .. })), "asked to see the screen anyway");
    // Seeing the screen for good is not controlling it: control and the touchpad still ask
    for kind in [SessionKind::Control, SessionKind::Input] {
        a.node.request_session(&idb, kind).await.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        assert!(std::iter::from_fn(|| rb.try_recv().ok()).any(|e| matches!(e, Event::SessionRequest { kind: k, .. } if k == kind)), "{kind:?} started without asking");
    }
    b.node.set_allow_control(&ida, true).unwrap();
    for kind in [SessionKind::Control, SessionKind::Input] {
        a.node.request_session(&idb, kind).await.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
    }
    assert!(!std::iter::from_fn(|| rb.try_recv().ok()).any(|e| matches!(e, Event::SessionRequest { .. })), "asked anyway");
    // The camera is still asked about
    a.node.request_session(&idb, SessionKind::Camera).await.unwrap();
    assert!(std::iter::from_fn(|| rb.try_recv().ok()).any(|e| matches!(e, Event::SessionRequest { kind: SessionKind::Camera, .. })), "camera not asked");
}

/// Asked to pick the screen again: the sharing side's session says so, for screens only.
#[tokio::test]
async fn choose_the_screen_again() {
    let (a, b) = paired().await;
    let idb = b.node.info().id;
    let mut incoming = b.node.incoming_sessions().unwrap();
    let cases = [(SessionKind::Control, true, true), (SessionKind::Screen, false, false), (SessionKind::Display, true, false)];
    for (kind, asked, choose) in cases {
        let request = if asked { a.node.request_session_choosing(&idb, kind).await } else { a.node.request_session(&idb, kind).await };
        request.unwrap_or_else(|e| panic!("{kind:?}: {e:?}"));
        let session = tokio::time::timeout(Duration::from_secs(5), incoming.recv()).await.unwrap().unwrap();
        assert_eq!((session.kind, session.choose), (kind, choose));
    }
}

#[tokio::test]
async fn always_accept_from_one_device() {
    let (a, b) = paired().await;
    b.node.set_auto_accept(&a.node.info().id, true).unwrap();
    assert!(b.node.devices().iter().any(|d| d.device.id == a.node.info().id && d.auto_accept));
    let mut rb = b.node.subscribe();
    let src = a.dir.path().join("trusted.txt");
    std::fs::write(&src, b"from a friend").unwrap();
    a.node.send_files(&b.node.info().id, vec![src]).await.unwrap();
    let asked = wait_for(&mut rb, |e| match e {
        Event::TransferRequest { .. } => Some(true),
        Event::TransferComplete { .. } => Some(false),
        _ => None,
    })
    .await;
    assert!(!asked, "always accept still asked");
    assert_eq!(std::fs::read(b.downloads().join("trusted.txt")).unwrap(), b"from a friend");
}

/// Files sent one by one, a moment apart, are asked about once.
#[tokio::test]
async fn offers_together_are_one_prompt() {
    let (a, b) = paired().await;
    let mut rb = b.node.subscribe();
    let to = b.node.info().id;
    for name in ["one.txt", "two.txt", "three.txt"] {
        let src = a.dir.path().join(name);
        std::fs::write(&src, name).unwrap();
        a.node.send_files(&to, vec![src]).await.unwrap();
    }
    let (request, files) = wait_for(&mut rb, |e| match e {
        Event::TransferRequest { transfer, files, .. } => Some((*transfer, files.len())),
        _ => None,
    })
    .await;
    assert_eq!(files, 3);
    b.node.respond(request, true);
    let mut done = 0;
    wait_for(&mut rb, |e| match e {
        Event::TransferRequest { .. } => panic!("asked twice"),
        Event::TransferComplete { .. } => {
            done += 1;
            (done == 3).then_some(())
        }
        _ => None,
    })
    .await;
    for name in ["one.txt", "two.txt", "three.txt"] {
        assert_eq!(std::fs::read_to_string(b.downloads().join(name)).unwrap(), name);
    }
}

#[tokio::test]
async fn settings_persist_and_rename_reaches_peers() {
    let (a, b) = paired_with(|c| c.idle_after = Duration::from_millis(300)).await;
    let mut ra = a.node.subscribe();
    let mut s = b.node.settings();
    s.name = "  Beta   Two ".into();
    let applied = b.node.update_settings(s).await.unwrap();
    assert_eq!(applied.name, "Beta Two");
    assert_eq!(b.node.info().name, "Beta Two");
    // Still connected: Alpha hears about it right away.
    let renamed = wait_for(&mut ra, |e| match e {
        Event::DeviceUpdated { device } => Some(device.name.clone()),
        _ => None,
    })
    .await;
    assert_eq!(renamed, "Beta Two");
    assert!(a.node.devices().iter().any(|d| d.device.name == "Beta Two"));
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;

    // The next connection's handshake carries the new name.
    a.node.notify(&b.node.info().id, "Hi", "").await.unwrap();
    let name = wait_for(&mut ra, |e| match e {
        Event::Connected { device } => Some(device.name.clone()),
        _ => None,
    })
    .await;
    assert_eq!(name, "Beta Two");

    // And it survives a restart.
    let b_dir = b.dir;
    b.node.shutdown().await;
    let b2 = Node::start(config(b_dir.path(), "Beta")).await.unwrap();
    assert_eq!(b2.settings().name, "Beta Two");
}

#[tokio::test]
async fn new_features_reach_peers() {
    let (a, b) = paired_with(|c| c.idle_after = Duration::from_millis(300)).await;
    let mut ra = a.node.subscribe();
    let features = vec!["files".to_string(), "gallery".to_string()];
    b.node.set_features(features.clone()).await;
    assert_eq!(b.node.info().features, features);
    let heard = wait_for(&mut ra, |e| match e {
        Event::DeviceUpdated { device } => Some(device.features.clone()),
        _ => None,
    })
    .await;
    assert_eq!(heard, features);
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    // Kept while apart, and the next handshake carries them too.
    assert!(a.node.devices().iter().any(|d| d.device.features == features));
    a.node.notify(&b.node.info().id, "Hi", "").await.unwrap();
    let again = wait_for(&mut ra, |e| match e {
        Event::Connected { device } => Some(device.features.clone()),
        _ => None,
    })
    .await;
    assert_eq!(again, features);
}

#[tokio::test]
async fn link_stays_open_when_either_side_wants_it() {
    let a = dev_with("Alpha", |c| c.idle_after = Duration::from_millis(200)).await;
    let b = dev_with("Beta", |c| {
        c.idle_after = Duration::from_millis(200);
        c.stay_connected = true;
    })
    .await;
    auto_answer(&a.node, true);
    auto_answer(&b.node, true);
    let mut ra = a.node.subscribe();
    b.node.open_pairing();
    a.node.pair(b.node.local_addr().unwrap()).await.unwrap();
    // Alpha connects on demand, but Beta asked to stay connected: no idle close.
    let closed = tokio::time::timeout(Duration::from_millis(1200), async {
        loop {
            if let Ok(Event::Disconnected { .. }) = ra.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(closed.is_err(), "link closed although Beta stays connected");
}

#[tokio::test]
async fn several_addresses_give_one_connection() {
    // Both nodes listen on every interface, and Alpha knows Beta by three addresses, as
    // mDNS reports on a real network. Dialing them all at once must open one link only:
    // duplicates close each other and can leave no connection at all.
    let any = |c: &mut Config| {
        c.bind = IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED);
        c.idle_after = Duration::from_millis(400);
    };
    let (a, b) = paired_with(any).await;
    let mut ra = a.node.subscribe();
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    let port = b.node.local_addr().unwrap().port();
    let addrs = vec![
        std::net::SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)),
        std::net::SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), port)),
    ];
    a.node.device_found(b.node.info(), addrs);

    let mut rb = b.node.subscribe();
    a.node.notify(&b.node.info().id, "once", "").await.unwrap();
    // Everything Beta reports during the reconnect, until things settle.
    let mut events = Vec::new();
    while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_millis(250), rb.recv()).await {
        events.push(e);
    }
    assert!(events.iter().any(|e| matches!(e, Event::Notification { .. })), "{events:?}");
    let connects = events.iter().filter(|e| matches!(e, Event::Connected { .. })).count();
    assert_eq!(connects, 1, "{events:?}");
}

/// An invite from `node` that points at its loopback address (test nodes listen there).
fn local_invite(node: &Node) -> linksy_core::invite::Invite {
    let mut invite = node.create_invite().unwrap();
    invite.addrs = vec![node.local_addr().unwrap()];
    invite
}

#[tokio::test]
async fn qr_invite_pairs_without_asking() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    let (mut ra, mut rb) = (a.node.subscribe(), b.node.subscribe());
    let invite = local_invite(&b.node);
    let device = a.node.pair_with_invite(&invite.to_uri()).await.unwrap();
    assert_eq!(device.name, "Beta");
    for rx in [&mut ra, &mut rb] {
        let asked = wait_for(rx, |e| match e {
            Event::PairingRequest { .. } => Some(true),
            Event::Paired { .. } => Some(false),
            _ => None,
        })
        .await;
        assert!(!asked, "an invite pairing asked for a code");
    }
    assert!(a.node.trusted().iter().any(|t| t.device.name == "Beta"));
    assert!(b.node.trusted().iter().any(|t| t.device.name == "Alpha"));
}

#[tokio::test]
async fn invite_works_once_and_bad_tokens_ask_instead() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    let c = dev("Gamma").await;
    let invite = local_invite(&b.node);
    a.node.pair_with_invite(&invite.to_uri()).await.unwrap();

    // The same code again (say, a photo of it): pairing closed when it was scanned, so
    // Beta isn't even asked.
    let mut rb = b.node.subscribe();
    let reused = c.node.pair_with_invite(&invite.to_uri()).await;
    assert!(reused.is_err());
    assert!(!std::iter::from_fn(|| rb.try_recv().ok()).any(|e| matches!(e, Event::PairingRequest { .. })), "asked about a used code");
    assert!(!b.node.trusted().iter().any(|t| t.device.name == "Gamma"));

    // A cancelled invite is dead too.
    let fresh = local_invite(&b.node);
    b.node.cancel_invite();
    assert!(c.node.pair_with_invite(&fresh.to_uri()).await.is_err());

    // And an invite whose id isn't the device at that address is refused before pairing.
    let mut wrong = local_invite(&b.node);
    wrong.id = a.node.info().id;
    assert!(c.node.pair_with_invite(&wrong.to_uri()).await.is_err());
}

#[tokio::test]
async fn screen_session_carries_media_and_control() {
    let (a, b) = paired().await;
    let mut incoming = b.node.incoming_sessions().expect("receiver available once");
    assert!(b.node.incoming_sessions().is_none());
    let mut ra = a.node.subscribe();

    let mut viewer = a.node.request_session(&b.node.info().id, SessionKind::Screen).await.unwrap();
    assert!(!viewer.sharing);
    let mut sharer = incoming.recv().await.unwrap();
    assert!(sharer.sharing);
    assert_eq!((sharer.peer.name.as_str(), sharer.kind), ("Alpha", SessionKind::Screen));

    // Media one way, control the other.
    sharer.send.write_all(b"\x00\x00\x00\x01frame").await.unwrap();
    let mut media = [0u8; 9];
    viewer.recv.read_exact(&mut media).await.unwrap();
    assert_eq!(&media, b"\x00\x00\x00\x01frame");
    viewer.send.write_all(b"key").await.unwrap();
    let mut control = [0u8; 3];
    sharer.recv.read_exact(&mut control).await.unwrap();
    assert_eq!(&control, b"key");

    // Either side dropping ends it on both.
    let id = viewer.id;
    drop(sharer);
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), AsyncReadExt::read_to_end(&mut viewer.recv, &mut rest)).await;
    drop(viewer);
    let ended = wait_for(&mut ra, |e| match e {
        Event::SessionEnded { session } => Some(*session),
        _ => None,
    })
    .await;
    assert_eq!(ended, id);
}

#[tokio::test]
async fn input_session_carries_touchpad_and_text_to_the_receiver() {
    let (phone, pc) = paired().await;
    let mut incoming = pc.node.incoming_sessions().unwrap();
    let mut remote = phone.node.request_session(&pc.node.info().id, SessionKind::Input).await.unwrap();
    let mut driven = incoming.recv().await.unwrap();
    // The computer is the side that "shares" (its input), and the phone sends the control.
    assert!(driven.sharing && !remote.sharing);
    let sent = [ControlMsg::PointerBy { dx: 3.5, dy: -1.0 }, ControlMsg::Text { text: "héllo".into() }];
    for m in &sent {
        remote.send.write_all(&linksy_core::protocol::control_frame(m)).await.unwrap();
    }
    remote.send.finish().unwrap();
    let mut bytes = Vec::new();
    AsyncReadExt::read_to_end(&mut driven.recv, &mut bytes).await.unwrap();
    let mut got = Vec::new();
    linksy_core::protocol::read_control_frames(&bytes[..], |m| got.push(m));
    assert_eq!(got, sent);
}

#[tokio::test]
async fn handover_session_carries_the_keyboard_and_mouse_events_to_the_receiver() {
    let (giver, taker) = paired_with(|c| c.features.push("handover".into())).await;
    let mut incoming = taker.node.incoming_sessions().unwrap();
    let mut handing = giver.node.request_session(&taker.node.info().id, SessionKind::Handover).await.unwrap();
    let mut receiving = incoming.recv().await.unwrap();
    assert_eq!(receiving.kind, SessionKind::Handover);
    assert!(!handing.sharing, "the side with the devices only sends events");
    let events: Vec<u8> = (0..64u8).collect();
    handing.send.write_all(&events).await.unwrap();
    handing.send.finish().unwrap();
    let mut got = Vec::new();
    AsyncReadExt::read_to_end(&mut receiving.recv, &mut got).await.unwrap();
    assert_eq!(got, events);
}

#[tokio::test]
async fn a_computer_that_cannot_take_a_keyboard_and_mouse_says_so() {
    let (giver, taker) = paired().await;
    let err = giver.node.request_session(&taker.node.info().id, SessionKind::Handover).await.unwrap_err();
    assert!(matches!(err, Error::Unsupported), "{err:?}");
}

#[tokio::test]
async fn declined_screen_session_starts_nothing() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    auto_answer(&a.node, true);
    let mut rb = b.node.subscribe();
    let bn = b.node.clone();
    // Beta pairs, then says no to the screen.
    tokio::spawn(async move {
        loop {
            match rb.recv().await {
                Ok(Event::PairingRequest { request, .. }) => {
                    bn.respond(request, true);
                }
                Ok(Event::SessionRequest { request, .. }) => {
                    bn.respond(request, false);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    b.node.open_pairing();
    a.node.pair(b.node.local_addr().unwrap()).await.unwrap();
    let mut incoming = b.node.incoming_sessions().unwrap();
    let err = a.node.request_session(&b.node.info().id, SessionKind::Screen).await.unwrap_err();
    assert!(matches!(err, Error::Declined), "{err:?}");
    assert!(incoming.try_recv().is_err());
}

#[tokio::test]
async fn display_session_has_the_requester_share() {
    let (a, b) = paired().await;
    let mut incoming = b.node.incoming_sessions().unwrap();
    let mut sharer = a.node.request_session(&b.node.info().id, SessionKind::Display).await.unwrap();
    assert!(sharer.sharing, "the requester of a second display sends its screen");
    assert_eq!(sharer.size, Some((2400, 1080)), "the display's shape comes with the accept");
    let mut display = incoming.recv().await.unwrap();
    assert!(!display.sharing);
    assert_eq!(display.kind, SessionKind::Display);
    sharer.send.write_all(b"frame").await.unwrap();
    let mut got = [0u8; 5];
    display.recv.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"frame");
}

#[tokio::test]
async fn unsupported_sessions_say_so() {
    let a = dev("Alpha").await;
    let b = dev("Beta").await;
    auto_answer(&a.node, true);
    let mut rb = b.node.subscribe();
    let bn = b.node.clone();
    // Beta pairs, then says it can't be controlled (rather than "no").
    tokio::spawn(async move {
        loop {
            match rb.recv().await {
                Ok(Event::PairingRequest { request, .. }) => {
                    bn.respond(request, true);
                }
                Ok(Event::SessionRequest { request, .. }) => {
                    bn.decline_unsupported(request);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });
    b.node.open_pairing();
    a.node.pair(b.node.local_addr().unwrap()).await.unwrap();
    let _incoming = b.node.incoming_sessions();
    let err = a.node.request_session(&b.node.info().id, SessionKind::Control).await.unwrap_err();
    assert!(matches!(err, Error::Unsupported), "{err:?}");
}

/// Away from home (docs/protocol.md §4.13): after the direct connection goes, the two reach each
/// other through iroh, Linksy's own handshake runs inside, both see the link as away, and
/// screens are refused until allowed for that device.
#[cfg(feature = "away")]
#[tokio::test]
async fn away_from_home_connects_and_keeps_screens_local() {
    use linksy_core::Link;
    let tweak = |c: &mut Config| {
        c.idle_after = Duration::from_millis(1500);
        c.away = true;
    };
    let (a, b) = paired_with(tweak).await;
    let (ida, idb) = (a.node.info().id, b.node.info().id);
    // Without a network address to dial, iroh has nothing to try: skip on such machines.
    if b.node.info().away.is_none_or(|w| w.addrs.is_empty()) {
        return eprintln!("no network address: skipped");
    }
    // Met on the same network: each knows how to reach the other away.
    let until = |n: &linksy_core::Node, id| n.devices().into_iter().find(|d| d.device.id == id).and_then(|d| d.away_until);
    assert!(until(&a.node, idb).is_some());
    let mut ra = a.node.subscribe();
    wait_for(&mut ra, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;

    a.node.connect_away(&idb).await.expect("away connection");
    assert_eq!(a.node.link(&idb), Some(Link::Away));
    let mut rb = b.node.subscribe();
    // What acts here without asking (the clipboard, a link) isn't taken from away unless
    // Beta allowed everything from away for Alpha; a notice is
    a.node.send_clipboard(&idb, "from far away").await.unwrap();
    a.node.open_url(&idb, "https://example.org/").await.unwrap();
    a.node.notify(&idb, "away", "hello").await.unwrap();
    let mut seen = Vec::new();
    wait_for(&mut rb, |e| {
        match e {
            Event::Clipboard { .. } => seen.push("clipboard"),
            Event::OpenUrl { .. } => seen.push("url"),
            Event::Notification { .. } => return Some(()),
            _ => {}
        }
        None
    })
    .await;
    assert!(seen.is_empty(), "taken from away without asking: {seen:?}");
    assert_eq!(b.node.link(&ida), Some(Link::Away));
    b.node.set_away_all(&ida, true).unwrap();
    a.node.send_clipboard(&idb, "from far away").await.unwrap();
    let text = wait_for(&mut rb, |e| match e {
        Event::Clipboard { text, .. } => Some(text.clone()),
        _ => None,
    })
    .await;
    assert_eq!(text, "from far away");
    b.node.set_away_all(&ida, false).unwrap();

    // A phone's notification crosses the same link: nothing in the core holds it back from away
    let mut ra = a.node.subscribe();
    let note = linksy_core::RemoteNotification { key: "k1".into(), app: "chat".into(), app_name: "Chat".into(), title: "Mum".into(), body: "Dinner?".into(), ..Default::default() };
    b.node.post_notification(&ida, note).await.unwrap();
    let title = wait_for(&mut ra, |e| match e {
        Event::NotificationPosted { notification, .. } => Some(notification.title.clone()),
        _ => None,
    })
    .await;
    assert_eq!(title, "Mum");

    // A screen from away: refused without asking Beta's user, even allowed for good...
    let _incoming = b.node.incoming_sessions();
    b.node.set_allow_screen(&ida, true).unwrap();
    let err = a.node.request_session(&idb, SessionKind::Screen).await.unwrap_err();
    assert!(matches!(err, Error::NotFromAway), "{err:?}");
    // ...until Beta allows everything from away for Alpha, and then it's still asked.
    b.node.set_away_all(&ida, true).unwrap();
    auto_answer(&b.node, true);
    let mut rb = b.node.subscribe();
    a.node.request_session(&idb, SessionKind::Screen).await.expect("allowed from away");
    assert!(std::iter::from_fn(|| rb.try_recv().ok()).any(|e| matches!(e, Event::SessionRequest { from_away: true, .. })), "not asked from away");
}

#[cfg(feature = "away")]
#[tokio::test]
async fn deck_from_away_needs_everything_allowed_there() {
    let (phone, pc) = paired_with(|c| {
        c.idle_after = Duration::from_millis(1500);
        c.away = true;
    })
    .await;
    let (phone_id, pc_id) = (phone.node.info().id, pc.node.info().id);
    if pc.node.info().away.is_none_or(|w| w.addrs.is_empty()) {
        return eprintln!("no network address: skipped");
    }

    let mut on_phone = phone.node.subscribe();
    wait_for(&mut on_phone, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    phone.node.connect_away(&pc_id).await.expect("away connection");
    assert_eq!(phone.node.link(&pc_id), Some(linksy_core::Link::Away));

    let mut on_pc = pc.node.subscribe();
    phone.node.notify(&pc_id, "away", "connection ready").await.unwrap();
    wait_for(&mut on_pc, |e| matches!(e, Event::Notification { .. }).then_some(())).await;
    assert_eq!(pc.node.link(&phone_id), Some(linksy_core::Link::Away));

    phone.node.deck_open(&pc_id, true).await.unwrap();
    phone.node.deck_run(&pc_id, "system.lock", None).await.unwrap();
    let denied = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            let event = on_pc.recv().await.expect("event stream closed");
            if matches!(event, Event::DeckOpen { .. } | Event::DeckRun { .. }) {
                return event;
            }
        }
    })
    .await;
    assert!(denied.is_err(), "deck message delivered without away access: {denied:?}");

    pc.node.set_away_all(&phone_id, true).unwrap();
    phone.node.deck_open(&pc_id, true).await.unwrap();
    phone.node.deck_run(&pc_id, "system.lock", None).await.unwrap();
    let (mut opened, mut ran) = (false, false);
    wait_for(&mut on_pc, |e| {
        opened |= matches!(e, Event::DeckOpen { .. });
        ran |= matches!(e, Event::DeckRun { action, .. } if action == "system.lock");
        (opened && ran).then_some(())
    })
    .await;
}

/// With a relay, the away endpoint runs only once a paired device could use it (desktop#26),
/// and the handshake says how to reach it through the relay meanwhile.
#[cfg(feature = "away")]
#[tokio::test]
async fn away_waits_for_a_device_that_can_use_it() {
    let tweak = |c: &mut Config| {
        c.away = true;
        c.relay = Some("https://127.0.0.1:9".into());
    };
    let alone = dev_with("Alone", tweak).await;
    assert!(!alone.node.away_running());
    let resting = alone.node.info().away.expect("its away address");
    assert!(resting.relay.is_some() && resting.addrs.is_empty());

    let (a, b) = paired_with(tweak).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(a.node.away_running() && b.node.away_running()) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("away started once paired");
    let idb = b.node.info().id;
    assert!(a.node.devices().into_iter().find(|d| d.device.id == idb).unwrap().away_until.is_some());
}

/// A device that left the network can't say goodbye. After a network change its link is
/// checked and closed within seconds instead of after the 30 s timeout. Beta's runtime is
/// frozen to play the device that left.
#[test]
fn network_change_closes_links_that_stopped_answering() {
    let runtime = |name| tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name(name).enable_all().build().unwrap();
    let (ra, rb) = (runtime("alpha"), runtime("beta"));
    let b = rb.block_on(async {
        let b = dev_with("Beta", |c| c.stay_connected = true).await;
        auto_answer(&b.node, true);
        b
    });
    let addr = b.node.local_addr().unwrap();
    ra.block_on(async {
        let a = dev_with("Alpha", |c| c.stay_connected = true).await;
        auto_answer(&a.node, true);
        b.node.open_pairing();
        a.node.pair(addr).await.unwrap();
        let idb = b.node.info().id;

        // Answering: kept
        let mut events = a.node.subscribe();
        a.node.network_changed();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(a.node.devices().iter().any(|d| d.device.id == idb && d.connected));
        assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(e, Event::Disconnected { .. })));

        // Gone: closed
        rb.spawn(async { std::thread::sleep(Duration::from_secs(8)) });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        a.node.network_changed();
        wait_for(&mut events, |e| matches!(e, Event::Disconnected { id } if *id == idb).then_some(())).await;
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
        drop(a);
    });
    rb.shutdown_background();
    ra.shutdown_background();
}

#[tokio::test]
async fn not_reachable_from_away_without_its_address() {
    // Away from home off on both: neither learns the other's away address.
    let (a, b) = paired().await;
    let idb = b.node.info().id;
    let d = a.node.devices().into_iter().find(|d| d.device.id == idb).unwrap();
    assert_eq!(d.away_until, None);
}

#[tokio::test]
async fn terminals_are_judged_before_anyone_is_asked() {
    use linksy_core::{TerminalOpen, Verdict, protocol::control_frame};
    let (a, b) = paired().await;
    let idb = b.node.info().id;
    // Beta runs terminals: a wrong code is refused, the right one opens at once.
    let mut calls = b.node.incoming_terminals().unwrap();
    tokio::spawn(async move {
        while let Some(call) = calls.recv().await {
            let verdict = if call.open.code == "482913" { Verdict::Accept { terminal: "t1".into() } } else { Verdict::Decline { reason: "code".into(), tries_left: Some(4) } };
            call.answer(verdict);
        }
    });
    let mut sessions = b.node.incoming_sessions().unwrap();
    let open = |code: &str| TerminalOpen { code: code.into(), cols: 80, rows: 24, resume: None };
    match a.node.request_terminal(&idb, open("000000")).await {
        Err(Error::Refused { reason, tries_left }) => assert_eq!((reason.as_str(), tries_left), ("code", Some(4))),
        other => panic!("{other:?}"),
    }
    let (mut session, id) = a.node.request_terminal(&idb, open("482913")).await.expect("terminal");
    assert_eq!(id, "t1");
    let mut theirs = tokio::time::timeout(Duration::from_secs(5), sessions.recv()).await.unwrap().unwrap();
    assert_eq!(theirs.kind, SessionKind::Terminal);
    session.send.write_all(&control_frame(&ControlMsg::TermInput { data: "ls\r".into() })).await.unwrap();
    let mut len = [0u8; 4];
    theirs.recv.read_exact(&mut len).await.unwrap();
    theirs.send.write_all(b"$ ").await.unwrap();
    let mut out = [0u8; 2];
    session.recv.read_exact(&mut out).await.unwrap();
    assert_eq!(&out, b"$ ");
}

#[tokio::test]
async fn turn_on_reaches_the_phone_and_nonsense_does_not() {
    let (a, b) = paired().await;
    let idb = b.node.info().id;
    let mut rb = b.node.subscribe();
    a.node.ask_turn_on(&idb, &"x".repeat(65)).await.unwrap();
    a.node.ask_turn_on(&idb, "gallery").await.unwrap();
    let feature = wait_for(&mut rb, |e| match e {
        Event::TurnOnRequest { feature, .. } => Some(feature.clone()),
        _ => None,
    })
    .await;
    assert_eq!(feature, "gallery");
}

#[tokio::test]
async fn locate_asks_once_and_hears_back() {
    let (a, b) = paired().await;
    let (ida, idb) = (a.node.info().id, b.node.info().id);
    let (mut ra, mut rb) = (a.node.subscribe(), b.node.subscribe());
    a.node.locate(&idb).await.unwrap();
    wait_for(&mut rb, |e| matches!(e, Event::LocateRequest { .. }).then_some(())).await;
    b.node.send_location(&ida, -18.8792, 47.5079, Some(12.0), 1_792_000_000_000).await.unwrap();
    let (lat, lon, acc) = wait_for(&mut ra, |e| match e {
        Event::Location { lat, lon, accuracy_m, .. } => Some((*lat, *lon, *accuracy_m)),
        _ => None,
    })
    .await;
    assert_eq!((lat, lon, acc), (-18.8792, 47.5079, Some(12.0)));
    // Nonsense positions never reach the app.
    b.node.send_location(&ida, 123.0, 0.0, None, 0).await.unwrap();
    b.node.refuse_location(&ida, "Location is off").await.unwrap();
    let next = wait_for(&mut ra, |e| match e {
        Event::Location { .. } => Some("location"),
        Event::LocationRefused { .. } => Some("refused"),
        _ => None,
    })
    .await;
    assert_eq!(next, "refused");
}

/// Whether `f` becomes true within 10 s.
async fn until(f: impl Fn() -> bool) -> bool {
    for _ in 0..100 {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// Private discovery on the real network (multicast, so not in CI): once keys are shared, a
/// stranger doesn't see the device, its paired device still finds it by its tag, and an
/// open invite (pairing mode) shows it to strangers again.
#[tokio::test]
#[ignore = "needs multicast on this machine's network"]
async fn private_discovery_hides_from_strangers_only() {
    let on = |c: &mut Config| {
        c.discovery = true;
        c.bind = IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED);
    };
    let (a, b) = paired_with(on).await;
    stored_key(&b, &a, None).await;
    stored_key(&a, &b, None).await;
    let stranger = dev_with("Stranger", on).await;
    let (a_id, b_id) = (a.node.info().id, b.node.info().id);
    let sees = |dev: &Dev, id| dev.node.devices().iter().any(|d| d.device.id == id && d.nearby);
    assert!(until(|| sees(&b, a_id)).await, "the paired device doesn't find it by its tag");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!sees(&stranger, a_id) && !sees(&stranger, b_id), "a stranger sees it");

    a.node.create_invite().unwrap();
    assert!(until(|| sees(&stranger, a_id)).await, "pairing mode doesn't show it");
    a.node.cancel_invite();
    assert!(until(|| !sees(&stranger, a_id)).await, "pairing mode doesn't end");
}

/// The computer says what's plugged in by USB; the phone asks to use the cable (§4.11).
#[tokio::test]
async fn usb_plugged_and_usb_connect_travel() {
    let (computer, phone) = paired().await;
    let mut rp = phone.node.subscribe();
    let mut rc = computer.node.subscribe();
    let plugged = vec![linksy_core::PluggedPhone { key: "R5CX".into(), manufacturer: "samsung".into(), product: "SM-S921B".into(), state: "plugged".into() }];
    computer.node.usb_plugged(&phone.node.info().id, plugged.clone()).await.unwrap();
    let got = wait_for(&mut rp, |e| match e {
        Event::UsbPlugged { phones, .. } => Some(phones.clone()),
        _ => None,
    })
    .await;
    assert_eq!(got, plugged);
    phone.node.usb_connect(&computer.node.info().id, "R5CX").await.unwrap();
    let key = wait_for(&mut rc, |e| match e {
        Event::UsbConnect { key, .. } => Some(key.clone()),
        _ => None,
    })
    .await;
    assert_eq!(key, "R5CX");
}

/// What a phone's and a computer's apps do for a direct link (docs/protocol.md §4.17), with
/// loopback for the Wi-Fi link: the host is reachable where it already is.
fn fake_direct_app(node: &Node) {
    let mut rx = node.subscribe();
    let node = node.clone();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            let node = node.clone();
            tokio::spawn(async move {
                match ev {
                    // Phone to phone: make the group, invite with it, and say where Linksy is on it
                    Event::DirectWanted { id, group: Some(group) } => {
                        let group = Some(DirectGroup { frequency: Some(5180), ..group });
                        node.direct_send(&id, DirectStep::Invite { address: "02:00:00:00:00:00".into(), name: None, group }).await.unwrap();
                        let port = node.local_addr().unwrap().port();
                        node.direct_send(&id, DirectStep::Up { ip: Ipv4Addr::LOCALHOST.into(), port }).await.unwrap();
                    }
                    Event::DirectWanted { id, group: None } => {
                        node.direct_send(&id, DirectStep::Invite { address: "02:00:00:00:00:01".into(), name: None, group: None }).await.unwrap()
                    }
                    // Joined the group (here, nothing to join): wait for up
                    Event::Direct { step: DirectStep::Invite { group: Some(group), .. }, .. } => assert!(group.is_valid()),
                    Event::Direct { from, step: DirectStep::Invite { .. } } => {
                        node.direct_send(&from.id, DirectStep::Listening { address: "02:00:00:00:00:02".into() }).await.unwrap()
                    }
                    Event::Direct { from, step: DirectStep::Listening { .. } } => {
                        node.direct_send(&from.id, DirectStep::Connecting).await.unwrap();
                        let port = node.local_addr().unwrap().port();
                        node.direct_send(&from.id, DirectStep::Up { ip: Ipv4Addr::LOCALHOST.into(), port }).await.unwrap();
                    }
                    Event::Direct { from, step: DirectStep::Up { ip, port } } => node.direct_dial(&from.id, (ip, port).into()).await.unwrap(),
                    _ => {}
                }
            });
        }
    });
}

#[tokio::test]
async fn direct_link_comes_up_carries_files_and_ends_on_both() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "direct_host".into(), "direct_join".into()]).await;
    let (a_id, b_id) = (a.node.info().id, b.node.info().id);
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_a = a.node.subscribe();
    let mut on_b = b.node.subscribe();

    a.node.direct_link(&b_id).await.unwrap();
    wait_for(&mut on_a, |e| matches!(e, Event::DirectLinked { id } if *id == b_id).then_some(())).await;
    wait_for(&mut on_b, |e| matches!(e, Event::DirectLinked { id } if *id == a_id).then_some(())).await;
    // Asking again while it's up keeps it, at once
    tokio::time::timeout(Duration::from_secs(1), a.node.direct_link(&b_id)).await.unwrap().unwrap();

    // Both ways over it
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("film.bin");
    std::fs::write(&file, vec![7u8; 3 << 20]).unwrap();
    for (from, to, rx) in [(&a, &b, &mut on_a), (&b, &a, &mut on_b)] {
        let id = from.node.send_files(&to.node.info().id, vec![file.clone()]).await.unwrap();
        wait_for(rx, |e| matches!(e, Event::TransferComplete { transfer, .. } if *transfer == id).then_some(())).await;
        assert_eq!(std::fs::read(to.downloads().join("film.bin")).unwrap().len(), 3 << 20);
        std::fs::remove_file(to.downloads().join("film.bin")).unwrap();
    }

    // Ended on one side: gone on both, and the usual connection still works
    a.node.direct_end(&b_id, None).await;
    wait_for(&mut on_a, |e| matches!(e, Event::DirectEnded { id, .. } if *id == b_id).then_some(())).await;
    wait_for(&mut on_b, |e| matches!(e, Event::DirectEnded { id, .. } if *id == a_id).then_some(())).await;
    a.node.notify(&b_id, "still", "here").await.unwrap();
    wait_for(&mut on_b, |e| matches!(e, Event::Notification { .. }).then_some(())).await;
}

#[tokio::test]
async fn direct_link_needs_a_host_and_a_joiner() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "direct_join".into()]).await;
    assert!(matches!(a.node.direct_link(&b.node.info().id).await, Err(Error::Unsupported)));
    // A bad step never leaves
    let step = DirectStep::Up { ip: "8.8.8.8".parse().unwrap(), port: 47200 };
    assert!(a.node.direct_send(&b.node.info().id, step).await.is_err());
}

#[tokio::test]
async fn direct_link_stays_up_while_a_transfer_runs_then_closes_when_idle() {
    let (a, b) = paired_with(|c| {
        c.features = vec!["files".into(), "direct_host".into(), "direct_join".into()];
        c.direct_idle = Duration::from_millis(300);
    })
    .await;
    let b_id = b.node.info().id;
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_a = a.node.subscribe();
    let mut on_b = b.node.subscribe();
    a.node.direct_link(&b_id).await.unwrap();

    // Far longer than the idle time to send, and received in a task of its own
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("long.bin");
    std::fs::write(&file, vec![3u8; 96 << 20]).unwrap();
    let id = a.node.send_files(&b_id, vec![file]).await.unwrap();
    let ended_first = wait_for(&mut on_a, |e| match e {
        Event::TransferComplete { transfer, .. } if *transfer == id => Some(false),
        Event::TransferFailed { transfer, .. } if *transfer == id => Some(true),
        Event::DirectEnded { .. } => Some(true),
        _ => None,
    })
    .await;
    assert!(!ended_first, "the direct link closed during the transfer");
    // Idle afterwards: closed on both
    wait_for(&mut on_a, |e| matches!(e, Event::DirectEnded { .. }).then_some(())).await;
    wait_for(&mut on_b, |e| matches!(e, Event::DirectEnded { .. }).then_some(())).await;
}

/// Phones: the one with the smaller id hosts, so each test names its nodes by role.
fn phones(c: &mut Config) {
    c.features = vec!["files".into(), "direct_host".into(), "direct_join".into(), "direct_group".into()];
}

#[tokio::test]
async fn a_send_plan_says_what_would_happen() {
    let (a, b) = paired_with(phones).await;
    let b_id = b.node.info().id;
    // On loopback the connection is a cable, and nothing beats a cable
    let plan = a.node.plan_send(&b_id, 5 << 30).unwrap();
    assert_eq!(plan.route, Route::Usb);
    assert_eq!(plan.direct, DirectPlan::Not { why: Skip::Cable });

    let small = a.node.plan_send_over(&b_id, 3 << 20, Link::Lan);
    assert_eq!(small.route, Route::Lan);
    assert_eq!(small.direct, DirectPlan::Not { why: Skip::Small });
    let big = a.node.plan_send_over(&b_id, 1 << 30, Link::Lan);
    assert_eq!(big.direct, DirectPlan::Will);
    // A set-up takes time the estimate counts, and the relay is slower than the network
    assert!(big.seconds.unwrap() > 10);
    assert!(a.node.plan_send_over(&b_id, 40 << 20, Link::Away).direct == DirectPlan::Will);
    assert!(a.node.plan_send_over(&b_id, 10 << 20, Link::Away).direct != DirectPlan::Will);
}

#[tokio::test]
async fn a_send_plan_knows_when_two_devices_cannot_link() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into()]).await;
    let plan = a.node.plan_send_over(&b.node.info().id, 5 << 30, Link::Lan);
    assert_eq!(plan.direct, DirectPlan::Not { why: Skip::Unsupported });
}

#[tokio::test]
async fn a_failed_link_is_remembered_in_the_plan() {
    let (a, b) = paired_with(phones).await;
    let b_id = b.node.info().id;
    // Neither app answers: the host's `DirectWanted` goes nowhere, so end it by hand
    let mut on_a = a.node.subscribe();
    let sender = a.node.clone();
    let asked = tokio::spawn(async move { sender.prepare_send_over(&b_id, 2 << 30, Link::Lan).await });
    assert_eq!(asked.await.unwrap().direct, DirectPlan::Will);
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.node.direct_end(&b_id, Some("Wi-Fi is off".into())).await;
    wait_for(&mut on_a, |e| matches!(e, Event::DirectEnded { .. }).then_some(())).await;
    let plan = a.node.plan_send_over(&b_id, 2 << 30, Link::Lan);
    assert_eq!(plan.direct, DirectPlan::Not { why: Skip::Failed { reason: "Wi-Fi is off".into() } });
}

#[tokio::test]
async fn preparing_a_send_brings_the_link_up_and_keeps_it_while_the_user_chooses() {
    let (a, b) = paired_with(|c| {
        phones(c);
        c.direct_idle = Duration::from_millis(300);
    })
    .await;
    let (a_id, b_id) = (a.node.info().id, b.node.info().id);
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_a = a.node.subscribe();
    let mut on_b = b.node.subscribe();

    let plan = a.node.prepare_send_over(&b_id, 1 << 30, Link::Lan).await;
    assert_eq!(plan.direct, DirectPlan::Will);
    wait_for(&mut on_a, |e| matches!(e, Event::DirectLinked { id } if *id == b_id).then_some(())).await;
    wait_for(&mut on_b, |e| matches!(e, Event::DirectLinked { id } if *id == a_id).then_some(())).await;
    assert_eq!(a.node.route(&b_id), Some(Route::Direct));
    assert!(a.node.devices().iter().any(|d| d.device.id == b_id && d.direct));

    // Idle for several times the idle limit, on both sides: still up, because it's kept
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(a.node.route(&b_id), Some(Route::Direct));
    assert_eq!(b.node.route(&a_id), Some(Route::Direct));
    assert_eq!(a.node.plan_send_over(&b_id, 1 << 20, Link::Lan).direct, DirectPlan::Up);

    // Asked again, it does nothing twice
    assert_eq!(a.node.prepare_send_over(&b_id, 1 << 30, Link::Lan).await.direct, DirectPlan::Up);
}

#[tokio::test]
async fn a_link_nobody_prepared_closes_when_idle_as_before() {
    let (a, b) = paired_with(|c| {
        phones(c);
        c.direct_idle = Duration::from_millis(300);
    })
    .await;
    let b_id = b.node.info().id;
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_a = a.node.subscribe();
    a.node.direct_link(&b_id).await.unwrap();
    wait_for(&mut on_a, |e| matches!(e, Event::DirectEnded { .. }).then_some(())).await;
    assert_eq!(a.node.route(&b_id), Some(Route::Usb));
}

#[tokio::test]
async fn both_ends_of_a_transfer_hear_its_route() {
    let (a, b) = paired_with(phones).await;
    let (a_id, b_id) = (a.node.info().id, b.node.info().id);
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_a = a.node.subscribe();
    let mut on_b = b.node.subscribe();
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("one.bin");
    std::fs::write(&file, vec![1u8; 1 << 20]).unwrap();

    // The ordinary connection first (a cable here)
    let id = a.node.send_files(&b_id, vec![file.clone()]).await.unwrap();
    let route = wait_for(&mut on_a, |e| match e {
        Event::TransferRoute { transfer, route, .. } if *transfer == id => Some(*route),
        _ => None,
    })
    .await;
    assert_eq!(route, Route::Usb);
    let heard = wait_for(&mut on_b, |e| match e {
        Event::TransferRoute { transfer, route, .. } if *transfer == id => Some(*route),
        _ => None,
    })
    .await;
    assert_eq!(heard, Route::Usb);
    wait_for(&mut on_a, |e| matches!(e, Event::TransferComplete { transfer, .. } if *transfer == id).then_some(())).await;

    // Then over a direct link
    a.node.direct_link(&b_id).await.unwrap();
    wait_for(&mut on_b, |e| matches!(e, Event::DirectLinked { id } if *id == a_id).then_some(())).await;
    let id = a.node.send_files(&b_id, vec![file]).await.unwrap();
    for rx in [&mut on_a, &mut on_b] {
        let route = wait_for(rx, |e| match e {
            Event::TransferRoute { transfer, route, setting_up_direct: false, why_not_direct: None } if *transfer == id => Some(*route),
            _ => None,
        })
        .await;
        assert_eq!(route, Route::Direct);
    }
}

#[tokio::test]
async fn the_host_is_told_the_joiners_wifi_channel_and_makes_its_group_there() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "direct_host".into(), "direct_join".into(), "direct_group".into()]).await;
    let (host, joiner) = if a.node.info().id < b.node.info().id { (&a, &b) } else { (&b, &a) };
    let host_id = host.node.info().id;
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_host = host.node.subscribe();
    // Not a Wi-Fi channel: not passed on
    joiner.node.set_wifi_frequency(Some(80));
    joiner.node.set_wifi_frequency(Some(5200));
    joiner.node.direct_link(&host_id).await.unwrap();
    let group = wait_for(&mut on_host, |e| match e {
        Event::DirectWanted { group, .. } => Some(group.clone()),
        _ => None,
    })
    .await
    .expect("credentials for a group");
    assert_eq!(group.frequency, Some(5200));
    assert!(group.is_valid());
}

#[tokio::test]
async fn without_a_known_channel_the_host_chooses_as_before() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "direct_host".into(), "direct_join".into(), "direct_group".into()]).await;
    let (host, joiner) = if a.node.info().id < b.node.info().id { (&a, &b) } else { (&b, &a) };
    let host_id = host.node.info().id;
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_host = host.node.subscribe();
    joiner.node.direct_link(&host_id).await.unwrap();
    let group = wait_for(&mut on_host, |e| match e {
        Event::DirectWanted { group, .. } => Some(group.clone()),
        _ => None,
    })
    .await
    .expect("credentials for a group");
    assert_eq!(group.frequency, None);
}

#[tokio::test]
async fn two_phones_agree_on_one_host_and_link_through_its_group() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "direct_host".into(), "direct_join".into(), "direct_group".into()]).await;
    let (a_id, b_id) = (a.node.info().id, b.node.info().id);
    // The one with the smaller id hosts, whichever asks
    let (host, joiner) = if a_id < b_id { (&a, &b) } else { (&b, &a) };
    let host_id = host.node.info().id;
    fake_direct_app(&a.node);
    fake_direct_app(&b.node);
    let mut on_host = host.node.subscribe();
    let mut on_joiner = joiner.node.subscribe();

    joiner.node.direct_link(&host_id).await.unwrap();
    let group = wait_for(&mut on_host, |e| match e {
        Event::DirectWanted { group, .. } => Some(group.clone()),
        _ => None,
    })
    .await
    .expect("credentials for a group");
    assert!(group.is_valid());
    // The joiner got them, and never listened or connected the old way
    let mut steps = Vec::new();
    wait_for(&mut on_joiner, |e| match e {
        Event::DirectWanted { .. } => panic!("both host"),
        Event::Direct { step, .. } => {
            steps.push(step.clone());
            None
        }
        Event::DirectLinked { .. } => Some(()),
        _ => None,
    })
    .await;
    assert!(matches!(&steps[0], DirectStep::Invite { group: Some(g), .. } if g.ssid == group.ssid && g.passphrase == group.passphrase), "{steps:?}");
    assert!(steps.iter().all(|s| matches!(s, DirectStep::Invite { .. } | DirectStep::Up { .. })), "{steps:?}");

    // Files go over it
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("clip.bin");
    std::fs::write(&file, vec![9u8; 1 << 20]).unwrap();
    let id = joiner.node.send_files(&host_id, vec![file]).await.unwrap();
    wait_for(&mut on_joiner, |e| matches!(e, Event::TransferComplete { transfer, .. } if *transfer == id).then_some(())).await;
}

#[tokio::test]
async fn group_credentials_go_only_to_a_device_that_joins_groups() {
    // A phone with groups and a computer without: the old way, no credentials
    let phone = dev_with("Phone", |c| c.features = vec!["files".into(), "direct_host".into(), "direct_join".into(), "direct_group".into()]).await;
    let pc = dev_with("Computer", |c| c.features = vec!["files".into(), "direct_join".into()]).await;
    auto_answer(&phone.node, true);
    auto_answer(&pc.node, true);
    let mut addr = phone.node.local_addr().unwrap();
    if addr.ip().is_unspecified() {
        addr.set_ip(std::net::Ipv6Addr::LOCALHOST.into());
    }
    let mut on_phone = phone.node.subscribe();
    phone.node.open_pairing();
    pc.node.pair(addr).await.unwrap();
    wait_for(&mut on_phone, |e| matches!(e, Event::Connected { .. }).then_some(())).await;
    let pc_id = pc.node.info().id;
    // The phone hosts: the computer can only join
    let phone2 = phone.node.clone();
    tokio::spawn(async move { phone2.direct_link(&pc_id).await });
    let group = wait_for(&mut on_phone, |e| match e {
        Event::DirectWanted { group, .. } => Some(group.clone()),
        _ => None,
    })
    .await;
    assert!(group.is_none());
    let creds = DirectGroup::random().unwrap();
    let step = DirectStep::Invite { address: "02:00:00:00:00:00".into(), name: None, group: Some(creds) };
    assert!(phone.node.direct_send(&pc_id, step).await.is_err());
}

// ---- Phone to phone (docs/protocol.md §4.22) ----

fn app_info(package: &str, version_code: u64) -> AppInfo {
    AppInfo { package: package.into(), label: "Notes".into(), version_code, version_name: Some("2.1".into()), signer: Some("cd".repeat(32)), dir: String::new(), icon: None }
}

fn apks(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
    names
        .iter()
        .map(|n| {
            let path = dir.join(n);
            std::fs::write(&path, format!("apk {n}").repeat(1000)).unwrap();
            path
        })
        .collect()
}

#[tokio::test]
async fn a_preflight_tells_the_room_and_whether_it_asks() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "preflight".into(), "direct_host".into()]).await;
    let reply = a.node.preflight(&b.node.info().id, 3 << 20, 2, vec![]).await.unwrap();
    assert!(reply.free.is_some_and(|f| f > 0));
    assert!(!reply.auto);
    assert_eq!(reply.direct, DirectReady::Ready);
    assert_eq!(reply.can_install, None);
    assert!(reply.apps.is_empty());
    assert!(reply.has_room_for(1 << 20));
    assert!(!reply.has_room_for(u64::MAX));
    // Files from this device in without asking, once the user said so
    b.node.set_auto_accept(&a.node.info().id, true).unwrap();
    assert!(a.node.preflight(&b.node.info().id, 1, 1, vec![]).await.unwrap().auto);
}

#[tokio::test]
async fn a_device_that_does_not_preflight_is_not_asked() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into()]).await;
    assert!(matches!(a.node.preflight(&b.node.info().id, 1, 1, vec![]).await, Err(Error::Unsupported)));
}

#[tokio::test]
async fn the_app_adds_what_only_it_knows_to_a_preflight() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "preflight".into(), "apps".into()]).await;
    let mut calls = b.node.incoming_preflight().expect("preflights");
    tokio::spawn(async move {
        while let Some(call) = calls.recv().await {
            let mut apps = vec![
                AppState { package: "org.notes.app".into(), have: AppHave::Older, version_code: Some(3) },
                // Not asked about, and asked about twice: neither goes out
                AppState { package: "org.secret.app".into(), have: AppHave::Same, version_code: Some(1) },
                AppState { package: "org.notes.app".into(), have: AppHave::Same, version_code: Some(9) },
            ];
            apps.push(AppState { package: "org.maps.app".into(), have: AppHave::Missing, version_code: None });
            call.answer(PreflightAnswer { free: Some(5_000), direct: Some(DirectReady::WifiOff), can_install: Some(false), apps });
        }
    });
    let probes = vec![
        AppProbe { package: "org.notes.app".into(), version_code: 7, signer: None },
        AppProbe { package: "org.maps.app".into(), version_code: 2, signer: None },
        AppProbe { package: "../../bad".into(), version_code: 1, signer: None },
    ];
    let reply = a.node.preflight(&b.node.info().id, 4_000, 1, probes).await.unwrap();
    assert_eq!(reply.free, Some(5_000));
    assert_eq!(reply.direct, DirectReady::WifiOff);
    assert_eq!(reply.can_install, Some(false));
    let states: Vec<(&str, AppHave)> = reply.apps.iter().map(|s| (s.package.as_str(), s.have)).collect();
    assert_eq!(states, vec![("org.notes.app", AppHave::Older), ("org.maps.app", AppHave::Missing)]);
    assert!(reply.has_room_for(4_000));
    assert!(!reply.has_room_for(5_001));
}

#[tokio::test]
async fn an_app_that_never_answers_does_not_hold_a_preflight_up() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "preflight".into()]).await;
    let _calls = b.node.incoming_preflight().expect("preflights");
    let began = std::time::Instant::now();
    let reply = a.node.preflight(&b.node.info().id, 1, 1, vec![]).await.unwrap();
    assert!(reply.free.is_some());
    assert!(began.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn apps_travel_as_folders_and_arrive_described() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "apps".into()]).await;
    let (a_id, b_id) = (a.node.info().id, b.node.info().id);
    let mut on_a = a.node.subscribe();
    let mut on_b = b.node.subscribe();
    let src = tempfile::tempdir().unwrap();
    let notes = apks(src.path(), &["base.apk", "split_config.arm64_v8a.apk", "split_config.xxhdpi.apk"]);
    let maps_dir = src.path().join("maps");
    std::fs::create_dir(&maps_dir).unwrap();
    let maps = apks(&maps_dir, &["base.apk"]);
    let photo = src.path().join("photo.jpg");
    std::fs::write(&photo, b"jpeg").unwrap();

    let id = a
        .node
        .send_bundle(&b_id, vec![photo], vec![AppSend { info: app_info("org.notes.app", 7), apks: notes.clone() }, AppSend { info: app_info("org.maps.app", 12), apks: maps }])
        .await
        .unwrap();
    let asked = wait_for(&mut on_b, |e| match e {
        Event::TransferRequest { transfer, apps, files, .. } if *transfer == id => Some((apps.clone(), files.len())),
        _ => None,
    })
    .await;
    assert_eq!(asked.1, 5);
    let dirs: Vec<&str> = asked.0.iter().map(|a| a.dir.as_str()).collect();
    assert_eq!(dirs, vec!["org.notes.app-7", "org.maps.app-12"]);
    assert_eq!(asked.0[0].label, "Notes");

    let arrived = wait_for(&mut on_b, |e| match e {
        Event::AppsReceived { transfer, apps, from } if *transfer == id => {
            assert_eq!(from.id, a_id);
            Some(apps.clone())
        }
        _ => None,
    })
    .await;
    assert_eq!(arrived.len(), 2);
    let got: Vec<String> = arrived[0].apks.iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_string()).collect();
    assert_eq!(got, vec!["base.apk", "split_config.arm64_v8a.apk", "split_config.xxhdpi.apk"]);
    for (sent, received) in notes.iter().zip(&arrived[0].apks) {
        assert_eq!(std::fs::read(sent).unwrap(), std::fs::read(received).unwrap());
        assert_eq!(received.parent().unwrap(), b.downloads().join("org.notes.app-7"));
    }
    assert_eq!(arrived[1].apks.len(), 1);
    assert_eq!(std::fs::read(b.downloads().join("photo.jpg")).unwrap(), b"jpeg");
    wait_for(&mut on_a, |e| matches!(e, Event::TransferComplete { transfer, .. } if *transfer == id).then_some(())).await;
}

#[tokio::test]
async fn the_same_app_again_never_mixes_with_the_one_before() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "apps".into()]).await;
    let b_id = b.node.info().id;
    let mut on_b = b.node.subscribe();
    let src = tempfile::tempdir().unwrap();
    let first = apks(src.path(), &["base.apk", "split_old.apk"]);
    let id = a.node.send_bundle(&b_id, vec![], vec![AppSend { info: app_info("org.notes.app", 7), apks: first }]).await.unwrap();
    wait_for(&mut on_b, |e| matches!(e, Event::AppsReceived { transfer, .. } if *transfer == id).then_some(())).await;
    // The second send has other splits: only its own files are listed, the old ones stay where they are
    let second_dir = tempfile::tempdir().unwrap();
    let second = apks(second_dir.path(), &["base.apk", "split_new.apk"]);
    let id = a.node.send_bundle(&b_id, vec![], vec![AppSend { info: app_info("org.notes.app", 7), apks: second }]).await.unwrap();
    let arrived = wait_for(&mut on_b, |e| match e {
        Event::AppsReceived { transfer, apps, .. } if *transfer == id => Some(apps.clone()),
        _ => None,
    })
    .await;
    let names: Vec<String> = arrived[0].apks.iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_string()).collect();
    assert_eq!(names, vec!["base (1).apk", "split_new.apk"]);
}

#[tokio::test]
async fn apps_go_only_to_devices_that_take_them_and_only_as_apks() {
    let (a, b) = paired_with(|c| c.features = vec!["files".into()]).await;
    let src = tempfile::tempdir().unwrap();
    let files = apks(src.path(), &["base.apk"]);
    let sent = a.node.send_bundle(&b.node.info().id, vec![], vec![AppSend { info: app_info("org.notes.app", 7), apks: files }]).await;
    assert!(matches!(sent, Err(Error::Unsupported)));

    let (a, b) = paired_with(|c| c.features = vec!["files".into(), "apps".into()]).await;
    let not_apk = src.path().join("run.sh");
    std::fs::write(&not_apk, b"#!/bin/sh").unwrap();
    for bad in [
        AppSend { info: app_info("org.notes.app", 7), apks: vec![not_apk] },
        AppSend { info: app_info("org.notes.app", 7), apks: vec![] },
        AppSend { info: app_info("not a package", 7), apks: apks(src.path(), &["x.apk"]) },
    ] {
        assert!(matches!(a.node.send_bundle(&b.node.info().id, vec![], vec![bad]).await, Err(Error::Invalid(_))));
    }
    let twice = vec![AppSend { info: app_info("org.notes.app", 7), apks: apks(src.path(), &["a.apk"]) }, AppSend { info: app_info("org.notes.app", 7), apks: apks(src.path(), &["b.apk"]) }];
    assert!(matches!(a.node.send_bundle(&b.node.info().id, vec![], twice).await, Err(Error::Invalid(_))));
}

#[tokio::test]
async fn an_offer_that_would_fill_the_disk_is_declined_at_once() {
    let (a, b) = paired_with(|c| c.keep_free = u64::MAX / 2).await;
    let mut on_a = a.node.subscribe();
    let mut on_b = b.node.subscribe();
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("small.bin");
    std::fs::write(&file, vec![1u8; 4096]).unwrap();
    let id = a.node.send_files(&b.node.info().id, vec![file]).await.unwrap();
    let reason = wait_for(&mut on_b, |e| match e {
        Event::TransferFailed { transfer, reason } if *transfer == id => Some(reason.clone()),
        _ => None,
    })
    .await;
    assert!(reason.contains("not enough room"), "{reason}");
    wait_for(&mut on_a, |e| matches!(e, Event::TransferFailed { transfer, .. } if *transfer == id).then_some(())).await;
    assert!(!b.downloads().join("small.bin").exists());
}

#[tokio::test]
async fn a_device_without_room_says_so_when_it_declines() {
    let (a, b) = paired_with(|c| {
        c.features = vec!["files".into(), "preflight".into()];
        c.keep_free = u64::MAX / 2;
    })
    .await;
    let mut on_a = a.node.subscribe();
    let src = tempfile::tempdir().unwrap();
    let file = src.path().join("small.bin");
    std::fs::write(&file, vec![1u8; 4096]).unwrap();
    let id = a.node.send_files(&b.node.info().id, vec![file]).await.unwrap();
    let reason = wait_for(&mut on_a, |e| match e {
        Event::TransferFailed { transfer, reason } if *transfer == id => Some(reason.clone()),
        _ => None,
    })
    .await;
    assert!(reason.contains("Beta doesn't have room for this"), "{reason}");
    assert!(reason.contains("4.1 KB"), "{reason}");
}

fn mirroring_phone(c: &mut Config) {
    c.kind = linksy_core::DeviceKind::Phone;
    c.features = vec!["notifications".into()];
    c.idle_after = Duration::from_millis(300);
}

/// A computer and a phone, paired; `phone` is how the phone starts.
async fn computer_and_phone(phone: impl FnOnce(&mut Config)) -> (Dev, Dev) {
    let pc = dev_with("Alpha", |c| c.idle_after = Duration::from_millis(300)).await;
    let phone = dev_with("Beta", phone).await;
    auto_answer(&pc.node, true);
    auto_answer(&phone.node, true);
    let mut on_phone = phone.node.subscribe();
    phone.node.open_pairing();
    pc.node.pair(phone.node.local_addr().unwrap()).await.unwrap();
    wait_for(&mut on_phone, |e| matches!(e, Event::Connected { .. }).then_some(())).await;
    (pc, phone)
}

fn linked(a: &Dev, b: &Dev) -> bool {
    let id = b.node.info().id;
    a.node.devices().iter().any(|d| d.device.id == id && d.connected)
}

#[tokio::test]
async fn a_phone_that_mirrors_its_notifications_stays_linked_to_its_computer() {
    let (pc, phone) = computer_and_phone(mirroring_phone).await;
    let mut on_pc = pc.node.subscribe();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(linked(&pc, &phone) && linked(&phone, &pc));
    assert!(!std::iter::from_fn(|| on_pc.try_recv().ok()).any(|e| matches!(e, Event::Disconnected { .. })));

    // Mirroring turned off on the phone: the link is an ordinary one again, and closes.
    phone.node.set_features(vec!["files".into()]).await;
    wait_for(&mut on_pc, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
}

#[tokio::test]
async fn a_phone_that_does_not_mirror_is_not_kept() {
    let (pc, _phone) = computer_and_phone(|c| {
        mirroring_phone(c);
        c.features.clear();
    })
    .await;
    let mut on_pc = pc.node.subscribe();
    wait_for(&mut on_pc, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
}

#[tokio::test]
async fn a_kept_link_that_drops_comes_back_by_itself() {
    let (pc, phone) = computer_and_phone(mirroring_phone).await;
    let mut on_pc = pc.node.subscribe();
    let at = pc.node.peer_address(&phone.node.info().id).expect("connected");
    assert!(pc.node.drop_link(at));
    wait_for(&mut on_pc, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    let started = std::time::Instant::now();
    wait_for(&mut on_pc, |e| matches!(e, Event::Connected { .. }).then_some(())).await;
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn the_app_can_keep_a_link_and_let_it_go() {
    let (a, b) = paired_with(|c| c.idle_after = Duration::from_millis(300)).await;
    let idb = b.node.info().id;
    a.node.keep_link(&idb, true);
    // Beta closes it once for being idle (it learns at the next handshake); it comes back
    // and then stays.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let mut on_a = a.node.subscribe();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(linked(&a, &b));
    assert!(!std::iter::from_fn(|| on_a.try_recv().ok()).any(|e| matches!(e, Event::Disconnected { .. })));

    a.node.keep_link(&idb, false);
    wait_for(&mut on_a, |e| matches!(e, Event::Disconnected { .. }).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!linked(&a, &b));
}

/// A link can be gone with the sender not knowing (a phone back from sleep). What must
/// arrive is then sent again on a new link, and a reply goes out once at most. Beta's
/// runtime is frozen for a while to play the link that stopped answering.
#[test]
fn what_must_arrive_gets_through_a_link_that_stopped_answering() {
    let runtime = |name| tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name(name).enable_all().build().unwrap();
    let (ra, rb) = (runtime("alpha"), runtime("beta"));
    let b = rb.block_on(async {
        let b = dev("Beta").await;
        auto_answer(&b.node, true);
        b
    });
    let addr = b.node.local_addr().unwrap();
    let mut on_b = b.node.subscribe();
    ra.block_on(async {
        let a = dev("Alpha").await;
        auto_answer(&a.node, true);
        b.node.open_pairing();
        a.node.pair(addr).await.unwrap();
        let idb = b.node.info().id;
        let freeze = || {
            rb.spawn(async { std::thread::sleep(Duration::from_secs(3)) });
        };

        freeze();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        let note = RemoteNotification { key: "k1".into(), app: "chat".into(), app_name: "Chat".into(), title: "Mum".into(), body: "Dinner?".into(), ..Default::default() };
        a.node.post_notification(&idb, note).await.expect("sent again on a new link");
        assert!(started.elapsed() > Duration::from_secs(2) && started.elapsed() < Duration::from_secs(8), "took {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(500)).await;
        let posted = std::iter::from_fn(|| on_b.try_recv().ok()).filter(|e| matches!(e, Event::NotificationPosted { .. })).count();
        assert!(posted >= 1, "the notification arrived");

        freeze();
        tokio::time::sleep(Duration::from_millis(100)).await;
        a.node.reply_notification(&idb, "k1", "Yes").await.expect("sent on a new link");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let replies = std::iter::from_fn(|| on_b.try_recv().ok()).filter(|e| matches!(e, Event::NotificationReply { .. })).count();
        assert_eq!(replies, 1, "a reply arrives once");
        drop(a);
    });
    rb.shutdown_background();
    ra.shutdown_background();
}
