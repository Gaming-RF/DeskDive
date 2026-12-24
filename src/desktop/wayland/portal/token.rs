//! Private storage for portal restore tokens. Each kind has its own file, so a
//! ScreenCast selection never grants input. Neither grants trusted confirmation.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::fmt;
use std::fs::{File, Metadata, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use zbus::Variant;

const SCREENCAST: &CStr = c"screencast-token";
const REMOTE_DESKTOP: &CStr = c"remote-desktop-token";
// One JSON string, including quotes and escapes. Never deserialize an options map.
const MAX_FILE_BYTES: usize = 4096;

pub(in super::super) struct RestoreToken(String);

impl RestoreToken {
    fn new(value: String) -> io::Result<Self> {
        check_size(value.as_bytes())?;
        if value.trim().is_empty() || value.chars().any(char::is_control) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "invalid portal token",
            ));
        }
        Ok(Self(value))
    }
}

impl fmt::Debug for RestoreToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RestoreToken([REDACTED])")
    }
}

fn check_size(bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "oversized portal token",
        ));
    }
    Ok(())
}

/// Only an opted-in store holds a path. Its dedicated directory is created on first save.
pub(in super::super) struct TokenStore<'a>(Option<&'a Path>, &'static CStr);

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "ScreenCast integration is pending")
)]
impl<'a> TokenStore<'a> {
    pub(super) fn new(wayland_restore_token: bool, dir: &'a Path) -> Self {
        Self(wayland_restore_token.then_some(dir), SCREENCAST)
    }

    /// COSMIC returns this token only after the user picks "Always allow".
    pub(in super::super) fn remote_desktop(dir: Option<&'a Path>) -> Self {
        Self(dir, REMOTE_DESKTOP)
    }

    /// Prepare SelectSources or SelectDevices. True means a token was supplied.
    /// On a read error the chooser can still run and issue a fresh token.
    pub(in super::super) fn select_sources(
        &self,
        options: &mut HashMap<&str, Variant<'_>>,
    ) -> io::Result<bool> {
        options.remove("restore_token");
        if self.0.is_none() {
            options.remove("persist_mode");
            return Ok(false);
        }
        options.insert("persist_mode", Variant::from(2u32)); // Until explicitly revoked.
        let Some(token) = self.load()? else {
            return Ok(false);
        };
        options.insert("restore_token", Variant::from(token.0));
        Ok(true)
    }

    pub(super) fn load(&self) -> io::Result<Option<RestoreToken>> {
        let Some(path) = self.0 else { return Ok(None) };
        let file =
            match directory(path, false).and_then(|dir| open_at(&dir, self.1, libc::O_RDONLY)) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "refusing a portal token symlink",
                    ));
                }
                other => other?,
            };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 || !private(&metadata, 0o600) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let mut data = Vec::new();
        file.take(MAX_FILE_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        check_size(&data)?;
        let value = serde_json::from_slice(&data).map_err(|_| ErrorKind::InvalidData)?;
        RestoreToken::new(value).map(Some)
    }

    /// Save the new Start token. A rejection or missing replacement
    /// consumes the old selection too, so pass None to forget it.
    pub(in super::super) fn replace(
        &self,
        value: Option<String>,
    ) -> io::Result<Option<RestoreToken>> {
        let Some(path) = self.0 else { return Ok(None) };
        let Some(value) = value else {
            match directory(path, false).and_then(|dir| remove_at(&dir, self.1)) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                other => other?,
            }
            return Ok(None);
        };
        let token = RestoreToken::new(value)?;
        let data = serde_json::to_vec(&token.0).map_err(|_| ErrorKind::InvalidData)?;
        check_size(&data)?;
        let dir = directory(path, true)?;
        let tmp = CString::new(format!(".{}.tmp", uuid::Uuid::new_v4()))?;
        let mut file = open_at(&dir, &tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
        let fd = dir.as_raw_fd();
        file.set_permissions(Permissions::from_mode(0o600))
            .and_then(|()| file.write_all(&data))
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                // SAFETY: both names are live C strings relative to the same open directory.
                check_syscall(unsafe { libc::renameat(fd, tmp.as_ptr(), fd, self.1.as_ptr()) })
            })
            .inspect_err(|_| {
                let _ = remove_at(&dir, &tmp);
            })?;
        Ok(Some(token))
    }
}

fn private(metadata: &Metadata, mode: u32) -> bool {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == mode
}

// Anchor each operation to an open directory. O_NOFOLLOW only covers the last
// component, so open each parent separately, including on create and revoke.
fn directory(path: &Path, create: bool) -> io::Result<File> {
    let mut dir = File::open(".")?;
    for part in path {
        let name = CString::new(part.as_bytes())?;
        let open = || open_at(&dir, &name, libc::O_PATH | libc::O_DIRECTORY);
        dir = match open() {
            Err(e) if create && e.kind() == ErrorKind::NotFound => {
                // SAFETY: dir is open and name is a single NUL-terminated component.
                check_syscall(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) })?;
                open()?
            }
            other => other?,
        };
    }
    if !private(&dir.metadata()?, 0o700) {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

fn check_syscall(result: i32) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn remove_at(dir: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: both arguments stay live for the call. unlinkat never follows the final link.
    check_syscall(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) })
}

fn open_at(dir: &File, name: &CStr, flags: i32) -> io::Result<File> {
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    // SAFETY: dir and name stay live for the call. The mode is supplied for O_CREAT.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600u32) };
    check_syscall(fd)?;
    // SAFETY: a successful openat returns a fresh descriptor owned by this caller.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::config::ControlSettings;

    fn assert_selection(store: &TokenStore<'_>, expected: &str) {
        let mut options = HashMap::new();
        assert!(store.select_sources(&mut options).unwrap());
        assert!(options["restore_token"] == Variant::from(expected));
    }

    #[test]
    fn failed_rename_leaves_no_partial_file() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
        let store = TokenStore::new(true, root.path());
        let occupied = root.path().join("screencast-token");
        fs::create_dir(&occupied).unwrap();
        let error = store.replace(Some("unpublished".into())).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::IsADirectory);
        assert!(occupied.is_dir());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        fs::remove_dir(occupied).unwrap();
        store.replace(Some("recovered".into())).unwrap();
        assert_selection(&store, "recovered");
    }

    #[test]
    fn symlinked_token_never_reads_writes_or_deletes_its_target() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        let target = root.path().join("elsewhere");
        let path = dir.join("screencast-token");
        store.replace(Some("unrelated".into())).unwrap();
        fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();

        let mut options = HashMap::from([("restore_token", Variant::from("stale"))]);
        let error = store.select_sources(&mut options).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert!(!options.contains_key("restore_token"));
        assert_eq!(options["persist_mode"], Variant::from(2u32));

        store.replace(Some("fresh".into())).unwrap();
        assert_selection(&store, "fresh");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(store.replace(None).unwrap().is_none());
        assert!(!path.is_symlink());
        assert_eq!(fs::read(target).unwrap(), br#""unrelated""#);
    }

    #[test]
    fn select_sources_adds_only_screen_persistence_and_no_input_rights() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        let mut options = HashMap::from([("types", Variant::from(1u32))]);
        assert!(!store.select_sources(&mut options).unwrap());
        assert_eq!(options.len(), 2);
        assert_eq!(options["types"], Variant::from(1u32));
        assert_eq!(options["persist_mode"], Variant::from(2u32));

        store.replace(Some("screen".into())).unwrap();
        let mut options = HashMap::new();
        assert!(
            !TokenStore::new(false, &dir)
                .select_sources(&mut options)
                .unwrap()
        );
        assert!(options.is_empty());
        assert!(store.select_sources(&mut options).unwrap());
        assert_eq!(options.len(), 2);
        assert_eq!(options["persist_mode"], Variant::from(2u32));
        assert!(options["restore_token"] == Variant::from("screen"));
        store.replace(None).unwrap();
        assert!(!store.select_sources(&mut options).unwrap());
        assert!(!options.contains_key("restore_token"));
    }

    #[test]
    fn rejects_nonprivate_storage_and_recovers_from_unreadable_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        let path = dir.join("screencast-token");
        store.replace(Some("original".into())).unwrap();

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            store.load().unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            store.replace(Some("new".into())).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        for mode in [0o644, 0o000] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                store.load().unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
        }
        store.replace(Some("replacement".into())).unwrap();
        assert_selection(&store, "replacement");
        fs::hard_link(&path, root.path().join("alias")).unwrap();
        assert_eq!(
            store.load().unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn symlinked_store_or_ancestor_cannot_redirect_token_io() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("real");
        let link = root.path().join("link");
        let store = TokenStore::new(true, &real);
        store.replace(Some("preserved".into())).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        for dir in [&link, &link.join("nested")] {
            let redirected = TokenStore::new(true, dir);
            assert!(redirected.load().is_err());
            assert!(redirected.replace(Some("other".into())).is_err());
            assert!(redirected.replace(None).is_err());
        }
        assert_selection(&store, "preserved");
        assert!(!real.join("nested").exists());
    }

    #[test]
    fn corrupt_or_oversized_tokens_can_be_replaced_without_retrying() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        let path = dir.join("screencast-token");
        store.replace(Some("ok".into())).unwrap();

        let oversized = format!("\"{}\"", "x".repeat(4096));
        for invalid in [
            b"".as_slice(),
            b"\"\xff\"",
            br#""unfinished"#,
            br#""""#,
            br#""   ""#,
            br#""a\u0000b""#,
            br#"{"input":true}"#,
            oversized.as_bytes(),
        ] {
            fs::write(&path, invalid).unwrap();
            assert_eq!(store.load().unwrap_err().kind(), ErrorKind::InvalidData);
        }
        store.replace(Some("fresh".into())).unwrap();
        assert_selection(&store, "fresh");
        for invalid in [String::new(), "secret\n".into(), "x".repeat(4096)] {
            let error = store.replace(Some(invalid)).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert!(!format!("{error} {error:?}").contains("secret"));
        }
        assert_selection(&store, "fresh");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn token_and_invalid_data_errors_are_redacted() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        let token = store.replace(Some("private".into())).unwrap().unwrap();
        assert_eq!(format!("{token:?}"), "RestoreToken([REDACTED])");

        fs::write(dir.join("screencast-token"), b"private").unwrap();
        let error = store.load().unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(!format!("{error} {error:?}").contains("private"));
    }

    #[test]
    fn revocation_forgets_the_selection_and_is_idempotent() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        assert!(store.replace(None).unwrap().is_none());
        assert!(!dir.exists());
        store.replace(Some("rejected".into())).unwrap();

        let disabled = TokenStore::new(false, &dir);
        assert!(disabled.load().unwrap().is_none());
        assert!(disabled.replace(Some("ignored".into())).unwrap().is_none());
        assert!(disabled.replace(None).unwrap().is_none());
        assert_selection(&store, "rejected");

        assert!(store.replace(None).unwrap().is_none());
        assert!(store.load().unwrap().is_none());
        assert!(store.replace(None).unwrap().is_none());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }

    #[test]
    fn rotation_replaces_the_file_without_leaving_an_old_token() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        store.replace(Some("first".into())).unwrap();
        let old = File::open(dir.join("screencast-token")).unwrap();
        store.replace(Some("next".into())).unwrap();

        assert_eq!(old.metadata().unwrap().nlink(), 0);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        assert_selection(&store, "next");
    }

    #[test]
    fn opt_in_round_trips_only_the_selection_in_private_storage() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("portal");
        let store = TokenStore::new(true, &dir);
        assert!(store.load().unwrap().is_none());
        assert!(!dir.exists());
        store.replace(Some("selection".into())).unwrap();

        let file = dir.join("screencast-token");
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o700);
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(fs::read(file).unwrap(), br#""selection""#);
        let reopened = TokenStore::new(true, &dir);
        assert_selection(&reopened, "selection");
    }

    #[test]
    fn disabled_skips_missing_and_unwritable_paths() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("missing");
        let blocked = root.path().join("unwritable");
        fs::create_dir(&blocked).unwrap();
        fs::set_permissions(&blocked, Permissions::from_mode(0o500)).unwrap();
        for dir in [&missing, &blocked] {
            let store = TokenStore::new(ControlSettings::default().wayland_restore_token, dir);
            let mut options = HashMap::new();
            assert!(!store.select_sources(&mut options).unwrap());
            assert!(options.is_empty());
            assert!(store.load().unwrap().is_none());
            assert!(store.replace(Some("selection".into())).unwrap().is_none());
            assert!(store.replace(None).unwrap().is_none());
        }
        assert!(!missing.exists());
        assert_eq!(fs::read_dir(blocked).unwrap().count(), 0);
    }
}
