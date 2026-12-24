//! Finding the app and starting it, for programs that hand it work: the
//! browser extension's native host and the command line.

use crate::{Client, Endpoint};
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

/// The app's program, when it's installed with this one: in the same
/// folder, in the one above (Windows keeps the command line in `bin\`), in
/// Applications on a Mac, or on the PATH.
pub fn find_app() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "relay-app.exe"
    } else {
        "relay-app"
    };
    let own = std::env::current_exe().ok();
    // The command may be a link to the one inside the app.
    #[cfg(unix)]
    let own = own.map(|p| p.canonicalize().unwrap_or(p));
    let mut places = Vec::new();
    if let Some(dir) = own.as_deref().and_then(|p| p.parent()) {
        places.push(dir.to_owned());
        if dir.file_name().is_some_and(|n| n == "bin") {
            places.extend(dir.parent().map(PathBuf::from));
        }
    }
    if cfg!(target_os = "macos") {
        places.push("/Applications/Relay.app/Contents/MacOS".into());
    }
    // Where its installer for Windows puts it.
    if cfg!(windows) {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
            places.push(PathBuf::from(dir).join("Programs").join("Relay"));
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            // The command alone is on the path, in a folder within the app's.
            let app = dir.parent().filter(|_| dir.ends_with("bin"));
            let app = app.map(PathBuf::from);
            places.push(dir);
            places.extend(app);
        }
    }
    places
        .into_iter()
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// Start the app, with its window or (`background`) without, and wait until
/// it answers.
pub async fn start_app(endpoint: &Endpoint, background: bool) -> Result<Client, String> {
    let exe = find_app().ok_or("Can't find the Relay app on this computer.")?;
    let mut command = Command::new(&exe);
    if background {
        command.arg("--background");
    }
    // This program's output may be read by another (the browser): the app
    // mustn't write into it.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn_detached(&mut command).map_err(|e| format!("Can't start {}: {e}", exe.display()))?;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(c) = Client::connect(endpoint).await {
            return Ok(c);
        }
    }
    Err("The app was started but doesn't answer.".into())
}

/// Start the app so that it outlives this program: a browser ends the host
/// (and on Windows, can end everything it started) when it's done, and a
/// terminal ends its programs when it's closed.
#[cfg(unix)]
fn spawn_detached(command: &mut Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    command.process_group(0).spawn().map(drop)
}

#[cfg(windows)]
fn spawn_detached(command: &mut Command) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
    keep_own_output();
    // Leave the browser's job, if it lets us; otherwise start inside it.
    command
        .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .or_else(|_| command.creation_flags(flags).spawn())
        .map(drop)
}

/// Keep the handles of this program's input and output from being passed on.
/// Windows gives a new program every handle marked for it, not only its own
/// input and output, so the app would hold open the pipe this one writes
/// into: whoever reads it (`relay add … | more`, or the browser) would wait
/// until the app closes.
#[cfg(windows)]
fn keep_own_output() {
    use std::os::windows::io::{AsRawHandle, RawHandle};
    const HANDLE_FLAG_INHERIT: u32 = 1;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetHandleInformation(handle: RawHandle, mask: u32, flags: u32) -> i32;
    }
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: the handles are this program's own and open; a missing one
        // is null, which is refused.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// Let the app (process `pid`) come to the front, when this program, or
/// the one that started it, is there now. Only Windows needs it.
pub fn allow_foreground(pid: u32) {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn AllowSetForegroundWindow(pid: u32) -> i32;
        }
        // SAFETY: plain call; failure only means the window may not come
        // forward.
        unsafe {
            AllowSetForegroundWindow(pid);
        }
    }
    #[cfg(not(windows))]
    let _ = pid;
}
