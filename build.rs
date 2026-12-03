fn main() {
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/app.manifest");
    println!("cargo::rerun-if-changed=app.manifest");
    for target in ["bins", "examples"] {
        println!("cargo::rustc-link-arg-{target}=/MANIFEST:EMBED");
        println!("cargo::rustc-link-arg-{target}=/MANIFESTINPUT:{manifest}");
        println!("cargo::rustc-link-arg-{target}=/MANIFESTUAC:NO");
    }
}
