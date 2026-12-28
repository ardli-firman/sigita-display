# Sigita Display

Tampilkan antrean dari SIMRS di TV ruang tunggu sambil petugas tetap bekerja di layar utama. Sigita Display berjalan di Windows dari satu file `sigita-display.exe` tanpa memerlukan hak Administrator.

![Tab Antrean dengan kolom alamat halaman, API opsional, dan sakelar untuk menampilkan antrean di TV](docs/screenshots/Sigita-Antrean.png)

## Mulai menggunakan Sigita Display

1. Sambungkan TV ke komputer. Tekan **Windows + P** lalu pilih **Extend (Perluas)** agar TV dan layar petugas bisa menampilkan isi yang berbeda.
2. Jalankan `sigita-display.exe`. Di tab **Antrean**, isi alamat halaman antrean, misalnya `http://192.168.1.10:8080/antrian`. Isi alamat API hanya jika data antrean diperbarui melalui alamat terpisah yang bisa diakses langsung.
3. Buka **Layar** dan klik **Identifikasi layar**. Pilih **Otomatis** untuk satu TV, atau **Pilih sendiri** jika ada beberapa layar tambahan.
4. Klik **Simpan & terapkan**. Perubahan dari semua tab disimpan bersama. Pilih **Tutup ke tray** agar aplikasi tetap berjalan.

> **Hanya ada satu layar?** Gunakan **Layar → Simpan & pratinjau** untuk menguji tampilan. Setelah dikonfirmasi, pratinjau menggunakan layar utama. Jika antrean menutupi pekerjaan petugas, gunakan pintasan darurat yang tertera di tab **Otomatis**.

## Panduan tab pengaturan

| Layar | Otomatis |
| --- | --- |
| [![Tab Layar untuk memilih TV dan menguji tampilan](docs/screenshots/Sigita-Layar.png)](docs/screenshots/Sigita-Layar.png) | [![Tab Otomatis dengan sakelar, pengatur jeda, dan pintasan darurat](docs/screenshots/Sigita-Otomatis.png)](docs/screenshots/Sigita-Otomatis.png) |
| Cari ulang TV setelah kabel dipasang, kenali nomor layar, atau jalankan pratinjau. | Atur aplikasi saat masuk Windows, jeda mulai, sambung ulang, mode selalu di atas, dan pencegahan layar tidur. |

| Diagnostik | Edisi Legacy |
| --- | --- |
| [![Tab Diagnostik dengan log aplikasi dan tindakan pemeliharaan](docs/screenshots/Sigita-Diagnostik.png)](docs/screenshots/Sigita-Diagnostik.png) | [![Pengaturan Legacy dengan empat tab yang sama](docs/screenshots/Sigita-Legacy.png)](docs/screenshots/Sigita-Legacy.png) |
| Perbarui log, buka folder log, atau bersihkan log. Tombol **Hapus aplikasi** memerlukan konfirmasi. | Tata letak menggunakan kontrol Windows. Di **Diagnostik**, pilih lokasi browser jika perlu, buka log, atau hapus aplikasi. |

Klik gambar untuk melihat ukuran penuh. Tangkapan layar diambil dari jendela pengaturan Windows dalam sesi uji terpisah. Status TV, jumlah layar, dan pintasan darurat mengikuti kondisi komputer saat aplikasi dijalankan.

## Pemilihan engine

Launcher memilih engine saat aplikasi dijalankan.

| Hasil Deteksi Otomatis | Engine yang Dijalankan | UI Pengaturan | Display Engine |
|---|---|---|---|
| **Windows 10 (1809+) / Windows 11** + WebView2 + GPU DirectX 11 | **Modern Engine** | **GPUI Kit (`gpui-kit`)** | Embedded WebView2 (Edge Chromium) |
| **Windows 7 SP1 / Windows 8 / Windows 10 v1507–1803** / tanpa WebView2 / VGA tua | **Legacy Engine** | Native Win32 GUI (zero DX11) | Chrome / Edge / Chromium Kiosk terkelola |

Teknisi dapat menjalankan opsi berikut dari terminal.

- `sigita-display.exe --diagnose` — menampilkan hasil deteksi OS, WebView2, DirectX 11, dan engine yang terpilih.
- `sigita-display.exe --force-legacy` / `--force-modern` — memaksa engine tertentu untuk testing.

## Fitur Utama

- **Embedded WebView2 (Edge Chromium):** Borderless fullscreen di second screen, tersembunyi dari Taskbar & Alt-Tab, tidak mencuri fokus dari layar utama kasir/loket.
- **Autoplay Audio & Anti-Throttle:** Mengaktifkan `--autoplay-policy=no-user-gesture-required` agar suara panggilan antrean/TTS langsung berbunyi tanpa perlu klik, serta menonaktifkan background throttling Chromium.
- **Auto-Reconnect LAN:** Jika PC baru menyala dan jaringan lokal/server antrean belum siap, layar menampilkan status *Menghubungkan ke Server Antrian...* dan otomatis mencoba ulang berkala.
- **Multi-GPU & Hot-Plug Safe:** Mendeteksi semua monitor lintas iGPU Motherboard dan VGA External menggunakan Windows CCD DisplayConfig (`QueryDisplayConfig`) + `EnumDisplayMonitors`, menampilkan nama GPU & konektor (`HDMI`, `VGA`, `DisplayPort`, `USB`), dilengkapi tombol **Identifikasi Layar**.
- **Proteksi Layar Utama:** Jika TV/monitor kedua mati atau kabelnya dicabut, display antrean otomatis disembunyikan (tidak pernah lompat menutupi layar kerja utama). Tersedia tombol manual **Simpan & pratinjau** khusus untuk testing.
- **Pintasan darurat.** Tekan **Ctrl + Alt + Shift + S** untuk menyembunyikan antrean dan membuka pengaturan. Jika kombinasi itu tidak tersedia, aplikasi mencoba **Ctrl + Alt + Shift + H**. Periksa pintasan aktif di tab **Otomatis**.
- **System Tray Aktif:** Ikon indikator warna live (Hijau = Aktif, Kuning = Menunggu/Reconnect, Abu = Nonaktif, Merah = Error), otomatis muncul kembali jika `explorer.exe` restart (`TaskbarCreated`).
- **Auto-Start & Uninstall 100% Bebas UAC:**
  - Kedua engine berjalan dengan `asInvoker`. Modern menggunakan `PerMonitorV2`. Legacy mengikuti DPI sistem (`<dpiAware>true</dpiAware>`) untuk kompatibilitas Windows 7 SP1.
  - Auto-start via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` dengan opsi jeda startup agar driver VGA & LAN siap.
  - Terdaftar di **Windows Settings → Apps → Installed Apps** (`HKCU\...\Uninstall\SigitaDisplay`) dan memiliki tombol **Hapus aplikasi** di tab **Diagnostik**.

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

## Lokasi Penyimpanan Data (Per-User, Bebas Permission Error)

- Konfigurasi: `%APPDATA%\sigita-display\config.json`
- Data WebView2 & Log: `%LOCALAPPDATA%\sigita-display\`

## Update Manual (dari GitHub Releases)

Sigita Display **tidak pernah melakukan auto-update di background** agar layar antrean tidak pernah terganggu. Untuk memeriksa pembaruan, pilih salah satu cara berikut.

- Klik tombol **Cek pembaruan** di jendela Pengaturan (GPUI maupun Legacy), atau
- Klik kanan ikon System Tray → **Cek Update (Manual)...**

## Verifikasi pembaruan

- Berjalan di proses terisolasi (`--check-update`), sehingga gangguan internet/GitHub tidak akan memengaruhi atau membuat crash layar antrean.
- Selama unduhan berlangsung, display antrean tetap aktif penuh.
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

Pilih salah satu cara berikut.

- Klik **Diagnostik → Hapus aplikasi**, lalu konfirmasi.
- Buka **Windows Settings → Apps → Installed Apps → Sigita Display → Uninstall**.
- Atau jalankan dari terminal: `sigita-display.exe --uninstall`.
