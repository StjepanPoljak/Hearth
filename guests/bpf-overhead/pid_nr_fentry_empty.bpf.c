/* Does nothing, as __task_pid_nr_ns() is called, which getppid() does:
 * the cost of a BPF trampoline. */
__attribute__((section("fentry/__task_pid_nr_ns"), used))
int pid_nr(void *ctx)
{
	return 0;
}
