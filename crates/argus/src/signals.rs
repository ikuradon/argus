//! SIGTERM and SIGINT for `argus ingest`.
//!
//! The handler only stores to an atomic flag, which is async-signal-safe. The ingest loop stops
//! at a batch boundary, and a supervisor thread bounds the whole shutdown
//! (`argus_obs::shutdown::watch`).

use std::time::Duration;

extern "C" fn on_signal(_: libc::c_int) {
  argus_obs::shutdown::request();
}

/// `one_shot`: the run is `--once` or a metadata restore, so a stop before it finished is a failure.
pub fn install(bound: Duration, one_shot: bool) -> anyhow::Result<()> {
  argus_obs::shutdown::watch(bound, i32::from(one_shot));
  for signal in [libc::SIGTERM, libc::SIGINT] {
    // SAFETY: `sigaction` is given a zeroed struct with a handler that only performs an atomic
    // store; SA_RESTART keeps interrupted system calls transparent to the rest of the process.
    let status = unsafe {
      let mut action: libc::sigaction = std::mem::zeroed();
      action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
      action.sa_flags = libc::SA_RESTART;
      libc::sigemptyset(&mut action.sa_mask);
      libc::sigaction(signal, &action, std::ptr::null_mut())
    };
    anyhow::ensure!(
      status == 0,
      "cannot install the shutdown signal handler: {}",
      std::io::Error::last_os_error()
    );
  }
  Ok(())
}
