use super::*;
use std::{ffi::CStr, thread};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

/// `VQ_*` flags from `<sys/mount.h>`, which `libc` doesn't expose.
const VQ_MOUNT: u32 = 0x0008;
const VQ_UNMOUNT: u32 = 0x0010;
const VQ_UPDATE: u32 = 0x0100;

/// Network and automount filesystem types, whose files may be unreachable while mounted.
const NETWORK_FILESYSTEMS: &[&str] = &["afpfs", "autofs", "cifs", "ftp", "nfs", "smbfs", "webdav"];

pub(super) fn current_mounts(_roots: &[PathBuf]) -> MountSnapshot {
    let mut mounts = std::ptr::null_mut();
    let count = unsafe { libc::getmntinfo(&mut mounts, libc::MNT_NOWAIT) };
    if count <= 0 || mounts.is_null() {
        return MountSnapshot::default();
    }

    let mounts = unsafe { std::slice::from_raw_parts(mounts, count as usize) };
    let mut mountpoints = Vec::with_capacity(mounts.len());
    let mut network = Vec::new();
    for mount in mounts {
        let path = unsafe { CStr::from_ptr(mount.f_mntonname.as_ptr()) };
        let Ok(path) = path.to_str().map(PathBuf::from) else {
            continue;
        };
        let fstype = unsafe { CStr::from_ptr(mount.f_fstypename.as_ptr()) };
        if fstype
            .to_str()
            .is_ok_and(|fstype| NETWORK_FILESYSTEMS.contains(&fstype))
        {
            network.push(path.clone());
        }
        mountpoints.push(path);
    }
    MountSnapshot::new(mountpoints).with_network_mountpoints(network)
}

pub(super) fn start_monitor(_roots: Vec<PathBuf>, tx: UnboundedSender<()>) {
    let result = thread::Builder::new()
        .name("hummingbird-mount-monitor".to_string())
        .spawn(move || monitor_kqueue(tx));

    if let Err(error) = result {
        warn!("Could not start the macOS mount monitor: {error}");
    }
}

fn monitor_kqueue(tx: UnboundedSender<()>) {
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        warn!("Could not create the macOS mount monitor kqueue");
        return;
    }

    // EVFILT_FS reports mounts and unmounts anywhere, including over existing directories
    let registration = libc::kevent {
        ident: 0,
        filter: libc::EVFILT_FS,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: VQ_MOUNT | VQ_UNMOUNT | VQ_UPDATE,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    if unsafe {
        libc::kevent(
            queue,
            &registration,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    } != 0
    {
        warn!(
            "Could not register the macOS mount monitor filter: {}",
            std::io::Error::last_os_error()
        );
        unsafe {
            libc::close(queue);
        }
        return;
    }

    loop {
        let mut event = unsafe { std::mem::zeroed::<libc::kevent>() };
        let count =
            unsafe { libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) };
        if count > 0 {
            if tx.send(()).is_err() {
                break;
            }
        } else if count < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            warn!("macOS mount monitor stopped: {error}");
            break;
        }
    }

    unsafe {
        libc::close(queue);
    }
}
