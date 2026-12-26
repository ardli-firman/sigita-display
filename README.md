# Sigita Display

Aplikasi desktop Windows (Rust) untuk menampilkan website antrian local network ke **second screen** secara otomatis, stabil lintas **Motherboard (iGPU)** maupun **VGA External (dedicated / USB-HDMI)**, berjalan di **System Tray**, dan **100% bebas UAC / Administrator**.

Proyek ini dikemas menjadi **1 file tunggal (`dist\sigita-display.exe`)** yang otomatis mendeteksi spesifikasi PC saat dijalankan:

| Hasil Deteksi Otomatis | Engine yang Dijalankan | UI Pengaturan | Display Engine |
|---|---|---|---|
| **Windows 10 (1809+) / Windows 11** + WebView2 + GPU DirectX 11 | **Modern Engine** | **GPUI Kit (`gpui-kit`)** | Embedded WebView2 (Edge Chromium) |
| **Windows 7 SP1 / Windows 8 / Windows 10 v1507–1803** / tanpa WebView2 / VGA tua | **Legacy Engine** | Native Win32 GUI (zero DX11) | Chrome / Edge / Chromium Kiosk terkelola |

Opsi CLI diagnostik/override (opsional untuk teknisi IT):
- `sigita-display.exe --diagnose` — menampilkan hasil deteksi OS, WebView2, DirectX 11, dan engine yang terpilih.
- `sigita-display.exe --force-legacy` / `--force-modern` — memaksa engine tertentu untuk testing.

## Fitur Utama

- **Embedded WebView2 (Edge Chromium):** Borderless fullscreen di second screen, tersembunyi dari Taskbar & Alt-Tab, tidak mencuri fokus dari layar utama kasir/loket.
- **Autoplay Audio & Anti-Throttle:** Mengaktifkan `--autoplay-policy=no-user-gesture-required` agar suara panggilan antrian/TTS langsung berbunyi tanpa perlu klik, serta menonaktifkan background throttling Chromium.
- **Auto-Reconnect LAN:** Jika PC baru menyala dan jaringan lokal/server antrian belum siap, layar menampilkan status *Menghubungkan ke Server Antrian...* dan otomatis mencoba ulang berkala.
- **Multi-GPU & Hot-Plug Safe:** Mendeteksi semua monitor lintas iGPU Motherboard dan VGA External menggunakan Windows CCD DisplayConfig (`QueryDisplayConfig`) + `EnumDisplayMonitors`, menampilkan nama GPU & konektor (`HDMI`, `VGA`, `DisplayPort`, `USB`), dilengkapi tombol **Identifikasi Layar**.
- **Proteksi Layar Utama:** Jika TV/monitor kedua mati atau kabelnya dicabut, display antrian otomatis disembunyikan (tidak pernah lompat menutupi layar kerja utama). Tersedia tombol manual **Preview di Layar Utama** khusus untuk testing.
- **Pintasan Darurat Global (`Ctrl + Alt + Shift + S`):** Jika tampilan antrian salah monitor atau menutupi layar kasir saat **Always on Top** aktif, tekan **`Ctrl + Alt + Shift + S`** kapan saja untuk langsung menyembunyikan layar antrian (nonaktif persisten sehingga tidak muncul otomatis lagi) dan membuka jendela **Pengaturan**.
- **System Tray Aktif:** Ikon indikator warna live (Hijau = Aktif, Kuning = Menunggu/Reconnect, Abu = Nonaktif, Merah = Error), otomatis muncul kembali jika `explorer.exe` restart (`TaskbarCreated`).
- **Auto-Start & Uninstall 100% Bebas UAC:**
  - Embedded manifest `asInvoker` + `PerMonitorV2`.
  - Auto-start via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` dengan opsi jeda startup agar driver VGA & LAN siap.
  - Terdaftar di **Windows Settings → Apps → Installed Apps** (`HKCU\...\Uninstall\SigitaDisplay`) dan memiliki tombol **Uninstall Aplikasi** di UI Pengaturan GPUI.

## Build Windows (1 Perintah)

Jalankan [build-all.ps1](build-all.ps1) untuk membangun kedua engine sekaligus mengemasnya menjadi **1 file tunggal `dist\sigita-display.exe`**:

```powershell
.\build-all.ps1
```

Atau secara manual per bagian:

### 1. Modern Edition (GPUI Kit + WebView2 — Win 10 1809+ / Win 11)

```powershell
cargo build --release
# Output: target\release\sigita-display.exe
```

### 2. Legacy Edition (Native Win32 + Chrome/Edge Kiosk — Win 7 SP1 / Win 10 v1507 / Win 11)

Memakai toolchain **Rust 1.77.2** + **Static CRT (`+crt-static`)** agar langsung jalan di Windows 7 SP1 fresh tanpa perlu VC++ Redistributable (`VCRUNTIME140.dll`):

```powershell
rustup toolchain install 1.77.2 --profile minimal
cd legacy
cargo +1.77.2 build --release
# Output: legacy\target\release\sigita-display-legacy.exe
```

## Cara Pakai & Deployment

1. Salin `sigita-display.exe` ke komputer target (folder mana saja — tidak perlu Administrator).
2. Jalankan `sigita-display.exe`:
   - Pada pemakaian pertama (URL belum diisi), jendela **Pengaturan — Sigita Display** (GPUI Kit) langsung terbuka.
   - Masukkan URL website antrian lokal (misal `http://192.168.1.10:8080/antrian`).
   - Pilih mode **Otomatis Second Screen** (disarankan) atau pilih monitor spesifik, lalu klik **Simpan & Terapkan**.
3. Menutup jendela Pengaturan (`X` atau **Tutup ke Tray**) akan menyembunyikannya ke System Tray sementara display antrian tetap berjalan.
4. Saat komputer reboot, aplikasi otomatis berjalan di System Tray (`--autostart`) dan langsung menampilkan website antrian ke second screen tanpa memunculkan UAC.

## Lokasi Penyimpanan Data (Per-User, Bebas Permission Error)

- Konfigurasi: `%APPDATA%\sigita-display\config.json`
- Data WebView2 & Log: `%LOCALAPPDATA%\sigita-display\`

## Update Manual (dari GitHub Releases)

Sigita Display **tidak pernah melakukan auto-update di background** agar layar antrian tidak pernah terganggu. Untuk mengecek update secara manual:
- Klik tombol **Cek Update** di jendela Pengaturan (GPUI maupun Legacy), atau
- Klik kanan ikon System Tray → **Cek Update (Manual)...**

Keamanan & keandalan proses update:
- Berjalan di proses terisolasi (`--check-update`), sehingga gangguan internet/GitHub tidak akan memengaruhi atau membuat crash layar antrian.
- Selama unduhan berlangsung, display antrian tetap aktif penuh.
- Memverifikasi **ukuran file + header PE (`MZ`) + SHA-256 checksum** terhadap asset `.sha256` dari GitHub Releases.
- Menjalankan binary baru dari staging (`--swap-update`) untuk memastikan kompatibilitas OS sebelum mengganti `.exe` lama, memakai **backup `.bak` + rollback otomatis** jika terjadi kegagalan.

### Cara Membuat Rilis Baru di GitHub (GitHub Actions)

Workflow [.github/workflows/release.yml](.github/workflows/release.yml) otomatis mem-build `sigita-display.exe` Universal (Modern + Legacy), menjalankan semua unit test, membuat checksum `sigita-display.exe.sha256`, dan mempublikasikan GitHub Release saat Anda push tag versi:

```powershell
git tag v1.0.0
git push origin v1.0.0
```

Atau jalankan manual lewat tab **Actions → Release Sigita Display → Run workflow** di GitHub.

## Uninstall (Bebas UAC)

Pilih salah satu cara berikut:
- Klik **Uninstall Aplikasi** di pojok kiri bawah jendela Pengaturan GPUI, lalu konfirmasi.
- Buka **Windows Settings → Apps → Installed Apps → Sigita Display → Uninstall**.
- Atau jalankan dari terminal: `sigita-display.exe --uninstall`.
