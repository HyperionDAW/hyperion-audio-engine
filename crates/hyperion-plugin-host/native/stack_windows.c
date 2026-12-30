/* Diagnostics for a thread that stopped answering (see `shield::thread_stack` in src/shield.rs):
 * suspends the thread, unwinds its stack from the saved context and resumes it. Developer tools
 * call it from a watchdog thread to see what a plug-in call is waiting on. x64 only. */
#include <stdint.h>
#include <windows.h>
#include <tlhelp32.h>

/* Fills `pcs` with up to `max` instruction addresses of thread `tid`, innermost first. Returns how
 * many were written (0 when the thread could not be opened, suspended or unwound). */
uint32_t hyperion_thread_stack(uint32_t tid, uint64_t *pcs, uint32_t max)
{
#if defined(_M_X64)
    HANDLE thread = OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION,
                               FALSE, tid);
    if (thread == NULL)
    {
        return 0;
    }
    if (SuspendThread(thread) == (DWORD)-1)
    {
        CloseHandle(thread);
        return 0;
    }
    CONTEXT context;
    ZeroMemory(&context, sizeof(context));
    context.ContextFlags = CONTEXT_FULL;
    uint32_t count = 0;
    if (GetThreadContext(thread, &context))
    {
        while (count < max && context.Rip != 0)
        {
            pcs[count++] = context.Rip;
            DWORD64 image_base = 0;
            PRUNTIME_FUNCTION function = RtlLookupFunctionEntry(context.Rip, &image_base, NULL);
            if (function == NULL)
            {
                /* Leaf function: the return address is on top of the stack. */
                if (context.Rsp == 0)
                {
                    break;
                }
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
        }
    }
    ResumeThread(thread);
    CloseHandle(thread);
    return count;
#else
    (void)tid;
    (void)pcs;
    (void)max;
    return 0;
#endif
}

/* The module holding `pc`: its file path (UTF-16, NUL-terminated, cut to `path_len`) and the
 * offset of `pc` inside it. Returns 0 when no module holds the address. */
uint32_t hyperion_module_of(uint64_t pc, wchar_t *path, uint32_t path_len, uint64_t *offset)
{
    HMODULE module = NULL;
    if (path_len > 0)
    {
        path[0] = L'\0';
    }
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                            (LPCWSTR)(uintptr_t)pc, &module) ||
        module == NULL)
    {
        return 0;
    }
    *offset = pc - (uint64_t)(uintptr_t)module;
    if (path_len > 0)
    {
        DWORD n = GetModuleFileNameW(module, path, path_len);
        if (n >= path_len)
        {
            path[path_len - 1] = L'\0';
        }
    }
    return 1;
}

/* Fills `tids` with up to `max` ids of this process's threads. Returns how many were written. */
uint32_t hyperion_process_threads(uint32_t *tids, uint32_t max)
{
    HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
    if (snapshot == INVALID_HANDLE_VALUE)
    {
        return 0;
    }
    DWORD self = GetCurrentProcessId();
    THREADENTRY32 entry;
    entry.dwSize = sizeof(entry);
    uint32_t count = 0;
    if (Thread32First(snapshot, &entry))
    {
        do
        {
            if (entry.th32OwnerProcessID == self && count < max)
            {
                tids[count++] = entry.th32ThreadID;
            }
        } while (Thread32Next(snapshot, &entry));
    }
    CloseHandle(snapshot);
    return count;
}
