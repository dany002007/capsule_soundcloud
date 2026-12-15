#!/bin/sh
# Сборка под aarch64-musl, заливка и запуск на колонке.
set -eu

: "${HOST:?Укажи HOST=<IP колонки>}"
: "${PASS:?Укажи PASS=<root-пароль колонки>}"
DIR=${DIR:-/data/opt/scplayer}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN="$ROOT/target/aarch64-unknown-linux-musl/release/capsule_soundcloud"

cd "$ROOT"

if [ -n "${ZIG:-}" ]; then
    if [ ! -d "$ZIG" ]; then
        echo "нет zig в $ZIG — укажи ZIG=/путь/к/каталогу/с/zig или убери ZIG" >&2
        exit 1
    fi
    PATH="$ZIG:$PATH"
    export PATH
fi
if ! command -v zig >/dev/null 2>&1; then
    echo "zig не найден: установи zig 0.15.x в PATH или задай ZIG=/путь/к/zig" >&2
    exit 1
fi
if ! command -v cargo >/dev/null 2>&1; then
    echo "cargo не найден: установи Rust (https://rustup.rs)" >&2
    exit 1
fi

echo "== сборка =="
cargo zigbuild --target aarch64-unknown-linux-musl --release
ls -l "$BIN"

echo "== ssh =="
ASKPASS=${ASKPASS:-/tmp/opencode/askpass.sh}
mkdir -p /tmp/opencode
printf '#!/bin/sh\necho %s\n' "$PASS" >"$ASKPASS"
chmod +x "$ASKPASS"
export SSH_ASKPASS="$ASKPASS" SSH_ASKPASS_REQUIRE=force

rssh() {
    setsid -w ssh -o StrictHostKeyChecking=no -o NumberOfPasswordPrompts=1 "root@$HOST" "$@"
}

push() { # local remote
    rssh "cat > '$2'" <"$1"
}

rssh "mkdir -p '$DIR'"

echo "== заливка =="
push "$BIN" "$DIR/.capsule_soundcloud.new"
push "$ROOT/scripts/start.sh" "$DIR/.start.sh.new"
rssh "chmod +x '$DIR/.capsule_soundcloud.new' '$DIR/.start.sh.new' && \
      mv -f '$DIR/.capsule_soundcloud.new' '$DIR/capsule_soundcloud' && \
      mv -f '$DIR/.start.sh.new' '$DIR/start.sh'"

push "$ROOT/scripts/S99capsule.sh" "/etc/init.d/.S99capsule.sh.new"
rssh "chmod +x /etc/init.d/.S99capsule.sh.new && mv -f /etc/init.d/.S99capsule.sh.new /etc/init.d/S99capsule.sh && rm -f /etc/init.d/S99capsule"

# rcS раскрывает /etc/init.d/S??* ДО overlay (S04), поэтому новые файлы при
# загрузке не видны. Цепляемся к существующему S99sysmon.sh (он в нижнем слое).
push "$ROOT/scripts/rcS-hook.sh" "$DIR/.rcS-hook"
rssh "if grep -q 'capsule_soundcloud boot hook' /etc/init.d/S99sysmon.sh 2>/dev/null; then \
        echo 'hook уже стоит'; \
      else \
        cp -f /rom/etc/init.d/S99sysmon.sh '$DIR/S99sysmon.sh.orig' 2>/dev/null || true; \
        cat '$DIR/.rcS-hook' >> /etc/init.d/S99sysmon.sh && echo 'hook добавлен в S99sysmon.sh'; \
      fi; rm -f '$DIR/.rcS-hook'"

if rssh "test -f '$DIR/config.json'"; then
    echo "config.json уже есть — не трогаю"
else
    echo "== создаю config.json =="
    CID=""
    if [ -f "$ROOT/.secrets/sc_client_id" ]; then
        CID=$(cat "$ROOT/.secrets/sc_client_id")
    fi
    {
        printf '{\n'
        printf '  "mode": "guest",\n'
        printf '  "client_id": "%s",\n' "$CID"
        printf '  "client_secret": "",\n'
        printf '  "access_token": "",\n'
        printf '  "refresh_token": "",\n'
        printf '  "volume": 100,\n'
        printf '  "sink_volume": 20,\n'
        printf '  "tls_insecure": false,\n'
        printf '  "user_permalink": "",\n'
        printf '  "light_mode": "off",\n'
        printf '  "light_brightness": 60,\n'
        printf '  "display_clock": true,\n'
        printf '  "display_face": true,\n'
        printf '  "display_brightness": 60,\n'
        printf '  "duck_level": 15,\n'
        printf '  "voice_direct": false,\n'
        printf '  "mute_marusya": true,\n'
        printf '  "port": 8090\n'
        printf '}\n'
    } | rssh "cat > '$DIR/.config.json.new' && chmod 600 '$DIR/.config.json.new' && mv -f '$DIR/.config.json.new' '$DIR/config.json'"
fi

echo "== запуск =="
rssh "sh /etc/init.d/S99capsule.sh restart"
sleep 2
rssh "ps | grep '[c]apsule_soundcloud' | sed -n '1,3p'"
echo "готово: http://$HOST:8090"
