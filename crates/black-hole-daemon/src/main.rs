//! Black-Hole IME 守护进程入口：仅薄封装 [`app::App::run`]。
//!
//! 以非零码退出便于脚本/服务管理器感知启动失败——release 构建带
//! windows_subsystem="windows"，没有控制台，退出码与日志文件是唯一线索。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod args;
mod completion;

use std::process;

fn main() {
    if let Err(e) = app::App::run() {
        eprintln!("Daemon failed: {e}");
        process::exit(1);
    }
}
