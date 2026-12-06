//! `BlackHoleTextService` 的布局通知：ITfTextLayoutSink 回调、布局 sink 重挂
//! 与光标补报会话的发起。
//!
//! 平台约束：布局回调中先在锁内取决策输入，GetFocus/GetTop 等 COM 调用一律
//! 在释放 `ServiceInner` 锁后进行（锁序倒置死锁防护，既定模式）。

use super::{BlackHoleTextService, BlackHoleTextService_Impl};
use crate::windows_tsf::caret::LayoutChangeEditSession;
use crate::windows_tsf::{lock_service, safe_com};
use windows::Win32::UI::TextServices::{
    ITfContext, ITfContextView, ITfEditSession, ITfSource, ITfTextLayoutSink,
    ITfTextLayoutSink_Impl, TF_ES_READ, TF_ES_SYNC, TF_LC_CHANGE, TfLayoutCode,
};
use windows_core::{Interface, Ref, Result};

impl BlackHoleTextService_Impl {
    /// 为新聚焦的 context 重新挂载布局通知（ITfTextLayoutSink）。
    ///
    /// 布局 sink 按 context 注册（commit.rs 在首次合成时挂载），切换窗口后
    /// 新 context 上没有 sink，打字前收不到 TF_LC_CHANGE、拿不到光标位置
    /// （Chromium 系应用无系统 caret，GetGUIThreadInfo 回退也失败，徽标屏外
    /// 停放）。AdviseSink/UnadviseSink 不需要文档锁，可在焦点通知中
    /// 安全调用；COM 调用一律在释放 inner 锁后进行（既定模式）。
    pub(super) fn readvise_layout_sink(&self, new_ctx: &ITfContext) {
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
}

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
