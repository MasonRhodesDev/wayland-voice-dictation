use super::WriteError;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

use wayland_client::{
    delegate_noop,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_registry, wl_seat::WlSeat},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
    zwp_input_method_v2::{Event as ImeEvent, ZwpInputMethodV2},
};

const MAX_COMMIT_BYTES: usize = 3500;
const POLL_SLICE_MS: u128 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Activate,
    Deactivate,
    Done,
    Unavailable,
}

#[derive(Debug, Default)]
struct Tracker {
    pending_activate: bool,
    pending_deactivate: bool,
    active: bool,
    done_count: u32,
    unavailable: bool,
}

impl Tracker {
    fn feed(&mut self, signal: Signal) {
        match signal {
            Signal::Activate => self.pending_activate = true,
            Signal::Deactivate => self.pending_deactivate = true,
            Signal::Unavailable => self.unavailable = true,
            Signal::Done => {
                if self.pending_activate {
                    self.active = true;
                }
                if self.pending_deactivate {
                    self.active = false;
                }
                self.pending_activate = false;
                self.pending_deactivate = false;
                self.done_count += 1;
            }
        }
    }

    fn commit_serial(&self) -> Option<u32> {
        (self.active && !self.unavailable).then_some(self.done_count)
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Tracker {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Tracker: ignore WlSeat);
delegate_noop!(Tracker: ZwpInputMethodManagerV2);

impl Dispatch<ZwpInputMethodV2, ()> for Tracker {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodV2,
        event: ImeEvent,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ImeEvent::Activate => state.feed(Signal::Activate),
            ImeEvent::Deactivate => state.feed(Signal::Deactivate),
            ImeEvent::Done => state.feed(Signal::Done),
            ImeEvent::Unavailable => state.feed(Signal::Unavailable),
            _ => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SessionEnd {
    Committed,
    Active,
    SlotTaken,
    NoActiveInput,
}

#[derive(Debug, PartialEq, Eq)]
enum SessionError {
    NoDisplay(String),
    NoSeat(String),
    NoManager,
    Io(String),
    AfterCommit(String),
}

impl From<SessionError> for WriteError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::NoDisplay(e) => {
                WriteError::Unavailable(format!("no wayland display: {e}"))
            }
            SessionError::NoSeat(e) => WriteError::Unavailable(format!("cannot bind wl_seat: {e}")),
            SessionError::NoManager => WriteError::Unavailable(
                "compositor does not expose zwp_input_method_manager_v2".to_string(),
            ),
            SessionError::Io(e) => WriteError::Unavailable(format!("wayland I/O error: {e}")),
            SessionError::AfterCommit(e) => WriteError::Failed(anyhow::anyhow!(
                "wayland round-trip after commit_string failed: {e}"
            )),
        }
    }
}

fn session(commit_text: Option<&str>, timeout: Duration) -> Result<SessionEnd, SessionError> {
    let conn = Connection::connect_to_env().map_err(|e| SessionError::NoDisplay(e.to_string()))?;
    let (globals, mut queue) = registry_queue_init::<Tracker>(&conn)
        .map_err(|e| SessionError::NoDisplay(e.to_string()))?;
    let qh = queue.handle();
    let seat: WlSeat =
        globals.bind(&qh, 1..=4, ()).map_err(|e| SessionError::NoSeat(e.to_string()))?;
    let manager: ZwpInputMethodManagerV2 =
        globals.bind(&qh, 1..=1, ()).map_err(|_| SessionError::NoManager)?;

    let mut state = Tracker::default();
    let input_method = manager.get_input_method(&seat, &qh, ());
    let io = |e: &dyn std::fmt::Display| SessionError::Io(e.to_string());
    queue.flush().map_err(|e| io(&e))?;

    let deadline = Instant::now() + timeout;
    let end = loop {
        queue.dispatch_pending(&mut state).map_err(|e| io(&e))?;
        if state.unavailable {
            break SessionEnd::SlotTaken;
        }
        if let Some(serial) = state.commit_serial() {
            let Some(text) = commit_text else {
                break SessionEnd::Active;
            };
            queue.roundtrip(&mut state).map_err(|e| io(&e))?;
            if state.commit_serial() == Some(serial) {
                input_method.commit_string(text.to_string());
                input_method.commit(serial);
                queue
                    .roundtrip(&mut state)
                    .map_err(|e| SessionError::AfterCommit(e.to_string()))?;
                break SessionEnd::Committed;
            }
            if !state.unavailable && Instant::now() < deadline {
                continue;
            }
        }
        if state.unavailable {
            break SessionEnd::SlotTaken;
        }
        let now = Instant::now();
        if now >= deadline {
            break SessionEnd::NoActiveInput;
        }
        queue.flush().map_err(|e| io(&e))?;
        if let Some(guard) = queue.prepare_read() {
            let mut pfd = libc::pollfd {
                fd: guard.connection_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let timeout_ms = (deadline - now).as_millis().clamp(1, POLL_SLICE_MS) as i32;
            if unsafe { libc::poll(&mut pfd, 1, timeout_ms) } > 0 {
                let _ = guard.read();
            }
        }
    };

    input_method.destroy();
    let _ = queue.flush();
    Ok(end)
}

fn commit_outcome(end: SessionEnd, activate_timeout: Duration) -> Result<(), WriteError> {
    match end {
        SessionEnd::Committed => Ok(()),
        SessionEnd::SlotTaken => Err(WriteError::Unavailable(
            "another input method (fcitx5, ibus) owns the zwp_input_method_v2 slot".to_string(),
        )),
        SessionEnd::NoActiveInput | SessionEnd::Active => Err(WriteError::Unavailable(format!(
            "the focused window activated no text input within {} ms \
             (no text-input-v3, for example XWayland or Electron without --enable-wayland-ime)",
            activate_timeout.as_millis()
        ))),
    }
}

fn check_length(text: &str) -> Result<(), WriteError> {
    if text.len() > MAX_COMMIT_BYTES {
        return Err(WriteError::Unavailable(format!(
            "text too long for one commit_string ({} bytes > {MAX_COMMIT_BYTES})",
            text.len()
        )));
    }
    Ok(())
}

pub(super) fn commit(text: &str, activate_timeout: Duration) -> Result<(), WriteError> {
    check_length(text)?;
    commit_outcome(session(Some(text), activate_timeout)?, activate_timeout)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SlotStatus {
    FreeActive,
    Free,
    Taken,
    Unusable(String),
}

impl std::fmt::Display for SlotStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SlotStatus::FreeActive => {
                f.write_str("input-method slot free; the focused window activated a text input")
            }
            SlotStatus::Free => f.write_str(
                "input-method slot free (the focused window did not activate a text input)",
            ),
            SlotStatus::Taken => {
                f.write_str("UNAVAILABLE: another input method owns the slot, so it falls through")
            }
            SlotStatus::Unusable(why) => write!(f, "UNUSABLE: {why}"),
        }
    }
}

fn slot_status(result: Result<SessionEnd, SessionError>) -> SlotStatus {
    match result {
        Ok(SessionEnd::Active | SessionEnd::Committed) => SlotStatus::FreeActive,
        Ok(SessionEnd::NoActiveInput) => SlotStatus::Free,
        Ok(SessionEnd::SlotTaken) => SlotStatus::Taken,
        Err(e) => match WriteError::from(e) {
            WriteError::Unavailable(why) => SlotStatus::Unusable(why),
            WriteError::Failed(e) => SlotStatus::Unusable(e.to_string()),
        },
    }
}

pub(super) fn probe_slot(timeout: Duration) -> SlotStatus {
    slot_status(session(None, timeout))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMEOUT: Duration = Duration::from_millis(300);

    fn feed(signals: &[Signal]) -> Tracker {
        let mut t = Tracker::default();
        for &s in signals {
            t.feed(s);
        }
        t
    }

    fn is_unavailable(result: Result<(), WriteError>) -> bool {
        matches!(result, Err(WriteError::Unavailable(_)))
    }

    #[test]
    fn the_first_done_before_any_activate_is_not_a_commit_point() {
        assert_eq!(feed(&[Signal::Done]).commit_serial(), None);
    }

    #[test]
    fn an_activate_counts_only_once_its_done_arrives_and_commits_with_the_done_count() {
        assert_eq!(feed(&[Signal::Done, Signal::Activate]).commit_serial(), None);
        assert_eq!(feed(&[Signal::Done, Signal::Activate, Signal::Done]).commit_serial(), Some(2));
    }

    #[test]
    fn a_deactivate_withdraws_the_commit_point() {
        let t = feed(&[Signal::Activate, Signal::Done, Signal::Deactivate, Signal::Done]);
        assert_eq!(t.commit_serial(), None);
        assert_eq!(t.done_count, 2);
    }

    #[test]
    fn a_taken_slot_never_commits() {
        let t = feed(&[Signal::Activate, Signal::Done, Signal::Unavailable]);
        assert_eq!(t.commit_serial(), None);
    }

    #[test]
    fn a_compositor_without_the_protocol_falls_through() {
        let err = WriteError::from(SessionError::NoManager);
        assert!(matches!(err, WriteError::Unavailable(ref m) if m.contains("zwp_input_method")));
    }

    #[test]
    fn a_missing_display_seat_or_broken_socket_falls_through() {
        for e in [
            SessionError::NoDisplay("x".into()),
            SessionError::NoSeat("x".into()),
            SessionError::Io("x".into()),
        ] {
            assert!(matches!(WriteError::from(e), WriteError::Unavailable(_)));
        }
    }

    #[test]
    fn a_failure_after_the_commit_stops_the_chain() {
        let err = WriteError::from(SessionError::AfterCommit("broken pipe".into()));
        assert!(matches!(err, WriteError::Failed(_)));
    }

    #[test]
    fn another_input_method_owning_the_slot_falls_through() {
        assert!(is_unavailable(commit_outcome(SessionEnd::SlotTaken, TIMEOUT)));
    }

    #[test]
    fn no_focused_text_input_falls_through() {
        let result = commit_outcome(SessionEnd::NoActiveInput, TIMEOUT);
        assert!(matches!(result, Err(WriteError::Unavailable(ref m)) if m.contains("300 ms")));
    }

    #[test]
    fn a_commit_is_success() {
        assert!(commit_outcome(SessionEnd::Committed, TIMEOUT).is_ok());
    }

    #[test]
    fn long_text_falls_through_before_binding_the_slot() {
        assert!(check_length(&"a".repeat(MAX_COMMIT_BYTES)).is_ok());
        let err = check_length(&"a".repeat(MAX_COMMIT_BYTES + 1)).unwrap_err();
        assert!(matches!(err, WriteError::Unavailable(ref m) if m.contains("too long")));
    }

    #[test]
    fn the_slot_status_flags_problems() {
        assert_eq!(slot_status(Ok(SessionEnd::SlotTaken)), SlotStatus::Taken);
        assert_eq!(slot_status(Ok(SessionEnd::NoActiveInput)), SlotStatus::Free);
        assert_eq!(slot_status(Ok(SessionEnd::Active)), SlotStatus::FreeActive);
        assert!(matches!(slot_status(Err(SessionError::NoManager)), SlotStatus::Unusable(_)));
        assert!(SlotStatus::Taken.to_string().starts_with("UNAVAILABLE"));
        assert!(SlotStatus::Unusable("x".into()).to_string().starts_with("UNUSABLE"));
    }

    #[test]
    #[ignore = "needs a nested headless compositor, see super::nested"]
    fn a_compositor_with_no_focused_text_input_falls_through_without_committing() {
        super::super::nested::require_nested_compositor();
        let result = commit("nested compositor probe", TIMEOUT);
        assert!(
            matches!(result, Err(WriteError::Unavailable(ref m)) if m.contains("no text input")),
            "{result:?}"
        );
        assert_eq!(probe_slot(TIMEOUT), SlotStatus::Free);
    }
}
