#!/usr/bin/env bash
# tedge-broker on a virtual device with little memory, under more load than it
# can queue (cmd/smallmem): it must drop what does not fit and stay responsive.
#
#   ./vdevice.sh <tedge-binary for armv7> [<line for the mqtt block>...]
#
#   ./vdevice.sh tedge
#   # How it was without limits that fit: this one is to fail
#   ./vdevice.sh tedge "max_queued_bytes: 0" "max_total_queued_bytes: 0"
#
# The device is emulated by QEMU: one Cortex-A7 core and as much memory as is
# left to Linux on a board with 64 MiB, 33 MiB. The program, the data and the
# rest of the system are on a disk as slow as an SD card, from which the kernel
# has to read the program again when it drops it from memory. smallmem.sh does
# the same in a control group, at full speed, but with other programs and the
# kernel out of the picture. The load runs on this machine.
#
# Needs qemu-system-arm, mke2fs (e2fsprogs), cpio, curl, and Go or the smallmem
# binary in $SMALLMEM. No root. Works on Linux and macOS.
#
#   DURATION=30s     how long to publish
#   MEMORY=54        MiB of the 64 that Linux may use, of which the kernel takes 21
#   CACHE=<dir>      where the kernel is kept (from Alpine Linux, 63 MB)
#   MQTT_PORT=11883  port on this machine
#   TCG_ACCEL=...    another -accel for QEMU
set -euo pipefail

if [ $# -lt 1 ]; then
    sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
bin=$1
shift
here=$(cd "$(dirname "$0")" && pwd)
memory=${MEMORY:-54}
port=${MQTT_PORT:-11883}
cache=${CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/tedge-vdevice}
[ -f "$bin" ] || { echo "no such file: $bin" >&2; exit 2; }
for tool in qemu-system-arm mke2fs cpio curl; do
    command -v "$tool" >/dev/null || { echo "$tool is missing" >&2; exit 2; }
done

work=$(mktemp -d "${TMPDIR:-/tmp}/vdevice.XXXXXX")
qemu=
cleanup() {
    # Only the QEMU that was started here
    if [ -n "$qemu" ]; then
        kill "$qemu" 2>/dev/null || true
        wait "$qemu" 2>/dev/null || true
    fi
    rm -rf "$work/root" "$work/alpine" "$work/initramfs" "$work/disk.img"
}
trap cleanup EXIT

# The kernel of a release that stays where it is
release=https://dl-cdn.alpinelinux.org/alpine/v3.22/releases/armv7/netboot-3.22.8
sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d ' ' -f 1; }
fetch() {
    local file=$cache/3.22.8-$1
    if [ ! -f "$file" ] || [ "$(sha256 "$file")" != "$2" ]; then
        mkdir -p "$cache"
        curl -fsSL --retry 3 -o "$file.part" "$release/$1"
        [ "$(sha256 "$file.part")" = "$2" ] || { echo "$1 is not the expected file" >&2; exit 1; }
        mv "$file.part" "$file"
    fi
}
fetch vmlinuz-lts d95826899ef1c3e05286efa15fdb4b4f985fa841f288533e94620d8fd7b1741a
fetch initramfs-lts 563ce0cd3375e711bd83b00d6ec1160e1afca010b819e3ee72aff1cb9244be37
fetch modloop-lts 5dde1e3aee4c0cd3829ad994451848f1106763bc3a37d021c04020cf3d20fd3c

smallmem=${SMALLMEM:-$work/smallmem}
[ -x "$smallmem" ] || (cd "$here" && go build -o "$smallmem" ./cmd/smallmem)

# The first stage: loads the drivers, and goes on with the disk. Device nodes
# come from the kernel, so this needs no root.
mkdir -p "$work/alpine" "$work/root" "$work/initramfs"/{bin,lib,newroot,modloop,proc,sys,dev}
(cd "$work/alpine" && gzip -dc "$cache/3.22.8-initramfs-lts" | cpio -idm --quiet 2>/dev/null) || true
cp "$work/alpine/bin/busybox" "$work/initramfs/bin/"
cp "$work/alpine"/lib/ld-musl-* "$work/initramfs/lib/"
# Only what is needed, as it has to fit into the memory twice
cp -R "$work/alpine/lib/modules" "$work/initramfs/lib/"
find "$work/initramfs/lib/modules" -name '*.ko' |
    grep -vE '/(virtio|virtio_ring|virtio_mmio|virtio_blk|virtio_net|net_failover|failover|squashfs|loop|crc16|crc32c_generic|af_packet)\.ko$' |
    while read -r module; do rm -f "$module"; done
cat > "$work/initramfs/init" <<'INIT'
#!/bin/busybox sh
export PATH=/bin
/bin/busybox --install -s /bin 2>/dev/null
mount -t devtmpfs dev /dev
mount -t proc proc /proc
mount -t sysfs sys /sys
for m in virtio_mmio virtio_blk virtio_net af_packet squashfs crc16 crc32c_generic; do modprobe -q $m; done
# Their order is not that of the command line
disk() {
    for i in 1 2 3 4 5 6 7 8 9 10; do
        for d in /sys/block/vd*; do
            [ "$(cat $d/serial 2>/dev/null)" = "$1" ] && echo "/dev/${d##*/}" && return
        done
        sleep 0.5
    done
}
mount -t squashfs -o ro "$(disk modules)" /modloop
kernel=$(uname -r)
for m in mbcache jbd2 ext4; do
    file=$(find /modloop/modules/$kernel/kernel/fs -name "$m.ko*" | head -n 1)
    case "$file" in
        *.gz) gzip -dc "$file" > /m.ko; insmod /m.ko ;;
        *) insmod "$file" ;;
    esac
done
rm -f /m.ko
umount /modloop
mount -t ext4 "$(disk card)" /newroot || { echo "VDEVICE no disk"; poweroff -f; }
mount --move /dev /newroot/dev
mount --move /proc /newroot/proc
mount --move /sys /newroot/sys
exec switch_root /newroot /sbin/init
INIT
chmod +x "$work/initramfs/init"
(cd "$work/initramfs" && find . | cpio -o -H newc --quiet 2>/dev/null | gzip -1) > "$work/initramfs.gz"

# The system: BusyBox, the broker, and what tells how it is doing
root=$work/root
mkdir -p "$root"/{bin,sbin,lib,dev,proc,sys,run,tmp,etc,var/tedge,usr/bin}
cp "$work/initramfs/bin/busybox" "$root/bin/busybox"
cp "$work/initramfs"/lib/ld-musl-* "$root/lib/"
ln -s busybox "$root/bin/sh"
cp "$bin" "$root/usr/bin/tedge-broker"
chmod +x "$root/usr/bin/tedge-broker"
echo "root:x:0:0:root:/:/bin/sh" > "$root/etc/passwd"
echo "root:x:0:" > "$root/etc/group"
printf 'user = "root"\ngroup = "root"\n' > "$root/etc/system.toml"
{
    echo "server_name: vdevice"
    echo "listen: 127.0.0.1:14222"
    echo "jetstream { store_dir: /var/tedge/broker, runtime_dir: /run/broker }"
    echo "mqtt {"
    echo "  listen: 0.0.0.0:11883"
    for line in "$@"; do echo "  $line"; done
    echo "}"
} > "$root/etc/broker.conf"
cat > "$root/sbin/init" <<'INIT'
#!/bin/sh
export PATH=/bin:/sbin:/usr/bin
/bin/busybox --install -s /bin
mount -t tmpfs -o mode=755 tmpfs /run
mkdir -p /run/broker
ip link set lo up
ip link set eth0 up
ip addr add 10.0.2.15/24 dev eth0
ip route add default via 10.0.2.2
ulimit -n 1024
export NO_COLOR=1
echo "VDEVICE $(grep MemTotal /proc/meminfo)"
echo "VDEVICE $(grep MemAvailable /proc/meminfo)"
tedge-broker -c /etc/broker.conf --config-dir /etc &
while sleep 5; do
    pid=$(pidof tedge-broker)
    echo "VDEVICE at $(cut -d ' ' -f 1 /proc/uptime) s:" \
        $(grep -E "^(MemAvailable|Shmem):" /proc/meminfo | tr -s ' ' | tr '\n' ' ') \
        "read again: $(grep pgmajfault /proc/vmstat | cut -d ' ' -f 2) pages," \
        "broker: ${pid:-gone} $(grep VmRSS /proc/${pid:-0}/status 2>/dev/null | tr -s '\t ' ' ')"
    [ -n "$pid" ] || dmesg | grep -E "Out of memory|Killed process" | tail -n 1 | sed 's/^/VDEVICE kernel: /'
done
INIT
chmod +x "$root/sbin/init"
mke2fs -q -t ext4 -d "$root" -L vdevice "$work/disk.img" 256M >/dev/null

# An SD card reads about 20 MB/s in a row, and 1,000 small blocks a second.
# Neither its size nor its speed matters while the program stays in memory.
card=throttling.bps-total=20971520,throttling.iops-total=1000
qemu-system-arm -M virt -cpu cortex-a7 -smp 1 -m 64 ${TCG_ACCEL:+-accel "$TCG_ACCEL"} \
    -kernel "$cache/3.22.8-vmlinuz-lts" -initrd "$work/initramfs.gz" \
    -append "console=ttyAMA0 quiet panic=-1 rdinit=/init mem=${memory}M" \
    -drive "file=$work/disk.img,format=raw,if=none,id=card,$card" -device virtio-blk-device,drive=card,serial=card \
    -drive "file=$cache/3.22.8-modloop-lts,format=raw,if=none,id=modules,readonly=on" -device virtio-blk-device,drive=modules,serial=modules \
    -netdev "user,id=net,restrict=on,hostfwd=tcp:127.0.0.1:$port-10.0.2.15:11883" -device virtio-net-device,netdev=net \
    -display none -monitor none -serial "file:$work/console.log" -no-reboot &
qemu=$!

for _ in $(seq 120); do
    grep -q "Listening for MQTT" "$work/console.log" 2>/dev/null && break
    kill -0 "$qemu" 2>/dev/null || break
    sleep 0.5
done
status=0
if grep -q "Listening for MQTT" "$work/console.log" 2>/dev/null; then
    "$smallmem" -mqtt "127.0.0.1:$port" -duration "${DURATION:-30s}" ${LOAD:-} || status=$?
else
    echo "the device did not start the broker"
    status=1
fi
# Time to tell what happened
[ "$status" = 0 ] || sleep 7
grep -a VDEVICE "$work/console.log" | tr -d '\r' | sed 's/^VDEVICE //' || true
grep -a -m 1 "Limits of the MQTT queues" "$work/console.log" | tr -d '\r' || true
if grep -a -q "broker: gone" "$work/console.log"; then
    echo "the broker is gone"
    status=1
fi
[ "$status" = 0 ] && echo "PASS on the virtual device" || echo "FAIL on the virtual device; its console is in $work"
exit "$status"
