use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: u64,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub permalink: String,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Format {
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub mime_type: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Transcoding {
    pub url: String,
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub snipped: bool,
    #[serde(default)]
    pub format: Option<Format>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Media {
    #[serde(default)]
    pub transcodings: Vec<Transcoding>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct Track {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub artwork_url: Option<String>,
    /// Мс.
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub permalink_url: String,
    #[serde(default = "default_true")]
    pub streamable: bool,
    #[serde(default)]
    pub policy: Option<String>,
    #[serde(default)]
    pub media: Option<Media>,
}

impl Track {
    pub fn dto(&self) -> TrackDto {
        TrackDto {
            id: self.id,
            title: self.title.clone(),
            user: self
                .user
                .as_ref()
                .map(|u| u.username.clone())
                .unwrap_or_default(),
            artwork: self.artwork_url.clone(),
            duration_ms: self.duration,
            permalink: self.permalink_url.clone(),
            streamable: self.streamable,
        }
    }
}

/// Компактный трек для API панели (и будущего voice-agent).
#[derive(Debug, Clone, Serialize)]
pub struct TrackDto {
    pub id: u64,
    pub title: String,
    pub user: String,
    pub artwork: Option<String>,
    pub duration_ms: u64,
    pub permalink: String,
    pub streamable: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Playlist {
    pub id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artwork_url: Option<String>,
    #[serde(default)]
    pub track_count: u64,
    #[serde(default)]
    pub permalink_url: String,
    #[serde(default)]
    pub tracks: Option<Vec<Option<Track>>>,
}

impl Playlist {
    pub fn dto(&self) -> PlaylistDto {
        PlaylistDto {
            id: self.id,
            title: self.title.clone(),
            artwork: self.artwork_url.clone(),
            track_count: self.track_count,
            permalink: self.permalink_url.clone(),
        }
    }

    pub fn real_tracks(&self) -> Vec<Track> {
        self.tracks
            .as_ref()
            .map(|v| v.iter().flatten().cloned().collect())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlaylistDto {
    pub id: u64,
    pub title: String,
    pub artwork: Option<String>,
    pub track_count: u64,
    pub permalink: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LikeItem {
    #[serde(default)]
    pub track: Option<Track>,
}
