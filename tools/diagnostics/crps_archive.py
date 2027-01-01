"""Bounded, immutable input for the offline Mago, Shuck and Prism packagers."""
import hashlib
import os
import stat

# Match the per-archive ceiling used to fetch the pinned native fixtures.
MAX_ARCHIVE_BYTES = 160 * 1024 * 1024


def _read_snapshot(path):
    # Inspect the *opened* source. O_NONBLOCK prevents a FIFO from hanging
    # before fstat can reject it. Never trust a size obtained by pathname.
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or not 0 < st.st_size <= MAX_ARCHIVE_BYTES:
            raise ValueError("expected a bounded regular archive")
        data = os.read(fd, st.st_size)
        if len(data) != st.st_size or os.read(fd, 1):
            raise ValueError("archive length changed during snapshot")
    finally:
        os.close(fd)
    return data


def verified_archive(source, digest):
    # stage() can hand its already-read bytes directly to the Ruby builder.
    # The standalone builder reads its supplied path once using the same code.
    data = source if type(source) is bytes else _read_snapshot(source)
    if not 0 < len(data) <= MAX_ARCHIVE_BYTES:
        raise ValueError("expected a bounded regular archive")
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError("archive digest mismatch")
    return data
