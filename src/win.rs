//! Narrow wrappers over the process, window and shell-folder calls.

use crate::model::{self, Entry, Facts, Instance, Probe, Rules, Scan};
use crate::stop::{Target, Wait};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;
use windows_sys::Wdk::System::SystemInformation::NtQuerySystemInformation;
use windows_sys::Wdk::System::Threading::NtQueryInformationProcess;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
use windows_sys::Win32::Storage::Packaging::Appx::{
    GetPackageFamilyName, GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_Profile, SHGetKnownFolderPath,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{BOOL, GUID};

pub fn last_error() -> u32 {
    // SAFETY: reads this thread's error value.
    unsafe { GetLastError() }
}

/// UTF-16 with a terminating zero.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn local_app_data() -> io::Result<String> {
    known_folder(&FOLDERID_LocalAppData)
}

pub fn profile() -> io::Result<String> {
    known_folder(&FOLDERID_Profile)
}

fn known_folder(id: &GUID) -> io::Result<String> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: raw receives a string that is freed below whether or not the call worked.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut raw) };
    let mut text = String::new();
    if hr >= 0 {
        // SAFETY: on success raw is a zero-terminated string.
        let len = (0..).take_while(|i| unsafe { *raw.add(*i) } != 0).count();
        // SAFETY: len units were just read.
        text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, len) });
    }
    // SAFETY: allocated by the shell, or null.
    unsafe { CoTaskMemFree(raw.cast()) };
    if hr < 0 {
        return Err(io::Error::from_raw_os_error(hr));
    }
    Ok(text)
}

/// Matching rules for the tools installed for this user.
pub fn installed_rules() -> io::Result<Rules> {
    Ok(Rules::installed(&local_app_data()?, &profile()?))
}

/// Install folders of a package family, for this user.
pub fn package_folders(family: &str) -> Vec<String> {
    let family = wide(family);
    let (mut count, mut units) = (0, 0);
    // SAFETY: the first call only asks for sizes.
    unsafe {
        let none = std::ptr::null_mut();
        GetPackagesByPackageFamily(
            family.as_ptr(),
            &mut count,
            none,
            &mut units,
            std::ptr::null_mut(),
        );
    }
    let mut names = vec![std::ptr::null_mut(); count as usize];
    let mut text = vec![0u16; units as usize];
    // SAFETY: both buffers have the sizes Windows asked for.
    let code = unsafe {
        GetPackagesByPackageFamily(
            family.as_ptr(),
            &mut count,
            names.as_mut_ptr(),
            &mut units,
            text.as_mut_ptr(),
        )
    };
    if code != ERROR_SUCCESS {
        return Vec::new();
    }
    names.truncate(count as usize);
    let folder = |name: *mut u16| {
        let mut path = [0u16; 1024];
        let mut len = path.len() as u32;
        // SAFETY: name is a string in text, and len is the buffer's capacity with the zero.
        let code = unsafe { GetPackagePathByFullName(name, &mut len, path.as_mut_ptr()) };
        let len = (len as usize).saturating_sub(1);
        (code == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&path[..len]))
    };
    names.into_iter().filter_map(folder).collect()
}

/// A moment in the user's own clock format. The date is added when it is not today.
pub fn local_time(unix: i64, unix_now: i64) -> String {
    match local_parts(unix, unix_now) {
        None => "at an unknown time".into(),
        Some((clock, None)) => clock,
        Some((clock, Some([_, date]))) => format!("{date}, {clock}"),
    }
}

/// The clock time of a moment, and when it is not today also its weekday and its date.
pub fn local_parts(unix: i64, unix_now: i64) -> Option<(String, Option<[String; 2]>)> {
    let local = |unix: i64| -> Option<SYSTEMTIME> {
        let ticks = (unix as u64)
            .checked_add(11_644_473_600)?
            .checked_mul(10_000_000)?;
        let time = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let (mut utc, mut here) = (SYSTEMTIME::default(), SYSTEMTIME::default());
        // SAFETY: valid inputs and outputs. Null means the current time zone.
        let ok = unsafe {
            FileTimeToSystemTime(&time, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut here) != 0
        };
        ok.then_some(here)
    };
    let (at, now) = (local(unix)?, local(unix_now)?);
    let mut buffer = [0u16; 80];
    let (user, none) = (std::ptr::null(), std::ptr::null());
    let size = buffer.len() as i32;
    let read =
        |len: i32, buffer: &[u16]| String::from_utf16_lossy(&buffer[..(len.max(1) - 1) as usize]);
    // SAFETY: the sizes given are the buffer's.
    let len =
        unsafe { GetTimeFormatEx(user, TIME_NOSECONDS, &at, none, buffer.as_mut_ptr(), size) };
    let clock = read(len, &buffer);
    let day = |t: &SYSTEMTIME| (t.wYear, t.wMonth, t.wDay);
    if day(&at) == day(&now) {
        return Some((clock, None));
    }
    let days = ["ddd", "ddd, MMM d"].map(|picture| {
        let picture = wide(picture);
        // SAFETY: as above, with a zero-terminated picture.
        let len = unsafe {
            GetDateFormatEx(
                user,
                0,
                &at,
                picture.as_ptr(),
                buffer.as_mut_ptr(),
                size,
                none,
            )
        };
        read(len, &buffer)
    });
    Some((clock, Some(days)))
}

fn open(pid: u32, access: u32) -> Result<OwnedHandle, u32> {
    // SAFETY: plain call, and null is the documented failure value.
    let raw = unsafe { OpenProcess(access, 0, pid) };
    if raw.is_null() {
        return Err(last_error());
    }
    // SAFETY: raw is a fresh process handle that nothing else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

/// The account SID of a process as raw bytes.
fn user_sid(process: HANDLE) -> Result<Vec<u8>, u32> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: raw is only used after success.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw) } == 0 {
        return Err(last_error());
    }
    // SAFETY: a fresh token handle that nothing else owns.
    let token = unsafe { OwnedHandle::from_raw_handle(raw) };
    // TOKEN_USER plus the largest SID is 84 bytes, aligned for the pointer it holds.
    let mut buffer = [0u64; 16];
    let mut used = 0;
    // SAFETY: the size passed is the buffer's size.
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut used,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    // SAFETY: the buffer holds a TOKEN_USER whose SID points into the same buffer.
    unsafe {
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        let len = GetLengthSid(sid) as usize;
        Ok(std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec())
    }
}

fn session_of(pid: u32) -> Result<u32, u32> {
    let mut session = 0;
    // SAFETY: session is valid for the call.
    match unsafe { ProcessIdToSessionId(pid, &mut session) } {
        0 => Err(last_error()),
        _ => Ok(session),
    }
}

/// (creation time, whether it has exited)
fn times(process: HANDLE) -> Result<(u64, bool), u32> {
    let mut t = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut t;
    // SAFETY: four distinct valid outputs.
    if unsafe { GetProcessTimes(process, created, exited, kernel, user) } == 0 {
        return Err(last_error());
    }
    let full = |f: &FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    Ok((full(&t[0]), full(&t[1]) != 0))
}

fn image_path(process: HANDLE) -> Option<String> {
    let mut buffer = [0u16; 2048];
    let mut len = buffer.len() as u32;
    // SAFETY: len is the capacity, and becomes the length without the zero.
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buffer[..len as usize]);
    // A process started through an 8.3 path reports that form.
    Some(if path.contains('~') {
        long_path(&path).unwrap_or(path)
    } else {
        path
    })
}

fn long_path(path: &str) -> Option<String> {
    let mut buffer = [0u16; 2048];
    // SAFETY: the length passed is the buffer's length.
    let len = unsafe {
        GetLongPathNameW(
            wide(path).as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    } as usize;
    (1..buffer.len())
        .contains(&len)
        .then(|| String::from_utf16_lossy(&buffer[..len]))
}

fn package_family(process: HANDLE) -> Result<Option<String>, u32> {
    let mut buffer = [0u16; 256];
    let mut len = buffer.len() as u32;
    // SAFETY: len is the capacity, and becomes the length with the zero.
    match unsafe { GetPackageFamilyName(process, &mut len, buffer.as_mut_ptr()) } {
        ERROR_SUCCESS => Ok(Some(String::from_utf16_lossy(
            &buffer[..(len as usize).saturating_sub(1)],
        ))),
        APPMODEL_ERROR_NO_PACKAGE => Ok(None),
        code => Err(code),
    }
}

fn command_line(process: HANDLE) -> Option<String> {
    const PROCESS_COMMAND_LINE_INFORMATION: i32 = 60;
    let mut buffer = vec![0u64; 1024];
    for _ in 0..2 {
        let mut needed = 0;
        // SAFETY: the size passed is the buffer's size.
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                PROCESS_COMMAND_LINE_INFORMATION,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        if status >= 0 {
            // SAFETY: the buffer holds a UNICODE_STRING whose text is in the same buffer.
            return unsafe {
                let text = &*buffer.as_ptr().cast::<UNICODE_STRING>();
                let units = text.Length as usize / 2;
                if units == 0 {
                    return Some(String::new());
                }
                let slice = std::slice::from_raw_parts(text.Buffer, units);
                Some(String::from_utf16_lossy(slice))
            };
        }
        if status != STATUS_INFO_LENGTH_MISMATCH {
            return None;
        }
        buffer = vec![0u64; (needed as usize).div_ceil(8)];
    }
    None
}

/// Who we are, so other accounts and sessions can be left out.
#[derive(Clone)]
pub struct Me {
    sid: Vec<u8>,
    session: u32,
    /// What the last scan learned, by PID and start time. Actions never read this.
    known: RefCell<HashMap<(u32, u64), Probe>>,
}

impl Me {
    pub fn current() -> io::Result<Self> {
        let get = || -> Result<Self, u32> {
            Ok(Self {
                // SAFETY: the current-process pseudo handle needs no closing.
                sid: user_sid(unsafe { GetCurrentProcess() })?,
                session: session_of(std::process::id())?,
                known: RefCell::default(),
            })
        };
        get().map_err(|code| io::Error::from_raw_os_error(code as i32))
    }

    fn probe(&self, pid: u32) -> Probe {
        match open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(handle) => self.probe_handle(pid, handle.as_raw_handle()),
            Err(ERROR_INVALID_PARAMETER) => Probe::Gone,
            Err(_) => Probe::Unreadable,
        }
    }

    fn probe_handle(&self, pid: u32, process: HANDLE) -> Probe {
        let read = || -> Option<Probe> {
            let (created, exited) = times(process).ok()?;
            if exited {
                return Some(Probe::Gone);
            }
            if session_of(pid).ok()? != self.session || user_sid(process).ok()? != self.sid {
                return Some(Probe::Foreign);
            }
            Some(Probe::Live(Facts {
                created,
                path: image_path(process)?,
                family: package_family(process).ok()?,
                typed_helper: command_line(process).map(|c| model::is_typed_helper(&c)),
            }))
        };
        read().unwrap_or_else(|| match times(process) {
            // It exited part way through the reads.
            Ok((_, true)) => Probe::Gone,
            _ => Probe::Unreadable,
        })
    }

    pub fn scan(&self, rules: &Rules) -> Scan {
        let (entries, complete) = light_snapshot().map_or_else(snapshot, |list| (list, true));
        let known = self.known.take();
        let mut seen = HashMap::new();
        let scan = model::classify(
            &entries,
            complete,
            rules,
            &mut |pid| match self.probe_known(pid, &known, &mut seen) {
                // Our own quota helper on its way out is not an unknown app.
                Probe::Unreadable if is_ours(&entries, pid) => Probe::Gone,
                probe => probe,
            },
            &mut |pid| top_windows().iter().any(|w| w.1 == pid),
        );
        // Only what this scan met is kept, so entries for exited processes drop out.
        self.known.replace(seen);
        scan
    }

    fn probe_known(
        &self,
        pid: u32,
        known: &HashMap<(u32, u64), Probe>,
        seen: &mut HashMap<(u32, u64), Probe>,
    ) -> Probe {
        let handle = match open(pid, PROCESS_QUERY_LIMITED_INFORMATION) {
            Ok(handle) => handle,
            Err(ERROR_INVALID_PARAMETER) => return Probe::Gone,
            Err(_) => return Probe::Unreadable,
        };
        let process = handle.as_raw_handle();
        let key = match times(process) {
            Ok((_, true)) => return Probe::Gone,
            Ok((created, false)) => (pid, created),
            Err(_) => return Probe::Unreadable,
        };
        if let Some(probe) = seen.get(&key).or_else(|| known.get(&key)) {
            let probe = probe.clone();
            seen.insert(key, probe.clone());
            return probe;
        }
        let probe = self.probe_handle(pid, process);
        let settled = match &probe {
            Probe::Live(facts) => facts.typed_helper.is_some(),
            Probe::Foreign => true,
            Probe::Gone | Probe::Unreadable => false,
        };
        if settled {
            seen.insert(key, probe.clone());
        }
        probe
    }

    /// Is this still the very process that was recorded?
    pub fn still(&self, rules: &Rules, instance: &Instance) -> bool {
        matches!(self.probe(instance.pid), Probe::Live(f)
            if f.created == instance.created && rules.identify(&f) == Some(instance.kind))
    }

    pub fn stop(
        &self,
        rules: &Rules,
        targets: &[Instance],
        limit: Duration,
    ) -> Vec<model::Outcome> {
        crate::stop::stop(rules, targets, limit, |pid| {
            let access =
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
            open(pid, access).map(|handle| Victim {
                me: self,
                pid,
                handle,
            })
        })
    }
}

fn is_ours(entries: &[Entry], pid: u32) -> bool {
    let own = std::process::id();
    entries.iter().any(|e| e.pid == pid && e.ppid == own)
}

struct Victim<'a> {
    me: &'a Me,
    pid: u32,
    handle: OwnedHandle,
}

impl Target for Victim<'_> {
    fn probe(&self) -> Probe {
        self.me.probe_handle(self.pid, self.handle.as_raw_handle())
    }

    fn terminate(&self) -> Result<(), u32> {
        // SAFETY: the handle is open with terminate rights.
        match unsafe { TerminateProcess(self.handle.as_raw_handle(), 1) } {
            0 => Err(last_error()),
            _ => Ok(()),
        }
    }

    fn wait(&self, limit: Duration) -> Wait {
        // SAFETY: the handle is open with synchronize rights.
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), limit.as_millis() as u32) }
        {
            WAIT_OBJECT_0 => Wait::Exited,
            WAIT_TIMEOUT => Wait::TimedOut,
            _ => Wait::Failed(last_error()),
        }
    }
}

/// Process names and parents without the thread data that makes Tool Help cost a hundred times
/// more. None on Windows versions that lack it.
pub fn light_snapshot() -> Option<Vec<Entry>> {
    const SYSTEM_BASIC_PROCESS_INFORMATION: i32 = 252;
    #[repr(C)]
    struct Item {
        next: u32,
        pid: usize,
        ppid: usize,
        sequence: u64,
        name: UNICODE_STRING,
    }
    let mut buffer = vec![0u64; 8192];
    for _ in 0..4 {
        let size = buffer.len() * 8;
        let mut needed = 0;
        // SAFETY: the size passed is the buffer's size.
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_BASIC_PROCESS_INFORMATION,
                buffer.as_mut_ptr().cast(),
                size as u32,
                &mut needed,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            // Room for processes that start before the next try.
            buffer = vec![0u64; (needed as usize).div_ceil(8) + 1024];
            continue;
        }
        if status < 0 {
            return None;
        }
        let start = buffer.as_ptr() as usize;
        let mut entries = Vec::with_capacity(512);
        let mut offset = 0;
        while offset + size_of::<Item>() <= size {
            // SAFETY: the item lies inside the buffer, whose layout Windows just filled in.
            let item = unsafe { &*((start + offset) as *const Item) };
            let name = if item.name.Buffer.is_null() {
                String::new()
            } else {
                // SAFETY: the name is in the same buffer.
                let units = unsafe {
                    std::slice::from_raw_parts(item.name.Buffer, item.name.Length as usize / 2)
                };
                String::from_utf16_lossy(units)
            };
            entries.push(Entry {
                pid: item.pid as u32,
                ppid: item.ppid as u32,
                name,
            });
            if item.next == 0 {
                return Some(entries);
            }
            offset += item.next as usize;
        }
        return None;
    }
    None
}

/// The process list, and whether it was read to the end.
pub fn snapshot() -> (Vec<Entry>, bool) {
    // SAFETY: plain call, and INVALID_HANDLE_VALUE is the documented failure value.
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return (Vec::new(), false);
    }
    // SAFETY: a valid snapshot handle that nothing else owns.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entries = Vec::with_capacity(512);
    let mut item = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: dwSize is set and item is valid for both calls.
    let mut more = unsafe { Process32FirstW(handle.as_raw_handle(), &mut item) };
    while more != 0 {
        let name = &item.szExeFile;
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        entries.push(Entry {
            pid: item.th32ProcessID,
            ppid: item.th32ParentProcessID,
            name: String::from_utf16_lossy(&name[..len]),
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(handle.as_raw_handle(), &mut item) };
    }
    (entries, last_error() == ERROR_NO_MORE_FILES)
}

/// Every top-level window with its process, front to back.
fn top_windows() -> Vec<(HWND, u32)> {
    unsafe extern "system" fn each(hwnd: HWND, list: LPARAM) -> BOOL {
        // SAFETY: list is the Vec passed below, alive for the whole enumeration.
        let list = unsafe { &mut *(list as *mut Vec<(HWND, u32)>) };
        list.push((hwnd, window_pid(hwnd)));
        1
    }
    let mut list: Vec<(HWND, u32)> = Vec::new();
    // SAFETY: the callback only uses list during this call.
    unsafe { EnumWindows(Some(each), &raw mut list as LPARAM) };
    list
}

pub(crate) fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: a stale hwnd leaves pid at zero.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid
}

/// The front-most normal app window belonging to one of these processes.
pub fn app_window(owners: &[Instance]) -> Option<(HWND, Instance)> {
    top_windows().into_iter().find_map(|(hwnd, pid)| {
        let owner = owners.iter().find(|i| i.pid == pid)?;
        eligible(hwnd).then_some((hwnd, *owner))
    })
}

fn eligible(hwnd: HWND) -> bool {
    const CLOAKED_BY_SHELL: u32 = 2; // on another virtual desktop, still a real window
    let mut cloaked = 0u32;
    // SAFETY: queries on a window that may already be gone, with sized outputs.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast::<c_void>(),
            4,
        );
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        IsWindowVisible(hwnd) != 0
            && GetWindow(hwnd, GW_OWNER).is_null()
            && (style & WS_EX_TOOLWINDOW == 0 || style & WS_EX_APPWINDOW != 0)
            && style & WS_EX_NOACTIVATE == 0
            && GetWindowTextLengthW(hwnd) > 0
            && cloaked & !CLOAKED_BY_SHELL == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_process_lists_agree() {
        let Some(light) = light_snapshot() else {
            return; // an older Windows, where Tool Help is used
        };
        let (full, complete) = snapshot();
        assert!(complete);
        let me = std::process::id();
        assert!(
            light
                .iter()
                .any(|e| e.pid == me && e.name.ends_with(".exe"))
        );
        // Processes come and go between the two reads, so compare the ones in both.
        let shared = light
            .iter()
            .filter_map(|l| full.iter().find(|f| f.pid == l.pid).map(|f| (l, f)));
        let mut seen = 0;
        for (l, f) in shared.filter(|(l, _)| l.pid != 0) {
            assert_eq!((l.ppid, &l.name), (f.ppid, &f.name));
            seen += 1;
        }
        assert!(seen > full.len() / 2, "{seen} of {}", full.len());
    }
}
