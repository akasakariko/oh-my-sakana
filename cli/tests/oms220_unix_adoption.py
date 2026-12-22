"""Local HTTPS OMS adoption fixture. Native APFS is gated by --require-native-apfs."""
from pathlib import Path

if not __debug__:
    raise RuntimeError("OMS adoption fixture requires Python assertions enabled")

import contextlib, hashlib, http.server, io, json, os, platform, plistlib, shutil, ssl, subprocess, sys, tarfile, tempfile, threading

TESTS=Path(__file__).resolve().parent
REPO=TESTS.parents[1]
sys.path.insert(0,str(TESTS))
from provider_presets import ephemeral_tls, QuietHandler

HOSTS=("api.github.com", "github.com")
LATEST="/repos/akasakariko/oh-my-sakana/releases/latest"
OLD="0.0.10"; NEXT="0.0.11"
SYSTEM={"Linux":"linux","Darwin":"darwin"}[platform.system()]
MACHINE={"x86_64":"x86_64","aarch64":"aarch64","arm64":"aarch64"}[platform.machine()]
ASSET=f"oms-{SYSTEM}-{MACHINE}.tar.gz"
DOWNLOAD=f"/akasakariko/oh-my-sakana/releases/download/v{NEXT}/{ASSET}"
REQUIRE_NATIVE_APFS="--require-native-apfs" in sys.argv

def assert_native_case_insensitive_apfs(root):
    assert SYSTEM=="darwin", "native APFS proof requires a Darwin runner"
    assert os.geteuid()!=0, "run fixture as an ordinary nonroot user"
    df=subprocess.check_output(["/bin/df","-P",str(root)],text=True,timeout=10)
    mount=df.splitlines()[-1].split(None,5)[-1]
    disk=plistlib.loads(subprocess.check_output(
        ["/usr/sbin/diskutil","info","-plist",mount],timeout=10))
    fs_names=[disk.get(k,"") for k in ("FilesystemType","FileSystemPersonality",
                                      "TypeBundleName","Content")]
    assert any("APFS" in str(name).upper() for name in fs_names), (mount,fs_names)
    witness=root/"nativeCaseWitness"; witness.write_bytes(b"owned APFS witness")
    alias=root/"NATIVECASEWITNESS"
    assert alias.is_file() and os.path.samefile(witness,alias), "fixture volume is not case-insensitive"
    print(f"PASS Darwin {platform.machine()} APFS case-insensitive fixture ({mount}, {fs_names})")

class Proxy(QuietHandler):
    def do_CONNECT(self):
        if self.path not in [host+":443" for host in HOSTS]:
            return self.send_error(403)
        self.send_response_only(200, "Connection Established")
        self.end_headers()
        try:
            sock=self.server.tls.wrap_socket(self.connection, server_side=True)
        except (ssl.SSLEOFError, ConnectionResetError):
            return
        with sock:
            Metadata(sock,self.client_address,self.server)

class Metadata(QuietHandler):
    def do_GET(self):
        host=self.headers["Host"].removesuffix(":443")
        self.server.requests.append((host,self.path))
        request=(host,self.path)
        record={
            (HOSTS[0],LATEST):self.server.metadata,
            (HOSTS[1],DOWNLOAD):self.server.archive,
            (HOSTS[1],DOWNLOAD+".sha256"):self.server.checksum,
        }.get(request)
        if record is None:
            return self.send_error(404)
        if self.path == DOWNLOAD and self.server.block_archive is not None:
            self.server.archive_entered.set()
            if not self.server.block_archive.wait(15):
                return self.send_error(503)
        self.send_response(200)
        self.send_header("Content-Length",str(len(record)))
        self.end_headers()
        with contextlib.suppress(ConnectionError):
            self.wfile.write(record)

def test(binary, root, server):
    home=root/'home'; home.mkdir(mode=0o700)
    target=home/'custom bin'; target.mkdir(mode=0o700)
    staged=target/'.oms-install.A1b2c3d4'; staged.mkdir(mode=0o700)
    executable=staged/'oms'; shutil.copyfile(binary,executable); executable.chmod(0o755)
    target_exe=target/'oms'
    if REQUIRE_NATIVE_APFS:
        assert os.path.samefile(executable,staged/'OMS')
        assert os.path.samefile(staged,staged.with_name('.OMS-INSTALL.a1B2c3D4'))
    cfg=home/".config"/"owners"/"oms"
    env={"HOME":str(home), "SAKANA_HOME":str(cfg), "PATH":os.defpath,
         "SSL_CERT_FILE":str(root/'ca.pem'), "HTTPS_PROXY":f"http://127.0.0.1:{server.server_port}"}
    def call(path,*args,ok=True,local_env=None):
        result=subprocess.run([path,*args],env=env if local_env is None else local_env,cwd=home,capture_output=True,text=True,timeout=30)
        assert (result.returncode == 0)==ok, result
        return result.stdout+result.stderr
    assert call(executable,"--version").strip()==f"oms {OLD}"
    assert call(executable,"--oms-installer-protocol").strip()==f"OMS-INSTALL 1 v{OLD} stable"
    assert not (home/'.config').exists()
    call(executable,"--oms-commit-install-v1","v0.0.99",ok=False)
    assert not target_exe.exists() and not (home/'.config').exists()
    bin_alias=home/"install parent alias"; bin_alias.symlink_to(target,target_is_directory=True)
    for overlapping in (target_exe, target_exe/"descendant", bin_alias/"oms", bin_alias/"oms"/"nested"/"leaf",
                        target/"OMS", target/"oMs"/"case-descendant", bin_alias/"OmS"/"nested"):
        refused=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                     local_env={**env,"SAKANA_HOME":str(overlapping)})
        assert "fixed executable path" in refused, refused
        assert executable.exists() and not target_exe.exists()
        assert set(target.iterdir()) == {staged}
    rejected=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                  local_env={**env,"SAKANA_HOME":str(staged/".disposable config")})
    assert "disposable install stage" in rejected and executable.exists() and not target_exe.exists()
    rejected=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                  local_env={**env,"SAKANA_HOME":str(target/".oms-updates-v1"/".overlap")})
    assert "private install state" in rejected and executable.exists() and not target_exe.exists()
    assert not (target/".oms-updates-v1").exists()
    rejected=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                  local_env={**env,"SAKANA_HOME":str(target/".OMS-UPDATES-V1"/".overlap")})
    assert "private install state" in rejected and not (target/".OMS-UPDATES-V1").exists()
    stage_alias=staged.with_name(".OMS-INSTALL.a1B2c3D4")
    before_stage=staged.stat().st_ino
    before_image=executable.stat().st_ino
    rejected=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                  local_env={**env,"SAKANA_HOME":str(stage_alias/".overlap")})
    assert "disposable install stage" in rejected and not (stage_alias/".overlap").exists()
    assert staged.stat().st_ino==before_stage and executable.stat().st_ino==before_image
    assert set(staged.iterdir())=={executable} and not target_exe.exists()
    other_slot=home/"another install"/".oms-updates-v1"/"a"
    other_slot.mkdir(parents=True,mode=0o700)
    other_alias=home/"other install state alias"; other_alias.symlink_to(other_slot,target_is_directory=True)
    rejected=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                  local_env={**env,"SAKANA_HOME":str(other_alias/".bad config")})
    assert "private install state" in rejected and executable.exists() and not target_exe.exists()
    assert not list(other_slot.iterdir())
    alias=home/"temporary alias"; alias.symlink_to(staged,target_is_directory=True)
    rejected=call(executable,"--oms-commit-install-v1",f"v{OLD}",ok=False,
                  local_env={**env,"SAKANA_HOME":str(alias/".aliased stage")})
    assert "disposable install stage" in rejected and executable.exists() and not target_exe.exists()
    assert not (staged/".aliased stage").exists()
    call(executable,"--oms-commit-install-v1",f"v{OLD}")
    assert not executable.exists() and call(target_exe,"--version").strip()==f"oms {OLD}"
    if REQUIRE_NATIVE_APFS:
        assert os.path.samefile(target_exe,target/'OMS')
    call(target_exe,"--oms-commit-install-v1",f"v{OLD}",ok=False)
    if "--helper-only" in sys.argv:
        assert (target/'.oms-updates-v1').is_dir()
        print("PASS real Unix Rust handoff module with standalone CLI shim")
        return
    call(target_exe,"update","--channel","experimental",ok=False)
    assert not server.requests
    old_inode=target_exe.stat().st_ino
    state=target/'.oms-updates-v1'
    receipts=list((cfg/'.oms-release-channels-v1').iterdir())
    assert len(receipts)==1
    baseline_move="--baseline-move" in sys.argv
    identity_before=None if baseline_move else (state/'install-id').read_text()
    moved=home/'same physical install renamed'
    target.rename(moved)
    target=moved
    target_exe=target/'oms'
    state=target/'.oms-updates-v1'
    assert target_exe.stat().st_ino==old_inode
    if not baseline_move: assert (state/'install-id').read_text()==identity_before
    old_record=(receipts[0]/'a').read_text()
    anchor_a=next((state/'a').iterdir())
    assert anchor_a.stat().st_ino==old_inode
    assert "stable" in old_record
    assert f"Latest:    OMS {NEXT}" in call(target_exe,"update","--check")
    assert server.requests == [(HOSTS[0],LATEST)]
    good=server.checksum
    server.checksum=(f"{'0'*64}  {ASSET}\n").encode()
    assert "SHA-256 mismatch" in call(target_exe,"update",ok=False)
    assert target_exe.stat().st_ino == old_inode and (receipts[0]/'a').read_text()==old_record
    assert not (state/'b').exists()
    server.checksum=good
    pause=threading.Event()
    server.block_archive=pause
    server.archive_entered=threading.Event()
    with subprocess.Popen([target_exe,"update"],env=env,cwd=home,text=True,
                          stdout=subprocess.PIPE,stderr=subprocess.PIPE) as updater:
        assert server.archive_entered.wait(12), "managed updater never requested fixture archive"
        updater.stdout.close()  # initial version report predated the request
        pause.set()
        assert updater.wait(timeout=30)==0, updater.stderr.read()
    server.block_archive=None
    assert call(target_exe,"--version").strip()==f"oms {NEXT}"
    assert target_exe.stat().st_ino != old_inode
    assert list((cfg/'.oms-release-channels-v1').iterdir()) == receipts, "directory move split the channel namespace"
    assert next((state/'b').iterdir()).stat().st_ino==target_exe.stat().st_ino
    assert f"\n{NEXT}\nstable\n" in (receipts[0]/'b').read_text()
    if not baseline_move: assert (state/'install-id').read_text()==identity_before
    copied=home/"copied managed tree"
    shutil.copytree(target,copied)
    copied_exe=copied/"oms"
    # A copied marker on its own must not select the former namespace.
    # Use a Rust helper stage with the v0.0.10 image to exercise adoption,
    # because the v0.0.11 payload in this fixture is a valid shell stand-in.
    copied_stage=copied/".oms-install.E5f6G7h8"; copied_stage.mkdir(mode=0o700)
    copied_stage_exe=copied_stage/"oms"; shutil.copyfile(binary,copied_stage_exe); copied_stage_exe.chmod(0o755)
    before_copied=copied_exe.stat().st_ino
    refused=call(copied_stage_exe,"--oms-commit-install-v1",f"v{OLD}",ok=False)
    assert "different physical directory" in refused, refused
    assert copied_exe.stat().st_ino==before_copied
    assert list((cfg/'.oms-release-channels-v1').iterdir()) == receipts
    second=home/"second install"; second.mkdir(mode=0o700)
    second_exe=second/"oms"; shutil.copyfile(binary,second_exe); second_exe.chmod(0o755)
    assert f"OMS {NEXT}" in call(second_exe,"update")
    assert call(second_exe,"--version").strip()==f"oms {NEXT}"
    assert set(second.iterdir()) == {second_exe}
    assert list((cfg/'.oms-release-channels-v1').iterdir()) == receipts
    assert next((state/'b').iterdir()).stat().st_ino==target_exe.stat().st_ino

    print("PASS real staged helper and managed oms update, local TLS fixtures only")

def invalid_config_adoption(binary, root, server):
    home=root/"legacy refusal cases"; home.mkdir(mode=0o700)
    blocked=home/"nonwritable explicit config"; blocked.mkdir(mode=0o500)
    too_deep=home.joinpath(*[f"missing-{n}" for n in range(9)])
    for i,(config,diagnostic) in enumerate(((blocked,"permission denied"),
                                           (too_deep,"too many missing"))):
        if "--deep-only" in sys.argv and i==0: continue
        server.requests.clear()
        install=home/f"legacy bin {i}"; install.mkdir(mode=0o700)
        old=install/"oms"; shutil.copyfile(binary,old); old.chmod(0o755)
        old_inode=old.stat().st_ino
        stage=install/".oms-install.U1v2W3x4"; stage.mkdir(mode=0o700)
        staged=stage/"oms"; shutil.copyfile(binary,staged); staged.chmod(0o755)
        env={"HOME":str(home), "SAKANA_HOME":str(config), "PATH":os.defpath,
             "SSL_CERT_FILE":str(root/'ca.pem'), "HTTPS_PROXY":f"http://127.0.0.1:{server.server_port}"}
        def run(path,*args):
            return subprocess.run([path,*args],cwd=home,env=env,capture_output=True,
                                  text=True,timeout=30)
        refused=run(staged,"--oms-commit-install-v1",f"v{OLD}")
        assert refused.returncode and diagnostic in refused.stderr.lower(), refused
        assert old.stat().st_ino==old_inode and staged.exists()
        assert not (install/".oms-updates-v1").exists(), "refused adoption initialized install state"
        assert not (config/".oms-release-channels-v1").exists()
        assert not server.requests
        # Keep the bad config: an unaffected legacy self-updater does not
        # open it, still downloads from Latest, and creates no receipt.
        legacy=run(old,"update")
        assert legacy.returncode==0 and f"OMS {NEXT}" in legacy.stdout, legacy
        assert old.stat().st_ino!=old_inode
        assert not (install/".oms-updates-v1").exists()
        assert not (config/".oms-release-channels-v1").exists()
        assert server.requests==[(HOSTS[0],LATEST),(HOSTS[1],DOWNLOAD+".sha256"),(HOSTS[1],DOWNLOAD)]
    print("PASS bad config adoption leaves the legacy route intact")

def prepared_namespace_obstruction(binary, root, server):
    home=root/"late config refusal cases"; home.mkdir(mode=0o700)
    for i in range(2):
        server.requests.clear()
        install=home/f"prepared legacy bin {i}"; install.mkdir(mode=0o700)
        old=install/"oms"; shutil.copyfile(binary,old); old.chmod(0o755)
        old_inode=old.stat().st_ino
        stage=install/".oms-install.Q1r2S3t4"; stage.mkdir(mode=0o700)
        staged=stage/"oms"; shutil.copyfile(binary,staged); staged.chmod(0o755)
        # Seed ordinary *inactive* transaction state to isolate the exact
        # per-key mkdir/mode boundary. There is no anchor or receipt.
        state=install/".oms-updates-v1"; state.mkdir(mode=0o700)
        lock=state/"writer"; lock.write_text(""); lock.chmod(0o600)
        info=install.stat(); key=f"{i+100:032x}"
        marker=state/"install-id"
        identity=f"{info.st_dev}:{info.st_ino}\n{key}\n"
        marker.write_text(identity); marker.chmod(0o600)
        config=home/f"private config {i}"; config.mkdir(mode=0o700)
        namespaces=config/".oms-release-channels-v1"; namespaces.mkdir(mode=0o700)
        obstructor=namespaces/key; obstructor.mkdir(mode=0o500)
        env={"HOME":str(home), "SAKANA_HOME":str(config), "PATH":os.defpath,
             "SSL_CERT_FILE":str(root/'ca.pem'), "HTTPS_PROXY":f"http://127.0.0.1:{server.server_port}"}
        def run(path,*args):
            return subprocess.run([path,*args],cwd=home,env=env,capture_output=True,
                                  text=True,timeout=30)
        refused=run(staged,"--oms-commit-install-v1",f"v{OLD}")
        assert refused.returncode and "OMS receipt directory is not private" in refused.stderr, refused
        assert not server.requests
        assert old.stat().st_ino==old_inode and staged.exists()
        assert set(state.iterdir())=={lock,marker} and marker.read_text()==identity
        assert not list(obstructor.iterdir())
        if i==0:
            legacy=run(old,"update")
            assert legacy.returncode==0 and f"OMS {NEXT}" in legacy.stdout, legacy
            assert old.stat().st_ino!=old_inode and set(state.iterdir())=={lock,marker}
            assert marker.read_text()==identity and not list(obstructor.iterdir())
            assert server.requests==[(HOSTS[0],LATEST),(HOSTS[1],DOWNLOAD+".sha256"),(HOSTS[1],DOWNLOAD)]
        else:
            obstructor.rmdir()
            retried=run(staged,"--oms-commit-install-v1",f"v{OLD}")
            assert retried.returncode==0, retried
            assert old.stat().st_ino!=old_inode and not staged.exists()
            assert (obstructor/"a").is_file() and marker.read_text()==identity
            assert next((state/"a").iterdir()).stat().st_ino==old.stat().st_ino
            assert not server.requests
    print("PASS late per-key refusal preserves inactive state, legacy update and retry")

def malformed_missing_install_id(binary, root, server, anchored):
    server.requests.clear()
    home=root/f"missing install id {anchored}"; home.mkdir(mode=0o700)
    install=home/"actual legacy bin"; install.mkdir(mode=0o700)
    old=install/"oms"; shutil.copyfile(binary,old); old.chmod(0o755)
    inode=old.stat().st_ino
    state=install/".oms-updates-v1"; state.mkdir(mode=0o700)
    lock=state/"writer"; lock.write_text(""); lock.chmod(0o600)
    slot=state/"a"; slot.mkdir(mode=0o700)
    anchor=slot/("0"*31+"1")
    if anchored:
        anchor.write_bytes(b"ordinary synthetic inactive file"); anchor.chmod(0o600)
        assert not os.path.samefile(old,anchor)
    config=home/"no config yet"
    env={"HOME":str(home), "SAKANA_HOME":str(config), "PATH":os.defpath,
         "SSL_CERT_FILE":str(root/'ca.pem'), "HTTPS_PROXY":f"http://127.0.0.1:{server.server_port}"}
    refused=subprocess.run([old,"update"],cwd=home,env=env,capture_output=True,text=True,timeout=30)
    assert refused.returncode and "missing identity" in refused.stderr, refused
    assert server.requests==[]  # invalid state is recognized even before choosing a feed
    assert old.stat().st_ino==inode and set(state.iterdir())=={lock,slot}
    assert set(slot.iterdir())==({anchor} if anchored else set()) and not config.exists()
    print(f"PASS {'anchored' if anchored else 'empty'} slot with missing install identity refuses without repair")

if __name__=="__main__":
    fixture_parent=Path(os.environ.get("OMS_ADOPTION_FIXTURE_TMP",REPO))
    with tempfile.TemporaryDirectory(prefix="runtime-fixture-",dir=fixture_parent) as temporary:
        root=Path(temporary).resolve()
        if REQUIRE_NATIVE_APFS:
            assert_native_case_insensitive_apfs(root)
        with http.server.ThreadingHTTPServer(("127.0.0.1",0),Proxy) as server:
            server.tls=ephemeral_tls(root,HOSTS)
            server.requests=[]
            server.block_archive=None
            server.metadata=json.dumps({"tag_name":f"v{NEXT}","draft":False,"prerelease":False}).encode()
            out=io.BytesIO()
            with tarfile.open(fileobj=out,mode="w:gz") as tf:
                exe=(f"#!/bin/sh\ncase \"$1\" in\n --version) echo 'oms {NEXT}' ;;\n"
                     f" --oms-update-protocol) echo 'OMS-UPDATE 1 v{NEXT} stable' ;;\n"
                     " *) exit 2 ;;\nesac\n").encode()
                info=tarfile.TarInfo("oms"); info.mode=0o755; info.size=len(exe)
                tf.addfile(info,io.BytesIO(exe))
            server.archive=out.getvalue()
            server.checksum=(f"{hashlib.sha256(server.archive).hexdigest()}  {ASSET}\n").encode()
            watcher=threading.Thread(target=server.serve_forever,daemon=True); watcher.start()
            try:
                binary=Path(sys.argv[1]).resolve()
                if "--missing-id-only" in sys.argv:
                    malformed_missing_install_id(binary,root,server,"--empty-slot-only" not in sys.argv)
                else:
                    if "--preflight-only" not in sys.argv:
                        test(binary,root,server)
                    if "--helper-only" not in sys.argv and "--baseline-move" not in sys.argv:
                        invalid_config_adoption(binary,root,server)
                        prepared_namespace_obstruction(binary,root,server)
                        malformed_missing_install_id(binary,root,server,True)
                        malformed_missing_install_id(binary,root,server,False)
            finally: server.shutdown(); watcher.join()
