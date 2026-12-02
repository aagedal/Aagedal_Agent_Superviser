fn main() {
    #[cfg(target_os = "macos")]
    {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let plist = std::path::Path::new(&manifest_dir).join("Info.plist");
        println!("cargo:rerun-if-changed={}", plist.display());
        println!("cargo:rustc-link-arg=-Wl,-sectcreate");
        println!("cargo:rustc-link-arg=-Wl,__TEXT");
        println!("cargo:rustc-link-arg=-Wl,__info_plist");
        println!("cargo:rustc-link-arg=-Wl,{}", plist.display());
    }
}
