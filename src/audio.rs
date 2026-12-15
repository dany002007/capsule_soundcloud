use std::process::{Command, Stdio};

use serde::Serialize;
use tracing::{info, warn};

/// Ищет живой PulseAudio-сокет: env, иначе первый `/tmp/pulse-*/native`.
pub fn pulse_server() -> Option<String> {
    if let Ok(s) = std::env::var("PULSE_SERVER") {
        if !s.is_empty() {
            return Some(s);
        }
    }
    let entries = std::fs::read_dir("/tmp").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("pulse-") {
            let native = entry.path().join("native");
            if native.exists() {
                return Some(format!("unix:{}", native.display()));
            }
        }
    }
    None
}

fn pulse_cmd(bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(server) = pulse_server() {
        cmd.env("PULSE_SERVER", server);
    }
    cmd.env("PULSE_COOKIE", "/root/.config/pulse/cookie");
    cmd.stdin(Stdio::null());
    cmd
}

fn run_ok(bin: &str, args: &[&str]) -> Option<String> {
    let out = pulse_cmd(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn default_sink() -> Option<String> {
    if let Some(s) = run_ok("pactl", &["get-default-sink"]) {
        let s = s.trim();
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    let info = run_ok("pactl", &["info"])?;
    info.lines().find_map(|l| {
        l.strip_prefix("Default Sink:")
            .map(|v| v.trim().to_string())
    })
}

/// Громкость sink в процентах PA (0..100).
pub fn sink_volume_percent(sink: &str) -> Option<u32> {
    let out = run_ok("pactl", &["get-sink-volume", sink])?;
    // "Volume: front-left: 65536 / 100% / 0.00 dB, ..."
    out.split('%').next()?.rsplit(' ').next()?.parse().ok()
}

/// ALSA Master 0..255 (у колонки есть отдельный аппаратный gain).
pub fn master_raw() -> Option<u32> {
    let out = run_ok("amixer", &["-c", "0", "sget", "Master"])?;
    // "  Mono: 255 [100%] [0.00dB]" — сырое значение до первой скобки.
    let line = out.lines().find(|l| l.trim_start().starts_with("Mono:"))?;
    let value = line.split('[').next()?.split_whitespace().last()?;
    value.parse().ok()
}

/// После ребута gain сбрасывается — выставляем 100%, если не 255.
pub fn ensure_master() {
    match master_raw() {
        Some(255) => info!("ALSA Master уже 255 (100%)"),
        Some(v) => {
            warn!("ALSA Master = {v}, выставляю 100%");
            let ok = pulse_cmd("amixer")
                .args(["-c", "0", "sset", "Master", "100%"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false);
            if !ok {
                warn!("не удалось выставить Master 100%");
            }
        }
        None => warn!("amixer не отдал Master — проверь ALSA"),
    }
}

pub fn set_sink_volume(level_0_10: u8) -> Result<(), String> {
    let sink = default_sink().ok_or_else(|| "PulseAudio недоступен".to_string())?;
    let level = level_0_10.min(10) * 10;
    let out = pulse_cmd("pactl")
        .args(["set-sink-volume", &sink, &format!("{level}%")])
        .output()
        .map_err(|e| format!("pactl: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

#[derive(Debug, Serialize)]
pub struct PaInfo {
    pub ok: bool,
    pub sink: Option<String>,
    pub master: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct SystemInfo {
    pub version: String,
    pub pa: PaInfo,
    pub rss_kb: u64,
    pub data_free_kb: u64,
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("VmRSS:"))
                .and_then(|v| v.split_whitespace().next())
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

fn data_free_kb() -> u64 {
    let out = Command::new("df").args(["-k", "/data"]).output();
    let Ok(out) = out else { return 0 };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .skip(1)
        .find_map(|l| {
            let cols: Vec<&str> = l.split_whitespace().collect();
            cols.get(3).and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

pub fn system_info() -> SystemInfo {
    let sink = default_sink();
    let pa_ok = sink.is_some();
    let sink_volume = sink.as_deref().and_then(sink_volume_percent);
    let master = master_raw();
    let _ = sink_volume;
    SystemInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pa: PaInfo {
            ok: pa_ok,
            sink,
            master,
        },
        rss_kb: rss_kb(),
        data_free_kb: data_free_kb(),
    }
}
