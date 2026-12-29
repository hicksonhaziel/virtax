//! Local opt-in for a disposable machine. The administrator creates the
//! setting while it is stopped, before its next boot and disk attachment.
use std::io;
use std::path::{Path, PathBuf};
use virtax_machine::MachineId;

#[derive(Debug, PartialEq, Eq)]
pub enum Profile {
    Manual,
    Source,
    Fork(PathBuf),
    Commands(PathBuf),
}

pub fn profile(machine: &MachineId) -> io::Result<Option<(Profile, usize)>> {
    let Some(root) = std::env::var_os("VIRTAX_REWIND_DIR") else {
        return Ok(None);
    };
    let root = Path::new(&root);
    let Some(path) = setting(root, machine.as_str()) else {
        return Ok(None);
    };
    match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(text) => parse(&path, &text).map(Some),
    }
}

/// A fork starts before the SDK returns its ID. Only a point explicitly
/// selected by the local administrator may pass on a setting. The hard
/// link publishes it atomically before the worker opens any volumes.
pub fn inherit(machine: &str, point: &str) -> io::Result<()> {
    let Some(root) = std::env::var_os("VIRTAX_REWIND_DIR") else {
        return Ok(());
    };
    select(Path::new(&root), machine, point)
}

fn select(root: &Path, machine: &str, point: &str) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !machine.starts_with("mch_") || !point.starts_with("pnt_") {
        return Ok(());
    }
    let (Some(source), Some(dest)) = (setting(root, point), setting(root, machine)) else {
        return Ok(());
    };
    let text = match std::fs::read_to_string(&source) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if !matches!(parse(&source, &text)?.0, Profile::Fork(_)) {
        return Err(io::Error::other("only a fork setting can follow a point"));
    }
    match std::fs::hard_link(&source, &dest) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let a = source.metadata()?;
            let b = dest.metadata()?;
            if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                return Err(io::Error::other(
                    "the machine already has a different setting",
                ));
            }
            Ok(())
        }
        other => other,
    }
}

fn setting(root: &Path, id: &str) -> Option<PathBuf> {
    if !root.is_absolute()
        || id.is_empty()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(root.join(id))
}

fn parse(path: &Path, text: &str) -> io::Result<(Profile, usize)> {
    let mut fields = text.split_whitespace();
    let name = fields.next().unwrap_or_default();
    let pages = fields
        .next()
        .unwrap_or("65536")
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0 && fields.next().is_none())
        .ok_or_else(|| io::Error::other("expected a positive scratch page limit"))?;
    let profile = match name {
        "manual" => Ok(Profile::Manual),
        "source" => Ok(Profile::Source),
        "fork" => Ok(Profile::Fork(path.with_extension("run"))),
        "commands" => Ok(Profile::Commands(path.with_extension("run"))),
        _ => Err(io::Error::other(
            "expected manual, source, fork or commands in the rewind setting",
        )),
    }?;
    Ok((profile, pages))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_selected_point_gives_each_fork_its_own_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let point = root.join("pnt_one");
        let a = root.join("mch_a");
        select(root, "mch_a", "pnt_one").unwrap();
        assert!(!a.exists());
        std::fs::write(&point, "commands").unwrap();
        assert!(select(root, "mch_a", "pnt_one").is_err());
        std::fs::write(&point, "fork 32").unwrap();
        for id in ["mch_a", "mch_a", "mch_b"] {
            select(root, id, "pnt_one").unwrap();
            let path = root.join(id);
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(
                parse(&path, &text).unwrap(),
                (Profile::Fork(path.with_extension("run")), 32)
            );
        }
        std::fs::write(root.join("mch_c"), "manual").unwrap();
        assert!(select(root, "mch_c", "pnt_one").is_err());
        std::fs::remove_file(point).unwrap();
        assert_eq!(std::fs::read_to_string(a).unwrap(), "fork 32");
    }

    #[test]
    fn one_machine_one_setting() {
        let root = Path::new("/run/virtax/rewind");
        for bad in ["", "../a", "/a", "a.run", ".."] {
            assert!(setting(root, bad).is_none());
        }
        let a = setting(root, "mch_a").unwrap();
        assert_ne!(a, setting(root, "mch_b").unwrap());
        assert_eq!(
            parse(&a, "commands\n").unwrap(),
            (Profile::Commands(root.join("mch_a.run")), 65536)
        );
        assert_eq!(parse(&a, "manual").unwrap(), (Profile::Manual, 65536));
        assert_eq!(parse(&a, "manual 12").unwrap(), (Profile::Manual, 12));
        for bad in ["commands 0", "manual -1", "manual 1 2", "commands x"] {
            assert!(parse(&a, bad).is_err());
        }
        assert!(parse(&a, "all").is_err());
    }
}
