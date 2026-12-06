//! 拼音 / 双拼方案共享的按键分发与上屏簿记。
//!
//! 两方案仅在编码表示上不同（拼音看 full_code，双拼看原始按键串），
//! 按键语义统一收敛到 dispatch_key 与各 handle_*，差异经 [`SchemeKeyCore`] 钩子注入；
//! 用户学习（用户词典、个人 Bigram）也在此统一校验去重，避免占位串污染。

use crate::graph_decoder::{MAX_WORD_SYLLABLES, for_each_syllable_prefix};
use crate::punctuation::{QuotePair, convert_punctuation};
use crate::syllable_graph::SyllableGraph;
use crate::{Codec, CodecState, Dictionary, UserDictionary};
use black_hole_shared::candidate_layout::{
    EXPANDED_AVAILABLE_WIDTH, GridDirection, digit_to_candidate_index_excluding,
    navigate_grid_excluding,
};
use black_hole_shared::{
    Candidate, CompletionHint, InputContext, KeyEvent, KeyState, SchemeId, SchemeResult,
};
use rustc_hash::{FxHashMap, FxHashSet};
#[cfg(test)]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tracing::debug;

/// 两方案共享的按键会话状态：临时英文缓冲、中文引号配对、LLM 补全、
/// 导航状态（选中索引 / 候选窗展开）。与具体编解码方案无关，
/// 随方案构造创建、整轮 reset 时复位。
pub(super) struct ComposeState {
    /// 中文引号配对状态（' 与 " 交替输出左右引号）
    pub(super) quote_pair: QuotePair,
    /// LLM 整句补全结果（异步到达，Tab 提交时校验后拼入上屏文本）
    pub(super) completion: Option<CompletionHint>,
    /// 当前选中的候选索引
    pub(super) selected_index: usize,
    /// 候选窗是否展开为完整列表
    pub(super) expanded: bool,
}

impl ComposeState {
    pub(super) fn new() -> Self {
        Self {
            quote_pair: QuotePair::new(),
            completion: None,
            selected_index: 0,
            expanded: false,
        }
    }

    /// 整轮复位（对应各方案的 InputScheme::reset）
    pub(super) fn reset(&mut self) {
        self.quote_pair.reset();
        self.completion = None;
        self.expanded = false;
        self.selected_index = 0;
    }
}

/// 临时英文模式下的按键处理（两套方案逻辑完全一致）。
/// 混拼意图下把英文/混输候选提升到候选列表最前：用户敲了大写段就是要
/// 混拼结果，不应被整句/用户词/前缀候选压到翻页之外。稳定排序保持
/// 各自层内原有的分数顺序。
pub(super) fn promote_mixed_english(candidates: &mut [Candidate]) {
    if !candidates
        .iter()
        .any(|c| matches!(c.comment.as_deref(), Some("英文") | Some("混输")))
    {
        return;
    }
    candidates.sort_by_key(|c| !matches!(c.comment.as_deref(), Some("英文") | Some("混输")));
}

/// 将按键转换为中文标点（引号配对 + 标点映射）。
/// 返回 `Some(char)` 表示转换成功，`None` 表示非标点键应忽略。
pub(super) fn convert_to_cn_punct(
    ch: char,
    quote_pair: &mut QuotePair,
    ctx: &InputContext,
) -> Option<char> {
    if ch == '\'' || ch == '"' {
        Some(quote_pair.next(ch, ctx.preceding_text.as_deref()))
    } else {
        convert_punctuation(ch)
    }
}

/// 从解码结果的 (词, 词编码) 对中筛出可学习的真实词。
/// 混合结果的拼音占位段（无单字候选时保留的原始拼音）编码为空，并非真实词，
/// 跳过以免污染个人 Bigram。
///
/// `words` 与 `word_codes` 由解码器保证一一对应；长度不一致时按较短者截断。
pub(super) fn learned_words<'a>(words: &'a [String], word_codes: &'a [String]) -> Vec<&'a str> {
    words
        .iter()
        .zip(word_codes)
        .filter(|(_, code)| !code.is_empty())
        .map(|(word, _)| word.as_str())
        .collect()
}

/// 测试用个人 Bigram 落盘路径：每次调用生成唯一子目录，
/// 避免同一进程内并行测试共用文件导致计数互相污染。
/// 生产路径由方案的 `with_dictionary` 指向用户目录，不经此函数。
#[cfg(test)]
pub(super) fn test_bigram_path(prefix: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "bh_test_bigram_{prefix}_{}_{seq}/user_bigram.txt",
        std::process::id()
    ))
}

/// 收集音节图内词长 1..=MAX_WORD_SYLLABLES 的连续音节子编码（空格分隔、去重），
/// 供解码前用户词频预取使用。
///
/// 对每个起点都展开（与解码器词图建边一致，共用
/// `graph_decoder::for_each_syllable_prefix`），因此句中位置（非首词）
/// 的子编码也能被收集到。
pub(super) fn collect_sub_codes(graph: &SyllableGraph) -> Vec<String> {
    let n = graph.total_len();
    let mut seen = FxHashSet::default();
    let mut codes = Vec::new();
    for start in 0..=n {
        for_each_syllable_prefix(graph, start, MAX_WORD_SYLLABLES, |_, code, _| {
            // 先按 &str 查重：重复项（单音节子编码在各起点反复出现）零分配
            if !seen.contains(code) {
                seen.insert(code.to_string());
                codes.push(code.to_string());
            }
        });
    }
    codes
}

/// 方向键导航（Left/Right/Up/Down）的共享逻辑。
/// 返回 `Some(result)` 表示已处理，`None` 表示按键不匹配。
pub(super) fn handle_arrow_key_nav(
    key: &str,
    code: String,
    candidates: Vec<Candidate>,
    selected_index: &mut usize,
    expanded: &mut bool,
) -> Option<SchemeResult> {
    let direction = match key {
        "ArrowLeft" => GridDirection::Left,
        "ArrowRight" => GridDirection::Right,
        "ArrowDown" => GridDirection::Down,
        "ArrowUp" => GridDirection::Up,
        _ => return None,
    };

    if candidates.is_empty() {
        return Some(SchemeResult::Ignored);
    }

    // Left/Right/Up 要求已展开，Down 首次展开
    match direction {
        GridDirection::Down => {
            if !*expanded {
                *expanded = true;
                // 从折叠态展开且仍停在首选时下移一格，避免方向键看起来没反应
                if *selected_index == 0 && candidates.len() > 1 {
                    *selected_index = 1;
                }
                return Some(SchemeResult::Composing {
                    code,
                    candidates,
                    selected_index: *selected_index,
                    expanded: *expanded,
                });
            }
        }
        _ => {
            if !*expanded {
                return Some(SchemeResult::Ignored);
            }
        }
    }

    match navigate_grid_excluding(
        &candidates,
        *selected_index,
        EXPANDED_AVAILABLE_WIDTH,
        direction,
        Some(0),
    ) {
        Some(new_index) => {
            *selected_index = new_index;
            Some(SchemeResult::Composing {
                code,
                candidates,
                selected_index: *selected_index,
                expanded: *expanded,
            })
        }
        None => {
            // Up 到顶时折叠
            if direction == GridDirection::Up {
                *expanded = false;
                if *selected_index != 0 {
                    *selected_index = 0;
                }
                Some(SchemeResult::Composing {
                    code,
                    candidates,
                    selected_index: *selected_index,
                    expanded: *expanded,
                })
            } else {
                Some(SchemeResult::Ignored)
            }
        }
    }
}

/// 数字键（0-9）的解析结果。
pub(super) enum DigitKeyAction {
    /// 无编码时直接上屏该数字。
    Direct(SchemeResult),
    /// 有编码时选中对应候选。
    Select(usize),
    /// 按键不匹配或候选不存在，应忽略。
    Ignore,
}

/// 从当前候选列表中按选中索引取出上屏文本。
/// 候选列表为空时返回 `None`。
pub(super) fn pick_candidate_text(
    candidates: &[Candidate],
    selected_index: usize,
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    let idx = selected_index.min(candidates.len().saturating_sub(1));
    Some(candidates[idx].text.clone())
}

/// 数字键（0-9）选候选的共享逻辑。
pub(super) fn handle_digit_key_action(
    code: &str,
    key: &KeyEvent,
    candidates: &[Candidate],
    selected_index: usize,
    expanded: bool,
) -> DigitKeyAction {
    if code.is_empty() {
        return DigitKeyAction::Direct(SchemeResult::Committed {
            text: key.key.clone(),
            temporary_english: false,
        });
    }
    let Ok(digit) = key.key.parse::<usize>() else {
        return DigitKeyAction::Ignore;
    };
    if digit == 0 {
        return DigitKeyAction::Ignore;
    }
    match digit_to_candidate_index_excluding(candidates, selected_index, expanded, digit, Some(0)) {
        Some(index) => DigitKeyAction::Select(index),
        None => DigitKeyAction::Ignore,
    }
}

/// 候选去重集合：保证同一文本只插入一次，并提供分数合并策略。
pub(super) struct CandidateSet<'a> {
    candidates: &'a mut Vec<Candidate>,
    seen: &'a mut FxHashSet<String>,
}

impl<'a> CandidateSet<'a> {
    pub(super) fn new(candidates: &'a mut Vec<Candidate>, seen: &'a mut FxHashSet<String>) -> Self {
        Self { candidates, seen }
    }

    /// 插入新候选；已存在时忽略。
    pub(super) fn push(&mut self, text: String, score: i64, comment: Option<String>) {
        if self.seen.insert(text.clone()) {
            self.candidates.push(Candidate {
                text,
                comment,
                score,
            });
        }
    }

    /// 插入新候选；已存在时取较高分数。
    pub(super) fn push_or_replace(&mut self, text: String, score: i64, comment: Option<String>) {
        if self.seen.insert(text.clone()) {
            self.candidates.push(Candidate {
                text,
                comment,
                score,
            });
        } else if let Some(existing) = self.candidates.iter_mut().find(|c| c.text == text)
            && score > existing.score
        {
            existing.score = score;
        }
    }

    /// 插入新候选；已存在时累加分数并覆盖注释。
    pub(super) fn push_or_boost(&mut self, text: String, score: i64, comment: Option<String>) {
        if self.seen.insert(text.clone()) {
            self.candidates.push(Candidate {
                text,
                comment,
                score,
            });
        } else if let Some(existing) = self.candidates.iter_mut().find(|c| c.text == text) {
            existing.score += score;
            if let Some(c) = comment {
                existing.comment = Some(c);
            }
        }
    }
}

/// 用户词频上屏 boost：`score * 50 + 500`，增量上限 3000。
///
/// 底数 500 让刚学过的词立刻压过词库同码候选；乘 50 使多次上屏继续拉开差距；
/// 上限避免长期高频词永久霸榜。
pub(super) fn user_boost(score: i64) -> i64 {
    (score * 50).min(3000) + 500
}

/// 记录用户上屏：校验精确匹配后写入用户词典并刷新词频缓存。
///
/// 只有词典在该编码下确实存在该文本才记录，避免同码的其他候选被误当作用户词。
pub(super) fn record_user_commit(
    code: &str,
    text: &str,
    dictionary: &dyn Dictionary,
    user_dict: Option<Arc<Mutex<UserDictionary>>>,
    scheme_id: SchemeId,
    user_freq_cache: &mut FxHashMap<String, i64>,
) {
    if code.is_empty() || text == code {
        return;
    }
    let exact_match = dictionary.lookup(code).iter().any(|c| c.text == text);
    if !exact_match {
        return;
    }
    if let Some(ud) = user_dict {
        ud.lock().unwrap().record_commit(scheme_id, code, text);
        user_freq_cache.remove(text);
    }
}

/// 整句上屏逐词学习：音节数 ≥ 2 的词写入用户词典，单字词跳过
/// （单字只留给 Bigram 观测，避免"用户"层 boost 污染单字候选排序）。
/// 跳过空编码/空文本对——混合结果的拼音占位段编码为空，不学习。
pub(super) fn record_sentence_commit(
    words: &[String],
    word_codes: &[String],
    user_dict: Option<Arc<Mutex<UserDictionary>>>,
    scheme_id: SchemeId,
    user_freq_cache: &mut FxHashMap<String, i64>,
) {
    let Some(ud) = user_dict else {
        return;
    };
    let mut ud = ud.lock().unwrap();
    for (text, code) in words.iter().zip(word_codes.iter()) {
        if text.is_empty() || code.is_empty() || code.split_whitespace().count() < 2 {
            continue;
        }
        ud.record_commit(scheme_id, code, text);
        user_freq_cache.remove(text);
    }
}

/// 按键分发所需的方案核心能力：统一拼音 / 双拼的 handle_key 骨架。
/// 方案只需实现少量抽象方法（会话状态束、编解码器、展示编码等），
/// 纯状态访问器由默认实现经 [`Self::compose`] / [`Self::codec_mut`] 完成，
/// 避免两方案重复转发样板。
pub(super) trait SchemeKeyCore {
    /// 按键会话共享状态（两方案同构：英文缓冲 / 引号配对 / 补全 / 导航）
    fn compose(&self) -> &ComposeState;
    fn compose_mut(&mut self) -> &mut ComposeState;
    /// 编解码器（键入编码、推入 / 回退按键均经此访问）
    fn codec_mut(&mut self) -> &mut dyn Codec;
    /// 组合态展示 / 回退上屏编码——两方案唯一的语义差异点：
    /// 拼音 = 转换后全拼（codec.full_code()），双拼 = 原始按键串（codec.code()）
    fn composing_code(&self) -> String;
    /// 编码发生变化后的簿记（拼音 / 双拼均为输入版本号递增）
    fn on_codec_changed(&mut self);
    /// 重置输入编码与 UI 状态（不触碰会话状态等跨合成内容）
    fn reset_input(&mut self);
    /// 清空候选查询缓存（last_query）
    fn clear_query_cache(&mut self);
    fn candidates_now(&mut self) -> Vec<Candidate>;
    fn choose_candidate(&mut self, index: usize) -> Option<SchemeResult>;
    fn commit_current(&mut self) -> String;
    fn learn_text(&mut self, text: &str);

    // ------------------------------------------------------------------
    // 默认实现：纯状态访问，经 compose()/codec_mut() 完成
    // ------------------------------------------------------------------

    fn quote_pair(&mut self) -> &mut QuotePair {
        &mut self.compose_mut().quote_pair
    }

    fn completion_hint(&self) -> &Option<CompletionHint> {
        &self.compose().completion
    }

    fn set_completion_hint(&mut self, hint: Option<CompletionHint>) {
        self.compose_mut().completion = hint;
    }

    fn selected_index(&self) -> usize {
        self.compose().selected_index
    }

    fn set_selected_index(&mut self, index: usize) {
        self.compose_mut().selected_index = index;
    }

    fn is_expanded(&self) -> bool {
        self.compose().expanded
    }

    fn set_expanded(&mut self, expanded: bool) {
        self.compose_mut().expanded = expanded;
    }

    /// 当前键入编码（临时英文起始判断、数字选词匹配）
    fn typed_code(&mut self) -> String {
        self.codec_mut().code().to_string()
    }

    /// 是否存在活动编码（Esc 取消判断；两方案均为 full_code 非空）
    fn has_active_code(&mut self) -> bool {
        !self.codec_mut().full_code().is_empty()
    }

    fn codec_push(&mut self, ch: char) -> CodecState {
        self.codec_mut().push(ch)
    }

    fn codec_pop(&mut self) -> bool {
        self.codec_mut().pop()
    }
}

/// 统一按键分发（拼音 / 双拼共用）：临时英文模式优先，其余按键
/// 按类别分派到各处理函数；方案差异全部经 [`SchemeKeyCore`] 钩子注入。
pub(super) fn dispatch_key(
    core: &mut dyn SchemeKeyCore,
    key: &KeyEvent,
    ctx: &InputContext,
) -> SchemeResult {
    debug!("handle_key start: key='{}'", key.key);
    if key.state != KeyState::Press {
        return SchemeResult::Ignored;
    }

    let result = match key.key.as_str() {
        "Backspace" => handle_backspace_key(core),
        "Escape" => handle_escape_key(core),
        "Space" => handle_space_key(core),
        "Enter" => handle_enter_key(core),
        "Tab" => handle_tab_key(core),
        "ArrowLeft" | "ArrowRight" | "ArrowDown" | "ArrowUp" => handle_arrow_key(core, key),
        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => handle_digit_key(core, key),
        _ => handle_char_key(core, key, ctx),
    };

    debug!("handle_key end: key='{}'", key.key);
    result
}

/// 组合态返回：携带当前选中索引与展开状态
fn composing_result(
    core: &dyn SchemeKeyCore,
    code: String,
    candidates: Vec<Candidate>,
) -> SchemeResult {
    SchemeResult::Composing {
        code,
        candidates,
        selected_index: core.selected_index(),
        expanded: core.is_expanded(),
    }
}

fn handle_backspace_key(core: &mut dyn SchemeKeyCore) -> SchemeResult {
    if !core.codec_pop() {
        core.reset_input();
        return SchemeResult::Committed {
            text: String::new(),
            temporary_english: false,
        };
    }
    core.on_codec_changed();
    let code = core.composing_code();
    let candidates = core.candidates_now();
    core.set_selected_index(0);
    composing_result(core, code, candidates)
}

/// 无活动编码时透传给应用（Linux 非合成态会把 Esc 直接送引擎，吞掉会丢失
/// 应用自身的 Esc）；有活动编码时取消输入（通知平台层结束合成并隐藏候选窗）。
/// Windows 侧 TSF 仅在合成中拦截 Esc，故无编码分支在 Windows 不会出现。
fn handle_escape_key(core: &mut dyn SchemeKeyCore) -> SchemeResult {
    if !core.has_active_code() {
        return SchemeResult::Ignored;
    }
    core.reset_input();
    core.clear_query_cache();
    SchemeResult::Cancelled
}

fn handle_space_key(core: &mut dyn SchemeKeyCore) -> SchemeResult {
    let candidates = core.candidates_now();
    let (text, temporary_english) =
        if let Some(text) = pick_candidate_text(&candidates, core.selected_index()) {
            core.learn_text(&text);
            (text, false)
        } else {
            // 无候选时原样上屏编码：这是键盘输入的英文串（方案编码仅
            // 由 ASCII 字母构成），上屏后语境必为英文。与 Enter 一样
            // 视为临时英文结束上屏，让平台层以英文为基线锁定自动切换，
            // 避免紧随其后的中→英自动切换把用户拉入全英文模式。
            // 空编码上屏（仅尾部空格）不锁定。
            let code = core.composing_code();
            (format!("{} ", code), !code.is_empty())
        };
    core.reset_input();
    core.clear_query_cache();
    SchemeResult::Committed {
        text,
        temporary_english,
    }
}

/// Enter 原样上屏编码：同无候选的 Space，视为临时英文结束上屏，
/// 让平台层以英文为基线锁定自动切换；空编码不锁定。
fn handle_enter_key(core: &mut dyn SchemeKeyCore) -> SchemeResult {
    let code = core.composing_code();
    let temporary_english = !code.is_empty();
    core.reset_input();
    SchemeResult::Committed {
        text: code,
        temporary_english,
    }
}

/// 中英混拼候选层：把英文/混输词库的命中并入候选集。
///
/// 含大写 → 大写路径（整段英文前缀 + 词典多段拆分 + 拼音部分解码）；
/// 全小写 → 整串拆分（三段交叉组合，`uiyspython` → 使用+python）+
/// 整串混输软匹配（`xguang` → X光）。
///
/// `raw_code` 是用户实际敲的键序（双拼必须传原始键而非转换后的全拼，
/// 否则英文查询永远失配）；`words_of` 把可完整解码的拼音键段转为词候选。
pub(super) fn english_layer(
    dict: &crate::EnglishDict,
    raw_code: &str,
    pinyin_covers_all: bool,
    prefix_texts: &[String],
    words_of: &dyn Fn(&str) -> Vec<String>,
    acc: &mut CandidateSet<'_>,
) {
    if raw_code.is_empty() {
        return;
    }
    let has_upper = raw_code.chars().any(|c| c.is_ascii_uppercase());

    if has_upper {
        push_uppercase_candidates(dict, raw_code, prefix_texts, words_of, acc);
        return;
    }

    if pinyin_covers_all {
        // 键序可完整切分且与转换拼音一致（fan/da 等无缩写音节）时，整串
        // 必是真实拼音输入：不查英文词典，避免同形英文词条压过中文候选。
        // 键序与转换拼音不一致的偶然切分（python 等）is_fully_segmented
        // 本为 false，走下方拆分/软匹配路径，英文候选不受影响。
        return;
    }

    push_lowercase_candidates(dict, raw_code, words_of, acc);
}

/// 大写路径（混拼意图）：整段英文前缀 + 词典驱动的多段拆分 + 拼音部分解码。
fn push_uppercase_candidates(
    dict: &crate::EnglishDict,
    raw_code: &str,
    prefix_texts: &[String],
    words_of: &dyn Fn(&str) -> Vec<String>,
    acc: &mut CandidateSet<'_>,
) {
    // (a) 整段英文：把整串当作英文前缀（精确/近长限制，PR 不会失真成
    //     practicable），展示文本按用户输入的原始大小写回显。
    //     覆盖纯大写连打（HELLO → HELLO）与首字母大写（Hello → Hello）。
    for (i, word) in uppercase_words(dict, raw_code).iter().enumerate().take(5) {
        let cased = cased_to(word, raw_code);
        acc.push_or_boost(cased, 100 - i as i64 * 5, Some("英文".to_string()));
    }

    // (b) 词典驱动的多段拆分：英文词按词典精确命中定位（大小写不敏感，
    //     回显原文段），残余交由拼音解码或继续拆分；不被词典覆盖的
    //     大写字母（如句末 PR）原样保留。`ReviewvegePR` → Review+这个+PR。
    for (i, text) in mixed_segment_combos(dict, raw_code, words_of, 0)
        .iter()
        .enumerate()
        .take(9)
    {
        acc.push_or_boost(text.clone(), 95 - i as i64, Some("英文".to_string()));
    }
    // 拼音部分解码产物（整句/组合层）仍是合法候选
    for (i, text) in prefix_texts.iter().enumerate().take(3) {
        acc.push_or_boost(text.clone(), 90 - i as i64, Some("英文".to_string()));
    }
}

/// 全小写路径：整串拆分（三段交叉组合）+ 整串混输软匹配。
/// 同形英文词条压过中文候选的排除发生在 `english_layer` 的提前返回：
/// 到达此处的键序必然与转换拼音不完全一致，无需再按同形跳过。
fn push_lowercase_candidates(
    dict: &crate::EnglishDict,
    raw_code: &str,
    words_of: &dyn Fn(&str) -> Vec<String>,
    acc: &mut CandidateSet<'_>,
) {
    let n = raw_code.len();

    // 整串拆分：在任意位置找完整英文词段（长度 >=3，精确命中），
    // 更长的英文段更具体，优先尝试
    for (start, end, hits) in english_segments(dict, raw_code) {
        // 整串即英文词：交由下方软匹配路径（保留「混输」注释与更高分数）
        if start == 0 && end == n {
            continue;
        }
        let prefix = &raw_code[..start];
        let suffix = &raw_code[end..];
        // 空残余视为「无拼音段」；非空残余必须能完整拼音解码，否则该切分无效
        let prefix_words = if prefix.is_empty() {
            vec![String::new()]
        } else {
            words_of(prefix)
        };
        let suffix_words = if suffix.is_empty() {
            vec![String::new()]
        } else {
            words_of(suffix)
        };
        // 两端都解不动：英文词单独兜底，避免混拼输入直接落空
        if prefix_words.is_empty() && suffix_words.is_empty() {
            for (wi, word) in hits.iter().enumerate().take(3) {
                acc.push_or_boost(word.clone(), 50 - wi as i64, Some("英文".to_string()));
            }
            continue;
        }
        for (wi, word) in hits.iter().enumerate().take(2) {
            for (pi, pw) in prefix_words.iter().take(3).enumerate() {
                for (si, sw) in suffix_words.iter().take(3).enumerate() {
                    acc.push_or_boost(
                        format!("{pw}{word}{sw}"),
                        130 - wi as i64 * 10 - (pi + si) as i64 * 5,
                        Some("英文".to_string()),
                    );
                }
            }
        }
        // 最长有效英文段命中即止，避免较短切分的低分组合淹没候选
        break;
    }

    // 整串软匹配：整串查混输词表（如 xguang → X光），精确命中优先。
    // 过短的残余串（双拼 pending 状态下的 1-2 键）噪声高，不触发
    let lower = raw_code.to_lowercase();
    if lower.chars().count() < 3 {
        return;
    }
    for (i, text) in dict.prefix_lookup(&lower).into_iter().enumerate().take(6) {
        acc.push_or_replace(text, 120 - i as i64 * 10, Some("混输".to_string()));
    }
}

/// 英文词段扫描的子串长度上限：词典最长条目远小于此，截断可把
/// O(n²) 子串枚举压成 O(n·24)，避免按键热路径的长串扫描
const MAX_ENGLISH_SEG_LEN: usize = 24;

/// 在编码串中定位可精确命中的完整英文词段（长度 >=3），按段长降序、同长按起点升序。
/// 匹配大小写不敏感（词典键为小写归一）；调用方以 `code[start..end]`
/// 原文段回显，保留用户输入的大小写。
fn english_segments(dict: &crate::EnglishDict, code: &str) -> Vec<(usize, usize, Vec<String>)> {
    let n = code.len();
    let mut splits: Vec<(usize, usize, Vec<String>)> = Vec::new();
    for start in 0..n {
        let end_cap = n.min(start + MAX_ENGLISH_SEG_LEN);
        for end in (start + 3)..=end_cap {
            let seg = &code[start..end];
            if !seg.chars().all(|c| c.is_ascii_alphabetic()) {
                break;
            }
            let hits = dict.lookup_exact(&seg.to_lowercase());
            if !hits.is_empty() {
                splits.push((start, end, hits));
            }
        }
    }
    splits.sort_by(|a, b| (b.1 - b.0).cmp(&(a.1 - a.0)).then(a.0.cmp(&b.0)));
    splits.truncate(6);
    splits
}

/// 按用户输入的大小写回显候选：typed 中为大写的位置，word 对应字符也大写
/// （词典侧为小写归一键；typed 更长时余下字符保持词典原样）。
fn cased_to(word: &str, typed: &str) -> String {
    word.chars()
        .enumerate()
        .map(|(i, c)| {
            if typed.chars().nth(i).is_some_and(|t| t.is_ascii_uppercase()) {
                c.to_ascii_uppercase()
            } else {
                c
            }
        })
        .collect()
}

/// 把编码串切成连续同大小写的字母游程：`bhworeviewvegePR` →
/// [(false, "bhworeviewvege"), (true, "PR")]。
/// 词典驱动的多段混拼：在 code 中找词典英文词段（大小写不敏感、按原文段
/// 回显），两侧残余递归处理（拼音解码 / 继续找词 / 原样兜底），返回组合文本。
/// 如 `ReviewvegePR` → Review + 这个 + PR。最多递归 3 层，总量截断 9。
fn mixed_segment_combos(
    dict: &crate::EnglishDict,
    code: &str,
    words_of: &dyn Fn(&str) -> Vec<String>,
    depth: usize,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if depth > 3 {
        return out;
    }
    for (start, end, hits) in english_segments(dict, code) {
        let prefix = &code[..start];
        let suffix = &code[end..];
        let pws = mixed_side_candidates(dict, prefix, words_of, depth);
        let sws = mixed_side_candidates(dict, suffix, words_of, depth);
        // 命中词按原文段回显（保留用户输入的大小写）
        let seg_text = &code[start..end];
        for word in hits.iter().take(2) {
            let shown = cased_to(word, seg_text);
            for pw in pws.iter().take(3) {
                for sw in sws.iter().take(3) {
                    out.push(format!("{pw}{shown}{sw}"));
                }
            }
        }
        if !out.is_empty() {
            break; // 最长命中的英文段最具体，命中即止
        }
    }
    out.truncate(9);
    out
}

/// 多段混拼中一侧残余的候选：空 → [""]；全小写 → 拼音解码，解不动时
/// 递归找内含英文词；含大写 → 递归拆分，无词典词命中时把尾部大写游程
/// 原样保留、前部小写交拼音解码（`vegePR` → 这个PR）。
fn mixed_side_candidates(
    dict: &crate::EnglishDict,
    seg: &str,
    words_of: &dyn Fn(&str) -> Vec<String>,
    depth: usize,
) -> Vec<String> {
    if seg.is_empty() {
        return vec![String::new()];
    }
    let has_upper = seg.chars().any(|c| c.is_ascii_uppercase());
    if !has_upper {
        let words = words_of(seg);
        if !words.is_empty() {
            return words;
        }
        return mixed_segment_combos(dict, seg, words_of, depth + 1);
    }
    let nested = mixed_segment_combos(dict, seg, words_of, depth + 1);
    if !nested.is_empty() {
        return nested;
    }
    // 尾部大写游程的起点：最后一个小写字母之后
    let tail_start = seg
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_ascii_lowercase())
        .map(|(i, _)| i + 1)
        .unwrap_or(0);
    let (head, tail) = seg.split_at(tail_start.min(seg.len()));
    if head.is_empty() {
        return vec![tail.to_string()];
    }
    let head_words = words_of(head);
    if head_words.is_empty() {
        return vec![seg.to_string()];
    }
    head_words.iter().map(|w| format!("{w}{tail}")).collect()
}

/// 大写英文段的词条：
/// - 整段精确命中优先（用户敲 `PR` 就要 `PR`，而非以 pr 开头的长词）；
/// - 否则取长度接近的前缀匹配——`prefix_lookup("pr")` 会把 `practicable`
///   按首字母大写回显成 `PRacticable` 这类失真长词，直接排除；
/// - 词典无命中时不产出候选（无意义的原样串不上候选窗）。
fn uppercase_words(dict: &crate::EnglishDict, tail: &str) -> Vec<String> {
    let lower = tail.to_lowercase();
    let exact = dict.lookup_exact(&lower);
    if !exact.is_empty() {
        return exact;
    }
    let max_len = tail.chars().count() + 2;
    let near: Vec<String> = dict
        .prefix_lookup(&lower)
        .into_iter()
        .filter(|w| w.chars().count() <= max_len)
        .take(5)
        .collect();
    if near.is_empty() { Vec::new() } else { near }
}

fn handle_tab_key(core: &mut dyn SchemeKeyCore) -> SchemeResult {
    // 整句上屏：校验 LLM 补全仍匹配当前编码与选中项，匹配则拼入
    let candidates = core.candidates_now();
    let Some(base) = pick_candidate_text(&candidates, core.selected_index()) else {
        return SchemeResult::Ignored;
    };
    // 只学习选中候选部分（LLM 预测的补全不参与逐词学习与 Bigram 观测，
    // 避免模型输出污染用户词典与个性化模型；须在 base 被 move 进 text 前学习）
    core.learn_text(&base);
    let text = if let Some(hint) = core.completion_hint()
        && hint.matches(&core.composing_code(), core.selected_index())
    {
        format!("{}{}", base, hint.text)
    } else {
        base
    };
    core.reset_input();
    core.clear_query_cache();
    core.set_completion_hint(None);
    SchemeResult::Committed {
        text,
        temporary_english: false,
    }
}

fn handle_arrow_key(core: &mut dyn SchemeKeyCore, key: &KeyEvent) -> SchemeResult {
    let candidates = core.candidates_now();
    let mut selected_index = core.selected_index();
    let mut expanded = core.is_expanded();
    if let Some(result) = handle_arrow_key_nav(
        &key.key,
        core.composing_code(),
        candidates,
        &mut selected_index,
        &mut expanded,
    ) {
        core.set_selected_index(selected_index);
        core.set_expanded(expanded);
        return result;
    }
    SchemeResult::Ignored
}

fn handle_digit_key(core: &mut dyn SchemeKeyCore, key: &KeyEvent) -> SchemeResult {
    let code = core.typed_code();
    let candidates = core.candidates_now();
    match handle_digit_key_action(
        &code,
        key,
        &candidates,
        core.selected_index(),
        core.is_expanded(),
    ) {
        DigitKeyAction::Direct(result) => result,
        DigitKeyAction::Select(index) => {
            core.set_expanded(false);
            core.choose_candidate(index)
                .unwrap_or(SchemeResult::Ignored)
        }
        DigitKeyAction::Ignore => SchemeResult::Ignored,
    }
}

fn handle_char_key(
    core: &mut dyn SchemeKeyCore,
    key: &KeyEvent,
    ctx: &InputContext,
) -> SchemeResult {
    if key.key.len() != 1 {
        return SchemeResult::Ignored;
    }
    let ch = key.key.chars().next().unwrap();
    // 组合过程中按住 Shift/CapsLock 的字母：以大写落入编码串（混拼的英文段硬边界）。
    // 空编码时按住 Shift/CapsLock 敲字母同样以大写起头——临时英文不再是独立缓冲，
    // 与后续小写拼音段共用同一套混拼候选与 Space/Enter 上屏语义。
    let upper = if (key.modifiers.shift || key.modifiers.capslock) && ch.is_ascii_alphabetic() {
        ch.to_ascii_uppercase()
    } else {
        ch
    };
    match core.codec_push(upper) {
        CodecState::Accepted | CodecState::Complete => {
            core.on_codec_changed();
            let code = core.composing_code();
            let candidates = core.candidates_now();
            core.set_selected_index(0);
            core.set_expanded(false);
            composing_result(core, code, candidates)
        }
        CodecState::Rejected => {
            let Some(cn) = convert_to_cn_punct(ch, core.quote_pair(), ctx) else {
                return SchemeResult::Ignored;
            };
            let committed = if core.composing_code().is_empty() {
                String::new()
            } else {
                core.commit_current()
            };
            let text = if committed.is_empty() {
                cn.to_string()
            } else {
                format!("{}{}", committed, cn)
            };
            SchemeResult::Committed {
                text,
                temporary_english: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::learned_words;

    /// 占位段（编码为空）不是真实词，不进 Bigram 观测
    #[test]
    fn learned_words_skip_empty_code_placeholders() {
        let words = vec!["中国".to_string(), "ren".to_string(), "人民".to_string()];
        let codes = vec![
            "zhong guo".to_string(),
            String::new(),
            "ren min".to_string(),
        ];
        assert_eq!(learned_words(&words, &codes), vec!["中国", "人民"]);
    }

    /// 长度不一致时按较短者截断（解码器保证一一对应，此处仅防御性验证）
    #[test]
    fn learned_words_truncates_to_shorter_side() {
        let words = vec!["a".to_string(), "b".to_string()];
        let codes = vec!["a".to_string()];
        assert_eq!(learned_words(&words, &codes), vec!["a"]);
    }
}
