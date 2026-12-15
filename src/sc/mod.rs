pub mod models;

use std::time::Duration;

use reqwest::header::{ACCEPT, AUTHORIZATION};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};

use crate::config::Config;
use models::{LikeItem, Playlist, Track, User};

const GUEST_BASE: &str = "https://api-v2.soundcloud.com";
const TOKEN_URL: &str = "https://secure.soundcloud.com/oauth/token";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Guest,
    Token,
}

#[derive(Debug, thiserror::Error)]
pub enum ScError {
    #[error("сеть: {0}")]
    Network(String),
    #[error("нужна авторизация SoundCloud (401)")]
    Unauthorized,
    #[error("{0}")]
    NotStreamable(String),
    #[error("не найдено: {0}")]
    NotFound(String),
    #[error("SoundCloud API {0}: {1}")]
    Api(u16, String),
}

impl From<reqwest::Error> for ScError {
    fn from(e: reqwest::Error) -> Self {
        let mut msg = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            msg.push_str(": ");
            msg.push_str(&s.to_string());
            src = s.source();
        }
        ScError::Network(msg)
    }
}

/// Страница лайков + курсор следующей (next_href SoundCloud).
#[derive(Debug)]
pub struct LikesPage {
    pub tracks: Vec<Track>,
    pub next: Option<String>,
}

#[derive(Debug, Clone)]
pub struct StreamSource {
    pub url: String,
    pub preset: String,
    pub protocol: String,
}

#[derive(Debug)]
pub enum Resolved {
    Track(Track),
    Playlist(Playlist),
    User(User),
}

/// Пара токенов после refresh. Refresh-токен одноразовый: новый нужно сразу
/// сохранить в конфиг.
#[derive(Debug, Clone)]
pub struct Tokens {
    pub access: String,
    pub refresh: String,
}

pub type TokenSink = tokio::sync::mpsc::UnboundedSender<Tokens>;

pub struct ScClient {
    http: reqwest::Client,
    mode: Mode,
    client_id: String,
    tokens: RwLock<Tokens>,
    token_sink: Option<TokenSink>,
    /// Один refresh за раз: параллельные 401 ждут и переиспользуют новый токен.
    refreshing: Mutex<()>,
}

impl ScClient {
    pub fn new(cfg: &Config, token_sink: Option<TokenSink>) -> Result<Self, ScError> {
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("capsule-soundcloud/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10));
        if cfg.tls_insecure {
            builder = builder.danger_accept_invalid_certs(true);
        }
        let http = builder.build()?;
        let access = cfg.access_token.trim().to_string();
        let refresh = cfg.refresh_token.trim().to_string();
        let mode = if cfg.mode == "token" && (!access.is_empty() || !refresh.is_empty()) {
            Mode::Token
        } else {
            Mode::Guest
        };
        Ok(Self {
            http,
            mode,
            client_id: cfg.client_id.trim().to_string(),
            tokens: RwLock::new(Tokens { access, refresh }),
            token_sink,
            refreshing: Mutex::new(()),
        })
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    fn base(&self) -> &'static str {
        // И guest, и OAuth-режим ходят на api-v2; токен-режиму ещё нужен
        // client_id в query (api.soundcloud.com с этим токеном отдаёт 403).
        GUEST_BASE
    }

    /// client_id нужен всегда; токен-режим добавляет ещё OAuth-заголовок.
    fn authed_url(&self, path: &str) -> String {
        let url = if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{}", self.base(), path)
        };
        if !self.client_id.is_empty() && !url.contains("client_id=") {
            let sep = if url.contains('?') { '&' } else { '?' };
            format!("{url}{sep}client_id={}", self.client_id)
        } else {
            url
        }
    }

    fn get(&self, url: &str, token: Option<&str>) -> reqwest::RequestBuilder {
        let req = self.http.get(url);
        match token.filter(|t| !t.is_empty()) {
            Some(t) => req.header(AUTHORIZATION, format!("OAuth {t}")),
            None => req,
        }
    }

    async fn access(&self) -> String {
        self.tokens.read().await.access.clone()
    }

    /// В token-режиме без access (но с refresh) получаем токен до запроса.
    async fn ensure_access(&self) -> Result<Option<String>, ScError> {
        if self.mode == Mode::Guest {
            return Ok(None);
        }
        let access = self.access().await;
        if !access.is_empty() {
            return Ok(Some(access));
        }
        self.refresh("").await?;
        let access = self.access().await;
        if access.is_empty() {
            Err(ScError::Unauthorized)
        } else {
            Ok(Some(access))
        }
    }

    /// Сеть на колонке иногда флапает: один повтор на транспортной ошибке.
    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response, ScError> {
        match req.try_clone() {
            Some(retry) => match req.send().await {
                Ok(r) => Ok(r),
                Err(e) => {
                    warn!("сетевой сбой, повтор через 200 мс: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    retry.send().await.map_err(ScError::from)
                }
            },
            None => req.send().await.map_err(ScError::from),
        }
    }

    async fn json_response(&self, resp: reqwest::Response) -> Result<Value, ScError> {
        let status = resp.status();
        if status.is_success() {
            return Ok(resp.json().await?);
        }
        let body = resp.text().await.unwrap_or_default();
        let body = body.chars().take(300).collect::<String>();
        match status.as_u16() {
            401 => Err(ScError::Unauthorized),
            404 => Err(ScError::NotFound(
                if body.trim() == "{}" || body.trim().is_empty() {
                    "ничего не найдено по ссылке".to_string()
                } else {
                    body
                },
            )),
            code => Err(ScError::Api(code, body)),
        }
    }

    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, ScError> {
        let url = self.authed_url(path);
        let mut access = self.ensure_access().await?;
        let mut resp = self
            .send(self.get(&url, access.as_deref()).query(query))
            .await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && self.mode == Mode::Token {
            self.refresh(access.as_deref().unwrap_or("")).await?;
            access = Some(self.access().await);
            resp = self
                .send(self.get(&url, access.as_deref()).query(query))
                .await?;
        }
        self.json_response(resp).await
    }

    async fn get_value(&self, url: &str) -> Result<Value, ScError> {
        let mut access = self.ensure_access().await?;
        let mut resp = self.send(self.get(url, access.as_deref())).await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED && self.mode == Mode::Token {
            self.refresh(access.as_deref().unwrap_or("")).await?;
            access = Some(self.access().await);
            resp = self.send(self.get(url, access.as_deref())).await?;
        }
        let status = resp.status();
        if status.is_success() {
            return Ok(resp.json().await?);
        }
        let body = resp.text().await.unwrap_or_default();
        let body = body.chars().take(300).collect::<String>();
        match status.as_u16() {
            401 => Err(ScError::Unauthorized),
            403 => Err(ScError::Unauthorized),
            404 => Err(ScError::NotFound(body)),
            code => Err(ScError::Api(code, body)),
        }
    }

    /// Меняет refresh-токен на новую пару. Если параллельный запрос уже
    /// обновил токен — просто выходим. Новую пару отдаём в TokenSink.
    async fn refresh(&self, failed_access: &str) -> Result<(), ScError> {
        let _guard = self.refreshing.lock().await;
        let current = self.tokens.read().await.clone();
        if !current.access.is_empty() && current.access != failed_access {
            return Ok(());
        }
        if current.refresh.is_empty() {
            return Err(ScError::Unauthorized);
        }
        if self.client_id.is_empty() {
            return Err(ScError::Api(400, "для token-режима нужен client_id".into()));
        }
        let resp = self
            .http
            .post(TOKEN_URL)
            .header(ACCEPT, "application/json")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("grant_type", "refresh_token"),
                ("refresh_token", current.refresh.as_str()),
            ])
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            warn!(
                "SoundCloud refresh: HTTP {} {}",
                status.as_u16(),
                body.chars().take(200).collect::<String>()
            );
            return Err(ScError::Unauthorized);
        }
        let v: Value = resp.json().await?;
        let access = v["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ScError::Api(200, "refresh без access_token".into()))?
            .to_string();
        let refresh = v["refresh_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .unwrap_or(&current.refresh)
            .to_string();
        let next = Tokens { access, refresh };
        *self.tokens.write().await = next.clone();
        if let Some(sink) = &self.token_sink {
            let _ = sink.send(next);
        }
        info!("SoundCloud: токен обновлён");
        Ok(())
    }

    pub async fn resolve(&self, url: &str) -> Result<Resolved, ScError> {
        let v = self.get_json("/resolve", &[("url", url)]).await?;
        Self::parse_resolved(&v)
    }

    fn parse_resolved(v: &Value) -> Result<Resolved, ScError> {
        let kind = v["kind"].as_str().unwrap_or("");
        match kind {
            "track" => serde_json::from_value(v.clone())
                .map(Resolved::Track)
                .map_err(|e| ScError::Api(200, format!("разбор трека: {e}"))),
            "playlist" => serde_json::from_value(v.clone())
                .map(Resolved::Playlist)
                .map_err(|e| ScError::Api(200, format!("разбор плейлиста: {e}"))),
            "user" => serde_json::from_value(v.clone())
                .map(Resolved::User)
                .map_err(|e| ScError::Api(200, format!("разбор пользователя: {e}"))),
            other => Err(ScError::Api(
                200,
                format!("неизвестный тип объекта SoundCloud: '{other}'"),
            )),
        }
    }

    pub async fn search(&self, q: &str) -> Result<Vec<Track>, ScError> {
        let v = self
            .get_json(
                "/search/tracks",
                &[("q", q), ("limit", "30"), ("linked_partitioning", "1")],
            )
            .await?;
        Ok(collection(&v))
    }

    pub async fn user_by_permalink(&self, permalink: &str) -> Result<User, ScError> {
        let p = permalink
            .trim()
            .trim_start_matches('@')
            .trim_end_matches('/');
        if p.is_empty() {
            return Err(ScError::Api(400, "не задан пользователь для лайков".into()));
        }
        let url = format!("https://soundcloud.com/{p}");
        if let Ok(Resolved::User(u)) = self.resolve(&url).await {
            return Ok(u);
        }
        // permalink мог смениться (у аккаунта бывает username != permalink).
        let v = self
            .get_json("/search/users", &[("q", p), ("limit", "10")])
            .await?;
        let users: Vec<User> = collection(&v);
        users
            .into_iter()
            .find(|u| u.permalink.eq_ignore_ascii_case(p) || u.username.eq_ignore_ascii_case(p))
            .ok_or_else(|| ScError::NotFound(format!("пользователь {p}")))
    }

    pub async fn me(&self) -> Result<User, ScError> {
        let v = self.get_json("/me", &[]).await?;
        serde_json::from_value(v).map_err(|e| ScError::Api(200, format!("разбор /me: {e}")))
    }

    /// Лайки: до двух страниц, чтобы панель показывала не только 50 треков.
    pub async fn likes(&self, user_id: u64) -> Result<Vec<Track>, ScError> {
        let mut out = Vec::new();
        let mut next: Option<String> = None;
        for _ in 0..2 {
            let page = self.likes_page(user_id, next.as_deref()).await?;
            out.extend(page.tracks);
            next = page.next;
            if next.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// Одна страница лайков. `next` — курсор из предыдущего ответа (next_href).
    pub async fn likes_page(
        &self,
        user_id: u64,
        next: Option<&str>,
    ) -> Result<LikesPage, ScError> {
        let url = match next {
            Some(u) => self.authed_url(u),
            None => self.authed_url(&format!(
                "/users/{user_id}/likes?limit=50&linked_partitioning=1"
            )),
        };
        let v = self.get_value(&url).await?;
        let mut tracks = Vec::new();
        for item in v["collection"].as_array().into_iter().flatten() {
            let like: LikeItem =
                serde_json::from_value(item.clone()).unwrap_or(LikeItem { track: None });
            match like.track {
                Some(t) => tracks.push(t),
                None => {
                    if item["kind"].as_str() == Some("track") {
                        if let Ok(t) = serde_json::from_value::<Track>(item.clone()) {
                            tracks.push(t);
                        }
                    }
                }
            }
        }
        let next = v["next_href"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Ok(LikesPage { tracks, next })
    }

    /// Похожие треки («волна») для бесконечного продолжения.
    pub async fn related(&self, track_id: u64, limit: usize) -> Result<Vec<Track>, ScError> {
        let v = self
            .get_json(
                &format!("/tracks/{track_id}/related"),
                &[("limit", &limit.to_string())],
            )
            .await?;
        Ok(collection(&v))
    }

    pub async fn playlists(&self, user_id: u64) -> Result<Vec<Playlist>, ScError> {
        let v = self
            .get_json(
                &format!("/users/{user_id}/playlists"),
                &[("limit", "50"), ("linked_partitioning", "1")],
            )
            .await?;
        Ok(collection(&v))
    }

    pub async fn playlist(&self, id: u64) -> Result<Playlist, ScError> {
        let v = self.get_json(&format!("/playlists/{id}"), &[]).await?;
        serde_json::from_value(v).map_err(|e| ScError::Api(200, format!("разбор плейлиста: {e}")))
    }

    pub async fn track(&self, id: u64) -> Result<Track, ScError> {
        let v = self.get_json(&format!("/tracks/{id}"), &[]).await?;
        serde_json::from_value(v).map_err(|e| ScError::Api(200, format!("разбор трека: {e}")))
    }

    /// Скачивание подписанных медиа-URL (client_id им не нужен и может помешать).
    pub async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>, ScError> {
        let resp = self.send(self.http.get(url)).await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let body = body.chars().take(300).collect::<String>();
            return Err(ScError::Api(status.as_u16(), body));
        }
        Ok(resp.bytes().await?.to_vec())
    }

    pub async fn fetch_text(&self, url: &str) -> Result<String, ScError> {
        let bytes = self.fetch_bytes(url).await?;
        String::from_utf8(bytes).map_err(|e| ScError::Api(200, format!("не UTF-8 в ответе: {e}")))
    }

    /// Выбирает транскодинг и обменивает его на подписанный URL плейлиста.
    pub async fn stream_source(&self, track: &Track) -> Result<StreamSource, ScError> {
        if !track.streamable {
            return Err(ScError::NotStreamable(
                "трек помечен как нестриминговый".into(),
            ));
        }
        let media = track
            .media
            .as_ref()
            .ok_or_else(|| ScError::NotStreamable("у трека нет медиа-данных".into()))?;
        let chosen = media
            .transcodings
            .iter()
            .filter(|t| transcoding_rank(t).is_some())
            .min_by_key(|t| (t.snipped, transcoding_rank(t).unwrap_or(9)))
            .ok_or_else(|| {
                ScError::NotStreamable("нет подходящего транскодинга SoundCloud".into())
            })?;

        let url = self.authed_url(&chosen.url);
        let v = match self.get_value(&url).await {
            Ok(v) => v,
            Err(ScError::Unauthorized) | Err(ScError::NotFound(_)) => {
                return Err(ScError::NotStreamable(
                    "трек недоступен: нужна подписка SoundCloud Go+ или стрим заблокирован".into(),
                ))
            }
            Err(e) => return Err(e),
        };
        let play_url = v["url"]
            .as_str()
            .ok_or_else(|| ScError::Api(200, "в ответе транскодинга нет url".into()))?;
        let protocol = chosen
            .format
            .as_ref()
            .map(|f| f.protocol.clone())
            .unwrap_or_else(|| "hls".into());
        Ok(StreamSource {
            url: play_url.to_string(),
            preset: chosen.preset.clone(),
            protocol,
        })
    }
}

/// hls/aac лучше progressive; внутри группы — по пресету.
fn transcoding_rank(t: &models::Transcoding) -> Option<u8> {
    let protocol = t.format.as_ref().map(|f| f.protocol.as_str()).unwrap_or("");
    let base = match t.preset.as_str() {
        "aac_160k" => 0,
        "aac_96k" => 1,
        "abr_sq" => 2,
        "mp3_128" => 3,
        "mp3_64" => 4,
        _ => 8,
    };
    match protocol {
        "hls" => Some(base),
        "progressive" => Some(base + 10),
        _ => None,
    }
}

fn collection<T: serde::de::DeserializeOwned>(v: &Value) -> Vec<T> {
    v["collection"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}
