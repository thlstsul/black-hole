//! 构建脚本：把输入法图标作为资源嵌进 TSF DLL，供 Windows 语言栏显示。
//!
//! TSF 的 RegisterProfile 以 DLL 路径作为 icon_file、icon_index=0 取图标，
//! 图标只能来自 DLL 自身的资源节；非 Windows 平台既无语言栏也无资源节，
//! 整个脚本即空操作。

use std::env;
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use winresource::WindowsResource;

fn main() {
    #[cfg(target_os = "windows")]
    {
        // 屏蔽 LNK4104：link.exe 要求把 OLE 导出（DllGetClassObject /
        // DllCanUnloadNow / DllRegisterServer / DllUnregisterServer）标记为
        // PRIVATE，但它们由 COM 与 regsvr32 经 GetProcAddress 调用，警告无害。
        println!("cargo::rustc-cdylib-link-arg=/IGNORE:4104");

        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let ico = manifest_dir.join("../../assets/icons/black-hole.ico");

        if ico.exists() {
            let mut res = WindowsResource::new();
            res.set_icon(ico.to_str().unwrap());
            res.compile()
                .expect("Failed to embed icon into DLL resource");
            println!("cargo:rerun-if-changed={}", ico.display());
        } else {
            println!(
                "cargo:warning=Icon not found: {}, language bar will show default icon",
                ico.display()
            );
        }
    }
}
