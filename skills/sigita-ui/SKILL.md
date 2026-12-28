---
name: sigita-ui
description: Panduan desain dan uji visual Sigita Display. Gunakan saat mengubah pengaturan Modern atau Legacy, tipografi, ikon, tab, alert desktop, maupun screenshot README.
---

# Antarmuka Sigita Display

Baca [AGENTS.md](../../AGENTS.md) dan bandingkan dengan [README.md](../../README.md). Jalankan perintah dari root repo.

## Desain pengaturan

- Gunakan oranye `#FF832B` untuk header, tab aktif, dan sakelar. Padukan dengan latar krem `#FFF9EA`, panel putih, garis `#20201E`, dan bayangan tanpa blur. Bedakan status lewat teks atau ikon selain warna.
- Di `src/settings_ui.rs`, gunakan Arial dan `gpui::FontWeight::BLACK` (900) untuk nama aplikasi, tab, dan judul bagian. Nama keluarga langsung `Arial Black` pernah menghasilkan teks tipis di GPUI. Acuan ukuran Modern adalah 22 px untuk merek, 18 px untuk judul, 15 px untuk tab, dan 14 px untuk petunjuk. Pertahankan Consolas untuk log.
- Di `legacy/src/settings_wnd.rs`, gunakan `CreateFontW` dengan Arial Black 900 untuk judul dan tab, Arial untuk teks biasa dan tombol. Ukur label dengan `DrawTextW` dan `DT_CALCRECT`, sisakan ruang untuk ikon dan padding. Lepaskan setiap `HFONT` milik aplikasi setelah kontrol dihancurkan.
- Gunakan ikon GPUI yang tersedia dan gambar garis GDI di Legacy. Sertakan label pada aksi penting. Hindari ketergantungan pada font simbol Windows terbaru.

## Alur petugas

1. **Antrean** memuat alamat utama, API SIMRS opsional, dan sakelar tampilan TV.
2. **Layar** memuat identifikasi, deteksi ulang, pemilihan TV, dan pratinjau manual. Pastikan pembatalan dialog atau pintasan darurat menggagalkan permintaan pratinjau lama.
3. **Otomatis** memuat startup, jeda, sambung ulang, layar tetap menyala, selalu di atas, dan status pintasan darurat.
4. **Diagnostik** memuat log dan konfirmasi penghapusan aplikasi. Pertahankan pilihan lokasi browser khusus Legacy.

Pertahankan akses ke status, cek pembaruan manual, muat ulang TV, simpan semua tab, dan tutup ke tray. Saat validasi gagal, tampilkan tab yang berisi kolom bermasalah. Uji perpindahan tab dengan isian yang belum disimpan.

Untuk alert desktop, sebut **TV antrean** dan tindakan praktis bagi petugas. Tampilkan ringkas di tengah atas sesuai resolusi. Pertahankan fungsi pindah posisi pada ikon X. Hindari tombol pengaturan dan peringatan hanya karena loading lambat. Uji gangguan lalu pemulihan data sampai alert hilang.

## Verifikasi dan screenshot

1. Ikuti [panduan build](../../.agents/skills/sigita-build-release/SKILL.md) dengan batas isolasi dan cleanup di AGENTS.md bagian 8. Gunakan akun uji atau VM dan data contoh. Pastikan host petugas tidak aktif sebelum menjalankan `target\release\sigita-display.exe --settings` karena jendela otomatis meminta status lewat IPC. Jangan simpan atau jalankan pratinjau di akun petugas karena pengaturan bisa menulis ke HKCU. Mode pengaturan mandiri tidak membuktikan bahwa host, TV, atau pintasan global aktif.
2. Di desktop Windows interaktif, tampilkan tab Legacy memakai tes berikut. Pastikan satu tes dijalankan dan lulus.

   ```powershell
   $previous = $env:SIGITA_TEST_SHOW_TABS
   Push-Location legacy
   try {
       $env:SIGITA_TEST_SHOW_TABS = '1'
       cargo +1.77.2 test --locked changing_tabs_preserves_edits -- --ignored
       if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
   } finally {
       $env:SIGITA_TEST_SHOW_TABS = $previous
       Pop-Location
   }
   ```

3. Periksa empat tab, kontras, ikon, teks panjang, fokus, scroll dan akses tombol bawah. Coba Modern pada 840 × 650 serta lebar 660 px. Periksa Legacy pada desktop 768p dan skala DPI berbeda jika tersedia. Laporkan batas pengujian aktual.
4. Ambil area klien jendela yang cocok dengan PID uji, misalnya lewat `PrintWindow`. Periksa PNG supaya tidak kosong atau menangkap aplikasi lain. Gunakan nama `Sigita-Antrean.png`, `Sigita-Layar.png`, `Sigita-Otomatis.png`, `Sigita-Diagnostik.png` dan `Sigita-Legacy.png` di `docs/screenshots/`. Perbarui gambar terdampak dan cek kapitalisasi, teks alternatif, serta tautan relatif README.
