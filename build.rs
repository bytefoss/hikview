fn main() {
    // Icon (id 1) and the manifest (common controls v6, DPI aware) go into the exe.
    embed_resource::compile("res/hikview.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
