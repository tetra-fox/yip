//! named-pipe transport for the windows daemon. the pipe lives at
//! `\\.\pipe\<name>.<user>`, secured to the creating user by the default
//! DACL. unlike the unix socket there's no filesystem artifact: closing the
//! last handle removes the pipe, so `cleanup` is a no-op

use std::cell::Cell;
use std::io::{self, Read, Write};

use anyhow::{Context, Result};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE,
    FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, WaitNamedPipeW,
};
use windows::core::PCWSTR;

use crate::NAME;

/// per-instance kernel buffer hint. not a message-size cap (writes stream
/// through as the peer reads), just the buffer the pipe pre-allocates
const PIPE_BUFFER: u32 = 64 * 1024;
/// bounded retries when the server is momentarily between instances
const CONNECT_RETRIES: u32 = 25;
/// per-retry wait on a busy pipe, in ms
const BUSY_WAIT_MS: u32 = 200;

/// a connected pipe end (either side). Read/Write go through
/// ReadFile/WriteFile on the raw handle
pub(crate) struct Stream {
    handle: HANDLE,
}

// a pipe handle is a kernel object usable from any thread; the daemon hands
// each accepted stream to a worker thread. the raw HANDLE isn't auto-Send,
// which is exactly what this impl asserts is safe here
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
        // SAFETY: handle is a live pipe end; buf is a valid slice, read is a
        // valid out-param. a broken/closed peer surfaces as an Err, which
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
        // SAFETY: handle is a live pipe end; buf is a valid slice, written is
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
        // SAFETY: handle came from CreateFileW / CreateNamedPipeW and is owned
        // by this Stream; closing drains and disconnects the instance
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// server side. holds the pipe name plus the first instance created with
/// FIRST_PIPE_INSTANCE, so a second `yip daemon` fails fast and clients
/// always find an instance from `listen` onward
pub(crate) struct Listener {
    name: Vec<u16>,
    first: Cell<Option<HANDLE>>,
}

// the stored HANDLE is only touched from the accept thread that owns the
// Listener; wrapping it lets the daemon move the Listener onto that thread.
// the Cell<Option<HANDLE>> isn't auto-Send, which this impl asserts is safe
#[allow(clippy::non_send_fields_in_send_ty)]
unsafe impl Send for Listener {}

impl Listener {
    /// infinite iterator of accepted connections, mirroring
    /// `UnixListener::incoming`. each item creates a fresh pipe instance (or
    /// reuses the first from `listen`) and blocks until a client connects
    pub(crate) fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
        std::iter::from_fn(move || {
            let handle = match self.first.take() {
                Some(h) => h,
                None => match create_instance(&self.name, false) {
                    Ok(h) => h,
                    Err(e) => return Some(Err(e)),
                },
            };
            Some(connect_instance(handle))
        })
    }
}

/// create one pipe instance. `first` sets FIRST_PIPE_INSTANCE so the call
/// fails if another daemon already owns the name
fn create_instance(name: &[u16], first: bool) -> io::Result<HANDLE> {
    let open_mode = if first {
        PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE
    } else {
        PIPE_ACCESS_DUPLEX
    };
    // SAFETY: name is a valid null-terminated wide string; None security
    // takes the default DACL (creating user + admins). byte type, byte read,
    // and wait mode are all zero, so PIPE_TYPE_BYTE alone is the pipe mode
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE,
            PIPE_UNLIMITED_INSTANCES,
            PIPE_BUFFER,
            PIPE_BUFFER,
            0,
            None,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(handle)
}

/// block until a client connects to `handle`, wrapping it as a Stream
fn connect_instance(handle: HANDLE) -> io::Result<Stream> {
    // SAFETY: handle is a fresh pipe instance not yet connected. None means a
    // blocking connect
    match unsafe { ConnectNamedPipe(handle, None) } {
        Ok(()) => Ok(Stream::new(handle)),
        // a client that raced in between create and connect is already on
        Err(e) if win32_code(&e) == ERROR_PIPE_CONNECTED.0 => Ok(Stream::new(handle)),
        Err(e) => {
            // SAFETY: closing the instance we failed to connect
            let _ = unsafe { CloseHandle(handle) };
            Err(io::Error::other(e.to_string()))
        }
    }
}

/// open a client connection to the daemon. returns the io error so
/// `daemon::client::try_dispatch` can fall back to in-process when no daemon
/// is reachable
pub(crate) fn connect() -> io::Result<Stream> {
    let name = pipe_name_wide();
    for _ in 0..CONNECT_RETRIES {
        // SAFETY: name is a valid null-terminated wide string; the out
        // handle is owned by the returned Stream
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
            Ok(handle) => return Ok(Stream::new(handle)),
            // all instances are serving other clients: wait for one to free,
            // then retry. any other error (no daemon -> FILE_NOT_FOUND) means
            // fall back to in-process
            Err(e) if win32_code(&e) == ERROR_PIPE_BUSY.0 => {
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

/// bind the server listener. FIRST_PIPE_INSTANCE makes this fail if another
/// daemon already holds the name, so two daemons can't both serve
pub(crate) fn listen() -> Result<Listener> {
    let name = pipe_name_wide();
    let handle = create_instance(&name, true).context("create named pipe (already running?)")?;
    Ok(Listener {
        name,
        first: Cell::new(Some(handle)),
    })
}

/// no-op: a named pipe has no filesystem entry to remove
pub(crate) const fn cleanup() {}

/// human-readable endpoint for log lines
pub(crate) fn endpoint_display() -> String {
    pipe_name_string()
}

fn pipe_name_string() -> String {
    // per-user name so two users' daemons don't collide on one pipe
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "default".to_string());
    format!(r"\\.\pipe\{NAME}.{user}")
}

fn pipe_name_wide() -> Vec<u16> {
    pipe_name_string()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// low word of a FACILITY_WIN32 HRESULT is the original win32 error code.
/// windows-rs wraps GetLastError as `HRESULT_FROM_WIN32`, so this recovers
/// the code to compare against `WIN32_ERROR` constants
const fn win32_code(e: &windows::core::Error) -> u32 {
    e.code().0 as u32 & 0xffff
}
