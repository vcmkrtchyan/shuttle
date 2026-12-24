//! Puts the logo into the exe: Explorer, the taskbar and Alt+Tab show it.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=assets/logo/app.rc");
    println!("cargo:rerun-if-changed=assets/logo/app.ico");
    embed_resource::compile("assets/logo/app.rc", embed_resource::NONE).manifest_required().unwrap();
}
