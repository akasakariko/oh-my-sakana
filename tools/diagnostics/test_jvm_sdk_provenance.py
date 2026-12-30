"""A same-version local SDK or corrupt archive is not authority to construct a trusted package."""
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import prepare_jvm_dotnet_swift_ci as pack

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
                for mac in (False,True):
                    for fn,url,sha in [(pack.jdk21,pack.MAC_JDK_URL if mac else pack.JDK_URL,
                                        pack.MAC_JDK_SHA if mac else pack.JDK_SHA),
                                       (pack.dotnet_sdk,pack.MAC_NET_SDK if mac else pack.NET_SDK,
                                        pack.MAC_NET_SHA if mac else pack.NET_SHA)]:
                        with self.subTest(mac=mac,sdk=fn.__name__),patch.object(pack,"artifact",return_value=wrong) as fetch:
                            with self.assertRaisesRegex(ValueError,"wrong SDK archive digest"):fn(t,t,mac)
                            fetch.assert_called_once_with(url,sha,t)
            self.assertFalse((t/"temurin").exists());self.assertFalse((t/"dotnet").exists())
    def test_corrupt_cached_release_is_not_extracted(self):
        with tempfile.TemporaryDirectory() as td:
            t=Path(td);target=t/pack.JDK_URL.rsplit("/",1)[1];target.write_bytes(b"same official basename; not the publisher's bytes")
            with self.assertRaisesRegex(ValueError,"wrong digest"):pack.jdk21(t,t)
            self.assertFalse((t/"temurin").exists())

if __name__=="__main__":unittest.main()
