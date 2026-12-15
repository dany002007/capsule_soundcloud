#!/bin/sh
# Полное удаление сервиса с колонки. PulseAudio, Маруся и voice-agent не трогаются.
set -eu

: "${HOST:?Укажи HOST=<IP колонки>}"
: "${PASS:?Укажи PASS=<root-пароль колонки>}"

ASKPASS=${ASKPASS:-/tmp/opencode/askpass.sh}
mkdir -p /tmp/opencode
printf '#!/bin/sh\necho %s\n' "$PASS" >"$ASKPASS"
chmod +x "$ASKPASS"
export SSH_ASKPASS="$ASKPASS" SSH_ASKPASS_REQUIRE=force

rssh() {
    setsid -w ssh -o StrictHostKeyChecking=no -o NumberOfPasswordPrompts=1 "root@$HOST" "$@"
}

echo "== стоп =="
rssh "if [ -x /etc/init.d/S99capsule.sh ]; then sh /etc/init.d/S99capsule.sh stop; fi"

echo "== снятие автозапуска и файлов =="
rssh "rm -f /etc/init.d/S99capsule.sh /etc/init.d/S99capsule; rm -rf /data/opt/scplayer; rm -f /tmp/capsule.log /tmp/capsule.log.1 /tmp/capsule-boot.log; rm -f /run/capsule.pid"

# Вернуть vendor-скрипт (в нём жил boot hook) из нижнего слоя /rom.
rssh "if [ -f /rom/etc/init.d/S99sysmon.sh ]; then cat /rom/etc/init.d/S99sysmon.sh > /etc/init.d/S99sysmon.sh && chmod +x /etc/init.d/S99sysmon.sh; fi; echo удалено"

echo "== проверка =="
if rssh "test -e /etc/init.d/S99capsule.sh || test -e /etc/init.d/S99capsule || test -e /data/opt/scplayer"; then
    echo "что-то осталось — проверь вручную" >&2
    exit 1
fi
rssh "ps | grep '[c]apsule_soundcloud' || true"
echo "готово: сервис снят, колонка работает как раньше"
