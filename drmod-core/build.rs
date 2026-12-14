//! Выбор шрифта UI: на Windows берём системный Segoe UI Variable (как раньше),
//! на остальных хостах (кросс-сборка с Linux) — вендоренный Noto Sans, потому что
//! абсолютный путь `C:/Windows/Fonts/...` на Linux не существует.

use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../vendor/fonts/NotoSans-Regular.ttf");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let segui = Path::new("C:/Windows/Fonts/SegUIVar.ttf");
    let font = if target_os == "windows" && segui.is_file() {
        "C:/Windows/Fonts/SegUIVar.ttf".to_owned()
    } else {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        Path::new(&manifest_dir)
            .join("../vendor/fonts/NotoSans-Regular.ttf")
            .to_string_lossy()
            .into_owned()
    };
    println!("cargo:rustc-env=DRMOD_UI_FONT={font}");
}
