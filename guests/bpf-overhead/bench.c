/*
 * Times the events the BPF programs here attach to: getppid() syscalls,
 * each one a sys_enter tracepoint hit and a call of __x64_sys_getppid,
 * and fork+exec of /bin/true, each one a sched_process_exec. The results
 * are printed a second after the last, when Hearth has printed what the
 * program wrote, so the two don't mix on the console.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define SYSCALLS	1000000
#define EXECS		2000
#define ROUNDS		3

static double now_ns(void)
{
	struct timespec ts;

	clock_gettime(CLOCK_MONOTONIC, &ts);
	return ts.tv_sec * 1e9 + ts.tv_nsec;
}

int main(void)
{
	char out[2 * ROUNDS][64];
	double t;
	int r, i;

	for (r = 0; r < ROUNDS; r++) {
		t = now_ns();
		/* Not getppid(), in case the C library ever caches it. */
		for (i = 0; i < SYSCALLS; i++)
			syscall(SYS_getppid);
		snprintf(out[r], sizeof(out[r]), "bench: getppid %.1f ns",
			 (now_ns() - t) / SYSCALLS);
	}
	for (r = 0; r < ROUNDS; r++) {
		t = now_ns();
		for (i = 0; i < EXECS; i++) {
			pid_t pid = fork();

			if (!pid) {
				execl("/bin/true", "true", (char *)NULL);
				_exit(127);
			}
			waitpid(pid, NULL, 0);
		}
		snprintf(out[ROUNDS + r], sizeof(out[r]), "bench: fork+exec %.1f us",
			 (now_ns() - t) / EXECS / 1000);
	}
	sleep(1);
	for (r = 0; r < 2 * ROUNDS; r++)
		puts(out[r]);
	return 0;
}
