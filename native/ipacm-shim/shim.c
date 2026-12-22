/* SDX75 B31 ipacm compatibility, limited to the route multicast listener.
 * UAPI and hot-start ordering based on the U60 B31 hardware reference. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <linux/netlink.h>
#include <linux/rtnetlink.h>
#include <net/if.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/prctl.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

static __typeof__(recvmsg) *next_recvmsg;
static __typeof__(bind) *next_bind;
static __typeof__(select) *next_select;
static __typeof__(close) *next_close;
static pthread_once_t resolved = PTHREAD_ONCE_INIT;

static void resolve(void)
{
    next_recvmsg = dlsym(RTLD_NEXT, "recvmsg");
    next_bind = dlsym(RTLD_NEXT, "bind");
    next_select = dlsym(RTLD_NEXT, "select");
    next_close = dlsym(RTLD_NEXT, "close");
    if (!next_recvmsg || !next_bind || !next_select || !next_close)
        _exit(127);
}

/* msm_ipa.h encodes the pointer size, not the two-byte payload. */
struct table_id { uint8_t index, memory; };
#define IPA_IOC_CLEANUP _IO(0xcf, 56)
#define IPA_IOC_DEL_NAT_TABLE _IOWR(0xcf, 54, struct table_id *)
#define IPA_IOC_DEL_IPV6CT_TABLE _IOWR(0xcf, 55, struct table_id *)
#define IPA_IOC_QUERY_WLAN_CLIENT _IO(0xcf, 57)

static void ipa(int cleanup)
{
    int fd = open("/dev/ipa", O_RDWR | O_CLOEXEC);
    if (fd < 0)
        return;
    if (cleanup) {
        ioctl(fd, IPA_IOC_CLEANUP, 0);
        for (int memory = 1; memory >= 0; --memory) {
            struct table_id nat = {0, memory}, ct = nat;
            ioctl(fd, IPA_IOC_DEL_NAT_TABLE, &nat);
            ioctl(fd, IPA_IOC_DEL_IPV6CT_TABLE, &ct);
        }
    } else {
        ioctl(fd, IPA_IOC_QUERY_WLAN_CLIENT, 0);
    }
    next_close(fd);
}

__attribute__((constructor)) static void start(void)
{
    unsetenv("LD_PRELOAD");
    pthread_once(&resolved, resolve);
    prctl(PR_SET_NAME, "ipacm", 0UL, 0UL, 0UL);
    ipa(1);
    mkdir("/tmp/mu5250", 0700);
    int pid = open("/tmp/mu5250/ipacm.pid",
                   O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW | O_CLOEXEC, 0600);
    if (pid >= 0) {
        dprintf(pid, "%d\n", getpid());
        next_close(pid);
    }
}

static int route_socket(int fd)
{
    int family, protocol;
    socklen_t size = sizeof(int);
    return !getsockopt(fd, SOL_SOCKET, SO_DOMAIN, &family, &size) &&
           family == AF_NETLINK &&
           !getsockopt(fd, SOL_SOCKET, SO_PROTOCOL, &protocol, &size) &&
           protocol == NETLINK_ROUTE;
}

/* Only ipacm's copy changes. Keep the attribute size and host bits intact. */
static void scrub(void *buf, int left)
{
    struct nlmsghdr *h = buf;
    for (; left >= (int)sizeof(*h) && NLMSG_OK(h, (unsigned)left); h = NLMSG_NEXT(h, left)) {
        if (h->nlmsg_type != RTM_NEWADDR && h->nlmsg_type != RTM_DELADDR)
            continue;
        struct ifaddrmsg *a = NLMSG_DATA(h);
        if (h->nlmsg_len < NLMSG_LENGTH(sizeof(*a)) || a->ifa_family != AF_INET6)
            continue;
        int bytes = IFA_PAYLOAD(h);
        for (struct rtattr *r = IFA_RTA(a); RTA_OK(r, bytes); r = RTA_NEXT(r, bytes)) {
            if ((r->rta_type != IFA_LOCAL && r->rta_type != IFA_ADDRESS) || RTA_PAYLOAD(r) != 16)
                continue;
            uint8_t *ip = RTA_DATA(r);
            if ((ip[0] & 0xfe) == 0xfc || !memcmp(ip, "\x20\x01\x00\x02\x00\x00", 6)) {
                ip[0] = 0xfe;
                ip[1] = 0x80;
            }
        }
    }
}

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int listener = -1, armed;
static int64_t neighbors_at;
/* A bounded FIFO for each tier preserves kernel order within each group. */
struct item {
    struct item *next;
    struct nlmsghdr msg;
};
enum tier { BRIDGE, WAN, WLAN, OTHER, ADDRS, ROUTES, NEIGH, TIERS };
static struct item *head[TIERS], *tail[TIERS];
static unsigned queued;

static int64_t now_ms(void)
{
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (int64_t)t.tv_sec * 1000 + t.tv_nsec / 1000000;
}

static struct item *first(int pop)
{
    for (int i = 0; i < TIERS; ++i) {
        struct item *p = head[i];
        if (p) {
            if (pop) {
                if (!(head[i] = p->next))
                    tail[i] = NULL;
                --queued;
            }
            return p;
        }
    }
    return NULL;
}

static int classify(struct nlmsghdr *h)
{
    struct ifinfomsg *l = NLMSG_DATA(h);
    struct ifaddrmsg *a = NLMSG_DATA(h);
    struct rtmsg *r = NLMSG_DATA(h);
    struct ndmsg *n = NLMSG_DATA(h);
    switch (h->nlmsg_type) {
    case RTM_NEWLINK:
        if (h->nlmsg_len >= NLMSG_LENGTH(sizeof(*l)) &&
            (l->ifi_flags & (IFF_UP | IFF_LOOPBACK)) == IFF_UP) {
            l->ifi_change = ~0U;
            int bytes = IFLA_PAYLOAD(h);
            for (struct rtattr *attr = IFLA_RTA(l); RTA_OK(attr, bytes); attr = RTA_NEXT(attr, bytes)) {
                if (attr->rta_type != IFLA_IFNAME || !memchr(RTA_DATA(attr), 0, RTA_PAYLOAD(attr)))
                    continue;
                const char *name = RTA_DATA(attr);
                if (!strcmp(name, "br-lan")) return BRIDGE;
                if (!strncmp(name, "rmnet_", 6)) return WAN;
                if (!strncmp(name, "wlan", 4) || !strncmp(name, "usb", 3)) return WLAN;
            }
            return OTHER;
        }
        break;
    case RTM_NEWADDR:
        if (h->nlmsg_len >= NLMSG_LENGTH(sizeof(*a)) && a->ifa_scope != RT_SCOPE_HOST) {
            scrub(h, h->nlmsg_len);
            return ADDRS;
        }
        break;
    case RTM_NEWROUTE:
        if (h->nlmsg_len >= NLMSG_LENGTH(sizeof(*r)) && r->rtm_table == RT_TABLE_MAIN &&
            r->rtm_type == RTN_UNICAST) return ROUTES;
        break;
    case RTM_NEWNEIGH:
        if (h->nlmsg_len >= NLMSG_LENGTH(sizeof(*n)) &&
            (n->ndm_state & (NUD_REACHABLE | NUD_STALE | NUD_DELAY | NUD_PROBE | NUD_PERMANENT)))
            return NEIGH;
    }
    return -1;
}

static void enqueue(struct nlmsghdr *h)
{
    int t = classify(h);
    if (t < 0 || queued >= 512)
        return;
    struct item *p = malloc(sizeof(*p) + NLMSG_PAYLOAD(h, 0));
    if (!p)
        return;
    memcpy(&p->msg, h, h->nlmsg_len);
    p->msg.nlmsg_flags = p->msg.nlmsg_pid = p->msg.nlmsg_seq = 0;
    p->next = NULL;
    if (tail[t]) tail[t]->next = p;
    else head[t] = p;
    tail[t] = p;
    ++queued;
}

static void dump(int fd, void *buf, unsigned kind, int family)
{
    struct sockaddr_nl kernel = {.nl_family = AF_NETLINK};
    struct {
        struct nlmsghdr h;
        struct rtgenmsg gen;
    } q = {
        .h = {.nlmsg_len = NLMSG_LENGTH(sizeof(struct rtgenmsg)), .nlmsg_type = kind,
              .nlmsg_flags = NLM_F_REQUEST | NLM_F_DUMP, .nlmsg_seq = kind * 256 + family},
        .gen = {.rtgen_family = family}
    };
    if (sendto(fd, &q, q.h.nlmsg_len, 0, (void *)&kernel, sizeof(kernel)) < 0)
        return;
    for (;;) {
        struct sockaddr_nl peer = {0};
        socklen_t len = sizeof(peer);
        int left = recvfrom(fd, buf, 65536, 0, (void *)&peer, &len);
        if (left <= 0 || peer.nl_pid)
            return;
        struct nlmsghdr *h = buf;
        for (; left >= (int)sizeof(*h) && NLMSG_OK(h, (unsigned)left); h = NLMSG_NEXT(h, left)) {
            if (h->nlmsg_seq != q.h.nlmsg_seq) continue;
            if (h->nlmsg_type == NLMSG_DONE || h->nlmsg_type == NLMSG_ERROR) return;
            enqueue(h);
        }
    }
}

static void snapshot(int neighbors)
{
    int fd = socket(AF_NETLINK, SOCK_RAW | SOCK_CLOEXEC, NETLINK_ROUTE);
    if (fd < 0) return;
    struct timeval limit = {.tv_usec = 300000};
    void *buf = malloc(65536);
    if (buf && !setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &limit, sizeof(limit))) {
        if (neighbors) {
            dump(fd, buf, RTM_GETNEIGH, AF_INET);
            dump(fd, buf, RTM_GETNEIGH, AF_INET6);
        } else {
            dump(fd, buf, RTM_GETLINK, AF_UNSPEC);
            dump(fd, buf, RTM_GETADDR, AF_INET);
            dump(fd, buf, RTM_GETADDR, AF_INET6);
            dump(fd, buf, RTM_GETROUTE, AF_INET);
            dump(fd, buf, RTM_GETROUTE, AF_INET6);
        }
    }
    free(buf);
    next_close(fd);
}

static void advance(void)
{
    if (!queued && neighbors_at && now_ms() >= neighbors_at) {
        neighbors_at = 0;
        ipa(0);
        snapshot(1);
    }
    if (!queued && !neighbors_at) listener = -1;
}

int bind(int fd, const struct sockaddr *addr, socklen_t len)
{
    pthread_once(&resolved, resolve);
    int rc = next_bind(fd, addr, len);
    int saved = errno;
    if (!rc && addr && len >= sizeof(struct sockaddr_nl) && addr->sa_family == AF_NETLINK &&
        ((const struct sockaddr_nl *)addr)->nl_groups && route_socket(fd)) {
        pthread_mutex_lock(&lock);
        if (!armed) {
            armed = 1;
            listener = fd;
            snapshot(0);
            ipa(0);
            neighbors_at = now_ms() + 450;
        }
        pthread_mutex_unlock(&lock);
    }
    errno = saved;
    return rc;
}

int select(int nfds, fd_set *rd, fd_set *wr, fd_set *ex, struct timeval *tv)
{
    pthread_once(&resolved, resolve);
    pthread_mutex_lock(&lock);
    int fd = listener;
    if (!rd || fd < 0 || fd >= nfds || fd >= FD_SETSIZE || !FD_ISSET(fd, rd)) {
        pthread_mutex_unlock(&lock);
        return next_select(nfds, rd, wr, ex, tv);
    }
    int64_t wait = queued ? 0 : neighbors_at - now_ms();
    pthread_mutex_unlock(&lock);
    struct timeval deadline = {.tv_usec = wait > 0 ? wait * 1000 : 0};
    if (tv && !tv->tv_sec && tv->tv_usec < deadline.tv_usec) deadline = *tv;
    int rc = next_select(nfds, rd, wr, ex, &deadline);
    if (rc < 0) return rc;
    pthread_mutex_lock(&lock);
    if (listener == fd) {
        advance();
        if (queued && !FD_ISSET(fd, rd)) {
            FD_SET(fd, rd);
            ++rc;
        }
    }
    pthread_mutex_unlock(&lock);
    return rc;
}

int close(int fd)
{
    pthread_once(&resolved, resolve);
    pthread_mutex_lock(&lock);
    if (fd >= 0 && listener == fd) {
        while (queued) free(first(1));
        neighbors_at = 0;
        listener = -1;
    }
    pthread_mutex_unlock(&lock);
    return next_close(fd);
}

static size_t transfer(struct msghdr *m, unsigned char *buf, size_t len, int scatter)
{
    size_t done = 0;
    for (int i = 0; i < m->msg_iovlen && done < len; ++i) {
        struct iovec v = m->msg_iov[i];
        size_t n = len - done < v.iov_len ? len - done : v.iov_len;
        if (!n) continue;
        if (scatter) memcpy(v.iov_base, buf + done, n);
        else memcpy(buf + done, v.iov_base, n);
        done += n;
    }
    return done;
}

ssize_t recvmsg(int fd, struct msghdr *msg, int flags)
{
    pthread_once(&resolved, resolve);
    pthread_mutex_lock(&lock);
    if (listener == fd && fd >= 0 && msg && msg->msg_iov && msg->msg_iovlen > 0) {
        advance();
        struct item *p = first(!(flags & MSG_PEEK));
        if (p) {
            size_t len = p->msg.nlmsg_len;
            size_t n = transfer(msg, (unsigned char *)&p->msg, len, 1);
            struct sockaddr_nl peer = {.nl_family = AF_NETLINK};
            if (msg->msg_name) {
                memcpy(msg->msg_name, &peer, msg->msg_namelen < sizeof(peer) ? msg->msg_namelen : sizeof(peer));
                msg->msg_namelen = sizeof(peer);
            }
            msg->msg_flags = n < len ? MSG_TRUNC : 0;
            msg->msg_controllen = 0;
            if (!(flags & MSG_PEEK)) {
                free(p);
                if (!queued && neighbors_at) {
                    ipa(0);
                    neighbors_at = now_ms() + 450;
                }
                advance();
            }
            pthread_mutex_unlock(&lock);
            return flags & MSG_TRUNC ? (ssize_t)len : (ssize_t)n;
        }
    }
    pthread_mutex_unlock(&lock);
    ssize_t n = next_recvmsg(fd, msg, flags);
    int saved = errno;
    if (n > 0 && n <= INT32_MAX && msg->msg_iovlen && route_socket(fd)) {
        if (msg->msg_iov[0].iov_len >= (size_t)n)
            scrub(msg->msg_iov[0].iov_base, (int)n);
        else {
            unsigned char *buf = malloc(n);
            if (buf) {
                size_t bytes = transfer(msg, buf, n, 0);
                scrub(buf, bytes);
                transfer(msg, buf, bytes, 1);
                free(buf);
            }
        }
    }
    errno = saved;
    return n;
}
