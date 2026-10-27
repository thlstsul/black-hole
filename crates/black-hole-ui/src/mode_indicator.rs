// ---------------------------------------------------------------------------
// 中英模式徽标：候选窗单窗口内的"中"/"英"形态
// ---------------------------------------------------------------------------

//! 徽标不再是独立窗口：它与候选列表共用同一个 eframe 原生窗口，"徽标"只是
//! 窗口的又一种呈现形态（三态：候选列表 / 徽标 / 隐藏，互斥，候选优先）。
//! 本模块保留徽标专属的状态、几何与内容绘制：
//! - [`IndicatorState`]：字样（中/英）、显隐请求、光标位置；
//! - [`WindowSent`]：窗口级视口命令去重状态（三形态统一去重）；
//! - [`sync_window_commands`]：目标形态计算 + 去重下发；
//! - [`render_badge_content`]：徽标形态的窗口内容绘制。
//!
//! 历史：徽标曾是独立 deferred viewport，但 egui 规定其每个 pass 都必须
//! 重新注册，漏注册即被 eframe 销毁原生窗口并释放 wgpu surface——徽标每次
//! 显隐都是一轮完整的建窗/建 surface，高频显隐下是 DWM 幽灵窗口（透明绑定
//! 脱钩，见 lib.rs `dwm_heal`）的诱因。并入主窗后窗口与 surface 终生只建
//! 一次，显隐降级为廉价的 SetWindowPos/ShowWindow 级命令。
//!
//! 显隐由焦点与输入事件驱动（命令语义，见 apply_ui_command）：
//! - 聚焦输入框（ShowModeIndicator，携带光标位置）→ 显示，输入前即可见；
//! - 开始输入（ShowCandidates/CommitText）→ 隐藏；
//! - 切换中英（SetInputMode*）→ 仅同步字样；重显由切换实例的
//!   ShowModeIndicator（携带自己的焦点光标）驱动；
//! - 焦点离开（HideModeIndicator / TIP 停用）→ 隐藏。
//!
//! 无已知光标位置（聚焦即显示、光标事件未到）时窗口屏外停放：
//! Edge 等 Chromium 系应用无系统 caret，居中显示会误导用户。

use super::*;

/// 徽标尺寸（逻辑像素）：单字 + 内边距
pub(crate) const BADGE_WIDTH: f32 = 34.0;
pub(crate) const BADGE_HEIGHT: f32 = 28.0;
/// 徽标与光标的间距
const GAP: f32 = 4.0;

/// 窗口的呈现形态（互斥；候选与徽标同时请求时候选优先）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum WindowMode {
    /// 全隐藏：屏外停放 + 不可见
    #[default]
    Hidden,
    /// 候选列表
    Candidates,
    /// 中英模式徽标
    Badge,
}

/// 窗口级视口命令的去重状态。
///
/// `send_viewport_cmd` 对每条命令都会无条件请求重绘（egui 0.36
/// `send_viewport_cmd_to` 首行即 `request_repaint_of`），每帧重发同样命令
/// 会让窗口永不空闲、白耗 CPU/GPU/电量。因此在窗口这一级统一去重：仅当
/// 下发的目标状态（位置/尺寸/显隐）与上次不同才发命令；内容渲染与命令
/// 无关、每帧照常。显示器拓扑变化会改变夹取结果，从而自动触发重发。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) enum WindowSent {
    /// 尚未下发（Show* 命令会重置为它）：强制下一帧下发一次，保证窗口
    /// 不会停留在隐藏/旧位置状态
    #[default]
    Unknown,
    /// 已下发"屏外停放 + 不可见"
    Hidden,
    /// 已下发候选形态（逻辑坐标位置 + 窗口尺寸 + 可见）
    Candidates { x: f32, y: f32, w: f32, h: f32 },
    /// 已下发徽标形态（逻辑坐标位置 + 徽标尺寸 + 可见）
    Badge { x: f32, y: f32 },
}

impl WindowMode {
    /// 从去重状态反推形态（Unknown 视为 Hidden：尚无任何可见呈现）
    pub(crate) fn of_sent(sent: &WindowSent) -> Self {
        match sent {
            WindowSent::Candidates { .. } => WindowMode::Candidates,
            WindowSent::Badge { .. } => WindowMode::Badge,
            WindowSent::Hidden | WindowSent::Unknown => WindowMode::Hidden,
        }
    }
}

/// 徽标运行时状态（由候选窗的命令线程随 `apply_ui_command` 更新）
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IndicatorState {
    pub english: bool,
    pub visible: bool,
    /// 是否已收到光标位置：未收到时窗口屏外停放（Edge 等 Chromium
    /// 系应用无系统 caret，居中显示会误导）
    pub has_caret: bool,
    pub caret_x: i32,
    pub caret_y: i32,
    pub caret_h: i32,
}

/// 显示器矩形（物理像素全幅边界），用于把徽标/候选窗夹回光标所在显示器。
/// 由候选窗线程从 winit 枚举并缓存；夹取时统一用全局 `pixels_per_point`
/// 换算为逻辑坐标（与光标坐标同一空间，混合 DPI 下才一致）。
pub(crate) type MonitorRects = Vec<Rect>;

/// 隐藏态的停放位置（屏幕外）：eframe 在首帧渲染后会无条件
/// `set_visible(true)`（见 `epi_integration::post_rendering`），仅
/// Visible(false) 有一帧可见窗口期，挪出屏幕后即使被短暂强制显示也不可见。
const OFFSCREEN_POS: Pos2 = Pos2::new(-32000.0, -32000.0);

/// 计算徽标应处的逻辑坐标：光标右侧邻接，越界时夹回光标所在显示器。
fn badge_position(indicator: &IndicatorState, ppp: f32, monitors: &MonitorRects) -> (f32, f32) {
    // OuterPosition 自动乘以 pixels_per_point，需把物理像素坐标转为逻辑坐标
    let caret_x = indicator.caret_x as f32 / ppp;
    let caret_y = indicator.caret_y as f32 / ppp;
    // 显示在光标右侧、紧贴光标（仅一个小间距），与光标行顶对齐；
    // 越界时夹回光标所在显示器工作区
    let mut pos_x = caret_x + GAP;
    let mut pos_y = caret_y;
    // 夹取矩形统一除以全局 pixels_per_point 换算为逻辑坐标，与光标坐标
    // 同一空间——混合 DPI 下按各屏自身 scale 换算会错位
    let screen = monitors
        .iter()
        .find(|rect| {
            rect.contains(Pos2::new(
                indicator.caret_x as f32,
                indicator.caret_y as f32,
            ))
        })
        .map(|rect| {
            Rect::from_min_size(
                Pos2::new(rect.min.x / ppp, rect.min.y / ppp),
                Vec2::new(rect.width() / ppp, rect.height() / ppp),
            )
        })
        .or_else(|| {
            // 光标不在任何缓存显示器内（显示器缓存未及时刷新：热插拔/
            // 分辨率变更）：退化为对全部显示器并集夹取，避免窗口被放到
            // 屏幕外不可见。枚举失败（空表）时返回 None，跳过夹取保持
            // 光标邻接定位——盲翻左侧的负向回退依赖屏幕宽度信息
            (!monitors.is_empty()).then(|| {
                let (min_x, min_y, max_x, max_y) = monitors.iter().fold(
                    (f32::MAX, f32::MAX, f32::MIN, f32::MIN),
                    |(a, b, c, d), r| {
                        (
                            a.min(r.min.x),
                            b.min(r.min.y),
                            c.max(r.max.x),
                            d.max(r.max.y),
                        )
                    },
                );
                Rect::from_min_max(
                    Pos2::new(min_x / ppp, min_y / ppp),
                    Pos2::new(max_x / ppp, max_y / ppp),
                )
            })
        });
    if let Some(screen) = screen {
        if pos_x + BADGE_WIDTH > screen.max.x {
            pos_x = caret_x - BADGE_WIDTH - GAP;
        }
        pos_x = pos_x.max(screen.min.x);
        if pos_y + BADGE_HEIGHT > screen.max.y {
            pos_y = screen.max.y - BADGE_HEIGHT;
        }
        pos_y = pos_y.max(screen.min.y);
    }
    (pos_x, pos_y)
}

/// 防止窗口越界：y 方向优先下方，放不下则放上方，仍放不下时选空间
/// 更大的一侧；x 方向夹回工作区内。
#[allow(clippy::too_many_arguments)]
pub(crate) fn clamp_window_position(
    screen: Option<Rect>,
    caret_x: f32,
    caret_y: f32,
    caret_h: f32,
    logical_w: f32,
    logical_h: f32,
    gap: f32,
) -> (f32, f32) {
    // 默认显示在光标下方
    let mut pos_y = caret_y + gap;
    let Some(screen) = screen else {
        return (caret_x, pos_y);
    };

    if pos_y + logical_h > screen.max.y {
        pos_y = caret_y - caret_h - logical_h - gap;
        if pos_y < screen.min.y {
            // 上下都放不下，选择空间更大的一侧
            let space_below = screen.max.y - caret_y;
            let space_above = caret_y - caret_h - screen.min.y;
            pos_y = if space_below >= space_above {
                screen.max.y - logical_h
            } else {
                screen.min.y
            };
        }
    }

    let mut pos_x = caret_x;
    if pos_x + logical_w > screen.max.x {
        pos_x = screen.max.x - logical_w;
    }
    pos_x = pos_x.max(screen.min.x);
    (pos_x, pos_y)
}

/// 计算窗口目标形态并生成必要的视口命令（仅状态变化时非空）。
/// 返回 (更新后的去重状态, 本帧应下发的命令列表)。
///
/// 形态优先级：候选 > 徽标 > 隐藏。
/// - `candidates`：`Some((caret_x, caret_y, caret_h, w, h))` 表示候选形态
///   （物理像素光标 + `estimate_window_size` 的逻辑窗口尺寸）；None 表示
///   不走候选形态（由徽标/隐藏接管）
/// - `ppp`：全局 `pixels_per_point`（OuterPosition/物理坐标换算共用）
/// - `screen`：光标所在显示器工作区（逻辑坐标），None 跳过夹取
///
/// 纯函数（不触碰 egui Context），调用方拿到命令后逐条 `send_viewport_cmd`，
/// 便于单元测试直接断言下发内容。
pub(crate) fn sync_window_commands(
    indicator: &IndicatorState,
    candidates: Option<(i32, i32, i32, f32, f32)>,
    monitors: &MonitorRects,
    ppp: f32,
    screen: Option<Rect>,
    sent: WindowSent,
) -> (WindowSent, Vec<ViewportCommand>) {
    let desired = if let Some((cx, cy, ch, w, h)) = candidates {
        let caret_x = cx as f32 / ppp;
        let caret_y = cy as f32 / ppp;
        // 部分应用（如 Chromium）的 collapsed range 高度可能不准确，
        // 因此至少按一行文本高度预留净空
        let caret_h = (ch as f32 / ppp).max(16.0);
        let (x, y) = clamp_window_position(screen, caret_x, caret_y, caret_h, w, h, 6.0);
        WindowSent::Candidates { x, y, w, h }
    } else if indicator.visible && indicator.has_caret {
        let (x, y) = badge_position(indicator, ppp, monitors);
        WindowSent::Badge { x, y }
    } else {
        WindowSent::Hidden
    };

    if desired == sent {
        return (sent, Vec::new());
    }

    let mut cmds = Vec::with_capacity(3);
    // 可见形态共用 InnerSize + OuterPosition + Visible(true)，仅尺寸不同
    let visible_at = |w: f32, h: f32, x: f32, y: f32, cmds: &mut Vec<ViewportCommand>| {
        cmds.push(ViewportCommand::InnerSize(Vec2::new(w, h)));
        cmds.push(ViewportCommand::OuterPosition(Pos2::new(x, y)));
        cmds.push(ViewportCommand::Visible(true));
    };
    match desired {
        WindowSent::Unknown => unreachable!("desired 永远不会是 Unknown"),
        WindowSent::Hidden => {
            cmds.push(ViewportCommand::OuterPosition(OFFSCREEN_POS));
            cmds.push(ViewportCommand::Visible(false));
        }
        WindowSent::Candidates { x, y, w, h } => visible_at(w, h, x, y, &mut cmds),
        WindowSent::Badge { x, y } => visible_at(BADGE_WIDTH, BADGE_HEIGHT, x, y, &mut cmds),
    }
    (desired, cmds)
}

/// 绘制徽标形态的窗口内容："中"/"英"圆角小方块（34×28）。
/// 由候选窗主 pass 在徽标形态下调用；窗口尺寸/位置命令由
/// [`sync_window_commands`] 负责，这里只画内容。
pub(crate) fn render_badge_content(indicator: &IndicatorState, theme: Theme, ui: &mut Ui) {
    let colors = theme::palette(theme);
    // 英文模式降低存在感（灰底），中文模式用主题色，一眼可辨
    let (fill, text) = if indicator.english {
        (colors.base_300, colors.base_content)
    } else {
        (colors.primary, colors.primary_content)
    };

    EguiFrame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.set_min_size(Vec2::new(BADGE_WIDTH - 4.0, BADGE_HEIGHT - 4.0));
            ui.with_layout(Layout::top_down(Align::Center), |ui| {
                ui.add(
                    Label::new(
                        RichText::new(if indicator.english { "英" } else { "中" })
                            .size(16.0)
                            .color(text),
                    )
                    .selectable(false),
                );
            });
        });
}
