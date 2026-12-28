# NasJelly — project guide

NasJelly is a Jellyfin-compatible media server for QNAP NAS (Rust + axum), serving HLS via ffmpeg remux/transcode, with an optional USB hardware-transcode appliance (a postmarketOS phone driven as a V4L2 transcoder over libusb).

## Layout

- `src/` — root crate `nasjelly`. Modules: `api`, `config`, `discovery`, `hls`, `library`, `mkv`, `playback`, `probe`, `stream`, `vtt`, plus `usb_backend`/`usb_ctrl`/`usb_dev` (USB appliance; wired behind `[usb_device] enable`).
- `proto/` — workspace member `nasjelly-tc-proto`: framing codec for the USB appliance link.
- `app/` — Android Kotlin app (Gradle wrapper).
- `docs/plan-libusb-android-transcoding.md` — the full appliance plan; steps are lettered (H1, H3a, H3b…). Code comments and commits reference these step letters.
- `nasjelly.example.toml` — runtime config template (copy to `nasjelly.toml`).

## Build / verify

```
cargo fmt --all
cargo clippy --all-targets
cargo test --all
```

Default features include `usb` (rusb/libusb); the static musl QNAP release build runs without it. Some items are intentionally uncalled until a later plan step lands (`#[allow(dead_code)]` in `main.rs`) — don't remove them.

## Conventions

- Conventional commits with scopes, e.g. `feat(usb): ...`, `feat(proto): ...`; WIP steps get `WIP(<step>): <summary> - INTERRUPTED ... (resume point; not verified-green)`.
- Land work in small verifiable steps; when stopping mid-step, commit a WIP resume point and note what was not verified.

## Big-session protocol

- Keep each step's diff reviewable; run `cargo check`/clippy on the touched crate early, tests before declaring done.
- Use `/check` (format+lint+test) and `/handoff` (write a resume summary) from this session's prompt templates.