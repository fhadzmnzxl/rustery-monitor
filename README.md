# Rustery Monitor

A small Windows panel that shows whether Google Antigravity, Codex Desktop and Claude are running, and how much five-hour and weekly quota you have left. Native Win32, written in Rust.

## Features

- Running status for Antigravity, Codex and Claude (Claude Desktop, and Claude Code in PowerShell)
- Quota left, read through each tool's official client. Click the figures for reset times.
- Click a desktop app's name to bring it to the front
- Stop button that **force-stops** an app after you confirm. Unsaved work in it can be lost. Terminals and shells stay open.
- Tray icon, always on top, optional start with Windows
- Stops checking while hidden

## Requirements

Windows 11 x64, with the tools installed in their default locations and signed in.

| Quota for | Needs |
| --- | --- |
| Antigravity | `agy` CLI 1.1.11 or later |
| Codex | Codex Desktop |
| Claude | Claude Code at `%USERPROFILE%\.local\bin\claude.exe` |

## Install

Download `rustery-monitor.exe` from [Releases](https://github.com/fhadzmnzxl/rustery-monitor/releases) and run it. There is no installer.

To verify the download, compare this with the published SHA-256:

```powershell
Get-FileHash .\rustery-monitor.exe -Algorithm SHA256
```

The executable is not code-signed, so Windows SmartScreen may warn you.

The X hides the panel to the tray. Quit from the tray menu.

## Uninstall

1. Turn off **Start with Windows** and quit from the tray.
2. Delete the executable, `%LOCALAPPDATA%\RusteryMonitor` and the registry key `HKCU\Software\RusteryMonitor`.

## Privacy

- No telemetry, and Rustery makes no network connections of its own.
- For quota it runs your installed `claude`, `codex` and `agy`, which use the network with your existing sign-in. It asks only for account and usage data and starts no agent turn. Windows blocks these helpers from starting other programs.
- The last readings (percentages, reset times, plan name and a number derived from the account) are saved in `%LOCALAPPDATA%\RusteryMonitor\quota.json`. No address or account id is saved.
- If an organization manages Claude Code on the PC, Rustery does not run it.

## Known limitations

- A dash means the provider reported no such limit. The Codex row can show two.
- An update to one of these tools can break detection or quota reading.
- The glass background shows your wallpaper, not the windows behind the panel.
- Tested on one PC. Screen readers, multiple monitors and sleep/resume are not fully tested.
- Codex CLI, WSL, browser tabs and editor integrations are not tracked.

## Building from source

Requires stable Rust (MSVC toolchain), Microsoft C++ Build Tools and a Windows SDK.

```powershell
cargo build --locked --release
```

The output is `target\release\rustery-monitor.exe`. Before sending a change:

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

The tests start and stop their own throwaway processes.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option. Contributions are accepted under the same terms.

## Disclaimer

Not affiliated with or endorsed by Google, OpenAI or Anthropic. Product names belong to their owners.
