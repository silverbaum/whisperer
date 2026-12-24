//! Only meetings need ScreenCaptureKit, which macOS has had since 12.3; without this the program
//! wouldn't start on an older one.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rustc-link-arg-bins=-Wl,-weak_framework,ScreenCaptureKit");
}
