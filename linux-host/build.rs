fn main() {
    println!("cargo:rustc-check-cfg=cfg(rk3588)");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let rk_feature = std::env::var_os("CARGO_FEATURE_RK3588").is_some();
    let rk3588 = target_os == "linux" && target_arch == "aarch64" && rk_feature;

    if rk3588 {
        println!("cargo:rustc-cfg=rk3588");
        println!("cargo:rerun-if-changed=csrc/rk_media_shim.c");
        println!("cargo:rerun-if-changed=csrc/rk_media_shim.h");
        println!("cargo:rerun-if-changed=csrc/rga_async.cpp");

        cc::Build::new()
            .file("csrc/rk_media_shim.c")
            .include("csrc")
            .include("/usr/local/include")
            .include("/usr/local/include/rockchip")
            .include("/usr/local/include/rga")
            .flag_if_supported("-Wno-unused-parameter")
            .flag_if_supported("-Wno-deprecated-declarations")
            .compile("rk_media_shim");

        cc::Build::new()
            .cpp(true)
            .file("csrc/rga_async.cpp")
            .include("/usr/local/include")
            .compile("rk_rga_async");

        println!("cargo:rustc-link-search=native=/usr/local/lib");
        println!("cargo:rustc-link-lib=dylib=rockchip_mpp");
        println!("cargo:rustc-link-lib=dylib=rga");
    }

    if target_os == "linux" {
        // V4L2 camera probing and mmap capture shim.
        println!("cargo:rerun-if-changed=csrc/camera_shim.c");
        println!("cargo:rerun-if-changed=csrc/camera_shim.h");
        cc::Build::new()
            .file("csrc/camera_shim.c")
            .include("csrc")
            .flag_if_supported("-Wno-unused-parameter")
            .flag_if_supported("-Wno-unused-variable")
            .compile("fw_camera_shim");
        // Used directly by the Wayland virtual-keyboard keymap builder.
        println!("cargo:rustc-link-lib=dylib=xkbcommon");
        // Variadic libopus control wrapper for runtime bitrate changes.
        println!("cargo:rerun-if-changed=csrc/audio_shim.c");
        cc::Build::new()
            .file("csrc/audio_shim.c")
            .flag_if_supported("-Wno-unused-parameter")
            .compile("farwing_audio_shim");
    }
}
