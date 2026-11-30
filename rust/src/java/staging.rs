use super::{
    detect::Error,
    receipt::{self, Receipt},
};
use std::{
    ffi::OsStr,
    fs::File,
    io::{self, Read},
    path::Path,
};

fn error(e: io::Error) -> Error {
    match e.kind() {
        io::ErrorKind::NotFound => "FileNotFound",
        io::ErrorKind::PermissionDenied => "AccessDenied",
        _ => "Unexpected",
    }
}

#[cfg(unix)]
mod fs {
    use super::*;
    use rustix::fs::{self as r, AtFlags, FileType, Mode, OFlags};
    use std::os::unix::ffi::OsStrExt;

    fn cv<T>(v: rustix::io::Result<T>) -> io::Result<T> {
        v.map_err(Into::into)
    }

    pub fn root(path: &Path) -> io::Result<File> {
        std::fs::create_dir_all(path)?;
        Ok(File::from(cv(r::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ))?))
    }

    pub fn dir(parent: &File, name: &OsStr, create: bool) -> io::Result<File> {
        if create {
            match r::mkdirat(parent, name, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(File::from(cv(r::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ))?))
    }

    pub fn read(parent: &File, name: &OsStr) -> io::Result<File> {
        Ok(File::from(cv(r::openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ))?))
    }

    pub fn entries(parent: &File) -> io::Result<Vec<(std::ffi::OsString, bool)>> {
        let mut result = vec![];
        for entry in cv(r::Dir::read_from(parent))? {
            let e = cv(entry)?;
            if matches!(e.file_name().to_bytes(), b"." | b"..") {
                continue;
            }
            result.push((
                OsStr::from_bytes(e.file_name().to_bytes()).to_owned(),
                e.file_type() == FileType::Directory,
            ));
        }
        Ok(result)
    }

    pub fn remove(parent: &File, name: &OsStr) -> io::Result<()> {
        let child = match dir(parent, name, false) {
            Ok(d) => d,
            Err(e) if matches!(e.raw_os_error(), Some(20 | 40)) => {
                return cv(r::unlinkat(parent, name, AtFlags::empty()));
            }
            Err(e) => return Err(e),
        };
        for (name, isdir) in entries(&child)? {
            if isdir {
                remove(&child, &name)?
            } else {
                cv(r::unlinkat(&child, &name, AtFlags::empty()))?
            }
        }
        cv(r::unlinkat(parent, name, AtFlags::REMOVEDIR))
    }
}

#[cfg(windows)]
mod fs {
    use super::*;
    use crate::store::windows as w;

    pub fn root(path: &Path) -> io::Result<File> {
        w::walk(path, true)
    }

    pub fn dir(parent: &File, name: &OsStr, create: bool) -> io::Result<File> {
        w::child(parent, name, true, create, false)
    }

    pub fn read(parent: &File, name: &OsStr) -> io::Result<File> {
        w::read_follow_at(parent, name)
    }

    pub fn entries(parent: &File) -> io::Result<Vec<(std::ffi::OsString, bool)>> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        Ok(w::entries(parent)?
            .into_iter()
            .map(|(n, a)| {
                (
                    n,
                    a & FILE_ATTRIBUTE_DIRECTORY != 0 && a & FILE_ATTRIBUTE_REPARSE_POINT == 0,
                )
            })
            .collect())
    }

    pub fn remove(parent: &File, name: &OsStr) -> io::Result<()> {
        w::remove_tree(parent, name)
    }
}

pub fn open(store: &str) -> Result<File, Error> {
    if store.is_empty() {
        return Err("EmptyInstallRoot");
    };
    let root = fs::root(Path::new(store)).map_err(error)?;
    fs::dir(&root, OsStr::new("runtimes"), true).map_err(error)
}

pub(crate) fn runtimes_root_path(store: &str) -> std::path::PathBuf {
    Path::new(store).join("runtimes")
}

pub(crate) fn cleanup_staging(runtimes_dir: &File) {
    if let Ok(entries) = fs::entries(runtimes_dir) {
        for (name, isdir) in entries {
            if isdir && name.to_str().is_some_and(|n| n.contains(".staging-")) {
                let _ = fs::remove(runtimes_dir, &name);
            }
        }
    }
}

pub(crate) fn existing_receipt(
    runtimes_dir: &File,
    runtime_name: &str,
) -> Result<Option<Receipt>, Error> {
    let dir = match fs::dir(runtimes_dir, runtime_name.as_ref(), false) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(20) => return Ok(None),
        Err(e) => return Err(error(e)),
    };
    let file = match fs::read(&dir, receipt::NAME.as_ref()) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    };
    let mut bytes = vec![];
    if file
        .take((receipt::MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > receipt::MAX_BYTES
    {
        return Ok(None);
    }
    Ok(receipt::parse(&bytes).ok())
}

pub(crate) fn create_staging_dir(
    runtimes_dir: &File,
    store: &str,
    runtime_name: &str,
) -> Result<(String, File, std::path::PathBuf), Error> {
    let mut random_bytes = [0u8; 8];
    getrandom::fill(&mut random_bytes).map_err(|_| "Unexpected")?;
    let staging_name = format!(
        "{runtime_name}.staging-{:016x}",
        u64::from_le_bytes(random_bytes)
    );
    if staging_name.len() > 160 {
        return Err("InvalidRuntimeName");
    }
    let _ = fs::remove(runtimes_dir, staging_name.as_ref());
    let dir = fs::dir(runtimes_dir, staging_name.as_ref(), true).map_err(error)?;
    let path = runtimes_root_path(store).join(&staging_name);
    Ok((staging_name, dir, path))
}

pub(crate) fn remove_tree_in(runtimes_dir: &File, name: &str) {
    let _ = fs::remove(runtimes_dir, name.as_ref());
}

pub(crate) fn publish_staging(
    runtimes_dir: &File,
    store: &str,
    staging_name: &str,
    runtime_name: &str,
) -> Result<(), Error> {
    let _ = fs::remove(runtimes_dir, runtime_name.as_ref());
    #[cfg(unix)]
    {
        let _ = store;
        rustix::fs::renameat(runtimes_dir, staging_name, runtimes_dir, runtime_name)
            .map_err(|e| error(e.into()))
    }
    #[cfg(windows)]
    {
        let _ = store;
        crate::store::windows::rename_entry_at(
            runtimes_dir,
            staging_name.as_ref(),
            runtimes_dir,
            runtime_name.as_ref(),
        )
        .map_err(error)
    }
}

pub(crate) fn find_java_home(staging_dir: &File) -> Result<(String, String), Error> {
    let exe_name = if cfg!(windows) { "java.exe" } else { "java" };
    let mut matches: Vec<String> = Vec::new();
    collect_java_homes(staging_dir, "", exe_name, 0, &mut matches)?;
    if matches.is_empty() {
        return Err("JavaHomeNotFound");
    }
    matches.sort_by(|a, b| {
        let da = a.matches('/').count();
        let db = b.matches('/').count();
        da.cmp(&db).then_with(|| a.cmp(b))
    });
    let home = matches.remove(0);
    let executable = if home.is_empty() {
        format!("bin/{exe_name}")
    } else {
        format!("{home}/bin/{exe_name}")
    };
    Ok((home, executable))
}

fn collect_java_homes(
    dir: &File,
    relative: &str,
    exe_name: &str,
    depth: usize,
    matches: &mut Vec<String>,
) -> Result<(), Error> {
    if depth > 5 {
        return Ok(());
    }
    if let Ok(bin_dir) = fs::dir(dir, OsStr::new("bin"), false)
        && let Ok(exe_file) = fs::read(&bin_dir, OsStr::new(exe_name))
        && exe_file.metadata().is_ok_and(|m| m.is_file())
    {
        matches.push(relative.to_owned());
        return Ok(());
    }
    for (name, isdir) in fs::entries(dir).map_err(error)? {
        if !isdir {
            continue;
        }
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.is_empty()
            || name_str == "."
            || name_str == ".."
            || name_str.contains(['/', '\\'])
        {
            continue;
        }
        let Ok(child) = fs::dir(dir, &name, false) else {
            continue;
        };
        let next = if relative.is_empty() {
            name_str.to_owned()
        } else {
            format!("{relative}/{name_str}")
        };
        collect_java_homes(&child, &next, exe_name, depth + 1, matches)?;
    }
    Ok(())
}

pub(crate) fn staging_ensure_dir(staging_dir: &File, rel_path: &str) -> Result<(), Error> {
    if !receipt::valid_relative(rel_path) {
        return Err("InvalidRelativePath");
    }
    let mut current = staging_dir.try_clone().map_err(error)?;
    for comp in rel_path.split('/') {
        current = fs::dir(&current, comp.as_ref(), true).map_err(error)?;
    }
    Ok(())
}

pub(crate) fn staging_create_symlink(
    staging_dir: &File,
    staging_path: &Path,
    rel_path: &str,
    target: &str,
) -> Result<(), Error> {
    if !receipt::valid_relative(rel_path) {
        return Err("InvalidRelativePath");
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    let (parents, leaf) = parts.split_at(parts.len() - 1);
    let mut current = staging_dir.try_clone().map_err(error)?;
    for comp in parents {
        current = fs::dir(&current, comp.as_ref(), true).map_err(error)?;
    }
    #[cfg(unix)]
    {
        let _ = staging_path;
        match rustix::fs::symlinkat(target, &current, leaf[0]) {
            Ok(()) => Ok(()),
            Err(rustix::io::Errno::EXIST) => Err("RuntimeManifestConflict"),
            Err(e) => Err(error(e.into())),
        }
    }
    #[cfg(windows)]
    {
        let _ = (current, leaf);
        let mut link_path = staging_path.to_path_buf();
        for comp in parts {
            link_path.push(comp);
        }
        let win_target = target.replace('/', "\\");
        std::os::windows::fs::symlink_file(win_target, link_path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                "RuntimeManifestConflict"
            } else {
                error(e)
            }
        })
    }
}

pub(crate) fn staging_remove_file(staging_dir: &File, rel_path: &str) {
    #[cfg(unix)]
    {
        let _ = rustix::fs::unlinkat(staging_dir, rel_path, rustix::fs::AtFlags::empty());
    }
    #[cfg(windows)]
    {
        if !receipt::valid_relative(rel_path) {
            return;
        }
        let parts: Vec<&str> = rel_path.split('/').collect();
        let (parents, leaf) = parts.split_at(parts.len() - 1);
        let Ok(mut current) = staging_dir.try_clone() else {
            return;
        };
        for comp in parents {
            let Ok(next) =
                crate::store::windows::child(&current, comp.as_ref(), true, false, false)
            else {
                return;
            };
            current = next;
        }
        if let Ok(file) = crate::store::windows::file_at(&current, leaf[0].as_ref()) {
            let _ = crate::store::windows::unlink(&file);
        }
    }
}

pub(crate) fn staging_write_file_from<F>(
    staging_dir: &File,
    rel_path: &str,
    executable: bool,
    sync_file: bool,
    write_fn: F,
) -> Result<(), Error>
where
    F: FnOnce(&mut File) -> Result<(), Error>,
{
    if !receipt::valid_relative(rel_path) {
        return Err("InvalidRelativePath");
    }
    let parts: Vec<&str> = rel_path.split('/').collect();
    let (parents, leaf) = parts.split_at(parts.len() - 1);
    let mut parent = staging_dir.try_clone().map_err(error)?;
    for comp in parents {
        parent = fs::dir(&parent, comp.as_ref(), true).map_err(error)?;
    }

    let mut random_bytes = [0u8; 8];
    getrandom::fill(&mut random_bytes).map_err(|_| "Unexpected")?;
    let temp_name = format!(
        ".part-{}-{:016x}.tmp",
        std::process::id(),
        u64::from_le_bytes(random_bytes)
    );

    #[cfg(unix)]
    {
        use rustix::fs::{self as r, AtFlags, Mode, OFlags};
        use std::os::unix::fs::PermissionsExt;
        let mode = Mode::from_raw_mode(if executable { 0o755 } else { 0o644 });
        let mut temp = File::from(
            r::openat(
                &parent,
                temp_name.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                mode,
            )
            .map_err(|e| error(e.into()))?,
        );
        let result = (|| -> Result<(), Error> {
            write_fn(&mut temp)?;
            if executable {
                temp.set_permissions(std::fs::Permissions::from_mode(0o755))
                    .map_err(error)?;
            }
            if sync_file {
                temp.sync_all().map_err(error)?;
            }
            r::renameat(&parent, temp_name.as_str(), &parent, leaf[0]).map_err(|e| error(e.into()))
        })();
        if result.is_err() {
            let _ = r::unlinkat(&parent, temp_name.as_str(), AtFlags::empty());
        }
        result
    }
    #[cfg(windows)]
    {
        let _ = executable;
        use crate::store::windows as w;
        let mut temp = w::create_file(&parent, temp_name.as_ref()).map_err(error)?;
        let result = (|| -> Result<(), Error> {
            write_fn(&mut temp)?;
            if sync_file {
                temp.sync_all().map_err(error)?;
            }
            w::named_op(&temp, &parent, leaf[0].as_ref(), true).map_err(error)
        })();
        if result.is_err() {
            let _ = w::unlink(&temp);
        }
        result
    }
}
