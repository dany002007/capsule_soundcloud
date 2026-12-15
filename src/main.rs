mod audio;
mod bands;
mod config;
mod display;
mod light;
mod marusya;
mod player;
mod sc;
mod stream;
mod tts;
mod voice;
mod web;

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::{Config, DEFAULT_PATH};
use crate::player::Player;
use crate::sc::ScClient;
use crate::web::AppState;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let config_path = std::env::var("CAPSULE_CONFIG").unwrap_or_else(|_| DEFAULT_PATH.to_string());
    let cfg = Config::load_or_create(&config_path)?;
    info!(
        "capsule_soundcloud {} стартует, конфиг {config_path}, режим {}",
        env!("CARGO_PKG_VERSION"),
        cfg.mode
    );

    let port = cfg.port;
    if cfg.client_id.trim().is_empty() {
        warn!("client_id SoundCloud пуст — API/поиск работать не будут");
    }
    let (token_tx, mut token_rx) = tokio::sync::mpsc::unbounded_channel::<crate::sc::Tokens>();
    let sc = Arc::new(ScClient::new(&cfg, Some(token_tx.clone()))?);
    let sc_lock = Arc::new(RwLock::new(sc));
    let marusya = marusya::Gate::new();
    let light = light::Light::new(&cfg.light_mode, cfg.light_brightness, marusya.clone());
    let display = display::Display::new(
        cfg.display_clock,
        cfg.display_face,
        cfg.display_brightness,
        marusya.clone(),
    );
    let player = Player::new(
        sc_lock.clone(),
        cfg.volume,
        light.clone(),
        display.clone(),
        marusya.clone(),
    );
    player.set_duck_level(cfg.duck_level);
    let sink_volume = cfg.sink_volume;
    let state = Arc::new(AppState {
        config: RwLock::new(cfg),
        config_path,
        last_save: std::sync::Mutex::new(Instant::now()),
        sc: sc_lock,
        token_tx,
        player,
        light,
        display,
    });

    // Новые OAuth-токены из ScClient сразу сохраняем в конфиг: refresh-токен
    // одноразовый, потерять его нельзя.
    let token_state = state.clone();
    tokio::spawn(async move {
        while let Some(t) = token_rx.recv().await {
            {
                let mut cfg = token_state.config.write().await;
                cfg.access_token = t.access;
                cfg.refresh_token = t.refresh;
            }
            let cfg = token_state.config.read().await.clone();
            let path = token_state.config_path.clone();
            match tokio::task::spawn_blocking(move || cfg.save(&path)).await {
                Ok(Ok(())) => info!("токены SoundCloud сохранены"),
                Ok(Err(e)) => warn!("не сохранить новые токены: {e}"),
                Err(e) => warn!("не сохранить новые токены: {e}"),
            }
        }
    });

    tokio::task::spawn_blocking(move || {
        audio::ensure_master();
        if let Err(e) = audio::set_sink_volume(sink_volume) {
            warn!("не выставить громкость колонки {sink_volume}: {e}");
        }
    });

    voice::start(state.clone(), marusya.clone());
    tts::start();

    let app = web::router(state.clone());
    let listener = TcpListener::bind(("0.0.0.0", port)).await?;
    info!("HTTP слушает 0.0.0.0:{port}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Финальный сброс конфига (громкости переживают рестарт).
    state.light.shutdown();
    state.display.shutdown();
    tts::stop();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let cfg = state.config.read().await.clone();
    if let Err(e) = cfg.save(&state.config_path) {
        warn!("конфиг не сохранён на выходе: {e}");
    }
    info!("остановлен");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut s) = signal(SignalKind::terminate()) {
            s.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
