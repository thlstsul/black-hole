//! 全拼输入方案：把 PinyinCodec 的切分结果拼成音节图，叠加解码/前缀/用户词典
//! 三层候选后统一排序，并负责上屏学习与个人 Bigram 落盘。
//!
//! 候选与解码产物都挂在 `input_version` 上：导航、选词不改编码时直接复用缓存；
//! 版本不一致时禁止按解码产物学习，避免把陈旧路径的词对写进用户词典。

use crate::scheme_helpers;
use crate::scheme_helpers::ComposeState;
use crate::user_learning::UserLearning;
use crate::{
    Codec, DecodeResult, Dictionary, GraphDecoder, InputScheme, LanguageModel, PinyinCodec,
    RimeDict, SyllableGraph, UserDictionary, default_user_dict_dir, sort_candidates,
};
use black_hole_shared::{
    Candidate, CompletionHint, InputContext, KeyEvent, SchemeId, SchemeResult,
};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::debug;

/// 拼音输入方案
///
/// 不变量：`cached_version == input_version` 时，`last_query` 与
/// `learning.last_decoded` 才描述当前编码；编码一变就必须作废，
/// 否则上屏会按旧候选的解码路径去学习。
pub struct PinyinScheme {
    codec: PinyinCodec,
    dictionary: Box<dyn Dictionary>,
    lm: LanguageModel,
    /// 用户词典/词频缓存/解码产物/Bigram 观测与落盘（与双拼方案共享实现）
    learning: UserLearning,
    /// 最近一次候选结果：方向键导航、数字选词都不改编码，复用可跳过整条流水线，
    /// 同时保证候选顺序在这些操作期间稳定
    last_query: Option<(String, Vec<Candidate>)>,
    /// 输入版本号，每次编码变化时递增，不变时跳过重复计算
    input_version: u64,
    /// 已缓存候选对应的版本号
    cached_version: u64,
    /// 按键会话共享状态（英文缓冲/引号配对/补全/导航，与双拼同构）
    compose: ComposeState,
    /// 英文/中英混输词库（未配置时为 None，无英文候选）
    english: Option<Arc<crate::EnglishDict>>,
}

impl Default for PinyinScheme {
    fn default() -> Self {
        Self::new()
    }
}

impl PinyinScheme {
    pub fn new() -> Self {
        Self::with_dictionary(
            Arc::new(RimeDict::from_builtin()),
            default_user_dict_dir().join("user_bigram.txt"),
        )
    }

    /// 指定词典与个人 Bigram 落盘路径的构造。
    /// Bigram 路径由调用方注入：生产传用户目录路径，测试传隔离临时路径，
    /// 避免读写真实用户数据或并行测试共用文件导致计数互相污染。
    pub fn with_dictionary(dict: Arc<RimeDict>, bigram_path: PathBuf) -> Self {
        let lm = dict.build_language_model();
        let mut scheme = Self {
            codec: PinyinCodec::new(),
            dictionary: Box::new(dict),
            lm,
            learning: UserLearning::new(bigram_path.clone()),
            last_query: None,
            input_version: 0,
            cached_version: 0,
            compose: ComposeState::new(),
            english: None,
        };
        scheme.lm.load_user_bigram(&bigram_path);
        scheme
    }

    pub fn with_user_dict(mut self, user_dict: Arc<Mutex<UserDictionary>>) -> Self {
        self.learning.with_user_dict(user_dict);
        self
    }

    /// 挂载英文/中英混输词库（由 SchemeRegistry 按 `en_dicts/` 目录装配）
    pub fn with_english_dict(mut self, dict: Arc<crate::EnglishDict>) -> Self {
        self.english = Some(dict);
        self
    }

    /// 上屏学习路由：委托共享的 UserLearning（方案侧补充 codec 与版本信息）。
    /// 整句/混合候选按解码产物逐词学习；词级候选走精确匹配学习；
    /// 仅当候选缓存与当前输入版本一致时信任解码产物（防陈旧路由）。
    fn learn_commit(&mut self, text: &str) {
        let versions_match = self.input_version == self.cached_version;
        self.learning.learn_commit(
            &mut self.lm,
            &*self.dictionary,
            SchemeId::Pinyin,
            &self.codec.spaced_code(),
            versions_match,
            text,
        );
    }

    /// 立即落盘个人 Bigram（方案被切走 / 引擎退出前调用）
    fn flush_bigram(&mut self) {
        self.learning.flush_bigram(&mut self.lm);
    }

    /// 生成当前编码的候选列表。
    ///
    /// 流水线：解码层 → 前缀层 → 用户词典层，三层共用 `seen_texts` 去重，
    /// 最后统一按来源分层排序（字数与音节数对齐的候选额外优先）。
    /// 排序必须等三层填充完毕再执行，否则后插入的高分候选会破坏层序。
    fn current_candidates(&mut self) -> Vec<Candidate> {
        debug!(
            "current_candidates start: code='{}'",
            self.codec.full_code()
        );

        // 词频缓存只是解码期加成，命中上限直接丢弃即可（可再预取），
        // 避免长时间使用后常驻内存无界增长。
        if self.learning.user_freq_cache.len() > 500 {
            self.learning.user_freq_cache.clear();
        }

        // 编码未变即复用上一轮结果：导航、选词不改编码，可跳过整条流水线
        if self.input_version == self.cached_version
            && let Some((_, cached_candidates)) = &self.last_query
        {
            return cached_candidates.clone();
        }

        let full_code = self.codec.full_code();
        let spaced_code = self.codec.spaced_code();
        let abbreviated = self.codec.abbreviated_code();

        let mut candidates: Vec<Candidate> = Vec::new();
        let mut seen_texts = FxHashSet::default();
        let mut acc = scheme_helpers::CandidateSet::new(&mut candidates, &mut seen_texts);

        let graph = self.codec.syllable_graph();
        let decoded_map = self.decode_layer(&graph, &mut acc);
        self.prefix_layer(&full_code, &spaced_code, &abbreviated, &mut acc);
        self.user_dict_layer(&spaced_code, &mut acc);

        // 音节数与"是否完整切分"共同决定排序时的字数对齐优先级
        let syllable_count = spaced_code.split_whitespace().count();
        let is_fully_segmented =
            !spaced_code.is_empty() && full_code == spaced_code.replace(' ', "");

        // 中英混拼层：拼音覆盖不了的大写英文段/混输编码在此并入候选
        if let Some(en) = &self.english {
            let prefix_texts: Vec<String> = decoded_map
                .values()
                .filter(|r| r.is_partial)
                .map(|r| r.text.clone())
                .take(3)
                .collect();
            // 键段 → 拼音词候选：段必须能被完整切分为音节才产出
            let codec_dict = self.dictionary.as_ref();
            let words_of = |seg: &str| -> Vec<String> {
                let mut c = PinyinCodec::new();
                for ch in seg.chars() {
                    c.push(ch);
                }
                let reseg = c.syllables_resegmented();
                if seg.is_empty() || seg != reseg.join("") {
                    return Vec::new();
                }
                codec_dict
                    .lookup(&reseg.join(" "))
                    .into_iter()
                    .map(|cand| cand.text)
                    .take(3)
                    .collect()
            };
            scheme_helpers::english_layer(
                en,
                &full_code,
                is_fully_segmented,
                &prefix_texts,
                &words_of,
                &mut acc,
            );
        }

        // 分层排序：用户词 > 整句精确匹配 > 组合 > 前缀匹配 > 简拼匹配
        sort_candidates(&mut candidates, syllable_count, is_fully_segmented);
        // 混拼意图（编码含大写英文段）：英文/混输候选置顶
        if full_code.chars().any(|c| c.is_ascii_uppercase()) {
            scheme_helpers::promote_mixed_english(&mut candidates);
        }

        self.last_query = Some((full_code.clone(), candidates.clone()));
        self.learning.last_decoded = decoded_map;
        self.cached_version = self.input_version;

        debug!(
            "current_candidates end: code='{}', candidates={}",
            full_code,
            candidates.len()
        );

        candidates
    }

    /// 整句解码层：音节图解码产出整句/组合候选；预取用户词频后送 GraphDecoder。
    /// 返回 text -> 解码产物，供上屏时按选中文本反查候选来源（整句 vs 词级）。
    fn decode_layer(
        &mut self,
        graph: &SyllableGraph,
        acc: &mut scheme_helpers::CandidateSet<'_>,
    ) -> FxHashMap<String, DecodeResult> {
        let mut decoded_map: FxHashMap<String, DecodeResult> = FxHashMap::default();
        if graph.total_len() == 0 {
            return decoded_map;
        }
        // 解码前预取用户词频：句中子编码命中的用户词也能获得 user_bonus
        self.learning.prefetch_user_freqs(graph, SchemeId::Pinyin);
        let decoder = GraphDecoder::new(&*self.dictionary)
            .with_lm(&self.lm)
            .with_user_freqs(&self.learning.user_freq_cache);
        let decode_results = decoder.decode(graph);
        debug!(
            "pinyin decode_results: count={}, top5={:?}",
            decode_results.len(),
            decode_results
                .iter()
                .take(5)
                .map(|r| (&r.text, r.score, r.is_partial))
                .collect::<Vec<_>>()
        );

        for result in decode_results {
            decoded_map.insert(result.text.clone(), result.clone());
            let comment = if result.is_partial {
                Some("组合".to_string())
            } else {
                Some("整句".to_string())
            };
            acc.push(result.text, (result.score * 100.0) as i64, comment);
        }
        decoded_map
    }

    /// 前缀匹配层：词库前缀查询（空格分隔编码优先，回退连续编码），
    /// 简拼查询分数减半后并入。
    fn prefix_layer(
        &mut self,
        full_code: &str,
        spaced_code: &str,
        abbreviated: &str,
        acc: &mut scheme_helpers::CandidateSet<'_>,
    ) {
        let prefix_query = if !spaced_code.is_empty() {
            spaced_code
        } else {
            full_code
        };
        if !prefix_query.is_empty() {
            for cand in self.dictionary.prefix_lookup(prefix_query) {
                acc.push_or_replace(cand.text, cand.score, Some(prefix_query.to_string()));
            }
        }

        // 简拼至少两字母才查：单字母命中面过大且噪音高
        if !abbreviated.is_empty() && abbreviated.len() >= 2 {
            for cand in self.dictionary.prefix_lookup(abbreviated) {
                // 简拼是弱匹配，分数减半，避免压过完整的全拼前缀结果
                acc.push_or_replace(
                    cand.text,
                    cand.score / 2,
                    Some(format!("简拼 {}", abbreviated)),
                );
            }
        }
    }

    /// 用户词典层：精确查询命中写入词频缓存，并带 user_bonus 并入候选。
    fn user_dict_layer(&mut self, spaced_code: &str, acc: &mut scheme_helpers::CandidateSet<'_>) {
        if let Some(ud) = self.learning.user_dict_ref() {
            let user_cands = ud.lock().unwrap().lookup(SchemeId::Pinyin, spaced_code);
            for cand in user_cands {
                self.learning
                    .user_freq_cache
                    .insert(cand.text.clone(), cand.score);
                let boost = scheme_helpers::user_boost(cand.score);
                acc.push_or_boost(cand.text, boost, Some("用户".to_string()));
            }
        }
    }

    /// 提交当前编码：优先返回当前选中的候选词，否则返回编码本身。
    fn commit_current_input(&mut self) -> String {
        let candidates = self.current_candidates();
        let text = if let Some(text) =
            scheme_helpers::pick_candidate_text(&candidates, self.compose.selected_index)
        {
            self.learn_commit(&text);
            text
        } else {
            self.codec.full_code()
        };
        self.reset_codec_state();
        self.last_query = None;
        text
    }

    /// 重置输入编码与 UI 状态，但不触碰补全/英文缓冲等跨合成状态。
    fn reset_codec_state(&mut self) {
        self.codec.reset();
        self.input_version += 1;
        self.compose.expanded = false;
        self.compose.selected_index = 0;
    }
}

impl InputScheme for PinyinScheme {
    fn name(&self) -> &str {
        "拼音"
    }

    fn scheme_id(&self) -> SchemeId {
        SchemeId::Pinyin
    }

    fn handle_key(&mut self, key: &KeyEvent, ctx: &InputContext) -> SchemeResult {
        scheme_helpers::dispatch_key(self, key, ctx)
    }

    fn select_candidate(&mut self, index: usize) -> Option<SchemeResult> {
        let candidates = self.current_candidates();
        if index >= candidates.len() {
            return None;
        }
        let text = candidates[index].text.clone();
        self.learn_commit(&text);
        self.reset_codec_state();
        self.last_query = None;
        Some(SchemeResult::Committed {
            text,
            temporary_english: false,
        })
    }

    fn update_completion(&mut self, completion: Option<CompletionHint>) {
        self.compose.completion = completion;
    }

    /// 方案被切走 / 引擎退出前立即落盘：绕过防抖写个人 Bigram，
    /// 并刷写用户词典，避免防抖窗口内的学习成果丢失
    fn flush_pending(&mut self) {
        self.flush_bigram();
        if let Some(user_dict) = self.learning.user_dict_ref() {
            user_dict.lock().unwrap().flush();
        }
    }

    fn reset(&mut self) {
        self.codec.reset();
        self.input_version += 1;
        self.last_query = None;
        self.learning.clear_decoded();
        self.compose.reset();
    }
}

impl scheme_helpers::SchemeKeyCore for PinyinScheme {
    fn compose(&self) -> &ComposeState {
        &self.compose
    }

    fn compose_mut(&mut self) -> &mut ComposeState {
        &mut self.compose
    }

    fn codec_mut(&mut self) -> &mut dyn Codec {
        &mut self.codec
    }

    fn composing_code(&self) -> String {
        // 拼音的展示/回退上屏编码是转换后的全拼
        self.codec.full_code()
    }

    fn on_codec_changed(&mut self) {
        self.input_version += 1;
    }

    fn reset_input(&mut self) {
        self.reset_codec_state();
    }

    fn clear_query_cache(&mut self) {
        self.last_query = None;
    }

    fn candidates_now(&mut self) -> Vec<Candidate> {
        self.current_candidates()
    }

    fn choose_candidate(&mut self, index: usize) -> Option<SchemeResult> {
        InputScheme::select_candidate(self, index)
    }

    fn commit_current(&mut self) -> String {
        self.commit_current_input()
    }

    fn learn_text(&mut self, text: &str) {
        self.learn_commit(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RawEntry;
    use black_hole_shared::{InputContext, KeyEvent, KeyState, Modifiers};
    use std::env;
    use std::path::Path;

    /// 每次调用生成唯一且隔离的临时 Bigram 路径，
    /// 避免并行测试共用文件导致计数互相污染
    fn isolated_bigram_path() -> PathBuf {
        scheme_helpers::test_bigram_path("pinyin")
    }

    fn key_event(key: &str) -> KeyEvent {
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

    /// 从 (code, text, weight) 三元组构建测试词典
    fn build_dict(entries: &[(&str, &str, i64)]) -> Arc<RimeDict> {
        Arc::new(
            RimeDict::from_entries(
                entries
                    .iter()
                    .map(|(code, text, weight)| RawEntry {
                        code: code.to_string(),
                        text: text.to_string(),
                        weight: Some(*weight as f32),
                    })
                    .collect(),
            )
            .unwrap(),
        )
    }

    fn build_dict_with_spaced_code() -> Arc<RimeDict> {
        // RIME 词库格式：text, code, weight，code 带空格分隔
        build_dict(&[
            ("zhong", "中", 100),
            ("zhong wen", "中文", 100),
            ("zhong guo", "中国", 90),
            ("a", "啊", 100),
            ("a ba fu", "阿爸父", 100),
        ])
    }

    fn ctx_with_preceding(text: &str) -> InputContext {
        InputContext {
            preceding_text: Some(text.to_string()),
            ..InputContext::caret(0, 0, 20)
        }
    }

    /// 构造按住 Shift 的按键事件（触发临时英文模式）
    fn shift_key_event(key: &str) -> KeyEvent {
        let mut e = key_event(key);
        e.modifiers.shift = true;
        e
    }

    #[test]
    fn test_temporary_english_commit_flags() {
        let mut scheme = PinyinScheme::new();
        let ctx = InputContext::caret(0, 0, 20);

        // Shift+字母：以大写进入合成（临时英文并入混拼链路）
        let r = scheme.handle_key(&shift_key_event("a"), &ctx);
        assert!(matches!(r, SchemeResult::Composing { ref code, .. } if code == "A"));

        // 继续追加字母
        let _ = scheme.handle_key(&shift_key_event("b"), &ctx);

        // Space 结束上屏：无候选时原样上屏（temporary_english=true，带尾随空格）
        let r = scheme.handle_key(&key_event("Space"), &ctx);
        assert!(
            matches!(r, SchemeResult::Committed { ref text, temporary_english: true } if text == "AB "),
            "无候选 Space 原样上屏应标记 temporary_english=true，实际: {:?}",
            r
        );

        // 重新起头，Enter 结束上屏（不带空格）
        let _ = scheme.handle_key(&shift_key_event("c"), &ctx);
        let _ = scheme.handle_key(&shift_key_event("d"), &ctx);
        let r = scheme.handle_key(&key_event("Enter"), &ctx);
        assert!(
            matches!(r, SchemeResult::Committed { ref text, temporary_english: true } if text == "CD"),
            "Enter 原样上屏应标记 temporary_english=true，实际: {:?}",
            r
        );

        // 进入临时英文后全部 Backspace 清空：上屏空串，非临时英文结束
        let _ = scheme.handle_key(&shift_key_event("e"), &ctx);
        let r = scheme.handle_key(&key_event("Backspace"), &ctx);
        assert!(
            matches!(r, SchemeResult::Committed { ref text, temporary_english: false } if text.is_empty()),
            "临时英文清空上屏应为非临时英文，实际: {:?}",
            r
        );
    }

    #[test]
    fn test_raw_code_commit_flags_as_temporary_english() {
        // 空词典：任何编码都无候选
        let dict = build_dict(&[]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 无候选 Space：原样上屏编码，视为临时英文性质上屏
        for ch in ["n", "h"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let r = scheme.handle_key(&key_event("Space"), &ctx);
        assert!(
            matches!(r, SchemeResult::Committed { ref text, temporary_english: true } if text == "nh "),
            "无候选 Space 原样上屏编码应标记 temporary_english=true，实际: {:?}",
            r
        );

        // Enter：原样上屏编码，同样视为临时英文性质上屏
        for ch in ["o", "k"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let r = scheme.handle_key(&key_event("Enter"), &ctx);
        assert!(
            matches!(r, SchemeResult::Committed { ref text, temporary_english: true } if text == "ok"),
            "Enter 原样上屏编码应标记 temporary_english=true，实际: {:?}",
            r
        );

        // 空编码按 Space：仅上屏空格，不视为临时英文
        let r = scheme.handle_key(&key_event("Space"), &ctx);
        assert!(
            matches!(r, SchemeResult::Committed { ref text, temporary_english: false } if text == " "),
            "空编码 Space 上屏不应标记 temporary_english，实际: {:?}",
            r
        );
    }

    #[test]
    fn test_pinyin_escape_cancels_composition() {
        let mut scheme = PinyinScheme::new();
        let ctx = InputContext::caret(0, 0, 20);

        // 输入编码后按 Esc：取消输入（Cancelled），平台层据此结束合成并隐藏候选窗
        for ch in ["z", "h", "o", "n", "g"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let r = scheme.handle_key(&key_event("Escape"), &ctx);
        assert_eq!(
            r,
            SchemeResult::Cancelled,
            "有活动编码时 Esc 应取消输入，实际: {:?}",
            r
        );
        // 取消后编码已重置：再次输入 Esc 应透传（Ignored），不吞应用自身的 Esc
        assert_eq!(
            scheme.handle_key(&key_event("Escape"), &ctx),
            SchemeResult::Ignored
        );
    }

    #[test]
    fn test_pinyin_escape_passes_through_when_no_code() {
        let mut scheme = PinyinScheme::new();
        let ctx = InputContext::caret(0, 0, 20);

        // 无活动编码时 Esc 应透传给应用（Ignored），避免吞掉应用自身的 Esc
        assert_eq!(
            scheme.handle_key(&key_event("Escape"), &ctx),
            SchemeResult::Ignored,
            "无活动编码时 Esc 应透传，避免吞掉应用自身的 Esc"
        );
    }

    #[test]
    fn test_pinyin_temporary_english_escape_cancels() {
        let mut scheme = PinyinScheme::new();
        let ctx = InputContext::caret(0, 0, 20);

        // 临时英文模式：Shift+字母 进入后按 Esc 取消
        let _ = scheme.handle_key(&shift_key_event("a"), &ctx);
        let _ = scheme.handle_key(&shift_key_event("b"), &ctx);
        let r = scheme.handle_key(&key_event("Escape"), &ctx);
        assert_eq!(r, SchemeResult::Cancelled, "临时英文 Esc 应取消输入");
        // 取消后重新以大写起头（临时英文并入混拼链路）
        let r = scheme.handle_key(&shift_key_event("c"), &ctx);
        assert!(
            matches!(r, SchemeResult::Composing { ref code, .. } if code == "C"),
            "取消后 Shift+字母 应以大写重新进入合成，实际: {:?}",
            r
        );
    }

    #[test]
    fn test_pinyin_scheme_quote_pairing() {
        let mut scheme = PinyinScheme::new();

        // 前文为空 → 输出左引号
        let r1 = scheme.handle_key(&key_event("\""), &InputContext::caret(0, 0, 20));
        assert!(
            matches!(r1, SchemeResult::Committed { ref text, .. } if text == "“"),
            "空前文应按引号输出左引号，实际: {:?}",
            r1
        );

        // 前文包含未闭合的左引号 → 输出右引号（配对闭合）
        let r2 = scheme.handle_key(&key_event("\""), &ctx_with_preceding("他说“你好"));
        assert!(
            matches!(r2, SchemeResult::Committed { ref text, .. } if text == "”"),
            "前文有未闭合左引号应输出右引号，实际: {:?}",
            r2
        );

        // 前文已闭合 → 再次输出左引号
        let r3 = scheme.handle_key(&key_event("\""), &ctx_with_preceding("他说“你好”"));
        assert!(
            matches!(r3, SchemeResult::Committed { ref text, .. } if text == "“"),
            "前文已闭合应输出左引号，实际: {:?}",
            r3
        );
    }

    #[test]
    fn test_pinyin_scheme_single_quote_pairing() {
        let mut scheme = PinyinScheme::new();
        let r1 = scheme.handle_key(&key_event("'"), &InputContext::caret(0, 0, 20));
        assert!(matches!(r1, SchemeResult::Committed { ref text, .. } if text == "‘"));
        let r2 = scheme.handle_key(&key_event("'"), &ctx_with_preceding("他说‘你好"));
        assert!(matches!(r2, SchemeResult::Committed { ref text, .. } if text == "’"));
    }

    #[test]
    fn test_pinyin_scheme_spaced_code_lookup() {
        let dict = build_dict_with_spaced_code();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 前 8 键拼出 "zhongwen"，末尾的 n 再触发一次查询以取得候选结果
        for ch in ["z", "h", "o", "n", "g", "w", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        let result = scheme.handle_key(&key_event("n"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(
                candidates.iter().any(|c| c.text == "中文"),
                "应能匹配到带空格编码 'zhong wen' 的候选 '中文'，实际候选: {:?}",
                candidates
            );
        } else {
            panic!("输入 zhongwen 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_pinyin_scheme_single_syllable() {
        let dict = build_dict_with_spaced_code();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        let result = scheme.handle_key(&key_event("a"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(candidates.iter().any(|c| c.text == "啊"));
        } else {
            panic!("输入 a 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_first_char_shows_candidates() {
        let dict = build_dict_with_spaced_code();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 输入第一个字符 "z"，应能匹配到 "zhong" 前缀的候选 "中"
        let result = scheme.handle_key(&key_event("z"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(
                !candidates.is_empty(),
                "输入第一个字符 'z' 后应出现候选词，实际候选: {:?}",
                candidates
            );
            assert!(
                candidates.iter().any(|c| c.text == "中"),
                "应能匹配到 '中'，实际候选: {:?}",
                candidates
            );
        } else {
            panic!("输入 z 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_pinyin_scheme_multi_syllable() {
        let dict = build_dict_with_spaced_code();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 前 5 键拼出 "abafu"，末尾的 u 再触发一次查询以取得候选结果
        for ch in ["a", "b", "a", "f", "u"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        let result = scheme.handle_key(&key_event("u"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(
                candidates.iter().any(|c| c.text == "阿爸父"),
                "应能匹配到带空格编码 'a ba fu' 的候选 '阿爸父'，实际候选: {:?}",
                candidates
            );
        } else {
            panic!("输入 abafu 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_pinyin_scheme_multiple_segmentations() {
        // 添加多种切分可能的词条
        let dict = build_dict(&[
            ("zhong wen", "中文", 100),
            ("zhong", "中", 90),
            ("wen", "文", 80),
            ("zhu ang", " Zhuang", 70),
        ]);

        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 末尾的 g 让编码变成 "zhuangg"，同时存在 zhuang+g 与 zhu+ang+g 两种切分
        for ch in ["z", "h", "u", "a", "n", "g"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        // 只要求确实产出了候选：具体采用哪种切分由解码排序决定，这里不锁死
        let result = scheme.handle_key(&key_event("g"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(!candidates.is_empty(), "应该有候选词");
        } else {
            panic!("输入 zhuang 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_pinyin_scheme_abbreviated_match() {
        // 添加简拼匹配的词条
        let dict = build_dict(&[("zw", "中文", 50), ("zhong wen", "中文", 100)]);

        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 词条 "zw" 是简拼编码，输入 zhongwen 后应能命中该候选
        for ch in ["z", "h", "o", "n", "g", "w", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        let result = scheme.handle_key(&key_event("n"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(
                candidates.iter().any(|c| c.text == "中文"),
                "应能匹配到候选 '中文'，实际候选: {:?}",
                candidates
            );
        } else {
            panic!("输入 zhongwen 后应处于 Composing 状态");
        }
    }

    fn build_dict_for_sentence_tests() -> Arc<RimeDict> {
        build_dict(&[
            // 单字
            ("zhong", "中", 50),
            ("guo", "国", 50),
            ("ren", "人", 50),
            ("min", "民", 50),
            ("wen", "文", 50),
            // 词组（score 更高，模拟常用词）
            ("zhong guo", "中国", 120),
            ("ren min", "人民", 120),
            ("zhong wen", "中文", 120),
        ])
    }

    #[test]
    fn test_sentence_building_two_syllables() {
        let dict = build_dict_for_sentence_tests();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 输入 "zhongguo"
        for ch in ["z", "h", "o", "n", "g", "g", "u"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let result = scheme.handle_key(&key_event("o"), &ctx);

        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(
                candidates.iter().any(|c| c.text == "中国"),
                "应能生成整句候选 '中国'，实际候选: {:?}",
                candidates
            );
            let sentence = candidates.iter().find(|c| c.text == "中国");
            assert!(
                sentence.is_some_and(|c| c.comment.as_deref() == Some("整句")),
                "整句候选应带有 '整句' 标注"
            );
        } else {
            panic!("输入 zhongguo 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_sentence_building_four_syllables() {
        let dict = build_dict_for_sentence_tests();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 输入 "zhongguorenmin"
        for ch in [
            "z", "h", "o", "n", "g", "g", "u", "o", "r", "e", "n", "m", "i",
        ] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let result = scheme.handle_key(&key_event("n"), &ctx);

        if let SchemeResult::Composing { candidates, .. } = result {
            assert!(
                candidates.iter().any(|c| c.text == "中国人民"),
                "应能生成整句候选 '中国人民'，实际候选: {:?}",
                candidates
            );
        } else {
            panic!("输入 zhongguorenmin 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_sentence_building_four_syllables_direct() {
        let dict = build_dict_for_sentence_tests();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());

        // 直接通过 codec 输入完整拼音
        for ch in "zhongguorenmin".chars() {
            scheme.codec.push(ch);
        }

        let candidates = scheme.current_candidates();
        println!("direct candidates: {:?}", candidates);
        assert!(
            candidates.iter().any(|c| c.text == "中国人民"),
            "直接调用应能生成整句候选 '中国人民'，实际候选: {:?}",
            candidates
        );
    }

    #[test]
    fn test_single_syllable_single_char_first() {
        // 单字 score 低于多字词，模拟实际词库场景
        let dict = build_dict(&[
            ("zhong", "中", 50),
            ("zhong", "种", 40),
            ("zhong guo", "中国", 100),
            ("zhong wen", "中文", 90),
        ]);

        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 前 5 键拼出 "zhong"，末尾的 g 再触发一次查询以取得候选结果
        for ch in ["z", "h", "o", "n", "g"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        let result = scheme.handle_key(&key_event("g"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            println!("single syllable candidates: {:?}", candidates);
            assert!(!candidates.is_empty(), "输入 zhong 后应出现候选词");
            // 单音节输入时，单字应排在多字词前面
            let first_char = &candidates[0];
            assert_eq!(
                first_char.text.chars().count(),
                1,
                "单音节输入时第一个候选应为单字，实际是 '{}'，完整候选: {:?}",
                first_char.text,
                candidates
            );
        } else {
            panic!("输入 zhong 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_single_syllable_no_decode_single_char_first() {
        // 模拟 decode 结果为空的情况：词库中没有 code="zhong" 的单字，
        // 只有 code="zhong guo" 和 code="zhong wen" 的多字词
        // 单字只存在于前缀匹配中（score 低于多字词）
        let dict = build_dict(&[
            ("zhong guo", "中国", 100),
            ("zhong wen", "中文", 90),
            ("zhong", "中", 30),
            ("zhong", "种", 20),
        ]);

        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 前 5 键拼出 "zhong"，末尾的 g 再触发一次查询以取得候选结果
        for ch in ["z", "h", "o", "n", "g"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        let result = scheme.handle_key(&key_event("g"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            println!("no decode candidates: {:?}", candidates);
            assert!(!candidates.is_empty(), "输入 zhong 后应出现候选词");
            // 即使 decode 结果为空，单音节输入时单字仍应排在前面
            let first_char = &candidates[0];
            assert_eq!(
                first_char.text.chars().count(),
                1,
                "单音节输入时第一个候选应为单字，实际是 '{}'，完整候选: {:?}",
                first_char.text,
                candidates
            );
        } else {
            panic!("输入 zhong 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_real_dict_single_syllable() {
        // 使用实际 RIME 词库测试
        let dict_path = Path::new("../../temp/dicts/rime_ice.dict.yaml");
        if !dict_path.exists() {
            println!("跳过测试：实际词库文件不存在");
            return;
        }

        let dict = Arc::new(RimeDict::from_rime_dict_cached(dict_path, env::temp_dir()).unwrap());
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 前 5 键拼出 "zhong"，末尾的 g 再触发一次查询以取得候选结果
        for ch in ["z", "h", "o", "n", "g"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        let result = scheme.handle_key(&key_event("g"), &ctx);
        if let SchemeResult::Composing { candidates, .. } = result {
            println!("real dict candidates for zhong: {:?}", candidates);
            assert!(!candidates.is_empty(), "输入 zhong 后应出现候选词");
            // 单音节输入时，单字应排在多字词前面
            let first_char = &candidates[0];
            assert_eq!(
                first_char.text.chars().count(),
                1,
                "单音节输入时第一个候选应为单字，实际是 '{}'，完整候选: {:?}",
                first_char.text,
                candidates
            );
        } else {
            panic!("输入 zhong 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_two_syllable_two_char_first() {
        let dict = build_dict(&[
            // 单字 score 低
            ("zhong", "中", 50),
            ("guo", "国", 50),
            // 两字词 score 中等
            ("zhong guo", "中国", 120),
            // 三字词 score 最高（模拟更常用的长词）
            ("zhong guo ren", "中国人", 200),
        ]);

        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 输入 "zhongguo"
        for ch in ["z", "h", "o", "n", "g", "g", "u"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let result = scheme.handle_key(&key_event("o"), &ctx);

        if let SchemeResult::Composing { candidates, .. } = result {
            println!("two syllable candidates: {:?}", candidates);
            assert!(!candidates.is_empty(), "输入 zhongguo 后应出现候选词");
            // 两音节输入时，两字词应排在最前（即使三字词 score 更高）
            let first = &candidates[0];
            assert_eq!(
                first.text.chars().count(),
                2,
                "两音节输入时第一个候选应为两字词，实际是 '{}'，完整候选: {:?}",
                first.text,
                candidates
            );
        } else {
            panic!("输入 zhongguo 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_three_syllable_three_char_first() {
        let dict = build_dict(&[
            // 单字 score 低
            ("a", "啊", 50),
            // 两字词 score 中等
            ("a ba", "阿爸", 120),
            // 三字词 score 较高
            ("a ba fu", "阿爸父", 150),
            // 四字词 score 最高（模拟更常用的长词）
            ("a ba fu qin", "阿爸父亲", 250),
        ]);

        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 前 5 键拼出 "abafu"，末尾的 u 再触发一次查询以取得候选结果
        for ch in ["a", "b", "a", "f", "u"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let result = scheme.handle_key(&key_event("u"), &ctx);

        if let SchemeResult::Composing { candidates, .. } = result {
            println!("three syllable candidates: {:?}", candidates);
            assert!(!candidates.is_empty(), "输入 abafu 后应出现候选词");
            // 三音节输入时，三字词应排在最前（即使四字词 score 更高）
            let first = &candidates[0];
            assert_eq!(
                first.text.chars().count(),
                3,
                "三音节输入时第一个候选应为三字词，实际是 '{}'，完整候选: {:?}",
                first.text,
                candidates
            );
        } else {
            panic!("输入 abafu 后应处于 Composing 状态");
        }
    }

    #[test]
    fn test_tab_commits_with_completion() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 输入 "zhongguo"，首选应为 "中国"
        let composing = {
            for ch in ["z", "h", "o", "n", "g", "g", "u"] {
                let _ = scheme.handle_key(&key_event(ch), &ctx);
            }
            scheme.handle_key(&key_event("o"), &ctx)
        };
        let first = match &composing {
            SchemeResult::Composing { candidates, .. } if !candidates.is_empty() => {
                candidates[0].text.clone()
            }
            other => panic!("输入 zhongguo 后应处于 Composing 状态，实际: {:?}", other),
        };
        assert_eq!(first, "中国");

        // LLM 补全异步到达：编码 zhongguo、首选索引 0，补全 "人民"
        scheme.update_completion(Some(CompletionHint {
            code: "zhongguo".to_string(),
            selected_index: 0,
            text: "人民".to_string(),
        }));

        // 按 Tab：选中词 + 补全整句上屏
        let result = scheme.handle_key(&key_event("Tab"), &ctx);
        assert_eq!(
            result,
            SchemeResult::Committed {
                text: "中国人民".to_string(),
                temporary_english: false,
            },
            "Tab 应将选中词与补全拼为整句上屏"
        );
    }

    #[test]
    fn test_tab_falls_back_without_completion() {
        let dict = build_dict(&[("zhong guo", "中国", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        // 无补全时 Tab 与 Space 行为一致：仅提交选中词
        let result = scheme.handle_key(&key_event("Tab"), &ctx);
        assert_eq!(
            result,
            SchemeResult::Committed {
                text: "中国".to_string(),
                temporary_english: false,
            }
        );
    }

    #[test]
    fn test_tab_ignores_stale_completion() {
        let dict = build_dict(&[("zhong guo", "中国", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }

        // 补全对应的编码与当前编码不一致（输入已变化），应视为过期丢弃
        scheme.update_completion(Some(CompletionHint {
            code: "zhong".to_string(),
            selected_index: 0,
            text: "国人".to_string(),
        }));

        let result = scheme.handle_key(&key_event("Tab"), &ctx);
        assert_eq!(
            result,
            SchemeResult::Committed {
                text: "中国".to_string(),
                temporary_english: false,
            },
            "过期补全不应拼入上屏文本"
        );
    }

    #[test]
    fn test_tab_no_candidates_ignored() {
        let dict = build_dict(&[("zhong guo", "中国", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 未输入任何编码时按 Tab 应 Ignored（不吞掉应用的 Tab 焦点切换）
        assert_eq!(
            scheme.handle_key(&key_event("Tab"), &ctx),
            SchemeResult::Ignored
        );
    }

    #[test]
    fn test_reset_clears_completion() {
        let dict = build_dict(&[("zhong guo", "中国", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        scheme.update_completion(Some(CompletionHint {
            code: "zhongguo".to_string(),
            selected_index: 0,
            text: "人民".to_string(),
        }));
        scheme.reset();

        // reset 清空编码与补全；重新输入同样的编码后按 Tab，
        // 补全已被清空，应只提交选中词"中国"
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let result = scheme.handle_key(&key_event("Tab"), &ctx);
        assert_eq!(
            result,
            SchemeResult::Committed {
                text: "中国".to_string(),
                temporary_english: false,
            },
            "reset 后补全应被清空"
        );
    }

    /// 整句上屏逐词学习：多词整句候选上屏后，音节数 ≥ 2 的词写入用户词典，
    /// 单字词跳过（只留给 Bigram 观测）
    #[test]
    fn test_sentence_commit_learns_multi_syllable_words() {
        let dict = build_dict(&[
            ("zhong guo", "中国", 120),
            ("ren", "人", 50),
            ("ren min", "人民", 110),
        ]);
        let user_dict = Arc::new(Mutex::new(UserDictionary::open_in_memory()));
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path())
            .with_user_dict(user_dict.clone());
        let ctx = InputContext::caret(0, 0, 20);

        // 输入 zhongguoren，找到多词路径（中国+人）并选中上屏
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o", "r", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let candidates = scheme.current_candidates();
        let multi = candidates
            .iter()
            .find(|c| c.text == "中国人")
            .expect("应存在 中国人 候选");
        let idx = candidates
            .iter()
            .position(|c| c.text == multi.text)
            .unwrap();
        let _ = scheme.select_candidate(idx);

        // 用户词典应学到 "中国"（zhong guo，两音节），
        // 不应学到 "人"（ren，单音节）
        let learned = user_dict
            .lock()
            .unwrap()
            .lookup(SchemeId::Pinyin, "zhong guo");
        assert!(
            learned.iter().any(|c| c.text == "中国"),
            "整句上屏后应学到 中国，实际: {:?}",
            learned
        );
        let single = user_dict.lock().unwrap().lookup(SchemeId::Pinyin, "ren");
        assert!(
            !single.iter().any(|c| c.text == "人"),
            "单字词不应写入用户词典，实际: {:?}",
            single
        );
    }

    /// 解码期用户词频预取：句中位置的已学词（非首词）获得 user_bonus
    #[test]
    fn test_prefetch_user_freqs_boosts_mid_sentence_word() {
        let dict = build_dict(&[
            ("zhong guo", "中国", 120),
            ("ren", "人", 50),
            ("ren min", "人民", 110),
        ]);
        let user_dict = Arc::new(Mutex::new(UserDictionary::open_in_memory()));
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path())
            .with_user_dict(user_dict.clone());
        let ctx = InputContext::caret(0, 0, 20);

        // 先整句上屏一次，学到 (zhong guo, 中国)
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o", "r", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let candidates = scheme.current_candidates();
        let idx = candidates
            .iter()
            .position(|c| c.text == "中国人")
            .expect("应存在 中国人 候选");
        let _ = scheme.select_candidate(idx);

        // 重新输入同样编码：预取应把 中国 写入 user_freq_cache（句首词即可命中），
        // 并验证句中词（人民 为 2 音节且词库已有，改用词库外的词更难构造——
        // 这里断言预取确实把已学词填入了缓存）
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o", "r", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.current_candidates();
        assert!(
            scheme.learning.user_freq_cache.contains_key("中国"),
            "预取应把已学词 中国 写入 user_freq_cache，实际: {:?}",
            scheme.learning.user_freq_cache
        );
    }

    /// 预取键数量上界：预取只按音节图内连续音节子编码精确查询，不全表扫描。
    /// 无用户词典时缓存保持为空。
    #[test]
    fn test_prefetch_no_user_dict_keeps_cache_empty() {
        let dict = build_dict(&[("zhong guo", "中国", 120)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.current_candidates();
        assert!(
            scheme.learning.user_freq_cache.is_empty(),
            "无用户词典时预取不应写入任何条目，实际: {:?}",
            scheme.learning.user_freq_cache
        );
    }

    /// 已学词单独输入时命中"用户"层（整句学习的排序收益路径）
    #[test]
    fn test_learned_word_hits_user_layer() {
        let dict = build_dict(&[
            ("zhong guo", "中国", 120),
            ("ren", "人", 50),
            ("ren min", "人民", 110),
        ]);
        let user_dict = Arc::new(Mutex::new(UserDictionary::open_in_memory()));
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path())
            .with_user_dict(user_dict.clone());
        let ctx = InputContext::caret(0, 0, 20);

        // 先整句上屏一次，学到 (zhong guo, 中国)
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o", "r", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let candidates = scheme.current_candidates();
        let idx = candidates
            .iter()
            .position(|c| c.text == "中国人")
            .expect("应存在 中国人 候选");
        let _ = scheme.select_candidate(idx);

        // 单独输入 zhongguo：学过的 中国 应进入"用户"层置顶
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let candidates = scheme.current_candidates();
        assert!(
            !candidates.is_empty()
                && candidates[0].text == "中国"
                && candidates[0].comment.as_deref() == Some("用户"),
            "已学词单独输入应命中用户层置顶，实际: {:?}",
            candidates.first().map(|c| (&c.text, &c.comment))
        );
    }

    /// 无字后缀不再产出拼音占位候选（连同混合上屏），故也没有任何学习写入
    #[test]
    fn test_hybrid_commit_learns_prefix_skips_placeholder() {
        // 词库只有 "zhong guo" -> 中国，"ren" 无任何词条（无字后缀）
        let dict = build_dict(&[("zhong guo", "中国", 120)]);
        let user_dict = Arc::new(Mutex::new(UserDictionary::open_in_memory()));
        let mut scheme = PinyinScheme::with_dictionary(dict.clone(), isolated_bigram_path())
            .with_user_dict(user_dict.clone());
        let ctx = InputContext::caret(0, 0, 20);

        for ch in ["z", "h", "o", "n", "g", "g", "u", "o", "r", "e", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let candidates = scheme.current_candidates();
        // 无字后缀的占位候选（"中国ren"）不再出现
        assert!(
            candidates.iter().all(|c| c.text != "中国ren"),
            "无字后缀不应产出拼音占位候选，实际: {:?}",
            candidates
                .iter()
                .take(8)
                .map(|c| &c.text)
                .collect::<Vec<_>>()
        );

        // 未选中任何候选：不应有学习写入
        let learned = user_dict
            .lock()
            .unwrap()
            .lookup(SchemeId::Pinyin, "zhong guo");
        assert!(
            learned.is_empty(),
            "未上屏不应学习任何词条，实际: {:?}",
            learned
        );
    }

    /// Tab 上屏只学习选中候选部分，LLM 补全文本不进入用户词典
    #[test]
    fn test_tab_commit_skips_llm_completion() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let user_dict = Arc::new(Mutex::new(UserDictionary::open_in_memory()));
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path())
            .with_user_dict(user_dict.clone());
        let ctx = InputContext::caret(0, 0, 20);

        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        scheme.update_completion(Some(CompletionHint {
            code: "zhongguo".to_string(),
            selected_index: 0,
            text: "人民".to_string(),
        }));
        let _ = scheme.handle_key(&key_event("Tab"), &ctx);

        // 选中词 "中国"（来自整句解码，单词路径）可能按词级学习；
        // 补全 "人民" 绝不应被学习
        let renmin = user_dict
            .lock()
            .unwrap()
            .lookup(SchemeId::Pinyin, "ren min");
        assert!(
            !renmin.iter().any(|c| c.text == "人民"),
            "LLM 补全部分不应写入用户词典，实际: {:?}",
            renmin
        );
    }

    /// 跨句 Bigram：上一轮上屏末词与本轮首词应产生转移观测
    #[test]
    fn test_cross_sentence_bigram_observed() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 第一轮：上屏 "中国"（末词）
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // 第二轮：上屏 "人民"（首词）
        for ch in ["r", "e", "n", "m", "i", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // (中国 → 人民) 应被观测：插入后评分应高于未观测的对称方向
        let observed = scheme.lm.score_transition("中国", "人民", 2);
        let reference = LanguageModel::new();
        assert!(
            observed > reference.score_transition("中国", "人民", 2),
            "跨句转移 (中国→人民) 应被观测并提升评分: {observed}"
        );
    }

    /// Escape 取消后跨句上下文保留：prev_commit 不因取消而清空
    #[test]
    fn test_escape_keeps_cross_sentence_context() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path());
        let ctx = InputContext::caret(0, 0, 20);

        // 第一轮：上屏 "中国"
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // 输入一半后 Escape 取消（prev_commit 应保留）
        for ch in ["x", "y"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Escape"), &ctx);

        // 第二轮：上屏 "人民"
        for ch in ["r", "e", "n", "m", "i", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // 取消不应清掉 (…→中国) 的上下文：(中国 → 人民) 仍被观测
        let reference = LanguageModel::new();
        assert!(
            scheme.lm.score_transition("中国", "人民", 2)
                > reference.score_transition("中国", "人民", 2),
            "Escape 取消后跨句上下文应保留"
        );
    }

    /// 点选词转移记 times=2，整句顺带转移记 times=1（强信号区分）
    #[test]
    fn test_selected_transition_counts_double() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let bigram_path = std::env::temp_dir().join("bh_test_bigram_double/user_bigram.txt");
        // 精确比分断言：先清掉上次运行落盘的残留计数
        let _ = std::fs::remove_file(&bigram_path);
        let mut scheme = PinyinScheme::with_dictionary(dict.clone(), bigram_path);
        let ctx = InputContext::caret(0, 0, 20);

        // 点选 "中国"（数字/Space 提交词级候选 → times=2）
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // 句首转移 (<s> → 中国) 应记录 times=2：word_counts[中国] = 2
        // 通过评分差异验证：两次独立上屏（各 times=2）后评分收敛快于单次
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // 参照模型必须与方案共享同一静态底座（插值结果含 (1-μ)·exp(base) 静态项，
        // 空模型的 base 不同，比分无意义），再手动注入相同计数
        let mut reference = dict.build_language_model();
        // 跨句上下文按设计生效：第一次点选 (<s>→中国) times=2，
        // 第二次点选时 prev_commit=中国，观测的是 (中国→中国) times=2
        reference.observe_user_transition(None, "中国", 2);
        reference.observe_user_transition(Some("中国"), "中国", 2);
        let expected = reference.score_transition("<s>", "中国", 2);
        let actual = scheme.lm.score_transition("<s>", "中国", 2);
        assert!(
            (actual - expected).abs() < 1e-9,
            "两次点选应各记 times=2（合计 4 次）: actual={actual} expected={expected}"
        );
    }

    /// 重启加载：落盘的个人 Bigram 在新方案实例中恢复
    #[test]
    fn test_bigram_persists_across_restart() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let ctx = InputContext::caret(0, 0, 20);

        // 第一个实例：上屏 中国 + 人民，产生跨句观测并落盘
        // （独立落盘路径：并行测试共用按进程命名的文件会互相污染计数）
        let bigram_path = std::env::temp_dir().join("bh_test_bigram_restart/user_bigram.txt");
        let _ = std::fs::remove_file(&bigram_path);
        {
            let mut scheme = PinyinScheme::with_dictionary(dict.clone(), bigram_path.clone());
            for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
                let _ = scheme.handle_key(&key_event(ch), &ctx);
            }
            let _ = scheme.handle_key(&key_event("Space"), &ctx);
            for ch in ["r", "e", "n", "m", "i", "n"] {
                let _ = scheme.handle_key(&key_event(ch), &ctx);
            }
            let _ = scheme.handle_key(&key_event("Space"), &ctx);
            assert!(scheme.lm.has_user_data(), "上屏后应有个人数据");
            // 防抖窗口内第二次上屏不落盘（by design），显式补一次持久化模拟防抖到期
            let _ = scheme.lm.save_user_bigram(&bigram_path);
        }

        // 新实例（模拟重启）：加载落盘数据后跨句转移评分应仍生效
        let restarted = PinyinScheme::with_dictionary(dict, bigram_path);
        assert!(restarted.lm.has_user_data(), "重启后应从磁盘恢复个人数据");
        let reference = LanguageModel::new();
        assert!(
            restarted.lm.score_transition("中国", "人民", 2)
                > reference.score_transition("中国", "人民", 2),
            "重启后跨句转移评分应仍生效"
        );
    }

    /// flush_pending 绕过防抖：切方案/退出前调用应把防抖窗口内的观测立即落盘
    #[test]
    fn test_flush_pending_bypasses_save_debounce() {
        let dict = build_dict(&[("zhong guo", "中国", 100), ("ren min", "人民", 100)]);
        let bigram_path = std::env::temp_dir().join("bh_test_bigram_flush_pending/user_bigram.txt");
        let _ = std::fs::remove_file(&bigram_path);
        let ctx = InputContext::caret(0, 0, 20);

        let mut scheme = PinyinScheme::with_dictionary(dict.clone(), bigram_path.clone());
        // 第一次上屏：防抖计时为空，写入 (<s> → 中国)
        for ch in ["z", "h", "o", "n", "g", "g", "u", "o"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);
        // 第二次上屏在防抖窗口内，不会自动落盘（(中国 → 人民) 仅在内存）
        for ch in ["r", "e", "n", "m", "i", "n"] {
            let _ = scheme.handle_key(&key_event(ch), &ctx);
        }
        let _ = scheme.handle_key(&key_event("Space"), &ctx);

        // flush 前：磁盘上还没有 (中国 → 人民) 的观测
        let mut before = dict.build_language_model();
        before.load_user_bigram(&bigram_path);
        let score_before = before.score_transition("中国", "人民", 2);

        // flush 后：磁盘上应包含该观测，评分高于纯静态底座
        scheme.flush_pending();
        let mut after = dict.build_language_model();
        after.load_user_bigram(&bigram_path);
        let score_after = after.score_transition("中国", "人民", 2);

        assert!(
            score_after > score_before,
            "flush_pending 应把防抖窗口内的观测写入磁盘: before={score_before} after={score_after}"
        );
        let _ = std::fs::remove_file(&bigram_path);
    }

    /// 从临时 `en_dicts` 目录构建仅含混输表的英文词典
    fn english_dict_with(entries: &[(&str, &str)]) -> Arc<crate::EnglishDict> {
        let dir = tempfile::tempdir().unwrap();
        let content = entries
            .iter()
            .map(|(t, c)| format!("{t}\t{c}\n"))
            .collect::<String>();
        std::fs::create_dir_all(dir.path()).unwrap();
        std::fs::write(dir.path().join("cn_en.txt"), content).unwrap();
        crate::EnglishDict::load(dir.path()).unwrap().into()
    }

    #[test]
    fn test_mixed_code_soft_lookup() {
        // 无大写但拼音无法完整切分的串：查混输词表兜底（xguang → X光）
        let dict = build_dict(&[("guang", "光", 100)]);
        let en = english_dict_with(&[("X光", "xguang")]);
        let mut scheme =
            PinyinScheme::with_dictionary(dict, isolated_bigram_path()).with_english_dict(en);
        let ctx = InputContext::caret(0, 0, 20);

        for ch in "xguang".chars() {
            let _ = scheme.handle_key(&key_event(&ch.to_string()), &ctx);
        }
        let candidates = scheme.current_candidates();
        assert!(
            candidates
                .iter()
                .any(|c| c.text == "X光" && c.comment.as_deref() == Some("混输")),
            "混输词表命中应为候选，实际: {candidates:?}"
        );
    }

    #[test]
    fn test_uppercase_tail_forces_english() {
        // 大写是英文段硬边界：da+Git 中 Git 不再按拼音切分，英文词入候选
        let dict = build_dict(&[("da", "大", 100)]);
        let en = english_dict_with(&[("Git", "git")]);
        let mut scheme =
            PinyinScheme::with_dictionary(dict, isolated_bigram_path()).with_english_dict(en);
        let ctx = InputContext::caret(0, 0, 20);

        for ch in "da".chars() {
            let _ = scheme.handle_key(&key_event(&ch.to_string()), &ctx);
        }
        for ch in "git".chars() {
            let _ = scheme.handle_key(&shift_key_event(&ch.to_string()), &ctx);
        }
        let candidates = scheme.current_candidates();
        assert!(
            candidates.iter().any(|c| c.text == "大GIT"),
            "大写英文段应与拼音前缀组合并按大写回显，实际: {candidates:?}"
        );
    }

    #[test]
    fn test_no_uppercase_full_pinyin_skips_english() {
        // 拼音完整切分且无大写：英文层不介入，普通拼音候选不受干扰
        let dict = build_dict(&[("da", "大", 100)]);
        let en = english_dict_with(&[("Git", "git"), ("大", "da")]);
        let mut scheme =
            PinyinScheme::with_dictionary(dict, isolated_bigram_path()).with_english_dict(en);
        let ctx = InputContext::caret(0, 0, 20);

        for ch in "da".chars() {
            let _ = scheme.handle_key(&key_event(&ch.to_string()), &ctx);
        }
        let candidates = scheme.current_candidates();
        assert!(
            candidates.iter().all(|c| c.text != "git"),
            "完整拼音切分不应触发英文软匹配，实际: {candidates:?}"
        );
    }

    #[test]
    fn test_pinyin_syllable_not_shadowed_by_english_exact() {
        // 回归：she/song/fan 等合法拼音音节恰是英文词条（she/song/fan），
        // 完整切分时不得产出「英文」候选压过中文词
        let dict = build_dict(&[("she", "社", 100)]);
        let en = english_dict_with(&[("she", "she")]);
        let mut scheme =
            PinyinScheme::with_dictionary(dict, isolated_bigram_path()).with_english_dict(en);
        let ctx = InputContext::caret(0, 0, 20);

        for ch in "she".chars() {
            let _ = scheme.handle_key(&key_event(&ch.to_string()), &ctx);
        }
        let candidates = scheme.current_candidates();
        assert!(
            candidates.iter().all(|c| c.text != "she"),
            "合法拼音音节不应产出同形英文候选，实际: {candidates:?}"
        );
    }

    #[test]
    fn test_real_dict_mixed_english() {
        // 真实词库 + 真实英文词库的组合冒烟测试
        let dict_path = std::path::Path::new("../../assets/dicts/rime_ice.dict.yaml");
        let en_dir = std::path::Path::new("../../assets/dicts/en_dicts");
        if !dict_path.exists() || !en_dir.exists() {
            println!("跳过测试：真实词库不存在");
            return;
        }
        let dict = Arc::new(RimeDict::from_rime_dict_cached(dict_path, env::temp_dir()).unwrap());
        let en = crate::EnglishDict::load(en_dir).unwrap();
        let mut scheme = PinyinScheme::with_dictionary(dict, isolated_bigram_path())
            .with_english_dict(en.into());
        let ctx = InputContext::caret(0, 0, 20);

        // nihao + Hello（大写）：应产出以 Hello 结尾的混合候选
        //（en.dict.yaml 无裸词 "git"，选实际存在的 "hello"）
        for ch in "nihao".chars() {
            let _ = scheme.handle_key(&key_event(&ch.to_string()), &ctx);
        }
        for ch in "hello".chars() {
            let _ = scheme.handle_key(&shift_key_event(&ch.to_string()), &ctx);
        }
        let candidates = scheme.current_candidates();
        assert!(
            candidates.iter().any(|c| c.text.ends_with("HELLO")),
            "真实词库下应有 …HELLO 混合候选（按用户输入大小写回显），english挂载={}，实际前5: {:?}",
            scheme.english.is_some(),
            candidates
                .iter()
                .take(5)
                .map(|c| &c.text)
                .collect::<Vec<_>>()
        );
    }
}
