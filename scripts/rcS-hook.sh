
# capsule_soundcloud boot hook (managed by install.sh; original restored by uninstall.sh)
if [ "$1" = "start" ] && [ -x /etc/init.d/S99capsule.sh ]; then
    sh /etc/init.d/S99capsule.sh start
fi
