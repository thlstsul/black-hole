use super::{ServiceInner, lock_service, send_ui_command_inner};
use black_hole_shared::{InputContext, UiCommand};
use std::mem;
use std::ptr::null;
use std::sync::{Arc, Mutex};
use tracing::{debug, info};
use windows::Win32::Foundation::{E_FAIL, POINT, RECT};
use windows::Win32::Graphics::Gdi::ClientToScreen;
#[cfg(target_os = "windows")]
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::TextServices::{
    ITfComposition, ITfContext, ITfContextView, ITfEditSession, ITfEditSession_Impl, ITfRange,
    TF_ANCHOR_END, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetClientRect, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
};
use windows_core::{BOOL, Result};
use windows_core::{Interface, implement};

/// 前文最大读取字符数（补全上下文足够即可，避免逐键开销）
const MAX_PRECEDING_CHARS: i32 = 32;
/// 后文最大读取字符数
const MAX_FOLLOWING_CHARS: i32 = 16;

/// 读取光标周围的文本，返回 (前文, 后文)，供整句补全提供上下文。
///
/// 基于 TSF 编辑会话内的选区 range（合成中即光标位置）：
/// - 前文：克隆光标 range，用 `ShiftStart` 把起点向前扩展后 `GetText`；
/// - 后文：克隆光标 range，用 `ShiftEnd` 把终点向后扩展后 `GetText`。
///
/// 读取失败或无可读内容时对应项为 None。第三项 = 语境建议是否可信：
/// 读到真实文本，或两个方向的位移都到达文档边界**且文本存储确认该处为空**
/// （见 [`store_confirms_empty`]）。`false` = 语境未知（无选区 / 克隆折叠
/// 失败 / 内容存在但读不出——虚拟化编辑器选区正常但 GetText 为空 / 位移
/// 失败 / 边界到位但存储无法读取空 range）：自动切换评估与手动锁定基线采样
/// 必须跳过，不得把"读不到"当"真空文档"处理，否则中立回中文规则会撤销用户
/// 的手动选择（徽标取反）。
pub(crate) fn read_surrounding_text(
    ec: u32,
    ctx: &ITfContext,
    composition: Option<&ITfComposition>,
) -> (Option<String>, Option<String>, bool) {
    // 获取光标/选区 range；GetSelection 失败时回退到合成串 range
    let caret_range = {
        let mut sel_buf = [TF_SELECTION::default()];
        let mut fetched = 0u32;
        let hr = unsafe {
            ctx.GetSelection(
                ec,
                TF_DEFAULT_SELECTION,
                &mut sel_buf,
                &mut fetched as *mut _,
            )
        };
        if hr.is_ok() && fetched > 0 {
            unsafe { mem::ManuallyDrop::take(&mut sel_buf[0].range) }
        } else {
            composition.and_then(|c| unsafe { c.GetRange() }.ok())
        }
    };
    let Some(range) = caret_range else {
        return (None, None, false);
    };

    // 折叠到起点（光标位置）；克隆/折叠失败 = 无法探测语境（未知）
    let Ok(caret) = (unsafe { range.Clone() }) else {
        return (None, None, false);
    };
    if unsafe { caret.Collapse(ec, TF_ANCHOR_START) }.is_err() {
        return (None, None, false);
    }

    // 合成串 range：合成中合成串是文档流的一部分，取上下文时必须排除"正在输入的字母"
    let comp_range = composition.and_then(|c| unsafe { c.GetRange() }.ok());

    // 光标相对合成串的位置：-1 在合成串之前 / 0 在合成串内（含两端）/ 1 在合成串之后
    let caret_side = match comp_range.as_ref() {
        Some(comp) => {
            let before_start = unsafe { caret.CompareStart(ec, comp, TF_ANCHOR_START) };
            if before_start.is_err() || before_start.unwrap_or(0) < 0 {
                -1
            } else {
                let after_end = unsafe { caret.CompareEnd(ec, comp, TF_ANCHOR_END) };
                if after_end.is_err() || after_end.unwrap_or(0) > 0 {
                    1
                } else {
                    0
                }
            }
        }
        None => -1,
    };

    // 前文：起点向前扩展 MAX_PRECEDING_CHARS 字符
    let (preceding, back_probe) = {
        let mut text = String::new();
        let mut probe = ShiftProbe::Failed;
        if let Ok(r) = unsafe { caret.Clone() } {
            let mut shifted = 0i32;
            probe = ShiftProbe::classify(
                unsafe { r.ShiftStart(ec, -MAX_PRECEDING_CHARS, &mut shifted, null()) },
                shifted,
            );
            if probe == ShiftProbe::Moved {
                // 光标落在合成串内/末尾时，前文会混入正在输入的字母，
                // 把终点收回到合成串起点，只取真实前文。
                if caret_side >= 0
                    && let Some(comp) = comp_range.as_ref()
                {
                    let _ = unsafe { r.ShiftEndToRange(ec, comp, TF_ANCHOR_START) };
                }
                text = read_range_text(ec, &r);
            }
        }
        ((!text.is_empty()).then_some(text), probe)
    };

    // 后文：终点向后扩展 MAX_FOLLOWING_CHARS 字符
    let (following, fwd_probe) = {
        let mut text = String::new();
        let mut probe = ShiftProbe::Failed;
        if let Ok(r) = unsafe { caret.Clone() } {
            let mut shifted = 0i32;
            probe = ShiftProbe::classify(
                unsafe { r.ShiftEnd(ec, MAX_FOLLOWING_CHARS, &mut shifted, null()) },
                shifted,
            );
            if probe == ShiftProbe::Moved {
                // 光标落在合成串内/起点时，后文会混入正在输入的字母，
                // 把起点移到合成串末尾，只取真实后文。
                if caret_side == 0
                    && let Some(comp) = comp_range.as_ref()
                {
                    let _ = unsafe { r.ShiftStartToRange(ec, comp, TF_ANCHOR_END) };
                }
                text = read_range_text(ec, &r);
            }
        }
        ((!text.is_empty()).then_some(text), probe)
    };

    // 语境可判性：读到真实文本，或两方向位移都证实到达文档边界**且**文本
    // 存储确认该处确实为空；其余（内容存在但读不出、探测失败、存储异常）
    // 视为语境未知，消费方据此跳过评估/基线锁定
    let both_boundary = back_probe == ShiftProbe::AtBoundary && fwd_probe == ShiftProbe::AtBoundary;
    let confirmed_empty = both_boundary && store_confirms_empty(ec, &caret);
    let known = context_known(
        preceding.is_some() || following.is_some(),
        back_probe,
        fwd_probe,
        confirmed_empty,
    );
    if !known && both_boundary {
        // 位移都到位但存储不确认（读不出）：典型虚拟化编辑器，记录下来便于
        // 现场区分"真空白文档"与"读不到"
        debug!("surrounding text: probes report boundaries but store does not confirm empty");
    }
    (preceding, following, known)
}

/// 空文档判定的存储确认：在 0 长度 range 上读取一次文本，只有返回成功且
/// 长度 0 才认为存储"能读且此处为空"。
///
/// 仅凭 `ShiftStart/ShiftEnd` 的零位移判定"真空文档"不够：部分虚拟化/有
/// 缺陷的存储对不可读区域同样返回成功 + 零位移，会把"读不到"误判为空文档，
/// 届时"中立语境回中文"规则会在英文模式下撤销用户的手动选择。
fn store_confirms_empty(ec: u32, range: &ITfRange) -> bool {
    let mut buf = [0u16; 1];
    let mut len = buf.len() as u32;
    unsafe { range.GetText(ec, 0, &mut buf, &mut len as *mut _) }.is_ok() && len == 0
}

/// 单方向位移探测结果（[`read_surrounding_text`] 用于判定语境可判性）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ShiftProbe {
    /// 位移非零：该方向存在内容（或至少存在可移动的范围）
    Moved,
    /// 位移为零：已到达文档边界，该方向证实无内容
    AtBoundary,
    /// 位移调用失败：无法探测（虚拟化文本存储常见）
    Failed,
}

impl ShiftProbe {
    /// 位移结果分类：Ok 且位移非零 = 存在内容；Ok 但位移为零 = 证实到达
    /// 文档边界；Err = 探测失败。
    fn classify(result: Result<()>, shifted: i32) -> Self {
        match result {
            Ok(_) if shifted != 0 => ShiftProbe::Moved,
            Ok(_) => ShiftProbe::AtBoundary,
            Err(_) => ShiftProbe::Failed,
        }
    }
}

/// 语境可判性判定（纯函数，便于单测）：读到真实文本，或两个方向都到达文档
/// 边界**且存储确认该处为空**时，Neutral 建议才可信；其余（内容存在但读不出、
/// 探测失败、存储无法读取空 range）一律视为语境未知——自动切换评估与手动
/// 锁定基线都不得使用，否则"读不到"会被当成"真空文档"，中立回中文规则会
/// 撤销用户的手动选择（徽标取反）。
fn context_known(read_ok: bool, back: ShiftProbe, fwd: ShiftProbe, confirmed_empty: bool) -> bool {
    read_ok || (confirmed_empty && back == ShiftProbe::AtBoundary && fwd == ShiftProbe::AtBoundary)
}

/// 读取 range 内纯文本（UTF-16 → String）
fn read_range_text(ec: u32, range: &ITfRange) -> String {
    // 预分配两倍字符数的缓冲（UTF-16 代理对占 2 个 u16，按上限分配即可）
    let cap = (MAX_PRECEDING_CHARS.max(MAX_FOLLOWING_CHARS)) as usize;
    let mut buf = vec![0u16; cap * 2];
    let mut len = 0u32;
    let hr = unsafe { range.GetText(ec, 0, &mut buf, &mut len as *mut _) };
    if hr.is_ok() && len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

/// 诊断日志用：截断过长文本（保留末尾，自动切换评估关注光标附近字符）
pub(crate) fn truncate_for_log(text: &str) -> &str {
    const MAX_LOG_CHARS: usize = 16;
    let mut start = text.len();
    for (count, (i, _)) in text.char_indices().rev().enumerate() {
        if count == MAX_LOG_CHARS {
            break;
        }
        start = i;
    }
    &text[start..]
}

/// 取文本范围在屏幕上的矩形（`ITfContextView::GetTextExt`）；
/// 失败（应用无文本视图/范围失效）或结果为占位矩形时返回 None。
///
/// 占位矩形过滤（Tauri/WebView2 徽标左下角缺陷）：Chromium 系 TSF 桥在布局
/// 未就绪时（焦点切换竞态、目标元素尚未渲染）不报失败，而是返回覆盖整个
/// 文档视图的全幅矩形。徽标/候选窗取 (left, bottom) 锚点——全幅矩形的左下角
/// 恰是"屏幕左缘+底缘"，即用户看到的"左下角"。真实光标是细条（宽度趋零、
/// 高度≈行高），不可能占满视图两维：rect 同时覆盖宿主窗口客户区宽高的
/// 90% 即判定占位。允许 10% 余量以兼容全屏编辑器（正常光标 rect 高度仅
/// 一行，宽度趋零，远达不到阈值）。
fn text_ext(ec: u32, view: &ITfContextView, range: &ITfRange) -> Option<RECT> {
    let mut rect = RECT::default();
    let mut clipped = BOOL(0);
    if unsafe { view.GetTextExt(ec, range, &mut rect, &mut clipped) }.is_err() {
        return None;
    }
    // 宿主窗口客户区尺寸：GetWnd 取不到（返回空句柄/失败）时跳过占位判定，
    // 保持旧行为
    let (client_w, client_h) = match unsafe { view.GetWnd() } {
        Ok(hwnd) if !hwnd.0.is_null() => {
            let mut rc = RECT::default();
            if unsafe { GetClientRect(hwnd, &mut rc) }.is_ok() {
                (rc.right - rc.left, rc.bottom - rc.top)
            } else {
                (0, 0)
            }
        }
        _ => (0, 0),
    };
    let rect_w = rect.right - rect.left;
    let rect_h = rect.bottom - rect.top;
    let placeholder = client_w > 0
        && client_h > 0
        && rect_w as f64 >= client_w as f64 * 0.9
        && rect_h as f64 >= client_h as f64 * 0.9;
    if placeholder {
        // 布局未就绪的占位矩形：丢弃而非使用，徽标屏外停放待真实布局
        // 上报（TF_LC_CHANGE 会随应用完成渲染再次触发）
        info!(
            rect = ?(rect.left, rect.top, rect.right, rect.bottom),
            client = ?(client_w, client_h),
            "GetTextExt returned full-view placeholder rect, discarding"
        );
        return None;
    }
    debug!(rect = ?(rect.left, rect.top, rect.right, rect.bottom), "GetTextExt");
    Some(rect)
}

/// 仅 TSF 层的光标位置（Layer 1 选区 + Layer 2 合成串范围），不落到
/// Layer-3 GetGUIThreadInfo 兜底。逐键徽标刷新与合成结束补报专用：兜底
/// 坐标来自前台窗口，跨进程场景可能过期/错误，落 `last_caret_pos` 会
/// 持续污染布局缓存（VSCode 虚拟化编辑器等 GetTextExt 不可用场景）。
pub(crate) fn get_selection_caret_position(
    ec: u32,
    ctx: &ITfContext,
    composition: Option<&ITfComposition>,
) -> Result<(i32, i32, i32)> {
    // Layer 1: TSF GetSelection + ITfContextView::GetTextExt
    let mut sel_buf = [TF_SELECTION::default()];
    let mut fetched = 0u32;
    let hr = unsafe {
        ctx.GetSelection(
            ec,
            TF_DEFAULT_SELECTION,
            &mut sel_buf,
            &mut fetched as *mut _,
        )
    };
    if hr.is_ok() && fetched > 0 {
        let range_opt = unsafe { mem::ManuallyDrop::take(&mut sel_buf[0].range) };
        if let Some(range) = range_opt
            && let Ok(view) = unsafe { ctx.GetActiveView() }
            && let Some(rect) = text_ext(ec, &view, &range)
        {
            return Ok((rect.left, rect.bottom, rect.bottom - rect.top));
        }
    }

    // Layer 2: Composition range fallback
    if let Some(comp) = composition
        && let Ok(range) = unsafe { comp.GetRange() }
        && let Ok(view) = unsafe { ctx.GetActiveView() }
    {
        if let Ok(collapsed) = unsafe { range.Clone() } {
            let _ = unsafe { collapsed.Collapse(ec, TF_ANCHOR_END) };
            if let Some(rect) = text_ext(ec, &view, &collapsed) {
                return Ok((rect.left, rect.bottom, rect.bottom - rect.top));
            }
        }
        if let Some(rect) = text_ext(ec, &view, &range) {
            return Ok((rect.right, rect.bottom, rect.bottom - rect.top));
        }
    }

    Err(E_FAIL.into())
}

/// Get the screen coordinates of the current caret position.
///
/// Uses a three-layer fallback strategy:
/// 1. `ITfContext::GetSelection` + `GetTextExt` — official TSF method, most reliable.
/// 2. `ITfComposition::GetRange` + `GetTextExt` — fallback when selection is unavailable.
/// 3. `GetGUIThreadInfo` — last resort for apps (e.g. Chromium / Electron) where
///    TSF `GetTextExt` may fail.
pub(crate) fn get_caret_position(
    ec: u32,
    ctx: &ITfContext,
    composition: Option<&ITfComposition>,
) -> Result<(i32, i32, i32)> {
    get_selection_caret_position(ec, ctx, composition)
        .or_else(|_| get_caret_position_via_gui_thread_info())
}

/// 候选窗锚点位置。
///
/// 合成期间固定取合成串**起点**坐标：候选窗应在整个合成期间保持稳定，而
/// `set_caret_to_range_end` 会把选区移到合成串末尾，且每次按键 `SetText` 与
/// `SetSelection` 之间触发的布局回调会让选区处于过渡态，若直接跟随选区，
/// 候选窗会在每次按键时移动/抖动。合成串起点不随编码增长而变化，也与应用
/// 是否跟踪选区无关。无可用合成时退回光标位置。
pub(crate) fn get_candidate_position(
    ec: u32,
    ctx: &ITfContext,
    composition: Option<&ITfComposition>,
) -> Result<(i32, i32, i32)> {
    if let Some(comp) = composition
        && let Ok(range) = unsafe { comp.GetRange() }
        && let Ok(start) = unsafe { range.Clone() }
        && let Ok(view) = unsafe { ctx.GetActiveView() }
    {
        let _ = unsafe { start.Collapse(ec, TF_ANCHOR_START) };
        if let Some(rect) = text_ext(ec, &view, &start) {
            return Ok((rect.left, rect.bottom, rect.bottom - rect.top));
        }
    }

    get_caret_position(ec, ctx, composition)
}

/// Get caret position via `GetGUIThreadInfo` Windows API.
///
/// `require_own_thread`：仅当光标窗口属于当前线程时才返回坐标。徽标 Show
/// 路径必须开启——焦点切换通知期间前台窗口可能尚未完成切换，旧窗口的光标
/// 属于旧线程，携带会把徽标闪现在旧窗口位置；候选窗锚定的 Layer-3 回退
/// 保持宽松——多线程 UI 宿主（WebView2 等）的编辑控件常在其它线程，此时
/// 坐标仍可用于候选窗定位，误拒会丢掉最后兜底
pub(crate) fn get_caret_position_via_gui_thread_info_impl(
    require_own_thread: bool,
) -> Result<(i32, i32, i32)> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return Err(E_FAIL.into());
        }

        let mut gui_thread_info = GUITHREADINFO {
            cbSize: mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };

        let fore_thread_id = GetWindowThreadProcessId(hwnd, None);
        if GetGUIThreadInfo(fore_thread_id, &mut gui_thread_info).is_err() {
            return Err(E_FAIL.into());
        }

        if gui_thread_info.hwndCaret.0.is_null() {
            return Err(E_FAIL.into());
        }

        if require_own_thread
            && GetWindowThreadProcessId(gui_thread_info.hwndCaret, None) != GetCurrentThreadId()
        {
            return Err(E_FAIL.into());
        }

        let mut point = POINT {
            x: gui_thread_info.rcCaret.right,
            y: gui_thread_info.rcCaret.bottom,
        };
        let _ = ClientToScreen(gui_thread_info.hwndCaret, &mut point);

        let height = gui_thread_info.rcCaret.bottom - gui_thread_info.rcCaret.top;
        Ok((point.x, point.y, height.max(16)))
    }
}

/// 宽松版：候选窗锚定的最后兜底（Layer 3），不校验光标窗口线程归属
pub(crate) fn get_caret_position_via_gui_thread_info() -> Result<(i32, i32, i32)> {
    get_caret_position_via_gui_thread_info_impl(false)
}

/// 严格版：徽标 Show 专用——要求光标窗口属于当前线程，防止焦点切换
/// 竞态期间携带旧窗口/旧线程的光标坐标
pub(crate) fn get_own_thread_caret_position() -> Result<(i32, i32, i32)> {
    get_caret_position_via_gui_thread_info_impl(true)
}

// ---------------------------------------------------------------------------
// Edit session used by ITfTextLayoutSink to query updated caret position
// ---------------------------------------------------------------------------

#[implement(ITfEditSession)]
pub(crate) struct LayoutChangeEditSession {
    pub(crate) inner_arc: Arc<Mutex<ServiceInner>>,
    /// 会话携带的源 context：会话排队/执行期间锁内 context 可能已被
    /// OnSetFocus 等路径覆写，必须用发起时的 context 查询布局
    pub(crate) context: ITfContext,
}

impl ITfEditSession_Impl for LayoutChangeEditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        // 使用会话携带的源 context（发起时的聚焦 context）：会话排队/执行
        // 期间锁内 context 可能已被 OnSetFocus 等路径覆写
        let ctx = self.context.clone();
        let comp = {
            let inner = lock_service(&self.inner_arc);
            // 会话排队/执行期间焦点可能已切换（异步会话从 OnSetFocus 发起，
            // 排队窗口更长）：context 不再等于会话携带的 context（含 None：
            // OnPopContext 清空且不 bump context_version，版本号检查拦不住）
            // 说明本次坐标属于旧窗口/已失焦文档，直接丢弃，不向 UI 发送
            // 过期坐标
            match &inner.context {
                Some(c) if c.as_raw() == ctx.as_raw() => (),
                _ => return Ok(()),
            }
            inner.composition.as_ref().cloned()
        };

        if let Ok((caret_x, caret_y, caret_h)) = get_candidate_position(ec, &ctx, comp.as_ref()) {
            let mut inner = lock_service(&self.inner_arc);
            // 查询期间焦点可能已切换（同入口守卫）：写回前复查，不一致则丢弃
            match &inner.context {
                Some(c) if c.as_raw() == ctx.as_raw() => (),
                _ => return Ok(()),
            }
            inner.last_caret_pos = Some((caret_x, caret_y, caret_h));
            drop(inner);

            let context = InputContext::caret(caret_x, caret_y, caret_h);
            let cmd = UiCommand::UpdatePosition { context };
            send_ui_command_inner(&self.inner_arc, cmd);
        }
        Ok(())
    }
}

/// 合成结束后的光标补报：上屏/取消后选区已落到提交文本末尾（或原位），
/// 重新查询并上报，使徽标跟随到提交后的光标位置。此前各收尾路径只把
/// `last_caret_pos` 清成 None，UI 在切换中英的 Show 取不到实时位置时
/// 只能沿用合成起点的旧坐标——徽标停留在了输入前的位置。
///
/// 查询失败（应用无文本视图/占位矩形等）时静默跳过：维持清空语义，
/// 待后续 TF_LC_CHANGE 或按键路径上报。须在持有 `ec` 的编辑会话内调用。
pub(crate) fn report_caret_after_composition_end(
    ec: u32,
    ctx: &ITfContext,
    inner_arc: &Arc<Mutex<ServiceInner>>,
) {
    // 焦点一致性守卫（同 LayoutChangeEditSession）：收尾 COM 调用期间
    // 焦点可能已切换，inner.context 被覆写/清空后，本次查询得到的旧窗口
    // 坐标不应写入缓存或推给 UI
    {
        let inner = lock_service(inner_arc);
        match &inner.context {
            Some(c) if c.as_raw() == ctx.as_raw() => (),
            _ => return,
        }
    }
    // 仅信 TSF 层坐标：GetGUIThreadInfo 兜底基于前台窗口，落缓存会污染
    if let Ok((caret_x, caret_y, caret_h)) = get_selection_caret_position(ec, ctx, None) {
        let mut inner = lock_service(inner_arc);
        // 写回前复查（收窄上面的 TOCTOU 窗口）：查询期间焦点可能已切换，
        // 旧窗口/失焦文档坐标不得写入缓存或推给 UI
        match &inner.context {
            Some(c) if c.as_raw() == ctx.as_raw() => (),
            _ => return,
        }
        inner.last_caret_pos = Some((caret_x, caret_y, caret_h));
        drop(inner);
        let context = InputContext::caret(caret_x, caret_y, caret_h);
        send_ui_command_inner(inner_arc, UiCommand::UpdatePosition { context });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_known_requires_text_or_confirmed_empty_document() {
        // 读到真实文本：无论探测结果如何都可信（建议由真实文本计算）
        assert!(context_known(
            true,
            ShiftProbe::Failed,
            ShiftProbe::Failed,
            false
        ));
        assert!(context_known(
            true,
            ShiftProbe::Moved,
            ShiftProbe::Moved,
            false
        ));
        // 两方向都到达边界且存储确认该处为空：真空文档，Neutral 可信
        assert!(context_known(
            false,
            ShiftProbe::AtBoundary,
            ShiftProbe::AtBoundary,
            true
        ));
        // 两方向都到达边界但存储不确认（读不出）：不可知——仅凭零位移会把
        // "读不到"误判为空文档，英文模式下手动选择会被"中立回中文"撤销
        assert!(!context_known(
            false,
            ShiftProbe::AtBoundary,
            ShiftProbe::AtBoundary,
            false
        ));
        // 单方向边界、另一方向失败：对侧内容可能存在但读不出，不可知
        assert!(!context_known(
            false,
            ShiftProbe::AtBoundary,
            ShiftProbe::Failed,
            true
        ));
        assert!(!context_known(
            false,
            ShiftProbe::Failed,
            ShiftProbe::AtBoundary,
            true
        ));
        // 两方向都探测失败 / 有位移但读不出文本（虚拟化编辑器）：不可知
        assert!(!context_known(
            false,
            ShiftProbe::Failed,
            ShiftProbe::Failed,
            true
        ));
        assert!(!context_known(
            false,
            ShiftProbe::Moved,
            ShiftProbe::AtBoundary,
            true
        ));
    }
}
