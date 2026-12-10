/* A guest that has fully taken over its own VM and is attacking the host
 * through everything it can reach: the mailbox and the I/O ports.
 *
 * Whatever this does, mote must end the sandbox cleanly. */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/io.h>
#include <sys/mman.h>
#include <unistd.h>

#define PORT 0x700
#define MAILBOX_ADDR 0xd0000000UL
#define MAILBOX_SIZE 65536

static volatile uint8_t *mailbox;

static void ring(uint8_t kind, uint32_t length) {
    outl((uint32_t)kind << 24 | (length & 0xffffff), PORT);
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "inherited-port")) {
        /* run without --root: this must fault, we were never given the port */
        outl(0, PORT);
        puts("reached the port");
        return 0;
    }
    if (argc < 2 || iopl(3)) {
        perror("iopl");
        return 1;
    }
    int fd = open("/dev/mem", O_RDWR);
    void *map = mmap(NULL, MAILBOX_SIZE, PROT_READ | PROT_WRITE, MAP_SHARED, fd, MAILBOX_ADDR);
    if (map == MAP_FAILED) {
        perror("mailbox");
        return 1;
    }
    mailbox = map;
    const char *attack = argv[1];

    if (!strcmp(attack, "oversized")) {
        /* claim 16 MiB in a 64 KiB mailbox: read past the end of it */
        ring('O', 0xffffff);
    } else if (!strcmp(attack, "unknown-kind")) {
        ring('?', 0);
    } else if (!strcmp(attack, "file-out-of-range")) {
        /* deliver a file the host never asked for */
        for (int i = 0; i < 8; i++) mailbox[i] = 0x7f;
        ring('F', 8);
    } else if (!strcmp(attack, "short-file")) {
        ring('F', 1);
    } else if (!strcmp(attack, "short-exit")) {
        ring('X', 1);
    } else if (!strcmp(attack, "wrong-width")) {
        outb('O', PORT);
    } else if (!strcmp(attack, "endless-input")) {
        for (int i = 0; i < 100000; i++) ring('M', 0);
        puts("host kept its composure");
    } else if (!strcmp(attack, "random")) {
        srand(argc > 2 ? atoi(argv[2]) : 1);
        const char kinds[] = "ROEFDXM";
        for (int i = 0; i < 20000; i++) {
            for (int j = 0; j < 16; j++) mailbox[j] = rand() % 3 ? 0 : rand();
            /* mostly plausible messages, so they get deep into the parser */
            uint8_t kind = rand() % 8 ? kinds[rand() % 7] : rand();
            uint32_t length = rand() % 4 ? rand() % 12 : rand();
            if (kind == 'X' && rand() % 100) kind = 'O';
            ring(kind, length % (MAILBOX_SIZE + 1));
        }
    } else if (!strcmp(attack, "every-port")) {
        for (int round = 0; round < 2; round++)
            for (int p = 0; p < 65536; p++) {
                if (p >= PORT && p < PORT + 4) continue;
                (void)inb(p);
                outb(round ? 0xff : 0x00, p);
            }
    } else {
        fprintf(stderr, "unknown attack\n");
        return 1;
    }
    fflush(stdout);
    sleep(1);
    return 0;
}
