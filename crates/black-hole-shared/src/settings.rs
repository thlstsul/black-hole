//! 持久化设置（settings.json）与 daemon 运行时共享状态的定义。
//!
//! 持久化项新增字段必须 `#[serde(default)]` 兼容旧配置文件；运行时
//! `RuntimeSettings` 不落盘，由 daemon 持有并经 IPC 供各平台实例同步。
use serde::{Deserialize, Serialize};

use crate::candidate::SchemeId;

/// 应用设置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub theme: Theme,
    pub default_scheme: SchemeId,
    pub candidate_window: CandidateWindowSettings,
    pub key_bindings: KeyBindings,
    /// 是否开机自启动（登录时自动运行守护进程）
    #[serde(default)]
    pub auto_start: bool,
    /// 是否根据光标周围文本自动切换中英模式（默认关闭，需用户显式开启）
    #[serde(default)]
    pub auto_switch_mode: bool,
    /// LLM 整句补全设置（默认关闭，需用户显式开启）
    #[serde(default)]
    pub llm_completion: LlmCompletionSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            default_scheme: SchemeId::Pinyin,
            candidate_window: CandidateWindowSettings::default(),
            key_bindings: KeyBindings::default(),
            auto_start: false,
            auto_switch_mode: false,
            llm_completion: LlmCompletionSettings::default(),
        }
    }
}

/// LLM 整句补全设置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmCompletionSettings {
    /// 是否启用整句补全（默认关闭；内容会发送到 endpoint，需用户知情）
    #[serde(default)]
    pub enabled: bool,
    /// OpenAI 兼容补全端点，如 <http://127.0.0.1:11434/v1/chat/completions>
    #[serde(default = "default_llm_endpoint")]
    pub endpoint: String,
    /// 模型名，如 qwen2.5:1.5b
    #[serde(default = "default_llm_model")]
    pub model: String,
    /// API Key（本地模型可为空，云端服务必填）
    #[serde(default)]
    pub api_key: String,
    /// 单次补全最大 token 数。推理模型（如 deepseek-reasoner / v4-flash）
    /// 会先消耗 token 做推理，32 常被推理耗尽导致 content 为空，默认放宽
    #[serde(default = "default_llm_max_tokens")]
    pub max_tokens: u32,
    /// 采样温度
    #[serde(default = "default_llm_temperature")]
    pub temperature: f32,
    /// 请求超时（毫秒）。云端 LLM（如 DeepSeek）推理耗时可能数秒，默认放宽到 15s
    #[serde(default = "default_llm_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_llm_endpoint() -> String {
    "http://127.0.0.1:11434/v1/chat/completions".to_string()
}

fn default_llm_model() -> String {
    "qwen2.5:1.5b".to_string()
}

fn default_llm_max_tokens() -> u32 {
    256
}

fn default_llm_temperature() -> f32 {
    0.7
}

fn default_llm_timeout_ms() -> u64 {
    15000
}

impl Default for LlmCompletionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_llm_endpoint(),
            model: default_llm_model(),
            api_key: String::new(),
            max_tokens: default_llm_max_tokens(),
            temperature: default_llm_temperature(),
            timeout_ms: default_llm_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Theme {
    Light,
    Dark,
    System,
}

/// daemon 运行时共享状态（非持久化设置项）：
/// 方案 / 主题 / 中英模式 / 自动切换开关。
/// 由 daemon 持有并在 dispatch / 热更新时同步更新，平台线程通过
/// IPC GetSettings 读取；中英模式启动播种为中文（重启后回到中文），
/// 会话内由 SetInputMode/SetInputModeTransient 更新、供跨进程同步。
/// 连接时平台实例直接应用 daemon 当前模式（含会话内英文），
/// 无"连接默认中文"门控。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeSettings {
    pub scheme_id: SchemeId,
    pub theme: Theme,
    /// true=英文，false=中文
    pub english: bool,
    /// "根据光标周围文本自动切换中英模式"开关
    pub auto_switch: bool,
}

impl RuntimeSettings {
    /// 以指定方案/主题构造，中英模式播种为中文（运行时状态，重启回中文）。
    pub fn new(scheme_id: SchemeId, theme: Theme) -> Self {
        Self {
            scheme_id,
            theme,
            english: false,
            auto_switch: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateWindowSettings {
    pub font_size: u32,
    pub max_candidates: usize,
    pub width: u32,
    pub item_height: u32,
}

impl Default for CandidateWindowSettings {
    fn default() -> Self {
        Self {
            font_size: 14,
            max_candidates: 9,
            width: 320,
            item_height: 32,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBindings {
    pub next_candidate: String,
    pub prev_candidate: String,
    pub commit: String,
    pub cancel: String,
    pub switch_scheme: String,
    /// 整句上屏（LLM 补全时 Tab 提交选中词+补全；无补全时回退为仅提交选中词）
    #[serde(default = "default_commit_sentence")]
    pub commit_sentence: String,
}

fn default_commit_sentence() -> String {
    "Tab".to_string()
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            next_candidate: "ArrowDown".to_string(),
            prev_candidate: "ArrowUp".to_string(),
            commit: "Space".to_string(),
            cancel: "Escape".to_string(),
            switch_scheme: "Ctrl+Shift+F12".to_string(),
            commit_sentence: default_commit_sentence(),
        }
    }
}
