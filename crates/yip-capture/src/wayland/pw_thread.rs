//! the stop handshake for a thread running its own PipeWire loop

use std::thread::JoinHandle;

use pipewire as pw;

/// sends `stop` to a loop thread and waits for it to end
///
/// joining keeps whatever the thread owns, wgpu objects included, from
/// outliving the caller. `pw::channel` sends succeed whether or not the loop
/// still runs, so a failed send means the signal never arrived. joining then
/// would block forever, so the thread is left running and logged
pub fn stop<T>(commands: &pw::channel::Sender<T>, stop: T, thread: JoinHandle<()>) {
  // owned, since join consumes the handle the name borrows from
  let name = thread.thread().name().map(str::to_owned);
  if commands.send(stop).is_err() {
    tracing::error!(thread = ?name, "PipeWire loop missed its stop signal, left running");
    return;
  }
  // a panic on the loop thread is a bug, raised here as it is under the
  // release profile's panic = "abort"
  if let Err(payload) = thread.join() {
    std::panic::resume_unwind(payload);
  }
}
