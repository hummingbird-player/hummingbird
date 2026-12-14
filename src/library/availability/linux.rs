use super::*;
use std::{fs, fs::File, os::fd::AsRawFd, thread};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

const MOUNTINFO: &str = "/proc/self/mountinfo";

/// Network and automount filesystem types, whose files may be unreachable while mounted.
const NETWORK_FILESYSTEMS: &[&str] = &[
    "9p",
    "afs",
    "autofs",
    "ceph",
    "cifs",
    "davfs",
    "fuse.gvfsd-fuse",
    "fuse.rclone",
    "fuse.s3fs",
    "fuse.sshfs",
    "glusterfs",
    "ncpfs",
    "nfs",
    "nfs4",
    "smb3",
    "smbfs",
];

pub(super) fn current_mounts(_roots: &[PathBuf]) -> MountSnapshot {
    let entries = fs::read_to_string(MOUNTINFO)
        .unwrap_or_default()
        .lines()
        .filter_map(parse_mountinfo_line)
        .collect::<Vec<_>>();

    let network = entries
        .iter()
        .filter(|(_, fstype)| NETWORK_FILESYSTEMS.contains(&fstype.as_str()))
        .map(|(mountpoint, _)| mountpoint.clone())
        .collect::<Vec<_>>();
    MountSnapshot::new(entries.into_iter().map(|(mountpoint, _)| mountpoint))
        .with_network_mountpoints(network)
}

pub(super) fn start_monitor(_roots: Vec<PathBuf>, tx: UnboundedSender<()>) {
    let result = thread::Builder::new()
        .name("hummingbird-mount-monitor".to_string())
        .spawn({
            let tx = tx.clone();
            move || monitor_mountinfo(tx)
        });

    if let Err(error) = result {
        warn!("Could not start the Linux mount monitor: {error}");
    }
}

/// The mountpoint and filesystem type of a mountinfo line.
fn parse_mountinfo_line(line: &str) -> Option<(PathBuf, String)> {
    // fields: mount ID, parent ID, major:minor, root, mountpoint, options, optional fields,
    // `-`, filesystem type, ...
    let fields = line.split_whitespace().collect::<Vec<_>>();
    let mountpoint = PathBuf::from(unescape(fields.get(4)?));
    let fstype = fields
        .iter()
        .skip(5)
        .skip_while(|field| **field != "-")
        .nth(1)
        .map(|fstype| unescape(fstype))
        .unwrap_or_default();
    Some((mountpoint, fstype))
}

fn unescape(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            result.push(character);
            continue;
        }

        let escaped = chars.by_ref().take(3).collect::<String>();
        match escaped.as_str() {
            "040" => result.push(' '),
            "011" => result.push('\t'),
            "012" => result.push('\n'),
            "134" => result.push('\\'),
            _ => {
                result.push('\\');
                result.push_str(&escaped);
            }
        }
    }
    result
}

fn monitor_mountinfo(tx: UnboundedSender<()>) {
    let Ok(file) = File::open(MOUNTINFO) else {
        warn!("Could not open {MOUNTINFO}, storage changes will not be observed");
        return;
    };

    let fd = file.as_raw_fd();
    // watch mountinfo for VFS changes; this also covers NFS/CIFS mounts
    let epoll_fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epoll_fd < 0 {
        warn!("Could not create a mount monitor epoll fd");
        return;
    }

    let mut event = libc::epoll_event {
        events: (libc::EPOLLIN | libc::EPOLLET) as u32,
        u64: fd as u64,
    };
    let add_result = unsafe {
        libc::epoll_ctl(
            epoll_fd,
            libc::EPOLL_CTL_ADD,
            fd,
            &mut event as *mut libc::epoll_event,
        )
    };
    if add_result < 0 {
        warn!("Could not register {MOUNTINFO} with epoll");
        unsafe {
            libc::close(epoll_fd);
        }
        return;
    }

    // discard the initial readiness notification
    let mut events = [libc::epoll_event { events: 0, u64: 0 }];
    unsafe {
        libc::epoll_wait(epoll_fd, events.as_mut_ptr(), 1, 0);
    }

    loop {
        let count = unsafe { libc::epoll_wait(epoll_fd, events.as_mut_ptr(), 1, -1) };
        if count < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if tx.send(()).is_err() {
            break;
        }
    }

    unsafe {
        libc::close(epoll_fd);
    }
    debug!("Linux mount monitor stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mountpoint_and_filesystem_type() {
        let line = "36 35 98:0 /mnt1 /mnt/my\\040music rw,noatime master:1 - cifs //nas/music rw";
        assert_eq!(
            parse_mountinfo_line(line),
            Some((PathBuf::from("/mnt/my music"), "cifs".to_string()))
        );
        let line = "22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw";
        assert_eq!(
            parse_mountinfo_line(line),
            Some((PathBuf::from("/"), "ext4".to_string()))
        );
    }
}
