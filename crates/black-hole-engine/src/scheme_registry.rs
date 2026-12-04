//! 方案注册表：按 `SchemeId` 创建已装配词典、用户词典与 Bigram 路径的方案实例。
//!
//! 创建发生在方案切换时，必须复用进程内共享的 `RimeDict` 与全局用户词典单例，
//! 否则每次切换都要重新编译词库，学习成果也会分叉到不同实例。

use crate::{
    EnglishDict, InputScheme, PinyinScheme, RimeDict, ShuangpinScheme, default_user_dict_dir,
    global_user_dict,
};
use black_hole_shared::SchemeId;
use std::path::PathBuf;
use std::sync::Arc;
use tracing::{info, warn};

/// 方案工厂：持有可选的词典路径，按方案 ID 装配对应实现
pub struct SchemeRegistry {
    dict_path: Option<String>,
    /// 词库编译缓存目录；未指定时回退到用户目录下的 `cache/`
    cache_dir: Option<PathBuf>,
}

impl SchemeRegistry {
    pub fn new() -> Self {
        Self {
            dict_path: None,
            cache_dir: None,
        }
    }

    pub fn with_dict_path(path: impl Into<String>) -> Self {
        Self {
            dict_path: Some(path.into()),
            cache_dir: None,
        }
    }

    /// 指定词库编译缓存目录（测试或多实例部署时隔离缓存）
    pub fn with_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(dir.into());
        self
    }

    /// 创建方案实例（每次方案切换都会调用，词典经 `RimeDict::shared` 进程内复用）
    pub fn create_scheme(&self, id: SchemeId) -> Box<dyn InputScheme> {
        let dict = self.load_dictionary();
        // 英文/中英混输词库与中文词库同级（`en_dicts/` 目录），随词库路径派生
        let english = self.load_english_dictionary();
        // 个人 Bigram 与用户词典同目录（两方案共用同一文件，共享学习成果）
        let bigram_path = default_user_dict_dir().join("user_bigram.txt");
        match id {
            SchemeId::Pinyin => {
                let mut scheme = if let Some(dict) = dict {
                    PinyinScheme::with_dictionary(dict, bigram_path.clone())
                } else {
                    PinyinScheme::new()
                };
                if let Some(en) = english.clone() {
                    scheme = scheme.with_english_dict(en);
                }
                if let Some(ud) = global_user_dict() {
                    scheme = scheme.with_user_dict(ud);
                }
                Box::new(scheme)
            }
            SchemeId::Shuangpin => {
                let mut scheme = if let Some(dict) = dict {
                    ShuangpinScheme::with_dictionary(Box::new(dict), bigram_path)
                } else {
                    ShuangpinScheme::new()
                };
                if let Some(en) = english {
                    scheme = scheme.with_english_dict(en);
                }
                if let Some(ud) = global_user_dict() {
                    scheme = scheme.with_user_dict(ud);
                }
                Box::new(scheme)
            }
        }
    }

    /// 加载全局共享的 rime-dict 词典（同一词库路径进程内只编译/加载一次）
    fn load_dictionary(&self) -> Option<Arc<RimeDict>> {
        let path = self.dict_path.as_ref()?;
        let cache_dir = self
            .cache_dir
            .clone()
            .unwrap_or_else(|| default_user_dict_dir().join("cache"));

        info!("Loading RIME dictionary from: {}", path);
        let dict = RimeDict::shared(path, &cache_dir)?;
        info!("RIME dictionary loaded successfully.");
        Some(dict)
    }

    /// 加载英文/中英混输词库：与词库文件同级的 `en_dicts/` 目录。
    /// 词库路径未配置或目录缺失时返回 None（无英文候选，行为与旧版一致）。
    fn load_english_dictionary(&self) -> Option<Arc<EnglishDict>> {
        let path = self.dict_path.as_ref()?;
        let dir = PathBuf::from(path).parent().map(|p| p.join("en_dicts"))?;
        if !dir.exists() {
            // 部署缺 en_dicts 时英文/混输候选整体失效，日志留证便于定位
            warn!(
                "English dict dir not found, english/mixed candidates disabled: {}",
                dir.display()
            );
            return None;
        }
        match crate::english_dict::shared_english_dict(dir.clone()) {
            Some(dict) => Some(dict),
            None => {
                warn!("Failed to load english dict: {}", dir.display());
                None
            }
        }
    }
}

impl Default for SchemeRegistry {
    fn default() -> Self {
        Self::new()
    }
}
