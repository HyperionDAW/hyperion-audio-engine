/* Windows half of the crash shield (see src/shield.rs): runs a plug-in call inside a structured
 * exception handler. Every exception that leaves the call is contained, C++ exceptions thrown by
 * plug-in code (code 0xE06D7363) included, because the Rust side enters through an executor with
 * the "system-unwind" ABI, which lets such an exception travel back to this frame. */
#include <stdint.h>
#include <string.h>
#include <windows.h>

typedef void(__stdcall *hyperion_shield_executor)(void *proc);

#define CPP_EXCEPTION 0xE06D7363u
#define CPP_MAGIC 0x19930520u
#define DETAIL_LEN 256

/* Description of the last C++ exception contained on this thread: the thrown type's decorated
 * name and, for a std::exception, its what() text. Filled by the filter, read by the Rust side
 * right after the call. Fixed storage: no allocation, safe on the audio thread. */
static __declspec(thread) char last_detail[DETAIL_LEN];

/* Copies at most `room` - 1 bytes of the NUL-terminated `text` to `out`; returns bytes copied. */
static size_t copy_text(char *out, size_t room, const char *text)
{
    size_t n = 0;
    while (n + 1 < room && text[n] != '\0')
    {
        out[n] = text[n];
        n++;
    }
    out[n] = '\0';
    return n;
}

/* MSVC x64 throw description, all offsets relative to the throwing module's image base. */
typedef struct
{
    uint32_t attributes;
    int32_t unwind;
    int32_t forward_compat;
    int32_t catchable_types;
} throw_info;

typedef struct
{
    uint32_t properties;
    int32_t type;
} catchable_type_head;

/* Reads the thrown type and message out of a C++ exception record. Runs inside the filter, on the
 * faulting stack; every read is guarded, so a malformed record yields an empty description. */
static void describe_cpp(const EXCEPTION_RECORD *record)
{
    last_detail[0] = '\0';
    __try
    {
        if (record->NumberParameters < 4 || (uint32_t)record->ExceptionInformation[0] != CPP_MAGIC)
        {
            return;
        }
        const char *object = (const char *)record->ExceptionInformation[1];
        const throw_info *info = (const throw_info *)record->ExceptionInformation[2];
        const char *base = (const char *)record->ExceptionInformation[3];
        if (info == NULL || base == NULL || info->catchable_types == 0)
        {
            return;
        }
        const int32_t *types = (const int32_t *)(base + info->catchable_types);
        int32_t count = types[0];
        size_t used = 0;
        int is_std_exception = 0;
        for (int32_t i = 0; i < count && i < 16; i++)
        {
            const catchable_type_head *ct = (const catchable_type_head *)(base + types[1 + i]);
            /* TypeDescriptor: vtable pointer, spare pointer, then the decorated name. */
            const char *name = base + ct->type + 2 * sizeof(void *);
            if (strcmp(name, ".?AVexception@std@@") == 0)
            {
                is_std_exception = 1;
            }
            if (i == 0)
            {
                used = copy_text(last_detail, DETAIL_LEN, name);
            }
        }
        if (is_std_exception && object != NULL)
        {
            /* std::exception: vtable pointer, then the what() text pointer. */
            const char *what = *(const char *const *)(object + sizeof(void *));
            if (what != NULL && used + 3 < DETAIL_LEN)
            {
                used += copy_text(last_detail + used, DETAIL_LEN - used, ": ");
                copy_text(last_detail + used, DETAIL_LEN - used, what);
            }
        }
    }
    __except (EXCEPTION_EXECUTE_HANDLER)
    {
    }
}

/* Where the last contained exception on this thread happened: the faulting instruction, the
 * return addresses above it (unwound from the exception context; x64 only) and, for an access
 * violation, the access kind (0 read, 1 write, 8 execute) and the address touched. The filter
 * only unwinds through the loaded modules' tables: no allocation, no system call. */
#define SITE_FRAMES 12

typedef struct
{
    uint64_t pc;
    uint64_t access;
    uint64_t target;
    uint32_t has_target;
    uint32_t frames;
    uint64_t callers[SITE_FRAMES];
} fault_site;

static __declspec(thread) fault_site last_site;

static void unwind_callers(const CONTEXT *start)
{
    last_site.frames = 0;
#if defined(_M_X64)
    CONTEXT context = *start;
    while (last_site.frames < SITE_FRAMES)
    {
        DWORD64 image_base = 0;
        PRUNTIME_FUNCTION function = RtlLookupFunctionEntry(context.Rip, &image_base, NULL);
        if (function == NULL)
        {
            /* Leaf function: the return address is on top of the stack. */
            context.Rip = *(DWORD64 *)context.Rsp;
            context.Rsp += 8;
        }
        else
        {
            PVOID handler_data = NULL;
            DWORD64 establisher = 0;
            RtlVirtualUnwind(UNW_FLAG_NHANDLER, image_base, context.Rip, function, &context,
                             &handler_data, &establisher, NULL);
        }
        if (context.Rip == 0)
        {
            break;
        }
        last_site.callers[last_site.frames++] = context.Rip;
    }
#else
    (void)start;
#endif
}

static int filter(EXCEPTION_POINTERS *pointers, DWORD *caught)
{
    *caught = pointers->ExceptionRecord->ExceptionCode;
    last_site.pc = (uint64_t)(uintptr_t)pointers->ExceptionRecord->ExceptionAddress;
    last_site.has_target = 0;
    if (*caught == EXCEPTION_ACCESS_VIOLATION && pointers->ExceptionRecord->NumberParameters >= 2)
    {
        last_site.access = (uint64_t)pointers->ExceptionRecord->ExceptionInformation[0];
        last_site.target = (uint64_t)pointers->ExceptionRecord->ExceptionInformation[1];
        last_site.has_target = 1;
    }
    /* A corrupt stack must not turn the report into a second fault. */
    __try
    {
        unwind_callers(pointers->ContextRecord);
    }
    __except (EXCEPTION_EXECUTE_HANDLER)
    {
    }
    if (*caught == CPP_EXCEPTION)
    {
        describe_cpp(pointers->ExceptionRecord);
    }
    return EXCEPTION_EXECUTE_HANDLER;
}

/* Runs executor(proc). Returns 0 when it returned normally, 1 when an exception ended it; the
 * exception code is then stored in *code. */
uint32_t hyperion_shield_call(hyperion_shield_executor executor, void *proc, uint32_t *code)
{
    DWORD caught = 0;
    __try
    {
        executor(proc);
    }
    __except (filter(GetExceptionInformation(), &caught))
    {
        *code = (uint32_t)caught;
        return 1;
    }
    return 0;
}

/* The description of the last C++ exception contained on this thread ("" when none). */
const char *hyperion_shield_cpp_detail(void)
{
    return last_detail;
}

/* Developer tools: a fault no shield contained (a plug-in thread, a call outside the shield)
 * ends the process. This last-chance filter records its site on the faulting thread, as the
 * shield does, calls `report` there (it reads the site with `hyperion_shield_fault_site`) and
 * lets the process end as before. */
typedef void (*hyperion_fault_report)(uint32_t code);

static hyperion_fault_report unhandled_report;

static LONG WINAPI unhandled_filter(EXCEPTION_POINTERS *pointers)
{
    DWORD caught = 0;
    filter(pointers, &caught);
    if (unhandled_report != NULL)
    {
        unhandled_report((uint32_t)caught);
    }
    return EXCEPTION_CONTINUE_SEARCH;
}

void hyperion_shield_report_unhandled(hyperion_fault_report report)
{
    unhandled_report = report;
    SetUnhandledExceptionFilter(unhandled_filter);
}

/* Copies the site of the last exception contained on this thread to `site`. Returns 0 when no
 * exception was contained on this thread yet. */
uint32_t hyperion_shield_fault_site(fault_site *site)
{
    if (last_site.pc == 0)
    {
        return 0;
    }
    *site = last_site;
    return 1;
}
