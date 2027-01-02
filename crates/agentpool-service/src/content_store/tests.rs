use std::time::{Duration, UNIX_EPOCH};

use super::*;

#[test]
fn restores_changes_without_replacing_equal_files() -> Result<()> {
    let home = tempfile::tempdir()?;
    let work = home.path().join("work");
    let store = Store::open(&home.path().join("store"))?;
    let empty = work.join("empty");
    fs::create_dir_all(&empty)?;
    let changed = work.join("changed");
    let equal = work.join("equal");
    let deleted = work.join("deleted");
    let new = work.join("new");
    let then = UNIX_EPOCH + Duration::new(1_500_000_000, 123_456_700);
    for path in [&changed, &equal, &deleted] {
        fs::write(path, "old")?;
        File::options().write(true).open(path)?.set_modified(then)?;
    }
    let unchanged = equal.metadata()?;
    let empty_time = empty.metadata()?.modified()?;
    let before = store.keep(&work)?;
    assert_eq!(store.keep(&work)?, before);
    assert_eq!(fs::read_dir(&store.blobs)?.count(), 1);
    fs::write(&changed, "new")?;
    fs::write(&new, "added")?;
    fs::remove_file(&deleted)?;
    fs::remove_dir(&empty)?;
    let after = store.keep(&work)?;
    store.restore(&work, &before)?;
    assert_eq!(fs::read(&changed)?, b"old");
    assert_eq!(fs::read(&deleted)?, b"old");
    assert!(!new.exists());
    assert!(empty.is_dir());
    assert_eq!(empty.metadata()?.modified()?, empty_time);
    for path in [&changed, &deleted, &equal] {
        assert_eq!(path.metadata()?.modified()?, unchanged.modified()?);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        assert_eq!(equal.metadata()?.ino(), unchanged.ino());
        assert_eq!(equal.metadata()?.ctime_nsec(), unchanged.ctime_nsec());
    }
    assert_eq!(store.keep(&work)?, before);
    // States also work in a different folder after reopening without a cache.
    let other = home.path().join("other");
    fs::create_dir(&other)?;
    store.restore(&other, &before)?;
    assert_eq!(store.keep(&other)?, before);
    let reopened = Store::open(&home.path().join("store"))?;
    reopened.restore(&other, &after)?;
    assert_eq!(reopened.keep(&other)?, after);
    assert_eq!(fs::read(other.join("changed"))?, b"new");
    assert_eq!(fs::read(changed)?, b"old");
    Ok(())
}

#[cfg(unix)]
#[test]
fn same_size_and_mtime_are_not_enough_to_reuse_a_hash() -> Result<()> {
    let home = tempfile::tempdir()?;
    let work = home.path().join("work");
    fs::create_dir(&work)?;
    let store = Store::open(&home.path().join("store"))?;
    let path = work.join("file");
    fs::write(&path, "123")?;
    let modified = path.metadata()?.modified()?;
    // Allow a filesystem tick so the first entry really is cached.
    std::thread::sleep(Duration::from_millis(30));
    let one = store.keep(&work)?;
    assert!(store.folders.lock().unwrap()[&work].contains_key(Path::new("file")));
    fs::write(&path, "456")?;
    File::options()
        .write(true)
        .open(&path)?
        .set_modified(modified)?;
    let two = store.keep(&work)?;
    assert_ne!(one, two);
    store.restore(&work, &one)?;
    assert_eq!(fs::read(&path)?, b"123");
    store.restore(&work, &two)?;
    assert_eq!(fs::read(&path)?, b"456");
    Ok(())
}

#[cfg(unix)]
#[test]
fn never_follows_a_replacement_link() -> Result<()> {
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    let home = tempfile::tempdir()?;
    let work = home.path().join("work");
    let store = Store::open(&home.path().join("store"))?;
    let child = work.join("child");
    let outside = home.path().join("outside");
    fs::create_dir_all(&child)?;
    fs::create_dir(&outside)?;
    fs::write(outside.join("file"), "outside")?;
    fs::write(child.join("file"), "inside")?;
    let dangling = work.join("dangling");
    symlink("missing", &dangling)?;
    let stamp = dangling.symlink_metadata()?.modified()?;
    let _socket = UnixListener::bind(work.join("socket"))?;
    let original = store.keep(&work)?;
    fs::remove_dir_all(&child)?;
    symlink(&outside, &child)?;
    fs::remove_file(&dangling)?;
    let replaced = store.keep(&work)?;
    assert_eq!(fs::read_dir(&store.blobs)?.count(), 1);
    store.restore(&work, &original)?;
    assert_eq!(fs::read(child.join("file"))?, b"inside");
    assert_eq!(fs::read(outside.join("file"))?, b"outside");
    assert_eq!(fs::read_link(&dangling)?, Path::new("missing"));
    assert_eq!(dangling.symlink_metadata()?.modified()?, stamp);
    assert!(!work.join("socket").exists());
    store.restore(&work, &replaced)?;
    assert_eq!(fs::read_link(&child)?, outside);
    fs::rename(&work, home.path().join("moved"))?;
    symlink(&outside, &work)?;
    assert!(store.keep(&work).is_err());
    assert!(store.restore(&work, &original).is_err());
    assert_eq!(fs::read(outside.join("file"))?, b"outside");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_file_names_the_path_and_publishes_no_state() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let home = tempfile::tempdir()?;
    let store = Store::open(&home.path().join("store"))?;
    let work = home.path().join("work");
    fs::create_dir(&work)?;
    let path = work.join("unreadable");
    fs::write(&path, "private")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
    if File::open(&path).is_err() {
        let error = store.keep(&work).unwrap_err();
        assert!(error.to_string().contains("unreadable"), "{error}");
        assert_eq!(fs::read_dir(&store.lists)?.count(), 0);
    }
    Ok(())
}
