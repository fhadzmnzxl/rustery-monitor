//! The real panel pointed at fixture executables under one folder. Never shipped.
#![windows_subsystem = "windows"]

use rustery_monitor::{
    lookup::Sources,
    model::{Place, Rules},
    ui,
};

fn main() {
    let dir = std::env::args().nth(1).expect("fixture folder");
    let path = |tail: &str| Place::Path(format!("{dir}\\{tail}"));
    let rules = Rules([
        path("Antigravity.exe"),
        path("ChatGPT.exe"),
        path("desktop\\claude.exe"),
        path("cli\\claude.exe"),
    ]);
    // agy.exe belongs in agy\\bin, and codex.exe next to ChatGPT.exe.
    let sources = Sources::new(&rules, &dir, &dir);
    ui::run("RusteryMonitorFixture", rules, sources).unwrap();
}
