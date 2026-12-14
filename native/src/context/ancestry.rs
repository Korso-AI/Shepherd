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
            Some(info.assume_init().pbi_ppid)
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
