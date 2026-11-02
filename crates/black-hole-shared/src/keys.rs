//! 平台无关的按键事件与修饰键状态表示。
//!
//! 平台层把 Win32/Linux 原生键值归一化为本模块的字符串形式（如
//! "ArrowDown"），引擎据此匹配设置中的按键绑定——键名因此属于对外
//! 协议的一部分，不能随意更名。
use serde::{Deserialize, Serialize};

/// 按键事件，由平台适配层解析后发送给引擎
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyEvent {
    pub key: String,
    pub modifiers: Modifiers,
    pub state: KeyState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    /// 旧版本发送方无此字段，`#[serde(default)]` 保证反序列化不失败
    #[serde(default)]
    pub capslock: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyState {
    Press,
    Release,
}
