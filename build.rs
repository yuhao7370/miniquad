use std::{env, path::PathBuf};

fn main() {
    let target = env::var("TARGET").unwrap_or_else(|error| panic!("{}", error));

    println!("cargo:rustc-check-cfg=cfg(ios_metal_presenter)");
    if target == "aarch64-apple-ios" && env::var("HOST").unwrap().ends_with("-apple-darwin") {
        println!("cargo:rustc-cfg=ios_metal_presenter");
        let deployment = env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "10.0".into());
        let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
        let object = out.join("ios_present.o");
        let archive = out.join("libios_present.a");
        let clang = std::process::Command::new("xcrun")
            .args([
                "--sdk",
                "iphoneos",
                "clang",
                "-target",
                &format!("arm64-apple-ios{deployment}"),
                "-fobjc-arc",
                "-fblocks",
                "-O2",
                "-Wno-deprecated-declarations",
                "-c",
                "src/native/ios_present.m",
                "-o",
            ])
            .arg(&object)
            .status()
            .unwrap();
        assert!(clang.success(), "failed to compile iOS presenter");
        assert!(std::process::Command::new("xcrun")
            .args(["ar", "rcs"])
            .arg(&archive)
            .arg(&object)
            .status()
            .unwrap()
            .success());
        println!("cargo:rerun-if-changed=src/native/ios_present.m");
        println!("cargo:rerun-if-env-changed=IPHONEOS_DEPLOYMENT_TARGET");
        println!("cargo:rustc-link-search=native={}", out.display());
        println!("cargo:rustc-link-lib=static=ios_present");
        for framework in ["CoreVideo", "Metal", "GLKit", "OpenGLES", "QuartzCore"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }

    if target.contains("darwin") || target.contains("ios") {
        println!("cargo:rustc-link-lib=framework=MetalKit");
    }
    if target.contains("aarch64-linux-android") {
        const SWAPPY_DIR: &str = "MINIQUAD_SWAPPY_LIB_DIR";
        println!("cargo:rerun-if-env-changed={SWAPPY_DIR}");

        let dir = PathBuf::from(env::var_os(SWAPPY_DIR).unwrap_or_else(|| {
            panic!(
                "{} must point to the directory containing libswappy.so",
                SWAPPY_DIR
            )
        }));
        let library = dir.join("libswappy.so");
        if !library.is_file() {
            panic!("{} does not exist", library.display());
        }

        println!("cargo:rerun-if-changed={}", library.display());
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=dylib=swappy");
    }
}
