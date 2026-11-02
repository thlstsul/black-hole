//! TIP 的 DLL 导出入口：COM 进程内服务器的装配点（`DllMain` / `DllGetClassObject`）。
//!
//! 失败回退遵循 COM 约定：未知 CLSID 返回 `CLASS_E_CLASSNOTAVAILABLE`、聚合请求
//! 返回 `CLASS_E_NOAGGREGATION`；`extern "system"` 边界不允许 unwind，故每个导出
//! 都包一层 `safe_com`，panic 统一转成 `E_UNEXPECTED`。

use super::service::BlackHoleTextService;
use super::{
    CLSID_BLACKHOLE_TIP, GLOBAL_REF_COUNT, dll_add_ref, dll_release, locked, safe_com,
    set_dll_instance,
};
use std::ffi::c_void;
use std::ptr;
#[cfg(debug_assertions)]
use std::{env, fs, process, sync::Once};
#[cfg(debug_assertions)]
use tracing::Level;
#[cfg(debug_assertions)]
use tracing_appender::non_blocking;
#[cfg(debug_assertions)]
use tracing_subscriber::fmt;
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, E_UNEXPECTED, HINSTANCE, S_FALSE,
    S_OK,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, Result, implement};

// ------------------------------------------------------------------
// COM 对象：BlackHoleClassFactory（类厂）
// ------------------------------------------------------------------

#[implement(IClassFactory)]
pub struct BlackHoleClassFactory;

impl IClassFactory_Impl for BlackHoleClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<'_, IUnknown>,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> Result<()> {
        safe_com(|| {
            if !punkouter.is_null() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            if ppv.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe {
                *ppv = ptr::null_mut();
            }

            let service = BlackHoleTextService::new();
            let unknown: IUnknown = service.into();
            unsafe {
                unknown.query(riid, ppv).ok()?;
            }
            dll_add_ref();
            Ok(())
        })
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        safe_com(|| {
            if flock.as_bool() {
                dll_add_ref();
            } else {
                dll_release();
            }
            Ok(())
        })
    }
}

// ------------------------------------------------------------------
// DLL 导出入口
// ------------------------------------------------------------------

const DLL_PROCESS_ATTACH: u32 = 1;

#[cfg(debug_assertions)]
static INIT_LOGS: Once = Once::new();

/// debug 构建下把 DLL 日志写入 `%TEMP%\black_hole_tsf_<pid>.log`。
///
/// DLL 加载在每个宿主进程内，日志按 pid 分文件才能区分来源；release 构建
/// 不初始化（宿主进程的日志无法集中收集）。`Once` 保证每个进程只初始化一次。
#[cfg(debug_assertions)]
fn init_dll_logging() {
    INIT_LOGS.call_once(|| {
        let temp_dir = env::temp_dir();
        let pid = process::id();
        let log_path = temp_dir.join(format!("black_hole_tsf_{}.log", pid));

        let file = match fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            Ok(f) => f,
            Err(_) => return,
        };

        let (non_blocking, _guard) = non_blocking(file);
        let _ = Box::leak(Box::new(_guard));

        let _ = fmt()
            .with_writer(non_blocking)
            .with_max_level(Level::DEBUG)
            .with_ansi(false)
            .with_thread_ids(true)
            .with_line_number(true)
            .with_target(true)
            .with_level(true)
            .try_init();
    });
}

/// DLL 入口：只在 `DLL_PROCESS_ATTACH` 时记录模块句柄（注册时用于取自身路径）
/// 并初始化日志，始终返回 TRUE。加载失败会让输入法整体不可用，此处不做校验。
#[unsafe(no_mangle)]
extern "system" fn DllMain(instance: HINSTANCE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        set_dll_instance(instance);
        #[cfg(debug_assertions)]
        init_dll_logging();
    }
    BOOL(1)
}

/// 导出 `DllGetClassObject`：只响应本 TIP 的 CLSID，其余返回
/// `CLASS_E_CLASSNOTAVAILABLE`（COM 约定：让调用方知道本服务器不提供该对象）。
///
/// `*ppv` 先清零，失败时不留野指针；类厂创建成功后 `dll_add_ref` 为 DLL 保活，
/// 与对象释放时的 `dll_release` 配对。
#[unsafe(no_mangle)]
extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    safe_com(|| {
        if ppv.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *ppv = ptr::null_mut();
        }

        if rclsid.is_null() || unsafe { *rclsid } != CLSID_BLACKHOLE_TIP {
            return Err(CLASS_E_CLASSNOTAVAILABLE.into());
        }

        let factory: IClassFactory = BlackHoleClassFactory.into();
        let result = unsafe { factory.query(riid, ppv) };
        if result.is_ok() {
            dll_add_ref();
        }
        Ok(result)
    })
    .unwrap_or(E_UNEXPECTED)
}

/// 导出 `DllCanUnloadNow`：引用计数为 0 才返回 `S_OK` 允许 COM 卸载本 DLL。
///
/// 计数覆盖类厂、服务实例与 `LockServer` 期间的外部锁定；宿主在对象存活时
/// 回调本 DLL 的代码，提前卸载会让宿主跳转到已卸载的内存。
#[unsafe(no_mangle)]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    safe_com(|| {
        let count = *locked(&GLOBAL_REF_COUNT);
        Ok(if count == 0 { S_OK } else { S_FALSE })
    })
    .unwrap_or(E_UNEXPECTED)
}
