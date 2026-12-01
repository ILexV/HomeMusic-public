fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let ui = std::path::Path::new(&manifest_dir).join("ui/app.slint");
    slint_build::compile(&ui).expect("compile ui/app.slint");

    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("android") {
        return;
    }
    let abi = if target.starts_with("aarch64") {
        "arm64-v8a"
    } else if target.starts_with("x86_64") {
        "x86_64"
    } else {
        panic!("unsupported Android target {target}");
    };
    let dir = std::path::Path::new(&manifest_dir).join("prebuilt").join(abi);
    let mpv = dir.join("libmpv.so");
    if !mpv.exists() {
        panic!(
            "missing {} — unpack the libmpv Android build into mobile/prebuilt/{abi}/",
            mpv.display()
        );
    }
    println!("cargo:rustc-link-search=native={}", dir.display());
    println!("cargo:rustc-link-lib=dylib=mpv");
    println!("cargo:rerun-if-changed={}", mpv.display());
}
