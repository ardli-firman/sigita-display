$ErrorActionPreference = "Stop"

Write-Host "==> [1/3] Build Modern Engine (GPUI Kit + WebView2)..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> [2/3] Build Legacy Engine (Rust 1.77.2 + Static CRT, Win 7/10/11)..." -ForegroundColor Cyan
Push-Location legacy
cargo +1.77.2 build --release
$rc = $LASTEXITCODE
Pop-Location
if ($rc -ne 0) { exit $rc }

Write-Host "==> [3/3] Build Universal Single-EXE Launcher..." -ForegroundColor Cyan
Push-Location launcher
cargo +1.77.2 build --release
$rc = $LASTEXITCODE
Pop-Location
if ($rc -ne 0) { exit $rc }

New-Item -ItemType Directory -Force -Path "dist" | Out-Null
Copy-Item "launcher\target\release\sigita-display.exe" "dist\sigita-display.exe" -Force
$sizeMb = [Math]::Round((Get-Item "dist\sigita-display.exe").Length / 1MB, 2)
Write-Host "`nSelesai! Universal single-exe siap di: dist\sigita-display.exe ($sizeMb MB)" -ForegroundColor Green
