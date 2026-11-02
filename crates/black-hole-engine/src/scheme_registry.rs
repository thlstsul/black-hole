//! 方案注册表：按 `SchemeId` 创建已装配词典、用户词典与 Bigram 路径的方案实例。
//!
//! 创建发生在方案切换时，必须复用进程内共享的 `RimeDict` 与全局用户词典单例，
//! 否则每次切换都要重新编译词库，学习成果也会分叉到不同实例。

use crate::{
    InputScheme, PinyinScheme, RimeDict, ShuangpinScheme, default_user_dict_dir, global_user_dict,
};
use black_hole_shared::SchemeId;
use std::sync::Arc;
use tracing::info;

/// 方案工厂：持有可选的词典路径，按方案 ID 装配对应实现
pub struct SchemeRegistry {
    dict_path: Option<String>,
}

impl SchemeRegistry {
    pub fn new() -> Self {
        Self { dict_path: None }
    }

    pub fn with_dict_path(path: impl Into<String>) -> Self {
        Self {
            dict_path: Some(path.into()),
        }
    }

    /// 创建方案实例（每次方案切换都会调用，词典经 `RimeDict::shared` 进程内复用）
    pub fn create_scheme(&self, id: SchemeId) -> Box<dyn InputScheme> {
        let dict = self.load_dictionary();
        // 个人 Bigram 与用户词典同目录（两方案共用同一文件，共享学习成果）
        let bigram_path = default_user_dict_dir().join("user_bigram.txt");
        match id {
            SchemeId::Pinyin => {
                let mut scheme = if let Some(dict) = dict {
                    PinyinScheme::with_dictionary(dict, bigram_path.clone())
                } else {
                    PinyinScheme::new()
                };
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
        let cache_dir = default_user_dict_dir().join("cache");

        info!("Loading RIME dictionary from: {}", path);
        let dict = RimeDict::shared(path, &cache_dir)?;
        info!("RIME dictionary loaded successfully.");
        Some(dict)
    }
}

impl Default for SchemeRegistry {
    fn default() -> Self {
        Self::new()
    }
}
