"""Offline tests of the macOS staging driver. These do NOT claim a native Mac compiler run."""
from contextlib import ExitStack
import hashlib
import io
import os
import stat
import struct
import subprocess
import sys
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace

import ci_native_lsp as common
import ci_native_macos as mac


class MacFixture(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup);self.work=Path(self.tmp.name)
        self.stack=ExitStack();self.addCleanup(self.stack.close)
        if (sys.platform!="darwin" or os.uname().machine!="arm64"):
            # Portable inventory tests only. Never pretend a Linux call
            # demonstrates Apple ACL/flags behaviour.
            self.stack.enter_context(patch.object(mac,"native_metadata",return_value=(False,False,0)))
    def file(self,name,family="rwg",data=b"fixture bytes"):
        p=self.work/family/"opt/oms/diagnostics"/name
        p.parent.mkdir(parents=True,exist_ok=True);p.write_bytes(data)
        p.chmod(0o755 if name in common.EXECUTABLES else 0o644);return p
    def test_all_native_families_have_exact_paths_and_file_modes(self):
        groups=mac.expected_families()
        self.assertEqual([len(groups[x]) for x in ("crps","rwg","jvm")],[3,122,79])
        self.assertEqual(sum(map(len,groups.values())),len(set().union(*groups.values())))
        for family,names in groups.items():
            for name in names:self.file(name,family,b"" if name==common.MARKER else b"test")
        held=mac.capture(self.work,groups,self.stack)
        self.assertEqual(len(held),204)
        self.assertEqual(mac.mode_for("swift/1/"+mac.LIB_INPROC),0o444)
        self.assertEqual({n for n in held if mac.mode_for(n)==0o555},common.EXECUTABLES)
        self.assertNotIn("swift/1/usr/lib/sourcekitd.framework/Versions/A/sourcekitd",held)
    def test_stage_chmod_wrong_manifest_extra_or_symlink_is_rejected(self):
        name="ty/1.5.0/bin/ty";p=self.file(name)
        for mode in (0o644,0o777,0o4755):
            p.chmod(mode)
            with self.assertRaises(ValueError):mac.capture(self.work,{"rwg":{name}},self.stack)
        p.chmod(0o755);other=self.file("unexpected/data")
        with self.assertRaises(ValueError):mac.capture(self.work,{"rwg":{name}},self.stack)
        other.unlink();other.parent.rmdir()
        p.unlink();p.symlink_to(self.work/"x")
        with self.assertRaises(ValueError):mac.capture(self.work,{"rwg":{name}},self.stack)
    def test_retained_descriptor_not_replaced_by_later_filename(self):
        name="ty/1.5.0/bin/ty";p=self.file(name)
        h=mac.capture(self.work,{"rwg":{name}},self.stack)[name]
        p.unlink();self.file(name,data=b"replaced")
        self.assertEqual(h.stream.read(),b"fixture bytes")
        self.assertNotEqual(mac.stamp(os.fstat(h.stream.fileno())),h.ident)
    def test_no_self_hosted_or_developer_machine_install(self):
        for env in ({},{"GITHUB_ACTIONS":"true","CI":"true","OMS_CI_RUNNER_ENVIRONMENT":"self-hosted",
                        "RUNNER_OS":"macOS","RUNNER_ARCH":"ARM64"}):
            with patch("os.environ",env),self.assertRaises(RuntimeError):mac.check_host()

    def test_indeterminate_or_nonempty_metadata_is_never_accepted(self):
        name="ty/1.5.0/bin/ty";p=self.file(name)
        with p.open("rb") as f:
            for evidence in [(True,False,0),(False,True,0),(False,False,0x8000)]:
                with self.subTest(evidence=evidence),patch.object(mac,"native_metadata",return_value=evidence):
                    with self.assertRaises(RuntimeError):mac.require_clean_metadata(f.fileno(),name)
            with patch.object(mac,"native_metadata",side_effect=OSError("unavailable")):
                with self.assertRaises(OSError):mac.require_clean_metadata(f.fileno(),name)

    def test_darwin_packed_empty_acl_and_hidden_xattr_evidence(self):
        for regular in (False,True):
            mode=stat.S_IFREG if regular else stat.S_IFDIR
            st=SimpleNamespace(st_uid=501,st_gid=20,st_flags=0,st_mode=mode)
            def record(*,length=None,offset=None,acl=0,extended=2,resource=0):
                end=40 if regular else 32
                prefix=struct.pack("=IIIIiI",end if length is None else length,
                                   501,20,0,end-16 if offset is None else offset,acl)
                return prefix+(struct.pack("=q",resource) if regular else b"")+struct.pack("=Q",extended)
            self.assertEqual(mac.decode_metadata(record(),st,0),(False,False,0))
            self.assertTrue(mac.decode_metadata(record(acl=44),st,0)[0])
            self.assertTrue(mac.decode_metadata(record(extended=0),st,0)[1])
            self.assertTrue(mac.decode_metadata(record(),st,1)[1])
            if regular:self.assertTrue(mac.decode_metadata(record(resource=1),st,0)[1])
            for bad in (record(offset=0),record(length=0)):
                with self.assertRaises(RuntimeError):mac.decode_metadata(bad,st,0)

    def test_literal_existing_opt_allows_only_presentation_flag(self):
        # Model an already-held root-owned directory descriptor; never open,
        # read metadata from, or alter the test host's actual /opt.
        cases=[
            ("/opt",False,0,False,False,0o755,0,False,True),
            ("/opt",False,mac.UF_HIDDEN,False,False,0o755,0,False,True),
            ("/opt",False,mac.UF_HIDDEN|0x2,False,False,0o755,0,False,False),
            ("/opt",False,mac.UF_HIDDEN,True,False,0o755,0,False,False),
            ("/opt",False,mac.UF_HIDDEN,False,True,0o755,0,False,False),
            ("/opt",False,mac.UF_HIDDEN,False,False,0o775,0,False,False),
            ("/opt",False,mac.UF_HIDDEN,False,False,0o755,501,False,False),
            ("/opt",False,mac.UF_HIDDEN,False,False,0o755,0,True,False),
            ("/opt",True,mac.UF_HIDDEN,False,False,0o755,0,False,False),
            ("/opt/oms",False,mac.UF_HIDDEN,False,False,0o755,0,False,False),
            ("/opt/oms/.diagnostics-ci-staging",True,mac.UF_HIDDEN,False,False,0o755,0,False,False),
            ("/opt/oms/diagnostics",True,mac.UF_HIDDEN,False,False,0o755,0,False,False),
        ]
        for path,new,flags,acl,xattrs,mode,uid,writable,allowed in cases:
            with self.subTest(path=path,new=new,flags=flags,acl=acl,xattrs=xattrs,
                              mode=mode,uid=uid,writable=writable):
                info=SimpleNamespace(st_dev=1,st_ino=2,st_mode=stat.S_IFDIR|mode,st_uid=uid,
                    st_gid=0,st_nlink=1,st_size=0,st_ctime_ns=1,st_mtime_ns=1,st_flags=flags)
                with ExitStack() as mocks:
                    mocks.enter_context(patch.object(Path,"lstat",return_value=info))
                    mocks.enter_context(patch.object(os,"open",return_value=11))
                    mocks.enter_context(patch.object(os,"close"))
                    mocks.enter_context(patch.object(os,"access",return_value=writable))
                    mocks.enter_context(patch.object(os,"fstat",return_value=info))
                    mocks.enter_context(patch.object(mac,"native_metadata",return_value=(acl,xattrs,flags)))
                    # Verification must never call a system utility or change metadata.
                    command=mocks.enter_context(patch.object(mac,"system_run"))
                    if allowed:self.assertIs(mac.system_directory(Path(path),new=new),info)
                    else:
                        with self.assertRaises(RuntimeError):mac.system_directory(Path(path),new=new)
                    command.assert_not_called()

    def test_captured_source_growth_or_shrink_rejected_by_exact_size_read(self):
        name="ty/1.5.0/bin/ty";initial=b"fixture bytes";p=self.file(name,data=initial)
        real_digest=common.digest
        for grows in (True,False):
            with self.subTest(grows=grows):
                p.write_bytes(initial)
                def mutate_during_capture(stream,size):
                    self.assertEqual(size,len(initial))
                    # Unbuffered FileIO prevents a single overflow-probe read
                    # from silently prefetching more runner-controlled bytes.
                    self.assertIsInstance(stream,io.FileIO)
                    if grows:
                        with p.open("ab") as out:out.write(b"x"*65536)
                    else:
                        with p.open("r+b") as out:out.truncate(size-1)
                    try:return real_digest(stream,size)
                    finally:self.assertLessEqual(stream.tell(),size+1)
                with patch.object(common,"digest",side_effect=mutate_during_capture):
                    with self.assertRaises((ValueError,RuntimeError)):
                        mac.capture(self.work,{"rwg":{name}},self.stack)
        p.write_bytes(initial)
        with ExitStack() as stack:
            held=mac.capture(self.work,{"rwg":{name}},stack)[name]
            self.assertEqual(held.stream.read(),initial)
            self.assertEqual(held.checksum,hashlib.sha256(initial).digest())

    @unittest.skipUnless(sys.platform=="darwin" and os.uname().machine=="arm64",
                         "actual Apple Silicon presentation-only flag")
    def test_native_hidden_directory_flag_exception_is_literal_only(self):
        directory=self.work/"hidden-opt-fixture";directory.mkdir()
        os.chflags(directory,mac.UF_HIDDEN)
        try:
            fd=os.open(directory,os.O_RDONLY|os.O_DIRECTORY|os.O_NOFOLLOW)
            try:
                # Real harmless metadata on our fixture, while testing the
                # literal path policy without inspecting or modifying /opt.
                self.assertEqual(mac.native_metadata(fd),(False,False,mac.UF_HIDDEN))
                mac.require_clean_metadata(fd,Path("/opt"),existing_ancestor=True)
                for rel,existing in [(Path("/opt"),False),(directory,True),(directory,False)]:
                    with self.assertRaises(RuntimeError):
                        mac.require_clean_metadata(fd,rel,existing_ancestor=existing)
            finally:os.close(fd)
        finally:os.chflags(directory,0)

    @unittest.skipUnless(sys.platform=="darwin" and os.uname().machine=="arm64",
                         "actual Apple Silicon ACL/xattr/flag regression")
    def test_native_metadata_rejected_and_only_data_crosses_dd(self):
        name="ty/1.5.0/bin/ty";p=self.file(name)
        # Harmless metadata on an ordinary unprivileged temporary file.
        # Exercise separately so any missed check fails this native regression.
        self.addCleanup(lambda:os.chflags(p,0))
        self.assertEqual(set(mac.capture(self.work,{"rwg":{name}},self.stack)),{name})
        operations=[
            (["/usr/bin/xattr","-w","org.oms.fixture","metadata",p],
             ["/usr/bin/xattr","-d","org.oms.fixture",p]),
            (["/bin/chmod","+a","group:everyone allow readattr",p],
             ["/bin/chmod","-N",p]),
            (["/bin/chflags","hidden",p],["/bin/chflags","nohidden",p]),
        ]
        for add,remove in operations:
            subprocess.run(add,env=mac.SYSTEM_ENV,check=True)
            try:
                with self.assertRaises((RuntimeError,OSError)):
                    mac.capture(self.work,{"rwg":{name}},self.stack)
                with p.open("rb") as f:
                    output=self.work/"data-only"
                    # Exactly the stock byte-only copy used by deploy, but
                    # no root invocation and no system path in this regression.
                    subprocess.run(mac.copy_data_command(output,p.stat().st_size),
                                   stdin=f,env=mac.SYSTEM_ENV,check=True)
                self.assertEqual(output.read_bytes(),p.read_bytes())
                with output.open("rb") as f:
                    mac.require_clean_metadata(f.fileno(),output)
                output.unlink()
            finally:subprocess.run(remove,env=mac.SYSTEM_ENV,check=True)
        self.assertEqual(set(mac.capture(self.work,{"rwg":{name}},self.stack)),{name})
        # A directory's inherited ACE must also stop the entire stage
        # before the first root command, even if its mode is still 0755.
        directory=p.parent
        subprocess.run(["/bin/chmod","+a","group:everyone allow read,file_inherit",directory],
                       env=mac.SYSTEM_ENV,check=True)
        try:
            with self.assertRaises((RuntimeError,OSError)):mac.capture(self.work,{"rwg":{name}},self.stack)
        finally:subprocess.run(["/bin/chmod","-N",directory],env=mac.SYSTEM_ENV,check=True)

if __name__=="__main__":unittest.main()
