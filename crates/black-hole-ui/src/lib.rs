//! 候选窗与设置面板共用的 eframe/egui 基础设施：wgpu 配置、字体加载、Windows DWM 幽灵窗自愈。
//!
//! 候选窗随 daemon 常驻、每次按键都可能渲染，因此这里的配置优先保证长时运行
//! 稳定（绕开崩溃驱动、抑制逐帧噪音日志）而非渲染性能。
use black_hole_shared::candidate_layout::{
    CANDIDATE_WINDOW_WIDTH, EXPANDED_AVAILABLE_WIDTH, ITEM_SPACING,
    layout_candidates_into_rows_excluding,
};
use black_hole_shared::{Candidate, CandidateWindowSettings, Theme, UiCommand};
pub use candidate_window::run_candidate_window;
use eframe::egui::Frame as EguiFrame;
use eframe::egui::{
    Align, Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Label,
    Layout, Margin, Pos2, Rect, RichText, ScrollArea, Ui, Vec2, ViewportBuilder, ViewportCommand,
};
use eframe::egui_wgpu::{SurfaceErrorAction, WgpuSetup, WgpuSetupCreateNew};
use eframe::run_native;
use eframe::wgpu::{
    BackendOptions, Backends, CurrentSurfaceTexture, InstanceDescriptor, InstanceFlags,
    MemoryBudgetThresholds, MemoryHints, PowerPreference, wgt::DeviceDescriptor,
};
use eframe::{
    App, CreationContext, EventLoopBuilder, EventLoopBuilderHook, Frame, NativeOptions,
    WgpuConfiguration,
};
#[cfg(target_os = "windows")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
pub use settings_manager::SettingsManager;
pub use settings_panel::run_settings_panel;
use std::ffi::c_void;
use std::fs;
use std::mem;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use tracing::{debug, error, info, warn};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{HWND, POINT, RECT};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Dwm::{
    DWM_BB_BLURREGION, DWM_BB_ENABLE, DWM_BLURBEHIND, DwmEnableBlurBehindWindow,
};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow,
};
#[cfg(target_os = "windows")]
use windows::Win32::System::Threading::GetCurrentProcessId;
#[cfg(target_os = "windows")]
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetWindowLongPtrW, GetWindowThreadProcessId, SetWindowLongPtrW, WS_EX_NOACTIVATE,
    WindowFromPoint,
};
#[cfg(target_os = "windows")]
use winit::platform::windows::EventLoopBuilderExtWindows;
use winit::window::Window;

mod candidate_window;
mod mode_indicator;
pub mod settings_manager;
pub mod settings_panel;
pub mod theme;

/// Windows 专属：候选窗"幽灵态"检测与自愈。
///
/// 症状：窗口 `IsWindowVisible=true`、位置正确、egui 每帧正常 present，
/// 但 DWM 不再合成该窗口——屏幕上看不到（或截到背后内容），命中测试穿透。
/// 实测（2026-10-26 活体验证）：对幽灵窗口重新调用 `DwmEnableBlurBehindWindow`
/// （winit 建窗时设置的逐像素透明绑定）即可让 DWM 重挂窗口视觉、立即复活。
///
/// 看门狗：候选窗显示期间用 `WindowFromPoint` 抽检窗口中心点，若命中的是
/// 其它进程的窗口即判定为幽灵态（仅显示分支每帧抽检，隐藏态不检测）。
#[cfg(target_os = "windows")]
mod dwm_heal {
    use super::*;

    /// 连续命中外部进程窗口多少次才触发 heal：置顶覆盖窗口或混合 DPI
    /// 偏差会造成单次误报，连续 10 次（≈0.3s）才判定为幽灵态，
    /// 单次命中降为 debug
    const GHOST_HEAL_CONFIRMATION_HITS: usize = 10;
    static GHOST_HIT_COUNT: AtomicUsize = AtomicUsize::new(0);

    /// 检测候选窗是否处于幽灵态；是则重设 DWM 透明绑定并返回 true。
    ///
    /// `hwnd`：候选窗句柄；`center`：窗口中心的**物理**像素坐标。
    pub fn check_and_heal(hwnd: HWND, center: POINT) -> bool {
        let top = unsafe { WindowFromPoint(center) };
        if top.is_invalid() {
            return false;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(top, Some(&mut pid)) };
        if pid == unsafe { GetCurrentProcessId() } {
            // 命中自己（候选窗或其子窗）：窗口合成正常
            GHOST_HIT_COUNT.store(0, Ordering::Relaxed);
            return false;
        }
        let hits = GHOST_HIT_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if hits < GHOST_HEAL_CONFIRMATION_HITS {
            debug!(
                hit_pid = pid,
                hits, "center hit another process's window, not healing yet"
            );
            return false;
        }
        GHOST_HIT_COUNT.store(0, Ordering::Relaxed);
        warn!(
            hit_pid = pid,
            "candidate window is visible but not composited (DWM ghost), re-binding transparency"
        );
        heal(hwnd);
        true
    }

    /// 清零连续命中计数：supervisor 每轮重建事件循环时调用，
    /// 避免上一窗口实例残留的命中数污染新窗口的判定
    pub fn reset_ghost_hits() {
        GHOST_HIT_COUNT.store(0, Ordering::Relaxed);
    }

    /// 重新打上 winit 建窗时设置的 DWM 逐像素透明绑定（空区域 blur-behind），
    /// 促使 DWM 重建该窗口的合成视觉。
    pub fn heal(hwnd: HWND) {
        unsafe {
            // 与 winit platform_impl/windows/window.rs on_create 一致：
            // 空区域（-1,-1）+ DWM_BB_ENABLE | DWM_BB_BLURREGION
            let region = CreateRectRgn(0, 0, -1, -1);
            let bb = DWM_BLURBEHIND {
                dwFlags: DWM_BB_ENABLE | DWM_BB_BLURREGION,
                fEnable: true.into(),
                hRgnBlur: region,
                fTransitionOnMaximized: false.into(),
            };
            let hr = DwmEnableBlurBehindWindow(hwnd, &bb);
            let _ = DeleteObject(region.into());
            if let Err(e) = hr {
                warn!(error = %e, "DwmEnableBlurBehindWindow failed during ghost heal");
            }
        }
    }
}

/// 候选窗显示期间的幽灵看门狗抽检节流：每 2 帧检测一次即可，
/// 命中测试与 DWM 调用开销都很小，但要避免逐帧噪音
#[cfg(target_os = "windows")]
const GHOST_CHECK_FRAME_INTERVAL: u32 = 2;

/// 加载系统字体作为 egui 的 fallback，补齐中文字形。
///
/// egui 内置字体不含 CJK 字形，缺字会渲染成豆腐块；候选窗与设置面板都
/// 必须在建窗后立即调用。找不到可读的系统字体时保持默认字体，不 panic。
pub fn configure_fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();

    if let Some(font_data) = load_system_font_data() {
        let name = "system_font".to_owned();
        fonts.font_data.insert(name.clone(), Arc::new(font_data));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push(name.clone());
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push(name);
        ctx.set_fonts(fonts);
    }
}

/// 按平台候选路径依次读取系统字体，返回第一个可读的。
///
/// 列表按可用性从高到低排列（微软雅黑 → 其它中文字体 → 西文字体），
/// 至少保证界面有字体可用，字形是否含 CJK 由排序先后负责。
fn load_system_font_data() -> Option<FontData> {
    #[cfg(target_os = "windows")]
    let paths = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhbd.ttc",
        r"C:\Windows\Fonts\simsun.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
    ];

    #[cfg(target_os = "linux")]
    let paths = [
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
    ];

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let paths: [&str; 0] = [];

    for path in &paths {
        if let Ok(data) = fs::read(path) {
            return Some(FontData::from_owned(data));
        }
    }
    None
}

/// 候选窗/设置面板共用的 wgpu 配置。
///
/// Windows 上排除 Vulkan 后端：Intel 核显（如 UHD 630）的 igvk64.dll 驱动在
/// wgpu 初始化/渲染时存在访问冲突崩溃（0xc0000005，事件日志 faulting module
/// 即 igvk64.dll），候选窗随 daemon 常驻、每次按键都可能触发渲染，必须绕开；
/// DX12（含 WARP 兜底）在 Windows 上始终可用。非 Windows 保持原有后端集合。
fn wgpu_configuration() -> WgpuConfiguration {
    #[cfg(target_os = "windows")]
    let backends = Backends::PRIMARY - Backends::VULKAN;
    #[cfg(not(target_os = "windows"))]
    let backends = Backends::PRIMARY;

    WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(WgpuSetupCreateNew {
            instance_descriptor: InstanceDescriptor {
                flags: InstanceFlags::empty(),
                backends,
                memory_budget_thresholds: MemoryBudgetThresholds::default(),
                backend_options: BackendOptions::default(),
                display: None, // 关键：禁用所有 debug/validation
            },
            device_descriptor: Arc::new(|_adapter| DeviceDescriptor {
                memory_hints: MemoryHints::Manual {
                    suballocated_device_memory_block_size: 4 * 1024 * 1024..16 * 1024 * 1024,
                },
                ..Default::default()
            }),
            display_handle: None,
            power_preference: PowerPreference::None,
            native_adapter_selector: None,
        }),
        // surface 获取失败的定位日志：默认实现只打 trace/debug，文件日志里
        // 看不到。Lost/Outdated 沿用默认恢复动作（重建/重配置 surface）。
        on_surface_status: Arc::new(|status| match status {
            CurrentSurfaceTexture::Outdated => SurfaceErrorAction::Reconfigure,
            CurrentSurfaceTexture::Lost => {
                warn!("wgpu surface lost, recreating surface");
                SurfaceErrorAction::RecreateSurface
            }
            // 瞬态失败（高负载获取超时 / 窗口被遮挡最小化）：跳帧即可，
            // 逐次 warn 会以每帧一条的频率刷爆长期保留的文件日志，稀释
            // 真正的 Lost/Outdated 线索
            CurrentSurfaceTexture::Timeout | CurrentSurfaceTexture::Occluded => {
                SurfaceErrorAction::SkipFrame
            }
            other => {
                warn!(?other, "wgpu surface acquire failed, skipping frame");
                SurfaceErrorAction::SkipFrame
            }
        }),
        ..Default::default()
    }
}
