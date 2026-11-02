//! 大词库压测脚本：生成 10 万条目的 `.dict.yaml`，测量 rime-dict 的加载与查询耗时。
//!
//! 以 `main` 形式手工运行，输出参考数据而非断言，用于评估词库规模对启动时间
//! 与首屏候选延迟的影响；临时词库写在系统临时目录，结束时清理。

use black_hole_engine::{Dictionary, RimeDict};
use std::env;
use std::fs;
use std::fs::File;
use std::io::Write;
use std::time::Instant;

fn main() {
    println!("=== rime-dict Dictionary Performance Test ===\n");

    let test_dir = env::temp_dir().join("black_hole_perf_test");
    fs::create_dir_all(&test_dir).unwrap();
    let dict_path = test_dir.join("test_dict.dict.yaml");

    println!("Generating test dictionary with 100,000 entries...");
    let mut file = File::create(&dict_path).unwrap();
    writeln!(file, "---").unwrap();
    writeln!(file, "name: test").unwrap();
    writeln!(file, "version: \"1.0\"").unwrap();
    writeln!(file, "...").unwrap();

    let start = Instant::now();
    for i in 0..100_000 {
        let code = format!("test{:06}", i);
        let text = format!("测试词{}", i);
        writeln!(file, "{}\t{}\t{}", text, code, i).unwrap();
    }
    let gen_time = start.elapsed();
    println!(
        "Dictionary file generated in {:.2}s\n",
        gen_time.as_secs_f64()
    );

    println!("Loading dictionary...");
    let start = Instant::now();

    match RimeDict::from_rime_dict(&dict_path) {
        Ok(dict) => {
            let load_time = start.elapsed();
            println!("Dictionary loaded in {:.2}s\n", load_time.as_secs_f64());

            println!("Running query tests...");
            let start = Instant::now();
            for i in (0..100_000).step_by(1000) {
                let code = format!("test{:06}", i);
                let _results = dict.lookup(&code);
            }
            let query_time = start.elapsed();
            println!(
                "100 lookups completed in {:.2}ms",
                query_time.as_secs_f64() * 1000.0
            );
            println!(
                "Average query time: {:.2}μs\n",
                query_time.as_secs_f64() * 10_000.0
            );

            println!("Running prefix query tests...");
            let start = Instant::now();
            for i in 0..100 {
                let prefix = format!("test{:02}", i);
                let _results = dict.prefix_lookup(&prefix);
            }
            let prefix_query_time = start.elapsed();
            println!(
                "100 prefix lookups completed in {:.2}ms",
                prefix_query_time.as_secs_f64() * 1000.0
            );
            println!(
                "Average prefix query time: {:.2}μs\n",
                prefix_query_time.as_secs_f64() * 10_000.0
            );

            println!("✓ All tests completed successfully!");
        }
        Err(e) => {
            eprintln!("Failed to load dictionary: {}", e);
        }
    }

    let _ = fs::remove_file(&dict_path);
    let _ = fs::remove_dir(&test_dir);
}
