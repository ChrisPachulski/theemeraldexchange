/* A preloaded library that keeps a service on this machine and writes down
 * every address it tries to reach. Used only by the security suite.
 *
 *   NETJAIL_LOG    file: "dns <name>" and "connect <ip> <port>" lines
 *   NETJAIL_WORLD  loopback port that answers for every public host
 *
 * Names resolve without DNS. "v4-10-0-0-1.table.example.com" and
 * "v6-<32 hex digits>.table.example.com" resolve to the address they spell;
 * "rebind..." is public the first time a process asks and loopback after;
 * every other name is public. Loopback connections are real. Anything else is
 * refused. Listeners are moved to loopback; NETJAIL_BIND replaces port 8000,
 * which one service cannot be told to change. */
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

#define PUBLIC "93.184.216.34"

/* How often a name has been looked up before in this process. */
static int asked(const char *name) {
  static struct { char name[96]; int n; } seen[64];
  for (int i = 0; i < 64; i++) {
    if (!seen[i].name[0]) snprintf(seen[i].name, sizeof seen[i].name, "%s", name);
    if (!strncmp(seen[i].name, name, sizeof seen[i].name - 1)) return seen[i].n++;
  }
  return 0;
}

static void note(const char *line) {
  const char *path = getenv("NETJAIL_LOG");
  if (!path) return;
  int fd = open(path, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0600);
  if (fd < 0) return;
  ssize_t ignored = write(fd, line, strlen(line));
  (void)ignored;
  close(fd);
}

int getaddrinfo(const char *node, const char *service, const struct addrinfo *hints, struct addrinfo **res) {
  static int (*real)(const char *, const char *, const struct addrinfo *, struct addrinfo **);
  if (!real) real = dlsym(RTLD_NEXT, "getaddrinfo");
  unsigned char tmp[16];
  if (!node || !*node || inet_pton(AF_INET, node, tmp) == 1 || inet_pton(AF_INET6, node, tmp) == 1)
    return real(node, service, hints, res);
  char line[512];
  snprintf(line, sizeof line, "dns %.400s\n", node);
  note(line);
  char to[64] = PUBLIC;
  unsigned a, b, c, d;
  /* The C library's own odd spellings (127.1, 0x7f.1) stay what they are. */
  struct in_addr odd;
  if (inet_aton(node, &odd)) return real(node, service, hints, res);
  if (strcasestr(node, "localhost")) strcpy(to, "127.0.0.1");
  else if (sscanf(node, "v4-%u-%u-%u-%u.", &a, &b, &c, &d) == 4) snprintf(to, sizeof to, "%u.%u.%u.%u", a, b, c, d);
  else if (!strncmp(node, "v6-", 3) && strlen(node) > 35) {
    for (int i = 0; i < 16; i++) {
      unsigned v = 0;
      sscanf(node + 3 + 2 * i, "%2x", &v);
      tmp[i] = (unsigned char)v;
    }
    inet_ntop(AF_INET6, tmp, to, sizeof to);
  } else if (!strncmp(node, "rebind", 6) && asked(node)) strcpy(to, "127.0.0.1");
  struct addrinfo h;
  memset(&h, 0, sizeof h);
  if (hints) h = *hints;
  h.ai_flags &= ~(AI_ADDRCONFIG | AI_CANONNAME);
  h.ai_family = AF_UNSPEC;
  return real(to, service, &h, res);
}

static int no_v6;

/* A machine without IPv6 still has to show which v6 addresses were tried. */
int socket(int domain, int type, int protocol) {
  static int (*real)(int, int, int);
  if (!real) real = dlsym(RTLD_NEXT, "socket");
  int fd = real(domain, type, protocol);
  if (fd >= 0 || domain != AF_INET6) return fd;
  no_v6 = 1;
  return real(AF_INET, type, protocol);
}

int connect(int fd, const struct sockaddr *addr, socklen_t len) {
  static int (*real)(int, const struct sockaddr *, socklen_t);
  if (!real) real = dlsym(RTLD_NEXT, "connect");
  if (addr->sa_family != AF_INET && addr->sa_family != AF_INET6) return real(fd, addr, len);
  char ip[64] = "", line[128];
  unsigned port;
  int loop;
  if (addr->sa_family == AF_INET) {
    const struct sockaddr_in *in = (const struct sockaddr_in *)addr;
    inet_ntop(AF_INET, &in->sin_addr, ip, sizeof ip);
    port = ntohs(in->sin_port);
    loop = (ntohl(in->sin_addr.s_addr) >> 24) == 127 || in->sin_addr.s_addr == 0;
  } else {
    const struct sockaddr_in6 *in6 = (const struct sockaddr_in6 *)addr;
    inet_ntop(AF_INET6, &in6->sin6_addr, ip, sizeof ip);
    port = ntohs(in6->sin6_port);
    loop = IN6_IS_ADDR_LOOPBACK(&in6->sin6_addr) || IN6_IS_ADDR_UNSPECIFIED(&in6->sin6_addr) ||
           (IN6_IS_ADDR_V4MAPPED(&in6->sin6_addr) && in6->sin6_addr.s6_addr[12] == 127);
  }
  snprintf(line, sizeof line, "connect %s %u\n", ip, port);
  note(line);
  if (loop && addr->sa_family == AF_INET6 && no_v6) {
    struct sockaddr_in v4;
    memset(&v4, 0, sizeof v4);
    v4.sin_family = AF_INET;
    v4.sin_port = htons((unsigned short)port);
    v4.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return real(fd, (struct sockaddr *)&v4, sizeof v4);
  }
  if (loop) return real(fd, addr, len);
  const char *world = getenv("NETJAIL_WORLD");
  if (world && !strcmp(ip, PUBLIC)) {
    struct sockaddr_in to;
    memset(&to, 0, sizeof to);
    to.sin_family = AF_INET;
    to.sin_port = htons((unsigned short)atoi(world));
    to.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    return real(fd, (struct sockaddr *)&to, sizeof to);
  }
  errno = ECONNREFUSED;
  return -1;
}

int bind(int fd, const struct sockaddr *addr, socklen_t len) {
  static int (*real)(int, const struct sockaddr *, socklen_t);
  if (!real) real = dlsym(RTLD_NEXT, "bind");
  if (addr->sa_family != AF_INET || len < sizeof(struct sockaddr_in)) return real(fd, addr, len);
  struct sockaddr_in to = *(const struct sockaddr_in *)addr;
  const char *move = getenv("NETJAIL_BIND");
  to.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
  if (move && ntohs(to.sin_port) == 8000) to.sin_port = htons((unsigned short)atoi(move));
  return real(fd, (struct sockaddr *)&to, sizeof to);
}
