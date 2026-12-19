fn main() {
    println!("cargo:rerun-if-changed=assets/hrn-desk.ico");
    println!("cargo:rerun-if-changed=assets/hrn-desk.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows_resources();
    }
}

#[cfg(windows)]
fn windows_resources() {
    // Resource id 1 is what gpui loads as the window class icon.
    winresource::WindowsResource::new()
        .set_icon_with_id("assets/hrn-desk.ico", "1")
        .set_manifest_file("assets/hrn-desk.manifest")
        .set("FileDescription", "hrn desk")
        .set("ProductName", "hrn desk")
        .compile()
        .expect("embed the Windows icon and manifest resources");
}

#[cfg(not(windows))]
fn windows_resources() {}
