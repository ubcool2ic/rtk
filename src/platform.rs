//! Unified native platform layer for desktop integration.
//!
//! The same calls compile to native code on each target. An app compiled on
//! Linux is a native Linux program (`xdg-open`, `/proc`, `.desktop` autostart,
//! XDG directories); an app compiled on Windows is a native Windows program
//! (`ShellExecuteW`, registry `Run` key, Toolhelp32, `%APPDATA%`). **No Wine
//! or other compatibility layer is involved.**
//!
//! # Capability matrix
//!
//! | Feature          | Windows                         | Linux                                  |
//! |------------------|---------------------------------|----------------------------------------|
//! | `OpenPath`       | `ShellExecuteW`                 | `xdg-open`                             |
//! | `Notify`         | not supported yet               | `notify-send`, if found on `PATH`      |
//! | `Autostart`      | `HKCU\...\CurrentVersion\Run`   | `$XDG_CONFIG_HOME/autostart/*.desktop` |
//! | `ProcessList`    | Toolhelp32 snapshot             | `/proc`                                |
//! | `SingleInstance` | lock file in the temp directory | lock file in `$XDG_RUNTIME_DIR`/`/tmp` |
//! | `DarkMode`       | `AppsUseLightTheme` registry    | `gsettings` (GNOME-style desktops)     |
//! | `AppDirs`        | `%APPDATA%`, `%LOCALAPPDATA%`   | XDG base directories                   |
//!
//! Windows toast notifications need a registered application identity, so
//! [`supports`] reports `false` for them instead of pretending. On every other
//! operating system this module compiles, but all features are unsupported.
//!
//! A `true` from [`supports`] means that a backend exists. Individual calls can
//! still fail, for example when `xdg-open` is not installed.
//!
//! # Example
//!
//! ```no_run
//! use rtk::platform;
//!
//! # fn main() -> platform::Result<()> {
//! let Some(_guard) = platform::acquire_single_instance("my-app")? else {
//!     return Ok(()); // another instance is already running
//! };
//! platform::open_url("https://www.rust-lang.org")?;
//! # Ok(())
//! # }
//! ```
//!
//! # Raw escape hatch
//!
//! This module covers only a small common subset and does not restrict what an
//! app may do natively:
//!
//! * **Windows:** add the `windows` crate to your own `Cargo.toml` and call any
//!   Win32 or WinRT API from code gated with `#[cfg(windows)]`.
//! * **Linux:** read `/proc` and `/sys` directly, or talk to desktop services
//!   over D-Bus with a crate of your choice, from code gated with
//!   `#[cfg(target_os = "linux")]`.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// A platform capability that can be queried with [`supports`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    /// Opening files, directories and URLs with the default application.
    OpenPath,
    /// Showing desktop notifications.
    Notify,
    /// Starting the application when the user logs in.
    Autostart,
    /// Listing running processes.
    ProcessList,
    /// Advisory single-instance locking.
    SingleInstance,
    /// Detecting the desktop's dark mode preference.
    DarkMode,
    /// Locating per-application config, data and cache directories.
    AppDirs,
}

/// Returns whether this platform has a backend for the given feature.
///
/// On Linux, [`Feature::Notify`] depends on `notify-send` being on `PATH`. That
/// lookup runs once and is cached for the lifetime of the process.
pub fn supports(f: Feature) -> bool {
    match f {
        Feature::Notify => imp::notify_available(),
        Feature::OpenPath
        | Feature::Autostart
        | Feature::ProcessList
        | Feature::SingleInstance
        | Feature::DarkMode
        | Feature::AppDirs => cfg!(any(windows, target_os = "linux")),
    }
}

/// Error returned by the functions in this module.
#[derive(Debug)]
pub enum PlatformError {
    /// The operation is not available on this platform or system.
    Unsupported(&'static str),
    /// The operating system reported an error.
    Io(io::Error),
    /// An argument was rejected before any system call was made.
    InvalidInput(String),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::InvalidInput(why) => write!(f, "invalid input: {why}"),
        }
    }
}

impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Unsupported(_) | Self::InvalidInput(_) => None,
        }
    }
}

impl From<io::Error> for PlatformError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Result type used by this module.
pub type Result<T> = std::result::Result<T, PlatformError>;

/// Returns the operating system name: `"windows"`, `"linux"`, `"macos"` or
/// `"other"`.
pub fn os_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "other"
    }
}

/// Opens a file or directory with the user's default application.
///
/// The call does not wait for the application. On Linux only a failure to start
/// `xdg-open` is reported; errors it encounters later are not.
///
/// Opening an executable may run it, so do not pass untrusted paths.
///
/// # Errors
///
/// Returns [`PlatformError::InvalidInput`] if the path does not exist,
/// [`PlatformError::Io`] if launching fails, and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn open_path(path: &Path) -> Result<()> {
    if !path.exists() {
        return Err(PlatformError::InvalidInput(format!(
            "path does not exist: {}",
            path.display()
        )));
    }
    // An absolute path can never be mistaken for a command-line option.
    let absolute = std::path::absolute(path)?;
    imp::open(absolute.as_os_str())
}

/// Opens a URL with the user's default browser or mail client.
///
/// Only `http`, `https` and `mailto` URLs are accepted, so that untrusted links
/// cannot reach local files or custom protocol handlers. URLs containing
/// whitespace, control characters or double quotes must be percent-encoded.
///
/// # Errors
///
/// Returns [`PlatformError::InvalidInput`] for rejected URLs,
/// [`PlatformError::Io`] if launching fails, and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn open_url(url: &str) -> Result<()> {
    check_url(url)?;
    imp::open(OsStr::new(url))
}

/// Shows a desktop notification.
///
/// On Linux this starts `notify-send` without a shell and does not wait for it.
///
/// # Errors
///
/// Returns [`PlatformError::Unsupported`] if `notify-send` is missing, and
/// always on Windows and other operating systems. Returns
/// [`PlatformError::Io`] if `notify-send` cannot be started.
pub fn notify(title: &str, body: &str) -> Result<()> {
    imp::notify(title, body)
}

/// Registers a program to start when the current user logs in.
///
/// An existing entry with the same name is replaced. `app_name` may contain only
/// ASCII letters, digits, `.`, `_` and `-`. `exe` must be an absolute path, such
/// as the one returned by [`std::env::current_exe`].
///
/// Windows documents a limit of 260 characters for the resulting command line;
/// this function does not enforce it.
///
/// # Errors
///
/// Returns [`PlatformError::InvalidInput`] if the name is invalid, if `exe` is
/// relative or not valid Unicode, or if `exe` or an argument contains control
/// characters. Returns [`PlatformError::Io`] if the entry cannot be written and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn autostart_set(app_name: &str, exe: &Path, args: &[&str]) -> Result<()> {
    check_app_name(app_name)?;
    let exe = check_command(exe, args)?;
    imp::autostart_set(app_name, exe, args)
}

/// Removes an autostart entry. A missing entry is not an error.
///
/// # Errors
///
/// Returns [`PlatformError::InvalidInput`] for an invalid name,
/// [`PlatformError::Io`] if the entry cannot be removed, and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn autostart_remove(app_name: &str) -> Result<()> {
    check_app_name(app_name)?;
    imp::autostart_remove(app_name)
}

/// Returns whether an autostart entry with this name exists.
///
/// Only existence is checked. An entry that the user disabled through system
/// settings can still be reported as enabled.
///
/// # Errors
///
/// Returns [`PlatformError::InvalidInput`] for an invalid name,
/// [`PlatformError::Io`] if the state cannot be read, and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn autostart_enabled(app_name: &str) -> Result<bool> {
    check_app_name(app_name)?;
    imp::autostart_enabled(app_name)
}

/// A running process, as returned by [`list_processes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Process identifier.
    pub pid: u32,
    /// Short process name.
    ///
    /// On Windows this is the executable file name. On Linux it is the contents
    /// of `/proc/<pid>/comm`, which the kernel limits to 15 bytes for ordinary
    /// processes.
    pub name: String,
}

/// Lists running processes, sorted by process identifier.
///
/// The result is a snapshot: processes may start or exit at any time. Entries
/// that vanish or cannot be read during the scan are skipped.
///
/// # Errors
///
/// Returns [`PlatformError::Io`] if the process list cannot be read and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn list_processes() -> Result<Vec<ProcessInfo>> {
    let mut processes = imp::list_processes()?;
    processes.sort_by_key(|process| process.pid);
    Ok(processes)
}

/// Holds the single-instance lock until it is dropped.
///
/// Created by [`acquire_single_instance`]. Dropping the guard removes the lock
/// file if it still contains this process's identifier.
#[derive(Debug)]
#[must_use = "the lock is released as soon as the guard is dropped"]
pub struct SingleInstanceGuard {
    path: PathBuf,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        // Best effort: errors cannot be reported from a destructor.
        if let Ok(Some(pid)) = read_lock_pid(&self.path) {
            if pid == std::process::id() {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Tries to become the only running instance of an application.
///
/// Returns `Ok(None)` if another live process, or this one, already holds the
/// lock. Keep the returned guard alive for as long as the application runs.
///
/// The lock is a file named `<app_name>.lock` containing the owner's process
/// identifier. It is stored in `$XDG_RUNTIME_DIR` (or `/tmp`) on Linux and in
/// the user's temporary directory on Windows. A lock left behind by a crashed
/// process is detected and replaced.
///
/// # Caveats
///
/// This lock is **advisory** and must not be used for security or to protect
/// data integrity:
///
/// * Checking for a stale lock and replacing it is not atomic. Processes that
///   start at nearly the same moment can, in rare cases, both acquire the lock.
/// * If the system reuses a crashed owner's process identifier, the stale lock
///   looks alive until that process exits.
/// * In the `/tmp` fallback, the lock name is shared between all users.
///
/// # Errors
///
/// Returns [`PlatformError::InvalidInput`] for an invalid name,
/// [`PlatformError::Io`] if the lock file cannot be accessed, and
/// [`PlatformError::Unsupported`] on other operating systems.
pub fn acquire_single_instance(app_name: &str) -> Result<Option<SingleInstanceGuard>> {
    check_app_name(app_name)?;
    let dir = imp::lock_dir().ok_or(PlatformError::Unsupported(
        "single-instance locks are not available on this platform",
    ))?;
    let path = dir.join(format!("{app_name}.lock"));

    if try_create_lock(&path)? {
        return Ok(Some(SingleInstanceGuard { path }));
    }
    if read_lock_pid(&path)?.is_some_and(imp::process_alive) {
        return Ok(None);
    }
    remove_file_if_present(&path)?;
    if try_create_lock(&path)? {
        Ok(Some(SingleInstanceGuard { path }))
    } else {
        // Another process replaced the stale lock first.
        Ok(None)
    }
}

/// Returns whether the desktop prefers dark mode, or `None` if unknown.
///
/// On Linux this runs `gsettings` and waits for it, so call it at startup or
/// occasionally rather than once per frame.
pub fn dark_mode() -> Option<bool> {
    imp::dark_mode()
}

/// Returns the directory for an application's configuration files.
///
/// This is `$XDG_CONFIG_HOME/<app>` or `~/.config/<app>` on Linux and
/// `%APPDATA%\<app>` on Windows. The directory is **not** created.
///
/// Returns `None` if the name is invalid, the required environment variables are
/// missing, or the platform is unsupported.
pub fn config_dir(app: &str) -> Option<PathBuf> {
    if valid_app_name(app) {
        imp::config_dir(app)
    } else {
        None
    }
}

/// Returns the directory for an application's persistent data.
///
/// This is `$XDG_DATA_HOME/<app>` or `~/.local/share/<app>` on Linux and
/// `%APPDATA%\<app>` on Windows, where it equals [`config_dir`]. The directory
/// is **not** created.
///
/// Returns `None` under the same conditions as [`config_dir`].
pub fn data_dir(app: &str) -> Option<PathBuf> {
    if valid_app_name(app) {
        imp::data_dir(app)
    } else {
        None
    }
}

/// Returns the directory for an application's disposable cache files.
///
/// This is `$XDG_CACHE_HOME/<app>` or `~/.cache/<app>` on Linux and
/// `%LOCALAPPDATA%\<app>\Cache` on Windows. The directory is **not** created.
///
/// Returns `None` under the same conditions as [`config_dir`].
pub fn cache_dir(app: &str) -> Option<PathBuf> {
    if valid_app_name(app) {
        imp::cache_dir(app)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Accepts `[A-Za-z0-9._-]+`, except names made only of dots (`.` and `..`
/// would otherwise allow path traversal).
fn valid_app_name(name: &str) -> bool {
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && name.bytes().any(|b| b != b'.')
}

fn check_app_name(name: &str) -> Result<()> {
    if valid_app_name(name) {
        Ok(())
    } else {
        Err(PlatformError::InvalidInput(format!(
            "invalid application name {name:?}: use only A-Z, a-z, 0-9, '.', '_' and '-'"
        )))
    }
}

fn check_url(url: &str) -> Result<()> {
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '"')
    {
        return Err(PlatformError::InvalidInput(
            "URL contains characters that must be percent-encoded".to_owned(),
        ));
    }
    let Some((scheme, rest)) = url.split_once(':') else {
        return Err(PlatformError::InvalidInput("URL has no scheme".to_owned()));
    };
    let complete = if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") {
        rest.strip_prefix("//").is_some_and(|r| !r.is_empty())
    } else if scheme.eq_ignore_ascii_case("mailto") {
        !rest.is_empty()
    } else {
        return Err(PlatformError::InvalidInput(format!(
            "URL scheme {scheme:?} is not allowed: use http, https or mailto"
        )));
    };
    if complete {
        Ok(())
    } else {
        Err(PlatformError::InvalidInput("URL is incomplete".to_owned()))
    }
}

/// Validates an autostart command and returns the executable as a string.
fn check_command<'a>(exe: &'a Path, args: &[&str]) -> Result<&'a str> {
    if !exe.is_absolute() {
        return Err(PlatformError::InvalidInput(format!(
            "executable path must be absolute: {}",
            exe.display()
        )));
    }
    let Some(exe) = exe.to_str() else {
        return Err(PlatformError::InvalidInput(
            "executable path is not valid Unicode".to_owned(),
        ));
    };
    // Newlines could inject extra desktop-entry keys; NUL would truncate
    // registry strings.
    let has_control = |s: &str| s.chars().any(char::is_control);
    if has_control(exe) || args.iter().any(|arg| has_control(arg)) {
        return Err(PlatformError::InvalidInput(
            "command contains control characters".to_owned(),
        ));
    }
    Ok(exe)
}

/// Creates the lock file; returns `false` if it already exists.
fn try_create_lock(path: &Path) -> io::Result<bool> {
    let mut file = match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(false),
        Err(err) => return Err(err),
    };
    if let Err(err) = file.write_all(std::process::id().to_string().as_bytes()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err);
    }
    Ok(true)
}

/// Reads the owner of a lock file; `None` if it is missing or unparseable.
fn read_lock_pid(path: &Path) -> io::Result<Option<u32>> {
    match fs::read(path) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).trim().parse().ok()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Builds the value of a desktop-entry `Exec` key.
///
/// Two escaping layers apply. Inside double quotes, `"`, `` ` ``, `$` and `\`
/// need a backslash; every backslash is then doubled because the value is also
/// a desktop-entry string. A literal `%` is written as `%%`, since a single one
/// starts a field code.
#[cfg(any(target_os = "linux", test))]
fn desktop_exec_line(exe: &str, args: &[&str]) -> String {
    let mut line = String::new();
    for part in std::iter::once(&exe).chain(args) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push('"');
        for c in part.chars() {
            match c {
                '"' | '`' | '$' => {
                    line.push_str(r"\\");
                    line.push(c);
                }
                '\\' => line.push_str(r"\\\\"),
                '%' => line.push_str("%%"),
                _ => line.push(c),
            }
        }
        line.push('"');
    }
    line
}

/// Parses the output of `gsettings get ... color-scheme`.
#[cfg(any(target_os = "linux", test))]
fn parse_color_scheme(output: &str) -> Option<bool> {
    match output.trim().trim_matches('\'') {
        "prefer-dark" => Some(true),
        "prefer-light" => Some(false),
        _ => None,
    }
}

/// Builds a Windows command line that `CommandLineToArgvW` splits back into the
/// same arguments. The executable is always quoted.
#[cfg(any(windows, test))]
fn windows_command_line(exe: &str, args: &[&str]) -> String {
    let mut line = String::new();
    push_windows_quoted(&mut line, exe);
    for arg in args {
        line.push(' ');
        if arg.is_empty() || arg.contains(|c: char| c.is_whitespace() || c == '"') {
            push_windows_quoted(&mut line, arg);
        } else {
            line.push_str(arg);
        }
    }
    line
}

/// Appends a quoted argument, doubling backslashes that precede a quote.
#[cfg(any(windows, test))]
fn push_windows_quoted(line: &mut String, arg: &str) {
    let mut backslashes = 0;
    line.push('"');
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                line.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        line.push(c);
    }
    line.extend(std::iter::repeat_n('\\', backslashes));
    line.push('"');
}

// ---------------------------------------------------------------------------
// Linux backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod imp {
    use super::{PlatformError, ProcessInfo, Result};
    use std::env;
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;
    use std::thread;

    /// Starts a helper program without waiting for it to finish.
    fn spawn_detached(command: &mut Command) -> Result<()> {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Reap the child in the background so that it does not stay a zombie.
        // If no thread can be created, the helper still runs normally.
        let _ = thread::Builder::new()
            .name("rtk-reaper".to_owned())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
    }

    pub(super) fn open(target: &OsStr) -> Result<()> {
        spawn_detached(Command::new("xdg-open").arg(target))
    }

    fn is_executable(path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    pub(super) fn notify_available() -> bool {
        static AVAILABLE: OnceLock<bool> = OnceLock::new();
        *AVAILABLE.get_or_init(|| {
            env::var_os("PATH").is_some_and(|paths| {
                env::split_paths(&paths).any(|dir| is_executable(&dir.join("notify-send")))
            })
        })
    }

    pub(super) fn notify(title: &str, body: &str) -> Result<()> {
        if !notify_available() {
            return Err(PlatformError::Unsupported(
                "notify-send was not found on PATH",
            ));
        }
        // `--` keeps titles that start with a dash from being read as options.
        spawn_detached(Command::new("notify-send").args(["--app-name=rtk", "--", title, body]))
    }

    /// Reads an environment variable holding an absolute path. The XDG
    /// specification requires relative values to be ignored.
    fn env_dir(var: &str) -> Option<PathBuf> {
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    fn xdg_dir(var: &str, home_fallback: &str) -> Option<PathBuf> {
        env_dir(var).or_else(|| env_dir("HOME").map(|home| home.join(home_fallback)))
    }

    fn config_home() -> Option<PathBuf> {
        xdg_dir("XDG_CONFIG_HOME", ".config")
    }

    pub(super) fn config_dir(app: &str) -> Option<PathBuf> {
        config_home().map(|dir| dir.join(app))
    }

    pub(super) fn data_dir(app: &str) -> Option<PathBuf> {
        xdg_dir("XDG_DATA_HOME", ".local/share").map(|dir| dir.join(app))
    }

    pub(super) fn cache_dir(app: &str) -> Option<PathBuf> {
        xdg_dir("XDG_CACHE_HOME", ".cache").map(|dir| dir.join(app))
    }

    fn autostart_dir() -> Result<PathBuf> {
        let config = config_home().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "neither XDG_CONFIG_HOME nor HOME is set to an absolute path",
            )
        })?;
        Ok(config.join("autostart"))
    }

    fn autostart_file(app_name: &str) -> Result<PathBuf> {
        Ok(autostart_dir()?.join(format!("{app_name}.desktop")))
    }

    pub(super) fn autostart_set(app_name: &str, exe: &str, args: &[&str]) -> Result<()> {
        let exec = super::desktop_exec_line(exe, args);
        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name={app_name}\n\
             Exec={exec}\n\
             X-GNOME-Autostart-enabled=true\n"
        );
        fs::create_dir_all(autostart_dir()?)?;
        fs::write(autostart_file(app_name)?, entry)?;
        Ok(())
    }

    pub(super) fn autostart_remove(app_name: &str) -> Result<()> {
        super::remove_file_if_present(&autostart_file(app_name)?)?;
        Ok(())
    }

    pub(super) fn autostart_enabled(app_name: &str) -> Result<bool> {
        Ok(autostart_file(app_name)?.try_exists()?)
    }

    pub(super) fn list_processes() -> Result<Vec<ProcessInfo>> {
        let processes = fs::read_dir("/proc")?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let pid = entry.file_name().to_str()?.parse().ok()?;
                let comm = fs::read(entry.path().join("comm")).ok()?;
                let name = String::from_utf8_lossy(&comm).trim().to_owned();
                Some(ProcessInfo { pid, name })
            })
            .collect();
        Ok(processes)
    }

    pub(super) fn lock_dir() -> Option<PathBuf> {
        Some(env_dir("XDG_RUNTIME_DIR").unwrap_or_else(|| PathBuf::from("/tmp")))
    }

    pub(super) fn process_alive(pid: u32) -> bool {
        Path::new("/proc").join(pid.to_string()).exists()
    }

    fn gsettings(key: &str) -> Option<String> {
        let output = Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", key])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    pub(super) fn dark_mode() -> Option<bool> {
        gsettings("color-scheme")
            .and_then(|scheme| super::parse_color_scheme(&scheme))
            .or_else(|| {
                gsettings("gtk-theme").map(|theme| theme.to_ascii_lowercase().contains("-dark"))
            })
    }
}

// ---------------------------------------------------------------------------
// Windows backend
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::{PlatformError, ProcessInfo, Result};
    use std::env;
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use windows::core::{w, HRESULT, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_SUCCESS,
        HANDLE, WIN32_ERROR,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SAM_FLAGS, REG_SZ,
        REG_VALUE_TYPE,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    const PERSONALIZE_KEY: PCWSTR =
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");

    /// Converts a string to NUL-terminated UTF-16.
    fn wide(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn win32_error(code: WIN32_ERROR) -> io::Error {
        io::Error::from_raw_os_error(code.0 as i32)
    }

    fn core_error(err: &windows::core::Error) -> io::Error {
        io::Error::from_raw_os_error(err.code().0)
    }

    fn is_win32_error(err: &windows::core::Error, code: WIN32_ERROR) -> bool {
        err.code() == HRESULT::from_win32(code.0)
    }

    /// Owned kernel handle, closed on drop.
    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by a successful API call and is
            // owned exclusively by this value, so it is closed exactly once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    /// Owned registry key below `HKEY_CURRENT_USER`, closed on drop.
    struct RegKey(HKEY);

    impl RegKey {
        /// Opens a key; returns `None` if it does not exist.
        fn open(path: PCWSTR, access: REG_SAM_FLAGS) -> io::Result<Option<Self>> {
            let mut key = HKEY::default();
            // SAFETY: `path` is a static NUL-terminated string and `key` is a
            // valid output location for the duration of the call. The options
            // argument is left at its default of zero.
            let status = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    path,
                    Default::default(),
                    access,
                    &mut key,
                )
            };
            if status == ERROR_SUCCESS {
                Ok(Some(Self(key)))
            } else if status == ERROR_FILE_NOT_FOUND {
                Ok(None)
            } else {
                Err(win32_error(status))
            }
        }
    }

    impl Drop for RegKey {
        fn drop(&mut self) {
            // SAFETY: the key was opened successfully and is owned exclusively
            // by this value, so it is closed exactly once.
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }

    pub(super) fn open(target: &OsStr) -> Result<()> {
        let target = wide(target);
        // SAFETY: all string arguments are NUL-terminated and outlive the call;
        // null parameters and directory are documented as valid.
        let instance = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(target.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = instance.0 as isize;
        if code > 32 {
            Ok(())
        } else {
            Err(PlatformError::Io(io::Error::other(format!(
                "ShellExecuteW failed with code {code}"
            ))))
        }
    }

    pub(super) fn notify_available() -> bool {
        false
    }

    pub(super) fn notify(_title: &str, _body: &str) -> Result<()> {
        Err(PlatformError::Unsupported(
            "Windows toast notifications require an application identity",
        ))
    }

    pub(super) fn autostart_set(app_name: &str, exe: &str, args: &[&str]) -> Result<()> {
        let key = RegKey::open(RUN_KEY, KEY_SET_VALUE)?
            .ok_or_else(|| win32_error(ERROR_FILE_NOT_FOUND))?;
        let name = wide(OsStr::new(app_name));
        let command = super::windows_command_line(exe, args);
        let data: Vec<u8> = wide(OsStr::new(&command))
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        // SAFETY: the key is open with KEY_SET_VALUE, `name` is NUL-terminated,
        // and `data` is a NUL-terminated UTF-16 string as REG_SZ requires. The
        // reserved argument is left at its default of zero.
        let status = unsafe {
            RegSetValueExW(
                key.0,
                PCWSTR(name.as_ptr()),
                Default::default(),
                REG_SZ,
                Some(&data),
            )
        };
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(win32_error(status).into())
        }
    }

    pub(super) fn autostart_remove(app_name: &str) -> Result<()> {
        let Some(key) = RegKey::open(RUN_KEY, KEY_SET_VALUE)? else {
            return Ok(());
        };
        let name = wide(OsStr::new(app_name));
        // SAFETY: the key is open with KEY_SET_VALUE and `name` is a
        // NUL-terminated string that outlives the call.
        let status = unsafe { RegDeleteValueW(key.0, PCWSTR(name.as_ptr())) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(win32_error(status).into())
        }
    }

    pub(super) fn autostart_enabled(app_name: &str) -> Result<bool> {
        let Some(key) = RegKey::open(RUN_KEY, KEY_READ)? else {
            return Ok(false);
        };
        let name = wide(OsStr::new(app_name));
        // SAFETY: the key is open with KEY_READ and `name` is NUL-terminated.
        // Without output pointers the call only checks that the value exists.
        let status =
            unsafe { RegQueryValueExW(key.0, PCWSTR(name.as_ptr()), None, None, None, None) };
        if status == ERROR_SUCCESS {
            Ok(true)
        } else if status == ERROR_FILE_NOT_FOUND {
            Ok(false)
        } else {
            Err(win32_error(status).into())
        }
    }

    pub(super) fn list_processes() -> Result<Vec<ProcessInfo>> {
        // SAFETY: the call takes no pointers; the returned handle is owned by
        // the `Handle` wrapper.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map(Handle)
            .map_err(|err| core_error(&err))?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut processes = Vec::new();
        // SAFETY: the snapshot handle is open and `entry` is a valid structure
        // with `dwSize` initialised.
        let mut step = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        loop {
            match step {
                Ok(()) => {}
                Err(err) if is_win32_error(&err, ERROR_NO_MORE_FILES) => break,
                Err(err) => return Err(core_error(&err).into()),
            }
            let raw = &entry.szExeFile;
            let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
            processes.push(ProcessInfo {
                pid: entry.th32ProcessID,
                name: String::from_utf16_lossy(&raw[..len]),
            });
            // SAFETY: as for `Process32FirstW` above.
            step = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        Ok(processes)
    }

    pub(super) fn lock_dir() -> Option<PathBuf> {
        Some(env::temp_dir())
    }

    pub(super) fn process_alive(pid: u32) -> bool {
        // SAFETY: the call takes no pointers; a returned handle is owned by the
        // `Handle` wrapper.
        match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(handle) => {
                drop(Handle(handle));
                true
            }
            // The process exists, but we may not query it.
            Err(err) => is_win32_error(&err, ERROR_ACCESS_DENIED),
        }
    }

    pub(super) fn dark_mode() -> Option<bool> {
        let key = RegKey::open(PERSONALIZE_KEY, KEY_READ).ok()??;
        let mut kind = REG_VALUE_TYPE::default();
        let mut data = [0u8; 4];
        let mut len = data.len() as u32;
        // SAFETY: the key is open with KEY_READ, all output pointers are valid
        // for the duration of the call, and `len` is the size of `data`.
        let status = unsafe {
            RegQueryValueExW(
                key.0,
                w!("AppsUseLightTheme"),
                None,
                Some(&mut kind),
                Some(data.as_mut_ptr()),
                Some(&mut len),
            )
        };
        if status == ERROR_SUCCESS && kind == REG_DWORD && len == 4 {
            Some(u32::from_le_bytes(data) == 0)
        } else {
            None
        }
    }

    fn env_dir(var: &str) -> Option<PathBuf> {
        env::var_os(var)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    pub(super) fn config_dir(app: &str) -> Option<PathBuf> {
        env_dir("APPDATA").map(|dir| dir.join(app))
    }

    pub(super) fn data_dir(app: &str) -> Option<PathBuf> {
        config_dir(app)
    }

    pub(super) fn cache_dir(app: &str) -> Option<PathBuf> {
        env_dir("LOCALAPPDATA").map(|dir| dir.join(app).join("Cache"))
    }
}

// ---------------------------------------------------------------------------
// Fallback for all other operating systems
// ---------------------------------------------------------------------------

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::{PlatformError, ProcessInfo, Result};
    use std::ffi::OsStr;
    use std::path::PathBuf;

    fn unsupported<T>() -> Result<T> {
        Err(PlatformError::Unsupported(
            "rtk has no native backend for this operating system",
        ))
    }

    pub(super) fn open(_target: &OsStr) -> Result<()> {
        unsupported()
    }

    pub(super) fn notify_available() -> bool {
        false
    }

    pub(super) fn notify(_title: &str, _body: &str) -> Result<()> {
        unsupported()
    }

    pub(super) fn autostart_set(_app_name: &str, _exe: &str, _args: &[&str]) -> Result<()> {
        unsupported()
    }

    pub(super) fn autostart_remove(_app_name: &str) -> Result<()> {
        unsupported()
    }

    pub(super) fn autostart_enabled(_app_name: &str) -> Result<bool> {
        unsupported()
    }

    pub(super) fn list_processes() -> Result<Vec<ProcessInfo>> {
        unsupported()
    }

    pub(super) fn lock_dir() -> Option<PathBuf> {
        None
    }

    pub(super) fn process_alive(_pid: u32) -> bool {
        false
    }

    pub(super) fn dark_mode() -> Option<bool> {
        None
    }

    pub(super) fn config_dir(_app: &str) -> Option<PathBuf> {
        None
    }

    pub(super) fn data_dir(_app: &str) -> Option<PathBuf> {
        None
    }

    pub(super) fn cache_dir(_app: &str) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_name_validation() {
        for name in ["app", "My-App_2.0", "org.example.App", ".hidden"] {
            assert!(valid_app_name(name), "{name:?} should be accepted");
        }
        for name in [
            "", " ", "my app", "../x", "a/b", "a\\b", ".", "..", "a\nb", "é",
        ] {
            assert!(!valid_app_name(name), "{name:?} should be rejected");
        }
    }

    #[test]
    fn open_url_rejects_unsafe_input() {
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "example.com",
            "",
            "https:",
            "https://",
            "mailto:",
            "https://example.com/a b",
            "https://example.com/\"x",
        ] {
            assert!(
                matches!(open_url(url), Err(PlatformError::InvalidInput(_))),
                "{url:?} should be rejected"
            );
        }
    }

    #[test]
    fn check_url_accepts_allowed_schemes() {
        for url in [
            "http://example.com",
            "HTTPS://example.com/?q=1#top",
            "mailto:someone@example.com",
        ] {
            assert!(check_url(url).is_ok(), "{url:?} should be accepted");
        }
    }

    #[test]
    fn open_path_rejects_missing_path() {
        let path = std::env::temp_dir().join(format!("rtk-missing-{}", std::process::id()));
        assert!(matches!(
            open_path(&path),
            Err(PlatformError::InvalidInput(_))
        ));
    }

    #[test]
    fn autostart_rejects_invalid_input() {
        let exe = std::env::temp_dir().join("app");
        for result in [
            autostart_set("../x", &exe, &[]),
            autostart_set("rtk-test", Path::new("relative/app"), &[]),
            autostart_set("rtk-test", &exe, &["a\nHidden=true"]),
            autostart_remove("a/b"),
        ] {
            assert!(matches!(result, Err(PlatformError::InvalidInput(_))));
        }
    }

    #[test]
    fn app_dirs_reject_invalid_names() {
        for name in ["", "..", "../x", "a/b"] {
            assert_eq!(config_dir(name), None);
            assert_eq!(data_dir(name), None);
            assert_eq!(cache_dir(name), None);
        }
    }

    #[test]
    fn supports_matches_os_name() {
        let native = matches!(os_name(), "windows" | "linux");
        for feature in [
            Feature::OpenPath,
            Feature::Autostart,
            Feature::ProcessList,
            Feature::SingleInstance,
            Feature::DarkMode,
            Feature::AppDirs,
        ] {
            assert_eq!(supports(feature), native, "{feature:?}");
        }
        if os_name() != "linux" {
            assert!(!supports(Feature::Notify));
        }
    }

    #[test]
    fn desktop_exec_line_escapes_special_characters() {
        assert_eq!(desktop_exec_line("/usr/bin/app", &[]), r#""/usr/bin/app""#);
        assert_eq!(
            desktop_exec_line(
                "/opt/my app/bin",
                &["a\"b", "$HOME", "c\\d", "`x`", "50%", ""]
            ),
            r#""/opt/my app/bin" "a\\"b" "\\$HOME" "c\\\\d" "\\`x\\`" "50%%" """#
        );
    }

    #[test]
    fn windows_command_line_quotes_arguments() {
        assert_eq!(
            windows_command_line(
                r"C:\Program Files\app.exe",
                &["--min", "a b", r#"say "hi""#, r"dir x\", r"C:\y\", ""]
            ),
            r#""C:\Program Files\app.exe" --min "a b" "say \"hi\"" "dir x\\" C:\y\ """#
        );
        assert_eq!(
            windows_command_line("app", &[r#"a\"b"#]),
            r#""app" "a\\\"b""#
        );
    }

    #[test]
    fn color_scheme_parsing() {
        assert_eq!(parse_color_scheme("'prefer-dark'\n"), Some(true));
        assert_eq!(parse_color_scheme("'prefer-light'\n"), Some(false));
        assert_eq!(parse_color_scheme("'default'\n"), None);
        assert_eq!(parse_color_scheme(""), None);
    }

    #[test]
    fn io_errors_expose_their_source() {
        use std::error::Error;

        let err = PlatformError::from(io::Error::other("boom"));
        assert!(err.source().is_some());
        assert!(err.to_string().contains("boom"));
        assert!(PlatformError::Unsupported("x").source().is_none());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn process_list_is_sorted_and_contains_self() {
        let processes = list_processes().unwrap();
        assert!(processes.iter().any(|p| p.pid == std::process::id()));
        assert!(processes.windows(2).all(|pair| pair[0].pid <= pair[1].pid));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn single_instance_lock_cycle() {
        let app = format!("rtk-test-cycle-{}", std::process::id());
        let guard = acquire_single_instance(&app).unwrap();
        assert!(guard.is_some());
        assert!(acquire_single_instance(&app).unwrap().is_none());
        drop(guard);
        assert!(acquire_single_instance(&app).unwrap().is_some());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn single_instance_replaces_stale_lock() {
        let app = format!("rtk-test-stale-{}", std::process::id());
        let path = imp::lock_dir().unwrap().join(format!("{app}.lock"));
        fs::write(&path, "not a pid").unwrap();
        let guard = acquire_single_instance(&app).unwrap();
        assert!(guard.is_some());
        drop(guard);
        assert!(!path.exists());
    }
}
