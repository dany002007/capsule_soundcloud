#!/bin/sh
# Запуск/перезапуск сервиса на колонке (используется install.sh и init-скриптом).
set -u

DIR=/data/opt/scplayer
PIDFILE=/run/capsule.pid
LOG=/tmp/capsule.log
BIN="$DIR/capsule_soundcloud"

mkdir -p /run

# Стоп старого процесса.
if [ -f "$PIDFILE" ]; then
    OLD=$(cat "$PIDFILE" 2>/dev/null)
    if [ -n "$OLD" ] && kill -0 "$OLD" 2>/dev/null; then
        kill "$OLD" 2>/dev/null
        # дать шанс завершиться, потом добить
        i=0
        while kill -0 "$OLD" 2>/dev/null && [ "$i" -lt 3 ]; do
            sleep 1
            i=$((i + 1))
        done
        kill -9 "$OLD" 2>/dev/null
    fi
    rm -f "$PIDFILE"
fi

# Осиротевший pacat от прошлого запуска (на паузе он висит в состоянии T)
# держит звуковой sink — добиваем, иначе он копится после рестартов.
for p in $(ps | grep "[p]acat --raw --format=s16le" | awk '{print $1}'); do
    kill -9 "$p" 2>/dev/null
done

if [ ! -x "$BIN" ]; then
    echo "нет бинаря: $BIN" >&2
    exit 1
fi

# Ротация лога на tmpfs: не даём вырасти больше 1 МБ.
if [ -f "$LOG" ]; then
    SIZE=$(stat -c %s "$LOG" 2>/dev/null || echo 0)
    if [ "$SIZE" -gt 1048576 ]; then
        mv -f "$LOG" "$LOG.1"
    fi
fi

cd "$DIR" || exit 1
# PULSE_SERVER не задаём: сервис сам находит /tmp/pulse-*/native.
nohup ./capsule_soundcloud >>"$LOG" 2>&1 &
echo $! >"$PIDFILE"
echo "запущен pid $(cat "$PIDFILE")"
