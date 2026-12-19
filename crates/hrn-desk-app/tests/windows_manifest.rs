#[test]
fn windows_manifest_declares_dpi_long_paths_and_supported_os() {
    let manifest = include_str!("../assets/hrn-desk.manifest");
    for needle in [
        r#"level="asInvoker""#,
        r#"Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}""#,
        ">true/pm</dpiAware>",
        ">PerMonitorV2,PerMonitor</dpiAwareness>",
        ">true</longPathAware>",
    ] {
        assert!(
            manifest.contains(needle),
            "windows manifest is missing required directive: {needle}"
        );
    }

    let build_rs = include_str!("../build.rs");
    assert!(
        build_rs.contains(r#"cargo:rerun-if-changed=assets/hrn-desk.manifest"#),
        "build.rs must watch assets/hrn-desk.manifest"
    );
    assert!(
        build_rs.contains(r#".set_manifest_file("assets/hrn-desk.manifest")"#),
        "build.rs must embed assets/hrn-desk.manifest"
    );
}
