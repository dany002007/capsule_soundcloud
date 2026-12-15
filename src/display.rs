//! Сегментный дисплей Capsule Mini: свои часы и мордашка.
//!
//! Стоковое ядро 4.9 отдаёт 30 каналов в sysfs:
//! `/sys/class/leds/clock-led1..30/brightness` (0..255).
//! Пока Маруся слушает/говорит, кадры не пишем: экраном владеет voice-agent.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::{info, warn};

use crate::bands::Bands;
use crate::marusya::Gate;

const LEDS: usize = 30;
/// Задержка между записью PCM в pacat и звуком из колонки.
const BUFFER_MS: u64 = 220;
const LEVEL_TTL: Duration = Duration::from_millis(600);
const MAX_QUEUE: usize = 80;
const FACE_TICK: Duration = Duration::from_millis(50);
const IDLE_TICK: Duration = Duration::from_millis(100);

/// Физические каналы (0-based; файл `clock-led{index+1}`) для сегментов a..g.
/// Раскладка из `micro_hal` (проверена на плате, панель перевёрнута учтена).
const DIGITS: [[usize; 7]; 4] = [
    [1, 28, 21, 17, 22, 29, 24],
    [26, 25, 19, 18, 23, 27, 20],
    [0, 2, 7, 5, 6, 4, 3],
    [10, 12, 11, 14, 13, 8, 9],
];
const COLON_TOP: usize = 16;
const COLON_BOTTOM: usize = 15;

/// Шрифт цифр: бит 0 = a, … бит 6 = g.
const FONT: [u8; 10] = [
    0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f, 0x6f,
];

const EYE_OPEN: u8 = 0x3f; // "0"
const EYE_SMALL: u8 = 0x5c; // "o"
const EYE_CLOSED: u8 = 0x40; // "-"
const EYE_BIG: u8 = 0x3e; // "U"

/// Рот на двух средних цифрах.
const MOUTH_FLAT: (u8, u8) = (0x40, 0x40); // "- -"
const MOUTH_SMILE: (u8, u8) = (0x18, 0x0c); // нижние уголки
const MOUTH_OPEN: (u8, u8) = (0x1c, 0x1c); // приоткрыт

pub struct Display {
    clock: AtomicBool,
    face: AtomicBool,
    brightness: AtomicU8,
    ok: AtomicBool,
    stop: AtomicBool,
    playing: AtomicBool,
    audio: Mutex<FeedState>,
    marusya: Arc<Gate>,
}

struct FeedState {
    analyzer: Bands,
    queue: VecDeque<(Instant, [f32; 3])>,
    last: Option<(Instant, [f32; 3])>,
}

impl FeedState {
    fn new() -> Self {
        Self {
            analyzer: Bands::new(),
            queue: VecDeque::new(),
            last: None,
        }
    }

    fn feed(&mut self, samples: &[i16], channels: u8, rate: u32, volume: u8) {
        let vol = volume.min(100) as f32 / 100.0;
        let rms = self.analyzer.bands(samples, channels, rate, vol);
        let levels = self.analyzer.levels(rms);
        let at = Instant::now() + Duration::from_millis(BUFFER_MS);
        self.queue.push_back((at, levels));
        while self.queue.len() > MAX_QUEUE {
            self.queue.pop_front();
        }
    }

    fn current(&mut self) -> Option<[f32; 3]> {
        let now = Instant::now();
        while self.queue.front().is_some_and(|(at, _)| *at <= now) {
            self.last = self.queue.pop_front();
        }
        match self.last {
            Some((at, v)) if now.duration_since(at) < LEVEL_TTL => Some(v),
            _ => None,
        }
    }
}

impl Display {
    pub fn new(clock: bool, face: bool, brightness: u8, marusya: Arc<Gate>) -> Arc<Self> {
        let display = Arc::new(Self {
            clock: AtomicBool::new(clock),
            face: AtomicBool::new(face),
            brightness: AtomicU8::new(brightness.min(100)),
            ok: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            audio: Mutex::new(FeedState::new()),
            marusya,
        });
        let worker = display.clone();
        let spawned = thread::Builder::new()
            .name("display".into())
            .spawn(move || run(worker));
        if let Err(e) = spawned {
            warn!("display: не удалось запустить поток: {e}");
        }
        display
    }

    pub fn set(&self, clock: bool, face: bool, brightness: u8) {
        self.clock.store(clock, Ordering::Relaxed);
        self.face.store(face, Ordering::Relaxed);
        self.brightness
            .store(brightness.min(100), Ordering::Relaxed);
    }

    pub fn settings(&self) -> (bool, bool, u8) {
        (
            self.clock.load(Ordering::Relaxed),
            self.face.load(Ordering::Relaxed),
            self.brightness.load(Ordering::Relaxed),
        )
    }

    pub fn available(&self) -> bool {
        self.ok.load(Ordering::Relaxed)
    }

    pub fn set_playing(&self, on: bool) {
        self.playing.store(on, Ordering::Relaxed);
    }

    /// Вызывается из плеера для каждого декодированного PCM-кадра.
    pub fn feed(&self, samples: &[i16], channels: u8, rate: u32, volume: u8) {
        if samples.is_empty()
            || !self.playing.load(Ordering::Relaxed)
            || !self.face.load(Ordering::Relaxed)
        {
            return;
        }
        self.audio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .feed(samples, channels, rate, volume);
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Content {
    Blank,
    Clock,
    Face,
}

fn run(display: Arc<Display>) {
    let mut leds: Option<Leds> = None;
    let mut last_content = Content::Blank;
    let mut force = true;
    let mut was_busy = false;
    let mut face_anim = FaceState::new();
    let mut face_start = Instant::now();

    loop {
        if display.stop.load(Ordering::Relaxed) {
            if let Some(l) = leds.as_mut() {
                if last_content != Content::Blank && !display.marusya.display_busy() {
                    let _ = l.write(&[0u8; LEDS]);
                }
            }
            return;
        }

        if leds.is_none() {
            match Leds::open() {
                Ok(l) => {
                    info!("display: найдено {} каналов", l.fds.len());
                    display.ok.store(true, Ordering::Relaxed);
                    leds = Some(l);
                }
                Err(e) => {
                    display.ok.store(false, Ordering::Relaxed);
                    warn!("display: недоступен: {e}");
                    thread::sleep(Duration::from_secs(10));
                    continue;
                }
            }
        }

        if display.marusya.display_busy() {
            was_busy = true;
            if let Some(l) = leds.as_mut() {
                l.invalidate();
            }
            thread::sleep(IDLE_TICK);
            continue;
        }

        let clock_on = display.clock.load(Ordering::Relaxed);
        let face_on = display.face.load(Ordering::Relaxed);
        let brightness = display.brightness.load(Ordering::Relaxed);
        let playing = display.playing.load(Ordering::Relaxed);
        let face_active = playing && face_on;
        let levels = if face_active {
            display
                .audio
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current()
        } else {
            None
        };

        let (content, frame) = if face_active {
            let t = face_start.elapsed().as_secs_f32();
            let levels = levels.unwrap_or([0.0; 3]);
            (
                Content::Face,
                render_face(&mut face_anim, levels, brightness, t),
            )
        } else if clock_on {
            let (hour, minute) = local_hhmm();
            let colon = subsec_millis() < 500;
            (
                Content::Clock,
                render_clock(hour, minute, colon, brightness),
            )
        } else {
            (Content::Blank, [0u8; LEDS])
        };

        if was_busy {
            was_busy = false;
            force = true;
        }
        if content != last_content {
            last_content = content;
            force = true;
            if content == Content::Face {
                face_anim = FaceState::new();
                face_start = Instant::now();
            }
        }
        if force {
            if let Some(l) = leds.as_mut() {
                l.invalidate();
            }
            force = false;
        }
        if let Some(l) = leds.as_mut() {
            if let Err(e) = l.write(&frame) {
                warn!("display: запись: {e}");
                l.invalidate();
            }
        }

        thread::sleep(if face_active { FACE_TICK } else { IDLE_TICK });
    }
}

fn local_hhmm() -> (u8, u8) {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return (0, 0);
        }
        (tm.tm_hour.clamp(0, 23) as u8, tm.tm_min.clamp(0, 59) as u8)
    }
}

fn subsec_millis() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_millis())
        .unwrap_or(0)
}

fn scale(brightness: u8) -> u8 {
    let b = brightness.min(100) as u32;
    ((b * 255 + 50) / 100).min(255) as u8
}

fn set_digit(frame: &mut [u8; LEDS], pos: usize, mask: u8, level: u8) {
    for (seg, &channel) in DIGITS[pos].iter().enumerate() {
        if mask & (1 << seg) != 0 {
            frame[channel] = level;
        }
    }
}

fn set_colon(frame: &mut [u8; LEDS], top: bool, bottom: bool, level: u8) {
    if top {
        frame[COLON_TOP] = level;
    }
    if bottom {
        frame[COLON_BOTTOM] = level;
    }
}

fn render_clock(hour: u8, minute: u8, colon_on: bool, brightness: u8) -> [u8; LEDS] {
    let level = scale(brightness);
    let mut frame = [0u8; LEDS];
    if level == 0 {
        return frame;
    }
    let digits = [
        (hour / 10) % 10,
        hour % 10,
        (minute / 10) % 10,
        minute % 10,
    ];
    for (pos, &d) in digits.iter().enumerate() {
        set_digit(&mut frame, pos, FONT[(d as usize).min(9)], level);
    }
    set_colon(&mut frame, colon_on, colon_on, level);
    frame
}

struct FaceState {
    smooth: [f32; 3],
    /// Насколько открыт рот, 0..1.
    mouth: f32,
    next_blink: f32,
    blink_until: f32,
    bass_until: f32,
    wink_until: f32,
    wink_right: bool,
    next_look: f32,
    look_until: f32,
    look_small: bool,
    initialized: bool,
}

impl FaceState {
    fn new() -> Self {
        Self {
            smooth: [0.0; 3],
            mouth: 0.0,
            next_blink: 3.5,
            blink_until: 0.0,
            bass_until: 0.0,
            wink_until: 0.0,
            wink_right: false,
            next_look: 4.0,
            look_until: 0.0,
            look_small: false,
            initialized: false,
        }
    }
}

fn render_face(
    state: &mut FaceState,
    levels: [f32; 3],
    brightness: u8,
    t: f32,
) -> [u8; LEDS] {
    let mut frame = [0u8; LEDS];
    if !state.initialized {
        state.initialized = true;
        state.next_blink = 3.5;
    }
    for i in 0..3 {
        state.smooth[i] = if levels[i] > state.smooth[i] {
            state.smooth[i] * 0.35 + levels[i] * 0.65
        } else {
            state.smooth[i] * 0.85 + levels[i] * 0.15
        };
    }

    if t >= state.next_blink {
        state.blink_until = t + 0.12;
        state.next_blink = t + 2.5 + ((t as u32 * 11) % 25) as f32 / 10.0;
    }

    // Рот: середина/верх открывают его, бас тоже приоткрывает.
    let mouth_target = (0.60 * state.smooth[1] + 0.40 * state.smooth[2])
        .powf(0.8)
        .max(state.smooth[0] * 0.75)
        .clamp(0.0, 1.0);
    state.mouth = if mouth_target > state.mouth {
        state.mouth * 0.40 + mouth_target * 0.60
    } else {
        state.mouth * 0.85 + mouth_target * 0.15
    };

    if t >= state.next_look {
        state.look_until = t + 1.2;
        state.look_small = !state.look_small;
        state.next_look = t + 4.0 + ((t as u32 * 5) % 3) as f32;
    }
    if state.smooth[0] > 0.55 && t >= state.bass_until {
        state.bass_until = t + 0.18;
    }
    let high = state.smooth[1].max(state.smooth[2]);
    if high > 0.55 && t >= state.wink_until && t >= state.bass_until {
        state.wink_until = t + 0.14;
        state.wink_right = !state.wink_right;
    }

    let energy =
        (0.55 * state.smooth[0] + 0.30 * state.smooth[1] + 0.15 * state.smooth[2])
            .clamp(0.0, 1.0);
    let base_eye = if (state.look_small && t < state.look_until) || energy < 0.12 {
        EYE_SMALL
    } else {
        EYE_OPEN
    };

    let (left, right) = if t < state.bass_until {
        (EYE_BIG, EYE_BIG)
    } else if t < state.blink_until {
        (EYE_CLOSED, EYE_CLOSED)
    } else if t < state.wink_until {
        if state.wink_right {
            (base_eye, EYE_CLOSED)
        } else {
            (EYE_CLOSED, base_eye)
        }
    } else {
        (base_eye, base_eye)
    };

    let mouth = if t < state.bass_until || state.mouth > 0.55 {
        MOUTH_OPEN
    } else if state.mouth > 0.22 || energy > 0.25 {
        MOUTH_SMILE
    } else {
        MOUTH_FLAT
    };

    let lift = 0.55 + 0.45 * energy;
    let level = (scale(brightness) as f32 * lift).round().clamp(0.0, 255.0) as u8;
    if level == 0 {
        return frame;
    }
    set_digit(&mut frame, 0, left, level);
    set_digit(&mut frame, 3, right, level);
    set_digit(&mut frame, 1, mouth.0, level);
    set_digit(&mut frame, 2, mouth.1, level);
    // Нижняя точка двоеточия — нос, верхняя выключена.
    set_colon(&mut frame, false, true, level);
    frame
}

struct Leds {
    fds: Vec<File>,
    last: [i16; LEDS],
}

impl Leds {
    fn open() -> Result<Self, String> {
        let mut fds = Vec::with_capacity(LEDS);
        for n in 1..=LEDS {
            let path = format!("/sys/class/leds/clock-led{n}/brightness");
            let f = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|e| format!("{path}: {e}"))?;
            fds.push(f);
        }
        Ok(Self {
            fds,
            last: [-1; LEDS],
        })
    }

    fn invalidate(&mut self) {
        self.last = [-1; LEDS];
    }

    fn write(&mut self, frame: &[u8; LEDS]) -> std::io::Result<()> {
        for (i, &value) in frame.iter().enumerate() {
            if self.last[i] == value as i16 {
                continue;
            }
            let f = &mut self.fds[i];
            let _ = f.seek(SeekFrom::Start(0));
            f.write_all(value.to_string().as_bytes())?;
            self.last[i] = value as i16;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digit_mask(frame: &[u8; LEDS], pos: usize) -> u8 {
        let mut mask = 0u8;
        for (seg, &ch) in DIGITS[pos].iter().enumerate() {
            if frame[ch] > 0 {
                mask |= 1 << seg;
            }
        }
        mask
    }

    #[test]
    fn channel_map_matches_micro_hal() {
        let mut frame = [0u8; LEDS];
        set_digit(&mut frame, 0, 0x01, 100); // digit0 a
        assert_eq!(frame[1], 100);
        set_digit(&mut frame, 0, 0x02, 100); // digit0 b
        assert_eq!(frame[28], 100);
        set_digit(&mut frame, 3, 0x40, 100); // digit3 g
        assert_eq!(frame[9], 100);
        set_colon(&mut frame, true, false, 50);
        assert_eq!(frame[16], 50);
        set_colon(&mut frame, false, true, 60);
        assert_eq!(frame[15], 60);
    }

    #[test]
    fn clock_renders_digits_and_blinking_colon() {
        let on = render_clock(12, 34, true, 100);
        assert_eq!(digit_mask(&on, 0), FONT[1]);
        assert_eq!(digit_mask(&on, 1), FONT[2]);
        assert_eq!(digit_mask(&on, 2), FONT[3]);
        assert_eq!(digit_mask(&on, 3), FONT[4]);
        assert_eq!(on[COLON_TOP], 255);
        assert_eq!(on[COLON_BOTTOM], 255);
        let off = render_clock(12, 34, false, 100);
        assert_eq!(off[COLON_TOP], 0);
        assert_eq!(off[COLON_BOTTOM], 0);
        assert_eq!(digit_mask(&off, 0), FONT[1]);
        assert_eq!(render_clock(1, 2, true, 0), [0u8; LEDS]);
        assert_eq!(scale(50), 128);
    }

    fn mouth(frame: &[u8; LEDS]) -> (u8, u8) {
        (digit_mask(frame, 1), digit_mask(frame, 2))
    }

    #[test]
    fn face_quiet_is_small_with_flat_mouth() {
        let mut st = FaceState::new();
        let frame = render_face(&mut st, [0.0; 3], 100, 0.1);
        assert_eq!(digit_mask(&frame, 0), EYE_SMALL);
        assert_eq!(digit_mask(&frame, 3), EYE_SMALL);
        assert_eq!(mouth(&frame), MOUTH_FLAT);
        assert_eq!(frame[COLON_BOTTOM], 140); // 255 * 0.55
        assert_eq!(frame[COLON_TOP], 0);
    }

    #[test]
    fn face_smiles_and_opens_mouth() {
        let mut st = FaceState::new();
        let smile = render_face(&mut st, [0.0, 1.0, 0.0], 100, 0.1);
        assert_eq!(mouth(&smile), MOUTH_SMILE);

        let mut st = FaceState::new();
        let open = render_face(&mut st, [1.0, 0.0, 0.0], 100, 0.05);
        assert_eq!(mouth(&open), MOUTH_OPEN);
        assert_eq!(digit_mask(&open, 0), EYE_BIG);
        assert_eq!(digit_mask(&open, 3), EYE_BIG);
    }

    #[test]
    fn face_reacts_to_bass_and_blinks() {
        let mut st = FaceState::new();
        let bass = render_face(&mut st, [1.0, 0.0, 0.0], 100, 0.05);
        assert_eq!(mouth(&bass), MOUTH_OPEN);
        assert!(bass.iter().copied().max().unwrap() > 180);

        let mut st = FaceState::new();
        let closed = render_face(&mut st, [0.0; 3], 100, 3.6);
        assert_eq!(digit_mask(&closed, 0), EYE_CLOSED);
        assert_eq!(digit_mask(&closed, 3), EYE_CLOSED);
        assert_eq!(mouth(&closed), MOUTH_FLAT);
    }

    #[test]
    fn face_winks_on_treble() {
        let mut st = FaceState::new();
        let frame = render_face(&mut st, [0.0, 0.0, 1.0], 100, 0.05);
        let left = digit_mask(&frame, 0);
        let right = digit_mask(&frame, 3);
        assert!(
            (left == EYE_CLOSED && (right == EYE_OPEN || right == EYE_SMALL))
                || (right == EYE_CLOSED && (left == EYE_OPEN || left == EYE_SMALL)),
            "left={left:#x} right={right:#x}"
        );
    }
}
