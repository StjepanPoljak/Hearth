/* Writes the name of every program the guest runs to Hearth's ring
 * buffer, from the sched_process_exec tracepoint.
 *
 *   clang -O2 -target bpf -c exec.bpf.c -o exec.bpf.o
 *
 * No headers and no libbpf: Hearth loads the one tp_btf/ section,
 * attached to the tracepoint it names, and points every map reference
 * in it to the ring buffer it made. */

struct ring_buffer;
extern struct ring_buffer events;

/* BPF helpers, by number; see include/uapi/linux/bpf.h. */
static long (*bpf_get_current_comm)(void *buf, unsigned int size) = (void *) 16;
static void *(*bpf_ringbuf_reserve)(void *ringbuf, unsigned long size, unsigned long flags) = (void *) 131;
static void (*bpf_ringbuf_submit)(void *data, unsigned long flags) = (void *) 132;

__attribute__((section("tp_btf/sched_process_exec"), used))
int exec(void *ctx)
{
	/* The task's name, which exec has already set to the new program's. */
	char *comm = bpf_ringbuf_reserve(&events, 16, 0);

	if (!comm)
		return 0;
	bpf_get_current_comm(comm, 16);
	bpf_ringbuf_submit(comm, 0);
	return 0;
}
