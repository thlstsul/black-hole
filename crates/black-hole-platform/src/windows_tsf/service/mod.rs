//! TSF 文本服务对象（`BlackHoleTextService`）：Activate/Deactivate 与按键、合成、布局、线程管理器事件四类 sink 回调的实现。
//!
//! 平台约束：回调在宿主线程上持 TSF 内部锁运行，COM 调用不得在持有 `ServiceInner`
//! 锁时进行（锁序倒置死锁）；OnSetFocus 期间禁止请求 `TF_ES_SYNC` 编辑会话（MS 文档
//! 明确有死锁风险），光标补报一律走 `TF_ES_ASYNC` 只读会话。

use super::super::ipc::{IpcRequest, IpcResponse, read_response, send_request_buf};
use super::auto_switch::{
    AutoSwitchEditSession, EnglishEvalDecision, SuggestionReadSession, apply_auto_mode_toggle,
    decide_english_auto_switch, is_input_char_event,
};
use super::caret::get_caret_position_via_gui_thread_info;
use super::dll_release;
use super::key_event::virtual_key_to_key_event;
use super::{ServiceInner, lock_service, locked};
use black_hole_shared::{InputContext, KeyState, ModeSuggestion};
use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Variant::{VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_I4};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_RCONTROL,
};
use windows::Win32::UI::TextServices::{
    GUID_COMPARTMENT_KEYBOARD_INPUTMODE_CONVERSION, GUID_COMPARTMENT_KEYBOARD_OPENCLOSE,
    ITfCompartmentMgr, ITfCompositionSink, ITfContext, ITfEditSession, ITfKeyEventSink,
    ITfTextInputProcessor, ITfTextLayoutSink, ITfThreadMgrEventSink,
    TF_CONVERSIONMODE_ALPHANUMERIC, TF_CONVERSIONMODE_NATIVE, TF_ES_READ, TF_ES_SYNC, TF_LBI_ICON,
};
use windows_core::{Interface, Ref, implement};

// 按职责拆分的子模块：service 本体只保留结构体装配、模式切换收尾与设置同步
mod focus;
mod ipc_sync;
mod key_events;
mod layout;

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

    /// 向 daemon 查询当前的 scheme、theme、全局中英模式和自动切换开关，
    /// 并更新 ServiceInner，使托盘菜单能勾选正确的选项、跨进程（管理员/普通）
    /// 保持中英模式一致、自动切换开关设置热生效。
    /// 始终同步 daemon 的方案/主题/自动切换开关（不含中英模式：模式权威
    /// 为实例本地 mode_switch，见 sync_settings_from_daemon_inner）。
    pub(super) fn sync_settings_from_daemon(&self) {
        sync_settings_from_daemon_inner(&self.inner);
    }

    pub(super) fn is_composing(&self) -> bool {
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
    pub(super) fn try_auto_switch_to_chinese(&self) -> bool {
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
    pub(super) fn evaluate_english_auto_switch(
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
    pub(super) fn sample_current_suggestion(&self) -> Option<ModeSuggestion> {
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
    pub(super) fn on_input_mode_toggled(&self, english: bool) {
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
    pub(super) fn sync_input_mode_compartments(&self, english: bool) {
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
pub(super) fn caret_context_for_show() -> Option<InputContext> {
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

pub(super) fn is_ctrl_key(vk: VIRTUAL_KEY) -> bool {
    vk == VK_CONTROL || vk == VK_LCONTROL || vk == VK_RCONTROL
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

        if let Some(ref mut conn) = inner.ipc_conn {
            BlackHoleTextService::send_engine_reset_ipc(conn, false);
        }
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
