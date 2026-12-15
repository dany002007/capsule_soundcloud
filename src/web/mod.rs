use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::audio;
use crate::config::Config;
use crate::display::Display;
use crate::light::Light;
use crate::player::Player;
use crate::sc::models::{Track, User};
use crate::sc::{Mode, Resolved, ScClient, ScError};

pub struct AppState {
    pub config: RwLock<Config>,
    pub config_path: String,
    pub last_save: std::sync::Mutex<Instant>,
    pub sc: Arc<RwLock<Arc<ScClient>>>,
    pub token_tx: crate::sc::TokenSink,
    pub player: Player,
    pub light: Arc<Light>,
    pub display: Arc<Display>,
}

pub type SharedState = Arc<AppState>;

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(ui_index))
        .route("/api/state", get(api_state))
        .route("/api/system", get(api_system))
        .route("/api/health", get(api_health))
        .route("/api/search", get(api_search).post(api_search_post))
        .route("/api/likes", get(api_likes))
        .route("/api/playlists", get(api_playlists))
        .route("/api/playlist/{id}", get(api_playlist))
        .route("/api/play", post(api_play))
        .route("/api/queue", get(api_queue))
        .route("/api/queue/add", post(api_queue_add))
        .route("/api/queue/next", post(api_queue_next))
        .route("/api/queue/remove", post(api_queue_remove))
        .route("/api/queue/move", post(api_queue_move))
        .route("/api/queue/jump", post(api_queue_jump))
        .route("/api/queue/shuffle", post(api_queue_shuffle))
        .route("/api/player/{action}", post(api_player_action))
        .route("/api/seek", post(api_seek))
        .route("/api/volume", post(api_volume))
        .route("/api/sink-volume", post(api_sink_volume))
        .route("/api/light", post(api_light))
        .route("/api/display", post(api_display))
        .route("/api/duck", post(api_duck))
        .route("/api/radio", post(api_radio))
        .route("/api/voice", post(api_voice))
        .route("/api/mode", post(api_mode))
        .route("/api/credentials", post(api_credentials))
        .route("/api/credentials/test", post(api_credentials_test))
        .route("/api/settings", get(api_settings))
        .route("/api/art", get(api_art))
        .route("/api/ws", get(api_ws))
        .with_state(state)
}

async fn ui_index() -> Html<&'static str> {
    Html(include_str!("ui.html"))
}

async fn api_health() -> &'static str {
    "ok"
}

async fn api_state(State(st): State<SharedState>) -> Json<Value> {
    Json(state_json(&st).await)
}

async fn state_json(st: &SharedState) -> Value {
    let snap = st.player.snapshot();
    let cfg = st.config.read().await;
    let (light_mode, light_brightness) = st.light.settings();
    let (display_clock, display_face, display_brightness) = st.display.settings();
    let mut v = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    if let Some(obj) = v.as_object_mut() {
        obj.insert("sink_volume".into(), json!(cfg.sink_volume));
        obj.insert("mode".into(), json!(cfg.mode));
        obj.insert("light_mode".into(), json!(light_mode));
        obj.insert("light_brightness".into(), json!(light_brightness));
        obj.insert("display_clock".into(), json!(display_clock));
        obj.insert("display_face".into(), json!(display_face));
        obj.insert("display_brightness".into(), json!(display_brightness));
        obj.insert("display_ok".into(), json!(st.display.available()));
        obj.insert("marusya_busy".into(), json!(st.light.marusya_busy()));
        obj.insert("marusya_state".into(), json!(st.light.marusya_state()));
        obj.insert("voice_direct".into(), json!(cfg.voice_direct));
        obj.insert("mute_marusya".into(), json!(cfg.mute_marusya));
    }
    v
}

async fn api_system() -> Response {
    match tokio::task::spawn_blocking(audio::system_info).await {
        Ok(info) => Json(info).into_response(),
        Err(e) => api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("system info: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
}

#[derive(Debug, Deserialize)]
struct SearchBody {
    #[serde(default)]
    q: String,
}

async fn api_search(State(st): State<SharedState>, Query(q): Query<SearchQuery>) -> Response {
    search(&st, q.q).await
}

async fn api_search_post(State(st): State<SharedState>, Json(b): Json<SearchBody>) -> Response {
    search(&st, b.q).await
}

async fn search(st: &SharedState, q: String) -> Response {
    let q = q.trim().to_string();
    if q.is_empty() {
        return api_err(StatusCode::BAD_REQUEST, "пустой запрос поиска".into());
    }
    let sc = st.sc.read().await.clone();
    match sc.search(&q).await {
        Ok(tracks) => {
            let tracks: Vec<_> = tracks.iter().map(|t| t.dto()).collect();
            Json(json!({"tracks": tracks})).into_response()
        }
        Err(e) => {
            warn!("поиск '{q}': {e}");
            sc_error(e)
        }
    }
}

#[derive(Debug, Deserialize)]
struct LikesQuery {
    #[serde(default)]
    cursor: Option<String>,
}

/// Курсор — это next_href SoundCloud. Пускаем только на api-v2.soundcloud.com,
/// чтобы панель нельзя было использовать как прокси для чужих URL.
fn safe_cursor(cursor: &str) -> bool {
    reqwest::Url::parse(cursor).is_ok_and(|u| {
        u.scheme() == "https"
            && u.host_str() == Some("api-v2.soundcloud.com")
            && u.path().contains("/likes")
    })
}

async fn api_likes(State(st): State<SharedState>, Query(q): Query<LikesQuery>) -> Response {
    let sc = st.sc.read().await.clone();
    let user = match library_user(&st, &sc).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    let cursor = match q.cursor.as_deref().filter(|c| !c.is_empty()) {
        Some(c) if safe_cursor(c) => Some(c),
        Some(_) => {
            return api_err(StatusCode::BAD_REQUEST, "плохой курсор лайков".into());
        }
        None => None,
    };
    match sc.likes_page(user.id, cursor).await {
        Ok(page) => {
            let tracks: Vec<_> = page.tracks.iter().map(|t| t.dto()).collect();
            Json(json!({
                "user": user.username,
                "tracks": tracks,
                "next": page.next,
            }))
            .into_response()
        }
        Err(e) => {
            warn!("лайки {}: {e}", user.username);
            sc_error(e)
        }
    }
}

async fn api_playlists(State(st): State<SharedState>) -> Response {
    let sc = st.sc.read().await.clone();
    let user = match library_user(&st, &sc).await {
        Ok(u) => u,
        Err(resp) => return resp,
    };
    match sc.playlists(user.id).await {
        Ok(playlists) => {
            let dtos: Vec<_> = playlists.iter().map(|p| p.dto()).collect();
            Json(json!({"user": user.username, "playlists": dtos})).into_response()
        }
        Err(e) => {
            warn!("плейлисты {}: {e}", user.username);
            sc_error(e)
        }
    }
}

async fn api_playlist(State(st): State<SharedState>, Path(id): Path<String>) -> Response {
    let id: u64 = match id.parse() {
        Ok(v) => v,
        Err(_) => return api_err(StatusCode::BAD_REQUEST, "id плейлиста — число".into()),
    };
    let sc = st.sc.read().await.clone();
    match sc.playlist(id).await {
        Ok(p) => {
            let tracks: Vec<_> = p.real_tracks().iter().map(|t| t.dto()).collect();
            Json(json!({
                "id": p.id,
                "title": p.title,
                "artwork": p.artwork_url,
                "tracks": tracks,
            }))
            .into_response()
        }
        Err(e) => {
            warn!("плейлист {id}: {e}");
            sc_error(e)
        }
    }
}

#[derive(Debug, Deserialize)]
struct PlayBody {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    id: Option<u64>,
    /// Список треков из панели: запускаем весь список с выбранного места.
    #[serde(default)]
    tracks: Vec<TrackRef>,
    #[serde(default)]
    index: Option<usize>,
}

/// Лёгкое описание трека из UI: id + метаданные, без медиа-данных.
#[derive(Debug, Deserialize)]
struct TrackRef {
    id: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    user: String,
    #[serde(default)]
    artwork: Option<String>,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    permalink: String,
}

impl TrackRef {
    fn into_track(self) -> Track {
        Track {
            id: self.id,
            title: self.title,
            user: Some(crate::sc::models::User {
                id: 0,
                username: self.user,
                permalink: String::new(),
                avatar_url: None,
            }),
            artwork_url: self.artwork,
            duration: self.duration_ms,
            permalink_url: self.permalink,
            streamable: true,
            policy: None,
            media: None,
        }
    }
}

async fn api_play(State(st): State<SharedState>, Json(body): Json<PlayBody>) -> Response {
    let sc = st.sc.read().await.clone();
    let index = body.index.unwrap_or(0);
    let tracks = match tracks_from_body(&sc, body).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    if tracks.is_empty() {
        return api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "в источнике нет треков".into(),
        );
    }
    info!("play: {} трек(ов), старт с #{}", tracks.len(), index + 1);
    match st.player.play_queue_at(tracks, index) {
        Ok(()) => Json(state_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::CONFLICT, e),
    }
}

async fn tracks_from_body(sc: &ScClient, body: PlayBody) -> Result<Vec<Track>, Response> {
    if !body.tracks.is_empty() {
        return Ok(body.tracks.into_iter().map(TrackRef::into_track).collect());
    }
    let resolved = if let Some(url) = body
        .url
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
    {
        match sc.resolve(&url).await {
            Ok(r) => r,
            Err(e) => {
                warn!("resolve '{url}': {e}");
                return Err(sc_error(e));
            }
        }
    } else if let Some(id) = body.id {
        match sc.track(id).await {
            Ok(t) => Resolved::Track(t),
            Err(e) => return Err(sc_error(e)),
        }
    } else {
        return Err(api_err(StatusCode::BAD_REQUEST, "нужен url или id".into()));
    };

    let tracks = match resolved {
        Resolved::Track(t) => vec![t],
        Resolved::Playlist(p) => {
            let mut tracks = p.real_tracks();
            if tracks.is_empty() && p.track_count > 0 {
                match sc.playlist(p.id).await {
                    Ok(full) => tracks = full.real_tracks(),
                    Err(e) => return Err(sc_error(e)),
                }
            }
            tracks
        }
        Resolved::User(u) => match sc.likes(u.id).await {
            Ok(t) => t,
            Err(e) => return Err(sc_error(e)),
        },
    };
    Ok(tracks)
}

async fn queue_json(st: &SharedState) -> Value {
    let (tracks, index) = st.player.queue();
    let length = tracks.len();
    json!({"tracks": tracks, "index": index, "length": length})
}

async fn api_queue(State(st): State<SharedState>) -> Json<Value> {
    Json(queue_json(&st).await)
}

async fn api_queue_add(State(st): State<SharedState>, Json(body): Json<PlayBody>) -> Response {
    let sc = st.sc.read().await.clone();
    let tracks = match tracks_from_body(&sc, body).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match st.player.add_tracks(tracks, false) {
        Ok(()) => Json(queue_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::CONFLICT, e),
    }
}

async fn api_queue_next(State(st): State<SharedState>, Json(body): Json<PlayBody>) -> Response {
    let sc = st.sc.read().await.clone();
    let tracks = match tracks_from_body(&sc, body).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    match st.player.add_tracks(tracks, true) {
        Ok(()) => Json(queue_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::CONFLICT, e),
    }
}

#[derive(Debug, Deserialize)]
struct QueueRemoveBody {
    index: usize,
}

async fn api_queue_remove(
    State(st): State<SharedState>,
    Json(body): Json<QueueRemoveBody>,
) -> Response {
    match st.player.remove_track(body.index) {
        Ok(()) => Json(queue_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Debug, Deserialize)]
struct QueueMoveBody {
    from: usize,
    to: usize,
}

async fn api_queue_move(
    State(st): State<SharedState>,
    Json(body): Json<QueueMoveBody>,
) -> Response {
    match st.player.move_track(body.from, body.to) {
        Ok(()) => Json(queue_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Debug, Deserialize)]
struct QueueJumpBody {
    index: usize,
}

async fn api_queue_jump(
    State(st): State<SharedState>,
    Json(body): Json<QueueJumpBody>,
) -> Response {
    match st.player.jump(body.index) {
        Ok(()) => Json(state_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::BAD_REQUEST, e),
    }
}

async fn api_queue_shuffle(State(st): State<SharedState>) -> Response {
    match st.player.shuffle_upcoming() {
        Ok(()) => Json(queue_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::CONFLICT, e),
    }
}

async fn api_player_action(State(st): State<SharedState>, Path(action): Path<String>) -> Response {
    let res = match action.as_str() {
        "pause" => st.player.pause(),
        "resume" => st.player.resume(),
        "toggle" => st.player.toggle(),
        "stop" => {
            st.player.stop();
            Ok(())
        }
        "next" => st.player.next(),
        "prev" => st.player.prev(),
        other => {
            return api_err(
                StatusCode::NOT_FOUND,
                format!("неизвестное действие '{other}'"),
            )
        }
    };
    match res {
        Ok(()) => Json(state_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::CONFLICT, e),
    }
}

#[derive(Debug, Deserialize)]
struct SeekBody {
    position_ms: u64,
}

async fn api_seek(State(st): State<SharedState>, Json(b): Json<SeekBody>) -> Response {
    match st.player.seek(b.position_ms) {
        Ok(()) => Json(state_json(&st).await).into_response(),
        Err(e) => api_err(StatusCode::CONFLICT, e),
    }
}

#[derive(Debug, Deserialize)]
struct VolumeBody {
    level: u8,
}

async fn api_volume(State(st): State<SharedState>, Json(b): Json<VolumeBody>) -> Response {
    let level = b.level.min(100);
    st.player.set_volume(level);
    st.config.write().await.volume = level;
    persist_config(&st).await;
    Json(state_json(&st).await).into_response()
}

#[derive(Debug, Deserialize)]
struct SinkVolumeBody {
    level: u8,
}

async fn api_sink_volume(State(st): State<SharedState>, Json(b): Json<SinkVolumeBody>) -> Response {
    let level = b.level.min(10);
    match tokio::task::spawn_blocking(move || audio::set_sink_volume(level)).await {
        Ok(Ok(())) => {
            st.config.write().await.sink_volume = level;
            persist_config(&st).await;
            Json(state_json(&st).await).into_response()
        }
        Ok(Err(e)) => api_err(StatusCode::BAD_GATEWAY, e),
        Err(e) => api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("sink volume: {e}"),
        ),
    }
}

#[derive(Debug, Deserialize)]
struct DuckBody {
    level: u8,
}

async fn api_duck(State(st): State<SharedState>, Json(b): Json<DuckBody>) -> Response {
    let level = b.level.min(100);
    st.player.set_duck_level(level);
    st.config.write().await.duck_level = level;
    persist_config(&st).await;
    Json(state_json(&st).await).into_response()
}

#[derive(Debug, Deserialize)]
struct RadioBody {
    on: bool,
}

/// «Волна»: похожие треки вместо тишины после конца очереди.
async fn api_radio(State(st): State<SharedState>, Json(b): Json<RadioBody>) -> Response {
    if b.on {
        let sc = st.sc.read().await.clone();
        if let Some(track) = st.player.snapshot().track {
            // Уже что-то играет: сразу ставим похожие следуюющими.
            match sc.related(track.id, 20).await {
                Ok(list) => {
                    let related: Vec<Track> = list.into_iter().filter(|t| t.streamable).collect();
                    if related.is_empty() {
                        warn!("волна: для {} нет похожих", track.id);
                    }
                    st.player.radio_seed(related);
                }
                Err(e) => {
                    warn!("волна: похожие для {}: {e}", track.id);
                    return api_err(StatusCode::BAD_GATEWAY, format!("волна: {e}"));
                }
            }
        } else {
            // Тишина: стартуем со случайного лайка и сразу добавляем похожие.
            match library_user(&st, &sc).await {
                Ok(user) => match sc.likes(user.id).await {
                    Ok(tracks) if !tracks.is_empty() => {
                        let seed = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.subsec_nanos() as usize)
                            .unwrap_or(0)
                            % tracks.len();
                        let first = tracks[seed].clone();
                        let related = sc
                            .related(first.id, 20)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|t| t.streamable)
                            .collect::<Vec<_>>();
                        let mut queue = Vec::with_capacity(related.len() + 1);
                        queue.push(first);
                        queue.extend(related);
                        if let Err(e) = st.player.play_queue_at(queue, 0) {
                            warn!("волна: не удалось начать: {e}");
                        }
                    }
                    Ok(_) => warn!("волна: нет лайков для старта"),
                    Err(e) => warn!("волна: лайки: {e}"),
                },
                Err(_) => warn!("волна: не определился пользователь"),
            }
        }
    }
    st.player.set_radio(b.on);
    info!("волна: {}", if b.on { "вкл" } else { "выкл" });
    Json(state_json(&st).await).into_response()
}

#[derive(Debug, Deserialize)]
struct VoiceBody {
    #[serde(default)]
    direct: Option<bool>,
    #[serde(default)]
    mute: Option<bool>,
}

async fn api_voice(State(st): State<SharedState>, Json(b): Json<VoiceBody>) -> Response {
    {
        let mut cfg = st.config.write().await;
        if let Some(v) = b.direct {
            cfg.voice_direct = v;
        }
        if let Some(v) = b.mute {
            cfg.mute_marusya = v;
        }
    }
    persist_config(&st).await;
    Json(state_json(&st).await).into_response()
}

#[derive(Debug, Deserialize)]
struct LightBody {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    brightness: Option<u8>,
}

async fn api_light(State(st): State<SharedState>, Json(b): Json<LightBody>) -> Response {
    let (cur_mode, cur_brightness) = st.light.settings();
    let mode = b.mode.unwrap_or(cur_mode);
    let brightness = b.brightness.unwrap_or(cur_brightness).min(100);
    if let Err(e) = st.light.set(&mode, brightness) {
        return api_err(StatusCode::BAD_REQUEST, e);
    }
    {
        let mut cfg = st.config.write().await;
        cfg.light_mode = mode;
        cfg.light_brightness = brightness;
    }
    persist_config(&st).await;
    Json(state_json(&st).await).into_response()
}

#[derive(Debug, Deserialize)]
struct DisplayBody {
    #[serde(default)]
    clock: Option<bool>,
    #[serde(default)]
    face: Option<bool>,
    #[serde(default)]
    brightness: Option<u8>,
}

async fn api_display(State(st): State<SharedState>, Json(b): Json<DisplayBody>) -> Response {
    let (cur_clock, cur_face, cur_brightness) = st.display.settings();
    let clock = b.clock.unwrap_or(cur_clock);
    let face = b.face.unwrap_or(cur_face);
    let brightness = b.brightness.unwrap_or(cur_brightness).min(100);
    st.display.set(clock, face, brightness);
    {
        let mut cfg = st.config.write().await;
        cfg.display_clock = clock;
        cfg.display_face = face;
        cfg.display_brightness = brightness;
    }
    persist_config(&st).await;
    Json(state_json(&st).await).into_response()
}

#[derive(Debug, Deserialize)]
struct ModeBody {
    mode: String,
}

async fn api_mode(State(st): State<SharedState>, Json(b): Json<ModeBody>) -> Response {
    let mode = b.mode.trim().to_ascii_lowercase();
    if mode != "guest" && mode != "token" {
        return api_err(
            StatusCode::BAD_REQUEST,
            "mode должен быть guest или token".into(),
        );
    }
    {
        st.config.write().await.mode = mode;
    }
    rebuild_sc(&st).await;
    persist_config(&st).await;
    Json(json!({
        "ok": true,
        "settings": settings_json(&st).await,
        "state": state_json(&st).await,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct CredentialsBody {
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    user_permalink: Option<String>,
}

fn apply_field(dst: &mut String, src: Option<String>) {
    if let Some(v) = src {
        let v = v.trim();
        if !v.is_empty() {
            *dst = v.to_string();
        }
    }
}

async fn api_credentials(
    State(st): State<SharedState>,
    Json(b): Json<CredentialsBody>,
) -> Response {
    {
        let mut cfg = st.config.write().await;
        apply_field(&mut cfg.client_id, b.client_id);
        apply_field(&mut cfg.client_secret, b.client_secret);
        apply_field(&mut cfg.access_token, b.access_token);
        apply_field(&mut cfg.refresh_token, b.refresh_token);
        apply_field(&mut cfg.user_permalink, b.user_permalink);
    }
    rebuild_sc(&st).await;
    persist_config(&st).await;
    Json(json!({
        "ok": true,
        "settings": settings_json(&st).await,
        "state": state_json(&st).await,
    }))
    .into_response()
}

async fn api_credentials_test(State(st): State<SharedState>) -> Response {
    let sc = st.sc.read().await.clone();
    let mode = match sc.mode() {
        Mode::Token => "token",
        Mode::Guest => "guest",
    };
    let result = if sc.mode() == Mode::Token {
        sc.me()
            .await
            .map(|u| json!({"id": u.id, "username": u.username, "permalink": u.permalink}))
    } else {
        let permalink = st.config.read().await.user_permalink.clone();
        sc.user_by_permalink(&permalink)
            .await
            .map(|u| json!({"id": u.id, "username": u.username, "permalink": u.permalink}))
    };
    match result {
        Ok(user) => Json(json!({"ok": true, "mode": mode, "user": user})).into_response(),
        Err(e) => Json(json!({"ok": false, "mode": mode, "error": e.to_string()})).into_response(),
    }
}

async fn api_settings(State(st): State<SharedState>) -> Json<Value> {
    Json(settings_json(&st).await)
}

async fn settings_json(st: &SharedState) -> Value {
    let cfg = st.config.read().await;
    json!({
        "mode": cfg.mode,
        "client_id": cfg.client_id,
        "user_permalink": cfg.user_permalink,
        "client_secret_set": !cfg.client_secret.is_empty(),
        "token_set": !cfg.access_token.is_empty(),
        "refresh_set": !cfg.refresh_token.is_empty(),
        "tls_insecure": cfg.tls_insecure,
        "port": cfg.port,
        "light_mode": cfg.light_mode,
        "light_brightness": cfg.light_brightness,
        "display_clock": cfg.display_clock,
        "display_face": cfg.display_face,
        "display_brightness": cfg.display_brightness,
        "display_ok": st.display.available(),
        "duck_level": cfg.duck_level,
        "voice_direct": cfg.voice_direct,
        "mute_marusya": cfg.mute_marusya,
        "light_ok": st.light.available(),
    })
}

async fn rebuild_sc(st: &SharedState) {
    let cfg = st.config.read().await.clone();
    match ScClient::new(&cfg, Some(st.token_tx.clone())) {
        Ok(client) => {
            *st.sc.write().await = Arc::new(client);
            info!("клиент SoundCloud пересоздан, режим {}", cfg.mode);
        }
        Err(e) => warn!("не пересоздать клиент SoundCloud: {e}"),
    }
}

#[derive(Debug, Deserialize)]
struct ArtQuery {
    u: String,
}

async fn api_art(State(st): State<SharedState>, Query(q): Query<ArtQuery>) -> Response {
    let url = match reqwest::Url::parse(&q.u) {
        Ok(u) => u,
        Err(_) => return api_err(StatusCode::BAD_REQUEST, "плохой URL обложки".into()),
    };
    if url.scheme() != "https" {
        return api_err(StatusCode::BAD_REQUEST, "только https".into());
    }
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if !(host == "sndcdn.com" || host.ends_with(".sndcdn.com")) {
        return api_err(
            StatusCode::BAD_REQUEST,
            "обложки разрешены только с *.sndcdn.com".into(),
        );
    }
    let sc = st.sc.read().await.clone();
    let mut last_err = None;
    let mut fetched = None;
    for attempt in 0..2 {
        match sc.http().get(url.clone()).send().await {
            Ok(r) => {
                fetched = Some(r);
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }
    let resp = match fetched {
        Some(r) => r,
        None => {
            let e = last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "неизвестная ошибка".into());
            return api_err(StatusCode::BAD_GATEWAY, format!("обложка: {e}"));
        }
    };
    let status = resp.status();
    if !status.is_success() {
        return api_err(
            StatusCode::BAD_GATEWAY,
            format!("обложка: HTTP {}", status.as_u16()),
        );
    }
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => return api_err(StatusCode::BAD_GATEWAY, format!("обложка: {e}")),
    };
    match Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, "public, max-age=3600")
        .body(Body::from(bytes))
    {
        Ok(r) => r,
        Err(e) => api_err(StatusCode::INTERNAL_SERVER_ERROR, format!("ответ: {e}")),
    }
}

async fn api_ws(ws: WebSocketUpgrade, State(st): State<SharedState>) -> Response {
    ws.on_upgrade(move |socket| ws_loop(socket, st))
}

async fn ws_loop(mut socket: WebSocket, st: SharedState) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            incoming = socket.recv() => match incoming {
                None => break,
                Some(Err(_)) => break,
                Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            }
        }
        let v = state_json(&st).await;
        if socket
            .send(Message::Text(v.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
}

/// Пишем конфиг не чаще раза в 10 секунд (ubifs).
async fn persist_config(st: &SharedState) {
    {
        let mut last = st.last_save.lock().unwrap_or_else(|e| e.into_inner());
        if last.elapsed() < Duration::from_secs(10) {
            return;
        }
        *last = Instant::now();
    }
    let cfg = st.config.read().await.clone();
    let path = st.config_path.clone();
    match tokio::task::spawn_blocking(move || cfg.save(&path)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("не сохранился конфиг: {e}"),
        Err(e) => warn!("не сохранился конфиг: {e}"),
    }
}

async fn library_user(st: &SharedState, sc: &ScClient) -> Result<User, Response> {
    if sc.mode() == Mode::Token {
        return sc.me().await.map_err(sc_error);
    }
    let permalink = st.config.read().await.user_permalink.clone();
    sc.user_by_permalink(&permalink).await.map_err(sc_error)
}

fn api_err(status: StatusCode, msg: String) -> Response {
    (status, Json(json!({"error": msg}))).into_response()
}

fn sc_error(e: ScError) -> Response {
    let status = match &e {
        ScError::Unauthorized => StatusCode::UNAUTHORIZED,
        ScError::NotFound(_) => StatusCode::NOT_FOUND,
        ScError::NotStreamable(_) => StatusCode::UNPROCESSABLE_ENTITY,
        ScError::Network(_) => StatusCode::BAD_GATEWAY,
        ScError::Api(code, _) => StatusCode::from_u16(*code).unwrap_or(StatusCode::BAD_GATEWAY),
    };
    api_err(status, e.to_string())
}
