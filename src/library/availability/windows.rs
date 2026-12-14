use super::*;
use std::{ffi::c_void, mem::size_of, os::windows::ffi::OsStringExt, thread};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use windows::{
    Win32::{
        Foundation::{GetLastError, HANDLE, HINSTANCE, LPARAM, LRESULT, TRUE, WPARAM},
        Storage::FileSystem::{
            FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDriveTypeW, GetLogicalDrives,
            GetVolumePathNamesForVolumeNameW,
        },
        System::{
            Com::{COINIT_MULTITHREADED, CoInitializeEx},
            Ioctl::GUID_DEVINTERFACE_VOLUME,
            LibraryLoader::GetModuleHandleW,
            WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOTE},
        },
        UI::Shell::{
            FOLDERID_Desktop, ILFree, SHCNE_DRIVEADD, SHCNE_DRIVEREMOVED, SHCNE_MEDIAINSERTED,
            SHCNE_MEDIAREMOVED, SHCNRF_NewDelivery, SHCNRF_ShellLevel, SHChangeNotifyDeregister,
            SHChangeNotifyEntry, SHChangeNotifyRegister, SHGetKnownFolderIDList,
        },
        UI::WindowsAndMessaging::{
            CREATESTRUCTW, CreateWindowExW, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE,
            DBT_DEVNODES_CHANGED, DBT_DEVTYP_DEVICEINTERFACE, DEV_BROADCAST_DEVICEINTERFACE_W,
            DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
            GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, RegisterClassW,
            RegisterDeviceNotificationW, SetWindowLongPtrW, TranslateMessage, WINDOW_EX_STYLE,
            WINDOW_STYLE, WM_DESTROY, WM_DEVICECHANGE, WM_NCCREATE, WM_USER, WNDCLASSW,
        },
    },
    core::{HRESULT, PCWSTR, w},
};

const WINDOW_CLASS: windows::core::PCWSTR = w!("HummingbirdMountMonitor");
const SHELL_CHANGE_MESSAGE: u32 = WM_USER + 1;
const ERROR_MORE_DATA: HRESULT = windows::Win32::Foundation::ERROR_MORE_DATA.to_hresult();

pub(super) fn current_mounts(roots: &[PathBuf]) -> MountSnapshot {
    // only local volumes are tracked - network shares are always available (see
    // `is_network_path`)
    let (letters, network) = drive_letters();
    let mut mountpoints = volume_mountpoints();
    mountpoints.extend(letters);

    let mounts = MountSnapshot::new(mountpoints).with_network_mountpoints(network);
    // a root is present when its volume is mounted, so the root itself is never accessed
    let present_roots = roots
        .iter()
        .filter(|root| {
            deepest_mount_for(root, &mounts, true)
                .as_deref()
                .is_some_and(is_root_mount)
        })
        .cloned()
        .collect::<Vec<_>>();
    mounts.with_present_roots(present_roots)
}

fn volume_mountpoints() -> Vec<PathBuf> {
    let mut mountpoints = Vec::new();
    // fits a volume GUID path (`\\?\Volume{GUID}\`) and its null terminator
    let mut volume_name = [0u16; 50];
    let handle = match unsafe { FindFirstVolumeW(&mut volume_name[..]) } {
        Ok(handle) => handle,
        Err(error) => {
            debug!("Could not enumerate Windows volumes: {error}");
            return mountpoints;
        }
    };
    loop {
        mountpoints.extend(volume_path_names(&volume_name));
        if unsafe { FindNextVolumeW(handle, &mut volume_name[..]) }.is_err() {
            break;
        }
    }
    let _ = unsafe { FindVolumeClose(handle) };
    mountpoints
}

fn volume_path_names(volume_name: &[u16]) -> Vec<PathBuf> {
    let volume_name = PCWSTR::from_raw(volume_name.as_ptr());
    let mut buffer = vec![0u16; 260];
    let mut required = 0u32;
    // resize to the reported size when the buffer is too small - a few attempts, since the
    // list can grow between calls
    let mut succeeded = false;
    for _ in 0..10 {
        match unsafe {
            GetVolumePathNamesForVolumeNameW(
                volume_name,
                Some(buffer.as_mut_slice()),
                &mut required,
            )
        } {
            Ok(()) => {
                succeeded = true;
                break;
            }
            Err(error) if error.code() == ERROR_MORE_DATA && required > 0 => {
                buffer = vec![0u16; required as usize];
            }
            Err(error) => {
                debug!("Could not read volume mountpoints: {error}");
                return Vec::new();
            }
        }
    }
    if !succeeded {
        return Vec::new();
    }

    // null-separated mountpoints, ending with an empty string
    let mut mountpoints = Vec::new();
    let mut rest = &buffer[..];
    while !rest.is_empty() && rest[0] != 0 {
        let end = rest
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(rest.len());
        if end > 0 {
            mountpoints.push(PathBuf::from(std::ffi::OsString::from_wide(&rest[..end])));
        }
        if end >= rest.len() {
            break;
        }
        rest = &rest[end + 1..];
    }
    mountpoints
}

/// Fixed and mapped network drive letters. Fixed letters include SUBST drives, which volume
/// enumeration misses. `GetDriveTypeW` doesn't contact the server, so it's safe to call on a
/// disconnected mapped drive.
fn drive_letters() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let drives = unsafe { GetLogicalDrives() };
    let mut fixed = Vec::new();
    let mut remote = Vec::new();
    for index in 0..26 {
        if drives & (1 << index) == 0 {
            continue;
        }
        let mountpoint = drive_mountpoint(index);
        let wide: Vec<u16> = mountpoint
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        match unsafe { GetDriveTypeW(PCWSTR::from_raw(wide.as_ptr())) } {
            DRIVE_FIXED => fixed.push(mountpoint),
            DRIVE_REMOTE => remote.push(mountpoint),
            _ => {}
        }
    }
    (fixed, remote)
}

pub(super) fn start_monitor(_roots: Vec<PathBuf>, tx: UnboundedSender<()>) {
    // shell notifications need a message pump, so one thread receives both PnP and shell events
    let result = thread::Builder::new()
        .name("hummingbird-mount-monitor".to_string())
        .spawn(move || monitor_device_changes(tx));
    if let Err(error) = result {
        warn!("Could not start the Windows mount monitor: {error}");
    }
}

fn monitor_device_changes(tx: UnboundedSender<()>) {
    // the shell notification APIs need COM
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

    let Ok(module) = (unsafe { GetModuleHandleW(None) }) else {
        warn!("Could not get the Windows module handle for mount monitoring");
        return;
    };

    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE(module.0),
        lpszClassName: WINDOW_CLASS,
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        // another monitor may have registered the class; creation reports actual failures
        debug!("Windows mount monitor window class was already registered");
    }

    let window = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            WINDOW_CLASS,
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(HINSTANCE(module.0)),
            Some(&tx as *const UnboundedSender<()> as *const c_void),
        )
    } {
        Ok(window) => window,
        Err(error) => {
            warn!("Could not create the Windows mount monitor window: {error}");
            return;
        }
    };

    let mut filter = DEV_BROADCAST_DEVICEINTERFACE_W {
        dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
        dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
        dbcc_reserved: 0,
        dbcc_classguid: GUID_DEVINTERFACE_VOLUME,
        dbcc_name: [0],
    };
    let notification = unsafe {
        RegisterDeviceNotificationW(
            HANDLE(window.0),
            &mut filter as *mut _ as *const c_void,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    };
    if let Err(ref error) = notification {
        warn!("Could not register for Windows volume notifications: {error}");
    }

    // media events cover card readers and optical drives, where the drive stays but the volume
    // comes and goes
    let shell_events =
        (SHCNE_DRIVEADD | SHCNE_DRIVEREMOVED | SHCNE_MEDIAINSERTED | SHCNE_MEDIAREMOVED).0 as i32;
    // registration fails without an entry - drive events aren't tied to a folder, so watch
    // the whole namespace from the desktop down
    let desktop_pidl = unsafe { SHGetKnownFolderIDList(&FOLDERID_Desktop, 0, None) }.ok();
    let shell_notification = desktop_pidl.map_or(0, |pidl| {
        let entry = SHChangeNotifyEntry {
            pidl,
            fRecursive: TRUE,
        };
        unsafe {
            SHChangeNotifyRegister(
                window,
                SHCNRF_ShellLevel | SHCNRF_NewDelivery,
                shell_events,
                SHELL_CHANGE_MESSAGE,
                1,
                &entry,
            )
        }
    });
    if shell_notification == 0 {
        warn!(
            "Could not register for Windows shell storage notifications: {:?}",
            unsafe { GetLastError() }
        );
    }
    if notification.is_err() && shell_notification == 0 {
        let _ = unsafe { DestroyWindow(window) };
        if let Some(pidl) = desktop_pidl {
            unsafe { ILFree(Some(pidl)) };
        }
        return;
    }

    let mut message = MSG::default();
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.as_bool() {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }

    if let Ok(notification) = notification {
        let _ = unsafe {
            windows::Win32::UI::WindowsAndMessaging::UnregisterDeviceNotification(notification)
        };
    }
    if shell_notification != 0 {
        unsafe {
            let _ = SHChangeNotifyDeregister(shell_notification);
        }
    }
    if let Some(pidl) = desktop_pidl {
        unsafe { ILFree(Some(pidl)) };
    }
    let _ = unsafe { DestroyWindow(window) };
}

unsafe extern "system" fn window_proc(
    window: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
    } else if (message == WM_DEVICECHANGE
        && matches!(
            wparam.0 as u32,
            DBT_DEVICEARRIVAL | DBT_DEVICEREMOVECOMPLETE | DBT_DEVNODES_CHANGED
        ))
        || message == SHELL_CHANGE_MESSAGE
    {
        let sender =
            unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) as *const UnboundedSender<()> };
        if sender.is_null() || unsafe { (*sender).send(()).is_err() } {
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
            }
        }
    } else if message == WM_DESTROY {
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
        }
        return LRESULT(0);
    }

    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn drive_mountpoint(index: usize) -> PathBuf {
    PathBuf::from(format!("{}:\\", (b'A' + index as u8) as char))
}
