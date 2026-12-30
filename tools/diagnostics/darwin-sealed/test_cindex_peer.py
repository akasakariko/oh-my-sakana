"""Portable, genuine libclang protocol/overlay regression tests only."""
import json
import os
from pathlib import Path
import select
import subprocess
import tempfile
import time
import unittest
from urllib.parse import quote

HERE = Path(__file__).resolve().parent
ROOT = "file:///__oms_c_lsp_buffers/"
DSO = "/usr/lib/x86_64-linux-gnu/libclang-19.so.19"


class Peer:
    def __init__(self, image, cpp):
        self.p = subprocess.Popen([image, "cpp" if cpp else "c"], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                  env={}, cwd="/", bufsize=0)
    def send(self, method, params=None, identifier=None):
        obj = {"jsonrpc":"2.0", "method":method}
        if params is not None:
            obj["params"] = params
        if identifier is not None:
            obj["id"] = identifier
        body = json.dumps(obj, ensure_ascii=True).encode()
        self.p.stdin.write(b"Content-Length: "+str(len(body)).encode()+b"\r\n\r\n"+body)
    def receive(self):
        deadline = time.monotonic()+8
        def read(n):
            out = b""
            while len(out)<n:
                left = deadline-time.monotonic()
                if left<=0 or not select.select([self.p.stdout],[],[],left)[0]:
                    raise TimeoutError("test compiler reply")
                v = os.read(self.p.stdout.fileno(),n-len(out))
                if not v: raise EOFError("test compiler reply")
                out += v
            return out
        header = b""
        while not header.endswith(b"\r\n\r\n"):
            header += read(1)
            if len(header)>128: raise ValueError("bad reply header")
        size=int(header.removeprefix(b"Content-Length: ").strip())
        if not 0<size<=512*1024: raise ValueError("bad reply size")
        return json.loads(read(size))
    def start(self):
        self.send("initialize",{},1)
        assert self.receive()["result"]["serverInfo"]=={"name":"oms-clang-cindex","version":"1"}
        self.send("initialized",{})
    def open(self, uri, lang, version, text):
        self.send("textDocument/didOpen",{"textDocument":{"uri":uri,"languageId":lang,"version":version,"text":text}})
    def change(self, uri, version, text):
        self.send("textDocument/didChange",{"textDocument":{"uri":uri,"version":version},"contentChanges":[{"text":text}]})
    def diagnostics(self, uri, identifier):
        self.send("textDocument/diagnostic",{"textDocument":{"uri":uri}},identifier)
        result=self.receive()
        assert result["id"]==identifier
        return result["result"]["items"]
    def finish(self):
        self.send("shutdown",None,999)
        assert self.receive()=={"jsonrpc":"2.0","id":999,"result":None}
        self.send("exit")
        self.p.stdin.close()
        assert self.p.wait(timeout=5)==0
    def close(self):
        if self.p.poll() is None:
            self.p.kill()
            self.p.wait(timeout=5)
        self.p.stdin.close()
        self.p.stdout.close()

class Tests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not Path(DSO).is_file():
            raise RuntimeError("fixed portable libclang19 fixture unavailable")
        if Path("/__oms_c_lsp_buffers").exists():
            raise RuntimeError("portable virtual root must not physically exist")
        cls.tmp=tempfile.TemporaryDirectory()
        work=Path(cls.tmp.name)
        main=work/"test-main.c"
        # A separate direct test executable, never the production bootstrap.
        main.write_text('''#include "bootstrap.h"
#include <string.h>
int main(int argc,char**argv){
 if(argc!=2)return 1;
 struct oms_clang_assets a={!strcmp(argv[1],"cpp"),
 "/usr/lib/x86_64-linux-gnu/libclang-19.so.19","/",
 "/usr/lib/gcc/x86_64-linux-gnu/14/include","/usr/include",{0,0},0};
 return oms_clang_prepare(&a)?oms_clang_lsp():1;
}
''')
        cls.image=str(work/"test-peer")
        subprocess.run(["/usr/bin/cc","-std=c11","-D_POSIX_C_SOURCE=200809L","-Wall","-Wextra","-Werror",
                        "-I",str(HERE),str(main),str(HERE/"json.c"),str(HERE/"cindex_peer.c"),"-ldl","-o",cls.image],
                       check=True,timeout=30)
    @classmethod
    def tearDownClass(cls):
        cls.tmp.cleanup()
    def test_actual_nested_overlay_error_and_clear(self):
        for lang in ("c","cpp"):
            with self.subTest(lang=lang):
                peer=Peer(self.image,lang=="cpp")
                try:
                    peer.start()
                    peer.open(ROOT+"nested/inner.h",lang,1,"#define INNER 3\n")
                    peer.open(ROOT+"nested/value.h",lang,2,'#include "./inner.h"\n#define VALUE INNER\n')
                    uri=ROOT+"src/demo."+lang
                    code='#include "../nested/value.h"\n'
                    if lang=="cpp":code+="template<class T>T id(T v){return v;}\nint main(){return id(VALUE)+oms_missing;}\n"
                    else:code+="int main(void){return VALUE+oms_missing;}\n"
                    fixed=code.replace("+oms_missing","")
                    peer.open(uri,lang,3,fixed)
                    self.assertEqual(peer.diagnostics(uri,2),[])
                    variants=((code,"oms_missing"),(fixed+"int t(void){return ((int)3).field;}\n","member reference base type"),
                              (fixed+"int s(void){return 0}\n","expected ';'"))
                    for version,(changed,marker) in enumerate(variants):
                        peer.change(uri,4+version*2,changed)
                        errors=peer.diagnostics(uri,3+version*2)
                        self.assertEqual(len(errors),1)
                        self.assertEqual(errors[0]["severity"],1)
                        self.assertIn(marker,errors[0]["message"])
                        peer.change(uri,5+version*2,fixed)
                        self.assertEqual(peer.diagnostics(uri,4+version*2),[])
                    peer.finish()
                finally:peer.close()
    def test_actual_utf8_offsets_and_newlines(self):
        peer=Peer(self.image,False)
        try:
            peer.start();uri=ROOT+"source.c"
            prefix="int main(void){ /* 日本語 😀 */ return "
            for i,end in enumerate(("\r","\r\n","\n"),start=2):
                code="// before"+end+prefix+"missing; }"+end
                if i==2:peer.open(uri,"c",i,code)
                else:peer.change(uri,i,code)
                result=peer.diagnostics(uri,i)
                a=len(prefix.encode())
                self.assertEqual(result[0]["range"],{"start":{"line":1,"character":a},
                                                    "end":{"line":1,"character":a+len("missing")}})
            peer.finish()
        finally:peer.close()

    def test_real_sdk_identifier_extent_and_true_insertion_after_unicode_crlf(self):
        for lang in ("c","cpp"):
            with self.subTest(lang=lang):
                peer=Peer(self.image,lang=="cpp")
                try:
                    peer.start();uri=ROOT+"regression."+lang
                    prefix="int main(void){ /* 日本語 😀 */ return "
                    token="oms_missing_sdk_value"
                    source="// 制御\r\n"+prefix+token+";}\r\n"
                    peer.open(uri,lang,1,source)
                    row,=peer.diagnostics(uri,2); a=len(prefix.encode())
                    self.assertIn(token,row["message"])
                    self.assertEqual(row["range"],{"start":{"line":1,"character":a},
                                                   "end":{"line":1,"character":a+21}})
                    peer.change(uri,2,"// 制御\r\n"+prefix+"0}\r\n")
                    row,=peer.diagnostics(uri,3)
                    self.assertIn("expected ';'",row["message"])
                    point={"line":1,"character":a+1}
                    self.assertEqual(row["range"],{"start":point,"end":point})
                    peer.change(uri,3,"// 制御\r\n"+prefix+"0;}\r\n")
                    self.assertEqual(peer.diagnostics(uri,4),[])
                    peer.finish()
                finally:peer.close()

    def test_filename_specific_include_error_and_ordinary_readable_control(self):
        with tempfile.TemporaryDirectory() as temp:
            header=Path(temp)/"not-admitted-private.h";quoted='"'+str(header)+'"'
            source="#include "+quoted+"\r\nint demo(void){return 0;}\r\n";uri=ROOT+"include.c"
            peer=Peer(self.image,False)
            try:
                peer.start();peer.open(uri,"c",1,source)
                row,=peer.diagnostics(uri,2); a=len("#include ")
                self.assertIn(str(header),row["message"]);self.assertIn("file not found",row["message"])
                self.assertEqual(row["code"],"oms_cindex_header_view")
                self.assertEqual(row["range"],{"start":{"line":0,"character":a},
                                               "end":{"line":0,"character":a+len(quoted.encode())}})
                # This portable process is intentionally not a sandbox: the
                # same include now clears, proving the negative is specific.
                header.write_text("#define OMS_PRIVATE_CONTROL 19 /* OMS_CANARY_CONTENT_ONLY_37 */\n")
                peer.change(uri,2,source)
                self.assertEqual(peer.diagnostics(uri,3),[])
                peer.finish()
            finally:peer.close()

    def test_actual_include_denial_missing_and_unrelated_user_error_text(self):
        # The fixture is owned by this non-root test, with no wider grants.
        self.assertNotEqual(os.geteuid(),0,"ordinary non-root denial fixture required")
        with tempfile.TemporaryDirectory() as temp:
            header=Path(temp)/"own-denied.h"
            header.write_text("#define OMS_PRIVATE_CONTROL 19 /* OMS_CANARY_CONTENT_ONLY_37 */\n")
            quoted='"'+str(header)+'"'
            header.chmod(0)
            try:
                for lang in ("c","cpp"):
                    with self.subTest(lang=lang):
                        peer=Peer(self.image,lang=="cpp")
                        try:
                            peer.start();uri=ROOT+"denied."+lang
                            absent="oms_nonexistent_native_header_421.h"
                            cases=[
                                ('#include '+quoted+'\r\n',str(header),"oms_cindex_header_view"),
                                ('#include "'+absent+'"\r\n',absent,"oms_cindex_header_view"),
                                ('#include <'+absent+'>\r\n',absent,"oms_cindex_header_view"),
                                ('#error file not found\r\n',"file not found","oms_cindex_diagnostic"),
                                ("#error '"+absent+"' file not found\r\n",absent,"oms_cindex_diagnostic"),
                                ("#error cannot open file '"+str(header)+"': Permission denied\r\n",
                                 "Permission denied","oms_cindex_diagnostic"),
                            ]
                            peer.open(uri,lang,1,"int good;\r\n")
                            self.assertEqual(peer.diagnostics(uri,1),[])
                            for i,(source,marker,code) in enumerate(cases):
                                version=2+2*i
                                peer.change(uri,version,source); row,=peer.diagnostics(uri,version)
                                self.assertEqual(row["severity"],1);self.assertEqual(row["code"],code)
                                self.assertIn(marker,row["message"]);self.assertNotIn("OMS_CANARY_CONTENT_ONLY_37",row["message"])
                                if i==0:self.assertIn("Permission denied",row["message"])
                                elif i<3:self.assertIn("file not found",row["message"])
                                else:self.assertEqual(row["range"],{"start":{"line":0,"character":1},
                                                                  "end":{"line":0,"character":6}})
                                peer.change(uri,version+1,"int good;\r\n")
                                self.assertEqual(peer.diagnostics(uri,version+1),[])
                            # Independent readable control on the same file and peer.
                            header.chmod(0o600)
                            peer.change(uri,14,cases[0][0]);self.assertEqual(peer.diagnostics(uri,14),[])
                            header.chmod(0)
                            peer.finish()
                        finally:peer.close()
            finally:header.chmod(0o600)

    def test_actual_error_limit_fatal_is_not_a_complete_source_or_header_frame(self):
        for lang in ("c","cpp"):
            with self.subTest(lang=lang):
                peer=Peer(self.image,lang=="cpp")
                try:
                    peer.start();uri=ROOT+"error-limit."+lang
                    peer.open(uri,lang,1,"int good;\n")
                    self.assertEqual(peer.diagnostics(uri,2),[])
                    source="".join("int f%d(void){return missing%d;}\n"%(i,i) for i in range(110))
                    peer.change(uri,2,source)
                    peer.send("textDocument/diagnostic",{"textDocument":{"uri":uri}},3)
                    response=peer.receive()
                    self.assertEqual(response,{"jsonrpc":"2.0","id":3,"error":
                        {"code":-32603,"message":"compiler diagnostics unavailable"}})
                    peer.change(uri,3,"int good;\n")
                    self.assertEqual(peer.diagnostics(uri,4),[])
                    peer.finish()
                finally:peer.close()

    def test_actual_unicode_filename_and_registered_cpp_suffix(self):
        for lang, suffix in (("c","c"),("cpp","c++")):
            with self.subTest(lang=lang):
                peer=Peer(self.image,lang=="cpp")
                try:
                    peer.start()
                    header=ROOT+quote("目录/头文件.h",safe="/+")
                    uri=ROOT+quote("源码/示例."+suffix,safe="/+")
                    peer.open(header,lang,1,"#define VALUE 3\n")
                    code='#include "../目录/头文件.h"\nint demo(){return VALUE+oms_missing;}\n'
                    peer.open(uri,lang,2,code)
                    errors=peer.diagnostics(uri,2)
                    self.assertEqual(len(errors),1)
                    self.assertIn("oms_missing",errors[0]["message"])
                    peer.change(uri,3,code.replace("+oms_missing",""))
                    self.assertEqual(peer.diagnostics(uri,3),[])
                    peer.finish()
                finally:peer.close()

if __name__=="__main__":
    unittest.main()
