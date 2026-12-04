//! 双拼编解码器（小鹤键位）：把成对的按键翻译回全拼编码，供词典按全拼查询。
//!
//! 双拼一个音节恒为两键（声母键 + 韵母键），故只需要一个 pending 缓冲等第二键；
//! 零声母音节走小鹤的字母对规则单独处理。输出必须是全拼表面拼写（lv/nv、yong
//! 等），与 RIME 词库编码严格一致，否则解码层查不到词。

use crate::{Codec, CodecState, SyllableGraph};

/// 小鹤双拼编解码器
///
/// 声母键沿用字母表（ch→i、sh→u、zh→v），韵母键按小鹤标准布局；部分键位承载
/// 互补韵母（k=uai/ing、l=uang/iang、o=o/uo、s=ong/iong、v=ui/ü、x=ua/ia），
/// 需按声母分组消歧，分组依据见 `decode_consonant_pair`。
/// 零声母：a/o/e 单韵母重复首字母（aa/oo/ee），双字母韵母保持全拼（ai/ei/ao/
/// ou/an/en/er），三字母韵母为首字母加韵母所在键（ah→ang、eg→eng、os→ong）。
pub struct ShuangpinCodec {
    syllables: Vec<String>,
    pending: String,
    full_input: String,
    /// 大写字母起的英文段（混拼）：出现后所有字母都不再参与双拼对解析
    raw_tail: String,
}

impl Default for ShuangpinCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl ShuangpinCodec {
    pub fn new() -> Self {
        Self {
            syllables: Vec::new(),
            pending: String::new(),
            full_input: String::new(),
            raw_tail: String::new(),
        }
    }

    pub fn syllables(&self) -> &[String] {
        &self.syllables
    }

    /// 返回转换后的全拼编码（已解析音节 + pending 声母前缀 + 英文段原样）
    pub fn full_code(&self) -> String {
        let mut result =
            String::with_capacity(self.syllables.iter().map(String::len).sum::<usize>() + 3);
        for s in &self.syllables {
            result.push_str(s);
        }
        if let Some(ch) = self.pending.chars().next() {
            if let Some(prefix) = get_initial(ch) {
                result.push_str(prefix);
            } else {
                result.push(ch);
            }
        }
        result.push_str(&self.raw_tail);
        result
    }

    /// 返回空格分隔的全拼音节编码，用于匹配 RIME 词库中的多音节词
    pub fn spaced_code(&self) -> String {
        self.syllables.join(" ")
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// 以空格分隔的已有音节 + pending 字符的拼音声母
    ///
    /// 例如 "uuy" 输入中，已解析音节为 ["shu"]，pending 为 "y"
    /// 小鹤双拼中 'y' 键映射为声母 "y"，返回 "shu y"。
    /// 用于在词典中前缀查找 "shu yao" / "shu ye" / "shu yu" 等双字词。
    pub fn spaced_code_with_pending_initial(&self) -> Option<String> {
        let ch = self.pending.chars().next()?;
        let initial = get_initial(ch)?;
        let spaced = self.spaced_code();
        if spaced.is_empty() {
            return None;
        }
        Some(format!("{} {}", spaced, initial))
    }

    /// 双拼两键即一个音节，不存在多种切分，故音节图只有单条路径
    pub fn syllable_graph(&self) -> SyllableGraph {
        SyllableGraph::from_single_segmentation(&self.syllables)
    }

    /// 删除末键，返回是否仍有输入
    ///
    /// 双拼每音节恒占 2 键，所以删掉一个音节后，残余尾串的起点可直接由
    /// `音节数 × 2` 推出，无需回溯解析历史。
    ///
    /// 英文段（raw_tail）优先弹出；其空时偏移公式才恢复有效。
    pub fn pop(&mut self) -> bool {
        if self.full_input.is_empty() {
            return false;
        }
        self.full_input.pop();

        if !self.raw_tail.is_empty() {
            self.raw_tail.pop();
        } else if !self.pending.is_empty() {
            self.pending.pop();
        } else if !self.syllables.is_empty() {
            self.syllables.pop();
            self.pending = self.full_input[self.syllables.len() * 2..].to_string();
        }

        !self.full_input.is_empty()
    }

    fn is_valid_key(&self, ch: char) -> bool {
        ch.is_ascii_alphabetic()
    }
}

impl Codec for ShuangpinCodec {
    /// 大写字母是英文段硬边界：其后所有字母原样进 raw_tail，不再参与双拼解析
    fn push(&mut self, ch: char) -> CodecState {
        if !self.is_valid_key(ch) {
            return CodecState::Rejected;
        }
        self.full_input.push(ch);

        if !self.raw_tail.is_empty() || ch.is_ascii_uppercase() {
            self.raw_tail.push(ch);
            return CodecState::Accepted;
        }

        let ch = ch.to_ascii_lowercase();

        // 增量解析：若 pending 中恰有1个字符，尝试与新字符组成双拼对
        if self.pending.len() == 1 {
            let first = self.pending.chars().next().unwrap();
            if let Some(syllable) = decode_pair(first, ch) {
                self.syllables.push(syllable);
                self.pending.clear();
                return CodecState::Accepted;
            }
        }

        self.pending.push(ch);
        CodecState::Accepted
    }

    fn pop(&mut self) -> bool {
        Self::pop(self)
    }

    fn code(&self) -> &str {
        &self.full_input
    }

    fn full_code(&self) -> String {
        // 双拼的展示/回退上屏编码是原始按键串（用户所见即所输）
        self.full_input.clone()
    }

    fn reset(&mut self) {
        self.syllables.clear();
        self.pending.clear();
        self.full_input.clear();
        self.raw_tail.clear();
    }
}

/// 获取声母键对应的全拼声母前缀
///
/// ch/sh/zh 在双拼里各占一键（i/u/v），这里必须展开成全拼声母，
/// 否则待定声母前缀无法与词库编码对齐。
const fn get_initial(ch: char) -> Option<&'static str> {
    match ch {
        'b' => Some("b"),
        'c' => Some("c"),
        'd' => Some("d"),
        'f' => Some("f"),
        'g' => Some("g"),
        'h' => Some("h"),
        'i' => Some("ch"),
        'j' => Some("j"),
        'k' => Some("k"),
        'l' => Some("l"),
        'm' => Some("m"),
        'n' => Some("n"),
        'p' => Some("p"),
        'q' => Some("q"),
        'r' => Some("r"),
        's' => Some("s"),
        't' => Some("t"),
        'u' => Some("sh"),
        'v' => Some("zh"),
        'w' => Some("w"),
        'x' => Some("x"),
        'y' => Some("y"),
        'z' => Some("z"),
        _ => None,
    }
}

/// 将两字符解码为全拼音节
///
/// 判断顺序即优先级：先认零声母单韵母（aa/oo/ee），再按辅音声母 + 韵母键解码，
/// 最后才把首字母当作零声母韵母首字母——只有 a/e/o 会走到最后一步，i/u 作
/// ch/sh 键、v 作 zh 键，必须以声母解释为准。
fn decode_pair(first: char, second: char) -> Option<String> {
    // 零声母单韵母（首字母重复）
    match (first, second) {
        ('a', 'a') => return Some("a".to_string()),
        ('o', 'o') => return Some("o".to_string()),
        ('e', 'e') => return Some("e".to_string()),
        _ => {}
    }

    // 尝试作为辅音声母 + 韵母解码
    if let Some(initial) = get_initial(first) {
        return decode_consonant_pair(initial, second);
    }

    // 零声母解码：首字母非辅音声母（a/e/o），作为韵母首字母
    // 规则：双字母韵母保持全拼方式，一/三字母韵母为首字母加韵母所在键
    match (first, second) {
        // a-group: ai(2字母全拼), ao(2字母全拼), an(2字母全拼), ang(3字母→a+h)
        ('a', 'i') => Some("ai".to_string()),
        ('a', 'o') => Some("ao".to_string()),
        ('a', 'n') => Some("an".to_string()),
        ('a', 'h') => Some("ang".to_string()),
        // e-group: ei(2字母全拼), en(2字母全拼), er(2字母全拼), eng(3字母→e+g)
        ('e', 'i') => Some("ei".to_string()),
        ('e', 'n') => Some("en".to_string()),
        ('e', 'r') => Some("er".to_string()),
        ('e', 'g') => Some("eng".to_string()),
        // o-group: ou(2字母全拼), ong(3字母→o+s)
        ('o', 'u') => Some("ou".to_string()),
        ('o', 's') => Some("ong".to_string()),
        _ => None,
    }
}

/// 辅音声母 + 韵母键解码为全拼
///
/// 一个韵母键承载互补的多个韵母，只能按声母分组消歧，分组依据是普通话里该声母
/// 实际存在的组合：k 键在 zh/ch/sh/g/k/h 后是 uai（这些声母没有 ing）；l 键在
/// j/q/x/n/l 后是 iang、其余是 uang；o 键在 b/p/m/f/w/y 后是 o（没有 uo）、
/// 其余是 uo；s 键在 j/q/x 后是 iong、其余是 ong；v 键在 l/n 后是 ü（lv/nv）、
/// 其余是 ui；x 键在 j/q/x 后是 ia、其余是 ua。分组直接决定能否命中词库，
/// 调整前务必对照音节表确认该声母确实没有默认韵母。
fn decode_consonant_pair(initial: &str, second: char) -> Option<String> {
    let final_str = match second {
        'a' => "a",
        'b' => "in",
        'c' => "ao",
        'd' => "ai",
        'e' => "e",
        'f' => "en",
        'g' => "eng",
        'h' => "ang",
        'i' => "i",
        'j' => "an",
        'k' => match initial {
            "zh" | "ch" | "sh" | "g" | "k" | "h" => "uai",
            _ => "ing",
        },
        'l' => match initial {
            "j" | "q" | "x" | "n" | "l" => "iang",
            _ => "uang",
        },
        'm' => "ian",
        'n' => "iao",
        'o' => match initial {
            "b" | "p" | "m" | "f" | "w" | "y" => "o",
            _ => "uo",
        },
        'p' => "ie",
        'q' => "iu",
        'r' => "uan",
        's' => match initial {
            "j" | "q" | "x" => "iong",
            _ => "ong",
        },
        't' => "ue",
        'u' => "u",
        'v' => match initial {
            "l" | "n" => "v",
            _ => "ui",
        },
        'w' => "ei",
        'x' => match initial {
            "j" | "q" | "x" => "ia",
            _ => "ua",
        },
        'y' => "un",
        'z' => "ou",
        _ => return None,
    };

    let mut result = String::with_capacity(initial.len() + final_str.len());
    result.push_str(initial);
    result.push_str(final_str);
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shuangpin_basic() {
        let mut codec = ShuangpinCodec::new();
        for ch in "vs".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["zhong"]);
        assert_eq!(codec.full_code(), "zhong");
    }

    #[test]
    fn test_shuangpin_multiple() {
        let mut codec = ShuangpinCodec::new();
        for ch in "vsgo".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["zhong", "guo"]);
        assert_eq!(codec.full_code(), "zhongguo");
    }

    #[test]
    fn test_uppercase_starts_english_tail() {
        // 大写起英文段：其后所有字母不再参与双拼对解析，原样保留
        let mut codec = ShuangpinCodec::new();
        for ch in "vsGit".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["zhong"]);
        assert_eq!(codec.full_code(), "zhongGit");

        // Backspace 先弹英文段，再恢复双拼偏移逻辑；
        // 弹回半个音节时 pending='v' 经小鹤声母映射展开为 "zh"
        assert!(codec.pop());
        assert_eq!(codec.full_code(), "zhongGi");
        assert!(codec.pop());
        assert_eq!(codec.full_code(), "zhongG");
        assert!(codec.pop());
        assert_eq!(codec.full_code(), "zhong");
        assert!(codec.pop());
        assert_eq!(codec.full_code(), "zh");
    }

    #[test]
    fn test_shuangpin_zero_syllable_ang() {
        // ah → ang（3字母韵母：a + h键）
        let mut codec = ShuangpinCodec::new();
        for ch in "ah".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["ang"]);
        assert_eq!(codec.full_code(), "ang");
    }

    #[test]
    fn test_shuangpin_zero_syllable_ai() {
        // ai → ai（2字母韵母：保持全拼）
        let mut codec = ShuangpinCodec::new();
        for ch in "ai".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["ai"]);
        assert_eq!(codec.full_code(), "ai");
    }

    #[test]
    fn test_shuangpin_zero_syllable_en() {
        // en → en（2字母韵母：保持全拼）
        let mut codec = ShuangpinCodec::new();
        for ch in "en".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["en"]);
        assert_eq!(codec.full_code(), "en");
    }

    #[test]
    fn test_shuangpin_zero_syllable_ou() {
        // ou → ou（2字母韵母：保持全拼）
        let mut codec = ShuangpinCodec::new();
        for ch in "ou".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["ou"]);
        assert_eq!(codec.full_code(), "ou");
    }

    #[test]
    fn test_shuangpin_zero_syllable_eng() {
        // eg → eng（3字母韵母：e + g键）
        let mut codec = ShuangpinCodec::new();
        for ch in "eg".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["eng"]);
        assert_eq!(codec.full_code(), "eng");
    }

    #[test]
    fn test_shuangpin_zero_syllable_ong() {
        // os → ong（3字母韵母：o + s键）
        let mut codec = ShuangpinCodec::new();
        for ch in "os".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["ong"]);
        assert_eq!(codec.full_code(), "ong");
    }

    #[test]
    fn test_shuangpin_partial() {
        let mut codec = ShuangpinCodec::new();
        codec.push('v');
        assert_eq!(codec.full_code(), "zh");
    }

    #[test]
    fn test_shuangpin_spaced_code() {
        let mut codec = ShuangpinCodec::new();
        for ch in "vsgo".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.spaced_code(), "zhong guo");
        assert_eq!(codec.syllable_graph().total_len(), 8); // zhong(5) + guo(3) = 8
    }

    #[test]
    fn test_shuangpin_lv_nv() {
        // l+v 应解析为 lv（ü 用 v 表示，与词典编码一致）
        let mut codec = ShuangpinCodec::new();
        for ch in "lv".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["lv"]);
        assert_eq!(codec.full_code(), "lv");

        // n+v 应解析为 nv
        let mut codec = ShuangpinCodec::new();
        for ch in "nv".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["nv"]);
        assert_eq!(codec.full_code(), "nv");
    }

    #[test]
    fn test_shuangpin_yong() {
        // y+s 应解析为 yong，不是 yiong
        let mut codec = ShuangpinCodec::new();
        for ch in "ys".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["yong"]);
        assert_eq!(codec.full_code(), "yong");
    }

    #[test]
    fn test_shuangpin_bo_po_mo_fo_wo() {
        // b/p/m/f/w + o 应解析为 o，不是 uo
        let mut codec = ShuangpinCodec::new();
        for ch in "bo".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["bo"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "po".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["po"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "wo".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["wo"]);
    }

    #[test]
    fn test_shuangpin_yo() {
        // y + o 应解析为 yo（哟），不是 yuo
        let mut codec = ShuangpinCodec::new();
        for ch in "yo".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["yo"]);
        assert_eq!(codec.full_code(), "yo");
    }

    #[test]
    fn test_shuangpin_zero_initial_y_w_rows() {
        // 以 y/w 开头的音节：输入为 flypy 两键码（声母键 + 韵母键），
        // 解码为全拼表面拼写（与 flypy schema 一致）
        let cases: &[(&str, &str)] = &[
            ("ya", "ya"),
            ("yc", "yao"),
            ("yj", "yan"),
            ("yh", "yang"),
            ("ye", "ye"),
            ("yi", "yi"),
            ("yb", "yin"),
            ("yk", "ying"),
            ("yz", "you"),
            ("ys", "yong"),
            ("yu", "yu"),
            ("yt", "yue"),
            ("yr", "yuan"),
            ("yy", "yun"),
            ("wa", "wa"),
            ("wo", "wo"),
            ("wu", "wu"),
            ("wd", "wai"),
            ("ww", "wei"),
            ("wj", "wan"),
            ("wh", "wang"),
            ("wf", "wen"),
            ("wg", "weng"),
        ];
        for (input, expected) in cases {
            let mut codec = ShuangpinCodec::new();
            for ch in input.chars() {
                codec.push(ch);
            }
            assert_eq!(
                codec.full_code(),
                *expected,
                "输入 {input} 应解码为 {expected}"
            );
        }
    }

    #[test]
    fn test_shuangpin_duo_tuo_guo() {
        // d/t/g + o 应解析为 uo，不是 o
        let mut codec = ShuangpinCodec::new();
        for ch in "do".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["duo"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "to".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["tuo"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "go".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["guo"]);
    }

    #[test]
    fn test_shuangpin_er() {
        // e+r 应解析为 er（儿/而/二等），e 不是辅音声母键
        let mut codec = ShuangpinCodec::new();
        for ch in "er".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["er"]);
        assert_eq!(codec.full_code(), "er");
    }

    #[test]
    fn test_shuangpin_k_ing_uai() {
        // k 键双功能：ing / uai
        // j/q/x/y/b/p/m/d/t/n/l + k → ing
        let mut codec = ShuangpinCodec::new();
        for ch in "jk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["jing"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "qk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["qing"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "dk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["ding"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "yk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["ying"]);

        // zh/ch/sh/g/k/h/w + k → uai
        let mut codec = ShuangpinCodec::new();
        for ch in "kk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["kuai"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "hk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["huai"]);

        let mut codec = ShuangpinCodec::new();
        for ch in "ik".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["chuai"]);
    }

    #[test]
    fn test_spaced_code_with_pending_initial() {
        // "uuy": ["shu"] + pending "y" → 声母 'y' → "shu y"
        let mut codec = ShuangpinCodec::new();
        for ch in "uuy".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["shu"]);
        assert_eq!(codec.pending, "y");
        assert!(codec.has_pending());
        assert_eq!(
            codec.spaced_code_with_pending_initial(),
            Some("shu y".to_string())
        );
    }

    #[test]
    fn test_spaced_code_with_pending_initial_no_pending() {
        // "uu": 偶数个字符，无 pending，不产生查询串
        let mut codec = ShuangpinCodec::new();
        for ch in "uu".chars() {
            codec.push(ch);
        }
        assert!(!codec.has_pending());
        assert!(codec.spaced_code_with_pending_initial().is_none());
    }

    #[test]
    fn test_spaced_code_with_pending_initial_zero_initial() {
        // "aae": ["a"] + pending 'e'
        // get_initial('e') 返回 None（拼音无声母 e），所以不产生查询串
        let mut codec = ShuangpinCodec::new();
        for ch in "aae".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["a"]);
        assert!(codec.has_pending());
        assert!(
            codec.spaced_code_with_pending_initial().is_none(),
            "'e' is not a valid initial, should return None"
        );
    }

    #[test]
    fn test_spaced_code_with_pending_initial_multi() {
        // "vskk" 是4个字符偶数个，无 pending。
        // 改用 "vskkk": ["zhong", "kuai"] + pending "k"
        // get_initial('k') = Some("k") → "zhong kuai k"
        let mut codec = ShuangpinCodec::new();
        for ch in "vskkk".chars() {
            codec.push(ch);
        }
        assert_eq!(codec.syllables(), &["zhong", "kuai"]);
        assert!(codec.has_pending());
        assert_eq!(
            codec.spaced_code_with_pending_initial(),
            Some("zhong kuai k".to_string())
        );
    }
}
