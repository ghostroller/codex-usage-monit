/* One new job per sample accounts for the launcher and every selected child. */
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <stdio.h>

static int fail(const char *operation) {
    fprintf(stderr, "%s: Windows error %lu\n", operation, GetLastError());
    return 1;
}

int wmain(int argc, wchar_t **argv) {
    if (argc != 2) return 2;
    HANDLE job = CreateJobObjectW(NULL, NULL);
    if (!job) return fail("CreateJobObjectW");
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limits = {0};
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits, sizeof limits))
        return fail("SetInformationJobObject");
    SECURITY_ATTRIBUTES inherit = {sizeof inherit, NULL, TRUE};
    HANDLE sink = CreateFileW(L"NUL", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                              &inherit, OPEN_EXISTING, 0, NULL);
    if (sink == INVALID_HANDLE_VALUE) return fail("open NUL");
    STARTUPINFOW startup = {0};
    startup.cb = sizeof startup;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = startup.hStdOutput = sink;
    startup.hStdError = GetStdHandle(STD_ERROR_HANDLE);
    PROCESS_INFORMATION proc = {0};
    LARGE_INTEGER frequency, start, end;
    QueryPerformanceFrequency(&frequency);
    QueryPerformanceCounter(&start);
    wchar_t arguments[] = L"codex-usage-monit -V";
    if (!CreateProcessW(argv[1], arguments, NULL, NULL, TRUE, CREATE_SUSPENDED,
                        NULL, NULL, &startup, &proc))
        return fail("CreateProcessW");
    if (!AssignProcessToJobObject(job, proc.hProcess)) {
        DWORD error = GetLastError();
        TerminateProcess(proc.hProcess, 1);
        SetLastError(error);
        return fail("AssignProcessToJobObject");
    }
    if (ResumeThread(proc.hThread) == (DWORD)-1) return fail("ResumeThread");
    DWORD wait = WaitForSingleObject(proc.hProcess, 30000);
    QueryPerformanceCounter(&end);
    if (wait != WAIT_OBJECT_0) { fprintf(stderr, "wait result: %lu\n", wait); return 1; }
    DWORD exit_code;
    if (!GetExitCodeProcess(proc.hProcess, &exit_code)) return fail("GetExitCodeProcess");
    if (exit_code) { fprintf(stderr, "child exit: %lu\n", exit_code); return 1; }
    JOBOBJECT_BASIC_AND_IO_ACCOUNTING_INFORMATION accounting;
    if (!QueryInformationJobObject(job, JobObjectBasicAndIoAccountingInformation,
                                   &accounting, sizeof accounting, NULL) ||
        !QueryInformationJobObject(job, JobObjectExtendedLimitInformation, &limits, sizeof limits, NULL))
        return fail("QueryInformationJobObject");
    if (accounting.BasicInfo.ActiveProcesses) { fprintf(stderr, "job still active\n"); return 1; }
    unsigned long long elapsed = (unsigned long long)
        ((end.QuadPart - start.QuadPart) * (1e9 / (double)frequency.QuadPart));
    printf("%llu %llu %llu %llu %lu\n", elapsed, accounting.IoInfo.ReadTransferCount,
           accounting.IoInfo.ReadOperationCount, (unsigned long long)(limits.PeakJobMemoryUsed / 1024),
           accounting.BasicInfo.TotalProcesses);
    CloseHandle(proc.hThread);
    CloseHandle(proc.hProcess);
    CloseHandle(sink);
    CloseHandle(job);
    return 0;
}
