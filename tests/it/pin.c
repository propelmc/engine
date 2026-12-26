// Free memory in small pieces, as on a host that has run for long (IT-28, tests/it/pieces.sh). Only for a machine
// that nobody else uses: for a moment it takes nearly all of the free memory.
//
// pin R [MIB]: takes all free memory but MIB (800) and gives it back but for one page of each block of 2 MiB, which a
// pipe holds: the kernel can neither free nor move it, like most of its own. R of the blocks stay whole. Runs until it
// is killed. Needs root (the pages' addresses are in /proc/self/pagemap).
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/uio.h>
#include <unistd.h>
#define P 4096ul
#define SLOTS 256
static uint16_t had[1 << 22];  // pages of ours in each block of physical memory
static uint32_t kept[1 << 22]; // one of them, as its number in the mapping, from 1
int main(int c, char **v) {
  size_t back = c > 1 ? atol(v[1]) : 0, rest = (c > 2 ? atol(v[2]) : 800) << 10, kib = 0, whole = 0, held = 0, left = 0;
  char line[128];
  FILE *f = fopen("/proc/meminfo", "r");
  while (fgets(line, sizeof line, f)) if (sscanf(line, "MemFree: %zu", &kib) == 1) break;
  fclose(f);
  size_t n = kib > rest ? (kib - rest) / 4 : 0;
  char *m = mmap(0, n * P, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
  if (!n || m == MAP_FAILED) return perror("mmap"), 1;
  madvise(m, n * P, MADV_NOHUGEPAGE);
  for (size_t i = 0; i < n; i++) m[i * P] = 1;
  int pm = open("/proc/self/pagemap", O_RDONLY);
  uint64_t *e = malloc(n * 8);
  for (size_t got = 0; got < n * 8;) {
    ssize_t r = pread(pm, (char *)e + got, n * 8 - got, (uintptr_t)m / P * 8 + got);
    if (r <= 0) return perror("pagemap"), 1;
    got += r;
  }
  for (size_t i = 0; i < n; i++) {
    uint64_t pfn = e[i] & ((1ull << 55) - 1);
    if (!(e[i] >> 63) || !pfn || pfn >> 9 >= 1 << 22) continue;
    had[pfn >> 9]++, kept[pfn >> 9] = i + 1;
  }
  int pipes[2] = {-1, -1}, in = SLOTS;
  for (size_t b = 0; b < 1 << 22; b++) {
    if (!kept[b]) continue;
    if (had[b] == 512 && ++whole && left < back) { left++; continue; }
    if (in == SLOTS) {
      if (pipe(pipes) || fcntl(pipes[1], F_SETPIPE_SZ, SLOTS * P) < 0) return perror("pipe"), 1;
      in = 0;
    }
    struct iovec io = {m + (kept[b] - 1) * P, P};
    if (vmsplice(pipes[1], &io, 1, 0) != (ssize_t)P) return perror("vmsplice"), 1;
    in++, held++;
  }
  munmap(m, n * P);
  printf("pin: a page of each of %zu blocks held, %zu blocks were free in one piece, %zu of them left\n", held, whole, left);
  fflush(stdout);
  pause();
}
