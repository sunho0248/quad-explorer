use std::path::PathBuf;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(qx_release_profile)");
    println!("cargo:rerun-if-env-changed=PROFILE");
    println!("cargo:rerun-if-env-changed=OPT_LEVEL");
    // Treat any non-debug Cargo profile (including `release` and custom profiles inheriting
    // `release`) or any optimized build as a release/shippable profile, independent of
    // `debug_assertions`.
    let profile = std::env::var("PROFILE").unwrap_or_default();
    let opt_level = std::env::var("OPT_LEVEL").unwrap_or_default();
    if profile != "debug" || (!opt_level.is_empty() && opt_level != "0") {
        println!("cargo:rustc-cfg=qx_release_profile");
    }

    println!("cargo:rerun-if-changed=app.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest =
            PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".to_string()))
                .join("app.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
