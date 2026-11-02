//! 引擎构建器：以 Builder 模式封装词典加载、方案选择与按键绑定的初始化细节，
//! 供宿主（daemon、CLI）一键构建可用的 Engine。
//!
//! 构建时必须先初始化全局用户词典再创建方案：方案的 `lookup` 在未注入
//! 实例词典时回退到该单例，顺序颠倒会让新方案看不到用户词频。

use crate::{Engine, SchemeRegistry, default_user_dict_dir, init_global_user_dict};
use black_hole_shared::{KeyBindings, SchemeId};
use tracing::warn;

/// 链式配置并构建引擎的构建器
///
/// # 示例
/// ```
/// use black_hole_engine::EngineBuilder;
/// use black_hole_shared::SchemeId;
///
/// let engine = EngineBuilder::new()
///     .scheme(SchemeId::Pinyin)
///     .build();
/// ```
pub struct EngineBuilder {
    dict_path: Option<String>,
    scheme_id: SchemeId,
    key_bindings: KeyBindings,
}

impl Default for EngineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineBuilder {
    pub fn new() -> Self {
        Self {
            dict_path: None,
            scheme_id: SchemeId::Pinyin,
            key_bindings: KeyBindings::default(),
        }
    }

    /// 指定外部 RIME 词典路径；未指定时方案使用内置词库
    pub fn dictionary(mut self, path: impl Into<String>) -> Self {
        self.dict_path = Some(path.into());
        self
    }

    pub fn dictionary_opt(mut self, path: Option<impl Into<String>>) -> Self {
        self.dict_path = path.map(Into::into);
        self
    }

    /// 选择输入方案（默认 `SchemeId::Pinyin`）
    pub fn scheme(mut self, scheme: SchemeId) -> Self {
        self.scheme_id = scheme;
        self
    }

    pub fn key_bindings(mut self, bindings: KeyBindings) -> Self {
        self.key_bindings = bindings;
        self
    }

    /// 构建引擎实例
    ///
    /// 全局用户词典必须在创建方案之前就位：`create_scheme` 只在构建期
    /// 取一次全局单例注入方案，之后再初始化不会补到已建好的方案上。
    pub fn build(self) -> Engine {
        let user_dict_dir = default_user_dict_dir();
        if let Err(e) = init_global_user_dict(&user_dict_dir) {
            warn!(
                "Failed to initialize user dictionary at {:?}: {}",
                user_dict_dir, e
            );
        }

        let registry = if let Some(path) = self.dict_path {
            SchemeRegistry::with_dict_path(path)
        } else {
            SchemeRegistry::new()
        };

        let scheme = registry.create_scheme(self.scheme_id);
        let mut engine = Engine::with_registry(scheme, registry);
        engine.set_key_bindings(self.key_bindings);
        engine
    }
}
