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
        #[serde(default)]
        english: bool,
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

#[cfg(test)]
mod tests {
    //! 契约 round-trip 测试：每个命令必须能经 IPC 线上格式
    //! （`rmp_serde::Serializer::new` 编码 + `from_slice` 解码，与
    //! black-hole-platform 的 ipc.rs 完全一致）无损往返。
    //!
    //! 新增命令变体时在此补一条用例；漏掉的命令会在下一次
    //! `cargo test -p black-hole-shared` 时由编译穷尽性检查暴露
    //! （`all_variants_covered` 强制 match 不允许通配）。

    use std::fmt::Debug;

    use serde::de::DeserializeOwned;

    use super::*;
    use crate::keys::{KeyState, Modifiers};

    /// 与 ipc.rs 的 write_frame_buf / read_frame 相同的编解码路径
    fn round_trip<T>(value: &T)
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let bytes =
            rmp_serde::to_vec(value).unwrap_or_else(|e| panic!("serialize {value:?} failed: {e}"));
        let decoded: T = rmp_serde::from_slice(&bytes)
            .unwrap_or_else(|e| panic!("deserialize {} failed: {e}", hex(&bytes)));
        assert_eq!(value, &decoded, "round-trip mismatch");
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn candidate(text: &str) -> Candidate {
        Candidate {
            text: text.to_string(),
            comment: Some("注释".to_string()),
            score: 42,
        }
    }

    fn key_event() -> KeyEvent {
        KeyEvent {
            key: "ArrowDown".to_string(),
            modifiers: Modifiers {
                shift: false,
                ctrl: true,
                alt: false,
                meta: false,
                capslock: false,
            },
            state: KeyState::Press,
        }
    }

    fn key_bindings() -> KeyBindings {
        KeyBindings {
            next_candidate: "ArrowDown".to_string(),
            prev_candidate: "ArrowUp".to_string(),
            commit: "Space".to_string(),
            cancel: "Escape".to_string(),
            switch_scheme: "Ctrl+Shift+F12".to_string(),
            commit_sentence: "Tab".to_string(),
        }
    }

    fn candidate_window_settings() -> CandidateWindowSettings {
        CandidateWindowSettings {
            font_size: 16,
            max_candidates: 5,
            width: 400,
            item_height: 36,
        }
    }

    #[test]
    fn engine_command_round_trip() {
        let commands = vec![
            EngineCommand::Key(key_event()),
            EngineCommand::SetContext(InputContext::caret(10, 20, 30)),
            EngineCommand::SelectCandidate(3),
            EngineCommand::SwitchScheme(SchemeId::Shuangpin),
            EngineCommand::UpdateKeyBindings(key_bindings()),
            EngineCommand::UpdateCompletion(Some(CompletionHint {
                code: "wo".to_string(),
                selected_index: 1,
                text: "们好".to_string(),
            })),
            EngineCommand::UpdateCompletion(None),
            EngineCommand::Reset,
            EngineCommand::Shutdown,
        ];
        // 穷尽性守卫：新增变体时此 match 编译报错，提示补 round-trip 用例
        for cmd in &commands {
            match cmd {
                EngineCommand::Key(_) => {}
                EngineCommand::SetContext(_) => {}
                EngineCommand::SelectCandidate(_) => {}
                EngineCommand::SwitchScheme(_) => {}
                EngineCommand::UpdateKeyBindings(_) => {}
                EngineCommand::UpdateCompletion(_) => {}
                EngineCommand::Reset => {}
                EngineCommand::Shutdown => {}
            }
            round_trip(cmd);
        }
    }

    #[test]
    fn ui_command_round_trip() {
        let commands = vec![
            UiCommand::ShowCandidates {
                code: "nihao".to_string(),
                candidates: vec![candidate("你好"), candidate("尼浩")],
                selected_index: 1,
                context: InputContext::caret(1, 2, 3),
                expanded: true,
            },
            UiCommand::UpdatePosition {
                context: InputContext::caret(4, 5, 6),
            },
            UiCommand::HideCandidates,
            UiCommand::CommitText("上屏文本".to_string()),
            UiCommand::Completion {
                code: "wo".to_string(),
                selected_index: 0,
                text: Some("我们".to_string()),
            },
            UiCommand::Completion {
                code: "wo".to_string(),
                selected_index: 0,
                text: None,
            },
            UiCommand::CompletionPending {
                code: "wo".to_string(),
                selected_index: 2,
            },
            UiCommand::UpdateStatus("状态".to_string()),
            UiCommand::ShowSettings,
            UiCommand::SetAutoStart(true),
            UiCommand::SetTheme(Theme::Dark),
            UiCommand::SwitchScheme(SchemeId::Pinyin),
            UiCommand::SetInputMode(true),
            UiCommand::SetInputModeTransient(false),
            UiCommand::SetAutoSwitch(true),
            UiCommand::SetCandidateWindowSettings(candidate_window_settings()),
            UiCommand::SetCommitSentenceKey("Tab".to_string()),
            UiCommand::ShowModeIndicator {
                context: Some(InputContext::caret(7, 8, 9)),
                invalidate_caret: false,
                english: true,
            },
            UiCommand::ShowModeIndicator {
                context: None,
                invalidate_caret: true,
                english: false,
            },
            UiCommand::HideModeIndicator {
                invalidate_caret: true,
            },
            UiCommand::Exit,
        ];
        // 穷尽性守卫：新增变体时此 match 编译报错，提示补 round-trip 用例
        for cmd in &commands {
            match cmd {
                UiCommand::ShowCandidates { .. } => {}
                UiCommand::UpdatePosition { .. } => {}
                UiCommand::HideCandidates => {}
                UiCommand::CommitText(_) => {}
                UiCommand::Completion { .. } => {}
                UiCommand::CompletionPending { .. } => {}
                UiCommand::UpdateStatus(_) => {}
                UiCommand::ShowSettings => {}
                UiCommand::SetAutoStart(_) => {}
                UiCommand::SetTheme(_) => {}
                UiCommand::SwitchScheme(_) => {}
                UiCommand::SetInputMode(_) => {}
                UiCommand::SetInputModeTransient(_) => {}
                UiCommand::SetAutoSwitch(_) => {}
                UiCommand::SetCandidateWindowSettings(_) => {}
                UiCommand::SetCommitSentenceKey(_) => {}
                UiCommand::ShowModeIndicator { .. } => {}
                UiCommand::HideModeIndicator { .. } => {}
                UiCommand::Exit => {}
            }
            round_trip(cmd);
        }
    }
}
