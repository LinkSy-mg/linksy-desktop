//! `linksy-screen`: the media side of Linksy sessions, started by `linksyd` only while a
//! session runs, so the always-on service never loads GStreamer.
//!
//! `linksy-screen share --socket PATH [--token-file PATH] [--control] [--virtual [--size WxH]] [--test]`
//!
//! Asks the desktop for a screen through the ScreenCast portal (the user picks a screen
//! the first time; the choice is remembered with a restore token), encodes it to H.264
//! and writes the Annex-B byte stream to the Unix socket `linksyd` listens on, which
//! relays it to the viewer. With `--control` it goes through the RemoteDesktop portal
//! instead, and applies the pointer and keyboard input the viewer sends back on the same
//! socket. `--virtual` shares a new virtual monitor of `--size` (default 1920x1080)
//! instead of an existing one: a second display for the device showing it. `--test`
//! streams a moving test pattern instead of the screen and logs input rather than
//! applying it, for development and tests.
//!
//! On X11, where no portal works, it reads the display itself and drives it with XTest. On
//! Hyprland and Sway, whose portals can't drive a screen, it shares one through ScreenCast
//! and applies the input with their virtual pointer and keyboard; `--output NAME` says which
//! output is shared (a headless one made for a second display).
//!
//! `linksy-screen share --camera --socket PATH [--test]` shares this device's camera
//! instead of a screen.
//!
//! `linksy-screen webcam --socket PATH [--name NAME] [--fps 30|60] [--write]` does the opposite end of a camera
//! session: decodes the stream read from the socket and offers it to every app as a
//! PipeWire camera called NAME (browsers, Meet, GNOME Snapshot, OBS…). It exits with 4 when
//! `v4l2sink` can't feed the Linksy Camera device; `--write` writes the frames to it instead.
//!
//! `linksy-screen speaker --socket PATH [--test]` plays the sound a phone shares with its screen
//! (raw 16-bit 48 kHz stereo PCM) on this computer's speakers; `--test` plays nothing.
//!
//! `linksy-screen share --mic --socket PATH [--test]` shares this device's microphone, and
//! `linksy-screen mic --socket PATH [--name NAME]` offers a received one to every app as
//! a microphone called NAME. Audio crosses as raw 16-bit 48 kHz mono PCM (docs/protocol.md
//! §4.8): about 100 KB/s, and nothing to decode.

#[cfg(target_os = "linux")]
mod mutter;
#[cfg(target_os = "linux")]
mod outputs;
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod portal;
mod v4l2;
mod virtual_mic;
#[cfg(target_os = "linux")]
mod wlr;
#[cfg(target_os = "linux")]
mod x11;

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};

use gstreamer as gst;
use gstreamer::prelude::*;
use linksy_core::protocol::read_control_frames;
#[cfg(target_os = "macos")]
use portal::{input_only, open_capture};

#[cfg_attr(target_os = "macos", allow(dead_code))]
struct Args {
    /// `webcam` mode: publish the incoming stream as a camera with this name.
    webcam: Option<String>,
    /// `webcam` mode: the frame rate the stream comes at (30 or 60).
    fps: u32,
    /// `webcam` mode: write the frames to the camera device here, not through `v4l2sink`.
    write: bool,
    /// `mic` mode: publish the incoming audio as a microphone with this name.
    microphone: Option<String>,
    /// The video bitrate in kbit/s (16000 on a local network or cable, less over the internet).
    bitrate: u32,
    /// The most frames a second (60; 30 over the internet).
    max_fps: u32,
    /// `speaker` mode: play the incoming sound.
    speaker: bool,
    camera: bool,
    /// Share this device's microphone.
    mic: bool,
    socket: PathBuf,
    token_file: Option<PathBuf>,
    control: bool,
    /// Pointer and keyboard only, no screen (`input` sessions).
    input_only: bool,
    virtual_size: Option<(u32, u32)>,
    /// The output shared, by name, where the input goes (Hyprland, Sway).
    output: Option<String>,
    test: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = std::env::args().skip(1);
    let mut speaker = false;
    let (mut webcam, mut microphone) = match args.next().as_deref() {
        Some("share") => (None, None),
        Some("speaker") => {
            speaker = true;
            (None, None)
        }
        Some("webcam") => (Some("Linksy Camera".to_string()), None),
        Some("mic") => (None, Some("Linksy Microphone".to_string())),
        _ => {
            return Err("usage: linksy-screen share --socket PATH [--token-file PATH] [--camera | --mic | --control | --input-only] [--virtual [--size WxH]] [--output NAME] [--bitrate KBPS] [--max-fps 30|60] [--test]\n       \
                        linksy-screen webcam --socket PATH [--name NAME] [--fps 30|60] [--write]\n       \
                        linksy-screen mic --socket PATH [--name NAME]\n       \
                        linksy-screen speaker --socket PATH [--test]"
                .into());
        }
    };
    let (mut socket, mut token_file, mut control, mut test, mut camera, mut mic) = (None, None, false, false, false, false);
    let (mut input_only, mut output) = (false, None);
    let (mut bitrate, mut max_fps) = (16_000u32, MAX_FPS);
    let (mut fps, mut write) = (30, false);
    let (mut is_virtual, mut size) = (false, (1920, 1080));
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket" => socket = args.next().map(PathBuf::from),
            "--token-file" => token_file = args.next().map(PathBuf::from),
            "--control" => control = true,
            "--input-only" => input_only = true,
            "--virtual" => is_virtual = true,
            "--size" => {
                let v = args.next().unwrap_or_default();
                size = v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))).ok_or("--size takes WxH")?;
            }
            "--output" => output = args.next(),
            "--test" => test = true,
            "--bitrate" => bitrate = args.next().and_then(|v| v.parse().ok()).filter(|k| (500..=60_000).contains(k)).ok_or("--bitrate takes kbit/s, 500 to 60000")?,
            "--max-fps" => max_fps = args.next().and_then(|v| v.parse().ok()).filter(|f| matches!(f, 30 | 60)).ok_or("--max-fps takes 30 or 60")?,
            "--camera" => camera = true,
            "--mic" => mic = true,
            "--fps" => fps = args.next().and_then(|v| v.parse().ok()).filter(|f| matches!(f, 30 | 60)).ok_or("--fps takes 30 or 60")?,
            "--write" => write = true,
            "--name" if webcam.is_some() => webcam = args.next(),
            "--name" if microphone.is_some() => microphone = args.next(),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(Args { webcam, fps, write, microphone, bitrate, max_fps, speaker, camera, mic, socket: socket.ok_or("--socket is required")?, token_file, control, input_only, virtual_size: is_virtual.then_some(size), output, test })
}

fn main() -> ExitCode {
    linksy_logs::catch_crashes("linksy-screen", env!("CARGO_PKG_VERSION"));
    #[cfg(target_os = "macos")]
    linksy_host::use_own_files();
    // Ends with the service that started it, even if that one crashed or was killed: never
    // left behind holding a screen, a camera or memory
    #[cfg(target_os = "linux")]
    // SAFETY: a plain prctl on this process
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    if std::env::args().nth(1).as_deref() == Some("check") {
        return check();
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("linksy-screen: {e}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("linksy-screen: {e}");
            if MISSING.load(Ordering::Relaxed) {
                ExitCode::from(MISSING_PIECE)
            } else if SINK_FAILED.load(Ordering::Relaxed) {
                ExitCode::from(WRITE_FRAMES)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// The exit code for "`v4l2sink` can't feed the Linksy Camera device here": the service
/// starts the camera again with `--write`, and keeps to it (desktop#105).
const WRITE_FRAMES: u8 = 4;
static SINK_FAILED: AtomicBool = AtomicBool::new(false);

/// The exit code for "GStreamer lacks something here": the service tells the person, who
/// would otherwise only see the session close (desktop#85).
const MISSING_PIECE: u8 = 3;
static MISSING: AtomicBool = AtomicBool::new(false);

/// An error that is a missing piece of GStreamer.
fn missing(what: impl Into<String>) -> String {
    MISSING.store(true, Ordering::Relaxed);
    what.into()
}

/// `linksy-screen check`: what each feature lacks here, then the real thing on a test
/// picture and a test tone, so "it doesn't work" comes with why. Exits 3 if a piece is missing.
fn check() -> ExitCode {
    use linksy_setup::pieces::Feature;
    if let Err(e) = gst::init() {
        println!("GStreamer doesn't start: {e}");
        return ExitCode::from(MISSING_PIECE);
    }
    let has = |element: &str| gst::ElementFactory::find(element).is_some();
    let mut ready = true;
    // macOS gives programs no camera or microphone to make
    let here = |f: &Feature| !cfg!(target_os = "macos") || !matches!(f, Feature::Camera | Feature::Microphone);
    for feature in Feature::ALL.into_iter().filter(here) {
        let lacking = feature.lacking(has);
        if lacking.is_empty() {
            println!("{}: ready", feature.name());
        }
        for piece in lacking {
            ready = false;
            println!("{}: GStreamer has no {} here", feature.name(), piece.elements.join(" or "));
        }
    }
    match (camera_device(), has("v4l2sink"), has("pipewiresink")) {
        (Some(_), true, _) => println!("phone camera: shown to every app (the Linksy Camera device)"),
        (Some(_), false, true) => println!("phone camera: PipeWire apps only, GStreamer has no v4l2sink here (browsers and Zoom need it)"),
        (None, _, true) => println!("phone camera: PipeWire apps only, there is no Linksy Camera device (Finish Setup makes it)"),
        (_, _, false) => {}
    }
    // The picture a phone sends, made and read back here
    let decoder = ["avdec_h264", "vah264dec", "openh264dec"].into_iter().find(|d| gst::ElementFactory::make(d).build().is_ok());
    let video = decoder.and_then(|decoder| {
        encoders(4000).into_iter().find_map(|(encoder, format)| {
            let name = encoder.split_whitespace().next().unwrap_or_default().to_string();
            let trial = format!(
                "videotestsrc num-buffers=30 ! video/x-raw,width=640,height=480,framerate=30/1 ! videoconvert ! video/x-raw,format={format} \
                 ! {encoder} ! video/x-h264,profile=constrained-baseline ! h264parse ! {} ! videoconvert ! fakesink",
                low_latency(decoder)
            );
            match play(&trial) {
                Ok(()) => Some(format!("{name} and {decoder}")),
                Err(e) => {
                    println!("video: {name} doesn't work here ({e})");
                    None
                }
            }
        })
    });
    match video {
        Some(with) => println!("video: a test picture was encoded and decoded ({with})"),
        None => {
            ready = false;
            println!("video: no H.264 encoder and decoder work together here");
        }
    }
    let tone = format!("audiotestsrc num-buffers=50 ! audioconvert ! audioresample ! {MIC_CAPS} ! {} ! audioconvert ! fakesink", mic_gain());
    match play(&tone) {
        Ok(()) => println!("audio: a test tone went through"),
        Err(e) => {
            ready = false;
            println!("audio: {e}");
        }
    }
    if ready { ExitCode::SUCCESS } else { ExitCode::from(MISSING_PIECE) }
}

fn run(args: Args) -> Result<(), String> {
    gst::init().map_err(|e| e.to_string())?;
    if let Some(name) = &args.webcam {
        return webcam(&args.socket, name, args.fps, args.write);
    }
    if let Some(name) = &args.microphone {
        return microphone(&args.socket, name);
    }
    if args.speaker {
        return speaker(&args.socket, args.test);
    }
    if args.mic {
        return share_mic(&args.socket, args.test);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().map_err(|e| e.to_string())?;
    if args.input_only {
        return input_only(&args, &rt);
    }

    // What to capture, and where input goes (nowhere for view-only sessions).
    let (source, input) = if args.camera {
        // 720p at 30 fps: what video calls use, and light on the link.
        let camera = if args.test { "videotestsrc is-live=true pattern=smpte" } else if cfg!(target_os = "macos") { "avfvideosrc" } else { "v4l2src ! decodebin" };
        let source = format!("{camera} ! videoconvert ! videoscale ! videorate ! video/x-raw,width=1280,height=720,framerate=30/1");
        (source, None)
    } else if args.test {
        // LINKSY_SCREEN_TEST_SIZE=720x1280 imitates a phone held upright.
        let (w, h) = std::env::var("LINKSY_SCREEN_TEST_SIZE")
            .ok()
            .and_then(|s| s.split_once('x').and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))))
            .unwrap_or((1280, 720));
        // LINKSY_SCREEN_TEST_FPS=60 imitates a screen that moves 60 times a second.
        let fps: u32 = std::env::var("LINKSY_SCREEN_TEST_FPS").ok().and_then(|f| f.parse().ok()).unwrap_or(30);
        let pattern = format!("videotestsrc is-live=true pattern=ball motion=sweep background-color=0xff2563ff ! video/x-raw,width={w},height={h},framerate={fps}/1");
        (pattern, args.control.then_some(portal::Input::Log))
    } else {
        open_capture(&args, &rt)?
    };
    // linksyd listens on the socket and relays everything written here to the viewer, and
    // the viewer's control messages back.
    let out = UnixStream::connect(&args.socket).map_err(|e| format!("{}: {e}", args.socket.display()))?;
    let control_in = out.try_clone().map_err(|e| e.to_string())?;
    let handle = rt.handle().clone();
    // Shared: a second display that stalls gets a new capture, and its input with it
    let input = std::sync::Arc::new(std::sync::Mutex::new(input));
    let shared = input.clone();
    std::thread::spawn(move || {
        // View-only sessions read and ignore input.
        read_control_frames(control_in, |msg| {
            if let Some(input) = shared.lock().unwrap().as_ref() {
                handle.block_on(input.apply(&msg));
            }
        });
    });

    // The screen through the desktop (PipeWire), not a camera or a test pattern
    let screen = source.starts_with("pipewiresrc");
    // A second display in the phone's shape: GNOME makes its virtual monitor the size asked
    // for here; KDE makes it 1920x1080 or the size chosen in its dialog, which the phone then
    // fits to its screen.
    let mut size = args.virtual_size.map(|(w, h)| format!(",width={w},height={h}")).unwrap_or_default();
    let vapostproc = gst::ElementFactory::find("vapostproc").is_some();
    // What to try, best first, each until one starts: with a GPU encoder, frames stay on
    // the GPU (the desktop hands them over in graphics memory, DMA-BUF, and the GPU converts
    // and encodes them, up to 60 a second with almost no CPU), else they're uploaded (about
    // 30 a second for a phone-shaped display). On the CPU, a big screen (2.5 million pixels)
    // can take longer to encode than a frame lasts: at most 30 a second there, converted on
    // several threads. A GPU encoder that's listed but doesn't work (a sandbox's drivers, an
    // unusual card) falls through to the next.
    let mut attempts: Vec<(String, &str, Memory)> = Vec::new();
    for (encoder, format) in encoders(args.bitrate) {
        let gpu = encoder.starts_with("va") && vapostproc;
        if gpu && screen {
            attempts.push((encoder.clone(), format, Memory::Gpu));
        }
        attempts.push((encoder, format, Memory::System));
    }
    // For Save Logs: what this computer offers, in the order tried
    let tried: Vec<String> = attempts.iter().map(|(e, _, m)| format!("{}{}", e.split_whitespace().next().unwrap_or(""), if *m == Memory::Gpu { " (graphics memory)" } else { "" })).collect();
    eprintln!("linksy-screen: encoders, in order: {}", if tried.is_empty() { "none".to_string() } else { tried.join(", ") });
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 4));
    let max_fps = args.max_fps;
    let chain = |(encoder, format, memory): &(String, &str, Memory), size: &str| -> String {
        let (format, memory) = (*format, *memory);
        let gpu = encoder.starts_with("va") && vapostproc;
        // Copied: the desktop's few buffers go back to it at once
        let copy = if screen && memory == Memory::System { " always-copy=true" } else { "" };
        let caps = match memory {
            // Caps with a memory feature, quoted for the parser
            Memory::Gpu => format!("capsfilter caps=\"video/x-raw(memory:DMABuf){size}\""),
            Memory::System if !size.is_empty() => format!("video/x-raw{size}"),
            // Whatever the source gives (a bare "video/x-raw" isn't caps to the parser)
            Memory::System => "identity".to_string(),
        };
        // Up to 60 frames a second, however fast the screen is (144 Hz ones too): dropped here
        // where it costs nothing, and brought down to 30 by `adapt_rate` when the encoder can't
        // keep up
        let rate = format!("videorate name=rate drop-only=true max-rate={max_fps}");
        let convert = if gpu {
            format!("{rate} ! vapostproc ! capsfilter caps=\"video/x-raw(memory:VAMemory),format=NV12\"")
        } else {
            format!("{rate} ! videoconvert n-threads={threads} ! video/x-raw,format={format}")
        };
        format!("{copy} ! {caps} ! queue name=captured max-size-buffers=1 leaky=downstream ! {convert} ! queue max-size-buffers=2 leaky=downstream ! {encoder} name=encoder")
    };
    // GNOME can stop feeding a virtual monitor's stream when its layout changes (display
    // settings applied): no frame comes, not even the keepalive. Then the capture starts
    // again in the same session, the old one closed first.
    let restartable = args.virtual_size.is_some() && !args.test;
    let mut source = source;
    let mut restarts = 0;
    let mut attempt = 0;
    let result = loop {
        let Some(current) = attempts.get(attempt).cloned() else { break Err(missing("no H.264 encoder here works (install openh264 or x264)")) };
        let (encoder, _, memory) = &current;
        let memory = *memory;
        let name = encoder.split_whitespace().next().unwrap_or("encoder").to_string();
        let name = name.as_str();
        let description = format!(
            "{source}{} ! video/x-h264,profile=constrained-baseline ! h264parse config-interval=-1 \
             ! video/x-h264,stream-format=byte-stream,alignment=au \
             ! fdsink fd={} sync=false",
            chain(&current, &size),
            out.as_raw_fd()
        );
        let pipeline = match gst::parse::launch(&description) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("linksy-screen: {name}{}: {e}", if memory == Memory::Gpu { " from graphics memory" } else { "" });
                attempt += 1;
                continue;
            }
        };
        let last_frame = count_frames(&pipeline, name);
        adapt_rate(&pipeline, max_fps);
        let outcome = match pipeline.set_state(gst::State::Playing) {
            // Why, from the element that refused (set_state only says that one did)
            Err(_) => Some(Ended(Err(bus_error(&pipeline).unwrap_or_else(|| "an element failed to start".into())))),
            Ok(_) => watch_bus(&pipeline, restartable.then_some(&last_frame)),
        };
        let _ = pipeline.set_state(gst::State::Null);
        drop(pipeline);
        let started = last_frame.load(std::sync::atomic::Ordering::Relaxed) > 0;
        match outcome {
            // The desktop keeps the second display at its own size (KDE): that size, the
            // same way again
            Some(Ended(Err(e))) if !started && !size.is_empty() && e.contains("no more input formats") => {
                eprintln!("linksy-screen: the desktop didn't make the second display in the phone's shape; using its own size");
                size.clear();
            }
            // Didn't work before the first frame: the next way
            Some(Ended(Err(e))) if !started && attempt + 1 < attempts.len() => {
                let how = if memory == Memory::Gpu { " from graphics memory" } else { "" };
                eprintln!("linksy-screen: {name}{how} didn't start ({e}); trying the next way");
                attempt += 1;
            }
            Some(Stalled) if restarts < 5 => {
                restarts += 1;
                eprintln!("linksy-screen: the second display's stream stopped, starting it again once GNOME's display settings are kept");
                #[cfg(target_os = "linux")]
                rt.block_on(mutter::settled(std::time::Duration::from_secs(22)));
                if let Some(old) = input.lock().unwrap().take() {
                    rt.block_on(old.close());
                }
                let (new_source, new_input) = open_capture(&args, &rt)?;
                source = new_source;
                *input.lock().unwrap() = new_input;
            }
            Some(Stalled) => break Err("the second display's stream kept stopping".to_string()),
            None => break Ok(()),
            Some(Ended(r)) => break r,
        }
    };
    if let Some(old) = input.lock().unwrap().take() {
        rt.block_on(old.close());
    }
    drop(out);
    result
}

use Outcome::{Ended, Stalled};

/// Where frames come in: graphics memory, straight to the GPU encoder, or normal memory.
#[derive(Clone, Copy, PartialEq)]
enum Memory {
    Gpu,
    System,
}

enum Outcome {
    Ended(Result<(), String>),
    /// No frame for a while from a source that sends one every second at least.
    Stalled,
}

/// The error an element posted, with its name and its own details.
fn bus_error(pipeline: &gst::Element) -> Option<String> {
    let bus = pipeline.bus()?;
    let msg = bus.timed_pop_filtered(gst::ClockTime::from_mseconds(200), &[gst::MessageType::Error])?;
    let gst::MessageView::Error(e) = msg.view() else { return None };
    let element = e.src().map(|s| s.name().to_string()).unwrap_or_default();
    Some(match e.debug() {
        Some(debug) => format!("{element}: {} ({debug})", e.error()),
        None => format!("{element}: {}", e.error()),
    })
}

/// Run until the pipeline ends; with `last_frame`, also until frames stop coming.
fn watch_bus(pipeline: &gst::Element, last_frame: Option<&std::sync::Arc<std::sync::atomic::AtomicU64>>) -> Option<Outcome> {
    let bus = pipeline.bus()?;
    loop {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(500)) else {
            // The keepalive sends the last frame 10 times a second: 3 s without any is a stall
            if let Some(last) = last_frame {
                let ms = last.load(std::sync::atomic::Ordering::Relaxed);
                if ms > 0 && now_ms() > ms + 3000 {
                    return Some(Stalled);
                }
            }
            continue;
        };
        match msg.view() {
            gst::MessageView::Eos(_) => return None,
            // The viewer went away (socket closed): a write error, and a normal end.
            gst::MessageView::Error(e) if e.src().is_some_and(|s| s.name().starts_with("fdsink")) => return None,
            gst::MessageView::Error(e) => {
                let element = e.src().map(|s| s.name().to_string()).unwrap_or_default();
                return Some(Ended(Err(format!("{element}: {} ({})", e.error(), e.debug().map(|d| d.to_string()).unwrap_or_default()))));
            }
            _ => {}
        }
    }
}

/// Ask the desktop for the screen (a new virtual monitor for a second display): the
/// pipeline's source, where input goes, and the PipeWire remote to close with it.
#[cfg(target_os = "linux")]
fn open_capture(args: &Args, rt: &tokio::runtime::Runtime) -> Result<(String, Option<portal::Input>), String> {
    if x11::session() {
        if args.virtual_size.is_some() {
            return Err("a second display needs a Wayland session".into());
        }
        let (source, control) = x11::capture(args.control)?;
        return Ok((source, control.map(|c| portal::Input::X11(Box::new(c)))));
    }
    // Hyprland, Sway: the portal shares the screen, the compositor takes the input
    let virtual_input = if args.control && args.virtual_size.is_none() { wlr::desktop() } else { None };
    if args.control && args.output.is_some() && virtual_input.is_none() {
        eprintln!("linksy-screen: this desktop takes no input from other devices; the second display only shows");
    }
    let remote = args.control && virtual_input.is_none() && args.output.is_none();
    let token = args.token_file.as_deref().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
    let had_token = token.is_some();
    let screen = match rt.block_on(portal::screen(token, remote, args.virtual_size.is_some())) {
        Ok(screen) => screen,
        // A remembered choice can go stale (its monitor gone, say) and then restore no
        // screen at all, every time: forget it and show the dialog.
        Err(e) if had_token && !e.ends_with("cancelled") => {
            eprintln!("linksy-screen: the remembered screen didn't restore ({e}), asking again");
            rt.block_on(portal::screen(None, remote, args.virtual_size.is_some()))?
        }
        Err(e) => return Err(e),
    };
    // No token back (input refused, say): forget the old one so the dialog asks again.
    if let Some(path) = &args.token_file {
        let _ = match &screen.restore_token {
            Some(new) => std::fs::write(path, new),
            None if remote => std::fs::remove_file(path),
            None => Ok(()),
        };
    }
    let input = match virtual_input {
        Some(desktop) => Some(portal::Input::Wlr(Box::new(desktop.control(&wlr::Want { name: args.output.clone(), position: screen.position, size: screen.size })?))),
        None => screen.input,
    };
    // The PipeWire remote stays open for the life of the pipeline (pipewiresrc closes it).
    // The memory the frames come in, and a virtual monitor's size, are chosen by the chain
    // The last frame again every 100 ms while the screen is still: encoders hold one back until
    // the next comes, which left a tap's cursor a second late
    let source = format!("pipewiresrc fd={} path={} do-timestamp=true keepalive-time=100", screen.fd.as_raw_fd(), screen.node);
    std::mem::forget(screen.fd);
    Ok((source, input))
}

/// The most frames a second a shared screen is encoded at; 30 is what it falls back to.
const MAX_FPS: u32 = 60;
const SLOW_FPS: u32 = 30;

/// Encode at 60 where this computer can, and at 30 where it can't, by itself. Every two seconds
/// it looks at how many of the frames the screen gave were encoded: when a screen that moves
/// (more than 45 a second) is encoded at under 86 % of the rate wanted twice running, the rate limit goes
/// down to 30 for good: an even 30 looks better than a 60 that stutters.
fn adapt_rate(pipeline: &gst::Element, max_fps: u32) {
    use std::sync::atomic::{AtomicU64, Ordering};
    // Already at the slow rate
    if max_fps <= SLOW_FPS {
        return;
    }
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else { return };
    let Some(rate) = bin.by_name("rate") else { return };
    let counts = std::sync::Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
    // What the screen gives, and what comes out encoded
    for (name, pad, i) in [("captured", "sink", 0), ("encoder", "src", 1)] {
        if let Some(pad) = bin.by_name(name).and_then(|e| e.static_pad(pad)) {
            let counts = counts.clone();
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counts[i].fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        }
    }
    let (counts, rate) = (std::sync::Arc::downgrade(&counts), rate.downgrade());
    std::thread::spawn(move || {
        let mut behind = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let (Some(counts), Some(rate)) = (counts.upgrade(), rate.upgrade()) else { return };
            let (shown, encoded) = (counts[0].swap(0, Ordering::Relaxed) as f64 / 2.0, counts[1].swap(0, Ordering::Relaxed) as f64 / 2.0);
            let wanted = shown.min(MAX_FPS as f64);
            behind = if falls_behind(shown, encoded) { behind + 1 } else { 0 };
            if behind >= 2 {
                eprintln!("linksy-screen: encoding {encoded:.0} of {wanted:.0} frames a second; keeping to {SLOW_FPS}");
                rate.set_property("max-rate", SLOW_FPS as i32);
                return;
            }
        }
    });
}

/// Whether an encoder is too slow for 60 frames a second: the screen moves more than 45 times a
/// second, and under 86 % of the frames wanted (the screen's, up to the limit) come out. A screen
/// faster than the limit is meant to lose frames; the rest is the encoder's.
fn falls_behind(shown: f64, encoded: f64) -> bool {
    shown > 45.0 && encoded < shown.min(MAX_FPS as f64) * 0.86
}

/// Every 10 seconds, how many frames the screen gave and how many were encoded (the
/// rest were dropped because the encoder was behind), for Save Logs. Returns when the last
/// frame came (milliseconds since the epoch; 0 before the first). The report ends with the
/// pipeline.
fn count_frames(pipeline: &gst::Element, encoder: &str) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    let last = Arc::new(AtomicU64::new(0));
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else { return last };
    // [captured, encoded]: held by the probes, so they go when the pipeline does
    let counts = Arc::new([AtomicU64::new(0), AtomicU64::new(0)]);
    for (name, pad, i) in [("captured", "sink", 0), ("encoder", "src", 1)] {
        if let Some(pad) = bin.by_name(name).and_then(|e| e.static_pad(pad)) {
            let (counts, last) = (counts.clone(), last.clone());
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counts[i].fetch_add(1, Ordering::Relaxed);
                if i == 0 {
                    last.store(now_ms(), Ordering::Relaxed);
                }
                gst::PadProbeReturn::Ok
            });
        }
    }
    let (counts, encoder) = (Arc::downgrade(&counts), encoder.to_string());
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(10));
            let Some(counts) = counts.upgrade() else { return };
            let (c, e) = (counts[0].swap(0, Ordering::Relaxed), counts[1].swap(0, Ordering::Relaxed));
            if c == 0 && e == 0 {
                continue;
            }
            eprintln!("linksy-screen: {:.1} fps from the screen, {:.1} encoded ({encoder}), {} dropped", c as f64 / 10.0, e as f64 / 10.0, c.saturating_sub(e));
        }
    });
    last
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A phone as touchpad and keyboard: apply its input until it stops. Nothing is shared.
#[cfg(target_os = "linux")]
fn input_only(args: &Args, rt: &tokio::runtime::Runtime) -> Result<(), String> {
    let input = if args.test {
        portal::Input::Log
    } else if x11::session() {
        portal::Input::X11(Box::new(x11::Control::open()?))
    } else if let Some(desktop) = wlr::desktop() {
        portal::Input::Wlr(Box::new(desktop.control(&wlr::Want::default())?))
    } else {
        let token = args.token_file.as_deref().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        let (input, new_token) = rt.block_on(portal::input_only(token))?;
        if let Some(path) = &args.token_file {
            let _ = match &new_token {
                Some(new) => std::fs::write(path, new),
                None => std::fs::remove_file(path),
            };
        }
        input
    };
    let stream = UnixStream::connect(&args.socket).map_err(|e| format!("{}: {e}", args.socket.display()))?;
    read_control_frames(stream, |msg| rt.block_on(input.apply(&msg)));
    // The phone went away: nothing stays pressed here
    rt.block_on(input.close());
    Ok(())
}

/// The best H.264 encoder available, and the raw format it wants: the GPU first, then
/// x264, then OpenH264 (always present on Fedora). All are asked for Constrained
/// Baseline, which every H.264 decoder handles (OpenH264's, phones' hardware ones).
fn encoders(kbps: u32) -> Vec<(String, &'static str)> {
    // LINKSY_SCREEN_ENCODERS=x264enc,openh264enc allows only those (to try the CPU ones where
    // there is a GPU, say).
    let only: Option<Vec<String>> = std::env::var("LINKSY_SCREEN_ENCODERS").ok().map(|l| l.split(',').map(|e| e.trim().to_string()).collect());
    let has = |name: &str| gst::ElementFactory::find(name).is_some() && only.as_ref().is_none_or(|o| o.iter().any(|e| e == name));
    let mut list = Vec::new();
    // A Mac's own. It makes Constrained Baseline but only knows the name Baseline
    if has("vtenc_h264") && gst::ElementFactory::find("capssetter").is_some() {
        list.push((format!("vtenc_h264 realtime=true allow-frame-reordering=false max-keyframe-interval=60 bitrate={kbps} ! video/x-h264,profile=baseline ! capssetter caps=video/x-h264,profile=constrained-baseline"), "NV12"));
    }
    if has("vah264lpenc") && constant_bitrate("vah264lpenc") {
        list.push((format!("vah264lpenc rate-control=cbr bitrate={kbps} key-int-max=60 target-usage=7"), "NV12"));
    }
    if has("vah264enc") && constant_bitrate("vah264enc") {
        list.push((format!("vah264enc rate-control=cbr bitrate={kbps} key-int-max=60 target-usage=7"), "NV12"));
    }
    if has("x264enc") {
        // One slice per frame: zerolatency would cut each frame into a slice per thread,
        // which decoders fed a NAL unit at a time (phones) never assemble into a picture.
        // Two threads work on two frames at once instead: one frame later, nearly twice as fast.
        // ultrafast: a sharp desktop with windows moving on it cost superfast 10 times more
        // live than a video does (half-pixel motion search), and fell to 4 fps on a laptop on
        // battery; 16 Mbit/s keeps it sharp, which a local network carries easily.
        list.push((format!("x264enc tune=zerolatency speed-preset=ultrafast bitrate={kbps} key-int-max=60 bframes=0 sliced-threads=false threads=2"), "I420"));
    }
    if has("openh264enc") {
        // OpenH264 counts in bit/s, and is held to half what the others get: it is the CPU's last resort
        list.push((format!("openh264enc usage-type=screen complexity=low rate-control=bitrate bitrate={} gop-size=60", u64::from(kbps) * 500), "I420"));
    }
    list
}

/// Whether a VA encoder can keep a constant bitrate. Its rate controls are the GPU's: the
/// low-power one on Kaby Lake offers only constant QP, and the pipeline then never starts.
fn constant_bitrate(name: &str) -> bool {
    let Ok(encoder) = gst::ElementFactory::make(name).build() else { return false };
    encoder
        .find_property("rate-control")
        .and_then(|p| p.downcast::<gst::glib::ParamSpecEnum>().ok())
        .is_some_and(|p| p.enum_class().value_by_nick("cbr").is_some())
}

/// A decoder that hands each frame on as soon as it's decoded. libav's default frame
/// threading holds one frame per CPU thread first: about 400 ms on a 12-thread laptop,
/// against 40 ms with slice threading.
fn low_latency(decoder: &str) -> &str {
    match decoder {
        "avdec_h264" => "avdec_h264 thread-type=slice",
        other => other,
    }
}

/// The "Linksy Camera" V4L2 device (v4l2loopback, made by linksy-camera-setup), if this
/// computer has one: every app can use a camera there, browsers and Zoom included.
pub fn camera_device() -> Option<PathBuf> {
    let entries = std::fs::read_dir("/sys/class/video4linux").ok()?;
    entries.flatten().find_map(|e| {
        let name = std::fs::read_to_string(e.path().join("name")).ok()?;
        (name.trim() == "Linksy Camera").then(|| PathBuf::from("/dev").join(e.file_name()))
    })
}

/// The step that gives the decoded stream a fixed frame rate, which a camera device needs.
/// `capssetter` (gst-plugins-good's "debug" plugin) does it without touching the frames; some
/// installs lack it and the session then ended at once (desktop#85), so `videorate`, from
/// gst-plugins-base, does it there. With no timestamps to go by it passes every frame on.
fn fixed_rate(fps: u32) -> String {
    if gst::ElementFactory::find("capssetter").is_some() {
        format!("capssetter caps=video/x-raw,framerate={fps}/1")
    } else {
        eprintln!("linksy-screen: no capssetter (gst-plugins-good's debug plugin); the camera's frame rate is set with videorate");
        format!("videorate ! video/x-raw,framerate={fps}/1")
    }
}

/// Where the camera's frames go. On the V4L2 device for browsers and Zoom, and to PipeWire
/// too: the device only says it's a camera while something writes to it (what browsers
/// need), and PipeWire looked at it before that, so PipeWire apps (OBS's camera source)
/// would list it blank. An install that lacks one of the two elements keeps the other
/// (desktop#85: no `v4l2sink` ended the camera at once). With `write`, the device gets its
/// frames from `write_frames` and `v4l2sink` isn't needed.
fn camera_sink(device: Option<&std::path::Path>, v4l2sink: bool, pipewiresink: bool, pipewire: &str, write: bool) -> Result<String, String> {
    // An open V4L2 reader can keep its old dimensions across a camera restart.
    // Negotiate those dimensions on this branch while PipeWire keeps the phone's size.
    let device = device.map(|d| if write { WRITE_BRANCH.to_string() } else { format!("videoscale ! v4l2sink device={} sync=false", d.display()) });
    let v4l2sink = v4l2sink || write;
    // PipeWire takes no frames while no app reads the camera: they are dropped here, or
    // the phone's stream would back up behind them
    let pipewire = format!("queue leaky=downstream max-size-buffers=2 ! {pipewire}");
    match (device, v4l2sink, pipewiresink) {
        (Some(device), true, true) => Ok(format!(
            "tee name=cam ! queue leaky=downstream max-size-buffers=2 ! {device} cam. ! {pipewire}"
        )),
        (Some(device), true, false) => {
            eprintln!("linksy-screen: no pipewiresink (PipeWire's GStreamer plugin); the camera is on the Linksy Camera device only");
            Ok(device)
        }
        (Some(_), false, true) => {
            eprintln!("linksy-screen: no v4l2sink (gst-plugins-good's video4linux2 plugin); the camera is offered to PipeWire apps only, not to browsers or Zoom");
            Ok(format!("tee ! {pipewire}"))
        }
        (None, _, true) => Ok(format!("tee ! {pipewire}")),
        (Some(_), false, false) => Err(missing("no v4l2sink and no pipewiresink: install gst-plugins-good and PipeWire's GStreamer plugin")),
        (None, _, false) => Err(missing("no pipewiresink: install PipeWire's GStreamer plugin")),
    }
}

/// The device's branch when Linksy writes the frames itself: the picture at the size the
/// device is at, for `write_frames` to take.
const WRITE_BRANCH: &str = "videoscale name=camfit ! capsfilter name=camsize ! fakesink name=camframes sync=false";

/// Feed the camera device from `WRITE_BRANCH`. `open` readies the device for the picture
/// size the phone sends and says the size the device is at; it is asked again when the
/// phone's size changes, the device closed first, since only a new writer sets a size. The
/// picture is scaled when the two differ, as when an app that has the camera open holds its
/// size (desktop#109).
fn write_frames<W, O>(pipeline: &gst::Element, open: O)
where
    W: std::io::Write + Send + 'static,
    O: FnMut(v4l2::Size) -> Result<(W, v4l2::Size), String> + Send + 'static,
{
    struct Device<W, O> {
        open: O,
        asked: Option<v4l2::Size>,
        at: v4l2::Size,
        file: Option<W>,
        spare: Vec<u8>,
    }
    fn fail(pad: &gst::Pad, why: String) {
        if let Some(element) = pad.parent_element() {
            gst::element_error!(element, gst::ResourceError::Write, ("{why}"));
        }
    }
    let Some(bin) = pipeline.downcast_ref::<gst::Bin>() else { return };
    let (Some(fit), Some(size), Some(frames)) = (bin.by_name("camfit"), bin.by_name("camsize"), bin.by_name("camframes")) else { return };
    let (Some(arriving), Some(written)) = (fit.static_pad("sink"), frames.static_pad("sink")) else { return };
    let device = std::sync::Arc::new(std::sync::Mutex::new(Device { open, asked: None, at: (0, 0), file: None, spare: Vec::new() }));
    let opened = device.clone();
    // The phone's size, before the scaler hears of it
    arriving.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |pad, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else { return gst::PadProbeReturn::Ok };
        let gst::EventView::Caps(caps) = event.view() else { return gst::PadProbeReturn::Ok };
        let Some(asked) = picture_size(caps.caps()) else { return gst::PadProbeReturn::Ok };
        let mut device = opened.lock().unwrap();
        if device.asked == Some(asked) {
            return gst::PadProbeReturn::Ok;
        }
        (device.asked, device.file) = (Some(asked), None);
        match (device.open)(asked) {
            Ok((file, at)) => {
                // Square pixels: a picture of another shape gets borders, not stretched
                let fitted = gst::Caps::builder("video/x-raw").field("width", at.0 as i32).field("height", at.1 as i32).field("pixel-aspect-ratio", gst::Fraction::new(1, 1)).build();
                size.set_property("caps", fitted);
                (device.file, device.at) = (Some(file), at);
            }
            Err(e) => fail(pad, e),
        }
        gst::PadProbeReturn::Ok
    });
    written.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = &info.data else { return gst::PadProbeReturn::Ok };
        let Ok(frame) = buffer.map_readable() else { return gst::PadProbeReturn::Ok };
        let mut device = device.lock().unwrap();
        let Device { at, file, spare, .. } = &mut *device;
        let (Some(to), Some(frame)) = (file.as_mut(), v4l2::packed(&frame, *at, spare)) else { return gst::PadProbeReturn::Ok };
        // One write a frame: the device takes each write for a whole picture
        let done = loop {
            match to.write(frame) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                done => break done,
            }
        };
        if let Err(e) = done {
            *file = None;
            fail(pad, format!("the Linksy Camera device took no frame: {e}"));
        }
        gst::PadProbeReturn::Ok
    });
}

/// The width and height in a picture's caps.
fn picture_size(caps: &gst::CapsRef) -> Option<v4l2::Size> {
    let s = caps.structure(0)?;
    Some((u32::try_from(s.get::<i32>("width").ok()?).ok()?, u32::try_from(s.get::<i32>("height").ok()?).ok()?))
}

/// Whether what `v4l2sink` answered to the last frame it was given is the stream error that
/// writing the frames here gets around: GStreamer before 1.26 on v4l2loopback 0.14 and later
/// (desktop#105). A device that is missing, busy or refuses the picture's size fails before
/// any frame, and a phone that stopped sending is no error at all.
fn sink_failed(flow: Option<Result<gst::FlowSuccess, gst::FlowError>>) -> bool {
    flow == Some(Err(gst::FlowError::Error))
}

/// What the pipeline's sink of this kind, if it has one, answered to the last frame it was given.
fn sink_flow(pipeline: &gst::Element, kind: &str) -> Option<Result<gst::FlowSuccess, gst::FlowError>> {
    let mut sinks = pipeline.downcast_ref::<gst::Bin>()?.iterate_sinks().into_iter().flatten();
    let sink = sinks.find(|e| e.factory().is_some_and(|f| f.name() == kind))?;
    Some(sink.static_pad("sink")?.peer()?.last_flow_result())
}

/// Set `failed` if the pipeline's first error is its `kind` sink failing on a frame.
fn note_sink_failure(pipeline: &gst::Element, kind: &'static str, failed: &'static AtomicBool) {
    let (Some(bus), watched) = (pipeline.bus(), pipeline.downgrade()) else { return };
    let first = AtomicBool::new(true);
    // Looked at on the thread that posts the error: the end of stream it sends next
    // replaces what the sink answered
    bus.set_sync_handler(move |_, message| {
        if message.type_() == gst::MessageType::Error && first.swap(false, Ordering::Relaxed) {
            let sink = watched.upgrade().and_then(|pipeline| sink_flow(&pipeline, kind));
            failed.store(sink_failed(sink), Ordering::Relaxed);
        }
        gst::BusSyncReply::Pass
    });
}

/// The receiving end of a camera session: decode and offer it as a camera for as long as
/// the stream lasts: on the Linksy Camera device when there is one, else to PipeWire apps.
fn webcam(socket: &std::path::Path, name: &str, fps: u32, write: bool) -> Result<(), String> {
    let input = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let decoder = ["avdec_h264", "vah264dec", "openh264dec"]
        .into_iter()
        .find(|d| gst::ElementFactory::make(d).build().is_ok())
        .ok_or_else(|| missing("no H.264 decoder: install GStreamer's openh264 or libav plugin"))?;
    let decoder = low_latency(decoder);
    // Offered the way webcams are, YUY2 at a fixed rate (what the phone sends: 30 or 60):
    // apps like OBS list a camera's formats and rates from this, and skip what they can't
    // name.
    // Quotes would break the property string; keep the name plain.
    let name: String = name.chars().filter(|c| !matches!(c, '"' | '\\' | ',')).collect();
    let pipewire = format!(
        "pipewiresink mode=provide sync=false \
         stream-properties=\"props,media.class=Video/Source,media.role=Camera,node.name=linksy-camera,node.description=\\\"{name}\\\"\""
    );
    let has = |element: &str| gst::ElementFactory::find(element).is_some();
    let device = camera_device();
    let sink = camera_sink(device.as_deref(), has("v4l2sink"), has("pipewiresink"), &pipewire, write)?;
    let description = format!(
        "fdsrc fd={} ! h264parse ! {decoder} ! videoconvert ! video/x-raw,format=YUY2 \
         ! {} ! identity name={NO_COLORIMETRY} ! {sink}",
        input.as_raw_fd(),
        fixed_rate(fps)
    );
    let result = match device.filter(|_| write) {
        Some(device) => {
            let open = move |size: v4l2::Size| {
                let (file, at) = v4l2::open(&device, size, fps)?;
                let fitted = if at == size { String::new() } else { format!(", fitted to the {}x{} an app that has the camera open holds it at", at.0, at.1) };
                eprintln!(
                    "linksy-screen: the camera's frames are written to {} by Linksy itself, {}x{} at {fps} fps{fitted} (v4l2sink can't feed this device with {})",
                    device.display(),
                    size.0,
                    size.1,
                    gst::version_string()
                );
                Ok((file, at))
            };
            play_with(&description, |pipeline| {
                drop_colorimetry(pipeline);
                write_frames(pipeline, open);
            })
        }
        None => play_with(&description, |pipeline| {
            drop_colorimetry(pipeline);
            note_sink_failure(pipeline, "v4l2sink", &SINK_FAILED);
        }),
    };
    drop(input);
    result
}

/// The element after which the camera's caps carry no colorimetry.
const NO_COLORIMETRY: &str = "nocolorimetry";

/// What a phone's H.264 stream says about its colours reaches the caps as `colorimetry`, and
/// on some stacks (GStreamer 1.24, v4l2loopback 0.15) `v4l2sink` refuses any caps that carry
/// it, so the camera ended at once (desktop#105, #94). The frames are the same without it.
fn without_colorimetry(caps: &gst::CapsRef) -> gst::Caps {
    let mut caps = caps.to_owned();
    for structure in caps.make_mut().iter_mut() {
        structure.remove_field("colorimetry");
    }
    caps
}

/// Take `colorimetry` out of the caps every time they are set, after the element that
/// `webcam` names `NO_COLORIMETRY`.
fn drop_colorimetry(pipeline: &gst::Element) {
    let Some(pad) = pipeline
        .downcast_ref::<gst::Bin>()
        .and_then(|bin| bin.by_name(NO_COLORIMETRY))
        .and_then(|element| element.static_pad("src"))
    else {
        return;
    };
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |_, info| {
        let cleaned = match &info.data {
            Some(gst::PadProbeData::Event(event)) => match event.view() {
                gst::EventView::Caps(c) if c.caps().iter().any(|s| s.has_field("colorimetry")) => {
                    Some(gst::event::Caps::new(&without_colorimetry(c.caps())))
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(event) = cleaned {
            info.data = Some(gst::PadProbeData::Event(event));
        }
        gst::PadProbeReturn::Ok
    });
}

/// What the microphone sessions carry: raw PCM, as both ends agree (docs/protocol.md §4.8).
const MIC_CAPS: &str = "audio/x-raw,format=S16LE,rate=48000,channels=1,layout=interleaved";

/// Share this device's microphone (or a test tone) on the socket.
fn share_mic(socket: &std::path::Path, test: bool) -> Result<(), String> {
    let output = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let source = if test { "audiotestsrc is-live=true freq=440 volume=0.3" } else { "autoaudiosrc" };
    // 10 ms buffers: small enough for a call, big enough not to flood the link.
    let description = format!("{source} ! audioconvert ! audioresample ! {MIC_CAPS} ! audiobuffersplit output-buffer-duration=1/100 ! fdsink fd={} sync=false", output.as_raw_fd());
    let result = play(&description);
    drop(output);
    result
}

/// The receiving end of a microphone session: offer the audio to every app as a
/// microphone for as long as it lasts. A leaky queue keeps the delay at most 100 ms: after a
/// Wi-Fi hiccup, late audio is dropped rather than played late forever.
/// A phone's sound on this computer's speakers. Short buffers and a queue that drops the old
/// when the sound comes in bursts, so what is heard is never seconds behind the screen.
fn speaker(socket: &std::path::Path, test: bool) -> Result<(), String> {
    let input = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let sink = if test { "fakesink sync=false" } else { "autoaudiosink sync=false" };
    let description = format!(
        "fdsrc fd={} ! rawaudioparse use-sink-caps=false format=pcm pcm-format=s16le sample-rate=48000 num-channels=2 \
         ! queue max-size-time=120000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream ! audioconvert ! audioresample ! {sink}",
        input.as_raw_fd()
    );
    let result = play(&description);
    drop(input);
    result
}

/// How much louder a phone's microphone is made here. A phone sends what its microphone
/// hears, without the gain its own recorder adds: measured 13 dB under it (desktop#89).
/// 12 dB brings a voice level with the recorder's; what would go over is held at full scale.
const MIC_GAIN_DB: f64 = 12.0;

fn mic_gain() -> String {
    format!("volume volume={:.3}", 10f64.powf(MIC_GAIN_DB / 20.0))
}

fn microphone(socket: &std::path::Path, name: &str) -> Result<(), String> {
    let input = UnixStream::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    let name: String = name.chars().filter(|c| !matches!(c, '"' | '\\' | ',')).collect();
    // The service ends this with SIGTERM: the virtual microphone goes with it
    stop_on_term();
    // A virtual source that audio is played into. A node published with `mode=provide` stops
    // delivering on PipeWire 1.6 (desktop#89); that stays the way when there is no pactl.
    let (sink, _source) = match virtual_mic::VirtualMic::create(&name) {
        Ok(source) => (virtual_mic::feed(), Some(source)),
        Err(e) => {
            eprintln!("linksy-screen: {e}; the microphone is published as a PipeWire node, which stops after a moment on PipeWire 1.6");
            // Audio/Source, not Audio/Source/Virtual: PipeWire 1.6 crashes the stream with the latter.
            let node = format!(
                "pipewiresink mode=provide sync=false \
                 stream-properties=\"props,media.class=Audio/Source,node.name=linksy-mic,node.description=\\\"{name}\\\"\""
            );
            (node, None)
        }
    };
    let description = format!(
        "fdsrc fd={} ! rawaudioparse use-sink-caps=false format=pcm pcm-format=s16le sample-rate=48000 num-channels=1 \
         ! queue max-size-time=100000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream ! {} ! audioconvert ! {sink}",
        input.as_raw_fd(),
        mic_gain()
    );
    let result = play(&description);
    drop(input);
    result
}

/// Set by SIGTERM, so a run can end the proper way and put back what it made.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn stop_on_term() {
    // SAFETY: the handler only stores to an atomic
    unsafe {
        libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
    }
}

/// Run a pipeline until it ends or fails.
fn play(description: &str) -> Result<(), String> {
    play_with(description, |_| {})
}

/// `play`, with a step to take on the pipeline before it starts.
fn play_with(description: &str, setup: impl FnOnce(&gst::Element)) -> Result<(), String> {
    let mut context = gst::ParseContext::new();
    let pipeline = gst::parse::launch_full(description, Some(&mut context), gst::ParseFlags::empty()).map_err(|e| {
        let lacking = context.missing_elements();
        if lacking.is_empty() { format!("pipeline: {e}") } else { missing(format!("GStreamer has no {} here", lacking.join(", "))) }
    })?;
    setup(&pipeline);
    pipeline.set_state(gst::State::Playing).map_err(|e| format!("could not start: {e}"))?;
    let bus = pipeline.bus().ok_or("pipeline has no bus")?;
    let result = loop {
        if STOP.load(Ordering::Relaxed) {
            break Ok(());
        }
        // Wakes up now and then to look at STOP
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(200)) else { continue };
        match msg.view() {
            gst::MessageView::Eos(_) => break Ok(()),
            gst::MessageView::Error(e) => break Err(format!("{} ({:?})", e.error(), e.debug())),
            _ => {}
        }
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

#[cfg(test)]
mod tests {
    use super::{camera_sink, drop_colorimetry, falls_behind, mic_gain, note_sink_failure, play_with, sink_failed, write_frames, NO_COLORIMETRY, WRITE_BRANCH};
    use gstreamer as gst;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_camera_goes_to_the_device_and_to_pipewire() {
        let sink = camera_sink(Some(Path::new("/dev/video9")), true, true, "pipewiresink", false).unwrap();
        assert!(sink.starts_with("tee name=cam"));
        assert!(sink.contains("! videoscale ! v4l2sink device=/dev/video9"));
        assert!(sink.ends_with("! pipewiresink"));
    }

    #[test]
    fn a_camera_without_v4l2sink_is_still_offered_to_pipewire() {
        let alone = "tee ! queue leaky=downstream max-size-buffers=2 ! pipewiresink";
        assert_eq!(camera_sink(Some(Path::new("/dev/video9")), false, true, "pipewiresink", false).unwrap(), alone);
        assert_eq!(camera_sink(None, false, true, "pipewiresink", false).unwrap(), alone);
        assert_eq!(camera_sink(None, true, true, "pipewiresink", false).unwrap(), alone);
    }

    #[test]
    fn a_camera_without_pipewiresink_is_still_on_the_device() {
        assert_eq!(camera_sink(Some(Path::new("/dev/video9")), true, false, "pipewiresink", false).unwrap(), "videoscale ! v4l2sink device=/dev/video9 sync=false");
    }

    #[test]
    fn a_camera_with_nowhere_to_go_says_what_to_install() {
        assert!(camera_sink(Some(Path::new("/dev/video9")), false, false, "pipewiresink", false).unwrap_err().contains("gst-plugins-good"));
        assert!(camera_sink(None, true, false, "pipewiresink", false).unwrap_err().contains("PipeWire"));
    }

    #[test]
    fn without_v4l2sink_a_camera_can_still_be_written_here() {
        for v4l2sink in [true, false] {
            let sink = camera_sink(Some(Path::new("/dev/video9")), v4l2sink, true, "pipewiresink", true).unwrap();
            assert_eq!(sink, format!("tee name=cam ! queue leaky=downstream max-size-buffers=2 ! {WRITE_BRANCH} cam. ! queue leaky=downstream max-size-buffers=2 ! pipewiresink"));
            assert_eq!(camera_sink(Some(Path::new("/dev/video9")), v4l2sink, false, "pipewiresink", true).unwrap(), WRITE_BRANCH);
        }
        // No device: nothing to write to
        assert_eq!(camera_sink(None, true, true, "pipewiresink", true).unwrap(), "tee ! queue leaky=downstream max-size-buffers=2 ! pipewiresink");
    }

    #[test]
    fn only_a_stream_error_in_the_sink_asks_for_frames_written_here() {
        use gst::{FlowError, FlowSuccess};
        assert!(sink_failed(Some(Err(FlowError::Error))));
        // A size the device refuses, a pipeline shutting down, the stream's end, frames going through
        for other in [Err(FlowError::NotNegotiated), Err(FlowError::Flushing), Err(FlowError::Eos), Err(FlowError::NotLinked), Ok(FlowSuccess::Ok)] {
            assert!(!sink_failed(Some(other)), "{other:?}");
        }
        // No v4l2sink in the pipeline
        assert!(!sink_failed(None));
    }

    /// Play `pictures` into a fakesink that takes `frames` of them and answers the next with
    /// `refusal`, without a word, as `v4l2sink` does: how it ended, and whether the sink was
    /// noted as why.
    fn ended(pictures: &str, frames: usize, refusal: gst::FlowError, failed: &'static AtomicBool) -> (Result<(), String>, bool) {
        use gst::prelude::*;
        gst::init().unwrap();
        let result = play_with(&format!("{pictures} ! fakesink name=end sync=false"), |pipeline| {
            note_sink_failure(pipeline, "fakesink", failed);
            let end = pipeline.downcast_ref::<gst::Bin>().unwrap().by_name("end").unwrap();
            let taken = std::sync::atomic::AtomicUsize::new(0);
            end.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                if taken.fetch_add(1, Ordering::Relaxed) < frames {
                    return gst::PadProbeReturn::Ok;
                }
                info.flow_res = Err(refusal);
                gst::PadProbeReturn::Handled
            });
        });
        (result, failed.load(Ordering::Relaxed))
    }

    const PICTURES: &str = "videotestsrc num-buffers=5 ! video/x-raw,format=YUY2,width=32,height=24";

    #[test]
    fn a_sink_that_fails_on_a_frame_is_noted() {
        static FAILED: AtomicBool = AtomicBool::new(false);
        let (result, noted) = ended(PICTURES, 2, gst::FlowError::Error, &FAILED);
        assert!(result.unwrap_err().contains("reason error (-5)"));
        assert!(noted);
    }

    #[test]
    fn a_camera_that_ends_or_fails_another_way_leaves_the_sink_out_of_it() {
        static FAILED: AtomicBool = AtomicBool::new(false);
        // The phone stops sending
        assert_eq!(ended(PICTURES, 9, gst::FlowError::Error, &FAILED), (Ok(()), false));
        // The device refuses the picture's size
        let (result, noted) = ended(PICTURES, 0, gst::FlowError::NotNegotiated, &FAILED);
        assert!(result.unwrap_err().contains("reason not-negotiated (-4)"));
        assert!(!noted);
        // Another element fails after the sink took frames
        let (result, noted) = ended(&format!("{PICTURES} ! identity error-after=3"), 9, gst::FlowError::Error, &FAILED);
        assert!(result.is_err());
        assert!(!noted);
    }

    /// A stand-in for the camera device, which notes what is done to it.
    struct Device(Arc<Mutex<Vec<String>>>);

    impl std::io::Write for Device {
        fn write(&mut self, frame: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().push(format!("frame of {}", frame.len()));
            Ok(frame.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("closed".into());
        }
    }

    /// What happens to a device that is at `answer(size asked)` when `pictures` is written to it, repeats left out.
    fn written(pictures: &str, answer: impl Fn((u32, u32)) -> Result<(u32, u32), String> + Send + 'static) -> (Result<(), String>, Vec<String>) {
        gst::init().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let noted = log.clone();
        let open = move |size: (u32, u32)| {
            noted.lock().unwrap().push(format!("opened for {}x{}", size.0, size.1));
            let at = answer(size)?;
            Ok((Device(noted.clone()), at))
        };
        let result = play_with(&format!("{pictures} ! {WRITE_BRANCH}"), |pipeline| write_frames(pipeline, open));
        let mut log = log.lock().unwrap().clone();
        log.dedup();
        (result, log)
    }

    fn picture(width: u32, height: u32) -> String {
        format!("videotestsrc num-buffers=4 ! video/x-raw,format=YUY2,width={width},height={height},framerate=30/1")
    }

    #[test]
    fn the_device_is_written_at_the_size_the_phone_sends() {
        let (result, log) = written(&picture(320, 240), Ok);
        assert_eq!(result, Ok(()));
        assert_eq!(log, ["opened for 320x240", "frame of 153600", "closed"]);
    }

    #[test]
    fn a_device_an_app_holds_at_another_size_gets_the_picture_at_that_size() {
        let (result, log) = written(&picture(320, 240), |_| Ok((640, 360)));
        assert_eq!(result, Ok(()));
        assert_eq!(log, ["opened for 320x240", "frame of 460800", "closed"]);
        // An odd width: rows of 2 x 161 bytes, without GStreamer's padding to 324
        let (_, log) = written(&picture(320, 240), |_| Ok((161, 120)));
        assert_eq!(log[1], "frame of 38640");
    }

    #[test]
    fn a_new_size_from_the_phone_opens_the_device_again() {
        let pictures = format!("concat name=phone {} ! phone. {} ! phone. phone.", picture(320, 240), picture(640, 480));
        let (result, log) = written(&pictures, Ok);
        assert_eq!(result, Ok(()));
        assert_eq!(log, ["opened for 320x240", "frame of 153600", "closed", "opened for 640x480", "frame of 614400", "closed"]);
    }

    #[test]
    fn a_device_that_does_not_open_or_takes_no_frame_ends_the_camera() {
        let (result, log) = written(&picture(320, 240), |_| Err("held by another app".into()));
        assert!(result.unwrap_err().contains("held by another app"));
        assert_eq!(log, ["opened for 320x240"]);
        // /dev/full takes no write; a Mac has none
        if cfg!(target_os = "macos") {
            return;
        }
        gst::init().unwrap();
        let open = |size| Ok((std::fs::File::options().write(true).open("/dev/full").map_err(|e| e.to_string())?, size));
        let result = play_with(&format!("{} ! {WRITE_BRANCH}", picture(320, 240)), |pipeline| write_frames(pipeline, open));
        assert!(result.unwrap_err().contains("took no frame"));
    }


    /// The caps the sink of a test pattern with colorimetry ends up with.
    fn caps_at_the_end(strip: bool) -> gst::Caps {
        use gst::prelude::*;
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=3 ! video/x-raw,format=YUY2,width=320,height=240,framerate=30/1,colorimetry=2:4:16:3 \
             ! identity name={NO_COLORIMETRY} ! fakesink name=end sync=false"
        ))
        .unwrap();
        if strip {
            drop_colorimetry(&pipeline);
        }
        pipeline.set_state(gst::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        bus.timed_pop_filtered(gst::ClockTime::from_seconds(10), &[gst::MessageType::Eos, gst::MessageType::Error]).expect("the pattern ends");
        let end = pipeline.downcast_ref::<gst::Bin>().unwrap().by_name("end").unwrap();
        let caps = end.static_pad("sink").unwrap().current_caps().unwrap();
        pipeline.set_state(gst::State::Null).unwrap();
        caps
    }

    #[test]
    fn a_stream_with_colorimetry_reaches_the_sink_with_it_unless_it_is_taken_out() {
        assert!(caps_at_the_end(false).structure(0).unwrap().has_field("colorimetry"));
    }

    #[test]
    fn the_camera_reaches_its_sink_without_colorimetry_and_otherwise_the_same() {
        let caps = caps_at_the_end(true);
        let s = caps.structure(0).unwrap();
        assert!(!s.has_field("colorimetry"));
        assert_eq!(s.get::<i32>("width").unwrap(), 320);
        assert_eq!(s.get::<i32>("height").unwrap(), 240);
        assert_eq!(s.get::<&str>("format").unwrap(), "YUY2");
    }

    #[test]
    fn a_phone_microphone_is_made_12_db_louder() {
        assert_eq!(mic_gain(), "volume volume=3.981");
    }

    #[test]
    fn an_encoder_that_keeps_up_stays_at_60() {
        assert!(!falls_behind(60.0, 59.8));
        assert!(!falls_behind(60.0, 53.0));
        // A 144 Hz screen is cut to 60 on purpose
        assert!(!falls_behind(144.0, 59.9));
    }

    #[test]
    fn an_encoder_that_cannot_goes_down_to_30() {
        assert!(falls_behind(60.0, 40.0));
        assert!(falls_behind(60.0, 51.0));
        assert!(falls_behind(144.0, 45.0));
    }

    #[test]
    fn a_screen_that_hardly_moves_says_nothing() {
        // A still desktop sends the keepalive 10 times a second; a video at 30 is already 30
        assert!(!falls_behind(10.0, 2.0));
        assert!(!falls_behind(30.0, 20.0));
    }
}
