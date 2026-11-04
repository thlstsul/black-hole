//! TSF 按键路径：把 OnTestKeyDown/OnKeyDown 的虚拟键转成 `KeyEvent`，采样语境后经 IPC 送入 daemon 引擎并应用结果。
//!
//! 平台约束：主体在 `ITfEditSession::DoEditSession` 内、宿主 UI 线程上执行，任何等待（sleep
//! 重试、跨线程 COM 调用）都会卡住宿主；TSF 读取一律锁外完成且只重试一次，OnTestKeyDown
//! 已承诺消费的按键必须继续消费——放行会让应用重投按键、原始字符泄漏。

use super::auto_switch::apply_auto_mode_toggle;
use super::caret::{
    get_caret_position_via_gui_thread_info, get_selection_caret_position, read_surrounding_text,
    truncate_for_log,
};
use super::commit::apply_result;
use super::{
    ServiceInner, lock_service, no_active_composition, safe_com, send_ui_command_inner,
    try_reconnect_ipc,
};
use crate::ipc::{IpcRequest, IpcResponse, read_response, send_request_buf};
use black_hole_shared::{
    InputContext, KeyEvent, KeyState, Modifiers, UiCommand, suggest_input_mode,
};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use tracing::{debug, error, warn};
use windows::Win32::Foundation::{E_UNEXPECTED, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RETURN,
    VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::TextServices::{
    ITfComposition, ITfContext, ITfEditSession, ITfEditSession_Impl,
};
use windows_core::{BOOL, Error, Interface, Result, implement};

/// 语境变更判定：读取窗口（不持锁执行 TSF 读取）前后 context_version 不等即
/// 视为读取期间发生了合成/焦点等语境变更，本次读取的快照已过期。
/// 供 handle_key_event_internal（置 key_dropped 放行按键）与 auto_switch.rs
/// 的评估会话（跳过评估）共用；纯函数便于单测固定该判定。
pub(crate) fn context_changed(entry: u64, current: u64) -> bool {
    entry != current
}

/// 读取窗口内语境变更后的重试判定：版本变化且尚未重试 → 重试一次（以新快照
/// 重新读取）；版本一致或已重试过 → 不再重试，接受当前快照继续处理（放行
/// BOOL(0) 会与 OnTestKeyDown 的消费承诺矛盾——应用会重新投递按键导致原始
/// 字符泄漏/丢键，宁接受窄竞态窗口内的近似快照继续消费）。
pub(crate) fn should_retry_read(entry: u64, current: u64, retried: bool) -> bool {
    !retried && context_changed(entry, current)
}

// windows crate 未导出的 Win32 函数：ToUnicode/GetKeyboardState 用于把虚拟
// 键按当前键盘状态解成字符，缺了它们只能处理数字/字母键。
unsafe extern "system" {
    fn MapVirtualKeyW(uCode: u32, uMapType: u32) -> u32;
    fn GetKeyboardState(lpKeyState: *mut u8) -> BOOL;
    fn ToUnicode(
        wVirtKey: u32,
        wScanCode: u32,
        lpKeyState: *const u8,
        pwszBuff: *mut u16,
        cchBuff: i32,
        wFlags: u32,
    ) -> i32;
}

/// 把 Win32 虚拟键码转换成内部 `KeyEvent`（键名、修饰键、按下/松开）。
///
/// 先用 ToUnicode 按当前键盘状态解出字符（布局相关键如标点只能这样得到），
/// 解不出时对数字/字母按 VK 码直接回退——拉丁布局下二者等价，可覆盖输入法
/// 未加载字符表的情形；其余不可打印键返回 None，交由应用自行处理。
pub(crate) fn virtual_key_to_key_event(
    vk: VIRTUAL_KEY,
    _wparam: WPARAM,
    _lparam: LPARAM,
    state: KeyState,
) -> Option<KeyEvent> {
    let vk_val = vk.0 as u32;

    let scan_code = unsafe { MapVirtualKeyW(vk_val, 0) };
    let mut kbd_state = [0u8; 256];
    let mut wch = [0u16; 8];
    let key_char = if unsafe { GetKeyboardState(kbd_state.as_mut_ptr()) }.as_bool() {
        let len = unsafe {
            ToUnicode(
                vk_val,
                scan_code,
                kbd_state.as_ptr(),
                wch.as_mut_ptr(),
                wch.len() as i32,
                0,
            )
        };
        if len > 0 {
            let slice = &wch[..len as usize];
            char::decode_utf16(slice.iter().copied())
                .filter_map(|r| r.ok())
                .next()
        } else {
            None
        }
    } else {
        None
    };

    let key = match vk {
        VK_BACK => "Backspace".to_string(),
        VK_ESCAPE => "Escape".to_string(),
        VK_RETURN => "Enter".to_string(),
        VK_SPACE => "Space".to_string(),
        VK_TAB => "Tab".to_string(),
        VK_LEFT => "ArrowLeft".to_string(),
        VK_RIGHT => "ArrowRight".to_string(),
        VK_UP => "ArrowUp".to_string(),
        VK_DOWN => "ArrowDown".to_string(),
        _ => {
            if let Some(ch) = key_char {
                if !ch.is_ascii_alphanumeric() && !ch.is_ascii_punctuation() {
                    return None;
                }
                ch.to_string()
            } else if (0x30..=0x39).contains(&vk_val) {
                ((vk_val as u8 - 0x30 + b'0') as char).to_string()
            } else if (0x41..=0x5A).contains(&vk_val) {
                ((vk_val as u8 - 0x41 + b'a') as char).to_string()
            } else {
                return None;
            }
        }
    };

    let shift = unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } < 0;
    let ctrl = unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0;
    let alt = unsafe { GetAsyncKeyState(0x12i32) } < 0;
    let capslock = (kbd_state[0x14] & 0x01) != 0;

    Some(KeyEvent {
        key,
        modifiers: Modifiers {
            shift,
            ctrl,
            alt,
            meta: false,
            capslock,
        },
        state,
    })
}

// ------------------------------------------------------------------
// 按键处理编辑会话
// ------------------------------------------------------------------

#[implement(ITfEditSession)]
pub(crate) struct KeyHandlerEditSession {
    pub(crate) service: Arc<Mutex<ServiceInner>>,
    pub(crate) key_event: KeyEvent,
    /// 中文→英文自动切换标志：会话内发生切换时置位，OnKeyDown 据此放行
    /// 本次按键给应用（英文模式不消费按键，与 Linux 侧语义一致）。
    pub(crate) auto_switched: Arc<AtomicBool>,
}

impl ITfEditSession_Impl for KeyHandlerEditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        let service = self.service.clone();
        let key_event = self.key_event.clone();
        let auto_switched = self.auto_switched.clone();

        safe_com(|| {
            match handle_key_event_with_reconnect(&service, ec, key_event, &auto_switched) {
                Ok(()) => Ok(()),
                Err(e) => {
                    error!("DoEditSession: failed with error: {:?}", e);
                    Err(e)
                }
            }
        })
    }
}

/// 处理按键事件；IPC 失败时清连接并限频重连，重连成功才重试一次。
///
/// 注意：此函数在宿主程序 UI 线程（TSF DoEditSession）上执行，
/// daemon 不可用时不允许 sleep 重试，否则会卡住宿主程序。
/// 重连由 [`try_reconnect_ipc`] 限频，每次失败最多只额外尝试一次，
/// 其余情况直接返回错误，交由下一次按键再试。
pub(crate) fn handle_key_event_with_reconnect(
    service: &Arc<Mutex<ServiceInner>>,
    ec: u32,
    key_event: KeyEvent,
    auto_switched: &AtomicBool,
) -> Result<()> {
    let result = handle_key_event_internal(service, ec, &key_event, auto_switched);
    if result.is_ok() {
        return result;
    }

    warn!("IPC operation failed, clearing connection");

    {
        let mut inner = lock_service(service);
        inner.ipc_conn = None;
    }

    if !try_reconnect_ipc(service) {
        return result;
    }

    handle_key_event_internal(service, ec, &key_event, auto_switched)
}

/// 徽标跟随光标的成对收尾：缓存写入与 UpdatePosition 发送在同一处完成。
/// 各退出路径（自动切换提前返回、IPC 失败、正常上屏）锁释放后统一调用，
/// 避免判重时已写缓存、通知却被提前返回丢弃的破窗（去重按坐标比对，
/// 丢失的位移通知不会在后续按键中自动补发）。须在释放 inner 锁后调用。
fn flush_caret_update(
    service: &Arc<Mutex<ServiceInner>>,
    caret_update: &mut Option<InputContext>,
    fresh_pos: Option<(i32, i32, i32)>,
) {
    if let Some(context) = caret_update.take() {
        if let Some(pos) = fresh_pos {
            lock_service(service).last_caret_pos = Some(pos);
        }
        send_ui_command_inner(service, UiCommand::UpdatePosition { context });
    }
}

/// 按键处理第一步：持锁快照 ServiceInner 的语境相关字段（作为不持锁 TSF
/// 读取前的基线，entry_version 与 context_version 配对供重试判定）。
struct KeyEventSnapshot {
    ctx: ITfContext,
    composition: Option<ITfComposition>,
    last_caret_pos: Option<(i32, i32, i32)>,
    entry_version: u64,
}

fn snapshot_service(service: &Arc<Mutex<ServiceInner>>) -> Result<KeyEventSnapshot> {
    let inner = lock_service(service);
    let ctx = inner.context.clone().ok_or(E_UNEXPECTED)?;
    Ok(KeyEventSnapshot {
        composition: inner.composition.clone(),
        last_caret_pos: inner.last_caret_pos,
        entry_version: inner.context_version,
        ctx,
    })
}

/// 按键处理第二步：锁外 TSF 采样（GetSelection/GetText 可能触发回调重入，
/// 不持锁执行，避免阻塞键盘钩子/语言栏/daemon IPC 等同样竞争 ServiceInner
/// 的路径）。
///
/// 徽标跟随光标：无合成（徽标可见态）时每键刷新一次光标位置。候选窗位置由
/// 合成路径每键上报（commit.rs），徽标此前仅靠 TF_LC_CHANGE（布局变化）与
/// 聚焦补报两个来源——方向键移动光标不产生布局变化，徽标会停在原位。此处
/// 与候选窗对齐为每键刷新。周围文本（整句补全上下文与自动切换评估共用）：
/// 语境未知（无文本存储 / 虚拟化编辑器读不出内容）时前/后文为 None，评估方
/// 按无文本跳过（宁缺毋滥）。
struct TsfSample {
    no_composition: bool,
    fresh_pos: Option<(i32, i32, i32)>,
    /// 前/后文任一非空即视为有上下文（供 SetContext 与自动切换评估共用）
    surrounding: Option<(Option<String>, Option<String>)>,
    context_known: bool,
}

fn sample_tsf(ec: u32, ctx: &ITfContext, composition: &Option<ITfComposition>) -> TsfSample {
    let no_composition = no_active_composition(composition);
    let fresh_pos = if no_composition {
        get_selection_caret_position(ec, ctx, composition.as_ref()).ok()
    } else {
        None
    };
    let (preceding_text, following_text, context_known) =
        read_surrounding_text(ec, ctx, composition.as_ref());
    let surrounding = if preceding_text.is_some() || following_text.is_some() {
        Some((preceding_text, following_text))
    } else {
        None
    };
    TsfSample {
        no_composition,
        fresh_pos,
        surrounding,
        context_known,
    }
}

impl TsfSample {
    /// 合并随 KeyEvent 发送的上下文（供整句补全），省去独立 SetContext 的
    /// 额外一轮写+解析，按键路径单请求单响应。
    /// 语境可信（`context_known`）时始终返回 Some：前后文读到什么带什么，
    /// **全删后为空也发送一条前后文为 None 的 context**，覆盖 daemon/引擎侧
    /// 保留的删除前文本（引号配对、整句补全都读它，不覆盖即残留）。
    /// 语境未知（虚拟化编辑器读不出）返回 None，整句补全按无上下文处理——
    /// 与自动切换一致"宁缺毋滥"，不走 UIA 屏幕阅读文本通道（污染不可靠）。
    /// 坐标取值优先级：本次锁外采样的 TSF 坐标（与徽标收到的一致）→ 布局
    /// 缓存 last_caret_pos（ITfContextView::GetTextExt，可靠）→ 实时
    /// GetGUIThreadInfo 查询（基于 GetForegroundWindow，跨进程场景可能过期/
    /// 错误，故仅兜底）；坐标完全取不到时置零——引擎只用前后文，坐标不参与
    /// 语境判定，为覆盖残留文本不可因缺坐标而放弃发送。
    fn merged_context(&self, last_caret_pos: Option<(i32, i32, i32)>) -> Option<InputContext> {
        if !self.context_known {
            return None;
        }
        let (preceding_text, following_text) = self
            .surrounding
            .as_ref()
            .map_or((None, None), |(p, f)| (p.clone(), f.clone()));
        let (caret_x, caret_y, caret_h) = self
            .fresh_pos
            .or(last_caret_pos)
            .or_else(|| get_caret_position_via_gui_thread_info().ok())
            .unwrap_or((0, 0, 0));
        Some(InputContext {
            caret_x,
            caret_y,
            caret_h,
            preceding_text,
            following_text,
        })
    }
}

/// 徽标跟随光标判重：位置未变时跳过上报（去重），只在移动后才发
/// UpdatePosition；徽标隐藏期间（上屏后未重显）同样记录：下一次 Show 直接
/// 就位。须在重加锁后调用（与 last_caret_pos 缓存比对）。
fn caret_update_for(
    last_caret_pos: Option<(i32, i32, i32)>,
    fresh_pos: Option<(i32, i32, i32)>,
) -> Option<InputContext> {
    let pos = fresh_pos?;
    if last_caret_pos == Some(pos) {
        return None;
    }
    Some(InputContext::caret(pos.0, pos.1, pos.2))
}

/// 自动切换评估结果：Switched 表示命中建议并完成切换收尾（本次按键放行给
/// 应用，英文直输）；Continue 归还锁，按键继续送入引擎。
enum AutoSwitchOutcome<'a> {
    Continue(MutexGuard<'a, ServiceInner>),
    Switched,
}

/// 根据光标周围文本自动切换中英模式（中文→英文方向）。仅当开关开启且无进行
/// 中的合成（GetRange 失败视为无合成）时评估；命中建议则切换并复用手动切换
/// 收尾。Switched 路径在内部释放锁并完成光标成对收尾，调用方直接返回。
fn evaluate_auto_switch<'a>(
    service: &'a Arc<Mutex<ServiceInner>>,
    mut inner: MutexGuard<'a, ServiceInner>,
    sample: &TsfSample,
    caret_update: &mut Option<InputContext>,
    auto_switched: &AtomicBool,
) -> AutoSwitchOutcome<'a> {
    if !inner.auto_switch || !sample.no_composition {
        return AutoSwitchOutcome::Continue(inner);
    }
    let Some((preceding_text, following_text)) = sample.surrounding.as_ref() else {
        return AutoSwitchOutcome::Continue(inner);
    };
    let suggestion = suggest_input_mode(preceding_text.as_deref(), following_text.as_deref());
    debug!(
        "auto-switch eval (中→英): preceding={:?} following={:?} suggestion={:?}",
        preceding_text.as_deref().map(truncate_for_log),
        following_text.as_deref().map(truncate_for_log),
        suggestion
    );
    let current = inner.mode_switch.is_english();
    // 消费"延迟手动锁定"：钩子路径手动切换（Ctrl）因缓存门控失败未能即时
    // lock_manual 时，以本次实时采样到的语境建议作基线锁定，保护手动切换
    // 不被随后的中→英自动切换立即撤销。
    if inner.pending_manual_lock {
        inner.auto_mode.lock_manual(suggestion);
        inner.pending_manual_lock = false;
    }
    let Some(target) = inner.auto_mode.evaluate(suggestion, current) else {
        return AutoSwitchOutcome::Continue(inner);
    };
    // evaluate 已确认目标与当前不同，set_english 必然产生切换
    inner.mode_switch.set_english(target);
    auto_switched.store(true, Ordering::SeqCst);
    // 收尾函数会重新获取 inner 锁，先释放再调用（同 service.rs 既有模式）；
    // 光标刷新同样成对收尾后再切换，提前返回不丢通知
    drop(inner);
    flush_caret_update(service, caret_update, sample.fresh_pos);
    apply_auto_mode_toggle(service, target);
    AutoSwitchOutcome::Switched
}

/// 按键请求单请求单响应发送（帧协议，缓冲复用零分配）。
fn send_key_event(
    conn: &mut super::IpcConnection,
    key_event: &KeyEvent,
    context: Option<InputContext>,
) -> Result<IpcResponse> {
    let request = IpcRequest::KeyEvent {
        key: key_event.clone(),
        context,
    };
    send_request_buf(&mut conn.writer, &request, &mut conn.send_buf)
        .and_then(|_| read_response(&mut conn.reader, &mut conn.resp_buf))
        .map_err(|_| E_UNEXPECTED.into())
}

/// 按键处理主体（调用方保证 IPC 连接存在）：快照 → 锁外采样 → 自动切换
/// 评估 → 单请求单响应 → 应用结果。
///
/// 快照重试语义：不持锁 TSF 读取窗口内可能发生合成/焦点等语境变更导致快照
/// 过期，有界重试一次；重试后版本仍变化时接受第二次快照继续消费——
/// OnTestKeyDown 已对同一按键承诺消费，放行（BOOL(0)）会让应用重投按键导致
/// 原始字符泄漏/丢键，宁接受窄竞态窗口内的近似快照（见 should_retry_read）。
fn handle_key_event_internal(
    service: &Arc<Mutex<ServiceInner>>,
    ec: u32,
    key_event: &KeyEvent,
    auto_switched: &AtomicBool,
) -> Result<()> {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut retried = false;
        loop {
            let snapshot = snapshot_service(service)?;
            let mut sample = sample_tsf(ec, &snapshot.ctx, &snapshot.composition);

            let mut inner = lock_service(service);
            if should_retry_read(snapshot.entry_version, inner.context_version, retried) {
                retried = true;
                continue;
            }
            // context 指针守卫（同 caret.rs 既有写缓存路径）：锁外采样窗口内
            // OnSetFocus/OnPopContext 可能已覆写/清空 inner.context（清空不
            // bump context_version，重试判定拦不住）——旧窗口/失焦文档的坐标
            // 不得写入缓存或推给 UI。只丢弃坐标，按键仍继续消费
            // （OnTestKeyDown 已承诺消费）。
            if !inner
                .context
                .as_ref()
                .is_some_and(|c| c.as_raw() == snapshot.ctx.as_raw())
            {
                sample.fresh_pos = None;
            }
            // 语境未知（无文本存储/虚拟化编辑器）：置位粘性标记，禁用后续自动切换评估
            if !sample.context_known {
                inner.auto_switch_no_text = true;
            }

            // 徽标跟随光标判重（成对收尾见 flush_caret_update）
            let mut caret_update = caret_update_for(inner.last_caret_pos, sample.fresh_pos);

            let mut inner = match evaluate_auto_switch(
                service,
                inner,
                &sample,
                &mut caret_update,
                auto_switched,
            ) {
                AutoSwitchOutcome::Switched => return Ok(()),
                AutoSwitchOutcome::Continue(inner) => inner,
            };

            if inner.ipc_conn.is_none() {
                // 连接缺失（断线后首键）：与 IPC 失败路径同样成对收尾后返回，
                // 管道由外层经 try_reconnect_ipc 限频重建
                drop(inner);
                flush_caret_update(service, &mut caret_update, sample.fresh_pos);
                return Err(E_UNEXPECTED.into());
            }
            // 上一分支已确认连接存在
            let conn = inner.ipc_conn.as_mut().expect("ipc_conn checked above");
            let context = sample.merged_context(snapshot.last_caret_pos);
            let response = if let Ok(resp) = send_key_event(conn, key_event, context) {
                resp
            } else {
                // 丢弃半死连接，下次按键经 try_reconnect_ipc 限频重建
                inner.ipc_conn = None;
                drop(inner);
                flush_caret_update(service, &mut caret_update, sample.fresh_pos);
                return Err(E_UNEXPECTED.into());
            };

            drop(inner);
            flush_caret_update(service, &mut caret_update, sample.fresh_pos);
            apply_result(service.clone(), ec, &snapshot.ctx, &response.into())?;
            return Ok::<(), Error>(());
        }
    }));

    result.unwrap_or_else(|_| Err(E_UNEXPECTED.into()))
}

#[cfg(test)]
mod tests {
    use super::{
        ServiceInner, TsfSample, caret_update_for, context_changed, flush_caret_update,
        lock_service, should_retry_read,
    };
    use black_hole_shared::InputContext;
    use std::sync::{Arc, Mutex};

    #[test]
    fn context_changed_only_on_version_difference() {
        // 版本一致：读取窗口内无语境变更，继续处理按键/评估
        assert!(!context_changed(3, 3));
        // 版本不一致：合成/焦点等语境变更
        assert!(context_changed(2, 3));
        assert!(context_changed(0, 1));
    }

    #[test]
    fn retry_read_once_then_accept_snapshot() {
        // 版本一致：不重试（直接继续处理）
        assert!(!should_retry_read(3, 3, false));
        assert!(!should_retry_read(3, 3, true));
        // 版本变化且未重试：重试一次（以新快照重新读取）
        assert!(should_retry_read(2, 3, false));
        // 版本变化且已重试：不再重试——接受快照继续消费（OnTestKeyDown
        // 已承诺消费，放行 BOOL(0) 会让应用重投按键导致字符泄漏）
        assert!(!should_retry_read(2, 3, true));
    }

    #[test]
    fn caret_update_only_on_position_change() {
        let pos = Some((1, 2, 3));
        // 位置未变：去重，跳过上报
        assert!(caret_update_for(pos, pos).is_none());
        // 无采样位置：不上报
        assert!(caret_update_for(pos, None).is_none());
        // 位置有变化（或缓存为空）：构造上报
        let ctx = caret_update_for(pos, Some((4, 5, 6))).unwrap();
        assert_eq!((ctx.caret_x, ctx.caret_y, ctx.caret_h), (4, 5, 6));
        let ctx = caret_update_for(None, pos).unwrap();
        assert_eq!((ctx.caret_x, ctx.caret_y, ctx.caret_h), (1, 2, 3));
    }

    #[test]
    fn merged_context_prefers_fresh_pos_over_cache() {
        let sample = TsfSample {
            no_composition: true,
            fresh_pos: Some((4, 5, 6)),
            surrounding: Some((Some("ab".into()), Some("cd".into()))),
            context_known: true,
        };
        let ctx = sample.merged_context(Some((1, 2, 3))).unwrap();
        // 锁外采样的 TSF 坐标最优先，其后才是布局缓存
        assert_eq!((ctx.caret_x, ctx.caret_y, ctx.caret_h), (4, 5, 6));
        assert_eq!(ctx.preceding_text.as_deref(), Some("ab"));
        assert_eq!(ctx.following_text.as_deref(), Some("cd"));
    }

    #[test]
    fn merged_context_none_without_surrounding() {
        // TSF 文本存储不可用（虚拟化编辑器等）：整句补全按无上下文处理
        let sample = TsfSample {
            no_composition: true,
            fresh_pos: Some((4, 5, 6)),
            surrounding: None,
            context_known: false,
        };
        assert!(sample.merged_context(Some((1, 2, 3))).is_none());
    }

    #[test]
    fn merged_context_known_but_empty_sends_cleared_context() {
        // 全选删除后周围文本为空：语境可信时仍须发送前后文为 None 的
        // context，覆盖 daemon/引擎侧残留的删除前文本
        let sample = TsfSample {
            no_composition: true,
            fresh_pos: Some((4, 5, 6)),
            surrounding: None,
            context_known: true,
        };
        let ctx = sample.merged_context(Some((1, 2, 3))).unwrap();
        assert_eq!((ctx.caret_x, ctx.caret_y, ctx.caret_h), (4, 5, 6));
        assert!(ctx.preceding_text.is_none());
        assert!(ctx.following_text.is_none());
    }

    #[test]
    fn flush_caret_update_takes_once_and_writes_cache() {
        let service = Arc::new(Mutex::new(ServiceInner::new()));
        let mut caret_update = Some(InputContext::caret(1, 2, 3));
        // 有采样位置：成对收尾——写缓存并消费 caret_update
        flush_caret_update(&service, &mut caret_update, Some((1, 2, 3)));
        assert!(caret_update.is_none(), "caret_update 应被 take 消费");
        assert_eq!(lock_service(&service).last_caret_pos, Some((1, 2, 3)));
        // 再次调用：take-once，不再改写缓存、不再重复上报
        flush_caret_update(&service, &mut caret_update, Some((9, 9, 9)));
        assert_eq!(lock_service(&service).last_caret_pos, Some((1, 2, 3)));
        // 无采样位置：仅上报，不动缓存（缓存按坐标比对去重，不能写）
        let mut caret_update = Some(InputContext::caret(4, 5, 6));
        flush_caret_update(&service, &mut caret_update, None);
        assert!(caret_update.is_none());
        assert_eq!(lock_service(&service).last_caret_pos, Some((1, 2, 3)));
    }
}
