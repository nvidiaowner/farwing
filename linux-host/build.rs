fn main() {
    println!("cargo:rerun-if-changed=csrc/rk_media_shim.c");
    println!("cargo:rerun-if-changed=csrc/rk_media_shim.h");

    #[cfg(target_os = "linux")]
    {
        cc::Build::new()
            .file("csrc/rk_media_shim.c")
            .include("csrc")
            .include("/usr/local/include")
            .include("/usr/local/include/rockchip")
            .include("/usr/local/include/rga")
            .flag_if_supported("-Wno-unused-parameter")
            .flag_if_supported("-Wno-deprecated-declarations")
            .compile("rk_media_shim");

        println!("cargo:rustc-link-search=native=/usr/local/lib");
        println!("cargo:rustc-link-lib=dylib=rockchip_mpp");
        println!("cargo:rustc-link-lib=dylib=rga");
        println!("cargo:rustc-link-lib=dylib=xkbcommon");
    }
}
