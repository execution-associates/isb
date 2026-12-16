// Supervisor for an OCI pod. Incus discards init's wait status on shutdown.
// Keep the record on the root disk so it survives both shutdown and a
// daemon restart. A single fixed-size pwrite publishes each transition.
#include <errno.h>
#include <fcntl.h>
#include <grp.h>
#include <sys/stat.h>
#include <limits.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mount.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t child, stopping;
// Apply Kubernetes group access to the mount root only. Keep existing data
// modes intact (notably PostgreSQL's private PGDATA directory).
static int volume_group(const char *group, const char *path) {
    char *end;
    unsigned long gid = strtoul(group, &end, 10);
    if (!*group || *end || gid >= UINT_MAX)
        return -1;
    int fd = open(path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
    struct stat st;
    if (fd < 0 || fstat(fd, &st) || fchown(fd, (uid_t)-1, (gid_t)gid) ||
        fchmod(fd, (st.st_mode & 0777) | 02770))
        return -1;
    close(fd);
    gid_t supplemental = (gid_t)gid;
    return setgroups(1, &supplemental);
}

// Keep the projected directory private to this stage even when /run is a
// pod-wide emptyDir. Never copy credentials into the shared volume.
static int service_account(void) {
    const char *dirs[] = {"/var/run/secrets", "/var/run/secrets/kubernetes.io",
                          "/var/run/secrets/kubernetes.io/serviceaccount"};
    for (unsigned i = 0; i < sizeof dirs / sizeof *dirs; i++) {
        struct stat st;
        if ((mkdir(dirs[i], 0755) && errno != EEXIST) || lstat(dirs[i], &st) || !S_ISDIR(st.st_mode))
            return -1;
    }
    return mount("/etc/isb/serviceaccount", dirs[2], NULL, MS_BIND, NULL);
}


// Incus names the UTS namespace after the instance. Set the short
// hostname before the app starts, then drop to its configured uid.
static int identity(const char *fqdn) {
    char host[64];
    size_t len = strcspn(fqdn, ".");
    if (!len || len >= sizeof host)
        return -1;
    memcpy(host, fqdn, len);
    host[len] = '\0';
    if (sethostname(host, len) || setenv("HOSTNAME", host, 1)) {
        perror("pod-init: set hostname");
        return -1;
    }
    // Incus mounts its own hosts file at startup. Overlay the pod file
    // within the guest mount namespace so the Incus copy stays intact.
    if (mount("/etc/isb/pod-hosts", "/etc/hosts", NULL, MS_BIND, NULL)) {
        perror("pod-init: mount hosts");
        return -1;
    }
    return 0;
}

// Incus mounts a fresh /dev at boot. Prepare Kubernetes' default message
// file before dropping privileges, without following an existing path.
static int prepare_user(const char *user) {
    char *end;
    unsigned long uid = strtoul(user, &end, 10);
    if (!*user || *end || uid >= UINT_MAX)
        return -1;
    int fd = open("/dev/termination-log", O_CREAT | O_EXCL | O_WRONLY | O_CLOEXEC | O_NOFOLLOW, 0600);
    if (fd < 0) {
        if (errno != EEXIST)
            return -1;
    } else {
        if (fchown(fd, (uid_t)uid, (gid_t)-1))
            return -1;
        close(fd);
    }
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
    if (argc >= 7 && !strcmp(argv[1], "--hostname")) {
        if (identity(argv[2])) {
            perror("pod-init: guest identity");
            return 125;
        }
        argv += 2;
        argc -= 2;
    }
    while (argc >= 6) {
        int consumed;
        if (!strcmp(argv[1], "--fs-group")) {
            if (volume_group(argv[2], argv[3])) {
                perror("pod-init: volume group");
                return 125;
            }
            consumed = 3;
        } else if (!strcmp(argv[1], "--service-account")) {
            if (service_account()) {
                perror("pod-init: service account");
                return 125;
            }
            consumed = 1;
        } else {
            break;
        }
        argc -= consumed;
        argv += consumed;
    }
    if (argc < 5 || strcmp(argv[1], "--uid"))
        return 125;
    if (prepare_user(argv[2])) {
        perror("pod-init: prepare user");
        return 125;
    }
    argv += 2;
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
