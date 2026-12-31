//! Per-user Windows named pipes. The DACL permits only the process user's SID;
//! the kernel also rejects network clients. Accepted streams switch to blocking I/O.
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{Pipes::*, Threading::*},
};
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn sid() -> io::Result<String> {
    unsafe {
        let mut raw = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(raw);
        let mut size = 0;
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut size,
        );
        let mut buf = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            size,
            &mut size,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut text = std::ptr::null_mut();
        if ConvertSidToStringSidW((*(buf.as_ptr() as *const TOKEN_USER)).User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut n = 0;
        while *text.add(n) != 0 {
            n += 1
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
        LocalFree(text.cast());
        Ok(s)
    }
}
fn name(path: &Path) -> io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let suffix = if path == crate::leases::runtime_dir().join("anode.sock") {
        String::new()
    } else {
        format!("-{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
    };
    Ok(format!(r"\\.\pipe\anode-{}{suffix}", sid()?).into())
}
pub struct Stream(File);
impl Stream {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let p = name(path)?;
        let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match OpenOptions::new().read(true).write(true).open(&p) {
                Ok(f) => return Ok(Self(f)),
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        && std::time::Instant::now() < end =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(25))
                }
                Err(e) => return Err(e),
            }
        }
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }
    pub fn set_nonblocking(&self, b: bool) -> io::Result<()> {
        let mode = if b { PIPE_NOWAIT } else { PIPE_WAIT };
        if unsafe {
            SetNamedPipeHandleState(
                self.0.as_raw_handle(),
                &mode,
                std::ptr::null(),
                std::ptr::null(),
            )
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.0.read(b)
    }
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub struct Listener {
    path: PathBuf,
    slot: Mutex<Option<Stream>>,
}
impl Listener {
    pub fn bind(p: &Path) -> io::Result<Self> {
        let l = Self {
            path: name(p)?,
            slot: Default::default(),
        };
        *l.slot.lock().unwrap() = Some(l.instance(true)?);
        Ok(l)
    }
    fn instance(&self, first: bool) -> io::Result<Stream> {
        let w: Vec<_> = self.path.as_os_str().encode_wide().chain(Some(0)).collect();
        let acl = wide(&format!("D:P(A;;GA;;;{})", sid()?));
        unsafe {
            let mut sd = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                acl.as_ptr(),
                1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let attr = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let h = CreateNamedPipeW(
                w.as_ptr(),
                PIPE_ACCESS_DUPLEX
                    | if first {
                        FILE_FLAG_FIRST_PIPE_INSTANCE
                    } else {
                        0
                    },
                PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                65536,
                65536,
                0,
                &attr,
            );
            let e = io::Error::last_os_error();
            LocalFree(sd);
            if h == INVALID_HANDLE_VALUE {
                Err(e)
            } else {
                Ok(Stream(File::from_raw_handle(h)))
            }
        }
    }
    pub fn set_nonblocking(&self, _b: bool) -> io::Result<()> {
        Ok(())
    }
    pub fn accept(&self) -> io::Result<(Stream, ())> {
        let mut slot = self.slot.lock().unwrap();
        if slot.is_none() {
            *slot = Some(self.instance(false)?)
        }
        let h = slot.as_ref().unwrap().0.as_raw_handle();
        if unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } == 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error().map(|n| n as u32) {
                Some(ERROR_PIPE_CONNECTED) => (),
                Some(ERROR_PIPE_LISTENING) => return Err(io::ErrorKind::WouldBlock.into()),
                Some(ERROR_NO_DATA) => {
                    slot.take();
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                _ => return Err(e),
            }
        }
        Ok((slot.take().unwrap(), ()))
    }
}
