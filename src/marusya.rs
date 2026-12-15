//! Занятость Маруси: когда она слушает или говорит, кольцо принадлежит ей.
//!
//! Источник — те же syslog-записи voice-agent, что читает `voice.rs`:
//! переходы `voice_engine_impl`, `OnPhraseStart`, `SPEECH: start/stop`,
//! `onSpeechPlaybackFinished`, загрузки LED-анимаций. Ничего не пишем в
//! voice-agent и не останавливаем его.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Сколько ещё держим кольцо после того, как она перестала слушать.
const IDLE_TAIL: Duration = Duration::from_millis(1200);
/// Хвост после окончания речи (финальная анимация `ready`).
const SPEECH_TAIL: Duration = Duration::from_millis(1000);
/// Анимация громкости кольца, если её не видно по состояниям.
const VOLUME_TAIL: Duration = Duration::from_millis(2500);
/// Оверлей громкости на сегментном дисплее (clock-led).
const DISPLAY_VOLUME_TAIL: Duration = Duration::from_millis(2500);
/// Fallback, если строки состояний в прошивке другие.
const RESPONSE_FALLBACK: Duration = Duration::from_millis(2500);
/// Если события voice-agent пропали, не держим кольцо вечно.
const STALE: Duration = Duration::from_secs(25);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Listening,
    Thinking,
    Speaking,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Listening => "listening",
            State::Thinking => "thinking",
            State::Speaking => "speaking",
        }
    }
}

struct Inner {
    state: State,
    /// До какого момента не отдавать кольцо, даже если state уже Idle.
    hold_until: Instant,
    /// До какого момента не отдавать дисплей: voice-agent показывает громкость.
    display_hold_until: Instant,
    last_event: Instant,
}

pub struct Gate {
    inner: Mutex<Inner>,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner {
                state: State::Idle,
                hold_until: Instant::now(),
                display_hold_until: Instant::now(),
                last_event: Instant::now(),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Разбирает одну строку syslog. Лишние строки игнорируются.
    pub fn observe(&self, record: &str) {
        let now = Instant::now();
        let mut g = self.lock();
        let mut relevant = false;

        if record.contains("WAITING_FOR_KEYWORD => PHRASE_IN_PROGRESS")
            || record.contains("OnPhraseStart activation type")
        {
            g.state = State::Listening;
            g.hold_until = now;
            relevant = true;
        } else if record.contains("PHRASE_IN_PROGRESS => PHRASE_RESULT_PENDING") {
            if g.state != State::Speaking {
                g.state = State::Thinking;
            }
            relevant = true;
        } else if record.contains("PHRASE_RESULT_PENDING => WAITING_FOR_KEYWORD") {
            if g.state != State::Speaking {
                g.state = State::Idle;
                g.hold_until = now + IDLE_TAIL;
            }
            relevant = true;
        } else if record.contains("SPEECH: start") {
            g.state = State::Speaking;
            relevant = true;
        } else if record.contains("onSpeechPlaybackFinished") || record.contains("SPEECH: stop") {
            g.state = State::Idle;
            g.hold_until = now + SPEECH_TAIL;
            relevant = true;
        } else if record.contains("IDLE => WAITING_FOR_KEYWORD") {
            g.state = State::Idle;
            g.hold_until = now;
            relevant = true;
        } else if record.contains("OnVolumeChangedEvent")
            || record.contains("OnSetVolumeRequest")
            || record.contains("adjustVolume:")
            || record.contains("setVolume")
        {
            // Штатный voice-agent рисует громкость прямо на clock-led.
            // Кольцо и музыку это не приглушает — только дисплей уступает.
            g.display_hold_until = now + DISPLAY_VOLUME_TAIL;
            relevant = true;
        }

        if record.contains("led animation loaded") {
            if record.contains("volume.json") && g.state == State::Idle {
                g.hold_until = g.hold_until.max(now + VOLUME_TAIL);
            }
            if record.contains("listening_start.json") {
                g.state = State::Listening;
                g.hold_until = now;
            }
            relevant = true;
        }
        if relevant {
            g.last_event = now;
        }
    }

    /// Fallback: ответ пришёл, но строк состояний мы не увидели.
    /// Не меняет state, чтобы не залипнуть навсегда — только продлевает hold.
    pub fn note_response(&self, listen: bool, tts: bool) {
        if !listen && !tts {
            return;
        }
        let now = Instant::now();
        let mut g = self.lock();
        if g.state == State::Idle {
            g.hold_until = g.hold_until.max(now + RESPONSE_FALLBACK);
        }
        g.last_event = now;
    }

    pub fn busy(&self) -> bool {
        let now = Instant::now();
        let mut g = self.lock();
        if g.state != State::Idle && now.duration_since(g.last_event) > STALE {
            g.state = State::Idle;
            g.hold_until = now;
        }
        g.state != State::Idle || now < g.hold_until
    }

    /// Для дисплея: он уступает не только речи/слушанию, но и оверлею
    /// громкости, который voice-agent рисует на тех же сегментах.
    pub fn display_busy(&self) -> bool {
        if self.busy() {
            return true;
        }
        Instant::now() < self.lock().display_hold_until
    }

    pub fn state_name(&self) -> &'static str {
        self.lock().state.name()
    }

    pub fn state(&self) -> State {
        self.lock().state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_and_speech_keep_the_ring() {
        let gate = Gate::new();
        assert!(!gate.busy());
        gate.observe(
            "voice-agent: [voice_engine_impl.cpp:423] WAITING_FOR_KEYWORD => PHRASE_IN_PROGRESS",
        );
        assert!(gate.busy());
        assert_eq!(gate.state_name(), "listening");
        gate.observe(
            "voice-agent: [voice_engine_impl.cpp:544] PHRASE_IN_PROGRESS => PHRASE_RESULT_PENDING",
        );
        assert_eq!(gate.state_name(), "thinking");
        gate.observe("voice-agent: [media_playback.cpp:54] SPEECH: start");
        assert_eq!(gate.state_name(), "speaking");
        gate.observe("voice-agent: [voice_agent.cpp:3755] onSpeechPlaybackFinished");
        assert_eq!(gate.state_name(), "idle");
        // Хвост после речи ещё держит кольцо, но не навсегда.
        assert!(gate.busy());
        std::thread::sleep(SPEECH_TAIL + Duration::from_millis(100));
        assert!(!gate.busy());
    }

    #[test]
    fn volume_animation_yields_without_changing_state() {
        let gate = Gate::new();
        gate.observe("voice-agent: [led_animation_parser.cpp:147] led animation loaded from /usr/share/voice-agent/led/volume.json (12 frames)");
        assert!(gate.busy());
        assert_eq!(gate.state_name(), "idle");
    }

    #[test]
    fn volume_change_yields_display_only() {
        let gate = Gate::new();
        assert!(!gate.display_busy());
        gate.observe("voice-agent: [voice_agent.cpp:7875] OnVolumeChangedEvent: volume=25, remote=0");
        assert!(gate.display_busy());
        assert!(!gate.busy(), "громкость не должна душить музыку/кольцо");
        assert_eq!(gate.state_name(), "idle");
    }
}
