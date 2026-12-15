//! Глушение ответов voice-agent (Маруси) на уровне PulseAudio.
//!
//! Глушится только поток TTS voice-agent (`application.name = "voice-agent"`
//! или `media.name = "SPEECH"`), наша музыка и системные звуки не затрагиваются.
//! Нужно, чтобы не слышать «у вас нет подписки» и филлеры на прямые команды.

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use tracing::{info, warn};

static MUTE_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);
static STOP: AtomicBool = AtomicBool::new(false);

pub fn start() {
    let spawned = thread::Builder::new().name("tts-mute".into()).spawn(run);
    if let Err(e) = spawned {
        warn!("tts: не удалось запустить поток глушения: {e}");
    }
}

/// Глушить ответы voice-agent ближайшие `seconds` секунд (окно продлевается).
pub fn mute_for(seconds: u64) {
    let until = Instant::now() + Duration::from_secs(seconds);
    let mut g = MUTE_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(until);
}

pub fn muting() -> bool {
    let g = MUTE_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    g.is_some_and(|until| Instant::now() < until)
}

pub fn stop() {
    STOP.store(true, Ordering::Relaxed);
}

fn run() {
    let mut muted: Vec<u32> = Vec::new();
    loop {
        let active = muting();
        if active {
            for id in voice_agent_inputs() {
                if !muted.contains(&id) {
                    if set_mute(id, true) {
                        info!("tts: глушу ответ voice-agent (sink-input #{id})");
                        muted.push(id);
                    }
                }
            }
        } else if !muted.is_empty() {
            for id in muted.drain(..) {
                let _ = set_mute(id, false);
            }
        }
        if STOP.load(Ordering::Relaxed) {
            for id in muted.drain(..) {
                let _ = set_mute(id, false);
            }
            return;
        }
        thread::sleep(if active {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(250)
        });
    }
}

fn pulse_command(bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    if let Some(server) = crate::audio::pulse_server() {
        cmd.env("PULSE_SERVER", server);
    }
    cmd.env("PULSE_COOKIE", "/root/.config/pulse/cookie");
    cmd
}

fn voice_agent_inputs() -> Vec<u32> {
    let out = match pulse_command("pactl")
        .args(["list", "sink-inputs"])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return Vec::new(),
    };
    parse_voice_agent_inputs(&String::from_utf8_lossy(&out.stdout))
}

/// Разбирает `pactl list sink-inputs`: только поток TTS voice-agent.
fn parse_voice_agent_inputs(text: &str) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut current: Option<u32> = None;
    let mut is_tts = false;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("Sink Input #") {
            if let Some(id) = current {
                if is_tts {
                    ids.push(id);
                }
            }
            current = rest.trim().parse().ok();
            is_tts = false;
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("application.name = \"voice-agent\"")
            || lower.contains("application.process.binary = \"voice-agent\"")
            || lower.contains("application.name = \"marusya\"")
            || lower.contains("application.name = \"маруся\"")
            || lower.contains("media.name = \"speech\"")
        {
            if !lower.contains("capsule-soundcloud") {
                is_tts = true;
            }
        }
    }
    if let Some(id) = current {
        if is_tts {
            ids.push(id);
        }
    }
    ids
}

fn set_mute(id: u32, mute: bool) -> bool {
    let out = pulse_command("pactl")
        .args([
            "set-sink-input-mute",
            &id.to_string(),
            if mute { "1" } else { "0" },
        ])
        .output();
    match out {
        Ok(out) if out.status.success() => true,
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            if mute {
                warn!(
                    "tts: не заглушить #{id}: {}",
                    err.trim().chars().take(120).collect::<String>()
                );
            }
            false
        }
        Err(e) => {
            if mute {
                warn!("tts: pactl: {e}");
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_only_voice_agent_speech() {
        let text = r#"
Sink Input #27
	Properties:
		application.name = "capsule-soundcloud"
		media.name = "capsule-soundcloud"

Sink Input #28
	Properties:
		application.name = "voice-agent"
		media.name = "SPEECH"

Sink Input #29
	Properties:
		application.name = "paplay"
		media.name = "notification"
"#;
        assert_eq!(parse_voice_agent_inputs(text), vec![28]);
    }

    #[test]
    fn mute_window_extends() {
        assert!(!muting());
        mute_for(5);
        assert!(muting());
    }
}
