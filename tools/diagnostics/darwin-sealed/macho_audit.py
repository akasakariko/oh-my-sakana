"""Bounded, no-execution inspection of the exact 64-bit signed peer image.

The Mach-O command and section constants are from Apple XNU's public
EXTERNAL_HEADERS/mach-o/loader.h. The same checks run in the OMS host before
launch. No third-party dynamic loader paths or compiler initializer sections
are accepted. Ordinary thread-local data is not an initializer function.
"""
import struct

SYSTEM = b"/usr/lib/libSystem.B.dylib"
STATIC_APPLE = {
    SYSTEM,
    b"/usr/lib/libiconv.2.dylib",
    b"/usr/lib/libc++.1.dylib",
    b"/usr/lib/libc++abi.dylib",
    b"/usr/lib/libz.1.dylib",
}
FORBIDDEN = {0x4, 0x5, 0xd, 0xf, 0x11, 0x1a, 0x80000018,
             0x8000001f, 0x20, 0x80000023, 0x8000001c, 0x27}
# Closed inert metadata load-command set; new/unsupported commands fail
# closed rather than potentially introduce another pre-main loading path.
PASSIVE = {0x2, 0xb, 0x1b, 0x2a, 0x80000022, 0x26, 0x29,
           0x80000033, 0x80000034, 0x2e, 0x2b, 0x1e, 0x16}
INIT_TYPES = {0x9, 0xa, 0xd, 0x15, 0x16}
INIT_NAMES = {b"__mod_init_func", b"__mod_term_func", b"__init_offsets", b"__thread_init", b"__interpose"}

def check(data, size, arch, static):
    if len(data) < 32 or size < len(data):
        return False
    magic, cpu, _, kind, ncmd, length, flags, _ = struct.unpack_from("<8I", data)
    if (magic != 0xfeedfacf or cpu != {"arm64":0x0100000c, "x86_64":0x01000007}.get(arch)
            or kind != 2 or not flags & 0x200000 or flags & 0x20000 or not 0 < ncmd <= 256
            or not 0 < length <= 1024*1024 or len(data) != 32+length):
        return False
    offset=32
    seen=set()
    deps=set()

    def cstring(cmd, minimum):
        if len(cmd) < minimum:
            return None
        pos=struct.unpack_from("<I",cmd,8)[0]
        if pos < minimum or pos >= len(cmd):
            return None
        end=cmd.find(b"\0",pos)
        return cmd[pos:end] if end>pos else None

    for _ in range(ncmd):
        if offset+8>len(data):
            return False
        kind,n=struct.unpack_from("<2I",data,offset)
        if n<8 or n%8 or offset+n>len(data) or kind in FORBIDDEN:
            return False
        cmd=data[offset:offset+n]
        offset+=n
        if kind==0x19:
            if n<72:
                return False
            if struct.unpack_from("<I",cmd,60)[0] & 0x6 == 0x6:
                return False
            sections=struct.unpack_from("<I",cmd,64)[0]
            if sections>1024 or 72+80*sections!=n:
                return False
            for i in range(sections):
                start=72+80*i
                name=cmd[start:start+16].split(b"\0",1)[0]
                count=struct.unpack_from("<Q",cmd,start+40)[0]
                typ=struct.unpack_from("<I",cmd,start+64)[0]&0xff
                if count and (typ in INIT_TYPES or name in INIT_NAMES or name.startswith(b"__objc_")):
                    return False
        elif kind==0xc:
            dep=cstring(cmd,24)
            if dep not in (STATIC_APPLE if static else {SYSTEM}) or dep in deps:
                return False
            deps.add(dep)
        elif kind==0xe:
            if kind in seen or cstring(cmd,12)!=b"/usr/lib/dyld":
                return False
            seen.add(kind)
        elif kind==0x80000028:
            if kind in seen or n!=24 or not 0<struct.unpack_from("<Q",cmd,8)[0]<size:
                return False
            seen.add(kind)
        elif kind==0x1d:
            if kind in seen or n!=16:
                return False
            pos,count=struct.unpack_from("<2I",cmd,8)
            if not count or pos<32+length or pos+count>size:
                return False
            seen.add(kind)
        elif kind==0x32:
            if (kind in seen or n<24 or struct.unpack_from("<I",cmd,8)[0]!=1
                    or 24+8*struct.unpack_from("<I",cmd,20)[0]!=n):
                return False
            seen.add(kind)
        elif kind not in PASSIVE:
            return False
    return offset==len(data) and SYSTEM in deps and {0xe,0x80000028,0x1d,0x32}<=seen

def audit(path, arch, static):
    with path.open("rb") as f:
        header=f.read(32)
        if len(header)!=32:
            return False
        length=struct.unpack_from("<I",header,20)[0]
        if length>1024*1024:
            return False
        body=f.read(length)
    return check(header+body,path.stat().st_size,arch,static)
