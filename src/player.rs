use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command as TokioCommand};
use tokio::sync::{mpsc, RwLock};
use tracing::{info, warn};

use crate::audio;
use crate::display::Display;
use crate::light::Light;
use crate::marusya::Gate;
use crate::sc::models::{Track, TrackDto};
use crate::sc::{ScClient, ScError};
use crate::stream::decode::AacStream;
use crate::stream::hls::Playlist;
use crate::stream::mp4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Idle,
    Playing,
    Paused,
}

#[derive(Debug)]
struct PlayerState {
    status: Status,
    track: Option<Track>,
    queue: Vec<Track>,
    index: usize,
    position_ms: u64,
    duration_ms: u64,
    volume: u8,
    /// Насколько приглушать музыку, пока Маруся слушает/говорит, %.
    duck_level: u8,
    error: Option<String>,
    pacat_pid: Option<u32>,
    /// «Волна»: когда очередь кончилась, добирать похожие треки.
    radio: bool,
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            status: Status::Idle,
            track: None,
            queue: Vec::new(),
            index: 0,
            position_ms: 0,
            duration_ms: 0,
            volume: 100,
            duck_level: 15,
            error: None,
            pacat_pid: None,
            radio: false,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerSnapshot {
    pub state: Status,
    pub track: Option<TrackDto>,
    pub position_ms: u64,
    pub duration_ms: u64,
    pub queue_len: usize,
    pub index: usize,
    pub volume: u8,
    pub duck_level: u8,
    pub radio: bool,
    pub error: Option<String>,
}

#[derive(Debug)]
#[allow(dead_code)]
enum Cmd {
    Play(Track, u64),
    Seek(u64),
    Stop,
    Shutdown,
}

struct Inner {
    state: Mutex<PlayerState>,
    tx: mpsc::Sender<Cmd>,
    sc: Arc<RwLock<Arc<ScClient>>>,
    light: Arc<Light>,
    display: Arc<Display>,
    marusya: Arc<Gate>,
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, PlayerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Единая точка переключения «играет/не играет» для кольца и дисплея.
    fn set_playing(&self, on: bool) {
        self.light.set_active(on);
        self.display.set_playing(on);
    }

    fn send(&self, cmd: Cmd) -> Result<(), String> {
        match self.tx.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => Err("плеер занят, повтори".into()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err("воркер плеера остановлен".into()),
        }
    }
}

/// Управление воспроизведением. Все методы короткие: сеть и декод живут в воркере.
#[derive(Clone)]
pub struct Player {
    inner: Arc<Inner>,
}

impl Player {
    pub fn new(
        sc: Arc<RwLock<Arc<ScClient>>>,
        volume: u8,
        light: Arc<Light>,
        display: Arc<Display>,
        marusya: Arc<Gate>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(16);
        let inner = Arc::new(Inner {
            state: Mutex::new(PlayerState {
                volume: volume.min(100),
                ..Default::default()
            }),
            tx,
            sc,
            light,
            display,
            marusya,
        });
        let worker_inner = inner.clone();
        tokio::spawn(async move {
            run(worker_inner, rx).await;
        });
        Self { inner }
    }

    pub fn snapshot(&self) -> PlayerSnapshot {
        let st = self.inner.lock();
        PlayerSnapshot {
            state: st.status,
            track: st.track.as_ref().map(|t| t.dto()),
            position_ms: st.position_ms,
            duration_ms: st.duration_ms,
            queue_len: st.queue.len(),
            index: st.index,
            volume: st.volume,
            duck_level: st.duck_level,
            radio: st.radio,
            error: st.error.clone(),
        }
    }

    pub fn play_queue(&self, tracks: Vec<Track>) -> Result<(), String> {
        self.play_queue_at(tracks, 0)
    }

    /// Ставит список в очередь и начинает с `index` (клик по треку в списке).
    pub fn play_queue_at(&self, tracks: Vec<Track>, index: usize) -> Result<(), String> {
        if tracks.is_empty() {
            return Err("нечего играть: пустая очередь".to_string());
        }
        let index = index.min(tracks.len() - 1);
        let total = tracks.len();
        let first = tracks[index].clone();
        {
            let mut st = self.inner.lock();
            st.queue = tracks;
            st.index = index;
            st.track = Some(first.clone());
            st.duration_ms = first.duration;
            st.position_ms = 0;
            st.status = Status::Playing;
            st.error = None;
            st.radio = false;
        }
        info!(
            "play: [{}/{}] {} — {}",
            index + 1,
            total,
            first.title,
            first.permalink_url
        );
        self.kill_audio();
        self.inner.send(Cmd::Play(first, 0))
    }

    pub fn set_radio(&self, on: bool) {
        self.inner.lock().radio = on;
    }

    /// «Волна»: сразу играем похожие после текущего трека, а не хвост лайков.
    pub fn radio_seed(&self, related: Vec<Track>) {
        let mut st = self.inner.lock();
        if let Some(cur) = st.track.clone() {
            let mut queue = Vec::with_capacity(related.len() + 1);
            queue.push(cur);
            queue.extend(related);
            st.queue = queue;
            st.index = 0;
        }
        st.radio = true;
    }

    /// Дополняет очередь похожими треками и запускает следующий.
    async fn radio_next(inner: &Arc<Inner>, seed: u64) -> Option<Track> {
        let sc = inner.sc.read().await.clone();
        let related = match sc.related(seed, 20).await {
            Ok(t) => t,
            Err(e) => {
                warn!("волна: похожие для {seed}: {e}");
                return None;
            }
        };
        let mut added = 0usize;
        {
            let mut st = inner.lock();
            for t in related {
                if !t.streamable {
                    continue;
                }
                if st.queue.iter().any(|q| q.id == t.id) {
                    continue;
                }
                st.queue.push(t);
                added += 1;
                if added >= 15 {
                    break;
                }
            }
            // Не даём очереди расти бесконечно: срезаем давно проигранное.
            if st.queue.len() > 300 {
                let drop = st.index.saturating_sub(50);
                if drop > 0 {
                    st.queue.drain(0..drop);
                    st.index -= drop;
                }
            }
        }
        if added == 0 {
            return None;
        }
        advance_queue(inner)
    }

    pub fn pause(&self) -> Result<(), String> {
        let pid = {
            let mut st = self.inner.lock();
            if st.status != Status::Playing {
                return Ok(());
            }
            st.status = Status::Paused;
            st.pacat_pid
        };
        self.inner.set_playing(false);
        if let Some(pid) = pid {
            signal(pid, "STOP")?;
        }
        Ok(())
    }

    pub fn resume(&self) -> Result<(), String> {
        let pid = {
            let mut st = self.inner.lock();
            if st.status != Status::Paused {
                return Ok(());
            }
            st.status = Status::Playing;
            st.pacat_pid
        };
        self.inner.set_playing(true);
        if let Some(pid) = pid {
            signal(pid, "CONT")?;
        }
        Ok(())
    }

    pub fn toggle(&self) -> Result<(), String> {
        let status = self.inner.lock().status;
        match status {
            Status::Playing => self.pause(),
            Status::Paused => self.resume(),
            Status::Idle => Ok(()),
        }
    }

    pub fn stop(&self) {
        {
            let mut st = self.inner.lock();
            st.status = Status::Idle;
            st.track = None;
            st.queue.clear();
            st.index = 0;
            st.position_ms = 0;
            st.duration_ms = 0;
            st.error = None;
        }
        self.inner.set_playing(false);
        self.kill_audio();
        let _ = self.inner.send(Cmd::Stop);
    }

    pub fn seek(&self, position_ms: u64) -> Result<(), String> {
        let (target, duration) = {
            let st = self.inner.lock();
            if st.track.is_none() {
                return Err("сейчас ничего не играет".into());
            }
            (position_ms, st.duration_ms)
        };
        let target = target.min(duration.saturating_sub(1000)).min(duration);
        {
            let mut st = self.inner.lock();
            st.position_ms = target;
            st.status = Status::Playing;
            st.error = None;
        }
        self.kill_audio();
        self.inner.send(Cmd::Seek(target))
    }

    pub fn next(&self) -> Result<(), String> {
        let pick = {
            let mut st = self.inner.lock();
            if st.queue.is_empty() {
                return Err("очередь пуста".into());
            }
            let ni = st.index + 1;
            if ni >= st.queue.len() {
                None
            } else {
                st.index = ni;
                let t = st.queue[ni].clone();
                st.track = Some(t.clone());
                st.duration_ms = t.duration;
                st.position_ms = 0;
                st.status = Status::Playing;
                st.error = None;
                Some(t)
            }
        };
        match pick {
            Some(t) => {
                self.kill_audio();
                self.inner.send(Cmd::Play(t, 0))
            }
            None => {
                self.stop();
                Ok(())
            }
        }
    }

    pub fn prev(&self) -> Result<(), String> {
        let pick = {
            let mut st = self.inner.lock();
            if st.queue.is_empty() {
                return Err("очередь пуста".into());
            }
            let ni = st.index.saturating_sub(1);
            st.index = ni;
            let t = st.queue[ni].clone();
            st.track = Some(t.clone());
            st.duration_ms = t.duration;
            st.position_ms = 0;
            st.status = Status::Playing;
            st.error = None;
            t
        };
        self.kill_audio();
        self.inner.send(Cmd::Play(pick, 0))
    }

    pub fn set_volume(&self, level: u8) {
        self.inner.lock().volume = level.min(100);
    }

    pub fn queue(&self) -> (Vec<TrackDto>, usize) {
        let st = self.inner.lock();
        (st.queue.iter().map(|t| t.dto()).collect(), st.index)
    }

    /// Добавить треки в конец (`next = false`) или сразу после текущего.
    pub fn add_tracks(&self, tracks: Vec<Track>, next: bool) -> Result<(), String> {
        if tracks.is_empty() {
            return Err("нет треков".into());
        }
        let start = {
            let mut st = self.inner.lock();
            if st.queue.is_empty() || st.track.is_none() {
                Some(tracks)
            } else {
                let at = if next {
                    (st.index + 1).min(st.queue.len())
                } else {
                    st.queue.len()
                };
                for (offset, track) in tracks.into_iter().enumerate() {
                    st.queue.insert(at + offset, track);
                }
                None
            }
        };
        match start {
            Some(tracks) => self.play_queue(tracks),
            None => Ok(()),
        }
    }

    pub fn remove_track(&self, index: usize) -> Result<(), String> {
        let action = {
            let mut st = self.inner.lock();
            if index >= st.queue.len() {
                return Err("нет такого индекса".into());
            }
            st.queue.remove(index);
            if st.queue.is_empty() {
                Some(None)
            } else if index < st.index {
                st.index -= 1;
                None
            } else if index == st.index {
                if st.index >= st.queue.len() {
                    st.index = st.queue.len() - 1;
                }
                let track = st.queue[st.index].clone();
                st.track = Some(track.clone());
                st.duration_ms = track.duration;
                st.position_ms = 0;
                st.status = Status::Playing;
                st.error = None;
                Some(Some(track))
            } else {
                None
            }
        };
        match action {
            Some(None) => {
                self.stop();
                Ok(())
            }
            Some(Some(track)) => {
                self.kill_audio();
                self.inner.send(Cmd::Play(track, 0))
            }
            None => Ok(()),
        }
    }

    pub fn move_track(&self, from: usize, to: usize) -> Result<(), String> {
        let mut st = self.inner.lock();
        let len = st.queue.len();
        if from >= len || to >= len {
            return Err("нет такого индекса".into());
        }
        if from == to {
            return Ok(());
        }
        let current = st.index;
        let track = st.queue.remove(from);
        st.queue.insert(to, track);
        st.index = if current == from {
            to
        } else if from < current && to >= current {
            current - 1
        } else if from > current && to <= current {
            current + 1
        } else {
            current
        };
        Ok(())
    }

    pub fn jump(&self, index: usize) -> Result<(), String> {
        let track = {
            let mut st = self.inner.lock();
            if index >= st.queue.len() {
                return Err("нет такого индекса".into());
            }
            let track = st.queue[index].clone();
            st.index = index;
            st.track = Some(track.clone());
            st.duration_ms = track.duration;
            st.position_ms = 0;
            st.status = Status::Playing;
            st.error = None;
            track
        };
        self.kill_audio();
        self.inner.send(Cmd::Play(track, 0))
    }

    /// Перемешивает только то, что ещё впереди; текущий трек остаётся.
    pub fn shuffle_upcoming(&self) -> Result<(), String> {
        let mut st = self.inner.lock();
        let start = (st.index + 1).min(st.queue.len());
        if st.queue.len().saturating_sub(start) < 2 {
            return Ok(());
        }
        let mut seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15)
            | 1;
        let mut rand = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let len = st.queue.len();
        for i in (start + 1..len).rev() {
            let j = start + (rand() as usize) % (i - start + 1);
            st.queue.swap(i, j);
        }
        Ok(())
    }

    pub fn set_duck_level(&self, level: u8) {
        self.inner.lock().duck_level = level.min(100);
    }

    fn kill_audio(&self) {
        let pid = self.inner.lock().pacat_pid.take();
        if let Some(pid) = pid {
            let _ = Command::new("kill")
                .args(["-9", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn signal(pid: u32, sig: &str) -> Result<(), String> {
    let out = Command::new("kill")
        .args([&format!("-{sig}"), &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("kill -{sig}: {e}"))?;
    if out.success() {
        Ok(())
    } else {
        Err(format!("kill -{sig} {pid} не сработал"))
    }
}

enum Outcome {
    Finished,
    Interrupted,
    Expired,
    Failed(String),
}

async fn run(inner: Arc<Inner>, mut rx: mpsc::Receiver<Cmd>) {
    let mut current: Option<(Track, u64)> = None;
    let mut pending: Option<Cmd> = None;
    let mut retries: u8 = 0;

    loop {
        if current.is_none() && pending.is_none() {
            match rx.recv().await {
                Some(cmd) => pending = Some(cmd),
                None => break,
            }
        }
        if let Some(cmd) = pending.take() {
            match cmd {
                Cmd::Play(t, s) => {
                    current = Some((t, s));
                    retries = 0;
                }
                Cmd::Seek(ms) => {
                    if let Some((t, _)) = current.take() {
                        current = Some((t, ms));
                        retries = 0;
                    }
                }
                Cmd::Stop => {
                    current = None;
                    retries = 0;
                }
                Cmd::Shutdown => break,
            }
        }
        let Some((track, start)) = current.take() else {
            continue;
        };

        match play_track(&inner, &track, start, &mut rx, &mut pending).await {
            Outcome::Finished => {
                retries = 0;
                let next = match advance_queue(&inner) {
                    Some(t) => Some(t),
                    None => {
                        let (radio, seed) = {
                            let st = inner.lock();
                            (st.radio, st.track.as_ref().map(|t| t.id))
                        };
                        match (radio, seed) {
                            (true, Some(id)) => match Player::radio_next(&inner, id).await {
                                Some(t) => Some(t),
                                None => None,
                            },
                            _ => None,
                        }
                    }
                };
                match next {
                    Some(t) => current = Some((t, 0)),
                    None => {
                        inner.set_playing(false);
                        let mut st = inner.lock();
                        st.status = Status::Idle;
                        st.position_ms = 0;
                        st.pacat_pid = None;
                    }
                }
            }
            Outcome::Interrupted => {
                retries = 0;
                // Если воркер проснулся от seek — вернуть трек в работу.
                // Любую другую команду (Stop/Play) обрабатывает внешний цикл:
                // take() здесь её бы просто потерял и перезапустил старый трек.
                match pending.as_ref() {
                    Some(Cmd::Seek(ms)) => {
                        let ms = *ms;
                        pending = None;
                        current = Some((track.clone(), ms));
                    }
                    Some(_) => {}
                    None => {
                        // Прервали без команды (например, pacat умер) — продолжаем с позиции.
                        let pos = inner.lock().position_ms;
                        current = Some((track.clone(), pos));
                    }
                }
            }
            Outcome::Expired => {
                if retries < 1 {
                    retries += 1;
                    let pos = inner.lock().position_ms;
                    warn!("подписанный URL истёк — перезапуск с {pos} мс");
                    current = Some((track, pos));
                } else {
                    fail(&inner, "поток истёк, повтори воспроизведение");
                }
            }
            Outcome::Failed(e) => fail(&inner, &e),
        }
    }
}

fn fail(inner: &Inner, msg: &str) {
    warn!("плеер: {msg}");
    inner.set_playing(false);
    let mut st = inner.lock();
    st.status = Status::Idle;
    st.error = Some(msg.to_string());
    st.pacat_pid = None;
}

fn advance_queue(inner: &Inner) -> Option<Track> {
    let mut st = inner.lock();
    let ni = st.index + 1;
    if ni < st.queue.len() {
        let t = st.queue[ni].clone();
        st.index = ni;
        st.track = Some(t.clone());
        st.duration_ms = t.duration;
        st.position_ms = 0;
        st.status = Status::Playing;
        st.error = None;
        Some(t)
    } else {
        None
    }
}

fn classify_fetch(e: ScError) -> Outcome {
    match e {
        ScError::Api(403, _) | ScError::Api(410, _) => Outcome::Expired,
        other => Outcome::Failed(other.to_string()),
    }
}

async fn play_track(
    inner: &Arc<Inner>,
    track_ref: &Track,
    start_ms: u64,
    rx: &mut mpsc::Receiver<Cmd>,
    pending: &mut Option<Cmd>,
) -> Outcome {
    let sc = inner.sc.read().await.clone();
    inner.set_playing(true);
    // В очередь можно ставить «лёгкие» треки (id + метаданные, без media):
    // полный объект с транскодингами дотягиваем только перед воспроизведением.
    let track = if track_ref.media.is_none() {
        match sc.track(track_ref.id).await {
            Ok(t) => t,
            Err(e) => {
                return Outcome::Failed(format!("не удалось получить трек: {e}"));
            }
        }
    } else {
        track_ref.clone()
    };
    {
        let mut st = inner.lock();
        st.status = Status::Playing;
        st.position_ms = start_ms;
        st.duration_ms = track.duration;
        st.error = None;
    }

    let src = match sc.stream_source(&track).await {
        Ok(s) => s,
        Err(e) => {
            return match e {
                ScError::NotStreamable(msg) => Outcome::Failed(msg),
                ScError::Unauthorized => Outcome::Failed("нужна авторизация SoundCloud".into()),
                other => Outcome::Failed(other.to_string()),
            }
        }
    };
    if src.protocol != "hls" {
        return Outcome::Failed(format!(
            "формат '{}' пока не поддержан (только HLS/AAC)",
            src.protocol
        ));
    }
    info!(
        "источник: {} / {} для '{}'",
        src.preset, src.protocol, track.title
    );

    let text = match sc.fetch_text(&src.url).await {
        Ok(t) => t,
        Err(e) => return classify_fetch(e),
    };
    let playlist = match Playlist::parse(&text) {
        Ok(p) => p,
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    let map_url = match playlist.map_url.clone() {
        Some(u) => u,
        None => return Outcome::Failed("в m3u8 нет EXT-X-MAP".into()),
    };
    let init_bytes = match sc.fetch_bytes(&map_url).await {
        Ok(b) => b,
        Err(e) => return classify_fetch(e),
    };
    let init = match mp4::parse_init(&init_bytes) {
        Ok(i) => i,
        Err(e) => return Outcome::Failed(e.to_string()),
    };
    let mut decoder = match AacStream::new(&init.asc) {
        Ok(d) => d,
        Err(e) => return Outcome::Failed(e.to_string()),
    };

    let start_ms = start_ms.min(playlist.total_ms.saturating_sub(1));
    let start_index = playlist.index_at(start_ms);

    let mut child = match spawn_pacat(decoder.sample_rate(), decoder.channels()) {
        Ok(c) => c,
        Err(e) => return Outcome::Failed(e),
    };
    let pid = child.id();
    let mut stdin = match child.stdin.take() {
        Some(s) => s,
        None => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Outcome::Failed("pacat без stdin".into());
        }
    };
    inner.lock().pacat_pid = pid;
    info!(
        "pacat pid {:?}: {} Гц, {} кан.",
        pid,
        decoder.sample_rate(),
        decoder.channels()
    );

    let timescale = init.timescale.max(1) as u64;
    let mut fetch_next: Option<tokio::task::JoinHandle<Result<Vec<u8>, ScError>>> = Some({
        let sc = sc.clone();
        let url = playlist.segments[start_index].url.clone();
        tokio::spawn(async move { sc.fetch_bytes(&url).await })
    });

    for idx in start_index..playlist.segments.len() {
        let job = match fetch_next.take() {
            Some(j) => j,
            None => {
                let sc = sc.clone();
                let url = playlist.segments[idx].url.clone();
                tokio::spawn(async move { sc.fetch_bytes(&url).await })
            }
        };
        let data = match job.await {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                drop(stdin);
                return stop_child(child, inner, classify_fetch(e)).await;
            }
            Err(e) => {
                drop(stdin);
                return stop_child(
                    child,
                    inner,
                    Outcome::Failed(format!("загрузка сегмента: {e}")),
                )
                .await;
            }
        };
        if idx + 1 < playlist.segments.len() {
            let sc = sc.clone();
            let url = playlist.segments[idx + 1].url.clone();
            fetch_next = Some(tokio::spawn(async move { sc.fetch_bytes(&url).await }));
        }

        let seg = &playlist.segments[idx];
        let parsed = match mp4::parse_segment(&data) {
            Ok(p) => p,
            Err(e) => {
                drop(stdin);
                return stop_child(child, inner, Outcome::Failed(e.to_string())).await;
            }
        };

        let mut consumed_ticks: u64 = 0;
        for sample in &parsed.samples {
            let frame_start_ticks = consumed_ticks;
            let frame_end_ticks = frame_start_ticks + sample.duration as u64;
            let frame_end_ms = seg.start_ms + frame_end_ticks * 1000 / timescale;
            consumed_ticks = frame_end_ticks;
            if frame_end_ms <= start_ms {
                continue; // догоняем точку seek
            }

            if let Ok(cmd) = rx.try_recv() {
                *pending = Some(cmd);
                drop(stdin);
                return stop_child(child, inner, Outcome::Interrupted).await;
            }

            let pcm = match decoder.decode_frame(&data[sample.offset..sample.offset + sample.size])
            {
                Ok(p) => p,
                Err(e) => {
                    drop(stdin);
                    return stop_child(child, inner, Outcome::Failed(e.to_string())).await;
                }
            };
            let (base_volume, duck_level) = {
                let st = inner.lock();
                (st.volume, st.duck_level)
            };
            let volume = {
                let duck = match inner.marusya.state() {
                    crate::marusya::State::Listening | crate::marusya::State::Thinking => true,
                    crate::marusya::State::Speaking => !crate::tts::muting(),
                    crate::marusya::State::Idle => false,
                };
                if duck {
                    (base_volume as u16 * duck_level as u16 / 100) as u8
                } else {
                    base_volume
                }
            };
            inner
                .light
                .feed(&pcm, decoder.channels(), decoder.sample_rate(), volume);
            inner
                .display
                .feed(&pcm, decoder.channels(), decoder.sample_rate(), volume);
            let bytes = pcm_bytes(&pcm, volume);

            enum Step {
                Written,
                Cmd(Option<Cmd>),
                WriteErr(std::io::Error),
            }
            let step = tokio::select! {
                res = stdin.write_all(&bytes) => match res {
                    Ok(()) => Step::Written,
                    Err(e) => Step::WriteErr(e),
                },
                cmd = rx.recv() => Step::Cmd(cmd),
            };

            match step {
                Step::Written => {
                    let mut st = inner.lock();
                    if st.status == Status::Playing {
                        st.position_ms = frame_end_ms;
                    }
                }
                Step::Cmd(cmd) => {
                    *pending = cmd;
                    drop(stdin);
                    return stop_child(child, inner, Outcome::Interrupted).await;
                }
                Step::WriteErr(e) => {
                    drop(stdin);
                    // Гонка: обработчик уже убил pacat и вот-вот пришлёт команду.
                    match tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
                        Ok(Some(cmd)) => {
                            *pending = Some(cmd);
                            return stop_child(child, inner, Outcome::Interrupted).await;
                        }
                        Ok(None) => {
                            return stop_child(
                                child,
                                inner,
                                Outcome::Failed("канал команд закрыт".into()),
                            )
                            .await
                        }
                        Err(_) => {
                            return stop_child(child, inner, Outcome::Failed(format!("pacat: {e}")))
                                .await
                        }
                    }
                }
            }
        }
    }

    // Конец плейлиста: закрыть stdin и дождаться pacat (обязательный wait).
    drop(stdin);
    let _ = child.wait().await;
    inner.lock().pacat_pid = None;
    info!("трек закончился: {}", track.title);
    Outcome::Finished
}

async fn stop_child(mut child: Child, inner: &Inner, outcome: Outcome) -> Outcome {
    let _ = child.start_kill();
    let _ = child.wait().await;
    inner.lock().pacat_pid = None;
    outcome
}

fn pcm_bytes(pcm: &[i16], volume: u8) -> Vec<u8> {
    let v = volume.min(100) as i32;
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for &s in pcm {
        let x = ((s as i32 * v) / 100) as i16;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

fn spawn_pacat(rate: u32, channels: u8) -> Result<Child, String> {
    let mut cmd = TokioCommand::new("pacat");
    if let Some(server) = audio::pulse_server() {
        cmd.env("PULSE_SERVER", server);
    }
    cmd.env("PULSE_COOKIE", "/root/.config/pulse/cookie");
    let channels = if channels == 1 { 1 } else { 2 };
    cmd.arg("--raw")
        .arg("--format=s16le")
        .arg(format!("--rate={rate}"))
        .arg(format!("--channels={channels}"))
        .arg("--device=master")
        .arg("--latency-msec=200")
        .arg("--client-name=capsule-soundcloud")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    cmd.spawn().map_err(|e| format!("не запустить pacat: {e}"))
}
