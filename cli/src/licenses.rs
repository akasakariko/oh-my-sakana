//! The license texts shipped inside this CLI build.
//!
//! `oms show-license` prints the first-party Apache license and the
//! embedded third-party notices to stdout. `oms show-third-party-licenses`
//! pages the optional generated notice bundle with `less`.

use std::io::{self, Write};

#[cfg(has_third_party_licenses)]
use std::fs;
#[cfg(has_third_party_licenses)]
use std::path::{Path, PathBuf};

#[cfg(has_third_party_licenses)]
use anyhow::{Context, Result};

const FIRST_PARTY_LICENSE: &str = include_str!("../LICENSE");
const CROSSTERM_LICENSE: &str = include_str!("../third_party/crossterm-0.28.1/LICENSE");

/// Print the complete license texts to stdout, so users can save them with
/// `oms show-license > licenses.txt`. The texts are compiled in, so this works
/// offline and always matches the installed version.
pub fn print() -> io::Result<()> {
    let notices = crate::build_constants::THIRD_PARTY_LICENSES;
    let mut output = io::stdout().lock();
    output.write_all(FIRST_PARTY_LICENSE.as_bytes())?;
    output.write_all(b"\n\nCrossterm 0.28.1\n\n")?;
    output.write_all(CROSSTERM_LICENSE.as_bytes())?;
    if !notices.is_empty() {
        output.write_all(b"\n\n")?;
        output.write_all(notices.as_bytes())?;
    }
    output.flush()
}

/// Write the embedded texts to a temporary file and page it with `less`.
///
/// A machine without `less` gets the same text on stdout, so the command
/// answers everywhere the binary runs.
#[cfg(has_third_party_licenses)]
pub fn show() -> Result<()> {
    let path = write(&std::env::temp_dir())?;
    match std::process::Command::new("less").arg(&path).status() {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            print!("{}", crate::build_constants::THIRD_PARTY_LICENSES);
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("run less on {}", path.display())),
    }
}

/// Write the texts into `dir` and return the file's path.
///
/// The version is part of the file name so `less` shows the texts this
/// binary carries rather than a copy left behind by an older install.
#[cfg(has_third_party_licenses)]
fn write(dir: &Path) -> Result<PathBuf> {
    let path = dir.join(format!(
        "sakana-third-party-licenses-{}.txt",
        crate::update::VERSION
    ));
    fs::write(&path, crate::build_constants::THIRD_PARTY_LICENSES)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The first-party text is the repository's Apache license, compiled in.
    #[test]
    fn embeds_the_first_party_license() {
        assert!(FIRST_PARTY_LICENSE.contains("Apache License"));
        assert!(FIRST_PARTY_LICENSE.contains("TERMS AND CONDITIONS"));
    }

    // The file holds the embedded text word for word, under a name only this
    // build answers to.
    #[cfg(has_third_party_licenses)]
    #[test]
    fn writes_the_embedded_texts_under_a_versioned_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            crate::build_constants::THIRD_PARTY_LICENSES
        );
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.contains(crate::update::VERSION), "{name}");
    }
}
