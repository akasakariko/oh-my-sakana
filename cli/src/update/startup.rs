//! One best-effort, metadata-only lookup per interactive launch.
use super::*;
use tokio::sync::oneshot;

const TIMEOUT: Duration = Duration::from_secs(3);
const SKIPPED: &str = "skipped-release";

/// Consent describes the channel, exact release, and the installation that
/// asked. The inode stays open across asynchronous display (without a lock).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateOffer {
    pub(crate) version: Version,
    pub(crate) channel: Channel,
    #[cfg(unix)]
    binding: Binding,
}

#[cfg(unix)]
#[derive(Clone)]
struct Binding {
    file: std::sync::Arc<fs::File>,
    // Never expose the private generation in prompts or debug output.
    generation: Option<(std::ffi::OsString, bool)>,
    image: (u64, u64, u64, i64, i64),
}

#[cfg(unix)]
impl std::fmt::Debug for Binding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Installation")
    }
}

#[cfg(unix)]
impl PartialEq for Binding {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.file, &other.file) && self.generation == other.generation
    }
}
#[cfg(unix)]
impl Eq for Binding {}

#[cfg(unix)]
fn image(file: &fs::File) -> Result<(u64, u64, u64, i64, i64)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    ensure!(m.is_file(), "expected installed OMS executable");
    Ok((m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
}

#[cfg(unix)]
fn selection(
    managed: Option<&unix_runtime::Managed>,
) -> (Channel, Option<(std::ffi::OsString, bool)>) {
    (
        managed.map_or(Channel::Stable, |m| m.channel()),
        managed
            .and_then(|m| m.offer_generation())
            .map(|(g, bound)| (g.to_owned(), bound)),
    )
}

#[cfg(unix)]
impl Binding {
    fn observe(exe: &Path, installed: &Version) -> Result<(Channel, Self)> {
        use std::os::unix::fs::OpenOptionsExt;
        let exe = exe.canonicalize()?;
        ensure!(
            exe.file_name().is_some_and(|name| name == EXE_NAME),
            "not an installed OMS"
        );
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(&exe)?;
        let image = image(&file)?;
        let managed = unix_runtime::Managed::existing(&exe, installed)?;
        if let Some(m) = &managed {
            m.require_guard(&file)?;
        }
        let (channel, generation) = selection(managed.as_ref());
        Ok((
            channel,
            Self {
                file: file.into(),
                generation,
                image,
            },
        ))
    }
}

impl UpdateOffer {
    #[cfg(unix)]
    fn matches(&self, file: &fs::File, managed: Option<&unix_runtime::Managed>) -> Result<()> {
        let (channel, generation) = selection(managed);
        ensure!(
            image(file)? == self.binding.image
                && self.channel == channel
                && self.binding.generation == generation,
            "OMS installation or channel changed; reopen OMS to check again"
        );
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn validate(&self, target: &LocatedUpdate) -> Result<()> {
        self.matches(&target.file, target.managed.as_ref())
    }

    #[cfg(unix)]
    pub(super) fn revalidate(&self, target: &LocatedUpdate, installed: &Version) -> Result<()> {
        let (channel, binding) = Binding::observe(&target.exe, installed)?;
        ensure!(
            channel == self.channel
                && binding.image == self.binding.image
                && binding.generation == self.binding.generation,
            "OMS installation or channel changed; reopen OMS to check again"
        );
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn test_offer() -> Self {
        Self {
            version: Version::new(1, 2, 3),
            channel: Channel::Stable,
            #[cfg(unix)]
            binding: {
                let file = fs::File::open(std::env::current_exe().unwrap()).unwrap();
                Binding {
                    image: image(&file).unwrap(),
                    file: file.into(),
                    generation: None,
                }
            },
        }
    }
}

pub(crate) fn check_at_launch(enabled: bool) -> Option<oneshot::Receiver<UpdateOffer>> {
    let installed = Version::parse(RELEASE_VERSION?).ok()?;
    if !enabled || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return None;
    }
    let (mut tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let check = async {
            // Never follow release metadata redirects during an unsolicited check.
            let client = release_client()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()?;
            #[cfg(unix)]
            let (channel, binding) =
                Binding::observe(&std::env::current_exe().ok()?, &installed).ok()?;
            #[cfg(not(unix))]
            let channel = Channel::Stable;
            let available = releases::check(
                &client,
                LATEST,
                RELEASES,
                &installed,
                Some(channel.as_str()),
                None,
                TIMEOUT,
            )
            .await
            .ok()?
            .latest;
            if !available.cmp_precedence(&installed).is_gt() {
                return None;
            }
            let skipped = sakanacode_core::project_config::global_config_dir()
                .and_then(|dir| read_skip(&dir.join(skip_name(channel))));
            (skipped.as_ref() != Some(&available)).then_some(UpdateOffer {
                version: available,
                channel,
                #[cfg(unix)]
                binding,
            })
        };
        tokio::select! {
            _ = tx.closed() => {},
            result = check => { if let Some(version) = result { let _ = tx.send(version); } }
        }
    });
    Some(rx)
}

fn skip_name(channel: Channel) -> &'static str {
    match channel {
        Channel::Stable => SKIPPED, // preserve legacy stable preferences
        Channel::Nightly => "skipped-release-nightly",
    }
}

fn read_skip(path: &Path) -> Option<Version> {
    let info = fs::symlink_metadata(path).ok()?;
    if !info.is_file() || info.len() > 4096 {
        return None;
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut value = String::new();
    file.take(4097).read_to_string(&mut value).ok()?;
    if value.len() > 4096 { return None; }
    Version::parse(value.trim()).ok()
}

pub(crate) fn skip_version(offer: &UpdateOffer) -> Result<()> {
    let dir = sakanacode_core::project_config::global_config_dir().context("no OMS home")?;
    fs::create_dir_all(&dir)?;
    // Same reserved temporary name used for atomic CLI preference writes.
    let mut tmp = tempfile::Builder::new()
        .prefix(".oms-prefs-")
        .rand_bytes(16)
        .suffix(".tmp")
        .tempfile_in(&dir)?;
    writeln!(tmp, "{}", offer.version)?;
    tmp.persist(dir.join(skip_name(offer.channel)))?;
    Ok(())
}
