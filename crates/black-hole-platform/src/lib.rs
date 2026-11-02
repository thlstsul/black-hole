//! 平台适配层：把各系统的原生输入法接口接入引擎与 UI 的 IPC 通道。
//!
//! 上层只依赖 `PlatformIme`，具体实现按目标平台条件编译导出；不支持的
//! 平台统一返回 `PlatformError::Unsupported`，避免调用方各自散落 cfg 分支。
//! 各实现在独立线程上运行，与引擎之间只经 channel 通信，不共享可变状态。

use black_hole_shared::{EngineCommand, SchemeResult, UiCommand};
use std::sync::mpsc::{Receiver, Sender};

#[cfg(target_os = "windows")]
pub use windows_tsf::WindowsTsfIme;

#[cfg(target_os = "linux")]
pub use linux_ibus::LinuxIbusIme;

pub use system_theme::system_uses_dark_mode;

/// 平台输入法抽象 trait
///
/// 平台层负责将系统原生输入事件转换为 `EngineCommand` 发送给引擎线程，
/// 并从 `platform_rx` 接收引擎处理结果以执行平台特定的文本操作
/// （如 IBus CommitText、TSF composition 更新等）。
/// UI 相关的结果（候选窗口显示/隐藏）由引擎线程直接通过 `ui_tx` 发送给 UI 线程，
/// 平台层不直接参与 UI 渲染。
pub trait PlatformIme: Send {
    /// 启动平台输入法服务，阻塞直到服务结束。
    fn run(
        &mut self,
        engine_tx: Sender<EngineCommand>,
        platform_rx: Receiver<SchemeResult>,
        ui_tx: Sender<UiCommand>,
    ) -> Result<(), PlatformError>;
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("platform not supported")]
    Unsupported,
    #[error("COM initialization failed: {0}")]
    ComInit(String),
    #[error("DBus error: {0}")]
    Dbus(String),
    #[error("unknown error: {0}")]
    Other(String),
}

/// 开机自启动管理（平台相关）
pub mod auto_start;

/// 系统明暗主题探测（UI 解析 `Theme::System` 与语言栏按钮共用）
pub mod system_theme;

#[cfg(target_os = "windows")]
pub mod ipc;

#[cfg(target_os = "windows")]
pub mod windows_tsf;

#[cfg(target_os = "linux")]
pub mod linux_ibus;
