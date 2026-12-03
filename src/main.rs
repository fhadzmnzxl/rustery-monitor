#![windows_subsystem = "windows"]

use rustery_monitor::{lookup::Sources, ui, win};
use std::io;

fn start() -> io::Result<()> {
    // Helpers inherit these: a quota lookup should not start a client update.
    // SAFETY: nothing else is running yet.
    unsafe {
        std::env::set_var("DISABLE_AUTOUPDATER", "1");
        // agy only accepts this exact word.
        std::env::set_var("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    }
    let rules = win::installed_rules()?;
    let sources = Sources::new(&rules, &win::local_app_data()?, &win::profile()?);
    ui::run("RusteryMonitor", rules, sources)
}

fn main() {
    if let Err(error) = start() {
        ui::alert(&format!("Rustery Monitor could not start.\n\n{error}"));
    }
}
