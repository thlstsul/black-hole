//! `BlackHoleTextService` 的焦点生命周期：Activate/Deactivate、ITfKeyEventSink
//! 的焦点回调与 ITfThreadMgrEventSink（文档焦点进入/离开）。
//!
//! 平台约束：焦点切换通知期间禁止请求 `TF_ES_SYNC` 编辑会话（MS 文档明确有
//! 死锁风险），光标补报一律走 `TF_ES_ASYNC` 只读会话。

use crate::windows_tsf::auto_switch::FocusAutoSwitchSession;
use crate::windows_tsf::caret::{LayoutChangeEditSession, get_own_thread_caret_position};
use crate::windows_tsf::hook::{clear_foreground_thread, register_service, set_foreground_thread};
use crate::windows_tsf::langbar::BlackHoleLangBarItem;
use crate::windows_tsf::{lock_service, safe_com, try_lock_service};
use black_hole_shared::{InputContext, UiCommand};
use tracing::{info, warn};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::TextServices::{
    ITfContext, ITfDocumentMgr, ITfEditSession, ITfKeyEventSink, ITfKeystrokeMgr, ITfLangBarItem,
    ITfLangBarItemMgr, ITfSource, ITfTextInputProcessor_Impl, ITfThreadMgr, ITfThreadMgrEventSink,
    ITfThreadMgrEventSink_Impl, TF_ES_ASYNC, TF_ES_READ,
};
use windows_core::{BOOL, Interface, Ref, Result};

use super::{BlackHoleTextService, BlackHoleTextService_Impl};

impl ITfTextInputProcessor_Impl for BlackHoleTextService_Impl {
    fn Activate(&self, ptim: Ref<'_, ITfThreadMgr>, tid: u32) -> Result<()> {
        safe_com(|| self.activate_body(ptim, tid))
    }

    fn Deactivate(&self) -> Result<()> {
        safe_com(|| self.deactivate_body())
    }
}

impl BlackHoleTextService_Impl {
    fn activate_body(&self, ptim: Ref<'_, ITfThreadMgr>, tid: u32) -> windows_core::Result<()> {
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
    fn deactivate_body(&self) -> windows_core::Result<()> {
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
        crate::windows_tsf::hook::unregister_service(unsafe { GetCurrentThreadId() });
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

impl BlackHoleTextService_Impl {
    pub(super) fn on_set_focus_body(&self, fforeground: BOOL) -> Result<()> {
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

    pub(super) fn record_focus_context(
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
}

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
                    english: local_english,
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
