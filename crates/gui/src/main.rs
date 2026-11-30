//! inhauslab Partition Manager GUI (egui). Windows only.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod app;
#[cfg(windows)]
mod diskmap;

#[cfg(windows)]
fn main() -> eframe::Result {
    use eframe::egui;

    let icon = egui::IconData { rgba: include_bytes!("../../../assets/icon-64.rgba").to_vec(), width: 64, height: 64 };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(concat!("inhauslab Partition Manager ", env!("CARGO_PKG_VERSION")))
            .with_icon(std::sync::Arc::new(icon))
            .with_inner_size([1040.0, 700.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "partition-manager",
        options,
        Box::new(|cc| {
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(app::App::new(cc.egui_ctx.clone())))
        }),
    )
}

/// egui's bundled fonts have no Hangul; fall back to Malgun Gothic from the
/// system (not bundled, so the executable stays small).
#[cfg(windows)]
fn install_fonts(ctx: &eframe::egui::Context) {
    use eframe::egui::{FontData, FontDefinitions, FontFamily};

    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let mut fonts = FontDefinitions::default();
    for (name, file) in [("malgun", "malgun.ttf"), ("gulim", "gulim.ttc")] {
        if let Ok(bytes) = std::fs::read(std::path::Path::new(&windir).join("Fonts").join(file)) {
            fonts.font_data.insert(name.into(), std::sync::Arc::new(FontData::from_owned(bytes)));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.into());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("partition-manager-gui runs on Windows only; use the partition-manager CLI with --image elsewhere.");
}
