/// 中英文输入模式切换状态机（Ctrl 键触发）
///
/// 按下 Ctrl 时标记切换候选；按住 Ctrl 期间按下任意其他键则取消候选；
/// 松开 Ctrl 时若候选仍有效则切换模式。由平台层持有并驱动，
/// 模式状态保留在平台层（不经过引擎），英文模式下平台层直接放行按键。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InputModeSwitch {
    english: bool,
    ctrl_pending: bool,
}

impl InputModeSwitch {
    /// 当前是否为英文输入模式
    pub fn is_english(&self) -> bool {
        self.english
    }

    /// Ctrl 键按下
    pub fn ctrl_pressed(&mut self) {
        self.ctrl_pending = true;
    }

    /// 其他键按下；`ctrl_held` 表示 Ctrl 仍处于按住状态
    pub fn other_key_pressed(&mut self, ctrl_held: bool) {
        if ctrl_held {
            self.ctrl_pending = false;
        }
    }

    /// Ctrl 键松开；返回 `Some(english)` 表示发生了模式切换
    pub fn ctrl_released(&mut self) -> Option<bool> {
        if self.ctrl_pending {
            self.ctrl_pending = false;
            self.english = !self.english;
            Some(self.english)
        } else {
            None
        }
    }

    /// 直接设置模式（如系统面板点击属性触发）；
    /// 返回 `Some(english)` 表示发生了模式切换
    pub fn set_english(&mut self, english: bool) -> Option<bool> {
        self.ctrl_pending = false;
        if self.english != english {
            self.english = english;
            Some(english)
        } else {
            None
        }
    }
}

/// 语境输入模式建议：根据光标周围文本推断。
///
/// [`suggest_input_mode`] 的返回值。英文/中文为强信号；数字与无信号
/// 都是"不动作"的中立结果，但语义不同——数字语境（[`ModeSuggestion::DigitsOnly`]）
/// 中英文输入都会出现，任何模式下都不触发自动切换；纯无信号
/// （[`ModeSuggestion::Neutral`]，空白文档/读取失败等）在英文模式下
/// 默认回切中文，避免自动切换产生的英文状态"粘住"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModeSuggestion {
    /// 英文强信号：光标周围最近的强信号字符是 ASCII 字母
    English,
    /// 中文强信号：光标周围最近的强信号字符是 CJK 字符或中文标点
    Chinese,
    /// 数字弱中性：扫描路径上出现过 ASCII 数字但无强信号。
    /// 数字不认定为英文，也不触发英→中默认回切——用户在英文模式下
    /// 输入 `123` 不应被切回中文。
    DigitsOnly,
    /// 无信号：空白/无上下文/文本读取失败。英文模式下默认回切中文
    /// （见 [`AutoModeSwitch::evaluate`]）。作为 Default 对应"无采样"
    /// 语境（与旧 Option<bool> 的 None 语义一致）。
    #[default]
    Neutral,
}

/// 根据光标周围文本推断目标输入模式。
///
/// 前文从末尾向前逐字符扫描，跳过 Unicode 空白、ASCII 标点与 ASCII 数字
/// （数字中性：中英文语境都会出现，不构成切换信号），命中的第一个强信号
/// 字符决定结果：ASCII 字母 → [`ModeSuggestion::English`]；CJK 字符或中文
/// 标点 → [`ModeSuggestion::Chinese`]；其它字符（如 emoji、其它文字）视为
/// 中性继续向前。前文无强信号时，再对后文从头向后做同样扫描；均无强信号
/// 时，任一侧扫描路径上出现过数字则返回 [`ModeSuggestion::DigitsOnly`]，
/// 否则返回 [`ModeSuggestion::Neutral`]。
pub fn suggest_input_mode(preceding: Option<&str>, following: Option<&str>) -> ModeSuggestion {
    let preceding_result = preceding.map_or(ModeSuggestion::Neutral, |text| {
        scan_mode_signal(text.chars().rev())
    });
    match preceding_result {
        ModeSuggestion::English | ModeSuggestion::Chinese => preceding_result,
        // 前文无强信号：后文从头扫描，强信号优先于前文的数字弱中性
        _ => {
            let following_result = following.map_or(ModeSuggestion::Neutral, |text| {
                scan_mode_signal(text.chars())
            });
            match following_result {
                ModeSuggestion::English | ModeSuggestion::Chinese => following_result,
                _ => {
                    if preceding_result == ModeSuggestion::DigitsOnly
                        || following_result == ModeSuggestion::DigitsOnly
                    {
                        ModeSuggestion::DigitsOnly
                    } else {
                        ModeSuggestion::Neutral
                    }
                }
            }
        }
    }
}

/// 逐字符扫描强信号：ASCII 字母 → 英文；CJK 字符/中文标点 → 中文；
/// 空白与 ASCII 标点跳过；ASCII 数字记录为弱中性后继续扫描。
/// 扫描结束仍无强信号时：路径上出现过数字 → DigitsOnly，否则 Neutral。
fn scan_mode_signal(chars: impl Iterator<Item = char>) -> ModeSuggestion {
    let mut saw_digit = false;
    for ch in chars {
        if ch.is_whitespace() || ch.is_ascii_punctuation() {
            continue;
        }
        if ch.is_ascii_digit() {
            saw_digit = true;
            continue;
        }
        if ch.is_ascii_alphabetic() {
            return ModeSuggestion::English;
        }
        if is_cjk_or_zh_punct(ch) {
            return ModeSuggestion::Chinese;
        }
        // 中性字符：继续扫描
    }
    if saw_digit {
        ModeSuggestion::DigitsOnly
    } else {
        ModeSuggestion::Neutral
    }
}

/// 是否 CJK 字符或中文标点（全角字符）
fn is_cjk_or_zh_punct(ch: char) -> bool {
    matches!(ch,
        '\u{4E00}'..='\u{9FFF}'      // CJK 统一表意文字
        | '\u{3400}'..='\u{4DBF}'    // CJK 统一表意文字扩展 A
        | '\u{F900}'..='\u{FAFF}'    // CJK 兼容表意文字
        | '\u{3000}'..='\u{303F}'    // CJK 符号和标点
        | '\u{FF00}'..='\u{FFEF}') // 全角字符
}

/// 根据光标周围文本自动切换中英模式的状态机。
///
/// 配合 [`ModeSuggestion`] 使用：平台层在语境变化时调用 `evaluate`，
/// 返回 Some(target) 表示应自动切换；用户手动切换后调用 `lock_manual`
/// 并传入手动切换时刻评估的当前语境建议作为锁定基线，锁定期间同语境的
/// 建议不再撤销用户选择，语境变化后自动解锁、恢复自动切换。
/// 临时英文/原样上屏英文编码后调用 `suppress_next_zh_to_en`，仅抑制
/// 紧随其后的一次中→英自动切换（单次抑制，不产生持久锁定）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AutoModeSwitch {
    /// None=未锁定；Some(b)=已锁定，b 为锁定时语境基线
    locked_baseline: Option<ModeSuggestion>,
    /// 单次抑制标志：置位后下一次"中文模式 + 英文建议"的中→英评估被吞掉
    /// 一次并自动复位
    suppress_zh_to_en_once: bool,
}

impl AutoModeSwitch {
    /// 评估一次建议；返回 Some(target) 表示应自动切换到 target（true=英文）。
    pub fn evaluate(&mut self, suggestion: ModeSuggestion, current_english: bool) -> Option<bool> {
        // 已锁定：语境未变（建议等于基线）则保持锁定不动作（抑制标志不被
        // 无效评估消费）；语境已变则解除锁定，继续向下正常评估。
        if let Some(baseline) = self.locked_baseline {
            if suggestion == baseline {
                return None;
            }
            self.locked_baseline = None;
        }
        // 单次抑制：临时英文/原样上屏英文编码后，上屏文本本身使语境变为
        // 英文，紧随其后的首次中→英评估应被吞掉（否则用户刚起的拼音合成
        // 会在首键就被拉进英文模式直输）。仅在真正吞掉一次中→英切换时
        // 消费复位；语境明确变为中文时提前解除（抑制已无意义）。
        if self.suppress_zh_to_en_once {
            match suggestion {
                ModeSuggestion::English if !current_english => {
                    self.suppress_zh_to_en_once = false;
                    return None;
                }
                ModeSuggestion::Chinese => self.suppress_zh_to_en_once = false,
                _ => {}
            }
        }
        match suggestion {
            ModeSuggestion::English if !current_english => Some(true),
            ModeSuggestion::Chinese if current_english => Some(false),
            // 纯无信号（空白文档、新文件、文本读取失败等中立语境）：当前为
            // 英文时默认回到中文，避免自动切换产生的英文状态在中立语境
            // "粘住"（表现为新开文档/切换进程后默认英文）。手动 Ctrl 切到
            // 英文由 lock_manual 锁定保护；数字语境（DigitsOnly）是弱中性，
            // 中英文输入都会出现，不受此规则影响——英文模式下输入 `123`
            // 不应被切回中文。
            ModeSuggestion::Neutral if current_english => Some(false),
            _ => None,
        }
    }

    /// 用户手动切换后调用：以手动切换时刻评估的当前语境建议作为锁定基线。
    /// 必须即时采样传入（而非复用旧评估结果），否则用户移动到其它语境后
    /// 手动切换会以陈旧基线锁定，下个按键即被自动切换撤销。
    /// 手动锁定覆盖单次抑制（用户明确的选择优先于上屏抑制）。
    pub fn lock_manual(&mut self, current_suggestion: ModeSuggestion) {
        self.locked_baseline = Some(current_suggestion);
        self.suppress_zh_to_en_once = false;
    }

    /// 临时英文 / 中文模式下原样上屏英文编码（Enter / 无候选 Space）结束后
    /// 调用：仅抑制紧随其后的一次中→英自动切换。上屏的英文文本会使语境
    /// 立即变为英文，若无抑制，用户敲下的下一个字母会在合成开始前触发
    /// 中→英自动切换、被拉进英文模式直输。单次抑制而非持久锁定——持久
    /// 锁定在英文语境（如 IDE）持续存在时会吞掉后续所有自动切换。
    pub fn suppress_next_zh_to_en(&mut self) {
        self.suppress_zh_to_en_once = true;
    }
}
