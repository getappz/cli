use napi::{Env, Task, bindgen_prelude::AsyncTask};
use napi_derive::napi;
use std::{fs, io, path::Path};

#[cfg(target_os = "linux")]
fn mark_no_cow(directory: &Path) {
    use std::{mem::MaybeUninit, os::fd::AsRawFd};
    let Ok(file) = fs::File::open(directory) else { return };
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // Only btrfs databases opt out of copy-on-write, and only before database creation.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stat.as_mut_ptr()) } != 0 ||
        unsafe { stat.assume_init().f_type } != libc::BTRFS_SUPER_MAGIC { return; }
    let mut flags: libc::c_long = 0;
    const FS_NOCOW_FL: libc::c_long = 0x0080_0000;
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } == 0 && flags & FS_NOCOW_FL == 0 {
        flags |= FS_NOCOW_FL;
        unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_SETFLAGS, &flags) };
    }
}

#[napi(object)]
pub struct DirectoryIssue {
    pub path: String,
    pub tag: String,
    pub message: String,
    pub warning: bool,
}

fn issue(path: &str, error: io::Error, warning: bool) -> DirectoryIssue {
    use io::ErrorKind::*;
    DirectoryIssue {
        path: path.into(), message: error.to_string(), warning,
        tag: match error.kind() {
            PermissionDenied => "PermissionDenied", AlreadyExists => "AlreadyExists",
            NotFound => "NotFound", TimedOut => "TimedOut", _ => "Unknown",
        }.into(),
    }
}

pub struct PrepareDirectories { state: String, database: String, directories: Vec<String> }

impl Task for PrepareDirectories {
    type Output = Option<DirectoryIssue>;
    type JsValue = Option<DirectoryIssue>;
    fn compute(&mut self) -> napi::Result<Self::Output> {
        let state = Path::new(&self.state);
        if let Err(error) = fs::create_dir_all(state) { return Ok(Some(issue(&self.state,error,false))); }
        #[cfg(target_os = "linux")]
        if fs::metadata(&self.database).is_err_and(|e| e.kind() == io::ErrorKind::NotFound) { mark_no_cow(state); }
        for path in &self.directories {
            if let Err(error) = fs::create_dir_all(path) { return Ok(Some(issue(path,error,false))); }
        }
        #[cfg(unix)]
        let permission = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(state, fs::Permissions::from_mode(0o700))
        };
        #[cfg(windows)]
        let permission = fs::metadata(state).and_then(|stat| {
            let mut mode = stat.permissions();
            mode.set_readonly(false);
            fs::set_permissions(state, mode)
        });
        Ok(permission.err().map(|e| issue(&self.state,e,true)))
    }
    fn resolve(&mut self,_: Env,result: Self::Output) -> napi::Result<Self::JsValue> { Ok(result) }
}

#[napi]
pub fn prepare_server_directories(state: String, database: String, directories: Vec<String>) -> AsyncTask<PrepareDirectories> {
    AsyncTask::new(PrepareDirectories {state, database, directories})
}
