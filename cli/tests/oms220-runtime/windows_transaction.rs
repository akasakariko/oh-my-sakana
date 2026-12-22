//! Private Windows managed-install backend, not yet registered or called.
//! The future runtime supplies an independently verified, pinned, user-owned
//! local NTFS namespace and physical config scope. A path from config does
//! not give this module any executable authority. Legacy is not routed here.
//! Native publication preserves the synthetic relative-rejection/absolute-
//! success contract; this actual repo module must still be tested on Windows.
#![allow(dead_code)]

const CAPACITY: usize = 260;

fn ordinary_parent(handle_path: &str) -> Option<&str> {
    let p = handle_path.strip_prefix(r"\\?\")?;
    let b = p.as_bytes();
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || &b[1..3] != b":\\" {
        return None;
    }
    for component in p[3..].split('\\') {
        if component.is_empty()
            || component.ends_with([' ', '.'])
            || component
                .chars()
                .any(|c| !c.is_ascii_alphanumeric() && !matches!(c, ' ' | '-' | '_' | '.'))
        {
            return None;
        }
        let stem = component.split('.').next()?.trim_end().to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ["COM", "LPT"].into_iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
            })
        {
            return None;
        }
    }
    (p.encode_utf16().count() + "\\oms.exe".len() < CAPACITY).then_some(p)
}

#[repr(C)]
struct RenamePacket {
    replace_if_exists: u32,
    null_root: usize,
    name_length_bytes: u32,
    name: [u16; CAPACITY],
}

impl RenamePacket {
    fn absolute_child(parent: &str) -> Self {
        let mut packet = Self {
            replace_if_exists: 1,
            null_root: 0,
            name_length_bytes: 0,
            name: [0; CAPACITY],
        };
        let path = format!("{parent}\\oms.exe");
        for (i, unit) in path.encode_utf16().enumerate() {
            packet.name[i] = unit;
            packet.name_length_bytes += 2;
        }
        packet
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub mod amd64 {
    use super::*;
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};

    const SHARE_READ_WRITE: u32 = 3;
    const SHARE_ALL: u32 = 7;
    const ATTR_REPARSE_POINT: u32 = 0x400;
    const OPEN_REPARSE: u32 = 0x0020_0000;
    const DIRECTORY_OPEN: u32 = 0x0200_0000;
    const ATTR_ONLY: u32 = 0x80;
    const READ_WRITE: u32 = 0xC000_0000;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            handle: *mut c_void,
            path: *mut u16,
            units: u32,
            flags: u32,
        ) -> u32;
        fn GetFileInformationByHandleEx(
            handle: *mut c_void,
            class: i32,
            output: *mut c_void,
            bytes: u32,
        ) -> i32;
        fn SetFileInformationByHandle(
            handle: *mut c_void,
            class: i32,
            input: *const c_void,
            bytes: u32,
        ) -> i32;
    }

    #[derive(Debug)]
    pub enum Refusal {
        Preflight(&'static str, io::Error),
        Changed(&'static str),
        Native(io::Error),
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ObjectId {
        volume: u64,
        file_id: [u8; 16],
    }

    pub fn object_id(file: &File) -> io::Result<ObjectId> {
        let mut id = ObjectId {
            volume: 0,
            file_id: [0; 16],
        };
        // SAFETY: borrowed handle and writable fixed FILE_ID_INFO.
        let rc = unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                18,
                std::ptr::from_mut(&mut id).cast::<c_void>(),
                24,
            )
        };
        if rc != 0 {
            Ok(id)
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn verified_kind(file: &File, directory: bool) -> io::Result<()> {
        let meta = file.metadata()?;
        if meta.file_attributes() & ATTR_REPARSE_POINT != 0
            || (directory && !meta.is_dir())
            || (!directory && !meta.is_file())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "object kind or reparse point",
            ));
        }
        Ok(())
    }

    fn canonical_path(parent: &File) -> io::Result<String> {
        let mut buf = [0u16; CAPACITY + 8];
        // SAFETY: borrowed root and writable bounded UTF-16 buffer.
        let n = unsafe {
            GetFinalPathNameByHandleW(
                parent.as_raw_handle(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                0,
            )
        } as usize; // normalized, DOS volume
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n >= buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "path exceeds supported bound",
            ));
        }
        let p = String::from_utf16(&buf[..n]).map_err(io::Error::other)?;
        ordinary_parent(&p).map(str::to_owned).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "not a supported canonical DOS install path",
            )
        })
    }

    fn gate(parent: &Path, basename: &str) -> io::Result<File> {
        let file = OpenOptions::new()
            .access_mode(READ_WRITE)
            .share_mode(0)
            .custom_flags(OPEN_REPARSE)
            .open(parent.join(basename))?;
        verified_kind(&file, false)?;
        Ok(file)
    }

    /// External broker already proved both original config ownership and
    /// this install's fixed directory ancestry. No path here can come from
    /// config. Keep this guard for the full lifetime of channel-dependent
    /// managed app work, rather than only until this snapshot lookup returns.
    pub struct SharedLive<'a> {
        parent: &'a File,
        parent_id: ObjectId,
        canonical_parent: String,
        _reader: File,
    }

    /// Physical installation-side anchor only. Configuration presence is
    /// independent; a missing inactive receipt cannot hide a physical match.
    pub struct ReservedAnchor {
        pub anchored_generation: String,
        pub retained_anchor: File,
    }

    #[derive(Debug, PartialEq, Eq)]
    pub struct ManagedSnapshot {
        pub installed: ObjectId,
        pub generation: String,
        pub exact_stamp: String,
        pub channel: Channel,
    }

    impl<'a> SharedLive<'a> {
        pub fn for_pinned_root(parent: &'a File) -> Result<Self, Refusal> {
            verified_kind(parent, true)
                .map_err(|e| Refusal::Preflight("pinned reader root kind", e))?;
            let parent_id =
                object_id(parent).map_err(|e| Refusal::Preflight("pinned reader root id", e))?;
            let canonical_parent =
                canonical_path(parent).map_err(|e| Refusal::Preflight("reader root path", e))?;
            // Shared reader matches writer's stable share-none sidecar name.
            // Existing file only: checks/legacy must not create managed state.
            let reader = OpenOptions::new()
                .access_mode(0x8000_0000)
                .share_mode(1)
                .custom_flags(OPEN_REPARSE)
                .open(Path::new(&canonical_parent).join("oms.exe.live"))
                .map_err(|e| Refusal::Preflight("existing shared live gate", e))?;
            verified_kind(&reader, false)
                .map_err(|e| Refusal::Preflight("shared live gate kind", e))?;
            let gate = Self {
                parent,
                parent_id,
                canonical_parent,
                _reader: reader,
            };
            gate.reopen_checked_root()?;
            Ok(gate)
        }

        fn reopen_checked_root(&self) -> Result<File, Refusal> {
            let current = canonical_path(self.parent)
                .map_err(|e| Refusal::Preflight("reader root path refresh", e))?;
            if current != self.canonical_parent {
                return Err(Refusal::Changed("reader root moved"));
            }
            let reopened = OpenOptions::new()
                .access_mode(ATTR_ONLY)
                .share_mode(SHARE_READ_WRITE)
                .custom_flags(DIRECTORY_OPEN | OPEN_REPARSE)
                .open(&current)
                .map_err(|e| Refusal::Preflight("reopen effective reader parent", e))?;
            verified_kind(&reopened, true)
                .map_err(|e| Refusal::Preflight("reopen reader parent kind", e))?;
            if object_id(&reopened)
                .map_err(|e| Refusal::Preflight("reader parent id refresh", e))?
                != self.parent_id
            {
                return Err(Refusal::Changed(
                    "absolute reader parent is not the pinned root",
                ));
            }
            Ok(reopened)
        }

        /// Installed metadata is selected by the exact current on-disk
        /// executable and matching anchor. This proves no loaded-image ID and
        /// does not let a record choose the executable/installation location.
        /// Runtime still checks its compiled exact stamp and channel policy.
        pub fn read_active(
            &self,
            installed_stamp: &str,
            validated_channel: Channel,
            resolve_anchors: impl FnOnce(&Self) -> io::Result<[Option<ReservedAnchor>; 2]>,
            open_selected_receipt: impl FnOnce(&Self, SlotIndex) -> io::Result<Option<File>>,
        ) -> Result<ManagedSnapshot, Refusal> {
            use std::io::{Read, Seek, SeekFrom};

            let reopened = self.reopen_checked_root()?;
            let installed = OpenOptions::new()
                .access_mode(ATTR_ONLY)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_REPARSE)
                .open(Path::new(&self.canonical_parent).join("oms.exe"))
                .map_err(|e| Refusal::Preflight("read active fixed target", e))?;
            verified_kind(&installed, false)
                .map_err(|e| Refusal::Preflight("read active target kind", e))?;
            let installed = object_id(&installed)
                .map_err(|e| Refusal::Preflight("read active target id", e))?;
            let (selected, receipt) = resolve_bound_slot(
                self,
                &installed,
                |guard| {
                    let [a, b] = resolve_anchors(guard)?;
                    let identify = |slot: ReservedAnchor| {
                        verified_kind(&slot.retained_anchor, false)?;
                        if !valid_generation(&slot.anchored_generation) {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid OMS anchor generation",
                            ));
                        }
                        Ok(IdentifiedAnchor {
                            identity: object_id(&slot.retained_anchor)?,
                            pin: slot,
                        })
                    };
                    Ok([a.map(identify).transpose()?, b.map(identify).transpose()?])
                },
                open_selected_receipt,
            )
            .map_err(|problem| match problem {
                SlotLookupError::AnchorIo(e) => {
                    Refusal::Preflight("resolve reserved physical anchors", e)
                }
                SlotLookupError::ReceiptIo(e) => {
                    Refusal::Preflight("open selected config receipt", e)
                }
                SlotLookupError::NoMatch => {
                    Refusal::Changed("no current managed OMS channel anchor")
                }
                SlotLookupError::Ambiguous => {
                    Refusal::Changed("more than one OMS channel anchor matched")
                }
                SlotLookupError::MissingReceipt => {
                    Refusal::Changed("missing matched OMS channel receipt")
                }
            })?;
            verified_kind(&receipt, false)
                .map_err(|e| Refusal::Preflight("read selected receipt kind", e))?;
            let mut file = &receipt;
            file.seek(SeekFrom::Start(0))
                .map_err(|e| Refusal::Preflight("read selected receipt offset", e))?;
            let mut record = Vec::with_capacity(RECEIPT_LIMIT + 1);
            file.take((RECEIPT_LIMIT + 1) as u64)
                .read_to_end(&mut record)
                .map_err(|e| Refusal::Preflight("read bounded selected receipt", e))?;
            let parsed = read_receipt(
                &record,
                &selected.anchored_generation,
                installed_stamp,
                validated_channel,
            )
            .map_err(|_| {
                Refusal::Changed("anchored OMS receipt does not match validated release")
            })?;
            let snapshot = ManagedSnapshot {
                installed,
                generation: parsed.generation.to_owned(),
                exact_stamp: parsed.release_stamp.to_owned(),
                channel: parsed.channel,
            };
            drop(reopened);
            Ok(snapshot)
        }
    }

    pub struct Exclusive<'a> {
        parent: &'a File,
        parent_id: ObjectId,
        canonical_parent: String,
        _writer: File,
        _live: File,
    }

    impl<'a> Exclusive<'a> {
        /// Caller vouches that root was selected by ownership/local NTFS/
        /// parent chain checks, with no path rebinding or noncooperating writers.
        /// Do not call on arbitrary config paths. This fixture-side acquisition
        /// opens existing sidecars only; real worker would receive its writer.
        pub fn for_pinned_root(parent: &'a File) -> Result<Self, Refusal> {
            verified_kind(parent, true).map_err(|e| Refusal::Preflight("pinned root kind", e))?;
            let parent_id =
                object_id(parent).map_err(|e| Refusal::Preflight("pinned root id", e))?;
            let canonical_parent =
                canonical_path(parent).map_err(|e| Refusal::Preflight("handle-derived root", e))?;
            let dir = Path::new(&canonical_parent);
            let writer = gate(dir, "oms.exe.lock")
                .map_err(|e| Refusal::Preflight("existing writer gate", e))?;
            let live = gate(dir, "oms.exe.live")
                .map_err(|e| Refusal::Preflight("existing exclusive live gate", e))?;
            Ok(Self {
                parent,
                parent_id,
                canonical_parent,
                _writer: writer,
                _live: live,
            })
        }

        /// Re-observes root, staged handle, and fixed live leaf; invokes the
        /// documented normal FileRenameInfo class 3 once, with null root.
        /// Receipt authority and config/binary result verification stay above
        /// this leaf. All permitted namespace mutators must share the gates.
        pub fn replace_once(
            &self,
            stage: &File,
            expected_old: ObjectId,
            expected_stage: ObjectId,
        ) -> Result<(), Refusal> {
            let id = object_id(self.parent)
                .map_err(|e| Refusal::Preflight("root identity refresh", e))?;
            let current_path = canonical_path(self.parent)
                .map_err(|e| Refusal::Preflight("root path refresh", e))?;
            if id != self.parent_id || current_path != self.canonical_parent {
                return Err(Refusal::Changed("pinned root changed"));
            }
            let reopened = OpenOptions::new()
                .access_mode(ATTR_ONLY)
                .share_mode(SHARE_READ_WRITE)
                .custom_flags(DIRECTORY_OPEN | OPEN_REPARSE)
                .open(&current_path)
                .map_err(|e| Refusal::Preflight("reopen effective absolute parent", e))?;
            verified_kind(&reopened, true)
                .map_err(|e| Refusal::Preflight("reopened root kind", e))?;
            if object_id(&reopened).map_err(|e| Refusal::Preflight("reopened root id", e))? != id {
                return Err(Refusal::Changed(
                    "absolute parent no longer names pinned root",
                ));
            }
            verified_kind(stage, false)
                .map_err(|e| Refusal::Preflight("verified stage kind", e))?;
            if expected_old == expected_stage
                || expected_stage.volume != id.volume
                || expected_old.volume != id.volume
                || object_id(stage).map_err(|e| Refusal::Preflight("stage handle id", e))?
                    != expected_stage
            {
                return Err(Refusal::Changed(
                    "stage identity or same-volume expectation changed",
                ));
            }
            let leaf = PathBuf::from(&current_path).join("oms.exe");
            let old = OpenOptions::new()
                .access_mode(ATTR_ONLY)
                .share_mode(SHARE_ALL)
                .custom_flags(OPEN_REPARSE)
                .open(&leaf)
                .map_err(|e| Refusal::Preflight("current absolute target open", e))?;
            verified_kind(&old, false)
                .map_err(|e| Refusal::Preflight("current absolute target kind", e))?;
            if object_id(&old).map_err(|e| Refusal::Preflight("current absolute target id", e))?
                != expected_old
            {
                return Err(Refusal::Changed(
                    "current target differs from active receipt",
                ));
            }
            // Existing receipt anchors must keep the old/prepare objects live.
            // Do not hold a target open that may block class-3 replacement.
            drop(old);
            let packet = RenamePacket::absolute_child(&current_path);
            // SAFETY: staged handle and fixed, live C-compatible x64 packet.
            // An explicit absolute DOS filename is used; RootDirectory is NULL.
            let rc = unsafe {
                SetFileInformationByHandle(
                    stage.as_raw_handle(),
                    3,
                    std::ptr::from_ref(&packet).cast::<c_void>(),
                    std::mem::size_of::<RenamePacket>() as u32,
                )
            };
            let result = if rc != 0 {
                Ok(())
            } else {
                Err(Refusal::Native(io::Error::last_os_error()))
            };
            drop(reopened); // held through actual rename, not just query
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fixed_drive_normalization_rejects_non_direct_and_aliased_forms() {
        assert_eq!(
            ordinary_parent(r"\\?\C:\Users\runner admin\OMS"),
            Some(r"C:\Users\runner admin\OMS")
        );
        for p in [
            r"C:\Users\me",
            r"\\?\UNC\server\share",
            r"\\?\Volume{x}\OMS",
            r"\\?\C:\foo\..\OMS",
            r"\\?\C:\foo.\OMS",
            r"\\?\C:\foo\NUL.txt",
            r"\\?\C:\foo:stream",
            r"\\?\C:\foo\\OMS",
            r"\\?\C:\foo/OMS",
            r"\\?\C:\",
            r"\\?\C:\foo\ ",
        ] {
            assert_eq!(ordinary_parent(p), None, "{p}");
        }
    }
    #[test]
    fn exact_fixed_leaf_packet_includes_nul_count_excludes_it() {
        let p = RenamePacket::absolute_child(r"C:\fixture\owned");
        let s: Vec<u16> = r"C:\fixture\owned\oms.exe".encode_utf16().collect();
        assert_eq!(p.name_length_bytes as usize, s.len() * 2);
        assert_eq!(p.null_root, 0);
        assert_eq!(&p.name[..s.len()], s);
        assert_eq!(p.name[s.len()], 0);
        assert_eq!(std::mem::offset_of!(RenamePacket, name), 20);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotIndex {
    A,
    B,
}

struct IdentifiedAnchor<I, P> {
    identity: I,
    pin: P,
}

#[derive(Debug, PartialEq, Eq)]
enum SlotLookupError<E> {
    AnchorIo(E),
    ReceiptIo(E),
    NoMatch,
    Ambiguous,
    MissingReceipt,
}

/// Physical slots are resolved under the caller's held guard, then the
/// matching config slot alone is opened. A missing record can't erase
/// physical presence or conceal ambiguous hardlink identities.
fn resolve_bound_slot<G, I: Eq, P, R, E>(
    guard: &G,
    installed: &I,
    resolve_anchors: impl FnOnce(&G) -> Result<[Option<IdentifiedAnchor<I, P>>; 2], E>,
    open_selected_receipt: impl FnOnce(&G, SlotIndex) -> Result<Option<R>, E>,
) -> Result<(P, R), SlotLookupError<E>> {
    let slots = resolve_anchors(guard).map_err(SlotLookupError::AnchorIo)?;
    let mut matched = None;
    for (index, anchor) in [SlotIndex::A, SlotIndex::B].into_iter().zip(slots) {
        if let Some(anchor) = anchor {
            if &anchor.identity == installed && matched.replace((index, anchor.pin)).is_some() {
                return Err(SlotLookupError::Ambiguous);
            }
        }
    }
    let (index, anchor_pin) = matched.ok_or(SlotLookupError::NoMatch)?;
    let receipt = open_selected_receipt(guard, index)
        .map_err(SlotLookupError::ReceiptIo)?
        .ok_or(SlotLookupError::MissingReceipt)?;
    Ok((anchor_pin, receipt))
}

// The Unix runtime uses the same logical generation/stamp/channel record and
// two per-install slots beneath this user-config namespace. This backend does
// not choose an install path from a record and does not create directories.
pub const CONFIG_NAMESPACE: &str = ".oms-release-channels-v1";
pub const RECEIPT_LIMIT: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Stable,
    Nightly,
}

impl Channel {
    fn token(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReceiptError {
    Format,
    WrongGeneration,
    WrongReleaseStamp,
    WrongChannel,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Receipt<'a> {
    generation: &'a str,
    release_stamp: &'a str,
    pub channel: Channel,
}

fn valid_generation(generation: &str) -> bool {
    generation.len() == 32
        && generation
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn release_field(stamp: &str) -> bool {
    !stamp.is_empty()
        && stamp
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Compare the receipt for the physically matched active slot; never use an
/// unmatched or unrecognized managed state as implicit Stable. The caller has
/// already matched current executable to an anchored generation by file ID
/// and proved both directory and record ownership. validated_channel comes
/// from the shared existing release policy, not a duplicated metadata parser.
/// Stamp is the exact canonical built release stamp (without external "v").
pub fn read_receipt<'a>(
    bytes: &'a [u8],
    anchored_generation: &str,
    installed_stamp: &str,
    validated_channel: Channel,
) -> Result<Receipt<'a>, ReceiptError> {
    if bytes.len() > RECEIPT_LIMIT || !valid_generation(anchored_generation) {
        return Err(ReceiptError::Format);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ReceiptError::Format)?;
    let mut fields = text
        .strip_suffix('\n')
        .ok_or(ReceiptError::Format)?
        .split('\n');
    let generation = fields
        .next()
        .filter(|s| valid_generation(s))
        .ok_or(ReceiptError::Format)?;
    let release_stamp = fields
        .next()
        .filter(|s| release_field(s))
        .ok_or(ReceiptError::Format)?;
    let channel = match fields.next() {
        Some("stable") => Channel::Stable,
        Some("nightly") => Channel::Nightly,
        _ => return Err(ReceiptError::Format),
    };
    if fields.next().is_some() {
        return Err(ReceiptError::Format);
    }
    if generation != anchored_generation {
        return Err(ReceiptError::WrongGeneration);
    }
    if release_stamp != installed_stamp {
        return Err(ReceiptError::WrongReleaseStamp);
    }
    if channel != validated_channel {
        return Err(ReceiptError::WrongChannel);
    }
    Ok(Receipt {
        generation,
        release_stamp,
        channel,
    })
}

/// Prepare the shared logical receipt bytes only. The future verified owner
/// writes them to an inactive slot, fsyncs, proves read-back/identity, and
/// retains the stage anchor before visiting the native publication leaf.
/// Do not write into the active slot, and do not invent a first-enrollment
/// state in this backend.
pub fn encode_prepared_receipt(
    anchored_generation: &str,
    exact_validated_stamp: &str,
    desired: Channel,
    validated_channel: Channel,
) -> Result<Vec<u8>, ReceiptError> {
    if anchored_generation.len() + exact_validated_stamp.len() + desired.token().len() + 3
        > RECEIPT_LIMIT
    {
        return Err(ReceiptError::Format);
    }
    let record = format!(
        "{anchored_generation}\n{exact_validated_stamp}\n{}\n",
        desired.token()
    )
    .into_bytes();
    read_receipt(
        &record,
        anchored_generation,
        exact_validated_stamp,
        validated_channel,
    )?;
    Ok(record)
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    const A: &str = "0123456789abcdef0123456789abcdef";
    const B: &str = "1123456789abcdef0123456789abcdef";
    const NIGHTLY: &str = "0.2.30-nightly.20261222.1";

    #[test]
    fn shared_record_roundtrips_exact_stamp_and_channel() {
        let bytes =
            encode_prepared_receipt(A, NIGHTLY, Channel::Nightly, Channel::Nightly).unwrap();
        assert_eq!(bytes, format!("{A}\n{NIGHTLY}\nnightly\n").into_bytes());
        let receipt = read_receipt(&bytes, A, NIGHTLY, Channel::Nightly).unwrap();
        assert_eq!(receipt.channel, Channel::Nightly);
    }

    #[test]
    fn matched_record_does_not_allow_mismatched_anchor_stamp_or_channel() {
        let bytes =
            encode_prepared_receipt(A, NIGHTLY, Channel::Nightly, Channel::Nightly).unwrap();
        assert_eq!(
            read_receipt(&bytes, B, NIGHTLY, Channel::Nightly),
            Err(ReceiptError::WrongGeneration)
        );
        assert_eq!(
            read_receipt(&bytes, A, "0.2.30", Channel::Nightly),
            Err(ReceiptError::WrongReleaseStamp)
        );
        assert_eq!(
            read_receipt(&bytes, A, NIGHTLY, Channel::Stable),
            Err(ReceiptError::WrongChannel)
        );
        assert_eq!(
            encode_prepared_receipt(A, NIGHTLY, Channel::Stable, Channel::Nightly),
            Err(ReceiptError::WrongChannel)
        );
    }

    #[test]
    fn receipt_has_no_executable_path_and_is_bounded() {
        for invalid in [r"..\oms.exe", "foo\nmsiexec", "C:/bin"] {
            assert_eq!(
                encode_prepared_receipt(A, invalid, Channel::Stable, Channel::Stable),
                Err(ReceiptError::Format)
            );
        }
        let record = format!("{A}\n1.2.3\nstable\nextra\n");
        assert_eq!(
            read_receipt(record.as_bytes(), A, "1.2.3", Channel::Stable),
            Err(ReceiptError::Format)
        );
        let record = vec![b'x'; RECEIPT_LIMIT + 1];
        assert_eq!(
            read_receipt(&record, A, "1.2.3", Channel::Stable),
            Err(ReceiptError::Format)
        );
    }
}

#[cfg(all(test, unix))]
mod projected_reader_tests {
    use super::*;
    use std::{
        cell::RefCell,
        fs::{self, File, OpenOptions},
        io::{self, Read},
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
        sync::atomic::{AtomicU32, Ordering},
    };

    struct Fixture {
        root: PathBuf,
    }

    fn identity(f: &File) -> io::Result<(u64, u64)> {
        let m = f.metadata()?;
        Ok((m.dev(), m.ino()))
    }

    impl Fixture {
        fn new(ambiguous: bool, selected_receipt_present: bool) -> Self {
            static SEQ: AtomicU32 = AtomicU32::new(0);
            let root = std::env::temp_dir().join(format!(
                "oms-reader-slots-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::write(root.join("current"), b"current synthetic").unwrap();
            fs::write(root.join("inactive"), b"inactive synthetic").unwrap();
            fs::hard_link(root.join("current"), root.join("anchor-a")).unwrap();
            let other = if ambiguous { "current" } else { "inactive" };
            fs::hard_link(root.join(other), root.join("anchor-b")).unwrap();
            File::create(root.join("live")).unwrap();
            if selected_receipt_present {
                let bytes = encode_prepared_receipt(
                    "0123456789abcdef0123456789abcdef",
                    "0.2.30",
                    Channel::Stable,
                    Channel::Stable,
                )
                .unwrap();
                fs::write(root.join("receipt-a"), bytes).unwrap();
            }
            // No receipt-b exists in any fixture; anchor-b always does.
            Self { root }
        }

        fn assert_excluded(&self, _guard: &File) {
            let contender = OpenOptions::new()
                .read(true)
                .write(true)
                .open(self.root.join("live"))
                .unwrap();
            assert!(matches!(
                contender.try_lock(),
                Err(fs::TryLockError::WouldBlock)
            ));
        }

        fn read(
            &self,
            events: &RefCell<Vec<&'static str>>,
        ) -> Result<(File, File), SlotLookupError<io::Error>> {
            assert!(events.borrow().is_empty()); // no speculatively opened slots
            let shared = File::open(self.root.join("live")).unwrap();
            shared.try_lock_shared().unwrap();
            events.borrow_mut().push("shared");
            let installed = identity(&File::open(self.root.join("current")).unwrap()).unwrap();
            resolve_bound_slot(
                &shared,
                &installed,
                |guard| {
                    self.assert_excluded(guard);
                    events.borrow_mut().push("anchors A and B");
                    let open = |name| -> io::Result<_> {
                        let pin = File::open(self.root.join(Path::new(name)))?;
                        Ok(Some(IdentifiedAnchor {
                            identity: identity(&pin)?,
                            pin,
                        }))
                    };
                    Ok([open("anchor-a")?, open("anchor-b")?])
                },
                |guard, index| {
                    self.assert_excluded(guard);
                    let name = match index {
                        SlotIndex::A => "receipt-a",
                        SlotIndex::B => "receipt-b",
                    };
                    events.borrow_mut().push(name);
                    match File::open(self.root.join(name)) {
                        Ok(f) => Ok(Some(f)),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                        Err(e) => Err(e),
                    }
                },
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn selected_receipt_opens_only_after_both_physical_anchors_under_gate() {
        let fixture = Fixture::new(false, true);
        let events = RefCell::new(Vec::new());
        let (_, mut receipt) = fixture.read(&events).unwrap();
        let mut bytes = Vec::new();
        receipt.read_to_end(&mut bytes).unwrap();
        assert_eq!(
            read_receipt(
                &bytes,
                "0123456789abcdef0123456789abcdef",
                "0.2.30",
                Channel::Stable
            )
            .unwrap()
            .channel,
            Channel::Stable
        );
        assert_eq!(*events.borrow(), ["shared", "anchors A and B", "receipt-a"]);
    }

    #[test]
    fn missing_selected_receipt_does_not_erase_matched_anchor() {
        let fixture = Fixture::new(false, false);
        let events = RefCell::new(Vec::new());
        assert!(matches!(
            fixture.read(&events),
            Err(SlotLookupError::MissingReceipt)
        ));
        assert_eq!(*events.borrow(), ["shared", "anchors A and B", "receipt-a"]);
    }

    #[test]
    fn ambiguous_matching_anchors_refuse_before_any_config_lookup_even_if_record_is_missing() {
        let fixture = Fixture::new(true, true);
        let events = RefCell::new(Vec::new());
        assert!(matches!(
            fixture.read(&events),
            Err(SlotLookupError::Ambiguous)
        ));
        assert_eq!(*events.borrow(), ["shared", "anchors A and B"]);
    }
}
