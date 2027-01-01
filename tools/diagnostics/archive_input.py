"""Bounded, one-pass provenance for pinned diagnostic packager inputs.

Inputs may live outside the private build tree. A hash of an open file does
not authorize rereading it: verify the actual bytes admitted to an anonymous
spool (or immutable memory), then consume only that snapshot.
"""
from contextlib import contextmanager
import hashlib
import io
import os
import shutil
import stat
import tempfile


# Existing per-download ceiling, also enforced for local JVM/.NET/Swift inputs.
LARGE_ARCHIVE_LIMIT = 1100 * 1024 * 1024
CHUNK_BYTES = 1024 * 1024


def copy_bounded(path, limit, output=None, digest=None):
    """Read one held ordinary file, up to the admitted size and one EOF byte."""
    fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or not 0 < info.st_size <= limit:
            raise ValueError("expected a bounded regular archive")
        remaining = info.st_size
        while remaining:
            block = os.read(fd, min(remaining, CHUNK_BYTES))
            if not block:
                raise ValueError("archive length changed during snapshot")
            remaining -= len(block)
            if output is not None and output.write(block) != len(block):
                raise OSError("short archive snapshot write")
            if digest is not None:
                digest.update(block)
        if os.read(fd, 1):
            raise ValueError("archive length changed during snapshot")
        return info.st_size
    finally:
        os.close(fd)


def bounded_bytes(path, limit):
    data = io.BytesIO()
    copy_bounded(path, limit, data)
    return data.getvalue()


def _hash(expected):
    return hashlib.sha256() if len(expected) == 64 else hashlib.sha512()


def verify_bounded(path, expected, limit, *, error):
    """Hash-only check for cache acquisition; consumers must verify snapshots."""
    h = _hash(expected)
    copy_bounded(path, limit, digest=h)
    if h.hexdigest() != expected:
        raise ValueError(error)


@contextmanager
def verified_snapshot(path, expected, limit, *, error):
    # On Linux TemporaryFile is anonymous or opened exclusively and unlinked
    # before return. Reject anything with a surviving external name, foreign
    # ownership or non-private permissions. The spool is not a cache path or
    # a user-controlled destination and never reaches a subprocess.
    with tempfile.TemporaryFile(mode="w+b", buffering=0) as spool:
        fd = spool.fileno()
        meta = os.fstat(fd)
        if (not stat.S_ISREG(meta.st_mode) or meta.st_nlink != 0
                or meta.st_uid != os.geteuid() or stat.S_IMODE(meta.st_mode) != 0o600):
            raise ValueError("expected a private anonymous archive spool")
        h = _hash(expected)
        length = copy_bounded(path, limit, spool, h)
        if h.hexdigest() != expected:
            raise ValueError(error)
        if os.fstat(fd).st_size != length:
            raise ValueError("archive snapshot length mismatch")
        # Reopen only our own held anonymous inode read-only, then retire the
        # writable descriptor before extraction. No external pathname is
        # involved and there is no remaining writer in the packager.
        os.fchmod(fd, 0o400)
        with os.fdopen(os.open(f"/proc/self/fd/{fd}", os.O_RDONLY | os.O_CLOEXEC | os.O_NONBLOCK),
                       "rb", buffering=0) as read_only:
            held, opened = os.fstat(fd), os.fstat(read_only.fileno())
            if ((opened.st_dev, opened.st_ino) != (held.st_dev, held.st_ino)
                    or opened.st_nlink != 0 or opened.st_uid != os.geteuid()
                    or stat.S_IMODE(opened.st_mode) != 0o400 or opened.st_size != length):
                raise ValueError("archive snapshot identity changed")
            spool.close()
            yield read_only


def copy_verified(path, dest, expected, limit, *, error):
    """Materialize known verified bytes into a new private build-tree file."""
    with verified_snapshot(path, expected, limit, error=error) as data:
        with dest.open("xb") as out:
            shutil.copyfileobj(data, out, CHUNK_BYTES)
    # Retain the original staged-input readback check as well. Both names
    # and permissions of this output belong to the private build tree.
    verify_bounded(dest, expected, limit, error=error)
