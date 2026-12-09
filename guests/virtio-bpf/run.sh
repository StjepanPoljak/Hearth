#!/bin/sh
# Traces a Linux guest from the host: Hearth loads exec.bpf.o into the
# guest kernel through virtio-bpf and prints the name of each program
# the guest runs. The guest's /init runs a few, then powers off.
#
# Usage: guests/virtio-bpf/run.sh KERNEL [HEARTH_OPTIONS]
#
# KERNEL is a vmlinux from make-guest-kernel.sh, built from the Linux
# virtio-bpf branch. Needs clang and a static busybox. HEARTH picks the
# binary [default: target/release/hearth]. --bpf-vsock, say, loads the
# program over vsock instead, with a kernel from the vsock-bpf branch.

set -eu
KERNEL=$1
shift

DIR=$(cd "$(dirname "$0")" && pwd)
ROOT=$DIR/../..
HEARTH=${HEARTH:-$ROOT/target/release/hearth}
OUT=$ROOT/build/virtio-bpf
mkdir -p "$OUT"

clang -O2 -target bpf -c "$DIR/exec.bpf.c" -o "$OUT/exec.bpf.o"
# Busybox runs some applets, ls and uname say, in its own process without
# an exec, so those don't show; cat, sh and sleep do. The sleep
# gives Hearth, which reads the ring buffer every 100ms, time to print.
cat > "$OUT/init" <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
cat /init
sh -c 'echo Hello from a child shell.'
sleep 1
poweroff -f
INIT
python3 -I "$ROOT/guests/nested/mkcpio.py" "$OUT/init.cpio" \
    dev/ dev/console:c:5:1 bin/ bin/busybox="$(command -v busybox)" init="$OUT/init"

exec "$HEARTH" --linux "$KERNEL" --initramfs "$OUT/init.cpio" --memory 256M \
    --append "console=ttyS0 quiet" --bpf "$OUT/exec.bpf.o" "$@"
