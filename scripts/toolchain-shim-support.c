/* Toolchain-shim support symbols for the QNAP TS-119 cross build (plan
 * plan-nas-ts119-usb-link §4/R-context). Linked via the shim libgcc.a that
 * scripts/build-qnap-sysroot.sh assembles; consumed by pure-C links (ffmpeg)
 * where no libgcc/libatomic/compiler-rt exists for armv5te-musl.
 *
 * 1) Legacy sync builtins (__sync_*_4/_8). ARMv5TE has no exclusive-pair
 *    instructions, so clang lowers 64-bit atomics to libgcc/libatomic calls.
 *    Implementations here are pthread-mutex serialised: correct on UP and SMP
 *    alike, slower than hardware atomics — irrelevant for the copy/mux/probe
 *    paths this build serves. clang hard-reserves the __sync_* names, so the
 *    implementations live under private names and the public symbols are
 *    emitted as .set aliases below.
 *
 * 2) rust_eh_personality: dangling reference from .ARM.extab sections of
 *    rustup's prebuilt compiler_builtins objects (extracted into the same
 *    archive for the __aeabi_* soft-ABI helpers). Never invoked — nothing
 *    unwinds through Rust frames in a pure-C binary — it only has to exist
 *    so the linker can close the archive member.
 */
#include <pthread.h>

static pthread_mutex_t shim_lock = PTHREAD_MUTEX_INITIALIZER;

#define SHIM_LOCK()   pthread_mutex_lock(&shim_lock)
#define SHIM_UNLOCK() pthread_mutex_unlock(&shim_lock)

#define GEN_FETCH_OP(NAME, OP)                                              \
unsigned int shim_sync_fetch_and_##NAME##_4(unsigned int *v,                \
                                            unsigned int arg)               \
{                                                                            \
    SHIM_LOCK();                                                             \
    unsigned int old = *v; *v OP## =arg; SHIM_UNLOCK(); return old;          \
}                                                                            \
unsigned long long shim_sync_fetch_and_##NAME##_8(unsigned long long *v,    \
                                                  unsigned long long arg)   \
{                                                                            \
    SHIM_LOCK();                                                             \
    unsigned long long old = *v; *v OP## =arg; SHIM_UNLOCK(); return old;    \
}

GEN_FETCH_OP(add, +)
GEN_FETCH_OP(sub, -)
GEN_FETCH_OP(and, &)
GEN_FETCH_OP(or,  |)
GEN_FETCH_OP(xor, ^)

#define GEN_CMPXCHG(W, T)                                                    \
T shim_sync_val_compare_and_swap_##W(T *v, T old, T new)                     \
{                                                                            \
    SHIM_LOCK();                                                             \
    T cur = *v;                                                              \
    if (cur == old) *v = new;                                                \
    SHIM_UNLOCK();                                                           \
    return cur;                                                              \
}                                                                            \
int shim_sync_bool_compare_and_swap_##W(T *v, T old, T new)                  \
{                                                                            \
    SHIM_LOCK();                                                             \
    int ok = (*v == old);                                                    \
    if (ok) *v = new;                                                        \
    SHIM_UNLOCK();                                                           \
    return ok;                                                               \
}                                                                            \
T shim_sync_lock_test_and_set_##W(T *v, T arg)                               \
{                                                                            \
    SHIM_LOCK();                                                             \
    T old = *v; *v = arg; SHIM_UNLOCK(); return old;                         \
}

GEN_CMPXCHG(4, unsigned int)
GEN_CMPXCHG(8, unsigned long long)

void shim_sync_synchronize(void)
{
    /* Uniprocessor Kirkwood: a compiler barrier is sufficient; kept for
     * completeness in case this archive ever lands in an SMP context. */
    __asm__ volatile("" ::: "memory");
}

/* See header comment (1): public symbol names as aliases of the shims. */
#define SHIM_ALIAS(pub, impl) \
    __asm__(".globl " #pub "\n.set " #pub ", " #impl "\n");

SHIM_ALIAS(__sync_fetch_and_add_4,   shim_sync_fetch_and_add_4)
SHIM_ALIAS(__sync_fetch_and_sub_4,   shim_sync_fetch_and_sub_4)
SHIM_ALIAS(__sync_fetch_and_and_4,   shim_sync_fetch_and_and_4)
SHIM_ALIAS(__sync_fetch_and_or_4,    shim_sync_fetch_and_or_4)
SHIM_ALIAS(__sync_fetch_and_xor_4,   shim_sync_fetch_and_xor_4)
SHIM_ALIAS(__sync_fetch_and_add_8,   shim_sync_fetch_and_add_8)
SHIM_ALIAS(__sync_fetch_and_sub_8,   shim_sync_fetch_and_sub_8)
SHIM_ALIAS(__sync_fetch_and_and_8,   shim_sync_fetch_and_and_8)
SHIM_ALIAS(__sync_fetch_and_or_8,    shim_sync_fetch_and_or_8)
SHIM_ALIAS(__sync_fetch_and_xor_8,   shim_sync_fetch_and_xor_8)
SHIM_ALIAS(__sync_val_compare_and_swap_4, shim_sync_val_compare_and_swap_4)
SHIM_ALIAS(__sync_val_compare_and_swap_8, shim_sync_val_compare_and_swap_8)
SHIM_ALIAS(__sync_bool_compare_and_swap_4, shim_sync_bool_compare_and_swap_4)
SHIM_ALIAS(__sync_bool_compare_and_swap_8, shim_sync_bool_compare_and_swap_8)
SHIM_ALIAS(__sync_lock_test_and_set_4, shim_sync_lock_test_and_set_4)
SHIM_ALIAS(__sync_lock_test_and_set_8, shim_sync_lock_test_and_set_8)
SHIM_ALIAS(__sync_synchronize,       shim_sync_synchronize)

/* See header comment (2). Signature per the Rust unwinder personality API;
 * returning 0 (_URC_NO_REASON) is inert because it is never reached. */
int rust_eh_personality(void)
{
    return 0;
}