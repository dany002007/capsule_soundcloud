//! Трёхполосный анализатор PCM: бас / середина / верх.
//!
//! Общий для светомузыки кольца (`light.rs`) и мордашки дисплея (`display.rs`),
//! чтобы не считать одни и те же фильтры дважды.

/// Одно-полюсные ФНЧ/ФВЧ + автогейн по трём полосам.
pub struct Bands {
    low: f32,
    high: f32,
    peak: [f32; 3],
}

impl Bands {
    pub fn new() -> Self {
        Self {
            low: 0.0,
            high: 0.0,
            peak: [0.05; 3],
        }
    }

    /// Сырые RMS трёх полос одного блока: 0..1 от полной шкалы.
    pub fn bands(&mut self, samples: &[i16], channels: u8, rate: u32, volume: f32) -> [f32; 3] {
        let ch = channels.max(1) as usize;
        let a = |hz: f32| 1.0 - (-2.0 * std::f32::consts::PI * hz / rate.max(1) as f32).exp();
        let a_low = a(180.0);
        let a_high = a(2500.0);
        let mut sum = [0f32; 3];
        let mut n = 0usize;
        for frame in samples.chunks_exact(ch) {
            let x = frame.iter().map(|&s| s as f32).sum::<f32>() / (ch as f32 * 32768.0) * volume;
            self.low += a_low * (x - self.low);
            self.high += a_high * (x - self.high);
            let mid = self.high - self.low;
            sum[0] += self.low * self.low;
            sum[1] += mid * mid;
            sum[2] += (x - self.high) * (x - self.high);
            n += 1;
        }
        if n == 0 {
            return [0.0; 3];
        }
        sum.map(|s| (s / n as f32).sqrt())
    }

    /// Нормализация по плавающему пику: 0..1 для каждой полосы.
    pub fn levels(&mut self, rms: [f32; 3]) -> [f32; 3] {
        let mut out = [0f32; 3];
        for i in 0..3 {
            self.peak[i] = (self.peak[i] * 0.995).max(rms[i]).max(0.004);
            out[i] = (rms[i] / self.peak[i]).clamp(0.0, 1.0);
        }
        out
    }
}

impl Default for Bands {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f32, rate: u32, ms: u32) -> Vec<i16> {
        let n = (rate * ms / 1000) as usize;
        (0..n)
            .flat_map(|i| {
                let v = ((i as f32 * hz * 2.0 * std::f32::consts::PI / rate as f32).sin() * 12000.0)
                    as i16;
                [v, v]
            })
            .collect()
    }

    #[test]
    fn bass_and_treble_land_in_their_bands() {
        let mut b = Bands::new();
        let bass = b.bands(&tone(60.0, 44100, 200), 2, 44100, 1.0);
        assert!(bass[0] > 3.0 * bass[2], "{bass:?}");
        let mut b = Bands::new();
        let high = b.bands(&tone(8000.0, 44100, 200), 2, 44100, 1.0);
        assert!(high[2] > 3.0 * high[0], "{high:?}");
    }
}
