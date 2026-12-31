// Programs that wait for good, one for each way there is to: waits KIND. Each says by its name which it is.
#include <fcntl.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/file.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static char block[1 << 20];

static void *holds(void *_) {
	pthread_mutex_lock(&lock);
	for (;;) pause();
}

int main(int count, char **words) {
	const char *kind = count > 1 ? words[1] : "";
	int down[2], up[2];
	pthread_t thread;
	prctl(PR_SET_NAME, kind);
	if (!strcmp(kind, "forked")) {
		// a thread holds a lock, the program is forked, and the child wants the lock: nobody in it has it to give back
		pthread_create(&thread, NULL, holds, NULL);
		usleep(200000);
		if (fork() == 0) {
			prctl(PR_SET_NAME, "forked-child");
			pthread_mutex_lock(&lock);
		}
		for (;;) pause();
	} else if (!strcmp(kind, "twice")) {
		pthread_mutex_lock(&lock);
		pthread_mutex_lock(&lock);
	} else if (!strcmp(kind, "pipes")) {
		// the oldest mistake with a child process: wait for it to end, and do not read what it says
		if (pipe(up)) return 1;
		pid_t child = fork();
		if (child == 0) {
			prctl(PR_SET_NAME, "pipes-child");
			close(up[0]);
			if (write(up[1], block, sizeof block) < 0) return 1;
			return 0;
		}
		close(up[1]);
		waitpid(child, NULL, 0);
	} else if (!strcmp(kind, "sockets")) {
		// two that both write before they read
		if (socketpair(AF_UNIX, SOCK_STREAM, 0, down)) return 1;
		int me = fork() == 0;
		prctl(PR_SET_NAME, me ? "sockets-child" : kind);
		close(down[!me]);
		if (write(down[me], block, sizeof block) < 0) return 1;
	} else if (!strcmp(kind, "files")) {
		int one = open("/tmp/files.lock", O_CREAT | O_RDWR, 0600);
		if (fork() == 0) {
			prctl(PR_SET_NAME, "files-child");
			int own = open("/tmp/files.lock", O_RDWR);
			usleep(200000);
			flock(own, LOCK_EX);
			return 0;
		}
		flock(one, LOCK_EX);
		wait(NULL);
	}
	return 0;
}
