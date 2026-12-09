/* Does nothing, at every syscall: the cost of being attached. */
__attribute__((section("tp_btf/sys_enter"), used))
int sys_enter(void *ctx)
{
	return 0;
}
