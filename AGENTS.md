# drmod-rs — agent & developer reference

Rust workspace for a **Metal Gear Rising: Revengeance** (32-bit) mod: DX9 hook + ImGui overlay,
segment autosplitter, TAS record/replay, an HTTP automation API, a multiplayer server, and tools.
This file is the operational and architecture reference for coding agents; focused deep dives live in
`docs/` and the tool READMEs.

## Project overview

- **`drmod-core`** — the mod library (`drmod_rs_lib`): DX9 hook + ImGui overlay, game memory reads,
  HTTP API on `127.0.0.1:5223`, TAS record/replay. Windows i686 only (32-bit game).
- **`drmod-injector`** — the self-injecting launcher `drmod.exe` for Windows (embeds the DLL via
  `include_bytes!`). Windows i686 only.
- **`drmod-hudhook`** — vendored DX9-only hudhook fork (0.9.0, tracks upstream; own README).
- **`drmod-server`** — multiplayer relay (axum 0.8 + tokio, Docker) — cross-platform / Linux VPS.
- **`drmod-protocol`** — shared TCP JSON + UDP `PositionPacket` types.
- **`drmod-replay-types`** — shared replay DTOs (`InputUnit`/`PlayerState`/`CameraState`/`EnemyState`,
  `#[repr(C)]`) + `to_bytes`/`from_bytes` (on-disk BLOB layout), `input_bits` (action bits in
  `InputUnit`), `key_codes` (game key-code encoding in `m_aKeysDown` words: bit order reversed,
  `0x8000_0000 >> (code & 31)`), `script` (`POST /script/run` DTO: `ScriptRequest`/`ScriptCommand`/
  `ScriptInput`/`ScriptTrigger`/`RestartSpec`/`EnemyCondition` + `MAX_SCRIPT_FRAMES`).
- **`drmod-script`** — shared script formats: `dsl` (`.tas` text), `json` (API JSON + limits),
  `model`, `frames`/`projection`, `record` (recorded frames → document). Used by the mod, editor and
  CLI. The mod accepts `.tas` directly (`POST /script/run.tas`, `GET /script/{id}.tas`,
  `GET /logs.tas`).
- **`drmod-cli`** — `drmod-tas` (`run`/`get`/`state`/`export`): own HTTP client, no GUI deps. Cross-platform.
- **`drmod-dbdump`** — `runs.db` → CSV/Parquet (90 flat columns, incl. nearest enemy `enemy_*`) +
  `--script` (recording → HTTP API JSON via `drmod-script::record`). Cross-platform.
- **`drmod-script-gen`** — generates editor golden JSON fixtures from the shared DTOs and accepts
  the editor's own JSON back. Cross-platform.
- **`drmod-tas-editor`** — the only TAS editor: `dear-app` (winit/wgpu/docking) + `dear-imgui-cte`
  (text editor) + `dear-file-browser`. One crate (binary + library), own `[workspace]`, cross-platform.
  Six separate dockable panels (mod, scripts, run, frames, script, commands). The Reactor/C# sibling
  has been removed.
- **`drmod-core` helpers** — segment autosplitter with SQLite persistence + ghost replay; multiplayer
  position sync (TCP + UDP); world-to-screen projection; debug panel (debug builds); HTTP API; headless
  runs (`POST /render`); TAS reproducibility (`POST /dt`, `/rng`, `/fps`); console-style cutscene skip;
  startup logo skip.
- Built with [hudhook](https://github.com/veeenu/hudhook) (vendored DX9 fork) and
  [imgui-rs](https://github.com/imgui-rs/imgui-rs).

## Reference docs & conventions

- `docs/*.md` — focused deep dives: `API.md`, `HEADLESS.md`, `PHASE.md`, `SCRIPT_DSL.md`, `PITFALLS.md`,
  `REPLAY.md`, `REPLAY_FINDINGS.md`, `REPLAY_CROSS_REVIEW.md`, `INPUT_STATUS.md`, `ENEMY_TRACKING.md`,
  `LIGHTNING_STRIKE.md`, `SCRIPT_TUNING.md`, `DESYNC_ANALYSIS.md`, `STYLE_REVIEW.md`, `LINUX.md`.
- Per-tool READMEs: `drmod-dbdump/`, `drmod-script-gen/`, `drmod-tas-editor/`, `tools/*/`, `vendor/asi-loader/`.
- `README.md` is Russian; `AGENTS.md` and `docs/` are English. **Keep UI strings Russian.**
- Repo commit rule: when architecture/dependencies/modules change, update this file (summary + pointer;
  details go in `docs/`).

## Build

### Targets and hosts

- **Default build = host target.** The root `.cargo/config.toml` no longer forces a cross target.
  `cargo build --release` at the root builds the cross-platform `default-members` (`drmod-protocol`,
  `drmod-replay-types`, `drmod-script`, `drmod-server`, `drmod-cli`, `drmod-dbdump`,
  `drmod-script-gen`) for the host architecture. On Windows host that is x86_64 Windows, on Linux
  that is x86_64 Linux.
- **The mod and injector stay 32-bit Windows** (the game is a 32-bit Windows process). They are
  workspace members but not root default-members. Build them with:
  - `cargo xtask build-mod` (or `cargo build-mod` alias) — on Windows uses native MSVC cargo; on Linux
    uses `cargo xwin` + `clang-cl`/`lld-link` + the downloaded x86 CRT/SDK. Target is always
    `i686-pc-windows-msvc` with `-C target-feature=+crt-static`.
  - `cargo xtask build` additionally packages `out/drmod-rs.zip` and `out/drmod-asi.zip`.
- Prerequisites: Rust + `rustup target add i686-pc-windows-msvc`.
  - Windows: MSVC build tools (linker + Windows SDK) for i686; native cargo handles the mod.
  - Linux (Omarchy/Arch): `clang`, `llvm-lib` (llvm/clang), system `lld` (provides `lld-link`),
    `cargo-xwin`. On Omarchy: `sudo pacman -S --needed lld clang llvm` and
    `cargo install --locked cargo-xwin`; remove any local `~/.local/bin/lld-link` shim after
    installing system `lld`. `cargo xwin` needs `--xwin-arch x86` (its default is only
    x86_64/aarch64); xtask passes it automatically. See `docs/LINUX.md`.
- On Linux, run game/Proton with `WINEDLLOVERRIDES="d3d9=n,b"` so the ASI loader `d3d9.dll` is loaded
  natively while DXVK still provides D3D9. Install `vendor/asi-loader/d3d9.dll` + `plugins/drmod_rs_lib.asi`
  into the game folder (or use the editor's Install button).
- Package name ≠ output name: `drmod-core` → lib `drmod_rs_lib`; `drmod-injector` → bin `drmod`;
  `drmod-dbdump` → bin `dbdump`; `drmod-script-gen` → bin `script_gen`; `drmod-cli` → bin `drmod-tas`;
  `drmod-tas-editor` → bin `drmod-tas-editor`, lib `drmod_tas_editor`. All share root `target/`
  (editor and xtask have their own workspaces/targets).
- `drmod-injector` embeds the DLL via `include_bytes!("../target/i686-pc-windows-msvc/{debug,release}/drmod_rs_lib.dll")`
  — keep `target/` at the workspace root.
- `drmod-tas-editor/build.rs` builds the mod via nested cargo (`cargo xwin ...` on Linux, native cargo
  with `--target i686-pc-windows-msvc` on Windows), PE32-checks the vendored ASI loader, and embeds
  both into `OUT_DIR/Mod/` for `include_bytes!`. `TAS_EDITOR_SKIP_MOD_BUILD=1` skips the nested build
  but not the "DLL must exist" check. It strips leaked `RUSTFLAGS`/jobserver env so editor and root
  builds share one cache.
- Workspace root, editor and xtask set `resolver = "3"` (edition 2024).
- Release version (`vX.Y.Z`) lives once in root `[workspace.package] version`; first-party members
  inherit it with `version.workspace = true`. The editor has its own `[workspace.package]` and must be
  bumped in the same commit; `drmod-hudhook` keeps literal `0.9.0`. Only `drmod-core` surfaces it
  (`CARGO_PKG_VERSION` → `GET /health`).
- Cargo resolves `.cargo/config.toml` from the **cwd's ancestors, not the manifest path**;
  `--manifest-path` does not switch configs. The root config only keeps `[target.i686-pc-windows-msvc]`
  rustflags and host aliases now.

### Build automation (`cargo xtask`)

`cargo xtask` alias runs `run --release --manifest-path xtask/Cargo.toml --`. `xtask/` is its own
workspace; everything it publishes lands in root `out/`.

- `cargo xtask build-mod` → builds `drmod.exe` + `drmod_rs_lib.dll` into
  `target/i686-pc-windows-msvc/release/` (cargo-xwin on Linux).
- `cargo xtask build` → the above + `out/drmod-rs.zip` (launcher) + `out/drmod-asi.zip`
  (`plugins/drmod_rs_lib.asi` + `d3d9.dll` + `readme.txt`).
- `cargo xtask build-tools` → builds `dbdump`, `drmod-tas`, `dump-replay-input` for the **host**
  target into `out/`; CLI archive `out/drmod-tas.zip` on Windows, `out/drmod-tas-linux.zip` on Linux.
- `cargo xtask pack-editor [--skip-cargo]` → `out/drmod-tas-editor/` + `out/drmod-tas-editor.zip`
  (host binary, `.exe` on Windows; Linux archive `out/drmod-tas-editor-linux.zip`). Always builds;
  `--skip-cargo` sets `TAS_EDITOR_SKIP_MOD_BUILD=1` for the nested editor build only.
- `cargo xtask test-api [--eject]`, `cargo xtask test-connect` — smoke tests (game+mod / server).
- `cargo xtask install-hooks` → wires `.githooks/pre-commit`.

Host aliases in root `.cargo/config.toml`: `cargo dbdump`, `cargo script-gen`, `cargo cli`,
`cargo server`, `cargo editor` (host target), plus `cargo build-mod`. `cargo xtask build` / `pack-editor`
on Windows produce the historical Windows release artifacts; Linux runs produce native Linux tools.

## Test

- **CI does not run tests/lints on every push.** `build.yml` builds/packages on `v*` tags; `deploy.yml`
  deploys the server on pushes to `main`. Run verification yourself.
- Editor (largest suite, headless): `cd drmod-tas-editor && cargo test` (native on Linux/Windows).
  Golden fixtures live in `drmod-tas-editor/tests/fixtures/golden/` and are shared with
  `drmod-script-gen`.
- Native workspace tests: `cargo test --workspace --exclude drmod-core --exclude drmod-injector --exclude drmod-hudhook`
  (or just `cargo test` — root default-members are the portable crates).
- Mod core unit tests: `cargo test -p drmod-core --target i686-pc-windows-msvc` (needs linker / fallback
  to Wine or actual Windows; do not run on host without the i686 target). `drmod-hudhook` tests
  `dx9`/`hook` open a real DX9 device for ~7 s and `inject` tests are `#[ignore]`d — test only the
  crate you changed.
- Smoke tests need running game+mod or server: `cargo xtask test-api` (`--eject` unloads DLL),
  `cargo xtask test-connect`.
- `clippy.toml` only raises thresholds. Formatting is plain rustfmt defaults (`max_width = 100`), no
  `rustfmt.toml`; `cargo fmt --check` must be clean in root workspace, `drmod-tas-editor`, `xtask` and
  `tools/disasm`; `.gitattributes` pins `*.rs` to LF. See `docs/STYLE_REVIEW.md`.

## Architecture & layout

```
Cargo.toml           # [workspace] members + [profile.release]/[profile.test]
drmod-core/          # The mod library: DX9 hook + ImGui overlay (library only)
├── src/
│   ├── lib.rs       # HUD library — DX9 hook, ImGui overlay, game memory, main loop
│   ├── api.rs       # HTTP API (127.0.0.1:5223) — scripts, state, ring-buffer logs
│   ├── segment.rs   # Segment tracking — start conditions, ASL-based finish triggers, DB cleanup
│   ├── ui.rs        # ImGui windows — debug panel (debug only), multiplayer, settings
│   ├── game/        # Player (Pl0000), camera (cCameraGame), menu status, phases, cutscene/intro skip
│   ├── net.rs       # TCP + UDP client for multiplayer
│   ├── overlay.rs   # world_to_screen projection, draw_world_pos
│   ├── render_hooks.rs # Headless mode (`POST /render`): skip flags + MinHook stubs
│   ├── settings.rs  # Persisted settings (SQLite settings table)
│   ├── d3d_render.rs / skeleton.rs
│   ├── logger.rs    # Debug/state logs in %LOCALAPPDATA%\drmod\ (debug builds always, release only DRMOD_LOG)
│   └── tas/         # addresses.rs, db.rs, replay.rs, hooks.rs, watch.rs, types.rs
│       └── hooks.rs # MinHook input hooks (updateInputUnit/isKeybind*/KeyInput), frame updater, randRange/randFloat, raw input
drmod-injector/      # The injector binary `drmod` (embeds DLL via include_bytes!)
drmod-server/        # Multiplayer server (axum 0.8 + tokio, Docker) (+ own Dockerfile/compose)
drmod-protocol/      # Shared protocol types (TCP JSON + UDP binary PositionPacket)
drmod-replay-types/  # Shared replay DTOs + to_bytes/from_bytes + input_bits + script DTOs
drmod-script/        # Shared script formats: DSL text, API JSON, frame views + record converter
drmod-cli/           # drmod-tas: run/get .tas, state, export log ring → .tas
drmod-dbdump/        # Replay frames → CSV/Parquet + --script
drmod-script-gen/    # Script JSON fixtures for the editor's round-trip tests
drmod-hudhook/       # Vendored hudhook fork, cut to DirectX 9 only (own README)
drmod-tas-editor/    # TAS Editor: dear-app + dear-imgui-cte; own [workspace]; build.rs embeds mod payload
tools/               # demo/, desync_analysis/, script_tuning/, script_size/, disasm/
xtask/               # Build automation; own [workspace]; reached via `cargo xtask`
ref/                 # Read-only reference git submodules (mgr-plugin-sdk, livesplit_asl_mgrr, …)
vendor/              # Third-party binaries/C sources: asi-loader/, minhook/, fonts/ (Noto fallback)
```

- `drmod-core/src/lib.rs` is the mod entrypoint (hudhook DX9 render loop). `api.rs` HTTP API on
  `127.0.0.1:5223`; `game/` memory reads/offsets; `tas/` record/playback + SQLite
  (`%LOCALAPPDATA%\drmod\runs.db`, under Proton:
  `~/.local/share/Steam/steamapps/compatdata/235460/pfx/drive_c/users/steamuser/AppData/Local/drmod/runs.db`);
  `render_hooks.rs` = headless.
- `drmod-cli`/`drmod-tas-editor` resolve the game folder cross-platform: Windows via Steam registry
  `HKCU\Software\Valve\Steam\SteamPath` + `libraryfolders.vdf`; Linux via `STEAM_COMPAT_CLIENT_INSTALL_PATH`
  or `~/.local/share/Steam` / `~/.steam/steam` + `libraryfolders.vdf`.
- Window focus by tools: Windows uses Win32 (`SetForegroundWindow` etc.); Linux uses Hyprland IPC
  (`hyprctl`), supporting Hyprland 0.57+ Lua dispatch (`hl.dsp.focus({ window = "address:..." })`) with
  fallback to classic `focuswindow address:...`, finding the window by title/class containing
  `metal gear rising` (the Proton game window has class `steam_app_235460`).
- Editor settings: Windows `%LOCALAPPDATA%\drmod-tas-editor\settings`; Linux
  `$XDG_CONFIG_HOME/drmod-tas-editor/settings` (default `~/.config/...`).
- Editor mod install writes `d3d9.dll` + `plugins/drmod_rs_lib.asi`; on Linux the panel/install message
  shows the Proton launch-option hint (`WINEDLLOVERRIDES="d3d9=n,b" %command%`).
- Fonts: the mod measures UI with Segoe UI Variable on Windows; `drmod-core/build.rs` embeds the
  vendored `vendor/fonts/NotoSans-Regular.ttf` when the Windows font path is unavailable (Linux
  cross-build). UI strings are Russian, so a Cyrillic-capable font is required.
- `test_inputs/*.json` = HTTP script fixtures; `tools/` = Python analysis + `tools/disasm`.

## Memory offsets

All addresses are relative to the game module base (`GetModuleHandleA(null)`).

### Player object (Pl0000)
Static pointer: `base + 0x177B4A4` → dereference to get player object.

| Offset | Type | Field |
|--------|------|-------|
| `0x50` | `f32` | Position X |
| `0x54` | `f32` | Position Y |
| `0x58` | `f32` | Position Z |
| `0x870` | `i32` | Current HP |
| `0xB74` | `i32` | Sword hidden flag |
| `0x13FC` | `i32` | Sword state |

### PlayerManagerImplement
Static pointer: `base + 0x17EA100`.

| Offset | Type | Field |
|--------|------|-------|
| `0xE0` | `i32` | Main weapon ID |
| `0xE4` | `i32` | Custom weapon ID |
| `0xE8` | `i32` | Sub weapon ID |

### Game state

| Address | Type | Field |
|---------|------|-------|
| `base + 0x17E9F9C` | `i32` | GameMenuStatus (0–18; 1 = InGame, 3 = PauseMenu, 6 = CutscenePause (`cEventPauseMenu`, console menu with Skip), 8 = Mission Fail, 12 = Pause1 (immediately sets 1 = InGame, no handler), 18 = ProcessOutOfPause; table in `docs/PHASE.md`) |
| `base + 0x1764670` | `i32` | Current mission ID |
| `base + 0x1764674` | `*const i8` | Current mission name string |
| `base + 0x14B9181` | `*const i8` | gStr — game location string |
| `base + 0x14B91AD` | `*const i8` | gStr2 — game location string 2 |
| `base + 0x14B91A8` | `*const i8` | gStr4 — mission identifier ("P118", "EV60", etc.) |
| `base + 0x19D0814` | `u32` | Global AI-decision LCG state (`randRange` `0x9DE2A0` / signed `0x9DE2D0` / `randFloat` `0x9DE300`; `state = state*214013 + 2531011`, output `state>>16`) — `POST /rng` |

### Frame pacer (frame cap, `POST /fps`)
FPS is held by a **software pacer**, not vsync. Mechanism and modes: `docs/API.md` §3.13.

| Address | Type | Field |
|---------|------|-------|
| `base + 0x1B206EC` | `u32` | Pacer frame period in 3 ms units: `3000·period_s` → `50` = 1/60 s, `100` = 1/30 s; `0` → no wait |
| `base + 0x1B206F0` | `u32` | Previous frame stamp (same 3 ms units) |
| `base + 0x1B206D0` | `u32` | Frame mode: `1` = 30 FPS, `0` = 60 FPS |
| `base + 0x1B206D4` | `*mut` | Live `IDirect3DDevice9` (vtable is target of `skip_draw` stubs); `IDirect3D9` — `base + 0x1B206D8`; windowed `D3DPRESENT_PARAMETERS` — `base + 0x1B20620`, fullscreen — `base + 0x1B205E8` |
| `0xB98070` | fn | **Pacer** (called from main loop `0xB9D650`); `Present` — `0xB97F90` (vtable `+0x44`) |
| `0xB98AD0` | fn | Period setter (same code as `0xB98140`): `mode 1` → 1/30, otherwise 1/60 |
| `.rdata` | const | `0.016666667` (1/60), `0.033333335` (1/30); `[0x16B6980]` = `3.0`, `[0x16C5358]` = `1000.0` — "seconds → 3 ms" multipliers |

The mod (`api::apply_fps_cap`, called at start of render) rewrites `[0x1B206EC]` every frame: render
runs inside `Present`, i.e. after the setter and before the pacer waits. With `POST /dt {"fixed":true}`
a lifted cap speeds runs up (measured 2026-09-13: `period=0` → 238 engine FPS, 3.96× real time; game
cap → 58.9, 0.98×).

### Camera
Static pointer: `base + 0x17EA1D0` (`cCameraGame::Instance`). Offset `0x200`: `[f32; 16]`
view-projection matrix.

### Enemies (debug panel, `read_enemies`)
Scene entities come from `EntitySystem`: `ms_Instance` = `base + 0x17E9A98`, list `m_EntityList`
at `+0x38` (size `+0x0C`, first node `+0x14`, iterate via `+0x08`). On `Entity`: name `+0x04`,
Behavior (m_pSceneModel) `+0x3C`, m_pInstance `+0x48`; on Behavior: position `+0x50`, HP `+0x870`,
animation `+0x618`, animation frame number `+0x8B4`. Enemy filter: names `Em*`/`Ba*`/`Pl001*`
(player excluded), position not (0,0,0), HP 1..1 000 000. Enemy animation is written by setter
`0x68CAF0`, called by action state machine `0x739F00`; action is chosen via the global LCG at
`base + 0x19D0814`. Full analysis: `docs/ENEMY_TRACKING.md`.

### Animation (Raiden)
3-level pointer chain: `base + 0x019C14C4 → +0x788 → +0x618`; final `i32` = `rAnim`.

## Segment tracking & database

- **Start conditions:** position-gated table `START_CONDITIONS` in `segment.rs`; each mission has a
  spawn position with ±0.1 m XY / ±1.0 m Y tolerance.
- **Finish conditions (ASL-based, from livesplit_asl_mgrr):** use gStr/gStr2/rAnim, no InMenu wait.
  R-00 `gstr2: "" → "BEACH" && gstr == ""`; R-01 `gstr: "MISTRAL03" → "MIST_RESU"`; R-02
  `gstr: "EVENT2"` + `rAnim`→43; R-03 `gstr: "FINISH_QT" → "MON_RESUL"`; R-04
  `gstr: "QTE" → "SUN_RESUL"`; R-05 `gstr: "STREET" → ""`; R-06 `gstr: "BOSS" → "BOSS_END"`; R-07
  `rAnim: 70 → 297`.
- SQLite at `%LOCALAPPDATA%\drmod\runs.db` (schemas/migrations: `drmod-core/src/tas/db.rs`):
  - Segments: `runs` → `segments` (`mission_id`, `mission_name`, `started_at`, `duration_ms`) →
    `segment_positions`; on flush only best (lowest `duration_ms`) per mission is kept; ghost via
    `load_best_ghost()`. WAL + NORMAL synchronous for fast bulk inserts.
  - Record/Playback: `replay_runs` (`kind` = `record`/`playback`, `source_replay_id`) →
    `replay_record_frames` / `replay_playback_frames` (per frame: `input_unit` BLOB 48 B, `state` 88 B,
    `camera` 92 B, `enemy` 32 B, `blade_down`, `ripper_pressed`, `raw_down`, `raw_pressed`). BLOBs are
    raw bytes of `drmod-replay-types` structs; layout versioned by size (camera 76 B = legacy before
    2026-08-18, not read by dbdump). Old DBs migrated by `ensure_replay_frame_columns` (`ALTER TABLE`).
  - The mod never reads replay frames from DB (playback from session memory); tables are for
    history/analytics; export via `drmod-dbdump`.

## Dependencies & notes

| Crate | Purpose |
|-------|---------|
| `drmod-hudhook` (0.9.0, vendored DX9-only) | DX9 hooking and injection |
| `imgui` (0.12) | ImGui bindings |
| `windows` (0.62.2) / `windows-numerics` (0.3) | WinAPI / D3D math |
| `rusqlite` (0.40.1, bundled) | SQLite persistence |
| `chrono` (0.4.45) | timestamps |
| `serde` / `serde_json` (1) | protocol/API JSON |
| `flate2` (1, `rust_backend`) | gzip request bodies, pure Rust |
| `drmod-protocol`, `drmod-replay-types`, `drmod-script` | shared crates |
| `drmod-dbdump` | + `csv`, `arrow`/`parquet` 59.x |
| `drmod-script-gen` | + `drmod-replay-types`, `serde_json` |
| `drmod-tas-editor` | `dear-app`/`dear-imgui-cte`/`dear-file-browser` 0.18, `ureq` 3, `flate2`, `windows` only on `cfg(windows)` |
| `drmod-cli` | `ureq` 3, `flate2`, `windows` only on `cfg(windows)` (Linux uses Hyprland IPC) |
| `drmod-server` | `tokio`, `axum`, `uuid` |

- **Thread safety:** `HelloHud` has `unsafe impl Send/Sync` for hudhook's render loop; static addresses
  computed once in `new()`, never per frame.
- **Debug-only features** (`#[cfg(debug_assertions)]`): `DrmodDebug` window, `Actions` window (numpad
  hotkey reference), numpad hotkeys, saved position. Release keeps Multiplayer + Settings.
- **Settings window is also the TAS control panel** (`ui.rs` → `render_tas_controls`, both builds):
  fixed dt, RNG pin, frame cap; reads/writes same runtime state as HTTP API. Settings persist as
  key/value rows in `settings` table of `runs.db`. They are read/applied on the **first render frame**
  (`HelloHud::restore_settings_once`), **not** in `HelloHud::new` (startup stall / engine fields not
  initialized yet). `settings_dirty` batches writes; key/value avoids migrations.
- **Headless** (`render_hooks.rs`, `POST /render`): `skip_overlay`, `skip_present`, `skip_draw` (MinHook
  stubs on live device DrawPrimitive* vtable entries). Production mode = `skip_overlay` + `skip_draw`
  with lifted cap; ⚠️ `skip_present` is not part of it — no gain and combined with `skip_draw` crashes
  in `d3d9.dll`. ≈×1.25 over lifted cap, ≈×1.5 over normal; `skip_overlay` hides Settings window — only
  `POST /render {"reset": true}` brings rendering back. `docs/HEADLESS.md`.
- **HTTP API** (`api.rs`, both builds): hand-rolled single-threaded server on `127.0.0.1:5223` (raw
  `TcpListener` thread, non-blocking accept + 1s IO timeouts; accepted sockets are explicitly made
  blocking again because Wine inherits non-blocking from the listener, which caused intermittent
  `Peer disconnected` on Linux/Proton). GET state `/state`, `/logs`, `/health`, `/script/{id}`; POST
  `/script/run`, `/script/run.tas`, `/script/stop`, `/dt`, `/fps`, `/rng`, `/render`, `/eject`,
  `/order`, `/phase`, `/watch`. Ring 3600 frames (60 s). Script frame = simulation tick (fed from
  `updateInputUnit` detour, `api::feed_tick`); body limit 64 KiB on compressed bytes, gzip only
  (`415` for anything else), inflated cap 8 MiB (`413` over, `400` bad gzip), `MAX_SCRIPT_FRAMES`
  1 000 000 overflow guard; responses never compressed. Spec: `docs/API.md`.
- **Console-style cutscene skip** (`game/cutscene_skip.rs`, on by default): in `P370_RESTART`/`P370_IN`
  holds console-menu flags in `staFlags` (`base + 0x17EA060`), removes menu via engine path, requests
  `P370_EVENT` on confirmed SKIP. ⚠️ subphase load only while unpaused; flags held prevent normal pause
  menu in that scene. State in `GET /state` → `cutscene_skip`. `docs/PHASE.md`.
- **Startup logo skip** (`game/intro_skip.rs`, on by default): 6-byte `E9 rel32` + `nop` at
  `base + 0x652C92` jumping to RWX stub; `ecx = 0` makes loop take `mov esi, 1` and logo pass done.
  `0x652C30` called only from `0x652D80`; technique from winmm.dll ac-mod (which skipped only while
  button held); here always replace. Loader must load mod before logos (Ultimate-ASI-Loader works under
  `d3d9.dll` **with** `WINEDLLOVERRIDES="d3d9=n,b"` on Proton; `winmm.dll` also works). `docs/PHASE.md`.
- **Record→Playback desync** (`docs/DESYNC_ANALYSIS.md`): main source was one-frame input feed lag
  (render K override lands on tick K+1) plus Present↔tick phase; fixed by feeding from
  `updateInputUnit` detour (`replay::PLAYBACK_FEED`) + heading compensation (`rsx_correction`):
  4/4 success, |Δpos| 0.7–1.0 m, |Δyaw| median 0.12–0.26°.
- **`drmod-tas-editor/`** (standalone crate, own `[workspace]`, lives at repo root): port of removed C#
  editor on `dear-app` 0.18 + `dear-imgui-cte` 0.18. `cargo run` / `cargo test` for formats.
  Every section is its own dockable panel; click is **recorded** into `FrameActions` and applied after
  the frame (borrow checker enforces C# sibling's `View(props)` rule); panels must be opened through
  their `WindowKey`. `build.rs` builds/embeds mod payload as described above; nested build strips
  leaked flags. Rules' seed goes last; window focus + menu settle first; Run/Apply on a worker thread
  (every step blocks). Headless armed from status poll only once script is `running` (`docs/HEADLESS.md`
  §5). Text buffer handed to CTE is `\n`-separated (a `\r` renders script as one line). FPS window
  starts at first frame, not process start. Table header frozen (`freeze(1,1)`). `tests/fixtures/golden/`
  holds canonical fixtures written by `drmod-script-gen`; see `drmod-tas-editor/README.md`.
- **Script DSL** (`docs/SCRIPT_DSL.md`): script has three representations — API JSON (`POST /script/run`),
  `.tas` text (one line per frame; first token absolute tick or `+N`; tokens are console pad names
  `a`/`x`/`y`/`b`, `lt`/`rt`/`lb`/`rb`, `lr`, `ax`, `du`…`mr`, `ok`, `esc`, `cd`, `wk`, also command
  table column headers; movement is stick `ls:<angle>`, `lsx`/`lsy`, `wk` halving) and command table
  frames. JSON is the only complete form: `raw_key`, `dik_key`, `when_enemy` have no text spelling and
  writing them out as text is an error; `forward` flag written as stick. DTO in
  `drmod-replay-types/src/script.rs`; `drmod-script-gen` writes JSON inputs into
  `drmod-tas-editor/tests/fixtures/golden/`; see `drmod-script-gen/README.md`.
- **File logs** (`logger.rs`): `debug.log`/`state.log` in `%LOCALAPPDATA%\drmod\` always written in
  debug builds; release silent unless `DRMOD_LOG` non-empty (read once in `HelloHud::new` via
  `logger::init_enabled`). Every write path checks `logger::enabled()`.
- User-facing errors use Windows `MessageBoxW`; mod library builds as both `cdylib` and `rlib`.
- **dbdump** (`drmod-dbdump/`): Record/Playback frames → CSV/Parquet + `--script`; cross-platform;
  default DB path is `%LOCALAPPDATA%\drmod\runs.db` on Windows, Proton prefix compatdata/235460 or
  XDG data fallback on Linux; `--db` overrides — see README.
- **script_tuning** (`tools/script_tuning/`, Python): core-script timings, speedup, restart/menu
  recovery, cutscene skip — `tools/script_tuning/README.md`, `docs/SCRIPT_TUNING.md`, `docs/PITFALLS.md`.
- **script_size** (`tools/script_size/`, Python): JSON/`.tas`/gzip/zstd/brotli sizes, log ring RAM,
  body limit fit (~19 000 worst-case frames gzipped); `check_gzip_e2e.py` checks gzip acceptance —
  `tools/script_size/README.md`.

## Input handling & debug bindings

Overlay keyboard input goes through hudhook's built-in WndProc hook (`WM_KEYDOWN`/`WM_KEYUP` → imgui
`Io::add_key_event`). Debug hotkeys (`#[cfg(debug_assertions)]`): NumPad1 +10 m player Y (direct
memory write); NumPad2 save position; NumPad3 teleport to saved; NumPad4 script run→jump→light
attack→camera turn; NumPad5 toggle record (arm → position trigger); NumPad6 toggle playback; NumPad7
emulate R (ripper) via isKeybindPressed 1 frame; NumPad8 blade mode hold toggle. Memory writes use raw
`*mut f32` pointers — the DLL has direct access to game memory.

**Menu/restart input** uses DirectInput DIK keys (`dik_key` in script commands) because the game's
keyboard poll (`base + 0x9D9670`) is only called while the game window is foreground; mod hooks the
poll and mixes its DIK mask into `ms_InputKeys` (`base + 0x19D06F8`) after the original call. Tools
raise the game window before a run (CLI/editor `game_window::focus_and_settle`). On Windows this is
Win32; on Linux Wayland/Hyprland it is `hyprctl` IPC. External/compositor-injected input does not
remove the game's foreground requirement by itself; any focus-free solution has to change the mod's
input path.

## Multiplayer protocol

- **TCP** (port 5222): JSON messages with `\0` delimiter — connect, disconnect, player list.
- **UDP** (port 5222): binary `PositionPacket` (28 bytes) — position + mission_id + HP, every frame.
- Client: blocking TCP in separate `std::thread`, non-blocking UDP in render frame.
- Server: axum-based relay UDP to room clients; rooms are lobbies, no mission filtering server-side.

## Reference projects (ref/ submodules, read-only)

| Project | Source | For |
|---------|--------|-----|
| `mgr-plugin-sdk` | Frouk3/mgr-plugin-sdk | 529 reverse-engineered game headers (GPLv3) |
| `livesplit_asl_mgrr` | hau5test/livesplit_asl_mgrr | Reference autosplitter for checkpoint verification |
| `MGR-RedTrainer` | Baromir19/MGR-RedTrainer | Reference trainer (C++) |
| `mmultiplayer` | softsoundd/mmultiplayer | Reference multiplayer mod for Mirror's Edge |

## Gotchas

- The HTTP API is single-threaded inside its thread and reads `SharedState`; it stops responding while
  the game is paused/loading/alt-tabbed — always set request timeouts.
- Persisted settings (`/dt`, `/rng`, `/fps`, UI toggles) are applied on the **first render frame**, not
  in `HelloHud::new`; doing at startup stalls game load.
- Debug-only windows/hotkeys behind `#[cfg(debug_assertions)]`; release keeps only Multiplayer +
  Settings. File logs written only in debug builds or `DRMOD_LOG`.
- Headless (`POST /render`): never enable `skip_present` (crashes with `skip_draw`); `skip_overlay`
  hides Settings window until `POST /render {"reset":true}`.
- `/script/run` bodies may be gzipped (gzip only; 64 KiB cap measured on compressed bytes), so large
  scripts require gzip. Limits: `docs/API.md`.
- Two MGR:R copies on one machine do not work (Steam save/`steam_api.dll` conflict; exit code 0 ~100 ms
  after `steam_api.dll` loads; saves are Steam Cloud one file per steamid/appid). `docs/PITFALLS.md`.
- Hot-reloading DLL (`POST /eject` → reinject) crashed historically on leftover hooks/trampolines
  pointing into unloaded code; workaround is restart game + inject once (do not hot-reload on Linux).
  `docs/PITFALLS.md`.
- On Proton the game's prefix lives at
  `~/.local/share/Steam/steamapps/compatdata/235460/pfx`; mod files (`runs.db`, logs) live under
  `drive_c/users/steamuser/AppData/Local/drmod/`. Use `WINEDLLOVERRIDES="d3d9=n,b"` for the ASI loader.
- The nested editor build's `target/` is separate from the root `target/`; `drmod-injector` and editor
  both embed root `target/i686-pc-windows-msvc/release/drmod_rs_lib.dll`.
- `cargo fmt --check` must be clean in root workspace, editor, xtask and tools/disasm; `.githooks/pre-commit`
  (installed via `cargo xtask install-hooks`) enforces this per touched workspace.
- Qt/WinUI references in old docs are stale: the editor is `dear-app`/winit/wgpu and cross-platform;
  no `.cargo/config.toml` per crate forces Windows any more.
