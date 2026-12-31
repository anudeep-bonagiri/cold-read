// Does a known amount of writing between two points: 20 MiB of its memory, a file of 5 MiB, and one line that says how
// much money there is. Starts when /tmp/go is there, and makes /tmp/done.
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#define MIB (1 << 20)
static char account[64] = "account 7: balance 1250.00";
int main(void) {
	char *room = mmap(0, 32 * MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0), *kept = malloc(100000);
	memset(room, 'a', 32 * MIB);
	memset(kept, 'k', 100000);
	close(open("/tmp/ready", O_CREAT | O_WRONLY, 0644));
	while (access("/tmp/go", F_OK)) usleep(20000);
	strcpy(account, "account 7: balance 0.00");
	memset(room + 4 * MIB, 'b', 20 * MIB);
	int log = open("/tmp/ledger.log", O_CREAT | O_WRONLY, 0644);
	for (int i = 0; i < 5; i++) if (write(log, room + 8 * MIB, MIB) != MIB) return 1;
	close(open("/tmp/done", O_CREAT | O_WRONLY, 0644));
	for (;;) pause();
}
