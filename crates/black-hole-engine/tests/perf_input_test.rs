//! 按键延迟回归：钉住 `si` / `shu` / `shi` / `zhuang` 等常用短码在组合态下不卡顿。
//!
//! 历史上这些输入（尤其 `shi` 及其删除回退）单键处理可达 100-200ms，根因是每次
//! 按键都全量重算切分并逐路径查表，故用「短码 50ms、6 字母 100ms、回删 10ms」的
//! 宽松阈值钉住；全程用内置词库与临时 Bigram 路径，不依赖 assets 下的真实词库。

use black_hole_engine::{InputScheme, PinyinScheme, RimeDict};
use black_hole_shared::{InputContext, KeyEvent, KeyState, Modifiers};
use std::sync::Arc;
use std::time::Instant;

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

fn builtin_scheme() -> PinyinScheme {
    // 隔离的临时 Bigram 路径：perf 测试不读写真实用户数据
    let bigram_path = std::env::temp_dir().join("bh_perf_input_pinyin/user_bigram.txt");
    PinyinScheme::with_dictionary(Arc::new(RimeDict::from_builtin()), bigram_path)
}

/// 单字母补全成完整音节（`si`）时不得卡顿
#[test]
fn test_performance_si_input() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let start = Instant::now();

    let _ = scheme.handle_key(&key_event("s"), &ctx);
    // "i" 补齐音节，是旧实现触发全量重算的地方
    let _ = scheme.handle_key(&key_event("i"), &ctx);

    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 50,
        "输入 'si' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("输入 'si' 耗时: {:?}", elapsed);
}

/// 三键完整音节 `shu` 同样不得卡顿
#[test]
fn test_performance_shu_input() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let start = Instant::now();

    let _ = scheme.handle_key(&key_event("s"), &ctx);
    let _ = scheme.handle_key(&key_event("h"), &ctx);
    let _ = scheme.handle_key(&key_event("u"), &ctx);

    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 50,
        "输入 'shu' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("输入 'shu' 耗时: {:?}", elapsed);
}

/// `shi` 是历史卡顿最严重的样例（切分分支多且候选高频）
#[test]
fn test_performance_shi_input() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let start = Instant::now();

    let _ = scheme.handle_key(&key_event("s"), &ctx);
    let _ = scheme.handle_key(&key_event("h"), &ctx);
    let _ = scheme.handle_key(&key_event("i"), &ctx);

    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 50,
        "输入 'shi' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("输入 'shi' 耗时: {:?}", elapsed);
}

/// 6 字母输入切分组合最多，最易暴露路径枚举开销
#[test]
fn test_performance_zhuang_input() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let start = Instant::now();

    for ch in ["z", "h", "u", "a", "n", "g"] {
        let _ = scheme.handle_key(&key_event(ch), &ctx);
    }

    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 100,
        "输入 'zhuang' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("输入 'zhuang' 耗时: {:?}", elapsed);
}

/// 回删末键须走增量更新：回到上一组合态时不得重算整串切分
#[test]
fn test_performance_delete_si() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let _ = scheme.handle_key(&key_event("s"), &ctx);
    let _ = scheme.handle_key(&key_event("i"), &ctx);

    let start = Instant::now();
    let _ = scheme.handle_key(&key_event("Backspace"), &ctx);
    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 10,
        "删除 'si' 的 'i' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("删除 'si' 的 'i' 耗时: {:?}", elapsed);
}

/// 回删 `shu` 的末键同样只应增量更新组合态
#[test]
fn test_performance_delete_shu() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let _ = scheme.handle_key(&key_event("s"), &ctx);
    let _ = scheme.handle_key(&key_event("h"), &ctx);
    let _ = scheme.handle_key(&key_event("u"), &ctx);

    let start = Instant::now();
    let _ = scheme.handle_key(&key_event("Backspace"), &ctx);
    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 10,
        "删除 'shu' 的 'u' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("删除 'shu' 的 'u' 耗时: {:?}", elapsed);
}

/// 回删 `shi` 的末键（历史卡顿最严重）同样只应增量更新
#[test]
fn test_performance_delete_shi() {
    let mut scheme = builtin_scheme();
    let ctx = InputContext::caret(0, 0, 20);

    let _ = scheme.handle_key(&key_event("s"), &ctx);
    let _ = scheme.handle_key(&key_event("h"), &ctx);
    let _ = scheme.handle_key(&key_event("i"), &ctx);

    let start = Instant::now();
    let _ = scheme.handle_key(&key_event("Backspace"), &ctx);
    let elapsed = start.elapsed();

    assert!(
        elapsed.as_millis() < 10,
        "删除 'shi' 的 'i' 耗时过长: {:?}，可能存在性能问题",
        elapsed
    );

    println!("删除 'shi' 的 'i' 耗时: {:?}", elapsed);
}
