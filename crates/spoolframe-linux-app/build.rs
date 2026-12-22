//! Compiles the icons in `icons/` into a GResource the binary carries, so
//! the app needs no icon files installed beside it. Every
//! `lucide-*-symbolic.svg` there is listed; adding one is dropping it in.
//! The app's own icon goes in too (`data/icons`, under `apps`), so a run
//! from the build tree shows it.
//!
//! Gives the app the SDK's version too (`SPOOLFRAME_SDK_VERSION`).

use std::fmt::Write as _;
use std::path::Path;

/// Where the icons live in the resource; `main.rs` hands it to the icon
/// theme.
const PREFIX: &str = "/casa/coldsteel/Spoolframe/icons/scalable/actions";

/// The app icon's place, beside the actions.
const APPS: &str = "/casa/coldsteel/Spoolframe/icons/scalable/apps";

/// The license list's place (`licenses::RESOURCE`).
const LICENSES: &str = "/casa/coldsteel/Spoolframe";

/// The app icon's sources, by directory.
const APP_ICON: &str = "data/icons/hicolor/scalable/apps";
const APP_SYMBOLIC: &str = "data/icons/hicolor/symbolic/apps";

/// The SDK built in, for About: it has no constant of its own that says.
/// The license list names each crate's version, and CI fails when it is
/// behind Cargo.lock.
fn sdk_version() -> String {
    let list = std::fs::read("data/licenses.json").expect("read the license list");
    let list: serde_json::Value = serde_json::from_slice(&list).expect("parse the license list");
    list["components"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["name"] == "spoolframe-client-sdk")
        .and_then(|c| c["version"].as_str())
        .expect("spoolframe-client-sdk's version in the license list")
        .to_owned()
}

fn main() {
    let icons = Path::new("icons");
    println!("cargo:rerun-if-changed=icons");
    println!("cargo:rerun-if-changed=data/icons");
    println!("cargo:rerun-if-changed=data/licenses.json");
    println!("cargo:rustc-env=SPOOLFRAME_SDK_VERSION={}", sdk_version());
    let mut names: Vec<String> = std::fs::read_dir(icons)
        .expect("the icons directory")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with("-symbolic.svg"))
        .collect();
    names.sort();

    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<gresources>\n  <gresource prefix=\"{PREFIX}\">\n"
    );
    for name in &names {
        writeln!(
            xml,
            "    <file preprocess=\"xml-stripblanks\">{name}</file>"
        )
        .unwrap();
    }
    xml.push_str("  </gresource>\n");
    writeln!(xml, "  <gresource prefix=\"{APPS}\">").unwrap();
    for name in [
        "app.spoolframe.relm4.svg",
        "app.spoolframe.relm4-symbolic.svg",
    ] {
        writeln!(
            xml,
            "    <file preprocess=\"xml-stripblanks\">{name}</file>"
        )
        .unwrap();
    }
    xml.push_str("  </gresource>\n");
    writeln!(xml, "  <gresource prefix=\"{LICENSES}\">").unwrap();
    xml.push_str("    <file compressed=\"true\">licenses.json</file>\n");
    xml.push_str("  </gresource>\n</gresources>\n");
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    let manifest = Path::new(&out).join("icons.gresource.xml");
    std::fs::write(&manifest, xml).expect("write the resource manifest");

    glib_build_tools::compile_resources(
        &[
            icons,
            Path::new(APP_ICON),
            Path::new(APP_SYMBOLIC),
            Path::new("data"),
        ],
        manifest.to_str().unwrap(),
        "icons.gresource",
    );
}
