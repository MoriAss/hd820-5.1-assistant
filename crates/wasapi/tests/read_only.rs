//! Opt-in Windows integration checks. No default routes or physical outputs
//! are changed. The loopback check counts frames only and writes no PCM.
use std::time::{Duration, Instant};

use hd820_wasapi::{default_id, endpoints, Capture, DeviceWatch, Role};

#[test]
#[ignore = "requires an active Windows audio session and a configured Voicemeeter endpoint"]
fn virtual_capture_without_routing() -> hd820_wasapi::Result<()> {
    let read_defaults = || {
        Ok::<_, hd820_wasapi::Error>([default_id(Role::Console)?, default_id(Role::Multimedia)?])
    };
    eprintln!("Reading defaults");
    let before = read_defaults()?;
    eprintln!("Registering callbacks");
    let watch = DeviceWatch::new()?;
    eprintln!("Reading render metadata");
    let devices = endpoints()?;
    let active = devices.iter().filter(|ep| ep.state == 1).count();
    let digital = devices.iter().filter(|ep| ep.is_output()).count();
    let identified = devices
        .iter()
        .filter(|ep| {
            ep.is_output()
                && ep
                    .hardware_key
                    .to_ascii_uppercase()
                    .starts_with("USB\\VID_")
                && !ep.driver_section.is_empty()
        })
        .count();
    println!("active={active} digital={digital} identified_usb={identified}");
    assert!(devices
        .iter()
        .any(|e| e.default_console && e.id.eq_ignore_ascii_case(&before[0])));
    assert!(devices
        .iter()
        .any(|e| e.default_multimedia && e.id.eq_ignore_ascii_case(&before[1])));
    let virtual_id = devices
        .iter()
        .find(|e| e.is_source())
        .expect("configured Voicemeeter endpoint")
        .id
        .clone();
    let expected = devices
        .iter()
        .find(|e| e.id == virtual_id)
        .unwrap()
        .mix
        .unwrap();
    std::thread::spawn(move || -> hd820_wasapi::Result<()> {
        for run in 1..=2 {
            let mut stream = Capture::open(&virtual_id)?;
            assert_eq!(stream.format, expected);
            let mut bytes = vec![0; stream.capacity as usize * stream.format.block_align as usize];
            stream.start()?;
            let started = Instant::now();
            let (mut frames, mut discontinuities) = (0u64, 0u32);
            while started.elapsed() < Duration::from_secs(2) {
                stream.tick()?;
                while let Some(packet) = stream.read(&mut bytes)? {
                    frames += u64::from(packet.frames);
                    discontinuities += u32::from(packet.discontinuity);
                }
                stream.wait()?;
            }
            println!(
                "run={run} format={:?} scheduler={} pacing={} frames={} discontinuities={} timeouts={}",
                stream.format, stream.scheduler, stream.pacing, frames, discontinuities, stream.wake_timeouts
            );
            assert!(frames > 48_000);
        }
        Ok(())
    }).join().expect("virtual capture thread")?;
    drop(watch);
    assert!(before == read_defaults()?, "unexpected routing change");
    Ok(())
}
