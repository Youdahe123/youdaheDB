//! Files only the current user can open: what mode 0600 is on unix.

use std::ffi::{c_void, OsStr};
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER: i32 = 1; // TOKEN_INFORMATION_CLASS::TokenUser
const SDDL_REVISION_1: u32 = 1;
const SE_FILE_OBJECT: i32 = 1;
const DACL_SECURITY_INFORMATION: u32 = 4;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const FILE_SHARE_ALL: u32 = 7; // read, write and delete, as std opens files
const CREATE_NEW: u32 = 1;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
const INVALID_HANDLE: RawHandle = -1isize as RawHandle;
const ACCESS_ALLOWED_ACE: u8 = 0;
const ACCESS_DENIED_ACE: u8 = 1;
const INHERIT_ONLY_ACE: u8 = 0x08;

/// LocalSystem and the Administrators group. They can take over any file
/// anyway, as root can on unix, so their access doesn't make one public.
const ALWAYS_ALLOWED: [&str; 2] = ["S-1-5-18", "S-1-5-32-544"];

#[repr(C)]
struct SecurityAttributes {
    len: u32,
    descriptor: *mut c_void,
    inherit: i32,
}

/// `ACL`, the header of a list of entries.
#[repr(C)]
struct Acl {
    revision: u8,
    pad: u8,
    size: u16,
    count: u16,
    pad2: u16,
}

/// `ACCESS_ALLOWED_ACE`: `sid` is the first 4 bytes of a longer value.
#[repr(C)]
struct Ace {
    kind: u8,
    flags: u8,
    size: u16,
    mask: u32,
    sid: u32,
}

#[link(name = "advapi32", kind = "raw-dylib")]
extern "system" {
    fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
    fn GetTokenInformation(
        token: RawHandle,
        class: i32,
        info: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *const c_void, text: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        text: *const u16,
        revision: u32,
        descriptor: *mut *mut c_void,
        size: *mut u32,
    ) -> i32;
    // returns the error code itself, 0 for success
    fn GetSecurityInfo(
        handle: RawHandle,
        object: i32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut Acl,
        sacl: *mut *mut Acl,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn GetAce(acl: *const Acl, index: u32, ace: *mut *mut c_void) -> i32;
}

#[link(name = "kernel32", kind = "raw-dylib")]
extern "system" {
    fn GetCurrentProcess() -> RawHandle;
    fn CloseHandle(handle: RawHandle) -> i32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *const SecurityAttributes,
        disposition: u32,
        flags: u32,
        template: RawHandle,
    ) -> RawHandle;
}

/// Memory the system allocated for us, freed on drop.
struct Local(*mut c_void);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: only built from a pointer the system said to LocalFree,
        // and freed once
        unsafe { LocalFree(self.0) };
    }
}

fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut w: Vec<u16> = s.encode_wide().collect();
    if w.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a path can't contain a NUL",
        ));
    }
    w.push(0);
    Ok(w)
}

/// A SID as text, like `S-1-5-18`.
///
/// # Safety
/// `sid` must point to a valid SID.
unsafe fn sid_text(sid: *const c_void) -> io::Result<String> {
    let mut text: *mut u16 = null_mut();
    // SAFETY: `sid` is valid (the caller's promise); `text` is ours to set
    if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = Local(text.cast());
    let mut len = 0;
    // SAFETY: on success `text` is a NUL-terminated string, read up to the NUL
    let units = unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(text, len)
    };
    Ok(String::from_utf16_lossy(units))
}

/// The SID of the user this process runs as.
fn current_user() -> io::Result<String> {
    let mut token: RawHandle = null_mut();
    // SAFETY: GetCurrentProcess can't fail and its handle needs no closing;
    // `token` is ours to set
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // a TOKEN_USER (whose first field points to the SID) and the SID after
    // it, 84 bytes at most; u64s keep it aligned
    let mut buf = [0u64; 32];
    let mut needed = 0;
    // SAFETY: the length is the buffer's own
    let ok = unsafe {
        GetTokenInformation(
            token,
            TOKEN_USER,
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as u32,
            &mut needed,
        )
    };
    let err = io::Error::last_os_error();
    // SAFETY: opened above, closed once
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(err);
    }
    // SAFETY: the call filled `buf` with a TOKEN_USER, whose first field is
    // the pointer to a valid SID inside `buf`, still alive here
    unsafe { sid_text(*buf.as_ptr().cast::<*const c_void>()) }
}

/// Creates a new file for reading and writing that only the current user can
/// open, private from the moment it exists. Fails if `path` exists, symlinks
/// included. The folder's own permissions aren't inherited.
pub fn create_private(path: &Path) -> io::Result<File> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a file path"))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    // canonical paths start with \\?\, which lifts the 260-character limit
    let full = wide(parent.canonicalize()?.join(name).as_os_str())?;

    // P: inherit nothing. One entry: full access for this user.
    let sddl = wide(OsStr::new(&format!("D:P(A;;FA;;;{})", current_user()?)))?;
    let mut descriptor = null_mut();
    // SAFETY: `sddl` is NUL-terminated; `descriptor` is ours to set
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let descriptor = Local(descriptor);
    let security = SecurityAttributes {
        len: std::mem::size_of::<SecurityAttributes>() as u32,
        descriptor: descriptor.0,
        inherit: 0,
    };
    // SAFETY: `full` is NUL-terminated, and it, `security` and `descriptor`
    // outlive the call
    let handle = unsafe {
        CreateFileW(
            full.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_ALL,
            &security,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle that nothing else owns
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Whether nobody but the current user, LocalSystem and administrators has
/// any access to the open file. `f` must be open for reading.
pub fn is_private(f: &File) -> io::Result<bool> {
    let me = current_user()?;
    let mut dacl: *mut Acl = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the handle is open for the whole call, and the out pointers
    // are ours or null, which asks for nothing
    let code = unsafe {
        GetSecurityInfo(
            f.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    if code != 0 {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let _free = Local(descriptor);
    if dacl.cast_const() == null() {
        return Ok(false); // no list at all: everyone has full access
    }
    // SAFETY: a non-null `dacl` points into `descriptor`, freed on return
    let count = unsafe { (*dacl).count };
    for i in 0..u32::from(count) {
        let mut entry = null_mut();
        // SAFETY: `dacl` is valid and `i` is below its count
        if unsafe { GetAce(dacl, i, &mut entry) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let ace: *const Ace = entry.cast_const().cast();
        // SAFETY: every entry starts with the 4-byte header read here
        let (kind, flags) = unsafe { ((*ace).kind, (*ace).flags) };
        if kind == ACCESS_DENIED_ACE || flags & INHERIT_ONLY_ACE != 0 {
            continue; // grants nothing on this file
        }
        if kind != ACCESS_ALLOWED_ACE {
            return Ok(false); // a rarer kind: don't vouch for it
        }
        // SAFETY: an allowed entry holds a mask, then a valid SID
        let sid = unsafe { sid_text((&raw const (*ace).sid).cast())? };
        if sid != me && !ALWAYS_ALLOWED.contains(&sid.as_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Seek, Write};
    use std::process::Command;

    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new(name: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("ydb-sys-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn icacls(path: &Path, args: &[&str]) -> String {
        let out = Command::new("icacls")
            .arg(path)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// `*S-1-1-0` is Everyone, whatever the system's language.
    const EVERYONE_READS: [&str; 2] = ["/grant", "*S-1-1-0:(R)"];

    #[test]
    fn a_private_file_is_only_ours_even_in_a_shared_folder() {
        let d = Dir::new("private");
        // everything created in the folder is readable by everyone
        icacls(&d.0, &["/grant", "*S-1-1-0:(OI)(CI)(R)"]);
        let plain = d.0.join("plain");
        fs::write(&plain, "x").unwrap();
        assert!(!is_private(&File::open(&plain).unwrap()).unwrap());

        let path = d.0.join("secret");
        let mut f = create_private(&path).unwrap();
        f.write_all(b"hello").unwrap();
        f.rewind().unwrap();
        let mut text = String::new();
        f.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello");
        assert!(is_private(&f).unwrap());
        f.sync_all().unwrap();
        drop(f);

        // Windows' own tool agrees: one entry, full access, not inherited
        let listing = icacls(&path, &[]);
        assert_eq!(listing.matches(":(").count(), 1, "{listing}");
        assert!(listing.contains(":(F)"), "{listing}");

        // still private after replacing a public file, as the users file does
        fs::rename(&path, &plain).unwrap();
        assert!(is_private(&File::open(&plain).unwrap()).unwrap());
        assert_eq!(fs::read_to_string(&plain).unwrap(), "hello");
    }

    #[test]
    fn granting_someone_else_access_is_noticed() {
        let d = Dir::new("granted");
        let path = d.0.join("f");
        drop(create_private(&path).unwrap());
        assert!(is_private(&File::open(&path).unwrap()).unwrap());
        icacls(&path, &EVERYONE_READS);
        assert!(!is_private(&File::open(&path).unwrap()).unwrap());
    }

    #[test]
    fn an_existing_file_is_never_reused() {
        let d = Dir::new("exists");
        let path = d.0.join("f");
        fs::write(&path, "theirs").unwrap();
        let err = create_private(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs");
        let missing = create_private(&d.0.join("no").join("f")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn long_paths_work() {
        let d = Dir::new("long");
        let deep =
            d.0.canonicalize()
                .unwrap()
                .join("a".repeat(150))
                .join("b".repeat(150));
        fs::create_dir_all(&deep).unwrap();
        let f = create_private(&deep.join("f")).unwrap();
        assert!(is_private(&f).unwrap());
    }
}
