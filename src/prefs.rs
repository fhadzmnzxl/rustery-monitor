//! Per-user settings and the Start with Windows entry. Both live in HKCU.

use crate::win::wide;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::*;

const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APPROVED: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";

fn read(key: &str, name: &str, kinds: u32) -> Result<Vec<u8>, u32> {
    read_in(HKEY_CURRENT_USER, key, name, kinds)
}

fn read_in(root: HKEY, key: &str, name: &str, kinds: u32) -> Result<Vec<u8>, u32> {
    let mut data = vec![0u8; 4096];
    let mut len = data.len() as u32;
    // SAFETY: len is the capacity in bytes, and becomes the length in bytes.
    let code = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            kinds,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if code != ERROR_SUCCESS {
        return Err(code);
    }
    data.truncate(len as usize);
    Ok(data)
}

fn write(key: &str, name: &str, kind: u32, data: &[u8]) -> Result<(), u32> {
    // SAFETY: data is valid for the length given.
    let code = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            kind,
            data.as_ptr().cast(),
            data.len() as u32,
        )
    };
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(code)
    }
}

/// Whether apps should be dark. Windows treats a missing value as light.
pub fn dark_apps() -> bool {
    let key = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize";
    read(key, "AppsUseLightTheme", RRF_RT_REG_DWORD).is_ok_and(|v| v == [0; 4])
}

/// Is there a Claude Code policy in the registry? An unreadable one counts.
pub fn claude_policy() -> bool {
    let key = "SOFTWARE\\Policies\\ClaudeCode";
    [HKEY_LOCAL_MACHINE, HKEY_CURRENT_USER].iter().any(|root| {
        let found = read_in(*root, key, "Settings", RRF_RT_ANY | RRF_NOEXPAND);
        found != Err(ERROR_FILE_NOT_FOUND)
    })
}

/// Settings for one app id, so the fixture panel never touches the real ones.
pub struct Prefs {
    key: String,
    app: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Startup {
    Off,
    On,
    /// The entry points at some other path.
    Stale,
    /// Turned off in Task Manager or Windows Settings.
    Blocked,
    Error(u32),
}

impl Prefs {
    pub fn new(app: &str) -> Self {
        Self {
            key: format!("Software\\{app}"),
            app: app.into(),
        }
    }

    pub fn get(&self, name: &str) -> Option<i32> {
        let data = read(&self.key, name, RRF_RT_REG_DWORD).ok()?;
        Some(i32::from_le_bytes(data.try_into().ok()?))
    }

    pub fn set(&self, name: &str, value: i32) -> Result<(), u32> {
        write(&self.key, name, REG_DWORD, &value.to_le_bytes())
    }

    fn command() -> Result<String, u32> {
        let path = std::env::current_exe().map_err(|e| e.raw_os_error().unwrap_or(0) as u32)?;
        Ok(format!("\"{}\"", path.display()))
    }

    pub fn startup(&self) -> Startup {
        let data = match read(
            RUN,
            &self.app,
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
        ) {
            Ok(data) => data,
            Err(ERROR_FILE_NOT_FOUND) => return Startup::Off,
            Err(code) => return Startup::Error(code),
        };
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| u16::from_le_bytes(*b))
            .take_while(|u| *u != 0)
            .collect();
        match Self::command() {
            Err(code) => Startup::Error(code),
            Ok(own) if own.to_lowercase() != String::from_utf16_lossy(&units).to_lowercase() => {
                Startup::Stale
            }
            // Windows records a startup app it has turned off with an odd first byte.
            Ok(_) => match read(APPROVED, &self.app, RRF_RT_REG_BINARY) {
                Ok(flag) if flag.first().is_some_and(|b| b & 1 == 1) => Startup::Blocked,
                _ => Startup::On,
            },
        }
    }

    pub fn set_startup(&self, on: bool) -> Result<(), u32> {
        if on {
            let data: Vec<u8> = wide(&Self::command()?)
                .iter()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            return write(RUN, &self.app, REG_SZ, &data);
        }
        // SAFETY: plain call on our own value.
        let code = unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(RUN).as_ptr(),
                wide(&self.app).as_ptr(),
            )
        };
        match code {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
            code => Err(code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_entry_round_trip() {
        let app = format!("RusteryMonitorTest{}", std::process::id());
        let prefs = Prefs::new(&app);
        assert_eq!(prefs.startup(), Startup::Off);
        prefs.set_startup(true).unwrap();
        assert_eq!(prefs.startup(), Startup::On);
        let blocked = [3u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        write(APPROVED, &app, REG_BINARY, &blocked).unwrap();
        assert_eq!(prefs.startup(), Startup::Blocked);
        let moved: Vec<u8> = wide("\"C:\\old\\x.exe\"")
            .iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        write(RUN, &app, REG_SZ, &moved).unwrap();
        assert_eq!(prefs.startup(), Startup::Stale);
        prefs.set_startup(false).unwrap();
        prefs.set_startup(false).unwrap();
        assert_eq!(prefs.startup(), Startup::Off);
        // SAFETY: removes only this test's own values.
        unsafe {
            RegDeleteKeyValueW(
                HKEY_CURRENT_USER,
                wide(APPROVED).as_ptr(),
                wide(&app).as_ptr(),
            );
        }
    }
}
