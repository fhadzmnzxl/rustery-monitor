//! Runs one vendor client for one answer: no console, bounded, and unable to start anything else.

use crate::win::wide;
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write, pipe};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;

const MAX_OUTPUT: u64 = 1 << 20;
/// How long a client that has answered may take to close by itself.
const GRACE: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub enum Trouble {
    Start(io::Error),
    Timeout,
    /// It ended, or said too much, before the answer was complete.
    Ended,
}

/// Start the program, write the input, and collect output lines until enough says so.
/// The whole exchange ends within the limit, and the program does not outlive this call.
pub fn ask(
    exe: &str,
    args: &[&str],
    input: &str,
    limit: Duration,
    mut enough: impl FnMut(&str) -> bool,
) -> Result<Vec<String>, Trouble> {
    let deadline = Instant::now() + limit;
    let left = || deadline.saturating_duration_since(Instant::now());
    // Closing the job ends the process in it. That also covers Rustery itself ending.
    let job = make_job().map_err(Trouble::Start)?;
    let (process, mut to_helper, from_helper) = start(exe, args, &job).map_err(Trouble::Start)?;
    let (sender, lines) = channel();
    let reader = std::thread::Builder::new().spawn(move || {
        let output = BufReader::new(from_helper.take(MAX_OUTPUT));
        for line in output.lines().map_while(Result::ok) {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    reader.map_err(Trouble::Start)?;
    // Requests are far smaller than the pipe's buffer, so this cannot block.
    let sent = to_helper.write_all(input.as_bytes());
    let mut to_helper = sent.is_ok().then_some(to_helper);
    if input.is_empty() {
        to_helper = None;
    }
    let mut kept = Vec::new();
    let result = loop {
        match lines.recv_timeout(left()) {
            Ok(line) => {
                let done = enough(&line);
                kept.push(line);
                if done {
                    break Ok(kept);
                }
            }
            Err(RecvTimeoutError::Timeout) => break Err(Trouble::Timeout),
            Err(RecvTimeoutError::Disconnected) => break Err(Trouble::Ended),
        }
    };
    // End of input tells the client to finish and close its own files first.
    drop(to_helper);
    if result.is_ok() {
        let wait = left().min(GRACE).as_millis() as u32;
        // SAFETY: the handle is open with synchronize rights.
        unsafe { WaitForSingleObject(process.as_raw_handle(), wait) };
    }
    drop(job);
    result
}

fn make_job() -> io::Result<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    // One process only: agy would otherwise start every MCP server the user has, and Codex git.
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    // SAFETY: the job handle is fresh, not inheritable, and owned here. The struct is sized.
    unsafe {
        let raw = CreateJobObjectW(null(), null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(raw);
        let ok = SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        );
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }
}

/// The process starts inside the job and inherits its three standard handles only.
fn start(
    exe: &str,
    args: &[&str],
    job: &OwnedHandle,
) -> io::Result<(OwnedHandle, io::PipeWriter, io::PipeReader)> {
    let (child_in, to_child) = pipe()?;
    let (from_child, child_out) = pipe()?;
    let nothing = OpenOptions::new().write(true).open("NUL")?;
    let mut handles = [
        child_in.as_raw_handle(),
        child_out.as_raw_handle(),
        nothing.as_raw_handle(),
    ];
    let mut jobs = [job.as_raw_handle()];
    // Arguments are fixed strings without quotes, and a path cannot contain one.
    let quoted = [exe].into_iter().chain(args.iter().copied());
    let line: Vec<String> = quoted
        .map(|a| match a.is_empty() || a.contains(' ') {
            true => format!("\"{a}\""),
            false => a.into(),
        })
        .collect();
    let mut line = wide(&line.join(" "));
    // A folder only administrators can write to, so no project settings are picked up.
    let folder = wide(&std::env::var("SystemRoot").unwrap_or("C:\\Windows".into()));

    // SAFETY: every pointer outlives the call that uses it, and the attribute list is sized by
    // Windows, held in aligned memory and deleted before it is freed.
    unsafe {
        for handle in handles {
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let mut size = 0;
        InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size);
        let mut list = vec![0usize; size.div_ceil(size_of::<usize>())];
        let attributes: LPPROC_THREAD_ATTRIBUTE_LIST = list.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(attributes, 2, 0, &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let set = |what: u32, value: &mut [HANDLE]| {
            UpdateProcThreadAttribute(
                attributes,
                0,
                what as usize,
                value.as_ptr().cast(),
                size_of_val(value),
                null_mut(),
                null(),
            ) != 0
        };
        let mut made = PROCESS_INFORMATION::default();
        let ready = set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &mut handles)
            && set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &mut jobs);
        let ok = ready && {
            let mut info = STARTUPINFOEXW {
                lpAttributeList: attributes,
                ..Default::default()
            };
            info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            info.StartupInfo.hStdInput = handles[0];
            info.StartupInfo.hStdOutput = handles[1];
            info.StartupInfo.hStdError = handles[2];
            CreateProcessW(
                wide(exe).as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                // No console at all, because its host would be a second process.
                DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                folder.as_ptr(),
                (&raw const info).cast(),
                &mut made,
            ) != 0
        };
        let error = io::Error::last_os_error();
        DeleteProcThreadAttributeList(attributes);
        if !ok {
            return Err(error);
        }
        CloseHandle(made.hThread);
        Ok((
            OwnedHandle::from_raw_handle(made.hProcess),
            to_child,
            from_child,
        ))
    }
}
