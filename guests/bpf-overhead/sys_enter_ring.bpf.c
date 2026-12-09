/* Writes an 8-byte record at every syscall: the cost of the ring buffer.
 * When Hearth falls behind, the ring buffer is full and the reserve
 * fails, which is cheaper: compare the records printed with the calls. */
struct ring_buffer;
extern struct ring_buffer events;

static void *(*bpf_ringbuf_reserve)(void *ringbuf, unsigned long size, unsigned long flags) = (void *) 131;
static void (*bpf_ringbuf_submit)(void *data, unsigned long flags) = (void *) 132;

__attribute__((section("tp_btf/sys_enter"), used))
int sys_enter(void *ctx)
{
	char *rec = bpf_ringbuf_reserve(&events, 8, 0);

	if (!rec)
		return 0;
	rec[0] = 'x';
	rec[1] = 0;
	bpf_ringbuf_submit(rec, 0);
	return 0;
}
