//! 中文标点映射与引号配对：把空编码时按下的英文标点键转成中文标点。
//!
//! 本模块只做纯字符映射、不持有引擎状态：无编码时由方案直接输出映射结果，
//! 有编码时由方案先上屏候选再追加标点。引号左右交替优先依据宿主提供的
//! `ctx.preceding_text`，读不到光标前文时回退到内部状态机。

/// 将英文标点映射为中文标点；未收录的字符返回 `None`，由调用方按原文上屏。
pub fn convert_punctuation(ch: char) -> Option<char> {
    match ch {
        ',' => Some('，'),
        '.' => Some('。'),
        '/' | '\\' => Some('、'),
        ';' => Some('；'),
        '\'' => Some('‘'),
        '[' => Some('【'),
        ']' => Some('】'),
        '?' => Some('？'),
        '@' | '`' => Some('·'),
        '-' => Some('－'),
        '=' => Some('＝'),
        '!' => Some('！'),
        '#' => Some('＃'),
        '$' => Some('￥'),
        '%' => Some('％'),
        '^' => Some('…'),
        '&' => Some('＆'),
        '*' => Some('×'),
        '(' => Some('（'),
        ')' => Some('）'),
        '_' => Some('—'),
        '+' => Some('＋'),
        '{' => Some('｛'),
        '}' => Some('｝'),
        '|' => Some('｜'),
        ':' => Some('：'),
        '"' => Some('“'),
        '<' => Some('《'),
        '>' => Some('》'),
        '~' => Some('～'),
        _ => None,
    }
}

/// 中文引号配对器：让 `'` / `"` 键交替输出左/右引号。
///
/// 判定优先看光标前文（`ctx.preceding_text`）：前文最后一个同类引号为左引号
/// 说明未闭合，输出右引号闭合它，否则输出左引号——这样光标移动、手动删除后
/// 仍能给出正确方向。应用不支持读取周围文本时，回退到内部状态机交替输出。
#[derive(Debug, Default)]
pub struct QuotePair {
    /// 上一次输出左引号时记下其字符，仅用于前文不可用时的交替回退。
    last_left: Option<char>,
}

impl QuotePair {
    pub fn new() -> Self {
        Self { last_left: None }
    }

    /// 重置配对状态（方案 reset 时调用）。
    pub fn reset(&mut self) {
        self.last_left = None;
    }

    /// 根据按键与光标前文决定输出的中文引号，并同步内部状态。
    /// `ch` 仅接受 `'` 或 `"`，其余字符原样返回。
    pub fn next(&mut self, ch: char, preceding: Option<&str>) -> char {
        let (left, right) = match ch {
            '\'' => ('‘', '’'),
            '"' => ('“', '”'),
            _ => return ch,
        };

        if let Some(text) = preceding {
            // 从末尾向前找最近的一个同类引号
            let last_quote = text.chars().rev().find(|c| *c == left || *c == right);
            let out = match last_quote {
                Some(c) if c == left => right,
                _ => left,
            };
            // 同步内部状态，使后续前文不可用时也能延续交替
            self.last_left = if out == left { Some(left) } else { None };
            return out;
        }

        // 前文不可用时的交替回退
        if self.last_left == Some(left) {
            self.last_left = None;
            right
        } else {
            self.last_left = Some(left);
            left
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_pair_context() {
        let mut q = QuotePair::new();
        // 前文为空 → 左引号
        assert_eq!(q.next('"', None), '“');
        // 前文最后一个同类引号是右引号（已闭合）→ 左引号
        assert_eq!(q.next('"', Some("他说“你好”")), '“');
        // 前文最后一个同类引号是左引号（未闭合）→ 右引号
        assert_eq!(q.next('"', Some("他说“你好")), '”');
        // 前文无引号 → 左引号
        assert_eq!(q.next('"', Some("你好世界")), '“');
    }

    #[test]
    fn test_quote_pair_single_quote() {
        let mut q = QuotePair::new();
        assert_eq!(q.next('\'', None), '‘');
        assert_eq!(q.next('\'', Some("他说‘你好")), '’');
        assert_eq!(q.next('\'', Some("他说‘你好’")), '‘');
    }

    #[test]
    fn test_quote_pair_fallback_alternates() {
        // 前文不可用时回退到内部状态机：连续按键交替输出左右引号
        let mut q = QuotePair::new();
        assert_eq!(q.next('"', None), '“');
        assert_eq!(q.next('"', None), '”');
        assert_eq!(q.next('"', None), '“');
        assert_eq!(q.next('"', None), '”');
    }

    #[test]
    fn test_quote_pair_ignores_other_chars() {
        let mut q = QuotePair::new();
        assert_eq!(q.next('a', None), 'a');
        assert_eq!(q.next(',', None), ',');
    }
}
