use crate::Result;
use hd820_wasapi::Endpoint;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub fn read(p: &Path) -> Result<String> {
    let mut s = String::new();
    fs::File::open(p)
        .and_then(|f| f.take(65537).read_to_string(&mut s))
        .map_err(|e| format!("读取 {} 失败，{e}", p.display()))?;
    if s.len() > 65536 {
        return Err("文件超过 64 KiB".into());
    }
    Ok(s.trim_start_matches('\u{feff}').to_string())
}
pub fn write(p: &Path, text: &str) -> Result<()> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let dir = p.parent().ok_or("缺少文件夹")?;
    let tmp = dir.join(format!(
        ".tmp-{}-{}-{}",
        std::process::id(),
        now(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    ));
    let save = || -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut f = fs::File::create_new(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, p)
    };
    save().map_err(|e| format!("写入 {} 失败，{e}", p.display()))
}
pub fn ffmpeg(root: &Path) -> Result<PathBuf> {
    let path = root.join("ffmpeg-path.txt");
    if path.try_exists().map_err(|e| e.to_string())? {
        let data = read(&path)?;
        let raw = data.trim().trim_matches('"');
        if !raw.is_empty() {
            let p = root.join(raw);
            if p.is_file()
                && p.file_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case("ffmpeg.exe"))
            {
                return Ok(p);
            }
            return Err("请检查 ffmpeg-path.txt 中的 ffmpeg.exe 路径".into());
        }
    }
    let system = env::var_os("PATH").unwrap_or_default();
    [root.to_owned(), root.join("bin")]
        .into_iter()
        .chain(env::split_paths(&system).filter(|p| p.is_absolute()))
        .map(|p| p.join("ffmpeg.exe"))
        .find(|p| p.is_file())
        .ok_or_else(|| "未找到 ffmpeg.exe，请放入程序目录或配置 ffmpeg-path.txt".into())
}

/// The supervisor is the sole log writer. Keep at most one previous 1 MiB
/// segment and never write PCM or encoded output in normal use.
pub fn event(root: &Path, line: &str) -> std::io::Result<()> {
    let logs = root.join("logs");
    fs::create_dir_all(&logs)?;
    let file = logs.join("events.log");
    if file.metadata().is_ok_and(|m| m.len() >= 1024 * 1024) {
        fs::rename(&file, logs.join("events.previous.log"))?;
    }
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)?;
    writeln!(out, "{}  {}", now(), line.replace(['\r', '\n'], " "))
}
pub fn id_valid(id: &str) -> bool {
    let Some(g) = id
        .strip_prefix("{0.0.0.00000000}.{")
        .and_then(|g| g.strip_suffix('}'))
    else {
        return false;
    };
    g.len() == 36
        && g.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}
fn model_valid(s: &str) -> bool {
    let mut parts = s.split('|');
    let (Some(hw), Some(d), Some("8"), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !(1..=80).contains(&d.len())
        || !d
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return false;
    }
    let mut fields = hw.split('&');
    for (i, key) in [r"USB\VID_", "PID_", "REV_", "MI_"].iter().enumerate() {
        let Some(f) = fields.next() else {
            return i == 3;
        };
        if !f.strip_prefix(key).is_some_and(|v| {
            v.len() == if i == 3 { 2 } else { 4 } && v.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return false;
        }
    }
    fields.next().is_none()
}
pub fn model(e: &Endpoint) -> Option<String> {
    let s =
        format!("{}|{}|{}", e.hardware_key, e.driver_section, e.form_factor).to_ascii_uppercase();
    (e.is_output() && model_valid(&s)).then_some(s)
}
pub fn same(a: &Endpoint, b: &Endpoint) -> bool {
    a.id.eq_ignore_ascii_case(&b.id)
        && a.form_factor == b.form_factor
        && a.hardware_key.eq_ignore_ascii_case(&b.hardware_key)
        && a.driver_section.eq_ignore_ascii_case(&b.driver_section)
        && a.interface.eq_ignore_ascii_case(&b.interface)
}
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub volume: u8,
    pub bass: u8,
    pub bass_enabled: bool,
    pub fps: bool,
    pub source: String,
    pub output: String,
    pub ports: BTreeMap<String, String>,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 70,
            bass: 50,
            bass_enabled: false,
            fps: true,
            source: String::new(),
            output: String::new(),
            ports: BTreeMap::new(),
        }
    }
}
#[derive(Debug, PartialEq)]
pub enum Choice<'a> {
    Ready(&'a Endpoint),
    Confirm(&'a Endpoint),
    Missing,
    Conflict,
    Ambiguous,
}
impl Choice<'_> {
    pub fn hint(&self) -> &'static str {
        match self {
            Self::Ready(_) => "已识别数字输出",
            Self::Confirm(_) => "首次发现此 USB 端口，请核对后确认",
            Self::Missing => "请接入或手动选择 HD820 数字输出",
            Self::Conflict => "设备信息与记录不符，已阻止自动切换",
            Self::Ambiguous => "多个同型号设备在线，请手动选择",
        }
    }
}
impl Settings {
    pub fn validated(self) -> Result<Self> {
        if self.volume > 100
            || self.bass > 100
            || [&self.source, &self.output]
                .iter()
                .any(|s| !s.is_empty() && !id_valid(s))
            || self.ports.len() > 32
            || self
                .ports
                .iter()
                .any(|(id, m)| !id_valid(id) || &id.to_ascii_lowercase() != id || !model_valid(m))
        {
            return Err("设备记录或音量无效，原文件保留".into());
        }
        Ok(self)
    }
    fn legacy(root: &Path) -> Result<Self> {
        let mut s = Self::default();
        let old = root.join("bass-settings.txt");
        if old.exists() {
            let t = read(&old)?;
            let v: Vec<_> = t.lines().collect();
            let bit = |x: &str| match x {
                "1" => Ok(true),
                "0" => Ok(false),
                _ => Err("旧版设置开关无效"),
            };
            if v.len() != 6 {
                return Err("需要 3.5 版的六行设置文件".into());
            }
            s.bass_enabled = bit(v[0])?;
            s.bass = v[1].parse().map_err(|_| "低音比例无效")?;
            s.fps = bit(v[2])?;
            s.volume = v[3].parse().map_err(|_| "音量无效")?;
            s.source = v[4].into();
            s.output = v[5].into();
        }
        let p = root.join("approved-outputs.txt");
        if p.exists() {
            let t = read(&p)?;
            let mut lines = t.lines();
            if lines.next() != Some("HD820-approved-spdif-v1") {
                return Err("端口记录版本错误".into());
            }
            for line in lines {
                let (id, m) = line.split_once('\t').ok_or("端口记录损坏")?;
                if s.ports
                    .insert(id.to_ascii_lowercase(), m.to_ascii_uppercase())
                    .is_some()
                {
                    return Err("重复端口记录".into());
                }
            }
        }
        s.validated()
    }
    pub fn load(root: &Path) -> Result<Self> {
        let p = root.join("settings-v4.json");
        if !p.try_exists().map_err(|e| e.to_string())? {
            return Self::legacy(root);
        }
        serde_json::from_str::<Self>(&read(&p)?)
            .map_err(|e| format!("设置无法读取，原文件已保留。{e}"))?
            .validated()
    }
    pub fn save(&self, root: &Path) -> Result<()> {
        self.clone().validated()?;
        let p = root.join("settings-v4.json");
        let data = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        if p.exists() {
            let old = read(&p)?;
            if old == data {
                return Ok(());
            }
            serde_json::from_str::<Self>(&old)
                .map_err(|e| e.to_string())?
                .validated()?;
            write(&root.join("logs/settings-v4.previous.json"), &old)?;
        }
        write(&p, &data)
    }
    pub fn remember(&mut self, e: &Endpoint) -> Result<()> {
        let key = e.id.to_ascii_lowercase();
        if let Some(m) = model(e) {
            if self.ports.len() >= 32 && !self.ports.contains_key(&key) {
                return Err("已确认端口数量已达上限".into());
            }
            self.ports.insert(key, m);
        }
        self.output = e.id.clone();
        Ok(())
    }
    pub fn input<'a>(&self, all: &'a [Endpoint]) -> Option<&'a Endpoint> {
        let mut it = all.iter().filter(|e| e.is_source());
        if self.source.is_empty() {
            let first = it.next()?;
            it.next().is_none().then_some(first)
        } else {
            it.find(|e| e.id.eq_ignore_ascii_case(&self.source))
        }
    }
    pub fn choose<'a>(&self, all: &'a [Endpoint]) -> Choice<'a> {
        let key = self.output.to_ascii_lowercase();
        if key.is_empty() {
            return Choice::Missing;
        }
        let known = self.ports.get(&key);
        let mut outs = all.iter().filter(|e| e.is_output());
        if let Some(e) = outs.clone().find(|e| e.id.eq_ignore_ascii_case(&key)) {
            return if known.is_none() || model(e).as_ref() == known {
                Choice::Ready(e)
            } else {
                Choice::Conflict
            };
        }
        let Some(m) = known else {
            return Choice::Missing;
        };
        let mut matches = outs.by_ref().filter(|e| model(e).as_ref() == Some(m));
        let Some(e) = matches.next() else {
            return Choice::Missing;
        };
        if matches.next().is_some() {
            return Choice::Ambiguous;
        }
        match self.ports.get(&e.id.to_ascii_lowercase()) {
            None => Choice::Confirm(e),
            Some(prev) if prev == m => Choice::Ready(e),
            _ => Choice::Conflict,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn out(i: u8) -> Endpoint {
        Endpoint {
            id: format!("{{0.0.0.00000000}}.{{00000000-0000-0000-0000-{i:012}}}"),
            name: "数字输出".into(),
            interface: "USB PnP".into(),
            hardware_key: r"USB\VID_0D8C&PID_000C&REV_0100&MI_00".into(),
            driver_section: "USB108X64".into(),
            state: 1,
            form_factor: 8,
            ..Default::default()
        }
    }
    #[test]
    fn relative_encoder_pin_cannot_silently_fall_back_to_path() {
        let dir = env::temp_dir().join(format!("hd820-pin-{}-{}", std::process::id(), now()));
        fs::create_dir(&dir).unwrap();
        let pin = dir.join("ffmpeg-path.txt");
        let ff = dir.join("bin/ffmpeg.exe");
        write(&pin, "bin/ffmpeg.exe").unwrap();
        assert!(ffmpeg(&dir).is_err());
        fs::create_dir(dir.join("bin")).unwrap();
        fs::write(&ff, []).unwrap();
        assert_eq!(ffmpeg(&dir).unwrap(), ff);
        fs::remove_file(ff).unwrap();
        fs::remove_file(pin).unwrap();
        fs::remove_dir(dir.join("bin")).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn never_select_by_name() {
        let mut s = Settings::default();
        let a = out(1);
        let b = out(2);
        assert_eq!(s.choose(&[a.clone(), b.clone()]), Choice::Missing);
        s.remember(&a).unwrap();
        assert_eq!(s.choose(std::slice::from_ref(&b)), Choice::Confirm(&b));
        s.remember(&b).unwrap();
        assert_eq!(s.choose(std::slice::from_ref(&a)), Choice::Ready(&a));
        assert_eq!(s.choose(&[a.clone(), out(3)]), Choice::Ambiguous);
        let mut wrong = b.clone();
        wrong.driver_section = "DIFFERENT".into();
        assert_eq!(s.choose(&[wrong, a.clone()]), Choice::Conflict);
        let mut other = a;
        other.interface = "Realtek USB Audio".into();
        assert!(!other.is_output());
        assert_eq!(s.choose(&[other]), Choice::Missing);
    }
    #[test]
    fn reject_bad_records() {
        assert!(!model_valid(r"USB\VID_1234&PID_ABCD|A|8"));
        assert!(model_valid(r"USB\VID_1234&PID_ABCD&REV_FFFF|X|8"));
        assert!(!id_valid("not an endpoint"));
        assert!(id_valid(&out(3).id));
    }
    #[test]
    fn full_list_cannot_replace_the_preferred_device() {
        let mut c = Settings::default();
        for i in 0..32 {
            c.remember(&out(i)).unwrap()
        }
        let before = c.clone();
        assert!(c.remember(&out(32)).is_err());
        assert_eq!(c, before);
    }
    #[test]
    fn invalid_settings_never_select_a_default() {
        let mut c = Settings {
            volume: 101,
            ..Default::default()
        };
        assert!(c.clone().validated().is_err());
        c.volume = 75;
        c.output = "USB".into();
        assert!(c.validated().is_err());
    }
}
