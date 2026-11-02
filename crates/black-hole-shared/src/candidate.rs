//! 引擎与 UI 之间传递的输入数据结构：候选词、输入上下文与方案结果。
//!
//! 全部经 IPC 序列化传输；新增字段必须加 `#[serde(default)]` 以兼容
//! TSF DLL 等组件滚动升级时的旧版本发送方。

use serde::{Deserialize, Serialize};

/// 单个候选词
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub text: String,
    pub comment: Option<String>,
    pub score: i64,
}

/// 整句补全提示（LLM 异步返回后回传给引擎，Tab 提交时校验使用）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionHint {
    /// 发起请求时的编码串（如拼音 "wo"），用于校验结果是否仍匹配当前输入
    pub code: String,
    /// 发起请求时选中的候选索引
    pub selected_index: usize,
    /// 完整补全文本（不含选中词本身）
    pub text: String,
}

impl CompletionHint {
    /// 校验该补全是否仍适用于当前输入状态
    pub fn matches(&self, code: &str, selected_index: usize) -> bool {
        self.code == code && self.selected_index == selected_index
    }
}

/// 输入上下文（如当前应用、光标位置等）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InputContext {
    pub caret_x: i32,
    pub caret_y: i32,
    pub caret_h: i32,
    /// 光标前的文本（当前输入位置之前的已上屏内容），用于整句补全的上下文。
    /// 平台层尽力读取，读取失败或不可用时为 None。
    #[serde(default)]
    pub preceding_text: Option<String>,
    /// 光标后的文本（当前输入位置之后的内容），可选项，多数场景为 None。
    #[serde(default)]
    pub following_text: Option<String>,
}

impl InputContext {
    /// 便捷构造：仅定位信息，无周围文本
    pub fn caret(caret_x: i32, caret_y: i32, caret_h: i32) -> Self {
        Self {
            caret_x,
            caret_y,
            caret_h,
            preceding_text: None,
            following_text: None,
        }
    }
}

/// 输入方案标识
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SchemeId {
    Pinyin,
    Shuangpin,
}

/// 引擎返回给 UI 的结果
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchemeResult {
    Composing {
        /// 当前编码串（如拼音 "zhongwen"）
        code: String,
        /// 候选列表
        candidates: Vec<Candidate>,
        /// 当前选中的候选索引
        selected_index: usize,
        /// 候选窗是否展开为完整列表
        expanded: bool,
    },
    Committed {
        text: String,
        /// 本次上屏是否为"临时英文"性质：包括临时英文模式（按住 Shift/CapsLock
        /// 输入的英文）的结束上屏，以及中文模式下原样上屏英文编码（Enter /
        /// 无候选 Space，上屏文本为键盘输入的 ASCII 串）。为 true 时，平台层
        /// 在英文语境下应锁定自动切换，避免上屏后立即被自动切换拉回英文/中文。
        temporary_english: bool,
    },
    /// 用户取消输入（Esc / cancel 绑定）：平台层须结束进行中的合成（清空
    /// 行内编码）并隐藏候选窗，同时消费该按键（不透传给宿主应用，避免
    /// 焦点转移导致候选窗被系统收起）。
    Cancelled,
    Ignored,
}

impl SchemeResult {
    /// 仅在 `Composing` 状态下有编码；上屏/取消/忽略已无编码可展示
    pub fn code(&self) -> Option<&str> {
        match self {
            SchemeResult::Composing { code, .. } => Some(code),
            _ => None,
        }
    }
}
