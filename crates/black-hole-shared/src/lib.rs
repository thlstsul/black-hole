//! 输入法各进程与模块共享的数据类型、IPC 协议和状态机定义。
//!
//! 本 crate 被引擎、daemon、平台适配层（含 TSF DLL）与 UI 同时依赖，
//! 因此落到这里的类型必须可序列化，且字段语义变更要兼容滚动升级
//! （新增字段一律 `#[serde(default)]`）。

use std::any::Any;

mod candidate;
pub mod candidate_layout;
mod commands;
mod keys;
mod mode_switch;
mod settings;

pub use candidate::{Candidate, CompletionHint, InputContext, SchemeId, SchemeResult};
pub use commands::{EngineCommand, UiCommand};
pub use keys::{KeyEvent, KeyState, Modifiers};
pub use mode_switch::{AutoModeSwitch, InputModeSwitch, ModeSuggestion, suggest_input_mode};
pub use settings::{
    CandidateWindowSettings, KeyBindings, LlmCompletionSettings, RuntimeSettings, Settings, Theme,
};

/// 提取 panic payload 的可打印内容（供各进程 panic 防护统一使用）
pub fn panic_payload_text(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_press_release_toggles_mode() {
        let mut sw = InputModeSwitch::default();
        assert!(!sw.is_english());

        sw.ctrl_pressed();
        assert_eq!(sw.ctrl_released(), Some(true));
        assert!(sw.is_english());

        sw.ctrl_pressed();
        assert_eq!(sw.ctrl_released(), Some(false));
        assert!(!sw.is_english());
    }

    #[test]
    fn ctrl_combo_does_not_toggle() {
        let mut sw = InputModeSwitch::default();

        // Ctrl+C：按住 Ctrl 期间按下其他键，松开 Ctrl 不应切换
        sw.ctrl_pressed();
        sw.other_key_pressed(true);
        assert_eq!(sw.ctrl_released(), None);
        assert!(!sw.is_english());

        // Ctrl+Shift（系统切换布局快捷键）同样不应触发切换
        sw.ctrl_pressed();
        sw.other_key_pressed(true);
        assert_eq!(sw.ctrl_released(), None);
        assert!(!sw.is_english());
    }

    #[test]
    fn other_key_without_ctrl_does_not_affect_pending_toggle() {
        let mut sw = InputModeSwitch::default();

        // 未按住 Ctrl 时的普通按键不影响状态
        sw.other_key_pressed(false);
        sw.ctrl_pressed();
        assert_eq!(sw.ctrl_released(), Some(true));
    }

    #[test]
    fn release_without_press_does_not_toggle() {
        let mut sw = InputModeSwitch::default();
        assert_eq!(sw.ctrl_released(), None);
        assert!(!sw.is_english());
    }

    #[test]
    fn set_english_reports_only_actual_changes() {
        let mut sw = InputModeSwitch::default();

        // 与当前模式相同则不产生切换
        assert_eq!(sw.set_english(false), None);
        // 切换到英文并清除 Ctrl 候选状态
        sw.ctrl_pressed();
        assert_eq!(sw.set_english(true), Some(true));
        assert!(sw.is_english());
        assert_eq!(sw.ctrl_released(), None);
        // 切回中文
        assert_eq!(sw.set_english(false), Some(false));
        assert!(!sw.is_english());
    }

    // ------------------------------------------------------------------
    // 防双切协调逻辑：全局钩子（WH_KEYBOARD_LL）与 TSF 路径（OnTestKeyUp）
    // 共用同一 InputModeSwitch，配合 hook_toggled 抑制标志保证
    // "每次 Ctrl 松开恰好一次切换"。以下测试用局部变量模拟 hook_toggled
    // 标志的消费顺序（对应 hook.rs 的 on_ctrl_released 与 service.rs 的
    // OnTestKeyUp），钉住单切换不变量。
    // ------------------------------------------------------------------

    /// 模拟 hook.rs on_ctrl_released：消费候选，切换成功则置位抑制标志。
    fn hook_release(sw: &mut InputModeSwitch, hook_toggled: &mut bool) -> Option<bool> {
        let toggled = sw.ctrl_released();
        if toggled.is_some() {
            *hook_toggled = true;
        }
        toggled
    }

    /// 模拟 service.rs OnTestKeyUp：钩子已切换则跳过，否则由 TSF 路径切换。
    fn tsf_keyup(sw: &mut InputModeSwitch, hook_toggled: &mut bool) -> Option<bool> {
        if *hook_toggled {
            *hook_toggled = false;
            None
        } else {
            sw.ctrl_released()
        }
    }

    #[test]
    fn hook_consumes_then_tsf_skips_single_toggle() {
        let mut sw = InputModeSwitch::default();
        let mut hook_toggled = false;

        // Ctrl 按下：两条路径都标记候选（幂等）
        sw.ctrl_pressed();
        sw.ctrl_pressed();

        // Ctrl 松开：低层钩子先于 TSF 回调，钩子路径消费候选并置位标志
        assert_eq!(hook_release(&mut sw, &mut hook_toggled), Some(true));
        assert!(hook_toggled);

        // TSF OnTestKeyUp 看到 hook_toggled，跳过，不再切换
        assert_eq!(tsf_keyup(&mut sw, &mut hook_toggled), None);
        assert!(!hook_toggled);
        // 恰好一次切换（英文）
        assert!(sw.is_english());

        // 完整往返：再次 Ctrl 周期后应回到中文
        sw.ctrl_pressed();
        hook_toggled = false;
        assert_eq!(hook_release(&mut sw, &mut hook_toggled), Some(false));
        assert_eq!(tsf_keyup(&mut sw, &mut hook_toggled), None);
        assert!(!sw.is_english());
    }

    #[test]
    fn tsf_consumes_then_hook_sees_none_single_toggle() {
        let mut sw = InputModeSwitch::default();
        let mut hook_toggled = false;

        // Ctrl 按下
        sw.ctrl_pressed();

        // Ctrl 松开：TSF 路径先执行（标志为 false），由 TSF 消费并切换
        assert_eq!(tsf_keyup(&mut sw, &mut hook_toggled), Some(true));
        assert!(!hook_toggled);

        // 钩子随后执行：候选已被消费，返回 None，不置位标志、不重复切换
        assert_eq!(hook_release(&mut sw, &mut hook_toggled), None);
        assert!(!hook_toggled);
        assert!(sw.is_english());
    }

    #[test]
    fn hook_toggle_without_tsf_keyup_resets_on_next_press() {
        let mut sw = InputModeSwitch::default();
        let mut hook_toggled = false;

        // Chrome 等场景：TSF 收不到修饰键松开，仅钩子路径收到事件
        sw.ctrl_pressed();
        assert_eq!(hook_release(&mut sw, &mut hook_toggled), Some(true));
        // 无 TSF keyup 来消费标志，hook_toggled 残留为 true
        assert!(hook_toggled);

        // 新一轮 Ctrl 按下：OnTestKeyDown / on_ctrl_pressed 重置标志，
        // 避免残留标志抑制本次合法切换
        sw.ctrl_pressed();
        hook_toggled = false;

        // 新一轮 Ctrl 松开：TSF 路径正常切换回中文
        assert_eq!(tsf_keyup(&mut sw, &mut hook_toggled), Some(false));
        assert!(!sw.is_english());
    }

    #[test]
    fn stale_flag_does_not_suppress_next_toggle() {
        let mut sw = InputModeSwitch::default();
        // 模拟残留的陈旧标志（钩子切换后 TSF 从未收到 keyup 消费标志）
        let mut hook_toggled = true;

        // 新一轮 Ctrl 按下必须重置标志（service.rs OnTestKeyDown 与
        // hook.rs on_ctrl_pressed 都会执行此重置）
        sw.ctrl_pressed();
        assert!(hook_toggled); // 确认残留标志确实存在，随后被按下路径重置
        hook_toggled = false;

        // 松开时 TSF 路径应正常切换，而不是被陈旧标志吞掉
        assert_eq!(tsf_keyup(&mut sw, &mut hook_toggled), Some(true));
        assert!(sw.is_english());
    }

    // ------------------------------------------------------------------
    // 根据光标周围文本推断输入模式（suggest_input_mode）
    // ------------------------------------------------------------------

    #[test]
    fn suggest_preceding_chinese_returns_chinese() {
        assert_eq!(
            suggest_input_mode(Some("你好"), None),
            ModeSuggestion::Chinese
        );
    }

    #[test]
    fn suggest_preceding_english_trailing_space_returns_english() {
        // 末尾空格跳过，命中 'd' → 英文
        assert_eq!(
            suggest_input_mode(Some("hello world "), None),
            ModeSuggestion::English
        );
    }

    #[test]
    fn suggest_preceding_chinese_punct_returns_chinese() {
        // 中文标点（全角逗号）是中文信号
        assert_eq!(
            suggest_input_mode(Some("你好，"), None),
            ModeSuggestion::Chinese
        );
    }

    #[test]
    fn suggest_blank_preceding_falls_back_to_following() {
        // 前文仅空白无信号，扫描后文命中英文
        assert_eq!(
            suggest_input_mode(Some("   "), Some("abc")),
            ModeSuggestion::English
        );
    }

    #[test]
    fn suggest_no_signal_returns_none() {
        assert_eq!(suggest_input_mode(None, None), ModeSuggestion::Neutral);
        assert_eq!(
            suggest_input_mode(Some("  \t "), None),
            ModeSuggestion::Neutral
        );
        assert_eq!(
            suggest_input_mode(Some(" "), Some("  ")),
            ModeSuggestion::Neutral
        );
    }

    #[test]
    fn suggest_preceding_alnum_returns_english() {
        // 从末尾向前扫：数字中性跳过，命中 'c'（字母）→ 英文
        assert_eq!(
            suggest_input_mode(Some("abc123"), None),
            ModeSuggestion::English
        );
    }

    #[test]
    fn suggest_preceding_digits_only_is_neutral() {
        // 纯数字无强信号 → DigitsOnly（数字不认定为英文，不触发切换）
        assert_eq!(
            suggest_input_mode(Some("123"), None),
            ModeSuggestion::DigitsOnly
        );
        assert_eq!(
            suggest_input_mode(Some(" 42 "), None),
            ModeSuggestion::DigitsOnly
        );
    }

    #[test]
    fn suggest_digits_skip_to_chinese_signal() {
        // 数字跳过后命中 CJK → 中文（数字不吞掉中文信号）
        assert_eq!(
            suggest_input_mode(Some("章节3"), None),
            ModeSuggestion::Chinese
        );
    }

    #[test]
    fn suggest_digits_before_following_signal() {
        // 前文纯数字（弱中性）、后文命中字母：强信号优先于数字弱中性
        assert_eq!(
            suggest_input_mode(Some("123"), Some("abc")),
            ModeSuggestion::English
        );
        // 两侧都只有数字：DigitsOnly
        assert_eq!(
            suggest_input_mode(Some("12"), Some("34")),
            ModeSuggestion::DigitsOnly
        );
    }

    #[test]
    fn suggest_preceding_mixed_chinese_returns_chinese() {
        // 从末尾向前扫：空格跳过，命中 '章'（CJK）→ 中文
        assert_eq!(
            suggest_input_mode(Some("第 3 章 "), None),
            ModeSuggestion::Chinese
        );
    }

    #[test]
    fn suggest_neutral_chars_are_skipped() {
        // 末尾空格跳过、emoji 中性跳过，命中 'o' → 英文
        assert_eq!(
            suggest_input_mode(Some("hello 🎉 "), None),
            ModeSuggestion::English
        );
    }

    // ------------------------------------------------------------------
    // 自动切换状态机（AutoModeSwitch）
    // ------------------------------------------------------------------

    #[test]
    fn auto_unlocked_switches_on_different_suggestion() {
        let mut sw = AutoModeSwitch::default();
        // 建议与当前不同 → 自动切换
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, true), Some(false));
        // 建议与当前相同 → 不动作
        assert_eq!(sw.evaluate(ModeSuggestion::English, true), None);
        // 数字弱中性 / 无信号且当前为中文 → 不动作
        assert_eq!(sw.evaluate(ModeSuggestion::DigitsOnly, false), None);
        assert_eq!(sw.evaluate(ModeSuggestion::Neutral, false), None);
    }

    #[test]
    fn auto_digits_only_never_switches() {
        let mut sw = AutoModeSwitch::default();
        // 数字弱中性在英文模式下不触发英→中默认回切（用户输入 123 不被打断）
        assert_eq!(sw.evaluate(ModeSuggestion::DigitsOnly, true), None);
        // 中文模式下也不触发中→英切换（数字不认定为英文）
        assert_eq!(sw.evaluate(ModeSuggestion::DigitsOnly, false), None);
    }

    #[test]
    fn auto_manual_lock_blocks_same_context_and_unlocks_on_change() {
        let mut sw = AutoModeSwitch::default();

        // 用户在英文语境（建议=英文，当前已是英文）下手动切换
        assert_eq!(sw.evaluate(ModeSuggestion::English, true), None);
        sw.lock_manual(ModeSuggestion::English);

        // 锁定生效：同语境建议不再撤销用户选择（当前中文也不自动切回英文）
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), None);

        // 语境变化（建议变为中文）→ 解锁；建议与当前相同，不动作
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, false), None);

        // 已解锁：恢复自动切换
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));
    }

    #[test]
    fn auto_no_signal_defaults_back_to_chinese_when_english() {
        let mut sw = AutoModeSwitch::default();
        // 中立语境（无信号）且当前为英文 → 默认回到中文
        assert_eq!(sw.evaluate(ModeSuggestion::Neutral, true), Some(false));
        // 中立语境且当前为中文 → 保持中文不动作
        assert_eq!(sw.evaluate(ModeSuggestion::Neutral, false), None);
    }

    #[test]
    fn auto_suppress_only_first_zh_to_en_after_commit() {
        let mut sw = AutoModeSwitch::default();

        // 上屏英文编码后置位单次抑制：紧随其后的首次中→英评估被吞掉
        sw.suppress_next_zh_to_en();
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), None);

        // 抑制已消费（单次）：后续中→英自动切换恢复正常
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));

        // 再上屏一次：再次抑制一次，之后恢复
        sw.suppress_next_zh_to_en();
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), None);
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));
    }

    #[test]
    fn auto_suppress_cleared_on_manual_lock_and_chinese_context() {
        let mut sw = AutoModeSwitch::default();

        // 置位抑制后语境变为中文：抑制提前解除（已无意义）
        sw.suppress_next_zh_to_en();
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, false), None);
        // 解除后中→英自动切换不再受影响
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));

        // 置位抑制后用户手动切换：手动锁定覆盖抑制
        sw.suppress_next_zh_to_en();
        sw.lock_manual(ModeSuggestion::English);
        // 锁定生效（同语境建议不动作），且抑制已被清除：
        // 语境变化解锁后立即恢复自动切换
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), None);
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, false), None);
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));
    }

    #[test]
    fn auto_suppress_keeps_manual_lock_behavior() {
        let mut sw = AutoModeSwitch::default();

        // 手动锁定与单次抑制并存：手动锁定优先语义不受抑制影响
        sw.lock_manual(ModeSuggestion::Chinese);
        sw.suppress_next_zh_to_en();
        // 锁定期间同语境建议不动作（锁定优先于抑制评估，抑制不被消费）
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, true), None);
        // 语境变化 → 解锁；中文模式下该英文建议触发的中→英评估被单次抑制吞掉
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), None);
        // 抑制消费完毕：恢复正常自动切换
        assert_eq!(sw.evaluate(ModeSuggestion::English, false), Some(true));
    }

    #[test]
    fn auto_manual_english_lock_survives_no_signal() {
        let mut sw = AutoModeSwitch::default();
        // 用户在中立语境手动切到英文并锁定（基线 Neutral）
        sw.lock_manual(ModeSuggestion::Neutral);
        // 同语境（无信号）不再撤销手动选择
        assert_eq!(sw.evaluate(ModeSuggestion::Neutral, true), None);
        // 语境变化（出现中文信号）→ 解锁并切回中文
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, true), Some(false));
    }

    #[test]
    fn auto_manual_lock_uses_fresh_baseline_not_stale_suggestion() {
        let mut sw = AutoModeSwitch::default();

        // 此前在英文语境评估过（建议=英文），随后用户移动到中文语境
        assert_eq!(sw.evaluate(ModeSuggestion::English, true), None);
        // 手动切换为英文：以手动切换时刻采样的当前语境（中文建议）为锁定基线
        sw.lock_manual(ModeSuggestion::Chinese);

        // 同语境（中文建议）不再撤销用户选择：保持英文不自动切回中文
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, true), None);

        // 语境变化（建议变为英文）→ 解锁；建议与当前相同，不动作
        assert_eq!(sw.evaluate(ModeSuggestion::English, true), None);

        // 已解锁：恢复自动切换
        assert_eq!(sw.evaluate(ModeSuggestion::Chinese, true), Some(false));
    }
}
