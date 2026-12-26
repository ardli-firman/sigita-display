---
name: sigita-build-release
description: >-
  Build, test, live Windows smoke-test, and publish GitHub Releases for Sigita Display
  across its three Rust crates (Modern stable, Legacy Rust 1.77.2, and Universal Launcher).
  Use when running full verification, rebuilding dist/sigita-display.exe, running isolated
  Windows smoke tests, or tagging and releasing a new version.
---

# Sigita Display — Build, Smoke Test & Release Runbook

## 1. Run All Unit Tests (3 Crates)

Always check `$LASTEXITCODE` after each crate so failures are never masked in PowerShell:

```powershell
cargo test
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo +1.77.2 test --manifest-path legacy/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo +1.77.2 test --manifest-path launcher/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
```

## 2. Rebuild Universal Single-EXE (`dist/sigita-display.exe`)

Build in exact dependency order (Modern + Legacy first, because `launcher/build.rs` embeds both release binaries):

```powershell
cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo +1.77.2 build --release --manifest-path legacy/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo +1.77.2 build --release --manifest-path launcher/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
New-Item -ItemType Directory -Force -Path dist | Out-Null
Copy-Item -Force "launcher\target\release\sigita-display.exe" "dist\sigita-display.exe"
Get-FileHash "dist\sigita-display.exe" -Algorithm SHA256 | Format-List
```

Notes:
- If running `.\build-all.ps1`, invoke via `powershell -ExecutionPolicy Bypass -File .\build-all.ps1`.
- Skip rebuilding Legacy only if nothing inside `legacy/` changed and `legacy\target\release\sigita-display-legacy.exe` already exists.

## 3. Isolated Live Windows Smoke Test

When testing `dist\sigita-display.exe` live on Windows without polluting user config/registry:

1. Create temp `APPDATA` and `LOCALAPPDATA` directories under `$env:TEMP` and pass them via `ProcessStartInfo.EnvironmentVariables`.
2. Write `config.json` with `"auto_start": false` using `[System.IO.File]::WriteAllText(..., [System.Text.UTF8Encoding]::new($false))` (no UTF-8 BOM!).
3. Launch with `--force-modern --autostart` (avoids spawning the GPUI Settings window) or `--force-legacy --autostart`, and optionally set `SIGITA_UPDATE_READY_TOKEN` to verify `updates\ready_ack.txt`.
4. Communicate with the Modern Host over Named Pipe `\\.\pipe\SigitaDisplayIpcV1` using raw UTF-8 JSON commands:
   - `{"cmd":"get_status"}`
   - `{"cmd":"set_preview_primary","enabled":true}` / `false`
   - `{"cmd":"quit"}`
5. In `finally`, kill any leftover `sigita-display*` processes, remove any test `HKCU:\Software\Microsoft\Windows\CurrentVersion\Run\SigitaDisplay` value, and delete the temp directory.

## 4. Version Bump & GitHub Release (`vX.Y.Z`)

Critical: `Cargo.toml`, `legacy/Cargo.toml`, and `launcher/Cargo.toml` versions **must match the release tag** (`X.Y.Z`) so manual updater semver checks and `ready_ack.txt` version validation succeed cleanly.

1. Update `version = "X.Y.Z"` in `Cargo.toml`, `legacy/Cargo.toml`, and `launcher/Cargo.toml`.
2. Run all 3 `cargo test` commands (this also refreshes all 3 `Cargo.lock` files).
3. Commit and push to `main`:
   ```powershell
   git add Cargo.toml Cargo.lock legacy/Cargo.toml legacy/Cargo.lock launcher/Cargo.toml launcher/Cargo.lock
   git commit -m "chore(release): bump version to X.Y.Z"
   git push origin main
   ```
4. Create and push annotated tag `vX.Y.Z` to trigger `.github/workflows/release.yml`:
   ```powershell
   git tag -a vX.Y.Z -m "Release Sigita Display vX.Y.Z"
   git push origin vX.Y.Z
   ```
5. Monitor CI and verify published release assets (`sigita-display.exe`, `sigita-display.exe.sha256`, `update-manifest.json`):
   ```powershell
   gh run list --repo ardli-firman/sigita-display --limit 5
   gh run watch <run-id> --repo ardli-firman/sigita-display --exit-status
   gh release view vX.Y.Z --repo ardli-firman/sigita-display
   ```
