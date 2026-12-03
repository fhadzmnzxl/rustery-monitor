//! What the official clients say about subscription quotas, and when to ask again. No FFI here.

use crate::model::{ROWS, Row};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const MAX_WAIT: Duration = Duration::from_secs(15 * 60);
const MAX_ASKED_WAIT: Duration = Duration::from_secs(24 * 3600);
/// A saved reading older than the weekly window says nothing any more.
const MAX_KEPT_SECS: i64 = 7 * 86_400;
const GROUPS: [&str; 3] = ["", "Gemini", "Claude + GPT"];

/// Time between normal attempts while the panel is visible.
pub fn interval(row: Row) -> Duration {
    Duration::from_secs(match row {
        Row::Claude => 260,
        Row::Antigravity | Row::Codex => 180,
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    /// Percent remaining, 0 to 100.
    pub left: f64,
    /// Unix seconds, if the provider gave a reset time.
    pub resets: Option<i64>,
}

/// One allowance. A missing window means the provider reported none.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Group {
    pub name: &'static str,
    pub five: Option<Window>,
    pub week: Option<Window>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reading {
    /// Tells one account from another without naming it. Empty when the client does not say.
    pub account: String,
    pub plan: String,
    pub groups: Vec<Group>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    /// For the row when there is nothing else to show.
    pub short: &'static str,
    pub detail: String,
    /// Who is signed in now, if the client got that far. Empty means nobody.
    pub account: Option<String>,
    /// How long the provider asked us to wait.
    pub retry: Option<Duration>,
}

impl Failure {
    pub fn new(short: &'static str, detail: impl Into<String>) -> Self {
        Self {
            short,
            detail: detail.into(),
            account: None,
            retry: None,
        }
    }

    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self::new("Unavailable", detail)
    }

    fn signed_out(detail: &str) -> Self {
        Self {
            account: Some(String::new()),
            ..Self::new("Sign in needed", detail)
        }
    }

    fn reported(who: &str, error: &Value) -> Self {
        let text = error.as_str().or_else(|| error["message"].as_str());
        // Provider text goes on one short line.
        let text: String = text
            .unwrap_or("no reason given")
            .chars()
            .take(120)
            .collect();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        Self {
            retry: retry_after(error),
            ..Self::unavailable(format!("{who} reported an error: {text}."))
        }
    }
}

type Answer = Result<Reading, Failure>;

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// An account's address and ids as one short number, so they are never kept.
fn mark(account: &str) -> String {
    if account.is_empty() {
        return String::new();
    }
    // FNV-1a, which gives the same number in every build.
    let hash = account
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ byte as u64).wrapping_mul(0x100_0000_01b3)
        });
    format!("{hash:016x}")
}

fn capitalized(word: &str) -> String {
    let mut word = word.to_string();
    if let Some(first) = word.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    word
}

/// A window is absent when null, and unreadable when its percentage is not a number.
fn window(
    who: &str,
    value: &Value,
    left: impl Fn(&Value) -> Option<f64>,
    resets: impl Fn(&Value) -> Option<i64>,
) -> Result<Option<Window>, Failure> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(left) = left(value) else {
        return Err(Failure::unavailable(format!(
            "{who} sent a limit Rustery could not read."
        )));
    };
    Ok(Some(Window {
        left: left.clamp(0.0, 100.0),
        resets: resets(value).filter(|t| *t > 0),
    }))
}

/// Replies to request 1, initialize, and request 2, get_usage.
pub fn claude(lines: &[Value]) -> Answer {
    let reply = |id: &str| {
        let mut replies = lines.iter().map(|l| &l["response"]);
        replies.find(|r| r["request_id"] == id)
    };
    let (Some(hello), Some(usage)) = (reply("1"), reply("2")) else {
        return Err(Failure::unavailable("Claude Code did not answer in full."));
    };
    let who = &hello["response"]["account"];
    let account = [
        &who["email"],
        &who["organization"],
        &hello["response"]["stored_login_organization_uuid"],
        &who["subscriptionType"],
    ];
    let account = mark(account.map(text).join("|").trim_matches('|'));
    let seen = |failure: Failure| Failure {
        account: Some(account.clone()),
        ..failure
    };
    if usage["subtype"] != "success" {
        return Err(seen(Failure::reported("Claude Code", &usage["error"])));
    }
    let usage = &usage["response"];
    if usage["rate_limits_available"] == false {
        return Err(seen(Failure::new(
            "Sign in needed",
            "Claude Code is not signed in to a Claude subscription. \
             Run claude auth login in PowerShell.",
        )));
    }
    let limits = &usage["rate_limits"];
    if !limits.is_object() {
        return Err(seen(Failure::unavailable(
            "Claude Code did not return its limits.",
        )));
    }
    let read = |name: &str| {
        window(
            "Claude Code",
            &limits[name],
            |w| Some(100.0 - w["utilization"].as_f64()?),
            |w| unix(text(&w["resets_at"])),
        )
    };
    let group = Group {
        name: "",
        five: read("five_hour").map_err(seen)?,
        week: read("seven_day").map_err(seen)?,
    };
    let plan = text(&who["subscriptionType"]);
    Ok(Reading {
        // "Claude Pro" would read as "Claude Code, Claude Pro".
        plan: capitalized(plan.strip_prefix("Claude ").unwrap_or(plan)),
        account,
        groups: vec![group],
    })
}

/// Replies to request 2, account/read, and request 3, account/rateLimits/read.
pub fn codex(lines: &[Value]) -> Answer {
    let reply = |id: u64| lines.iter().find(|l| l["id"] == id);
    let (Some(who), Some(limits)) = (reply(2), reply(3)) else {
        return Err(Failure::unavailable("Codex did not answer in full."));
    };
    if !who["error"].is_null() {
        return Err(Failure::reported("Codex", &who["error"]));
    }
    let person = &who["result"]["account"];
    match text(&person["type"]) {
        "" => return Err(Failure::signed_out("Sign in to Codex Desktop.")),
        "chatgpt" => {}
        _ => {
            return Err(Failure {
                account: Some(String::new()),
                ..Failure::unavailable(
                    "Codex is not signed in with a ChatGPT subscription, so it has no quota.",
                )
            });
        }
    }
    let account = [
        &person["email"],
        &who["result"]["workspaceRouting"]["chatgptAccountId"],
        &person["planType"],
    ];
    let account = mark(&account.map(text).join("|"));
    let seen = |failure: Failure| Failure {
        account: Some(account.clone()),
        ..failure
    };
    if !limits["error"].is_null() {
        return Err(seen(Failure::reported("Codex", &limits["error"])));
    }
    let result = &limits["result"];
    let mut bucket = &result["rateLimitsByLimitId"]["codex"];
    if bucket.is_null() {
        bucket = &result["rateLimits"];
    }
    if !bucket.is_object() {
        return Err(seen(Failure::unavailable(
            "Codex did not return its limits.",
        )));
    }
    let mut group = Group::default();
    for slot in [&bucket["primary"], &bucket["secondary"]] {
        let found = window(
            "Codex",
            slot,
            |w| Some(100.0 - w["usedPercent"].as_f64()?),
            |w| w["resetsAt"].as_i64(),
        )
        .map_err(seen)?;
        // Some versions report a length that is a minute short.
        match slot["windowDurationMins"].as_u64() {
            Some(295..=305) => group.five = found,
            Some(10_020..=10_140) => group.week = found,
            _ => {}
        }
    }
    Ok(Reading {
        // The reported name is lower case.
        plan: capitalized(text(&person["planType"])),
        account,
        groups: vec![group],
    })
}

/// The one JSON line from agy usage.
pub fn antigravity(lines: &[Value]) -> Answer {
    let Some(line) = lines.iter().find(|l| l.is_object()) else {
        return Err(Failure::unavailable("agy did not answer."));
    };
    if line["command"]["name"] != "usage" {
        let error = &line["error"];
        let said = if error.is_null() {
            &line["response"]
        } else {
            error
        };
        let failure = Failure::reported("agy", said);
        let lower = failure.detail.to_lowercase();
        let words = ["sign in", "log in", "login", "authenticat"];
        if words.iter().any(|w| lower.contains(w)) {
            return Err(Failure::signed_out(AGY_SIGN_IN));
        }
        return Err(failure);
    }
    let Some(list) = line["command"]["data"]["groups"].as_array() else {
        return Err(Failure::unavailable("agy did not return its limits."));
    };
    let mut groups = Vec::new();
    for item in list {
        let name = text(&item["name"]).to_lowercase();
        let mut group = Group {
            name: if name.contains("gemini") {
                GROUPS[1]
            } else if name.contains("claude") || name.contains("gpt") {
                GROUPS[2]
            } else {
                continue;
            },
            ..Group::default()
        };
        for bucket in item["buckets"].as_array().into_iter().flatten() {
            let found = window(
                "agy",
                bucket,
                |w| Some(100.0 * w["remaining_fraction"].as_f64()?),
                |w| unix(text(&w["reset_time"])),
            )?;
            match text(&bucket["window"]) {
                "5h" => group.five = found,
                "weekly" => group.week = found,
                _ => {}
            }
        }
        groups.push(group);
    }
    if groups.is_empty() {
        return Err(Failure::unavailable("agy reported no known model group."));
    }
    Ok(Reading {
        groups,
        ..Reading::default()
    })
}

pub const AGY_SIGN_IN: &str =
    "Run agy in PowerShell and sign in with the account you use in Antigravity.";

/// The wait an error asks for, wherever it is: retry_after, retryAfterMs, "retry after 30 s".
fn retry_after(error: &Value) -> Option<Duration> {
    let found = match error {
        Value::Object(map) => {
            return map.iter().find_map(|(key, value)| {
                let key = key.to_lowercase().replace(['_', '-'], "");
                match (key.as_str(), value) {
                    ("retryafterms", v) => Some(Duration::from_millis(v.as_u64()?)),
                    ("retryafter" | "retryafterseconds" | "retrydelay", Value::Number(n)) => {
                        Some(Duration::from_secs(n.as_f64()? as u64))
                    }
                    ("retryafter" | "retryafterseconds" | "retrydelay", Value::String(s)) => {
                        wait_in(s)
                    }
                    (_, v) => retry_after(v),
                }
                .map(|wait| wait.min(MAX_ASKED_WAIT))
            });
        }
        Value::Array(list) => list.iter().find_map(retry_after),
        Value::String(said) => {
            let said = said.to_lowercase();
            let marks = ["retry after", "retry-after:", "try again in", "retry in"];
            let rest = marks.iter().find_map(|m| said.split_once(m))?.1;
            wait_in(rest)
        }
        _ => None,
    };
    found.map(|wait| wait.min(MAX_ASKED_WAIT))
}

/// "30", "30s", "5 minutes", "1 hour".
fn wait_in(said: &str) -> Option<Duration> {
    let said = said.trim();
    let digits = said.find(|c: char| !c.is_ascii_digit());
    let (number, unit) = said.split_at(digits.unwrap_or(said.len()));
    let number: u64 = number.parse().ok()?;
    let unit = unit.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let unit = unit.trim_start();
    let scale = match unit {
        u if u.starts_with("ms") => return Some(Duration::from_millis(number)),
        u if u.starts_with('m') => 60,
        u if u.starts_with('h') => 3600,
        _ => 1,
    };
    Some(Duration::from_secs(number.saturating_mul(scale)))
}

/// Unix seconds from 2026-12-03T20:49:59.669724+00:00 or the same ending in Z.
fn unix(stamp: &str) -> Option<i64> {
    let (date, rest) = stamp.split_once('T')?;
    let zone = rest.find(['Z', '+', '-'])?;
    let (clock, zone) = rest.split_at(zone);
    let numbers = |s: &str, by: char| -> Option<Vec<i64>> {
        let whole = s.split('.').next()?;
        whole.split(by).map(|n| n.parse().ok()).collect()
    };
    let (date, clock) = (numbers(date, '-')?, numbers(clock, ':')?);
    let (&[y, m, d], &[h, min, s]) = (&date[..], &clock[..]) else {
        return None;
    };
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let offset = match zone {
        "Z" => 0,
        _ => {
            let &[h, m] = &numbers(&zone[1..], ':')?[..] else {
                return None;
            };
            (h * 60 + m) * if zone.starts_with('-') { -60 } else { 60 }
        }
    };
    // Days since 1970, counting years from March so a leap day comes last.
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468;
    Some(days * 86_400 + h * 3600 + min * 60 + s - offset)
}

/// One provider's last reading and its schedule.
#[derive(Debug, Default)]
pub struct Track {
    pub reading: Option<Reading>,
    pub failure: Option<Failure>,
    checked: Option<Instant>,
    /// Age the reading already had when it was taken from the saved file.
    carried: Duration,
    next: Option<Instant>,
    started: Option<Instant>,
    fails: u32,
}

impl Track {
    /// How overdue an attempt is. None while one is running or the time has not come.
    pub fn overdue(&self, now: Instant) -> Option<Duration> {
        if self.started.is_some() {
            return None;
        }
        match self.next {
            None => Some(Duration::MAX),
            Some(next) => now.checked_duration_since(next),
        }
    }

    /// Is an answer on its way, or about to be asked for?
    pub fn pending(&self, now: Instant) -> bool {
        self.started.is_some() || self.overdue(now).is_some()
    }

    /// Missed intervals are skipped, because the next one counts from this attempt.
    pub fn begin(&mut self, row: Row, now: Instant) {
        self.started = Some(now);
        self.next = Some(now + interval(row));
    }

    pub fn finish(&mut self, row: Row, now: Instant, answer: Answer) {
        let began = self.started.take().unwrap_or(now);
        match answer {
            Ok(reading) => {
                self.reading = Some(reading);
                self.failure = None;
                self.checked = Some(now);
                self.carried = Duration::ZERO;
                self.fails = 0;
            }
            Err(failure) => {
                // Another account's numbers must not stay on screen.
                self.reading.take_if(|r| {
                    let now_in = failure.account.as_ref();
                    now_in.is_some_and(|a| a.is_empty() || *a != r.account)
                });
                self.fails = (self.fails + 1).min(8);
                let wait = (interval(row) * 2u32.pow(self.fails)).min(MAX_WAIT);
                let asked = now + failure.retry.unwrap_or_default();
                self.next = Some((began + wait).max(asked));
                self.failure = Some(failure);
            }
        }
    }

    fn age(&self, now: Instant) -> Duration {
        let checked = self.checked.unwrap_or(now);
        self.carried + now.saturating_duration_since(checked)
    }

    /// What to show instead of numbers.
    pub fn message(&self) -> Option<&'static str> {
        match (&self.reading, &self.failure) {
            (Some(_), _) => None,
            (None, Some(failure)) => Some(failure.short),
            (None, None) => Some("Checking…"),
        }
    }

    /// Why the numbers should not be trusted as current. Empty when they can be.
    pub fn doubt(&self, row: Row, now: Instant, unix_now: i64) -> String {
        let Some(reading) = &self.reading else {
            return String::new();
        };
        let age = span(self.age(now));
        let windows = reading.groups.iter().flat_map(|g| [g.five, g.week]);
        let mut resets = windows.flatten().filter_map(|w| w.resets);
        if self.failure.is_some() {
            format!("Stale, {age} old")
        } else if resets.any(|at| at <= unix_now) {
            "Reset due".into()
        } else if self.age(now) > interval(row) + Duration::from_secs(60) {
            format!("{age} old")
        } else {
            String::new()
        }
    }

    /// The whole reading in words, for a screen reader.
    pub fn spoken(&self, row: Row, now: Instant, unix_now: i64) -> String {
        let mut text = format!("{} quota. ", row.name());
        match (&self.reading, self.message()) {
            (Some(reading), _) => {
                for group in &reading.groups {
                    for (name, window) in group.windows() {
                        text += &format!("{}: {}. ", group.label(name), in_words(window));
                    }
                }
                let doubt = self.doubt(row, now, unix_now);
                if !doubt.is_empty() {
                    text += &format!("{doubt}. ");
                }
            }
            (None, message) => text += &format!("{}. ", message.unwrap_or_default()),
        }
        text
    }

    /// When each allowance comes back: the group's name, then five hours and the week.
    pub fn resets(&self) -> Vec<(&'static str, [Option<i64>; 2])> {
        let groups = self.reading.iter().flat_map(|r| &r.groups);
        let at = |window: Option<Window>| window.and_then(|w| w.resets);
        groups.map(|g| (g.name, [at(g.five), at(g.week)])).collect()
    }

    /// Where the figures came from and how old they are, then anything that went wrong.
    pub fn footnote(&self, row: Row, now: Instant) -> String {
        let mut lines = Vec::new();
        if let Some(reading) = &self.reading {
            let from = match row {
                Row::Claude => "Claude Code",
                Row::Codex => "Codex",
                Row::Antigravity => "agy's signed-in account",
            };
            let plan = match reading.plan.as_str() {
                "" => String::new(),
                plan => format!(", {plan}"),
            };
            let age = span(self.age(now));
            lines.push(format!("{from}{plan}. Checked {age} ago."));
        }
        if let Some(failure) = &self.failure {
            let wait = self.next.map(|next| next.saturating_duration_since(now));
            let retry = match wait {
                Some(wait) if self.started.is_none() => format!(" Next try in {}.", span(wait)),
                _ => " Trying again now.".into(),
            };
            lines.push(format!("{}{retry}", failure.detail));
        }
        if lines.is_empty() {
            lines.push("Asking for the first reading.".into());
        }
        lines.join("\n")
    }

    /// The open row in words, for a screen reader.
    pub fn details(
        &self,
        row: Row,
        now: Instant,
        unix_now: i64,
        when: impl Fn(i64) -> String,
    ) -> String {
        let mut lines = Vec::new();
        for group in self.reading.iter().flat_map(|r| &r.groups) {
            for (name, window) in group.windows() {
                let reset = match window.map(|w| w.resets) {
                    None => String::new(),
                    Some(None) => ", no reset time given".into(),
                    Some(Some(at)) if at <= unix_now => {
                        format!(", reset was due {}. Waiting for a new reading", when(at))
                    }
                    Some(Some(at)) => format!(", resets {}", when(at)),
                };
                lines.push(format!(
                    "{}: {}{reset}",
                    group.label(name),
                    in_words(window)
                ));
            }
        }
        lines.push(self.footnote(row, now));
        lines.join("\n")
    }
}

// ---- what is kept between launches ----------------------------------------------------------

/// The last good readings as text. Numbers, reset times and plan names, no addresses.
pub fn keep(tracks: &[Track; 3], now: Instant, unix_now: i64) -> String {
    let window = |w: Option<Window>| w.map(|w| json!({"left": w.left, "resets": w.resets}));
    let rows = tracks.each_ref().map(|track| {
        let reading = track.reading.as_ref()?;
        let groups: Vec<Value> = reading
            .groups
            .iter()
            .map(|g| json!({"name": g.name, "five": window(g.five), "week": window(g.week)}))
            .collect();
        Some(
            json!({"account": reading.account, "plan": reading.plan, "groups": groups,
            "checked": unix_now - track.age(now).as_secs() as i64}),
        )
    });
    json!({ "rows": rows }).to_string()
}

/// Readings saved by an earlier run, each as old as it really is and due for a fresh lookup.
/// Anything that does not make sense is left out.
pub fn recall(saved: &str, now: Instant, unix_now: i64) -> [Track; 3] {
    let saved: Value = serde_json::from_str(saved).unwrap_or_default();
    ROWS.map(|row| {
        let row = &saved["rows"][row as usize];
        let read = || -> Option<Track> {
            let age = unix_now.saturating_sub(row["checked"].as_i64()?).max(0);
            if age > MAX_KEPT_SECS {
                return None;
            }
            let window = |w: &Value| {
                Some(Window {
                    left: w["left"].as_f64()?.clamp(0.0, 100.0),
                    resets: w["resets"].as_i64().filter(|t| *t > 0),
                })
            };
            let mut groups = Vec::new();
            for group in row["groups"].as_array()?.iter().take(GROUPS.len()) {
                let name = group["name"].as_str()?;
                groups.push(Group {
                    name: GROUPS.into_iter().find(|known| *known == name)?,
                    five: window(&group["five"]),
                    week: window(&group["week"]),
                });
            }
            let plan: String = row["plan"].as_str()?.chars().take(40).collect();
            Some(Track {
                reading: Some(Reading {
                    account: row["account"].as_str()?.into(),
                    plan,
                    groups,
                }),
                checked: Some(now),
                carried: Duration::from_secs(age as u64),
                ..Track::default()
            })
        };
        read().unwrap_or_default()
    })
}

impl Group {
    fn windows(&self) -> [(&'static str, Option<Window>); 2] {
        [("5 hours", self.five), ("Week", self.week)]
    }

    fn label(&self, window: &str) -> String {
        match self.name {
            "" => window.into(),
            name => format!("{name}, {}", window.to_lowercase()),
        }
    }
}

fn in_words(window: Option<Window>) -> String {
    match window {
        None => "no limit reported".into(),
        Some(_) => format!("{} left", percent(window)),
    }
}

/// A dash means the provider reported no such limit. Zero is only shown for a true zero.
pub fn percent(window: Option<Window>) -> String {
    match window {
        None => "–".into(),
        Some(w) if w.left > 0.0 && w.left < 1.0 => "<1%".into(),
        Some(w) => format!("{:.0}%", w.left),
    }
}

fn span(time: Duration) -> String {
    match time.as_secs() {
        0..60 => "under 1 min".into(),
        s @ 60..3600 => format!("{} min", s / 60),
        s @ 3600..172_800 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full(left: f64) -> Option<Window> {
        Some(Window { left, resets: None })
    }

    fn claude_lines(who: Value, usage: Value) -> Vec<Value> {
        vec![
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "1", "response": {"account": who}}}),
            json!({"type": "control_response", "response": {"subtype": "success",
                "request_id": "2", "response": usage}}),
        ]
    }

    fn claude_ok(who: &str, limits: Value) -> Answer {
        let who = json!({"email": who, "subscriptionType": "Claude Pro"});
        let usage = json!({"rate_limits_available": true, "rate_limits": limits});
        claude(&claude_lines(who, usage))
    }

    #[test]
    fn claude_windows() {
        let reading = claude_ok(
            "a",
            json!({
                "five_hour": {"utilization": 5, "utilization_precise": 4.3, "resets_at": null},
                "seven_day": {"utilization": 100, "resets_at": "2026-12-09T03:00:00.669749+00:00"},
            }),
        )
        .unwrap();
        // The reset is missing, the percentage still counts.
        assert_eq!(reading.groups[0].five, full(95.0));
        let week = reading.groups[0].week.unwrap();
        assert_eq!((week.left, week.resets), (0.0, Some(1_796_785_200)));
        // Absent is not zero.
        let reading = claude_ok("a", json!({"five_hour": {"utilization": 100}})).unwrap();
        assert_eq!(reading.groups[0].five, full(0.0));
        assert_eq!(reading.groups[0].week, None);
        assert_eq!(percent(full(0.0)), "0%");
        assert_eq!(percent(full(0.4)), "<1%");
        assert_eq!(percent(None), "–");
        // Over the limit stays at zero, and nonsense is a failure.
        let over = claude_ok("a", json!({"five_hour": {"utilization": 130}})).unwrap();
        assert_eq!(over.groups[0].five, full(0.0));
        let bad = claude_ok("a", json!({"five_hour": {"utilization": "5"}})).unwrap_err();
        assert!(bad.short == "Unavailable" && bad.account.is_some());
        assert!(claude(&[]).is_err());
    }

    #[test]
    fn claude_signed_out_and_errors() {
        let usage = json!({"rate_limits_available": false, "rate_limits": null});
        let out = claude(&claude_lines(json!({"tokenSource": "none"}), usage)).unwrap_err();
        assert_eq!(out.short, "Sign in needed");
        assert_eq!(out.account.as_deref(), Some(""));
        let mut lines = claude_lines(json!({"email": "a"}), json!({}));
        lines[1]["response"]["subtype"] = json!("error");
        lines[1]["response"]["error"] = json!("Rate limited.\nTry again in 5 minutes");
        let error = claude(&lines).unwrap_err();
        assert_eq!(error.retry, Some(Duration::from_secs(300)));
        assert!(!error.detail.contains('\n'));
    }

    fn codex_lines(limits: Value) -> Vec<Value> {
        vec![
            json!({"id": 1, "result": {}}),
            json!({"method": "account/updated", "params": {}}),
            json!({"id": 3, "result": limits}),
            json!({"id": 2, "result": {"account": {"type": "chatgpt", "email": "a",
                "planType": "plus"}, "workspaceRouting": {"chatgptAccountId": "w"}}}),
        ]
    }

    #[test]
    fn codex_picks_the_main_bucket_by_window_length() {
        let week = json!({"usedPercent": 11, "windowDurationMins": 10080, "resetsAt": 1796914092});
        let five = json!({"usedPercent": 72, "windowDurationMins": 299, "resetsAt": null});
        let other = json!({"primary": {"usedPercent": 1, "windowDurationMins": 300}});
        let reading = codex(&codex_lines(json!({
            "rateLimits": other,
            // Swapped on purpose: the length decides, not the slot.
            "rateLimitsByLimitId": {"other": other, "codex": {"primary": week, "secondary": five}},
        })))
        .unwrap();
        assert_eq!(reading.groups[0].five, full(28.0));
        assert_eq!(reading.groups[0].week.unwrap().left, 89.0);
        assert_eq!(reading.account, mark("a|w|plus"));
        assert_eq!(reading.plan, "Plus");
        // One bucket only, with a weekly limit and no five-hour limit.
        let one = json!({"rateLimits": {"primary": week, "secondary": null}});
        let reading = codex(&codex_lines(one)).unwrap();
        assert!(reading.groups[0].five.is_none() && reading.groups[0].week.is_some());
        assert!(codex(&codex_lines(json!({"rateLimits": null}))).is_err());
    }

    #[test]
    fn codex_signed_out_and_errors() {
        let mut lines = codex_lines(json!({}));
        lines[2] = json!({"id": 3, "error": {"code": 429, "message": "busy",
            "data": {"retry_after": 40}}});
        let error = codex(&lines).unwrap_err();
        assert_eq!(error.retry, Some(Duration::from_secs(40)));
        assert_eq!(error.account, Some(mark("a|w|plus")));
        lines[3] = json!({"id": 2, "result": {"account": null}});
        assert_eq!(codex(&lines).unwrap_err().short, "Sign in needed");
        lines[3] = json!({"id": 2, "result": {"account": {"type": "apiKey"}}});
        assert_eq!(codex(&lines).unwrap_err().short, "Unavailable");
    }

    #[test]
    fn antigravity_groups() {
        let bucket = |w: &str, f: f64, t: &str| json!({"window": w, "remaining_fraction": f, "reset_time": t});
        let line = json!({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": [
            {"name": "Gemini Models", "buckets": [
                bucket("weekly", 0.8257, "2026-12-09T06:11:08Z"), bucket("5h", 0.0, "")]},
            {"name": "Claude and GPT models", "buckets": [
                bucket("weekly", 1.0, "1970-01-01T00:00:00Z")]},
        ]}}});
        let reading = antigravity(&[line]).unwrap();
        let [gemini, other] = &reading.groups[..] else {
            panic!()
        };
        assert_eq!((gemini.name, other.name), ("Gemini", "Claude + GPT"));
        assert_eq!(percent(gemini.week), "83%");
        assert_eq!(gemini.week.unwrap().resets, Some(1_796_796_668));
        assert_eq!(percent(gemini.five), "0%");
        // The zero time means no reset time, and the missing window stays missing.
        assert_eq!(other.week, full(100.0));
        assert_eq!(other.five, None);
        let turn = json!({"status": "SUCCESS", "response": "hello", "num_turns": 1});
        assert_eq!(antigravity(&[turn]).unwrap_err().short, "Unavailable");
        let out = json!({"status": "ERROR", "error": "Please sign in first"});
        assert_eq!(antigravity(&[out]).unwrap_err().short, "Sign in needed");
    }

    #[test]
    fn times() {
        assert_eq!(unix("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(unix("2024-02-29T12:00:00Z"), Some(1_709_208_000));
        assert_eq!(
            unix("2026-12-04T04:49:59+08:00"),
            unix("2026-12-03T20:49:59.9Z")
        );
        for bad in ["", "soon", "2026-13-01T00:00:00Z", "2026-12-03T20:49Z"] {
            assert_eq!(unix(bad), None, "{bad}");
        }
        assert_eq!(wait_in(" 30s"), Some(Duration::from_secs(30)));
        assert_eq!(wait_in("1.5h"), Some(Duration::from_secs(3600)));
        assert_eq!(wait_in("a while"), None);
    }

    #[test]
    fn schedule_and_backoff() {
        let second = Duration::from_secs(1);
        let start = Instant::now();
        let mut track = Track::default();
        assert!(track.overdue(start).is_some());
        track.begin(Row::Claude, start);
        assert!(
            track.overdue(start + second * 999).is_none(),
            "one at a time"
        );
        let ok = || claude_ok("a", json!({"five_hour": {"utilization": 50}}));
        track.finish(Row::Claude, start + second * 3, ok());
        assert!(track.overdue(start + second * 259).is_none());
        assert!(track.overdue(start + second * 260).is_some());
        // Hours in the tray are one attempt, not many.
        let late = start + second * 9000;
        track.begin(Row::Claude, late);
        track.finish(Row::Claude, late, Err(Failure::unavailable("x")));
        assert!(track.overdue(late + second * 519).is_none());
        assert!(track.overdue(late + second * 520).is_some());
        // The provider's own wait wins when it is longer, and success resets the pace.
        let mut asked = Failure::unavailable("x");
        asked.retry = Some(second * 2000);
        track.begin(Row::Claude, late);
        track.finish(Row::Claude, late, Err(asked));
        assert!(track.overdue(late + second * 1999).is_none());
        assert!(track.overdue(late + second * 2000).is_some());
        track.begin(Row::Claude, late);
        track.finish(Row::Claude, late, ok());
        assert!(track.overdue(late + second * 260).is_some());
    }

    #[test]
    fn stale_account_and_reset() {
        let now = Instant::now();
        let row = Row::Claude;
        let limits = json!({"five_hour": {"utilization": 90,
            "resets_at": "2026-12-03T20:00:00Z"}, "seven_day": {"utilization": 1}});
        let before = unix("2026-12-03T19:00:00Z").unwrap();
        let mut track = Track::default();
        assert_eq!(track.message(), Some("Checking…"));
        track.finish(row, now, claude_ok("a", limits));
        assert_eq!(track.doubt(row, now, before), "");
        // The reset passed. The old number stays until a new reading arrives.
        assert_eq!(track.doubt(row, now, before + 3600), "Reset due");
        assert!(
            track
                .spoken(row, now, before + 3600)
                .contains("5 hours: 10% left")
        );
        // A failure keeps the same account's numbers and says so.
        let seen = track.reading.as_ref().unwrap().account.clone();
        let failure = |account: Option<&str>| Failure {
            account: account.map(Into::into),
            ..Failure::unavailable("x")
        };
        track.finish(row, now, Err(failure(Some(&seen))));
        track.finish(row, now, Err(failure(None)));
        assert!(track.doubt(row, now, before).starts_with("Stale"));
        let shown = track.details(row, now, before, |at| at.to_string());
        assert!(
            shown.contains("Week: 99% left, no reset time given"),
            "{shown}"
        );
        // A window the new answer leaves out is gone.
        track.finish(
            row,
            now,
            claude_ok("a", json!({"five_hour": {"utilization": 1}})),
        );
        assert_eq!(track.reading.as_ref().unwrap().groups[0].week, None);
        // Someone else signed in, or nobody is.
        track.finish(row, now, Err(failure(Some("b"))));
        assert_eq!(
            (track.reading.is_none(), track.message()),
            (true, Some("Unavailable"))
        );
        track.finish(row, now, claude_ok("a", json!({})));
        track.finish(row, now, Err(failure(Some(""))));
        assert!(track.reading.is_none());
        // Also when the client never says who is signed in.
        track.finish(row, now, Ok(Reading::default()));
        track.finish(row, now, Err(failure(None)));
        assert!(track.reading.is_some());
        track.finish(row, now, Err(Failure::signed_out("x")));
        assert!(track.reading.is_none());
    }

    #[test]
    fn kept_readings_come_back_as_old_as_they_are() {
        let now = Instant::now();
        let who = json!({"email": "someone@example.com", "subscriptionType": "Claude Pro"});
        let usage = json!({"rate_limits_available": true, "rate_limits": {
            "five_hour": {"utilization": 36, "resets_at": "2026-12-04T20:50:00Z"}}});
        let mut tracks: [Track; 3] = Default::default();
        tracks[2].finish(Row::Claude, now, claude(&claude_lines(who, usage)));
        assert_eq!(tracks[2].reading.as_ref().unwrap().plan, "Pro");
        let saved = keep(&tracks, now, 1_000_000);
        assert!(!saved.contains("someone"), "{saved}");

        let mut back = recall(&saved, now, 1_000_000 + 600);
        assert!(back[0].reading.is_none() && back[1].reading.is_none());
        assert_eq!(back[2].reading, tracks[2].reading);
        // Shown at once, known to be old, and asked for again straight away.
        assert_eq!(back[2].doubt(Row::Claude, now, 0), "10 min old");
        assert!(back[2].pending(now));
        // The same account's numbers survive a failed lookup, another's do not.
        let account = back[2].reading.as_ref().unwrap().account.clone();
        let mut failure = Failure::unavailable("x");
        failure.account = Some(account);
        back[2].finish(Row::Claude, now, Err(failure.clone()));
        assert!(back[2].reading.is_some());
        failure.account = Some(mark("else@example.com"));
        back[2].finish(Row::Claude, now, Err(failure));
        assert!(back[2].reading.is_none());
        // Too old, damaged or not ours.
        assert!(
            recall(&saved, now, 1_000_000 + MAX_KEPT_SECS + 1)[2]
                .reading
                .is_none()
        );
        for bad in ["", "{", "[1]", r#"{"rows":[1,2,3]}"#] {
            assert!(
                recall(bad, now, 0).iter().all(|t| t.reading.is_none()),
                "{bad}"
            );
        }
        let odd = saved.replace(r#""name":"""#, r#""name":"Other""#);
        assert!(recall(&odd, now, 1_000_000)[2].reading.is_none());
    }
}
