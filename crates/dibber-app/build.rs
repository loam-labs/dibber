//! Embed the app icon in the Windows exe (see dibber.rc). Other platforms get
//! theirs from the app bundle (macOS) or the .desktop file (Linux).

fn main() {
    println!("cargo:rerun-if-changed=dibber.rc");
    println!("cargo:rerun-if-changed=assets/icon/dibber.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // The UI runs on the main thread, whose stack Windows sizes from the
        // exe (1 MB by default). Deep element trees overflow it in debug
        // builds; 8 MB matches what macOS and Linux give the main thread.
        match std::env::var("CARGO_CFG_TARGET_ENV").as_deref() {
            Ok("msvc") => println!("cargo:rustc-link-arg-bins=/STACK:8388608"),
            Ok("gnu") => println!("cargo:rustc-link-arg-bins=-Wl,--stack,8388608"),
            _ => {}
        }
        embed_resource::compile("dibber.rc", embed_resource::NONE).manifest_optional().expect("embedding the app icon");
    }
}
