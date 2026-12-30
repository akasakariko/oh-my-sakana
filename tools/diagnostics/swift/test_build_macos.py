"""Offline tests for the literal vendor inventory and the limited signed cpio reader."""
import io
from pathlib import Path
import stat
import tempfile
import unittest

import build_macos as m


def record(name,data=b"",mode=stat.S_IFREG|0o644):
    name=name.encode()+b"\0"
    fields=(b"070707"+b"000000"*2+f"{mode:06o}".encode()+b"000000"*4+
            b"00000000000"+f"{len(name):06o}{len(data):011o}".encode())
    assert len(fields)==76
    return fields+name+data


class MacPack(unittest.TestCase):
    def test_finite_vendor_objects_match_rust_recipe(self):
        files=m.expected_files()
        self.assertEqual(47,len(files))
        self.assertIn(m.FRAMEWORK,files)
        self.assertNotIn(m.HEADER,files)
        self.assertFalse(any("sourcekitd.framework" in p or ".sdk" in p or "/plugins/" in p for p in files))
        rust=(m.HERE.parents[2]/"core/src/lsp/adapters/jvm_dotnet_swift.rs").read_text()
        mac=rust.split("// All vendor members",1)[1].split("pub(super) fn identity",1)[0]
        for p in files:self.assertIn('"'+m.PREFIX+'/'+p+'"',mac)
    def test_cpio_materializes_only_independent_expected_regular(self):
        with tempfile.TemporaryDirectory() as tmp:
            out=Path(tmp)/"out"
            data=record("./unrelated",b"do not extract")+record("../escape",b"outside")+record("./vendor",b"native")+record("TRAILER!!!")
            m.extract_members(io.BytesIO(data),{"vendor":out})
            self.assertEqual(list(Path(tmp).iterdir()),[out]);self.assertEqual(out.read_bytes(),b"native")
            self.assertEqual(out.stat().st_nlink,1)
    def test_rejects_selected_links_truncation_and_missing_files(self):
        data=[record("./v",b"../../somewhere",stat.S_IFLNK|0o777)+record("TRAILER!!!"),
              record("TRAILER!!!"),record("./v",b"binary")+b"070707"]
        for stream in data:
            with self.subTest(stream=stream), tempfile.TemporaryDirectory() as tmp:
                with self.assertRaises(ValueError):
                    m.extract_members(io.BytesIO(stream),{"v":Path(tmp)/"out"})

if __name__=="__main__":unittest.main()
