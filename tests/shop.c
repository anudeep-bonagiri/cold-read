// A program with three things wrong with it, for tests/live.sh. Static, so that it runs in any image.
//   two threads that each hold the lock the other wants
//   a thread that never leaves its processor
//   a child that deletes its own file and takes the name of a kernel thread, as a program does that does not want to
//   be found (tests/hide.c keeps it out of `ps`)
#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <unistd.h>

static pthread_mutex_t accounts = PTHREAD_MUTEX_INITIALIZER, ledger = PTHREAD_MUTEX_INITIALIZER;

static void *pay(void *_) {
	pthread_mutex_lock(&accounts);
	sleep(1);
	pthread_mutex_lock(&ledger);
	return _;
}

static void *audit(void *_) {
	pthread_mutex_lock(&ledger);
	sleep(1);
	pthread_mutex_lock(&accounts);
	return _;
}

__attribute__((noinline)) static void count_forever(void) {
	// in a register, so that how far it came is nowhere in the machine's memory
#ifdef __aarch64__
	__asm__ volatile("mov x19, #0\n1: add x19, x19, #1\n b 1b" ::: "x19");
#else
	__asm__ volatile("xor %%rbx, %%rbx\n1: inc %%rbx\n jmp 1b" ::: "rbx");
#endif
}

static void *spin(void *_) {
	count_forever();
	return _;
}

static void hide(void) {
	prctl(PR_SET_NAME, "kworker/u9:3");
	int secret = open("/tmp/secret.txt", O_CREAT | O_RDWR, 0600);
	write(secret, "the plan\n", 9);
	unlink("/tmp/secret.txt");
	for (;;)
		pause();
}

int main(int count, char **words) {
	if (count > 1 && !strcmp(words[1], "hide")) {
		unlink(words[0]);
		hide();
	}
	if (count > 1 && fork() == 0) {
		execl(words[1], words[1], "hide", NULL);
		_exit(1);
	}
	void *(*work[])(void *) = {pay, audit, spin};
	const char *names[] = {"pay", "audit", "spin"};
	pthread_t threads[3];
	for (int i = 0; i < 3; i++) {
		pthread_create(&threads[i], NULL, work[i], NULL);
		pthread_setname_np(threads[i], names[i]);
	}
	pthread_join(threads[0], NULL);
}
