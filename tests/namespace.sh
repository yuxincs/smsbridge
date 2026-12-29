# Runs only under unshare --map-root-user --mount --propagation private.
# Keep all administration and hardware simulated inside the temporary image.
set -eu
test "$0" = smsbridge-test
root=$1
test -n "$root"
test "$root" != /
test "$(readlink /proc/self/ns/mnt)" != "$(readlink /proc/$PPID/ns/mnt)"
mkdir -p "$root"/etc "$root"/run/systemd/system "$root"/usr/local/bin "$root"/dev/pts "$root"/sys/class/tty
mount -n -t devpts -o newinstance,ptmxmode=0666,mode=620 devpts "$root/dev/pts"
ln -s pts/ptmx "$root/dev/ptmx"
for node in tty null random urandom; do
    touch "$root/dev/$node"
    mount -n --bind "/dev/$node" "$root/dev/$node"
done
mount -n --rbind "$root/dev" /dev
mount -n --bind "$root/sys/class/tty" /sys/class/tty
mount -n --bind "$root/usr/local/bin" /usr/local/bin
mount -n --bind "$root/systemctl" /usr/bin/systemctl
mount -n --bind "$root/run" /run
mount -n --bind "$root/etc" /etc
exec "$2" --isolated-usb "$root" "$3"
