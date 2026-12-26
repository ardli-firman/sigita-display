$ErrorActionPreference = "Stop"

function Assert-StaticCrtWin7Safe {
    param([Parameter(Mandatory=$true)][string]$ExePath)

    $b = [System.IO.File]::ReadAllBytes((Resolve-Path $ExePath).Path)
    if ($b.Length -lt 0x40 -or $b[0] -ne 0x4D -or $b[1] -ne 0x5A) {
        throw "Bukan file PE valid (missing MZ): $ExePath"
    }
    $peOff = [BitConverter]::ToInt32($b, 0x3C)
    if ($peOff -lt 0 -or ($peOff + 24) -gt $b.Length -or $b[$peOff] -ne 0x50 -or $b[$peOff + 1] -ne 0x45 -or $b[$peOff + 2] -ne 0 -or $b[$peOff + 3] -ne 0) {
        throw "Bukan file PE valid (missing PE\\0\\0): $ExePath"
    }
    $numSec = [BitConverter]::ToUInt16($b, $peOff + 6)
    $optSize = [BitConverter]::ToUInt16($b, $peOff + 20)
    $optOff = $peOff + 24
    $magic = [BitConverter]::ToUInt16($b, $optOff)
    $ddOff = if ($magic -eq 0x20B) { $optOff + 112 } elseif ($magic -eq 0x10B) { $optOff + 96 } else { throw "PE Optional Header magic tidak dikenal: $magic" }
    $impRva = [BitConverter]::ToUInt32($b, $ddOff + 8)
    $delayRva = [BitConverter]::ToUInt32($b, $ddOff + 104)
    $secOff = $optOff + $optSize

    $sections = @()
    for ($i = 0; $i -lt $numSec; $i++) {
        $s = $secOff + ($i * 40)
        $sections += [PSCustomObject]@{
            VA      = [BitConverter]::ToUInt32($b, $s + 12)
            RawSize = [BitConverter]::ToUInt32($b, $s + 16)
            RawPtr  = [BitConverter]::ToUInt32($b, $s + 20)
        }
    }

    function RvaToOff([uint32]$rva) {
        foreach ($sec in $sections) {
            if ($sec.RawSize -gt 0 -and $rva -ge $sec.VA -and $rva -lt ($sec.VA + $sec.RawSize)) {
                $off = [int]($sec.RawPtr + ($rva - $sec.VA))
                if ($off -ge 0 -and $off -lt $b.Length) { return $off }
            }
        }
        return -1
    }

    function Read-DllName([uint32]$nameRva) {
        $nameOff = RvaToOff $nameRva
        if ($nameOff -lt 0) { return $null }
        $end = $nameOff
        while ($end -lt $b.Length -and $b[$end] -ne 0) { $end++ }
        return [System.Text.Encoding]::ASCII.GetString($b, $nameOff, $end - $nameOff)
    }

    $imports = @()
    if ($impRva -ne 0) {
        $descOff = RvaToOff $impRva
        while ($descOff -ge 0 -and ($descOff + 20) -le $b.Length) {
            $nameRva = [BitConverter]::ToUInt32($b, $descOff + 12)
            if ($nameRva -eq 0) { break }
            $dll = Read-DllName $nameRva
            if ($dll) { $imports += $dll }
            $descOff += 20
        }
    }
    if ($delayRva -ne 0) {
        $descOff = RvaToOff $delayRva
        while ($descOff -ge 0 -and ($descOff + 32) -le $b.Length) {
            $nameRva = [BitConverter]::ToUInt32($b, $descOff + 4)
            if ($nameRva -eq 0) { break }
            $dll = Read-DllName $nameRva
            if ($dll) { $imports += "$dll (delay)" }
            $descOff += 32
        }
    }

    if ($imports.Count -eq 0) {
        throw "GAGAL parse PE Imports pada '$ExePath' (daftar import kosong — fail-closed)!"
    }

    Write-Host "    PE Imports ($ExePath): $($imports -join ', ')" -ForegroundColor DarkGray
    $forbidden = $imports | Where-Object { $_ -match '^(?i)(vcruntime|api-ms-win-crt-|ucrtbase|msvcp|shcore|d3d11|winhttp)' }
    if ($forbidden) {
        throw "GAGAL Static CRT / Win7 check pada '$ExePath'! Ditemukan DLL terlarang: $($forbidden -join ', ')"
    }
}

Write-Host "==> [1/4] Build Modern Engine (GPUI Kit + WebView2)..." -ForegroundColor Cyan
cargo build --release
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "==> [2/4] Build Legacy Engine (Rust 1.77.2 + Static CRT, Win 7/10/11)..." -ForegroundColor Cyan
Push-Location legacy
cargo +1.77.2 build --release
$rc = $LASTEXITCODE
Pop-Location
if ($rc -ne 0) { exit $rc }

Write-Host "==> [3/4] Build Universal Single-EXE Launcher..." -ForegroundColor Cyan
Push-Location launcher
cargo +1.77.2 build --release
$rc = $LASTEXITCODE
Pop-Location
if ($rc -ne 0) { exit $rc }

Write-Host "==> [4/4] Verifikasi Static CRT & Win7 PE Imports..." -ForegroundColor Cyan
Assert-StaticCrtWin7Safe "legacy\target\release\sigita-display-legacy.exe"
Assert-StaticCrtWin7Safe "launcher\target\release\sigita-display.exe"

New-Item -ItemType Directory -Force -Path "dist" | Out-Null
Copy-Item "launcher\target\release\sigita-display.exe" "dist\sigita-display.exe" -Force
$sizeMb = [Math]::Round((Get-Item "dist\sigita-display.exe").Length / 1MB, 2)
$hash = (Get-FileHash "dist\sigita-display.exe" -Algorithm SHA256).Hash
Write-Host "`nSelesai! Universal single-exe siap di: dist\sigita-display.exe ($sizeMb MB)" -ForegroundColor Green
Write-Host "SHA-256: $hash" -ForegroundColor Green
