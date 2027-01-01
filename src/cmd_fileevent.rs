//! `fileevent`, `fcopy` and the readiness of channels — the part of
//! `generic/tclIO.c` the event loop ([`crate::cmd_after`]) serves.
//!
//! What a channel waits for is the union of its `fileevent` scripts, the
//! background copies it takes part in, the connections its `socket -server`
//! accepts and the output a non-blocking device had no room for. [`poll`] asks
//! the operating system which of those are ready and queues them;
//! [`next`] takes one off, doing what needs no script itself and answering
//! the script to run for what does.
//!
//! Input a channel has already buffered is as ready as input the device has
//! (`ChannelTimerProc`), unless the last input command found too little of it.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;

use crate::cmd_channel::{self as channel, TCL_READABLE, TCL_WRITABLE};
use crate::runtime::Output;

/// A script one channel's readiness runs.
struct Handler {
    channel: usize,
    mask: i32,
    script: String,
}

/// A `fcopy -command` in progress (`CopyState`).
struct Copy {
    input: usize,
    output: usize,
    /// Characters still to copy; `None` for all there are.
    left: Option<i64>,
    total: i64,
    command: String,
}

#[derive(Default)]
struct Events {
    handlers: Vec<Handler>,
    copies: Vec<Copy>,
    /// What the last [`poll`] found ready and nothing has served yet.
    ready: VecDeque<(usize, i32)>,
}

thread_local! {
    static EVENTS: RefCell<Events> = RefCell::new(Events::default());
}

fn events<T>(f: impl FnOnce(&mut Events) -> T) -> T {
    EVENTS.with(|e| f(&mut e.borrow_mut()))
}

/// A script the event loop is to run, and what its failure ends.
pub(crate) struct Due {
    pub script: String,
    pub on_error: OnError,
}

pub(crate) enum OnError {
    /// A `fileevent` script's: the handler goes.
    Forget(usize, i32),
    /// A `socket -server` command's: the new connection is closed.
    Close(usize),
    Nothing,
}

impl OnError {
    pub(crate) fn run(self) {
        match self {
            OnError::Forget(id, mask) => set_handler(id, mask, ""),
            OnError::Close(id) => {
                let _ = channel::unregister(id);
            }
            OnError::Nothing => {}
        }
    }
}

// ── fileevent ────────────────────────────────────────────────────────────

/// `fileevent channel event ?script?` (`Tcl_FileEventObjCmd`).
pub(crate) fn fileevent(words: &[String]) -> Result<String, String> {
    let (mask, side) = match crate::cmd_string::resolve(&words[1], &["readable", "writable"]) {
        Some("readable") => (TCL_READABLE, "readable"),
        Some(_) => (TCL_WRITABLE, "writable"),
        None => {
            let code = crate::list::join(&["TCL", "LOOKUP", "INDEX", "event name", &words[1]]);
            return Err(crate::runtime::coded(
                &code,
                &format!(
                    "bad event name \"{}\": must be readable or writable",
                    words[1]
                ),
            ));
        }
    };
    let id = channel::resolve(&words[0])?;
    if channel::mode_of(id) & mask == 0 {
        return Err(format!("channel is not {side}"));
    }
    match words.get(2) {
        Some(script) => {
            set_handler(id, mask, script);
            Ok(String::new())
        }
        None => Ok(handler(id, mask).unwrap_or_default()),
    }
}

fn handler(id: usize, mask: i32) -> Option<String> {
    events(|e| {
        e.handlers
            .iter()
            .find(|h| h.channel == id && h.mask == mask)
            .map(|h| h.script.clone())
    })
}

/// An empty script removes the handler.
fn set_handler(id: usize, mask: i32, script: &str) {
    events(|e| {
        e.handlers.retain(|h| h.channel != id || h.mask != mask);
        if !script.is_empty() {
            e.handlers.push(Handler {
                channel: id,
                mask,
                script: script.to_string(),
            });
        }
    });
}

/// A channel was closed: its handlers and copies go with it. The other end of
/// a copy is an ordinary channel again (`StopCopy`).
pub(crate) fn forget(id: usize) {
    let stopped = events(|e| {
        e.handlers.retain(|h| h.channel != id);
        e.ready.retain(|(channel, _)| *channel != id);
        let (gone, kept) = std::mem::take(&mut e.copies)
            .into_iter()
            .partition::<Vec<_>, _>(|c| c.input == id || c.output == id);
        e.copies = kept;
        gone
    });
    for copy in stopped {
        channel::end_copy(copy.input, copy.output);
    }
}

// ── fcopy ────────────────────────────────────────────────────────────────

/// Whether a background copy is reading from (`TCL_READABLE`) or writing to
/// (`TCL_WRITABLE`) the channel.
pub(crate) fn is_copying(id: usize, mask: i32) -> bool {
    events(|e| {
        e.copies.iter().any(|c| {
            (mask == TCL_READABLE && c.input == id) || (mask == TCL_WRITABLE && c.output == id)
        })
    })
}

/// `fcopy input output ?-size size? ?-command callback?` (`Tcl_FcopyObjCmd`,
/// `TclCopyChannel`), with the argument count already checked.
pub(crate) fn fcopy(words: &[String], sink: &Output) -> Result<String, String> {
    let input = channel::resolve_readable(&words[0])?;
    let output = channel::resolve_writable(&words[1])?;
    let mut left = None;
    let mut command = None;
    for pair in words[2..].chunks(2) {
        match crate::cmd_string::resolve(&pair[0], &["-size", "-command"]) {
            Some("-size") => left = Some(crate::list::wide(&pair[1])?).filter(|n| *n >= 0),
            Some(_) => command = Some(pair[1].clone()),
            None => {
                return Err(format!(
                    "bad option \"{}\": must be -size or -command",
                    pair[0]
                ))
            }
        }
    }
    for (id, mask, name) in [
        (input, TCL_READABLE, &words[0]),
        (output, TCL_WRITABLE, &words[1]),
    ] {
        if is_copying(id, mask) {
            return Err(format!("channel \"{name}\" is busy"));
        }
    }
    let mut copy = Copy {
        input,
        output,
        left,
        total: 0,
        command: String::new(),
    };
    channel::begin_copy(input, output, command.is_some())?;
    if let Some(command) = command {
        copy.command = command;
        events(|e| e.copies.push(copy));
        return Ok(String::new());
    }
    let outcome = loop {
        match step(&mut copy, sink) {
            Ok(true) => break Ok(copy.total.to_string()),
            Ok(false) => {}
            Err(message) => break Err(message),
        }
    };
    channel::end_copy(input, output);
    outcome
}

/// Copy one buffer. Answers whether the copy is over.
fn step(copy: &mut Copy, sink: &Output) -> Result<bool, String> {
    let most = channel::buffer_size(copy.input);
    let want = copy.left.map_or(most, |left| left.min(most));
    if want == 0 {
        return Ok(true);
    }
    let (text, failed) = channel::read_for_copy(copy.input, want);
    let count = text.chars().count() as i64;
    if count > 0 {
        channel::write_for_copy(copy.output, &text, sink)?;
        copy.total += count;
        copy.left = copy.left.map(|left| left - count);
    }
    match failed {
        Some(message) => Err(message),
        None => Ok(copy.left == Some(0) || channel::at_eof(copy.input)),
    }
}

/// Serve the background copy reading `input`: its callback, once it is over.
fn serve_copy(input: usize, sink: &Output) -> Option<Due> {
    let at = |e: &Events| e.copies.iter().position(|c| c.input == input);
    let mut copy = events(|e| at(e).map(|i| e.copies.swap_remove(i)))?;
    let mut words =
        crate::list::split(&copy.command).unwrap_or_else(|_| vec![copy.command.clone()]);
    let failure = match step(&mut copy, sink) {
        Ok(false) => {
            events(|e| e.copies.push(copy));
            return None;
        }
        Ok(true) => None,
        Err(message) => Some(message),
    };
    channel::end_copy(copy.input, copy.output);
    words.push(copy.total.to_string());
    words.extend(failure);
    Some(Due {
        script: crate::list::join(&words),
        on_error: OnError::Nothing,
    })
}

// ── readiness ────────────────────────────────────────────────────────────

/// What each channel is waiting for.
fn interest() -> Vec<(usize, i32)> {
    let mut all = channel::waiting();
    events(|e| {
        for h in &e.handlers {
            all.push((h.channel, h.mask));
        }
        for c in &e.copies {
            // Nothing more is read while the output still holds the last buffer.
            if !channel::is_flushing(c.output) {
                all.push((c.input, TCL_READABLE));
            }
        }
    });
    all.sort_unstable();
    all.dedup();
    all
}

/// Whether any channel event can still happen.
pub(crate) fn pending() -> bool {
    !interest().is_empty()
}

/// Whether an event is queued.
pub(crate) fn queued() -> bool {
    events(|e| !e.ready.is_empty())
}

/// Queue what is ready, waiting up to `timeout` for the first (`None`: for as
/// long as it takes). Answers whether anything is queued.
pub(crate) fn poll(timeout: Option<Duration>) -> bool {
    let wanted = interest();
    let mut fds: Vec<libc::pollfd> = Vec::new();
    let mut owners: Vec<(usize, i32)> = Vec::new();
    let mut ready: Vec<(usize, i32)> = Vec::new();
    for (id, mask) in wanted {
        let finished = events(|e| e.copies.iter().any(|c| c.input == id && c.left == Some(0)));
        let handles = channel::handles(id, mask);
        if handles.is_empty() || finished || (mask == TCL_READABLE && channel::has_input(id)) {
            ready.push((id, mask));
            continue;
        }
        for fd in handles {
            fds.push(libc::pollfd {
                fd,
                events: match mask {
                    TCL_READABLE => libc::POLLIN,
                    _ => libc::POLLOUT,
                },
                revents: 0,
            });
            owners.push((id, mask));
        }
    }
    let wait = match timeout {
        _ if !ready.is_empty() => 0,
        // Rounded up, so that a timer is due once the wait for it is over.
        Some(t) => i32::try_from(t.as_micros().div_ceil(1000)).unwrap_or(i32::MAX),
        None => -1,
    };
    // SAFETY: `fds` is a vector of initialised `pollfd`s of the length given.
    unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait) };
    let hit = fds.iter().zip(&owners).filter(|(fd, _)| fd.revents != 0);
    ready.extend(hit.map(|(_, owner)| *owner));
    ready.dedup();
    events(|e| {
        e.ready.extend(ready);
        !e.ready.is_empty()
    })
}

/// Serve the next queued event: `None` when none is queued, and the script it
/// runs, if it runs one.
pub(crate) fn next(sink: &Output) -> Option<Option<Due>> {
    let (id, mask) = events(|e| e.ready.pop_front())?;
    if mask == TCL_WRITABLE && channel::is_flushing(id) {
        let _ = channel::flush(id);
        return Some(None);
    }
    if mask == TCL_READABLE {
        if is_copying(id, TCL_READABLE) {
            return Some(serve_copy(id, sink));
        }
        if let Some((script, made)) = crate::cmd_socket::accept(id) {
            return Some(Some(Due {
                script,
                on_error: OnError::Close(made),
            }));
        }
    }
    Some(handler(id, mask).map(|script| Due {
        script,
        on_error: OnError::Forget(id, mask),
    }))
}
