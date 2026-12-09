fn main() {
    println!("cargo:rerun-if-changed=src/microphone.c");
    println!("cargo:rerun-if-changed=driver/route.h");
    cc::Build::new()
        .file("src/microphone.c")
        .compile("macrdp_microphone");
    for framework in ["CoreFoundation", "CoreAudio"] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
