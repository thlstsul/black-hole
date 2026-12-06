//! 引擎核心 crate：定义 InputScheme、Codec、Dictionary 等顶层 trait，
//! 并实现按键归一化与命令分发的 Engine。
//!
//! 方案差异（拼音/双拼）收敛到 trait 实现与共享 helper，Engine 不感知具体方案；
//! 用户自定义绑定在进入方案前统一映射为标准键名，使热更新对各方案透明。

pub mod builder;
pub mod english_dict;
pub mod graph_decoder;
pub mod language_model;
pub mod pinyin;
pub mod pinyin_scheme;
pub mod punctuation;
pub mod ranker;
pub mod rime_dict;
mod scheme_helpers;
pub mod scheme_registry;
pub mod shuangpin;
pub mod shuangpin_scheme;
pub mod syllable_graph;
pub mod user_dict;
mod user_learning;

use std::borrow::Cow;
use std::cmp::Ordering;

use black_hole_shared::{
    Candidate, CompletionHint, EngineCommand, InputContext, KeyBindings, KeyEvent, SchemeId,
    SchemeResult,
};
pub use builder::EngineBuilder;
pub use english_dict::{EnglishDict, shared_english_dict};
pub use graph_decoder::{DecodeResult, GraphDecoder, ScoringConfig, ScoringConfigBuilder};
pub use language_model::LanguageModel;
pub use pinyin::PinyinCodec;
pub use pinyin_scheme::PinyinScheme;
pub use punctuation::convert_punctuation;
pub use ranker::SimpleRanker;
pub use rime_dict::{RawEntry, RimeDict, RimeDictConfig, RimeDictError};
pub use scheme_registry::SchemeRegistry;
pub use shuangpin::ShuangpinCodec;
pub use shuangpin_scheme::ShuangpinScheme;
pub use syllable_graph::SyllableGraph;
pub use user_dict::{
    UserDictionary, default_user_dict_dir, global_user_dict, init_global_user_dict,
};

/// 输入方案顶层 trait
pub trait InputScheme: Send {
    fn name(&self) -> &str;
    fn scheme_id(&self) -> SchemeId;
    fn handle_key(&mut self, key: &KeyEvent, ctx: &InputContext) -> SchemeResult;
    fn select_candidate(&mut self, index: usize) -> Option<SchemeResult>;
    fn reset(&mut self);
    /// 接收 LLM 整句补全结果（异步到达），供 Tab 上屏时校验后拼入
    fn update_completion(&mut self, _completion: Option<CompletionHint>) {}
    /// 方案被切走或引擎退出前调用：立即落盘待写数据（绕过防抖）
    fn flush_pending(&mut self) {}
}

/// 编解码器：将原始按键序列转换为方案内部编码
pub trait Codec: Send {
    fn push(&mut self, ch: char) -> CodecState;
    fn pop(&mut self) -> bool;
    fn code(&self) -> &str;
    /// 组合态展示 / 回退上屏使用的完整编码
    /// （拼音 = 转换后全拼，双拼 = 原始按键串）
    fn full_code(&self) -> String;
    fn reset(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecState {
    Accepted,
    Rejected,
    Complete,
}

/// 词典后端
pub trait Dictionary: Send {
    /// 精确匹配查询
    fn lookup(&self, code: &str) -> Vec<Candidate>;
    /// 前缀匹配查询
    fn prefix_lookup(&self, code: &str) -> Vec<Candidate>;
    /// 音节匹配查询（支持空格分隔的音节模式匹配）
    fn syllable_match(&self, pattern: &str) -> Vec<Candidate> {
        self.prefix_lookup(pattern)
    }
    /// 模糊匹配查询（支持通配符）
    fn fuzzy_match(&self, _pattern: &str) -> Vec<Candidate> {
        Vec::new()
    }
    /// 从词典构建语言模型（整句解码评分用；默认返回空模型）
    fn build_language_model(&self) -> LanguageModel {
        LanguageModel::new()
    }
}

/// 候选排序器
pub trait CandidateRanker: Send {
    fn rank(&self, code: &str, candidates: &mut [Candidate]);
}

/// 按来源分层和字数优先级排序候选词
///
/// 排序优先级：用户词 > 整句精确匹配 > 英文/混输段 > 组合 > 前缀匹配 > 简拼匹配
/// 输入完整切分时，字数等于音节数的候选额外优先
pub fn sort_candidates(
    candidates: &mut [Candidate],
    syllable_count: usize,
    is_fully_segmented: bool,
) {
    candidates.sort_by(|a, b| {
        let layer = |c: &Candidate| match c.comment.as_deref() {
            Some("用户") => 0,
            Some("整句") => 1,
            Some("英文") | Some("混输") => 2,
            Some("组合") => 3,
            Some(s) if s.starts_with("简拼") => 5,
            _ => 4,
        };
        let length_priority = |c: &Candidate| {
            if !is_fully_segmented {
                return 2;
            }
            // 英文/混输候选的字数与音节数天然不对应（python 6 字 vs 3 音节），
            // 不参与「字数 = 音节数」对齐惩罚，否则永远垫底不可见
            if matches!(c.comment.as_deref(), Some("英文") | Some("混输")) {
                return 0;
            }
            match c.text.chars().count().cmp(&syllable_count) {
                Ordering::Equal => 0,
                Ordering::Less => 1,
                Ordering::Greater => 2,
            }
        };
        length_priority(a)
            .cmp(&length_priority(b))
            .then_with(|| layer(a).cmp(&layer(b)))
            .then_with(|| b.score.cmp(&a.score))
    });
}

/// 引擎核心：持有当前方案、方案注册表与用户按键绑定
pub struct Engine {
    scheme: Box<dyn InputScheme>,
    registry: SchemeRegistry,
    /// 用户自定义按键绑定（设置面板可实时更新）
    key_bindings: KeyBindings,
}

impl Engine {
    pub fn new(scheme: Box<dyn InputScheme>) -> Self {
        Self::with_registry(scheme, SchemeRegistry::new())
    }

    pub fn with_registry(scheme: Box<dyn InputScheme>, registry: SchemeRegistry) -> Self {
        Self {
            scheme,
            registry,
            key_bindings: KeyBindings::default(),
        }
    }

    /// 设置按键绑定（启动时由构建器传入，运行时由 UpdateKeyBindings 命令热更新）
    pub fn set_key_bindings(&mut self, bindings: KeyBindings) {
        self.key_bindings = bindings;
    }

    pub fn process(&mut self, cmd: &EngineCommand, ctx: &InputContext) -> SchemeResult {
        match cmd {
            EngineCommand::Key(key) => {
                // 先把用户绑定键归一化为方案内部标准键名（如 ArrowDown/Space/Escape），
                // 使绑定修改对输入方案透明，无需改动各方案内部的按键处理。
                let normalized = self.normalize_key(key);
                self.scheme.handle_key(&normalized, ctx)
            }
            EngineCommand::SelectCandidate(idx) => self
                .scheme
                .select_candidate(*idx)
                .unwrap_or(SchemeResult::Ignored),
            EngineCommand::Reset => {
                self.scheme.reset();
                SchemeResult::Ignored
            }
            EngineCommand::SwitchScheme(id) => {
                // 切走前落盘学习成果（绕过防抖），避免旧方案未写盘的观测丢失
                self.scheme.flush_pending();
                self.scheme = self.registry.create_scheme(*id);
                SchemeResult::Ignored
            }
            EngineCommand::UpdateKeyBindings(bindings) => {
                self.key_bindings = bindings.clone();
                SchemeResult::Ignored
            }
            EngineCommand::UpdateCompletion(completion) => {
                self.scheme.update_completion(completion.clone());
                SchemeResult::Ignored
            }
            // SetContext 只更新 daemon 侧上下文；Shutdown 仅唤醒 daemon 的
            // 事件循环——两者对引擎无动作
            EngineCommand::SetContext(_) | EngineCommand::Shutdown => SchemeResult::Ignored,
        }
    }

    /// 将用户自定义按键绑定映射为方案内部使用的标准键名
    ///
    /// 仅当按键处于"纯净"状态（未按住 Ctrl/Alt/Meta）时才改写，
    /// 以免吞掉系统/应用的组合快捷键；对单个字母的绑定，按住 Shift
    /// 或处于 CapsLock 时也不改写，保留方案层的临时英文输入逻辑。
    /// 未命中绑定时不克隆按键，直接借用原事件，避免逐键分配。
    fn normalize_key<'a>(&self, key: &'a KeyEvent) -> Cow<'a, KeyEvent> {
        let m = key.modifiers;
        if m.ctrl || m.alt || m.meta {
            return Cow::Borrowed(key);
        }
        let plain = key.key.as_str();
        // 单个字母的绑定在 Shift/CapsLock 下不改写（临时英文模式由方案层处理）
        let remappable = |binding: &str| {
            let is_letter = {
                let mut chars = binding.chars();
                matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_alphabetic())
            };
            !is_letter || (!m.shift && !m.capslock)
        };
        let bindings = [
            (&self.key_bindings.next_candidate, "ArrowDown"),
            (&self.key_bindings.prev_candidate, "ArrowUp"),
            (&self.key_bindings.commit, "Space"),
            (&self.key_bindings.cancel, "Escape"),
            (&self.key_bindings.commit_sentence, "Tab"),
        ];
        let canonical = bindings
            .iter()
            .find(|(binding, _)| plain == binding.as_str() && remappable(binding))
            .map(|(_, canonical)| *canonical);
        if let Some(name) = canonical {
            let mut k = key.clone();
            k.key = name.to_string();
            Cow::Owned(k)
        } else {
            Cow::Borrowed(key)
        }
    }

    pub fn switch_scheme(&mut self, scheme: Box<dyn InputScheme>) {
        // 与 SwitchScheme 命令一致：替换前先落盘旧方案的学习成果
        self.scheme.flush_pending();
        self.scheme = scheme;
    }

    /// 引擎退出前调用：落盘当前方案的待写数据（个人 Bigram、用户词典）
    pub fn flush(&mut self) {
        self.scheme.flush_pending();
    }

    pub fn current_scheme_name(&self) -> &str {
        self.scheme.name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use black_hole_shared::{KeyState, Modifiers};

    fn plain_key(key: &str) -> KeyEvent {
        KeyEvent {
            key: key.to_string(),
            modifiers: Modifiers {
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
                capslock: false,
            },
            state: KeyState::Press,
        }
    }

    fn modified_key(key: &str, modifier: fn(&mut Modifiers)) -> KeyEvent {
        let mut e = plain_key(key);
        modifier(&mut e.modifiers);
        e
    }

    fn custom_bindings() -> KeyBindings {
        KeyBindings {
            next_candidate: "j".to_string(),
            prev_candidate: "k".to_string(),
            commit: "f".to_string(),
            cancel: "d".to_string(),
            switch_scheme: "Ctrl+Shift+F12".to_string(),
            commit_sentence: "Tab".to_string(),
        }
    }

    #[test]
    fn default_bindings_remap_to_canonical_keys() {
        let engine = Engine::new(Box::new(PinyinScheme::new()));
        for (input, expected) in [
            ("ArrowDown", "ArrowDown"),
            ("ArrowUp", "ArrowUp"),
            ("Space", "Space"),
            ("Escape", "Escape"),
        ] {
            let key = plain_key(input);
            let normalized = engine.normalize_key(&key);
            assert_eq!(normalized.key, expected, "默认绑定应归一化为 {expected}");
        }
    }

    #[test]
    fn custom_bindings_remap_to_canonical_keys() {
        let mut engine = Engine::new(Box::new(PinyinScheme::new()));
        engine.set_key_bindings(custom_bindings());
        for (input, expected) in [
            ("j", "ArrowDown"),
            ("k", "ArrowUp"),
            ("f", "Space"),
            ("d", "Escape"),
        ] {
            let key = plain_key(input);
            let normalized = engine.normalize_key(&key);
            assert_eq!(normalized.key, expected, "自定义绑定应归一化为 {expected}");
        }
    }

    #[test]
    fn non_bound_keys_pass_through_unchanged() {
        let mut engine = Engine::new(Box::new(PinyinScheme::new()));
        engine.set_key_bindings(custom_bindings());
        for input in ["a", "ArrowLeft", "Tab"] {
            let key = plain_key(input);
            let normalized = engine.normalize_key(&key);
            assert_eq!(normalized.key, input, "未绑定的键应原样通过");
        }
    }

    #[test]
    fn ctrl_alt_meta_held_keys_are_not_remapped() {
        let mut engine = Engine::new(Box::new(PinyinScheme::new()));
        engine.set_key_bindings(custom_bindings());
        // 按住 Ctrl/Alt/Meta 时即使按键匹配绑定也不改写，保留系统快捷键
        for modifier in [
            |m: &mut Modifiers| m.ctrl = true,
            |m: &mut Modifiers| m.alt = true,
            |m: &mut Modifiers| m.meta = true,
        ] {
            let key = modified_key("j", modifier);
            let normalized = engine.normalize_key(&key);
            assert_eq!(normalized.key, "j", "按住修饰键时不应改写绑定键");
        }
    }

    #[test]
    fn letter_binding_not_remapped_under_shift_or_capslock() {
        let mut engine = Engine::new(Box::new(PinyinScheme::new()));
        engine.set_key_bindings(custom_bindings());
        // 字母绑定在 Shift/CapsLock 下不改写，保留方案层的临时英文输入逻辑
        for modifier in [
            |m: &mut Modifiers| m.shift = true,
            |m: &mut Modifiers| m.capslock = true,
        ] {
            let key = modified_key("j", modifier);
            let normalized = engine.normalize_key(&key);
            assert_eq!(normalized.key, "j", "Shift/CapsLock 下的字母绑定不应改写");
        }
    }

    #[test]
    fn update_key_bindings_hot_updates_mapping() {
        let mut engine = Engine::new(Box::new(PinyinScheme::new()));
        let ctx = InputContext::default();
        // 默认绑定下 "j" 不是绑定键，原样通过
        assert_eq!(engine.normalize_key(&plain_key("j")).key, "j");
        // 热更新绑定后，"j" 应归一化为 ArrowDown
        engine.process(&EngineCommand::UpdateKeyBindings(custom_bindings()), &ctx);
        assert_eq!(engine.normalize_key(&plain_key("j")).key, "ArrowDown");
        // 旧的默认绑定 ArrowDown 不再匹配自定义绑定，应原样通过
        assert_eq!(
            engine.normalize_key(&plain_key("ArrowDown")).key,
            "ArrowDown"
        );
    }
}
