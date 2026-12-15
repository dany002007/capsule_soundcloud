//! Светомузыка на кольце Capsule Mini (12×WS2812B).
//!
//! Кольцо живёт в sysfs: `/sys/class/leds/top-led1..36/brightness` (0..255).
//! Анализ звука — из уже декодированного PCM плеера, три полосы одним полюсом.
//! Пока Маруся слушает/говорит, кадры не пишем: кольцом владеет voice-agent.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{info, warn};

use crate::bands::Bands;
use crate::marusya::Gate;

pub const MODES: [&str; 6] = ["off", "eq", "pulse", "wave", "rainbow", "spectrum"];

const PIXELS: usize = 12;
const CHANNELS: usize = PIXELS * 3;
const FPSTICK: Duration = Duration::from_millis(33);
/// Задержка между записью PCM в pacat и звуком из колонки.
const BUFFER_MS: u64 = 220;
const LEVEL_TTL: Duration = Duration::from_millis(600);
const MAX_QUEUE: usize = 80;

/// Порядок каналов WS2812B из micro_hal (capsula/hardware.py).
/// Индекс — логический канал кадра, значение — номер канала в цепочке.
const RING_MAP: [usize; CHANNELS] = [
    1, 0, 2, 34, 33, 35, 31, 30, 32, 28, 27, 29, 25, 24, 26, 22, 21, 23, 19, 18, 20, 16, 15, 17,
    13, 12, 14, 10, 9, 11, 7, 6, 8, 4, 3, 5,
];

type Rgb = (u8, u8, u8);

const QUIET: Rgb = (255, 40, 0);
const LOUD: Rgb = (255, 190, 70);
const BASS: Rgb = (255, 25, 5);
const MID: Rgb = (255, 100, 15);
const TREBLE: Rgb = (255, 200, 80);

/// Полос «спектра» для 12 пикселей кольца.
const BANDS: usize = 12;
const BAND_HZ: [f32; BANDS] = [
    50.0, 80.0, 127.0, 202.0, 322.0, 512.0, 816.0, 1300.0, 2070.0, 3300.0, 5250.0, 8360.0,
];

pub struct Light {
    mode: AtomicU8,
    brightness: AtomicU8,
    ok: AtomicBool,
    stop: AtomicBool,
    /// Играет музыка: рисуем светомузыку. Иначе — штатная подсветка.
    active: AtomicBool,
    /// Цвет штатной подсветки (из настроек колонки); None — гасить.
    idle: Option<Rgb>,
    levels: Mutex<Levels>,
    marusya: Arc<Gate>,
}

#[derive(Clone, Copy)]
struct Sample {
    levels: [f32; 3],
    bands: [f32; BANDS],
}

struct Levels {
    filters: Bands,
    band_peak: [f32; BANDS],
    queue: VecDeque<(Instant, Sample)>,
    last: Option<(Instant, Sample)>,
}

impl Levels {
    fn new() -> Self {
        Levels {
            filters: Bands::new(),
            band_peak: [0.01; BANDS],
            queue: VecDeque::new(),
            last: None,
        }
    }

    fn feed(&mut self, samples: &[i16], channels: u8, rate: u32, volume: u8) {
        let vol = volume.min(100) as f32 / 100.0;
        let rms = self.filters.bands(samples, channels, rate, vol);
        let levels = self.filters.levels(rms);
        let bands = self.spectrum(samples, channels, rate, vol);
        let at = Instant::now() + Duration::from_millis(BUFFER_MS);
        self.queue.push_back((at, Sample { levels, bands }));
        while self.queue.len() > MAX_QUEUE {
            self.queue.pop_front();
        }
    }

    /// 12 полос: магнитуда на лог-шкале + автогейн по каждой полосе,
    /// чтобы тихие верха тоже зажигались.
    fn spectrum(&mut self, samples: &[i16], channels: u8, rate: u32, vol: f32) -> [f32; BANDS] {
        let mut out = [0f32; BANDS];
        if samples.is_empty() || rate == 0 {
            return out;
        }
        let ch = channels.max(1) as usize;
        let n = samples.len() / ch;
        if n == 0 {
            return out;
        }
        let norm = vol / (n as f32 * 32768.0);
        for (i, &hz) in BAND_HZ.iter().enumerate() {
            if hz >= rate as f32 * 0.45 {
                continue;
            }
            let k = 2.0 * std::f32::consts::PI * hz / rate as f32;
            let coeff = 2.0 * k.cos();
            let (mut s1, mut s2) = (0f32, 0f32);
            for frame in samples.chunks_exact(ch) {
                let x = frame.iter().map(|&s| s as f32).sum::<f32>() * norm;
                let s0 = x + coeff * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            let mag = (s1 * s1 + s2 * s2 - coeff * s1 * s2).max(0.0).sqrt();
            self.band_peak[i] = (self.band_peak[i] * 0.995).max(mag).max(0.004);
            out[i] = (mag / self.band_peak[i]).clamp(0.0, 1.0).powf(0.75);
        }
        out
    }

    fn current(&mut self) -> Option<Sample> {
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

impl Light {
    pub fn new(mode: &str, brightness: u8, marusya: Arc<Gate>) -> Arc<Self> {
        let idx = MODES.iter().position(|m| *m == mode).unwrap_or(0) as u8;
        let light = Arc::new(Self {
            mode: AtomicU8::new(idx),
            brightness: AtomicU8::new(brightness.min(100)),
            ok: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            active: AtomicBool::new(false),
            idle: idle_color(),
            levels: Mutex::new(Levels::new()),
            marusya,
        });
        let worker = light.clone();
        let spawned = thread::Builder::new()
            .name("ring-light".into())
            .spawn(move || run(worker));
        if let Err(e) = spawned {
            warn!("light: не удалось запустить поток: {e}");
        }
        light
    }

    pub fn set(&self, mode: &str, brightness: u8) -> Result<(), String> {
        let idx = MODES
            .iter()
            .position(|m| *m == mode)
            .ok_or_else(|| format!("неизвестный режим '{mode}'"))?;
        self.mode.store(idx as u8, Ordering::Relaxed);
        self.brightness
            .store(brightness.min(100), Ordering::Relaxed);
        Ok(())
    }

    pub fn settings(&self) -> (String, u8) {
        let idx = self.mode.load(Ordering::Relaxed) as usize;
        let mode = MODES.get(idx).copied().unwrap_or("off").to_string();
        (mode, self.brightness.load(Ordering::Relaxed))
    }

    pub fn available(&self) -> bool {
        self.ok.load(Ordering::Relaxed)
    }

    pub fn marusya_busy(&self) -> bool {
        self.marusya.busy()
    }

    pub fn marusya_state(&self) -> &'static str {
        self.marusya.state_name()
    }

    /// Играет ли музыка: true — светомузыка, false — штатная подсветка.
    pub fn set_active(&self, on: bool) {
        self.active.store(on, Ordering::Relaxed);
    }

    /// Вызывается из плеера для каждого декодированного AAC-кадра.
    pub fn feed(&self, samples: &[i16], channels: u8, rate: u32, volume: u8) {
        if !self.active.load(Ordering::Relaxed) || samples.is_empty() {
            return;
        }
        if self.mode.load(Ordering::Relaxed) == 0 || self.marusya.busy() {
            return;
        }
        self.levels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .feed(samples, channels, rate, volume);
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn run(light: Arc<Light>) {
    let mut ring: Option<Ring> = None;
    let mut smooth = [0f32; 3];
    let start = Instant::now();
    let mut next = Instant::now();
    let mut was_busy = false;
    let mut dirty = false;

    loop {
        if light.stop.load(Ordering::Relaxed) {
            if let Some(r) = ring.as_mut() {
                if dirty && !light.marusya.busy() {
                    let _ = r.write(&[(0, 0, 0); PIXELS]);
                }
            }
            return;
        }

        if ring.is_none() {
            match Ring::open() {
                Ok(r) => {
                    info!("light: кольцо найдено, {} каналов", r.fds.len());
                    light.ok.store(true, Ordering::Relaxed);
                    ring = Some(r);
                }
                Err(e) => {
                    light.ok.store(false, Ordering::Relaxed);
                    warn!("light: кольцо недоступно: {e}");
                    thread::sleep(Duration::from_secs(10));
                    next = Instant::now();
                    continue;
                }
            }
        }

        let busy = light.marusya.busy();
        let active = light.active.load(Ordering::Relaxed);
        let mode = light.mode.load(Ordering::Relaxed);
        let brightness = light.brightness.load(Ordering::Relaxed);
        let sample = if !active || mode == 0 {
            None
        } else {
            light
                .levels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .current()
        };

        if busy {
            was_busy = true;
            if let Some(r) = ring.as_mut() {
                r.invalidate();
            }
        } else if let Some(r) = ring.as_mut() {
            if was_busy {
                was_busy = false;
                r.invalidate();
            }
            if !active {
                // Музыка не играет — возвращаем штатную подсветку колонки.
                let frame = idle_frame(light.idle, start.elapsed().as_secs_f32());
                if let Err(e) = r.write(&frame) {
                    warn!("light: запись штатной подсветки: {e}");
                    r.invalidate();
                }
                dirty = true;
            } else if mode == 0 || sample.is_none() {
                // Гасим только то, что сами зажгли; чужую анимацию не трогаем.
                if dirty {
                    let _ = r.write(&[(0, 0, 0); PIXELS]);
                    dirty = false;
                }
            } else {
                let idx = (mode as usize).min(MODES.len() - 1);
                let frame = render(
                    MODES[idx],
                    sample.as_ref(),
                    &mut smooth,
                    brightness,
                    start.elapsed().as_secs_f32(),
                );
                if let Err(e) = r.write(&frame) {
                    warn!("light: запись в кольцо: {e}");
                    r.invalidate();
                }
                dirty = true;
            }
        }

        next += FPSTICK;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

fn render(
    mode: &str,
    sample: Option<&Sample>,
    smooth: &mut [f32; 3],
    brightness: u8,
    t: f32,
) -> [Rgb; PIXELS] {
    let Some(sample) = sample else {
        return [(0, 0, 0); PIXELS];
    };
    let levels = sample.levels;
    for i in 0..3 {
        smooth[i] = if levels[i] > smooth[i] {
            smooth[i] * 0.35 + levels[i] * 0.65
        } else {
            smooth[i] * 0.85 + levels[i] * 0.15
        };
    }
    let bright = brightness.min(100) as f32 / 100.0;
    let loud = (0.6 * smooth[0] + 0.3 * smooth[1] + 0.1 * smooth[2]).clamp(0.0, 1.0);

    match mode {
        "eq" => {
            let mut out = [(0, 0, 0); PIXELS];
            let colors = [BASS, MID, TREBLE];
            for (i, px) in out.iter_mut().enumerate() {
                let band = (i / 4).min(2);
                let level = smooth[band].powf(0.9);
                *px = scale(colors[band], bright * (0.10 + 0.90 * level));
            }
            out
        }
        "pulse" => {
            let level = loud.powf(1.1);
            let color = scale(mix(QUIET, LOUD, level), bright * (0.08 + 0.92 * level));
            [color; PIXELS]
        }
        "wave" => {
            let lift = 0.55 + 0.45 * loud;
            let mut out = [(0, 0, 0); PIXELS];
            for (i, px) in out.iter_mut().enumerate() {
                let phase = (i as f32 / PIXELS as f32 - t * 0.35) * std::f32::consts::TAU;
                let m = 0.5 + 0.5 * phase.sin();
                *px = scale(mix(QUIET, LOUD, m), bright * lift * (0.35 + 0.65 * m));
            }
            out
        }
        "rainbow" => {
            let lift = bright * (0.20 + 0.80 * loud);
            let mut out = [(0, 0, 0); PIXELS];
            for (i, px) in out.iter_mut().enumerate() {
                *px = scale(hue(i as f32 / PIXELS as f32 + t * 0.12), lift);
            }
            out
        }
        "spectrum" => {
            // 12 настоящих полос: пиксель i реагирует только на свою полосу.
            let mut out = [(0, 0, 0); PIXELS];
            for (i, px) in out.iter_mut().enumerate() {
                let level = sample.bands[i.min(BANDS - 1)];
                let lift = bright * (0.08 + 0.92 * level);
                *px = scale(hue(0.02 + 0.78 * i as f32 / (PIXELS - 1) as f32), lift);
            }
            out
        }
        _ => [(0, 0, 0); PIXELS],
    }
}

fn scale(c: Rgb, level: f32) -> Rgb {
    let l = level.clamp(0.0, 1.0);
    let f = |v: u8| (v as f32 * l).round() as u8;
    (f(c.0), f(c.1), f(c.2))
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (f(a.0, b.0), f(a.1, b.1), f(a.2, b.2))
}

fn hue(h: f32) -> Rgb {
    let h = h.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    (
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
    )
}

fn gamma(v: u8) -> u8 {
    ((v as f32 / 255.0).powf(1.8) * 255.0).round() as u8
}

/// Штатная подсветка в простое: ночник колонки.
const IDLE_LEVEL: f32 = 0.45;

fn idle_frame(color: Option<Rgb>, _t: f32) -> [Rgb; PIXELS] {
    // Статичная, как штатный ночник: пишем один раз и не трогаем шину.
    match color {
        Some(c) => [scale(c, IDLE_LEVEL); PIXELS],
        None => [(0, 0, 0); PIXELS],
    }
}

/// Цвет ночника из настроек voice-agent. Нет файла — оранжевый.
fn idle_color() -> Option<Rgb> {
    let fallback = Some((255, 110, 20));
    let Ok(text) = std::fs::read_to_string("/data/voice-agent/device_settings.json") else {
        return fallback;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return fallback;
    };
    let night = &v["night_light_mode"];
    if night["enabled"].as_bool() == Some(false) {
        return None;
    }
    let name = night["color"]
        .as_str()
        .unwrap_or("orange")
        .to_ascii_lowercase();
    Some(match name.as_str() {
        "red" => (255, 30, 15),
        "yellow" => (255, 190, 30),
        "green" => (40, 220, 80),
        "blue" => (40, 110, 255),
        "violet" | "purple" => (150, 60, 255),
        "white" => (255, 240, 220),
        "cyan" | "turquoise" => (40, 220, 220),
        "pink" => (255, 70, 160),
        _ => (255, 110, 20),
    })
}

/// Логические пиксели → 36 байт цепочки с гаммой.
fn frame_channels(pixels: &[Rgb; PIXELS]) -> [u8; CHANNELS] {
    let mut raw = [0u8; CHANNELS];
    for (i, &(r, g, b)) in pixels.iter().enumerate() {
        let base = 3 * i;
        raw[RING_MAP[base]] = gamma(r);
        raw[RING_MAP[base + 1]] = gamma(g);
        raw[RING_MAP[base + 2]] = gamma(b);
    }
    raw
}

struct Ring {
    fds: Vec<File>,
    last: [i16; CHANNELS],
}

impl Ring {
    fn open() -> Result<Self, String> {
        let mut fds = Vec::with_capacity(CHANNELS);
        for n in 1..=CHANNELS {
            let path = format!("/sys/class/leds/top-led{n}/brightness");
            let f = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|e| format!("{path}: {e}"))?;
            fds.push(f);
        }
        Ok(Ring {
            fds,
            last: [-1; CHANNELS],
        })
    }

    fn invalidate(&mut self) {
        self.last = [-1; CHANNELS];
    }

    fn write(&mut self, pixels: &[Rgb; PIXELS]) -> std::io::Result<()> {
        let raw = frame_channels(pixels);
        for (i, &value) in raw.iter().enumerate() {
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

    fn sample(levels: [f32; 3], bands: [f32; BANDS]) -> Sample {
        Sample { levels, bands }
    }

    #[test]
    fn off_and_silence_are_black() {
        let mut smooth = [0f32; 3];
        let loud = sample([1.0; 3], [1.0; BANDS]);
        assert_eq!(
            render("off", Some(&loud), &mut smooth, 100, 0.0),
            [(0, 0, 0); PIXELS]
        );
        assert_eq!(
            render("eq", None, &mut smooth, 100, 0.0),
            [(0, 0, 0); PIXELS]
        );
    }

    #[test]
    fn eq_lights_zones_by_band() {
        let mut smooth = [0f32; 3];
        let bass = sample([1.0, 0.0, 0.0], [0.0; BANDS]);
        let frame = render("eq", Some(&bass), &mut smooth, 100, 0.0);
        assert!(frame[0].0 > 0);
        assert!(frame[0].0 > frame[8].0);
    }

    #[test]
    fn spectrum_reacts_per_band() {
        let mut smooth = [0f32; 3];
        let mut bands = [0.0; BANDS];
        bands[3] = 1.0;
        bands[9] = 1.0;
        let frame = render("spectrum", Some(&sample([0.0; 3], bands)), &mut smooth, 100, 0.0);
        let lum = |c: Rgb| c.0 as u32 + c.1 as u32 + c.2 as u32;
        assert!(lum(frame[3]) > 0);
        assert!(lum(frame[9]) > 0);
        assert!(lum(frame[3]) > lum(frame[6]));
    }

    #[test]
    fn idle_light_is_dim_and_colored() {
        let frame = idle_frame(Some((255, 110, 20)), 0.0);
        assert!(frame[0].0 > 0);
        assert_eq!(frame[0], frame[11]);
        assert_eq!(idle_frame(None, 0.0), [(0, 0, 0); PIXELS]);
    }

    #[test]
    fn channel_map_places_red_of_pixel_zero_on_channel_one() {
        let raw = frame_channels(&[(255, 0, 0); PIXELS]);
        assert_eq!(raw[RING_MAP[0]], gamma(255));
        assert_eq!(raw[RING_MAP[1]], 0);
        assert_eq!(raw[RING_MAP[2]], 0);
    }
}
