fn main() {
    println!("cargo:rerun-if-changed=ui/app.slint");
    println!("cargo:rerun-if-changed=ui/components/theme.slint");
    println!("cargo:rerun-if-changed=ui/components/switch.slint");
    println!("cargo:rerun-if-changed=ui/components/section_header.slint");
    println!("cargo:rerun-if-changed=ui/components/tab_bar.slint");
    println!("cargo:rerun-if-changed=ui/components/stat_chip.slint");
    println!("cargo:rerun-if-changed=ui/components/slider.slint");
    println!("cargo:rerun-if-changed=ui/components/action_button.slint");
    println!("cargo:rerun-if-changed=assets/awc.ico");

    let emit_debug_info = std::env::var("PROFILE").as_deref() != Ok("release");
    let cfg = slint_build::CompilerConfiguration::new().with_debug_info(emit_debug_info);
    slint_build::compile_with_config("ui/app.slint", cfg)
        .expect("Slint compilation failed");

    #[cfg(target_os = "windows")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = tauri_winres::WindowsResource::new();
        res.set_icon("assets/awc.ico")
            .set("ProductName", "AWC Desktop")
            .set("FileDescription", "AWC Desktop — Android 4K Webcam Client")
            .set("OriginalFilename", "awc-gui.exe");
        res.compile_for(&["awc-gui"])
            .expect("Windows icon/version resource compilation failed");
    }
}
