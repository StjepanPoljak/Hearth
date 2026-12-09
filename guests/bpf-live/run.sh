#!/bin/sh
# Traces a Linux guest with two BPF programs at once, from trace.bpf.c:
# the guest's /init runs cat on a file every second, and Hearth prints
# each program it runs and each file it opens.
#
# Usage: [RELOAD=SECONDS] guests/bpf-live/run.sh KERNEL [HEARTH_OPTIONS]
#
# KERNEL is a vmlinux from make-guest-kernel.sh, built from the Linux
# vsock-bpf branch; --bpf-vsock, say, loads the programs over vsock.
# With RELOAD, which needs --bpf-vsock, the programs are built again, as
# version 2, that long after the start, and loaded through Hearth's QMP
# monitor in place of version 1. Needs clang and a static busybox.

set -eu
KERNEL=$1
shift

DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$DIR/../..
HEARTH=${HEARTH:-$ROOT/target/release/hearth}
OUT=$ROOT/build/bpf-live
mkdir -p "$OUT"

clang -O2 -target bpf -c "$DIR/trace.bpf.c" -o "$OUT/trace.bpf.o"
cat > "$OUT/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
for i in 1 2 3 4 5 6 7 8 9 10; do
	cat /init > /dev/null
	sleep 1
done
poweroff -f
INIT
python3 -I "$ROOT/guests/nested/mkcpio.py" "$OUT/init.cpio" \
    dev/ dev/console:c:5:1 bin/ bin/busybox="$(command -v busybox)" init="$OUT/init"

QMP=
if [ -n "${RELOAD:-}" ]; then
    QMP="--qmp unix:$OUT/qmp.sock"
    # The programs --bpf loads at boot are 1 and 2: version 2 is attached
    # before they are unloaded, so no event goes untraced.
    (sleep "$RELOAD"
     clang -O2 -target bpf -DVERSION=2 -c "$DIR/trace.bpf.c" -o "$OUT/trace-v2.bpf.o"
     for cmd in "bpf-load {\"path\": \"$OUT/trace-v2.bpf.o\", \"attach\": true}" \
                'bpf-unload {"id": 1}' 'bpf-unload {"id": 2}'; do
         # shellcheck disable=SC2086
         python3 -I "$DIR/qmp.py" "$OUT/qmp.sock" ${cmd%% *} "${cmd#* }" > /dev/null
     done) &
fi
# shellcheck disable=SC2086
exec "$HEARTH" --linux "$KERNEL" --initramfs "$OUT/init.cpio" --memory 256M \
    --append "console=ttyS0 quiet" --bpf "$OUT/trace.bpf.o" $QMP "$@"
