fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return; // the .rc resources are Windows-only
    }
    // Icon (id 1) and the manifest (common controls v6, DPI aware) go into the exe.
    embed_resource::compile("res/hikview.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
