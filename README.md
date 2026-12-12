<p align="center">
  <img src="assets/logo.svg" width="120" alt="apitape logo">
</p>

<h1 align="center">apitape</h1>

<p align="center">
  Offline API replay proxy: rekam trafik HTTP ke tape JSON yang bisa di-diff,<br>
  putar lagi saat offline. Secret dibersihkan secara default.
</p>

<p align="center">
  <a href="https://github.com/ezargg64-lgtm/apitape/actions/workflows/ci.yml"><img src="https://github.com/ezargg64-lgtm/apitape/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/license-MIT-24B3A7" alt="MIT">
  <img src="https://img.shields.io/badge/rust-stable-0E4440" alt="Rust">
  <img src="https://img.shields.io/badge/version-0.1.0-F2AA31" alt="version 0.1.0">
</p>

<p align="center">
  <img src="assets/demo.svg" alt="apitape terminal demo" width="820">
</p>

## Kenapa

Integration test sering gagal bukan karena kode kamu, tapi karena API pihak
ketiga kena rate limit, staging mati, atau koneksi putus. apitape merekam
respons API sekali, lalu memutarnya lagi persis sama — tanpa jaringan.

Pembeda utamanya: **secret-scrubbing secara default**. Tape yang kamu commit
ke repo tidak akan membocorkan `Authorization`, `Cookie`, API key, atau field
`password`/`token` di body JSON — semuanya tersimpan sebagai `<redacted>`.

## Fitur

- Tiga mode: `record` (forward + simpan), `replay` (full offline),
  `mimic` (replay kalau ada, record kalau belum).
- Tape satu file JSON yang enak di-diff di git.
- Matching replay: method + path + query terurut + body persis (setelah
  scrubbing). Urutan query dan nilai secret boleh beda, tetap match.
- Miss tidak diam: balas `404` JSON yang menyebut request terekam terdekat.
- Bind `127.0.0.1` saja secara default; bukan open proxy (target
  absolute-form ke host lain ditolak `403`).
- Batas aman: ukuran body, jumlah header, ukuran tape, timeout upstream.
- Upstream `http://` dan `https://`, satu binary native.

## Instalasi

```bash
# Cargo
cargo install --git https://github.com/ezargg64-lgtm/apitape

# npx (mengunduh binary native dari GitHub Releases + verifikasi SHA-256)
npx apitape --help
```

> Paket npm `apitape` disiapkan di folder [`npm/`](npm/) dan binary release
> tersedia di [GitHub Releases](https://github.com/ezargg64-lgtm/apitape/releases).
> Publish ke registry npm menyusul; sampai itu, jalur terverifikasi adalah
> cargo dan binary release.

## Cara pakai

```bash
# 1. Rekam dari API asli (arahkan client kamu ke http://127.0.0.1:8787)
apitape record --upstream https://api.example.com --tape tapes/api.json

# 2. Putar lagi tanpa jaringan sama sekali
apitape replay --tape tapes/api.json

# 3. Atau mimic: pakai tape kalau ada, rekam yang belum ada
apitape mimic --upstream https://api.example.com --tape tapes/api.json
```

Opsi: `--port` (default `8787`), `--host` (default `127.0.0.1`),
`--max-body-bytes` (default `1048576`), `--no-scrub` (berbahaya: secret
tersimpan utuh, jangan commit tape-nya).

Contoh tape hasil rekaman (perhatikan `<redacted>`):

```json
{
  "version": 1,
  "entries": [
    {
      "request": {
        "method": "GET",
        "path": "/devices/1",
        "query": [["api_key", "<redacted>"]],
        "headers": [["authorization", "<redacted>"]]
      },
      "response": {
        "status": 200,
        "headers": [["content-type", "application/json"]],
        "body": "{\"id\":1,\"name\":\"smartbin\",\"token\":\"<redacted>\"}"
      }
    }
  ]
}
```

Tape contoh siap replay ada di [`examples/api.json`](examples/api.json):

```bash
apitape replay --tape examples/api.json
curl "http://127.0.0.1:8787/devices/1?api_key=apa-saja"
# {"id":1,"name":"smartbin","token":"<redacted>"}
```

## Keamanan

- Header `Authorization`, `Cookie`, `Set-Cookie`, `x-api-key`, dan header
  lain yang namanya mengandung `token`/`secret`/`password`/`auth` di-redact.
- Query param `api_key`, `token`, `access_token`, `key`, `secret`,
  `password` di-redact.
- Field JSON dan form-encoded bernama secret di-redact, termasuk bersarang.
- Yang diteruskan ke upstream tetap nilai asli; yang dibersihkan hanya yang
  disimpan ke tape.
- Path tape dengan komponen `..` ditolak; header respons berisi CR/LF tidak
  pernah diteruskan (anti header injection).
- Bukan pengganti secret scanner: body non-JSON/form tidak di-scrub isinya.

## Exit codes

`0` ok, `1` error runtime (mis. port terpakai), `2` error pemakaian/konfigurasi
(termasuk tape rusak).

## Di luar cakupan (roadmap)

HTTPS MITM (client tetap HTTP ke apitape, upstream boleh HTTPS), WebSocket/SSE
streaming, dashboard, import HAR, chunked request body.

## Pengembangan

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

Test integrasi menjalankan proxy melawan upstream dummy lokal: membuktikan
secret tidak bocor ke tape, replay offline tetap jalan, mismatch memberi 404
yang jelas, dan guard open-proxy/body raksasa bekerja.

## Kontribusi

Issue dan pull request diterima. Sertakan test untuk perilaku baru, terutama
yang menyentuh scrubbing dan matching.

## Lisensi

MIT © 2026 Ahmad Subhi Maezar
