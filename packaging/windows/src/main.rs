//! Windows distribution wrapper. The embedded BotTalk program is the unmodified
//! Cargo release build. Its CLI, current directory and stdio pass through.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::{self, Command},
    ptr,
};
use windows_sys::Win32::System::{
    Console::{CTRL_C_EVENT, SetConsoleCtrlHandler},
    JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    },
};

// Manifest produced at packaging time; filenames and hashes are part of the launcher.
// No instructions or paths are accepted from the appended data.
const CONTENTS: &str = include_str!(env!("BOTTALK_BUNDLE_MANIFEST"));

fn matches(path: &Path, len: u64, hash: &str) -> Result<bool> {
    let meta = match path.symlink_metadata() {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file(),
        "expected a regular file at {}",
        path.display()
    );
    if meta.len() != len {
        return Ok(false);
    }
    let mut sha = Sha256::new();
    io::copy(&mut File::open(path)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()) == hash)
}

fn unpack(dir: &Path, model: bool) -> Result<()> {
    let mut src = File::open(env::current_exe()?)?;
    let entries = CONTENTS.lines().map(|line| {
        let mut cols = line.splitn(3, ' ');
        let len = cols.next().unwrap().parse::<u64>().unwrap();
        (len, cols.next().unwrap(), cols.next().unwrap())
    });
    let total: u64 = entries.clone().map(|e| e.0).sum();
    let mut offset = src
        .metadata()?
        .len()
        .checked_sub(total)
        .context("incomplete BotTalk download")?;
    for (len, hash, name) in entries {
        let start = offset;
        offset += len;
        if name.starts_with("model/") && !model {
            continue;
        }
        let path = dir.join(name);
        if matches(&path, len, hash)? {
            continue;
        }
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        src.seek(SeekFrom::Start(start))?;
        let n = io::copy(&mut (&mut src).take(len), &mut temp)?;
        ensure!(
            n == len && matches(temp.path(), len, hash)?,
            "incomplete or damaged BotTalk download ({name})"
        );
        // Another instance may have finished first and already opened the DLL.
        if let Err(e) = temp.persist(&path)
            && !matches(&path, len, hash)?
        {
            return Err(e.error.into());
        }
    }
    Ok(())
}

// The actual server handles Ctrl+C and drains requests. Closing or terminating
// the launcher must not strand the server or keep its database locked.
unsafe extern "system" fn console(event: u32) -> i32 {
    i32::from(event == CTRL_C_EVENT)
}

fn job() -> io::Result<OwnedHandle> {
    // SAFETY: unnamed private job, with a non-inheritable owner handle.
    unsafe {
        let raw = CreateJobObjectW(ptr::null(), ptr::null());
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = OwnedHandle::from_raw_handle(raw);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(handle)
    }
}

fn run(job: &OwnedHandle, dir: &Path, args: &[OsString], model: bool) -> Result<i32> {
    let mut cmd = Command::new(dir.join("bottalk.exe"));
    cmd.args(args);
    if model {
        cmd.env("BOTTALK_MODEL_DIR", dir.join("model"));
    }
    let mut child = cmd.spawn().context("could not launch BotTalk")?;
    // SAFETY: job and child own both handles until the child exits.
    if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
        let err = io::Error::last_os_error();
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(1));
        }
        let _ = child.kill();
        let _ = child.wait();
        return Err(err.into());
    }
    Ok(child.wait()?.code().unwrap_or(1))
}

// Only inspect options that affect unpacking. Leave validation and all original
// arguments to the real CLI. A directory can itself be named "serve" or "mcp".
fn needs_model(args: &[OsString]) -> bool {
    let mut args = args.iter();
    let mut needed = false;
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--model-dir" | "--help" | "-h" | "--version" | "-V" => return false,
            flag if flag.starts_with("--model-dir=") => return false,
            flag if flag.starts_with("--") => {
                if !flag.contains('=') {
                    args.next();
                }
            }
            "serve" | "reembed" | "fetch-model" => needed = true,
            _ => return false,
        }
    }
    needed
}

fn start() -> Result<i32> {
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    let quick_start = args.is_empty();
    if quick_start {
        args.push("serve".into());
    }
    let uses_model = needs_model(&args);
    let mut custom_model = env::var_os("BOTTALK_MODEL_DIR").is_some();
    let mut data = env::var_os("BOTTALK_DATA_DIR");
    if uses_model && Path::new(".env").try_exists()? {
        for row in dotenvy::from_path_iter(".env")? {
            let Ok((key, value)) = row else {
                bail!("Could not load .env")
            };
            if key == "BOTTALK_MODEL_DIR" {
                custom_model = true;
            }
            if key == "BOTTALK_DATA_DIR" && data.is_none() {
                data = Some(value.into());
            }
        }
    }
    let model = uses_model && !custom_model;
    let id = format!("{:x}", Sha256::digest(CONTENTS));
    let base = PathBuf::from(env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is missing")?);
    ensure!(base.is_absolute(), "LOCALAPPDATA must be an absolute path");
    let dir = base
        .join("BotTalk")
        .join(format!("{}-{}", env!("CARGO_PKG_VERSION"), &id[..16]));
    unpack(&dir, model).with_context(|| format!("preparing {}", dir.display()))?;
    let owner = job()?;
    // SAFETY: a static callback with the console handler ABI.
    if unsafe { SetConsoleCtrlHandler(Some(console), 1) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if quick_start {
        let path = Path::new(data.as_deref().unwrap_or(OsStr::new("data")));
        if !path.try_exists()? || fs::read_dir(path)?.next().is_none() {
            let status = run(&owner, &dir, &["init".into()], false)?;
            if status != 0 {
                return Ok(status);
            }
        }
    }
    run(&owner, &dir, &args, model)
}

fn main() {
    match start() {
        Ok(code) => process::exit(code),
        Err(err) => {
            eprintln!("BotTalk startup failed: {err:#}");
            process::exit(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_model_only_for_commands_that_need_it() {
        let needs = |args: &[&str]| {
            needs_model(&args.iter().copied().map(OsString::from).collect::<Vec<_>>())
        };
        assert!(needs(&["serve", "--data-dir", "mcp"]));
        assert!(needs(&["--threads=2", "reembed"]));
        assert!(needs(&["fetch-model"]));
        assert!(!needs(&["--data-dir", "serve", "mcp"]));
        assert!(!needs(&["backup", "serve"]));
        assert!(!needs(&["serve", "--help"]));
        assert!(!needs(&["--model-dir", "models", "serve"]));
        assert!(!needs(&["serve", "--model-dir=models"]));
    }
}
