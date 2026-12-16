// Supervisor for an OCI pod. Incus discards init's wait status on shutdown.
// Keep the record on the root disk so it survives both shutdown and a
// daemon restart. A single fixed-size pwrite publishes each transition.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t child, stopping;

static void forward(int sig) {
    int saved = errno;
    if (sig == SIGTERM || sig == SIGINT || sig == SIGQUIT)
        stopping = sig;
    if (child > 0)
        kill(child, sig);
    errno = saved;
}

static void record(int fd, unsigned restarts, int code) {
    char buf[32];
    int n = snprintf(buf, sizeof buf, "%010u %04d\n", restarts, code);
    if (pwrite(fd, buf, n, 0) != n) {
        perror("pod-init: write status");
        _exit(125);
    }
}

int main(int argc, char **argv) {
    if (argc < 3)
        return 125;
    int fd = open("/etc/isb/pod-status", O_WRONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) {
        perror("pod-init: open status");
        return 125;
    }
    int signals[] = {SIGTERM, SIGQUIT, SIGINT, SIGHUP, SIGUSR1, SIGUSR2, SIGWINCH};
    struct sigaction action = {.sa_handler = forward, .sa_flags = SA_RESTART};
    sigemptyset(&action.sa_mask);
    for (unsigned i = 0; i < sizeof signals / sizeof *signals; i++)
        sigaction(signals[i], &action, NULL);

    unsigned delay = 10;
    for (unsigned restarts = 0;; restarts++) {
        struct timespec started, ended;
        clock_gettime(CLOCK_MONOTONIC, &started);
        if (restarts > 0)
            fprintf(stderr, "\036isb-pod-restart:%u\037\n", restarts);
        pid_t pid = fork();
        if (pid == 0) {
            setpgid(0, 0);
            execvp(argv[2], argv + 2);
            int code = errno == ENOENT ? 127 : 126;
            perror(argv[2]);
            _exit(code);
        }
        if (pid < 0) {
            record(fd, restarts ? restarts - 1 : 0, 125);
            return 125;
        }
        setpgid(pid, pid);
        child = pid;
        if (stopping)
            kill(pid, stopping);
        record(fd, restarts, -1);
        int status;
        for (;;) {
            pid_t done = wait(&status); // Reap orphans as well.
            if (done == pid)
                break;
            if (done < 0 && errno != EINTR)
                return 125;
        }
        child = 0;
        int code = WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
        if (stopping || !strcmp(argv[1], "no") || (!code && !strcmp(argv[1], "on-failure"))) {
            record(fd, restarts, code);
            return code;
        }
        // Incus supplies PID 1. Clean up only this attempt's process group.
        kill(-pid, SIGKILL);
        record(fd, restarts, -2);
        clock_gettime(CLOCK_MONOTONIC, &ended);
        if (ended.tv_sec - started.tv_sec >= 600)
            delay = 10;
        unsigned remaining = delay;
        while (remaining && !stopping)
            remaining = sleep(remaining);
        if (stopping) {
            record(fd, restarts, code);
            return 128 + stopping;
        }
        delay = delay < 150 ? 2 * delay : 300;
    }
}
