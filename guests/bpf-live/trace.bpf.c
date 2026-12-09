/* Two programs, sharing one ring buffer: one writes the name of each
 * program the guest runs, the other each file a task opens. Each record
 * starts with VERSION, so a reloaded build shows as such.
 *
 *   clang -O2 -target bpf -DVERSION=2 -c trace.bpf.c -o trace.bpf.o
 */

#ifndef VERSION
#define VERSION 1
#endif

struct ring_buffer;
extern struct ring_buffer events;

/* BPF helpers, by number; see include/uapi/linux/bpf.h. */
static long (*bpf_get_current_comm)(void *buf, unsigned int size) = (void *) 16;
static void *(*bpf_ringbuf_reserve)(void *ringbuf, unsigned long size, unsigned long flags) = (void *) 131;
static void (*bpf_ringbuf_submit)(void *data, unsigned long flags) = (void *) 132;
static long (*bpf_probe_read_user_str)(void *dst, unsigned int size, const void *src) = (void *) 114;

/* "vN what ", byte by byte: a string constant would be a second map,
 * .rodata, which Hearth does not make. */
static char *label(char *rec, char a, char b, char c, char d)
{
	rec[0] = 'v';
	rec[1] = '0' + VERSION;
	rec[2] = ' ';
	rec[3] = a;
	rec[4] = b;
	rec[5] = c;
	rec[6] = d;
	rec[7] = ' ';
	return rec + 8;
}

__attribute__((section("tp_btf/sched_process_exec"), used))
int exec(void *ctx)
{
	char *rec = bpf_ringbuf_reserve(&events, 8 + 16, 0);

	if (!rec)
		return 0;
	bpf_get_current_comm(label(rec, 'e', 'x', 'e', 'c'), 16);
	bpf_ringbuf_submit(rec, 0);
	return 0;
}

/* do_sys_openat2(int dfd, const char __user *filename, struct open_how *how):
 * an fentry program gets the arguments as an array of u64. */
__attribute__((section("fentry/do_sys_openat2"), used))
int open(unsigned long long *ctx)
{
	char *rec = bpf_ringbuf_reserve(&events, 8 + 64, 0);

	if (!rec)
		return 0;
	bpf_probe_read_user_str(label(rec, 'o', 'p', 'e', 'n'), 64, (void *)ctx[1]);
	bpf_ringbuf_submit(rec, 0);
	return 0;
}
