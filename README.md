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

## Быстрый старт

1. **Проверь колонку по SSH** (пароль root, не ключ):

   ```sh
   ssh root@<IP-колонки>
   ```

   На колонке должны быть `pacat`, `pactl`, `amixer` и запущен PulseAudio.
   Кольцо, дисплей и голосовые команды опциональны: если их нет, останется
   только плеер с веб-панелью.

2. **Поставь инструменты сборки на компьютер** (Linux/WSL):

   ```sh
   rustup target add aarch64-unknown-linux-musl
   cargo install cargo-zigbuild
   # zig 0.15.x распакуй куда угодно и добавь в PATH, либо задай ZIG=/путь/к/каталогу
   ```

   Пример для Linux x86_64:

   ```sh
   mkdir -p ~/.local/zig && cd ~/.local/zig
   curl -sSLO https://ziglang.org/download/0.15.1/zig-x86_64-linux-0.15.1.tar.xz
   tar xf zig-x86_64-linux-0.15.1.tar.xz
   export PATH="$PWD/zig-x86_64-linux-0.15.1:$PATH"
   ```

3. **Проверь сборку и тесты:**

   ```sh
   cd capsule_soundcloud-public
   cargo test
   cargo zigbuild --target aarch64-unknown-linux-musl --release
   ```

4. **Положи `client_id` SoundCloud** (необязательно, можно потом ввести в панели):

   ```sh
   mkdir -p .secrets
   printf '%s' '<твой_client_id>' > .secrets/sc_client_id
   ```

   `.secrets/` в `.gitignore`. Никогда не коммить туда access/refresh токены.

5. **Установи на колонку:**

   ```sh
   export HOST=192.0.2.10          # IP колонки
   export PASS='<root-пароль>'     # пароль root на колонке
   ./scripts/install.sh
   ```

   Скрипту нужны `ssh`, `setsid` (askpass) и `cargo-zigbuild` с `zig`.
   `scp`/`sftp` на dropbear колонки нет — файлы заливаются через
   `ssh "cat > file"`.

6. **Открой панель** `http://<IP-колонки>:8090/` → «Настройки»:
   - режим `guest`: впиши `client_id` и свой `user_permalink` для лайков;
   - режим `token`: `client_id`, `access_token`, `refresh_token` (SoundCloud
     OAuth приложения), нажми «Проверить».

7. **Проверь сервис:**

   ```sh
   curl http://<IP-колонки>:8090/api/health     # ok
   curl http://<IP-колонки>:8090/api/state      # state=idle, display_ok/light_ok
   curl http://<IP-колонки>:8090/api/system     # pa.ok=true, master=255
   ```

8. **Если нужны свои часы/мордашка на дисплее:** выключи штатные часы в
   приложении ВК (Маруся → настройки колонки). Иначе voice-agent продолжит
   рисовать их поверх наших кадров.

Удаление:

```sh
export HOST=192.0.2.10 PASS='<root-пароль>'
./scripts/uninstall.sh
```

Скрипт останавливает сервис, снимает автозапуск, удаляет
`/data/opt/scplayer` и лог в `/tmp`, восстанавливает штатный
`S99sysmon.sh` из `/rom`.

Управление сервисом на колонке:

```sh
/etc/init.d/S99capsule.sh status
/etc/init.d/S99capsule.sh restart
tail -n 50 /tmp/capsule.log
```

## Что делает install.sh

1. собирает бинарь под `aarch64-unknown-linux-musl`;
2. заливает бинарь и `scripts/start.sh` в `/data/opt/scplayer/`;
3. кладёт `S99capsule.sh` в `/etc/init.d/` и добавляет boot-hook в
   `/etc/init.d/S99sysmon.sh` (на этой прошивке rcS перечисляет init-скрипты
   до монтирования overlay, поэтому новый файл в init.d без hook не виден);
4. создаёт `/data/opt/scplayer/config.json` (права `0600`), если его ещё нет.
   Существующий конфиг не перезаписывается;
5. перезапускает сервис.

## Если что-то не работает

| Симптом | Что проверить |
|---|---|
| `Permission denied (publickey)` при push в GitHub | это про твой git, не про колонку: добавь `~/.ssh/id_ed25519.pub` в GitHub |
| `zig не найден` при установке | установи zig 0.15.x в PATH или задай `ZIG=/путь/к/каталогу` |
| `scp: not found` / `sftp` на колонке | это нормально, `install.sh` использует `ssh "cat > file"` |
| Пустой поиск/лайки | не задан `client_id` в `config.json` или панели |
| `pactl` пишет, что нет сервера | сервис сам ищет `/tmp/pulse-*/native`; проверь `pa.ok` в `/api/system` |
| После ребута тихо | ALSA `Master` мог сброситься в 0 — сервис выставляет 100% на старте, проверь `master` в `/api/system` |
| После ребута TLS-ошибка SoundCloud | часы колонки ещё не догнали NTP (1970 год); подожди несколько секунд и повтори |
| Звук пропал после стопа | проверь `ps | grep pacat` и `pactl list short sink-inputs`; `start.sh` добивает осиротевшие `pacat` |
| Часы на экране мигают/перетираются | выключи штатные часы в приложении ВК; либо выключи `display_clock` в настройках |
| Кольцо/экран не найдены | проверь `/sys/class/leds/top-led*` и `clock-led*`; `light_ok`/`display_ok` в `/api/state` |
| Порт 8090 недоступен с телефона | телефон и колонка должны быть в одной сети; порт слушается на `0.0.0.0:8090` |
| Панель открыта наружу | **не делай так**: в панели нет авторизации, только доверенная локальная сеть |

Логи: `/tmp/capsule.log` (ротация при старте, если файл больше 1 МБ).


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
