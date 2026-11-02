//! 引擎、daemon 与 UI 之间的 IPC 命令协议。
//!
//! 命令经序列化跨进程/跨线程传递，注释重点写清各命令的时序约定与
//! 降级语义（旧版本发送方、乱序到达），这些约定无法从字段本身看出。
use serde::{Deserialize, Serialize};

use crate::candidate::{Candidate, CompletionHint, InputContext, SchemeId};
use crate::keys::KeyEvent;
use crate::settings::{CandidateWindowSettings, KeyBindings, Theme};

/// 平台适配层 → 引擎的命令
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EngineCommand {
    Key(KeyEvent),
    SetContext(InputContext),
    SelectCandidate(usize),
    SwitchScheme(SchemeId),
    /// 运行时热更新按键绑定（设置面板实时生效）
    UpdateKeyBindings(KeyBindings),
    /// LLM 整句补全结果回传引擎（daemon worker 线程 → 引擎线程），
    /// 供 Tab 提交时校验后拼入上屏文本
    UpdateCompletion(Option<CompletionHint>),
    Reset,
    /// daemon → 引擎线程：退出信号（唤醒阻塞的 recv，使引擎线程及时结束）
    Shutdown,
}

/// 引擎 → UI 的命令
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiCommand {
    ShowCandidates {
        code: String,
        candidates: Vec<Candidate>,
        selected_index: usize,
        context: InputContext,
        expanded: bool,
    },
    UpdatePosition {
        context: InputContext,
    },
    HideCandidates,
    CommitText(String),
    /// LLM 整句补全结果 → 候选窗：`code` 用于与当前编码串比对、
    /// `selected_index` 用于与当前选中项比对，避免异步结果错位显示；
    /// `None` 表示无补全（失败/超时/未启用）
    Completion {
        code: String,
        selected_index: usize,
        text: Option<String>,
    },
    /// LLM 补全请求已投递、结果未到达 → 候选窗显示等待动画；
    /// 参数语义与 `Completion` 相同，到达后（含 None）由其清除
    CompletionPending {
        code: String,
        selected_index: usize,
    },
    UpdateStatus(String),
    ShowSettings,
    SetAutoStart(bool),
    SetTheme(Theme),
    SwitchScheme(SchemeId),
    /// 中英文输入模式切换：TSF 实例切换后上报 daemon。
    /// daemon 只更新共享状态供其它进程同步，不持久化 settings.json
    /// （中英模式是运行时状态，重启后回到中文）。连接时各平台实例
    /// 直接应用 daemon 当前模式，无"连接默认中文"门控。
    SetInputMode(bool),
    /// 自动切换中英模式上报：由"根据光标周围文本自动切换"逻辑触发，
    /// daemon 处理与 SetInputMode 一致（仅更新共享状态，不持久化）。
    SetInputModeTransient(bool),
    /// 开关"根据光标周围文本自动切换中英模式"：daemon 持久化并更新共享状态，
    /// 各进程 TSF 实例获得焦点时同步（与设置面板复选框等价）。
    SetAutoSwitch(bool),
    /// daemon → 候选窗线程：热更新候选窗参数（字号、最大候选数等）
    SetCandidateWindowSettings(CandidateWindowSettings),
    /// daemon → 候选窗线程：同步"整句上屏"实际绑定的按键名，
    /// 用于首行 Tab 提示显示真实绑定而非硬编码
    SetCommitSentenceKey(String),
    /// 中英模式徽标：显示（进入可编辑焦点时，输入前即可见）。
    ///
    /// `context` 为本次取得的已知光标位置。取不到位置（`None`）的处置由
    /// `invalidate_caret` 决定：焦点会话变更时必须作废旧位置（旧窗口坐标对
    /// 新窗口无效），而同一焦点会话内的重显（切换中英）必须**沿用**已记录的
    /// 位置——否则一次没查到光标就把徽标清成"位置未知"而屏外停放，用户切换
    /// 中英时看不到任何反馈；且模式切换不产生文本变化，不会有后续光标上报
    /// 来救场（Chromium 等无系统 caret 的应用只能靠 TF_LC_CHANGE 上报位置）。
    ShowModeIndicator {
        #[serde(default)]
        context: Option<InputContext>,
        /// true = 本次 Show 伴随焦点会话变更，`context` 为 `None` 时作废旧位置
        /// （屏外停放待新位置上报）；false = 同一会话内重显，`None` 时沿用旧位置
        #[serde(default)]
        invalidate_caret: bool,
        /// 本次 Show 应呈现的中英模式：字样随命令自带（聚焦实例上报本地模式、
        /// 切换方上报新模式），不依赖"先发 SetInputMode 再发 Show"的跨命令
        /// 顺序，Show 的重绘必然呈现命令声明的模式。
        /// `None` = 发送方为旧版本（不含该字段，TSF DLL 滚动升级窗口）：
        /// UI 维持现有字样（旧版平台仍发送 SetInputMode 驱动字样），
        /// Show 仅负责显隐。
        #[serde(default)]
        english: Option<bool>,
    },
    /// 中英模式徽标：隐藏。
    /// `invalidate_caret` 为 true 表示焦点已失效（焦点离开文档/TIP 停用），
    /// 需同时作废已记录的光标位置——防止后续模式同步命令在旧窗口的过期
    /// 光标位置重新显示徽标；英文直输等"当前焦点仍在输入"的隐藏传 false，
    /// 保留位置供切换中英时在原光标处重显。
    HideModeIndicator {
        #[serde(default)]
        invalidate_caret: bool,
    },
    Exit,
}
