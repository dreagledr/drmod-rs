# Linux (Omarchy / Arch, Proton)

The game is a 32-bit Windows executable run through Proton, so the mod and its injector remain
`i686-pc-windows-msvc`. Everything else — CLI, TAS editor, dbdump, script_gen, server — builds and
runs natively on Linux. The root workspace defaults to the host target; only the mod commands pick
the 32-bit Windows triple.

## Setup (Omarchy / Arch)

Install the system MSVC-compatible linker (Omarchy is Arch-based):

```bash
sudo pacman -S --needed lld clang llvm
cargo install --locked cargo-xwin
rustup target add i686-pc-windows-msvc
```

`lld` provides `lld-link`; `clang` provides `clang-cl`, `llvm` provides `llvm-lib`.
If you previously used the old fallback shim from `rust-lld`, remove it so the system linker is
picked up (it lives in `~/.local/bin`, which precedes `/usr/bin`):

```bash
rm -f ~/.local/bin/lld-link ~/.local/libexec/lld-link
hash -r
which lld-link   # must be /usr/bin/lld-link
```

`cargo-xwin`'s default architectures are only `x86_64`/`aarch64`; the i686 build needs the x86
CRT/SDK. `cargo xtask` passes `--xwin-arch x86` automatically. For manual builds:

```bash
cargo xwin build --xwin-arch x86 --release --target i686-pc-windows-msvc -p drmod-core -p drmod-injector
```

The SDK/CRT is cached in `~/.cache/cargo-xwin/`.

## Building

```bash
cargo xtask build-mod       # mod DLL + injector (cargo-xwin on Linux)
cargo xtask build           # + out/drmod-rs.zip, out/drmod-asi.zip
cargo xtask build-tools     # native host: out/dbdump, out/drmod-tas, out/dump-replay-input, out/drmod-tas-linux.zip
cargo xtask pack-editor     # native host editor: out/drmod-tas-editor/, out/drmod-tas-editor-linux.zip
cargo test                  # native workspace tests (root default-members exclude the Windows mod)
cd drmod-tas-editor && cargo test
```

`cargo build --release` at the root now builds the cross-platform crates for the host. Use
`cargo xtask build-mod` (or `cargo build-mod`) for the Windows i686 mod; `cargo dbdump`,
`cargo script-gen`, `cargo server`, `cargo cli`, `cargo editor` run host tools from the root.

## Installing the mod into the Proton game

Find the game folder (Steam library), e.g.
`~/.local/share/Steam/steamapps/common/METAL GEAR RISING REVENGEANCE/`, and copy:

```text
<game>/
├── d3d9.dll                  # vendor/asi-loader/d3d9.dll (Win32 Ultimate-ASI-Loader)
└── plugins/
    └── drmod_rs_lib.asi      # target/i686-pc-windows-msvc/release/drmod_rs_lib.dll renamed
```

The TAS editor's **Mod → Install** does the same with the payload embedded in the editor.

Proton loads its own `d3d9` (DXVK), so the ASI loader must be forced native in the game's Steam
launch options:

```text
WINEDLLOVERRIDES="d3d9=n,b" %command%
```

Proton still renders D3D9 through DXVK in this setup (the loader forwards to the system `d3d9.dll`).
The mod's HTTP API listens on host `127.0.0.1:5223`; the game's prefix data (`runs.db`, logs) is in
`~/.local/share/Steam/steamapps/compatdata/235460/pfx/drive_c/users/steamuser/AppData/Local/drmod/`.

Verified on Proton Experimental: the mod's ImGui windows (`Multiplayer`, `Settings`) appear at the
startup Konami logo, and `GET http://127.0.0.1:5223/health` answers `ok`.

## Native tools

- **CLI**: `cargo cli -- state` / `cargo cli -- run file.tas`. Before a run it raises the game window
  via Hyprland IPC (`hyprctl`), because the game polls DirectInput only while foreground. Uses the
  Hyprland 0.57+ Lua dispatch (`hl.dsp.focus({ window = "address:..." })`) and falls back to the
  classic `focuswindow` dispatcher on older Hyprland; `--no-focus` skips it.
- **TAS editor**: `cargo editor`. Discovers the Steam library from `~/.local/share/Steam` /
  `~/.steam/steam` (`libraryfolders.vdf`) or `STEAM_COMPAT_CLIENT_INSTALL_PATH`; settings live in
  `$XDG_CONFIG_HOME/drmod-tas-editor/settings` (default `~/.config/...`). The mod panel shows the
  Proton launch-option hint after installing. Window focus uses the same Hyprland helper as the CLI.
- **dbdump**: without `--db` it looks for the Proton prefix `compatdata/235460` DB first, then
  `$XDG_DATA_HOME/drmod/runs.db` / `~/.local/share/drmod/runs.db`.
- **server**: native `cargo server` / Docker (already deployed on Linux).

Note: the game's click/UI works normally under Proton; the tool focus helper is only for menu input
driven through the mod (scripts with `restart`/menu steps). External/compositor-injected keyboard
input does not remove the game's own foreground requirement — that would need a mod-side change to
the input path.
