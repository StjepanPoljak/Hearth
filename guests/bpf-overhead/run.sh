#!/bin/sh
# Measures what a BPF program costs the guest at each event: bench.c times
# getppid() syscalls and fork+exec, with the program Hearth loaded over
# vsock, or with none.
#
# Usage: guests/bpf-overhead/run.sh KERNEL [PROGRAM]
#
# KERNEL is a vmlinux from make-guest-kernel.sh, built from the Linux
# vsock-bpf branch. PROGRAM is a .bpf.c here, or ../virtio-bpf/exec.bpf.c.
# Needs clang, a C compiler that links statically, and a static busybox.
# TRANSPORT=virtio loads it through virtio-bpf instead.

set -eu

DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$DIR/../..
HEARTH=${HEARTH:-$ROOT/target/release/hearth}
OUT=$ROOT/build/bpf-overhead
mkdir -p "$OUT"

cc -O2 -static -o "$OUT/bench" "$DIR/bench.c"
cat > "$OUT/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
/bench
sleep 1
poweroff -f
INIT
python3 -I "$ROOT/guests/nested/mkcpio.py" "$OUT/init.cpio" \
    dev/ dev/console:c:5:1 bin/ bin/busybox="$(command -v busybox)" \
    bench="$OUT/bench" init="$OUT/init"

BPF=
if [ -n "${2:-}" ]; then
    OBJ=$OUT/$(basename "$2" .c).o
    clang -O2 -target bpf -c "$2" -o "$OBJ"
    BPF="--bpf $OBJ"
    [ "${TRANSPORT:-vsock}" = vsock ] && BPF="$BPF --bpf-vsock"
fi
# shellcheck disable=SC2086
exec "$HEARTH" --linux "$1" --initramfs "$OUT/init.cpio" --memory 256M \
    --append "console=ttyS0 quiet" $BPF
