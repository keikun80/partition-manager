// Embeds the icon, version information and application manifest (Windows only).
fn main() {
    println!("cargo:rerun-if-changed=../../assets/partition-manager.ico");
    println!("cargo:rerun-if-changed=../../assets/app.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/partition-manager.ico")
        .set_manifest_file("../../assets/app.manifest")
        .set("ProductName", "inhauslab Partition Manager")
        .set("FileDescription", "exFAT partition grower (GUI)")
        .set("LegalCopyright", "Copyright (c) 2026 inhauslab. MIT License.");
    res.compile().expect("embedding Windows resources failed");
}
