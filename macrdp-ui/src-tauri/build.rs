fn main() {
    println!("cargo:rerun-if-changed=src/permission_panel.m");
    println!("cargo:rerun-if-changed=src/tray_status.m");
    cc::Build::new()
        .file("src/permission_panel.m")
        .file("src/tray_status.m")
        .flag("-fobjc-arc")
        .compile("macrdp_appkit");
    println!("cargo:rustc-link-lib=framework=AppKit");

    let sources = "../../crates/macrdp-audio/driver";
    println!("cargo:rerun-if-changed={sources}");
    println!("cargo:rerun-if-env-changed=APPLE_SIGNING_IDENTITY");
    let status = std::process::Command::new("sh")
        .arg(format!("{sources}/build.sh"))
        .arg("generated/macrdpMicrophone.driver")
        .status()
        .expect("run microphone plug-in build");
    assert!(status.success(), "microphone plug-in build failed");
    tauri_build::build();
}
