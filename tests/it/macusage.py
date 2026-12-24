"""What macOS bills a process, as `mac.py` and tests/perf/compare.py ask it."""

import ctypes
import struct


def of(pid):
    """MB with the guest's own memory, which the `footprint` tool misses, and seconds of CPU; zeros if it is gone."""
    buf = ctypes.create_string_buffer(512)
    if ctypes.CDLL("/usr/lib/libproc.dylib").proc_pid_rusage(pid, 4, buf):
        return 0, 0
    numbers = struct.unpack_from("<16x 10Q", buf)
    timebase = (ctypes.c_uint32 * 2)()
    ctypes.CDLL("/usr/lib/libSystem.dylib").mach_timebase_info(timebase)
    return numbers[7] / 2**20, (numbers[0] + numbers[1]) * timebase[0] / timebase[1] / 1e9
