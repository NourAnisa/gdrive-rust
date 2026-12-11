use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");
        let res_path = Path::new(&out_dir).join("app_icon.o");
        let status = Command::new("windres")
            .args(["assets/app.rc", "-O", "coff", "-o"])
            .arg(&res_path)
            .status()
            .expect("Failed to run windres");
        assert!(status.success(), "windres failed");
        println!("cargo:rustc-link-arg={}", res_path.display());
    }
}
