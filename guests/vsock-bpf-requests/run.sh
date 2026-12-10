#!/bin/sh
# Tests the vsock BPF loader's request parser, vsock_bpf_run(), against
# well-formed and malformed requests, in userspace: see harness.c.
#
# Usage: guests/vsock-bpf-requests/run.sh LINUX
#
# LINUX is a kernel tree with the vsock BPF loader, the vsock-bpf-rfc
# branch. Needs a C compiler with AddressSanitizer and UBSan.

set -eu

DIR=$(cd "$(dirname "$0")" && pwd)
OUT=$DIR/../../build/vsock-bpf-requests
LINUX=${1:?usage: $0 LINUX}
mkdir -p "$OUT"

sed -n '/^static long vsock_bpf_run/,/^}/p' "$LINUX/net/vmw_vsock/bpf_loader.c" > "$OUT/run.inc"
sed -n '/^struct vsock_bpf_buf/,/^#endif/p' "$LINUX/include/uapi/linux/vsock_bpf.h" |
    grep -v '^#endif' > "$OUT/structs.inc"
[ -s "$OUT/run.inc" ] && [ -s "$OUT/structs.inc" ] || { echo "$LINUX has no vsock BPF loader" >&2; exit 1; }

# The tree's own bpf.h, for its union bpf_attr.
${CC:-cc} -O1 -g -fsanitize=address,undefined -fno-sanitize-recover=all \
    -D__EXPORTED_HEADERS__ -I "$OUT" -I "$LINUX/include/uapi" \
    "$DIR/harness.c" -o "$OUT/harness"
exec "$OUT/harness"
