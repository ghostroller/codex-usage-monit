/* Linux sampler for measure-managed-startup.py. A small native parent keeps its
 * own pre-exec memory footprint below the application's peak RSS. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

struct io_counts {
    unsigned long long logical, storage;
    ssize_t proc_bytes;
};

static void fail(const char *operation) {
    perror(operation);
    exit(1);
}

static struct io_counts read_io(int fd) {
    char buffer[1024];
    if (lseek(fd, 0, SEEK_SET) < 0) fail("rewind /proc/self/io");
    ssize_t size = read(fd, buffer, sizeof(buffer) - 1);
    if (size <= 0 || (size_t)size == sizeof(buffer) - 1) fail("read /proc/self/io");
    buffer[size] = '\0';
    struct io_counts result = {.proc_bytes = size};
    const char *storage = strstr(buffer, "\nread_bytes: ");
    if (!storage || sscanf(buffer, "rchar: %llu", &result.logical) != 1 ||
        sscanf(storage, "\nread_bytes: %llu", &result.storage) != 1) {
        fprintf(stderr, "unrecognized /proc/self/io counters\n");
        exit(1);
    }
    return result;
}

static long long monotonic_ns(void) {
    struct timespec time;
    if (clock_gettime(CLOCK_MONOTONIC, &time)) fail("clock_gettime");
    return time.tv_sec * 1000000000LL + time.tv_nsec;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    int counters = open("/proc/self/io", O_RDONLY | O_CLOEXEC);
    int sink = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (counters < 0 || sink < 0) fail("open sampling files");
    struct io_counts before = read_io(counters);
    long long start = monotonic_ns();
    pid_t child = fork();
    if (child < 0) fail("fork");
    if (child == 0) {
        if (dup2(sink, STDOUT_FILENO) < 0) _exit(126);
        execl(argv[1], argv[1], "-V", (char *)NULL);
        _exit(127);
    }
    int status;
    struct rusage usage;
    if (wait4(child, &status, 0, &usage) != child) fail("wait4");
    long long elapsed = monotonic_ns() - start;
    if (!WIFEXITED(status) || WEXITSTATUS(status) != 0) return 1;
    /* Linux adds the waited-for child's I/O to its parent. Subtract our own
     * first procfs read; the second read is charged after it returns. */
    struct io_counts after = read_io(counters);
    printf("%lld %llu %llu %ld\n", elapsed,
           after.logical - before.logical - before.proc_bytes,
           after.storage - before.storage, usage.ru_maxrss);
    return 0;
}
