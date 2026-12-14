//! Nearest parent first. An incomplete snapshot must never invent a match.
pub fn parents(mut pid: u32) -> Vec<u32> {
    #[cfg(windows)]
    let table = snapshot();
    let mut chain = Vec::new();
    while chain.len() < 32 {
        #[cfg(windows)]
        let parent = table.get(&pid).copied();
        #[cfg(unix)]
        let parent = parent_of(pid);
        let Some(next) = parent else {
            break;
        };
        if next <= 1 || next == pid || chain.contains(&next) {
            break;
        }
        chain.push(next);
        pid = next;
    }
    chain
}
#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}
#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    Some(process_info(pid)?.pbi_ppid)
}
#[cfg(target_os = "macos")]
fn process_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of_val(&info) as i32;
    // SAFETY: proc_pidinfo writes the requested record. Read only on a complete result.
    unsafe {
        if libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        ) == size
        {
            Some(info.assume_init())
        } else {
            None
        }
    }
}
#[cfg(windows)]
fn snapshot() -> std::collections::HashMap<u32, u32> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::*,
    };
    let mut table = std::collections::HashMap::new();
    // SAFETY: own the snapshot until CloseHandle, initialize dwSize before enumeration.
    unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle != INVALID_HANDLE_VALUE {
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..std::mem::zeroed()
            };
            let mut more = Process32FirstW(handle, &mut entry);
            while more != 0 {
                table.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                more = Process32NextW(handle, &mut entry);
            }
            CloseHandle(handle);
        }
    }
    table
}

// The relay records these values before sending its launch frame. A PID alone
// can outlive the process it identified, especially in a Windows parent chain.
#[cfg(target_os = "linux")]
pub(crate) fn start(pid: u32) -> Option<u64> {
    let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit(|b| *b == b')').next()?;
    let mut fields = std::str::from_utf8(fields).ok()?.split_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        return None;
    }
    // After state (field 3), starttime (field 22) is at index 18.
    fields.nth(18)?.parse().ok()
}

#[cfg(target_os = "macos")]
pub(crate) fn start(pid: u32) -> Option<u64> {
    let info = process_info(pid)?;
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

#[cfg(windows)]
pub(crate) fn start(pid: u32) -> Option<u64> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME, STILL_ACTIVE},
        System::Threading::{
            GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    };
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let mut status = 0;
    // SAFETY: each output points at a live local. Close our handle on all paths.
    let live = unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) != 0
            && GetExitCodeProcess(handle, &mut status) != 0
            && status == STILL_ACTIVE as u32;
        CloseHandle(handle);
        ok
    };
    live.then_some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}
