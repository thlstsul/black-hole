//! 把引擎返回的 `SchemeResult` 落到 TSF 文档与候选窗：合成、上屏、取消与光标收尾。
//!
//! 文档写入都在调用方已进入的编辑会话（`ec`）内进行——TSF 禁止会话外改文档；
//! 写入后必须显式重设选区，否则部分文本存储（如记事本的 RichEdit）不跟踪早先
//! 设置的选区端点，光标会停在新文本之前。收尾还要反注册 layout sink 并补报光标。
//!
//! **不变量**：凡是结束本服务自己持有的合成，**必须先
//! `ServiceInner::composition.take()` 再调用 `EndComposition`**。TSF 会在
//! `EndComposition` 内部回调 `OnCompositionTerminated`，而该回调以"记录中
//! 是否还有合成对象"区分自身收尾与应用主动终止（见 service.rs 的
//! `on_composition_terminated_body`）：记录已置空 → 自身收尾，不重置引擎；
//! 记录仍在 → 应用主动终止，需重置引擎并收起候选窗。漏掉 take 会让自身收尾
//! 被误判为外部终止，触发多余的引擎 Reset 与候选窗 Hide。

use super::caret::{get_candidate_position, report_caret_after_composition_end};
use super::service::BlackHoleTextService;
use super::{ServiceInner, lock_service, safe_com, send_ui_command_inner, unadvise_sink_pair};
use black_hole_shared::{InputContext, SchemeResult, UiCommand};
use std::mem;
use std::slice;
use std::sync::{Arc, Mutex};
use windows::Win32::UI::TextServices::{
    ITfCompositionSink, ITfContext, ITfContextComposition, ITfEditSession, ITfEditSession_Impl,
    ITfInsertAtSelection, ITfRange, ITfSource, ITfTextLayoutSink, TF_AE_NONE, TF_ANCHOR_END,
    TF_ES_READWRITE, TF_ES_SYNC, TF_IAS_QUERYONLY, TF_SELECTION, TF_SELECTIONSTYLE,
};
use windows_core::{BOOL, Interface, Result, implement};

/// 把选区（插入光标）折叠到 `range` 末尾。
///
/// 文本写入后必须显式重设选区：TSF 规范上 range 会随 `SetText` 自动增长，
/// 但部分文本存储（如记事本使用的 RichEdit）不会跟踪更早设置的选区端点，
/// 光标会停留在新写入文本之前。每处写入文本后调用本函数，保证光标始终位于
/// 已输入内容之后，与应用实现无关。
fn set_caret_to_range_end(ec: u32, ctx: &ITfContext, range: &ITfRange) {
    let Ok(caret) = (unsafe { range.Clone() }) else {
        return;
    };
    let _ = unsafe { caret.Collapse(ec, TF_ANCHOR_END) };
    let mut sel = TF_SELECTION {
        range: mem::ManuallyDrop::new(Some(caret)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_NONE,
            fInterimChar: BOOL(0),
        },
    };
    let _ = unsafe { ctx.SetSelection(ec, slice::from_ref(&sel)) };
    let _ = unsafe { mem::ManuallyDrop::take(&mut sel.range) };
}

/// 把引擎结果应用到 TSF 文档与候选窗；必须在调用方已进入的编辑会话（`ec`）内调用。
pub(crate) fn apply_result(
    inner_arc: Arc<Mutex<ServiceInner>>,
    ec: u32,
    ctx: &ITfContext,
    result: &SchemeResult,
) -> Result<()> {
    match result {
        SchemeResult::Composing {
            code,
            candidates,
            selected_index,
            expanded,
        } => {
            let need_start = {
                let mut inner = lock_service(&inner_arc);
                match &inner.composition {
                    None => true,
                    Some(c) => {
                        let valid = unsafe { c.GetRange().is_ok() };
                        if !valid {
                            inner.composition = None;
                            inner.context_version += 1;
                        }
                        !valid
                    }
                }
            };
            if need_start {
                {
                    let mut inner = lock_service(&inner_arc);
                    // 合成开始：文本/光标状态不可靠，一并清空光标位置并作废缓存
                    inner.last_caret_pos = None;
                    inner.context_version += 1;
                }

                let insert: ITfInsertAtSelection = ctx.cast()?;
                let range = unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[])? };
                let ctx_comp: ITfContextComposition = ctx.cast()?;
                let sink = BlackHoleTextService::new_for_sink(inner_arc.clone());
                let sink_iface: ITfCompositionSink = sink.into();
                let comp = unsafe { ctx_comp.StartComposition(ec, &range, &sink_iface)? };

                {
                    let mut inner = lock_service(&inner_arc);
                    inner.composition = Some(comp);
                    inner.context_version += 1;
                }

                {
                    // 幂等挂载（补偿式）：仅当已注册 sink 属于同一 context 时跳过；
                    // 属于其它 context（前一文档残留）时先反注册旧配对再挂载——
                    // cookie 与 context 绑定，直接跳过会让新 context 收不到
                    // TF_LC_CHANGE、光标跟踪静默失效。
                    // 反注册打回"判定时捕获的精确 (context, cookie)"而非
                    // 当前存储值：即便 readvise_layout_sink 在判定与卸载
                    // 之间已为聚焦 context 换挂新 sink，卸载的也只是旧
                    // cookie（误打已卸载 cookie 仅返回错误，无副作用），
                    // 不会误删新注册；存储清除仅限配对仍相同时执行
                    let stale_pair = {
                        let inner = lock_service(&inner_arc);
                        inner
                            .layout_sink
                            .as_ref()
                            .map(|(c, ck)| (c.clone(), *ck))
                            .filter(|(c, _)| c.as_raw() != ctx.as_raw())
                    };
                    if let Some((stale_ctx, stale_cookie)) = stale_pair {
                        if let Ok(source) = stale_ctx.cast::<ITfSource>() {
                            let _ = unsafe { source.UnadviseSink(stale_cookie) };
                        }
                        let mut inner = lock_service(&inner_arc);
                        if let Some((c, ck)) = &inner.layout_sink
                            && c.as_raw() == stale_ctx.as_raw()
                            && *ck == stale_cookie
                        {
                            inner.layout_sink = None;
                        }
                    }
                    let already_advised = lock_service(&inner_arc).layout_sink.is_some();
                    if !already_advised {
                        // 先取 source：AdviseSink 与竞态回退共用，回退路径
                        // 不再二次 cast（cast 失败会泄漏已注册的 cookie）
                        if let Ok(source) = ctx.cast::<ITfSource>() {
                            let sink = BlackHoleTextService::new_for_sink(inner_arc.clone());
                            let sink_iface: ITfTextLayoutSink = sink.into();
                            if let Ok(cookie) = unsafe {
                                source
                                    .AdviseSink(&<ITfTextLayoutSink as Interface>::IID, &sink_iface)
                            } {
                                // 记入配对存储（写入前复查：他方可能已注册）
                                let rollback = {
                                    let mut inner = lock_service(&inner_arc);
                                    if inner.layout_sink.is_none() {
                                        inner.layout_sink = Some((ctx.clone(), cookie));
                                        false
                                    } else {
                                        true
                                    }
                                };
                                if rollback {
                                    // 他方（readvise_layout_sink）已注册：回退本次注册。
                                    // COM 调用在释放 inner 锁后进行（既定模式）
                                    let _ = unsafe { source.UnadviseSink(cookie) };
                                }
                            }
                        }
                    }
                }

                // 光标位置在下方写入编码后由 set_caret_to_range_end 统一设置，
                // 此处无需先设一次空选区（合成串为空时随后即结束合成）。
            }

            if code.is_empty() {
                let composition = {
                    let mut inner = lock_service(&inner_arc);
                    // 清空合成：文本已变化，一并清空光标位置并作废缓存。
                    // take 先行再 EndComposition（见模块级不变量）
                    inner.last_caret_pos = None;
                    inner.context_version += 1;
                    inner.composition.take()
                };
                if let Some(composition) = composition {
                    let _ = unsafe { composition.EndComposition(ec) };
                    // 选区仍留在原位：补报当前光标，徽标后续 Show 不沿用合成起点
                    report_caret_after_composition_end(ec, ctx, &inner_arc);
                }
                return Ok(());
            }

            let range = {
                let inner = lock_service(&inner_arc);
                inner
                    .composition
                    .as_ref()
                    .map(|c| unsafe { c.GetRange() })
                    .transpose()?
            };
            if let Some(range) = range {
                let text: Vec<u16> = code.encode_utf16().collect();
                unsafe { range.SetText(ec, 0, &text)? };
                set_caret_to_range_end(ec, ctx, &range);
            }

            // 候选窗锚点：合成期间固定取合成串起点（见 get_candidate_position），
            // 使窗口不随编码增长而移动；取不到时退回缓存位置
            // （get_caret_position 内部已含 GUI 线程光标兜底）。
            let (composition, cached_caret) = {
                let inner = lock_service(&inner_arc);
                (inner.composition.clone(), inner.last_caret_pos)
            };
            let caret_pos = get_candidate_position(ec, ctx, composition.as_ref())
                .ok()
                .or(cached_caret);

            if let Some((caret_x, caret_y, caret_h)) = caret_pos {
                let mut inner = lock_service(&inner_arc);
                inner.last_caret_pos = Some((caret_x, caret_y, caret_h));
                drop(inner);
                let context = InputContext::caret(caret_x, caret_y, caret_h);
                let cmd = UiCommand::ShowCandidates {
                    code: code.clone(),
                    candidates: candidates.clone(),
                    selected_index: *selected_index,
                    context,
                    expanded: *expanded,
                };
                send_ui_command_inner(&inner_arc, cmd);
            }
        }
        SchemeResult::Committed {
            text,
            temporary_english,
        } => {
            // 临时英文/原样上屏英文编码结束上屏后，抑制紧随其后的一次中→英
            // 自动切换：上屏文本立即使语境变为英文，若无抑制，用户敲下的下
            // 一个字母会在合成开始前被中→英自动切换拉进英文模式直输（临时
            // 英文/原样上屏的本意是停留在中文模式、随时再弹英文）。
            // 用单次抑制而非持久锁定——持久锁定在英文语境（如 IDE）持续存在
            // 时会吞掉后续所有自动切换，使功能整体失效。
            // 仅在自动切换开启时武装：开关关闭期间 evaluate 不会被调用，
            // 抑制标志无法被消费，武装会产生滞留状态（日后开启自动切换时
            // 误吞一次无关的切换评估）。
            // 与取 composition 共用一次加锁（suppress_next_zh_to_en 是纯字段写）。
            // take 先行再 EndComposition（见模块级不变量）
            let composition = {
                let mut inner = lock_service(&inner_arc);
                if *temporary_english && inner.auto_switch {
                    inner.auto_mode.suppress_next_zh_to_en();
                }
                inner.composition.take()
            };

            let Some(composition) = composition else {
                let _ = (|| -> Result<()> {
                    let insert: ITfInsertAtSelection = ctx.cast()?;
                    let utf16: Vec<u16> = text.encode_utf16().collect();
                    // 使用 QUERYONLY 获取插入点 range（避免 NOQUERY 返回空指针导致 Drop 时崩溃）
                    let range = unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[])? };
                    unsafe { range.SetText(ec, 0, &utf16)? };
                    // 数字/符号等无合成直插路径同样需把光标移到插入文本末尾
                    set_caret_to_range_end(ec, ctx, &range);
                    Ok(())
                })();
                // 直插文本（无合成）：文档已变化，作废缓存
                let mut inner = lock_service(&inner_arc);
                inner.last_caret_pos = None;
                inner.context_version += 1;
                drop(inner);
                // 选区已由 set_caret_to_range_end 落到插入文本末尾：补报当前光标
                report_caret_after_composition_end(ec, ctx, &inner_arc);
                return Ok(());
            };

            let _ = (|| -> Result<()> {
                let range = unsafe { composition.GetRange()? };
                let utf16: Vec<u16> = text.encode_utf16().collect();
                unsafe { range.SetText(ec, 0, &utf16)? };
                let _ = unsafe { composition.EndComposition(ec) };
                set_caret_to_range_end(ec, ctx, &range);
                Ok(())
            })();
            let pending = {
                let mut inner = lock_service(&inner_arc);
                inner.last_caret_pos = None;
                inner.context_version += 1;
                inner.take_layout_sink()
            };
            unadvise_sink_pair(pending);
            // 选区已由 set_caret_to_range_end 落到插入文本末尾：补报当前光标
            report_caret_after_composition_end(ec, ctx, &inner_arc);
        }
        SchemeResult::Cancelled => {
            // 取消输入（Esc / cancel 绑定）：结束进行中的合成（清空行内编码）
            // 并隐藏候选窗。复用 CancelCompositionEditSession 的收尾（清空文本、
            // EndComposition、作废光标缓存、取消布局订阅），与 OnSetFocus 失焦
            // 取消路径一致。引擎侧已重置编码；此处只需收尾 TSF 合成 + 通知 UI。
            // 由于 Esc 已被 OnTestKeyDown 拦截（不透传给应用），焦点不转移，
            // 候选窗不会被系统失焦路径收起，隐藏由本分支显式发出。
            let (ctx, client_id) = {
                let inner = lock_service(&inner_arc);
                (inner.context.clone(), inner.client_id)
            };
            if let Some(ctx) = ctx {
                let edit_session: ITfEditSession = CancelCompositionEditSession {
                    inner_arc: inner_arc.clone(),
                }
                .into();
                let _ = unsafe {
                    ctx.RequestEditSession(client_id, &edit_session, TF_ES_SYNC | TF_ES_READWRITE)
                };
            }
            send_ui_command_inner(&inner_arc, UiCommand::HideCandidates);
        }
        SchemeResult::Ignored => {}
    }

    Ok(())
}

// ------------------------------------------------------------------
// 合成收尾编辑会话：上屏（保留文本）与取消（清空文本）
// ------------------------------------------------------------------

/// 结束进行中的 composition，但保留已输入文本（相当于上屏），
/// 用于切换到英文模式时保留输入框中的内容。
#[implement(ITfEditSession)]
pub(crate) struct CommitCompositionEditSession {
    pub(crate) inner_arc: Arc<Mutex<ServiceInner>>,
}

impl ITfEditSession_Impl for CommitCompositionEditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        safe_com(|| self.do_edit_session_body(ec))
    }
}

impl CommitCompositionEditSession_Impl {
    fn do_edit_session_body(&self, ec: u32) -> Result<()> {
        // 先取出合成对象再结束合成：OnCompositionTerminated 以"记录中是否
        // 还有合成对象"区分自身收尾与应用主动终止（见 service.rs），自身
        // 结束的路径必须先置空，避免被误判为外部终止而重复重置引擎
        let (composition, ctx) = {
            let mut inner = lock_service(&self.inner_arc);
            (inner.composition.take(), inner.context.clone())
        };

        if let Some(comp) = composition {
            let _ = (|| -> Result<()> {
                let Some(ctx) = ctx.as_ref() else {
                    return Ok(());
                };
                let range = unsafe { comp.GetRange()? };
                let _ = unsafe { comp.EndComposition(ec) };

                let Ok(collapsed) = (unsafe { range.Clone() }) else {
                    return Ok(());
                };
                let _ = unsafe { collapsed.Collapse(ec, TF_ANCHOR_END) };
                let mut sel = TF_SELECTION {
                    range: mem::ManuallyDrop::new(Some(collapsed)),
                    style: TF_SELECTIONSTYLE {
                        ase: TF_AE_NONE,
                        fInterimChar: BOOL(0),
                    },
                };
                let _ = unsafe { ctx.SetSelection(ec, slice::from_ref(&sel)) };
                let _ = unsafe { mem::ManuallyDrop::take(&mut sel.range) };
                Ok(())
            })();

            let pending = lock_service(&self.inner_arc).clear_composition();
            unadvise_sink_pair(pending);
            // 选区已由 SetSelection 落到保留文本末尾：补报当前光标
            if let Some(ctx) = ctx.as_ref() {
                report_caret_after_composition_end(ec, ctx, &self.inner_arc);
            }
        }

        Ok(())
    }
}

/// 取消进行中的 composition 并清空已输入文本（Esc / 失焦路径）。
///
/// 与 [`CommitCompositionEditSession`] 的差别是丢弃编码而非保留上屏；
/// 两者收尾步骤相同（结束合成、反注册 layout sink、补报光标）。
#[implement(ITfEditSession)]
pub(crate) struct CancelCompositionEditSession {
    pub(crate) inner_arc: Arc<Mutex<ServiceInner>>,
}

impl ITfEditSession_Impl for CancelCompositionEditSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        safe_com(|| self.do_edit_session_body(ec))
    }
}

impl CancelCompositionEditSession_Impl {
    fn do_edit_session_body(&self, ec: u32) -> Result<()> {
        // 取 composition 与 context：补报光标需要 context（守卫 + 查询），
        // layout sink 的反注册由 clear_composition 返回的配对
        // （unadvise_sink_pair）在锁外完成。
        // 先取出再结束合成：OnCompositionTerminated 以"记录中是否还有合成
        // 对象"区分自身收尾与应用主动终止（见 service.rs）
        let (composition, ctx) = {
            let mut inner = lock_service(&self.inner_arc);
            (inner.composition.take(), inner.context.clone())
        };

        if let Some(comp) = composition {
            let _ = (|| -> Result<()> {
                let range = unsafe { comp.GetRange()? };
                unsafe { range.SetText(ec, 0, &[])? };
                let _ = unsafe { comp.EndComposition(ec) };
                Ok(())
            })();

            let pending = lock_service(&self.inner_arc).clear_composition();
            unadvise_sink_pair(pending);
            // 取消后选区回到原位：补报当前光标，徽标不沿用合成起点
            if let Some(ctx) = ctx.as_ref() {
                report_caret_after_composition_end(ec, ctx, &self.inner_arc);
            }
        }

        Ok(())
    }
}
