//! The Linksy Camera device (v4l2loopback) fed without `v4l2sink`: the format is set on the
//! device and each frame is one `write()`, as ffmpeg does it. For where `v4l2sink` can't feed
//! it: v4l2loopback 0.14 and later hand back buffers that were never queued, which GStreamer
//! before 1.26 takes for a fatal error (desktop#105). `write()` never touches that queue.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

/// A picture's width and height.
pub type Size = (u32, u32);

const VIDEO_OUTPUT: u32 = 2;
const FIELD_NONE: u32 = 1;
const YUYV: u32 = u32::from_le_bytes(*b"YUYV");

/// `struct v4l2_pix_format`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Pix {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    private: u32,
    flags: u32,
    encoding: u32,
    quantization: u32,
    transfer: u32,
}

/// `struct v4l2_format`: the type, then a union of 200 bytes aligned like a pointer.
#[repr(C)]
struct Format {
    kind: u32,
    align: [usize; 0],
    pix: Pix,
    rest: [u8; 200 - size_of::<Pix>()],
}

/// `struct v4l2_streamparm` for an output: how long a frame lasts.
#[repr(C)]
struct Rate {
    kind: u32,
    capability: u32,
    mode: u32,
    numerator: u32,
    denominator: u32,
    rest: [u32; 46],
}

/// `_IOWR('V', number, T)`.
const fn request<T>(number: u64) -> u64 {
    3 << 30 | (size_of::<T>() as u64) << 16 | (b'V' as u64) << 8 | number
}

const G_FMT: u64 = request::<Format>(4);
const S_FMT: u64 = request::<Format>(5);
const S_PARM: u64 = request::<Rate>(22);

fn ioctl<T>(file: &File, request: u64, arg: &mut T) -> io::Result<()> {
    // SAFETY: `arg` is the struct this request reads and fills, and lives through the call
    let done = unsafe { libc::ioctl(file.as_raw_fd(), request as _, std::ptr::from_mut(arg)) };
    if done < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// What is asked of the device for a picture of this size: YUYV, two bytes a pixel, rows
/// with no padding.
fn yuyv((width, height): Size) -> Format {
    let row = width.saturating_mul(2);
    let pix = Pix { width, height, pixelformat: YUYV, field: FIELD_NONE, bytesperline: row, sizeimage: row.saturating_mul(height), ..Pix::default() };
    Format { kind: VIDEO_OUTPUT, align: [], pix, rest: [0; 200 - size_of::<Pix>()] }
}

/// Open the device for writing pictures of `size`, `fps` a second. Says the size the device
/// is at, which is the one to write: another one while an app that has the camera open
/// holds it there (desktop#109), or when `size` is past what the device allows.
pub fn open(path: &Path, size: Size, fps: u32) -> Result<(File, Size), String> {
    let wrong = |what: &str, e: io::Error| format!("{}: {what}: {e}", path.display());
    let file = File::options().read(true).write(true).open(path).map_err(|e| wrong("can't be opened", e))?;
    let mut format = yuyv(size);
    if let Err(e) = ioctl(&file, S_FMT, &mut format) {
        // v4l2loopback 0.13 refuses another size than the one it's held at, rather than
        // answering with it
        if e.raw_os_error() != Some(libc::EBUSY) {
            return Err(wrong("the picture's format can't be set", e));
        }
        ioctl(&file, G_FMT, &mut format).map_err(|e| wrong("it's busy and doesn't say its format", e))?;
    }
    let Pix { width, height, pixelformat, .. } = format.pix;
    if pixelformat != YUYV || width == 0 || height == 0 {
        let held = String::from_utf8_lossy(&pixelformat.to_le_bytes()).into_owned();
        return Err(format!("{}: an app holds it at {width}x{height} {held}, which Linksy doesn't write", path.display()));
    }
    // The rate apps are told; the device runs without it too
    let mut rate = Rate { kind: VIDEO_OUTPUT, capability: 0, mode: 0, numerator: 1, denominator: fps, rest: [0; 46] };
    let _ = ioctl(&file, S_PARM, &mut rate);
    Ok((file, (width, height)))
}

/// A YUYV frame the way the device takes it, rows of `width * 2` bytes. GStreamer pads each
/// row to four bytes, which only shows on an odd width: those rows are packed into `spare`.
pub fn packed<'a>(frame: &'a [u8], (width, height): Size, spare: &'a mut Vec<u8>) -> Option<&'a [u8]> {
    let (row, rows) = (width as usize * 2, height as usize);
    let padded = row.next_multiple_of(4);
    if frame.len() < padded * rows {
        return None;
    }
    if padded == row {
        return Some(&frame[..row * rows]);
    }
    spare.clear();
    for line in frame.chunks_exact(padded).take(rows) {
        spare.extend_from_slice(&line[..row]);
    }
    Some(spare)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_requests_are_the_kernels() {
        // From <linux/videodev2.h> on a 64-bit kernel
        #[cfg(target_pointer_width = "64")]
        assert_eq!((size_of::<Format>(), G_FMT, S_FMT), (208, 0xC0D0_5604, 0xC0D0_5605));
        assert_eq!((size_of::<Rate>(), S_PARM), (204, 0xC0CC_5616));
        assert_eq!(std::mem::offset_of!(Format, pix), size_of::<usize>());
        assert_eq!(YUYV, 0x5659_5559);
    }

    #[test]
    fn a_picture_is_asked_for_as_yuyv_with_two_bytes_a_pixel() {
        let Format { kind, pix, .. } = yuyv((1280, 720));
        assert_eq!((kind, pix.pixelformat, pix.field), (VIDEO_OUTPUT, YUYV, FIELD_NONE));
        assert_eq!((pix.width, pix.height, pix.bytesperline, pix.sizeimage), (1280, 720, 2560, 1_843_200));
        assert_eq!(yuyv((1920, 1080)).pix.sizeimage, 4_147_200);
        // A size no picture has: left to the device to refuse or bring down
        assert_eq!(yuyv((u32::MAX, 65_536)).pix.sizeimage, u32::MAX);
    }

    #[test]
    fn an_even_width_is_written_as_it_comes() {
        let frame = vec![7u8; 8 * 2 * 4];
        let mut spare = Vec::new();
        assert_eq!(packed(&frame, (8, 4), &mut spare).unwrap().len(), 64);
        assert!(spare.is_empty());
    }

    #[test]
    fn an_odd_width_loses_the_padding_of_its_rows() {
        // 3 pixels: 6 bytes a row, padded to 8
        let frame: Vec<u8> = (0..16).collect();
        let mut spare = Vec::new();
        assert_eq!(packed(&frame, (3, 2), &mut spare).unwrap(), [0, 1, 2, 3, 4, 5, 8, 9, 10, 11, 12, 13]);
    }

    #[test]
    fn a_frame_too_short_for_its_size_is_not_written() {
        assert!(packed(&[0; 100], (8, 8), &mut Vec::new()).is_none());
    }
}
