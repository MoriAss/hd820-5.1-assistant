use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use windows::Win32::{
    Foundation::PROPERTYKEY,
    Media::Audio::*,
    System::{
        Com::{
            CoCreateInstance, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
        },
        Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ},
    },
};
use windows_core::{
    implement, interface, w, IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, HSTRING, PCWSTR,
};

use crate::{stream::mix_format, Apartment, Context, Error, Format, Result, TaskMem};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
    pub interface: String,
    pub hardware_key: String,
    pub driver_section: String,
    pub form_factor: i32,
    pub state: u32,
    pub mix: Option<Format>,
    pub default_console: bool,
    pub default_multimedia: bool,
}

impl Endpoint {
    pub(crate) fn is_virtual(&self) -> bool {
        self.state == DEVICE_STATE_ACTIVE.0
            && self.interface.to_ascii_lowercase().contains("voicemeeter")
    }

    pub fn is_source(&self) -> bool {
        self.is_virtual() && self.mix.is_some_and(|mix| mix.supported())
    }

    /// Only a candidate check. User approval and hardware matching are still
    /// required in the application. Missing form-factor metadata fails closed.
    pub fn is_output(&self) -> bool {
        if self.state != DEVICE_STATE_ACTIVE.0 || !matches!(self.form_factor, 7 | 8) {
            return false;
        }
        let hardware = self.interface.to_ascii_lowercase();
        let name = self.name.to_ascii_lowercase();
        // Some mainboards enumerate their on-board S/PDIF as "Realtek USB
        // Audio". Do not offer that device as an HD820 even on a fresh setup.
        if hardware.contains("realtek") || name.contains("realtek") {
            return false;
        }
        (hardware.contains("usb") || hardware.contains("hd820"))
            && ["数字", "digital", "s/pdif", "spdif"]
                .iter()
                .any(|part| name.contains(part))
    }
}

// These MMDevices registry properties are the source of the legacy approval
// keys. Missing or unsupported properties are never guessed from friendly names.
struct Properties(HSTRING);
impl Properties {
    fn from_id(id: &str) -> Result<Self> {
        let guid = id
            .rsplit_once('.')
            .map(|(_, guid)| guid)
            .filter(|guid| {
                guid.len() == 38
                    && guid.starts_with('{')
                    && guid.ends_with('}')
                    && guid.as_bytes()[1..37]
                        .iter()
                        .all(|b| b.is_ascii_hexdigit() || *b == b'-')
            })
            .ok_or(Error::invalid("音频端点没有有效的注册表标识"))?;
        Ok(Self(HSTRING::from(format!(
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\{guid}\Properties"
        ))))
    }

    fn text(&self, key: PCWSTR) -> String {
        let mut buf = [0u16; 1024];
        let mut size = size_of_val(&buf) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &self.0,
                key,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status.is_err() || size as usize > size_of_val(&buf) || !size.is_multiple_of(2) {
            return String::new();
        }
        let chars = &buf[..size as usize / 2];
        String::from_utf16(chars.strip_suffix(&[0]).unwrap_or(chars)).unwrap_or_default()
    }

    fn form_factor(&self) -> i32 {
        let mut value = 0i32;
        let mut size = size_of_val(&value) as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                &self.0,
                w!("{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},0"),
                RRF_RT_REG_DWORD,
                None,
                Some((&raw mut value).cast()),
                Some(&mut size),
            )
        };
        if status.is_ok() && size == 4 {
            value
        } else {
            -1
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER) }
        .context("创建音频设备枚举器失败")
}

pub(crate) fn activate(device: &IMMDevice) -> Result<IAudioClient> {
    unsafe { device.Activate(CLSCTX_INPROC_SERVER, None) }.context("打开音频接口失败")
}

fn get_id(device: &IMMDevice) -> Result<String> {
    let memory = TaskMem(unsafe { device.GetId() }.context("读取音频设备 ID 失败")?.0);
    if memory.0.is_null() {
        return Err(Error::invalid("音频设备 ID 为空"));
    }
    // The OS owns the allocation contract: a NUL-terminated UTF-16 string.
    unsafe { PCWSTR(memory.0).to_string() }.map_err(|_| Error::invalid("设备 ID 编码无效"))
}

fn describe(device: &IMMDevice) -> Result<Endpoint> {
    let id = get_id(device)?;
    let state = unsafe { device.GetState() }
        .context("读取音频设备状态失败")?
        .0;
    let props = Properties::from_id(&id)?;
    Ok(Endpoint {
        id,
        state,
        name: props.text(w!("{a45c254e-df1c-4efd-8020-67d146a850e0},2")),
        interface: props.text(w!("{b3f8fa53-0004-438e-9003-51a46e139bfc},6")),
        hardware_key: props.text(w!("{80f111c3-b103-42e1-afb6-db7a6fa8be1f},0")),
        driver_section: props.text(w!("{a8b865dd-2e3d-4094-ad97-e593a70c75d6},6")),
        form_factor: props.form_factor(),
        ..Endpoint::default()
    })
}

pub(crate) fn active_device(id: &str) -> Result<(IMMDevice, Endpoint)> {
    if id.trim().is_empty() || id.len() > 4096 || id.contains('\0') {
        return Err(Error::invalid("请选择明确的播放设备"));
    }
    let device =
        unsafe { enumerator()?.GetDevice(&HSTRING::from(id)) }.context("查找音频设备失败")?;
    let endpoint: IMMEndpoint = device.cast().context("获取音频端点失败")?;
    if unsafe { endpoint.GetDataFlow() }.context("检查播放端点类型失败")? != eRender {
        return Err(Error::invalid("所选设备不是播放端点"));
    }
    let meta = describe(&device)?;
    if !meta.id.eq_ignore_ascii_case(id) {
        return Err(Error::invalid("实际设备 ID 与选择不一致"));
    }
    if meta.state != DEVICE_STATE_ACTIVE.0 {
        return Err(Error {
            hr: AUDCLNT_E_DEVICE_INVALIDATED.0,
            action: "播放设备已离线或停用",
        });
    }
    Ok((device, meta))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Console,
    Multimedia,
}

impl Role {
    fn native(self) -> ERole {
        match self {
            Role::Console => eConsole,
            Role::Multimedia => eMultimedia,
        }
    }
}

fn default_of(devices: &IMMDeviceEnumerator, role: Role) -> Result<String> {
    let device = unsafe { devices.GetDefaultAudioEndpoint(eRender, role.native()) }
        .context("读取默认音频设备失败")?;
    get_id(&device)
}

pub fn default_id(role: Role) -> Result<String> {
    let _com = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    // In Rust 2021, a temporary in the tail expression would outlive _com.
    // Release the enumerator before uninitializing a newly created apartment.
    let devices = enumerator()?;
    default_of(&devices, role)
}

/// Metadata only for physical outputs. Query mix format on Voicemeeter only.
/// Endpoints that vanish during enumeration are left out of this snapshot.
pub fn endpoints() -> Result<Vec<Endpoint>> {
    let _com = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    let devices = enumerator()?;
    let console = default_of(&devices, Role::Console).ok();
    let media = default_of(&devices, Role::Multimedia).ok();
    let list = unsafe { devices.EnumAudioEndpoints(eRender, DEVICE_STATE(DEVICE_STATEMASK_ALL)) }
        .context("枚举播放设备失败")?;
    let count = unsafe { list.GetCount() }.context("读取播放设备数量失败")?;
    let mut entries = Vec::new();
    for index in 0..count {
        let Ok(device) = (unsafe { list.Item(index) }) else {
            continue;
        };
        let Ok(mut entry) = describe(&device) else {
            continue;
        };
        entry.default_console = console
            .as_ref()
            .is_some_and(|id| entry.id.eq_ignore_ascii_case(id));
        entry.default_multimedia = media
            .as_ref()
            .is_some_and(|id| entry.id.eq_ignore_ascii_case(id));
        if entry.is_virtual() {
            entry.mix = activate(&device)
                .and_then(|client| mix_format(&client).map(|(f, _)| f))
                .ok();
        }
        entries.push(entry);
    }
    Ok(entries)
}

// IPolicyConfig is undocumented. Only slot 10 after IUnknown is used; the
// skipped entries are private placeholders, never called. No visibility,
// format, volume or communications-role controls are exposed.
const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
#[interface("F8679F50-850A-41CF-9C72-430F290290C8")]
unsafe trait IPolicyConfig: IUnknown {
    fn skip0(&self) -> HRESULT;
    fn skip1(&self) -> HRESULT;
    fn skip2(&self) -> HRESULT;
    fn skip3(&self) -> HRESULT;
    fn skip4(&self) -> HRESULT;
    fn skip5(&self) -> HRESULT;
    fn skip6(&self) -> HRESULT;
    fn skip7(&self) -> HRESULT;
    fn skip8(&self) -> HRESULT;
    fn skip9(&self) -> HRESULT;
    fn set_default_endpoint(&self, id: PCWSTR, role: i32) -> HRESULT;
}

/// Callers must snapshot old defaults and avoid restoring over user changes.
pub fn set_default(id: &str, role: Role) -> Result<()> {
    let _com = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    let (_, meta) = active_device(id)?;
    let policy: IPolicyConfig =
        unsafe { CoCreateInstance(&POLICY_CONFIG, None, CLSCTX_INPROC_SERVER) }
            .context("系统不支持默认设备策略接口")?;
    let target = HSTRING::from(meta.id);
    unsafe { policy.set_default_endpoint(PCWSTR(target.as_ptr()), role.native().0) }
        .ok()
        .context("切换默认播放设备失败")
}

#[implement(IMMNotificationClient)]
struct Notifications {
    changed: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for Notifications_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows_core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows_core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows_core::Result<()> {
        self.changed.store(true, Ordering::Release);
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &PCWSTR,
    ) -> windows_core::Result<()> {
        if flow == eRender && (role == eConsole || role == eMultimedia) {
            self.changed.store(true, Ordering::Release);
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows_core::Result<()> {
        // Includes per-session volume churn. Do not enumerate on these events.
        Ok(())
    }
}

/// Keep on the controller thread. Callbacks only set a flag, never open
/// streams or block on the UI, even during hot-plug storms.
pub struct DeviceWatch {
    devices: IMMDeviceEnumerator,
    callback: IMMNotificationClient,
    changed: Arc<AtomicBool>,
    _com: Apartment,
}

impl DeviceWatch {
    pub fn new() -> Result<Self> {
        let com = Apartment::enter(COINIT_MULTITHREADED)?;
        let devices = enumerator()?;
        let changed = Arc::new(AtomicBool::new(false));
        let callback: IMMNotificationClient = Notifications {
            changed: changed.clone(),
        }
        .into();
        unsafe { devices.RegisterEndpointNotificationCallback(&callback) }
            .context("注册设备变更通知失败")?;
        Ok(Self {
            devices,
            callback,
            changed,
            _com: com,
        })
    }

    pub fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::AcqRel)
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        // MMDeviceEnumerator does not AddRef the callback. If unregister
        // fails keep a reference alive rather than risk a use-after-free.
        if unsafe {
            self.devices
                .UnregisterEndpointNotificationCallback(&self.callback)
        }
        .is_err()
        {
            std::mem::forget(self.callback.clone());
        }
    }
}
