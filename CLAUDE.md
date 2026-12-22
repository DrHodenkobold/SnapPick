# SnapPick

Windows screenshot tool in Rust (one exe: core, `--ui` settings/picker, `--watch` watchdog).

## Build and test (PowerShell, repo root)

```powershell
cargo test
```

Stop a running `snappick.exe` first, it locks the file. Release builds must remap paths so the exe does not contain the local user name:

```powershell
$env:RUSTFLAGS="--remap-path-prefix=$PWD=snappick --remap-path-prefix=$env:USERPROFILE=U"; cargo build --release
```

## Rules

- This repo is public. No keys, names, e-mail addresses or local paths in files or commits.
- Test with an isolated `APPDATA` so the real config at `%APPDATA%\SnapPick` stays untouched.
- The input hook ignores injected events, so hotkeys need a real key press to test.
- Do not publish a GitHub release without being asked.
