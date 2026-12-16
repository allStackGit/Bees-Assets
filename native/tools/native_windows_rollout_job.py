"""Own native rollout process trees on Windows across Rust parent failures.

The Rust simulation process can spawn a resident Python policy worker.
Unlike a PID-tree scan, a kill-on-close Windows Job Object retains its
membership after the Rust parent exits. Every spawned rollout owns one
independent job; no machine-wide process enumeration or other jobs are touched.
"""

import ctypes
from ctypes import wintypes
from contextlib import contextmanager
import os
import subprocess
import signal
import sys
import threading
import time


@contextmanager
def owned_process_signals():
    """Unwind through owned-child cleanup when a POSIX supervisor stops."""
    previous = {}
    if os.name != "nt" and threading.current_thread() is threading.main_thread():
        def stop(signum, _frame):
            for owned in previous:
                signal.signal(owned, signal.SIG_IGN)
            raise SystemExit(128 + signum)

        for signum in (signal.SIGTERM, getattr(signal, "SIGHUP", None)):
            if signum is not None and signal.getsignal(signum) == signal.SIG_DFL:
                previous[signum] = signal.signal(signum, stop)
    try:
        yield
    finally:
        for signum, handler in previous.items():
            signal.signal(signum, handler)


def bind_linux_session_parent():
    """Unwind owned work if the launching session dies unexpectedly on Linux."""
    expected = os.environ.pop("BEES_NATIVE_SESSION_PARENT_PID", None)
    if expected is None:
        return
    if sys.platform != "linux" or not expected.isdecimal():
        raise ValueError("invalid native session parent identity")
    libc = ctypes.CDLL(None, use_errno=True)
    prctl = libc.prctl
    prctl.argtypes = [ctypes.c_int, *([ctypes.c_ulong] * 4)]
    prctl.restype = ctypes.c_int
    # PR_SET_PDEATHSIG. Install the signal before checking the parent to
    # cover a controller exit between process creation and this call.
    if prctl(1, signal.SIGTERM, 0, 0, 0) != 0:
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))
    if os.getppid() != int(expected):
        raise SystemExit(128 + signal.SIGTERM)


class _BasicLimit(ctypes.Structure):
    _fields_ = [
        ("PerProcessUserTimeLimit", ctypes.c_int64),
        ("PerJobUserTimeLimit", ctypes.c_int64),
        ("LimitFlags", wintypes.DWORD),
        ("MinimumWorkingSetSize", ctypes.c_size_t),
        ("MaximumWorkingSetSize", ctypes.c_size_t),
        ("ActiveProcessLimit", wintypes.DWORD),
        ("Affinity", ctypes.c_size_t),
        ("PriorityClass", wintypes.DWORD),
        ("SchedulingClass", wintypes.DWORD),
    ]


class _IoCounters(ctypes.Structure):
    _fields_ = [
        (name, ctypes.c_uint64)
        for name in ("ReadOperationCount", "WriteOperationCount",
                     "OtherOperationCount", "ReadTransferCount",
                     "WriteTransferCount", "OtherTransferCount")
    ]


class _ExtendedLimit(ctypes.Structure):
    _fields_ = [
        ("BasicLimitInformation", _BasicLimit),
        ("IoInfo", _IoCounters),
        ("ProcessMemoryLimit", ctypes.c_size_t),
        ("JobMemoryLimit", ctypes.c_size_t),
        ("PeakProcessMemoryUsed", ctypes.c_size_t),
        ("PeakJobMemoryUsed", ctypes.c_size_t),
    ]


class _BasicAccounting(ctypes.Structure):
    _fields_ = [
        ("TotalUserTime", ctypes.c_int64),
        ("TotalKernelTime", ctypes.c_int64),
        ("ThisPeriodTotalUserTime", ctypes.c_int64),
        ("ThisPeriodTotalKernelTime", ctypes.c_int64),
        ("TotalPageFaultCount", wintypes.DWORD),
        ("TotalProcesses", wintypes.DWORD),
        ("ActiveProcesses", wintypes.DWORD),
        ("TotalTerminatedProcesses", wintypes.DWORD),
    ]


class NativeWindowsRolloutJob:
    """One OS-owned tree for a single native simulator and its descendants.

    The supervisor must hold this object for the entire rollout. Closing it
    terminates any surviving descendants even if Popen.poll() already reports
    the Rust parent as exited. Nested jobs work on supported modern Windows;
    unsupported restrictive supervisors fail closed rather than claim
    cancellation of a worker we cannot own.
    """

    def __init__(self, process):
        if os.name != "nt":
            raise OSError("Windows Job Objects are only available on Windows")
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
        kernel.CreateJobObjectW.restype = wintypes.HANDLE
        kernel.SetInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD,
        ]
        kernel.SetInformationJobObject.restype = wintypes.BOOL
        kernel.AssignProcessToJobObject.argtypes = [
            wintypes.HANDLE, wintypes.HANDLE,
        ]
        kernel.AssignProcessToJobObject.restype = wintypes.BOOL
        kernel.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
        kernel.TerminateJobObject.restype = wintypes.BOOL
        kernel.QueryInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p,
            wintypes.DWORD, ctypes.POINTER(wintypes.DWORD),
        ]
        kernel.QueryInformationJobObject.restype = wintypes.BOOL
        kernel.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel.CloseHandle.restype = wintypes.BOOL

        self.kernel = kernel
        self.handle = kernel.CreateJobObjectW(None, None)
        if not self.handle:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            limits = _ExtendedLimit()
            limits.BasicLimitInformation.LimitFlags = 0x00002000  # KILL_ON_JOB_CLOSE
            if not kernel.SetInformationJobObject(
                self.handle, 9, ctypes.byref(limits), ctypes.sizeof(limits)
            ):
                raise ctypes.WinError(ctypes.get_last_error())
            if not kernel.AssignProcessToJobObject(self.handle, int(process._handle)):
                raise ctypes.WinError(ctypes.get_last_error())
        except BaseException:
            self.close()
            raise

    def accounting(self):
        """Observed OS job CPU and process lifecycle, including descendants.

        Sample before closing the job. Unsupported counters are absent
        rather than misreported as zero or inferred from the Rust PID.
        """
        if self.handle is None:
            return None
        record = _BasicAccounting()
        if not self.kernel.QueryInformationJobObject(
            self.handle, 1, ctypes.byref(record), ctypes.sizeof(record), None
        ):
            return None
        return {
            "owned_processes_total": record.TotalProcesses,
            "owned_processes_active": record.ActiveProcesses,
            "owned_processes_terminated": record.TotalTerminatedProcesses,
            "owned_process_cpu_seconds": (
                record.TotalUserTime + record.TotalKernelTime
            ) / 10_000_000.0,
            "scope": "os_job_all_owned_processes_current_invocation",
        }

    def terminate(self):
        if self.handle is None:
            return
        if not self.kernel.TerminateJobObject(self.handle, 1):
            error = ctypes.WinError(ctypes.get_last_error())
            self.close()
            raise error
        self.close()

    def close(self):
        if self.handle is not None:
            handle, self.handle = self.handle, None
            if not self.kernel.CloseHandle(handle):
                raise ctypes.WinError(ctypes.get_last_error())

def stop_unassigned_windows_process(process):
    """Best-effort cleanup only when a Windows Job attachment failed.

    Unlike the successful Job Object path, taskkill can lose a child when
    its Rust parent has already exited. Callers must abort the collection
    on this fallback, never publish a successful worker receipt.
    """
    if os.name != "nt":
        if not all(hasattr(os, name) for name in (
                "waitid", "P_PID", "WEXITED", "WNOHANG", "WNOWAIT")):
            raise RuntimeError("native process ownership requires waitid with WNOWAIT")
        raise OSError("unassigned Windows process cancellation is Windows-only")
    if process.poll() is None:
        try:
            subprocess.run(
                ["taskkill", "/PID", str(process.pid), "/T", "/F"],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                check=False, timeout=5,
            )
        except (OSError, subprocess.TimeoutExpired):
            pass
        if process.poll() is None:
            process.kill()
    process.wait()


def _resume_suspended_process(process):
    """Resume the initial thread after its process has joined the job."""
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)

    class ThreadEntry(ctypes.Structure):
        _fields_ = [
            ("dwSize", wintypes.DWORD), ("cntUsage", wintypes.DWORD),
            ("th32ThreadID", wintypes.DWORD), ("th32OwnerProcessID", wintypes.DWORD),
            ("tpBasePri", wintypes.LONG), ("tpDeltaPri", wintypes.LONG),
            ("dwFlags", wintypes.DWORD),
        ]

    kernel.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    kernel.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    for name in ("Thread32First", "Thread32Next"):
        function = getattr(kernel, name)
        function.argtypes = [wintypes.HANDLE, ctypes.POINTER(ThreadEntry)]
        function.restype = wintypes.BOOL
    kernel.OpenThread.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    kernel.OpenThread.restype = wintypes.HANDLE
    kernel.ResumeThread.argtypes = [wintypes.HANDLE]
    kernel.ResumeThread.restype = wintypes.DWORD
    kernel.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel.CloseHandle.restype = wintypes.BOOL
    snapshot = kernel.CreateToolhelp32Snapshot(0x4, 0)  # TH32CS_SNAPTHREAD
    if snapshot == ctypes.c_void_p(-1).value:
        raise ctypes.WinError(ctypes.get_last_error())
    try:
        entry = ThreadEntry()
        entry.dwSize = ctypes.sizeof(entry)
        found = []
        more = kernel.Thread32First(snapshot, ctypes.byref(entry))
        while more:
            if entry.th32OwnerProcessID == process.pid:
                found.append(entry.th32ThreadID)
            more = kernel.Thread32Next(snapshot, ctypes.byref(entry))
        if ctypes.get_last_error() != 18:  # ERROR_NO_MORE_FILES
            raise ctypes.WinError(ctypes.get_last_error())
        if len(found) != 1:
            raise OSError("suspended native worker has no unique initial thread")
        thread = kernel.OpenThread(0x2, False, found[0])  # THREAD_SUSPEND_RESUME
        if not thread:
            raise ctypes.WinError(ctypes.get_last_error())
        try:
            previous = kernel.ResumeThread(thread)
            if previous == 0xFFFFFFFF:
                raise ctypes.WinError(ctypes.get_last_error())
            if previous != 1:
                raise OSError("native worker initial thread was not suspended once")
        finally:
            kernel.CloseHandle(thread)
    finally:
        kernel.CloseHandle(snapshot)


def start_windows_owned_process(command, **kwargs):
    """Attach the suspended worker before it can create any descendants."""
    process = subprocess.Popen(
        command, creationflags=subprocess.CREATE_NEW_PROCESS_GROUP | 0x4, **kwargs,
    )
    job = None
    try:
        job = NativeWindowsRolloutJob(process)
        _resume_suspended_process(process)
        return process, job
    except BaseException:
        try:
            if job is not None:
                job.close()
        finally:
            if process.poll() is None:
                try:
                    process.kill()
                except OSError:
                    if process.poll() is None:
                        raise
            process.wait()
        raise


def run_owned_native_process(command, *, cooperative=False, **kwargs):
    """Run one native host and own every descendant until it is reaped.

    A completed Rust parent must not leave a resident policy subprocess
    consuming accelerator resources. The simulator keeps all physics and
    model protocol ownership; this only manages OS process lifetimes.
    """
    if os.name != "nt":
        owned_command = command
        if cooperative and sys.platform == "linux":
            # Install the parent-death signal in a launcher before exec. The
            # requested child may be a Python supervisor that does not know
            # about this environment variable; passing it through alone does
            # not establish process ownership.
            inherited_environment = kwargs.get("env")
            environment = dict(
                os.environ if inherited_environment is None
                else inherited_environment
            )
            environment["BEES_NATIVE_SESSION_PARENT_PID"] = str(os.getpid())
            kwargs["env"] = environment
            owned_command = [
                sys.executable, os.path.abspath(__file__),
                "--exec-owned", *command,
            ]
        # A separate POSIX session gives the supervisor one owned process
        # group, rather than relying on the parent Rust PID alone.
        with owned_process_signals():
            process = subprocess.Popen(
                owned_command, start_new_session=True, **kwargs,
            )
            try:
                # Keep the leader unreaped until its group is retired.
                os.waitid(os.P_PID, process.pid, os.WEXITED | os.WNOWAIT)
            except BaseException:
                if cooperative:
                    # Give the child time to retire its own process groups.
                    # Keep its PID reserved until the final group cleanup.
                    try:
                        os.kill(process.pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                    deadline = time.monotonic() + 30
                    while time.monotonic() < deadline:
                        if os.waitid(os.P_PID, process.pid,
                                     os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None:
                            break
                        time.sleep(0.05)
                raise
            finally:
                try:
                    # Only this invocation's process group is owned here.
                    os.killpg(process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                process.wait()
        if process.returncode != 0:
            raise subprocess.CalledProcessError(process.returncode, command)
        return subprocess.CompletedProcess(command, process.returncode)

    process, job = start_windows_owned_process(command, **kwargs)
    try:
        returncode = process.wait()
        if returncode != 0:
            raise subprocess.CalledProcessError(returncode, command)
        return subprocess.CompletedProcess(command, returncode)
    finally:
        # KILL_ON_JOB_CLOSE also retires descendants of an already-exited
        # simulator. Never scan machine-wide PIDs or kill another session.
        job.close()
        process.wait()


if __name__ == "__main__":
    # Linux stage launcher. exec preserves the parent-death signal for the
    # actual stage leader, including torchrun, without using preexec_fn in
    # a potentially multithreaded controller.
    if sys.platform != "linux" or len(sys.argv) < 3 or sys.argv[1] != "--exec-owned":
        raise SystemExit("expected --exec-owned COMMAND on Linux")
    bind_linux_session_parent()
    os.execvpe(sys.argv[2], sys.argv[2:], os.environ)
