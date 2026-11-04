//! 候选窗（eframe + egui 单窗口三形态：候选列表 / 中英徽标 / 隐藏）。
//!
//! 事件循环由监管循环包裹，panic 或异常退出后按指数退避重启；命令线程与渲染
//! 线程经 `AppState` 共享，锁的持有范围与命令丢弃语义都以"事件循环可能随时
//! 死掉重启"为前提设计。

use super::mode_indicator::{
    BADGE_HEIGHT, BADGE_WIDTH, IndicatorState, MonitorRects, WindowMode, WindowSent,
    render_badge_content, sync_window_commands,
};
use super::*;
use black_hole_shared::InputContext;
use eframe::egui::{InnerResponse, Visuals};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SCROLL_AREA_MAX_HEIGHT: f32 = 200.0;

/// 等待动画：三个点的呼吸周期（秒）
const COMPLETION_PENDING_PERIOD_SECS: f32 = 1.2;

pub(crate) struct AppState {
    visible: bool,
    code: String,
    candidates: Vec<Candidate>,
    selected_index: usize,
    caret_x: i32,
    caret_y: i32,
    caret_h: i32,
    should_exit: bool,
    theme: Theme,
    expanded: bool,
    /// 候选文字字号（设置项，热更新生效）
    font_size: u32,
    /// 最大候选数（设置项，热更新生效）
    max_candidates: usize,
    /// LLM 整句补全文本（首行选中词后的灰色 ghost text）
    completion: Option<String>,
    /// 补全对应的编码串，与当前 code 比对避免异步结果错位显示
    completion_code: String,
    /// 补全对应的选中候选索引，与当前 selected_index 比对：
    /// 导航到其它选项时旧补全自动失效，新选中项由新请求的补全接管
    completion_index: usize,
    /// 补全请求已投递、结果未到达：首行显示等待动画；
    /// 到达（含失败/超时 None）即清除。Some(起点) 即在途，
    /// 起点同时作为呼吸动画相位基准，逐帧递进
    completion_pending_at: Option<Instant>,
    /// "整句上屏"实际绑定的按键名（daemon 同步，默认 Tab），首行提示用
    commit_sentence: String,
    /// 中英模式徽标状态：聚焦显示、输入隐藏、切换再现（见 mode_indicator）
    indicator: IndicatorState,
    /// 窗口级视口命令去重状态（候选/徽标/隐藏三形态统一，见 WindowSent）
    sent: WindowSent,
    /// 显示器矩形缓存（物理像素 + 缩放），供徽标夹取光标所在工作区
    monitors: MonitorRects,
    /// 用户主动退出（Exit 命令）标志：与 should_exit 同源，供监管循环
    /// 区分"主动退出"与"事件循环异常结束（device lost / panic 等静默失效）"
    exiting: Arc<AtomicBool>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            visible: false,
            code: String::new(),
            candidates: Vec::new(),
            selected_index: 0,
            caret_x: 0,
            caret_y: 0,
            caret_h: 0,
            should_exit: false,
            theme: Theme::Light,
            expanded: false,
            font_size: 14,
            max_candidates: 9,
            completion: None,
            completion_code: String::new(),
            completion_index: 0,
            completion_pending_at: None,
            commit_sentence: "Tab".to_string(),
            indicator: IndicatorState::default(),
            sent: WindowSent::default(),
            monitors: Vec::new(),
            exiting: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub struct ImeUiApp {
    state: Arc<Mutex<AppState>>,
    /// 已应用全局样式的主题（含 `System` 解析后的明暗），仅在变化时重设：
    /// 候选窗每次按键都会重绘，逐帧 `set_visuals` 会白白丢弃样式缓存。
    applied_theme: Option<(Theme, bool)>,
    /// 上次刷新显示器缓存（存于 AppState.monitors）的时间
    monitors_refreshed_at: Option<Instant>,
    /// 上一帧渲染的窗口形态：形态切换时才打日志，避免逐帧刷屏
    last_mode: Option<WindowMode>,
    /// 幽灵看门狗帧计数（每 GHOST_CHECK_FRAME_INTERVAL 帧抽检一次）
    ghost_check_counter: u32,
    /// 候选窗原生句柄缓存（首次显示分支时取，供看门狗使用）
    cached_hwnd: Option<usize>,
}

/// 显示器拓扑仅在热插拔/显示设置变化时改变，周期刷新兜底即可
const MONITORS_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

impl ImeUiApp {
    pub fn new(_cc: &CreationContext<'_>, state: Arc<Mutex<AppState>>) -> Self {
        Self {
            state,
            applied_theme: None,
            monitors_refreshed_at: None,
            last_mode: None,
            ghost_check_counter: 0,
            cached_hwnd: None,
        }
    }
}

impl ImeUiApp {
    /// 幽灵看门狗：可见期间抽检 DWM 是否仍在合成本窗口。长时运行下
    /// 透明绑定偶发脱钩——窗口 IsWindowVisible=true、egui 每帧正常
    /// present，但 DWM 不合成，屏幕上看不到（命中测试穿透）。检测到
    /// 即重绑 DWM 透明绑定，立即恢复（活体验证有效，见 dwm_heal）。
    #[cfg(target_os = "windows")]
    fn run_ghost_watchdog(
        &mut self,
        ctx: &Context,
        frame: &Frame,
        sent: WindowSent,
        geometry_pending: bool,
    ) {
        // 可见形态的窗口中心（逻辑坐标）：候选与徽标均需覆盖——徽标可见
        // 时长可达整个输入会话，同样面临透明绑定脱钩风险
        let watch_center = match sent {
            WindowSent::Candidates { x, y, w, h } => Some((x + w / 2.0, y + h / 2.0)),
            WindowSent::Badge { x, y } => Some((x + BADGE_WIDTH / 2.0, y + BADGE_HEIGHT / 2.0)),
            _ => None,
        };
        let Some((cx, cy)) = watch_center else {
            return;
        };
        // 命令生效前窗口仍在旧几何处，按目标坐标探测会误判幽灵态
        // （OuterPosition 异步应用，详见 ui() 中 geometry_pending 的说明）
        if geometry_pending {
            return;
        }
        self.ghost_check_counter = self.ghost_check_counter.wrapping_add(1);
        if !self
            .ghost_check_counter
            .is_multiple_of(GHOST_CHECK_FRAME_INTERVAL)
        {
            return;
        }
        let Some(hwnd_raw) = self.ensure_hwnd(frame) else {
            return;
        };
        let ppp = ctx.pixels_per_point();
        let center = POINT {
            x: (cx * ppp) as i32,
            y: (cy * ppp) as i32,
        };
        dwm_heal::check_and_heal(HWND(hwnd_raw as *mut c_void), center);
    }

    /// 缓存候选窗 HWND（首次成功获取后不再查询）
    #[cfg(target_os = "windows")]
    fn ensure_hwnd(&mut self, frame: &Frame) -> Option<usize> {
        if self.cached_hwnd.is_some() {
            return self.cached_hwnd;
        }
        let window = frame.winit_window()?;
        let handle = window.window_handle().ok()?;
        let RawWindowHandle::Win32(h) = handle.as_raw() else {
            return None;
        };
        self.cached_hwnd = Some(h.hwnd.get() as usize);
        self.cached_hwnd
    }

    /// 补齐候选窗的 WS_EX_NOACTIVATE 样式（每帧检查，缺失即补）。
    ///
    /// 候选窗是独立顶层窗口，默认被点击时会激活：宿主应用随即失去 TSF
    /// 键盘焦点，走失焦路径重置引擎并收起候选窗——表现为"点在候选窗
    /// 自己身上反而把候选窗关掉"。加上该样式后点击不再转移焦点。
    /// 必须逐帧检查：winit 每次应用窗口标志（显隐/置顶等）都会按自身
    /// 状态重写 GWL_EXSTYLE，只设一次会被下一次显示抹掉。
    #[cfg(target_os = "windows")]
    fn ensure_no_activate_style(&mut self, frame: &Frame) {
        let Some(hwnd_raw) = self.ensure_hwnd(frame) else {
            return;
        };
        let hwnd = HWND(hwnd_raw as *mut c_void);
        unsafe {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            if ex_style & WS_EX_NOACTIVATE.0 as isize == 0 {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | WS_EX_NOACTIVATE.0 as isize);
            }
        }
    }
}

impl App for ImeUiApp {
    /// 取当前主题的 base_100，与帧填充色一致（返回值需为 gamma 空间，egui 的要求）。
    fn clear_color(&self, _visuals: &Visuals) -> [f32; 4] {
        let theme = self.state.lock().unwrap().theme;
        theme::palette(theme).base_100.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut Ui, frame: &mut Frame) {
        let ctx = ui.ctx().clone();

        #[cfg(target_os = "windows")]
        self.ensure_no_activate_style(frame);

        // 显示器枚举（winit 系统调用）不持锁执行：命令线程处理每条
        // UiCommand 都要取同一把锁，持锁枚举会把进行中的命令阻塞整个
        // 枚举时长（缓存每 ~5s 过期一次即触发）。
        let monitors_maybe = {
            let state = self.state.lock().unwrap();
            if state.should_exit {
                drop(state);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            }
            // 显示器矩形缓存（物理像素 + 缩放），供徽标定位夹取使用；
            // 仅在首次或超期时重新枚举，避免每帧 EnumDisplayMonitors 开销
            if self
                .monitors_refreshed_at
                .is_none_or(|t| t.elapsed() >= MONITORS_REFRESH_INTERVAL)
            {
                Some(collect_monitors(frame))
            } else {
                None
            }
        };

        // 本帧的目标形态与窗口命令：单窗口三形态（候选/徽标/隐藏，互斥，
        // 候选优先），由 sync_window_commands 纯函数计算并按 WindowSent 去重。
        // 锁只覆盖状态读取与 sync 计算（含夹取所需的 winit 显示器查询）；
        // 命令线程取同一把锁，短暂阻塞可接受。
        let (mode, new_sent, pending_cmds) = {
            let mut state = self.state.lock().unwrap();

            if state.should_exit {
                drop(state);
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            }

            if let Some(monitors) = monitors_maybe {
                state.monitors = monitors;
                self.monitors_refreshed_at = Some(Instant::now());
            }

            // 候选请求存在时走候选形态（优先级由 None/Some 区分），否则
            // 徽标请求（visible && has_caret）或全隐藏由 sync 内部判定
            let candidates = (state.visible && !state.candidates.is_empty()).then(|| {
                let (w, h) = estimate_window_size(&state);
                (state.caret_x, state.caret_y, state.caret_h, w, h)
            });
            let (sent, cmds) = sync_window_commands(
                &state.indicator,
                candidates,
                &state.monitors,
                ctx.pixels_per_point(),
                get_screen_rect(frame),
                state.sent,
            );
            let mode = WindowMode::of_sent(&sent);
            state.sent = sent;
            (mode, sent, cmds)
        };

        // 本帧下发了位置/尺寸/显隐命令时，窗口实际几何尚未随命令生效
        // （OuterPosition 由 winit 在本帧结束后异步应用）：此时用目标坐标
        // 做 WindowFromPoint 探测命中的是窗口旧位置（多为停放处或其它进程
        // 窗口），会误判 DWM 幽灵态，故跳过本帧抽检
        let geometry_pending = !pending_cmds.is_empty();
        for cmd in pending_cmds {
            // 显示命令会让 winit 按自身标志重写 GWL_EXSTYLE（丢掉
            // WS_EX_NOACTIVATE）：立即排一帧补回样式，避免点击候选窗的
            // 窗口期被误当成"激活并关窗"
            #[cfg(target_os = "windows")]
            if matches!(cmd, ViewportCommand::Visible(true)) {
                ctx.request_repaint();
            }
            ctx.send_viewport_cmd(cmd);
        }

        // 形态切换日志：三态转换各打一条，避免逐帧刷屏
        if self.last_mode != Some(mode) {
            info!(mode = ?mode, sent = ?new_sent, "candidate window render: mode switch");
            self.last_mode = Some(mode);
        }

        // 幽灵看门狗：可见期间抽检 DWM 是否仍在合成本窗口，检测到脱钩即
        // 重绑透明绑定立即恢复（详见 run_ghost_watchdog）。须在 state 加锁
        // 前调用（&mut self 与锁 guard 的借用互斥；Hidden 形态下其内部
        // watch_center 为 None，直接返回）
        #[cfg(target_os = "windows")]
        self.run_ghost_watchdog(&ctx, frame, new_sent, geometry_pending);

        let state = self.state.lock().unwrap();

        // 隐藏态：无内容可画，结束本帧（停放/隐藏命令已由形态同步下发）
        if mode == WindowMode::Hidden {
            return;
        }

        // 可见形态下 1Hz 心跳重绘：命令去重后空闲期不再产生帧，看门狗
        // 只在输入驱动的帧内运行会漏检幽灵态
        ctx.request_repaint_after(Duration::from_secs(1));

        if mode == WindowMode::Badge {
            render_badge_content(&state.indicator, state.theme, ui);
            return;
        }

        // 显示窗口：完整列表保留在 state 中，渲染仅取包含选中项的窗口，
        // 使高亮与引擎实际选择保持一致
        let (win_start, win_end) = display_window(&state);
        let win = &state.candidates[win_start..win_end];
        let win_selected = state.selected_index - win_start;
        let (desired_width, desired_height) = estimate_window_size(&state);

        let colors = theme::palette(state.theme);
        theme::sync_visuals(&ctx, state.theme, &mut self.applied_theme);

        EguiFrame::new()
            .fill(colors.base_100)
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_min_size(Vec2::new(desired_width, desired_height));
                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    render_first_row(ui, &state, win, win_selected, &colors);
                    ui.add_space(6.0);
                    render_candidate_rows(ui, &state, win, win_selected, &colors);
                });
            });
    }
}

/// 获取当前显示器工作区逻辑坐标矩形（排除任务栏），用于边界防越
pub(crate) fn get_screen_rect(frame: &Frame) -> Option<Rect> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let window = frame.winit_window()?;
        let monitor = window
            .current_monitor()
            .or_else(|| window.primary_monitor())?;
        let scale = monitor.scale_factor() as f32;

        if let Some(rect) = windows_work_area(window, scale) {
            return Some(rect);
        }

        // 非 Windows 或获取工作区失败时回退到完整监视器尺寸
        let size = monitor.size();
        let pos = monitor.position();
        Some(Rect::from_min_size(
            Pos2::new(pos.x as f32 / scale, pos.y as f32 / scale),
            Vec2::new(size.width as f32 / scale, size.height as f32 / scale),
        ))
    }
    #[cfg(target_arch = "wasm32")]
    {
        None
    }
}

/// Windows 下通过 Win32 API 获取工作区逻辑矩形；失败返回 None。
#[cfg(target_os = "windows")]
fn windows_work_area(window: &Window, scale: f32) -> Option<Rect> {
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return None;
    };
    let hwnd = HWND(h.hwnd.get() as *mut c_void);
    unsafe {
        let hmonitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        };
        if !GetMonitorInfoW(hmonitor, &mut info).as_bool() {
            return None;
        }
        Some(Rect::from_min_max(
            Pos2::new(
                info.rcWork.left as f32 / scale,
                info.rcWork.top as f32 / scale,
            ),
            Pos2::new(
                info.rcWork.right as f32 / scale,
                info.rcWork.bottom as f32 / scale,
            ),
        ))
    }
}

/// 非 Windows 平台没有 Win32 工作区可查，始终回退到监视器尺寸。
#[cfg(not(target_os = "windows"))]
fn windows_work_area(_window: &Window, _scale: f32) -> Option<Rect> {
    None
}

/// 选中候选（首行）字号：在基础字号上放大，保持与候选项的视觉层级
fn selected_font_size(font_size: u32) -> f32 {
    font_size as f32 + 10.0
}

/// 候选项字号：基础字号 + 少量补偿（与历史硬编码 16px 对齐）
fn item_font_size(font_size: u32) -> f32 {
    font_size as f32 + 2.0
}

/// 计算当前应渲染的候选下标窗口 [start, end)：
/// - 展开状态：返回完整列表，由 ScrollArea 负责滚动，避免候选被截断
/// - 折叠状态：首选词 + 最多 max_candidates 个候选（不含首选），且始终
///   包含引擎的选中索引，保证 UI 高亮与引擎实际选择一致，
///   也与展开态的候选数量口径统一。
fn display_window(state: &AppState) -> (usize, usize) {
    let len = state.candidates.len();
    if state.expanded {
        return (0, len);
    }
    let window = state.max_candidates.max(1) + 1; // 首选词 + max_candidates 个
    if len <= window {
        return (0, len);
    }
    // 折叠状态：选中索引超出首屏窗口时，窗口跟随滚动以包含选中项
    let end = (state.selected_index + 1).max(window).min(len);
    let start = end - window;
    (start, end)
}

/// 估算当前形态的窗口逻辑尺寸，供视口命令与内容区 `set_min_size` 共用。
///
/// 高度按展开/折叠分别累计行高：折叠态只算首行 + 一行候选，展开态按实际
/// 排布行数累计并受 `SCROLL_AREA_MAX_HEIGHT` 与 320px 上限约束，避免被隐藏
/// 的候选把窗口撑高。
fn estimate_window_size(state: &AppState) -> (f32, f32) {
    let frame_padding = 20.0; // 外层 Frame inner_margin 10 * 2
    let row_spacing = 12.0; // 行间距
    // 候选项行高：字号 + Frame inner_margin 4+4 + 余量
    let candidate_row_height = item_font_size(state.font_size) + 14.0;

    // 只按当前显示窗口估算尺寸，避免隐藏候选撑高窗口
    let (win_start, win_end) = display_window(state);
    let win = &state.candidates[win_start..win_end];

    let first_row_height = if win.is_empty() {
        0.0
    } else {
        // 选中项行高：字号 + inner_margin 6+6 + 少量余量
        selected_font_size(state.font_size) + 18.0
    };

    let total_width = CANDIDATE_WINDOW_WIDTH;

    let total_height = if win.is_empty() {
        0.0
    } else if state.expanded {
        // 展开状态：根据实际行数计算内容高度，避免固定留白（排除首选词）
        let rows = layout_candidates_into_rows_excluding(
            win,
            EXPANDED_AVAILABLE_WIDTH,
            ITEM_SPACING,
            Some(0),
        );
        // ScrollArea 内部每行之间有 item_spacing.y = 6.0，需计入
        let inter_row_spacing = 6.0f32;
        let content_height = rows.len() as f32 * candidate_row_height
            + rows.len().saturating_sub(1) as f32 * inter_row_spacing;
        let scroll_height = content_height.min(SCROLL_AREA_MAX_HEIGHT);
        (first_row_height + scroll_height + row_spacing + frame_padding).max(64.0)
    } else {
        // 折叠状态：第一行 + 第二行（如果有）+ padding
        let second_row_height = if win.len() <= 1 {
            0.0
        } else {
            item_font_size(state.font_size) + 16.0
        };
        (first_row_height + second_row_height + row_spacing + frame_padding).max(64.0)
    };

    (total_width, total_height.min(320.0))
}

/// 运行期设置快照（监管循环层级持有）：命令线程随设置类命令同步更新，
/// 事件循环重启后据此重建 AppState，运行期配置（主题/字号/候选数/上屏键）
/// 不回退到进程启动值
struct RuntimeSettings {
    theme: Theme,
    cw: CandidateWindowSettings,
    commit_sentence: String,
}

/// 启动候选窗口事件循环（阻塞当前线程）。
///
/// 本函数内的监管循环假定每一轮事件循环都可能因 panic、device lost 或静默
/// 失效而结束：命令接收端与运行期设置放在循环外共享，重启后新事件循环从
/// 同一队列继续消费，停机期间到达的命令不丢，配置也不回退到进程启动值。
pub fn run_candidate_window(
    ui_rx: Receiver<UiCommand>,
    initial_theme: Theme,
    initial_cw: CandidateWindowSettings,
) {
    // 命令接收端改为共享：事件循环重启后，新命令线程从同一队列继续消费，
    // 停机期间到达的命令不会丢失。锁只覆盖 recv_timeout 调用本身。
    let ui_rx = Arc::new(Mutex::new(ui_rx));
    let settings = Arc::new(Mutex::new(RuntimeSettings {
        theme: initial_theme,
        cw: initial_cw,
        commit_sentence: "Tab".to_string(),
    }));
    // 连续快速失败计数：区分偶发故障与确定性失败，后者无限重启只会
    // 空转刷日志；本轮正常运行超 60s 视为成功清零
    const MAX_CONSECUTIVE_FAILURES: u32 = 5;
    let mut consecutive_failures: u32 = 0;
    let mut started_at = Instant::now();
    loop {
        let exiting = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let result = catch_unwind(AssertUnwindSafe(|| {
            run_candidate_window_inner(
                ui_rx.clone(),
                settings.clone(),
                exiting.clone(),
                running.clone(),
            );
        }));
        running.store(false, Ordering::SeqCst);
        if let Err(e) = result {
            let msg = e
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| e.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            error!(msg, "run_candidate_window panicked");
        }
        if exiting.load(Ordering::SeqCst) {
            info!("run_candidate_window: exit requested, supervisor quitting");
            return;
        }
        // 本轮正常运行超过 60s 视为成功，重置连续失败计数
        if started_at.elapsed() >= Duration::from_secs(60) {
            consecutive_failures = 0;
        }
        consecutive_failures += 1;
        if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            error!(
                consecutive_failures,
                "candidate window event loop keeps failing to start, giving up"
            );
            return;
        }
        // 指数退避：2s → 4s → 8s → 16s，封顶 16s
        let backoff = Duration::from_secs(2u64 << (consecutive_failures - 1).min(3));
        warn!(
            consecutive_failures,
            backoff_secs = backoff.as_secs(),
            "run_candidate_window: event loop ended unexpectedly, restarting"
        );
        thread::sleep(backoff);
        started_at = Instant::now();
    }
}

/// 单轮事件循环：按监管快照重建 `AppState`、起命令线程、跑 eframe 直到窗口
/// 关闭或异常返回。异常不在此处理，交由外层监管循环决定是否重启。
fn run_candidate_window_inner(
    ui_rx: Arc<Mutex<Receiver<UiCommand>>>,
    settings: Arc<Mutex<RuntimeSettings>>,
    exiting: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
) {
    info!("run_candidate_window: starting");

    // 新窗口实例从干净计数开始：上一实例残留的命中数不得参与本轮判定
    #[cfg(target_os = "windows")]
    dwm_heal::reset_ghost_hits();

    let (theme, cw, commit_sentence) = {
        let s = settings.lock().unwrap();
        (s.theme, s.cw.clone(), s.commit_sentence.clone())
    };
    let state = Arc::new(Mutex::new(AppState {
        theme,
        font_size: cw.font_size,
        max_candidates: cw.max_candidates,
        commit_sentence,
        exiting,
        ..AppState::default()
    }));

    #[cfg(target_os = "windows")]
    let event_loop_builder = Some(Box::new(|builder: &mut EventLoopBuilder<_>| {
        builder.with_any_thread(true);
    }) as EventLoopBuilderHook);

    #[cfg(not(target_os = "windows"))]
    let event_loop_builder: Option<EventLoopBuilderHook> = None;

    let options = NativeOptions {
        viewport: ViewportBuilder::default()
            .with_decorations(false)
            .with_transparent(false)
            .with_always_on_top()
            .with_active(false)
            .with_resizable(false)
            .with_visible(false)
            .with_taskbar(false)
            .with_inner_size([320.0, 40.0]),
        event_loop_builder,
        wgpu_options: wgpu_configuration(),
        ..Default::default()
    };

    let result = run_native(
        "Black-Hole Candidate",
        options,
        Box::new(|cc| {
            configure_fonts(&cc.egui_ctx);
            spawn_command_thread(
                cc.egui_ctx.clone(),
                ui_rx,
                Arc::clone(&state),
                running,
                settings,
            );
            Ok(Box::new(ImeUiApp::new(cc, state)))
        }),
    );

    if let Err(e) = result {
        error!(error = ?e, "eframe run_native error");
    }
}

/// 启动后台线程：从 channel 接收 UI 命令并应用到共享状态，
/// 需要重绘时通知 egui。
fn spawn_command_thread(
    ctx: Context,
    ui_rx: Arc<Mutex<Receiver<UiCommand>>>,
    state: Arc<Mutex<AppState>>,
    running: Arc<AtomicBool>,
    settings: Arc<Mutex<RuntimeSettings>>,
) {
    thread::spawn(move || {
        info!("channel thread started");
        loop {
            // 持锁仅覆盖 recv_timeout：事件循环结束后 running 置 false，
            // 本线程须及时退出，把队列让给重启轮次的新命令线程
            let received = {
                let guard = match ui_rx.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                // running 检查必须在锁内、recv 之前：事件循环异常结束后的
                // 重启窗口期内，本线程若继续消费共享队列，会把命令 apply 到
                // 已废弃的旧 AppState（request_repaint 落在死 Context 上），
                // 新轮次收不到；命令流密集（连续打字）时更会因收不到超时
                // 分支而永不退出。running==false 时立即退出，队列完整留给
                // 新线程
                if !running.load(Ordering::SeqCst) {
                    break;
                }
                guard.recv_timeout(Duration::from_millis(200))
            };
            match received {
                Ok(cmd) => {
                    info!(
                        cmd = ?mem::discriminant(&cmd),
                        "channel thread recv"
                    );
                    if !apply_received_command(cmd, &ctx, &state, &settings, &running) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !running.load(Ordering::SeqCst) {
                        info!("channel thread exited (event loop ended)");
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    info!("channel thread exited (channel disconnected)");
                    break;
                }
            }
        }
    });
}

/// 处理一条已接收的 UI 命令。返回 `false` 表示事件循环已结束、
/// 命令线程应退出（命令已按语义处置或丢弃）。
fn apply_received_command(
    cmd: UiCommand,
    ctx: &Context,
    state: &Arc<Mutex<AppState>>,
    settings: &Arc<Mutex<RuntimeSettings>>,
    running: &Arc<AtomicBool>,
) -> bool {
    // apply 前复查：recv 在途 ≤200ms 内事件循环可能已结束，
    // 此时命令只能丢弃，不能 apply 到废弃的旧 AppState
    if !running.load(Ordering::SeqCst) {
        // Exit 是一次性命令：丢弃即永久丢失用户退出请求。
        // 退出语义不依赖旧 AppState 的 apply 路径，直接从共享
        // 状态转达给监管循环，避免 UI 进程被无限重启
        if matches!(&cmd, UiCommand::Exit) {
            warn!("event loop ended while Exit in flight, forwarding exit request");
            if let Ok(mut s) = state.lock() {
                s.should_exit = true;
                s.exiting.store(true, Ordering::SeqCst);
            }
        } else {
            warn!(cmd = ?mem::discriminant(&cmd), "event loop ended while command in flight, dropping");
        }
        return false;
    }
    if let UiCommand::ShowCandidates {
        code,
        candidates,
        selected_index,
        context,
        ..
    } = &cmd
    {
        info!(
            code_len = code.len(),
            candidates = candidates.len(),
            selected = selected_index,
            caret_x = context.caret_x,
            caret_y = context.caret_y,
            "show candidates reached UI"
        );
    }
    let settings_cmd = matches!(
        &cmd,
        UiCommand::SetTheme(_)
            | UiCommand::SetCandidateWindowSettings(_)
            | UiCommand::SetCommitSentenceKey(_)
    );
    // 单次加锁：apply_ui_command 全程持锁，该路径是每条命令
    // 的必经热路径（锁可能被渲染线程整帧持有）
    let should_repaint = {
        let mut s = state.lock().unwrap();
        apply_ui_command(&mut s, cmd)
    };
    // 设置类命令同步到监管快照：事件循环重启后据此重建
    // AppState，运行期配置不回退
    if settings_cmd {
        let mut rt = settings.lock().unwrap();
        let s = state.lock().unwrap();
        rt.theme = s.theme;
        rt.cw.font_size = s.font_size;
        rt.cw.max_candidates = s.max_candidates;
        rt.commit_sentence = s.commit_sentence.clone();
    }
    // 单窗口（候选/徽标同窗）：request_repaint() 直接作用于它，
    // 无需旧实现（独立徽标 viewport）的定向重绘
    if should_repaint {
        ctx.request_repaint();
    }
    true
}

/// 第一行：选中词 + LLM 整句补全 ghost text。
/// 选中词单独使用高亮块（仅首选未导航时）；补全部分放在高亮块之外的
/// 普通背景上、以灰色显示，绝不呈现高亮。
fn render_first_row(
    ui: &mut Ui,
    state: &AppState,
    win: &[Candidate],
    win_selected: usize,
    colors: &theme::Palette,
) {
    if win.is_empty() {
        return;
    }
    let selected_font = selected_font_size(state.font_size);
    // 仅当首选被选中（未导航到其它行）时保持高亮样式
    let is_first = win_selected == 0;

    let selected = &win[win_selected];
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        // 选中词：独立高亮块（白字）或普通块（正文色）
        render_selected_block(ui, selected, selected_font, is_first, colors);
        render_completion(ui, state, selected_font, colors);
    });
}

/// 首行的选中词块：首选被选中时使用高亮（白字），否则普通正文色。
fn render_selected_block(
    ui: &mut Ui,
    selected: &Candidate,
    selected_font: f32,
    is_first: bool,
    colors: &theme::Palette,
) {
    let (fill, text_color) = if is_first {
        (colors.primary, colors.primary_content)
    } else {
        (colors.base_100, colors.base_content)
    };
    // CJK 字体行高比字形墨迹高出数像素，块上下视觉留白会宽于左右；
    // 按墨迹相对行盒的上下空隙收缩垂直内边距，使四边留白视觉一致
    let galley = ui.painter().layout_no_wrap(
        selected.text.clone(),
        FontId::proportional(selected_font),
        text_color,
    );
    let top_gap = (galley.mesh_bounds.top() - galley.rect.top()).max(0.0);
    let bottom_gap = (galley.rect.bottom() - galley.mesh_bounds.bottom()).max(0.0);
    let margin = Margin {
        left: 8,
        right: 8,
        top: (8.0 - top_gap).max(0.0).round() as i8,
        bottom: (8.0 - bottom_gap).max(0.0).round() as i8,
    };
    EguiFrame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(&selected.text)
                        .size(selected_font)
                        .color(text_color),
                )
                .selectable(false),
            );
        });
}

/// LLM 补全：仅当与当前编码及当前选中项一致时展示，避免异步错位；
/// 始终以普通灰色显示（不在高亮块内）。
fn render_completion(ui: &mut Ui, state: &AppState, selected_font: f32, colors: &theme::Palette) {
    if state.completion_code != state.code || state.completion_index != state.selected_index {
        return;
    }
    // 补全在途（请求已投递、结果未到达）：渲染三个相位错开的呼吸点；
    // 动画持续期间按 30fps 请求重绘驱动下一帧
    if let Some(pending_at) = state.completion_pending_at
        && state.completion.is_none()
    {
        render_pending_dots(ui, pending_at, selected_font, colors);
        return;
    }
    if state.completion.is_none() {
        return;
    }
    let completion = state.completion.as_deref().unwrap_or_default();
    ui.add(
        Label::new(
            RichText::new(completion)
                .size(selected_font)
                // 比序号色（base_content_weak，0.6）更淡一档，避免补全文字被误读为候选
                .color(colors.base_content.gamma_multiply(0.45)),
        )
        .selectable(false)
        .truncate(),
    );
    ui.add(
        Label::new(
            RichText::new(&state.commit_sentence)
                .size(11.0)
                .color(colors.base_content_weak),
        )
        .selectable(false),
    );
}

/// 补全在途的呼吸点动画：渲染三个相位错开的呼吸点；
/// 动画持续期间按 30fps 请求重绘驱动下一帧
fn render_pending_dots(
    ui: &mut Ui,
    pending_at: std::time::Instant,
    selected_font: f32,
    colors: &theme::Palette,
) {
    // 相位取"请求投递至今"的流逝时间：Instant::elapsed 亚秒精度完整。
    // 勿用系统纪元秒：~1.79e9 转 f32 后精度仅 ~128s，小数部分全损，
    // 相位每 ~2 分钟才变一次，动画看似冻结（●○● 静止缺陷）
    let phase = pending_at.elapsed().as_secs_f32() % COMPLETION_PENDING_PERIOD_SECS;
    // 三个点按相位连续调节透明度与半径，平滑呼吸（●/○ 二值切换会顿挫）
    let alphas: [f32; 3] = std::array::from_fn(|i| {
        let t = ((phase + i as f32 * COMPLETION_PENDING_PERIOD_SECS / 3.0)
            % COMPLETION_PENDING_PERIOD_SECS)
            / COMPLETION_PENDING_PERIOD_SECS;
        // 半个正弦周期：0→1→0 的平滑呼吸
        (t * std::f32::consts::PI).sin()
    });
    let base = colors.base_content.gamma_multiply(0.75);
    let dot_r = selected_font * 0.14;
    let step = dot_r * 3.0;
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(step * 3.0, dot_r * 2.5),
        eframe::egui::Sense::hover(),
    );
    let cy = rect.center().y;
    for (i, a) in alphas.iter().enumerate() {
        // 透明度与半径随相位连续变化：最暗 50%、最小 80%，呼吸谷点仍清晰
        let color = Color32::from_rgba_unmultiplied(
            base.r(),
            base.g(),
            base.b(),
            (base.a() as f32 * (0.5 + 0.5 * a)) as u8,
        );
        ui.painter().circle_filled(
            Pos2::new(rect.left() + step * (i as f32 + 0.5), cy),
            dot_r * (0.8 + 0.2 * a),
            color,
        );
    }
    ui.ctx()
        .request_repaint_after(Duration::from_millis(1000 / 30));
}

/// 候选项网格：展开状态渲染可滚动的多行不规则网格，折叠状态仅渲染
/// 第一行（两者均排除首选词，第一行已单独展示）。
fn render_candidate_rows(
    ui: &mut Ui,
    state: &AppState,
    win: &[Candidate],
    win_selected: usize,
    colors: &theme::Palette,
) {
    if win.len() <= 1 {
        return;
    }
    let rows =
        layout_candidates_into_rows_excluding(win, EXPANDED_AVAILABLE_WIDTH, ITEM_SPACING, Some(0));
    if state.expanded {
        render_expanded_rows(ui, &rows, win, win_selected, state.font_size, colors);
    } else if let Some(first_row) = rows.first() {
        render_collapsed_row(ui, first_row, win, win_selected, colors, state.font_size);
    }
}

/// 一条候选项的高亮/普通配色：(文字色, 序号色, 背景色)
fn item_colors(is_selected: bool, colors: &theme::Palette) -> (Color32, Color32, Option<Color32>) {
    if is_selected {
        (
            colors.primary_content,
            colors.primary_content,
            Some(colors.primary),
        )
    } else {
        (colors.base_content, colors.base_content_weak, None)
    }
}

fn render_expanded_rows(
    ui: &mut Ui,
    rows: &[Vec<usize>],
    win: &[Candidate],
    win_selected: usize,
    font_size: u32,
    colors: &theme::Palette,
) {
    ScrollArea::vertical()
        .max_height(SCROLL_AREA_MAX_HEIGHT)
        .show(ui, |ui| {
            for row in rows {
                render_expanded_row(ui, row, win, win_selected, font_size, colors);
            }
        });
}

/// 展开状态的一行候选项（遍历渲染 + 选中项滚动跟随）。
fn render_expanded_row(
    ui: &mut Ui,
    row: &[usize],
    win: &[Candidate],
    win_selected: usize,
    font_size: u32,
    colors: &theme::Palette,
) {
    let is_selected_row = row.contains(&win_selected);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = ITEM_SPACING;
        for (col, i) in row.iter().enumerate() {
            let response = render_candidate_cell(
                ui,
                col,
                &win[*i],
                *i == win_selected,
                is_selected_row,
                font_size,
                colors,
            );
            if *i == win_selected {
                // 仅在选中项滚出可视区时做最小滚动，避免上下
                // 导航时整个表格反复居中跳动
                response.response.scroll_to_me(None);
            }
        }
    });
}

/// 渲染单个候选项单元格，返回其响应（供滚动跟随使用）。
/// 序号在高亮块之外以固定宽度渲染：块内只包文字，四边留白等宽且文字
/// 水平居中。所有行都渲染固定宽度的序号占位盒（仅选中行显示数字），
/// 选中项移动时各行布局保持不变，表格不跳动。
fn render_candidate_cell(
    ui: &mut Ui,
    col: usize,
    candidate: &Candidate,
    is_selected: bool,
    show_label: bool,
    font_size: u32,
    colors: &theme::Palette,
) -> InnerResponse<()> {
    let (tc, lc, bg) = item_colors(is_selected, colors);
    {
        let number_row_height = ui
            .ctx()
            .fonts_mut(|f| f.row_height(&FontId::proportional(item_font_size(font_size))));
        // 序号与高亮块紧邻（item_spacing 置 0），随后恢复行内间距
        let cell_spacing = ui.spacing_mut().item_spacing.x;
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.add_sized(
            [20.0, number_row_height],
            Label::new(if show_label {
                RichText::new(format!("{}.", col + 1)).size(14.0).color(lc)
            } else {
                // 非选中行：仅占位，不显示数字
                RichText::new("").size(14.0)
            })
            .selectable(false)
            .halign(Align::Center),
        );
        ui.spacing_mut().item_spacing.x = cell_spacing;
    }
    // CJK 字体行高比字形墨迹高出数像素，块上下视觉留白会宽于左右；
    // 按墨迹相对行盒的上下空隙收缩垂直内边距，使四边留白视觉一致
    let font_id = FontId::proportional(item_font_size(font_size));
    let galley = ui
        .painter()
        .layout_no_wrap(candidate.text.clone(), font_id, tc);
    let top_gap = (galley.mesh_bounds.top() - galley.rect.top()).max(0.0);
    let bottom_gap = (galley.rect.bottom() - galley.mesh_bounds.bottom()).max(0.0);
    let margin = Margin {
        left: 4,
        right: 4,
        top: (4.0 - top_gap).max(0.0).round() as i8,
        bottom: (4.0 - bottom_gap).max(0.0).round() as i8,
    };
    candidate_item_frame(ui, bg.unwrap_or(colors.base_100), margin, |ui| {
        ui.add(
            Label::new(
                RichText::new(&candidate.text)
                    .size(item_font_size(font_size))
                    .color(tc),
            )
            .selectable(false),
        );
    })
}

fn render_collapsed_row(
    ui: &mut Ui,
    row: &[usize],
    win: &[Candidate],
    win_selected: usize,
    colors: &theme::Palette,
    font_size: u32,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = ITEM_SPACING;
        for (col, i) in row.iter().enumerate() {
            render_candidate_cell(
                ui,
                col,
                &win[*i],
                *i == win_selected,
                true,
                font_size,
                colors,
            );
        }
    });
}

fn candidate_item_frame(
    ui: &mut Ui,
    fill: Color32,
    margin: Margin,
    content: impl FnOnce(&mut Ui),
) -> InnerResponse<()> {
    EguiFrame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.horizontal(|ui| content(ui));
        })
}

/// 枚举所有显示器（物理像素全幅矩形），供徽标定位夹取。
/// 注意是全幅边界而非工作区（未排除任务栏）：徽标夹取用，任务栏遮挡的
/// 概率与影响都很小。不存各显示器自身 scale：徽标坐标以全局
/// `pixels_per_point` 换算，夹取矩形须用同一全局缩放换算才一致
/// （混合 DPI 下按各屏自身 scale 换算会错位）；获取失败返回空列表。
fn collect_monitors(frame: &Frame) -> MonitorRects {
    let Some(window) = frame.winit_window() else {
        return Vec::new();
    };
    window
        .available_monitors()
        .map(|m| {
            let pos = m.position();
            let size = m.size();
            Rect::from_min_size(
                Pos2::new(pos.x as f32, pos.y as f32),
                Vec2::new(size.width as f32, size.height as f32),
            )
        })
        .collect()
}

/// 隐藏中英模式徽标（"开始输入"/焦点离开的公共语义），返回徽标此前是否
/// 可见。徽标可见说明窗口处于徽标形态，形态切换需强制重发窗口命令
/// （重置去重状态）；本就不可见时窗口已在 Hidden/候选形态，无额外动作。
fn hide_indicator(s: &mut AppState) -> bool {
    let was_visible = s.indicator.visible;
    if was_visible {
        s.indicator.visible = false;
        s.sent = WindowSent::Unknown;
    }
    was_visible
}

/// 应用 ShowCandidates：首次展示时固定位置，之后保留完整候选列表
/// 与真实选中索引（折叠渲染时按 首选词 + max_candidates 取显示窗口，
/// 避免截断导致 UI 高亮与引擎实际提交的候选不一致）。
fn apply_show_candidates(
    s: &mut AppState,
    code: String,
    candidates: Vec<Candidate>,
    selected_index: usize,
    context: InputContext,
    expanded: bool,
) {
    // 只在首次展示时固定位置，避免后续更新候选列表时闪动
    if !s.visible {
        s.caret_x = context.caret_x;
        s.caret_y = context.caret_y;
        s.caret_h = context.caret_h;
    }
    s.visible = true;
    // 导航到新目标即作废过期的在途请求：守护进程对失效请求不再回
    // Completion，残留的 pending 若与旧目标匹配，会在绕回原 code+index
    // 时复活呼吸动画并自持 30fps 重绘
    if s.completion_code != code || s.completion_index != selected_index {
        s.completion_pending_at = None;
    }
    s.code = code;
    s.candidates = candidates;
    s.selected_index = selected_index.min(s.candidates.len().saturating_sub(1));
    s.expanded = expanded;
    // 开始输入：隐藏中英模式徽标（切换时再现）
    hide_indicator(s);
}

/// 应用 ShowModeIndicator：更新光标位置与字样并显示徽标。
/// 字样随 Show 命令自带（english 字段）：Show 的重绘必然呈现命令声明的
/// 模式，不依赖先行的 SetInputMode 命令到达顺序。None = 旧版发送方
/// （TSF DLL 滚动升级窗口，不含该字段）：维持现有字样，由旧版仍会发送的
/// SetInputMode 驱动字样，Show 仅负责显隐。
fn apply_show_mode_indicator(
    s: &mut AppState,
    context: Option<InputContext>,
    invalidate_caret: bool,
    english: Option<bool>,
) {
    match context {
        Some(ctx) => {
            s.indicator.caret_x = ctx.caret_x;
            s.indicator.caret_y = ctx.caret_y;
            s.indicator.caret_h = ctx.caret_h;
            s.indicator.has_caret = true;
        }
        // 本次没取到光标位置：作废与否取决于焦点会话是否变更。
        // - 焦点已切到别的窗口（invalidate_caret=true）：旧坐标对本窗口
        //   无效，作废并屏外停放（见 mode_indicator），待新位置上报后
        //   立即就位，避免在旧窗口的位置闪现；
        // - 同一会话内重显（切换中英，invalidate_caret=false）：沿用已
        //   记录的位置。此处若一律作废，Chromium 等无系统 caret 的应用
        //   在切换中英时徽标会屏外停放且再无唤醒机会——模式切换不产生
        //   文本变化，等不到后续 TF_LC_CHANGE 上报位置
        None => {
            if invalidate_caret {
                s.indicator.has_caret = false;
            }
        }
    }
    if let Some(english) = english {
        s.indicator.english = english;
    }
    s.indicator.visible = true;
}

/// 应用一条 UI 命令到共享状态，返回是否需要重绘。
/// 命令仅在窗口可见（或刚显示/退出）时触发重绘，避免隐藏时频繁刷新。
fn apply_ui_command(s: &mut AppState, cmd: UiCommand) -> bool {
    let mut should_repaint = s.visible;
    match cmd {
        UiCommand::ShowCandidates {
            code,
            candidates,
            selected_index,
            context,
            expanded,
        } => {
            apply_show_candidates(s, code, candidates, selected_index, context, expanded);
            should_repaint = true;
        }
        UiCommand::SetCandidateWindowSettings(cw) => {
            s.font_size = cw.font_size;
            s.max_candidates = cw.max_candidates.max(1);
            // 完整列表与选中索引均保留，显示窗口在渲染时按
            // 新的 max_candidates 即时重算，无需在此截断
            should_repaint = true;
        }
        UiCommand::SetCommitSentenceKey(key) => {
            s.commit_sentence = key;
            should_repaint = true;
        }
        UiCommand::UpdatePosition { context } => {
            if s.visible {
                s.caret_x = context.caret_x;
                s.caret_y = context.caret_y;
                s.caret_h = context.caret_h;
            }
            // 徽标始终记录最新光标（不受候选窗显隐影响），聚焦后
            // 输入前即可就位；仅可见时才需要重绘
            let moved = s.indicator.caret_x != context.caret_x
                || s.indicator.caret_y != context.caret_y
                || s.indicator.caret_h != context.caret_h;
            let first = !s.indicator.has_caret;
            s.indicator.caret_x = context.caret_x;
            s.indicator.caret_y = context.caret_y;
            s.indicator.caret_h = context.caret_h;
            s.indicator.has_caret = true;
            if s.indicator.visible && (moved || first) {
                should_repaint = true;
            }
        }
        UiCommand::HideCandidates | UiCommand::CommitText(_) => {
            s.visible = false;
            // 上屏同样属于"开始输入"：隐藏中英模式徽标。
            // 重绘条件：窗口当前任一可见形态（候选：初始值 s.visible；徽标：
            // hide_indicator 返回值）。去重后的渲染循环不再自持续（旧实现
            // 显示分支每帧重发命令、每条命令自我触发重绘，恰好掩盖了这里
            // 不重绘的问题）——隐藏必须显式请求一帧，否则停放命令永远无法
            // 下发，窗口冻结在最后的候选画面
            should_repaint |= hide_indicator(s);
            clear_completion(s);
        }
        UiCommand::ShowModeIndicator {
            context,
            invalidate_caret,
            english,
        } => {
            apply_show_mode_indicator(s, context, invalidate_caret, english);
            // 强制下一帧重新下发一次窗口命令：Show 是新焦点会话的起点，
            // 此前的下发状态（可能停放在屏外）对它无效
            s.sent = WindowSent::Unknown;
            should_repaint = true;
        }
        UiCommand::HideModeIndicator { invalidate_caret } => {
            // 焦点失效时同步作废光标位置：has_caret 必须忠实表示"当前焦点
            // 的光标有效"，否则模式同步命令会在旧窗口的过期位置重显徽标。
            // 英文直输隐藏（invalidate_caret=false）保留位置，切换中英时
            // 仍可在原光标处重显。已隐藏时不再置位重绘：英文逐键下发本命令，
            // 避免无谓重绘
            if invalidate_caret {
                // 焦点已失效，同步作废光标位置。跨进程乱序的 Hide 已在
                // daemon 平台层按"聚焦连接"仲裁丢弃（见 windows_tsf/mod.rs）
                s.indicator.has_caret = false;
            }
            // 窗口从徽标形态退出：强制重发一次停放命令（见 hide_indicator）
            should_repaint |= hide_indicator(s);
        }
        UiCommand::SetInputMode(english) | UiCommand::SetInputModeTransient(english) => {
            // 仅同步徽标字样，不改显隐：重显由切换实例自身的
            // ShowModeIndicator（携带自己必然持有的焦点光标位置）驱动。
            // 跨进程模式同步不带光标信息，若在此基于可能过期的 has_caret
            // 重显，徽标会在旧窗口的过期光标位置闪现/停留
            s.indicator.english = english;
            // 徽标当前可见时字样变化必须重绘，否则旧"中/英"字样一直停留
            // 在屏幕上（窗口内容不随命令自动刷新）
            should_repaint = s.indicator.visible;
        }
        UiCommand::CompletionPending {
            code,
            selected_index,
        } => {
            // 记录在途请求目标（复用 code/index 字段供渲染比对），同时
            // 清空旧补全，避免上一条的 ghost text 与动画同帧并存
            s.completion_code = code;
            s.completion_index = selected_index;
            s.completion = None;
            s.completion_pending_at = Some(Instant::now());
            should_repaint = true;
        }
        UiCommand::Completion {
            code,
            selected_index,
            text,
        } => {
            s.completion_code = code;
            s.completion_index = selected_index;
            s.completion = text;
            s.completion_pending_at = None;
            should_repaint = true;
        }
        UiCommand::SetTheme(theme) => {
            s.theme = theme;
            should_repaint = true;
        }
        UiCommand::Exit => {
            s.should_exit = true;
            s.exiting.store(true, Ordering::SeqCst);
            should_repaint = true;
        }
        _ => {}
    }
    should_repaint
}

/// 清空补全状态：防止重打相同编码时旧 ghost text 重现（隐藏与上屏
/// 后都需清空，旧补全与已提交内容分离）。
fn clear_completion(s: &mut AppState) {
    s.completion = None;
    s.completion_code.clear();
    s.completion_pending_at = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use black_hole_shared::InputContext;

    fn ctx_at(x: i32, y: i32) -> InputContext {
        InputContext::caret(x, y, 20)
    }

    /// 常规 ShowModeIndicator：携带光标位置、作废旧光标、中文
    fn show_badge(x: i32, y: i32) -> UiCommand {
        UiCommand::ShowModeIndicator {
            context: Some(ctx_at(x, y)),
            invalidate_caret: true,
            english: Some(false),
        }
    }

    /// ShowCandidates：单项候选"你好"，光标 (100, 200)
    fn show_candidates() -> UiCommand {
        UiCommand::ShowCandidates {
            code: "nh".into(),
            candidates: vec![Candidate {
                text: "你好".into(),
                comment: None,
                score: 0,
            }],
            selected_index: 0,
            context: ctx_at(100, 200),
            expanded: false,
        }
    }

    /// 调用 sync_window_commands 的便捷包装（ppp=1、无屏幕夹取；候选形态
    /// 用固定估算尺寸），同步结果写回 `s.sent`，返回本帧下发的命令
    fn window_commands_per_pass(s: &mut AppState) -> Vec<ViewportCommand> {
        let (sent, cmds) = sync_window_commands(
            &s.indicator,
            if s.visible && !s.candidates.is_empty() {
                Some((s.caret_x, s.caret_y, s.caret_h, 520.0, 106.0))
            } else {
                None
            },
            &s.monitors,
            1.0,
            None,
            s.sent,
        );
        s.sent = sent;
        cmds
    }

    /// 本次 pass 下发的位置命令
    fn positions(cmds: &[ViewportCommand]) -> Vec<Pos2> {
        cmds.iter()
            .filter_map(|c| match c {
                ViewportCommand::OuterPosition(p) => Some(*p),
                _ => None,
            })
            .collect()
    }

    /// 本次 pass 下发的显隐命令
    fn visibilities(cmds: &[ViewportCommand]) -> Vec<bool> {
        cmds.iter()
            .filter_map(|c| match c {
                ViewportCommand::Visible(v) => Some(*v),
                _ => None,
            })
            .collect()
    }

    /// 断言徽标状态。真实显示条件是 `visible && has_caret`（渲染端任一
    /// 不满足即屏外停放）：`visible` 单独为 true 只表示"已请求显示"，
    /// 无光标位置时不会实际出现在屏幕上。
    fn assert_indicator(s: &AppState, want_displayed: bool, want_has_caret: bool, line: u32) {
        let displayed = s.indicator.visible && s.indicator.has_caret;
        assert_eq!(displayed, want_displayed, "line {line}: displayed");
        assert_eq!(
            s.indicator.has_caret, want_has_caret,
            "line {line}: has_caret"
        );
    }

    #[test]
    fn show_without_caret_then_set_input_mode_stays_offscreen() {
        // Show(None)（无光标位置，如 Chromium 聚焦）→ SetInputMode：
        // 无光标位置时徽标屏外停放，模式同步不得使其出现在屏幕上
        let mut s = AppState::default();
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: None,
                invalidate_caret: true,
                english: Some(false),
            },
        );
        apply_ui_command(&mut s, UiCommand::SetInputMode(true));
        assert_indicator(&s, false, false, line!());
    }

    #[test]
    fn show_english_field_sets_label_directly() {
        // 字样随 Show 命令自带（english 字段）：即使没有任何先行的
        // SetInputMode 命令，Show 也必须把徽标字样设为命令声明的模式
        // （不依赖跨命令到达顺序）
        let mut s = AppState::default();
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: Some(ctx_at(100, 200)),
                invalidate_caret: true,
                english: Some(true),
            },
        );
        assert!(
            s.indicator.english,
            "line {}: Show 的 english 字段必须直接设置徽标字样",
            line!()
        );
        assert_indicator(&s, true, true, line!());
        // 再次 Show 携带相反模式：字样随命令翻转
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: Some(ctx_at(100, 200)),
                invalidate_caret: false,
                english: Some(false),
            },
        );
        assert!(
            !s.indicator.english,
            "line {}: Show 的 english 字段必须直接设置徽标字样",
            line!()
        );
        assert_indicator(&s, true, true, line!());
    }

    #[test]
    fn show_without_english_keeps_existing_label() {
        // None = 旧版发送方（TSF DLL 滚动升级窗口，不含 english 字段）：
        // Show 仅负责显隐，字样维持现状（由旧版仍会发送的 SetInputMode
        // 驱动），不得回落为中文
        let mut s = AppState::default();
        apply_ui_command(&mut s, UiCommand::SetInputMode(true));
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: Some(ctx_at(100, 200)),
                invalidate_caret: true,
                english: None,
            },
        );
        assert!(
            s.indicator.english,
            "line {}: None 的 Show 不得改写字样",
            line!()
        );
        assert_indicator(&s, true, true, line!());
    }

    #[test]
    fn focus_loss_hide_invalidates_caret() {
        // Show(Some) → Hide(invalidate=true)（焦点失效）→ SetInputMode：
        // 光标已作废，模式同步（仅同步字样）不得在旧窗口位置重显
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_badge(100, 200));
        apply_ui_command(
            &mut s,
            UiCommand::HideModeIndicator {
                invalidate_caret: true,
            },
        );
        assert_indicator(&s, false, false, line!());
        apply_ui_command(&mut s, UiCommand::SetInputMode(false));
        assert_indicator(&s, false, false, line!());
    }

    #[test]
    fn english_input_hide_keeps_caret_and_setinputmode_only_updates_label() {
        // Show(Some) → Hide(invalidate=false)（英文直输隐藏）→ SetInputMode：
        // 焦点仍在输入，光标保留；SetInputMode 仅同步字样不改显隐（重显由
        // 切换实例显式 Show 驱动），显式 Show 在原光标处重显
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_badge(100, 200));
        apply_ui_command(
            &mut s,
            UiCommand::HideModeIndicator {
                invalidate_caret: false,
            },
        );
        assert_indicator(&s, false, true, line!());
        // 徽标不可见时仅同步字样，不触发重绘
        let repainted = apply_ui_command(&mut s, UiCommand::SetInputMode(true));
        assert!(
            !repainted,
            "line {}: 隐藏时 SetInputMode 不应触发重绘",
            line!()
        );
        assert_indicator(&s, false, true, line!());
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: Some(ctx_at(100, 200)),
                // 模式切换后的重显走生产路径的 false（同一焦点会话沿用已记录位置）
                invalidate_caret: false,
                english: Some(false),
            },
        );
        assert_indicator(&s, true, true, line!());
        // 徽标可见时字样变化必须触发重绘，否则 deferred viewport 停留旧字样
        let repainted = apply_ui_command(&mut s, UiCommand::SetInputMode(false));
        assert!(
            repainted,
            "line {}: 可见时 SetInputMode 必须触发重绘",
            line!()
        );
    }

    #[test]
    fn start_input_hides_badge() {
        // 打字（ShowCandidates）与上屏（CommitText）均属于"开始输入"：
        // 徽标隐藏；CommitText 不作废光标（焦点仍在输入）
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_badge(100, 200));
        apply_ui_command(&mut s, show_candidates());
        assert_indicator(&s, false, true, line!());
        apply_ui_command(&mut s, UiCommand::CommitText("你好".into()));
        assert_indicator(&s, false, true, line!());
    }

    #[test]
    fn badge_sends_viewport_commands_only_on_change() {
        // Show 后首帧必须下发（窗口不能停留在隐藏/旧状态），此后状态未变
        // 不得再发：send_viewport_cmd 每条都会自我触发重绘，逐帧重发会让
        // 窗口永不空闲
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_badge(100, 200));
        assert_eq!(s.sent, WindowSent::Unknown, "line {}", line!());

        let first = window_commands_per_pass(&mut s);
        assert!(
            matches!(s.sent, WindowSent::Badge { .. }),
            "line {}",
            line!()
        );
        assert_eq!(visibilities(&first), vec![true], "line {}", line!());
        let first_pos = positions(&first);
        assert_eq!(first_pos.len(), 1, "line {}", line!());

        // 状态未变：不得再下发任何位置/显隐命令
        let idle = window_commands_per_pass(&mut s);
        assert!(positions(&idle).is_empty(), "line {}", line!());
        assert!(visibilities(&idle).is_empty(), "line {}", line!());

        // 光标下移 → 位置变化 → 重新下发一次
        apply_ui_command(
            &mut s,
            UiCommand::UpdatePosition {
                context: ctx_at(300, 400),
            },
        );
        let moved = window_commands_per_pass(&mut s);
        let moved_pos = positions(&moved);
        assert_eq!(moved_pos.len(), 1, "line {}", line!());
        assert!(moved_pos[0].y > first_pos[0].y, "line {}", line!());
        assert_eq!(visibilities(&moved), vec![true], "line {}", line!());

        let idle = window_commands_per_pass(&mut s);
        assert!(positions(&idle).is_empty(), "line {}", line!());
    }

    #[test]
    fn badge_reshows_after_hide_even_at_same_position() {
        // 隐藏期间可能没有帧运行（下发状态未同步），再次 Show 必须重置为
        // Unknown 强制重发——即使光标位置与上次完全相同，否则窗口停留在
        // 隐藏形态
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_badge(100, 200));
        assert!(!positions(&window_commands_per_pass(&mut s)).is_empty());

        apply_ui_command(
            &mut s,
            UiCommand::HideModeIndicator {
                invalidate_caret: true,
            },
        );
        // Hide 同样重置去重状态（可能没有帧运行，停放命令由下一帧下发）；
        // 重发因此必然发生，与 Show 的重置互为冗余兜底
        assert_eq!(s.sent, WindowSent::Unknown, "line {}", line!());

        // 与上次完全相同的位置：仍必须重发
        apply_ui_command(&mut s, show_badge(100, 200));
        assert_eq!(s.sent, WindowSent::Unknown, "line {}", line!());
        let again = window_commands_per_pass(&mut s);
        assert_eq!(positions(&again).len(), 1, "line {}", line!());
        assert_eq!(visibilities(&again), vec![true], "line {}", line!());
    }

    #[test]
    fn badge_parks_offscreen_without_caret_and_only_once() {
        // 无光标位置（Chromium 等无系统 caret 的应用）：停放到屏幕外，
        // 且同样只下发一次
        let mut s = AppState::default();
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: None,
                invalidate_caret: true,
                english: Some(false),
            },
        );

        let parked = window_commands_per_pass(&mut s);
        assert_eq!(s.sent, WindowSent::Hidden, "line {}", line!());
        assert_eq!(visibilities(&parked), vec![false], "line {}", line!());
        let parked_pos = positions(&parked);
        assert_eq!(parked_pos.len(), 1, "line {}", line!());
        assert!(parked_pos[0].x < -1000.0, "line {}", line!());

        let idle = window_commands_per_pass(&mut s);
        assert!(positions(&idle).is_empty(), "line {}", line!());
        assert!(visibilities(&idle).is_empty(), "line {}", line!());
    }

    #[test]
    fn mode_switch_without_caret_keeps_last_known_position() {
        // 回归：Chromium 等无系统 caret 的应用只有 TF_LC_CHANGE → UpdatePosition
        // 这一条位置来源。此后切换中英的 Show 取不到实时位置（context=None）时，
        // 同一焦点会话内必须沿用已记录的位置；若一律作废，徽标会屏外停放且再
        // 无唤醒机会——模式切换不产生文本变化，等不到后续位置上报（历史缺陷）
        let mut s = AppState::default();
        apply_ui_command(
            &mut s,
            UiCommand::UpdatePosition {
                context: ctx_at(100, 200),
            },
        );
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: None,
                invalidate_caret: false,
                english: Some(false),
            },
        );
        assert_indicator(&s, true, true, line!());
        let cmds = window_commands_per_pass(&mut s);
        assert_eq!(visibilities(&cmds), vec![true], "line {}", line!());
        let pos = positions(&cmds);
        assert_eq!(pos.len(), 1, "line {}", line!());
        // 沿用 UpdatePosition 报来的位置（ppp=1 且无显示器缓存时不夹取）
        assert!(pos[0].x > 100.0 && pos[0].y >= 200.0, "line {}", line!());
    }

    #[test]
    fn focus_change_without_caret_parks_offscreen() {
        // 另一侧语义：焦点会话已变更（新窗口）且未取到位置时，旧窗口的坐标
        // 必须作废并屏外停放，避免在新窗口的旧位置闪现
        let mut s = AppState::default();
        apply_ui_command(
            &mut s,
            UiCommand::UpdatePosition {
                context: ctx_at(100, 200),
            },
        );
        apply_ui_command(
            &mut s,
            UiCommand::ShowModeIndicator {
                context: None,
                invalidate_caret: true,
                english: Some(false),
            },
        );
        assert_indicator(&s, false, false, line!());
        let cmds = window_commands_per_pass(&mut s);
        assert_eq!(visibilities(&cmds), vec![false], "line {}", line!());
    }

    #[test]
    fn commit_and_hide_request_repaint_while_window_visible() {
        // 去重后的渲染循环不再自持续（旧实现显示分支每帧重发命令、每条
        // 命令自我触发重绘，恰好掩盖了隐藏不重绘的问题）：窗口处于任一
        // 可见形态时，上屏/收起必须请求重绘，否则停放命令永远无法下发，
        // 窗口冻结在最后的候选画面
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_candidates());
        let repainted = apply_ui_command(&mut s, UiCommand::CommitText("你好".into()));
        assert!(repainted, "line {}: 候选可见时上屏必须触发重绘", line!());
        // 隐藏形态的停放命令由下一帧下发：sync 得到 Hidden
        let cmds = window_commands_per_pass(&mut s);
        assert_eq!(s.sent, WindowSent::Hidden, "line {}", line!());
        assert_eq!(visibilities(&cmds), vec![false], "line {}", line!());

        // 收起（Esc）同理
        apply_ui_command(&mut s, show_candidates());
        let repainted = apply_ui_command(&mut s, UiCommand::HideCandidates);
        assert!(repainted, "line {}: 候选可见时收起必须触发重绘", line!());
        let _cmds = window_commands_per_pass(&mut s);
        assert_eq!(s.sent, WindowSent::Hidden, "line {}", line!());

        // 徽标可见时上屏：同样必须重绘（窗口从徽标形态退出）
        apply_ui_command(&mut s, show_badge(100, 200));
        window_commands_per_pass(&mut s);
        let repainted = apply_ui_command(&mut s, UiCommand::CommitText("x".into()));
        assert!(repainted, "line {}: 徽标可见时上屏必须触发重绘", line!());

        // 窗口本就完全隐藏：保持旧的"不重绘"语义
        let repainted = apply_ui_command(&mut s, UiCommand::HideCandidates);
        assert!(!repainted, "line {}: 全隐藏时上屏不应触发重绘", line!());
    }

    #[test]
    fn candidates_shape_sync_and_priority_over_badge() {
        // 候选形态：下发 InnerSize + OuterPosition + Visible(true)，状态未变
        // 时不重发；上屏后回到隐藏形态（停放 + 不可见）。候选请求存在时
        // 即使徽标也可见，窗口仍呈现候选形态（优先级由调用方保证：
        // candidates 参数存在即候选优先）
        let mut s = AppState::default();
        apply_ui_command(&mut s, show_candidates());
        assert!(s.visible, "line {}", line!());

        let first = window_commands_per_pass(&mut s);
        assert!(
            matches!(s.sent, WindowSent::Candidates { .. }),
            "line {}",
            line!()
        );
        assert_eq!(visibilities(&first), vec![true], "line {}", line!());
        assert!(matches!(first[0], ViewportCommand::InnerSize(_)));
        assert_eq!(positions(&first).len(), 1, "line {}", line!());

        // 状态未变：不再下发
        let idle = window_commands_per_pass(&mut s);
        assert!(idle.is_empty(), "line {}", line!());

        // 上屏：回到隐藏形态
        apply_ui_command(&mut s, UiCommand::CommitText("你好".into()));
        let hidden = window_commands_per_pass(&mut s);
        assert_eq!(s.sent, WindowSent::Hidden, "line {}", line!());
        assert_eq!(visibilities(&hidden), vec![false], "line {}", line!());
    }
}
