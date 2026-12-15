# capsule_soundcloud

SoundCloud-плеер для VK Капсулы Мини: один статический Rust-бинарь, веб-панель
с телефона, голосовые команды через Марусю, светомузыка на кольце и живая
мордашка на сегментном дисплее.

> A self-hosted SoundCloud player for the rooted VK Capsule Mini smart speaker
> (Amlogic A113X, aarch64): HLS/AAC playback, browser UI, voice control via the
> stock voice-agent, ring light visualizer, and a reactive 7-segment face.
> Prototype; see security and limitation notes below.

## Возможности

- **Воспроизведение SoundCloud** через HLS/fMP4 (AAC-LC), декодирование в Rust
  (`symphonia`) и вывод PCM в PulseAudio sink `master` через `pacat`.
- **Два режима SoundCloud:** guest по `client_id` и token (OAuth
  access/refresh с автоматическим обновлением на 401).
- **Веб-панель** (`src/web/ui.html`, один файл, тёмная тема): поиск, лайки,
  плейлисты, очередь, транспорт, seek, громкость плеера и колонки, настройки.
  WebSocket `/api/ws` с fallback на polling.
- **Очередь и радио-волна:** add/next/jump/move/remove/shuffle, похожие треки.
- **Голосовое управление:** пассивно читаем syslog-кольцо `voice-agent`
  (только чтение), ловим фразы «Маруся, команда soundcloud …», транспорт
  `controls.pause/next/previous/play/stop`, приглушение TTS-уведомлений.
- **Ducking:** музыка тише, пока Маруся слушает или говорит.
- **Светомузыка кольца:** 12×WS2812B через sysfs `top-led1..36`, режимы
  `off/eq/pulse/wave/rainbow/spectrum`.
- **Сегментный дисплей:** свои часы `ЧЧ:ММ` в покое и реагирующая на музыку
  мордашка при воспроизведении; на время Маруси и оверлея громкости экран
  уступает voice-agent. Работает на стоковом ядре 4.9 через
  `/sys/class/leds/clock-led1..30` (штатные часы в приложении ВК нужно
  выключить).

## Требования

- VK Капсула Мини с root-доступом по SSH (BusyBox, SysV init).
- PulseAudio с sink `master`, утилиты `pacat`, `pactl`, `amixer`.
- Опционально: кольцо `top-led1..36`, дисплей `clock-led1..30`, штатный
  `voice-agent` (если нужны голосовые команды и ducking).
- Для сборки: Rust (`edition 2021`), target `aarch64-unknown-linux-musl`,
  [`cargo-zigbuild`](https://github.com/rust-cross/cargo-zigbuild) и zig.
  Для локальных тестов достаточно обычного `cargo`.

Проверялось на стоковой прошивке с ядром 4.9 (Amlogic A113X). На других
ревизиях/ядрах имена LED-устройств и пути sysfs могут отличаться — код
деградирует до недоступных подсистем, но не паникует.

## Сборка и тесты

```sh
cargo test              # юнит-тесты, железо не нужно
cargo check --all-targets
```

Кросс-сборка под колонку:

```sh
rustup target add aarch64-unknown-linux-musl
# zig 0.15.x должен быть в PATH (см. https://ziglang.org/download/)
cargo zigbuild --target aarch64-unknown-linux-musl --release
# результат: target/aarch64-unknown-linux-musl/release/capsule_soundcloud
```

Профиль release в `Cargo.toml`: `opt-level="s"`, `lto=true`, `strip=true`,
`panic="abort"` — бинарь ~4.6 МБ.

## Установка на колонку

Скрипты используют `ssh` и `ssh "cat > file"` (на dropbear нет scp/sftp).
Пароль root передаётся через `SSH_ASKPASS`, поэтому утилита `sshpass` не нужна.

```sh
export HOST=192.0.2.10      # IP колонки
export PASS='<root-пароль>'
./scripts/install.sh
```

`install.sh`:

1. собирает бинарь под `aarch64-unknown-linux-musl`;
2. заливает бинарь и `scripts/start.sh` в `/data/opt/scplayer/`;
3. кладёт `S99capsule.sh` в `/etc/init.d/` и добавляет boot-hook в
   `/etc/init.d/S99sysmon.sh` (на этой прошивке rcS перечисляет init-скрипты
   до монтирования overlay, поэтому новый файл в init.d без hook не виден);
4. создаёт `/data/opt/scplayer/config.json` (0600), если его ещё нет;
5. перезапускает сервис.

Если положить `client_id` SoundCloud в `.secrets/sc_client_id` (файл в
`.gitignore`), он попадёт в начальный `config.json`. Иначе впиши его в панели
или в `config.json` вручную. `client_id` можно получить из публичных
приложений SoundCloud; не коммить свои токены.

Удаление:

```sh
export HOST=192.0.2.10 PASS='<root-пароль>'
./scripts/uninstall.sh
```

Скрипт останавливает сервис, снимает автозапуск, удаляет
`/data/opt/scplayer`, лог в `/tmp` и восстанавливает штатный
`S99sysmon.sh` из `/rom`.

Управление сервисом на колонке:

```sh
/etc/init.d/S99capsule.sh status
/etc/init.d/S99capsule.sh restart
tail -n 50 /tmp/capsule.log
```

## Настройка

После установки панель доступна на `http://<IP-колонки>:8090/`.
Основные поля `config.json`:

| Поле | Смысл |
|---|---|
| `mode` | `guest` или `token` |
| `client_id` | client_id SoundCloud |
| `client_secret`, `access_token`, `refresh_token` | OAuth (если `mode=token`) |
| `user_permalink` | ник SoundCloud для лайков в guest-режиме |
| `volume` | громкость плеера 0..100 (множитель PCM) |
| `sink_volume` | громкость колонки 0..10 (шаг 10% PulseAudio `master`) |
| `tls_insecure` | аварийное отключение проверки TLS |
| `light_mode`, `light_brightness` | светомузыка кольца |
| `display_clock`, `display_face`, `display_brightness` | сегментный дисплей |
| `duck_level` | приглушение при Марусе, % |
| `voice_direct` | прямые фразы без префикса (ненадёжно, по умолчанию выкл.) |
| `mute_marusya` | глушить TTS-уведомления voice-agent |
| `port` | HTTP-порт, по умолчанию 8090 |

Для дисплея: выключи штатные часы в приложении ВК (Маруся → настройки
колонки), иначе `voice-agent` продолжит перерисовывать их поверх наших кадров.
Для кольца и экрана наш сервис уступает, пока `marusya.busy()` / оверлей
громкости voice-agent активен.

## API (кратко)

Полный список и форматы — в `docs/architecture.md`.

| Метод | Путь | Назначение |
|---|---|---|
| GET | `/api/state` | состояние плеера, очередь, громкости, свет, экран |
| POST | `/api/play` | `{url}` или `{id}` / `{tracks}` |
| POST | `/api/player/{toggle,pause,resume,stop,next,prev}` | транспорт |
| POST | `/api/seek` | `{position_ms}` |
| POST | `/api/volume`, `/api/sink-volume` | громкость плеера / колонки |
| GET | `/api/search?q=`, `/api/likes`, `/api/playlists`, `/api/playlist/{id}` | библиотека |
| POST | `/api/queue/{add,next,remove,move,jump,shuffle}`, GET `/api/queue` | очередь |
| POST | `/api/light`, `/api/display`, `/api/duck`, `/api/voice` | настройки подсистем |
| POST | `/api/mode`, `/api/credentials`, `/api/credentials/test` | SoundCloud |
| GET | `/api/system`, `/api/settings`, `/api/art?u=` | диагностика/обложки |
| WS | `/api/ws` | поток снимков состояния |

## Безопасность

- **В панели нет авторизации**, она слушает `0.0.0.0:8090`. Не выставляй порт в
  интернет и используй только в доверенной локальной сети (или добавь
  reverse-proxy с авторизацией).
- В `config.json` могут лежать OAuth-токены SoundCloud; файл создаётся с
  правами `0600`. Не коммить `.secrets/`, `config.json` и бэкапы.
- `client_id` SoundCloud — не пользовательский секрет, но токены и
  `refresh_token` секретны; `refresh_token` одноразовый, сервис сохраняет
  новую пару сразу.
- Проект не аффилирован с VK или SoundCloud. Использование SoundCloud API
  регулируется их правилами; проверь условия перед публичным использованием.
- Установка требует root-доступ и меняет `/etc/init.d/S99sysmon.sh`; делай
  бэкап и понимай, что делаешь. `scripts/uninstall.sh` восстанавливает
  штатный init-скрипт из `/rom`.

## Ограничения

- Прототип, без продакшн-гарантий и без интеграционных тестов на железе в CI.
- Панель без HTTPS и авторизации, один пользователь, без персистентной
  очереди (очередь живёт в памяти).
- SoundCloud периодически меняет API/форматы; сейчас поддержаны HLS/fMP4 AAC
  и запасная ветка MP3-декодера.
- Голосовые команды опираются на syslog-формат стокового `voice-agent`;
  на другой прошивке строки могут отличаться.
- Внешние изменения громкости (кнопки/голос) не синхронизируются с нашим
  слайдером колонки автоматически — см. `docs/architecture.md`.
- Визуальный порядок каналов кольца/дисплея может требовать калибровки под
  конкретную ревизию.

## Структура

```
src/
  main.rs       запуск, конфиг, axum, graceful shutdown
  config.rs     Config + атомарная запись JSON 0600
  bands.rs      общий 3-полосный анализ PCM
  sc/           клиент SoundCloud (guest/token, refresh, resolve/search/...)
  stream/       HLS m3u8, fMP4 boxes/esds, ADTS, symphonia decode
  player.rs     очередь, воркер, pacat, seek/pause/next/prev, ducking
  audio.rs      pactl/amixer/pacat, поиск PulseAudio-сокета
  light.rs      светомузыка кольца (sysfs top-led1..36)
  display.rs    сегментный дисплей (sysfs clock-led1..30)
  voice.rs      syslog SHM, голосовые команды
  marusya.rs    занятость Маруси (речь/слушание/оверлей громкости)
  tts.rs        глушение TTS voice-agent через PulseAudio
  web/          HTTP API, WebSocket, встроенная панель ui.html
scripts/        install/uninstall/start/init/boot-hook для колонки
docs/           архитектура и дизайн-заметки
```

## Лицензия

MIT — см. [LICENSE](LICENSE).
