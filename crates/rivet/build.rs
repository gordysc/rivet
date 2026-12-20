//! Puts the app icon, the version and the Windows manifest in `rivet.exe`. Does nothing for other
//! systems, where the packages hold the icon.

use std::path::Path;

/// Runs before the crate compiles. Cargo shows the returned error and stops the build.
fn main() -> Result<(), String> {
    // Without this line, Cargo runs the script again after a change to any file of the crate.
    println!("cargo:rerun-if-changed=build.rs");
    // Recompile when build-time update settings change so embedded keys and URLs stay current.
    println!("cargo:rerun-if-env-changed=RIVET_UPDATE_URL");
    println!("cargo:rerun-if-env-changed=RIVET_UPDATE_PUBLIC_KEYS");
    println!("cargo:rerun-if-env-changed=RIVET_DOWNLOAD_PAGE_URL");
    // Cargo sets this variable to the system that the app is for. `cfg!(windows)` would name the
    // system that builds it.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }

    // Cargo runs a build script in the folder of its crate.
    let packaging = Path::new("../../packaging");
    let icon = packaging.join("icons/rivet.ico");
    let manifest = packaging.join("windows/rivet.exe.manifest");
    let resources = rune_update::win_install::resources::Resources::new(&icon, &manifest, "rivet.exe", env!("CARGO_PKG_VERSION")).names(
        "Rivet",
        "Rivet",
        "Rivet Contributors",
    );
    rune_update::win_install::resources::embed(&resources)
}
