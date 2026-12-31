//! Production automatic diagnostics only: generate an exact, independently
//! selected installed-resource policy, then apply it inside the trusted
//! fixed native bootstrap before loading the diagnostic compiler/backend.
use super::*;
use crate::sandbox::{DiagnosticAssets, DiagnosticProfile, PlanAudit, DARWIN_SEALED_BOOTSTRAP};
use anyhow::{ensure, Context as _, Result};
use std::os::unix::fs::MetadataExt as _;

#[path = "macos_apple.rs"]
mod apple;
#[path = "macos_macho.rs"]
mod macho;

pub struct SealedLaunch {
    pub(crate) image: PathBuf,
    pub(crate) arguments: Vec<String>,
}

pub(super) fn audit_sealed_image(path: &Path, embedded: bool) -> Result<()> {
    macho::audit(path, embedded)
}

fn installed_file(
    root: &Path,
    path: &Path,
    secrets: &[PathBuf],
    audit: &PlanAudit<'_>,
) -> Result<()> {
    audit.record(path)?;
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_file()
            && m.nlink() == 1
            && m.uid() == 0
            && m.mode() & 0o6022 == 0
            && path.canonicalize()? == path
            && super::super::trusted_compiler_resource(path)
            && diagnostic_read_allowed(root, path, secrets),
        "untrusted fixed sealed diagnostic resource"
    );
    Ok(())
}

fn grant_image(
    root: &Path,
    path: &Path,
    secrets: &[PathBuf],
    audit: &PlanAudit<'_>,
    profile: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    installed_file(root, path, secrets, audit)?;
    metadata.extend(path.ancestors().map(Path::to_owned));
    writeln!(
        profile,
        "(allow file-read* file-map-executable (literal {}))",
        diagnostic_path(path)?
    )?;
    Ok(())
}

fn grant_headers(
    root: &Path,
    path: &Path,
    secrets: &[PathBuf],
    audit: &PlanAudit<'_>,
    profile: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    ensure!(
        sdk_headers_trusted(path, audit) && diagnostic_read_allowed(root, path, secrets),
        "untrusted selected compiler headers"
    );
    metadata.extend(path.ancestors().map(Path::to_owned));
    writeln!(
        profile,
        "(allow file-read* (subpath {}))",
        diagnostic_path(path)?
    )?;
    Ok(())
}

fn selected_resource(
    root: &Path,
    program: &Path,
    requested: Option<&Path>,
    secrets: &[PathBuf],
    audit: &PlanAudit<'_>,
) -> Result<PathBuf> {
    let usr = program
        .parent()
        .and_then(Path::parent)
        .context("invalid Apple toolchain")?;
    let base = usr.join("lib/clang");
    audit.record(&base)?;
    let mut found = Vec::new();
    let mut entries = std::fs::read_dir(&base)?;
    for _ in 0..16 {
        let Some(entry) = entries.next() else {
            break;
        };
        let entry = entry?;
        let version = entry.file_name();
        if !version
            .to_str()
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit() || c == b'.'))
        {
            continue;
        }
        let dir = entry.path().join("include");
        if requested.is_some_and(|wanted| wanted != dir) {
            continue;
        }
        if dir.join("stddef.h").is_file()
            && sdk_headers_trusted(&dir, audit)
            && diagnostic_read_allowed(root, &dir, secrets)
        {
            found.push(dir);
        }
    }
    ensure!(
        entries.next().is_none(),
        "compiler resource inventory limit"
    );
    ensure!(
        found.len() == 1,
        "no unique trusted installed Clang headers"
    );
    Ok(found.remove(0))
}

fn lane(profile: DiagnosticProfile) -> Result<&'static str> {
    Ok(match profile {
        DiagnosticProfile::C => "c",
        DiagnosticProfile::Cpp => "cpp",
        DiagnosticProfile::Rust => "rust-analyzer",
        DiagnosticProfile::Ty => "ty",
        DiagnosticProfile::TypeScript => "typescript",
        DiagnosticProfile::Go => "go",
        DiagnosticProfile::Java => "java",
        DiagnosticProfile::Roslyn => "csharp",
        DiagnosticProfile::Kotlin => "kotlin",
        DiagnosticProfile::Swift => "swift",
        DiagnosticProfile::Mago => "mago",
        DiagnosticProfile::Prism => "prism",
        DiagnosticProfile::Shuck => "shuck",
        DiagnosticProfile::Capability => "probe",
        #[cfg(test)]
        DiagnosticProfile::InertFixture => anyhow::bail!("not a fixed sealed diagnostic lane"),
    })
}

fn string_path(path: &Path) -> Result<String> {
    let text = path.to_str().context("invalid sealed compiler path")?;
    ensure!(
        text.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)),
        "unsupported sealed compiler path"
    );
    Ok(text.to_owned())
}

fn clang_manifest(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    assets: DiagnosticAssets<'_>,
    audit: &PlanAudit<'_>,
    profile: &mut String,
    metadata: &mut BTreeSet<PathBuf>,
) -> Result<Vec<String>> {
    installed_file(root, program, secrets, audit)?;
    let sdk =
        installed_sdk(root, program, secrets, audit)?.context("fixed Apple SDK unavailable")?;
    let usr = program
        .parent()
        .and_then(Path::parent)
        .context("invalid Apple compiler")?;
    let dso = usr.join("lib/libclang.dylib");
    installed_file(root, &dso, secrets, audit)?;
    // Discovery can inventory metadata; actual pre-spawn materialization
    // must prove Apple signer on the held/revalidated root-owned object.
    if audit.materialize() {
        apple::verify_apple(&dso)?;
    }
    grant_image(root, &dso, secrets, audit, profile, metadata)?;
    let resource = selected_resource(root, program, assets.clang_resource_dir, secrets, audit)?;
    grant_headers(root, &resource, secrets, audit, profile, metadata)?;
    diagnostic_sdk_grants(root, &sdk, secrets, profile, metadata)?;
    let sdk_include = sdk.join("usr/include");
    let mut args = vec![
        string_path(&dso)?,
        string_path(&sdk)?,
        string_path(&resource)?,
        string_path(&sdk_include)?,
    ];
    if assets.profile == DiagnosticProfile::Cpp {
        // Only the two validated Apple layout candidates. No arbitrary
        // flags, installed directory search, project paths or CPP includes
        // from the shell environment.
        let inside = sdk_include.join("c++/v1");
        let outside = usr.join("include/c++/v1");
        let (selected, location) = if inside.join("vector").is_file() {
            (inside, "sdk-libcxx")
        } else {
            (outside, "toolchain-libcxx")
        };
        ensure!(
            selected.join("vector").is_file(),
            "Apple libc++ unavailable"
        );
        if !assets.cpp_includes.is_empty() {
            ensure!(
                assets.cpp_includes == [selected.clone()],
                "different C++ runtime selection"
            );
        }
        if !selected.starts_with(&sdk_include) {
            grant_headers(root, &selected, secrets, audit, profile, metadata)?;
        }
        // Neither the generic path alphabet nor the set of filesystem
        // grants expands for libc++: the sealed peer derives this same
        // selected path from a closed tag and the fixed installation.
        args.push(location.to_owned());
    }
    Ok(args)
}

fn ordinary_identity() -> Result<()> {
    // SAFETY: process-self POSIX IDs and set-ID-taint query only.
    ensure!(
        unsafe {
            libc::getuid() != 0
                && libc::getuid() == libc::geteuid()
                && libc::getgid() != 0
                && libc::getgid() == libc::getegid()
                && libc::issetugid() == 0
        },
        "privileged diagnostic host unavailable"
    );
    Ok(())
}

pub(super) fn command(
    root: &Path,
    program: &Path,
    secrets: &[PathBuf],
    assets: DiagnosticAssets<'_>,
    audit: &PlanAudit<'_>,
) -> Result<DiagnosticCommand> {
    ordinary_identity()?;
    let capability = assets.profile == DiagnosticProfile::Capability;
    let clang = matches!(
        assets.profile,
        DiagnosticProfile::C | DiagnosticProfile::Cpp
    );
    let embedded = !capability && !clang;
    let image = if embedded {
        let fixed = assets
            .profile
            .sealed_program()
            .context("no fixed same-image diagnostic executable")?;
        ensure!(program == fixed, "different sealed diagnostic executable");
        fixed
    } else {
        Path::new(DARWIN_SEALED_BOOTSTRAP)
    };
    installed_file(root, image, secrets, audit)?;
    ensure!(
        super::super::effective_executable(image),
        "unavailable trusted sealed bootstrap"
    );
    audit_sealed_image(image, embedded)?;
    let selected = lane(assets.profile)?;
    let mut profile =
        String::from("(version 1)\n(deny default)\n(allow process-info* (target self))\n");
    let mut metadata = BTreeSet::new();
    if !capability {
        profile.push_str("(allow sysctl-read)\n(allow signal (target self))\n");
        diagnostic_system_runtime(root, secrets, &mut profile, &mut metadata)?;
    }
    let extra = if clang {
        ensure!(assets.files.is_empty(), "unexpected Apple compiler files");
        clang_manifest(
            root,
            program,
            secrets,
            assets,
            audit,
            &mut profile,
            &mut metadata,
        )?
    } else if capability {
        ensure!(
            program == image && assets.files.is_empty(),
            "invalid sealed capability plan"
        );
        Vec::new()
    } else {
        // A normally signed same-image static peer is already mapped by the
        // system loader. It has no dynamically loadable custom compiler or
        // runtime payload. Grant only its independently installed inert data.
        for &file in assets.files {
            let path = Path::new(file);
            ensure!(
                !file.ends_with(".dylib")
                    && !file.ends_with(".so")
                    && !file.ends_with("/sourcekitdInProc"),
                "dynamic compiler resource forbidden for embedded peers"
            );
            installed_file(root, path, secrets, audit)?;
            ensure!(
                path.symlink_metadata()?.mode() & 0o111 == 0,
                "executable resource forbidden for embedded peers"
            );
        }
        diagnostic_adapter_grants(root, secrets, assets, audit, &mut profile, &mut metadata)?;
        Vec::new()
    };
    for dir in metadata {
        writeln!(
            profile,
            "(allow file-read-metadata (literal {}))",
            diagnostic_path(&dir)?
        )?;
    }
    for secret in secrets {
        writeln!(
            profile,
            "(deny file-read* file-map-executable (subpath {}))",
            diagnostic_path(secret)?
        )?;
    }
    // No process-exec grant, not even for the already mapped bootstrap.
    profile.push_str("(deny process-exec process-fork)\n");
    let mut arguments = vec![selected.to_owned(), profile.clone()];
    arguments.extend(extra);
    Ok(DiagnosticCommand {
        profile,
        program: program.to_owned(),
        cwd: PathBuf::from("/"),
        sdk: None,
        env: &[],
        sealed: Some(SealedLaunch {
            image: image.to_owned(),
            arguments,
        }),
    })
}
