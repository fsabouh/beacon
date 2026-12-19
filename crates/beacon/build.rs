use std::path::PathBuf;
use std::process::Command;

/// Compile assets/beacon.ico into a Windows icon resource (ID 1) so the exe
/// carries a proper multi-resolution icon. Falls back gracefully (the app
/// builds an icon at runtime from the same .ico) when windres is missing.
fn main() {
    println!("cargo:rerun-if-changed=../../assets/beacon.ico");
    let manifest = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let ico = PathBuf::from(&manifest).join("../../assets/beacon.ico");
    if !ico.exists() {
        println!("cargo:warning=beacon.ico not found; app will use its runtime fallback icon");
        return;
    }
    let out = std::env::var("OUT_DIR").unwrap();
    let rc_path = PathBuf::from(&out).join("beacon_icon.rc");
    let obj_path = PathBuf::from(&out).join("beacon_icon.o");
    // windres treats backslashes in .rc strings as escapes — use forward slashes
    let ico_rc = ico.display().to_string().replace('\\', "/");
    if std::fs::write(&rc_path, format!("1 ICON \"{ico_rc}\"\n")).is_err() {
        println!("cargo:warning=could not write rc file; using runtime icon fallback");
        return;
    }

    let windres = ["windres"]
        .iter()
        .map(PathBuf::from)
        .find(|p| {
            if p.exists() {
                return true;
            }
            Command::new(p)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        });

    match windres {
        Some(wr) => {
            let ok = Command::new(&wr)
                .args([
                    "-O", "coff",
                    "-i", rc_path.to_str().unwrap(),
                    "-o", obj_path.to_str().unwrap(),
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                println!("cargo:rustc-link-arg={}", obj_path.display());
            } else {
                println!("cargo:warning=windres failed; using runtime icon fallback");
            }
        }
        None => println!("cargo:warning=windres not found; using runtime icon fallback"),
    }
}