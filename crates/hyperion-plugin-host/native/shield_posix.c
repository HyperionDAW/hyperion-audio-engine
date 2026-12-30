/*
 * POSIX half of the crash shield (`src/shield.rs`): contains SIGSEGV, SIGBUS, SIGILL, SIGFPE and
 * SIGTRAP raised inside a guarded call. It is C because `sigsetjmp` returns twice, which Rust code
 * cannot call soundly.
 *
 * `hyp_shield_call` sets a jump point (without saving the signal mask, so no system call) and
 * publishes it in the calling thread's entry of a fixed table. The signal handler jumps back to
 * it when the fault happened on a thread inside a guarded call; any other fault goes to the
 * handler that was installed before (a crash reporter), or to the default action. The handler
 * runs with `SA_NODEFER` and an empty mask, so the thread's signal mask during the handler is the
 * one it had before the fault and the jump leaves it unchanged. `SA_ONSTACK` lets a stack
 * overflow be handled on threads that have an alternate signal stack (Rust threads have one;
 * `hyp_shield_prepare_thread` adds one to others).
 *
 * The table replaces thread-local storage: macOS allocates thread-local variables lazily on a
 * thread's first access, which must not happen inside a signal handler. A thread claims an entry
 * on its first guarded call and frees it when it exits; with every entry taken, calls run
 * unguarded.
 */

#if defined(__linux__) && !defined(_GNU_SOURCE)
#define _GNU_SOURCE /* REG_RSP */
#endif

#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <stdatomic.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>
#if defined(__linux__)
#include <ucontext.h>
#endif

/* Same value as `shield::STACK_OVERFLOW` (the Windows code), so callers match one constant. */
#define HYP_STACK_OVERFLOW 0xC00000FDu
/* A fault this close below the faulting stack pointer is a stack overflow. */
#define HYP_STACK_SLACK (64 * 1024)
/* Size of the alternate signal stack `hyp_shield_prepare_thread` adds. */
#define HYP_ALT_STACK_SIZE (64 * 1024)
/* Threads that can be inside guarded calls at the same time. */
#define HYP_THREADS 256

static const int hyp_signals[] = {SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGTRAP};
#define HYP_SIGNAL_COUNT (sizeof hyp_signals / sizeof hyp_signals[0])
static struct sigaction hyp_previous[HYP_SIGNAL_COUNT];
static atomic_bool hyp_previous_valid[HYP_SIGNAL_COUNT];

struct hyp_frame {
    sigjmp_buf jump;
    volatile uint32_t code;
};

struct hyp_entry {
    /* `pthread_self()` of the owning thread, 0 when free. */
    _Atomic uintptr_t owner;
    struct hyp_frame *_Atomic frame;
};

static struct hyp_entry hyp_entries[HYP_THREADS];
static pthread_key_t hyp_entry_key;
static pthread_once_t hyp_entry_once = PTHREAD_ONCE_INIT;
static int hyp_entry_key_ok;

static uintptr_t hyp_self(void) {
    return (uintptr_t)pthread_self();
}

/* The calling thread's entry, or NULL (async-signal-safe: atomics only). */
static struct hyp_entry *hyp_find_entry(void) {
    uintptr_t self = hyp_self();
    for (size_t i = 0; i < HYP_THREADS; i++) {
        if (atomic_load_explicit(&hyp_entries[i].owner, memory_order_acquire) == self) {
            return &hyp_entries[i];
        }
    }
    return NULL;
}

static void hyp_release_entry(void *entry) {
    struct hyp_entry *e = entry;
    atomic_store_explicit(&e->frame, NULL, memory_order_relaxed);
    atomic_store_explicit(&e->owner, 0, memory_order_release);
}

static void hyp_make_entry_key(void) {
    hyp_entry_key_ok = pthread_key_create(&hyp_entry_key, hyp_release_entry) == 0;
}

/* The calling thread's entry, claimed on first use; NULL when the table is full. */
static struct hyp_entry *hyp_entry(void) {
    struct hyp_entry *found = hyp_find_entry();
    if (found != NULL) {
        return found;
    }
    pthread_once(&hyp_entry_once, hyp_make_entry_key);
    if (!hyp_entry_key_ok) {
        return NULL;
    }
    uintptr_t self = hyp_self();
    for (size_t i = 0; i < HYP_THREADS; i++) {
        uintptr_t free_owner = 0;
        if (atomic_compare_exchange_strong_explicit(&hyp_entries[i].owner, &free_owner, self,
                                                    memory_order_acq_rel, memory_order_relaxed)) {
            if (pthread_setspecific(hyp_entry_key, &hyp_entries[i]) != 0) {
                hyp_release_entry(&hyp_entries[i]);
                return NULL;
            }
            return &hyp_entries[i];
        }
    }
    return NULL;
}

/* The stack pointer at the fault, or 0 where it is not read. */
static uintptr_t hyp_fault_sp(void *context) {
#if defined(__linux__) && defined(__x86_64__)
    return (uintptr_t)((ucontext_t *)context)->uc_mcontext.gregs[REG_RSP];
#elif defined(__linux__) && defined(__aarch64__)
    return (uintptr_t)((ucontext_t *)context)->uc_mcontext.sp;
#else
    (void)context;
    return 0;
#endif
}

/* A fault outside every guarded call: hand it to the handler installed before ours. */
static void hyp_forward(int sig, siginfo_t *info, void *context) {
    for (size_t i = 0; i < HYP_SIGNAL_COUNT; i++) {
        if (hyp_signals[i] != sig) {
            continue;
        }
        if (atomic_load_explicit(&hyp_previous_valid[i], memory_order_acquire)) {
            const struct sigaction *previous = &hyp_previous[i];
            if ((previous->sa_flags & SA_SIGINFO) && previous->sa_sigaction != NULL) {
                previous->sa_sigaction(sig, info, context);
                return;
            }
            if (!(previous->sa_flags & SA_SIGINFO) && previous->sa_handler != SIG_DFL &&
                previous->sa_handler != SIG_IGN) {
                previous->sa_handler(sig);
                return;
            }
        }
        /* Default action: put it back and deliver the signal again (terminates the process). */
        signal(sig, SIG_DFL);
        raise(sig);
        return;
    }
}

static void hyp_handler(int sig, siginfo_t *info, void *context) {
    struct hyp_entry *entry = hyp_find_entry();
    struct hyp_frame *frame =
        entry != NULL ? atomic_load_explicit(&entry->frame, memory_order_acquire) : NULL;
    if (frame == NULL) {
        hyp_forward(sig, info, context);
        return;
    }
    uint32_t code = (uint32_t)sig;
    if (sig == SIGSEGV || sig == SIGBUS) {
        uintptr_t address = (uintptr_t)info->si_addr;
        uintptr_t sp = hyp_fault_sp(context);
        if (sp != 0 && address <= sp + 4096 && address + HYP_STACK_SLACK >= sp) {
            code = HYP_STACK_OVERFLOW;
        }
    }
    frame->code = code;
    siglongjmp(frame->jump, 1);
}

static int hyp_is_installed(int sig) {
    struct sigaction current;
    if (sigaction(sig, NULL, &current) != 0) {
        return 0;
    }
    return (current.sa_flags & SA_SIGINFO) && current.sa_sigaction == hyp_handler;
}

/* Installs the handler for the fault signals, chaining to the handlers installed now; 0 on
 * success. Safe to call again: a handler installed after ours (a crash reporter) is chained in
 * turn. */
int hyp_shield_install(void) {
    int result = 0;
    for (size_t i = 0; i < HYP_SIGNAL_COUNT; i++) {
        if (hyp_is_installed(hyp_signals[i])) {
            continue;
        }
        struct sigaction action;
        memset(&action, 0, sizeof action);
        action.sa_sigaction = hyp_handler;
        sigemptyset(&action.sa_mask);
        action.sa_flags = SA_SIGINFO | SA_ONSTACK | SA_NODEFER;
        struct sigaction previous;
        memset(&previous, 0, sizeof previous);
        if (sigaction(hyp_signals[i], &action, &previous) != 0) {
            result = -1;
            continue;
        }
        atomic_store_explicit(&hyp_previous_valid[i], 0, memory_order_release);
        hyp_previous[i] = previous;
        atomic_store_explicit(&hyp_previous_valid[i], 1, memory_order_release);
    }
    return result;
}

/* Runs `body(context)`; 0 when it returned, otherwise the signal number of the contained fault
 * (or HYP_STACK_OVERFLOW). Unguarded when the thread table is full. */
uint32_t hyp_shield_call(void (*body)(void *), void *context) {
    struct hyp_entry *entry = hyp_entry();
    if (entry == NULL) {
        body(context);
        return 0;
    }
    struct hyp_frame *outer = atomic_load_explicit(&entry->frame, memory_order_acquire);
    struct hyp_frame frame;
    frame.code = 0;
    if (sigsetjmp(frame.jump, 0) == 0) {
        atomic_store_explicit(&entry->frame, &frame, memory_order_release);
        body(context);
        atomic_store_explicit(&entry->frame, outer, memory_order_release);
        return 0;
    }
    atomic_store_explicit(&entry->frame, outer, memory_order_release);
    return frame.code;
}

static pthread_key_t hyp_alt_key;
static pthread_once_t hyp_alt_once = PTHREAD_ONCE_INIT;
static int hyp_alt_key_ok;

static size_t hyp_page_size(void) {
    long page = sysconf(_SC_PAGESIZE);
    return page > 0 ? (size_t)page : 4096;
}

/* Thread exit: switch the alternate stack off (if it is still ours) and release it. */
static void hyp_alt_free(void *memory) {
    size_t page = hyp_page_size();
    stack_t current;
    if (sigaltstack(NULL, &current) == 0 && current.ss_sp == (char *)memory + page) {
        stack_t off;
        memset(&off, 0, sizeof off);
        off.ss_flags = SS_DISABLE;
        sigaltstack(&off, NULL);
    }
    munmap(memory, HYP_ALT_STACK_SIZE + page);
}

static void hyp_alt_make_key(void) {
    hyp_alt_key_ok = pthread_key_create(&hyp_alt_key, hyp_alt_free) == 0;
}

/* The alternate stack this thread last pre-faulted (thread-local, no system call to read). */
static _Thread_local void *hyp_prefaulted;

/* Writes every page of the calling thread's alternate signal stack once per stack, so that a
 * fault delivered later inside a guarded call (on the audio thread) does not take first-touch
 * page faults on it: such a fault can wait for the process's memory-map lock while other
 * threads map or unmap memory. Called from thread preparation only, never from the handler or
 * a guarded call. The stack is not in use here (no signal is being handled on it), so its
 * contents do not matter. Plain stores, no system call. */
static void hyp_alt_prefault(const stack_t *stack) {
    if (stack->ss_sp == NULL || stack->ss_size == 0 || stack->ss_sp == hyp_prefaulted) {
        return;
    }
    size_t page = hyp_page_size();
    /* SAFETY: [ss_sp, ss_sp + ss_size) is the thread's mapped, writable alternate stack (its
     * guard page lies below ss_sp); volatile keeps the compiler from dropping the stores. */
    volatile char *base = (volatile char *)stack->ss_sp;
    for (size_t offset = 0; offset < stack->ss_size; offset += page) {
        base[offset] = 0;
    }
    base[stack->ss_size - 1] = 0;
    hyp_prefaulted = stack->ss_sp;
}

/* Claims the calling thread's table entry and gives it an alternate signal stack (with a guard
 * page) when it has none, then pre-faults the thread's alternate stack (its own or the one it
 * already had, e.g. Rust's); 0 when the thread has both afterwards. */
int hyp_shield_prepare_thread(void) {
    if (hyp_entry() == NULL) {
        return -1;
    }
    stack_t current;
    if (sigaltstack(NULL, &current) != 0) {
        return -1;
    }
    if (!(current.ss_flags & SS_DISABLE)) {
        hyp_alt_prefault(&current);
        return 0;
    }
    pthread_once(&hyp_alt_once, hyp_alt_make_key);
    if (!hyp_alt_key_ok) {
        return -1;
    }
    size_t page = hyp_page_size();
    void *memory = mmap(NULL, HYP_ALT_STACK_SIZE + page, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE | MAP_ANON, -1, 0);
    if (memory == MAP_FAILED) {
        return -1;
    }
    if (mprotect(memory, page, PROT_NONE) != 0) {
        munmap(memory, HYP_ALT_STACK_SIZE + page);
        return -1;
    }
    stack_t stack;
    memset(&stack, 0, sizeof stack);
    stack.ss_sp = (char *)memory + page;
    stack.ss_size = HYP_ALT_STACK_SIZE;
    if (sigaltstack(&stack, NULL) != 0) {
        munmap(memory, HYP_ALT_STACK_SIZE + page);
        return -1;
    }
    if (pthread_setspecific(hyp_alt_key, memory) != 0) {
        hyp_alt_free(memory);
        return -1;
    }
    hyp_alt_prefault(&stack);
    return 0;
}
