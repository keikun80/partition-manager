// Embeds the icon, version information and application manifest (Windows only).
fn main() {
    println!("cargo:rerun-if-changed=../../assets/exfat-grow.ico");
    println!("cargo:rerun-if-changed=../../assets/app.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/exfat-grow.ico")
        .set_manifest_file("../../assets/app.manifest")
        .set("ProductName", "exfat-grow")
        .set("FileDescription", "exFAT partition grower (CLI)")
        .set("LegalCopyright", "Copyright (c) 2026 the exfat-grow authors. MIT License.");
    res.compile().expect("embedding Windows resources failed");
}
