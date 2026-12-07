//! named-pipe transport for the windows daemon
//!
//! the pipe lives at `\\.\pipe\<name>.<user SID>`. pipe names are global, so
//! the server and the client each check the other end:
//!
//! - the server's DACL grants only the user's SID, and it rejects remote
//!   (SMB) clients
//! - the client checks that the process serving the pipe runs as the same
//!   user before it sends anything, since another user can create the name
//!   first
//!
//! unlike the unix socket there's no filesystem artifact: closing the last
//! handle removes the pipe, so releasing the [`Claim`] does nothing

use std::cell::Cell;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{
  ERROR_BROKEN_PIPE, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
  HLOCAL, INVALID_HANDLE_VALUE, LocalFree, WAIT_FAILED, WIN32_ERROR,
};
use windows::Win32::Security::Authorization::{
  ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
  EqualSid, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
  TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
  CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE,
  FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
  ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, PIPE_REJECT_REMOTE_CLIENTS,
  PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, WaitNamedPipeW,
};
use windows::Win32::System::Threading::{
  GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
  PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::core::{HSTRING, PWSTR};

use yip_capture::NAME;

/// per-instance kernel buffer size hint, in bytes
///
/// larger writes stream through as the peer reads
const PIPE_BUFFER: u32 = 64 * 1024;
/// bounded retries when the server is momentarily between instances
const CONNECT_RETRIES: u32 = 25;
/// per-retry wait on a busy pipe, in ms
const BUSY_WAIT_MS: u32 = 200;

/// a connected pipe end, on either side
///
/// Read/Write go through ReadFile/WriteFile on the raw handle. dropping it
/// closes the handle, which disconnects the instance
pub(crate) struct Stream {
  handle: OwnedHandle,
}

impl Stream {
  fn raw(&self) -> HANDLE {
    raw(&self.handle)
  }
}

impl Read for Stream {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
      return Ok(0);
    }
    let mut read = 0u32;
    // SAFETY: handle is a live pipe end, buf is a valid slice and read is a
    // valid out-param
    match unsafe { ReadFile(self.raw(), Some(buf), Some(&mut read), None) } {
      Ok(()) => Ok(read as usize),
      // a closed peer reads as EOF, the way std's pipes and unix sockets
      // report it. a probe that hangs up unsent is then a hangup, not an error
      Err(e) if WIN32_ERROR::from_error(&e) == Some(ERROR_BROKEN_PIPE) => Ok(0),
      Err(e) => Err(os_error(e)),
    }
  }
}

impl Write for Stream {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    if buf.is_empty() {
      return Ok(0);
    }
    let mut written = 0u32;
    // SAFETY: handle is a live pipe end, buf is a valid slice and written is
    // a valid out-param
    unsafe { WriteFile(self.raw(), Some(buf), Some(&mut written), None) }
      .map(|()| written as usize)
      .map_err(os_error)
  }

  fn flush(&mut self) -> io::Result<()> {
    // block until the peer drains the pipe, so a fully-written response is
    // delivered before the stream drops and closes the handle
    // SAFETY: handle is a live pipe end
    unsafe { FlushFileBuffers(self.raw()) }.map_err(os_error)
  }
}

/// the server end of the pipe
///
/// holds the pipe name, the security descriptor every instance is created
/// with, and the first instance created with FIRST_PIPE_INSTANCE, so a second
/// `yip daemon` fails fast and clients always find an instance from `listen`
/// onward
pub(crate) struct Listener {
  name: HSTRING,
  security: UserOnlySecurity,
  first: Cell<Option<OwnedHandle>>,
}

impl Listener {
  /// returns an infinite iterator of accepted connections
  ///
  /// mirrors `UnixListener::incoming`. each item creates a fresh pipe
  /// instance (or reuses the first from `listen`) and blocks until a client
  /// connects
  pub(crate) fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
    std::iter::from_fn(move || {
      let handle = match self.first.take() {
        Some(h) => h,
        None => match create_instance(&self.name, &self.security, false) {
          Ok(h) => h,
          Err(e) => return Some(Err(e)),
        },
      };
      Some(connect_instance(handle))
    })
  }
}

/// a security descriptor whose DACL grants the current user alone
///
/// the default named-pipe DACL also gives Everyone and Anonymous read access
struct UserOnlySecurity(PSECURITY_DESCRIPTOR);

// SAFETY: the LocalAlloc'd descriptor has no thread affinity, and this owns
// it alone. the daemon moves the Listener holding it onto the accept thread
unsafe impl Send for UserOnlySecurity {}

impl UserOnlySecurity {
  fn new() -> io::Result<Self> {
    // P: protected, nothing inherited. GA: generic all, for the user alone
    let sddl = HSTRING::from(format!("D:P(A;;GA;;;{})", current_user_sid()?));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the descriptor is LocalAlloc'd, and Drop frees it
    unsafe {
      ConvertStringSecurityDescriptorToSecurityDescriptorW(
        &sddl,
        SDDL_REVISION_1,
        &mut descriptor,
        None,
      )
    }
    .map_err(os_error)?;
    Ok(Self(descriptor))
  }

  fn attributes(&self) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
      nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
      lpSecurityDescriptor: self.0.0,
      bInheritHandle: false.into(),
    }
  }
}

impl Drop for UserOnlySecurity {
  fn drop(&mut self) {
    // SAFETY: the descriptor came from LocalAlloc in new and is freed once.
    // a failed free leaks the few bytes and has no caller to report to
    unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
  }
}

/// creates one pipe instance
///
/// `first` sets FIRST_PIPE_INSTANCE so the call fails if another daemon
/// already owns the name
fn create_instance(
  name: &HSTRING,
  security: &UserOnlySecurity,
  first: bool,
) -> io::Result<OwnedHandle> {
  let open_mode = if first {
    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
  } else {
    PIPE_ACCESS_DUPLEX
  };
  let attributes = security.attributes();
  // SAFETY: attributes points at a descriptor that outlives the call. byte
  // read and wait mode are zero, so byte type plus the remote-client
  // rejection is the pipe mode
  let handle = unsafe {
    CreateNamedPipeW(
      name,
      open_mode,
      PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
      PIPE_UNLIMITED_INSTANCES,
      PIPE_BUFFER,
      PIPE_BUFFER,
      0,
      Some(&raw const attributes),
    )
  };
  if handle == INVALID_HANDLE_VALUE {
    return Err(io::Error::last_os_error());
  }
  // SAFETY: a fresh, valid pipe handle that nothing else owns
  Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

/// blocks until a client connects to `handle`, wrapping it as a Stream
///
/// a failed connect drops, and so closes, the abandoned instance
fn connect_instance(handle: OwnedHandle) -> io::Result<Stream> {
  // SAFETY: handle is a fresh pipe instance not yet connected. None means a
  // blocking connect
  match unsafe { ConnectNamedPipe(raw(&handle), None) } {
    Ok(()) => Ok(Stream { handle }),
    // a client that raced in between create and connect is already on
    Err(e) if WIN32_ERROR::from_error(&e) == Some(ERROR_PIPE_CONNECTED) => Ok(Stream { handle }),
    Err(e) => Err(os_error(e)),
  }
}

/// opens a client connection to the daemon
///
/// returns the io error so `daemon::client::try_dispatch` can fall back to
/// in-process when no daemon is reachable
pub(crate) fn connect() -> io::Result<Stream> {
  let name = pipe_name_wide()?;
  for attempt in 1..=CONNECT_RETRIES {
    // SAFETY: plain arguments. the returned handle is owned below
    let result = unsafe {
      CreateFileW(
        &name,
        GENERIC_READ.0 | GENERIC_WRITE.0,
        FILE_SHARE_MODE(0),
        None,
        OPEN_EXISTING,
        FILE_FLAGS_AND_ATTRIBUTES(0),
        None,
      )
    };
    match result {
      Ok(handle) => {
        // SAFETY: a fresh, valid pipe handle that nothing else owns
        let stream = Stream {
          handle: unsafe { OwnedHandle::from_raw_handle(handle.0) },
        };
        check_server_user(stream.raw())?;
        return Ok(stream);
      }
      // all instances are serving other clients: wait for one to free,
      // then retry. any other error (no daemon -> FILE_NOT_FOUND) means
      // fall back to in-process
      Err(e) if WIN32_ERROR::from_error(&e) == Some(ERROR_PIPE_BUSY) => {
        tracing::debug!(attempt, "daemon pipe busy, waiting");
        // a timeout or a vanished pipe shows up in the next CreateFileW
        // SAFETY: plain arguments
        let _ = unsafe { WaitNamedPipeW(&name, BUSY_WAIT_MS) };
      }
      Err(e) => return Err(os_error(e)),
    }
  }
  Err(io::Error::new(
    io::ErrorKind::TimedOut,
    "daemon pipe stayed busy",
  ))
}

/// binds the server listener
///
/// FIRST_PIPE_INSTANCE makes this fail if another daemon already holds the
/// name, so two daemons can't both serve
pub(crate) fn listen() -> Result<(Claim, Listener)> {
  let name = pipe_name_wide().context("naming the daemon pipe")?;
  let security = UserOnlySecurity::new().context("building the daemon pipe's DACL")?;
  let handle = create_instance(&name, &security, true)
    .context("creating the daemon pipe (is a daemon already running?)")?;
  Ok((
    Claim,
    Listener {
      name,
      security,
      first: Cell::new(Some(handle)),
    },
  ))
}

/// the daemon's hold on the pipe name, matching the unix lock
///
/// the pipe instances the accept thread owns are the hold, and they close
/// with the process. so `yip daemon stop` waits on [`DaemonProcess`] to
/// know the name is free
pub(crate) struct Claim;

impl Claim {
  /// does nothing, since a named pipe has no filesystem entry to remove
  // takes self to match the unix claim at the shared call site
  #[allow(clippy::unused_self)]
  pub(crate) const fn release(self) {}
}

/// the process serving a connected pipe, opened to wait for its exit
///
/// a process object is signaled only once every handle it held is closed,
/// its pipe instances among them
pub(crate) struct DaemonProcess(OwnedHandle);

impl DaemonProcess {
  /// opens the process serving `stream`
  ///
  /// the daemon holds its end of `stream` open, so its pid can't have been
  /// reused yet
  pub(crate) fn serving(stream: &Stream) -> io::Result<Self> {
    let pid = server_pid(stream.raw())?;
    // SAFETY: plain synchronize access to a pid, owned below
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.map_err(os_error)?;
    // SAFETY: OpenProcess succeeded, so process is valid and ours alone
    Ok(Self(unsafe { OwnedHandle::from_raw_handle(process.0) }))
  }

  /// blocks until the process has exited and closed all its handles
  pub(crate) fn wait_for_exit(self) -> io::Result<()> {
    // SAFETY: the handle is a live process handle with synchronize access
    if unsafe { WaitForSingleObject(raw(&self.0), INFINITE) } == WAIT_FAILED {
      return Err(io::Error::last_os_error());
    }
    Ok(())
  }
}

/// returns a human-readable endpoint for log lines
pub(crate) fn endpoint_display() -> String {
  pipe_name_string().unwrap_or_else(|_| format!(r"\\.\pipe\{NAME}.<user SID>"))
}

fn pipe_name_string() -> io::Result<String> {
  // per-user name so two users' daemons don't collide on one pipe. the SID
  // can't be renamed or shared the way USERNAME can
  Ok(format!(r"\\.\pipe\{NAME}.{}", current_user_sid()?))
}

fn pipe_name_wide() -> io::Result<HSTRING> {
  Ok(HSTRING::from(pipe_name_string()?))
}

/// converts a windows error to an io error of the same kind
///
/// a Win32 code goes in as the raw os error, so std maps it to its kind
/// (`ERROR_ACCESS_DENIED` to `PermissionDenied`). the crate's own `From`
/// passes the HRESULT instead, which std reads as an unknown code
fn os_error(e: windows::core::Error) -> io::Error {
  match WIN32_ERROR::from_error(&e) {
    Some(code) => io::Error::from_raw_os_error(code.0.cast_signed()),
    None => io::Error::other(e),
  }
}

/// borrows an owned handle as the windows crate's HANDLE
fn raw(handle: &OwnedHandle) -> HANDLE {
  HANDLE(handle.as_raw_handle())
}

/// a process's TOKEN_USER, in a buffer aligned for it
///
/// the SID it points at lives inside the same buffer
struct TokenUserBuffer(Vec<u64>);

impl TokenUserBuffer {
  const fn sid(&self) -> PSID {
    // SAFETY: the buffer was filled by GetTokenInformation(TokenUser) and is
    // aligned for TOKEN_USER
    unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
  }
}

/// reads the TOKEN_USER of `process`
fn token_user(process: HANDLE) -> io::Result<TokenUserBuffer> {
  let mut token = HANDLE::default();
  // SAFETY: process is a handle with query access. token is a valid
  // out-param, owned below
  unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.map_err(os_error)?;
  // SAFETY: OpenProcessToken succeeded, so token is valid and ours alone
  let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
  let mut len = 0u32;
  // the sizing call fails with ERROR_INSUFFICIENT_BUFFER by design. a real
  // failure shows up in the second call
  // SAFETY: a null buffer with length 0 only asks for the size
  let _ = unsafe { GetTokenInformation(raw(&token), TokenUser, None, 0, &mut len) };
  let mut buf = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
  // SAFETY: buf holds at least len bytes, aligned for TOKEN_USER
  unsafe {
    GetTokenInformation(
      raw(&token),
      TokenUser,
      Some(buf.as_mut_ptr().cast()),
      len,
      &mut len,
    )
  }
  .map_err(os_error)?;
  Ok(TokenUserBuffer(buf))
}

/// returns the current process's user SID in string form (`S-1-5-21-...`)
fn current_user_sid() -> io::Result<String> {
  // SAFETY: the pseudo-handle needs no closing
  let ours = token_user(unsafe { GetCurrentProcess() })?;
  let mut string = PWSTR::null();
  // SAFETY: the SID points into ours, which outlives the call. string is
  // LocalAlloc'd and freed below
  unsafe { ConvertSidToStringSidW(ours.sid(), &mut string) }.map_err(os_error)?;
  // SAFETY: string is a valid null-terminated wide string
  let sid = unsafe { string.to_string() };
  // SAFETY: string came from LocalAlloc and is freed once. a failed free
  // leaks the few bytes
  unsafe { LocalFree(Some(HLOCAL(string.0.cast()))) };
  sid.map_err(io::Error::other)
}

/// refuses a pipe served by another user's process
///
/// pipe names are global, so another user can create this one before the
/// daemon starts
fn check_server_user(pipe: HANDLE) -> io::Result<()> {
  let pid = server_pid(pipe)?;
  // SAFETY: plain query access to a pid, owned below
  let server =
    unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.map_err(os_error)?;
  // SAFETY: OpenProcess succeeded, so server is valid and ours alone
  let server = unsafe { OwnedHandle::from_raw_handle(server.0) };
  let theirs = token_user(raw(&server))?;
  // SAFETY: the pseudo-handle needs no closing
  let ours = token_user(unsafe { GetCurrentProcess() })?;
  // SAFETY: both SIDs point into buffers that outlive the call
  unsafe { EqualSid(theirs.sid(), ours.sid()) }.map_err(|_| {
    io::Error::new(
      io::ErrorKind::PermissionDenied,
      "the daemon pipe is served by another user",
    )
  })
}

/// returns the pid of the process serving a connected client end
fn server_pid(pipe: HANDLE) -> io::Result<u32> {
  let mut pid = 0u32;
  // SAFETY: pipe is a connected client end. pid is a valid out-param
  unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }.map_err(os_error)?;
  Ok(pid)
}

#[cfg(test)]
mod tests {
  use super::*;
  use windows::Win32::Foundation::ERROR_ACCESS_DENIED;
  use windows::Win32::System::Pipes::CreatePipe;

  #[test]
  fn access_denied_keeps_its_kind() {
    let e = windows::core::Error::from_hresult(ERROR_ACCESS_DENIED.to_hresult());
    assert_eq!(os_error(e).kind(), io::ErrorKind::PermissionDenied);
  }

  #[test]
  fn closed_peer_reads_as_eof() {
    let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
    // SAFETY: both out-params are valid. the handles are owned below
    unsafe { CreatePipe(&raw mut read, &raw mut write, None, 0) }.expect("anonymous pipe created");
    // SAFETY: fresh handles that nothing else owns
    let (read, write) = unsafe {
      (
        OwnedHandle::from_raw_handle(read.0),
        OwnedHandle::from_raw_handle(write.0),
      )
    };
    let mut stream = Stream { handle: read };
    drop(write);
    assert_eq!(stream.read(&mut [0u8; 1]).expect("a closed peer is EOF"), 0);
  }
}
