//! Test-only intersection of the existing strict Darwin profile with the
//! exact resources used by the synthetic libclang experiment.
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

const PREFIX: &str = "(version 1)\n(deny default)\n";
const RUNTIME_SUBPATHS: &[&str] = &[
    "/usr/lib/system",
    "/System/Library/dyld",
    "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld",
    "/System/Library/Frameworks/CoreFoundation.framework",
    "/System/Library/Frameworks/Foundation.framework",
];
const RUNTIME_LITERALS: &[&str] = &[
    "/usr/lib/dyld",
    "/usr/lib/libSystem.B.dylib",
    "/usr/lib/libc++.1.dylib",
    "/usr/lib/libc++abi.dylib",
    "/usr/lib/libz.1.dylib",
    "/usr/lib/libobjc.A.dylib",
    "/usr/lib/libxml2.2.dylib",
];

fn add_metadata(allowed: &mut BTreeSet<String>, path: &Path) -> Option<()> {
    for ancestor in path.ancestors() {
        let ancestor = ancestor.to_str()?;
        allowed.insert(format!(
            "(allow file-read-metadata (literal \"{ancestor}\"))"
        ));
    }
    Some(())
}

fn exact_secret_deny(line: &str) -> bool {
    let Some(path) = line
        .strip_prefix("(deny file-read* file-map-executable (subpath \"")
        .and_then(|s| s.strip_suffix("\"))"))
    else {
        return false;
    };
    if !path.starts_with('/') {
        return false;
    }
    let mut escaped = false;
    for ch in path.chars() {
        if escaped {
            if !matches!(ch, '\\' | '"') {
                return false;
            }
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' || ch.is_control() {
            return false;
        }
    }
    !escaped
}

pub(super) fn intersection(
    product: &str,
    libclang: &Path,
    clang_include: &Path,
    sdk_include: &Path,
    sdk_settings: &Path,
) -> Option<String> {
    // These exact developer paths come only from validated installed resources
    // and are not accepted from an input workspace or a project config.
    for path in [libclang, clang_include, sdk_include, sdk_settings] {
        if !path.is_absolute()
            || !path
                .to_str()?
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        {
            return None;
        }
    }
    let required: BTreeSet<_> = [
        format!(
            "(allow file-read* file-map-executable (literal \"{}\"))",
            libclang.to_str()?
        ),
        format!(
            "(allow file-read* (subpath \"{}\"))",
            clang_include.to_str()?
        ),
        format!("(allow file-read* (subpath \"{}\"))", sdk_include.to_str()?),
        format!(
            "(allow file-read* (literal \"{}\"))",
            sdk_settings.to_str()?
        ),
    ]
    .into_iter()
    .collect();
    let mut allowed = required.clone();
    allowed.extend(
        [
            "(allow sysctl-read)",
            "(allow process-info* (target self))",
            "(allow signal (target self))",
        ]
        .map(str::to_owned),
    );
    for &path in RUNTIME_SUBPATHS {
        allowed.insert(format!(
            "(allow file-read* file-map-executable (subpath \"{path}\"))"
        ));
        add_metadata(&mut allowed, Path::new(path))?;
    }
    for &path in RUNTIME_LITERALS {
        allowed.insert(format!(
            "(allow file-read* file-map-executable (literal \"{path}\"))"
        ));
        add_metadata(&mut allowed, Path::new(path))?;
    }
    for path in [libclang, clang_include, sdk_include, sdk_settings] {
        add_metadata(&mut allowed, path)?;
    }

    let mut seen = BTreeSet::new();
    let mut strict = PREFIX.to_owned();
    for line in product.strip_prefix(PREFIX)?.lines() {
        if allowed.contains(line) {
            if !seen.insert(line.to_owned()) {
                return None;
            }
        } else if line.starts_with("(allow ") {
            // Drop every unselected grant, even a future producer rule or a
            // sibling resource tree that failed the immutable-tree scan.
            continue;
        } else if !exact_secret_deny(line) {
            return None;
        }
        // Preserve product order, including the original final secret floor.
        writeln!(strict, "{line}").ok()?;
    }
    required.is_subset(&seen).then_some(strict)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_selected_developer_resources_survive() {
        let fixture = concat!(
            "(version 1)\n(deny default)\n(allow process-info* (target self))\n",
            "(allow process-exec file-read* file-map-executable (literal \"/Developer/usr/bin/clangd\"))\n",
            "(allow file-read* file-map-executable (literal \"/Developer/usr/lib/libclang.dylib\"))\n",
            "(allow file-read* file-map-executable (literal \"/Developer/usr/lib/libLLVM.dylib\"))\n",
            "(allow file-read* (subpath \"/Developer/usr/lib/clang/18/include\"))\n",
            "(allow file-read* (subpath \"/Developer/usr/lib/clang/19/include\"))\n",
            "(allow file-read-metadata (literal \"/Developer/usr/lib/clang/18\"))\n",
            "(allow file-read-metadata (literal \"/Developer/usr/lib/clang/19\"))\n",
            "(allow file-read* (subpath \"/Developer/sdk/usr/include\"))\n",
            "(allow file-read* (literal \"/Developer/sdk/SDKSettings.json\"))\n",
            "(allow file-read* (subpath \"/Developer/sdk/extra\"))\n",
            "(allow file-read* file-map-executable (subpath \"/usr/lib/system\"))\n",
            "(allow file-read-data (literal \"/\"))\n",
            "(allow network*)\n",
            "(deny file-read* file-map-executable (subpath \"/private-secret\"))\n",
        );
        let narrow = |policy: &str| {
            intersection(
                policy,
                Path::new("/Developer/usr/lib/libclang.dylib"),
                Path::new("/Developer/usr/lib/clang/19/include"),
                Path::new("/Developer/sdk/usr/include"),
                Path::new("/Developer/sdk/SDKSettings.json"),
            )
        };
        assert_eq!(narrow(fixture).unwrap(), concat!(
            "(version 1)\n(deny default)\n(allow process-info* (target self))\n",
            "(allow file-read* file-map-executable (literal \"/Developer/usr/lib/libclang.dylib\"))\n",
            "(allow file-read* (subpath \"/Developer/usr/lib/clang/19/include\"))\n",
            "(allow file-read-metadata (literal \"/Developer/usr/lib/clang/19\"))\n",
            "(allow file-read* (subpath \"/Developer/sdk/usr/include\"))\n",
            "(allow file-read* (literal \"/Developer/sdk/SDKSettings.json\"))\n",
            "(allow file-read* file-map-executable (subpath \"/usr/lib/system\"))\n",
            "(deny file-read* file-map-executable (subpath \"/private-secret\"))\n",
        ));
        assert!(narrow(&fixture.replace(
            "(allow file-read* (subpath \"/Developer/usr/lib/clang/19/include\"))\n",
            ""
        ))
        .is_none());
        assert!(narrow(&format!("{fixture}(deny network*)\n")).is_none());
        assert!(narrow(&format!(
            "{fixture}(deny file-read* file-map-executable (subpath \"/tmp\")) (allow default)\n"
        ))
        .is_none());
    }
}
