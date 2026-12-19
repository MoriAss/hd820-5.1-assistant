//! Small thread-affine Windows backend. No implicit routing or port selection.
//! Create, run and drop each stream on the same dedicated thread.
//! Opening a render stream reserves the endpoint but does not start playback.

mod endpoint;
mod pacing;
mod stream;

use std::{fmt, marker::PhantomData, rc::Rc};

use windows::Win32::{
    Foundation::{E_INVALIDARG, RPC_E_CHANGED_MODE},
    System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT, COINIT_APARTMENTTHREADED,
        COINIT_MULTITHREADED,
    },
};

pub use endpoint::{default_id, endpoints, set_default, DeviceWatch, Endpoint, Role};
pub use pacing::OutputPacer;
pub use stream::{schedule_audio, stimulus, AudioSchedule, Capture, Format, Packet, Render};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error {
    pub hr: i32,
    pub action: &'static str,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn invalid(action: &'static str) -> Self {
        Self {
            hr: E_INVALIDARG.0,
            action,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}（0x{:08X}）", self.action, self.hr as u32)
    }
}
impl std::error::Error for Error {}

trait Context<T> {
    fn context(self, action: &'static str) -> Result<T>;
}
impl<T> Context<T> for windows_core::Result<T> {
    fn context(self, action: &'static str) -> Result<T> {
        self.map_err(|e| Error {
            hr: e.code().0,
            action,
        })
    }
}

// Every successful CoInitializeEx, including S_FALSE, needs one CoUninitialize.
// A GUI host or DeviceWatch may already own a different threading model.
// Acquire a reference in that apartment so each guard owns its lifetime.
// The Rc marker prevents moving COM-bound objects to another thread.
struct Apartment {
    _thread: PhantomData<Rc<()>>,
}

impl Apartment {
    fn enter(mode: COINIT) -> Result<Self> {
        let mut status = unsafe { CoInitializeEx(None, mode) };
        if status == RPC_E_CHANGED_MODE {
            let existing = if mode == COINIT_APARTMENTTHREADED {
                COINIT_MULTITHREADED
            } else {
                COINIT_APARTMENTTHREADED
            };
            status = unsafe { CoInitializeEx(None, existing) };
        }
        status.ok().context("初始化 COM 失败")?;
        Ok(Self {
            _thread: PhantomData,
        })
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

// For allocations returned by IMMDevice::GetId and IAudioClient::GetMixFormat.
struct TaskMem<T>(*mut T);
impl<T> Drop for TaskMem<T> {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast())) }
    }
}
