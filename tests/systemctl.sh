#!/bin/sh
# Only the unit state used by smsbridge. The runner starts the real worker
# under storage-audit when the command has finished registering its device.
set -eu
test "$0" = /usr/bin/systemctl
test "$1" = --no-pager
shift
case "$1" in
    daemon-reload) ;;
    enable) touch "/run/$2.enabled" ;;
    start) touch "/run/$2.active" ;;
    stop) rm -f "/run/$2.active" ;;
    disable) rm -f "/run/$2.enabled" ;;
    show)
        if test -e "/run/$3.active"; then echo ActiveState=active; else echo ActiveState=inactive; fi
        if test -e "/run/$3.enabled"; then echo UnitFileState=enabled; else echo UnitFileState=disabled; fi ;;
    *) exit 2 ;;
esac
