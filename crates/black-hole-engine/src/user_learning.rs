//! 拼音与双拼共享的用户学习状态：用户词典、解码产物反查、Bigram 观测与防抖落盘。
//!
//! 两方案以组合方式持有本结构，学习路径完全共用，差异只来自各自的解码产物；
//! 观测上下文 `prev_commit` 跨句保留（Escape/Reset 不清空），否则跨句 Bigram
//! 只会退化成句内转移。

use crate::scheme_helpers;
use crate::syllable_graph::SyllableGraph;
use crate::user_dict::SAVE_INTERVAL;
use crate::{DecodeResult, Dictionary, LanguageModel, UserDictionary, global_user_dict};
use black_hole_shared::SchemeId;
use rustc_hash::FxHashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tracing::debug;

/// 两方案共享的学习状态（用户词典、词频缓存、解码产物缓存、Bigram 上下文）
pub(crate) struct UserLearning {
    user_dict: Option<Arc<Mutex<UserDictionary>>>,
    /// 缓存用户词频（避免每次查询 SQLite）
    pub(crate) user_freq_cache: FxHashMap<String, i64>,
    /// 与 last_query 同版本缓存的解码产物（text -> words/word_codes/is_partial），
    /// 上屏时按选中文本反查判定候选来源（整句 vs 词级），供逐词学习使用
    pub(crate) last_decoded: FxHashMap<String, DecodeResult>,
    /// 上一轮上屏的末词（跨句 Bigram 上下文）：Escape/Reset 不清空，方案切换时清空
    prev_commit: Option<String>,
    /// Bigram 落盘防抖计时（复用 SAVE_INTERVAL 节奏）
    last_bigram_save: Option<Instant>,
    /// 个人 Bigram 持久化路径（构造时确定；None 表示不落盘）
    bigram_path: Option<PathBuf>,
}

impl UserLearning {
    pub(crate) fn new(bigram_path: PathBuf) -> Self {
        Self {
            user_dict: None,
            user_freq_cache: FxHashMap::default(),
            last_decoded: FxHashMap::default(),
            prev_commit: None,
            last_bigram_save: None,
            bigram_path: Some(bigram_path),
        }
    }

    pub(crate) fn with_user_dict(&mut self, user_dict: Arc<Mutex<UserDictionary>>) {
        self.user_dict = Some(user_dict);
    }

    /// 获取用户词典引用（优先实例字段，回退全局单例）
    pub(crate) fn user_dict_ref(&self) -> Option<Arc<Mutex<UserDictionary>>> {
        self.user_dict.clone().or_else(global_user_dict)
    }

    /// 清空解码产物缓存（编码变化后旧产物失效）
    pub(crate) fn clear_decoded(&mut self) {
        self.last_decoded.clear();
    }

    pub(crate) fn record_user_commit(
        &mut self,
        spaced_code: &str,
        text: &str,
        dictionary: &dyn Dictionary,
        scheme_id: SchemeId,
    ) {
        scheme_helpers::record_user_commit(
            spaced_code,
            text,
            dictionary,
            self.user_dict_ref(),
            scheme_id,
            &mut self.user_freq_cache,
        );
    }

    /// 上屏学习路由（拼音 / 双拼同构）：整句/混合候选按解码产物逐词学习，
    /// 词级候选仍走精确匹配学习（复用 record_user_commit）。
    /// 仅当候选缓存与当前输入版本一致时信任解码产物（防陈旧路由）。
    ///
    /// 同时做 Bigram 观测：词级候选只观测「上轮末词 → 本词」一次，记 times=2
    /// （用户直接点选，强信号）；整句/混合候选观测路径内所有相邻词对，统一记 times=1
    /// （整句上屏本身即一次选择，不再区分其中的某条转移）。两者都会与上轮末词跨句连接。
    pub(crate) fn learn_commit(
        &mut self,
        lm: &mut LanguageModel,
        dictionary: &dyn Dictionary,
        scheme_id: SchemeId,
        spaced_code: &str,
        versions_match: bool,
        text: &str,
    ) {
        let decoded = if versions_match {
            self.last_decoded.get(text).cloned()
        } else {
            None
        };
        match decoded {
            Some(decoded) if decoded.is_partial || decoded.words.len() > 1 => {
                scheme_helpers::record_sentence_commit(
                    &decoded.words,
                    &decoded.word_codes,
                    self.user_dict_ref(),
                    scheme_id,
                    &mut self.user_freq_cache,
                );
                // 句内相邻词对观测（顺带转移 times=1），并跨句连接上轮末词；
                // 混合结果的拼音占位段编码为空，不是真实词，跳过以免污染 Bigram
                let learned = scheme_helpers::learned_words(&decoded.words, &decoded.word_codes);
                self.observe_sentence_bigrams(lm, &learned, 1);
            }
            _ => {
                self.record_user_commit(spaced_code, text, dictionary, scheme_id);
                // 点选的词是强信号，times=2
                self.observe_sentence_bigrams(lm, &[text], 2);
            }
        }
        self.maybe_save_bigram(lm);
    }

    /// 对一段词序列做 Bigram 观测：先句首 (<s> → 首词)，再句内相邻词对；
    /// 上轮上屏的末词（prev_commit）与本轮首词跨句连接一次。
    /// 观测后更新 prev_commit 为本轮末词；空序列不改动上下文。
    fn observe_sentence_bigrams(&mut self, lm: &mut LanguageModel, words: &[&str], times: u32) {
        if words.is_empty() {
            return;
        }
        let mut prev: Option<String> = self.prev_commit.take();
        for word in words {
            lm.observe_user_transition(prev.as_deref(), word, times);
            prev = Some((*word).to_string());
        }
        self.prev_commit = prev;
    }

    /// Bigram 落盘防抖：间隔到期才写盘（与用户词典共用 SAVE_INTERVAL 节奏）
    fn maybe_save_bigram(&mut self, lm: &mut LanguageModel) {
        if self.bigram_path.is_none() {
            return;
        }
        let now = Instant::now();
        if self
            .last_bigram_save
            .is_none_or(|t| now.duration_since(t) >= SAVE_INTERVAL)
        {
            self.flush_bigram(lm);
        }
    }

    /// 立即落盘个人 Bigram（绕过防抖），刷新防抖计时
    pub(crate) fn flush_bigram(&mut self, lm: &mut LanguageModel) {
        if let Some(path) = &self.bigram_path
            && let Err(e) = lm.save_user_bigram(path)
        {
            debug!("save user bigram failed: {}", e);
        }
        self.last_bigram_save = Some(Instant::now());
    }

    /// 解码期用户词频预取：对音节图内词长 1..=MAX_WORD_SYLLABLES 的连续音节子编码
    /// 查询用户词典，命中条目写入 user_freq_cache，使句中位置的词（非首词）也获得
    /// user_bonus。只走既有 lookup 索引精确查询（不全表扫描），
    /// 预取键数 ≤ 连续音节组合数。
    pub(crate) fn prefetch_user_freqs(&mut self, graph: &SyllableGraph, scheme_id: SchemeId) {
        let Some(user_dict) = self.user_dict_ref() else {
            return;
        };
        let sub_codes = scheme_helpers::collect_sub_codes(graph);
        // 全程只加锁一次：子编码数可达数十个，逐编码加锁会反复争用互斥量
        let user_dict = user_dict.lock().unwrap();
        for code in sub_codes {
            for cand in user_dict.lookup(scheme_id, &code) {
                // 已有条目保留原值（完整编码查询的优先级更高）
                self.user_freq_cache.entry(cand.text).or_insert(cand.score);
            }
        }
    }
}
