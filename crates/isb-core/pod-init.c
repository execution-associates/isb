// Supervisor for an OCI pod. Incus discards init's wait status on shutdown.
// Keep the record on the root disk so it survives both shutdown and a
// daemon restart. A single fixed-size pwrite publishes each transition.
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t child, stopping;

// Incus configures eth0 and writes /etc/hosts during OCI startup. Install
// the pod names after that, before any app code or readiness checks run.
static int identity(const char *fqdn, const char *user) {
    char host[64], ip[INET_ADDRSTRLEN];
    size_t len = strcspn(fqdn, ".");
    if (!len || len >= sizeof host)
        return -1;
    memcpy(host, fqdn, len);
    host[len] = '\0';
    if (sethostname(host, len) || setenv("HOSTNAME", host, 1))
        return -1;
    struct ifaddrs *addrs;
    if (getifaddrs(&addrs))
        return -1;
    const char *addr = NULL;
    for (struct ifaddrs *a = addrs; a; a = a->ifa_next) {
        if (a->ifa_addr && a->ifa_addr->sa_family == AF_INET && !strcmp(a->ifa_name, "eth0")) {
            struct sockaddr_in *sin = (struct sockaddr_in *)a->ifa_addr;
            addr = inet_ntop(AF_INET, &sin->sin_addr, ip, sizeof ip);
            break;
        }
    }
    freeifaddrs(addrs);
    if (!addr) {
        errno = EADDRNOTAVAIL;
        return -1;
    }
    int fd = open("/etc/hosts", O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0644);
    if (fd < 0 || dprintf(fd, "127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n%s %s%s%s\n",
                          ip, fqdn, fqdn[len] ? " " : "", fqdn[len] ? host : "") < 0 || close(fd))
        return -1;
    char *end;
    unsigned long uid = strtoul(user, &end, 10);
    if (!*user || *end || uid >= UINT_MAX)
        return -1;
    return setuid((uid_t)uid);
}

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
    if (argc >= 6 && !strcmp(argv[1], "--hostname")) {
        if (identity(argv[2], argv[3])) {
            perror("pod-init: guest identity");
            return 125;
        }
        argv += 3;
        argc -= 3;
    }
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
