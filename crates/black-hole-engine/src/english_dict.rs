//! 英文/中英混输词典：加载 RIME `en_dicts` 码表，供方案层做混拼候选合成。
//!
//! 支持两类码表（均为 `词条\t编码` TSV）：
//! - 纯英文词库（`en.dict.yaml` / `en_ext.dict.yaml`）：编码即单词本身，保留大小写；
//! - 中英混输词库（`cn_en.txt`）：编码为「英文字母 + 拼音音节」交错串，词条多为
//!   含字母的中文词（如 `X光 ← Xguang`、`AD钙奶 ← ADgainai`）。
//!
//! 查询统一以小写归一编码为键，展示文本保留码表原始大小写；
//! 前缀查询线性扫描（2 万余条目，每次按键 <1ms），精确查询走码表哈希索引
//! （混拼拆分需要遍历编码串的全部子串，线性扫描会退化为 O(n²·词条数)）。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// 一条词典记录：归一化（小写）编码 → 展示文本
struct Entry {
    key: String,
    text: String,
}

#[derive(Default)]
pub struct EnglishDict {
    entries: Vec<Entry>,
    /// 归一化编码 → 展示文本（保序），供 `lookup_exact` 常数时间命中
    by_code: HashMap<String, Vec<String>>,
}

impl EnglishDict {
    /// 从 `en_dicts` 目录加载全部支持的码表；目录不存在或无有效条目时返回 None
    pub fn load(dir: &Path) -> Option<Self> {
        const SOURCES: [&str; 3] = ["en.dict.yaml", "en_ext.dict.yaml", "cn_en.txt"];
        let mut dict = Self::default();
        let mut loaded = 0;
        for name in SOURCES {
            let path = dir.join(name);
            if !path.exists() {
                continue;
            }
            let n = dict.load_file(&path);
            if n > 0 {
                loaded += 1;
            } else {
                warn!("english dict empty or unparsed: {}", path.display());
            }
        }
        if dict.entries.is_empty() {
            return None;
        }
        dict.build_index();
        info!(
            "english dict loaded: {} sources, {} entries",
            loaded,
            dict.entries.len()
        );
        Some(dict)
    }

    /// 建立精确查询索引（编码 → 展示文本，保序）
    fn build_index(&mut self) {
        for entry in &self.entries {
            self.by_code
                .entry(entry.key.clone())
                .or_default()
                .push(entry.text.clone());
        }
    }

    /// 解析单个码表文件；跳过 YAML 头与 `#` 注释行
    fn load_file(&mut self, path: &Path) -> usize {
        let Ok(content) = fs::read_to_string(path) else {
            warn!("english dict unreadable: {}", path.display());
            return 0;
        };
        // YAML 头以 `---` 开始、`...` 结束；无头纯码表（cn_en.txt 有头注释但无 ---）直接按行处理
        let body = content
            .split_once("\n...\n")
            .map(|(_, rest)| rest)
            .unwrap_or(&content);
        let mut count = 0;
        for line in body.lines().skip_while(|l| l.trim() == "---") {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((text, code)) = line.split_once('\t') else {
                continue;
            };
            let (text, code) = (text.trim(), code.trim());
            if text.is_empty() || code.is_empty() {
                continue;
            }
            self.entries.push(Entry {
                key: code.to_lowercase(),
                text: text.to_string(),
            });
            count += 1;
        }
        count
    }

    /// 归一化编码的前缀查询：返回展示文本（保序：码表顺序即频率序）
    pub fn prefix_lookup(&self, code: &str) -> Vec<String> {
        let key = code.to_lowercase();
        if key.is_empty() {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|e| e.key.starts_with(&key))
            .map(|e| e.text.clone())
            .take(16)
            .collect()
    }

    /// 归一化编码的精确查询：用于混拼拆分时判定某段是否为完整英文词。
    /// 走哈希索引，供「遍历编码串全部子串」的拆分路径高频调用
    pub fn lookup_exact(&self, code: &str) -> Vec<String> {
        let key = code.to_lowercase();
        if key.is_empty() {
            return Vec::new();
        }
        self.by_code
            .get(&key)
            .map(|texts| texts.iter().take(5).cloned().collect())
            .unwrap_or_default()
    }
}

/// 进程内共享的英文词典：按目录惰性加载一次，之后全部复用。
/// 同一目录只加载一次，失败结果（None）同样缓存，避免反复扫描磁盘。
pub fn shared_english_dict(dir: PathBuf) -> Option<Arc<EnglishDict>> {
    // 按目录缓存：方案装配可能先后查询不同 `en_dicts/` 目录，单槽 `OnceLock`
    // 会把首次调用（甚至失败得到的 None）永久锁定，导致后续目录永远拿不到词典
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<HashMap<PathBuf, Option<Arc<EnglishDict>>>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut cache = cache.lock().unwrap();
    if let Some(hit) = cache.get(&dir) {
        return hit.clone();
    }
    let loaded = EnglishDict::load(&dir).map(|d| {
        info!("english dict cached for process: {}", dir.display());
        Arc::new(d)
    });
    cache.insert(dir, loaded.clone());
    loaded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_dict(dir: &Path, name: &str, content: &str) {
        std::fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(name), content).unwrap();
    }

    #[test]
    fn load_en_yaml_skips_header_and_comments() {
        let dir = tempfile::tempdir().unwrap();
        write_dict(
            dir.path(),
            "en.dict.yaml",
            "---\nname: en\n...\n# a\ta\nAaron\tAaron\nabandon\tabandon\n",
        );
        let dict = EnglishDict::load(dir.path()).unwrap();
        assert_eq!(dict.prefix_lookup("aar"), vec!["Aaron".to_string()]);
        assert_eq!(dict.prefix_lookup("AAR"), vec!["Aaron".to_string()]);
        assert!(dict.prefix_lookup("zzz").is_empty());
    }

    #[test]
    fn load_mixed_table_and_case_normalization() {
        let dir = tempfile::tempdir().unwrap();
        write_dict(dir.path(), "cn_en.txt", "X光\tXguang\nAD钙奶\tADgainai\n");
        let dict = EnglishDict::load(dir.path()).unwrap();
        assert_eq!(dict.prefix_lookup("xguang"), vec!["X光".to_string()]);
        assert_eq!(dict.prefix_lookup("ADG"), vec!["AD钙奶".to_string()]);
        assert!(dict.prefix_lookup("zzz").is_empty());
    }

    #[test]
    fn missing_dir_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(EnglishDict::load(&dir.path().join("nope")).is_none());
    }

    #[test]
    fn empty_query_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        write_dict(dir.path(), "en.dict.yaml", "...\nabandon\tabandon\n");
        let dict = EnglishDict::load(dir.path()).unwrap();
        assert!(dict.prefix_lookup("").is_empty());
    }

    #[test]
    fn shared_cache_returns_same_instance() {
        let dir = tempfile::tempdir().unwrap();
        write_dict(dir.path(), "cn_en.txt", "X光\tXguang\n");
        let a = shared_english_dict(dir.path().to_path_buf());
        let b = shared_english_dict(dir.path().to_path_buf());
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
    }
}
