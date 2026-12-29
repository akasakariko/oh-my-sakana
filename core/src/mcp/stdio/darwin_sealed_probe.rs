//! Native, explicit CI feasibility only. This code cannot launch a product
//! peer and does not turn a failed installed-clangd or descriptor gate green.
#[path = "darwin_sealed_policy.rs"]
mod policy;
use crate::sandbox;
use std::fmt::Write as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn pinned(path: &Path) -> bool {
    path.canonicalize().is_ok_and(|p| p == path) && sandbox::trusted_compiler_resource(path)
}

fn literal(path: &Path) -> String {
    let path = path.to_str().unwrap();
    // No profile injection even on an unusual temporary directory.
    assert!(
        path.is_ascii()
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    );
    format!("\"{path}\"")
}

fn define(buffer: &mut String, name: &str, text: &str) {
    // Fixed-width escapes, including quotes and newlines in a fixed profile.
    write!(buffer, "#define {name} \"").unwrap();
    for b in text.bytes() {
        write!(buffer, "\\{b:03o}").unwrap();
    }
    buffer.push_str("\"\n");
}

fn path_define(buffer: &mut String, name: &str, path: &Path) {
    let _ = literal(path);
    define(buffer, name, path.to_str().unwrap());
}

// The product plan grants the selected installed resource include subtree.
// The probe additionally refuses a mutable leaf, hard link or escaping alias.
fn trusted_resource_tree(root: &Path) -> bool {
    if !pinned(root) {
        return false;
    }
    let mut dirs = vec![(root.to_path_buf(), 0)];
    let mut seen = 0;
    while let Some((dir, depth)) = dirs.pop() {
        if depth > 32 {
            return false;
        }
        let Ok(items) = std::fs::read_dir(dir) else {
            return false;
        };
        for item in items {
            seen += 1;
            if seen > 32_768 {
                return false;
            }
            let Ok(path) = item.map(|e| e.path()) else {
                return false;
            };
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.uid() != 0 {
                return false;
            }
            if meta.file_type().is_symlink() {
                if !path
                    .canonicalize()
                    .is_ok_and(|target| target.starts_with(root))
                {
                    return false;
                }
            } else if meta.mode() & 0o022 != 0 {
                return false;
            } else if meta.is_dir() {
                dirs.push((path, depth + 1));
            } else if !meta.is_file() || meta.nlink() != 1 {
                return false;
            }
        }
    }
    true
}

struct BuildTools {
    clangd: PathBuf,
    cc: PathBuf,
    sdk: PathBuf,
}

fn tools() -> BuildTools {
    let clt = Path::new("/Library/Developer/CommandLineTools");
    let xcode = Path::new("/Applications/Xcode.app/Contents/Developer");
    let candidates = [
        (clt.join("usr"), clt.join("SDKs")),
        (
            xcode.join("Toolchains/XcodeDefault.xctoolchain/usr"),
            xcode.join("Platforms/MacOSX.platform/Developer/SDKs"),
        ),
    ];
    for (usr, sdks) in candidates {
        if !pinned(&usr) || !pinned(&sdks) {
            continue;
        }
        let Some(cc) = usr.join("bin/clang").canonicalize().ok() else {
            continue;
        };
        let Some(sdk) = sdks.join("MacOSX.sdk").canonicalize().ok() else {
            continue;
        };
        if cc.parent() != Some(usr.join("bin").as_path())
            || !cc.is_file()
            || !pinned(&cc)
            || sdk.parent() != Some(sdks.as_path())
            || !sdk.is_dir()
            || !pinned(&sdk)
        {
            continue;
        }
        return BuildTools {
            clangd: usr.join("bin/clangd"),
            cc,
            sdk,
        };
    }
    panic!("fixed trusted Apple build tools unavailable");
}

fn compiler_manifest(root: &Path, tools: &BuildTools, header: &mut String) -> String {
    let clangd = &tools.clangd;
    assert!(
        clangd.is_file() && pinned(clangd),
        "fixed trusted clangd unavailable"
    );
    let usr = clangd.parent().unwrap().parent().unwrap();
    let dso = usr.join("lib/libclang.dylib");
    // A symlink to a different leaf does not earn another data/execution grant.
    assert!(
        dso.is_file() && pinned(&dso) && std::fs::metadata(&dso).unwrap().nlink() == 1,
        "canonical trusted libclang unavailable"
    );
    let plan = sandbox::diagnostic_command(root, clangd).expect("existing Apple plan unavailable");
    assert!(
        plan.sdk.as_ref() == Some(&tools.sdk),
        "validated Apple SDK unavailable"
    );
    let sdk_inc = tools.sdk.join("usr/include");
    let resources: Vec<_> = std::fs::read_dir(usr.join("lib/clang"))
        .unwrap()
        .take(16)
        .flatten()
        .map(|e| e.path().join("include"))
        .filter(|p| {
            trusted_resource_tree(p)
                && p.join("stddef.h").is_file()
                && plan
                    .profile
                    .lines()
                    .any(|line| line == format!("(allow file-read* (subpath {}))", literal(p)))
        })
        .collect();
    let [resource] = resources.as_slice() else {
        panic!("no unique already-admitted Clang include");
    };
    let sdk_settings = tools.sdk.join("SDKSettings.json");
    // Every surviving developer data grant must exactly equal one of the
    // selected manifest resources. Merely filtering the resource search
    // would still leave unvalidated sibling grants in plan.profile.
    let strict = policy::intersection(&plan.profile, &dso, resource, &sdk_inc, &sdk_settings)
        .expect("strict selected compiler manifest unavailable");
    for (key, path) in [
        ("OMS_SDK", &tools.sdk),
        ("OMS_SDK_INCLUDE", &sdk_inc),
        ("OMS_RESOURCE_INCLUDE", resource),
        ("OMS_DSO", &dso),
    ] {
        path_define(header, key, path);
    }
    strict
}

fn checked_fixture_image(private: &Path, data_dir: &Path, helper: &Path, tools: &BuildTools) {
    let result = Command::new(&tools.cc)
        .env_clear()
        .current_dir(private)
        .arg("-isysroot")
        .arg(&tools.sdk)
        .args([
            "--no-default-config",
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fno-modules",
            "-I",
        ])
        .arg(private)
        .arg(data_dir.join("fixture.c"))
        .arg("-o")
        .arg(helper)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(result.status.success(), "sealed fixture failed to build");
    // Direct Mach-O imports must only be libSystem. A compiler or other
    // constructor entering before sandbox_init invalidates this experiment.
    let otool = Path::new("/usr/bin/otool");
    assert!(pinned(otool));
    let imports = Command::new(otool)
        .env_clear()
        .current_dir(private)
        .arg("-L")
        .arg(helper)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = std::str::from_utf8(&imports.stdout).expect("unrecognized Mach-O imports");
    let deps: Vec<_> = text
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    assert!(
        imports.status.success() && deps == ["/usr/lib/libSystem.B.dylib"],
        "unexpected bootstrap direct dependency"
    );
    // Deliberately retain hardened-runtime library validation; no entitlement
    // or environment exception for dylib injection. This ephemeral, ad-hoc
    // signed CI artifact is NOT a trusted installed production helper.
    let codesign = Path::new("/usr/bin/codesign");
    assert!(pinned(codesign));
    for args in [
        vec!["--force", "--sign", "-", "--options", "runtime"],
        vec!["--verify", "--strict"],
    ] {
        let check = Command::new(codesign)
            .env_clear()
            .current_dir(private)
            .args(args)
            .arg(helper)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            check.status.success(),
            "sealed fixture image verification failed"
        );
    }
    std::fs::set_permissions(helper, std::fs::Permissions::from_mode(0o500)).unwrap();
    let meta = std::fs::symlink_metadata(helper).unwrap();
    assert!(
        helper.canonicalize().is_ok_and(|p| p == helper)
            && meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o777 == 0o500
    );
}

const STAGES: &[&str] = &[
    "sealing",
    "readiness",
    "live-fd-fence",
    "mapping-compiler",
    "c-error",
    "c-clear",
    "cpp-error",
    "cpp-clear",
    "live-challenge",
    "cleanup",
];
const REASONS: &[&str] = &[
    "legacy-policy-unavailable",
    "preload-fd-boundary",
    "denied-read-control",
    "admitted-read-control",
    "exec-denial-control",
    "pinned-dso-or-abi-unavailable",
    "postload-fd-boundary",
    "descriptor-fixture",
    "spawn",
    "sentinel-not-closed",
    "child-signaled",
    "unexpected-fixture-invocation",
    "missing-or-invalid-confirmation",
    "group-cleanup-failed",
    "cancelled",
];

fn case(compiler: bool) {
    assert!(pinned(Path::new("/usr/bin/true")) && Path::new("/usr/bin/true").is_file());
    let tools = tools();
    let tmp = tempfile::tempdir().unwrap();
    let private = tmp.path().canonicalize().unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = private.join("work");
    std::fs::create_dir(&root).unwrap();
    let slot = private.join("single-synthetic-slot.h");
    let denied = root.join("not-admitted");
    // CXUnsavedFile needs an existing leaf. This exact inert marker is the
    // only test-specific data grant; its containing directory is never listed.
    std::fs::write(&slot, b"S").unwrap();
    std::fs::set_permissions(&slot, std::fs::Permissions::from_mode(0o400)).unwrap();
    std::fs::write(&denied, b"synthetic canary").unwrap();
    assert_eq!(std::fs::metadata(&slot).unwrap().nlink(), 1);
    let mut header = format!("#define OMS_COMPILER {}\n", u8::from(compiler));
    let mut policy = if compiler {
        compiler_manifest(&root, &tools, &mut header)
    } else {
        "(version 1)\n(deny default)\n(allow process-info* (target self))\n".to_owned()
    };
    writeln!(
        policy,
        "(allow file-read-data file-read-metadata (literal {}))",
        literal(&slot)
    )
    .unwrap();
    policy.push_str("(deny process-exec process-fork)\n");
    let helper = private.join("oms-seal-fixture");
    define(&mut header, "OMS_PROFILE", &policy);
    for (key, path) in [
        ("OMS_SLOT", &slot),
        ("OMS_DENIED", &denied),
        ("OMS_SELF", &helper),
    ] {
        path_define(&mut header, key, path);
    }
    std::fs::write(private.join("manifest.h"), header).unwrap();
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/mcp/stdio/darwin_sealed_probe");
    checked_fixture_image(&private, &data, &helper, &tools);
    let python = Path::new("/usr/bin/python3");
    assert!(pinned(python));
    let result = Command::new(python)
        .env_clear()
        .current_dir("/")
        .arg("-I")
        .arg(data.join("drive.py"))
        .arg(&helper)
        .arg(if compiler { "compiler" } else { "seal-only" })
        .stdin(Stdio::null())
        .output()
        .unwrap();
    // Never relay free-form process output. Only finite, local test labels.
    let label = String::from_utf8_lossy(&result.stdout);
    let label = label.trim_end();
    let valid = matches!(label, "bootstrap-confirmed" | "compiler-confirmed")
        || label
            .split_once(':')
            .is_some_and(|(stage, reason)| STAGES.contains(&stage) && REASONS.contains(&reason));
    assert!(valid, "fixture controller gave no valid stage");
    assert!(result.status.success(), "sealed probe failed: {}", label);
    assert_eq!(
        label,
        if compiler {
            "compiler-confirmed"
        } else {
            "bootstrap-confirmed"
        }
    );
}

#[test]
#[ignore = "dedicated native self-sealing feasibility, not a replacement descriptor gate"]
fn bootstrap_closes_fds_and_denies_data_and_exec_before_ready() {
    case(false);
}

#[test]
#[ignore = "dedicated native feasibility, not a replacement installed-clangd CLI gate"]
fn sealed_installed_libclang_compiles_after_ready() {
    case(true);
}
