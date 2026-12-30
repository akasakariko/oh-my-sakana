"""Exercise the exact production argument parser without touching any SDK path."""
from pathlib import Path
import subprocess
import tempfile
import unittest

HERE = Path(__file__).resolve().parent
CLT = "/Library/Developer/CommandLineTools"
XCODE = "/Applications/Xcode.app/Contents/Developer"
TOOLCHAIN = XCODE + "/Toolchains/XcodeDefault.xctoolchain"
CLT_SDK = CLT + "/SDKs/MacOSX26.1.sdk"
XCODE_SDK = XCODE + "/Platforms/MacOSX.platform/Developer/SDKs/MacOSX26.1.sdk"


class Tests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.TemporaryDirectory()
        cls.binary = Path(cls.tmp.name) / "arguments"
        source = cls.binary.with_suffix(".c")
        source.write_text('''#include "bootstrap_args.h"
#include <stdio.h>
int main(int argc,char **argv){
    struct oms_clang_assets a;
    char path[OMS_ASSET_PATH_CAP];
    if(!oms_clang_arguments(argc,argv,&a,path))return 2;
    if(!a.cpp)return a.cpp_count==0?0:3;
    if(a.cpp_count!=1 || a.cpp_include[0]!=path)return 3;
    puts(path); return 0;
}
''')
        subprocess.run(["/usr/bin/cc", "-std=c11", "-Wall", "-Wextra", "-Werror",
                        "-Wpedantic", "-I", str(HERE), str(source), "-o", str(cls.binary)],
                       check=True, timeout=30)

    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()

    def args(self, *, cpp=True, sdk=CLT_SDK, tools=CLT):
        return ["cpp" if cpp else "c", "unused-test-profile",
                tools + "/usr/lib/libclang.dylib", sdk,
                tools + "/usr/lib/clang/20/include", sdk + "/usr/include"]

    def invoke(self, args):
        return subprocess.run([self.binary, *args], check=False, capture_output=True,
                              env={}, cwd="/", text=True, timeout=5)

    def test_both_fixed_layouts_of_each_selected_apple_installation(self):
        for tools, sdk in ((CLT, CLT_SDK), (TOOLCHAIN, XCODE_SDK)):
            for tag, expected in (("sdk-libcxx", sdk + "/usr/include/c++/v1"),
                                  ("toolchain-libcxx", tools + "/usr/include/c++/v1")):
                with self.subTest(tools=tools, tag=tag):
                    res = self.invoke([*self.args(tools=tools, sdk=sdk), tag])
                    self.assertEqual((res.returncode, res.stdout.strip(), res.stderr),
                                     (0, expected, ""))

    def test_c_does_not_require_or_accept_a_chosen_libcxx_layout(self):
        args = self.args(cpp=False)
        res = self.invoke(args)
        self.assertEqual((res.returncode, res.stdout, res.stderr), (0, "", ""))
        for extra in (["sdk-libcxx"], ["toolchain-libcxx"], [CLT_SDK + "/usr/include/c++/v1"]):
            self.assertEqual(self.invoke(args + extra).returncode, 2)

    def test_cpp_requires_one_recognized_location_and_never_an_external_path(self):
        args = self.args()
        for extra in ([], ["unknown"], [CLT_SDK + "/usr/include/c++/v1"],
                      ["sdk-libcxx", "toolchain-libcxx"], ["sdk-libcxx/"], ["SDK-LIBCXX"]):
            with self.subTest(extra=extra):
                res = self.invoke(args + extra)
                self.assertEqual((res.returncode, res.stdout, res.stderr), (2, "", ""))

    def test_other_resource_arguments_remain_strict(self):
        for index, value in ((2, "/tmp/libclang.dylib"), (3, CLT_SDK + "/"),
                             (4, CLT + "/usr/lib/clang/2+0/include"),
                             (4, CLT + "/usr/../lib/clang/20/include"),
                             (5, "/another/SDK/usr/include")):
            with self.subTest(index=index, value=value):
                args = self.args()
                args[index] = value
                res = self.invoke(args + ["sdk-libcxx"])
                self.assertEqual((res.returncode, res.stdout, res.stderr), (2, "", ""))

    def test_derived_path_must_fit_before_adding_constant_suffix(self):
        sdk = "/" + "s" * (4096 - len("/usr/include") - 1)
        args = self.args(sdk=sdk)
        self.assertEqual(len(args[-1]), 4096)
        self.assertEqual(self.invoke(args + ["sdk-libcxx"]).returncode, 2)

if __name__ == "__main__":
    unittest.main()
