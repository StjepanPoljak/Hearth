/* Does nothing, as __task_pid_nr_ns() returns, in what getppid() does:
 * the cost of a BPF trampoline. */
__attribute__((section("fexit/__task_pid_nr_ns"), used))
int pid_nr(void *ctx)
{
	return 0;
}
