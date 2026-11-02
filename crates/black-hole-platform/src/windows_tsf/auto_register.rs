//! TIP 的注册状态检测与提权自动注册/启用（daemon 启动流程调用）。
//!
//! 注册要写 HKCR/HKLM，必须走提权：用 `ShellExecuteExW` 的 `runas` 动词启动
//! `regsvr32.exe /s`，由 UAC 提权后执行 `DllRegisterServer`。失败只上报错误、
//! 不阻断 daemon 启动（输入法未注册时用户仍可用其它输入法）。

use std::io::{self, ErrorKind};
use std::mem;
use std::path::Path;
use std::ptr;
use tracing::debug;
use windows::Win32::Foundation::{CloseHandle, HWND, WAIT_OBJECT_0};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, KEY_READ, RegCloseKey, RegOpenKeyExW};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::TextServices::{
    CLSID_TF_InputProcessorProfiles, ITfInputProcessorProfileMgr, ITfInputProcessorProfiles,
    TF_IPP_FLAG_ENABLED, TF_PROFILETYPE_INPUTPROCESSOR,
};
use windows_core::{IUnknown, PCWSTR};

use super::registry::DEFAULT_LANGID;
use super::{CLSID_BLACKHOLE_TIP, GUID_PROFILE_BLACKHOLE};

/// 输入法注册的语言 ID（与 registry.rs 中 PROFILE_LANGIDS 同源）。
const LANGID: u16 = DEFAULT_LANGID;

// ------------------------------------------------------------------
// 注册状态检测
// ------------------------------------------------------------------

/// 检查输入法是否已在注册表中注册。
///
/// 只探测 `HKEY_CLASSES_ROOT\CLSID\{CLSID_BLACKHOLE_TIP}` 键是否存在：它是
/// `DllRegisterServer` 写入的第一项，无需初始化 COM 即可快速判定。
pub fn is_registered() -> bool {
    unsafe {
        let clsid_path = format!("CLSID\\{{{:?}}}", CLSID_BLACKHOLE_TIP);
        let clsid_path_w: Vec<u16> = clsid_path.encode_utf16().chain(Some(0)).collect();
        let mut hkey = mem::zeroed();
        let result = RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            PCWSTR(clsid_path_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        );
        if result.is_ok() {
            let _ = RegCloseKey(hkey);
            true
        } else {
            false
        }
    }
}

// ------------------------------------------------------------------
// 提权自动注册
// ------------------------------------------------------------------

/// 以管理员权限注册 IME DLL：提权执行 `regsvr32.exe /s <dll_path>` 并等待其退出。
///
/// 走 `ShellExecuteExW` + `"runas"` 动词触发 UAC，因为注册要写 HKCR/HKLM；
/// 用户拒绝提权时 `ShellExecuteExW` 直接失败。必须等到进程结束再判退出码——
/// `regsvr32` 把 `DllRegisterServer` 的 HRESULT 折算成自己的进程退出码，
/// 不等就无从得知注册是否真正成功。
pub fn register_ime(dll_path: &Path) -> io::Result<()> {
    let dll_path_str = dll_path.to_string_lossy();
    let params = format!("/s \"{}\"", dll_path_str);

    let file = null_terminated_wide("regsvr32.exe");
    let verb = null_terminated_wide("runas");
    let parameters = null_terminated_wide(&params);

    let mut sei: SHELLEXECUTEINFOW = unsafe { mem::zeroed() };
    sei.cbSize = mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.hwnd = HWND(ptr::null_mut());
    sei.lpVerb = PCWSTR(verb.as_ptr());
    sei.lpFile = PCWSTR(file.as_ptr());
    sei.lpParameters = PCWSTR(parameters.as_ptr());
    sei.nShow = 0;

    unsafe { ShellExecuteExW(&mut sei) }.map_err(|e| {
        io::Error::other(format!(
            "Failed to launch regsvr32 with elevated privileges: {}",
            e
        ))
    })?;

    // 仅当 fMask 置了 SEE_MASK_NOCLOSEPROCESS 时 hProcess 才有效
    let h_process = sei.hProcess;
    if h_process.is_invalid() {
        return Err(io::Error::other(
            "ShellExecuteExW did not return a process handle",
        ));
    }

    // regsvr32 执行期间可能弹 UAC 交互，等待上限取 30s；超时按失败处理并
    // 立即关闭进程句柄，避免句柄泄漏
    let wait_result = unsafe { WaitForSingleObject(h_process, 30_000) };
    let exit_code = if wait_result == WAIT_OBJECT_0 {
        let mut code: u32 = 0;
        let _ = unsafe { GetExitCodeProcess(h_process, &mut code) };
        code
    } else {
        let _ = unsafe { CloseHandle(h_process) };
        return Err(io::Error::new(
            ErrorKind::TimedOut,
            "regsvr32 did not complete within 30 seconds",
        ));
    };

    let _ = unsafe { CloseHandle(h_process) };

    if exit_code != 0 {
        return Err(io::Error::other(format!(
            "regsvr32 exited with code {}",
            exit_code
        )));
    }

    Ok(())
}

// ------------------------------------------------------------------
// 启用键盘（添加到输入法列表）
// ------------------------------------------------------------------

/// 检查输入法语言配置文件是否已启用（即已添加到输入法列表）。
///
/// 通过 `ITfInputProcessorProfileMgr::GetProfile` 查询：返回 `Ok` 且
/// `dwFlags` 含 `TF_IPP_FLAG_ENABLED` 时视为已启用。仅注册（regsvr32）不会
/// 自动启用配置文件，需要此检查判断用户是否已手动添加键盘。
pub fn is_profile_enabled() -> bool {
    unsafe {
        // TSF COM 对象在未初始化 COM 的进程中也可按进程内方式创建；
        // RPC_E_CHANGED_MODE 表示线程已用其他并发模型初始化过 COM，仍可直接使用，
        // 但此时不能调用 CoUninitialize（本次调用未添加引用）。
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let com_initialized = hr.is_ok();

        let enabled = CoCreateInstance::<Option<&IUnknown>, ITfInputProcessorProfileMgr>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
        .map(|profile_mgr| {
            let mut profile = mem::zeroed();
            match profile_mgr.GetProfile(
                TF_PROFILETYPE_INPUTPROCESSOR,
                LANGID,
                &CLSID_BLACKHOLE_TIP,
                &GUID_PROFILE_BLACKHOLE,
                HKL(ptr::null_mut()),
                &mut profile,
            ) {
                Ok(()) => profile.dwFlags & TF_IPP_FLAG_ENABLED != 0,
                Err(e) => {
                    debug!("GetProfile failed, treating as not enabled: {}", e);
                    false
                }
            }
        })
        .inspect_err(|e| {
            debug!("Failed to create TSF profile manager instance: {}", e);
        })
        .unwrap_or(false);

        if com_initialized {
            CoUninitialize();
        }
        enabled
    }
}

/// 将输入法启用到当前用户输入法列表（等效于设置中"添加键盘"）。
///
/// `ITfInputProcessorProfiles::EnableLanguageProfile` 是按当前用户（HKCU）
/// 生成的启用状态写入，无需管理员权限。对已启用的配置文件重复调用是幂等的。
///
/// COM 初始化、接口创建失败或 TSF 拒绝启用时以 `io::Error` 返回。
pub fn enable_keyboard() -> io::Result<()> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let com_initialized = hr.is_ok();

        let result = CoCreateInstance::<Option<&IUnknown>, ITfInputProcessorProfiles>(
            &CLSID_TF_InputProcessorProfiles,
            None,
            CLSCTX_INPROC_SERVER,
        )
        .map_err(|e| io::Error::other(format!("Failed to create TSF profile instance: {}", e)))
        .and_then(|profiles| {
            profiles
                .EnableLanguageProfile(&CLSID_BLACKHOLE_TIP, LANGID, &GUID_PROFILE_BLACKHOLE, true)
                .map_err(|e| io::Error::other(format!("EnableLanguageProfile failed: {}", e)))
        });

        if com_initialized {
            CoUninitialize();
        }
        result
    }
}

// ------------------------------------------------------------------
// 辅助函数
// ------------------------------------------------------------------

fn null_terminated_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
