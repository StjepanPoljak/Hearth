/* Sends vsock_bpf_run(), the guest loader's request parser, well-formed
 * and malformed requests, and checks what it returns. run.sh copies the
 * function and the protocol's structs out of a kernel tree, unchanged,
 * and builds this with AddressSanitizer and UBSan, so an access outside
 * the request or the attr fails the run. kern_sys_bpf() is a stub that
 * keeps the attr it was given. */

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <linux/bpf.h>

typedef uint8_t u8;
typedef uint32_t u32;
typedef uint64_t u64;
#define le32_to_cpu(x) (x)
#define min_t(t, a, b) ((t)(a) < (t)(b) ? (t)(a) : (t)(b))

static size_t array_size(size_t a, size_t b)
{
	size_t r;

	return __builtin_mul_overflow(a, b, &r) ? SIZE_MAX : r;
}

static size_t size_add(size_t a, size_t b)
{
	size_t r;

	return __builtin_add_overflow(a, b, &r) ? SIZE_MAX : r;
}

static void *memchr_inv(const void *p, int c, size_t n)
{
	const u8 *s = p;

	for (size_t i = 0; i < n; i++)
		if (s[i] != c)
			return (void *)(s + i);
	return NULL;
}

#include "structs.inc"

static union bpf_attr seen;

static long kern_sys_bpf(int cmd, union bpf_attr *attr, unsigned int size)
{
	(void)cmd;
	memcpy(&seen, attr, size);
	return 0;
}

#include "run.inc"

static int failed;

/* A request whose header says attr_size and nr_bufs, followed by the
 * descriptors given (none if descs is NULL, whatever nr_bufs says), the
 * attr and buffer bytes given, in a heap block exactly as long as the
 * message. */
static void send(const char *name, u32 attr_size, u32 nr_bufs,
		 const u32 (*descs)[2], const u8 *attr, u32 attr_bytes,
		 const u8 *bufs, u32 bufs_bytes, long want)
{
	u32 sent = descs ? nr_bufs : 0;
	u32 len = 16 + sent * 8 + attr_bytes + bufs_bytes;
	struct vsock_bpf_req *req = malloc(len);
	u8 *data_bufs = req->data + sent * 8 + attr_bytes;
	int ok;
	long ret;

	req->op = 1;
	req->arg = BPF_PROG_LOAD;
	req->attr_size = attr_size;
	req->nr_bufs = nr_bufs;
	for (u32 i = 0; i < sent; i++)
		memcpy(req->data + i * 8, descs[i], 8);
	if (attr_bytes)
		memcpy(req->data + sent * 8, attr, attr_bytes);
	if (bufs_bytes)
		memcpy(data_bufs, bufs, bufs_bytes);

	memset(&seen, 0xaa, sizeof(seen));
	ret = vsock_bpf_run(req, len);
	ok = ret == want;
	/* With the two buffers, insns and license must point at them. */
	if (ok && ret == 0 && sent == 2)
		ok = seen.insns == (u64)data_bufs &&
		     seen.license == (u64)(data_bufs + 16) &&
		     seen.expected_attach_type == BPF_TRACE_FENTRY;
	printf("%-44s %4ld %s\n", name, ret, ok ? "ok" : "FAILED");
	failed |= !ok;
	free(req);
}

int main(void)
{
	/* The instructions "r0 = 0; exit", then the license. */
	u8 bufs[20] = { 0xb7, [8] = 0x95, [16] = 'G', 'P', 'L', 0 };
	u32 good[2][2] = { { 8, 16 }, { 16, 4 } };
	u8 attr[256] = { 0 };

	setvbuf(stdout, NULL, _IONBF, 0);
	*(u32 *)(attr + 68) = BPF_TRACE_FENTRY;	/* expected_attach_type */
	printf("sizeof(union bpf_attr) = %zu\n", sizeof(union bpf_attr));

	send("112-byte attr, as Hearth sends", 112, 2, good, attr, 112, bufs, 20, 0);
	send("the whole union", 168, 2, good, attr, 168, bufs, 20, 0);
	send("a longer attr whose tail is zero", 176, 2, good, attr, 176, bufs, 20, 0);
	attr[170] = 1;
	send("a longer attr whose tail is not zero", 176, 2, good, attr, 176, bufs, 20, -E2BIG);
	attr[170] = 0;
	send("a buffer for a field past the union", 176, 1, (u32[][2]){ { 168, 4 } },
	     attr, 176, bufs, 4, -E2BIG);
	send("attr_size 0, attr_off huge", 0, 1, (u32[][2]){ { 0x7ffffff8, 4 } },
	     attr, 0, bufs, 4, -EINVAL);
	send("attr_size 4, attr_off 0", 4, 1, (u32[][2]){ { 0, 4 } }, attr, 4, bufs, 4, -EINVAL);
	send("attr_off not a multiple of 8", 112, 1, (u32[][2]){ { 12, 4 } },
	     attr, 112, bufs, 4, -EINVAL);
	send("attr_off past attr_size", 112, 1, (u32[][2]){ { 112, 4 } },
	     attr, 112, bufs, 4, -EINVAL);
	send("a buffer past the request", 112, 2, (u32[][2]){ { 8, 16 }, { 16, 5 } },
	     attr, 112, bufs, 20, -EINVAL);
	send("an attr past the request", 112, 0, NULL, attr, 100, NULL, 0, -EINVAL);
	send("nr_bufs past the request", 112, 0x20000000, NULL, attr, 0, NULL, 0, -EINVAL);
	send("nr_bufs 0xffffffff", 112, 0xffffffff, NULL, attr, 0, NULL, 0, -EINVAL);
	send("attr_size 0xffffffff", 0xffffffff, 0, NULL, attr, 0, NULL, 0, -EINVAL);
	send("no attr and no buffers", 0, 0, NULL, attr, 0, NULL, 0, 0);
	return failed;
}
