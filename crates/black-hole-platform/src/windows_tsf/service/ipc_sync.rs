//! `BlackHoleTextService` 的 IPC 连接与 Reset 发送路径：连接/断开、UI 命令
//! 透传、引擎重置（阻塞等待与 NOWAIT 两态）及编辑会话清理请求。
//!
//! 平台约束不变：COM 调用不得在持有 `ServiceInner` 锁时进行（锁序倒置死锁）；
//! 钩子（nowait）路径不得阻塞宿主 GUI 线程。

use super::BlackHoleTextService;
use crate::ipc::{IpcRequest, read_response, send_request_buf};
use crate::windows_tsf::IpcConnection;
use crate::windows_tsf::commit::{CancelCompositionEditSession, CommitCompositionEditSession};
use crate::windows_tsf::{
    ServiceInner, ensure_ipc_connection, lock_service, send_ui_command_inner, try_lock_service,
};
use black_hole_shared::UiCommand;
use std::sync::{Arc, Mutex};
use tracing::{debug, error};
use windows::Win32::Foundation::E_UNEXPECTED;
use windows::Win32::UI::TextServices::{
    ITfContext, ITfEditSession, TF_ES_ASYNCDONTCARE, TF_ES_READWRITE, TF_ES_SYNC,
};
use windows_core::Result;

impl BlackHoleTextService {
    /// 连接 daemon IPC 服务器。
    /// 在宿主进程线程上执行（Activate），不做 sleep 重试；失败后由按键
    /// 路径经限频重连（try_reconnect_ipc）恢复，避免阻塞宿主程序。
    pub(super) fn connect_ipc(&self) -> Result<()> {
        if ensure_ipc_connection(&self.inner) {
            Ok(())
        } else {
            error!("connect_ipc: failed to connect to daemon");
            Err(E_UNEXPECTED.into())
        }
    }

    /// 断开 daemon IPC 并清理服务状态。
    pub(super) fn disconnect_ipc(&self) {
        let mut inner = lock_service(&self.inner);
        inner.ipc_conn = None;
        inner.daemon_pid = None;
        inner.composition = None;
        inner.context_version += 1;
        inner.active = false;
    }

    /// 经 IPC 向 daemon 发送 UI 命令（自动重连、失败记日志）。
    pub(super) fn send_ui_command(&self, cmd: UiCommand) {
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
    /// [`Self::send_engine_reset_ipc`]）。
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
            if let Some(ref mut conn) = inner.ipc_conn {
                Self::send_engine_reset_ipc(conn, wait_reset);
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
    pub(super) fn send_engine_reset(&self) {
        {
            let mut inner = lock_service(&self.inner);
            if let Some(ref mut conn) = inner.ipc_conn {
                Self::send_engine_reset_ipc(conn, true);
            }
        }
        self.send_ui_command(UiCommand::HideCandidates);
    }

    /// 向引擎发送 Reset（统一实现）。
    ///
    /// `wait=true`：走主连接并阻塞读取 daemon 响应，供按键等常规路径使用。
    /// `wait=false`：走专用 `PIPE_NOWAIT` 副连接只发不读（daemon 不回写响应，
    /// 见 `IpcRequest::ResetNoWait`，管道状态不会错位）。供低层鼠标钩子回调
    /// 等不可阻塞宿主 GUI 线程的路径使用：`read_response` 会阻塞到 daemon
    /// 处理完 Reset；且即使 daemon 繁忙到主管道缓冲写满，`WriteFile` 也立即
    /// 失败而非阻塞（Windows 可能因 LowLevelHooksTimeout 摘除钩子）。
    pub(super) fn send_engine_reset_ipc(conn: &mut IpcConnection, wait: bool) {
        if wait {
            let request = IpcRequest::Reset;
            let _ = send_request_buf(&mut conn.writer, &request, &mut conn.send_buf);
            let _ = read_response(&mut conn.reader, &mut conn.resp_buf);
        } else if let Some(ref mut nowait) = conn.nowait_writer {
            let request = IpcRequest::ResetNoWait;
            let _ = send_request_buf(nowait, &request, &mut conn.send_buf);
        }
    }
}
