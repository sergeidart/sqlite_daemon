//! One instance of a Windows named pipe, for the server side, with blocking
//! calls. This is the only place of the listener that calls Windows itself:
//! every `unsafe` is here, each with its reason, and `pipes.rs` forbids it.
//!
//! No call here gives Windows memory to fill later. A read or a write
//! returns only when Windows has finished it, so nothing of ours can be freed
//! or changed while Windows still uses it.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::IO::CancelSynchronousIo;

/// The buffers Windows keeps for each direction of an instance.
const BUFFER: u32 = 64 * 1024;

/// What waiting for a client gave.
pub enum Client {
    Connected,
    /// It came and left before the wait, or the wait was cancelled: nothing
    /// to serve, and nothing wrong with the instance. Disconnect and wait again.
    Gone,
}

pub struct PipeInstance {
    /// Owns the handle and closes it when the instance is dropped.
    file: File,
}

impl PipeInstance {
    /// A new instance of the pipe with this name, for clients of this
    /// computer only.
    pub fn create(pipe_name: &str) -> io::Result<Self> {
        let name: Vec<u16> = pipe_name.encode_utf16().chain([0]).collect();
        // SAFETY: `name` is a null-terminated UTF-16 text that lives through
        // the call. The other arguments are plain numbers, and no security
        // attributes are passed.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER,
                BUFFER,
                0,
                None,
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.0.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the handle was made just above, is valid, and nothing else
        // has it. From here the standard library owns it and closes it once.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle.0 as _) };
        Ok(Self {
            file: File::from(owned),
        })
    }

    /// The handle for one call. It is only lent: `self` outlives the call.
    fn handle(&self) -> HANDLE {
        HANDLE(self.file.as_raw_handle() as _)
    }

    /// Waits until a client is connected to this instance.
    pub fn wait_for_client(&self) -> io::Result<Client> {
        // SAFETY: the handle is the open pipe of `self`, which lives through
        // the call. Without an OVERLAPPED the call returns only when it is
        // done, so Windows keeps nothing of ours.
        match unsafe { ConnectNamedPipe(self.handle(), None) } {
            Ok(()) => Ok(Client::Connected),
            // The client came before the call and is connected.
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(Client::Connected),
            Err(e) if e.code() == ERROR_NO_DATA.to_hresult() => Ok(Client::Gone),
            Err(e) if e.code() == ERROR_OPERATION_ABORTED.to_hresult() => Ok(Client::Gone),
            Err(e) => Err(e.into()),
        }
    }

    /// Ends the connection and makes the instance ready to wait again.
    pub fn disconnect(&self) {
        // SAFETY: as in `wait_for_client`.
        let _ = unsafe { DisconnectNamedPipe(self.handle()) };
    }
}

/// Cancels the current blocking call of this pipe's dedicated thread.
pub fn cancel(thread: &std::thread::JoinHandle<()>) {
    // SAFETY: borrowing the join handle keeps the Windows thread handle valid.
    let _ = unsafe { CancelSynchronousIo(HANDLE(thread.as_raw_handle() as _)) };
}

// Reads and writes are those of the standard library's file. They take
// `&self` so that another thread can hold the instance to cancel them.
impl Read for &PipeInstance {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        (&self.file).read(buffer)
    }
}

impl Write for &PipeInstance {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        (&self.file).write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
