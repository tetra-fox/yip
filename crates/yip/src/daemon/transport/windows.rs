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
//! handle removes the pipe, so `cleanup` is a no-op

use std::cell::Cell;
use std::io::{self, Read, Write};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{
  CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, HLOCAL,
  INVALID_HANDLE_VALUE, LocalFree,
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
  GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::{PCWSTR, PWSTR};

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
/// Read/Write go through ReadFile/WriteFile on the raw handle
pub(crate) struct Stream {
  handle: HANDLE,
}

// SAFETY: a pipe handle is a kernel object usable from any thread, and Stream
// owns its handle alone. the daemon hands each accepted stream to a worker
// thread
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for Stream {}

impl Stream {
  const fn new(handle: HANDLE) -> Self {
    Self { handle }
  }
}

impl Read for Stream {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    if buf.is_empty() {
      return Ok(0);
    }
    let mut read = 0u32;
    // SAFETY: handle is a live pipe end, buf is a valid slice and read is a
    // valid out-param. a broken or closed peer surfaces as an Err, which
    // read_exact turns into a failed request, same as a socket reset
    unsafe { ReadFile(self.handle, Some(buf), Some(&mut read), None) }
      .map(|()| read as usize)
      .map_err(|e| io::Error::other(e.to_string()))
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
    unsafe { WriteFile(self.handle, Some(buf), Some(&mut written), None) }
      .map(|()| written as usize)
      .map_err(|e| io::Error::other(e.to_string()))
  }

  fn flush(&mut self) -> io::Result<()> {
    // block until the peer drains the pipe, so a fully-written response is
    // delivered before the stream drops and closes the handle
    // SAFETY: handle is a live pipe end
    unsafe { FlushFileBuffers(self.handle) }.map_err(|e| io::Error::other(e.to_string()))
  }
}

impl Drop for Stream {
  fn drop(&mut self) {
    // a drop has no caller to hand a close failure to, and the handle is
    // unusable either way
    // SAFETY: handle came from CreateFileW / CreateNamedPipeW and is owned
    // by this Stream. closing disconnects the instance
    let _ = unsafe { CloseHandle(self.handle) };
  }
}

/// the server end of the pipe
///
/// holds the pipe name, the security descriptor every instance is created
/// with, and the first instance created with FIRST_PIPE_INSTANCE, so a second
/// `yip daemon` fails fast and clients always find an instance from `listen`
/// onward
pub(crate) struct Listener {
  name: Vec<u16>,
  security: UserOnlySecurity,
  first: Cell<Option<HANDLE>>,
}

// SAFETY: the pipe HANDLE and the LocalAlloc'd descriptor have no thread
// affinity, and the Listener owns both alone. the daemon moves it onto the
// accept thread
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for Listener {}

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

impl UserOnlySecurity {
  fn new() -> io::Result<Self> {
    // P: protected, nothing inherited. GA: generic all, for the user alone
    let sddl: Vec<u16> = format!("D:P(A;;GA;;;{})", current_user_sid()?)
      .encode_utf16()
      .chain(std::iter::once(0))
      .collect();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: sddl is a valid null-terminated wide string. the descriptor
    // is LocalAlloc'd, and Drop frees it
    unsafe {
      ConvertStringSecurityDescriptorToSecurityDescriptorW(
        PCWSTR(sddl.as_ptr()),
        SDDL_REVISION_1,
        &mut descriptor,
        None,
      )
    }?;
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
fn create_instance(name: &[u16], security: &UserOnlySecurity, first: bool) -> io::Result<HANDLE> {
  let open_mode = if first {
    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
  } else {
    PIPE_ACCESS_DUPLEX
  };
  let attributes = security.attributes();
  // SAFETY: name is a valid null-terminated wide string. attributes points
  // at a descriptor that outlives the call. byte read and wait mode are
  // zero, so byte type plus the remote-client rejection is the pipe mode
  let handle = unsafe {
    CreateNamedPipeW(
      PCWSTR(name.as_ptr()),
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
  Ok(handle)
}

/// blocks until a client connects to `handle`, wrapping it as a Stream
fn connect_instance(handle: HANDLE) -> io::Result<Stream> {
  // SAFETY: handle is a fresh pipe instance not yet connected. None means a
  // blocking connect
  match unsafe { ConnectNamedPipe(handle, None) } {
    Ok(()) => Ok(Stream::new(handle)),
    // a client that raced in between create and connect is already on
    Err(e) if win32_code(&e) == ERROR_PIPE_CONNECTED.0 => Ok(Stream::new(handle)),
    Err(e) => {
      // the connect error below is what the caller needs. a close failure
      // on the abandoned instance adds nothing to it
      // SAFETY: this function owns handle and never wraps it after a failed
      // connect
      let _ = unsafe { CloseHandle(handle) };
      Err(io::Error::other(e.to_string()))
    }
  }
}

/// opens a client connection to the daemon
///
/// returns the io error so `daemon::client::try_dispatch` can fall back to
/// in-process when no daemon is reachable
pub(crate) fn connect() -> io::Result<Stream> {
  let name = pipe_name_wide()?;
  for _ in 0..CONNECT_RETRIES {
    // SAFETY: name is a valid null-terminated wide string. the out handle is
    // owned by the returned Stream
    let result = unsafe {
      CreateFileW(
        PCWSTR(name.as_ptr()),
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
        let stream = Stream::new(handle);
        check_server_user(stream.handle)?;
        return Ok(stream);
      }
      // all instances are serving other clients: wait for one to free,
      // then retry. any other error (no daemon -> FILE_NOT_FOUND) means
      // fall back to in-process
      Err(e) if win32_code(&e) == ERROR_PIPE_BUSY.0 => {
        // a timeout or a vanished pipe shows up in the next CreateFileW
        // SAFETY: name is a valid null-terminated wide string
        let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), BUSY_WAIT_MS) };
      }
      Err(e) => return Err(io::Error::other(e.to_string())),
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
pub(crate) fn listen() -> Result<Listener> {
  let name = pipe_name_wide().context("naming the daemon pipe")?;
  let security = UserOnlySecurity::new().context("building the daemon pipe's DACL")?;
  let handle = create_instance(&name, &security, true)
    .context("creating the daemon pipe (is a daemon already running?)")?;
  Ok(Listener {
    name,
    security,
    first: Cell::new(Some(handle)),
  })
}

/// does nothing, since a named pipe has no filesystem entry to remove
pub(crate) const fn cleanup() {}

/// returns a human-readable endpoint for log lines
pub(crate) fn endpoint_display() -> String {
  pipe_name_string().unwrap_or_else(|_| format!(r"\\.\pipe\{NAME}.<user SID>"))
}

fn pipe_name_string() -> io::Result<String> {
  // per-user name so two users' daemons don't collide on one pipe. the SID
  // can't be renamed or shared the way USERNAME can
  Ok(format!(r"\\.\pipe\{NAME}.{}", current_user_sid()?))
}

fn pipe_name_wide() -> io::Result<Vec<u16>> {
  Ok(
    pipe_name_string()?
      .encode_utf16()
      .chain(std::iter::once(0))
      .collect(),
  )
}

/// a kernel handle closed on drop
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
  fn drop(&mut self) {
    // a drop has no caller to hand a close failure to
    // SAFETY: the handle is owned here and closed once
    let _ = unsafe { CloseHandle(self.0) };
  }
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
  unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }?;
  let token = OwnedHandle(token);
  let mut len = 0u32;
  // the sizing call fails with ERROR_INSUFFICIENT_BUFFER by design. a real
  // failure shows up in the second call
  // SAFETY: a null buffer with length 0 only asks for the size
  let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut len) };
  let mut buf = vec![0u64; (len as usize).div_ceil(size_of::<u64>())];
  // SAFETY: buf holds at least len bytes, aligned for TOKEN_USER
  unsafe {
    GetTokenInformation(
      token.0,
      TokenUser,
      Some(buf.as_mut_ptr().cast()),
      len,
      &mut len,
    )
  }?;
  Ok(TokenUserBuffer(buf))
}

/// returns the current process's user SID in string form (`S-1-5-21-...`)
fn current_user_sid() -> io::Result<String> {
  // SAFETY: the pseudo-handle needs no closing
  let ours = token_user(unsafe { GetCurrentProcess() })?;
  let mut string = PWSTR::null();
  // SAFETY: the SID points into ours, which outlives the call. string is
  // LocalAlloc'd and freed below
  unsafe { ConvertSidToStringSidW(ours.sid(), &mut string) }?;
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
  let mut pid = 0u32;
  // SAFETY: pipe is a connected client end. pid is a valid out-param
  unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) }?;
  // SAFETY: plain query access to a pid, owned below
  let server = OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }?);
  let theirs = token_user(server.0)?;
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

/// returns the win32 error code inside a FACILITY_WIN32 HRESULT
///
/// the low word of such an HRESULT is the original win32 error code.
/// windows-rs wraps GetLastError as `HRESULT_FROM_WIN32`, so this recovers the
/// code to compare against `WIN32_ERROR` constants
const fn win32_code(e: &windows::core::Error) -> u32 {
  e.code().0 as u32 & 0xffff
}
