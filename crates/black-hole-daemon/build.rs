//! 构建脚本：向 Windows 可执行文件嵌入图标资源。
//!
//! 供安装程序 DisplayIcon 与任务栏/桌面图标使用；非 Windows 平台为空操作。
//! 图标缺失仅告警不阻断构建。

use std::env;
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use winresource::WindowsResource;

fn main() {
    #[cfg(target_os = "windows")]
    {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let ico = manifest_dir.join("../../assets/icons/black-hole.ico");
        let png = manifest_dir.join("../../assets/icons/black-hole.png");

        // 优先用 .ico（Windows 资源原生格式），缺失时退回 .png
        let icon = if ico.exists() { ico } else { png };

        if icon.exists() {
            let mut res = WindowsResource::new();
            res.set_icon(icon.to_str().unwrap());
            res.compile().expect("Failed to embed Windows resource");
            // 图标位于 crate 目录之外，Cargo 默认不监视，须显式声明否则换图标不会重新构建
            println!("cargo:rerun-if-changed={}", icon.display());
        } else {
            println!(
                "cargo:warning=Icon not found: {}, using default",
                icon.display()
            );
        }
    }
}
