fn main() {
    // The icon, version info and manifest only exist for the Windows executable.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/rustplay.rc");
    println!("cargo:rerun-if-changed=assets/rustplay.ico");
    println!("cargo:rerun-if-changed=assets/rustplay.manifest");
    embed_resource::compile("assets/rustplay.rc", embed_resource::NONE)
        .manifest_required()
        .expect("no se pudieron compilar los recursos de RustPlay");
}
