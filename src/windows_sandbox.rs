//! The sandbox on Windows, made of integrity levels. Every program has a level, and so has every
//! file. Windows refuses a program to change what has a higher level than its own, whoever the user
//! is. Ordinary files and programs are at "medium", so a program below that can change only what is
//! marked for it. This needs no administrator, and unlike with an AppContainer, the programs that
//! developers use work. The marks stay on the files: they mean nothing to ordinary programs.
//!
//! It cannot take the network away. Programs that heed the usual variables get a proxy that does not
//! exist, so that they fail and the user is asked, but others get through.
//!
//! A program starts with the level of the one that starts it. So a command is started by this
//! program itself, as a helper: once as it is, to hold on to some files and to start itself again
//! with less rights, and then to start the command.

use crate::git_dirs::{self, GitDirs, SETTINGS};
use crate::paths::PathExt;
use crate::sandbox::Access;
use anyhow::{bail, ensure, Context, Result};
use std::collections::HashSet;
use std::ffi::{c_void, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::{Mutex, OnceLock};

/// Programs of others that Windows runs at "low", such as parts of browsers. Commands that may not
/// change the project are there too.
const LOW: u32 = 0x1000;
/// Commands, and what they may change: above others that are low, so that these cannot.
const WORKS: u32 = 0x1100;
/// Commands that may use the network, and the downloads of package managers.
const INSTALLS: u32 = 0x1200;
/// Commands that may also read keys.
const KEYS: u32 = 0x1300;
const MEDIUM: u32 = 0x2000;

/// What a mark keeps away programs of a lower level from.
const NO_WRITE: u32 = 1;
const NO_READ: u32 = 2;

type Handle = *mut c_void;

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct StartupInfo {
    size: u32,
    texts: [*mut u16; 3],
    numbers: [u32; 7],
    flags: u32,
    show_window: u16,
    reserved_size: u16,
    reserved: *mut u8,
    handles: [Handle; 3],
}

#[repr(C)]
struct ProcessInformation {
    process: Handle,
    thread: Handle,
    process_id: u32,
    thread_id: u32,
}

#[repr(C)]
struct ExplicitAccess {
    permissions: u32,
    mode: u32,
    inheritance: u32,
    multiple: *mut c_void,
    operation: u32,
    form: u32,
    kind: u32,
    sid: *mut c_void,
}

/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`, of which only the flags are used.
#[repr(C)]
struct JobLimits {
    times: [i64; 2],
    flags: u32,
    rest: [u64; 15],
}

#[link(name = "advapi32")]
extern "system" {
    fn OpenProcessToken(process: Handle, access: u32, token: *mut Handle) -> i32;
    fn GetTokenInformation(
        token: Handle,
        class: u32,
        value: *mut c_void,
        size: u32,
        needed: *mut u32,
    ) -> i32;
    fn SetTokenInformation(token: Handle, class: u32, value: *const c_void, size: u32) -> i32;
    fn CreateRestrictedToken(
        token: Handle,
        flags: u32,
        disable_count: u32,
        disable: *const c_void,
        delete_count: u32,
        delete: *const c_void,
        restrict_count: u32,
        restrict: *const c_void,
        new: *mut Handle,
    ) -> i32;
    fn CreateProcessAsUserW(
        token: Handle,
        application: *const u16,
        command: *mut u16,
        process_security: *const c_void,
        thread_security: *const c_void,
        inherit: i32,
        flags: u32,
        environment: *const c_void,
        directory: *const u16,
        startup: *const StartupInfo,
        information: *mut ProcessInformation,
    ) -> i32;
    fn SetEntriesInAclW(
        count: u32,
        entries: *const ExplicitAccess,
        old: *const c_void,
        new: *mut *mut c_void,
    ) -> u32;
    fn GetLengthSid(sid: *const c_void) -> u32;
    fn GetSidSubAuthorityCount(sid: *const c_void) -> *const u8;
    fn GetSidSubAuthority(sid: *const c_void, index: u32) -> *const u32;
    fn InitializeAcl(acl: *mut c_void, size: u32, revision: u32) -> i32;
    fn AddMandatoryAce(
        acl: *mut c_void,
        revision: u32,
        flags: u32,
        policy: u32,
        label: *const c_void,
    ) -> i32;
    fn GetAce(acl: *const c_void, index: u32, ace: *mut *const u8) -> i32;
    fn InitializeSecurityDescriptor(descriptor: *mut c_void, revision: u32) -> i32;
    fn SetSecurityDescriptorSacl(
        descriptor: *mut c_void,
        present: i32,
        acl: *const c_void,
        defaulted: i32,
    ) -> i32;
    fn GetSecurityDescriptorSacl(
        descriptor: *const c_void,
        present: *mut i32,
        acl: *mut *const c_void,
        defaulted: *mut i32,
    ) -> i32;
    fn GetKernelObjectSecurity(
        object: Handle,
        what: u32,
        descriptor: *mut c_void,
        size: u32,
        needed: *mut u32,
    ) -> i32;
    fn SetKernelObjectSecurity(object: Handle, what: u32, descriptor: *const c_void) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> Handle;
    fn GetCommandLineW() -> *const u16;
    fn GetStdHandle(which: u32) -> Handle;
    fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
    fn GetExitCodeProcess(process: Handle, code: *mut u32) -> i32;
    fn TerminateProcess(process: Handle, code: u32) -> i32;
    fn ResumeThread(thread: Handle) -> u32;
    fn CreateJobObjectW(security: *const c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: u32, value: *const c_void, size: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
}

const LABEL: u32 = 0x10;

fn worked(result: i32, what: &'static str) -> Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error()).context(what);
    }
    Ok(())
}

/// `S-1-16-<level>`, as it is in memory.
fn sid_of(level: u32) -> [u32; 3] {
    [0x0000_0101, 0x1000_0000, level]
}

/// The last number of a SID.
///
/// # Safety
/// It has to be a valid one.
unsafe fn level_in(sid: *const c_void) -> u32 {
    let count = *GetSidSubAuthorityCount(sid);
    *GetSidSubAuthority(sid, u32::from(count).saturating_sub(1))
}

// ---- Marks on files ----

/// The mark of a file: its level, what it keeps away, and whether it only has it from its folder.
#[derive(Debug, PartialEq, Clone, Copy)]
struct Mark {
    level: u32,
    policy: u32,
    is_inherited: bool,
    /// For a folder with keys: what will be in it gets the mark of keys, and not its own.
    holds_keys: bool,
}

/// Commands can see the names in a folder with keys, but no command can put anything there. It
/// needs a higher mark than the keys for that, as some commands may read those.
const FOLDER_OF_KEYS: Mark = Mark {
    level: MEDIUM,
    policy: NO_WRITE,
    is_inherited: false,
    holds_keys: true,
};

/// Opens a file or folder for its mark, and not what a link leads to. As long as a folder is open
/// this way, it cannot be moved away and replaced.
fn open_for_mark(path: &Path, is_dir: bool) -> io::Result<File> {
    const READ_CONTROL: u32 = 0x2_0000;
    const WRITE_OWNER: u32 = 0x8_0000;
    const LIST: u32 = 1;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let mut how = OpenOptions::new();
    how.access_mode(READ_CONTROL | WRITE_OWNER | if is_dir { LIST } else { 0 })
        .share_mode(if is_dir { 3 } else { 7 })
        .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT);
    how.open(path)
}

fn mark_of(file: &File) -> Option<Mark> {
    let mut buffer = [0u64; 128];
    let mut needed = 0;
    // SAFETY: Windows writes at most as many bytes as the buffer has. What is read is in there.
    unsafe {
        let handle = file.as_raw_handle() as Handle;
        let size = std::mem::size_of_val(&buffer) as u32;
        let to = buffer.as_mut_ptr().cast();
        if GetKernelObjectSecurity(handle, LABEL, to, size, &mut needed) == 0 {
            return None;
        }
        let (mut present, mut defaulted, mut acl) = (0, 0, null());
        GetSecurityDescriptorSacl(to, &mut present, &mut acl, &mut defaulted);
        let mut entry = null();
        if present == 0 || acl.is_null() || GetAce(acl, 0, &mut entry) == 0 {
            return None;
        }
        let mut second = null();
        let has_second = GetAce(acl, 1, &mut second) != 0;
        // Its kind, flags and size, what it keeps away, and the level as a SID.
        Some(Mark {
            level: level_in(entry.add(8).cast()),
            policy: entry.add(4).cast::<u32>().read_unaligned(),
            is_inherited: *entry.add(1) & 0x10 != 0,
            holds_keys: has_second && level_in(second.add(8).cast()) == KEYS,
        })
    }
}

fn set_mark(file: &File, mark: Mark, is_dir: bool) -> io::Result<()> {
    const ONLY_FOR_NEW: u32 = 0x8;
    let (sid, keys) = (sid_of(mark.level), sid_of(KEYS));
    let (mut acl, mut descriptor) = ([0u64; 16], [0u64; 8]);
    let for_new = if is_dir && !mark.holds_keys { 3 } else { 0 };
    let flags = for_new | if mark.is_inherited { 0x10 } else { 0 };
    let keys_flags = 3 | ONLY_FOR_NEW;
    // SAFETY: the buffers are larger than what is made in them, and live until the end.
    let done = unsafe {
        let acl = acl.as_mut_ptr().cast();
        let descriptor = descriptor.as_mut_ptr().cast();
        InitializeAcl(acl, 128, 2) != 0
            && AddMandatoryAce(acl, 2, flags, mark.policy, sid.as_ptr().cast()) != 0
            && (!mark.holds_keys
                || AddMandatoryAce(acl, 2, keys_flags, NO_WRITE | NO_READ, keys.as_ptr().cast())
                    != 0)
            && InitializeSecurityDescriptor(descriptor, 1) != 0
            && SetSecurityDescriptorSacl(descriptor, 1, acl, 0) != 0
            && SetKernelObjectSecurity(file.as_raw_handle() as Handle, LABEL, descriptor) != 0
    };
    done.then_some(()).ok_or_else(io::Error::last_os_error)
}

/// Marks a single file, or a folder for what will be in it, unless it has this mark.
fn mark_one(path: &Path, level: u32, policy: u32) -> io::Result<bool> {
    let is_dir = path.symlink_metadata()?.is_dir();
    let file = open_for_mark(path, is_dir)?;
    let wanted = Mark {
        level,
        policy,
        is_inherited: false,
        holds_keys: false,
    };
    if file.metadata()?.is_symlink() || mark_of(&file) == Some(wanted) {
        return Ok(false);
    }
    set_mark(&file, wanted, is_dir)?;
    Ok(true)
}

/// Keeps a file of Kestrel from every command in the sandbox.
pub(crate) fn close_file(path: &Path) -> io::Result<()> {
    mark_one(path, MEDIUM, NO_WRITE | NO_READ).map(|_| ())
}

/// Marks all that is in a folder like the folder. Not what is behind links, and not what has a
/// higher mark of its own, such as the settings of Git. `_held` is the open folder, so that no
/// program can put a link in its place meanwhile. More threads do not make this faster.
fn mark_inside(dir: &Path, _held: &File, level: u32, policy: u32) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        let Ok(file) = open_for_mark(&path, kind.is_dir()) else {
            continue;
        };
        if file.metadata().map_or(true, |m| m.is_symlink()) {
            continue;
        }
        let now = mark_of(&file);
        if now.is_some_and(|mark| !mark.is_inherited && mark.level > level) {
            continue;
        }
        let wanted = Mark {
            level,
            policy,
            is_inherited: true,
            holds_keys: false,
        };
        let is_right = now.is_some_and(|mark| {
            Mark {
                is_inherited: true,
                ..mark
            } == wanted
        });
        if !is_right {
            // One that belongs to someone else stays closed to commands.
            let _ = set_mark(&file, wanted, kind.is_dir());
        }
        if kind.is_dir() {
            mark_inside(&path, &file, level, policy);
        }
    }
}

/// Whether this process asks about the folder for the first time.
fn is_first(dir: &Path) -> bool {
    static DONE: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    let mut done = DONE.lock().unwrap();
    done.get_or_insert_default().insert(dir.to_path_buf())
}

/// Keeps commands from reading what is in a folder, except for some files.
fn close_folder(dir: &Path, except: &[PathBuf]) -> io::Result<()> {
    let folder = open_for_mark(dir, true)?;
    if folder.metadata()?.is_symlink() {
        return Ok(());
    }
    if mark_of(&folder) != Some(FOLDER_OF_KEYS) {
        set_mark(&folder, FOLDER_OF_KEYS, true)?;
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let (path, kind) = (entry.path(), entry.file_type()?);
        if kind.is_symlink() || except.contains(&path) {
            continue;
        }
        let closed = if kind.is_dir() {
            close_folder(&path, except)
        } else {
            open_for_mark(&path, false).and_then(|file| {
                let wanted = Mark {
                    level: KEYS,
                    policy: NO_WRITE | NO_READ,
                    is_inherited: true,
                    holds_keys: false,
                };
                if mark_of(&file) == Some(wanted) || file.metadata()?.is_symlink() {
                    return Ok(());
                }
                set_mark(&file, wanted, false)
            })
        };
        match closed {
            // It is gone already.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

/// Commands that may read keys must not change them, but Windows has no mark for that. So this
/// keeps the files open, which no other program can then change or delete.
fn hold_keys(dir: &Path, held: &mut Vec<File>) -> Result<()> {
    let folder = open_for_mark(dir, true)?;
    if folder.metadata()?.is_symlink() {
        return Ok(());
    }
    // One that was made since.
    if mark_of(&folder).is_some_and(|mark| mark.level <= KEYS) {
        set_mark(&folder, FOLDER_OF_KEYS, true)?;
    }
    for entry in std::fs::read_dir(dir)?.flatten() {
        let (path, kind) = (entry.path(), entry.file_type()?);
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            hold_keys(&path, held)?;
            continue;
        }
        let mark = open_for_mark(&path, false).ok().and_then(|f| mark_of(&f));
        if mark.is_none_or(|mark| mark.level > KEYS) {
            continue;
        }
        let mut how = OpenOptions::new();
        how.access_mode(1).share_mode(1).custom_flags(0x0020_0000);
        match how.open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => held.push(other.with_context(|| {
                format!(
                    "{} is in use by another program. Try again in a moment",
                    path.display()
                )
            })?),
        }
    }
    Ok(())
}

/// Marks a folder with all that is in it. Files that were moved into it from elsewhere do not have
/// its mark, so with `once_again` this also looks when the folder has it, once in this process.
fn mark_all(dir: &Path, level: u32, policy: u32, once_again: bool) -> io::Result<()> {
    let is_new = mark_one(dir, level, policy)?;
    if once_again && is_first(dir) || is_new {
        let held = open_for_mark(dir, true)?;
        if !held.metadata()?.is_symlink() {
            mark_inside(dir, &held, level, policy);
        }
    }
    Ok(())
}

/// Lets commands from this level on change what is in a folder.
fn open_to(dir: &Path, level: u32, once_again: bool) -> Result<()> {
    mark_all(dir, level, NO_WRITE, once_again).with_context(|| {
        format!(
            "the sandbox cannot let commands work in {}: it has to be yours, and on a disk with \
             NTFS. Without a sandbox, commands run with `sandbox_mode = \"env-scrub\"`",
            dir.display()
        )
    })
}

/// A project whose folder holds everything else would open all of that.
fn check_project(root: &Path) -> Result<()> {
    let home = dirs::home_dir().and_then(|home| home.canonical().ok());
    if home.is_some_and(|home| home.starts_with(root)) {
        bail!(
            "commands do not run in {} in the sandbox, as they could then change all of your files. \
             Start Kestrel in the folder of a project",
            root.display()
        );
    }
    let of_the_system = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"];
    for dir in of_the_system.iter().filter_map(std::env::var_os) {
        let dir = PathBuf::from(dir);
        ensure!(
            !root.starts_with(&dir) && !dir.starts_with(root),
            "commands do not run in {} in the sandbox, as it belongs to Windows",
            root.display()
        );
    }
    Ok(())
}

// ---- The shell ----

/// The folder of Git for Windows, which has the shell.
fn git_home() -> Option<PathBuf> {
    static FOUND: OnceLock<Option<PathBuf>> = OnceLock::new();
    let found = FOUND.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let on_path: Vec<PathBuf> = std::env::split_paths(&path)
            .flat_map(|dir| {
                let above = dir.ancestors().take(3).map(Path::to_path_buf);
                above.collect::<Vec<_>>()
            })
            .collect();
        let usual = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"];
        let usual = usual.iter().filter_map(std::env::var_os).flat_map(|dir| {
            let dir = PathBuf::from(dir);
            [dir.join("Git"), dir.join("Programs/Git")]
        });
        let is_git = |dir: &PathBuf| {
            ["usr/bin/sh.exe", "usr/bin/msys-2.0.dll", "cmd/git.exe"]
                .iter()
                .all(|name| dir.join(name).is_file())
        };
        on_path.into_iter().chain(usual).find(is_git)
    });
    found.clone()
}

/// Where the sandbox keeps what it needs itself.
fn own_dir() -> Result<PathBuf> {
    let dir = crate::config::local_data_dir().context("there is no folder for local data")?;
    let dir = dir.join("kestrel").join("sandbox");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// The temporary folder of commands. The user's own is closed to them.
pub(crate) fn temp_dir() -> Result<PathBuf> {
    let dir = own_dir()?.join("tmp");
    std::fs::create_dir_all(&dir)?;
    open_to(&dir, LOW, false)?;
    Ok(dir)
}

/// The programs of the shell find each other through memory that belongs to the folder they are in.
/// What programs of one level made there is closed to those below, so each level has a folder of its
/// own, and the user's Git Bash another one. Only the first is a real copy: the others are links to
/// its files.
fn shell_for(level: u32) -> Result<PathBuf> {
    static MAKING: Mutex<()> = Mutex::new(());
    let git = git_home().context("Git for Windows is not installed")?;
    let library = git.join("usr/bin/msys-2.0.dll").metadata()?;
    let id = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::hash::DefaultHasher::new();
        (&git, library.len(), library.modified()?).hash(&mut hasher);
        hasher.finish()
    };
    let _one_at_a_time = MAKING.lock().unwrap();
    let own = own_dir()?;
    let all = own.join(format!("shell-{id:016x}"));
    let wanted = all.join(format!("{level:x}"));
    if wanted.is_dir() {
        return Ok(wanted);
    }
    let is_first = !all.is_dir();
    std::fs::create_dir_all(&all)?;
    let other = [LOW, WORKS, INSTALLS, KEYS].map(|level| all.join(format!("{level:x}")));
    let other = other.into_iter().find(|dir| dir.is_dir());
    let new = own.join(format!("new-{}-{level:x}", std::process::id()));
    let _ = std::fs::remove_dir_all(&new);
    for name in ["usr", "etc"] {
        match &other {
            Some(other) => copy_all(&other.join(name), &new.join(name), true),
            None => copy_all(&git.join(name), &new.join(name), false),
        }
        .context("could not copy the shell of Git")?;
    }
    if std::fs::rename(&new, &wanted).is_err() {
        // Another Kestrel was faster.
        let _ = std::fs::remove_dir_all(&new);
        ensure!(wanted.is_dir(), "could not put the shell of Git in place");
    }
    if is_first {
        remove_old_shells(&own, &all);
    }
    Ok(wanted)
}

/// Those of a Git that has been updated since. One that is in use cannot be renamed, so it stays.
fn remove_old_shells(own: &Path, current: &Path) {
    for entry in std::fs::read_dir(own).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name());
        let is_old = name.to_string_lossy().starts_with("shell-") && path != current;
        let old = own.join("old");
        if is_old && std::fs::rename(&path, &old).is_ok() {
            let _ = std::fs::remove_dir_all(&old);
        }
    }
}

/// Copies a folder, or with `link` makes links to its files if the disk can do that.
fn copy_all(from: &Path, to: &Path, link: bool) -> io::Result<()> {
    const NOT_NEEDED: [&str; 6] = ["doc", "man", "info", "locale", "licenses", "vim"];
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (name, target) = (entry.file_name(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() {
            let is_in_share = from.ends_with("share");
            if !(is_in_share && name.to_str().is_some_and(|n| NOT_NEEDED.contains(&n))) {
                copy_all(&entry.path(), &target, link)?;
            }
        } else if !(link && std::fs::hard_link(entry.path(), &target).is_ok()) {
            std::fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

// ---- Commands ----

static HELPER: OnceLock<PathBuf> = OnceLock::new();

/// See [`crate::sandbox::use_helper`].
pub(crate) fn use_helper(program: &Path) {
    let _ = HELPER.set(program.to_path_buf());
}

/// Why there is no sandbox, if there is none.
fn is_ready() -> Result<()> {
    let helper = HELPER.get().context("this program did not offer itself")?;
    ensure!(own_level()? >= MEDIUM, "Kestrel is in a sandbox itself");
    ensure!(git_home().is_some(), "Git for Windows is not installed");
    let mut cmd = Command::new(helper);
    let temp = temp_dir()?;
    cmd.args([OsStr::new(ASKED), OsStr::new("4096"), OsStr::new("0")]);
    cmd.arg("")
        .arg(&temp)
        .args(["0", "0", "cmd", "/c", "exit 0"]);
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

pub(crate) fn problem() -> Option<&'static str> {
    static PROBLEM: OnceLock<Option<String>> = OnceLock::new();
    let found = PROBLEM.get_or_init(|| is_ready().err().map(|problem| format!("{problem:#}")));
    found.as_deref()
}

/// Keeps the keys of the user from commands, but opens those that the settings allow again.
fn close_keys(access: &Access) -> Result<()> {
    let private = &access.private;
    for dir in &private.open {
        mark_all(dir, MEDIUM, NO_WRITE, false)?;
    }
    for dir in &private.folders {
        let is_closed = mark_of(&open_for_mark(dir, true)?) == Some(FOLDER_OF_KEYS);
        // Another project can have opened some of them.
        if !is_first(dir) && is_closed {
            continue;
        }
        close_folder(dir, &private.readable).with_context(|| {
            format!(
                "the sandbox cannot keep commands from reading the keys in {0}. To run them \
                 nevertheless, set `sandbox_readable = ['{0}']` in your own settings",
                dir.display()
            )
        })?;
    }
    for path in &private.readable {
        if path.is_dir() {
            mark_all(path, MEDIUM, NO_WRITE, false)?;
        } else {
            mark_one(path, MEDIUM, NO_WRITE)?;
        }
    }
    // First, as this can make one of those files.
    crate::credentials::seal_all();
    for file in crate::sandbox::key_files() {
        close_file(&file)?;
    }
    Ok(())
}

pub(crate) fn confined(
    program: &str,
    args: &[&str],
    root: &Path,
    access: &Access,
) -> Result<Command> {
    let level = if !access.writable {
        LOW
    } else if access.private.is_used {
        KEYS
    } else if access.network {
        INSTALLS
    } else {
        WORKS
    };
    close_keys(access)?;
    let mut held: Vec<PathBuf> = Vec::new();
    if access.writable {
        check_project(root)?;
        access
            .folders
            .iter()
            .try_for_each(|dir| check_project(dir))?;
        let git = if access.protect_git {
            git_dirs::find_all(root, &access.folders)
        } else {
            GitDirs::default()
        };
        // The settings first, so that opening the folder leaves them out.
        for dir in &git.protected {
            if !dir.join("commondir").exists() {
                let _ = std::fs::create_dir(dir.join("hooks"));
            }
            held.push(dir.clone());
            held.extend(SETTINGS.map(|name| dir.join(name)));
        }
        held.extend(git.links.iter().cloned());
        held.retain(|path| path.exists());
        for path in held.iter().filter(|path| !git.protected.contains(path)) {
            mark_all(path, MEDIUM, NO_WRITE, false)
                .with_context(|| format!("the sandbox cannot protect {}", path.display()))?;
        }
        open_to(root, WORKS, true)?;
        for dir in &access.folders {
            open_to(dir, WORKS, true)?;
        }
        for dir in git.writable.iter().chain(&access.also_writable) {
            open_to(dir, WORKS, false)?;
        }
        for dir in &access.caches {
            open_to(dir, INSTALLS, false)?;
        }
    }
    let shell = shell_for(level)?.join("usr").join("bin");
    let helper = HELPER.get().context("there is no helper")?;
    let mut cmd = Command::new(helper);
    cmd.arg(ASKED).arg(level.to_string());
    cmd.arg(if access.network { "1" } else { "0" });
    cmd.arg(&shell).arg(temp_dir()?);
    cmd.arg(held.len().to_string()).args(&held);
    let keys = if level == KEYS {
        crate::sandbox::key_folders()
    } else {
        Vec::new()
    };
    cmd.arg(keys.len().to_string()).args(&keys);
    if program == "sh" {
        cmd.arg(shell.join("sh.exe"));
    } else {
        cmd.arg(program);
    }
    cmd.args(args);
    Ok(cmd)
}

// ---- The helper ----

/// The first argument of a program that is to be the helper.
const ASKED: &str = "__confined";

/// See [`crate::sandbox::confine_if_asked`].
pub(crate) fn confine_if_asked() {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|first| first != ASKED) {
        if let Ok(program) = std::env::current_exe() {
            use_helper(&program);
        }
        return;
    }
    std::process::exit(run(args).unwrap_or_else(|problem| {
        eprintln!("kestrel: the sandbox could not start this command: {problem:#}");
        126
    }))
}

fn run(mut args: impl Iterator<Item = OsString>) -> Result<i32> {
    let mut next = || args.next().context("an argument is missing");
    let number = |text: OsString| -> Result<u32> {
        let text = text.to_str().context("this is not a number")?;
        text.parse().context("this is not a number")
    };
    let level = number(next()?)?;
    let network = next()? == "1";
    let (shell, temp) = (next()?, next()?);
    let held: Vec<OsString> = (0..number(next()?)?)
        .map(|_| next())
        .collect::<Result<_>>()?;
    let keys: Vec<OsString> = (0..number(next()?)?)
        .map(|_| next())
        .collect::<Result<_>>()?;
    let program = next()?;
    ensure!(level < MEDIUM, "this level is no sandbox");
    if own_level()? <= level {
        let status = Command::new(&program).args(args).status();
        let status = status.with_context(|| program.to_string_lossy().into_owned())?;
        return Ok(status.code().unwrap_or(1));
    }
    // Commands could take back what the marks forbid, as the files belong to the same user. But no
    // program can move, delete or replace what another one has open like this.
    let mut held: Vec<File> = held
        .iter()
        .filter_map(|path| {
            let mut how = OpenOptions::new();
            how.access_mode(1).share_mode(3).custom_flags(0x0200_0000);
            match how.open(path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                other => Some(other.with_context(|| Path::new(path).display().to_string())),
            }
        })
        .collect::<Result<_>>()?;
    for dir in &keys {
        hold_keys(Path::new(dir), &mut held)
            .with_context(|| format!("cannot protect {}", dir.to_string_lossy()))?;
    }
    set_environment(&shell, &temp, network);
    let code = start_again(level);
    drop(held);
    code
}

fn set_environment(shell: &OsStr, temp: &OsStr, network: bool) {
    for name in ["TEMP", "TMP"] {
        std::env::set_var(name, temp);
    }
    if !shell.is_empty() {
        let mut dirs = vec![PathBuf::from(shell)];
        // Git itself, and not the small program that starts it with the user's own shell.
        let git = git_home().unwrap_or_default();
        for name in ["clangarm64", "ucrt64", "mingw64", "mingw32"] {
            let bin = git.join(name).join("bin");
            if bin.join("git.exe").is_file() {
                std::env::set_var("MSYSTEM", name.to_uppercase());
                dirs.push(bin);
                break;
            }
        }
        dirs.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        if let Ok(path) = std::env::join_paths(dirs) {
            std::env::set_var("PATH", path);
        }
    }
    if !network {
        // Nothing answers there. The names in small letters are the same ones on Windows.
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            std::env::set_var(name, "http://127.0.0.1:9");
        }
        std::env::set_var("NO_PROXY", "localhost,127.0.0.1,::1");
    }
}

fn own_token() -> Result<Handle> {
    let mut token = null_mut();
    // SAFETY: a plain system call. The handle stays open as long as this process, which needs it
    // at most a few times.
    unsafe {
        let all = 0xF_01FF;
        worked(
            OpenProcessToken(GetCurrentProcess(), all, &mut token),
            "token",
        )?;
    }
    Ok(token)
}

/// What a token says about itself. Aligned for pointers.
fn about(token: Handle, class: u32) -> Result<Vec<u64>> {
    let mut needed = 0;
    // SAFETY: the first call only asks for the size that the second one gets.
    unsafe {
        GetTokenInformation(token, class, null_mut(), 0, &mut needed);
        let mut buffer = vec![0u64; needed as usize / 8 + 1];
        let to = buffer.as_mut_ptr().cast();
        worked(
            GetTokenInformation(token, class, to, needed, &mut needed),
            "token information",
        )?;
        Ok(buffer)
    }
}

const USER: u32 = 1;
const GROUPS: u32 = 2;
const OWNER: u32 = 4;
const DEFAULT_ACCESS: u32 = 6;
const INTEGRITY: u32 = 25;

fn own_level() -> Result<u32> {
    static LEVEL: OnceLock<Option<u32>> = OnceLock::new();
    let found = LEVEL.get_or_init(|| {
        let label = about(own_token().ok()?, INTEGRITY).ok()?;
        // SAFETY: it starts with a pointer to a SID in the same buffer.
        Some(unsafe { level_in(label.as_ptr().cast::<*const c_void>().read()) })
    });
    found.context("the level of this program is not known")
}

/// A copy of our own token, without the rights of an administrator, and with this level.
fn lower_token(level: u32) -> Result<Handle> {
    const NO_PRIVILEGES: u32 = 1;
    const NO_ADMINISTRATOR: u32 = 4;
    const LOGON: u32 = 0xC000_0000;
    let token = own_token()?;
    let (user, groups) = (about(token, USER)?, about(token, GROUPS)?);
    let mut lower = null_mut();
    // SAFETY: the pointers in what the token says lead into the same buffers, which live until the
    // end. All others are to values here.
    unsafe {
        let flags = NO_PRIVILEGES | NO_ADMINISTRATOR;
        let made = CreateRestrictedToken(token, flags, 0, null(), 0, null(), 0, null(), &mut lower);
        worked(made, "a token with less rights")?;

        // What an administrator's programs make belongs to the administrators, and this token is
        // none of them any more. Its programs could not even open what they made themselves.
        let user = user.as_ptr().cast::<*mut c_void>().read();
        let size = std::mem::size_of::<*mut c_void>() as u32;
        worked(
            SetTokenInformation(lower, OWNER, (&raw const user).cast(), size),
            "the owner",
        )?;
        let count = groups.as_ptr().cast::<u32>().read() as usize;
        let first = groups.as_ptr().add(1).cast::<SidAndAttributes>();
        let logon = std::slice::from_raw_parts(first, count)
            .iter()
            .find(|group| group.attributes & LOGON == LOGON)
            .map(|group| group.sid);
        // `S-1-5-18`, the system.
        let system = [0x0000_0101u32, 0x0500_0000, 18];
        let system = system.as_ptr().cast_mut().cast();
        let entries: Vec<ExplicitAccess> = [Some(user), logon, Some(system)]
            .into_iter()
            .flatten()
            .map(|sid| ExplicitAccess {
                permissions: 0x1000_0000, // all
                mode: 1,
                inheritance: 0,
                multiple: null_mut(),
                operation: 0,
                form: 0,
                kind: 0,
                sid,
            })
            .collect();
        let mut access = null_mut();
        let failed = SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), null(), &mut access);
        ensure!(failed == 0, "access: error {failed}");
        worked(
            SetTokenInformation(lower, DEFAULT_ACCESS, (&raw const access).cast(), size),
            "the usual access",
        )?;

        let sid = sid_of(level);
        let label = SidAndAttributes {
            sid: sid.as_ptr().cast_mut().cast(),
            attributes: 0x20,
        };
        let size = std::mem::size_of_val(&label) as u32 + GetLengthSid(label.sid);
        worked(
            SetTokenInformation(lower, INTEGRITY, (&raw const label).cast(), size),
            "the level",
        )?;
    }
    Ok(lower)
}

/// Ends all that was started when the helper ends, which holds on to the files that nobody may
/// replace. Also keeps the clipboard, the settings of the screen and signing out from commands.
fn new_job() -> Result<(Handle, bool)> {
    const EXTENDED_LIMITS: u32 = 9;
    const SCREEN: u32 = 4;
    let limits = JobLimits {
        times: [0; 2],
        flags: 0x2000, // ends with the last handle
        rest: [0; 15],
    };
    let screen: u32 = 0xFF;
    // SAFETY: plain system calls with values that live here. The handle stays open on purpose.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        ensure!(!job.is_null(), "a job: {}", io::Error::last_os_error());
        let size = std::mem::size_of_val(&limits) as u32;
        let set = SetInformationJobObject(job, EXTENDED_LIMITS, (&raw const limits).cast(), size);
        worked(set, "the limits of a job")?;
        let is_kept = SetInformationJobObject(job, SCREEN, (&raw const screen).cast(), 4) != 0;
        Ok((job, is_kept))
    }
}

/// Starts this program once more with the same arguments and less rights, and waits for its end.
fn start_again(level: u32) -> Result<i32> {
    const SUSPENDED: u32 = 0x4;
    // Commands could type into a console that they share with the user.
    const NO_WINDOW: u32 = 0x0800_0000;
    const WITH_HANDLES: u32 = 0x100;
    let token = lower_token(level)?;
    let (job, _) = new_job()?;
    let program = std::env::current_exe()?;
    let program: Vec<u16> = program.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: Windows may write to the command line, so it gets a copy with its final zero. The
    // other pointers are to values that live here, or null. No handle is used after it was closed.
    unsafe {
        let line = GetCommandLineW();
        let length = (0..).take_while(|&i| *line.add(i) != 0).count();
        let mut line = std::slice::from_raw_parts(line, length + 1).to_vec();
        let handles = [-10i32, -11, -12].map(|which| GetStdHandle(which as u32));
        for handle in handles {
            SetHandleInformation(handle, 1, 1);
        }
        let mut startup: StartupInfo = std::mem::zeroed();
        startup.size = std::mem::size_of::<StartupInfo>() as u32;
        startup.flags = WITH_HANDLES;
        startup.handles = handles;
        let mut started: ProcessInformation = std::mem::zeroed();
        let made = CreateProcessAsUserW(
            token,
            program.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            1,
            SUSPENDED | NO_WINDOW,
            null(),
            null(),
            &startup,
            &mut started,
        );
        worked(made, "a program with less rights")?;
        if AssignProcessToJobObject(job, started.process) == 0 {
            let problem = io::Error::last_os_error();
            TerminateProcess(started.process, 126);
            return Err(problem).context("a job");
        }
        ResumeThread(started.thread);
        WaitForSingleObject(started.process, u32::MAX);
        let mut code = 1;
        worked(
            GetExitCodeProcess(started.process, &mut code),
            "the exit code",
        )?;
        Ok(code as i32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark_at(path: &Path) -> Option<(u32, u32, bool)> {
        let file = open_for_mark(path, path.is_dir()).unwrap();
        mark_of(&file).map(|mark| (mark.level, mark.policy, mark.is_inherited))
    }

    #[test]
    fn marks_reach_what_is_in_a_folder_but_nothing_behind_a_link() {
        let dir = tempfile::TempDir::new().unwrap();
        let (project, elsewhere) = (dir.path().join("project"), dir.path().join("elsewhere"));
        for path in [project.join("a/b"), project.join("own"), elsewhere.clone()] {
            std::fs::create_dir_all(path).unwrap();
        }
        for path in [
            project.join("a/b/file"),
            project.join("own/file"),
            elsewhere.join("file"),
        ] {
            std::fs::write(path, "x").unwrap();
        }
        let link = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([project.join("link"), elsewhere.clone()])
            .output()
            .unwrap();
        assert!(link.status.success());

        mark_all(&project.join("own"), MEDIUM, NO_WRITE, false).unwrap();
        mark_all(&project, WORKS, NO_WRITE, true).unwrap();
        assert_eq!(mark_at(&project), Some((WORKS, NO_WRITE, false)));
        for path in ["a", "a/b", "a/b/file"] {
            let mark = mark_at(&project.join(path));
            assert_eq!(mark, Some((WORKS, NO_WRITE, true)), "{path}");
        }
        for (path, is_inherited) in [("own", false), ("own/file", true)] {
            let mark = mark_at(&project.join(path));
            assert_eq!(mark, Some((MEDIUM, NO_WRITE, is_inherited)), "{path}");
        }
        assert_eq!(mark_at(&elsewhere), None);
        assert_eq!(mark_at(&elsewhere.join("file")), None);
        // New files get it from their folder.
        std::fs::write(project.join("a/new"), "x").unwrap();
        let new = mark_at(&project.join("a/new"));
        assert_eq!(new, Some((WORKS, NO_WRITE, true)));
    }

    #[test]
    fn keys_are_closed_and_opened_again() {
        let dir = tempfile::TempDir::new().unwrap();
        let keys = dir.path().join("keys");
        std::fs::create_dir_all(keys.join("sub")).unwrap();
        for name in ["id", "id.pub", "sub/token"] {
            std::fs::write(keys.join(name), "x").unwrap();
        }
        let folder = |path: &Path| mark_of(&open_for_mark(path, true).unwrap());
        let closed = Some((KEYS, NO_WRITE | NO_READ, true));
        close_folder(&keys, &[keys.join("id.pub")]).unwrap();
        assert_eq!(folder(&keys), Some(FOLDER_OF_KEYS));
        assert_eq!(folder(&keys.join("sub")), Some(FOLDER_OF_KEYS));
        assert_eq!(mark_at(&keys.join("id")), closed);
        assert_eq!(mark_at(&keys.join("sub/token")), closed);
        assert_eq!(mark_at(&keys.join("id.pub")), None);
        // What is new is closed from the start.
        std::fs::write(keys.join("new"), "x").unwrap();
        std::fs::create_dir(keys.join("sub/later")).unwrap();
        assert_eq!(mark_at(&keys.join("new")), closed);
        assert_eq!(mark_at(&keys.join("sub/later")), closed);

        let mut held = Vec::new();
        hold_keys(&keys, &mut held).unwrap();
        assert_eq!(folder(&keys.join("sub/later")), Some(FOLDER_OF_KEYS));
        assert_eq!(held.len(), 3);
        assert!(std::fs::write(keys.join("id"), "y").is_err());
        assert!(std::fs::remove_file(keys.join("sub/token")).is_err());
        assert_eq!(std::fs::read_to_string(keys.join("id")).unwrap(), "x");
        drop(held);

        mark_all(&keys, MEDIUM, NO_WRITE, false).unwrap();
        for name in ["id", "new", "sub", "sub/later", "sub/token"] {
            let mark = mark_at(&keys.join(name));
            assert_eq!(mark, Some((MEDIUM, NO_WRITE, true)), "{name}");
        }
        assert!(!folder(&keys.join("sub")).unwrap().holds_keys);
    }

    #[test]
    fn folders_with_everything_in_them_are_refused() {
        let home = dirs::home_dir().unwrap().canonical().unwrap();
        assert!(check_project(&home).is_err());
        assert!(check_project(home.parent().unwrap()).is_err());
        assert!(check_project(Path::new(r"C:\")).is_err());
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        assert!(check_project(&windows.join("Temp")).is_err());
        assert!(check_project(&home.join("project")).is_ok());
    }
}
