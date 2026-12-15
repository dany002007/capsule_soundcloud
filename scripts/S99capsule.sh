#!/bin/sh
# SysV init для capsule_soundcloud (VK Капсула Мини, BusyBox).
DIR=/data/opt/scplayer
PIDFILE=/run/capsule.pid
BIN="$DIR/capsule_soundcloud"

# Маркер для диагностики загрузки (tmpfs, не изнашивает флеш).
echo "S99capsule $1 $(date 2>/dev/null)" >>/tmp/capsule-boot.log 2>/dev/null

running() {
    [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE" 2>/dev/null)" 2>/dev/null
}

stop_it() {
    if [ ! -f "$PIDFILE" ]; then
        return 0
    fi
    PID=$(cat "$PIDFILE" 2>/dev/null)
    if [ -n "$PID" ] && kill -0 "$PID" 2>/dev/null; then
        kill "$PID" 2>/dev/null
        i=0
        while kill -0 "$PID" 2>/dev/null && [ "$i" -lt 5 ]; do
            sleep 1
            i=$((i + 1))
        done
        kill -9 "$PID" 2>/dev/null
    fi
    rm -f "$PIDFILE"
}

start_it() {
    if [ ! -x "$BIN" ]; then
        echo "нет бинаря: $BIN" >&2
        return 1
    fi
    sh "$DIR/start.sh"
}

case "$1" in
    start)
        start_it
        ;;
    stop)
        stop_it
        ;;
    restart)
        stop_it
        start_it
        ;;
    status)
        if running; then
            echo "capsule_soundcloud: running (pid $(cat "$PIDFILE"))"
        else
            echo "capsule_soundcloud: stopped"
            exit 1
        fi
        ;;
    *)
        echo "usage: $0 {start|stop|restart|status}" >&2
        exit 1
        ;;
esac
