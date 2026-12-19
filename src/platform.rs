//! Session-local coordination. Only the audio lock is shared with v3.
//! Show/quit events and login tasks are deliberately version specific.
use crate::Result;
use std::ptr::{null, null_mut};
use windows::{
    core::{Interface, BSTR},
    Win32::{
        Foundation::{VARIANT_FALSE, VARIANT_TRUE},
        System::{Com::*, TaskScheduler::*, Variant::VARIANT},
    },
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{
        Authorization::ConvertSidToStringSidW, GetTokenInformation, TokenUser, TOKEN_QUERY,
        TOKEN_USER,
    },
    System::Threading::*,
    UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR},
};
pub const INSTANCE: &str = r"Local\HD820_Rust_v4";
pub const SHOW: &str = r"Local\HD820_Rust_v4_Show";
pub const EXIT: &str = r"Local\HD820_Rust_v4_Exit";
pub const AUDIO: &str = r"Local\HD820GameBridge_20261003";
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn last() -> String {
    std::io::Error::last_os_error().to_string()
}
pub fn message(s: &str) {
    unsafe {
        MessageBoxW(
            null_mut(),
            wide(s).as_ptr(),
            wide("HD820 · Rust").as_ptr(),
            MB_ICONERROR,
        );
    }
}
pub struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
impl Handle {
    fn new(h: HANDLE) -> Result<Self> {
        if h.is_null() {
            Err(last())
        } else {
            Ok(Self(h))
        }
    }
    pub fn unique(name: &str) -> Result<Option<Self>> {
        let name = wide(name);
        unsafe {
            SetLastError(0);
            let h = CreateMutexW(null(), 0, name.as_ptr());
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let obj = Self::new(h)?;
            Ok((!exists).then_some(obj))
        }
    }
    pub fn busy() -> Result<bool> {
        unsafe {
            let h = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(AUDIO).as_ptr());
            if h.is_null() {
                return if GetLastError() == ERROR_FILE_NOT_FOUND {
                    Ok(false)
                } else {
                    Err(last())
                };
            }
            drop(Self(h));
            Ok(true)
        }
    }
    pub fn audio() -> Result<Self> {
        Self::unique(AUDIO)?.ok_or_else(|| "另一版本正在运行，请先从旧版托盘退出并恢复输出".into())
    }
    pub fn event(name: &str) -> Result<Self> {
        Self::new(unsafe { CreateEventW(null(), 0, 0, wide(name).as_ptr()) })
    }
    pub fn take(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
    pub fn signal(name: &str) -> Result<()> {
        let name = wide(name);
        for _ in 0..20 {
            unsafe {
                let h = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
                if !h.is_null() {
                    let h = Self(h);
                    return if SetEvent(h.0) != 0 {
                        Ok(())
                    } else {
                        Err(last())
                    };
                }
            }
            crate::engine::pause(50)
        }
        Err("未找到运行中的 Rust 版助手".into())
    }
}
fn user_sid() -> Result<String> {
    unsafe {
        let mut h = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h) == 0 {
            return Err(last());
        }
        let token = Handle(h);
        let mut data = [0usize; 128];
        let mut n = 0;
        if GetTokenInformation(
            token.0,
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut n,
        ) == 0
        {
            return Err(last());
        }
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        let mut raw = null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut raw) == 0 {
            return Err(last());
        }
        let sid = windows::core::PCWSTR(raw)
            .to_string()
            .map_err(|e| e.to_string());
        LocalFree(raw.cast());
        sid
    }
}
const ARGS: &str = "--background --autostart";
struct Com(bool);
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() }
        }
    }
}
pub fn startup(change: Option<bool>) -> Result<bool> {
    let sid = user_sid()?;
    let path = std::env::current_exe().map_err(|e| e.to_string())?;
    let init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if init.is_err() && init.0 as u32 != 0x80010106 {
        return Err(format!("COM 初始化失败 {init:?}"));
    }
    let _com = Com(init.is_ok());
    let service: ITaskService =
        unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| e.to_string())?;
    let empty = VARIANT::default();
    unsafe { service.Connect(&empty, &empty, &empty, &empty) }.map_err(|e| e.to_string())?;
    let folder = unsafe { service.GetFolder(&BSTR::from("\\")) }.map_err(|e| e.to_string())?;
    let find = |name: &str| match unsafe { folder.GetTask(&BSTR::from(name)) } {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.code().0 as u32 == 0x80070002 => Ok(None),
        Err(e) => Err(e.to_string()),
    };
    let name = format!("HD820_Rust_v4_{sid}");
    let file = path.to_str().ok_or("程序路径无法转换")?;
    if change == Some(true) {
        if let Some(old) = find(&format!("HD820Game5_1Assistant_{sid}"))? {
            if unsafe { old.Enabled() }
                .map_err(|e| e.to_string())?
                .as_bool()
            {
                return Err("旧版自启仍生效，请先在旧版中关闭自启".into());
            }
        }
    }
    let mut task = find(&name)?;
    if task.is_none() && change == Some(true) {
        let register = || -> windows::core::Result<IRegisteredTask> {
            unsafe {
                let d = service.NewTask(0)?;
                let principal = d.Principal()?;
                let user = BSTR::from(sid.as_str());
                principal.SetUserId(&user)?;
                principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
                principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;
                let cfg = d.Settings()?;
                cfg.SetStartWhenAvailable(VARIANT_TRUE)?;
                cfg.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
                cfg.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
                cfg.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
                cfg.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
                let trigger: ILogonTrigger = d.Triggers()?.Create(TASK_TRIGGER_LOGON)?.cast()?;
                trigger.SetUserId(&user)?;
                trigger.SetDelay(&BSTR::from("PT15S"))?;
                let action: IExecAction = d.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
                action.SetPath(&BSTR::from(file))?;
                action.SetArguments(&BSTR::from(ARGS))?;
                action.SetWorkingDirectory(&BSTR::from(
                    path.parent().unwrap().to_string_lossy().as_ref(),
                ))?;
                folder.RegisterTaskDefinition(
                    &BSTR::from(name.as_str()),
                    &d,
                    TASK_CREATE.0,
                    &VARIANT::from(user),
                    &empty,
                    TASK_LOGON_INTERACTIVE_TOKEN,
                    &empty,
                )
            }
        };
        task = Some(register().map_err(|e| e.to_string())?)
    }
    let Some(task) = task else { return Ok(false) };
    let matches = || -> windows::core::Result<bool> {
        unsafe {
            let def = task.Definition()?;
            let actions = def.Actions()?;
            let mut count = 0;
            actions.Count(&mut count)?;
            if count != 1 {
                return Ok(false);
            }
            let action: IExecAction = actions.get_Item(1)?.cast()?;
            let (mut p, mut args) = (BSTR::new(), BSTR::new());
            action.Path(&mut p)?;
            action.Arguments(&mut args)?;
            let mut mode = TASK_LOGON_TYPE::default();
            let mut level = TASK_RUNLEVEL_TYPE::default();
            let principal = def.Principal()?;
            principal.LogonType(&mut mode)?;
            principal.RunLevel(&mut level)?;
            let triggers = def.Triggers()?;
            triggers.Count(&mut count)?;
            if count != 1 {
                return Ok(false);
            }
            let tr: ILogonTrigger = triggers.get_Item(1)?.cast()?;
            let mut active = VARIANT_FALSE;
            tr.Enabled(&mut active)?;
            Ok(active.as_bool()
                && p.to_string().eq_ignore_ascii_case(file)
                && args == ARGS
                && mode == TASK_LOGON_INTERACTIVE_TOKEN
                && level == TASK_RUNLEVEL_LUA)
        }
    };
    if !matches().map_err(|e| e.to_string())? {
        return Err("已有自启任务与当前程序不匹配，未修改".into());
    }
    if let Some(b) = change {
        unsafe { task.SetEnabled(if b { VARIANT_TRUE } else { VARIANT_FALSE }) }
            .map_err(|e| e.to_string())?
    }
    let enabled = unsafe { task.Enabled() }
        .map_err(|e| e.to_string())?
        .as_bool();
    if change.is_some_and(|x| x != enabled) {
        return Err("自启设置回读不一致".into());
    }
    Ok(enabled)
}
