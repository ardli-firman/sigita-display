---
description: Guardrails arsitektur, kompatibilitas Windows 7/10/11, dan invariant keamanan runtime untuk Sigita Display.
---

# Sigita Display — Project Guardrails

## 1. Zero-UAC & Per-User Only
- Jangan pernah meminta hak Administrator/UAC. Manifest wajib `asInvoker`.
- Semua penyimpanan wajib per-user: `HKCU\...\Run\SigitaDisplay`, `HKCU\...\Uninstall\SigitaDisplay`, `%APPDATA%\sigita-display\`, dan `%LOCALAPPDATA%\sigita-display\`.
- Root `build.rs` (Modern Engine) **dilarang** menambahkan resource `MANIFEST` sendiri karena `gpui` sudah menanamkannya (`CVT1100: duplicate resource type:MANIFEST` akan memutus linking).

## 2. Proteksi Layar Utama & Fokus Petugas
- Mode `AutoSecondary` dan `Specific` di **kedua engine** (`src/monitor.rs` & `legacy/src/monitor.rs`) **wajib** mensyaratkan `!m.is_primary`. Layar utama hanya boleh dipakai lewat toggle manual `preview_on_primary`.
- Jangan pernah mencuri fokus jendela petugas: gunakan `SW_SHOWNOACTIVATE` dan `SWP_NOACTIVATE` (dilarang menggunakan `SW_RESTORE` atau `SetForegroundWindow` di loop/watchdog display).

## 3. Kompatibilitas Windows 7 SP1 & Dual Toolchain
- `legacy/` dan `launcher/` **wajib** tetap bisa dikompilasi dengan Rust `1.77.2` (`cargo +1.77.2`) dan `+crt-static` (nol dependensi `VCRUNTIME140.dll` / `api-ms-win-crt-*`).
- **DILARANG** mem-build release `legacy/` atau `launcher/` menggunakan `--manifest-path` dari root repo (Cargo membaca `.cargo/config.toml` dari CWD, sehingga `+crt-static` di `legacy/.cargo/config.toml` & `launcher/.cargo/config.toml` akan terabaikan!). Wajib masuk direktori (`Push-Location legacy` / `Push-Location launcher`) atau pakai `build-all.ps1` yang otomatis memverifikasi PE imports.
- Jangan menambah crate yang menarik dependensi `edition2024` (seperti `embed-resource 2.4` → `hashbrown 0.17.2`) ke `legacy/` atau `launcher/`. Kompilasi `.rc` langsung memakai Windows SDK `rc.exe`.
- DLL yang tidak dijamin ada di Windows 7 fresh (`winhttp.dll`, `d3d11.dll`, `shcore.dll`) wajib di-load secara dinamis via `LoadLibraryW`, bukan static import.

## 4. Win32, WebView2 & Runtime Safety Invariants
- **RefCell re-entrancy**: Lepaskan mutable borrow `RefCell` sebelum memanggil API Win32 yang dapat memicu re-entrancy `WndProc` (`DestroyWindow`, `TrackPopupMenuEx`, `SendMessageW`). Gunakan `try_borrow_mut()` di handler pesan.
- **Isolasi browser Legacy (`legacy/src/browser.rs`)**:
  - Validasi header PE (`MZ` + `PE\0\0`) sebelum spawn.
  - Jalankan proses dengan `CREATE_SUSPENDED`, wajib berhasil `AssignProcessToJobObject` sebelum `ResumeThread`.
  - Dilarang memakai fallback pencocokan jendela sembarang atau `taskkill` pada proses yang tidak terverifikasi di Job Object.
- **Health check Legacy (`legacy/src/health.rs`)**:
  - Semua network I/O (DNS/TCP/HTTP/HTTPS) wajib berjalan di background worker (`Condvar`), bukan UI thread.
  - Baca status line HTTP dalam loop hingga `\n` (tahan respons TCP terpecah).
  - Pisahkan flag `force_restart_browser` dari `force_recheck_health` agar tidak terjadi infinite `Checking` loop.
- **WebView2 Modern (`src/display.rs` & `src/host.rs`)**:
  - Ikat `NavigationId` saat `NavigationStarting` dengan `.entry(id).or_insert(...)` agar redirect HTTP tidak menimpa generasi awal, dan simpan event di `VecDeque`.
  - Validasi ulang topologi monitor secara live (`enumerate_monitors()`) di `handle_nav_result()`.
  - `recreate_after_crash()` tidak boleh memanggil `navigate()` langsung (serahkan ke `sync_display_and_status(true)` agar tidak terjadi navigasi ganda).
- **Sinkronisasi konfigurasi antar-engine**: Pertahankan field `browser_path` dan `#[serde(flatten)] extra` di `AppConfig` Modern dan Legacy agar penyimpanan dari satu engine tidak menghapus konfigurasi engine lain.

## 5. Manual-Only Crash-Safe Updater
- Updater **wajib 100% manual** (jangan pernah menambahkan pengecekan/unduhan otomatis di background).
- Wajib verifikasi SHA-256 terhadap asset `.sha256` resmi (batalkan update bila checksum tidak tersedia/tidak valid).
- Wajib gunakan exclusive lock (`OpenOptions::create_new(true)`) dengan state machine (`PREPARING` → `SWAPPING` → `WAITING_ACK` → `ROLLBACK_REQUIRED`), penggantian atomik `ReplaceFileW`/`MoveFileExW`, validasi pasangan `(target_exe, bak_path)`, serta readiness ACK tepat 4 field (`token|version|pid|state`).
- Jangan pernah menghapus `.bak` otomatis sebelum transaksi update dinyatakan berhasil.

## 6. PowerShell & CI Hygiene
- Di Windows PowerShell 5.1 dan `.github/workflows/release.yml`, periksa `if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }` setelah setiap perintah Cargo/native agar kegagalan tes tidak tertimpa perintah berikutnya.
- Saat membuat file JSON uji dari PowerShell 5.1 untuk dibaca Rust (`serde_json`), jangan pakai `Set-Content -Encoding UTF8` (menulis UTF-8 BOM); gunakan `[System.IO.File]::WriteAllText($path, $json, [System.Text.UTF8Encoding]::new($false))`.

## 7. Review Independen via Subagent (Wajib)
- Setiap kali ada update, bugfix, atau perubahan fitur, **wajib** spawn subagent reviewer independen (read-only / tanpa mengubah source code utama) untuk mengaudit diff, edge case Win32/WebView2/Win7, dan kepatuhan terhadap seluruh guardrail di `AGENTS.md` sebelum perubahan dianggap tuntas atau dirilis.

