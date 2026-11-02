//! TIP 的注册与反注册实现（导出 `DllRegisterServer` / `DllUnregisterServer`）。
//!
//! 由 `regsvr32` 在提权进程中调用，因此可以写 HKCR/HKLM。注册既要写 CLSID 与
//! CTF\TIP 注册表项，也要经 TSF 接口登记配置与类别——缺任一半 TSF 都不加载本 TIP；
//! 反注册逆向执行同一组操作，缺失项尽力而为忽略，保证可重复调用。

use super::{
    CLSID_BLACKHOLE_TIP, CLSID_TF_INPUTPROCESSORPROFILES, GUID_PROFILE_BLACKHOLE, TIP_DISPLAY_NAME,
    TIP_PROFILE_NAME, get_dll_instance,
};
use std::mem;
use std::ptr;
use std::slice;
use windows::Win32::Foundation::{E_FAIL, HMODULE, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_LOCAL_MACHINE, REG_DWORD, REG_SZ, RegCloseKey, RegCreateKeyW,
    RegDeleteTreeW, RegSetValueExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::HKL;
use windows::Win32::UI::TextServices::{
    CLSID_TF_CategoryMgr, CLSID_TF_InputProcessorProfiles, GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
    GUID_TFCAT_TIP_KEYBOARD, GUID_TFCAT_TIPCAP_COMLESS, GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT, GUID_TFCAT_TIPCAP_SECUREMODE,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT, GUID_TFCAT_TIPCAP_UIELEMENTENABLED, ITfCategoryMgr,
    ITfInputProcessorProfileMgr, ITfInputProcessorProfiles,
};
use windows_core::{GUID, HRESULT, IUnknown, PCWSTR, Result, w};

// ------------------------------------------------------------------
// 注册表辅助函数
// ------------------------------------------------------------------

unsafe fn set_reg_value(hkey: HKEY, name: PCWSTR, value: PCWSTR) {
    let data = unsafe { value.as_wide() };
    let bytes = unsafe { slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2) };
    let _ = unsafe { RegSetValueExW(hkey, name, Some(0), REG_SZ, Some(bytes)) };
}

unsafe fn set_reg_dword(hkey: HKEY, name: PCWSTR, value: u32) {
    let bytes = value.to_le_bytes();
    let _ = unsafe { RegSetValueExW(hkey, name, Some(0), REG_DWORD, Some(&bytes)) };
}

unsafe fn create_key(root: HKEY, path: PCWSTR) -> Result<HKEY> {
    let mut hkey = unsafe { mem::zeroed() };
    let result = unsafe { RegCreateKeyW(root, path, &mut hkey) };
    if result.is_err() {
        return Err(result.into());
    }
    Ok(hkey)
}

/// 写入 `CTF\TIP\{clsid}\LanguageProfile\{langid}\{profile}`：默认值 = 配置名，
/// `Enable`=1 表示该语言下本 TIP 可用（TSF 据此在输入法列表中展示）。
unsafe fn register_language_profile(
    root: HKEY,
    clsid: &GUID,
    profile: &GUID,
    langid: &str,
) -> Result<()> {
    let lp_path = format!(
        "SOFTWARE\\Microsoft\\CTF\\TIP\\{{{:?}}}\\LanguageProfile\\{}\\{{{:?}}}",
        clsid, langid, profile
    );
    let lp_path_w: Vec<u16> = lp_path.encode_utf16().chain(Some(0)).collect();
    let hkey = unsafe { create_key(root, PCWSTR(lp_path_w.as_ptr()))? };
    unsafe { set_reg_value(hkey, PCWSTR(ptr::null()), TIP_PROFILE_NAME) };
    unsafe { set_reg_dword(hkey, w!("Enable"), 1) };
    let _ = unsafe { RegCloseKey(hkey) };
    Ok(())
}

/// 注册的 TSF 类别（与 SampleIME 同集合）。
///
/// TSF 按类别筛选 TIP：缺 `GUID_TFCAT_TIP_KEYBOARD` 不会出现在键盘列表中，
/// 缺各项 `TIPCAP_*` 则安全模式、沉浸式、语言栏等能力失效。
const SUPPORT_CATEGORIES: &[GUID] = &[
    GUID_TFCAT_TIP_KEYBOARD,
    GUID_TFCAT_DISPLAYATTRIBUTEPROVIDER,
    GUID_TFCAT_TIPCAP_UIELEMENTENABLED,
    GUID_TFCAT_TIPCAP_SECUREMODE,
    GUID_TFCAT_TIPCAP_COMLESS,
    GUID_TFCAT_TIPCAP_INPUTMODECOMPARTMENT,
    GUID_TFCAT_TIPCAP_IMMERSIVESUPPORT,
    GUID_TFCAT_TIPCAP_SYSTRAYSUPPORT,
];

/// 注册语言配置文件所用的 LANGID：数值用于 TSF API，字符串是注册表键名的
/// 十六进制写法，两者必须对应同一语言，否则会出现"注册了但列表里没有"。
const PROFILE_LANGIDS: &[(u16, &str)] = &[(DEFAULT_LANGID, "0804")];

/// 输入法注册/启用的语言 ID（简体中文），是 LANGID 的单一来源。
pub(crate) const DEFAULT_LANGID: u16 = 0x0804;

// ------------------------------------------------------------------
// DllRegisterServer（注册）
// ------------------------------------------------------------------

/// 导出 `DllRegisterServer`：由 `regsvr32` 在提权进程中调用，写入 COM 与
/// TSF/CTF 注册项，并向 TSF 登记配置文件与类别。
///
/// 任一步失败即返回 `E_FAIL`（`regsvr32` 据此报告失败），已写入的键不回滚：
/// 反注册后重新注册即可清理残留。
#[unsafe(no_mangle)]
extern "system" fn DllRegisterServer() -> HRESULT {
    unsafe {
        // 1. COM 注册：HKCR\CLSID\{clsid}（默认值 = 显示名）
        let clsid_path = format!("CLSID\\{{{:?}}}", CLSID_BLACKHOLE_TIP);
        let clsid_path_w: Vec<u16> = clsid_path.encode_utf16().chain(Some(0)).collect();
        let hkey = match create_key(HKEY_CLASSES_ROOT, PCWSTR(clsid_path_w.as_ptr())) {
            Ok(h) => h,
            Err(_) => return E_FAIL,
        };
        set_reg_value(hkey, PCWSTR(ptr::null()), TIP_DISPLAY_NAME);
        let _ = RegCloseKey(hkey);

        // InprocServer32：进程内服务器路径 + Apartment 线程模型
        // （TSF 在宿主 UI 线程上以 STA 方式创建本 TIP）
        let server_path = format!("CLSID\\{{{:?}}}\\InprocServer32", CLSID_BLACKHOLE_TIP);
        let server_path_w: Vec<u16> = server_path.encode_utf16().chain(Some(0)).collect();
        let hkey = match create_key(HKEY_CLASSES_ROOT, PCWSTR(server_path_w.as_ptr())) {
            Ok(h) => h,
            Err(_) => return E_FAIL,
        };
        let mut dll_path = [0u16; 512];
        let instance = get_dll_instance().unwrap_or_default();
        let _len = GetModuleFileNameW(Some(HMODULE(instance.0)), &mut dll_path);
        let dll_path_pcw = PCWSTR(dll_path.as_ptr());
        set_reg_value(hkey, PCWSTR(ptr::null()), dll_path_pcw);
        set_reg_value(hkey, w!("ThreadingModel"), w!("Apartment"));
        let _ = RegCloseKey(hkey);

        // 类别键只需存在，具体类别由下方 `ITfCategoryMgr` 写入
        let cat_path = format!(
            "CLSID\\{{{:?}}}\\Implemented Categories\\{{{:?}}}",
            CLSID_BLACKHOLE_TIP, GUID_TFCAT_TIP_KEYBOARD
        );
        let cat_path_w: Vec<u16> = cat_path.encode_utf16().chain(Some(0)).collect();
        let hkey = match create_key(HKEY_CLASSES_ROOT, PCWSTR(cat_path_w.as_ptr())) {
            Ok(h) => h,
            Err(_) => return E_FAIL,
        };
        let _ = RegCloseKey(hkey);

        // 2. TSF/CTF 注册（HKLM 64 位视图）：只写 HKCR 时部分 TSF 客户端
        // 仍找不到该 TIP
        let ctf_tip_path = format!(
            "SOFTWARE\\Microsoft\\CTF\\TIP\\{{{:?}}}",
            CLSID_BLACKHOLE_TIP
        );
        let ctf_tip_path_w: Vec<u16> = ctf_tip_path.encode_utf16().chain(Some(0)).collect();
        let hkey = match create_key(HKEY_LOCAL_MACHINE, PCWSTR(ctf_tip_path_w.as_ptr())) {
            Ok(h) => h,
            Err(_) => return E_FAIL,
        };
        set_reg_value(hkey, PCWSTR(ptr::null()), TIP_DISPLAY_NAME);
        let _ = RegCloseKey(hkey);

        for (_, langid_str) in PROFILE_LANGIDS {
            if register_language_profile(
                HKEY_LOCAL_MACHINE,
                &CLSID_BLACKHOLE_TIP,
                &GUID_PROFILE_BLACKHOLE,
                langid_str,
            )
            .is_err()
            {
                return E_FAIL;
            }
        }

        // 3. WOW6432Node：32 位宿主读取的重定向视图。写入失败可忽略——
        // 32 位支持属于尽力而为，不影响 64 位输入法使用
        let ctf_tip_path_wow = format!(
            "SOFTWARE\\WOW6432Node\\Microsoft\\CTF\\TIP\\{{{:?}}}",
            CLSID_BLACKHOLE_TIP
        );
        let ctf_tip_path_wow_w: Vec<u16> = ctf_tip_path_wow.encode_utf16().chain(Some(0)).collect();
        if let Ok(hkey) = create_key(HKEY_LOCAL_MACHINE, PCWSTR(ctf_tip_path_wow_w.as_ptr())) {
            set_reg_value(hkey, PCWSTR(ptr::null()), TIP_DISPLAY_NAME);
            let _ = RegCloseKey(hkey);

            for (_, langid_str) in PROFILE_LANGIDS {
                let _ = register_language_profile(
                    HKEY_LOCAL_MACHINE,
                    &CLSID_BLACKHOLE_TIP,
                    &GUID_PROFILE_BLACKHOLE,
                    langid_str,
                );
            }
        }

        // 4. 通过 TSF API 登记配置文件与类别：TSF 另有一份自维护的配置/类别
        // 缓存，只写注册表不足以让 TIP 出现在输入法列表中
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let com_initialized = hr.is_ok();

        // 0x80010106 = RPC_E_CHANGED_MODE：线程已用其他套间模型初始化过 COM，
        // 仍可创建进程内接口，但本次调用未增加引用计数，结束时不能 CoUninitialize
        if com_initialized || hr.0 == 0x80010106u32 as i32 {
            if let Ok(profile_mgr) = CoCreateInstance::<
                Option<&IUnknown>,
                ITfInputProcessorProfileMgr,
            >(
                &CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER
            ) {
                let desc: Vec<u16> = "Black-Hole IME".encode_utf16().collect();
                let icon_file: Vec<u16> = {
                    let mut path = [0u16; 512];
                    let instance = get_dll_instance().unwrap_or_default();
                    let _len = GetModuleFileNameW(Some(HMODULE(instance.0)), &mut path);
                    let len = path.iter().position(|&c| c == 0).unwrap_or(path.len());
                    path[..len].to_vec()
                };

                for (langid, _) in PROFILE_LANGIDS {
                    let _ = profile_mgr.RegisterProfile(
                        &CLSID_BLACKHOLE_TIP,
                        *langid,
                        &GUID_PROFILE_BLACKHOLE,
                        &desc,
                        &icon_file,
                        0,
                        HKL(ptr::null_mut()),
                        0,
                        true,
                        0,
                    );
                }
            }

            if let Ok(cat_mgr) = CoCreateInstance::<Option<&IUnknown>, ITfCategoryMgr>(
                &CLSID_TF_CategoryMgr,
                None,
                CLSCTX_INPROC_SERVER,
            ) {
                for cat in SUPPORT_CATEGORIES {
                    let _ =
                        cat_mgr.RegisterCategory(&CLSID_BLACKHOLE_TIP, cat, &CLSID_BLACKHOLE_TIP);
                }
            }

            if let Ok(profiles) = CoCreateInstance::<Option<&IUnknown>, ITfInputProcessorProfiles>(
                &CLSID_TF_INPUTPROCESSORPROFILES,
                None,
                CLSCTX_INPROC_SERVER,
            ) {
                let _ = profiles.Register(&CLSID_BLACKHOLE_TIP);
            }

            if com_initialized {
                CoUninitialize();
            }
        }
    }
    S_OK
}

// ------------------------------------------------------------------
// DllUnregisterServer（反注册）
// ------------------------------------------------------------------

/// 导出 `DllUnregisterServer`：尽力删除注册项，缺失项忽略，可重复调用。
///
/// 先经 TSF API 反注册配置与类别（TSF 侧缓存），再删除 HKCR/HKLM 的键树；
/// 顺序反过来会让 TSF 仍认为 TIP 存在，留下无法启用的残留项。
#[unsafe(no_mangle)]
extern "system" fn DllUnregisterServer() -> HRESULT {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let com_initialized = hr.is_ok();

        if com_initialized || hr.0 == 0x80010106u32 as i32 {
            if let Ok(profile_mgr) = CoCreateInstance::<
                Option<&IUnknown>,
                ITfInputProcessorProfileMgr,
            >(
                &CLSID_TF_InputProcessorProfiles, None, CLSCTX_INPROC_SERVER
            ) {
                for (langid, _) in PROFILE_LANGIDS {
                    let _ = profile_mgr.UnregisterProfile(
                        &CLSID_BLACKHOLE_TIP,
                        *langid,
                        &GUID_PROFILE_BLACKHOLE,
                        0,
                    );
                }
            }

            if let Ok(cat_mgr) = CoCreateInstance::<Option<&IUnknown>, ITfCategoryMgr>(
                &CLSID_TF_CategoryMgr,
                None,
                CLSCTX_INPROC_SERVER,
            ) {
                for cat in SUPPORT_CATEGORIES {
                    let _ =
                        cat_mgr.UnregisterCategory(&CLSID_BLACKHOLE_TIP, cat, &CLSID_BLACKHOLE_TIP);
                }
            }

            if com_initialized {
                CoUninitialize();
            }
        }

        // 移除 COM 注册（整棵 CLSID 键树，含 InprocServer32 与类别键）
        let clsid_path = format!("CLSID\\{{{:?}}}", CLSID_BLACKHOLE_TIP);
        let clsid_path_w: Vec<u16> = clsid_path.encode_utf16().chain(Some(0)).collect();
        let _ = RegDeleteTreeW(HKEY_CLASSES_ROOT, PCWSTR(clsid_path_w.as_ptr()));

        // 移除 TSF/CTF 注册（64 位视图）
        let ctf_tip_path = format!(
            "SOFTWARE\\Microsoft\\CTF\\TIP\\{{{:?}}}",
            CLSID_BLACKHOLE_TIP
        );
        let ctf_tip_path_w: Vec<u16> = ctf_tip_path.encode_utf16().chain(Some(0)).collect();
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(ctf_tip_path_w.as_ptr()));

        // 移除 WOW6432Node 注册（32 位视图）
        let ctf_tip_path_wow = format!(
            "SOFTWARE\\WOW6432Node\\Microsoft\\CTF\\TIP\\{{{:?}}}",
            CLSID_BLACKHOLE_TIP
        );
        let ctf_tip_path_wow_w: Vec<u16> = ctf_tip_path_wow.encode_utf16().chain(Some(0)).collect();
        let _ = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(ctf_tip_path_wow_w.as_ptr()));
    }
    S_OK
}
