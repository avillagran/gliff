use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../../pkgbuild/gliff.ico");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "macos" {
        let manifest_dir =
            PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let tray_src = manifest_dir.join("src").join("tray_macos.m");
        println!("cargo:rerun-if-changed={}", tray_src.display());

        let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
        let obj = out_dir.join("tray_macos.o");
        let lib = out_dir.join("libgliff_tray_macos.a");

        let status = Command::new("clang")
            .args(["-c", "-fobjc-arc", "-Wall", "-Wextra"])
            .arg(&tray_src)
            .arg("-o")
            .arg(&obj)
            .status()
            .expect("invoke clang for src/tray_macos.m");
        assert!(status.success(), "clang failed compiling src/tray_macos.m");

        let status = Command::new("ar")
            .arg("rcs")
            .arg(&lib)
            .arg(&obj)
            .status()
            .expect("invoke ar for libgliff_tray_macos.a");
        assert!(
            status.success(),
            "ar failed archiving libgliff_tray_macos.a"
        );

        println!("cargo:rustc-link-search=native={}", out_dir.display());
        println!("cargo:rustc-link-lib=static=gliff_tray_macos");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=Carbon");
        return;
    }
    if target_os != "windows" {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon = manifest_dir
        .join("..")
        .join("..")
        .join("pkgbuild")
        .join("gliff.ico");
    assert!(icon.is_file(), "missing Windows icon: {}", icon.display());

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("gliff.rc");
    let obj_path = out_dir.join("gliff_icon.o");
    let icon_rc = icon.to_string_lossy().replace('\\', "/");
    fs::write(&rc_path, format!("1 ICON \"{icon_rc}\"\n")).expect("write gliff.rc");

    let status = Command::new("windres")
        .arg("--input-format=rc")
        .arg("--output-format=coff")
        .arg(&rc_path)
        .arg(&obj_path)
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg-bin=gliff={}", obj_path.display());
        }
        Ok(s) => panic!("windres failed with status {s}"),
        Err(e) if !cfg!(windows) => {
            println!("cargo:warning=skipping Windows icon resource on non-Windows host ({e})");
        }
        Err(e) => panic!("failed to run windres to embed Windows icon: {e}"),
    }
}
