//! Local opt-in for a disposable machine. The administrator creates the
//! setting while it is stopped, before its next boot and disk attachment.
use std::io;
use std::path::{Path, PathBuf};
use virtax_machine::MachineId;

#[derive(Debug, PartialEq, Eq)]
pub enum Profile {
    Manual,
    Commands(PathBuf),
}

pub fn profile(machine: &MachineId) -> io::Result<Option<Profile>> {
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

fn parse(path: &Path, text: &str) -> io::Result<Profile> {
    match text.trim() {
        "manual" => Ok(Profile::Manual),
        "commands" => Ok(Profile::Commands(path.with_extension("run"))),
        _ => Err(io::Error::other(
            "expected manual or commands in the rewind setting",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            Profile::Commands(root.join("mch_a.run"))
        );
        assert_eq!(parse(&a, "manual").unwrap(), Profile::Manual);
        assert!(parse(&a, "all").is_err());
    }
}
