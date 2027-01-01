use brender_host::{
    Error,
    metal_app::{MetalBlenderApp, parse_blender_cli_version, validate_state_dir},
    metal_image_digest,
    orphan::{ProcessIdentity, Ps, cleanup_orphan, record_pid},
    runner_files::{locate_runner, locate_runner_from_paths, stage_runner},
    state::{helper_lock, is_pause_file_present, validate_pause_file},
};
use rustix::process::Pid;
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::{
        fs::{PermissionsExt, symlink},
        process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, Command},
    time::Duration,
};
type Test = Result<(), Box<dyn std::error::Error>>;

#[test]
fn pool_lock_is_exclusive_reusable_and_never_follows_symlinks() -> Test {
    let dir = tempfile::tempdir()?;
    let pool = "mac".parse()?;
    let lock = helper_lock(dir.path(), &pool)?;
    assert_eq!(
        dir.path()
            .join("helper-mac.lock")
            .metadata()?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        matches!(helper_lock(dir.path(),&pool),Err(Error::Io(e)) if e.kind()==io::ErrorKind::WouldBlock)
    );
    drop(lock);
    let next = helper_lock(dir.path(), &pool)?;
    assert!(
        matches!(helper_lock(dir.path(),&pool),Err(Error::Io(e)) if e.kind()==io::ErrorKind::WouldBlock)
    );
    drop(next);
    let target = dir.path().join("missing");
    symlink(&target, dir.path().join("helper-other.lock"))?;
    assert!(
        matches!(helper_lock(dir.path(),&"other".parse()?),Err(Error::Io(e)) if e.raw_os_error()==Some(rustix::io::Errno::LOOP.raw_os_error()))
    );
    assert!(!target.try_exists()?);
    Ok(())
}

#[test]
fn state_resolves_ancestors_and_refuses_users_and_owner_bundle() -> Test {
    let tmp = tempfile::tempdir()?;
    for root in ["/Users", "/System/Volumes/Data/Users", "/USERS"] {
        assert!(matches!(
            validate_state_dir(&Path::new(root).join("worker")),
            Err(Error::Invalid(_))
        ));
    }
    let alias = tmp.path().join("alias");
    symlink("/", &alias)?;
    assert!(matches!(
        validate_state_dir(&alias.join("Users").join("nonexistent")),
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        validate_state_dir(&tmp.path().join("new/../state"))?,
        tmp.path().canonicalize()?.join("state")
    );
    for id in ["org.blenderfoundation.blender", "io.example.other"] {
        assert!(matches!(
            MetalBlenderApp::new(tmp.path(), tmp.path(), id),
            Err(Error::Invalid(
                "only the dedicated worker bundle identifier is permitted"
            ))
        ));
    }
    Ok(())
}

#[test]
fn runner_is_staged_read_only_without_following_scripts() -> Test {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("brender_runner");
    fs::create_dir(&src)?;
    for name in ["__main__.py", "loop.py", "other.txt"] {
        fs::write(src.join(name), name)?;
    }
    assert_eq!(locate_runner(Some(tmp.path()))?, src.canonicalize()?);
    let entry = stage_runner(&src, &tmp.path().join("staged"))?;
    let folder = entry.parent().ok_or("missing parent")?;
    assert_eq!(folder.metadata()?.permissions().mode() & 0o777, 0o555);
    assert_eq!(fs::read_to_string(&entry)?, "__main__.py");
    assert_eq!(entry.metadata()?.permissions().mode() & 0o777, 0o444);
    assert!(!folder.join("other.txt").try_exists()?);
    fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    symlink(src.join("other.txt"), src.join("unexpected.py"))?;
    assert!(matches!(
        stage_runner(&src, &tmp.path().join("invalid")),
        Err(Error::Invalid("runner scripts must be regular files"))
    ));
    Ok(())
}

#[test]
fn metal_image_matches_protocol_four_vector() {
    let expected = "sha256:b417836c722732d675a2df731ccd8624858e29c77bd3bd969272e46d8013f235";
    assert_eq!(metal_image_digest("5.3.1", 4), expected);
    assert_eq!(metal_image_digest("5.3.2", 4), expected);
    assert_eq!(metal_image_digest("5.3.10", 4), expected);
    for unsupported in ["5.3.0", "5.4.0", "4.0.0", "5.03.1"] {
        assert_ne!(
            metal_image_digest(unsupported, 4),
            expected,
            "{unsupported}"
        );
    }
    assert_ne!(metal_image_digest("5.3.2", 5), expected);
}

#[test]
fn parse_blender_cli_version_enforces_supported_range() -> Test {
    for (output, expected) in [
        ("Blender 5.3.1\n\tbuild date: 2026-01-01\n", "5.3.1"),
        ("Blender 5.3.2\n", "5.3.2"),
        ("Warning: check\nBlender 5.3.10\r\n", "5.3.10"),
    ] {
        assert_eq!(parse_blender_cli_version(output)?.as_ref(), expected);
    }
    for rejected in [
        "Blender 5.3.0\n",
        "Blender 5.4.0\n",
        "Blender 5.3.2 Alpha\n",
        "Blender 5.03.1\n",
        "Blender 5.3.01\n",
        "no version line\n",
    ] {
        assert!(
            matches!(
                parse_blender_cli_version(rejected),
                Err(Error::Invalid(msg)) if msg.contains(">=5.3.1, <5.4.0")
            ),
            "{rejected}"
        );
    }
    Ok(())
}

struct Live(Child);
impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn child(marker: &str) -> io::Result<Live> {
    Command::new("/bin/sleep")
        .arg0(marker)
        .arg("30")
        .process_group(0)
        .spawn()
        .map(Live)
}

#[test]
fn orphan_with_all_proofs_is_terminated() -> Test {
    let tmp = tempfile::tempdir()?;
    let mut live = child("brender worker metal")?;
    let pool = "mac".parse()?;
    record_pid(tmp.path(), &pool, Pid::from_child(&live.0), &Ps)?;
    assert!(cleanup_orphan(
        tmp.path(),
        &pool,
        Duration::from_millis(100),
        &Ps
    )?);
    assert_eq!(live.0.wait()?.signal(), Some(15));
    assert!(!tmp.path().join("worker-mac.pid").try_exists()?);
    Ok(())
}

#[test]
fn broken_or_reused_identity_only_removes_the_record() -> Test {
    let tmp = tempfile::tempdir()?;
    let pool = "mac".parse()?;
    let path = tmp.path().join("worker-mac.pid");
    let mut live = child("brender worker metal")?;
    record_pid(tmp.path(), &pool, Pid::from_child(&live.0), &Ps)?;
    let good: Value = serde_json::from_slice(&fs::read(&path)?)?;
    let mut records = vec![live.0.id().to_string(), "broken".into()];
    for (field, value) in [
        ("pool_id", json!("other")),
        ("pgid", json!(1)),
        ("pid", json!(1)),
        ("marker", json!("other")),
        ("lstart", json!("reused")),
    ] {
        let mut bad = good.clone();
        *bad.get_mut(field).ok_or("missing record field")? = value;
        records.push(bad.to_string());
    }
    for data in records {
        fs::write(&path, data)?;
        assert!(!cleanup_orphan(tmp.path(), &pool, Duration::ZERO, &Ps)?);
        assert!(!path.try_exists()?);
        assert!(live.0.try_wait()?.is_none());
    }
    let mut other = child("brender worker metallic")?;
    let pid = other.0.id();
    let (start, _) = Ps
        .identity(Pid::from_child(&other.0))
        .ok_or("missing child")?;
    fs::write(&path,json!({"pid":pid,"pgid":pid,"lstart":start,"pool_id":"mac","marker":"brender worker metal"}).to_string())?;
    assert!(!cleanup_orphan(tmp.path(), &pool, Duration::ZERO, &Ps)?);
    assert!(other.0.try_wait()?.is_none());
    assert!(!path.try_exists()?);
    Ok(())
}

#[test]
fn own_pid_group_and_non_leader_never_reach_identity_check() -> Test {
    struct Probe(std::cell::Cell<bool>);
    impl ProcessIdentity for Probe {
        fn identity(&self, _: Pid) -> Option<(String, String)> {
            self.0.set(true);
            None
        }
    }
    let tmp = tempfile::tempdir()?;
    let pool = "mac".parse()?;
    let path = tmp.path().join("worker-mac.pid");
    let mut child = Live(
        Command::new("/bin/sleep")
            .arg0("brender worker metal")
            .arg("30")
            .spawn()?,
    );
    let probe = Probe(std::cell::Cell::new(false));
    for pid in [
        rustix::process::getpid(),
        rustix::process::getpgrp(),
        Pid::from_child(&child.0),
    ] {
        let pid = pid.as_raw_nonzero().get();
        fs::write(&path,json!({"pid":pid,"pgid":pid,"lstart":"start","pool_id":"mac","marker":"brender worker metal"}).to_string())?;
        assert!(!cleanup_orphan(tmp.path(), &pool, Duration::ZERO, &probe)?);
        assert!(!path.try_exists()?);
        assert!(!probe.0.get());
        assert!(child.0.try_wait()?.is_none());
    }
    fs::create_dir(&path)?;
    assert!(!cleanup_orphan(tmp.path(), &pool, Duration::ZERO, &probe)?);
    assert!(path.is_dir());
    Ok(())
}

#[test]
fn proven_group_loses_term_resistant_member_after_leader_exits() -> Test {
    use std::io::Read;
    let tmp = tempfile::tempdir()?;
    let pool = "mac".parse()?;
    let mut leader = child("brender worker metal")?;
    let pid = Pid::from_child(&leader.0);
    let mut peer = Live(
        Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; printf r; exec /bin/sleep 30"])
            .stdout(std::process::Stdio::piped())
            .process_group(pid.as_raw_nonzero().get())
            .spawn()?,
    );
    peer.0
        .stdout
        .take()
        .ok_or("missing ready pipe")?
        .read_exact(&mut [0; 1])?;
    record_pid(tmp.path(), &pool, pid, &Ps)?;
    assert!(cleanup_orphan(
        tmp.path(),
        &pool,
        Duration::from_millis(100),
        &Ps
    )?);
    assert_eq!(leader.0.wait()?.signal(), Some(15));
    assert_eq!(peer.0.wait()?.signal(), Some(9));
    Ok(())
}

#[test]
fn locate_runner_follows_symlinked_binary_before_cwd() -> Test {
    let tmp = tempfile::tempdir()?;
    let opt = tmp.path().join("opt/brender");
    let bin = tmp.path().join("bin");
    let empty_cwd = tmp.path().join("empty_cwd");
    let runner = opt.join("runtime/blender/brender_runner");
    fs::create_dir_all(&runner)?;
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&empty_cwd)?;
    for name in ["__main__.py", "loop.py"] {
        fs::write(runner.join(name), name)?;
    }
    let real_exe = opt.join("brender");
    fs::write(&real_exe, b"bin")?;
    let link_exe = bin.join("brender");
    symlink(&real_exe, &link_exe)?;
    assert_eq!(
        locate_runner_from_paths(&link_exe, &empty_cwd)?,
        runner.canonicalize()?
    );
    Ok(())
}

#[test]
fn pause_file_validation_and_presence_reject_non_regular_files() -> Test {
    let tmp = tempfile::tempdir()?;
    let absent = tmp.path().join("pause.flag");
    assert_eq!(validate_pause_file(&absent)?, std::path::absolute(&absent)?);
    assert!(!is_pause_file_present(&absent));
    fs::write(&absent, b"")?;
    assert_eq!(validate_pause_file(&absent)?, std::path::absolute(&absent)?);
    assert!(is_pause_file_present(&absent));

    let dir = tmp.path().join("pause_dir");
    fs::create_dir(&dir)?;
    let link = tmp.path().join("pause_link");
    symlink(&absent, &link)?;
    let dangling = tmp.path().join("dangling_link");
    symlink(tmp.path().join("never_created"), &dangling)?;
    let dangling_slash = std::path::PathBuf::from(format!("{}/", dangling.display()));
    let dir_slash = std::path::PathBuf::from(format!("{}/", dir.display()));
    let absent_dot =
        std::path::PathBuf::from(format!("{}/.", tmp.path().join("missing").display()));
    let flag_dot = std::path::PathBuf::from(format!("{}/.", absent.display()));
    let cur = tmp.path().join(".");
    let parent = tmp.path().join("..");
    for bad in [
        Path::new(""),
        Path::new("."),
        Path::new(".."),
        Path::new("/"),
        dir.as_path(),
        link.as_path(),
        dangling.as_path(),
        dangling_slash.as_path(),
        dir_slash.as_path(),
        absent_dot.as_path(),
        flag_dot.as_path(),
        cur.as_path(),
        parent.as_path(),
    ] {
        assert!(
            matches!(validate_pause_file(bad), Err(Error::Invalid(_))),
            "expected rejection for {}",
            bad.display()
        );
    }
    assert!(is_pause_file_present(&dir));
    assert!(is_pause_file_present(&link));
    Ok(())
}
