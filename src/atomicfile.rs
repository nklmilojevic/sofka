use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

const TEMP_ATTEMPTS: u32 = 16;

pub fn write(path: &Path, contents: &str) -> Result<(), String> {
    write_bytes(path, contents.as_bytes()).map_err(|e| e.to_string())
}

pub fn write_bytes(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    write_bytes_with(path, contents, false, temp_path)
}

pub fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    write_private_bytes(path, contents.as_bytes()).map_err(|e| e.to_string())
}

pub fn write_private_bytes(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    write_bytes_with(path, contents, true, temp_path)
}

#[cfg(test)]
fn write_with(
    path: &Path,
    contents: &str,
    candidate: impl FnMut(&Path) -> PathBuf,
) -> Result<(), String> {
    write_bytes_with(path, contents.as_bytes(), false, candidate).map_err(|e| e.to_string())
}

fn parent_to_create(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

fn write_bytes_with(
    path: &Path,
    contents: &[u8],
    private: bool,
    mut candidate: impl FnMut(&Path) -> PathBuf,
) -> std::io::Result<()> {
    if let Some(dir) = parent_to_create(path) {
        std::fs::create_dir_all(dir)?;
    }
    let (file, temp) = create_temp(path, private, &mut candidate)?;
    write_then_rename(file, &temp, path, contents).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

fn create_temp(
    path: &Path,
    private: bool,
    candidate: &mut impl FnMut(&Path) -> PathBuf,
) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut taken = None;
    for _ in 0..TEMP_ATTEMPTS {
        let temp = candidate(path);
        let mut options = std::fs::File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        match options.open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => taken = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(taken.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "no free temp name beside the state file",
        )
    }))
}

fn write_then_rename(
    mut file: std::fs::File,
    temp: &Path,
    path: &Path,
    contents: &[u8],
) -> std::io::Result<()> {
    file.write_all(contents)?;
    // Without this the rename can reach disk before the bytes it publishes,
    // so a power loss leaves the target pointing at a zero-filled file —
    // exactly the tear the rename is here to prevent. The directory entry is
    // deliberately left unsynced: if the rename itself is lost, the previous
    // complete file survives, which is a fine outcome for remembered UI state
    // and saves a second flush on every keystroke that changes a sort.
    file.sync_all()?;
    drop(file);
    std::fs::rename(temp, path)
}

// A sibling of `path` — `rename` is only atomic within one filesystem, so the
// temp file cannot live in `/tmp`.
fn temp_path(path: &Path) -> PathBuf {
    let n = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut name = OsString::from(path.as_os_str());
    name.push(format!(".tmp{}.{n:x}.{nanos:x}", std::process::id()));
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sofka-atomicfile-{}-{tag}-{}",
            std::process::id(),
            NEXT_TEMP.load(Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_missing_parents_and_replaces_in_place() {
        let dir = scratch("replace");
        let path = dir.join("nested").join("sort.toml");
        write(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        write(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_no_temp_file_behind() {
        let dir = scratch("cleanup");
        let path = dir.join("sort.toml");
        write(&path, "a").unwrap();
        write(&path, "bb").unwrap();
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, vec![OsString::from("sort.toml")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_write_keeps_the_old_file_and_cleans_up() {
        let dir = scratch("failure");
        let good = dir.join("sort.toml");
        write(&good, "kept").unwrap();
        let blocked = dir.join("blocked.toml");
        std::fs::create_dir(&blocked).unwrap();

        assert!(write(&blocked, "never lands").is_err());
        assert_eq!(std::fs::read_to_string(&good).unwrap(), "kept");
        assert!(blocked.is_dir(), "target survives the failed write");
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(
            left,
            vec![OsString::from("blocked.toml"), OsString::from("sort.toml")]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_paths_are_siblings_and_unique() {
        let path = Path::new("/var/state/sofka/sort.toml");
        let a = temp_path(path);
        let b = temp_path(path);
        assert_ne!(a, b);
        assert_eq!(a.parent(), path.parent());
        assert_eq!(b.parent(), path.parent());
    }

    #[test]
    fn a_colliding_temp_file_is_neither_truncated_nor_removed() {
        let dir = scratch("collision");
        let path = dir.join("sort.toml");
        write(&path, "published").unwrap();

        let theirs = dir.join("sort.toml.tmp-theirs");
        std::fs::write(&theirs, "their in-flight bytes").unwrap();
        let ours = dir.join("sort.toml.tmp-ours");

        let names = [theirs.clone(), ours.clone()];
        let mut handed = 0;
        write_with(&path, "second", |_| {
            let next = names[handed.min(names.len() - 1)].clone();
            handed += 1;
            next
        })
        .unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        assert_eq!(
            std::fs::read_to_string(&theirs).unwrap(),
            "their in-flight bytes",
            "the other writer's temp file was truncated"
        );
        assert!(!ours.exists(), "our own temp file outlived the rename");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_write_leaves_another_writers_temp_file_alone() {
        let dir = scratch("collision-failure");
        std::fs::create_dir_all(&dir).unwrap();
        let blocked = dir.join("blocked.toml");
        std::fs::create_dir(&blocked).unwrap();

        let theirs = dir.join("blocked.toml.tmp-theirs");
        std::fs::write(&theirs, "their in-flight bytes").unwrap();
        let ours = dir.join("blocked.toml.tmp-ours");

        let names = [theirs.clone(), ours.clone()];
        let mut handed = 0;
        assert!(
            write_with(&blocked, "never lands", |_| {
                let next = names[handed.min(names.len() - 1)].clone();
                handed += 1;
                next
            })
            .is_err()
        );

        assert_eq!(
            std::fs::read_to_string(&theirs).unwrap(),
            "their in-flight bytes",
            "cleanup deleted a temp file this write never created"
        );
        assert!(!ours.exists(), "our own temp file was left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_relative_filename_does_not_fail_on_empty_parent() {
        assert_eq!(parent_to_create(Path::new("sort.toml")), None);
        assert_eq!(parent_to_create(Path::new("")), None);
        assert_eq!(
            parent_to_create(Path::new("sub/sort.toml")),
            Some(Path::new("sub"))
        );

        const CHILD_ENV: &str = "SOFKA_ATOMICFILE_REL_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            write(Path::new("relative.toml"), "ok").unwrap();
            assert_eq!(std::fs::read_to_string("relative.toml").unwrap(), "ok");
            return;
        }
        let dir = scratch("relative-filename");
        std::fs::create_dir_all(&dir).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "atomicfile::tests::bare_relative_filename_does_not_fail_on_empty_parent",
                "--nocapture",
            ])
            .current_dir(&dir)
            .env(CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("relative.toml")).unwrap(),
            "ok"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_private_sets_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = scratch("private");
        let path = dir.join("secret-state.toml");
        write_private(&path, "token = \"none\"\n").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "token = \"none\"\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
