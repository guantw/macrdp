use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=native/PrivacyWindow.swift");
    println!("cargo:rerun-if-changed=native/PrivacyHelper.swift");
    println!("cargo:rerun-if-changed=native/DesktopMirror.swift");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        arch => panic!("Unsupported macOS architecture: {arch}"),
    };
    let deployment = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "14.0".into());
    let output = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("macrdp-privacy-helper");
    let status = Command::new("xcrun")
        .args([
            "swiftc",
            "-parse-as-library",
            "-target",
            &format!("{arch}-apple-macosx{deployment}"),
        ])
        .arg(if env::var("PROFILE").unwrap() == "debug" {
            "-Onone"
        } else {
            "-O"
        })
        .args([
            "native/PrivacyWindow.swift",
            "native/PrivacyHelper.swift",
            "native/DesktopMirror.swift",
            "-o",
        ])
        .arg(output)
        .status()
        .expect("Run swiftc for the privacy-screen helper");
    assert!(status.success(), "Privacy-screen helper compilation failed");
}
