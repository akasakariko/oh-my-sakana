//! Dedicated read-only Linux headless access to a single provider slot.
//! The plaintext shared container is physically read, but no unselected
//! value is retained, returned, logged or cached in the provider registry.
use anyhow::{ensure, Context, Result};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::fs::OpenOptions;
use std::io::{self, BufReader, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

const MAX_VAULT_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn get(slot: &str) -> Result<Option<String>> {
    let path = crate::project_config::global_config_dir()
        .context("blocked: selected credential vault unavailable")?
        .join(crate::constants::path::CREDENTIALS_FILE);
    get_at(&path, slot)
}

fn get_at(path: &Path, slot: &str) -> Result<Option<String>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => anyhow::bail!("blocked: cannot open selected owner-only credential vault"),
    };
    let meta = file.metadata()?;
    // SAFETY: geteuid has no pointers or mutable process state.
    let uid = unsafe { libc::geteuid() };
    ensure!(meta.is_file() && meta.uid() == uid && meta.mode() & 0o077 == 0 && meta.nlink() == 1 && meta.len() <= MAX_VAULT_BYTES,
        "blocked: selected credential vault must be an owner-only regular file within the read limit");
    let mut reader = BufReader::new(file.take(MAX_VAULT_BYTES + 1));
    let mut json = serde_json::Deserializer::from_reader(&mut reader);
    // Do not propagate parser diagnostics: malformed JSON may contain a
    // credential in an invalid field, and errors must not expose its bytes.
    let value = SelectedEnvelope(slot)
        .deserialize(&mut json)
        .map_err(|_| anyhow::anyhow!("blocked: selected credential vault is malformed"))?;
    json.end()
        .map_err(|_| anyhow::anyhow!("blocked: selected credential vault is malformed"))?;
    ensure!(
        reader.get_ref().limit() > 0,
        "blocked: selected credential vault exceeds its read limit"
    );
    Ok(value)
}

struct SelectedEnvelope<'a>(&'a str);
impl<'de> DeserializeSeed<'de> for SelectedEnvelope<'_> {
    type Value = Option<String>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}
impl<'de> Visitor<'de> for SelectedEnvelope<'_> {
    type Value = Option<String>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a credential envelope")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut version = None;
        let mut credentials = None;
        while let Some(name) = map.next_key::<String>()? {
            match name.as_str() {
                "version" if version.is_none() => version = Some(map.next_value::<u64>()?),
                "credentials" if credentials.is_none() => {
                    credentials = Some(map.next_value_seed(SelectedSlot(self.0))?);
                }
                "version" | "credentials" => {
                    return Err(de::Error::custom("duplicate envelope field"))
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        if version != Some(1) {
            return Err(de::Error::custom("unsupported vault version"));
        }
        credentials.ok_or_else(|| de::Error::missing_field("credentials"))
    }
}

struct SelectedSlot<'a>(&'a str);
impl<'de> DeserializeSeed<'de> for SelectedSlot<'_> {
    type Value = Option<String>;
    fn deserialize<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}
impl<'de> Visitor<'de> for SelectedSlot<'_> {
    type Value = Option<String>;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a credential map")
    }
    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let mut selected = None;
        while let Some(name) = map.next_key::<String>()? {
            if name == self.0 {
                if selected.is_some() {
                    return Err(de::Error::custom("duplicate selected slot"));
                }
                selected = Some(map.next_value::<String>()?);
            } else {
                // Validate the existing string-valued schema, without
                // creating a retained map of the other accounts' values.
                map.next_value::<DiscardString>()?;
            }
        }
        Ok(selected)
    }
}

struct DiscardString;
impl<'de> Deserialize<'de> for DiscardString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct StringOnly;
        impl Visitor<'_> for StringOnly {
            type Value = DiscardString;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a credential string")
            }
            fn visit_str<E: de::Error>(self, _: &str) -> std::result::Result<Self::Value, E> {
                Ok(DiscardString)
            }
        }
        deserializer.deserialize_str(StringOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    #[test]
    fn headless_selected_slot_does_not_return_other_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let write = |text| {
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        write(
            r#"{"version":1,"credentials":{"other":"inert other value","selected":"exact-selected-value","third":"unrelated"}}"#,
        );
        assert_eq!(
            get_at(&path, "selected").unwrap().as_deref(),
            Some("exact-selected-value")
        );
        assert_eq!(get_at(&path, "absent").unwrap(), None);
        write(r#"{"version":1,"credentials":{"selected":"one","selected":"two"}}"#);
        assert!(get_at(&path, "selected").is_err());
        write(r#"{"version":1,"credentials":{"selected":"one","wrong":42}}"#);
        assert!(get_at(&path, "selected").is_err());
        write(r#"{"version":1,"credentials":{"selected":"one"}}"#);
        let link = dir.path().join("alias");
        symlink(&path, &link).unwrap();
        assert!(get_at(&link, "selected").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(get_at(&path, "selected").is_err());
    }
}
