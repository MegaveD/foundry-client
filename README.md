# Foundry Client

> **Русская версия:** [README.ru.md](README.ru.md)

**Foundry Client** is a lightweight, standalone Windows desktop companion app (built with **Rust + Tauri 2 + WebView2**) designed to make playing and hosting **Foundry Virtual Tabletop v13** (especially heavy `dnd5e` campaigns) dramatically faster, smoother, and more resilient over residential internet, Radmin VPN, or reverse tunnels (Tuna / Cloudflare).

It works **on top of your licensed Foundry VTT installation** — it does **not** replace, redistribute, or modify Foundry's core files.

---

## Why Foundry Client?

Out of the box, Foundry VTT serves every static asset over HTTP/1.1 with `Cache-Control: no-cache`, sends uncompressed MP3/PNG files, limits browsers to 6 concurrent connections, and permanently marks a music track as `FAILED` if a single load hits the 30-second timeout. Over VPNs or free tunnels, this causes missing character icons, dead music, stalled tokens, and slow scene transitions.

**Foundry Client fixes all of these without breaking Foundry:**

### For Players
- **Local Caching Proxy (`fc-proxy`):** Maps, tokens, icons, audio, video, and fonts are downloaded once and served instantaneously from local disk (`HIT` / `REVALIDATED` / `STALE` fallback if the host briefly drops).
- **Preload Assets Before Game («Скачать заранее»):** Downloads the host's asset manifest ahead of session time with configurable bandwidth throttling, pause/cancel, and instant skip of already-cached files.
- **Smart Cache Matching & Cookie Isolation:**
  - Each server runs on its own `<id>.localhost:<port>` subdomain so cookies and Foundry logins never collide across different GMs.
  - When a GM's free Tuna or Cloudflare tunnel URL changes, pasting the new invite automatically matches the GM's `host_id` from the manifest and updates the existing server **without losing your multi-GB disk cache**.
- **In-Game Resilience (`fixes.js`) & Diagnostic HUD (`F9`):**
  - Automatically recovers failed or stalled playlist/ambient music streams instead of leaving them dead until reload.
  - Retries failed `<img>` icons and PixiJS canvas textures.
  - Monitors Socket.IO health via active ping probes instead of waiting for Foundry's 10-minute `pingTimeout`.
  - Unobtrusive collapsible HUD pill in the game window (toggle with `F9`) showing live ping in milliseconds, rescued asset count, and 1-click **Repair Audio** / **Reload** buttons.

### For Game Masters (Host Mode)
- **One-Click Server & Path Auto-Detection:** Automatically detects standard Foundry VTT install/data folders on Windows, checks Node.js version compatibility (20–22), launches/stops Foundry cleanly with live logs, and opens your GM window with **«Войти в игру»**.
- **Built-in Tunnel Support (`Tuna` & `Cloudflare Tunnel`):** Launch `tuna` or `cloudflared` directly from the Master tab (or automatically with the server) — the public `https://…/join` link is captured automatically and ready to copy in one click.
- **Non-Destructive Media Optimization (`mp3/wav → ogg/opus` & `png/jpg → webp`):**
  - Uses FFmpeg to transcode heavy audio (≥ 200 KB) to Opus and heavy maps/images (≥ 250 KB) to WebP — shrinking download sizes by **3× to 5×**.
  - **Original files are never modified or deleted:** compressed twins live in `Data/fc-media-opt/` and are linked via `fc-asset-manifest.json`. Foundry Client players transparently receive the lightweight Opus/WebP versions (with automatic fallback to originals on 404), while regular browser players continue receiving untouched originals.
- **Active-World Manifest Filter:** Optionally limits `fc-asset-manifest.json` to the currently selected world, its game system, and enabled modules — cutting preload size by skipping unrelated worlds and systems.
- **1-Click World Backups (with Auto-Backup):** Archives `Data/worlds/<world>` into timestamped ZIPs in `Backups/` (skipping LevelDB `LOCK` files and automatically pruning old backups beyond the last 5 to the Windows Recycle Bin).
- **Module Manager:** Install modules from `module.json` manifest URLs, check and apply updates, enable/disable safely (locked while Foundry is running), remove to Windows Recycle Bin, and export/import module sets.
- **Built-in Auto-Updater:** Checks GitHub Releases on startup and via the topbar button, verifies PE headers and optional `.sha256` checksums, atomically swaps the single `.exe`, and restarts automatically.

---

## Architecture

```
foundry-client/
├── crates/
│   ├── fc-proxy/       # Player caching HTTP/WebSocket proxy, Range support, manifest, prefetch
│   └── fc-master/      # GM tools: Foundry process manager, module manager, asset manifest,
│                       # FFmpeg media optimizer (Opus/WebP), tunnel manager, world backups
├── src-tauri/          # Tauri 2 desktop app, WebView2 game window, auto-updater, fixes.js HUD
└── ui/                 # Lightweight dark-themed HTML/CSS/JS frontend (zero bundler)
```

---

## Quick Start

Download the single standalone **`foundry-client.exe`** from [GitHub Releases](https://github.com/MegaveD/foundry-client/releases/latest). No extra DLLs or installers are required (Windows 10 / 11 with built-in WebView2).

- **Players:** Open **Игрок** → **Добавить** → paste the invite link from your GM (`http://IP:30000/join`, Radmin `26.x.x.x`, or `https://…tuna.free/join` / `trycloudflare.com/join`) → **Подключиться** (or click **Скачать заранее** before game time).
- **GMs:** Close standard Foundry if open → open **Мастер** → verify auto-detected folders (or click **Автопоиск**) → select your world → click **Запустить** and **Войти в игру** → start a built-in tunnel or copy your invite link for players.

---

## Building from Source

Requirements (Windows 10/11):
- **Visual Studio Build Tools 2022** (Desktop development with C++ / Windows SDK)
- **Rust** (`stable-x86_64-pc-windows-msvc` toolchain — links `WebView2Loader` and VC++ runtime statically into a single `.exe`)
- **Tauri CLI v2** (`cargo install tauri-cli --version "^2" --locked`)

```powershell
# Run all unit & integration tests
cargo test --workspace

# Build single standalone release executable
cd src-tauri
cargo +stable-x86_64-pc-windows-msvc tauri build --no-bundle
```

Output binary: `target\release\foundry-client.exe` (no external DLLs required).

For developer and agent notes, see [AGENTS.md](AGENTS.md).
