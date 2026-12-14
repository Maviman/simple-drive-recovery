// Links the prebuilt Windows resources (icon + version info) into drivedoctor.exe.
// No build-time tools needed: resources/drivedoctor-gnu.o (GNU target) and
// resources/drivedoctor.res (MSVC target) are committed; regenerate them with
// resources/build-resources.sh after changing the icon or resources/drivedoctor.rc.
use std::env;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/drivedoctor-gnu.o");
    println!("cargo:rerun-if-changed=resources/drivedoctor.res");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let file = match env::var("CARGO_CFG_TARGET_ENV").as_deref() {
        Ok("msvc") => "drivedoctor.res",
        _ => "drivedoctor-gnu.o",
    };
    let dir = env::var("CARGO_MANIFEST_DIR").unwrap();
    let path = Path::new(&dir).join("resources").join(file);
    if path.exists() {
        println!("cargo:rustc-link-arg-bins={}", path.display());
    } else {
        println!("cargo:warning=missing {}; building without an icon", path.display());
    }
}
