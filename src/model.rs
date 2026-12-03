//! Which processes count, and what a stop request covers. No FFI in here.

use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Kind {
    Antigravity,
    Codex,
    ClaudeDesktop,
    ClaudeCli,
}
use Kind::*;

pub const KINDS: [Kind; 4] = [Antigravity, Codex, ClaudeDesktop, ClaudeCli];

/// The panel rows, in display order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Row {
    Antigravity,
    Codex,
    Claude,
}

pub const ROWS: [Row; 3] = [Row::Antigravity, Row::Codex, Row::Claude];

impl Row {
    pub fn name(self) -> &'static str {
        match self {
            Row::Antigravity => "Antigravity",
            Row::Codex => "Codex",
            Row::Claude => "Claude",
        }
    }

    pub fn kinds(self) -> &'static [Kind] {
        match self {
            Row::Antigravity => &[Antigravity],
            Row::Codex => &[Codex],
            Row::Claude => &[ClaudeDesktop, ClaudeCli],
        }
    }

    pub fn desktop(self) -> Kind {
        self.kinds()[0]
    }
}

/// Where a verified target's executable has to live.
#[derive(Clone, Debug)]
pub enum Place {
    /// One exact image path.
    Path(String),
    /// `<package folder>\app\<image>` with this package family identity.
    Package { family: String, image: String },
}

impl Place {
    fn image(&self) -> &str {
        match self {
            Place::Path(path) => base(path),
            Place::Package { image, .. } => image,
        }
    }

    fn matches(&self, facts: &Facts) -> bool {
        match self {
            Place::Path(path) => same(path, &facts.path),
            Place::Package { family, image } => {
                let mut parts = facts.path.rsplit('\\');
                facts.family.as_deref() == Some(family)
                    && parts.next().is_some_and(|p| same(p, image))
                    && parts.next().is_some_and(|p| same(p, "app"))
                    && parts.next().is_some_and(|folder| {
                        // Folder is Name_Version_Arch__Publisher, family is Name_Publisher.
                        family.split_once('_').is_some_and(|(name, publisher)| {
                            let folder = folder.to_lowercase();
                            folder.starts_with(&format!("{name}_").to_lowercase())
                                && folder.ends_with(&format!("__{publisher}").to_lowercase())
                        })
                    })
            }
        }
    }
}

fn base(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or(path)
}

/// A Claude Code update renames the running image to `claude.exe.old.<time>.<pid>`.
fn before_update(path: &str) -> &str {
    match path.rsplit_once(".old.") {
        Some((original, stamp))
            if stamp.split('.').count() == 2
                && stamp
                    .split('.')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            original
        }
        _ => path,
    }
}

fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// One place per kind, in `KINDS` order.
#[derive(Clone, Debug)]
pub struct Rules(pub [Place; 4]);

impl Rules {
    /// Where the supported apps install, as verified on Windows 11.
    pub fn installed(local_app_data: &str, profile: &str) -> Self {
        let package = |family: &str, image: &str| Place::Package {
            family: family.into(),
            image: image.into(),
        };
        Self([
            Place::Path(format!(
                "{local_app_data}\\Programs\\antigravity\\Antigravity.exe"
            )),
            package("OpenAI.Codex_2p2nqsd0c76g0", "ChatGPT.exe"),
            package("Claude_pzs8sxrjxfjjc", "claude.exe"),
            Place::Path(format!("{profile}\\.local\\bin\\claude.exe")),
        ])
    }

    fn place(&self, kind: Kind) -> &Place {
        &self.0[kind as usize]
    }

    pub fn identify(&self, facts: &Facts) -> Option<Kind> {
        let launched = Facts {
            path: before_update(&facts.path).into(),
            ..facts.clone()
        };
        KINDS.into_iter().find(|k| {
            let facts = if *k == ClaudeCli { &launched } else { facts };
            self.place(*k).matches(facts)
        })
    }

    fn named(&self, exe: &str) -> impl Iterator<Item = Kind> {
        KINDS
            .into_iter()
            .filter(move |k| self.place(*k).image().eq_ignore_ascii_case(exe))
    }

    /// Claude Desktop can hand its package identity to the CLI copies it starts.
    fn owned_by_desktop(&self, facts: &Facts) -> bool {
        matches!(self.place(ClaudeDesktop), Place::Package { family, .. }
            if facts.family.as_deref() == Some(family))
    }
}

/// One line of the process snapshot.
#[derive(Clone, Debug)]
pub struct Entry {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Facts {
    pub created: u64,
    pub path: String,
    pub family: Option<String>,
    /// Chromium marks every helper with `--type=`. None if the command line was unreadable.
    pub typed_helper: Option<bool>,
}

#[derive(Clone, Debug)]
pub enum Probe {
    Gone,
    /// Another account or Windows session.
    Foreign,
    Unreadable,
    Live(Facts),
}

pub fn is_typed_helper(command_line: &str) -> bool {
    command_line
        .split_whitespace()
        .any(|word| word.trim_matches('"').starts_with("--type="))
}

/// A process that cannot be confused with a later one reusing its PID.
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub struct Instance {
    pub kind: Kind,
    pub pid: u32,
    pub created: u64,
}

#[derive(Clone, Default, Debug, PartialEq)]
pub struct Scan {
    pub live: Vec<Instance>,
    /// Kinds whose absence is not proven, by `Kind as usize`.
    pub unsure: [bool; 4],
}

impl Scan {
    pub fn count(&self, kind: Kind) -> usize {
        self.live.iter().filter(|i| i.kind == kind).count()
    }
}

const SHELLS: [&str; 2] = ["powershell.exe", "pwsh.exe"];

pub fn classify(
    entries: &[Entry],
    complete: bool,
    rules: &Rules,
    probe: &mut dyn FnMut(u32) -> Probe,
    has_window: &mut dyn FnMut(u32) -> bool,
) -> Scan {
    let mut scan = Scan {
        unsure: [!complete; 4],
        ..Scan::default()
    };
    let mut verified: HashMap<u32, (Kind, u32, Facts)> = HashMap::new();
    for entry in entries {
        if rules.named(&entry.name).next().is_none() {
            continue;
        }
        match probe(entry.pid) {
            Probe::Gone | Probe::Foreign => {}
            Probe::Unreadable => rules
                .named(&entry.name)
                .for_each(|k| scan.unsure[k as usize] = true),
            Probe::Live(facts) => {
                if let Some(kind) = rules.identify(&facts) {
                    verified.insert(entry.pid, (kind, entry.ppid, facts));
                }
            }
        }
    }

    for (&pid, (kind, ppid, facts)) in &verified {
        let role = if *kind == ClaudeCli {
            cli_role(entries, rules, *ppid, facts, probe)
        } else {
            desktop_role(&verified, *kind, *ppid, facts, probe, &mut || {
                has_window(pid)
            })
        };
        match role {
            Role::Target => scan.live.push(Instance {
                kind: *kind,
                pid,
                created: facts.created,
            }),
            Role::Unsure => scan.unsure[*kind as usize] = true,
            Role::Other => {}
        }
    }
    scan.live.sort();
    scan
}

enum Role {
    Target,
    Other,
    Unsure,
}

fn desktop_role(
    verified: &HashMap<u32, (Kind, u32, Facts)>,
    kind: Kind,
    ppid: u32,
    facts: &Facts,
    probe: &mut dyn FnMut(u32) -> Probe,
    has_window: &mut dyn FnMut() -> bool,
) -> Role {
    match facts.typed_helper {
        Some(true) => return Role::Other,
        None => return Role::Unsure,
        Some(false) => {}
    }
    if let Some((parent_kind, _, parent)) = verified.get(&ppid) {
        if *parent_kind == kind && parent.created <= facts.created {
            return Role::Other;
        }
    } else if matches!(probe(ppid), Probe::Live(parent) if parent.created <= facts.created) {
        return Role::Target;
    }
    // The launcher is gone. A relaunched app still has windows, an orphaned helper does not.
    if has_window() {
        Role::Target
    } else {
        Role::Unsure
    }
}

fn cli_role(
    entries: &[Entry],
    rules: &Rules,
    mut ppid: u32,
    facts: &Facts,
    probe: &mut dyn FnMut(u32) -> Probe,
) -> Role {
    if rules.owned_by_desktop(facts) {
        return Role::Other;
    }
    let mut child_created = facts.created;
    let mut direct = true;
    // Bounded because a damaged parent chain must not loop.
    for _ in 0..64 {
        let parent = entries.iter().find(|e| e.pid == ppid);
        let live = match (parent, parent.map(|e| probe(e.pid))) {
            (Some(entry), Some(Probe::Live(f))) if f.created <= child_created => Some((entry, f)),
            _ => None,
        };
        let Some((entry, parent)) = live else {
            // Past the shell, a missing ancestor is normal: Explorer's own parent is gone.
            return if direct { Role::Unsure } else { Role::Target };
        };
        if matches!(rules.identify(&parent), Some(ClaudeCli | ClaudeDesktop)) {
            return Role::Other;
        }
        if direct && !SHELLS.iter().any(|s| entry.name.eq_ignore_ascii_case(s)) {
            return Role::Other;
        }
        direct = false;
        child_created = parent.created;
        ppid = entry.ppid;
    }
    Role::Unsure
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Checking,
    Running {
        desktop: usize,
        cli: usize,
        unsure: bool,
    },
    Closed,
    Unknown,
}

impl Status {
    pub fn of(scan: &Scan, row: Row) -> Self {
        let desktop = scan.count(row.desktop());
        let cli = match row {
            Row::Claude => scan.count(ClaudeCli),
            _ => 0,
        };
        let unsure = row.kinds().iter().any(|k| scan.unsure[*k as usize]);
        match (desktop + cli, unsure) {
            (0, false) => Status::Closed,
            (0, true) => Status::Unknown,
            _ => Status::Running {
                desktop,
                cli,
                unsure: unsure && row == Row::Claude,
            },
        }
    }

    pub fn running(self) -> bool {
        matches!(self, Status::Running { .. })
    }

    pub fn text(self, row: Row) -> String {
        match self {
            Status::Checking => "Checking…".into(),
            Status::Closed => "Closed".into(),
            Status::Unknown => "Unknown".into(),
            Status::Running { desktop, cli, .. } if row == Row::Claude => {
                format!("Running · {}", sources(desktop, cli))
            }
            Status::Running { .. } => "Running".into(),
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Status::Unknown => "Windows could not confirm whether this is running.",
            Status::Running { unsure: true, .. } => "Some Claude processes could not be checked.",
            _ => "",
        }
    }
}

/// Short form for the status line and buttons: `Desktop + CLI (2)`.
fn sources(desktop: usize, cli: usize) -> String {
    let cli = match cli {
        0 => None,
        1 => Some("CLI".to_string()),
        n => Some(format!("CLI ({n})")),
    };
    let desktop = (desktop > 0).then(|| "Desktop".to_string());
    [desktop, cli]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Long form for sentences: `Claude Desktop and 2 Claude Code sessions`.
fn noun(row: Row, desktop: usize, cli: usize) -> String {
    let app = match row {
        Row::Claude => "Claude Desktop",
        _ => row.name(),
    };
    let desktop = match desktop {
        0 => None,
        1 => Some(app.to_string()),
        n => Some(format!("{app} ({n} instances)")),
    };
    let cli = match cli {
        0 => None,
        1 => Some("1 Claude Code session".to_string()),
        n => Some(format!("{n} Claude Code sessions")),
    };
    [desktop, cli]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" and ")
}

fn split(targets: &[Instance]) -> (usize, usize) {
    let cli = targets.iter().filter(|t| t.kind == ClaudeCli).count();
    (targets.len() - cli, cli)
}

pub fn describe(row: Row, targets: &[Instance]) -> String {
    let (desktop, cli) = split(targets);
    noun(row, desktop, cli)
}

pub fn confirm_label(row: Row, targets: &[Instance]) -> String {
    let (desktop, cli) = split(targets);
    match row {
        Row::Claude => format!("End {}", sources(desktop, cli)),
        _ => format!("End {}", row.name()),
    }
}

/// An open End task choice. `kinds` empty means the Claude picker is still showing.
#[derive(Clone, Debug, PartialEq)]
pub struct Confirm {
    pub row: Row,
    pub kinds: Vec<Kind>,
    pub targets: Vec<Instance>,
    pub changed: bool,
}

impl Confirm {
    /// None when nothing verified is running.
    pub fn open(scan: &Scan, row: Row) -> Option<Self> {
        let live: Vec<Kind> = row
            .kinds()
            .iter()
            .copied()
            .filter(|k| scan.count(*k) > 0)
            .collect();
        let kinds = match live.len() {
            0 => return None,
            1 => live,
            _ => Vec::new(),
        };
        Some(Self::build(scan, row, kinds))
    }

    pub fn pick(&self, scan: &Scan, kinds: &[Kind]) -> Option<Self> {
        Self::build(scan, self.row, kinds.to_vec()).reconcile(scan)
    }

    fn build(scan: &Scan, row: Row, kinds: Vec<Kind>) -> Self {
        let scope = if kinds.is_empty() {
            row.kinds()
        } else {
            &kinds
        };
        let targets = scan
            .live
            .iter()
            .copied()
            .filter(|i| scope.contains(&i.kind))
            .collect();
        Self {
            row,
            kinds,
            targets,
            changed: false,
        }
    }

    /// Follow the live list. `changed` is set when the user has to look again.
    pub fn reconcile(&self, scan: &Scan) -> Option<Self> {
        let mut next = if self.kinds.is_empty() {
            Self::open(scan, self.row)?
        } else {
            let kinds = self.kinds.iter().copied();
            Self::build(
                scan,
                self.row,
                kinds.filter(|k| scan.count(*k) > 0).collect(),
            )
        };
        if next.targets.is_empty() || (next.kinds.is_empty() && !self.kinds.is_empty()) {
            return None;
        }
        next.changed = self.changed || next.targets != self.targets;
        Some(next)
    }

    pub fn prompt(&self) -> String {
        if self.kinds.is_empty() {
            return "What should end?".into();
        }
        let lead = if self.changed {
            "The selection changed. "
        } else {
            ""
        };
        format!(
            "{lead}Force-stop {}? Unsaved work will be lost.",
            describe(self.row, &self.targets)
        )
    }

    pub fn choice_label(&self, kinds: &[Kind]) -> String {
        let scope: Vec<Instance> = self
            .targets
            .iter()
            .copied()
            .filter(|t| kinds.contains(&t.kind))
            .collect();
        let (desktop, cli) = split(&scope);
        if desktop > 0 && cli > 0 {
            "Both".into()
        } else {
            sources(desktop, cli)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Ended,
    AlreadyGone,
    /// The PID now belongs to something else, so the approved process is gone.
    Replaced,
    /// Still there, but it could not be checked, so it was left alone.
    Unverified,
    Denied,
    TimedOut,
    Failed(u32),
}

/// What to say in the row after a stop, given the fresh scan that followed it.
pub fn report(row: Row, targets: &[Instance], outcomes: &[Outcome], after: &Scan) -> String {
    use Outcome::*;
    let mut text = Vec::new();
    let done = |o: &&Outcome| matches!(o, Ended | AlreadyGone | Replaced);
    let ended = outcomes.iter().filter(done).count();
    let what = describe(row, targets);
    if ended == outcomes.len() {
        if outcomes.contains(&Ended) {
            text.push(format!("{what} ended."));
        } else {
            text.push(format!("{what} had already closed."));
        }
    } else {
        if outcomes.len() > 1 {
            text.push(format!("{ended} of {} ended.", outcomes.len()));
        }
        let mut reasons: Vec<String> = Vec::new();
        for outcome in outcomes {
            let reason = match outcome {
                Denied => "Windows denied the request.".into(),
                TimedOut => "It did not exit in time.".into(),
                Unverified => "A process could not be verified and was left alone.".into(),
                Failed(code) => format!("Windows reported error {code}."),
                Ended | AlreadyGone | Replaced => continue,
            };
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
        text.append(&mut reasons);
    }
    let (old, new): (Vec<Instance>, Vec<Instance>) = after
        .live
        .iter()
        .copied()
        .filter(|i| row.kinds().contains(&i.kind))
        .partition(|i| targets.contains(i) || !targets.iter().any(|t| t.kind == i.kind));
    let verb = |list: &[Instance]| if list.len() == 1 { "is" } else { "are" };
    if !old.is_empty() {
        text.push(format!(
            "{} {} still running.",
            describe(row, &old),
            verb(&old)
        ));
    }
    if !new.is_empty() {
        text.push(format!(
            "{} {} newly running.",
            describe(row, &new),
            verb(&new)
        ));
    }
    if old.is_empty() && new.is_empty() && Status::of(after, row) == Status::Unknown {
        text.push("The current state could not be confirmed.".into());
    }
    text.join(" ")
}

/// Keep a window of size `(w, h)` inside a work area `(left, top, right, bottom)`.
pub fn clamp(pos: (i32, i32), size: (i32, i32), work: (i32, i32, i32, i32)) -> (i32, i32) {
    let fit = |at: i32, len: i32, low: i32, high: i32| at.min(high - len).max(low);
    (
        fit(pos.0, size.0, work.0, work.2),
        fit(pos.1, size.1, work.1, work.3),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLI: &str = "C:\\Users\\me\\.local\\bin\\claude.exe";
    const DESKTOP: &str =
        "C:\\Program Files\\WindowsApps\\Claude_18.1.0.0_x64__pzs8sxrjxfjjc\\app\\Claude.exe";
    const FAMILY: &str = "Claude_pzs8sxrjxfjjc";

    fn rules() -> Rules {
        Rules::installed("C:\\Users\\me\\AppData\\Local", "C:\\Users\\me")
    }

    fn facts(created: u64, path: &str) -> Facts {
        Facts {
            created,
            path: path.into(),
            family: None,
            typed_helper: Some(false),
        }
    }

    fn desktop(created: u64, helper: bool) -> Facts {
        Facts {
            family: Some(FAMILY.into()),
            typed_helper: Some(helper),
            ..facts(created, DESKTOP)
        }
    }

    /// (pid, ppid, probe) rows. The name comes from the path, or is claude.exe.
    fn run_with(rows: &[(u32, u32, Probe)], complete: bool, windows: &[u32]) -> Scan {
        let entries: Vec<Entry> = rows
            .iter()
            .map(|(pid, ppid, probe)| Entry {
                pid: *pid,
                ppid: *ppid,
                name: match probe {
                    Probe::Live(f) => base(&f.path).into(),
                    _ => "claude.exe".into(),
                },
            })
            .collect();
        classify(
            &entries,
            complete,
            &rules(),
            &mut |pid| {
                rows.iter()
                    .find(|r| r.0 == pid)
                    .map_or(Probe::Gone, |r| r.2.clone())
            },
            &mut |pid| windows.contains(&pid),
        )
    }

    fn run(rows: &[(u32, u32, Probe)]) -> Scan {
        run_with(rows, true, &[])
    }

    fn live(f: Facts) -> Probe {
        Probe::Live(f)
    }

    fn shell(created: u64) -> Probe {
        live(facts(created, "C:\\Windows\\powershell.exe"))
    }

    fn explorer() -> Probe {
        live(facts(1, "C:\\Windows\\explorer.exe"))
    }

    fn claude(scan: &Scan) -> Status {
        Status::of(scan, Row::Claude)
    }

    const fn up(desktop: usize, cli: usize) -> Status {
        Status::Running {
            desktop,
            cli,
            unsure: false,
        }
    }

    #[test]
    fn desktop_counts_once_and_helpers_do_not() {
        let scan = run(&[
            (1, 0, explorer()),
            (10, 1, live(desktop(10, false))),
            (11, 10, live(desktop(11, true))),
            (12, 10, live(desktop(12, false))),
        ]);
        assert_eq!(claude(&scan), up(1, 0));
        assert_eq!(scan.live[0].pid, 10);
        // Helpers left behind by a dead root are not a running app.
        let scan = run(&[(11, 10, live(desktop(11, true)))]);
        assert_eq!(claude(&scan), Status::Closed);
    }

    #[test]
    fn orphaned_root_needs_a_window() {
        let rows = [(10, 9, live(desktop(10, false)))];
        assert_eq!(claude(&run(&rows)), Status::Unknown);
        assert_eq!(claude(&run_with(&rows, true, &[10])), up(1, 0));
        // A reused parent PID is not a parent.
        let rows = [(9, 0, shell(50)), (10, 9, live(desktop(10, false)))];
        assert_eq!(claude(&run(&rows)), Status::Unknown);
    }

    #[test]
    fn lookalikes_are_ignored() {
        for path in [
            "C:\\Temp\\claude.exe",
            "C:\\Users\\me\\.local\\bin\\x\\claude.exe",
            DESKTOP,
        ] {
            let scan = run(&[(1, 0, shell(1)), (2, 1, live(facts(2, path)))]);
            assert_eq!(claude(&scan), Status::Closed, "{path}");
        }
        // Right package, wrong folder: a CLI copy that Claude Desktop ships or runs.
        for path in [
            "C:\\P\\Claude_1_x64__pzs8sxrjxfjjc\\app\\resources\\claude.exe",
            CLI,
        ] {
            let mut f = desktop(2, false);
            f.path = path.into();
            let scan = run(&[(1, 0, shell(1)), (2, 1, live(f))]);
            assert_eq!(claude(&scan), Status::Closed, "{path}");
        }
        let scan = run(&[(1, 0, shell(1)), (2, 1, Probe::Foreign)]);
        assert_eq!(claude(&scan), Status::Closed);
        assert_eq!(before_update("C:\\claude.exe.old.17.2"), "C:\\claude.exe");
        for path in [
            "C:\\claude.exe.old.17",
            "C:\\claude.exe.old.17.x",
            "C:\\a.old.1.2\\claude.exe",
        ] {
            assert_eq!(before_update(path), path);
        }
    }

    #[test]
    fn cli_sessions_count_once_each() {
        let cli = |t| live(facts(t, CLI));
        let scan = run(&[
            (1, 0, explorer()),
            (2, 1, shell(2)),
            (3, 2, cli(3)),
            (4, 1, shell(4)),
            (5, 4, cli(5)),
            // Started by session 3 through its own shell.
            (6, 3, shell(6)),
            (7, 6, cli(7)),
            (8, 3, cli(8)),
        ]);
        assert_eq!(claude(&scan), up(0, 2));
        assert_eq!(scan.count(ClaudeCli), 2);
        assert_eq!(claude(&scan).text(Row::Claude), "Running · CLI (2)");
    }

    #[test]
    fn cli_needs_a_powershell_parent_outside_desktop() {
        let cli = live(facts(9, CLI));
        // Started by cmd.exe, such as a browser bridge.
        let cmd = live(facts(1, "C:\\Windows\\cmd.exe"));
        assert_eq!(
            claude(&run(&[(1, 0, cmd), (2, 1, cli.clone())])),
            Status::Closed
        );
        // Started by Claude Desktop through a shell.
        let scan = run(&[
            (1, 0, explorer()),
            (2, 1, live(desktop(2, false))),
            (3, 2, shell(3)),
            (4, 3, cli.clone()),
        ]);
        assert_eq!(claude(&scan), up(1, 0));
        // Parent gone, or the parent PID was reused later.
        assert_eq!(claude(&run(&[(2, 1, cli.clone())])), Status::Unknown);
        assert_eq!(
            claude(&run(&[(1, 0, shell(50)), (2, 1, cli)])),
            Status::Unknown
        );
    }

    #[test]
    fn missing_evidence_is_unknown_but_keeps_positives() {
        assert_eq!(claude(&run(&[(2, 1, Probe::Unreadable)])), Status::Unknown);
        let empty = run_with(&[], false, &[]);
        assert!(
            ROWS.iter()
                .all(|r| Status::of(&empty, *r) == Status::Unknown)
        );
        let scan = run(&[
            (1, 0, explorer()),
            (2, 1, live(desktop(2, false))),
            (3, 1, Probe::Unreadable),
        ]);
        let status = claude(&scan);
        assert!(status.running() && !status.detail().is_empty());
        let mut blind = desktop(2, false);
        blind.typed_helper = None;
        assert_eq!(
            claude(&run(&[(1, 0, explorer()), (2, 1, live(blind))])),
            Status::Unknown
        );
        assert_eq!(claude(&run(&[(2, 1, Probe::Gone)])), Status::Closed);
    }

    #[test]
    fn helper_flag() {
        assert!(is_typed_helper(r#""C:\a b\x.exe" --type=gpu-process --x"#));
        assert!(!is_typed_helper(r#""C:\a\--type\x.exe" --prototype=1"#));
    }

    fn inst(kind: Kind, pid: u32) -> Instance {
        Instance {
            kind,
            pid,
            created: pid.into(),
        }
    }

    fn scan(live: &[Instance]) -> Scan {
        Scan {
            live: live.to_vec(),
            ..Scan::default()
        }
    }

    #[test]
    fn picker_and_scopes() {
        let (d, c, e) = (
            inst(ClaudeDesktop, 1),
            inst(ClaudeCli, 2),
            inst(ClaudeCli, 3),
        );
        let all = scan(&[d, c, e]);
        let open = Confirm::open(&all, Row::Claude).unwrap();
        assert!(open.kinds.is_empty());
        assert_eq!(open.choice_label(&[ClaudeCli]), "CLI (2)");
        assert_eq!(open.choice_label(&[ClaudeDesktop, ClaudeCli]), "Both");
        let cli = open.pick(&all, &[ClaudeCli]).unwrap();
        assert_eq!(cli.targets, [c, e]);
        assert_eq!(confirm_label(Row::Claude, &cli.targets), "End CLI (2)");
        let both = open.pick(&all, &[ClaudeDesktop, ClaudeCli]).unwrap();
        assert_eq!(both.targets, [d, c, e]);
        assert_eq!(
            confirm_label(Row::Claude, &both.targets),
            "End Desktop + CLI (2)"
        );
        assert!(Confirm::open(&all, Row::Codex).is_none());
    }

    #[test]
    fn changed_selection_must_be_reconfirmed() {
        let (d, c) = (inst(ClaudeDesktop, 1), inst(ClaudeCli, 2));
        let both = scan(&[d, c]);
        let open = Confirm::open(&both, Row::Claude).unwrap();
        let picked = open.pick(&both, &[ClaudeDesktop, ClaudeCli]).unwrap();
        assert!(!picked.reconcile(&both).unwrap().changed);
        // One half exits: the scope narrows and asks again.
        let next = picked.reconcile(&scan(&[c])).unwrap();
        assert!(next.changed && next.targets == [c]);
        assert!(next.prompt().starts_with("The selection changed."));
        // A replacement with the same PID is a different selection.
        let mut reborn = c;
        reborn.created = 99;
        let only = open.pick(&both, &[ClaudeCli]).unwrap();
        assert!(only.reconcile(&scan(&[d, reborn])).unwrap().changed);
        assert!(only.reconcile(&scan(&[d])).is_none());
        assert!(picked.reconcile(&scan(&[])).is_none());
    }

    #[test]
    fn reports() {
        use Outcome::*;
        let (d, c) = (inst(ClaudeDesktop, 1), inst(ClaudeCli, 2));
        let say = |t: &[Instance], o: &[Outcome], live: &[Instance]| {
            report(Row::Claude, t, o, &scan(live))
        };
        assert_eq!(
            say(&[d], &[Ended], &[c]),
            "Claude Desktop ended. 1 Claude Code session is still running."
        );
        assert_eq!(
            say(&[d, c], &[Ended, Denied], &[c]),
            "1 of 2 ended. Windows denied the request. 1 Claude Code session is still running."
        );
        assert_eq!(
            say(&[c], &[TimedOut], &[c]),
            "It did not exit in time. 1 Claude Code session is still running."
        );
        assert_eq!(
            say(&[d], &[AlreadyGone], &[]),
            "Claude Desktop had already closed."
        );
        assert_eq!(
            say(&[d], &[Ended], &[inst(ClaudeDesktop, 9)]),
            "Claude Desktop ended. Claude Desktop is newly running."
        );
    }

    #[test]
    fn clamping() {
        let work = (0, 0, 1000, 800);
        assert_eq!(clamp((950, -20), (400, 200), work), (600, 0));
        assert_eq!(clamp((50, 60), (400, 200), work), (50, 60));
        assert_eq!(clamp((50, 60), (2000, 2000), work), (0, 0));
    }
}
