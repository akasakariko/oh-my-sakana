"""A same-version local SDK or corrupt archive is not authority to construct a trusted package."""
from contextlib import contextmanager
import gzip
import hashlib
import io
import json
import os
import stat
import subprocess
import sys
import tarfile
import zipfile
from types import SimpleNamespace
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import archive_input as inputs
import prepare_jvm_dotnet_swift_ci as pack
import prepare_rust_web_go_ci as go_pack
import rust_web_go_stage as rwg
from java import package as java_pack

class SdkProvenance(unittest.TestCase):
    def test_untrusted_same_version_jdk_and_dotnet_never_selected(self):
        with tempfile.TemporaryDirectory() as td:
            t=Path(td);home=t/"untrusted";bin=home/"bin"
            bin.mkdir(parents=True);(home/"include").mkdir();(home/"include/jni.h").write_text("incorrect")
            (home/"release").write_text('JAVA_VERSION="21.0.13.1"\nOS_ARCH="aarch64"\n')
            for n in ("java","dotnet"):
                p=bin/n;p.write_text("#!/bin/sh\nprintf '10.0.405\\n'\n");p.chmod(0o755)
            wrong=t/"published-name.tar.gz";wrong.write_bytes(b"different bytes with the same release label")
            env={"PATH":str(bin),"JAVA_HOME":str(home),"JAVA_HOME_21_X64":str(home),"JAVA_HOME_21_ARM64":str(home)}
            with patch.dict(os.environ,env):
                for fn,url,sha in [(pack.jdk21,pack.JDK_URL,pack.JDK_SHA),
                                   (pack.dotnet_sdk,pack.NET_SDK,pack.NET_SHA)]:
                    with self.subTest(sdk=fn.__name__),patch.object(pack,"artifact",return_value=wrong) as fetch:
                        with self.assertRaisesRegex(ValueError,"wrong SDK archive digest"):fn(t,t)
                        fetch.assert_called_once_with(url,sha,t)
            self.assertFalse((t/"temurin").exists());self.assertFalse((t/"dotnet").exists())
    def test_corrupt_cached_release_is_not_extracted(self):
        with tempfile.TemporaryDirectory() as td:
            t=Path(td);target=t/pack.JDK_URL.rsplit("/",1)[1];target.write_bytes(b"same official basename; not the publisher's bytes")
            with self.assertRaisesRegex(ValueError,"wrong digest"):pack.jdk21(t,t)
            self.assertFalse((t/"temurin").exists())

def tar_bytes(members):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:gz") as tar:
        for name, content in members.items():
            info = tarfile.TarInfo(name)
            info.size = len(content)
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(content))
    return out.getvalue()


class ImmutableSdkInputs(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def input(self, name, data):
        path = self.root / name
        path.write_bytes(data)
        return path

    @contextmanager
    def retire_inputs(self, *paths):
        # No concurrent writer or real race: retire synthetic source bytes
        # *after* the copy step. All later consumption must be the snapshot,
        # not a reset of its original fd or a second open by pathname.
        retired = []
        real = inputs.copy_bounded

        def step(path, limit, output=None, digest=None):
            size = real(path, limit, output, digest)
            if path in paths and output is not None:
                self.assertNotIn(path, retired)
                path.write_bytes(b"retired fixture input")
                retired.append(path)
            return size

        with patch.object(inputs, "copy_bounded", side_effect=step):
            yield
        self.assertCountEqual(retired, paths)

    def test_jdk_archive_and_dotnet_unpack_from_checked_snapshots(self):
        for name, algorithm in (("jdk", "sha256"), ("dotnet", "sha512")):
            with self.subTest(name=name):
                data = tar_bytes({"vendor/bin/java": b"fixture Java"} if name == "jdk"
                                 else {"dotnet": b"fixture .NET"})
                source = self.input(name + ".tar.gz", data)
                digest = hashlib.new(algorithm, data).hexdigest()
                work = self.root / name
                work.mkdir()
                with self.retire_inputs(source):
                    if name == "jdk":
                        with patch.object(pack, "JDK_SHA", digest):
                            verified = pack.verified_jdk_archive(source, work)
                            self.assertEqual((verified / "bin/java").read_bytes(), b"fixture Java")
                    else:
                        with patch.object(pack, "NET_SHA", digest), patch.object(pack, "artifact", return_value=source):
                            verified = pack.dotnet_sdk(self.root, work)
                            self.assertEqual(verified.read_bytes(), b"fixture .NET")

    def test_standalone_java_cli_refuses_unverified_jdk(self):
        source = self.input("jdk-unverified.tar.gz", tar_bytes({"vendor/bin/java":b"fixture"}))
        gson = self.input("gson-dummy.jar", b"fixture")
        target = self.root / "java-output"
        run = subprocess.run([sys.executable, "-B", str(Path(java_pack.__file__)), "java",
            str(target), "--jdk-archive", str(source), "--gson", str(gson)],
            capture_output=True, text=True)
        self.assertNotEqual(run.returncode,0)
        self.assertIn("wrong SDK archive digest",run.stderr)
        self.assertFalse(target.exists())

    def test_go_sdk_uses_verified_snapshot_and_retains_member_gate(self):
        data = tar_bytes({"go/bin/go": b"fixture Go"})
        source = self.input("go.tar.gz", data)
        with self.retire_inputs(source):
            verified = go_pack.unpack_sdk(source, hashlib.sha256(data).hexdigest(), self.root / "go-ok")
            self.assertEqual(verified.read_bytes(), b"fixture Go")
            self.assertEqual(stat.S_IMODE(verified.stat().st_mode), 0o755)

        data = tar_bytes({"not-go/bin/go": b"fixture"})
        source = self.input("other.tar.gz", data)
        with self.assertRaisesRegex(ValueError, "invalid SDK archive path"):
            go_pack.unpack_sdk(source, hashlib.sha256(data).hexdigest(), self.root / "go-bad")
        self.assertFalse((self.root / "go-bad").exists())

    def test_java_kotlin_inputs_remain_exact_at_build_entry(self):
        jdk = self.root / "vendor-jdk"
        # Only fixture bytes: record build commands rather than running any compiler.
        for resource in ["lib/modules", "lib/jrt-fs.jar", "conf/security/java.security",
                         "lib/server/libjvm.so"] + ["lib/lib"+name+".so" for name in
                            ("java", "jimage", "verify", "nio", "net", "zip")]:
            path = jdk / resource
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(resource.encode())
        gson_bytes = b"fixture Gson JAR bytes"
        gson = self.input("gson.jar", gson_bytes)
        zip_buffer = io.BytesIO()
        with zipfile.ZipFile(zip_buffer, "w") as z:
            for jar in java_pack.KJARS + ("kotlin-reflect.jar",):
                z.writestr("kotlinc/lib/" + jar, jar.encode())
        kotlin_data = zip_buffer.getvalue()
        kotlin = self.input("kotlin.zip", kotlin_data)
        target = self.root / "jvm-stage"

        def checked_command(args):
            self.assertEqual((target / "gson.jar").read_bytes(), gson_bytes)
            for jar in java_pack.KJARS:
                self.assertEqual((target / jar).read_bytes(), jar.encode())
            if "org.jetbrains.kotlin.cli.jvm.K2JVMCompiler" in args:
                reflect = Path(args[args.index("-cp") + 1].split(":")[-1])
                self.assertEqual(reflect.read_bytes(), b"kotlin-reflect.jar")

        with self.retire_inputs(gson, kotlin), \
                patch.object(java_pack, "GSON", hashlib.sha256(gson_bytes).hexdigest()), \
                patch.object(java_pack, "KOTLIN", hashlib.sha256(kotlin_data).hexdigest()), \
                patch.object(java_pack, "run", side_effect=checked_command) as run:
            java_pack.stage_verified_jdk("kotlin", target, jdk, gson, kotlin)
            self.assertEqual(run.call_count, 4)

    def test_verified_nuget_copy_checks_sha512_before_output(self):
        data = b"fixture NuGet archive"
        source = self.input("package.nupkg", data)
        dest = self.root / "staged.nupkg"
        digest = hashlib.sha512(data).hexdigest()
        with self.retire_inputs(source):
            inputs.copy_verified(source, dest, digest, inputs.LARGE_ARCHIVE_LIMIT, error="NuGet mismatch")
        self.assertEqual(dest.read_bytes(), data)
        bad = self.root / "bad.nupkg"
        with self.assertRaisesRegex(ValueError, "NuGet mismatch"):
            inputs.copy_verified(source, bad, digest, inputs.LARGE_ARCHIVE_LIMIT, error="NuGet mismatch")
        self.assertFalse(bad.exists())

    def test_swift_uses_checked_snapshot_and_keeps_individual_member_pins(self):
        members = {"lib/sourcekit.so": b"fixture SourceKit",
                   pack.swift.SOURCEKIT_HEADER: b"fixture SourceKit header"}
        swift_data = tar_bytes({pack.swift.ARCHIVE_PREFIX + n: content for n,content in members.items()})
        source = self.input("swift.tar.gz",swift_data)
        (self.root / "linux-x86_64.files").write_text("lib/sourcekit.so\nSwiftShims.pcm\n")

        def member_pins(data):
            return "".join(f"{hashlib.sha256(value).hexdigest()}  {name}\n" for name,value in data.items())

        (self.root / "linux-x86_64.sha256").write_text(member_pins(members))
        with patch.object(pack.swift,"HERE",self.root), \
                patch.object(pack.swift,"ARCHIVE_SHA",hashlib.sha256(swift_data).hexdigest()):
            with self.retire_inputs(source):
                pack.swift.extract(source, self.root / "swift-res", self.root / "swift-inc")
            self.assertEqual((self.root/"swift-res/lib/sourcekit.so").read_bytes(), members["lib/sourcekit.so"])
            self.assertEqual((self.root/"swift-inc/sourcekitd/sourcekitd.h").read_bytes(), members[pack.swift.SOURCEKIT_HEADER])

            source.write_bytes(swift_data)
            (self.root/"linux-x86_64.sha256").write_text(member_pins({**members,"lib/sourcekit.so":b"wrong"}))
            with self.assertRaisesRegex(ValueError, "wrong file lib/sourcekit.so"):
                pack.swift.extract(source, self.root / "swift-bad", self.root / "swift-bad-inc")

    def test_rust_stage_uses_bounded_ordinary_input_and_same_bytes(self):
        data = gzip.compress(b"fixture rust-analyzer")
        source = self.input("rust.pkg",data)
        (self.root/"rust").mkdir()
        (self.root/"rust/artifacts.json").write_text(json.dumps({"linux-amd64":{"sha256":hashlib.sha256(data).hexdigest()}}))
        with patch.object(rwg,"HERE",self.root):
            with self.retire_inputs(source):
                result = rwg.stage("rust","linux-amd64",source,self.root/"rust-stage")
            self.assertEqual((result/"bin/rust-analyzer").read_bytes(),b"fixture rust-analyzer")
            with patch.object(rwg,"MAX_ARCHIVE",1), self.assertRaisesRegex(ValueError,"bounded regular archive"):
                rwg.stage("rust","linux-amd64",source,self.root/"rust-bad")
            self.assertFalse((self.root/"rust-bad").exists())

    def test_snapshot_bound_and_anonymity_and_cleanup(self):
        source = self.input("bounded",b"1234")
        expected = hashlib.sha256(b"1234").hexdigest()
        with inputs.verified_snapshot(source,expected,4,error="digest") as spool:
            info = os.fstat(spool.fileno())
            self.assertEqual(info.st_nlink,0)
            self.assertEqual(info.st_uid,os.geteuid())
            self.assertEqual(stat.S_IMODE(info.st_mode),0o400)
            self.assertFalse(spool.writable())
            self.assertEqual(spool.read(), b"1234")
        self.assertTrue(spool.closed)
        for size,data in ((4,b""),(4,b"12345")):
            source.write_bytes(data)
            with self.assertRaisesRegex(ValueError,"bounded regular"), \
                    inputs.verified_snapshot(source,expected,size,error="digest"):
                self.fail("invalid input admitted")
        source.write_bytes(b"1234")
        for measured in (3,5):
            with patch.object(inputs.os,"fstat",return_value=SimpleNamespace(st_mode=stat.S_IFREG,st_size=measured)), \
                    self.assertRaisesRegex(ValueError,"length changed"):
                inputs.copy_bounded(source,8)
        fifo = self.root/"fifo"
        os.mkfifo(fifo)
        with self.assertRaisesRegex(ValueError,"bounded regular archive"):
            inputs.copy_bounded(fifo,4)

    def test_refuse_linked_spool(self):
        source = self.input("bound",b"input")
        def named_file(**kwargs):
            stream = (self.root/"linked").open(**kwargs)
            os.fchmod(stream.fileno(),0o600)
            return stream
        with patch.object(inputs.tempfile,"TemporaryFile",side_effect=named_file), \
                self.assertRaisesRegex(ValueError,"private anonymous archive spool"), \
                inputs.verified_snapshot(source,hashlib.sha256(b"input").hexdigest(),8,error="digest"):
            self.fail("accepted externally named spool")


if __name__=="__main__":unittest.main()
