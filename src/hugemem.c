// Loaded into QEMU (LD_PRELOAD) for a VM whose memory is a file it maps copy-on-write: puts
// ordinary memory over the parts of the file that are holes. Both read as zeros and both are the
// VM's own once written, but Linux gives huge pages only to ordinary memory, and the VM's new
// programs mostly get their memory from there. It happens inside the mmap() that maps the file,
// so neither QEMU nor KVM ever sees the memory without it.
//
// Uses no C library, as it doesn't know which one QEMU has (glibc or musl): the kernel is called
// directly, and only `errno` is QEMU's. Whatever fails leaves the file mapped as it was, or
// fails the whole mmap().
#if defined(__x86_64__)
enum { LSEEK = 8, MMAP = 9, MUNMAP = 11, FCNTL = 72 };
static long sys(long n, long a, long b, long c, long d, long e, long f) {
    register long r10 __asm__("r10") = d, r8 __asm__("r8") = e, r9 __asm__("r9") = f;
    __asm__ volatile("syscall" : "+a"(n) : "D"(a), "S"(b), "d"(c), "r"(r10), "r"(r8), "r"(r9)
                     : "rcx", "r11", "memory");
    return n;
}
#elif defined(__aarch64__)
enum { LSEEK = 62, MUNMAP = 215, MMAP = 222, FCNTL = 25 };
static long sys(long n, long a, long b, long c, long d, long e, long f) {
    register long x8 __asm__("x8") = n, x0 __asm__("x0") = a, x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c, x3 __asm__("x3") = d, x4 __asm__("x4") = e;
    register long x5 __asm__("x5") = f;
    __asm__ volatile("svc 0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
                     : "memory");
    return x0;
}
#endif

enum { WRITE = 2, PRIVATE = 2, FIXED = 0x10, ANONYMOUS = 0x20 }; // PROT_ and MAP_
enum { GETFL = 3, ACCESS_MODE = 3, SEEK_DATA_ = 3, SEEK_HOLE_ = 4 };
#define HUGE_PAGE (2L << 20)
// No VM has less memory, and nothing else QEMU maps is as big.
#define SMALLEST_VM (1L << 30)
// Each piece is a mapping of its own, of which a process may have 65530.
#define MOST_PIECES 8192

extern int *__errno_location(void) __attribute__((weak));

// 0, or the error that left a part of the memory without any mapping.
static long cover_holes(char *at, long len, long prot, long flags, long fd) {
    long pieces = 0;
    for (long hole = 0, data; hole < len && pieces < MOST_PIECES; hole = data) {
        hole = sys(LSEEK, fd, hole, SEEK_HOLE_, 0, 0, 0);
        if (hole < 0 || hole >= len) return 0;
        data = sys(LSEEK, fd, hole, SEEK_DATA_, 0, 0, 0);
        // ENXIO: the hole reaches to the end of the file.
        if (data == -6) data = len;
        if (data < 0) return 0;
        if (data > len) data = len;
        long from = (hole + HUGE_PAGE - 1) & -HUGE_PAGE, to = data & -HUGE_PAGE;
        if (from >= to) continue;
        long got = sys(MMAP, (long)at + from, to - from, prot, PRIVATE | FIXED | ANONYMOUS, -1, 0);
        if (got < 0) {
            // Linux may have taken the file away there before it failed.
            got = sys(MMAP, (long)at + from, to - from, prot, flags | FIXED, fd, from);
            return got < 0 ? got : 0;
        }
        pieces++;
    }
    return 0;
}

static int failed(long result) { return result < 0 && result >= -4095; }

__attribute__((visibility("default")))
void *mmap(void *addr, unsigned long len, int prot, int flags, int fd, long offset) {
    long at = sys(MMAP, (long)addr, (long)len, prot, flags, fd, offset);
    // Memory that is written but whose file isn't: only a VM's is like that.
    if (!failed(at) && fd >= 0 && (flags & (PRIVATE | ANONYMOUS)) == PRIVATE && (prot & WRITE) &&
        offset == 0 && (long)len >= SMALLEST_VM && (at & (HUGE_PAGE - 1)) == 0) {
        long how = sys(FCNTL, fd, GETFL, 0, 0, 0, 0), error = 0;
        if (how >= 0 && (how & ACCESS_MODE) == 0)
            error = cover_holes((char *)at, (long)len, prot, flags, fd);
        if (error) {
            sys(MUNMAP, at, (long)len, 0, 0, 0, 0);
            at = error;
        }
    }
    if (failed(at)) {
        if (__errno_location) *__errno_location() = (int)-at;
        return (void *)-1;
    }
    return (void *)at;
}

// The name QEMU is built with.
__attribute__((visibility("default"), alias("mmap")))
void *mmap64(void *addr, unsigned long len, int prot, int flags, int fd, long offset);
