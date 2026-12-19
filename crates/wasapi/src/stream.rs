use std::{ptr, thread, time::Duration};

use hd820_audio::{validate_burst, BURST_BYTES, FRAMES_PER_BURST, SAMPLE_RATE};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Media::Audio::*,
    System::{
        Com::COINIT_APARTMENTTHREADED,
        Threading::{
            AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, AvSetMmThreadPriority,
            CreateEventW, WaitForSingleObject, AVRT_PRIORITY_HIGH,
        },
    },
};
use windows_core::{w, GUID};

use crate::{
    endpoint::{activate, active_device},
    Apartment, Context, Endpoint, Error, Result, TaskMem,
};

const SHARED_40_MS: i64 = 400_000;
const EXCLUSIVE_64_MS: i64 = 640_000;
const PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub channels: u16,
    pub rate: u32,
    pub mask: u32,
    pub bits: u16,
    pub float: bool,
    pub block_align: u16,
}

impl Format {
    pub fn supported(self) -> bool {
        matches!((self.channels, self.mask), (6, 0x3f | 0x60f) | (8, 0x63f))
            && self.rate == SAMPLE_RATE as u32
            && matches!(self.bits, 16 | 24 | 32)
            && (!self.float || self.bits == 32)
            && self.block_align == self.channels * (self.bits / 8)
    }

    fn decode(ext: &WAVEFORMATEXTENSIBLE) -> Result<Self> {
        let base = ext.Format;
        let subtype = ext.SubFormat;
        let valid_bits = unsafe { ext.Samples.wValidBitsPerSample };
        let extension_len = base.cbSize;
        if base.wFormatTag != 0xfffe
            || !(22..=238).contains(&extension_len)
            || !matches!(subtype, PCM | FLOAT)
            || valid_bits > base.wBitsPerSample
            || (subtype == FLOAT && !matches!(valid_bits, 0 | 32))
        {
            return Err(Error::invalid("入口必须是带声道掩码的标准 PCM 或 Float32"));
        }
        Ok(Self {
            channels: base.nChannels,
            rate: base.nSamplesPerSec,
            mask: ext.dwChannelMask,
            bits: base.wBitsPerSample,
            float: subtype == FLOAT,
            block_align: base.nBlockAlign,
        })
    }
}

pub(crate) fn mix_format(client: &IAudioClient) -> Result<(Format, TaskMem<WAVEFORMATEX>)> {
    let raw = TaskMem(unsafe { client.GetMixFormat() }.context("读取游戏入口混音格式失败")?);
    if raw.0.is_null() {
        return Err(Error::invalid("驱动返回空混音格式"));
    }
    // WASAPI allocates sizeof(WAVEFORMATEX) + cbSize bytes. Do not read
    // channel mask, valid bits or subtype before verifying the extension.
    let base = unsafe { *raw.0 };
    if base.wFormatTag != 0xfffe || base.cbSize < 22 {
        return Err(Error::invalid("缺少标准声道布局"));
    }
    let ext = unsafe { &*raw.0.cast::<WAVEFORMATEXTENSIBLE>() };
    Ok((Format::decode(ext)?, raw))
}

fn virtual_client(id: &str) -> Result<(IMMDevice, IAudioClient, Format, TaskMem<WAVEFORMATEX>)> {
    let (device, endpoint) = active_device(id)?;
    if !endpoint.is_virtual() {
        return Err(Error::invalid("游戏入口必须是 Voicemeeter 虚拟播放设备"));
    }
    let client = activate(&device)?;
    let (format, raw) = mix_format(&client)?;
    if !format.supported() {
        return Err(Error::invalid(
            "请将 Voicemeeter 入口设置为 48 kHz 标准 5.1 或 7.1 声道",
        ));
    }
    Ok((device, client, format, raw))
}

fn capacity(client: &IAudioClient) -> Result<u32> {
    let frames = unsafe { client.GetBufferSize() }.context("读取音频缓冲容量失败")?;
    // All requests are 40–100 ms. Reject corrupt driver sizes rather than
    // letting an endpoint request several GiB of allocations on startup.
    if frames == 0 || frames > SAMPLE_RATE as u32 * 2 {
        return Err(Error::invalid("音频缓冲容量超出范围"));
    }
    Ok(frames)
}

fn padding(client: &IAudioClient, capacity: u32) -> Result<u32> {
    let frames = unsafe { client.GetCurrentPadding() }.context("读取输出缓冲状态失败")?;
    if frames > capacity {
        return Err(Error::invalid("驱动返回的已用缓冲量超过容量"));
    }
    Ok(frames)
}

struct Scheduler(Option<HANDLE>);
impl Scheduler {
    fn register() -> (Self, String) {
        let mut index = 0;
        match unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut index) } {
            Ok(handle) => {
                let status = match unsafe { AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH) } {
                    Ok(()) => "MMCSS Audio / High".to_owned(),
                    Err(error) => format!("MMCSS Audio，优先级设置失败 {error}"),
                };
                (Self(Some(handle)), status)
            }
            Err(error) => (Self(None), format!("MMCSS 注册失败 {error}")),
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            let _ = unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
    }
}

/// Best-effort MMCSS registration for the calling audio worker. Keep the
/// guard on this thread until the worker finishes, even if setup failed.
#[must_use = "keep the guard on the audio thread for its entire processing loop"]
pub struct AudioSchedule {
    _guard: Scheduler,
    status: String,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl AudioSchedule {
    pub fn status(&self) -> &str {
        &self.status
    }
}

/// Use the same Audio/High policy as capture and render on a separate worker.
pub fn schedule_audio() -> AudioSchedule {
    let (guard, status) = Scheduler::register();
    AudioSchedule {
        _guard: guard,
        status,
        _thread: std::marker::PhantomData,
    }
}

struct Event(HANDLE);
impl Drop for Event {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Service interfaces must be released before the associated IAudioClient,
/// and all COM objects before uninitializing the apartment. Rust drops struct
/// fields in declaration order, after Drop stops the streams.
pub struct Capture {
    pub format: Format,
    pub capacity: u32,
    pub scheduler: String,
    pub pacing: String,
    pub wake_timeouts: u64,
    frame_bytes: usize,
    max_frames: u32,
    clock_capacity: u32,
    missed: u8,
    event_mode: bool,
    capture: IAudioCaptureClient,
    clock_render: IAudioRenderClient,
    client: IAudioClient,
    clock: IAudioClient,
    wake: Option<Event>,
    _scheduler: Scheduler,
    _com: Apartment,
}

#[derive(Debug, Clone, Copy)]
pub struct Packet {
    pub frames: u32,
    pub discontinuity: bool,
}

impl Capture {
    pub fn open(id: &str) -> Result<Self> {
        let com = Apartment::enter(COINIT_APARTMENTTHREADED)?;
        let (guard, scheduler) = Scheduler::register();
        let mut wake = None;
        let (device, mut client, format, raw) = virtual_client(id)?;
        let attempt = unsafe {
            CreateEventW(None, false, false, None).and_then(|handle| {
                wake = Some(Event(handle));
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    SHARED_40_MS,
                    0,
                    raw.0,
                    None,
                )?;
                client.SetEventHandle(handle)
            })
        };
        let (event_mode, mut pacing) = match attempt {
            Ok(()) => (true, "WASAPI 事件".to_owned()),
            Err(err) => {
                // An initialized client may not be initialized twice. Release
                // it before closing its event and activating the polling path.
                drop(client);
                wake = None;
                client = activate(&device)?;
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        SHARED_40_MS,
                        0,
                        raw.0,
                        None,
                    )
                }
                .context("初始化游戏多声道采集失败")?;
                (
                    false,
                    format!("轮询（事件初始化 0x{:08X}）", err.code().0 as u32),
                )
            }
        };
        pacing.reserve(64);
        let clock = activate(&device)?;
        unsafe { clock.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, SHARED_40_MS, 0, raw.0, None) }
            .context("初始化虚拟入口时钟失败")?;
        let capture = unsafe { client.GetService() }.context("打开采集缓冲接口失败")?;
        let clock_render = unsafe { clock.GetService() }.context("打开虚拟时钟接口失败")?;
        let max_frames = capacity(&client)?;
        let clock_capacity = capacity(&clock)?;
        Ok(Self {
            format,
            capacity: max_frames,
            scheduler,
            pacing,
            wake_timeouts: 0,
            frame_bytes: format.block_align as usize,
            max_frames,
            clock_capacity,
            missed: 0,
            event_mode,
            capture,
            clock_render,
            client,
            clock,
            wake,
            _scheduler: guard,
            _com: com,
        })
    }

    pub fn start(&mut self) -> Result<()> {
        self.tick()?;
        unsafe { self.client.Start() }.context("开始游戏入口采集失败")?;
        if let Err(error) = unsafe { self.clock.Start() }.context("开始虚拟入口时钟失败")
        {
            let _ = unsafe { self.client.Stop() };
            return Err(error);
        }
        Ok(())
    }

    /// Keep the shared virtual clock alive even while a game is paused.
    pub fn tick(&mut self) -> Result<()> {
        let frames = self.clock_capacity - padding(&self.clock, self.clock_capacity)?;
        if frames > 0 {
            unsafe {
                self.clock_render
                    .GetBuffer(frames)
                    .context("取得虚拟时钟缓冲失败")?;
                self.clock_render
                    .ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .context("提交虚拟时钟静音失败")?;
            }
        }
        Ok(())
    }

    /// Drain until None, then wait. No allocation, no borrowed device memory
    /// escapes and the driver buffer is released before DSP or encoding.
    pub fn read(&mut self, dst: &mut [u8]) -> Result<Option<Packet>> {
        let announced =
            unsafe { self.capture.GetNextPacketSize() }.context("读取游戏音频包失败")?;
        if announced == 0 {
            return Ok(None);
        }
        if announced > self.max_frames || dst.len() < announced as usize * self.frame_bytes {
            return Err(Error::invalid("采集包超过缓冲容量"));
        }
        let (mut data, mut frames, mut flags) = (ptr::null_mut(), 0, 0);
        unsafe {
            self.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
        }
        .context("取得游戏多声道数据失败")?;
        if frames == 0 {
            return Ok(None); // AUDCLNT_S_BUFFER_EMPTY: no packet to release.
        }
        let result = if frames > self.max_frames || dst.len() < frames as usize * self.frame_bytes {
            Err(Error::invalid("采集包超过缓冲容量"))
        } else {
            let bytes = frames as usize * self.frame_bytes;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                dst[..bytes].fill(0);
                Ok(())
            } else if data.is_null() {
                Err(Error::invalid("非静音采集包没有有效数据"))
            } else {
                // Use the trusted private stride, never a caller-edited field.
                unsafe { ptr::copy_nonoverlapping(data, dst.as_mut_ptr(), bytes) };
                Ok(())
            }
        };
        unsafe { self.capture.ReleaseBuffer(frames) }.context("释放游戏采集缓冲失败")?;
        result?;
        Ok(Some(Packet {
            frames,
            discontinuity: flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0,
        }))
    }

    pub fn wait(&mut self) -> Result<()> {
        if let Some(event) = self.wake.as_ref().filter(|_| self.event_mode) {
            match unsafe { WaitForSingleObject(event.0, 15) } {
                WAIT_OBJECT_0 => self.missed = 0,
                WAIT_TIMEOUT => {
                    self.wake_timeouts = self.wake_timeouts.saturating_add(1);
                    self.missed += 1;
                    if self.missed == 3 {
                        self.event_mode = false;
                        self.pacing.clear();
                        self.pacing.push_str("轮询（事件连续超时）");
                    }
                }
                _ => {
                    return Err(Error {
                        hr: windows_core::Error::from_thread().code().0,
                        action: "等待虚拟入口通知失败",
                    })
                }
            }
        } else {
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = unsafe { self.clock.Stop() };
        let _ = unsafe { self.client.Stop() };
    }
}

pub struct Render {
    pub capacity: u32,
    pub latency_ms: f64,
    pub scheduler: String,
    render: IAudioRenderClient,
    client: IAudioClient,
    _scheduler: Scheduler,
    _com: Apartment,
}

fn spdif_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 0x92, // WAVE_FORMAT_DOLBY_AC3_SPDIF
        nChannels: 2,
        nSamplesPerSec: SAMPLE_RATE as u32,
        nAvgBytesPerSec: SAMPLE_RATE as u32 * 4,
        nBlockAlign: 4,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

fn exclusive_client(device: &IMMDevice) -> Result<IAudioClient> {
    let format = spdif_format();
    let mut client = activate(device)?;
    let mut duration = EXCLUSIVE_64_MS;
    for attempt in 0..2 {
        let init = unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, duration, 0, &format, None)
        };
        match init {
            Ok(()) => return Ok(client),
            Err(err) if attempt == 0 && err.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                // WASAPI requires a fresh client for the aligned retry.
                let frames = capacity(&client)? as i64;
                duration = (frames * 10_000_000 + SAMPLE_RATE as i64 / 2) / SAMPLE_RATE as i64;
                drop(client);
                client = activate(device)?;
            }
            Err(err) => return Err(err).context("初始化 HD820 独占 AC3 输出失败"),
        }
    }
    unreachable!()
}

fn carrier(burst: &[u8]) -> Result<&[u8; BURST_BYTES]> {
    let burst: &[u8; BURST_BYTES] = burst
        .try_into()
        .map_err(|_| Error::invalid("AC3 载体长度必须为 6144 字节"))?;
    validate_burst(burst).map_err(|_| Error::invalid("AC3 载体校验失败"))?;
    Ok(burst)
}

fn same_endpoint(a: &Endpoint, b: &Endpoint) -> bool {
    a.id.eq_ignore_ascii_case(&b.id)
        && a.form_factor == b.form_factor
        && a.hardware_key.eq_ignore_ascii_case(&b.hardware_key)
        && a.driver_section.eq_ignore_ascii_case(&b.driver_section)
        && a.interface.eq_ignore_ascii_case(&b.interface)
}

impl Render {
    /// Initializes the exclusive stream. Drop without calling start() to
    /// perform an initialization-only probe. No default routing is changed.
    pub fn open(id: &str) -> Result<Self> {
        Self::open_inner(id, None)
    }

    /// Revalidate the approval snapshot immediately before activating the
    /// exact IMMDevice that supplied the current hardware metadata.
    pub fn open_checked(expected: &Endpoint) -> Result<Self> {
        Self::open_inner(&expected.id, Some(expected))
    }

    fn open_inner(id: &str, expected: Option<&Endpoint>) -> Result<Self> {
        let com = Apartment::enter(COINIT_APARTMENTTHREADED)?;
        let (device, endpoint) = active_device(id)?;
        if expected.is_some_and(|original| !same_endpoint(original, &endpoint)) {
            return Err(Error::invalid(
                "数字输出硬件或驱动信息已变化，请重新确认设备",
            ));
        }
        if !endpoint.is_output() {
            return Err(Error::invalid("仅可将 AC3 发送到已确认的 USB 数字输出"));
        }
        let (guard, scheduler) = Scheduler::register();
        let client = exclusive_client(&device)?;
        let capacity = capacity(&client)?;
        if capacity < FRAMES_PER_BURST as u32 {
            return Err(Error::invalid("HD820 缓冲小于一个 AC3 帧"));
        }
        let render = unsafe { client.GetService() }.context("打开 AC3 输出缓冲接口失败")?;
        let latency_ms = unsafe { client.GetStreamLatency() }.unwrap_or_default() as f64 / 10_000.0;
        Ok(Self {
            capacity,
            latency_ms,
            scheduler,
            render,
            client,
            _scheduler: guard,
            _com: com,
        })
    }

    pub fn start(&mut self) -> Result<()> {
        unsafe { self.client.Start() }.context("开始 HD820 输出失败")
    }

    pub fn padding(&self) -> Result<u32> {
        padding(&self.client, self.capacity)
    }

    /// Enforce the carrier contract again at the physical write boundary.
    /// Never substitute PCM zero bytes for a missing AC3 burst.
    pub fn write(&mut self, burst: &[u8]) -> Result<()> {
        let burst = carrier(burst)?;
        let frames = FRAMES_PER_BURST as u32;
        let dst = unsafe { self.render.GetBuffer(frames) }.context("取得 AC3 输出缓冲失败")?;
        if dst.is_null() {
            let _ = unsafe { self.render.ReleaseBuffer(0, 0) };
            return Err(Error::invalid("驱动返回空输出缓冲"));
        }
        unsafe {
            ptr::copy_nonoverlapping(burst.as_ptr(), dst, BURST_BYTES);
            self.render.ReleaseBuffer(frames, 0)
        }
        .context("提交 AC3 输出帧失败")
    }
}

impl Drop for Render {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

fn generate_stimulus(frames: &mut [[f32; 6]], position: u64) {
    const FREQUENCIES: [f64; 6] = [401.0, 503.0, 607.0, 61.0, 809.0, 907.0];
    const RATE: u64 = SAMPLE_RATE as u64;
    for (index, frame) in frames.iter_mut().enumerate() {
        let at = position + index as u64;
        let channel = ((at / RATE) % 6) as usize;
        let local = (at % RATE) as f64 / RATE as f64;
        let envelope = (local / 0.03).min(1.0) * ((1.0 - local) / 0.03).min(1.0);
        let phase = std::f64::consts::TAU * FREQUENCIES[channel] * local;
        *frame = [0.0; 6];
        frame[channel] = (0.015_848_9 * envelope * phase.sin()) as f32;
    }
}

/// Explicit, audible diagnostic. Only a validated virtual 5.1 Float32 endpoint
/// accepts this signal. No physical output or default routes are opened here.
pub fn stimulus(source_id: &str, seconds: u32) -> Result<()> {
    if seconds == 0 {
        return Err(Error::invalid("虚拟入口测试时长应大于零"));
    }
    let _com = Apartment::enter(COINIT_APARTMENTTHREADED)?;
    let (_device, client, format, raw) = virtual_client(source_id)?;
    if format.channels != 6 || !format.float || format.block_align != 24 {
        return Err(Error::invalid("虚拟入口测试需要 48 kHz 六声道 Float32"));
    }
    unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 1_000_000, 0, raw.0, None) }
        .context("初始化虚拟六声道测试失败")?;
    let render: IAudioRenderClient =
        unsafe { client.GetService() }.context("打开虚拟测试接口失败")?;
    let capacity = capacity(&client)?;
    let mut samples = vec![[0.0; 6]; capacity as usize];
    let mut position = 0;
    let total = seconds as u64 * SAMPLE_RATE as u64;
    let mut feed = |free: u32| -> Result<()> {
        let frames = (total - position).min(free as u64) as u32;
        if frames == 0 {
            return Ok(());
        }
        let packet = &mut samples[..frames as usize];
        generate_stimulus(packet, position);
        let dst = unsafe { render.GetBuffer(frames) }.context("取得虚拟测试缓冲失败")?;
        if dst.is_null() {
            let _ = unsafe { render.ReleaseBuffer(0, 0) };
            return Err(Error::invalid("驱动返回空虚拟测试缓冲"));
        }
        // Format and size checked before Initialize: six 32-bit floats per frame.
        unsafe {
            ptr::copy_nonoverlapping(packet.as_ptr().cast(), dst, size_of_val(packet));
            render.ReleaseBuffer(frames, 0)
        }
        .context("提交虚拟测试帧失败")?;
        position += frames as u64;
        Ok(())
    };
    feed(capacity)?;
    unsafe { client.Start() }.context("开始虚拟测试失败")?;
    let start = std::time::Instant::now();
    let result = (|| {
        while start.elapsed() < Duration::from_secs(seconds as u64) {
            feed(capacity - padding(&client, capacity)?)?;
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    })();
    result.and(unsafe { client.Stop() }.context("停止虚拟测试失败"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_change_before_activation_is_rejected() {
        let saved = Endpoint {
            id: "old".into(),
            name: "数字输出".into(),
            interface: "USB Audio".into(),
            form_factor: 8,
            state: 1,
            hardware_key: "VID_0001".into(),
            driver_section: "USBAUDIO".into(),
            ..Default::default()
        };
        assert!(saved.is_output());
        assert!(same_endpoint(
            &saved,
            &Endpoint {
                id: "OLD".into(),
                ..saved.clone()
            }
        ));
        for changed in [
            Endpoint {
                id: "new".into(),
                ..saved.clone()
            },
            Endpoint {
                form_factor: 7,
                ..saved.clone()
            },
            Endpoint {
                interface: "Other USB Audio".into(),
                ..saved.clone()
            },
            Endpoint {
                hardware_key: String::new(),
                ..saved.clone()
            },
            Endpoint {
                driver_section: "other".into(),
                ..saved.clone()
            },
        ] {
            assert!(!same_endpoint(&saved, &changed));
        }
        for form in [-1, 0, 1, 5, 9] {
            assert!(!Endpoint {
                form_factor: form,
                ..saved.clone()
            }
            .is_output());
        }
        assert!(!Endpoint {
            state: 2,
            ..saved.clone()
        }
        .is_output());
        assert!(!Endpoint {
            name: "Speakers".into(),
            ..saved
        }
        .is_output());
    }

    #[test]
    fn pcm_layout_alignment_and_rate() {
        let default = Format {
            channels: 6,
            mask: 0x60f,
            rate: 48_000,
            bits: 32,
            float: true,
            block_align: 24,
        };
        assert!(default.supported());
        assert!(Format {
            mask: 0x3f,
            ..default
        }
        .supported());
        assert!(Format {
            channels: 8,
            mask: 0x63f,
            block_align: 32,
            ..default
        }
        .supported());
        assert!(!Format {
            rate: 44_100,
            ..default
        }
        .supported());
        assert!(!Format {
            channels: 7,
            ..default
        }
        .supported());
        assert!(!Format {
            mask: 0x63f,
            ..default
        }
        .supported());
        assert!(!Format {
            block_align: 18,
            ..default
        }
        .supported());
        assert!(!Format {
            bits: 24,
            block_align: 18,
            ..default
        }
        .supported());
        assert!(Format {
            bits: 24,
            block_align: 18,
            float: false,
            ..default
        }
        .supported());
    }

    #[test]
    fn spdif_payload_must_match_complete_encoded_frame() {
        let format = spdif_format();
        let tag = format.wFormatTag;
        assert_eq!(tag, 0x92);
        assert_eq!(format.nBlockAlign as usize * FRAMES_PER_BURST, BURST_BYTES);
        let mut silence = *include_bytes!("../../../assets/silence-ac3-640k.spdif");
        assert!(carrier(&silence).is_ok());
        assert!(carrier(&silence[..BURST_BYTES - 1]).is_err());
        assert!(carrier(&[0; BURST_BYTES]).is_err());
        silence[BURST_BYTES - 1] = 1;
        assert!(carrier(&silence).is_err());
    }

    #[test]
    fn verification_signal_has_only_one_quiet_channel_at_a_time() {
        let mut frames = vec![[1.0; 6]; 2400];
        for channel in 0..6 {
            generate_stimulus(&mut frames, (channel * SAMPLE_RATE) as u64);
            assert_eq!(frames[0], [0.0; 6]);
            assert!(frames.iter().any(|f| f[channel].abs() > 0.015));
            for frame in &frames {
                for (index, value) in frame.iter().enumerate() {
                    assert!(value.abs() <= if index == channel { 0.016 } else { 0.0 });
                }
            }
        }
    }
}
