//! 音节图到候选整句的动态规划（维特比）解码器。
//!
//! 词图按音节位置分槽、以词典词条为边，每槽只保留 beam 内的最优状态，
//! 回溯指针重建整句而非逐边克隆文本；无完整覆盖时依次回退混合拼接与
//! 最长前缀，保证任何输入都能产出可上屏的部分结果。

use crate::{Dictionary, LanguageModel, SyllableGraph};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use tracing::debug;

/// 解码结果
#[derive(Debug, Clone, PartialEq)]
pub struct DecodeResult {
    /// 完整汉字文本
    pub text: String,
    /// 综合评分（越高越好）
    pub score: f64,
    /// 分词结果（每个词的汉字）
    pub words: Vec<String>,
    /// 每个词的拼音编码（空格分隔音节）。
    ///
    /// 与 [`Self::words`] **严格一一对应**（下标相同即为同一个词），
    /// 供整句逐词学习使用；混合结果的拼音占位段编码为空串。
    pub word_codes: Vec<String>,
    /// 是否为部分覆盖的混合结果（前缀词 + 单字/拼音后缀）
    pub is_partial: bool,
}

/// 词图边：从音节图位置 start 到 end 的一个候选词
#[derive(Debug, Clone)]
struct WordEdge {
    end_pos: usize,
    text: Arc<str>,
    /// 该词匹配的拼音编码（空格分隔音节），供整句逐词学习使用
    code: Arc<str>,
    base_score: f64,
    syllable_count: usize,
}

/// 维特比解码状态（回溯指针式）
///
/// 只保存最后一个词与父状态索引，不再逐边克隆整条 text/words，
/// 整句在解码结束后沿回溯链重建。
#[derive(Debug, Clone)]
struct ViterbiState {
    score: f64,
    /// 父状态位置 (音节位置, 该位置的状态索引)；起点（<s>）为 None
    prev: Option<(usize, usize)>,
    /// 到达本状态所用的词（即词边文本），回溯重建整句时使用
    last_word: Arc<str>,
    /// 到达本状态所用词的拼音编码，与 last_word 一一对应
    last_code: Arc<str>,
}

/// 评分配置参数
#[derive(Debug, Clone)]
pub struct ScoringConfig {
    /// 多字词偏好系数（每个音节）
    pub word_preference_factor: f64,
    /// 完整覆盖整句的多字词奖励
    pub coverage_bonus: f64,
    /// 混合拼接回退惩罚
    pub hybrid_penalty: f64,
    /// 未覆盖音节惩罚系数（每个音节）
    pub uncovered_penalty_factor: f64,
    /// 最终保底回退惩罚
    pub final_fallback_penalty: f64,
    /// 长词奖励系数（每个音节，仅在无语言模型时使用）
    pub long_word_bonus: f64,
    /// 用户词频奖励系数
    pub user_freq_factor: f64,
}

/// 默认系数按「多字词优先、整句完整覆盖优先」校准：覆盖奖励（80）
/// 远高于单词偏好（每音节 15），使整词路径压过单字拼接；混合拼接惩罚
/// 与未覆盖惩罚按音节累加，避免残缺路径仅凭高频词胜出。
impl Default for ScoringConfig {
    fn default() -> Self {
        Self {
            word_preference_factor: 15.0,
            coverage_bonus: 80.0,
            hybrid_penalty: 3.0,
            uncovered_penalty_factor: 0.5,
            final_fallback_penalty: 5.0,
            long_word_bonus: 1.0,
            user_freq_factor: 3.0,
        }
    }
}

/// 评分配置构建器
#[derive(Debug, Default)]
pub struct ScoringConfigBuilder {
    config: ScoringConfig,
}

impl ScoringConfigBuilder {
    pub fn word_preference_factor(mut self, v: f64) -> Self {
        self.config.word_preference_factor = v;
        self
    }

    pub fn coverage_bonus(mut self, v: f64) -> Self {
        self.config.coverage_bonus = v;
        self
    }

    pub fn hybrid_penalty(mut self, v: f64) -> Self {
        self.config.hybrid_penalty = v;
        self
    }

    pub fn uncovered_penalty_factor(mut self, v: f64) -> Self {
        self.config.uncovered_penalty_factor = v;
        self
    }

    pub fn final_fallback_penalty(mut self, v: f64) -> Self {
        self.config.final_fallback_penalty = v;
        self
    }

    pub fn long_word_bonus(mut self, v: f64) -> Self {
        self.config.long_word_bonus = v;
        self
    }

    pub fn user_freq_factor(mut self, v: f64) -> Self {
        self.config.user_freq_factor = v;
        self
    }

    pub fn build(self) -> ScoringConfig {
        self.config
    }
}

impl ScoringConfig {
    pub fn builder() -> ScoringConfigBuilder {
        ScoringConfigBuilder::default()
    }
}

/// 词图与预取共用的词长上限（音节数，过大徒增词图边数与预取查询数）
pub const MAX_WORD_SYLLABLES: usize = 8;

/// 从 `start` 出发深度优先遍历音节图，枚举长度不超过 `max_syllables` 的连续音节子编码，
/// 对每个可达前缀调用 `visit(end_pos, spaced_code, syllable_count)`
/// （`spaced_code` 为空格分隔音节，如 `"zhong guo"`）。
///
/// 词图建边（[`GraphDecoder::build_word_edges`]）与解码前用户词频预取
/// （`scheme_helpers::collect_sub_codes`）共用本函数，保证两者覆盖的音节组合范围一致。
pub fn for_each_syllable_prefix(
    graph: &SyllableGraph,
    start: usize,
    max_syllables: usize,
    mut visit: impl FnMut(usize, &str, usize),
) {
    let n = graph.total_len();
    let mut stack: Vec<(usize, String, usize)> = Vec::new();
    for (end, syllable) in graph.edges_from(start) {
        stack.push((*end, syllable.clone(), 1));
    }
    while let Some((pos, spaced_code, syllable_count)) = stack.pop() {
        visit(pos, &spaced_code, syllable_count);
        // 继续延伸：音节数未超限且还有后续边
        if syllable_count < max_syllables && pos < n {
            for (next_end, next_syllable) in graph.edges_from(pos) {
                let mut prefix = String::with_capacity(spaced_code.len() + 1 + next_syllable.len());
                prefix.push_str(&spaced_code);
                prefix.push(' ');
                prefix.push_str(next_syllable);
                stack.push((*next_end, prefix, syllable_count + 1));
            }
        }
    }
}

/// 词图构建器与维特比解码器
pub struct GraphDecoder<'a> {
    dict: &'a dyn Dictionary,
    lm: Option<&'a LanguageModel>,
    user_freqs: Option<&'a FxHashMap<String, i64>>,
    /// 每槽保留的最优状态数：小 beam 抑制词图状态组合爆炸，默认 10
    /// 足以覆盖同音词歧义，又不至于让候选整句列表膨胀。
    beam_width: usize,
    /// 词边最大音节数，与解码前的用户词频预取共用 [`MAX_WORD_SYLLABLES`]
    max_word_syllables: usize,
    config: ScoringConfig,
}

impl<'a> GraphDecoder<'a> {
    pub fn new(dict: &'a dyn Dictionary) -> Self {
        Self {
            dict,
            lm: None,
            user_freqs: None,
            beam_width: 10,
            max_word_syllables: MAX_WORD_SYLLABLES,
            config: ScoringConfig::default(),
        }
    }

    pub fn with_lm(mut self, lm: &'a LanguageModel) -> Self {
        self.lm = Some(lm);
        self
    }

    pub fn with_user_freqs(mut self, freqs: &'a FxHashMap<String, i64>) -> Self {
        self.user_freqs = Some(freqs);
        self
    }

    /// 对音节图执行维特比解码，返回候选整句列表。
    ///
    /// 回退链（完整覆盖 → 混合拼接 → 最长前缀）优先保留首选词；
    /// 部分覆盖结果以 [`DecodeResult::is_partial`] 标记。
    pub fn decode(&self, graph: &SyllableGraph) -> Vec<DecodeResult> {
        let word_edges = self.build_word_edges(graph);
        let n = graph.total_len();

        debug!(
            "decode start: n={}, word_edges={}",
            n,
            word_edges.iter().map(Vec::len).sum::<usize>()
        );

        let dp = self.run_viterbi_decode(&word_edges, n);

        let mut results = self.collect_full_coverage_results(&dp, n);
        if results.is_empty() {
            results = self.fallback_hybrid_assembly(&dp, graph, n);
        }

        self.sort_and_dedup_results(&mut results);
        results
    }

    /// 执行维特比 DP 解码，返回每个音节位置的 beam 状态集合（每槽最多 `beam_width` 条）。
    fn run_viterbi_decode(&self, word_edges: &[Vec<WordEdge>], n: usize) -> Vec<Vec<ViterbiState>> {
        let mut dp: Vec<Vec<ViterbiState>> = vec![Vec::new(); n + 1];
        dp[0].push(ViterbiState {
            score: 0.0,
            prev: None,
            last_word: Arc::from("<s>"),
            last_code: Arc::from(""),
        });

        for i in 0..=n {
            if dp[i].len() > self.beam_width {
                dp[i].sort_by(|a, b| b.score.total_cmp(&a.score));
                dp[i].truncate(self.beam_width);
            }

            if dp[i].is_empty() {
                continue;
            }

            // 词边终点恒大于起点（音节边长度为正是前提），dp[i] 与目标槽位互不相交，
            // 用 split_at_mut 同时拿到源状态与目标槽位，避免克隆整份状态列表。
            let (before, after) = dp.split_at_mut(i + 1);
            for edge in &word_edges[i] {
                for (state_idx, state) in before[i].iter().enumerate() {
                    let new_score = self.calculate_edge_score(state, edge, i, n);
                    after[edge.end_pos - i - 1].push(ViterbiState {
                        score: new_score,
                        prev: Some((i, state_idx)),
                        last_word: Arc::clone(&edge.text),
                        last_code: Arc::clone(&edge.code),
                    });
                }
            }
        }

        dp
    }

    /// 当前状态经 `edge` 转移后的新分数。
    ///
    /// 无语言模型时用「每音节长词奖励」替代 LM 打分，保证纯词库模式
    /// 仍偏向长词；词条自身分数取 `ln` 压缩，避免高频词线性碾压转移概率。
    fn calculate_edge_score(
        &self,
        state: &ViterbiState,
        edge: &WordEdge,
        start_pos: usize,
        total_len: usize,
    ) -> f64 {
        let last_word = &state.last_word;
        let lm_score = if let Some(lm) = self.lm {
            lm.score_transition(last_word, &edge.text, edge.syllable_count)
        } else {
            edge.syllable_count as f64 * self.config.long_word_bonus
        };
        let user_bonus = self.user_bonus(&edge.text);
        let base_score = (edge.base_score + 1.0).ln();
        let word_preference = if edge.syllable_count >= 2 {
            edge.syllable_count as f64 * self.config.word_preference_factor
        } else {
            0.0
        };
        let coverage_bonus =
            if start_pos == 0 && edge.end_pos == total_len && edge.syllable_count >= 2 {
                self.config.coverage_bonus
            } else {
                0.0
            };

        state.score + lm_score + base_score + word_preference + coverage_bonus + user_bonus
    }

    /// 沿回溯指针重建 (完整文本, 分词列表, 分词编码列表)，words[0] 为 <s> 哨兵。
    fn rebuild_path(
        &self,
        dp: &[Vec<ViterbiState>],
        pos: usize,
        idx: usize,
    ) -> (String, Vec<String>, Vec<String>) {
        let mut words_rev = Vec::new();
        let mut codes_rev = Vec::new();
        let (mut pos, mut idx) = (pos, idx);
        loop {
            let st = &dp[pos][idx];
            words_rev.push(st.last_word.to_string());
            codes_rev.push(st.last_code.to_string());
            match st.prev {
                Some((p, k)) => {
                    pos = p;
                    idx = k;
                }
                None => break,
            }
        }
        words_rev.reverse();
        codes_rev.reverse();
        // split_off(1) 一次切片移除 <s> 哨兵，避免 [1..] 两次独立切片分配
        let words = words_rev.split_off(1);
        let codes = codes_rev.split_off(1);
        let text = words.concat();
        (text, words, codes)
    }

    /// 收集完整覆盖到音节末尾的结果。
    fn collect_full_coverage_results(
        &self,
        dp: &[Vec<ViterbiState>],
        n: usize,
    ) -> Vec<DecodeResult> {
        let mut results = Vec::new();
        if let Some(final_states) = dp.get(n) {
            for (idx, state) in final_states.iter().enumerate() {
                let (text, words, word_codes) = self.rebuild_path(dp, n, idx);
                results.push(DecodeResult {
                    text,
                    score: state.score,
                    words,
                    word_codes,
                    is_partial: false,
                });
            }
        }
        debug!(
            "decode full-coverage results: count={}, texts={:?}",
            results.len(),
            results.iter().map(|r| &r.text).collect::<Vec<_>>()
        );
        results
    }

    /// 无完整覆盖时，回退到混合拼接：最长前缀 + 单字后缀。
    fn fallback_hybrid_assembly(
        &self,
        dp: &[Vec<ViterbiState>],
        graph: &SyllableGraph,
        n: usize,
    ) -> Vec<DecodeResult> {
        debug!("decode: no full coverage, falling back to hybrid");

        for end in (1..=n).rev() {
            let Some(states) = dp.get(end) else { continue };
            if states.is_empty() {
                continue;
            }

            let fallback_suffixes = self.fallback_for_range(graph, end, n);
            if fallback_suffixes.is_empty() {
                continue;
            }

            let uncovered_penalty = (n - end) as f64 * self.config.uncovered_penalty_factor;
            let mut hybrid_results = Vec::new();

            for (state_idx, state) in states.iter().enumerate().take(self.beam_width) {
                let (state_text, state_words, state_codes) = self.rebuild_path(dp, end, state_idx);
                for (suffix_segments, suffix_codes, suffix_score) in &fallback_suffixes {
                    let text = state_text.clone() + &suffix_segments.join("");
                    // 混合结果：前缀沿用回溯链的词级编码，后缀逐音节成词；
                    // 占位段（无单字候选）编码为空串，学习侧跳过空编码对
                    let mut words = state_words.clone();
                    let mut codes = state_codes.clone();
                    words.extend(suffix_segments.iter().cloned());
                    codes.extend(suffix_codes.iter().cloned());
                    let score =
                        state.score + suffix_score - self.config.hybrid_penalty - uncovered_penalty;
                    hybrid_results.push(DecodeResult {
                        text,
                        score,
                        words,
                        word_codes: codes,
                        is_partial: true,
                    });
                }
            }

            if !hybrid_results.is_empty() {
                debug!(
                    "decode hybrid results: count={}, texts={:?}",
                    hybrid_results.len(),
                    hybrid_results.iter().map(|r| &r.text).collect::<Vec<_>>()
                );
                return hybrid_results;
            }
        }

        self.fallback_to_longest_prefix(dp, n)
    }

    /// 最终保底：返回可达的最长前缀作为部分结果。
    fn fallback_to_longest_prefix(&self, dp: &[Vec<ViterbiState>], n: usize) -> Vec<DecodeResult> {
        for end in (1..=n).rev() {
            if let Some(states) = dp.get(end)
                && let Some(best) = states.first()
            {
                let (text, words, word_codes) = self.rebuild_path(dp, end, 0);
                return vec![DecodeResult {
                    text,
                    score: best.score - self.config.final_fallback_penalty,
                    words,
                    word_codes,
                    is_partial: true,
                }];
            }
        }
        Vec::new()
    }

    /// 对结果按分数降序排列并去重。
    fn sort_and_dedup_results(&self, results: &mut Vec<DecodeResult>) {
        results.sort_by(|a, b| b.score.total_cmp(&a.score));
        results.dedup_by(|a, b| a.text == b.text);

        debug!(
            "decode end: final_results count={}, top5={:?}",
            results.len(),
            results
                .iter()
                .take(5)
                .map(|r| (&r.text, r.score, r.is_partial))
                .collect::<Vec<_>>()
        );
    }

    // ------------------------------------------------------------------
    // 内部方法：词图构建与回退拼接，仅供 decode 调用
    // ------------------------------------------------------------------

    /// 从音节图构建词图边
    ///
    /// 遍历音节图的每个起始位置，沿着合法音节路径前进，
    /// 实时查询词典获取匹配的词，生成词边。
    fn build_word_edges(&self, graph: &SyllableGraph) -> Vec<Vec<WordEdge>> {
        let n = graph.total_len();
        let mut word_edges: Vec<Vec<WordEdge>> = vec![Vec::new(); n + 1];

        for (start, edges) in word_edges.iter_mut().enumerate() {
            // 实时查询词典，枚举从 start 出发的所有合法词
            for_each_syllable_prefix(graph, start, self.max_word_syllables, |pos, code, count| {
                for cand in self.dict.lookup(code) {
                    edges.push(WordEdge {
                        end_pos: pos,
                        text: Arc::from(cand.text.as_str()),
                        code: Arc::from(code),
                        base_score: cand.score as f64,
                        syllable_count: count,
                    });
                }
            });
        }

        word_edges
    }

    /// 用户词频 bonus：取 `ln(freq + 1)` 压缩量级，防止高频词以线性优势
    /// 碾压词库评分。
    fn user_bonus(&self, text: &str) -> f64 {
        self.user_freqs
            .and_then(|m| m.get(text))
            .map_or(0.0, |&freq| {
                (freq as f64 + 1.0).ln() * self.config.user_freq_factor
            })
    }

    /// 对给定字节范围 [start, end) 内的每个音节查询单字候选，
    /// 返回拼接后的 (逐音节文本段, 逐音节编码列表, 分数) 列表（top-k 组合）。
    /// 文本段与编码一一对应，供混合结果的词级学习使用；文本 = 段拼接。
    ///
    /// 如果某个音节无单字候选，保留原拼音字母作为占位并施加惩罚，编码为空串。
    fn fallback_for_range(
        &self,
        graph: &SyllableGraph,
        start: usize,
        end: usize,
    ) -> Vec<(Vec<String>, Vec<String>, f64)> {
        debug!("fallback_for_range: start={}, end={}", start, end);
        let Some(syllables) = graph.find_path_from(start) else {
            debug!("fallback_for_range: no path from start={}", start);
            return Vec::new();
        };

        let mut results = vec![(Vec::<String>::new(), Vec::<String>::new(), 0.0)];
        let mut pos = start;

        for syllable in &syllables {
            let next_pos = pos + syllable.len();
            if next_pos > end {
                break;
            }

            let candidates = self.dict.lookup(syllable);
            let mut new_results = Vec::new();

            if candidates.is_empty() {
                // 无单字匹配，用拼音占位并固定扣 5 分，使其排在真实候选之后；
                // 编码留空（学习侧跳过）
                for (segments, codes, score) in results {
                    let mut s = segments;
                    s.push(syllable.clone());
                    let mut c = codes;
                    c.push(String::new());
                    new_results.push((s, c, score - 5.0));
                }
            } else {
                for (segments, codes, score) in results {
                    for cand in &candidates {
                        let mut s = segments.clone();
                        s.push(cand.text.clone());
                        let mut c = codes.clone();
                        c.push(syllable.clone());
                        let sc = score + (cand.score as f64 + 1.0).ln();
                        new_results.push((s, c, sc));
                    }
                }
            }

            results = new_results;
            results.sort_by(|a, b| b.2.total_cmp(&a.2));
            // 每步只保留 top-5 组合：组合数随音节数与候选数指数增长，
            // 5 条足以覆盖常见单字歧义，又不会拖慢长句回退
            results.truncate(5);
            pos = next_pos;

            if pos >= end {
                break;
            }
        }

        if pos < end {
            // 未能覆盖到 end，返回空表示失败
            debug!(
                "fallback_for_range: failed to cover to end={}, pos={}",
                end, pos
            );
            Vec::new()
        } else {
            debug!(
                "fallback_for_range: results count={}, top3={:?}",
                results.len(),
                results.iter().take(3).collect::<Vec<_>>()
            );
            results
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LanguageModel, RawEntry, RimeDict};
    use black_hole_shared::Candidate;

    fn cand(text: &str, score: i64) -> Candidate {
        Candidate {
            text: text.to_string(),
            comment: None,
            score,
        }
    }

    /// 从 (code, text, weight) 三元组构建测试词典
    fn build_dict(entries: &[(&str, &str, i64)]) -> RimeDict {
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
        .unwrap()
    }

    fn build_test_dict() -> RimeDict {
        build_dict(&[
            ("zhong", "中", 50),
            ("guo", "国", 50),
            ("ren", "人", 50),
            ("zhong guo", "中国", 120),
            ("zhong guo ren", "中国人", 100),
            ("ren min", "人民", 120),
        ])
    }

    fn build_test_lm() -> LanguageModel {
        let entries = vec![
            ("zhong".to_string(), vec![cand("中", 50)]),
            ("guo".to_string(), vec![cand("国", 50)]),
            ("ren".to_string(), vec![cand("人", 50)]),
            ("zhong guo".to_string(), vec![cand("中国", 120)]),
            ("zhong guo ren".to_string(), vec![cand("中国人", 100)]),
            ("ren min".to_string(), vec![cand("人民", 120)]),
        ];
        LanguageModel::from_entries(&entries)
    }

    #[test]
    fn test_decode_zhongguo() {
        let dict = build_test_dict();
        let lm = build_test_lm();
        let decoder = GraphDecoder::new(&dict).with_lm(&lm);

        // 音节图: zhong(0-5) -> guo(5-8)
        let graph =
            SyllableGraph::from_single_segmentation(&["zhong".to_string(), "guo".to_string()]);

        let results = decoder.decode(&graph);
        assert!(!results.is_empty());

        // 最高分应该是 "中国"（长词偏好 + 高频）
        assert_eq!(results[0].text, "中国");
        // 词级编码与分词一一对应
        assert_eq!(results[0].words, vec!["中国".to_string()]);
        assert_eq!(results[0].word_codes, vec!["zhong guo".to_string()]);
    }

    #[test]
    fn test_decode_zhongguoren() {
        let dict = build_test_dict();
        let lm = build_test_lm();
        let decoder = GraphDecoder::new(&dict).with_lm(&lm);

        let graph = SyllableGraph::from_single_segmentation(&[
            "zhong".to_string(),
            "guo".to_string(),
            "ren".to_string(),
        ]);

        let results = decoder.decode(&graph);
        assert!(!results.is_empty());

        // 应该优先 "中国人" 而非 "中国"+"人"
        assert_eq!(results[0].text, "中国人");
        assert_eq!(results[0].words, vec!["中国人".to_string()]);
        assert_eq!(results[0].word_codes, vec!["zhong guo ren".to_string()]);
    }

    /// 分词编码：多词路径下 word_codes 与 words 一一对应（整句逐词学习的输入）
    #[test]
    fn test_decode_word_codes_match_words() {
        // 词库没有 "zhong guo ren" 整句词，强制走 "中国"+"人" 两词路径
        let dict = build_dict(&[
            ("zhong guo", "中国", 120),
            ("ren", "人", 50),
            ("ren min", "人民", 110),
        ]);
        let decoder = GraphDecoder::new(&dict);
        let graph = SyllableGraph::from_single_segmentation(&[
            "zhong".to_string(),
            "guo".to_string(),
            "ren".to_string(),
        ]);

        let results = decoder.decode(&graph);
        let multi = results
            .iter()
            .find(|r| r.words.len() > 1)
            .expect("应存在多词路径结果");
        assert_eq!(multi.words.len(), multi.word_codes.len());
        assert_eq!(multi.words, vec!["中国".to_string(), "人".to_string()]);
        assert_eq!(
            multi.word_codes,
            vec!["zhong guo".to_string(), "ren".to_string()]
        );
    }

    #[test]
    fn test_decode_multiple_paths() {
        let dict = build_test_dict();
        let lm = build_test_lm();
        let decoder = GraphDecoder::new(&dict).with_lm(&lm);

        // 只提供一条合法切分路径，验证 from_segmentations 建图后解码仍有结果
        let graph = SyllableGraph::from_segmentations(&[vec![
            "zhong".to_string(),
            "guo".to_string(),
            "ren".to_string(),
        ]]);

        let results = decoder.decode(&graph);
        assert!(!results.is_empty());
    }

    #[test]
    fn test_partial_decode_with_single_char_fallback() {
        // 词库只有 "zhong guo" -> 中国和单字 "ren" -> 人，
        // 没有 "zhong guo ren" 整句，验证混合拼接回退
        // 注意：不插入 "zhong"、"guo" 单字，确保只有词边能走到位置 8
        let dict = build_dict(&[("zhong guo", "中国", 120), ("ren", "人", 50)]);

        let decoder = GraphDecoder::new(&dict);

        let graph = SyllableGraph::from_single_segmentation(&[
            "zhong".to_string(),
            "guo".to_string(),
            "ren".to_string(),
        ]);

        let results = decoder.decode(&graph);
        assert!(!results.is_empty(), "部分覆盖时应至少返回混合候选");

        // 应该包含 "中国人"
        assert!(
            results.iter().any(|r| r.text == "中国人"),
            "应能拼接出 '中国人'，实际结果: {:?}",
            results
        );
    }

    #[test]
    fn test_partial_decode_unknown_suffix() {
        // 词库只有 "zhong guo" -> 中国，没有 "ren" 的任何词条
        let dict = build_dict(&[("zhong guo", "中国", 120)]);

        let decoder = GraphDecoder::new(&dict);

        let graph = SyllableGraph::from_single_segmentation(&[
            "zhong".to_string(),
            "guo".to_string(),
            "ren".to_string(),
        ]);

        let results = decoder.decode(&graph);
        assert!(
            !results.is_empty(),
            "部分覆盖且单字也无匹配时应返回拼音占位候选"
        );

        // 应该包含 "中国ren"（拼音占位）
        assert!(
            results.iter().any(|r| r.text == "中国ren"),
            "应能拼接出 '中国ren'，实际结果: {:?}",
            results
        );
    }
}
