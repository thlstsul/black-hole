//! `BlackHoleTextService` 的按键处理：ITfKeyEventSink 回调（OnTestKeyDown/
//! OnKeyDown 等主体）、中英自动切换评估的触发点与 ITfCompositionSink
//! （外部终止合成的清理）。
//!
//! 平台约束：按键路径持 `ServiceInner` 锁跨同步 IPC，其它回调（钩子、
//! CompositionTerminated）必须 try_lock 或先释放锁再调 COM。

use super::{BlackHoleTextService, BlackHoleTextService_Impl};
use crate::windows_tsf::auto_switch::{ENG_EVAL_DEDUP_WINDOW, is_input_char_event};
use crate::windows_tsf::key_event::{KeyHandlerEditSession, virtual_key_to_key_event};
use crate::windows_tsf::{
    ServiceInner, gesture_consume_release, gesture_ctrl_pressed, gesture_other_key_pressed,
    lock_service, safe_com, try_lock_service, unadvise_sink_pair,
};
use black_hole_shared::{KeyState, UiCommand};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tracing::{debug, info};
use windows::Win32::Foundation::{E_UNEXPECTED, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL};
use windows::Win32::UI::TextServices::{
    ITfComposition, ITfCompositionSink_Impl, ITfContext, ITfEditSession, ITfKeyEventSink_Impl,
    TF_ES_READWRITE, TF_ES_SYNC,
};
use windows_core::{BOOL, GUID, Ref, Result};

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

// 引用 service/mod.rs 中的私有辅助（同 crate 内父子模块经 pub(super) 可见）
use super::{caret_context_for_show, is_ctrl_key};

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
                english,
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
        if let Some(mut inner) = try_lock_service(inner)
            && let Some(ref mut conn) = inner.ipc_conn
        {
            BlackHoleTextService::send_engine_reset_ipc(conn, false);
        }
    }
}
