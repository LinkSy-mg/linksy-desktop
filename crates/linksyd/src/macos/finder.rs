//! A phone's files in Finder: the bridge of `dav.rs`, mounted as a volume with the phone's name.
//! To read only: macOS writes to WebDAV servers that have locks, which the bridge doesn't.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use objc2_foundation::{NSString, NSURL};
use tokio::process::Command;
use tracing::debug;

/// Where phones are mounted: a folder each, named for the phone.
fn mounts() -> PathBuf {
    linksy_ipc::fallback_dir().join("phones")
}

/// Mount the bridge at `uri` (`dav://…`), once. The address of the folder it is at (`file://…`).
pub async fn mount(uri: &str, name: &str) -> Result<String, String> {
    // One at a time: two requests together would mount it twice
    static MOUNTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _mounting = MOUNTING.lock().await;
    let (folder, url) = (mounts().join(linksy_core::folder_name(name)), uri.replacen("dav:", "http:", 1));
    if mounted_from(&folder).as_deref() != Some(&url) {
        // Left by a service that was killed, or another address of the phone's
        unmount(&folder).await;
        std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
        // -S: none of macOS's own dialogs when the phone goes away. Its output isn't read: the
        // agent it leaves running would keep a pipe open. Its exit code is the system's error
        let mut mount = Command::new("/sbin/mount_webdav");
        let status = mount.args(["-S", "-v", name, &url]).arg(&folder).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await.map_err(|e| e.to_string())?;
        if !status.success() {
            let error = std::io::Error::from_raw_os_error(status.code().unwrap_or(libc::EIO));
            return Err(format!("macOS couldn't open {name}'s files: {error}"));
        }
    }
    let address = NSURL::fileURLWithPath(&NSString::from_str(&folder.to_string_lossy())).absoluteString();
    address.map(|a| a.to_string()).ok_or_else(|| "macOS gave the folder no address".into())
}

/// Open a location in Finder.
pub async fn show_folder(uri: &str) {
    if let Err(e) = Command::new("open").arg(uri).status().await {
        debug!("open: {e}");
    }
}

/// What is mounted at exactly `folder`, if anything.
fn mounted_from(folder: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    // /tmp is a link on macOS, and mounts are told by their real place
    let folder = folder.canonicalize().ok()?;
    let path = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
    let mut s = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is a C string, and `s` is read only when statfs filled it; the names in it
    // end with a NUL
    unsafe {
        if libc::statfs(path.as_ptr(), s.as_mut_ptr()) != 0 {
            return None;
        }
        let s = s.assume_init();
        let text = |p: *const libc::c_char| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned();
        (text(s.f_mntonname.as_ptr()) == folder.to_string_lossy()).then(|| text(s.f_mntfromname.as_ptr()))
    }
}

async fn unmount(folder: &Path) {
    let _ = Command::new("/sbin/umount").arg("-f").arg(folder).stdin(Stdio::null()).stderr(Stdio::null()).status().await;
}

/// Take every phone out of Finder: with the service gone, its folders would only hang.
pub async fn unmount_all() {
    let Ok(folders) = std::fs::read_dir(mounts()) else { return };
    for folder in folders.flatten() {
        unmount(&folder.path()).await;
    }
}
