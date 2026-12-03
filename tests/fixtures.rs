//! Force-stop against real, disposable processes. The release matcher never sees these paths.

use rustery_monitor::helper::{self, Trouble};
use rustery_monitor::lookup::Sources;
use rustery_monitor::model::{Confirm, Instance, Kind, Outcome, Place, Row, Rules, Scan, Status};
use rustery_monitor::win::{self, Me};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// These tests start and look for programs with the same names, so they take turns.
fn alone() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Lab {
    dir: PathBuf,
    rules: Rules,
    me: Me,
    children: Vec<Child>,
}

impl Lab {
    fn new(name: &str) -> Self {
        let examples = std::env::current_exe().unwrap();
        let target = examples
            .ancestors()
            .find(|p| p.ends_with("debug") || p.ends_with("release"))
            .unwrap();
        // `cargo test --all-targets` builds examples as test harnesses, not as programs.
        let mut build = Command::new(env!("CARGO"));
        build.args(["build", "--locked", "--quiet", "--example", "fixture"]);
        build.current_dir(env!("CARGO_MANIFEST_DIR"));
        build.arg("--target-dir").arg(target.parent().unwrap());
        if target.ends_with("release") {
            build.arg("--release");
        }
        assert!(build.status().unwrap().success());
        let fixture = target.join("examples").join("fixture.exe");
        let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        // The long form of the path, without the \\?\ prefix canonicalize adds.
        let temp = PathBuf::from(temp.display().to_string().trim_start_matches(r"\\?\"));
        let dir = temp.join(format!("rustery {name} {}", std::process::id()));
        for sub in ["desktop", "cli", "other"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
            std::fs::copy(&fixture, dir.join(sub).join("claude.exe")).unwrap();
        }
        let path = |tail: &str| Place::Path(dir.join(tail).display().to_string());
        let rules = Rules([
            path("Antigravity.exe"),
            path("ChatGPT.exe"),
            path("desktop\\claude.exe"),
            path("cli\\claude.exe"),
        ]);
        Self {
            dir,
            rules,
            me: Me::current().unwrap(),
            children: Vec::new(),
        }
    }

    fn exe(&self, sub: &str) -> PathBuf {
        self.dir.join(sub).join("claude.exe")
    }

    fn spawn(&mut self, program: &Path, args: &[&str]) -> u32 {
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        self.children.push(child);
        pid
    }

    /// PowerShell running an unrelated sibling and then one CLI session, as a user would.
    fn shell(&mut self) -> u32 {
        let script = format!(
            "Start-Process -NoNewWindow -FilePath '{}'; & '{}' | Out-Null; \
             Set-Content -Path \"{}.$PID\" -Value usable; Start-Sleep 600",
            self.exe("other").display(),
            self.exe("cli").display(),
            self.dir.join("after").display()
        );
        self.spawn(
            Path::new("powershell.exe"),
            &["-NoProfile", "-Command", &script],
        )
    }

    fn scan(&self) -> Scan {
        self.me.scan(&self.rules)
    }

    fn until(&self, what: &str, ready: impl Fn(&Scan) -> bool) -> Scan {
        let start = Instant::now();
        loop {
            let scan = self.scan();
            if ready(&scan) {
                return scan;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{what}: {scan:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn stop(&self, targets: &[Instance]) -> Vec<Outcome> {
        self.me.stop(&self.rules, targets, Duration::from_secs(5))
    }

    fn alive(&mut self, pid: u32) -> bool {
        let child = self.children.iter_mut().find(|c| c.id() == pid).unwrap();
        child.try_wait().unwrap().is_none()
    }

    fn others(&self) -> usize {
        let path = self.exe("other").display().to_string();
        let rules = Rules([
            Place::Path(path),
            self.rules.0[1].clone(),
            self.rules.0[2].clone(),
            self.rules.0[3].clone(),
        ]);
        let scan = self.me.scan(&rules);
        scan.count(Kind::Antigravity)
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        // Everything running from the lab folder is ours.
        let script = format!(
            "Get-Process claude -ErrorAction SilentlyContinue | \
             Where-Object {{ $_.Path -like '{}\\*' }} | Stop-Process -Force",
            self.dir.display()
        );
        let _ = Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &script])
            .status();
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn cli_stop_leaves_shell_sibling_and_desktop() {
    let _alone = alone();
    let mut lab = Lab::new("cli");
    let (desktop, helper) = (lab.exe("desktop"), lab.exe("desktop"));
    let desktop = lab.spawn(&desktop, &[]);
    lab.spawn(&helper, &["--type=renderer"]);
    let shells = [lab.shell(), lab.shell()];
    let scan = lab.until("two sessions and a desktop", |s| {
        s.count(Kind::ClaudeCli) == 2 && s.count(Kind::ClaudeDesktop) == 1
    });
    lab.until("both siblings", |_| lab.others() == 2);
    assert_eq!(
        Status::of(&scan, Row::Claude).text(Row::Claude),
        "Running · Desktop + CLI (2)"
    );

    let open = Confirm::open(&scan, Row::Claude).unwrap();
    let cli = open.pick(&scan, &[Kind::ClaudeCli]).unwrap();
    assert_eq!(lab.stop(&cli.targets), [Outcome::Ended, Outcome::Ended]);
    let after = lab.scan();
    assert_eq!(after.count(Kind::ClaudeCli), 0);
    assert_eq!(after.count(Kind::ClaudeDesktop), 1);
    assert_eq!(lab.others(), 2);
    assert!(lab.alive(desktop) && shells.iter().all(|s| lab.alive(*s)));
    // The shell carried on to its next command.
    let after_files: Vec<PathBuf> = shells
        .iter()
        .map(|pid| lab.dir.join(format!("after.{pid}")))
        .collect();
    lab.until("both shells to continue", |_| {
        after_files.iter().all(|f| f.exists())
    });

    let desktop_only = Confirm::open(&after, Row::Claude).unwrap();
    assert_eq!(lab.stop(&desktop_only.targets), [Outcome::Ended]);
    assert_eq!(Status::of(&lab.scan(), Row::Claude), Status::Closed);
    assert_eq!(lab.others(), 2);
}

#[test]
fn both_with_an_early_exit_and_a_stale_instance() {
    let _alone = alone();
    let mut lab = Lab::new("both");
    let exe = lab.exe("desktop");
    let desktop = lab.spawn(&exe, &[]);
    lab.shell();
    let scan = lab.until("desktop and cli", |s| s.live.len() == 2);
    let both = Confirm::open(&scan, Row::Claude)
        .unwrap()
        .pick(&scan, &[Kind::ClaudeDesktop, Kind::ClaudeCli])
        .unwrap();
    assert_eq!(both.targets.len(), 2);

    // Same PID, different start time: as if the PID had been reused.
    let mut reused = both.targets[1];
    reused.created -= 1;
    assert_eq!(lab.stop(&[reused]), [Outcome::Replaced]);
    // Same process, wrong identity.
    let mut wrong = both.targets[1];
    wrong.kind = Kind::ClaudeDesktop;
    assert_eq!(lab.stop(&[wrong]), [Outcome::Unverified]);
    assert_eq!(lab.scan().live.len(), 2);

    // The desktop exits between the confirmation and the action.
    let child = lab.children.iter_mut().find(|c| c.id() == desktop).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(
        lab.stop(&both.targets),
        [Outcome::AlreadyGone, Outcome::Ended]
    );
    assert_eq!(Status::of(&lab.scan(), Row::Claude), Status::Closed);
}

#[test]
fn session_survives_its_own_update() {
    let _alone = alone();
    let mut lab = Lab::new("rename");
    lab.shell();
    let before = lab.until("session", |s| s.count(Kind::ClaudeCli) == 1);
    let renamed = lab.dir.join("cli").join("claude.exe.old.1764700000000.42");
    std::fs::rename(lab.exe("cli"), renamed).unwrap();
    let after = lab.scan();
    assert_eq!(after.live, before.live);
    assert_eq!(lab.stop(&after.live), [Outcome::Ended]);
}

/// (pid, parent) of every process with this name.
fn named(name: &str) -> Vec<(u32, u32)> {
    let list = win::light_snapshot().unwrap_or_else(|| win::snapshot().0);
    let found = list
        .into_iter()
        .filter(|e| e.name.eq_ignore_ascii_case(name));
    found.map(|e| (e.pid, e.ppid)).collect()
}

fn gone_soon(name: &str, pid: u32) {
    let start = Instant::now();
    while named(name).iter().any(|p| p.0 == pid) {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{name} {pid} is still there"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn stalled_helper_is_ended() {
    let _alone = alone();
    let root = std::env::var("SystemRoot").unwrap();
    let ping = format!("{root}\\System32\\ping.exe");
    let me = std::process::id();
    let watch = std::thread::spawn(move || {
        let start = Instant::now();
        loop {
            if let Some((pid, _)) = named("ping.exe").into_iter().find(|p| p.1 == me) {
                return pid;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "helper not seen");
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let start = Instant::now();
    let limit = Duration::from_millis(1500);
    let args = ["-n", "600", "127.0.0.1"];
    let result = helper::ask(&ping, &args, "hello\n", limit, |_| false);
    assert!(matches!(result, Err(Trouble::Timeout)), "{result:?}");
    let took = start.elapsed();
    assert!(
        took >= limit && took < limit + Duration::from_secs(1),
        "{took:?}"
    );
    gone_soon("ping.exe", watch.join().unwrap());
}

#[test]
fn helper_cannot_start_anything() {
    let _alone = alone();
    let root = std::env::var("SystemRoot").unwrap();
    let cmd = format!("{root}\\System32\\cmd.exe");
    // The child would take ten minutes. The shell goes on at once because it never starts.
    let line = "ping -n 600 127.0.0.1 >nul & echo went on";
    let limit = Duration::from_secs(20);
    let said = helper::ask(&cmd, &["/c", line], "", limit, |l| l.contains("went on"));
    assert_eq!(said.unwrap().last().unwrap().trim(), "went on");
}

#[test]
fn helper_output_is_bounded() {
    let _alone = alone();
    let root = std::env::var("SystemRoot").unwrap();
    let cmd = format!("{root}\\System32\\cmd.exe");
    let flood = format!("for /l %i in (1,1,30000) do @echo {}", "x".repeat(60));
    let limit = Duration::from_secs(30);
    let mut lines = 0;
    let result = helper::ask(&cmd, &["/c", &flood], "", limit, |_| {
        lines += 1;
        false
    });
    assert!(matches!(result, Err(Trouble::Ended)), "{result:?}");
    // A mebibyte of 62-byte lines, not all 30,000 of them.
    assert!((16_000..17_000).contains(&lines), "{lines}");
    let missing = helper::ask("C:\\no\\such.exe", &[], "", limit, |_| true);
    assert!(matches!(missing, Err(Trouble::Start(_))), "{missing:?}");
}

#[test]
fn claude_lookup_is_never_a_session() {
    let _alone = alone();
    let lab = Lab::new("quota");
    let exe = lab.exe("cli").display().to_string();
    let me = std::process::id();
    // The exact executable a session runs from, stalled, with this process as its parent.
    let stalled = exe.clone();
    let lookup = std::thread::spawn(move || {
        helper::ask(&stalled, &["-p"], "", Duration::from_secs(3), |_| false)
    });
    let start = Instant::now();
    let pid = loop {
        if let Some((pid, _)) = named("claude.exe").into_iter().find(|p| p.1 == me) {
            break pid;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "helper not seen");
    };
    while named("claude.exe").iter().any(|p| p.0 == pid) {
        let scan = lab.scan();
        assert_eq!(Status::of(&scan, Row::Claude), Status::Closed, "{scan:?}");
        assert!(Confirm::open(&scan, Row::Claude).is_none());
    }
    assert!(matches!(lookup.join().unwrap(), Err(Trouble::Timeout)));

    // The same executable answering is a reading, and it closes afterwards.
    let reply = |id: &str, body: &str| {
        format!(r#"{{"response":{{"subtype":"success","request_id":"{id}","response":{body}}}}}"#)
    };
    let hello = reply(
        "1",
        r#"{"account":{"email":"a","subscriptionType":"Claude Pro"}}"#,
    );
    let usage = reply(
        "2",
        r#"{"rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":40}}}"#,
    );
    let answer = format!("not json\n{hello}\n{usage}\n");
    std::fs::write(lab.dir.join("cli").join("claude.txt"), answer).unwrap();
    let home = lab.dir.display().to_string();
    let reading = Sources::new(&lab.rules, &home, &home).read(Row::Claude);
    assert_eq!(reading.unwrap().groups[0].five.unwrap().left, 60.0);
    assert!(named("claude.exe").iter().all(|p| p.1 != me));
}
