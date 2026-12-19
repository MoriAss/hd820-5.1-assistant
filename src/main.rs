#![windows_subsystem = "windows"]
#![recursion_limit = "256"]
mod app;
mod check;
mod config;
mod engine;
mod platform;
mod route;
mod stability;
mod trace;
use config::{Choice, Settings};
use engine::{ms, pause, Session};
use hd820_wasapi as wa;
use platform::Handle;
use std::{
    env, fs,
    path::{Path, PathBuf},
};
type Result<T> = std::result::Result<T, String>;

fn hardware(root: &Path, args: &[String]) -> Result<()> {
    let _gate = Handle::audio()?;
    let mut c = Settings::load(root)?;
    let list = wa::endpoints().map_err(|e| e.to_string())?;
    let Choice::Ready(out) = c.choose(&list) else {
        return Err("请先在界面选择并确认目标端口".into());
    };
    let logs = root.join("logs");
    if args[0] == "--probe-output" {
        let render = wa::Render::open_checked(out).map_err(|e| e.to_string())?;
        return config::write(
            &logs.join("output-initialize.txt"),
            &format!(
                "独占初始化成功，未播放。缓冲 {} 帧，驱动延迟 {:.1} ms",
                render.capacity, render.latency_ms
            ),
        );
    }
    let test = args[0] == "--test-speakers";
    let duration = if test {
        args.get(1)
            .map_or(Ok(18), |s| s.parse::<u64>())
            .map_err(|_| "测试时长应为整数秒")?
            .clamp(1, 36)
            * 1000
    } else {
        0
    };
    if !test {
        c.source = c.input(&list).ok_or("找不到虚拟入口")?.id.clone()
    }
    fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    let mut session = Session::launch(
        &c,
        out.clone(),
        config::ffmpeg(root)?,
        test,
        (!test).then(|| logs.join("chain-proof.spdif")),
    )?;
    let mut operation = || -> Result<()> {
        while session.snapshot().real == 0 {
            session.drain_trace(root);
            if let Some(e) = session.fault() {
                return Err(e.reason);
            }
            if ms(session.start) > 6500 {
                return Err("启动超时".into());
            }
            pause(20)
        }
        if !test {
            pause(500);
            wa::stimulus(&c.source, 6).map_err(|e| e.to_string())?;
            pause(600)
        }
        while ms(session.start) < duration {
            session.drain_trace(root);
            if let Some(e) = session.fault() {
                return Err(e.reason);
            }
            pause(25)
        }
        Ok(())
    };
    let result = operation();
    let stopped_at = ms(session.start);
    session.cancel();
    let stopping = std::time::Instant::now();
    while !session.ended() {
        if ms(stopping) > 9000 {
            engine::exit_stalled(root)
        }
        pause(10)
    }
    let error = session.fault().map(|e| e.reason).or_else(|| result.err());
    session.finish_trace(root, error.as_ref().map(|_| stopped_at));
    let stats = session.snapshot();
    config::write(
        &logs.join(if test {
            "speaker-test.json"
        } else {
            "chain-proof.json"
        }),
        &stats.json(ms(session.start), "Stopped", error.as_deref()),
    )?;
    if let Some(e) = error {
        return Err(e);
    }
    if stats.real == 0 {
        return Err("未检测到有效声音包".into());
    }
    Ok(())
}

fn execute(root: PathBuf, args: &[String], gui: bool) -> Result<()> {
    let logs = root.join("logs");
    if gui {
        let Some(_instance) = Handle::unique(platform::INSTANCE)? else {
            return if args.iter().any(|s| s == "--background") {
                Ok(())
            } else {
                Handle::signal(platform::SHOW)
            };
        };
        let c = Settings::load(&root)?;
        return app::run(
            root,
            c,
            args.iter().any(|s| s == "--background"),
            args.iter().any(|s| s == "--autostart"),
        );
    }
    let cmd = args[0].as_str();
    if args.len() != 1 && !(cmd == "--test-speakers" && args.len() == 2) {
        return Err("命令参数无效".into());
    }
    match cmd {
        "--exit" => Handle::signal(platform::EXIT),
        "--list" => config::write(&logs.join("endpoints.txt"), &check::list()?),
        "--diagnose" => {
            let (ok, report) = check::diagnose(&root, &Settings::load(&root)?);
            config::write(&logs.join("diagnose.txt"), &report)?;
            if ok {
                Ok(())
            } else {
                Err("无声检查未通过，详见 logs/diagnose.txt".into())
            }
        }
        "--verify-offline" => {
            let proof = check::offline(&config::ffmpeg(&root)?, true)?;
            fs::create_dir_all(&logs)
                .and_then(|()| fs::write(logs.join("offline.spdif"), proof))
                .map_err(|e| e.to_string())
        }
        "--restore" => {
            let _gate = Handle::audio()?;
            config::write(&logs.join("restore-result.txt"), route::restore(&root)?)
        }
        "--enable-startup" | "--disable-startup" | "--status" => {
            let _gate =
                Handle::unique(r"Local\HD820_Rust_v4_Startup")?.ok_or("正在处理自启设置")?;
            let startup = platform::startup(match cmd {
                "--enable-startup" => Some(true),
                "--disable-startup" => Some(false),
                _ => None,
            })?;
            config::write(
                &logs.join("status.txt"),
                &format!(
                    "Version={}\nStartup={startup}\nAudioBusy={}\n",
                    env!("CARGO_PKG_VERSION"),
                    Handle::busy()?
                ),
            )
        }
        "--probe-output" | "--test-speakers" | "--verify-chain" => hardware(&root, args),
        _ => Err("未知命令，详见 README.md".into()),
    }
}
fn main() -> std::process::ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let gui = args
        .iter()
        .all(|s| matches!(s.as_str(), "--show" | "--background" | "--autostart"));
    let Some(root) = env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_owned))
    else {
        return std::process::ExitCode::FAILURE;
    };
    match execute(root.clone(), &args, gui) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            let _ = config::write(
                &root.join("logs/last-error.txt"),
                &format!("{} {e}", config::now()),
            );
            if gui && !args.iter().any(|s| s == "--background") {
                platform::message(&e)
            }
            std::process::ExitCode::FAILURE
        }
    }
}
