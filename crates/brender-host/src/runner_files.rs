use crate::Result;
use rustix::fs::{Mode, OFlags, open};
use std::{
    env,
    fs::{self, File, Permissions},
    io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

fn valid(dir: &Path) -> bool {
    ["__main__.py", "loop.py"]
        .iter()
        .all(|name| dir.join(name).symlink_metadata().is_ok_and(|m| m.is_file()))
}

pub fn locate_runner(explicit: Option<&Path>) -> Result<PathBuf> {
    let configured = env::var_os("BRENDER_RUNNER_DIR").map(PathBuf::from);
    if let Some(dir) = explicit.or(configured.as_deref()) {
        return locate_in_roots(&[dir.to_owned()]);
    }
    let exe = env::current_exe()?;
    let cwd = env::current_dir()?;
    locate_runner_from_paths(&exe, &cwd)
}

pub fn locate_runner_from_paths(exe: &Path, cwd: &Path) -> Result<PathBuf> {
    let mut roots: Vec<PathBuf> = exe
        .ancestors()
        .skip(1)
        .take(4)
        .map(|dir| dir.join("runtime/blender"))
        .collect();
    if let Ok(real_exe) = exe.canonicalize()
        && real_exe != exe
    {
        roots.extend(
            real_exe
                .ancestors()
                .skip(1)
                .take(4)
                .map(|dir| dir.join("runtime/blender")),
        );
    }
    roots.push(cwd.join("runtime/blender"));
    locate_in_roots(&roots)
}

fn locate_in_roots(roots: &[PathBuf]) -> Result<PathBuf> {
    for root in roots {
        for dir in [root, &root.join("brender_runner")] {
            if valid(dir) {
                return Ok(dir.canonicalize()?);
            }
        }
    }
    Err("could not locate brender_runner, specify --runner or BRENDER_RUNNER_DIR".into())
}

pub fn stage_runner(source: &Path, destination: &Path) -> Result<PathBuf> {
    if !valid(source) {
        return Err("invalid runner directory".into());
    }
    let target = destination.join("brender_runner");
    fs::create_dir_all(destination)?;
    fs::create_dir(&target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        if entry.path().extension().is_none_or(|ext| ext != "py") {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err("runner scripts must be regular files".into());
        }
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut input =
            File::from(open(entry.path(), flags, Mode::empty()).map_err(io::Error::from)?);
        let mut output = File::create_new(target.join(entry.file_name()))?;
        io::copy(&mut input, &mut output)?;
        output.set_permissions(Permissions::from_mode(0o444))?;
    }
    fs::set_permissions(&target, Permissions::from_mode(0o555))?;
    Ok(target.join("__main__.py"))
}

pub struct Staged {
    root: tempfile::TempDir,
    pub entry: PathBuf,
}

impl Staged {
    pub fn new(source: &Path) -> Result<Self> {
        let root = tempfile::tempdir()?;
        let entry = stage_runner(source, root.path())?;
        let staged = Self { root, entry };
        fs::set_permissions(staged.root.path(), Permissions::from_mode(0o711))?;
        Ok(staged)
    }
    #[must_use]
    pub fn directory(&self) -> &Path {
        self.root.path()
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::set_permissions(
            self.root.path().join("brender_runner"),
            Permissions::from_mode(0o700),
        );
    }
}
