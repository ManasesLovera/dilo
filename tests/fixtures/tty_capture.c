/* Logs raw bytes read from the terminal in raw mode, one line per read. */
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <unistd.h>

static void append_line(const char *line) {
    const char *path = getenv("DILO_TTY_LOG");
    if (!path || !*path) {
        return;
    }
    int fd = open(path, O_WRONLY | O_CREAT | O_APPEND, 0644);
    if (fd < 0) {
        return;
    }
    size_t len = strlen(line);
    ssize_t written = 0;
    while (written < (ssize_t)len) {
        ssize_t n = write(fd, line + written, len - (size_t)written);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        written += n;
    }
    close(fd);
}

int main(void) {
    struct termios tio;
    if (tcgetattr(STDIN_FILENO, &tio) != 0) {
        return 3;
    }
    cfmakeraw(&tio);
    if (tcsetattr(STDIN_FILENO, TCSANOW, &tio) != 0) {
        return 4;
    }
    append_line("ready\n");
    for (;;) {
        unsigned char buf[256];
        ssize_t n = read(STDIN_FILENO, buf, sizeof(buf));
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            break;
        }
        if (n == 0) {
            break;
        }
        char line[3 * 256 + 16];
        size_t at = 0;
        at += (size_t)snprintf(line + at, sizeof(line) - at, "bytes");
        for (ssize_t i = 0; i < n && at + 4 < sizeof(line); i++) {
            at += (size_t)snprintf(line + at, sizeof(line) - at, " %02x", buf[i]);
        }
        at += (size_t)snprintf(line + at, sizeof(line) - at, "\n");
        append_line(line);
    }
    return 0;
}
