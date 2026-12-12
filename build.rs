fn main() {
    // Embeds blurwall.exe.manifest (supportedOS + PerMonitorV2) via blurwall.rc.
    embed_resource::compile("blurwall.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
    println!("cargo:rerun-if-changed=blurwall.rc");
    println!("cargo:rerun-if-changed=blurwall.exe.manifest");
    println!("cargo:rerun-if-changed=assets");
}
