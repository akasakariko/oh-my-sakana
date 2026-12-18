pub(super) use oms_worktree::{Change, Report};
use std::path::Path;
pub(super) fn read(root: &Path) -> Result<Report, String> {
    let policy = sakanacode_core::policy::Policy::read_only([root.to_owned()]);
    oms_worktree::read(root, &|p| p.starts_with(root) && policy.check_read(p)).map_err(|e| {
        let message = e
            .to_string()
            .chars()
            .take(180)
            .map(|c| if c.is_control() { '�' } else { c })
            .collect::<String>();
        format!("Working tree diff unavailable: {message}")
    })
}
