//! TSF 文本服务对象（`BlackHoleTextService`）：Activate/Deactivate 与按键、合成、布局、线程管理器事件四类 sink 回调的实现。
//!
//! 平台约束：回调在宿主线程上持 TSF 内部锁运行，COM 调用不得在持有 `ServiceInner`
//! 锁时进行（锁序倒置死锁）；OnSetFocus 期间禁止请求 `TF_ES_SYNC` 编辑会话（MS 文档
//! 明确有死锁风险），光标补报一律走 `TF_ES_ASYNC` 只读会话。

use super::super::ipc::{IpcRequest, IpcResponse, read_response, send_request_buf};
use super::auto_switch::{
    AutoSwitchEditSession, FocusAutoSwitchSession, SuggestionReadSession, apply_auto_mode_toggle,
};
use super::caret::{
    LayoutChangeEditSession, get_caret_position_via_gui_thread_info, get_own_thread_caret_position,
};
use super::commit::{CancelCompositionEditSession, CommitCompositionEditSession};
use super::dll_release;
use super::hook::{
    clear_foreground_thread, register_service, set_foreground_thread, unregister_service,
};
use super::key_event::{KeyHandlerEditSession, virtual_key_to_key_event};
use super::langbar::BlackHoleLangBarItem;
use super::{
    ServiceInner, ensure_ipc_connection, gesture_consume_release, gesture_ctrl_pressed,
    gesture_other_key_pressed, lock_service, locked, safe_com, send_ui_command_inner,
    try_lock_service, unadvise_sink_pair,
};
use black_hole_shared::{InputContext, KeyEvent, KeyState, ModeSuggestion, UiCommand};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::{E_UNEXPECTED, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I4};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_RCONTROL,
};
use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    ITfCompartmentMgr, ITfComposition, ITfCompositionSink, ITfCompositionSink_Impl, ITfContext,
    ITfContextView, ITfDocumentMgr, ITfEditSession, ITfKeyEventSink, ITfKeyEventSink_Impl,
    ITfKeystrokeMgr, ITfLangBarItem, ITfLangBarItemMgr, ITfSource, ITfTextInputProcessor,
    ITfTextInputProcessor_Impl, ITfTextLayoutSink, ITfTextLayoutSink_Impl, ITfThreadMgr,
    ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl, TF_CONVERSIONMODE_ALPHANUMERIC,
    TF_CONVERSIONMODE_NATIVE, TF_ES_ASYNC, TF_ES_ASYNCDONTCARE, TF_ES_READ, TF_ES_READWRITE,
    TF_ES_SYNC, TF_LBI_ICON, TF_LC_CHANGE, TfLayoutCode,
};
use windows_core::{BOOL, GUID, Interface, Ref, Result, implement};

/// 英文模式自动切换评估去重窗口：同一按键在 OnTestKeyDown 评估后，
/// 该时间窗内 OnKeyDown 收到同键视为同一次按下，跳过重复评估
/// （部分应用对同一按键两个回调都会调用）。
const ENG_EVAL_DEDUP_WINDOW: Duration = Duration::from_millis(200);

/// 按键事件是否为可输入字符（ASCII 字母/数字/标点）。
/// OnTestKeyDown/OnKeyDown 的按键拦截判定与英文模式自动切换评估门控共用。
fn is_input_char_event(evt: &KeyEvent) -> bool {
    if evt.key.len() != 1 {
        return false;
    }
    let Some(ch) = evt.key.chars().next() else {
        return false;
    };
    ch.is_ascii_alphanumeric() || ch.is_ascii_punctuation()
}

/// 英文模式自动切换的按键级决策结果（由 [`decide_english_auto_switch`] 产生）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EnglishEvalDecision {
    /// 是否应用新 pic 刷新 context（pic 非空时无条件刷新，
    /// 防焦点切换后的陈旧 ITfContext；空 pic 保留既有有效上下文）。
    pub(crate) refresh_context: bool,
    /// 是否应执行英→中自动切换评估。
    pub(crate) evaluate: bool,
}

/// 英文模式按键是否应执行英→中自动切换评估（可测纯函数）。
///
/// 门控与 OnTestKeyDown/OnKeyDown 两个英文分支共用：
/// - 开关开启（auto_switch）
/// - 无进行中的合成（has_composition=false）
/// - 评估时 context 可用：pic 非空（将刷新）或既有 context 非空（空 pic 保留）
/// - 是字符输入键（is_input_key；Shift/方向键等非输入键直接放行）
/// - 本次按键未在 OnTestKeyDown 已评估过（already_evaluated，去重窗口）
/// - 当前应用可取得光标周围文本（!context_unreadable；VSCode/Zed 等读不到
///   语境的应用禁用评估，避免逐键发起注定失败的同步探测会话）
///
/// 将决策从 COM 回调中提取为纯函数，便于单测覆盖刷新/空 pic 保留/去重
/// 三个关键场景；回调仅负责执行动作（刷新 context、请求评估会话）。
pub(crate) fn decide_english_auto_switch(
    auto_switch: bool,
    has_composition: bool,
    context_was_some: bool,
    pic_present: bool,
    is_input_key: bool,
    already_evaluated: bool,
    context_unreadable: bool,
) -> EnglishEvalDecision {
    let context_after = pic_present || context_was_some;
    EnglishEvalDecision {
        refresh_context: pic_present,
        evaluate: auto_switch
            && !has_composition
            && context_after
            && is_input_key
            && !already_evaluated
            && !context_unreadable,
    }
}

// ------------------------------------------------------------------
// COM 对象：BlackHoleTextService
// ------------------------------------------------------------------

#[implement(
    ITfTextInputProcessor,
    ITfKeyEventSink,
    ITfCompositionSink,
    ITfTextLayoutSink,
    ITfThreadMgrEventSink
)]
pub struct BlackHoleTextService {
    pub(crate) inner: Arc<Mutex<ServiceInner>>,
    /// 只有类工厂创建的主 COM 对象才参与 DLL 全局引用计数；
    /// 同 DLL 内复用的临时 sink 对象不得触碰计数。
    pub(crate) track_ref_count: bool,
}

impl Default for BlackHoleTextService {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BlackHoleTextService {
    fn drop(&mut self) {
        if self.track_ref_count {
            dll_release();
        }
    }
}

impl BlackHoleTextService {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(ServiceInner::new())),
            track_ref_count: true,
        }
    }

    /// 创建共享同一 inner 状态的轻量 sink 包装，不影响 DLL 引用计数。
    pub(crate) fn new_for_sink(inner: Arc<Mutex<ServiceInner>>) -> Self {
        Self {
            inner,
            track_ref_count: false,
        }
    }

    /// 连接 daemon IPC 服务器。
    /// 在宿主进程线程上执行（Activate），不做 sleep 重试；失败后由按键
    /// 路径经限频重连（try_reconnect_ipc）恢复，避免阻塞宿主程序。
    fn connect_ipc(&self) -> Result<()> {
        if ensure_ipc_connection(&self.inner) {
            Ok(())
        } else {
            error!("connect_ipc: failed to connect to daemon");
            Err(E_UNEXPECTED.into())
        }
    }

    /// 向 daemon 查询当前的 scheme、theme、全局中英模式和自动切换开关，
    /// 并更新 ServiceInner，使托盘菜单能勾选正确的选项、跨进程（管理员/普通）
    /// 保持中英模式一致、自动切换开关设置热生效。
    /// 始终同步 daemon 的方案/主题/自动切换开关（不含中英模式：模式权威
    /// 为实例本地 mode_switch，见 sync_settings_from_daemon_inner）。
    fn sync_settings_from_daemon(&self) {
        sync_settings_from_daemon_inner(&self.inner);
    }

    /// 断开 daemon IPC 并清理服务状态。
    fn disconnect_ipc(&self) {
        let mut inner = lock_service(&self.inner);
        inner.ipc_conn = None;
        inner.daemon_pid = None;
        inner.composition = None;
        inner.context_version += 1;
        inner.active = false;
    }

    /// 经 IPC 向 daemon 发送 UI 命令（自动重连、失败记日志）。
    fn send_ui_command(&self, cmd: UiCommand) {
        send_ui_command_inner(&self.inner, cmd);
    }

    /// 向引擎发送 Reset 并结束进行中的合成。
    /// `preserve_input` 为 true 时保留输入框中的文本（相当于上屏），否则清空取消。
    ///
    /// 会请求同步编辑会话（结束合成），因此**不得在编辑会话内调用**——
    /// 自动切换路径见 [`Self::on_auto_mode_toggled`]（只重置引擎）。
    pub(crate) fn send_reset(&self, preserve_input: bool) {
        self.send_reset_impl(preserve_input, true);
    }

    /// 低层鼠标钩子路径的取消清空：与 `send_reset(false)` 相同（清空行内
    /// 编码、重置引擎、收起候选窗），但**不等待 daemon 的 Reset 响应**，
    /// 且不阻塞等服务锁。
    ///
    /// 钩子回调运行在宿主 GUI 线程上：等待 daemon 应答、等待按键路径持有的
    /// 服务锁（其持锁跨同步 IPC）都会拖慢甚至卡住宿主输入。拿不到锁说明正有
    /// 按键在处理，放弃本次收尾（应用随后处理这次点击仍有既有收尾路径）。
    pub(crate) fn send_reset_nowait(&self) {
        self.send_reset_impl(false, false);
    }

    /// `send_reset` / `send_reset_nowait` 的公共实现。
    /// `wait_reset` 决定是否阻塞等待 daemon 的 Reset 响应（见
    /// [`Self::send_engine_reset_locked`] 与 [`Self::send_engine_reset_nowait_locked`]）。
    fn send_reset_impl(&self, preserve_input: bool, wait_reset: bool) {
        let (ctx_opt, client_id) = {
            let mut inner = if wait_reset {
                lock_service(&self.inner)
            } else {
                // try_lock：钩子路径禁止阻塞（见 send_reset_nowait 文档）
                match try_lock_service(&self.inner) {
                    Some(guard) => guard,
                    None => return,
                }
            };
            if wait_reset {
                Self::send_engine_reset_locked(&mut inner);
            } else {
                Self::send_engine_reset_nowait_locked(&mut inner);
            }
            (inner.context.clone(), inner.client_id)
        };

        Self::request_clear_edit_session(
            &self.inner,
            ctx_opt,
            client_id,
            preserve_input,
            wait_reset,
        );

        // nowait（钩子）路径不再额外发送 HideCandidates：daemon 对
        // ResetNoWait 的处理已自带 HideCandidates（见 mod.rs 的 IPC 分发），
        // 而此处 send_ui_command 内部是阻塞 lock_service + 阻塞式
        // ensure_ipc_connection（可能重连），会架空钩子回调"不阻塞等服务锁、
        // 不等待 IPC"的契约。连接缺失时本次重置整体放弃（见
        // send_reset_nowait 文档的既有取舍）。
        if wait_reset {
            self.send_ui_command(UiCommand::HideCandidates);
        }
    }

    /// 请求结束/提交合成的编辑会话（清空行内编码）。
    ///
    /// 钩子（nowait）路径用 ASYNCDONTCARE：TF_ES_SYNC 在钩子回调上下文
    /// 中大概率因应用未分发消息而 TS_E_SYNCHRONOUS 失败，且等待文档锁
    /// 会阻塞宿主 GUI 线程（LowLevelHooksTimeout 可致钩子被摘除）。
    /// ASYNCDONTCARE 允许 TSF 能同步授予就同步执行、否则排队异步执行，
    /// 请求本身不阻塞；异步会话在应用线程上运行，其中的 lock_service
    /// 阻塞不再发生在钩子回调内。失败时记日志：清空将延后到
    /// OnCompositionTerminated 兜底（应用处理点击终止合成时触发）。
    fn request_clear_edit_session(
        inner_arc: &Arc<Mutex<ServiceInner>>,
        ctx_opt: Option<ITfContext>,
        client_id: u32,
        preserve_input: bool,
        wait_reset: bool,
    ) {
        let Some(ctx) = ctx_opt else { return };
        let edit_session: ITfEditSession = if preserve_input {
            CommitCompositionEditSession {
                inner_arc: inner_arc.clone(),
            }
            .into()
        } else {
            CancelCompositionEditSession {
                inner_arc: inner_arc.clone(),
            }
            .into()
        };
        let flags = if wait_reset {
            TF_ES_SYNC | TF_ES_READWRITE
        } else {
            TF_ES_ASYNCDONTCARE | TF_ES_READWRITE
        };
        let hr = unsafe { ctx.RequestEditSession(client_id, &edit_session, flags) };
        if let Err(e) = hr {
            debug!("RequestEditSession(flags={flags:?}) failed: {e}");
        }
    }

    /// 只重置引擎并收起候选窗：**不请求编辑会话**，可在编辑会话（
    /// `DoEditSession`）内安全调用（自动切换的全部调用点都保证无进行中的
    /// 合成，结束合成会话本就会是空操作）。
    fn send_engine_reset(&self) {
        {
            let mut inner = lock_service(&self.inner);
            Self::send_engine_reset_locked(&mut inner);
        }
        self.send_ui_command(UiCommand::HideCandidates);
    }

    /// 向引擎发送 Reset 并读取响应（调用方持有 inner 锁）。
    fn send_engine_reset_locked(inner: &mut ServiceInner) {
        if let Some(ref mut conn) = inner.ipc_conn {
            let request = IpcRequest::Reset;
            let _ = send_request_buf(&mut conn.writer, &request, &mut conn.send_buf);
            let _ = read_response(&mut conn.reader, &mut conn.resp_buf);
        }
    }

    /// 向引擎发送 Reset 且**不等待响应**（调用方持有 inner 锁）。
    ///
    /// 供低层鼠标钩子回调使用：`send_engine_reset_locked` 的 `read_response`
    /// 会阻塞宿主 GUI 线程直到 daemon 处理完 Reset。此变体只发不读（daemon
    /// 不回写响应，见 `IpcRequest::ResetNoWait`），管道状态不会错位。
    ///
    /// 写入走专用的 `PIPE_NOWAIT` 副连接（见 [`IpcConnection::nowait_writer`]）：
    /// 即使 daemon 繁忙到主管道缓冲写满，`WriteFile` 也立即失败而非阻塞钩子
    /// 回调（Windows 可能因 LowLevelHooksTimeout 摘除钩子）。
    fn send_engine_reset_nowait_locked(inner: &mut ServiceInner) {
        if let Some(ref mut conn) = inner.ipc_conn
            && let Some(ref mut nowait) = conn.nowait_writer
        {
            let request = IpcRequest::ResetNoWait;
            let _ = send_request_buf(nowait, &request, &mut conn.send_buf);
        }
    }

    fn is_composing(&self) -> bool {
        let inner = lock_service(&self.inner);
        inner
            .composition
            .as_ref()
            .is_some_and(|c| unsafe { c.GetRange().is_ok() })
    }

    /// 英文→中文自动切换：英文模式的 OnTestKeyDown 中每个按键调用一次。
    /// 通过同步只读编辑会话读取光标周围文本并评估；命中中文语境则切回中文
    /// 并完成收尾（重置引擎、同步 compartment、刷新语言栏、上报临时模式）。
    /// 返回 true 表示已切换到中文，本次按键应按中文模式继续走原有消费逻辑。
    fn try_auto_switch_to_chinese(&self) -> bool {
        let (ctx, client_id) = {
            let inner = lock_service(&self.inner);
            // remote/锁屏等场景下 GetFocus 为 null、context 未设置：跳过评估。
            let Some(ctx) = inner.context.clone() else {
                return false;
            };
            (ctx, inner.client_id)
        };

        let result = Arc::new(Mutex::new(None));
        let session = AutoSwitchEditSession {
            inner_arc: self.inner.clone(),
            result: result.clone(),
        };
        let edit_session: ITfEditSession = session.into();
        // 只读同步会话；请求失败（文档不可用等）视为无信号，跳过。
        let hr =
            unsafe { ctx.RequestEditSession(client_id, &edit_session, TF_ES_SYNC | TF_ES_READ) };
        if let Err(e) = hr {
            debug!("auto-switch edit session request failed: {}", e);
            return false;
        }

        let switched = *locked(&result);
        switched.is_some_and(|target| {
            apply_auto_mode_toggle(&self.inner, target);
            // 此场景 target 必为 false（英文→中文）；!target 即"已切回中文"
            !target
        })
    }

    /// 构造英文→中文自动切换决策，并依据决策刷新 context（若 pic 非空）。
    /// 调用方仍需根据 decision.evaluate 决定是否调用 try_auto_switch_to_chinese。
    fn evaluate_english_auto_switch(
        &self,
        pic: &Ref<'_, ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
        vk: VIRTUAL_KEY,
        already_evaluated: bool,
    ) -> EnglishEvalDecision {
        let inner = lock_service(&self.inner);
        let pic_present = (*pic).to_owned().is_some();
        let is_input_key = virtual_key_to_key_event(vk, wparam, lparam, KeyState::Press)
            .is_some_and(|evt| is_input_char_event(&evt));
        let decision = decide_english_auto_switch(
            inner.auto_switch,
            inner.composition.is_some(),
            inner.context.is_some(),
            pic_present,
            is_input_key,
            already_evaluated,
            inner.auto_switch_no_text,
        );
        drop(inner);
        if decision.refresh_context {
            lock_service(&self.inner).context = (*pic).to_owned();
        }
        decision
    }

    /// 采样当前语境建议：手动 Ctrl 切换时作为自动切换状态机的锁定基线。
    /// 通过同步只读编辑会话读取光标周围文本（UIA 回退已移除）。
    /// 返回 `None` = 无法取得有效采样（无聚焦 context / 会话请求失败 / 文本
    /// 存储不可用），调用方应置位 pending_manual_lock 延迟锁定——锁定
    /// Neutral 基线没有保护作用（任一有效建议即解锁，手动选择会在首键被
    /// 自动切换撤销，表现为徽标反复取反）。真实的中立语境（空文档）返回
    /// Some(Neutral)：该基线有效抑制"中立语境回中文"规则，保护空文档中的
    /// 手动英文选择。
    fn sample_current_suggestion(&self) -> Option<ModeSuggestion> {
        let (ctx, client_id) = {
            let inner = lock_service(&self.inner);
            // remote/锁屏等场景下 GetFocus 为 null、context 未设置：无采样
            (inner.context.clone()?, inner.client_id)
        };

        let suggestion = Arc::new(Mutex::new(None));
        let session = SuggestionReadSession {
            inner_arc: self.inner.clone(),
            suggestion: suggestion.clone(),
        };
        let edit_session: ITfEditSession = session.into();
        // 只读同步会话；请求失败（文档不可用等）视为无采样
        let hr =
            unsafe { ctx.RequestEditSession(client_id, &edit_session, TF_ES_SYNC | TF_ES_READ) };
        if let Err(e) = hr {
            debug!("suggestion-read edit session request failed: {}", e);
            return None;
        }
        *locked(&suggestion)
    }

    /// 中英文模式切换后的收尾工作（**手动切换**路径）：结束进行中的
    /// composition、重置引擎状态、同步系统输入法状态并刷新语言栏图标。
    /// 切换到英文模式时保留输入框中的内容（上屏），切回中文时清空取消。
    fn on_input_mode_toggled(&self, english: bool) {
        info!(
            "Input mode toggled: {}",
            if english { "英文" } else { "中文" }
        );
        // 结束未完成的输入并重置引擎：切英文时保留输入框内容，切中文时取消。
        self.send_reset(english);
        self.finish_mode_toggle(english);
    }

    /// 中英文模式切换后的收尾工作（**自动切换**路径）：与手动切换相同，
    /// 但**不请求编辑会话**。
    ///
    /// 自动切换的全部调用点（中→英按键评估、英→中按键评估、聚焦评估）都在
    /// `no_active_composition` 门控下执行，`send_reset` 里的 Commit/Cancel
    /// 会话在 `composition == None` 时本就是空操作；而其中两处直接在编辑
    /// 会话（`DoEditSession`）内执行，此时请求同步编辑会话是 TSF 的禁忌
    /// （`TF_E_SYNCHRONOUS`，个别宿主有卡住风险）。只重置引擎即可。
    fn on_auto_mode_toggled(&self, english: bool) {
        // 切换日志由调用方（apply_auto_mode_toggle）统一记录，避免重复两行
        self.send_engine_reset();
        self.finish_mode_toggle(english);
    }

    /// 模式切换收尾的公共部分：同步 compartment、刷新语言栏图标。
    fn finish_mode_toggle(&self, english: bool) {
        // 写入系统键盘 compartment，供其它应用感知当前输入法状态。
        self.sync_input_mode_compartments(english);
        let sink = {
            let inner = lock_service(&self.inner);
            inner.langbar_item_sink.clone()
        };
        if let Some(sink) = sink {
            let _ = unsafe { sink.OnUpdate(TF_LBI_ICON) };
        }
    }

    /// 将当前中英文模式写入 TSF 键盘 compartment，使系统输入指示器及
    /// 其它应用（通过 ITfCompartmentMgr / IMM 兼容层）能感知输入法状态：
    /// - `GUID_COMPARTMENT_KEYBOARD_OPENCLOSE`：中文=1（打开），英文=0（关闭）
    /// - `GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION`：
    ///   中文=`TF_CONVERSIONMODE_NATIVE`，英文=`TF_CONVERSIONMODE_ALPHANUMERIC`
    ///
    /// compartment 按线程管理器独立维护，与 `mode_switch` 的线程级语义一致。
    fn sync_input_mode_compartments(&self, english: bool) {
        let (thread_mgr, client_id) = {
            let inner = lock_service(&self.inner);
            (inner.thread_mgr.clone(), inner.client_id)
        };
        let Some(tm) = thread_mgr else { return };
        let Ok(mgr) = tm.cast::<ITfCompartmentMgr>() else {
            return;
        };

        if let Ok(comp) = unsafe { mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_OPENCLOSE) } {
            let value = variant_i32(if english { 0 } else { 1 });
            if let Err(e) = unsafe { comp.SetValue(client_id, &value) } {
                warn!("Failed to set OPENCLOSE compartment: {}", e);
            }
        }

        if let Ok(comp) =
            unsafe { mgr.GetCompartment(&GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION) }
        {
            let mode = if english {
                TF_CONVERSIONMODE_ALPHANUMERIC
            } else {
                TF_CONVERSIONMODE_NATIVE
            };
            let value = variant_i32(mode as i32);
            if let Err(e) = unsafe { comp.SetValue(client_id, &value) } {
                warn!("Failed to set INPUTMODE_CONVERSION compartment: {}", e);
            }
        }
    }
}

/// sync_settings_from_daemon 的自由函数版本：供 IPC 重连成功等无 service
/// 实例上下文的路径复用（语义与该方法一致）。只同步方案/主题/自动切换
/// 开关；中英模式是实例本地状态（权威为聚焦实例），不在拉取范围——
/// 聚焦时由 OnSetFocus 上报本地模式给 daemon（徽标字样随之），切换时
/// 由各切换路径上报。
pub(crate) fn sync_settings_from_daemon_inner(inner_arc: &Arc<Mutex<ServiceInner>>) {
    let mut inner = lock_service(inner_arc);
    let Some(ref mut conn) = inner.ipc_conn else {
        return;
    };
    let request = IpcRequest::GetSettings;
    if send_request_buf(&mut conn.writer, &request, &mut conn.send_buf).is_err() {
        return;
    }
    let Ok(IpcResponse::Settings {
        scheme_id,
        theme,
        english: _,
        auto_switch,
    }) = read_response(&mut conn.reader, &mut conn.resp_buf)
    else {
        return;
    };
    inner.current_scheme = scheme_id;
    inner.current_theme = theme;
    inner.auto_switch = auto_switch;
    if !auto_switch {
        // 关闭自动切换后没有评估点会消费延迟手动锁定，残留会在下次开启时
        // 被误当成"新切换的基线"（见字段文档），随开关一起清掉
        inner.pending_manual_lock = false;
    }
    info!(
        "Synced settings from daemon: scheme={:?}, theme={:?}, auto_switch={}",
        scheme_id, theme, auto_switch
    );
}

/// 各路径（钩子/语言栏/Ctrl 释放）共用的模式切换收尾：
/// 结束合成、重置引擎、同步 compartment、刷新语言栏图标。调用方须随后
/// 依次发送 SetInputMode* 上报模式并显式 Show 徽标（顺序先字样后 Show，
/// 使 Show 触发的重绘必然呈现新字样）——切换实例必然持有输入焦点，Show
/// 携带本实例自己的有效焦点光标；其它进程收到模式上报（SetInputMode*）
/// 只同步字样不改显隐（跨进程同步不得基于过期光标重显）。
pub(crate) fn apply_input_mode_toggle(inner: &Arc<Mutex<ServiceInner>>, english: bool) {
    let svc = BlackHoleTextService::new_for_sink(inner.clone());
    svc.on_input_mode_toggled(english);
}

/// 自动切换专用的模式切换收尾：语义同上，但**不请求编辑会话**——调用点都在
/// 编辑会话内或已保证无进行中的合成（见 [`BlackHoleTextService::on_auto_mode_toggled`]）。
pub(crate) fn apply_auto_input_mode_toggle(inner: &Arc<Mutex<ServiceInner>>, english: bool) {
    let svc = BlackHoleTextService::new_for_sink(inner.clone());
    svc.on_auto_mode_toggled(english);
}

/// 获取徽标 Show 所需的光标上下文：取得到前台系统光标时携带位置；
/// 取不到时传 None，徽标屏外停放待光标上报。
///
/// 用宽松版查询：本函数服务于钩子（WH_KEYBOARD_LL 专用线程）/语言栏点击
/// （TSF/语言栏线程）/自动切换路径，均不运行在持有光标窗口的应用 UI 线程
/// 上——严格线程校验在这里恒失败，模式切换 Show 将永远不带光标。
/// 过期焦点风险只存在于焦点通知回调（OnSetFocus），那条路径直接用严格版
pub(crate) fn caret_context_for_show() -> Option<InputContext> {
    let caret = get_caret_position_via_gui_thread_info().ok();
    // 诊断：模式切换的 Show 若不携带位置，UI 只能沿用已记录位置
    // （见 ShowModeIndicator::invalidate_caret），此处记录实时查询结果
    debug!(?caret, "caret_context_for_show");
    caret.map(|(x, y, h)| InputContext::caret(x, y, h))
}

/// 构造 VT_I4 类型的 VARIANT（windows crate 的 Win32 VARIANT 未提供 From<i32>）
fn variant_i32(v: i32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_I4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { lVal: v },
            }),
        },
    }
}

fn is_ctrl_key(vk: VIRTUAL_KEY) -> bool {
    vk == VK_CONTROL || vk == VK_LCONTROL || vk == VK_RCONTROL
}

// ------------------------------------------------------------------
// ITfTextInputProcessor
// ------------------------------------------------------------------

impl ITfTextInputProcessor_Impl for BlackHoleTextService_Impl {
    fn Activate(&self, ptim: Ref<'_, ITfThreadMgr>, tid: u32) -> Result<()> {
        safe_com(|| self.activate_body(ptim, tid))
    }

    fn Deactivate(&self) -> Result<()> {
        safe_com(|| self.deactivate_body())
    }
}

impl BlackHoleTextService_Impl {
    fn activate_body(&self, ptim: Ref<'_, ITfThreadMgr>, tid: u32) -> Result<()> {
        info!("BlackHoleTextService::Activate called tid={}", tid);
        let mut inner = lock_service(&self.inner);
        inner.thread_mgr = ptim.to_owned();
        inner.client_id = tid;
        inner.active = true;
        drop(inner);

        let tm = ptim.to_owned().ok_or(E_UNEXPECTED)?;
        if let Ok(keystroke_mgr) = tm.cast::<ITfKeystrokeMgr>() {
            let sink = BlackHoleTextService::new_for_sink(self.inner.clone());
            let sink_iface: ITfKeyEventSink = sink.into();
            unsafe { keystroke_mgr.AdviseKeyEventSink(tid, &sink_iface, true) }?;
        }

        if let Ok(source) = tm.cast::<ITfSource>() {
            let sink = BlackHoleTextService::new_for_sink(self.inner.clone());
            let sink_iface: ITfThreadMgrEventSink = sink.into();
            if let Ok(cookie) = unsafe {
                source.AdviseSink(&<ITfThreadMgrEventSink as Interface>::IID, &sink_iface)
            } {
                let mut inner = lock_service(&self.inner);
                inner.thread_mgr_event_sink_cookie = Some(cookie);
            }
        }

        // 注册语言栏项（任务栏输入法指示器左侧的专属托盘）
        match tm.cast::<ITfLangBarItemMgr>() {
            Ok(langbar_mgr) => {
                let item = BlackHoleLangBarItem::new(self.inner.clone());
                let item_iface: ITfLangBarItem = item.into();
                match unsafe { langbar_mgr.AddItem(&item_iface) } {
                    Ok(()) => {
                        let mut inner = lock_service(&self.inner);
                        inner.langbar_item = Some(item_iface);
                        info!("Language bar item registered");
                    }
                    Err(e) => {
                        warn!("Failed to add language bar item: {}", e);
                    }
                }
            }
            Err(e) => {
                warn!("Failed to obtain ITfLangBarItemMgr: {}", e);
            }
        }

        self.connect_ipc()?;

        // 注册全局键盘钩子（Ctrl 切换用）：Chrome 等应用不把修饰键事件转发给
        // TSF，需通过 WH_KEYBOARD_LL 直接监听物理按键。
        register_service(unsafe { GetCurrentThreadId() }, self.inner.clone());

        // 连接时同步 daemon 当前设置（方案/主题/自动切换开关），并同步系统
        // compartment，使托盘菜单勾选正确。中英模式不在拉取范围：它是实例
        // 本地状态（权威为聚焦实例），新实例默认中文，聚焦/切换时上报给
        // daemon 供徽标字样显示。
        self.sync_settings_from_daemon();
        let english = lock_service(&self.inner).mode_switch.is_english();
        self.sync_input_mode_compartments(english);

        Ok(())
    }
}

impl BlackHoleTextService_Impl {
    fn deactivate_body(&self) -> Result<()> {
        // 先取出需要注销所需的数据，避免在持有 inner 锁时调用 COM 方法。
        // COM 方法可能回调到同一线程的其它接口方法（如 UnadviseSink），
        // 导致 std::sync::Mutex 重入死锁。
        let (thread_mgr, client_id, thread_mgr_event_cookie, langbar_item) = {
            let inner = lock_service(&self.inner);
            (
                inner.thread_mgr.clone(),
                inner.client_id,
                inner.thread_mgr_event_sink_cookie,
                inner.langbar_item.clone(),
            )
        };

        if let Some(ref tm) = thread_mgr
            && let Ok(keystroke_mgr) = tm.cast::<ITfKeystrokeMgr>()
        {
            let _ = unsafe { keystroke_mgr.UnadviseKeyEventSink(client_id) };
        }
        if let Some(ref tm) = thread_mgr
            && let Ok(source) = tm.cast::<ITfSource>()
            && let Some(cookie) = thread_mgr_event_cookie
        {
            let _ = unsafe { source.UnadviseSink(cookie) };
        }
        if let Some(ref tm) = thread_mgr
            && let Ok(langbar_mgr) = tm.cast::<ITfLangBarItemMgr>()
            && let Some(ref item) = langbar_item
        {
            let _ = unsafe { langbar_mgr.RemoveItem(item) };
            info!("Language bar item removed");
        }

        self.send_reset(false);
        // TIP 停用（焦点切到无本文档输入的场景/其它输入法）：隐藏中英模式徽标
        // 并作废光标位置（焦点已失效），须在断开 IPC 前发送
        self.send_ui_command(UiCommand::HideModeIndicator {
            invalidate_caret: true,
        });
        self.disconnect_ipc();
        unregister_service(unsafe { GetCurrentThreadId() });
        // 停用的实例不再持有键盘焦点，移除本线程的焦点记录，避免钩子路径
        // 把已注销的实例当作切换目标
        clear_foreground_thread(unsafe { GetCurrentThreadId() });
        let mut inner = lock_service(&self.inner);
        inner.context = None;
        inner.thread_mgr = None;
        inner.client_id = 0;
        inner.thread_mgr_event_sink_cookie = None;
        inner.langbar_item = None;
        inner.langbar_item_sink = None;
        inner.langbar_item_sink_cookie = 0;
        Ok(())
    }
}

// ------------------------------------------------------------------
// ITfKeyEventSink
// ------------------------------------------------------------------

impl ITfKeyEventSink_Impl for BlackHoleTextService_Impl {
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        safe_com(|| self.on_set_focus_body(fforeground))
    }

    fn OnTestKeyDown(
        &self,
        pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        safe_com(|| self.on_test_key_down_body(pic, wparam, lparam))
    }

    fn OnTestKeyUp(
        &self,
        _pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        _lparam: LPARAM,
    ) -> Result<BOOL> {
        safe_com(|| self.on_test_key_up_body(wparam))
    }

    fn OnKeyDown(&self, pic: Ref<'_, ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        safe_com(|| self.on_key_down_body(pic, wparam, lparam))
    }

    fn OnKeyUp(&self, _pic: Ref<'_, ITfContext>, _wparam: WPARAM, _lparam: LPARAM) -> Result<BOOL> {
        safe_com(|| Ok(BOOL(0)))
    }

    fn OnPreservedKey(&self, _pic: Ref<'_, ITfContext>, _rguid: *const GUID) -> Result<BOOL> {
        safe_com(|| Ok(BOOL(0)))
    }
}

impl BlackHoleTextService_Impl {
    fn on_set_focus_body(&self, fforeground: BOOL) -> Result<()> {
        let foreground = fforeground.as_bool();
        {
            let mut inner = lock_service(&self.inner);
            inner.last_caret_pos = None;
            inner.context_version += 1;
        }
        // 记录 TSF 输入焦点：WebView2 等多进程应用的 IME 承载进程与宿主窗口
        // 进程不同，GetForegroundWindow 不可靠，钩子依赖此处的焦点状态判定前台。
        // 钩子路径的切换目标据此选择（见 hook.rs 的 pick_toggle_target）。
        if foreground {
            set_foreground_thread(unsafe { GetCurrentThreadId() });
            // 获得焦点时从 daemon 同步方案/主题/自动切换开关。中英模式不在
            // 拉取范围：模式权威是实例本地 mode_switch（见
            // sync_settings_from_daemon_inner 的文档），聚焦不回写模式。
            self.sync_settings_from_daemon();
        } else {
            // 只移除本线程的记录：进程级状态被别的实例抹掉会让钩子路径退回
            // 近似选择（前台窗口线程/唯一实例），可能与 TSF 按键路径选中
            // 不同实例——同一次 Ctrl 被两个实例各切一次
            clear_foreground_thread(unsafe { GetCurrentThreadId() });
            self.send_reset(false);
        }
        Ok(())
    }
}

impl BlackHoleTextService_Impl {
    fn on_test_key_down_body(
        &self,
        pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        let vk = VIRTUAL_KEY(wparam.0 as u16);
        debug!(
            "OnTestKeyDown: vk=0x{:04X} ctrl_held={}",
            vk.0,
            unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0
        );

        // Ctrl 键：标记切换候选（进程级手势，与全局钩子路径共享，
        // 一次手势在进程内只可能被一条路径消费——见 CTRL_GESTURE_PENDING）。
        // 永远不拦截 Ctrl 本身，保证 Ctrl+C 等组合键正常工作。
        if is_ctrl_key(vk) {
            gesture_ctrl_pressed();
            let mut inner = lock_service(&self.inner);
            inner.last_key_event = None;
            return Ok(BOOL(0));
        }

        // 按住 Ctrl 期间按下其他键（如 Ctrl+C、Ctrl+Shift），取消切换候选。
        if unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0 {
            gesture_other_key_pressed(true);
        }

        // 英文模式下不拦截任何按键；若开启"根据光标周围文本自动切换"，
        // 先评估一次：命中中文语境则切回中文，本次按键继续走下方原有中文模式
        // 的消费逻辑（与 Linux 侧 maybe_auto_switch_mode 后再判英文的语义一致）。
        {
            let mut inner = lock_service(&self.inner);
            if inner.mode_switch.is_english() {
                inner.last_key_event = None;
                drop(inner);
                let decision = self.evaluate_english_auto_switch(&pic, wparam, lparam, vk, false);
                if !decision.evaluate {
                    self.hide_indicator_on_english_input(wparam, lparam, vk);
                    return Ok(BOOL(0));
                }
                // 记录本次评估的按键与时间，供 OnKeyDown 去重：
                // 部分应用对同一按键两个回调都会调用，避免同一按键双重评估
                lock_service(&self.inner).last_eng_eval_key = Some((wparam.0, Instant::now()));
                if !self.try_auto_switch_to_chinese() {
                    self.hide_indicator_on_english_input(wparam, lparam, vk);
                    return Ok(BOOL(0));
                }
            }
        }

        if let Some(evt) = virtual_key_to_key_event(vk, wparam, lparam, KeyState::Press) {
            let is_composing = self.is_composing();
            let is_input_char = is_input_char_event(&evt);
            let intercept = if is_composing {
                matches!(
                    evt.key.as_str(),
                    "Backspace"
                        | "Enter"
                        | "Space"
                        | "Tab"
                        | "ArrowLeft"
                        | "ArrowRight"
                        | "ArrowUp"
                        | "ArrowDown"
                        // Esc 仅合成中拦截：取消输入（结束合成、隐藏候选窗），
                        // 不透传给宿主应用——透传会导致焦点转移、候选窗被系统收起
                        | "Escape"
                ) || is_input_char
            } else {
                is_input_char
            };

            if intercept {
                let mut inner = lock_service(&self.inner);
                inner.last_key_event = Some((wparam, lparam, evt));
                return Ok(BOOL(1));
            }
        }
        let mut inner = lock_service(&self.inner);
        inner.last_key_event = None;
        Ok(BOOL(0))
    }
}

impl BlackHoleTextService_Impl {
    /// 英文模式字符键放行前隐藏中英模式徽标（英文直输同样属于"开始输入"）。
    /// 仅字符键触发；方向键等非输入键不改变徽标显隐。
    fn hide_indicator_on_english_input(&self, wparam: WPARAM, lparam: LPARAM, vk: VIRTUAL_KEY) {
        if let Some(evt) = virtual_key_to_key_event(vk, wparam, lparam, KeyState::Press)
            && is_input_char_event(&evt)
        {
            self.hide_indicator_keeping_caret();
        }
    }

    /// 发送"英文直输"隐藏（保留光标位置）。源侧去重统一由
    /// send_ui_command_inner 维护可见标志（已隐藏时吞掉本命令），
    /// OnTestKeyDown+OnKeyDown 双回调对同一按键只发一条命令
    fn hide_indicator_keeping_caret(&self) {
        self.send_ui_command(UiCommand::HideModeIndicator {
            invalidate_caret: false,
        });
    }

    /// 为新聚焦的 context 重新挂载布局通知（ITfTextLayoutSink）。
    ///
    /// 布局 sink 按 context 注册（commit.rs 在首次合成时挂载），切换窗口后
    /// 新 context 上没有 sink，打字前收不到 TF_LC_CHANGE、拿不到光标位置
    /// （Chromium 系应用无系统 caret，GetGUIThreadInfo 回退也失败，徽标屏外
    /// 停放）。AdviseSink/UnadviseSink 不需要文档锁，可在焦点通知中
    /// 安全调用；COM 调用一律在释放 inner 锁后进行（既定模式）。
    fn readvise_layout_sink(&self, new_ctx: &ITfContext) {
        // 取出配对存储的 (旧 context, cookie)：反注册必然打到当初 AdviseSink
        // 的同一 context 上——调用方可能已覆盖 inner.context，不能从那里读旧值
        let old = lock_service(&self.inner).layout_sink.take();
        if let Some((old_ctx, cookie)) = old
            && let Ok(source) = old_ctx.cast::<ITfSource>()
        {
            let _ = unsafe { source.UnadviseSink(cookie) };
        }

        // 先取 source：AdviseSink 与竞态回退共用，回退路径不再二次 cast
        if let Ok(source) = new_ctx.cast::<ITfSource>() {
            let sink = BlackHoleTextService::new_for_sink(self.inner.clone());
            let sink_iface: ITfTextLayoutSink = sink.into();
            if let Ok(cookie) =
                unsafe { source.AdviseSink(&<ITfTextLayoutSink as Interface>::IID, &sink_iface) }
            {
                // 写入前复查（镜像 apply_result 的补偿式幂等）：与首次合成
                // 挂载并发时他方可能已注册，覆盖会导致其 cookie 永久泄漏，
                // 此时回退本次注册
                let rollback = {
                    let mut inner = lock_service(&self.inner);
                    if inner.layout_sink.is_none() {
                        inner.layout_sink = Some((new_ctx.clone(), cookie));
                        false
                    } else {
                        true
                    }
                };
                if rollback {
                    // COM 调用在释放 inner 锁后进行（既定模式）
                    let _ = unsafe { source.UnadviseSink(cookie) };
                }
            }
        }
    }

    /// 记录焦点文档的 context（OnPushContext 竞争跳过时在此补上），
    /// 并为新 context 重挂布局 sink：打字前的光标位置只能靠
    /// TF_LC_CHANGE → GetTextExt 路径获取。
    /// 返回 (聚焦 context, client_id) 供后续异步会话使用。
    fn record_focus_context(
        &self,
        pdocmgrfocus: Ref<'_, ITfDocumentMgr>,
    ) -> Option<(ITfContext, u32)> {
        let doc = pdocmgrfocus.to_owned()?;
        let new_ctx = unsafe { doc.GetTop() }.ok()?;
        let client_id = {
            let mut inner = lock_service(&self.inner);
            inner.context = Some(new_ctx.clone());
            // 焦点进入新文档：复位"应用不可读"粘性标记，新应用
            // 重新探测（聚焦评估/首键评估各一次，读不出则再次置位）
            inner.auto_switch_no_text = false;
            inner.client_id
        };
        self.readvise_layout_sink(&new_ctx);
        Some((new_ctx, client_id))
    }

    /// 聚焦 Show 之后发起的两个**异步**只读会话（均不取文档锁，无死锁风险）：
    ///
    /// 1) 聚焦时自动切换评估：开启"根据光标周围文本自动切换"时请求一次
    ///    异步评估，把"首键才按语境纠正模式"提前到进入编辑器时，消除
    ///    "进入时徽标显示英文、首键才切回中文"的窗口期。评估规则/门控与
    ///    首键完全一致（会话内实现）；语境未知的应用（无文本存储/虚拟化
    ///    编辑器）由会话内 context_known 门控跳过。
    /// 2) 光标补报（有系统 caret 的应用无需此会话）：WebView2/Chromium 系
    ///    应用无系统 caret，且焦点恢复（如 alt-tab 切回）不触发
    ///    TF_LC_CHANGE（布局未变），徽标会屏外停放直到点击或输入。
    ///
    /// 先读取开关并立即释放 inner 锁：guard 若作为 if 条件的临时值，其
    /// 生命周期会延长到整条 if 语句——持锁跨越 RequestEditSession（COM
    /// 调用）会阻塞竞争 ServiceInner 的键盘钩子/语言栏/daemon IPC 路径
    /// （同文件会话路径均遵守"COM 调用期间不持有 inner 锁"的纪律）。
    /// 两个会话共用聚焦 context（所有权先取出，各自克隆），均在 Show 之后
    /// 发起：评估命中时的收尾 Show、光标补报的 UpdatePosition 都不会先于
    /// 聚焦 Show 到达 UI。
    fn start_focus_async_sessions(
        &self,
        focused_ctx: Option<(ITfContext, u32)>,
        need_caret_session: bool,
    ) {
        let Some((new_ctx, client_id)) = focused_ctx else {
            return;
        };
        let auto_switch = lock_service(&self.inner).auto_switch;
        if auto_switch {
            let session = FocusAutoSwitchSession {
                inner_arc: self.inner.clone(),
                context: new_ctx.clone(),
            };
            let edit_session: ITfEditSession = session.into();
            let _ = unsafe {
                new_ctx.RequestEditSession(client_id, &edit_session, TF_ES_ASYNC | TF_ES_READ)
            };
        }
        if need_caret_session {
            let session = LayoutChangeEditSession {
                inner_arc: self.inner.clone(),
                context: new_ctx.clone(),
            };
            let edit_session: ITfEditSession = session.into();
            let _ = unsafe {
                new_ctx.RequestEditSession(client_id, &edit_session, TF_ES_ASYNC | TF_ES_READ)
            };
        }
    }

    fn on_test_key_up_body(&self, wparam: WPARAM) -> Result<BOOL> {
        let vk = VIRTUAL_KEY(wparam.0 as u16);
        debug!(
            "OnTestKeyUp: vk=0x{:04X} ctrl_held={}",
            vk.0,
            unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } < 0
        );

        // Ctrl 松开：消费进程级切换手势。与全局钩子路径（hook.rs
        // on_ctrl_released）共享同一份 pending——无论回调派发顺序与命中
        // 实例如何，同一次物理 Ctrl 只有一个路径拿到 true，杜绝双重切换。
        // - Chrome 等不把修饰键事件转发给 TSF 的应用收不到此回调，由钩子消费；
        // - 设置面板等钩子回调不可靠（安装线程无消息循环）的应用走本路径。
        if is_ctrl_key(vk) {
            if !gesture_consume_release() {
                return Ok(BOOL(0));
            }
            // 手势首次被本路径消费：翻转本实例的模式并走切换收尾。
            // 翻转目标值本身即新模式：set_english 的返回值只表示"是否发生
            // 变化"，不能当作模式值使用（误用 is_some 会恒报英文）
            let english = {
                let mut inner = lock_service(&self.inner);
                let english = !inner.mode_switch.is_english();
                inner.mode_switch.set_english(english);
                english
            };
            // 用户手动切换：即时采样当前语境建议作为锁定基线，
            // 同语境的自动建议不再撤销本次选择（陈旧基线会导致
            // 下个按键即被自动切换撤销，故必须即时采样）。
            // 采样不可得（无文本存储/会话失败）时不锁定 Neutral——
            // 该基线在任一有效建议下立即解锁、无保护作用（首键即被
            // 自动切换撤销，徽标反复取反）；改为延迟锁定（同钩子
            // 路径语义），下个实时采样点以新鲜建议锁定基线。
            if let Some(suggestion) = self.sample_current_suggestion() {
                lock_service(&self.inner).auto_mode.lock_manual(suggestion);
            } else {
                info!("manual toggle: no valid context sample, deferring manual lock");
                // 仅在自动切换开启时置位：关闭时没有评估点消费它，
                // 残留会在下次开启后被误当成新切换的基线
                let mut inner = lock_service(&self.inner);
                if inner.auto_switch {
                    inner.pending_manual_lock = true;
                }
            }
            self.on_input_mode_toggled(english);
            // 上报 daemon 持久化并更新全局状态，供其它进程同步
            self.send_ui_command(UiCommand::SetInputMode(english));
            // 必须与钩子/语言栏路径一样显式 Show 徽标：徽标显隐只由
            // Show/Hide 驱动，本路径（钩子未抢先完成切换时使用，如设置面板等
            // 无消息循环、钩子回调不可靠的宿主）漏发 Show 会让切换中英时
            // 徽标不出现。同一焦点会话内重显，取不到实时光标时沿用 UI 已记录
            // 的位置（invalidate_caret=false）
            let context = caret_context_for_show();
            self.send_ui_command(UiCommand::ShowModeIndicator {
                context,
                invalidate_caret: false,
                english: Some(english),
            });
        }
        Ok(BOOL(0))
    }
}

impl BlackHoleTextService_Impl {
    fn on_key_down_body(
        &self,
        pic: Ref<'_, ITfContext>,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Result<BOOL> {
        // 英文模式下不处理任何按键；若开启自动切换，先评估一次英→中。
        // 部分应用（如 WebView2）不调用 OnTestKeyDown 而直接调用 OnKeyDown，
        // 评估必须在此补做，否则该类应用中英→中永远不触发；命中切回中文后
        // 继续走下方中文模式流程，消费本次按键（与 OnTestKeyDown 路径语义一致）。
        {
            let inner = lock_service(&self.inner);
            if inner.mode_switch.is_english() {
                // 同一按键已在 OnTestKeyDown 评估过（时间窗内同键视为同一次按下），
                // 直接放行：部分应用对同一按键两个回调都会调用，避免双重评估
                let already_evaluated = match &inner.last_eng_eval_key {
                    Some((w, t)) => *w == wparam.0 && t.elapsed() < ENG_EVAL_DEDUP_WINDOW,
                    None => false,
                };
                drop(inner);
                let decision = self.evaluate_english_auto_switch(
                    &pic,
                    wparam,
                    lparam,
                    VIRTUAL_KEY(wparam.0 as u16),
                    already_evaluated,
                );
                if !decision.evaluate || !self.try_auto_switch_to_chinese() {
                    self.hide_indicator_on_english_input(
                        wparam,
                        lparam,
                        VIRTUAL_KEY(wparam.0 as u16),
                    );
                    return Ok(BOOL(0));
                }
            }
        }

        let cached_event = {
            let mut inner = lock_service(&self.inner);
            inner.last_key_event.take().and_then(|(cw, cl, evt)| {
                if cw.0 == wparam.0 && cl.0 == lparam.0 {
                    Some(evt)
                } else {
                    None
                }
            })
        };

        let key_event = if let Some(evt) = cached_event {
            evt
        } else {
            let vk = VIRTUAL_KEY(wparam.0 as u16);
            match virtual_key_to_key_event(vk, wparam, lparam, KeyState::Press) {
                Some(evt) => evt,
                None => return Ok(BOOL(0)),
            }
        };

        // 非合成态且非字符键时放行给应用（BOOL(0)）。合成中的 Esc 不在此放行：
        // 它会继续走编辑会话送引擎处理，引擎返回 Cancelled 后由 apply_result 取消
        // 合成并隐藏候选窗；因 Esc 已被 OnTestKeyDown 拦截而未透传给应用，焦点不转移。
        // 非合成态的 Esc 仍放行给应用（不吞掉应用自身的 Esc）。
        let composing = self.is_composing();
        if !composing && !is_input_char_event(&key_event) {
            return Ok(BOOL(0));
        }

        {
            let mut inner = lock_service(&self.inner);
            // 无条件保持 context 最新：TSF 不保证跨按键返回同一接口指针，
            // 以指针比较门控刷新会在指针不稳定时保留过期 context（导致提交/
            // 插入作用到错误上下文）。
            inner.context = pic.to_owned();
        }

        // 中文→英文自动切换标志：编辑会话内发生切换时置位（见 key_event.rs）
        let auto_switched = Arc::new(AtomicBool::new(false));
        let session = KeyHandlerEditSession {
            service: self.inner.clone(),
            key_event,
            auto_switched: auto_switched.clone(),
        };
        let edit_session: ITfEditSession = session.into();

        let inner = lock_service(&self.inner);
        let client_id = inner.client_id;
        drop(inner);

        let ctx = pic.to_owned().ok_or(E_UNEXPECTED)?;
        let hr = unsafe {
            ctx.RequestEditSession(client_id, &edit_session, TF_ES_SYNC | TF_ES_READWRITE)?
        };

        // 会话内触发了中文→英文自动切换：该按键未送入引擎，
        // 返回不消费将其放行给应用，按英文直输处理。
        if auto_switched.load(Ordering::SeqCst) {
            return Ok(BOOL(0));
        }

        if hr.is_ok() { Ok(BOOL(1)) } else { Ok(BOOL(0)) }
    }
}

// ------------------------------------------------------------------
// ITfCompositionSink
// ------------------------------------------------------------------

impl ITfCompositionSink_Impl for BlackHoleTextService_Impl {
    fn OnCompositionTerminated(
        &self,
        ecwrite: u32,
        pcomposition: Ref<'_, ITfComposition>,
    ) -> Result<()> {
        safe_com(|| self.on_composition_terminated_body(ecwrite, pcomposition.to_owned()))
    }
}

impl BlackHoleTextService_Impl {
    fn on_composition_terminated_body(
        &self,
        ecwrite: u32,
        composition_arg: Option<ITfComposition>,
    ) -> Result<()> {
        // try_lock 与下方重置段一致：本回调可能由应用在持有 TSF 内部锁时触发，
        // 阻塞等待按键路径持有的 inner 锁（其持锁跨同步 IPC）有锁序倒置风险。
        // 拿不到锁说明正有按键在处理，其自身路径会完成收尾，此处放弃。
        let Some(mut inner) = try_lock_service(&self.inner) else {
            return Ok(());
        };
        // 以"记录中是否还有合成对象"区分终止来源：本文服务自己结束合成
        // 的路径都先 take 再 EndComposition（见 commit.rs 模块级不变量），
        // 此处为 None；应用主动终止合成（点击文档其它位置等）时记录仍在，
        // 为 Some。
        //
        // 刻意不用 `no_active_composition` / `GetRange` 的"有效性"判定：
        // 本回调触发时合成已被终止，range 是否仍可查询取决于宿主实现，
        // 有效性不是可靠信号；而"记录有无"由自身路径的 take 先行保证，
        // 是确定性的判据。死合成（GetRange 失败）的记录同样在此被 take
        // 清空，与其它路径的清理时机一致。
        //
        // 外部终止后引擎仍停留在合成态，必须重置并收起候选窗——同一窗口
        // 内的点击不触发 TSF 失焦，失焦路径收不到，候选窗会一直停在屏幕上
        // （表现为"点候选窗外不关、点候选窗自己反而被失焦路径关掉"）。
        let externally_terminated = inner.composition.take().is_some();
        // 与 commit.rs 的合成结束路径保持一致，同步清空光标位置并作废缓存
        inner.last_caret_pos = None;
        inner.context_version += 1;
        let pending = inner.take_layout_sink();
        drop(inner);
        unadvise_sink_pair(pending);
        if externally_terminated {
            Self::clear_external_composition(ecwrite, composition_arg);
            Self::reset_engine_nowait_if_idle(&self.inner);
        }
        Ok(())
    }

    /// 清空被外部终止的合成文本（Esc 取消路径的一致行为）。
    ///
    /// 失焦/应用终止合成时 TSF 会把编码文本固化进文档（表现为"切走焦点后
    /// 输入框残留已打字符"），不主动清空则 Esc 与失焦行为不一致。回调自带
    /// 写 cookie（ecwrite），可在回调内直接改写合成 range，无需再请求
    /// 编辑会话（焦点通知期间 TF_ES_SYNC 会话会失败，这正是此前文本
    /// 残留的根因）。range 在终止后是否仍可查询取决于宿主实现，失败
    /// 则放弃（文本已固化为普通文本，此时清空会误删用户内容）。
    fn clear_external_composition(ecwrite: u32, composition_arg: Option<ITfComposition>) {
        if let Some(comp) = composition_arg {
            let _ = (|| -> Result<()> {
                let range = unsafe { comp.GetRange()? };
                unsafe { range.SetText(ecwrite, 0, &[])? };
                Ok(())
            })();
        }
    }

    /// 外部终止后重置引擎并收起候选窗（best-effort）。
    ///
    /// 只重置引擎并收起候选窗，不请求编辑会话：合成已被应用结束。
    /// 改用 try_lock + ResetNoWait：本回调可能由应用在持有 TSF 内部
    /// 锁时触发，阻塞 lock_service 或同步等待 daemon 应答（原
    /// send_engine_reset 经管道 read_response）会与按键路径（持 inner
    /// 锁等 TSF 锁）构成锁序倒置。拿不到锁说明按键正在处理，其自身
    /// 路径会完成重置收尾。daemon 对 ResetNoWait 的处理自带
    /// HideCandidates，无需另发（连接缺失时放弃本次重置，与钩子路径
    /// 同一取舍）。
    fn reset_engine_nowait_if_idle(inner: &Mutex<ServiceInner>) {
        if let Some(mut inner) = try_lock_service(inner) {
            BlackHoleTextService::send_engine_reset_nowait_locked(&mut inner);
        }
    }
}

// ------------------------------------------------------------------
// ITfTextLayoutSink
// ------------------------------------------------------------------

impl ITfTextLayoutSink_Impl for BlackHoleTextService_Impl {
    fn OnLayoutChange(
        &self,
        pic: Ref<'_, ITfContext>,
        lcode: TfLayoutCode,
        _pview: Ref<'_, ITfContextView>,
    ) -> Result<()> {
        safe_com(|| self.on_layout_change_body(pic, lcode))
    }
}

impl BlackHoleTextService_Impl {
    fn on_layout_change_body(&self, pic: Ref<'_, ITfContext>, lcode: TfLayoutCode) -> Result<()> {
        if lcode != TF_LC_CHANGE {
            return Ok(());
        }

        {
            // 先在锁内只取决策输入（context 是否已记录），GetFocus/GetTop
            // 等 COM 调用一律在释放 inner 锁后进行（既定模式）：虽不需要
            // 文档锁，但仍是 TSF COM 调用，若 TSF 内部重入布局/焦点通知
            // 回调，回调中的 lock_service 会与本次持有的锁形成死锁。
            // thread_mgr 仅在下方 None 分支用到，故不在此克隆（每次按键
            // 的 Some 常见路径省去一次 COM AddRef/DecRef）
            let ctx_recorded = {
                let inner = lock_service(&self.inner);
                inner.context.clone()
            };
            let current_ctx = if let Some(c) = ctx_recorded {
                Some(c)
            } else {
                // context 尚未记录（OnPushContext 竞争跳过/应用未压栈）：
                // 布局通知的 context 通常即当前焦点文档，采纳前校验其
                // 确属聚焦文档——布局事件也会为后台文档触发，盲目采纳
                // 会让 GetTextExt 跑在非聚焦文档上、把过期光标送给 UI
                let Some(pic_ctx) = pic.to_owned() else {
                    return Ok(());
                };
                let thread_mgr = {
                    let inner = lock_service(&self.inner);
                    inner.thread_mgr.clone()
                };
                let focused_top = unsafe {
                    thread_mgr
                        .as_ref()
                        .and_then(|tm| tm.GetFocus().ok())
                        .and_then(|doc| doc.GetTop().ok())
                };
                match focused_top {
                    Some(top) if top.as_raw() == pic_ctx.as_raw() => {
                        // 重新短暂加锁存储：期间可能已被 OnSetFocus 等
                        // 路径覆写，仅在仍未记录时写入，不覆盖更新的
                        // 焦点状态
                        let mut inner = lock_service(&self.inner);
                        if inner.context.is_none() {
                            inner.context = Some(pic_ctx);
                        }
                        None
                    }
                    // thread_mgr 缺失（Activate 前）时保守放行，
                    // 保持既有行为，否则徽标永远拿不到光标
                    None => {
                        let mut inner = lock_service(&self.inner);
                        if inner.context.is_none() {
                            inner.context = Some(pic_ctx);
                        }
                        None
                    }
                    _ => return Ok(()),
                }
            };
            if let Some(pic_ctx) = pic.to_owned()
                && let Some(current_ctx) = current_ctx
                && pic_ctx.as_raw() != current_ctx.as_raw()
            {
                return Ok(());
            }
        }

        // 会话携带本次布局事件的源 context：会话执行时锁内 context 可能
        // 已被 OnSetFocus/OnPushContext 等路径覆写，从锁重取会让 GetTextExt
        // 跑在错误 context 上
        let Some(ctx) = pic.to_owned() else {
            // 非编辑上下文的布局事件（pic 为 None）：无可查询布局，按回调
            // 语义成功返回（Err 会作为 HRESULT 上抛给 TSF）
            return Ok(());
        };
        let session = LayoutChangeEditSession {
            inner_arc: self.inner.clone(),
            context: ctx.clone(),
        };
        let edit_session: ITfEditSession = session.into();

        // COM 调用一律在释放 inner 锁后进行（既定模式）
        let (client_id, focus_ctx) = {
            let inner = lock_service(&self.inner);
            (inner.client_id, inner.context.clone())
        };
        // 本事件所属 context 已不是聚焦 context（被其它路径覆写）：过期
        // 布局事件，跳过，不向 UI 发送过期光标坐标
        if focus_ctx
            .as_ref()
            .is_some_and(|c| c.as_raw() != ctx.as_raw())
        {
            return Ok(());
        }

        let _ =
            unsafe { ctx.RequestEditSession(client_id, &edit_session, TF_ES_SYNC | TF_ES_READ) };

        Ok(())
    }
}

// ------------------------------------------------------------------
// ITfThreadMgrEventSink
// ------------------------------------------------------------------

impl ITfThreadMgrEventSink_Impl for BlackHoleTextService_Impl {
    fn OnInitDocumentMgr(&self, _pdocmgr: Ref<'_, ITfDocumentMgr>) -> Result<()> {
        safe_com(|| Ok(()))
    }

    fn OnUninitDocumentMgr(&self, _pdocmgr: Ref<'_, ITfDocumentMgr>) -> Result<()> {
        safe_com(|| Ok(()))
    }

    fn OnSetFocus(
        &self,
        pdocmgrfocus: Ref<'_, ITfDocumentMgr>,
        _pdocmgrprevfocus: Ref<'_, ITfDocumentMgr>,
    ) -> Result<()> {
        safe_com(|| {
            {
                let mut inner = lock_service(&self.inner);
                inner.last_caret_pos = None;
                inner.context_version += 1;
            }
            self.send_reset(false);
            // 焦点进入/离开可编辑文档驱动徽标显隐：聚焦即显示（输入前可见），
            // 焦点离开文档则隐藏。
            // 光标位置用 GetGUIThreadInfo 系统光标回退获取：纯 Win32 调用、
            // 无需文档锁（焦点通知期间请求编辑会话会死锁，见下方注释）。
            // 取不到时传 None，徽标屏外停放，待 TF_LC_CHANGE 上报后立即就位；
            // 旧窗口的光标坐标已随上方重置失效，绝不携带。
            if pdocmgrfocus.is_some() {
                // 记录焦点文档的 context（OnPushContext 竞争跳过时在此补上），
                // 并为新 context 重挂布局 sink：打字前的光标位置只能靠
                // TF_LC_CHANGE → GetTextExt 路径获取
                let focused_ctx = self.record_focus_context(pdocmgrfocus);
                // 聚焦即上报本实例当前模式：中英模式的权威是"聚焦实例的本地
                // mode_switch"——只有聚焦实例消费按键，一切模式变化也只发生
                // 在聚焦实例（按键/切换都要求焦点），因此无需从 daemon 拉取
                // 传播。模式随 Show 命令自带（english 字段），Show 的重绘必然
                // 呈现本实例的真实模式，徽标字样恒等于正在打字实例的实际行为，
                // 一致性由构造保证。
                let local_english = lock_service(&self.inner).mode_switch.is_english();
                // 光标查询一次并复用（GetGUIThreadInfo 类调用）：结果同时供
                // 日志 has_caret 与 Show 的 context 使用，避免同一聚焦内两次
                // 查询竞态窗口内结果不一致
                let caret = get_own_thread_caret_position().ok();
                info!(
                    local_english,
                    has_caret = caret.is_some(),
                    "focus in: show mode indicator (badge label follows focused instance)"
                );
                let context = caret.map(|(x, y, h)| InputContext::caret(x, y, h));
                // 取到系统 caret 与否决定是否需要异步会话补报（见下方注释），
                // 先于 Show 的 move 保存
                let need_caret_session = context.is_none();
                // 焦点会话已变更：取不到位置时必须作废旧窗口的坐标，
                // 屏外停放待新窗口的光标上报（TF_LC_CHANGE → GetTextExt）
                self.send_ui_command(UiCommand::ShowModeIndicator {
                    context,
                    invalidate_caret: true,
                    english: Some(local_english),
                });

                // WebView2/Chromium 系应用无系统 caret，上面取不到位置；而
                // 焦点恢复（如 alt-tab 切回）不触发 TF_LC_CHANGE（布局未变），
                // 徽标会屏外停放直到点击或输入。请求一次**异步**只读会话
                // 主动读选区位置补上报：不在本回调内同步取文档锁（TF_ES_SYNC
                // 在焦点通知中有死锁风险，见下方注释），会话排队后由应用在
                // 空闲时授予读锁执行。在 Show 之后发起，保证 UpdatePosition
                // 不会先于 Show 到达 UI（否则会被 invalidate_caret 作废）。
                // 两个异步只读会话共用聚焦 context（所有权先取出，各自克隆），
                // 均在 Show 之后发起：评估命中时的收尾 Show、光标补报的
                // UpdatePosition 都不会先于聚焦 Show 到达 UI
                self.start_focus_async_sessions(focused_ctx, need_caret_session);
            } else {
                // 无焦点文档：隐藏并作废光标位置（焦点已失效）
                self.send_ui_command(UiCommand::HideModeIndicator {
                    invalidate_caret: true,
                });
            }

            // 注意：不要在此请求**同步**编辑会话（即使只读 + TF_ES_SYNC）。
            // 焦点切换通知期间应用通常无法授予文档锁（MS 文档明确 TF_ES_SYNC
            // 在 OnSetFocus 中有死锁风险），Notepad 等应用会因此卡死；异步
            // 只读会话（上方 TF_ES_ASYNC 路径）不取文档锁，无此风险。输入前
            // 的光标定位依赖 OnPushContext 记录的 context：应用绘制触发
            // TF_LC_CHANGE 后，OnLayoutChange 的既有会话路径即可拿到光标。
            Ok(())
        })
    }

    fn OnPushContext(&self, pic: Ref<'_, ITfContext>) -> Result<()> {
        safe_com(|| {
            // 记录最近压栈的 context：焦点切换后 OnSetFocus/OnLayoutChange
            // 需要它请求光标读取会话（输入前定位徽标）；按键路径随后会刷新。
            // 仅在当前未记录 context 时采纳：应用可能向非聚焦文档压入
            // context（后台文档/弹出层），直接覆写会挤掉聚焦 context——后续
            // TF_LC_CHANGE 因 context 不匹配被跳过，打字前光标跟踪静默失效。
            // 非阻塞：teardown 路径持 TSF 内部锁回调，
            // 同步等本锁会锁序倒置死锁
            if let Some(c) = pic.to_owned()
                && let Some(mut inner) = try_lock_service(&self.inner)
                && inner.context.is_none()
            {
                inner.context = Some(c);
            }
            Ok(())
        })
    }

    fn OnPopContext(&self, pic: Ref<'_, ITfContext>) -> Result<()> {
        safe_com(|| {
            // 弹出的正是当前记录的 context 时清除，避免保留过期 context。
            // 非阻塞：竞争时跳过即可，按键路径会无条件刷新 context
            let popped = pic.to_owned();
            if let Some(mut inner) = try_lock_service(&self.inner)
                && let Some(popped) = popped
                && let Some(cur) = inner.context.clone()
                && popped.as_raw() == cur.as_raw()
            {
                inner.context = None;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::IpcConnection;
    use super::*;
    use crate::ipc::{
        IpcListener, IpcStream, read_request, read_response, send_request_buf, send_response_buf,
    };
    use black_hole_shared::{SchemeId, Theme};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// 每个测试用独立管道名（Named Pipe 无法匿名绑定，需唯一名称避免并行测试冲突）。
    fn unique_pipe_name() -> String {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        format!(
            r"\\.\pipe\black-hole-ime-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// 启动一个 mock daemon：循环接受连接并按帧协议响应请求。
    /// GetSettings 返回指定 english 的 Settings，其余请求返回 Ignored。
    /// english 可指定为与本地模式相反的值，使"同步不回写本地模式"的
    /// 断言能区分保持与覆盖（同值时两种行为断言结果相同，测试失效）
    fn spawn_mock_daemon(english: bool) -> String {
        let pipe_name = unique_pipe_name();
        let listener = IpcListener::bind(&pipe_name).unwrap();
        thread::spawn(move || {
            while let Ok(mut stream) = listener.accept() {
                let mut reader = stream.try_clone().unwrap();
                let mut buf = Vec::with_capacity(4096);
                loop {
                    buf.clear();
                    match read_request(&mut reader, &mut buf) {
                        Ok(req) => {
                            let resp = match req {
                                IpcRequest::GetSettings => IpcResponse::Settings {
                                    scheme_id: SchemeId::Pinyin,
                                    theme: Theme::Light,
                                    english,
                                    auto_switch: false,
                                },
                                _ => IpcResponse::Ignored,
                            };
                            if send_response_buf(&mut stream, &resp, &mut buf).is_err() {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        });
        pipe_name
    }

    /// 构造连接到 mock daemon 的 ServiceInner（模拟"连接已建立"状态）。
    fn connect_to_mock(pipe_name: &str) -> Arc<Mutex<ServiceInner>> {
        let stream = IpcStream::connect(pipe_name).unwrap();
        let mut inner = ServiceInner::new();
        inner.ipc_conn = Some(IpcConnection {
            writer: stream.try_clone().unwrap(),
            reader: stream,
            nowait_writer: None,
            resp_buf: Vec::with_capacity(4096),
            send_buf: Vec::with_capacity(4096),
        });
        Arc::new(Mutex::new(inner))
    }

    /// 模拟 try_reconnect_ipc 建立连接：仅写入 ipc_conn。
    /// 连接/重连后由调用方执行 sync_settings_from_daemon_inner——
    /// 该函数始终应用 daemon 当前中英模式，无门控。
    fn establish_connection(inner_arc: &Arc<Mutex<ServiceInner>>, pipe_name: &str) {
        let stream = IpcStream::connect(pipe_name).unwrap();
        let mut inner = inner_arc.lock().unwrap();
        inner.ipc_conn = Some(IpcConnection {
            writer: stream.try_clone().unwrap(),
            reader: stream,
            nowait_writer: None,
            resp_buf: Vec::with_capacity(4096),
            send_buf: Vec::with_capacity(4096),
        });
    }

    #[test]
    fn sync_settings_does_not_touch_local_mode() {
        // 中英模式是实例本地状态（权威为聚焦实例，聚焦/切换时上报）：
        // 设置同步只应用 scheme/theme/auto_switch，不得把 daemon 的模式
        // 覆盖到本地（mock 返回 english=true，与本地默认中文相反：若同步
        // 回写本地会变为英文，断言即失败）
        let addr = spawn_mock_daemon(true);
        let inner_arc = connect_to_mock(&addr);
        sync_settings_from_daemon_inner(&inner_arc);
        assert!(!lock_service(&inner_arc).mode_switch.is_english());
        // mock 返回 auto_switch=false：设置类字段仍应照常应用
        assert!(!lock_service(&inner_arc).auto_switch);
    }

    #[test]
    fn reconnect_sync_keeps_local_mode() {
        // 会话中重连（daemon 重启后管道断开重建）同样不回写本地模式：
        // daemon 共享状态已随重启播种回中文，若据此覆盖本地会静默重置
        // 用户当前模式；本地模式保持，由聚焦时的上报反向刷新 daemon。
        // mock 返回 english=false（中文），与本地英文相反：若同步回写本地
        // 会变为中文，断言即失败
        let addr = spawn_mock_daemon(false);
        let inner_arc = connect_to_mock(&addr);
        // 先本地切到英文（模拟用户已切换/自动切换过）
        let _ = lock_service(&inner_arc).mode_switch.set_english(true);
        sync_settings_from_daemon_inner(&inner_arc);
        assert!(lock_service(&inner_arc).mode_switch.is_english());
    }

    #[test]
    fn first_activate_failure_then_reconnect_keeps_local_mode() {
        // 首次 Activate 连接失败（daemon 未就绪）不建立连接；之后按键路径
        // 重连成功并同步设置——模式不回写，本地保持（含英文），聚焦时上报
        // 会把 daemon 共享状态纠正为本地真实值。mock 返回 english=false，
        // 与本地英文相反：若同步回写本地会变为中文，断言即失败
        let addr = spawn_mock_daemon(false);
        let inner_arc = Arc::new(Mutex::new(ServiceInner::new()));

        // 首次 Activate 失败：无连接、未同步
        assert!(lock_service(&inner_arc).ipc_conn.is_none());

        // 按键路径 try_reconnect_ipc 重连成功：建立连接
        establish_connection(&inner_arc, &addr);
        let _ = lock_service(&inner_arc).mode_switch.set_english(true);
        sync_settings_from_daemon_inner(&inner_arc);
        assert!(lock_service(&inner_arc).mode_switch.is_english());
    }

    #[test]
    fn decide_english_auto_switch_refreshes_context_when_pic_present() {
        // 场景一：pic 非空（有文档上下文的按键）→ 无条件刷新 context，
        // 且开关开启、无合成、字符输入键时评估通过
        let d = decide_english_auto_switch(
            true,  // auto_switch
            false, // has_composition
            false, // context_was_some（新实例 context 为 None）
            true,  // pic_present
            true,  // is_input_key
            false, // already_evaluated
            false, // context_unreadable
        );
        assert!(d.refresh_context, "pic 非空应刷新 context");
        assert!(d.evaluate, "全门控满足应触发评估");
    }

    #[test]
    fn decide_english_auto_switch_keeps_context_when_pic_null() {
        // 场景二：pic 为空（无文档上下文事件）→ 不刷新（保留既有有效
        // 上下文），既有 context 非空时评估仍可通过——空指针不得覆盖
        // 导致自动切换失联
        let d = decide_english_auto_switch(
            true,  // auto_switch
            false, // has_composition
            true,  // context_was_some（既有有效上下文）
            false, // pic_present（空 pic）
            true,  // is_input_key
            false, // already_evaluated
            false, // context_unreadable
        );
        assert!(!d.refresh_context, "空 pic 应保留既有 context，不刷新");
        assert!(d.evaluate, "空 pic 但既有 context 可用时仍应评估");

        // 空 pic 且无既有 context：无法评估
        let d2 = decide_english_auto_switch(true, false, false, false, true, false, false);
        assert!(!d2.evaluate, "空 pic 且无既有 context 时不得评估");
    }

    #[test]
    fn decide_english_auto_switch_dedup_window_suppresses_reeval() {
        // 场景三：同一按键已在 OnTestKeyDown 评估过（去重窗口内）→
        // OnKeyDown 收到同键不得重复评估
        let d = decide_english_auto_switch(true, false, true, true, true, true, false);
        assert!(!d.evaluate, "去重窗口内已评估的按键不得重复评估");
        // 仍应刷新 context（与 evaluate 解耦）
        assert!(d.refresh_context, "去重只抑制评估，不影响 context 刷新");

        // 去重窗口外（already_evaluated=false）恢复评估
        let d2 = decide_english_auto_switch(true, false, true, true, true, false, false);
        assert!(d2.evaluate, "去重窗口外应恢复评估");
    }

    #[test]
    fn decide_english_auto_switch_gate_conditions() {
        // 门控各条件单独不满足时均不评估：
        // 开关关闭 / 合成中 / 非字符输入键
        assert!(
            !decide_english_auto_switch(false, false, true, true, true, false, false).evaluate,
            "开关关闭不评估"
        );
        assert!(
            !decide_english_auto_switch(true, true, true, true, true, false, false).evaluate,
            "合成中不评估"
        );
        assert!(
            !decide_english_auto_switch(true, false, true, true, false, false, false).evaluate,
            "非字符输入键不评估"
        );
        assert!(
            !decide_english_auto_switch(true, false, true, true, true, false, true).evaluate,
            "应用无法取得周围文本（VSCode/Zed 类）不评估——禁用自动切换"
        );
    }

    #[test]
    fn reset_nowait_sent_and_pipe_stays_aligned() {
        // ResetNoWait 正常写出；且 daemon 对该变体不回写响应，
        // 客户端随后发 GetSettings 仍能读到 Settings——管道状态不错位
        //（若 daemon 误回写，本测试的 read_response 会读到 ResetNoWait 的
        // 多余帧或 GetSettings 的帧错位，断言即失败）
        let pipe = unique_pipe_name();
        let listener = IpcListener::bind(&pipe).unwrap();
        let (tx, rx) = mpsc::channel();
        // mock daemon：每连接独立循环；ResetNoWait 不回写，GetSettings 回 Settings
        thread::spawn(move || {
            while let Ok(mut server) = listener.accept() {
                let tx = tx.clone();
                thread::spawn(move || {
                    let mut buf = Vec::with_capacity(4096);
                    while let Ok(req) = read_request(&mut server, &mut buf) {
                        match req {
                            IpcRequest::ResetNoWait => {
                                let _ = tx.send(IpcRequest::ResetNoWait);
                                // 刻意不回写响应（与 handle_ipc_client 分发一致）
                            }
                            IpcRequest::GetSettings => {
                                let resp = IpcResponse::Settings {
                                    scheme_id: SchemeId::Pinyin,
                                    theme: Theme::Light,
                                    english: false,
                                    auto_switch: false,
                                };
                                if send_response_buf(&mut server, &resp, &mut buf).is_err() {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                });
            }
        });

        let nowait_client = IpcStream::connect(&pipe).unwrap();
        nowait_client.set_write_nowait().unwrap();
        let mut inner = ServiceInner::new();
        let main = IpcStream::connect(&pipe).unwrap();
        inner.ipc_conn = Some(IpcConnection {
            writer: main.try_clone().unwrap(),
            reader: main,
            nowait_writer: Some(nowait_client),
            resp_buf: Vec::with_capacity(4096),
            send_buf: Vec::with_capacity(4096),
        });

        BlackHoleTextService::send_engine_reset_nowait_locked(&mut inner);
        // 先确认 daemon 确实收到 ResetNoWait，再做管道对齐验证
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(IpcRequest::ResetNoWait)
        ));

        let conn = inner.ipc_conn.as_mut().unwrap();
        send_request_buf(
            &mut conn.writer,
            &IpcRequest::GetSettings,
            &mut conn.send_buf,
        )
        .unwrap();
        let resp = read_response(&mut conn.reader, &mut conn.resp_buf).unwrap();
        assert!(
            matches!(resp, IpcResponse::Settings { .. }),
            "ResetNoWait 不回写响应，GetSettings 的响应不得错位"
        );
    }
}
