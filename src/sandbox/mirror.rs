//! Read-only settings, mirrored from the host into a folder mounted into the container.
//! A folder mount follows every host save, rename-saves included; a single-file mount doesn't.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::Path;

/// Guards against symlink loops; real settings folders are a few levels deep.
pub(super) const MAX_DEPTH: usize = 16;

/// Make `mirror` a copy of `source`: add, update, delete. Symlinks in `source` are followed.
/// `source` missing → `mirror` removed.
pub(super) fn sync(source: &Path, mirror: &Path) -> io::Result<()> {
    sync_at(source, mirror, 0)
}

fn sync_at(source: &Path, mirror: &Path, depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let Ok(metadata) = fs::metadata(source) else {
        return remove(mirror);
    };
    let current = fs::symlink_metadata(mirror).ok();

    if metadata.is_dir() {
        if current.is_some_and(|current| !current.is_dir()) {
            fs::remove_file(mirror)?;
        }
        fs::create_dir_all(mirror)?;
        let mut names = HashSet::new();
        for entry in fs::read_dir(source)? {
            let name = entry?.file_name();
            sync_at(&source.join(&name), &mirror.join(&name), depth + 1)?;
            names.insert(name);
        }
        for entry in fs::read_dir(mirror)? {
            let name = entry?.file_name();
            if !names.contains(&name) {
                remove(&mirror.join(&name))?;
            }
        }
        return Ok(());
    }

    let unchanged = current.as_ref().is_some_and(|current| {
        current.is_file()
            && current.len() == metadata.len()
            && current.modified().ok() == metadata.modified().ok()
    });
    if unchanged {
        return Ok(());
    }
    if current.is_some_and(|current| current.is_dir()) {
        fs::remove_dir_all(mirror)?;
    }
    if let Some(parent) = mirror.parent() {
        fs::create_dir_all(parent)?;
    }
    // Written aside, then renamed in: the container never reads a half-written file.
    let name = mirror.file_name().unwrap_or_default().to_string_lossy();
    let staging = mirror.with_file_name(format!(".{name}.mirroring"));
    fs::copy(source, &staging)?;
    // Same modification time as the source: how the next check knows it's unchanged.
    File::open(&staging)?.set_modified(metadata.modified()?)?;
    fs::rename(&staging, mirror)
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(_) => Ok(()),
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn mirrors_adds_updates_deletes_and_rename_saves() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (source, mirror) = (dir.path().join("source"), dir.path().join("mirror"));
        fs::create_dir_all(source.join("skills/review/scripts"))?;
        fs::write(source.join("CLAUDE.md"), "v1")?;
        fs::write(source.join("skills/review/scripts/run.sh"), "echo")?;
        sync(&source, &mirror)?;
        assert_eq!(read(&mirror.join("CLAUDE.md")), "v1");
        assert_eq!(read(&mirror.join("skills/review/scripts/run.sh")), "echo");

        // A rename-save: new file renamed over the original.
        fs::write(source.join("new"), "v2 longer")?;
        fs::rename(source.join("new"), source.join("CLAUDE.md"))?;
        fs::remove_dir_all(source.join("skills/review"))?;
        fs::create_dir_all(source.join("agents"))?;
        fs::write(source.join("agents/a.md"), "agent")?;
        sync(&source, &mirror)?;
        assert_eq!(read(&mirror.join("CLAUDE.md")), "v2 longer");
        assert!(!mirror.join("skills/review").exists());
        assert_eq!(read(&mirror.join("agents/a.md")), "agent");
        assert!(!mirror.join(".CLAUDE.md.mirroring").exists());
        Ok(())
    }

    #[test]
    fn follows_symlinks_and_survives_loops() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let (source, mirror) = (dir.path().join("source"), dir.path().join("mirror"));
        fs::create_dir_all(dir.path().join("elsewhere"))?;
        fs::write(dir.path().join("elsewhere/SKILL.md"), "skill")?;
        fs::create_dir_all(&source)?;
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), source.join("linked"))?;
        std::os::unix::fs::symlink(&source, source.join("loop"))?;
        sync(&source, &mirror)?;
        assert_eq!(read(&mirror.join("linked/SKILL.md")), "skill");
        assert!(fs::symlink_metadata(mirror.join("linked"))?.is_dir());
        Ok(())
    }

    #[test]
    fn mirrors_a_single_file_into_a_new_path() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("CLAUDE.md"), "rules")?;
        let mirror = dir.path().join("mirror/home/agent/.claude/CLAUDE.md");
        sync(&dir.path().join("CLAUDE.md"), &mirror)?;
        assert_eq!(read(&mirror), "rules");
        Ok(())
    }

    #[test]
    fn missing_source_removes_the_mirror() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mirror = dir.path().join("mirror");
        fs::write(&mirror, "old")?;
        sync(&dir.path().join("absent"), &mirror)?;
        assert!(!mirror.exists());
        Ok(())
    }
}
