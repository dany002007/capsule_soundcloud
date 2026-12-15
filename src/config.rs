use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PATH: &str = "/data/opt/scplayer/config.json";
pub const DEFAULT_PORT: u16 = 8090;

fn default_mode() -> String {
    "guest".to_string()
}

fn default_volume() -> u8 {
    100
}

fn default_sink_volume() -> u8 {
    1
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// Всё, что переживает перезапуск сервиса. Пишется редко (ubifs).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Громкость нашего потока, 0..100.
    #[serde(default = "default_volume")]
    pub volume: u8,
    /// Громкость колонки, 0..10.
    #[serde(default = "default_sink_volume")]
    pub sink_volume: u8,
    #[serde(default)]
    pub tls_insecure: bool,
    #[serde(default = "default_user_permalink")]
    pub user_permalink: String,
    #[serde(default = "default_light_mode")]
    pub light_mode: String,
    #[serde(default = "default_light_brightness")]
    pub light_brightness: u8,
    /// Наши часы на сегментном дисплее, когда музыка не играет.
    #[serde(default = "default_true")]
    pub display_clock: bool,
    /// Мордашка на дисплее во время воспроизведения.
    #[serde(default = "default_true")]
    pub display_face: bool,
    /// Яркость сегментного дисплея, 0..100.
    #[serde(default = "default_display_brightness")]
    pub display_brightness: u8,
    #[serde(default = "default_duck_level")]
    pub duck_level: u8,
    #[serde(default = "default_true")]
    pub voice_direct: bool,
    /// Глушить TTS voice-agent, если это уведомление о подписке.
    #[serde(default = "default_true")]
    pub mute_marusya: bool,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_true() -> bool {
    true
}

fn default_duck_level() -> u8 {
    15
}

fn default_light_mode() -> String {
    "off".to_string()
}

fn default_light_brightness() -> u8 {
    60
}

fn default_display_brightness() -> u8 {
    60
}

fn default_user_permalink() -> String {
    String::new()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: default_mode(),
            client_id: String::new(),
            client_secret: String::new(),
            access_token: String::new(),
            refresh_token: String::new(),
            volume: default_volume(),
            sink_volume: default_sink_volume(),
            tls_insecure: false,
            user_permalink: default_user_permalink(),
            light_mode: default_light_mode(),
            light_brightness: default_light_brightness(),
            display_clock: true,
            display_face: true,
            display_brightness: default_display_brightness(),
            duck_level: default_duck_level(),
            voice_direct: false,
            mute_marusya: true,
            port: default_port(),
        }
    }
}

impl Config {
    /// Читает конфиг; если файла нет — создаёт каталог и пишет дефолты (0600).
    pub fn load_or_create(path: &str) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("невалидный config.json: {path}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Config::default();
                cfg.save(path)?;
                Ok(cfg)
            }
            Err(e) => Err(e).with_context(|| format!("не читается конфиг: {path}")),
        }
    }

    /// Атомарная запись: tmp-файл с правами 0600 + rename.
    pub fn save(&self, path: &str) -> Result<()> {
        let path_ref = Path::new(path);
        if let Some(dir) = path_ref.parent() {
            fs::create_dir_all(dir)
                .with_context(|| format!("не создать каталог конфига: {}", dir.display()))?;
        }
        let json = serde_json::to_vec_pretty(self).context("сериализация конфига")?;
        let tmp = format!("{path}.tmp");
        {
            let mut f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .mode(0o600)
                .open(&tmp)
                .with_context(|| format!("не открыть {tmp} на запись"))?;
            f.write_all(&json).context("запись конфига")?;
            f.sync_all().context("fsync конфига")?;
        }
        fs::rename(&tmp, path).with_context(|| format!("rename {tmp} -> {path}"))?;
        Ok(())
    }
}
