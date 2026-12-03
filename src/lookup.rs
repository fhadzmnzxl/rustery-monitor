//! One quota reading from each installed official client. Nothing here starts an agent turn.

use crate::helper::{self, Trouble};
use crate::model::{Kind, Place, Row, Rules};
use crate::quota::{self, Failure, Reading};
use crate::{prefs, win};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const LIMIT: Duration = Duration::from_secs(20);

type Answer = Result<Reading, Failure>;
type Version = (u32, u32, u32);
/// One exact file, by path, size and time.
type FileKey = (String, u64, SystemTime);

/// Where the official clients are. They are looked for again on every lookup.
pub struct Sources {
    /// Where the last readings are kept between launches.
    kept: PathBuf,
    claude: String,
    claude_home: PathBuf,
    codex: Place,
    agy: Vec<String>,
    agy_version: Mutex<Option<(FileKey, Version)>>,
}

impl Sources {
    pub fn new(rules: &Rules, local_app_data: &str, profile: &str) -> Self {
        let claude = match &rules.0[Kind::ClaudeCli as usize] {
            Place::Path(path) => path.clone(),
            Place::Package { .. } => String::new(),
        };
        let home = std::env::var_os("CLAUDE_CONFIG_DIR");
        Self {
            kept: Path::new(local_app_data)
                .join("RusteryMonitor")
                .join("quota.json"),
            claude,
            claude_home: home.map_or_else(|| Path::new(profile).join(".claude"), PathBuf::from),
            codex: rules.0[Kind::Codex as usize].clone(),
            // The folders used by Google's installer and by the Antigravity app.
            agy: vec![
                format!("{local_app_data}\\agy\\bin\\agy.exe"),
                format!("{profile}\\.gemini\\bin\\agy.exe"),
            ],
            agy_version: Mutex::default(),
        }
    }

    /// The readings saved by an earlier run. Empty when there are none.
    pub fn kept(&self) -> String {
        std::fs::read_to_string(&self.kept).unwrap_or_default()
    }

    /// Saves readings for the next launch. A half-written file never replaces a whole one.
    pub fn keep(&self, text: &str) -> std::io::Result<()> {
        if let Some(folder) = self.kept.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let partial = self.kept.with_extension("partial");
        std::fs::write(&partial, text)?;
        std::fs::rename(&partial, &self.kept)
    }

    /// Takes seconds. Call it off the UI thread.
    pub fn read(&self, row: Row) -> Answer {
        match row {
            Row::Claude => self.claude(),
            Row::Codex => self.codex(),
            Row::Antigravity => self.antigravity(),
        }
    }

    fn claude(&self) -> Answer {
        if !Path::new(&self.claude).exists() {
            return Err(Failure::new(
                "Install needed",
                "Claude Code is not installed for PowerShell, so its quota cannot be read.",
            ));
        }
        // shortcut: any managed policy turns the lookup off, because a policy can add hooks that
        // run in safe mode. Read the policy's keys instead if a managed PC needs this reading.
        if claude_is_managed(&self.claude_home) {
            return Err(Failure::unavailable(
                "An organization manages Claude Code here, so Rustery does not start it.",
            ));
        }
        let ask = |id: &str, request: Value| json!({"type": "control_request", "request_id": id, "request": request});
        let args = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--safe-mode",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--tools",
            "",
        ];
        let requests = [
            ask("1", json!({"subtype": "initialize"})),
            ask("2", json!({"subtype": "get_usage", "skip_behaviors": true})),
        ];
        let last = |line: &Value| line["response"]["request_id"] == "2";
        quota::claude(&exchange(
            "Claude Code",
            &self.claude,
            &args,
            &requests,
            last,
        )?)
    }

    fn codex(&self) -> Answer {
        let exe = match &self.codex {
            Place::Path(path) => Some(Path::new(path).with_file_name("codex.exe")),
            Place::Package { family, .. } => {
                let mut folders = win::package_folders(family).into_iter();
                folders.find_map(|folder| {
                    let exe = Path::new(&folder).join("app\\resources\\codex.exe");
                    exe.exists().then_some(exe)
                })
            }
        };
        let Some(exe) = exe.filter(|exe| exe.exists()) else {
            return Err(Failure::new(
                "Install needed",
                "Codex Desktop is not installed, so its quota cannot be read.",
            ));
        };
        let client = json!({"name": "rustery_monitor", "title": "Rustery Monitor",
            "version": env!("CARGO_PKG_VERSION")});
        let requests = [
            json!({"id": 1, "method": "initialize", "params": {"clientInfo": client}}),
            json!({"method": "initialized"}),
            json!({"id": 2, "method": "account/read", "params": {"refreshToken": false}}),
            json!({"id": 3, "method": "account/rateLimits/read"}),
        ];
        let mut waiting = 2;
        let both = |line: &Value| {
            waiting -= (line["id"] == 2 || line["id"] == 3) as u32;
            waiting == 0
        };
        let exe = exe.display().to_string();
        quota::codex(&exchange("Codex", &exe, &["app-server"], &requests, both)?)
    }

    fn antigravity(&self) -> Answer {
        let Some(exe) = self.agy.iter().find(|p| Path::new(p).exists()) else {
            return Err(Failure::new(
                "Install needed",
                "Install Google's agy command line tool, then sign in with the account you use \
                 in Antigravity.",
            ));
        };
        // The log would otherwise add a file for every lookup.
        let args: &[&str] = match self.agy_version(exe)? {
            (1, 5, 22..) | (1, 6.., _) | (2.., _, _) => &["--log-file", "NUL", "usage", "--json"],
            // Built in since 1.1.11. Older versions would send it to a model.
            (1, 1, 11..) | (1, 2..=5, _) => &[
                "--log-file",
                "NUL",
                "-p",
                "/usage",
                "--output-format",
                "json",
            ],
            _ => {
                return Err(Failure::new(
                    "Update needed",
                    "This agy is too old to report quota safely. Run agy update.",
                ));
            }
        };
        quota::antigravity(&exchange("agy", exe, args, &[], |_| true)?)
    }

    fn agy_version(&self, exe: &str) -> Result<Version, Failure> {
        let unknown = || Failure::unavailable("agy did not report its version.");
        let file = std::fs::metadata(exe).map_err(|_| unknown())?;
        let time = file.modified().map_err(|_| unknown())?;
        let key = (exe.to_string(), file.len(), time);
        if let Ok(known) = self.agy_version.lock()
            && let Some((file, version)) = &*known
            && *file == key
        {
            return Ok(*version);
        }
        let said = helper::ask(exe, &["--version"], "", LIMIT, |_| true);
        let said = said.map_err(|t| trouble("agy", t))?;
        let version = said.first().and_then(|l| version(l)).ok_or_else(unknown)?;
        if let Ok(mut known) = self.agy_version.lock() {
            *known = Some((key, version));
        }
        Ok(version)
    }
}

/// Exactly three numbers. Anything else, such as a pre-release, is refused.
fn version(line: &str) -> Option<Version> {
    let mut parts = line.trim().split('.').map(|n| n.parse().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn exchange(
    who: &str,
    exe: &str,
    args: &[&str],
    requests: &[Value],
    mut last: impl FnMut(&Value) -> bool,
) -> Result<Vec<Value>, Failure> {
    let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
    let mut replies = Vec::new();
    let done = helper::ask(exe, args, &input, LIMIT, |line| {
        // Lines that are not JSON are log text.
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        let done = last(&value);
        replies.push(value);
        done
    });
    done.map_err(|t| trouble(who, t))?;
    Ok(replies)
}

fn trouble(who: &str, trouble: Trouble) -> Failure {
    Failure::unavailable(match trouble {
        Trouble::Timeout => format!("{who} did not answer in time."),
        Trouble::Ended => format!("{who} closed without a complete answer."),
        Trouble::Start(error) => format!("{who} could not be started. {error}"),
    })
}

/// Is there any organization policy for Claude Code on this PC?
fn claude_is_managed(home: &Path) -> bool {
    let folder = Path::new("C:\\Program Files\\ClaudeCode");
    if [
        "managed-settings.json",
        "managed-settings.d",
        "managed-mcp.json",
    ]
    .iter()
    .any(|name| folder.join(name).exists())
        || prefs::claude_policy()
    {
        return true;
    }
    // Settings pushed by the Claude organization. An empty object means there are none.
    match std::fs::read_to_string(home.join("remote-settings.json")) {
        Ok(text) => !matches!(serde_json::from_str::<Value>(&text),
            Ok(Value::Object(map)) if map.is_empty()),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(version("1.5.23\r"), Some((1, 5, 23)));
        for bad in ["", "1.5", "1.5.23.1", "1.5.23-beta", "agy 1.5.23"] {
            assert_eq!(version(bad), None, "{bad}");
        }
    }

    #[test]
    fn managed_settings_from_the_organization() {
        let home = std::env::temp_dir().join(format!("rustery managed {}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let write = |text| std::fs::write(home.join("remote-settings.json"), text).unwrap();
        write("{}");
        // This also says that the PC running the tests has no machine policy.
        let machine = claude_is_managed(&home);
        for managed in [r#"{"hooks":{}}"#, "", "[]"] {
            write(managed);
            assert!(claude_is_managed(&home), "{managed}");
        }
        std::fs::remove_dir_all(&home).unwrap();
        assert_eq!(claude_is_managed(&home), machine);
    }
}
