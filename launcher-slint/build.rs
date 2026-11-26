//! The screens (ui/*.slint) compiled in, the release from release.toml, and for Windows the
//! program's icon and version details.

fn main() {
    let release = std::fs::read_to_string("../release.toml").unwrap_or_default();
    let field = |key: &str| {
        release
            .lines()
            .find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().trim_start_matches('=').trim().trim_matches('"').to_string()))
    };
    let mut version = field("version").unwrap_or_else(|| "0.0.0".into());
    // A lab build (the lab-keys feature): never in CI, and its release says so.
    println!("cargo:rerun-if-env-changed=CI");
    if std::env::var_os("CARGO_FEATURE_LAB_KEYS").is_some() {
        assert!(
            std::env::var_os("CI").is_none(),
            "the lab-keys feature is never built in CI: lab builds are made by hand, never released"
        );
        version = format!("{}-lab", version.trim_end_matches("-dev"));
    }
    println!("cargo:rustc-env=FE_RELEASE={version}");
    println!("cargo:rerun-if-changed=../release.toml");
    slint_build::compile_with_config("ui/app.slint", slint_build::CompilerConfiguration::new().with_style("fluent".into())).expect("the launcher's screens (ui/*.slint)");

    // Decided by the target, not the build host, so a cross-build gets them too.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winres::WindowsResource::new()
            // The product name stays "5th Echelon Launcher": tools find launchers by it.
            .set("ProductName", "5th Echelon Launcher")
            .set("FileDescription", &format!("5th Echelon Enhanced {version}"))
            .set("FileVersion", &version)
            .set("ProductVersion", &version)
            .set_icon("../launcher/logo.ico")
            .compile()
            .expect("the Windows resources");
        println!("cargo:rerun-if-changed=../launcher/logo.ico");
    }
}
