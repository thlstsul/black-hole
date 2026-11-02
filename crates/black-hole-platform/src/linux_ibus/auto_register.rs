//! IBus 组件注册：把描述本引擎的 XML 部署到用户配置目录，让 IBus 能列出并拉起本输入法。
//!
//! 平台约束：IBus 只扫描 `~/.config/ibus/component/*.xml`，其中 `<exec>` 必须是可执行文件
//! 的绝对路径（IBus 按此拉起引擎，与 daemon 安装位置无关）；改完组件需 `ibus restart` 才
//! 生效，而该命令失败不影响已写入的文件，故只记警告、不让注册失败。

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process;
use tracing::{info, warn};

// ------------------------------------------------------------------
// IBus 组件 XML 模板
// ------------------------------------------------------------------

const IBUS_COMPONENT_TEMPLATE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<component>
  <name>org.freedesktop.IBus.Black-Hole</name>
  <description>Black-Hole IME</description>
  <exec>{exec_path} --ibus</exec>
  <version>0.1.0</version>
  <author>Black-Hole IME Team</author>
  <license>MIT</license>
  <homepage>https://github.com/black-hole/ime</homepage>
  <textdomain>black-hole</textdomain>
  <engines>
    <engine>
      <name>black-hole</name>
      <language>zh</language>
      <license>MIT</license>
      <author>Black-Hole IME Team</author>
      <icon>/usr/share/ibus-black-hole/icons/black-hole.svg</icon>
      <layout>us</layout>
      <longname>Black-Hole</longname>
      <description>Black-Hole IME with Pinyin and Shuangpin support</description>
      <rank>99</rank>
      <symbol>BH</symbol>
    </engine>
  </engines>
</component>
"#;

// ------------------------------------------------------------------
// 注册状态检查
// ------------------------------------------------------------------

/// 检查 IBus 组件 XML 是否已部署到用户配置目录。
pub fn is_registered() -> bool {
    ibus_component_path().exists()
}

// ------------------------------------------------------------------
// 自动注册
// ------------------------------------------------------------------

/// 生成并部署 IBus 组件 XML（`~/.config/ibus/component/black-hole.xml`）。
///
/// `<exec>` 填当前可执行文件的实际路径，IBus 之后按此拉起引擎。写入成功后
/// 尝试 `ibus restart` 让新组件生效，但该命令的失败不向上返回——文件已经
/// 部署好，下次 IBus 重启即会加载。
/// 获取可执行路径、创建目录、写文件失败时以 `io::Error` 返回。
pub fn register_ime() -> io::Result<()> {
    let component_dir = ibus_component_dir();
    fs::create_dir_all(&component_dir)?;

    let exec_path = env::current_exe()?.to_string_lossy().to_string();

    let xml_content = IBUS_COMPONENT_TEMPLATE.replace("{exec_path}", &exec_path);
    let xml_path = component_dir.join("black-hole.xml");
    fs::write(&xml_path, xml_content)?;

    info!("IBus component XML written to: {}", xml_path.display());

    // 尝试重启 ibus 使新组件生效
    match process::Command::new("ibus").arg("restart").output() {
        Ok(output) if output.status.success() => {
            info!("ibus restart succeeded");
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!("ibus restart failed: {}", stderr);
        }
        Err(e) => {
            warn!("Failed to run ibus restart: {}", e);
        }
    }

    Ok(())
}

// ------------------------------------------------------------------
// 路径辅助
// ------------------------------------------------------------------

fn ibus_component_dir() -> PathBuf {
    let home = env::var("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    home.join(".config/ibus/component")
}

fn ibus_component_path() -> PathBuf {
    ibus_component_dir().join("black-hole.xml")
}
