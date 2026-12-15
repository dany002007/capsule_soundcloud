//! Пассивный голосовой ввод для VK Капсулы.
//!
//! Штатный `voice-agent` пишет финальный `OnResponseComplete` в syslog-кольцо
//! BusyBox. Мы подключаемся к этому System V-сегменту **только на чтение**,
//! начинаем с текущего tail (старые фразы не повторяются) и реагируем на
//! специальный префикс «команда soundcloud …». Сам voice-agent, микрофон и
//! сокеты не трогаем.
//!
//! Сценарии:
//!   «Маруся, команда soundcloud включи мои лайки»
//!   «Маруся, команда soundcloud spectral tease»
//!   «Маруся, команда soundcloud» → пауза → «лайки»

use std::collections::VecDeque;
use std::io;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::{debug, info, warn};

use crate::marusya::Gate;
use crate::sc::models::Track;
use crate::sc::{Mode, ScClient, ScError};
use crate::tts;
use crate::web::AppState;

/// BusyBox `CONFIG_FEATURE_IPC_SYSLOG_BUFFER` key ("GENA").
const SHM_KEY: libc::key_t = 0x414e4547;
/// `struct shbuf_ds { int32 size; int32 tail; char data[]; }`.
const HEADER_SIZE: usize = 8;
const MAX_SEGMENT: usize = 64 * 1024 * 1024;
const MAX_RECORD: usize = 512 * 1024;
const POLL: Duration = Duration::from_millis(100);
const RECHECK_SEGMENT: Duration = Duration::from_secs(30);
/// Не выполняем команду, пока Маруся ещё слушает: минимум и максимум ожидания.
const MIN_WAIT: Duration = Duration::from_secs(3);
const TIMEOUT: Duration = Duration::from_secs(20);
const MARKER: &[u8] = b"OnResponseComplete ";

#[derive(Debug, Clone, PartialEq, Eq)]
enum VoiceCmd {
    Play(String),
    Likes,
    Pause,
    Resume,
    Toggle,
    Next,
    Prev,
    Stop,
    Default,
}

#[derive(Debug, Clone)]
struct Pending {
    /// `None` — ждём отдельную фразу после «команда soundcloud».
    command: Option<String>,
    at: Instant,
}

#[derive(Debug, PartialEq, Eq)]
struct Response {
    qid: String,
    text: Option<String>,
    skill: Option<String>,
    intent: String,
    commands: Vec<String>,
    controls: Vec<String>,
    /// Текст TTS-команд: по нему ловим «уведомление о подписке».
    tts_text: String,
}

pub fn start(state: Arc<AppState>, marusya: Arc<Gate>) {
    let handle = tokio::runtime::Handle::current();
    let spawned = std::thread::Builder::new()
        .name("voice-shm".into())
        .spawn(move || {
            let mut last_error = String::new();
            loop {
                match Segment::attach() {
                    Ok(segment) => {
                        info!("voice: syslog SHM подключён ({} байт)", segment.data_len);
                        last_error.clear();
                        if let Err(e) = follow(&segment, &state, &handle, &marusya) {
                            let msg = e.to_string();
                            if msg != last_error {
                                warn!("voice: {msg}; переподключаюсь");
                                last_error = msg;
                            }
                        }
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if msg != last_error {
                            debug!("voice: syslog SHM недоступен ({msg}), жду");
                            last_error = msg;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(3));
            }
        });
    if let Err(e) = spawned {
        warn!("voice: не удалось запустить поток: {e}");
    }
}

fn follow(
    segment: &Segment,
    state: &Arc<AppState>,
    handle: &tokio::runtime::Handle,
    marusya: &Arc<Gate>,
) -> io::Result<()> {
    let tail = segment.tail()?;
    let mut cursor = RingCursor::new(segment.declared_size()?, tail)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid syslog cursor"))?;
    let mut seen = VecDeque::new();
    let mut pending: Option<Pending> = None;
    let mut checked = Instant::now();
    loop {
        let tail = segment.tail()?;
        let records = cursor
            .records(tail, |at| segment.byte(at))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid syslog cursor"))?;
        for record in records {
            let text = String::from_utf8_lossy(&record);
            marusya.observe(&text);
            if let Some(at) = find_subslice(&record, MARKER) {
                // Длинные ответы (VK Music/подписка) syslog может обрезать, и
                // JSON не разберётся. Для глушения уведомления достаточно
                // ключевого слова в сырой записи.
                let lower = text.to_lowercase().replace('ё', "е");
                if lower.contains("подписк")
                    || lower.contains("subscription")
                    || lower.contains("оформ")
                {
                    if config_flag(state, |c| c.mute_marusya) {
                        info!("voice: глушу уведомление о подписке (raw)");
                        tts::mute_for(20);
                    }
                }
                handle_response(
                    &record[at + MARKER.len()..],
                    state,
                    handle,
                    marusya,
                    &mut seen,
                    &mut pending,
                );
            }
        }
        if checked.elapsed() >= RECHECK_SEGMENT {
            if Segment::current_id()? != segment.id {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "syslog SHM пересоздан",
                ));
            }
            checked = Instant::now();
        }
        std::thread::sleep(POLL);
    }
}

fn handle_response(
    json: &[u8],
    state: &Arc<AppState>,
    handle: &tokio::runtime::Handle,
    marusya: &Arc<Gate>,
    seen: &mut VecDeque<String>,
    pending: &mut Option<Pending>,
) {
    let Some(response) = parse_response(json) else {
        info!(
            "voice: не разобрал OnResponseComplete ({} байт, возможно обрезан syslog)",
            json.len()
        );
        return;
    };
    if seen.contains(&response.qid) {
        return;
    }
    seen.push_back(response.qid.clone());
    if seen.len() > 64 {
        seen.pop_front();
    }

    marusya.note_response(
        response.commands.iter().any(|c| c == "listen"),
        response.commands.iter().any(|c| c == "tts"),
    );

    let text = response
        .text
        .as_deref()
        .map(normalize_phrase)
        .filter(|s| !s.is_empty());
    let custom = text.as_deref().and_then(strip_custom_prefix);

    // Штатные «пауза/следующий/предыдущий» приходят как controls.*.
    // Если играет наш плеер — забираем их себе.
    if handle_transport(&response, state) {
        return;
    }

    if let Some(t) = text.as_deref() {
        if t.contains("команд") || t.contains("саунд") || t.contains("sound") {
            info!(
                "voice: фраза: {:?} (skill={:?}, intent={})",
                t, response.skill, response.intent
            );
        }
    }

    debug!(
        "voice: qid={} skill={:?} intent={} text={:?} cmds={:?} controls={:?} tts={:?}",
        response.qid,
        response.skill,
        response.intent,
        text,
        response.commands,
        response.controls,
        response.tts_text
    );

    let mute = config_flag(state, |c| c.mute_marusya);
    let direct = config_flag(state, |c| c.voice_direct);
    if mute && is_subscription_tts(&response.tts_text) {
        info!(
            "voice: глушу уведомление о подписке ({:?})",
            response.tts_text.chars().take(160).collect::<String>()
        );
        tts::mute_for(20);
    }

    if let Some(p) = pending.as_mut() {
        if p.at.elapsed() > TIMEOUT {
            info!("voice: время ожидания команды истекло");
            *pending = None;
        }
    }

    if pending.is_some() {
        if custom.is_some() {
            // Новый «команда soundcloud …» заменяет предыдущий.
            *pending = None;
        } else {
            let Some(p) = pending.as_mut() else {
                return;
            };
            if cancels(&response) {
                info!("voice: команда отменена");
                *pending = None;
                return;
            }
            if p.command.is_none() {
                // Ждём отдельную фразу после «команда soundcloud».
                if let Some(t) = text.as_deref() {
                    if looks_like_command(t) && safe_follow_up(&response) {
                        info!("voice: услышал после «команда soundcloud»: «{t}»");
                        dispatch(t, state, handle);
                        *pending = None;
                        return;
                    }
                }
                if terminal(&response) && p.at.elapsed() >= Duration::from_secs(1) {
                    info!("voice: фразу после «команда soundcloud» не дождался");
                    *pending = None;
                }
                return;
            }

            let command = p.command.clone().unwrap_or_default();
            if keeps_listening(&response) {
                return;
            }
            if p.at.elapsed() >= MIN_WAIT && p.at.elapsed() <= TIMEOUT && terminal(&response) {
                info!("voice: Маруся замолчала, выполняю «{command}»");
                dispatch(&command, state, handle);
                *pending = None;
            } else if p.at.elapsed() >= MIN_WAIT {
                info!("voice: команда отменена другим действием Маруси");
                *pending = None;
            }
            return;
        }
    }

    let Some(raw) = custom else {
        if direct {
            if let Some(raw) = direct_candidate(text.as_deref(), &response) {
                info!(
                    "voice: прямая команда «{raw}» (skill={:?}, intent={})",
                    response.skill, response.intent
                );
                dispatch(&raw, state, handle);
            }
        }
        return;
    };
    if !takeover_ok(&response) {
        info!(
            "voice: Маруся ответила иначе (skill={:?}, intent={}), не забираю фразу",
            response.skill, response.intent
        );
        return;
    }
    let listening = keeps_listening(&response);
    if raw.is_empty() {
        if !listening {
            warn!("voice: Маруся не ждёт продолжения — скажи команду одной фразой");
            return;
        }
        info!("voice: жду фразу после «команда soundcloud»");
        *pending = Some(Pending {
            command: None,
            at: Instant::now(),
        });
    } else if raw.len() <= 400 {
        if listening {
            // Маруся ещё слушает: дождёмся терминального ответа, чтобы её
            // собственный голос не попал в микрофон вместе с музыкой.
            info!("voice: услышал «{raw}», жду пока Маруся договорит");
            *pending = Some(Pending {
                command: Some(raw),
                at: Instant::now(),
            });
        } else {
            info!("voice: выполняю сразу «{raw}»");
            dispatch(&raw, state, handle);
        }
    } else {
        warn!("voice: слишком длинная команда");
    }
}

fn dispatch(command: &str, state: &Arc<AppState>, handle: &tokio::runtime::Handle) {
    let Some(cmd) = parse_command(command) else {
        warn!("voice: не понял «{command}»");
        return;
    };
    info!("voice: выполняю {cmd:?}");
    let st = state.clone();
    handle.spawn(async move {
        if let Err(e) = execute(&st, cmd).await {
            warn!("voice: ошибка выполнения: {e}");
        }
    });
}

async fn execute(state: &AppState, cmd: VoiceCmd) -> Result<(), String> {
    match cmd {
        VoiceCmd::Pause => state.player.pause(),
        VoiceCmd::Resume => state.player.resume(),
        VoiceCmd::Toggle => state.player.toggle(),
        VoiceCmd::Next => state.player.next(),
        VoiceCmd::Prev => state.player.prev(),
        VoiceCmd::Stop => {
            state.player.stop();
            Ok(())
        }
        VoiceCmd::Likes => play_likes(state).await,
        VoiceCmd::Play(query) => play_query(state, &query).await,
        VoiceCmd::Default => {
            let snap = state.player.snapshot();
            if snap.state == crate::player::Status::Paused {
                state.player.resume()
            } else if snap.state == crate::player::Status::Playing {
                Ok(())
            } else {
                play_likes(state).await
            }
        }
    }
}

async fn play_likes(state: &AppState) -> Result<(), String> {
    let sc = state.sc.read().await.clone();
    let tracks = library_tracks(state, &sc).await.map_err(sc_err)?;
    if tracks.is_empty() {
        return Err("лайков не найдено".into());
    }
    info!("voice: ставлю лайки ({} треков)", tracks.len());
    state.player.play_queue(tracks)
}

async fn play_query(state: &AppState, query: &str) -> Result<(), String> {
    let sc = state.sc.read().await.clone();
    let tracks = sc.search(query).await.map_err(sc_err)?;
    let track: Track = tracks
        .into_iter()
        .find(|t| t.streamable)
        .ok_or_else(|| format!("не нашёл трек «{query}»"))?;
    info!("voice: играю «{} — {}»", track.title, track.permalink_url);
    state.player.play_queue(vec![track])
}

async fn library_tracks(state: &AppState, sc: &ScClient) -> Result<Vec<Track>, ScError> {
    let user = if sc.mode() == Mode::Token {
        sc.me().await?
    } else {
        let permalink = state.config.read().await.user_permalink.clone();
        sc.user_by_permalink(&permalink).await?
    };
    sc.likes(user.id).await
}

fn sc_err(e: ScError) -> String {
    e.to_string()
}

// ---------------------------------------------------------------------------
// Разбор фраз

const PREFIXES: &[&str] = &[
    "команда soundcloud",
    "команда sound cloud",
    "команда саундклауд",
    "команда саунд клауд",
    "команда саундклауде",
    "команда саундклауда",
    "команда саундклоуд",
    "команда сандклауд",
    "команда санд клауд",
    "команда сонгклауд",
    "команда сонг клауд",
    "команда саунд я",
    "команда саундия",
    "команда саундя",
    "команда soundya",
    "команда sound рождения",
    "команда саунд рождения",
];

const COMMAND_WORDS: &[&str] = &[
    "включи",
    "включить",
    "поставь",
    "сыграй",
    "запусти",
    "найди",
    "играй",
    "вруби",
    "лайк",
    "мои лайки",
    "мой плейлист",
    "плейлист",
    "трек",
    "песню",
    "следующ",
    "предыдущ",
    "пауза",
    "продолж",
    "стоп",
    "останови",
    "переключи",
    "дальше",
    "назад",
    "саундклауд",
    "soundcloud",
    "музыку",
    "громкость",
];

fn config_flag(state: &AppState, f: impl Fn(&crate::config::Config) -> bool) -> bool {
    state.config.try_read().map(|cfg| f(&cfg)).unwrap_or(true)
}

fn handle_transport(response: &Response, state: &AppState) -> bool {
    if response.skill.as_deref() != Some("controls") {
        return false;
    }
    if state.player.snapshot().track.is_none() {
        return false;
    }
    let result = match response.intent.as_str() {
        "controls.next" => Some(state.player.next()),
        "controls.previous" | "controls.prev" => Some(state.player.prev()),
        "controls.pause" => Some(state.player.pause()),
        "controls.play" | "controls.resume" => Some(state.player.resume()),
        "controls.stop" => {
            state.player.stop();
            Some(Ok(()))
        }
        _ => None,
    };
    match result {
        Some(Ok(())) => {
            info!("voice: транспорт {}", response.intent);
            true
        }
        Some(Err(e)) => {
            warn!("voice: транспорт {}: {e}", response.intent);
            true
        }
        None => false,
    }
}

fn is_subscription_tts(text: &str) -> bool {
    let t = text.to_lowercase().replace('ё', "е");
    [
        "подписк",
        "subscription",
        "оформ",
        "пробн",
        "премиум",
        "vk music",
        "вк музыка",
    ]
    .iter()
    .any(|needle| t.contains(needle))
}

fn has_play_verb(text: &str) -> bool {
    [
        "включи",
        "включить",
        "поставь",
        "сыграй",
        "запусти",
        "найди",
        "вруби",
        "поиграй",
        "играй",
    ]
    .iter()
    .any(|verb| text == *verb || text.starts_with(&format!("{verb} ")))
}

fn non_music(text: &str) -> bool {
    [
        "свет",
        "телевизор",
        "телик",
        "тв",
        "проектор",
        "приставк",
        "будильник",
        "таймер",
        "громкость",
        "звонок",
        "блютуз",
        "bluetooth",
        "spotify",
        "спотифай",
        "радио",
        "подкаст",
        "аудиокниг",
        "книгу",
        "сказк",
        "который час",
    ]
    .iter()
    .any(|word| text.contains(word))
}

fn strip_service_words(text: &str) -> String {
    let mut s = format!(" {text} ");
    for phrase in [
        " в саундклауде ",
        " на саундклауде ",
        " в soundcloud ",
        " на soundcloud ",
        " саундклауде ",
        " саундклауда ",
        " саундклауд ",
        " soundcloud ",
    ] {
        s = s.replace(phrase, " ");
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Маруся не смогла включить сама (нет подписки/не нашла) — можно забрать фразу.
fn direct_safe(response: &Response) -> bool {
    if response.skill.as_deref() == Some("smarthouse") || response.intent.starts_with("smarthouse.")
    {
        return false;
    }
    if !speech_only(response) {
        return false;
    }
    let music = response.skill.as_deref() == Some("music") || response.intent.starts_with("music.");
    if music {
        let intent = response.intent.to_ascii_lowercase();
        return intent.contains("ambiguous")
            || intent.contains("unavailable")
            || intent.contains("not_available")
            || intent.contains("not_found")
            || intent.contains("subscription")
            || is_subscription_tts(&response.tts_text);
    }
    matches!(
        response.skill.as_deref(),
        Some("unknown" | "smalltalk") | None
    ) && (response.intent.starts_with("unknown.") || response.intent.starts_with("smalltalk."))
}

/// Прямая команда без «команда soundcloud», если stock-агент её не выполнил.
fn direct_candidate(text: Option<&str>, response: &Response) -> Option<String> {
    let text = text?;
    if strip_custom_prefix(text).is_some() || !direct_safe(response) {
        return None;
    }
    let text = normalize_phrase(text);
    if text.is_empty() {
        return None;
    }
    if text.contains("саундклауд") || text.contains("soundcloud") {
        let cleaned = strip_service_words(&text);
        return Some(if cleaned.is_empty() {
            "включи саундклауд".into()
        } else {
            cleaned
        });
    }
    if text.contains("лайк")
        && (has_play_verb(&text)
            || matches!(
                text.as_str(),
                "лайки" | "мои лайки" | "любимые треки" | "мои треки"
            ))
    {
        return Some("включи мои лайки".into());
    }
    if has_play_verb(&text) && !non_music(&text) {
        return Some(text);
    }
    None
}

fn normalize_phrase(text: &str) -> String {
    let lowered = text.to_lowercase().replace('ё', "е");
    let cleaned: String = lowered
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' {
                c
            } else {
                ' '
            }
        })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_custom_prefix(text: &str) -> Option<String> {
    let mut text = text;
    if let Some(rest) = text.strip_prefix("маруся ") {
        text = rest;
    }
    for base in PREFIXES {
        if text == *base {
            return Some(String::new());
        }
        if let Some(rest) = text.strip_prefix(base) {
            if let Some(rest) = rest.strip_prefix(' ') {
                return Some(rest.trim().to_string());
            }
        }
    }
    // ASR иногда перевирает «саундклауд»/«soundcloud» — ловим по смыслу.
    if let Some(pos) = text.find("команда ") {
        let rest = text[pos + "команда ".len()..].trim();
        for sound in [
            "саундклауд",
            "саунд клауд",
            "soundcloud",
            "sound cloud",
            "скандклауд",
            "сандклауд",
            "санк лауд",
            "сонгклауд",
            "саунд",
            "sound",
        ] {
            if rest == sound {
                return Some(String::new());
            }
            if let Some(after) = rest.strip_prefix(sound) {
                if let Some(after) = after.strip_prefix(' ') {
                    return Some(after.trim().to_string());
                }
            }
        }
    }
    None
}

fn looks_like_command(text: &str) -> bool {
    if text.contains("лайк") {
        return true;
    }
    COMMAND_WORDS.iter().any(|w| {
        text == *w || text.starts_with(&format!("{w} ")) || text.contains(&format!(" {w} "))
    })
}

fn parse_command(text: &str) -> Option<VoiceCmd> {
    let t = normalize_phrase(text);
    if t.is_empty() {
        return None;
    }
    let cmd = match t.as_str() {
        "пауза" | "паузу" | "поставь на паузу" | "приостанови" | "приостанови музыку" => {
            VoiceCmd::Pause
        }
        "продолжи" | "продолжить" | "продолжи музыку" | "играй" | "воспроизведи" => {
            VoiceCmd::Resume
        }
        "переключи" | "переключи трек" | "переключи музыку" => {
            VoiceCmd::Toggle
        }
        "следующий"
        | "следующий трек"
        | "следующую"
        | "дальше"
        | "пропусти"
        | "пропусти трек"
        | "не эту"
        | "другой трек" => VoiceCmd::Next,
        "предыдущий" | "предыдущий трек" | "назад" | "верни" | "верни трек" | "вернись" => {
            VoiceCmd::Prev
        }
        "стоп"
        | "останови"
        | "останови музыку"
        | "выключи"
        | "выключи музыку"
        | "хватит"
        | "выключи саундклауд"
        | "выключи soundcloud" => VoiceCmd::Stop,
        "включи"
        | "включи музыку"
        | "включи саундклауд"
        | "включи soundcloud"
        | "саундклауд"
        | "soundcloud"
        | "музыка"
        | "музыку" => VoiceCmd::Default,
        _ => {
            if t.contains("лайк") {
                return Some(VoiceCmd::Likes);
            }
            let mut q = t.as_str();
            for verb in [
                "включи ",
                "включить ",
                "поставь ",
                "сыграй ",
                "запусти ",
                "найди ",
                "играть ",
                "поиграй ",
                "вруби ",
            ] {
                if let Some(rest) = q.strip_prefix(verb) {
                    q = rest;
                    break;
                }
            }
            for filler in ["мне ", "мои ", "мою ", "мой "] {
                if let Some(rest) = q.strip_prefix(filler) {
                    q = rest;
                }
            }
            for noun in [
                "трек ",
                "песню ",
                "композицию ",
                "музыку ",
                "исполнителя ",
                "плейлист ",
            ] {
                if let Some(rest) = q.strip_prefix(noun) {
                    q = rest;
                    break;
                }
            }
            let q = q.trim();
            if q.is_empty() {
                return Some(VoiceCmd::Default);
            }
            VoiceCmd::Play(q.to_string())
        }
    };
    Some(cmd)
}

// ---------------------------------------------------------------------------
// Безопасность: выполняем только если stock-агент не запустил свою музыку

fn typed_array(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| item.get("type")?.as_str().map(str::to_owned))
        .collect()
}

fn parse_response(json: &[u8]) -> Option<Response> {
    let json = std::str::from_utf8(json).ok()?.trim();
    let value: Value = serde_json::from_str(json).ok()?;
    let result = value.get("result")?;
    let qid = value.get("qid")?.as_str()?.trim();
    if qid.is_empty() {
        return None;
    }
    let text = match result.get("asr_text")? {
        Value::Null => None,
        Value::String(t) => {
            let t = t.trim();
            if t.is_empty() || t.len() > 4096 {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => return None,
    };
    let skill = match result.get("skill")? {
        Value::Null => None,
        Value::String(s) => Some(s.to_string()),
        _ => return None,
    };
    let commands = result.get("commands")?;
    let tts_text = commands
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    (item.get("type")?.as_str()? == "tts")
                        .then(|| item.get("text")?.as_str())
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    Some(Response {
        qid: qid.to_string(),
        text,
        skill,
        intent: result.get("intent")?.as_str()?.to_string(),
        commands: typed_array(commands)?,
        controls: typed_array(result.get("controls")?)?,
        tts_text,
    })
}

fn speech_only(response: &Response) -> bool {
    response.controls.is_empty()
        && response
            .commands
            .iter()
            .all(|k| matches!(k.as_str(), "action_text" | "text" | "tts" | "listen"))
}

/// Ответ Маруси, после которого можно безопасно взять фразу себе: она не
/// запустила свою музыку и не выполнила умный дом, а только говорит/слушает.
fn takeover_ok(response: &Response) -> bool {
    let skill_ok = matches!(
        response.skill.as_deref(),
        Some("unknown" | "smalltalk") | None
    );
    let intent_ok =
        response.intent.starts_with("unknown.") || response.intent.starts_with("smalltalk.");
    let not_stock_music = !(response.skill.as_deref() == Some("music")
        || response.intent.starts_with("music."))
        || response.intent == "music.ambiguous";
    skill_ok && intent_ok && not_stock_music && speech_only(response)
}

fn safe_follow_up(response: &Response) -> bool {
    let not_stock_music = !(response.skill.as_deref() == Some("music")
        || response.intent.starts_with("music."))
        || response.intent == "music.ambiguous";
    speech_only(response) && not_stock_music
}

fn terminal(response: &Response) -> bool {
    response.commands.is_empty() && response.controls.is_empty()
}

fn keeps_listening(response: &Response) -> bool {
    response.commands.iter().any(|k| k == "listen")
}

fn cancels(response: &Response) -> bool {
    let text = response
        .text
        .as_deref()
        .map(normalize_phrase)
        .unwrap_or_default();
    matches!(
        text.as_str(),
        "стоп" | "отмена" | "отмени" | "не надо" | "хватит"
    ) || response
        .controls
        .iter()
        .any(|k| matches!(k.as_str(), "pause_control" | "stop_control"))
}

// ---------------------------------------------------------------------------
// Syslog SHM

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Нам нужны только ответы voice-agent и строки его состояний/анимаций.
fn interesting(record: &[u8]) -> bool {
    find_subslice(record, MARKER).is_some() || find_subslice(record, b"voice-agent").is_some()
}

struct RingCursor {
    size: usize,
    cursor: usize,
    pending: Vec<u8>,
    dropping: bool,
}

impl RingCursor {
    fn new(size: usize, tail: usize) -> Option<Self> {
        (size > 0 && tail < size).then(|| RingCursor {
            size,
            cursor: tail,
            pending: Vec::new(),
            dropping: false,
        })
    }

    fn records(
        &mut self,
        tail: usize,
        mut byte_at: impl FnMut(usize) -> u8,
    ) -> Option<Vec<Vec<u8>>> {
        if tail >= self.size {
            return None;
        }
        let mut records = Vec::new();
        while self.cursor != tail {
            let byte = byte_at(self.cursor);
            self.cursor += 1;
            if self.cursor == self.size {
                self.cursor = 0;
            }
            if byte == 0 {
                if !self.dropping && interesting(&self.pending) {
                    records.push(std::mem::take(&mut self.pending));
                } else {
                    self.pending.clear();
                }
                self.dropping = false;
            } else if !self.dropping {
                if self.pending.len() < MAX_RECORD {
                    self.pending.push(byte);
                } else {
                    self.pending.clear();
                    self.dropping = true;
                }
            }
        }
        Some(records)
    }
}

struct Segment {
    id: libc::c_int,
    base: *const u8,
    segment_len: usize,
    data_len: usize,
}

impl Segment {
    fn current_id() -> io::Result<libc::c_int> {
        let id = unsafe { libc::shmget(SHM_KEY, 0, 0) };
        if id < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(id)
        }
    }

    fn attach() -> io::Result<Self> {
        let id = Self::current_id()?;
        let mut info: libc::shmid_ds = unsafe { std::mem::zeroed() };
        if unsafe { libc::shmctl(id, libc::IPC_STAT, &mut info) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let segment_len = info.shm_segsz as usize;
        if !(HEADER_SIZE + 1..=MAX_SEGMENT).contains(&segment_len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid syslog SHM size",
            ));
        }
        let address = unsafe { libc::shmat(id, ptr::null(), libc::SHM_RDONLY) };
        if address == (-1isize) as *mut libc::c_void {
            return Err(io::Error::last_os_error());
        }
        let base = address.cast::<u8>() as *const u8;
        let declared = unsafe { ptr::read_volatile(base.cast::<i32>()) };
        let data_len = usize::try_from(declared).unwrap_or(0);
        if data_len == 0 || data_len > segment_len - HEADER_SIZE {
            unsafe {
                libc::shmdt(address);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid syslog ring size",
            ));
        }
        Ok(Segment {
            id,
            base,
            segment_len,
            data_len,
        })
    }

    fn declared_size(&self) -> io::Result<usize> {
        let size = unsafe { ptr::read_volatile(self.base.cast::<i32>()) };
        let size = usize::try_from(size).unwrap_or(0);
        if size == self.data_len && size <= self.segment_len - HEADER_SIZE {
            Ok(size)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "syslog ring changed size",
            ))
        }
    }

    fn tail(&self) -> io::Result<usize> {
        let tail = unsafe { ptr::read_volatile(self.base.add(4).cast::<i32>()) };
        usize::try_from(tail)
            .ok()
            .filter(|tail| *tail < self.data_len)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid syslog ring tail"))
    }

    fn byte(&self, at: usize) -> u8 {
        debug_assert!(at < self.data_len);
        unsafe { ptr::read_volatile(self.base.add(HEADER_SIZE + at)) }
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        unsafe {
            libc::shmdt(self.base.cast::<libc::c_void>());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(json: &str) -> Response {
        parse_response(json.as_bytes()).unwrap()
    }

    #[test]
    fn custom_prefix_variants() {
        assert_eq!(
            strip_custom_prefix("команда soundcloud включи мои лайки").as_deref(),
            Some("включи мои лайки")
        );
        assert_eq!(
            strip_custom_prefix(&normalize_phrase(
                "Маруся, команда саундклауд spectral tease"
            ))
            .as_deref(),
            Some("spectral tease")
        );
        assert_eq!(
            strip_custom_prefix("команда soundcloud").as_deref(),
            Some("")
        );
        assert_eq!(strip_custom_prefix("включи мои лайки"), None);
    }

    #[test]
    fn commands_parse() {
        assert_eq!(parse_command("включи мои лайки"), Some(VoiceCmd::Likes));
        assert_eq!(parse_command("лайки"), Some(VoiceCmd::Likes));
        assert_eq!(
            parse_command("поставь spectral tease"),
            Some(VoiceCmd::Play("spectral tease".into()))
        );
        assert_eq!(parse_command("следующий"), Some(VoiceCmd::Next));
        assert_eq!(parse_command("пауза"), Some(VoiceCmd::Pause));
        assert_eq!(parse_command("включи саундклауд"), Some(VoiceCmd::Default));
    }

    #[test]
    fn response_safety() {
        let start = resp(
            r#"{"qid":"q1","result":{"commands":[{"type":"text"},{"type":"tts"},{"type":"listen"}],"controls":[],"skill":"unknown","asr_text":"команда soundcloud мои лайки","intent":"unknown.excuse"}}"#,
        );
        assert!(takeover_ok(&start));
        let music = resp(
            r#"{"qid":"q2","result":{"commands":[{"type":"text"}],"controls":[],"skill":"music","asr_text":"мои лайки","intent":"music.play"}}"#,
        );
        assert!(!takeover_ok(&music));
    }

    #[test]
    fn direct_takeover_only_when_stock_cannot_play() {
        let cant = resp(
            r#"{"qid":"q3","result":{"commands":[{"text":"У вас нет подписки","type":"tts"}],"controls":[],"skill":"music","asr_text":"включи мои лайки","intent":"music.ambiguous"}}"#,
        );
        assert_eq!(
            direct_candidate(Some("включи мои лайки"), &cant).as_deref(),
            Some("включи мои лайки")
        );
        assert_eq!(
            direct_candidate(Some("включи spectral tease в саундклауде"), &cant).as_deref(),
            Some("включи spectral tease")
        );
        assert!(is_subscription_tts(&cant.tts_text));

        let plays = resp(
            r#"{"qid":"q4","result":{"commands":[{"type":"play_control"}],"controls":[],"skill":"music","asr_text":"включи мои лайки","intent":"music.play"}}"#,
        );
        assert!(!direct_safe(&plays));
        assert_eq!(direct_candidate(Some("включи мои лайки"), &plays), None);
    }
}
