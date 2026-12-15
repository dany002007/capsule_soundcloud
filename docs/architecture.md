# Архитектура capsule_soundcloud

## Поток данных

```
браузер ──HTTP/WS──> axum :8090 ──> Player ──> pacat ──> PulseAudio "master" ──> ALSA
                        │              │
                        │              ├── SoundCloud API (guest client_id / OAuth)
                        │              └── HLS m3u8 -> fMP4 demux -> AAC -> PCM
                        ├── Light  (кольцо, sysfs top-led1..36)
                        ├── Display (сегментный экран, sysfs clock-led1..30)
                        └── voice/tts/marusya (syslog voice-agent, PulseAudio)
```

## Модули

- `main.rs` — читает `CAPSULE_CONFIG` или `/data/opt/scplayer/config.json`,
  создаёт `ScClient`, `Player`, `Light`, `Display`, запускает голосовой
  слушатель, TTS-глушилку, HTTP-сервер и graceful shutdown по SIGINT/SIGTERM.
- `config.rs` — `Config` с serde-defaults и атомарная запись JSON (tmp + fsync +
  rename, права `0600`).
- `sc/` — клиент SoundCloud: guest (`client_id` в query) и token
  (`Authorization: OAuth` + `client_id` на `api-v2.soundcloud.com`), refresh на
  `secure.soundcloud.com/oauth/token` с одноразовым `refresh_token`.
- `stream/hls.rs`, `stream/mp4.rs`, `stream/adts.rs`, `stream/decode.rs` —
  разбор HLS-плейлиста, init-сегмента (`esds` → AudioSpecificConfig),
  `moof/traf/trun`, срез `mdat`, декодирование AAC/MP3 через symphonia.
- `bands.rs` — трёхполосный анализ PCM (бас/середина/верх) с автогейном;
  используется кольцом и дисплеем.
- `player.rs` — состояние `Idle/Playing/Paused`, очередь в памяти, воркер
  воспроизведения, `pacat` в sink `master`, пауза через `SIGSTOP`/`SIGCONT`,
  seek/next/prev/stop, авто-next, радио-волна, ducking при Марусе.
- `audio.rs` — поиск PulseAudio-сокета (`/tmp/pulse-*/native`), `pactl`/`amixer`,
  громкость sink, ALSA `Master` (при старте выставляется 100%, если не 255).
- `light.rs` — 12×WS2812B, карта каналов `RING_MAP`, режимы
  `off/eq/pulse/wave/rainbow/spectrum`, поток 30 FPS, запись только
  изменившихся каналов.
- `display.rs` — 4 семисегментные цифры + двоеточие; часы и мордашка.
  Пока `marusya.display_busy()` — не пишет в экран.
- `voice.rs` — чтение syslog-кольца BusyBox (`SHM`, только read-only), разбор
  `OnResponseComplete`, префиксные команды «команда soundcloud …», транспорт
  и ретрансляция `controls.*`.
- `marusya.rs` — ворота занятости: `Listening/Thinking/Speaking/Idle` по
  строкам voice-agent; `busy()` для кольца/ducking и `display_busy()` с
  учётом оверлея громкости (без приглушения музыки).
- `tts.rs` — глушение TTS-потока voice-agent (`application.name=voice-agent`,
  `media.name=SPEECH`) на время ответа про подписку.
- `web/` — роуты axum, WebSocket-снимок раз в секунду, `ui.html` (без CDN).

## API

| Метод | Путь | Тело / ответ |
|---|---|---|
| GET | `/` | встроенная панель |
| GET | `/api/state` | состояние плеера + `light_*`, `display_*`, `marusya_*` |
| GET | `/api/system` | версия, PulseAudio, sink, ALSA Master, RSS, `/data` |
| GET | `/api/settings` | настройки без секретов (только флаги наличия токенов) |
| POST | `/api/play` | `{url}` / `{id}` / `{tracks,index}` |
| POST | `/api/player/{toggle,pause,resume,stop,next,prev}` | транспорт |
| POST | `/api/seek` | `{position_ms}` |
| POST | `/api/volume`, `/api/sink-volume` | `{level}` |
| POST | `/api/duck` | `{level:0..100}` |
| POST | `/api/light` | `{mode,brightness}` |
| POST | `/api/display` | `{clock?,face?,brightness?}` |
| POST | `/api/voice` | `{direct?,mute?}` |
| POST | `/api/radio` | `{on}` |
| GET | `/api/search?q=` / POST `{q}` | `{tracks}` |
| GET | `/api/likes`, `/api/playlists`, `/api/playlist/{id}` | библиотека |
| GET | `/api/queue` | `{tracks,index,length}` |
| POST | `/api/queue/{add,next,remove,move,jump,shuffle}` | правка очереди |
| POST | `/api/mode` | `{mode:"guest"|"token"}` |
| POST | `/api/credentials`, `/api/credentials/test` | SoundCloud-креды |
| GET | `/api/art?u=` | прокси обложек только с `*.sndcdn.com` |
| WS | `/api/ws` | снимок состояния ~1 раз в секунду |

## Железо и sysfs

- **Кольцо:** 12 пикселей WS2812B, 36 каналов
  `/sys/class/leds/top-led1..36/brightness` (0..255). Порядок каналов —
  `RING_MAP` из аппаратного описания Capsule Mini.
- **Дисплей:** 4×7 сегментов + 2 точки, 30 каналов
  `/sys/class/leds/clock-led1..30/brightness`. Раскладка сегментов учитывает
  перевёрнутую установку панели. На стоковом ядре 4.9 `line-display` нет;
  штатные часы рисует `voice-agent` через `/dev/is31fl32xx`, поэтому для
  наших часов/мордашки штатные часы нужно выключить в приложении ВК.
- **Маруся:** состояние читается из syslog-кольца штатного `voice-agent`
  (read-only). Мы не изменяем voice-agent и не останавливаем его.

## Известные ограничения

- Слайдер колонки управляет PulseAudio sink `master` через `pactl`; изменения
  громкости кнопками/голосом не подтягиваются в `/api/state` автоматически.
- Панель не имеет аутентификации.
- Очередь не сохраняется между рестартами.
