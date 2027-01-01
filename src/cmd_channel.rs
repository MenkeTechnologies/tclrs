//! Channels: the generic layer, and the commands a script reaches it through.
//!
//! Tcl's I/O is two layers, and the split is load-bearing rather than
//! decorative. `generic/tclIO.c` owns everything a channel does that has
//! nothing to do with where the bytes come from — the name, the reference
//! count, the encoding, the end-of-line translation, the buffering mode, the
//! end-of-file rule — and a *driver* owns only `read`, `write`, `seek` and
//! `close`. A driver is a `Tcl_ChannelType`, a table of function pointers
//! (`generic/tcl.h:1445-1494`), and the whole of `tclUnixChan.c`,
//! `tclUnixPipe.c` and Tk's own console channel are drivers in that sense.
//!
//! This module is the generic layer. [`Device`] is the driver interface, with
//! one implementation here per device this crate can open by itself — a file,
//! and the three the process was started with. The other implementation is
//! `tk::channel::Driver`, behind the `tk` feature, which forwards to a
//! `Tcl_ChannelType` Tk supplied — so a channel Tk creates lives in the same
//! table, answers to the same `fconfigure` and is written to by the same `puts`
//! as one a script opened.
//!
//! # Where the table lives
//!
//! One table per thread, exactly as Tcl's is: `tclIO.c` reaches its channel
//! list, and all three standard channels, through
//! `ThreadSpecificData *tsdPtr = TCL_TSD_INIT(&dataKey)`
//! (`generic/tclIO.c:1607`, `:724`, `:768`). A test that opens a file and a
//! test that redirects stdout therefore cannot see each other's channels even
//! though `cargo test` runs them in one process, which is the same isolation
//! two threads of a Tcl program get.
//!
//! # What is not here
//!
//! * **Stacked channels.** `Tcl_StackChannel` (`generic/tclIO.c:1796`) puts one
//!   driver on top of another and is how `zlib push` and `tls` work; every
//!   `topChanPtr` / `bottomChanPtr` hop in `tclIO.c` exists for it. There is
//!   one driver per channel here, and the slot is refused rather than faked.
//! * **Non-blocking I/O and background flushing.** `-blocking` is recorded and
//!   reported, and refused when set to `0`: a channel that answers "non-blocking"
//!   and then blocks anyway would be worse than one that says it cannot.
//! * **Encodings other than UTF-8 and ISO 8859-1.** Those two are what
//!   `-translation binary` and the default need; `Tcl_GetEncoding`'s table of
//!   the rest is not ported, and naming another one is refused by name.
//! * **`-eofchar` and `-profile`**, which are reported at their defaults and
//!   refused when set.
//!
//! # Re-entrancy
//!
//! A driver proc may call back into this layer, and one that Tk supplies does:
//! its console `outputProc` builds a `tk::ConsoleOutput` command and evaluates
//! it (`tk9.0.4/generic/tkConsole.c:520-536`), and that script can write to a
//! channel again. Every path that calls a driver for *writing*, *closing* or
//! *watching* therefore goes through `with_device_detached`, which lends the
//! device out and puts it back rather than holding the table's borrow across
//! the call.
//!
//! The *read* path does not, and is the one place a re-entrant driver would
//! still be a panic rather than an answer. It is deliberate: reading needs the
//! channel's translation and encoding state as well as its device, so lending
//! only the device out would not be enough, and no driver here or in Tk reads
//! re-entrantly — Tk's console `inputProc` returns end of file and nothing else
//! (`tk9.0.4/generic/tkConsole.c:559-568`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use fusevm::{Op, Value, VM};

use crate::cmd_encoding::Profile;
use crate::compiler::{ext, CompileError, Compiler};
use crate::parser::Word;
use crate::runtime::{place_at, to_tcl_string, Output, TclError};

// ── the driver interface ─────────────────────────────────────────────────

/// `TCL_READABLE` (`generic/tcl.h:1349`).
pub const TCL_READABLE: i32 = 1 << 1;
/// `TCL_WRITABLE` (`generic/tcl.h:1350`).
pub const TCL_WRITABLE: i32 = 1 << 2;
/// `TCL_EXCEPTION` (`generic/tcl.h:1351`).
pub const TCL_EXCEPTION: i32 = 1 << 3;

/// `TCL_STDIN` (`generic/tcl.h:1359`).
pub const TCL_STDIN: i32 = 1 << 1;
/// `TCL_STDOUT` (`generic/tcl.h:1360`).
pub const TCL_STDOUT: i32 = 1 << 2;
/// `TCL_STDERR` (`generic/tcl.h:1361`).
pub const TCL_STDERR: i32 = 1 << 3;

/// `CHANNELBUFFER_DEFAULT_SIZE` (`generic/tclIO.h:67`), which is what
/// `Tcl_CreateChannel` puts in `statePtr->bufSize`
/// (`generic/tclIO.c:1698`) and what `fconfigure -buffersize` reports.
pub const DEFAULT_BUFFER_SIZE: i64 = 4096;

/// Where a seek starts from — `SEEK_SET`, `SEEK_CUR`, `SEEK_END`, which is what
/// `Tcl_Seek`'s `mode` argument is (`generic/tclIO.c:7161-7166`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Whence {
    Start,
    Current,
    End,
}

/// One device behind a channel: the four operations `Tcl_ChannelType` calls a
/// driver for, and the two questions the generic layer asks about it.
///
/// The signatures are the driver procs', reshaped to Rust's error convention:
/// `Tcl_DriverInputProc` and `Tcl_DriverOutputProc` return a byte count and
/// write an errno through `errorCodePtr` (`generic/tcl.h:1402-1407`), and every
/// caller here wants the message rather than the number.
pub trait Device {
    /// `typeName` (`generic/tcl.h:1446`) — `file`, `console`, and so on.
    fn type_name(&self) -> &str;

    /// `inputProc`. Zero bytes means end of file, which is the only way a
    /// driver can report one (`generic/tclIO.c`'s `ChanRead`).
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String>;

    /// `outputProc`.
    fn write(&mut self, buf: &[u8]) -> Result<usize, String>;

    /// `wideSeekProc`. `None` from [`Device::seekable`] means the driver has
    /// no seek proc at all, which is what makes `seek stdin 0` an error.
    fn seek(&mut self, _offset: i64, _whence: Whence) -> Result<i64, String> {
        Err("illegal seek".to_string())
    }

    /// Whether the driver has a `wideSeekProc`. A channel whose driver has none
    /// reports `error during seek on "%s": illegal seek`
    /// (`generic/tclIO.c:7183-7189`).
    fn seekable(&self) -> bool {
        false
    }

    /// `close2Proc`, called once when the last reference goes.
    fn close(&mut self) -> Result<(), String>;

    /// `getHandleProc` — the operating-system handle, when there is one.
    /// `Tcl_GetChannelHandle` answers `TCL_ERROR` when there is not
    /// (`generic/tclIO.c:2397-2420`).
    fn handle(&self, _direction: i32) -> Option<isize> {
        None
    }

    /// Every descriptor whose readiness is the channel's: more than one for a
    /// server listening on several addresses.
    fn handles(&self, direction: i32) -> Vec<i32> {
        self.handle(direction)
            .map(|fd| fd as i32)
            .into_iter()
            .collect()
    }

    /// `blockModeProc`. A driver without one leaves the mode to the generic
    /// layer.
    fn set_blocking(&mut self, _on: bool) -> Result<(), String> {
        Ok(())
    }

    /// Whether what is written goes to the script's output, for the sink to
    /// write in its place.
    fn is_process_stdout(&self) -> bool {
        false
    }

    /// `truncateProc`.
    fn truncate(&mut self, _length: i64) -> Result<(), String> {
        Err(crate::errorcode::errno_text(libc::EINVAL))
    }

    /// `close2Proc` for one side of the channel, an error for a driver that has
    /// no half-close.
    fn close_side(&mut self, _direction: i32) -> Result<(), String> {
        // `FileClose2Proc` answers `EINVAL`, which nothing puts into words.
        Err(String::new())
    }

    /// What is left to say once the device is closed: how a command pipeline's
    /// processes ended. `waits` is whether the channel was blocking, which is
    /// whether anything waits for them.
    fn outcome(&mut self, _waits: bool) -> Result<(), TclError> {
        Ok(())
    }

    /// The processes behind a command pipeline.
    fn pids(&self) -> Vec<u32> {
        Vec::new()
    }

    /// A connection waiting on a server socket, and the command to hear of it.
    fn accept(&mut self) -> Option<(std::os::fd::OwnedFd, String)> {
        None
    }

    /// The names of the driver's own options.
    fn options(&self) -> DeviceOptions {
        DeviceOptions::default()
    }

    /// `watchProc`, told which events the generic layer is interested in.
    /// Called by [`create_channel_handler`] and [`delete_channel_handler`],
    /// which is the only path in `tclIO.c` that reaches it too
    /// (`generic/tclIO.c:8874-8949`).
    fn watch(&mut self, _mask: i32) {}

    /// `setOptionProc`, when the driver has one. `None` — the default — is a
    /// driver with a NULL `setOptionProc`, and is what turns an unrecognised
    /// option into `Tcl_BadChannelOption`'s error
    /// (`generic/tclIO.c:8463-8468`).
    fn set_option(&mut self, _name: &str, _value: &str) -> Option<Result<(), String>> {
        None
    }

    /// `getOptionProc`, when the driver has one (`generic/tclIO.c:8100-8110`).
    fn get_option(&mut self, _name: &str) -> Option<Result<String, String>> {
        None
    }

    /// The address of the `Tcl_ChannelType` this device forwards to, when it
    /// forwards to one. `Tcl_GetChannelType` has to return the very pointer the
    /// driver registered, because Tk finds its console channel by comparing
    /// addresses (`tk9.0.4/generic/tkConsole.c:361-366`).
    ///
    /// An address rather than a typed pointer, so that the generic layer stays
    /// free of the C ABI: the one caller that needs the type casts it back.
    fn driver_table(&self) -> Option<usize> {
        None
    }

    /// `chanPtr->instanceData` (`generic/tclIO.c:1637`), for
    /// `Tcl_GetChannelInstanceData`.
    fn instance_data(&self) -> Option<usize> {
        None
    }
}

/// The option names a driver adds to the generic ones.
#[derive(Default)]
pub struct DeviceOptions {
    /// Those `fconfigure channel` lists with their values.
    pub listed: &'static [&'static str],
    /// Those a script may ask for.
    pub readable: &'static [&'static str],
    /// Those a script may set.
    pub writable: &'static [&'static str],
}

// ── end-of-line translation and buffering ────────────────────────────────

/// `TclEolTranslation` (`generic/tclIO.h:31-36`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Translation {
    /// `TCL_TRANSLATE_AUTO`: on input, any of `\n`, `\r` and `\r\n` ends a
    /// line. Not a valid *output* mode — `Tcl_SetChannelOption` maps `auto` on
    /// the write side to the platform's own (`generic/tclIO.c:8427-8438`).
    Auto,
    /// `TCL_TRANSLATE_LF`, and `TCL_PLATFORM_TRANSLATION` on anything but
    /// Windows (`generic/tcl.h`).
    Lf,
    /// `TCL_TRANSLATE_CR`.
    Cr,
    /// `TCL_TRANSLATE_CRLF`.
    Crlf,
}

impl Translation {
    /// The word `fconfigure -translation` answers with.
    fn name(self) -> &'static str {
        match self {
            Translation::Auto => "auto",
            Translation::Lf => "lf",
            Translation::Cr => "cr",
            Translation::Crlf => "crlf",
        }
    }
}

/// The three states `CHANNEL_LINEBUFFERED` and `CHANNEL_UNBUFFERED` encode
/// between them (`generic/tclIO.h`, and `Tcl_SetChannelOption`'s `-buffering`
/// arm at `generic/tclIO.c:8237-8255`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Buffering {
    Full,
    Line,
    None,
}

impl Buffering {
    fn name(self) -> &'static str {
        match self {
            Buffering::Full => "full",
            Buffering::Line => "line",
            Buffering::None => "none",
        }
    }
}

/// The encodings this layer converts between.
///
/// The two the channel machinery itself needs have their own arms because they
/// are what every channel starts as and what `-translation binary` switches to,
/// and because both are a straight walk over the bytes with no table to consult.
/// Everything else goes through [`crate::cmd_encoding`], which owns the tables
/// and the ported conversion procs, so `fconfigure -encoding` accepts exactly
/// the set `encoding names` lists.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Encoding {
    /// The system encoding on every platform this runs on, and what
    /// `Tcl_CreateChannel` installs (`generic/tclIO.c:1667-1668`).
    Utf8,
    /// What `-translation binary` switches to
    /// (`generic/tclIO.c:8392-8393`, `:8441-8442`): one byte, one character.
    Iso8859_1,
    /// Any other encoding `encoding names` offers, by the name that list holds
    /// — which is why this is a `&'static str` and not a `String`.
    Named(&'static str),
}

impl Encoding {
    fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Iso8859_1 => "iso8859-1",
            Encoding::Named(name) => name,
        }
    }
}

// ── the channel ──────────────────────────────────────────────────────────

/// A channel: `Channel` and `ChannelState` of `generic/tclIO.h` with the
/// stacking fields dropped, since there is one driver per channel here.
struct Channel {
    /// `statePtr->channelName` (`generic/tclIO.c:1659`).
    name: String,
    device: Box<dyn Device>,
    /// `statePtr->flags & (TCL_READABLE|TCL_WRITABLE)`, which is the `mask`
    /// `Tcl_CreateChannel` was given (`generic/tclIO.c:1660`).
    mode: i32,
    /// `statePtr->refCount` (`generic/tclIO.c:1687`): how many interpreters
    /// have the channel registered, plus one artificial reference for a
    /// standard channel (`generic/tclIO.c:782-793`).
    ref_count: isize,
    input_translation: Translation,
    output_translation: Translation,
    encoding: Encoding,
    buffering: Buffering,
    buffer_size: i64,
    blocking: bool,
    profile: Profile,
    /// `inEofChar` (`generic/tclIO.h`): the character that ends the input.
    eof_char: Option<char>,

    /// Bytes read from the device whose characters no script has taken.
    raw: Vec<u8>,
    /// The characters the first `decoded` bytes of `raw` spell, untranslated.
    text: String,
    decoded: usize,
    /// How much of `text` has been taken, in bytes.
    at: usize,
    /// The bytes after `decoded` are no character, under a strict profile.
    illegal: bool,
    /// The bytes after `decoded` are the start of a character, and the device
    /// has to be read for the rest.
    undecodable: bool,
    /// `CHANNEL_EOF` (`generic/tclIO.h`): the device answered the last input
    /// command with zero bytes.
    device_eof: bool,
    /// `CHANNEL_STICKY_EOF`: the next character is `eof_char`.
    at_eof_char: bool,
    /// The last read of the device brought less than it was asked for. A
    /// channel that does not wait takes that to be all there is.
    short: bool,
    /// `CHANNEL_BLOCKED`: the last input command found less than it asked for
    /// on a channel that does not wait.
    blocked: bool,
    /// `INPUT_SAW_CR` (`generic/tclIO.h`): the last translated character was a
    /// carriage return, so an `\n` opening the next buffer belongs to it.
    saw_cr: bool,
    /// Bytes written and not yet handed to the device.
    out: Vec<u8>,
    /// `BG_FLUSH_SCHEDULED`: `out` holds what the device had no room for.
    flushing: bool,
    /// A background `fcopy` has the channel, and its device does not block
    /// whatever `-blocking` says.
    copying: bool,

    /// Handlers registered by [`create_channel_handler`], as a mask and the two
    /// pointers `Tcl_CreateChannelHandler` was given
    /// (`generic/tclIO.c:8874-8888`).
    handlers: Vec<ChannelHandler>,
}

/// One entry of `statePtr->chPtr`'s list (`generic/tclIO.h`'s `ChannelHandler`).
struct ChannelHandler {
    mask: i32,
    proc: usize,
    client_data: usize,
}

impl Channel {
    fn readable(&self) -> bool {
        self.mode & TCL_READABLE != 0
    }

    fn writable(&self) -> bool {
        self.mode & TCL_WRITABLE != 0
    }

    /// Whether an operation that cannot finish now waits until it can.
    fn waits(&self) -> bool {
        self.blocking && !self.copying
    }

    /// `chan isbinary`: the one-byte encoding with no line-ending translation
    /// on any side the channel has, which is what `-translation binary` sets.
    fn is_binary(&self) -> bool {
        self.encoding == Encoding::Iso8859_1
            && (!self.readable() || self.input_translation == Translation::Lf)
            && (!self.writable() || self.output_translation == Translation::Lf)
    }
}

/// `ThreadSpecificData` of `generic/tclIO.c`: every channel this thread has
/// open, and which of them the three standard ones are.
#[derive(Default)]
struct Table {
    channels: HashMap<usize, Channel>,
    /// Name to id. `Tcl_GetChannel` looks a channel up by name
    /// (`generic/tclIO.c:1462-1469`), and two live channels may not share one.
    names: HashMap<String, usize>,
    next_id: usize,
    /// `stdinChannel`, `stdoutChannel`, `stderrChannel`
    /// (`generic/tclIO.c:724-744`), in that order.
    std: [Option<usize>; 3],
    /// `stdinInitialized` and friends: whether the slot has been consulted, so
    /// that a channel closed explicitly is not silently recreated
    /// (`generic/tclIO.c:777-778`).
    std_initialized: [bool; 3],
    /// Bytes the standard input channel reads instead of descriptor 0, set by
    /// [`feed_stdin`] and moved into the channel when it is created.
    stdin_feed: Option<Vec<u8>>,
}

thread_local! {
    static TABLE: RefCell<Table> = RefCell::new(Table::default());
}

/// Run `f` against this thread's channel table.
fn with_table<T>(f: impl FnOnce(&mut Table) -> T) -> T {
    TABLE.with(|t| f(&mut t.borrow_mut()))
}

/// Which of `std` a standard-channel constant selects.
fn std_index(kind: i32) -> Option<usize> {
    match kind {
        TCL_STDIN => Some(0),
        TCL_STDOUT => Some(1),
        TCL_STDERR => Some(2),
        _ => None,
    }
}

// ── the devices this crate opens itself ──────────────────────────────────

/// A file, which is `tclUnixChan.c`'s `fileChannelType` — the driver behind
/// every channel `open` returns for a path.
struct FileDevice {
    file: File,
    /// Whether the file has a position. A pipe, and a terminal, has not.
    seekable: bool,
}

impl FileDevice {
    fn new(mut file: File) -> FileDevice {
        let seekable = file.stream_position().is_ok();
        FileDevice { file, seekable }
    }
}

impl Device for FileDevice {
    fn type_name(&self) -> &str {
        "file"
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.file.read(buf).map_err(|e| errno_message(&e))
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, String> {
        self.file.write(buf).map_err(|e| errno_message(&e))
    }

    fn seek(&mut self, offset: i64, whence: Whence) -> Result<i64, String> {
        let to = match whence {
            Whence::Start => SeekFrom::Start(offset.max(0) as u64),
            Whence::Current => SeekFrom::Current(offset),
            Whence::End => SeekFrom::End(offset),
        };
        self.file
            .seek(to)
            .map(|p| p as i64)
            .map_err(|e| errno_message(&e))
    }

    fn seekable(&self) -> bool {
        self.seekable
    }

    fn set_blocking(&mut self, on: bool) -> Result<(), String> {
        use std::os::fd::AsRawFd;
        set_descriptor_blocking(self.file.as_raw_fd(), on)
    }

    fn truncate(&mut self, length: i64) -> Result<(), String> {
        let cut = self.file.set_len(length as u64);
        cut.map_err(|e| errno_message(&e))
    }

    fn options(&self) -> DeviceOptions {
        DeviceOptions {
            readable: &["-stat"],
            ..DeviceOptions::default()
        }
    }

    fn get_option(&mut self, name: &str) -> Option<Result<String, String>> {
        (name == "-stat").then(|| {
            let fields = self.file.metadata().map(|m| crate::cmd_file::stat_list(&m));
            fields.map_err(|e| errno_message(&e))
        })
    }

    fn close(&mut self) -> Result<(), String> {
        self.file.flush().map_err(|e| errno_message(&e))
    }

    fn handle(&self, _direction: i32) -> Option<isize> {
        use std::os::fd::AsRawFd;
        Some(self.file.as_raw_fd() as isize)
    }
}

/// Which of the three the process was started with a [`StdDevice`] is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StdKind {
    In,
    Out,
    Err,
}

/// One of the process's own three descriptors, which is what
/// `TclpGetDefaultStdChannel` opens (`unix/tclUnixChan.c`).
///
/// The write side does *not* go to `std::io::stdout` here. A script's output
/// belongs to the interpreter that is running it — an [`Output::Capture`]
/// collects it, and `puts` without a channel already writes there — so the
/// standard output channel is handed the sink at the call and writes through
/// it. Writing to `std::io::stdout()` directly would make `puts stdout x`
/// invisible to every caller of [`crate::eval`] while `puts x` was captured.
///
/// The read side is descriptor 0 unless the thread was given bytes to read
/// instead ([`feed_stdin`]), which is how an embedding host supplies a
/// script's input.
struct StdDevice {
    kind: StdKind,
    feed: Option<std::io::Cursor<Vec<u8>>>,
}

impl Device for StdDevice {
    fn type_name(&self) -> &str {
        "file"
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        match self.kind {
            StdKind::In => match &mut self.feed {
                Some(feed) => feed.read(buf).map_err(|e| errno_message(&e)),
                None => std::io::stdin().read(buf).map_err(|e| errno_message(&e)),
            },
            _ => Err("bad file descriptor".to_string()),
        }
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, String> {
        match self.kind {
            // Answered by [`write_through`] before the device is reached; a
            // write that arrives here is one whose sink was not available.
            StdKind::Out => Ok(buf.len()),
            StdKind::Err => {
                let mut err = std::io::stderr();
                err.write_all(buf).map_err(|e| errno_message(&e))?;
                let _ = err.flush();
                Ok(buf.len())
            }
            StdKind::In => Err("bad file descriptor".to_string()),
        }
    }

    fn set_blocking(&mut self, on: bool) -> Result<(), String> {
        match self.handle(0) {
            Some(fd) => set_descriptor_blocking(fd as i32, on),
            None => Ok(()),
        }
    }

    fn options(&self) -> DeviceOptions {
        DeviceOptions {
            readable: &["-stat"],
            ..DeviceOptions::default()
        }
    }

    fn get_option(&mut self, name: &str) -> Option<Result<String, String>> {
        use std::os::fd::AsFd;
        if name != "-stat" {
            return None;
        }
        let own = match self.kind {
            StdKind::In => std::io::stdin().as_fd().try_clone_to_owned(),
            StdKind::Out => std::io::stdout().as_fd().try_clone_to_owned(),
            StdKind::Err => std::io::stderr().as_fd().try_clone_to_owned(),
        };
        let fields = own.and_then(|fd| File::from(fd).metadata());
        Some(
            fields
                .map(|m| crate::cmd_file::stat_list(&m))
                .map_err(|e| errno_message(&e)),
        )
    }

    fn is_process_stdout(&self) -> bool {
        matches!(self.kind, StdKind::Out)
    }

    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn handle(&self, _direction: i32) -> Option<isize> {
        if self.feed.is_some() {
            return None;
        }
        Some(match self.kind {
            StdKind::In => 0,
            StdKind::Out => 1,
            StdKind::Err => 2,
        })
    }
}

/// An `io::Error` in the wording Tcl reports it, which is `Tcl_PosixError`'s.
fn errno_message(e: &std::io::Error) -> String {
    crate::cmd_file::posix(e)
}

/// Set or clear `O_NONBLOCK` on a descriptor.
pub(crate) fn set_descriptor_blocking(fd: i32, on: bool) -> Result<(), String> {
    // SAFETY: `fcntl` with these commands takes and answers plain integers.
    let failed = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        let wanted = match on {
            true => flags & !libc::O_NONBLOCK,
            false => flags | libc::O_NONBLOCK,
        };
        flags < 0 || (wanted != flags && libc::fcntl(fd, libc::F_SETFL, wanted) < 0)
    };
    match failed {
        true => Err(errno_message(&std::io::Error::last_os_error())),
        false => Ok(()),
    }
}

// ── creating, finding and closing ────────────────────────────────────────

/// `Tcl_CreateChannel` (`generic/tclIO.c:1594-1767`), less the parts that only
/// a stacked channel or a background flush needs.
///
/// Every initial value is that function's: `TCL_TRANSLATE_AUTO` on input and
/// the platform's on output (`:1682-1683`), the system encoding (`:1667-1668`),
/// a zero reference count (`:1687`) and `CHANNELBUFFER_DEFAULT_SIZE` (`:1698`).
pub fn create(name: &str, device: Box<dyn Device>, mode: i32) -> usize {
    with_table(|t| {
        let id = t.next_id;
        t.next_id += 1;
        t.names.insert(name.to_string(), id);
        t.channels.insert(
            id,
            Channel {
                name: name.to_string(),
                device,
                mode,
                ref_count: 0,
                input_translation: Translation::Auto,
                output_translation: Translation::Lf,
                encoding: Encoding::Utf8,
                buffering: Buffering::Full,
                buffer_size: DEFAULT_BUFFER_SIZE,
                blocking: true,
                profile: Profile::Strict,
                eof_char: None,
                raw: Vec::new(),
                text: String::new(),
                decoded: 0,
                at: 0,
                illegal: false,
                undecodable: false,
                device_eof: false,
                at_eof_char: false,
                short: false,
                blocked: false,
                saw_cr: false,
                out: Vec::new(),
                flushing: false,
                copying: false,
                handlers: Vec::new(),
            },
        );
        id
    })
}

/// `Tcl_RegisterChannel` (`generic/tclIO.c:1161-1198`) with a NULL interpreter:
/// the reference count goes up and nothing else happens.
pub fn register(id: usize) {
    with_table(|t| {
        if let Some(c) = t.channels.get_mut(&id) {
            c.ref_count += 1;
        }
    });
}

/// `Tcl_UnregisterChannel` (`generic/tclIO.c:1226-1283`): drop a reference and
/// close the channel once none is left.
pub fn unregister(id: usize) -> Result<(), String> {
    let should_close = with_table(|t| match t.channels.get_mut(&id) {
        Some(c) => {
            c.ref_count -= 1;
            c.ref_count <= 0
        }
        None => false,
    });
    if should_close {
        close_id(id).map_err(|e| e.msg)?;
    }
    Ok(())
}

/// The name a channel answers to, or `None` when the id names none.
pub fn name_of(id: usize) -> Option<String> {
    with_table(|t| t.channels.get(&id).map(|c| c.name.clone()))
}

/// `Tcl_GetChannelMode` (`generic/tclIO.c:2342-2360`).
pub fn mode_of(id: usize) -> i32 {
    with_table(|t| t.channels.get(&id).map_or(0, |c| c.mode))
}

/// `Tcl_GetChannelHandle` (`generic/tclIO.c:2397-2420`).
pub fn handle_of(id: usize, direction: i32) -> Option<isize> {
    with_table(|t| t.channels.get(&id).and_then(|c| c.device.handle(direction)))
}

/// `Tcl_SetStdChannel` (`generic/tclIO.c:719-745`). `None` clears the slot,
/// which is what a NULL channel does there.
pub fn set_std(kind: i32, id: Option<usize>) {
    let Some(i) = std_index(kind) else { return };
    with_table(|t| {
        t.std[i] = id;
        t.std_initialized[i] = true;
    });
}

/// Make this thread's `stdin` channel read `input` instead of descriptor 0.
///
/// Takes effect when the channel is created, which is the first time a script
/// on this thread names `stdin`; call it before running the script. The
/// channel table is per thread, so the feed is too.
pub fn feed_stdin(input: Vec<u8>) {
    with_table(|t| t.stdin_feed = Some(input));
}

/// `Tcl_GetStdChannel` (`generic/tclIO.c:763-830`), including its lazy
/// creation: the slot is filled from the process's own descriptor the first
/// time it is asked for, and the channel gets the artificial reference that
/// keeps it open until exit (`:782-793`).
pub fn std_channel(kind: i32) -> Option<usize> {
    let i = std_index(kind)?;
    if with_table(|t| t.std_initialized[i]) {
        return with_table(|t| t.std[i]);
    }
    let (name, device, mode, translation, buffering) = match kind {
        TCL_STDIN => (
            "stdin",
            StdKind::In,
            TCL_READABLE,
            Translation::Auto,
            Buffering::Full,
        ),
        TCL_STDOUT => (
            "stdout",
            StdKind::Out,
            TCL_WRITABLE,
            Translation::Lf,
            Buffering::Line,
        ),
        _ => (
            "stderr",
            StdKind::Err,
            TCL_WRITABLE,
            Translation::Lf,
            Buffering::None,
        ),
    };
    let feed = match device {
        StdKind::In => with_table(|t| t.stdin_feed.take()).map(std::io::Cursor::new),
        _ => None,
    };
    let id = create(name, Box::new(StdDevice { kind: device, feed }), mode);
    with_table(|t| {
        if let Some(c) = t.channels.get_mut(&id) {
            // The measured defaults: `fconfigure stdin -translation` is `auto`,
            // stdout's is `lf`, stdout buffers by line and stderr not at all.
            if mode & TCL_READABLE != 0 {
                c.input_translation = translation;
            } else {
                c.output_translation = translation;
            }
            c.buffering = buffering;
        }
        t.std[i] = Some(id);
        t.std_initialized[i] = true;
    });
    register(id);
    Some(id)
}

/// A device that answers nothing, standing in for one that is out on loan.
///
/// See [`with_device_detached`]. It is never reachable from a script: the
/// channel it stands in for is put back before the borrow the caller could ask
/// through is available again.
struct Detached {
    id: usize,
}

impl Device for Detached {
    fn type_name(&self) -> &str {
        "detached"
    }

    /// A driver that reads re-entrantly would land here. None does — Tk's
    /// console `inputProc` returns end of file and nothing else
    /// (`tk9.0.4/generic/tkConsole.c:559-568`) — so this is a named failure
    /// rather than a guess at what the device would have said.
    fn read(&mut self, _buf: &mut [u8]) -> Result<usize, String> {
        Err("the channel's device is servicing an earlier call".to_string())
    }

    /// A re-entrant write goes back into the channel's own output buffer and
    /// leaves on the next flush. That is the one thing it can do that is both
    /// correct and terminating: writing through would need the device, which is
    /// the call already in progress.
    fn write(&mut self, buf: &[u8]) -> Result<usize, String> {
        let id = self.id;
        with_table(|t| {
            if let Some(c) = t.channels.get_mut(&id) {
                c.out.extend_from_slice(buf);
            }
        });
        Ok(buf.len())
    }

    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }
}

/// Run `f` with the channel's device taken *out* of the table.
///
/// A driver proc may call back into the channel layer. Tk's console
/// `outputProc` does exactly that: it builds a `tk::ConsoleOutput` command and
/// evaluates it (`tk9.0.4/generic/tkConsole.c:520-536`), and that script can
/// `puts` again. Holding the table's borrow across the call would turn that
/// into a panic, so the device is lent out and put back.
fn with_device_detached<T>(id: usize, f: impl FnOnce(&mut dyn Device) -> T) -> Option<T> {
    let mut device = with_table(|t| {
        t.channels
            .get_mut(&id)
            .map(|c| std::mem::replace(&mut c.device, Box::new(Detached { id })))
    })?;
    let out = f(device.as_mut());
    with_table(|t| {
        if let Some(c) = t.channels.get_mut(&id) {
            c.device = device;
        }
    });
    Some(out)
}

/// `Tcl_GetChannel` (`generic/tclIO.c:1424-1484`): a name to a channel, with
/// `stdin`, `stdout` and `stderr` resolved through the standard-channel slots
/// first (`:1447-1460`).
pub fn lookup(name: &str) -> Option<usize> {
    if let Some(kind) = match name {
        "stdin" => Some(TCL_STDIN),
        "stdout" => Some(TCL_STDOUT),
        "stderr" => Some(TCL_STDERR),
        _ => None,
    } {
        if let Some(id) = std_channel(kind) {
            return Some(id);
        }
    }
    with_table(|t| t.names.get(name).copied())
}

/// The error `Tcl_GetChannel` leaves when the name is not a channel
/// (`generic/tclIO.c:1465-1466`).
pub(crate) fn resolve(name: &str) -> Result<usize, String> {
    lookup(name).ok_or_else(|| format!("can not find channel named \"{name}\""))
}

/// Flush what is buffered, close the device and forget the channel — the tail
/// of `Tcl_Close` (`generic/tclIO.c`'s `CloseChannel`).
///
/// A channel that does not block has its output written before it goes, where
/// tclsh goes on writing it in the background.
fn close_id(id: usize) -> Result<(), TclError> {
    if std_channel_is(id, TCL_STDOUT) {
        STDOUT_PLAIN.set(false);
    }
    crate::cmd_fileevent::forget(id);
    let waits = with_table(|t| t.channels.get(&id).is_none_or(Channel::waits));
    drain(id);
    let flushed = flush_id(id, None);
    // Taken out of the table *before* the driver is called, for the reason
    // [`with_device_detached`] gives: a `close2Proc` may reach back in.
    let device = with_table(|t| {
        t.channels.remove(&id).map(|c| {
            t.names.remove(&c.name);
            for slot in t.std.iter_mut() {
                if *slot == Some(id) {
                    *slot = None;
                }
            }
            c.device
        })
    });
    let Some(mut device) = device else {
        return flushed.map_err(TclError::plain);
    };
    let closed = device.close();
    let outcome = device.outcome(waits);
    flushed.and(closed).map_err(TclError::plain)?;
    outcome
}

/// Whether `id` is the standard channel `kind` names.
fn std_channel_is(id: usize, kind: i32) -> bool {
    std_index(kind).is_some_and(|i| with_table(|t| t.std[i] == Some(id)))
}

// ── reading ──────────────────────────────────────────────────────────────
//
// Bytes stay in `raw` until a script has taken the characters they spell, and
// are decoded and translated on the way out. That is what lets a script read a
// header line, change `-encoding` or `-translation`, and have the rest of the
// buffer read the new way, and what makes `tell` the position of the next
// character rather than of the next buffer.

/// What one more read of the device brought.
#[derive(PartialEq, Eq)]
enum Filled {
    /// Characters, or bytes that do not complete one yet.
    Data,
    Eof,
    /// The device has nothing now (`EAGAIN`).
    Blocked,
    /// The next bytes are not a character of the channel's encoding, and its
    /// profile is `strict`.
    Illegal,
}

/// The `strerror` text a device reports when it would have had to wait.
fn would_block() -> String {
    crate::errorcode::errno_text(libc::EAGAIN)
}

/// Forget the decoding of `raw`, dropping the bytes of the characters already
/// taken: what follows is decoded afresh, under whatever the options are now.
fn resync(c: &mut Channel) {
    let taken = match c.encoding {
        _ if c.at == c.text.len() => c.decoded,
        Encoding::Iso8859_1 => c.text[..c.at].chars().count(),
        Encoding::Utf8 if c.profile == Profile::Strict => c.at,
        _ => {
            let chars = c.text[..c.at].chars().count();
            let mut bytes = 0;
            for _ in 0..chars {
                bytes += one_character(c, &c.raw[bytes..c.decoded]);
            }
            bytes
        }
    };
    c.raw.drain(..taken);
    c.text.clear();
    c.at = 0;
    c.decoded = 0;
    c.illegal = false;
    c.undecodable = false;
}

/// How many bytes the character at the head of `src` takes.
fn one_character(c: &Channel, src: &[u8]) -> usize {
    (1..=src.len())
        .find(|&n| {
            crate::cmd_encoding::stream_decode(c.encoding.name(), c.profile, &src[..n], false)
                .is_ok_and(|d| !d.text.is_empty())
        })
        .unwrap_or(src.len())
}

/// Decode what `raw` holds past the characters already decoded. `end` is
/// whether no more bytes are coming, which makes an incomplete character at the
/// end an illegal one.
fn decode(c: &mut Channel, end: bool) -> Result<(), String> {
    let src = &c.raw[c.decoded..];
    match c.encoding {
        Encoding::Iso8859_1 => {
            c.text.extend(src.iter().map(|b| *b as char));
            c.decoded = c.raw.len();
        }
        Encoding::Utf8 if c.profile == Profile::Strict => {
            let (valid, illegal) = match std::str::from_utf8(src) {
                Ok(_) => (src.len(), false),
                Err(e) => (e.valid_up_to(), e.error_len().is_some() || end),
            };
            c.text.push_str(&String::from_utf8_lossy(&src[..valid]));
            c.decoded += valid;
            c.illegal = illegal;
        }
        _ => {
            let decoded =
                crate::cmd_encoding::stream_decode(c.encoding.name(), c.profile, src, end)?;
            c.text.push_str(&decoded.text);
            c.decoded += decoded.bytes;
            c.illegal = decoded.illegal;
        }
    }
    Ok(())
}

/// Read one buffer from the device and decode it.
fn fill(c: &mut Channel) -> Result<Filled, String> {
    if c.illegal {
        return Ok(Filled::Illegal);
    }
    // Bytes an option change or a seek left undecoded come before the device's.
    if c.decoded < c.raw.len() && c.text.is_empty() && !c.undecodable {
        decode(c, false)?;
        c.undecodable = c.text.is_empty();
        if !c.text.is_empty() {
            return Ok(Filled::Data);
        }
        return fill(c);
    }
    if c.device_eof {
        return Ok(Filled::Eof);
    }
    if c.short && !c.waits() {
        c.blocked = true;
        return Ok(Filled::Blocked);
    }
    // `WillRead`: what was written to a file comes before what is read from it.
    if !c.out.is_empty() && c.device.seekable() {
        let out = std::mem::take(&mut c.out);
        let mut at = 0;
        while at < out.len() {
            at += c.device.write(&out[at..])?;
        }
    }
    let mut buf = vec![0u8; c.buffer_size.clamp(1, 1 << 20) as usize];
    let n = match c.device.read(&mut buf) {
        Ok(n) => n,
        Err(e) if e == would_block() => {
            if !c.waits() {
                c.blocked = true;
                return Ok(Filled::Blocked);
            }
            // The descriptor was made non-blocking by someone it is shared with.
            wait_for(c.device.handle(TCL_READABLE), TCL_READABLE);
            return fill(c);
        }
        Err(e) => return Err(format!("error reading \"{}\": {e}", c.name)),
    };
    c.undecodable = false;
    c.short = n < buf.len();
    if n == 0 {
        c.device_eof = true;
        let before = c.text.len();
        decode(c, true)?;
        return Ok(match () {
            _ if c.text.len() > before => Filled::Data,
            _ if c.illegal => Filled::Illegal,
            _ => Filled::Eof,
        });
    }
    c.raw.extend_from_slice(&buf[..n]);
    decode(c, false)?;
    Ok(Filled::Data)
}

/// Sleep until the descriptor `fd` is ready for `direction`.
fn wait_for(fd: Option<isize>, direction: i32) {
    let Some(fd) = fd else { return };
    let events = match direction {
        TCL_READABLE => libc::POLLIN,
        _ => libc::POLLOUT,
    };
    let mut one = libc::pollfd {
        fd: fd as i32,
        events,
        revents: 0,
    };
    // SAFETY: one initialised `pollfd`, and the count says so.
    unsafe { libc::poll(&mut one, 1, -1) };
}

/// Move characters from the decoded text to `out` through the input
/// translation: `want` of them at most, or up to a line's end. Answers whether
/// that was reached; the line ending itself is taken and not copied.
///
/// `auto` accepts `\n`, `\r` and `\r\n` and answers `\n` for each
/// (`generic/tclIO.c:1675-1677`); `saw_cr` is `INPUT_SAW_CR`, for a `\r\n` that
/// straddles two reads. The end-of-file character stops the copy where it
/// stands and is not taken.
fn take(c: &mut Channel, out: &mut String, want: &mut usize, line: bool) -> bool {
    while *want > 0 {
        let rest = &c.text[c.at..];
        // A run with nothing to translate in it goes over whole.
        let plain = rest
            .find(|ch| ch == '\r' || (line && ch == '\n') || Some(ch) == c.eof_char)
            .unwrap_or(rest.len());
        if plain > 0 && !(c.saw_cr && rest.starts_with('\n')) {
            let run = if *want == usize::MAX {
                &rest[..plain]
            } else {
                let end = rest[..plain].char_indices().nth(*want);
                let run = &rest[..end.map_or(plain, |(i, _)| i)];
                *want -= run.chars().count();
                run
            };
            out.push_str(run);
            c.at += run.len();
            c.saw_cr = false;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            return false;
        };
        if Some(ch) == c.eof_char {
            c.at_eof_char = true;
            return false;
        }
        let next = rest[ch.len_utf8()..].chars().next();
        let (bytes, translated) = match (c.input_translation, ch) {
            (Translation::Auto, '\n') if c.saw_cr => {
                c.saw_cr = false;
                c.at += 1;
                continue;
            }
            (Translation::Auto, '\r') => {
                c.saw_cr = next.is_none();
                (1 + usize::from(next == Some('\n')), '\n')
            }
            (Translation::Cr, '\r') => (1, '\n'),
            (Translation::Crlf, '\r') => match next {
                Some('\n') => (2, '\n'),
                // Whether a line ends here is in bytes still to come.
                None if !c.device_eof => return false,
                _ => (1, '\r'),
            },
            _ => (ch.len_utf8(), ch),
        };
        c.at += bytes;
        if line && translated == '\n' {
            return true;
        }
        out.push(translated);
        if *want != usize::MAX {
            *want -= 1;
        }
    }
    true
}

/// Start an input command: the end-of-file and blocked conditions are those of
/// the last one (`generic/tclIO.c`'s `ResetFlag(statePtr, CHANNEL_BLOCKED |
/// CHANNEL_EOF)`), so a file that has grown is read on.
fn begin_input(c: &mut Channel) {
    c.blocked = false;
    c.short = false;
    c.device_eof = false;
    if c.at == c.text.len() {
        resync(c);
    }
}

/// The refusal of input bytes that are no character.
fn illegal_input(c: &Channel) -> String {
    format!(
        "error reading \"{}\": {}",
        c.name,
        crate::cmd_encoding::ILLEGAL_SEQUENCE
    )
}

/// `gets` (`generic/tclIO.c:4601`'s `Tcl_GetsObj`): the next line without its
/// terminator, or `None` at end of file and where a non-blocking channel has no
/// whole line yet. What a line that could not be completed had read is put back.
fn gets_id(id: usize) -> Result<Option<String>, String> {
    with_channel(id, |c| {
        begin_input(c);
        let start = (c.at, c.saw_cr);
        let (mut line, mut all) = (String::new(), usize::MAX);
        loop {
            if !c.at_eof_char && take(c, &mut line, &mut all, true) {
                return Ok(Some(line));
            }
            let filled = if c.at_eof_char { Filled::Eof } else { fill(c)? };
            match filled {
                Filled::Data => {}
                // A carriage return `crlf` was holding back is a character now.
                Filled::Eof if c.at < c.text.len() && !c.at_eof_char => {}
                Filled::Eof if line.is_empty() => return Ok(None),
                Filled::Eof => return Ok(Some(line)),
                stopped => {
                    (c.at, c.saw_cr) = start;
                    c.device_eof = false;
                    return match stopped {
                        Filled::Blocked => Ok(None),
                        _ => Err(illegal_input(c)),
                    };
                }
            }
        }
    })
}

/// What a read that met an illegal character had read before it.
struct BadRead {
    message: String,
    data: Option<String>,
}

impl From<String> for BadRead {
    fn from(message: String) -> Self {
        BadRead {
            message,
            data: None,
        }
    }
}

/// `read` (`generic/tclIO.c:5877`'s `Tcl_ReadChars`): `count` characters, or
/// everything up to end of file when `count` is `None`; less where the channel
/// does not block and has less.
fn read_id(id: usize, count: Option<i64>) -> Result<String, BadRead> {
    match read_until(id, count)? {
        (text, None) => Ok(text),
        (text, Some((message, waits))) => Err(BadRead {
            message,
            data: waits.then_some(text),
        }),
    }
}

/// The characters [`read_id`] reads, and with them the refusal of an illegal one
/// it met and whether the channel blocks.
type ReadUntil = (String, Option<(String, bool)>);

fn read_until(id: usize, count: Option<i64>) -> Result<ReadUntil, String> {
    let mut want = count.map_or(usize::MAX, |n| n.max(0) as usize);
    if want == 0 {
        return Ok((String::new(), None));
    }
    let mut out = String::new();
    let stopped = with_channel(id, |c| {
        begin_input(c);
        loop {
            if c.at_eof_char || take(c, &mut out, &mut want, false) {
                return Ok(None);
            }
            if c.at == c.text.len() {
                resync(c);
            }
            let filled = if c.at_eof_char { Filled::Eof } else { fill(c)? };
            match filled {
                Filled::Data => {}
                Filled::Eof if c.at < c.text.len() && !c.at_eof_char => {}
                Filled::Illegal => {
                    c.device_eof = false;
                    return Ok(Some((illegal_input(c), c.waits())));
                }
                _ => return Ok(None),
            }
        }
    })?;
    Ok((out, stopped))
}

/// `Tcl_Eof` (`generic/tclIO.c:7604`): whether the last input command ran into
/// the end of the file, or the end-of-file character.
fn eof_id(id: usize) -> Result<bool, String> {
    with_channel(id, |c| Ok(c.device_eof || c.at_eof_char))
}

/// The bytes read from the device that no script has taken.
fn buffered_input(c: &mut Channel) -> usize {
    resync(c);
    c.raw.len()
}

/// Where the next character is read from or written to, or -1 for a device
/// that has no position (`Tcl_Tell`, `generic/tclIO.c:7330`).
fn position(c: &mut Channel) -> Result<i64, String> {
    if !c.device.seekable() {
        return Ok(-1);
    }
    let ahead = buffered_input(c) as i64;
    Ok(c.device.seek(0, Whence::Current)? - ahead + c.out.len() as i64)
}

// ── writing ──────────────────────────────────────────────────────────────

/// Apply the channel's output translation, which is the inverse of
/// [`translate_in`]: every `\n` becomes whatever the mode spells a line ending
/// with (`generic/tclIO.c`'s `TranslateOutputEOL`).
fn translate_out(t: Translation, text: &str) -> String {
    match t {
        // `auto` is never an output mode: `Tcl_SetChannelOption` maps it to the
        // platform's, which is `lf` here (`generic/tclIO.c:8427-8438`).
        Translation::Lf | Translation::Auto => text.to_string(),
        Translation::Cr => text.replace('\n', "\r"),
        Translation::Crlf => text.replace('\n', "\r\n"),
    }
}

/// Encode translated text for the device. A character the encoding does not
/// have is `?`, except under the `strict` profile, where it ends the bytes and
/// the answer is that there was one.
fn encode(c: &Channel, text: &str) -> Result<(Vec<u8>, bool), String> {
    match c.encoding {
        Encoding::Utf8 => Ok((text.as_bytes().to_vec(), false)),
        Encoding::Named(name) => crate::cmd_encoding::stream_encode(name, c.profile, text),
        Encoding::Iso8859_1 => {
            let mut bytes = Vec::with_capacity(text.len());
            for ch in text.chars() {
                match u8::try_from(ch as u32) {
                    Ok(byte) => bytes.push(byte),
                    Err(_) if c.profile == Profile::Strict => return Ok((bytes, true)),
                    Err(_) => bytes.push(b'?'),
                }
            }
            Ok((bytes, false))
        }
    }
}

/// Whether `id` is the process's standard output, which writes through the
/// running interpreter's sink.
fn is_process_stdout(id: usize) -> bool {
    with_table(|t| {
        t.channels
            .get(&id)
            .is_some_and(|c| c.device.is_process_stdout())
    })
}

thread_local! {
    /// Whether the standard output channel is as it was opened, so that `puts`
    /// with no channel may write to the sink without looking at it.
    static STDOUT_PLAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// See [`STDOUT_PLAIN`].
pub(crate) fn stdout_is_plain() -> bool {
    STDOUT_PLAIN.get()
}

/// `Tcl_WriteChars` (`generic/tclIO.c:4171-4218`), plus the buffering decision
/// `WriteChars` makes: `none` reaches the device at once, `line` when the text
/// completes a line, and `full` a whole buffer at a time. The characters before
/// one the encoding does not have are written before it is refused.
///
/// `sink` is the running interpreter's output, and is used for the standard
/// output channel only — see [`StdDevice`].
pub(crate) fn write_id(id: usize, text: &str, sink: Option<&Output>) -> Result<(), String> {
    let (name, bytes, illegal) = with_channel(id, |c| {
        let (bytes, illegal) = encode(c, &translate_out(c.output_translation, text))?;
        Ok((c.name.clone(), bytes, illegal))
    })?;
    let failed = |reason: String| format!("error writing \"{name}\": {reason}");
    let outcome = match illegal {
        true => Err(failed(crate::cmd_encoding::ILLEGAL_SEQUENCE.to_string())),
        false => Ok(()),
    };
    if let Some(out) = sink.filter(|_| is_process_stdout(id)) {
        out.write_bytes(&bytes);
        return outcome;
    }
    let ready = with_channel(id, |c| {
        // `WillWrite`: a file read ahead of the script is written where the
        // script is.
        if c.readable() && c.device.seekable() {
            let ahead = buffered_input(c) as i64;
            if ahead > 0 {
                c.device.seek(-ahead, Whence::Current)?;
            }
            c.raw.clear();
        }
        c.out.extend_from_slice(&bytes);
        let ready = match c.buffering {
            Buffering::None => c.out.len(),
            Buffering::Line if bytes.contains(&b'\n') => c.out.len(),
            _ => c.out.len() - c.out.len() % c.buffer_size as usize,
        };
        Ok(ready)
    })?;
    flush_bytes(id, ready).map_err(failed)?;
    outcome
}

/// Hand every channel's buffered output to its device, as `Tcl_Finalize` does
/// when the process ends.
pub fn flush_all() {
    let ids: Vec<usize> = with_table(|t| t.channels.keys().copied().collect());
    for id in ids {
        drain(id);
        let _ = flush_id(id, None);
    }
}

/// Have the next flush of `id` wait for the device to take all of it.
fn drain(id: usize) {
    let _ = with_channel(id, |c| match c.out.is_empty() {
        true => Ok(()),
        false => {
            c.blocking = true;
            c.copying = false;
            c.device.set_blocking(true)
        }
    });
}

/// `Tcl_Flush` (`generic/tclIO.c:6920`): hand everything buffered to the device.
fn flush_id(id: usize, sink: Option<&Output>) -> Result<(), String> {
    if let Some(out) = sink.filter(|_| is_process_stdout(id)) {
        out.flush();
    }
    let all = with_table(|t| t.channels.get(&id).map_or(0, |c| c.out.len()));
    flush_bytes(id, all)
}

/// Hand the first `count` buffered bytes to the device. What a device that does
/// not block has no room for stays buffered, and goes when the event loop finds
/// the channel writable (`BG_FLUSH_SCHEDULED`).
fn flush_bytes(id: usize, count: usize) -> Result<(), String> {
    if count == 0 {
        return Ok(());
    }
    let (mut pending, waits) = with_channel(id, |c| {
        c.flushing = false;
        Ok((c.out.drain(..count).collect::<Vec<u8>>(), c.waits()))
    })?;
    let mut at = 0;
    let outcome = with_device_detached(id, |device| {
        while at < pending.len() {
            match device.write(&pending[at..]) {
                Ok(0) => return Err("channel is not writable".to_string()),
                Ok(n) => at += n,
                Err(e) if e == would_block() => match waits {
                    true => wait_for(device.handle(TCL_WRITABLE), TCL_WRITABLE),
                    false => return Ok(()),
                },
                Err(e) => return Err(e),
            }
        }
        Ok(())
    })
    .unwrap_or(Ok(()));
    if outcome.is_ok() && at < pending.len() {
        pending.drain(..at);
        with_channel(id, |c| {
            pending.append(&mut c.out);
            c.out = pending;
            c.flushing = true;
            Ok(())
        })?;
    }
    outcome
}

// ── options ──────────────────────────────────────────────────────────────

/// Run `f` against a channel by id, refusing an id that names none.
fn with_channel<T>(
    id: usize,
    f: impl FnOnce(&mut Channel) -> Result<T, String>,
) -> Result<T, String> {
    with_table(|t| match t.channels.get_mut(&id) {
        Some(c) => f(c),
        None => Err("channel is not open".to_string()),
    })
}

/// The options `fconfigure` with no option name reports, in the order
/// `Tcl_GetChannelOption` builds them (`generic/tclIO.c:7966-8100`) — which is
/// the order tclsh prints, `-blocking` first and `-translation` last.
const GENERIC_OPTIONS: &[&str] = &[
    "-blocking",
    "-buffering",
    "-buffersize",
    "-encoding",
    "-eofchar",
    "-profile",
    "-translation",
];

/// The full name of the generic option `name` abbreviates (`HaveOpt`,
/// `generic/tclIO.c:7862`): each needs a number of characters of its own.
/// Anything else is left as it is, for the driver.
fn generic_option(name: &str) -> &str {
    GENERIC_OPTIONS
        .iter()
        .find(|option| {
            let least = match **option {
                "-buffering" | "-buffersize" => 7,
                "-profile" | "-translation" => 1,
                _ => 2,
            };
            name.len() > least && option.starts_with(name)
        })
        .copied()
        .unwrap_or(name)
}

/// `Tcl_GetChannelOption` (`generic/tclIO.c:7966`): a generic option, or one of
/// the driver's own.
pub fn get_option(id: usize, option: &str) -> Result<String, String> {
    with_channel(id, |c| match generic_option(option) {
        "-blocking" => Ok(if c.blocking { "1" } else { "0" }.to_string()),
        "-buffering" => Ok(c.buffering.name().to_string()),
        "-buffersize" => Ok(c.buffer_size.to_string()),
        "-encoding" => Ok(c.encoding.name().to_string()),
        "-eofchar" => Ok(c.eof_char.map(String::from).unwrap_or_default()),
        "-profile" => Ok(c.profile.name().to_string()),
        "-translation" => Ok(match (c.readable(), c.writable()) {
            // A read-write channel reports both halves as a two-element list
            // (`generic/tclIO.c`'s `-translation` arm).
            (true, true) => format!(
                "{} {}",
                c.input_translation.name(),
                c.output_translation.name()
            ),
            (true, false) => c.input_translation.name().to_string(),
            _ => c.output_translation.name().to_string(),
        }),
        other => match c.device.get_option(other) {
            Some(answer) => answer,
            None => Err(bad_option(other, c.device.options().readable)),
        },
    })
}

/// The wording `Tcl_BadChannelOption` produces for a name no option matches
/// (`generic/tclIO.c:7876-7912`), with the driver's own options appended.
fn bad_option(name: &str, own: &[&str]) -> String {
    let names = [GENERIC_OPTIONS, own].concat();
    let (last, head) = names.split_last().expect("the generic options");
    format!(
        "bad option \"{name}\": should be one of {}, or {last}",
        head.join(", ")
    )
}

/// A boolean word, refused in `Tcl_GetBoolean`'s wording.
pub(crate) fn boolean(word: &str) -> Result<bool, String> {
    crate::cmd_namespace::boolean(word).map_err(|e| e.msg)
}

/// `Tcl_SetChannelOption` (`generic/tclIO.c:8179-8471`): a generic option, or
/// one of the driver's own.
pub fn set_option(id: usize, option: &str, value: &str) -> Result<(), String> {
    if std_channel_is(id, TCL_STDOUT) {
        STDOUT_PLAIN.set(false);
    }
    match generic_option(option) {
        "-translation" => set_translation(id, value),
        "-encoding" => {
            let encoding = match value {
                "utf-8" | "utf8" => Encoding::Utf8,
                "iso8859-1" | "iso-8859-1" | "latin1" => Encoding::Iso8859_1,
                "" | "binary" => {
                    return Err(format!(
                        "unknown encoding \"{value}\": No longer supported.\n\
                         \tplease use either \"-translation binary\" or \
                         \"-encoding iso8859-1\""
                    ))
                }
                // Every other name `encoding names` offers, which is the
                // set `crate::cmd_encoding` has tables or a ported conversion
                // proc for. A name it does not offer is refused with the same
                // message `encoding convertfrom` would give it.
                other => match crate::cmd_encoding::static_name(other) {
                    Some(name) => Encoding::Named(name),
                    None => return Err(format!("unknown encoding \"{other}\"")),
                },
            };
            with_channel(id, |c| {
                resync(c);
                c.encoding = encoding;
                Ok(())
            })
        }
        "-buffering" => {
            let buffering = match value {
                "full" => Buffering::Full,
                "line" => Buffering::Line,
                "none" => Buffering::None,
                _ => {
                    return Err(
                        "bad value for -buffering: must be one of full, line, or none".to_string(),
                    )
                }
            };
            with_channel(id, |c| {
                c.buffering = buffering;
                Ok(())
            })
        }
        "-buffersize" => {
            set_buffer_size(id, crate::list::wide(value)?);
            Ok(())
        }
        "-blocking" => {
            let on = boolean(value)?;
            with_channel(id, |c| {
                c.device.set_blocking(on)?;
                c.blocking = on;
                Ok(())
            })
        }
        "-eofchar" => {
            // The two-element form is the one Tcl 8 had, with nothing for the
            // output side.
            let mut chars = value.strip_suffix(" {}").unwrap_or(value).chars();
            let eof_char = match (chars.next(), chars.next()) {
                (None, _) => None,
                (Some(ch), None) if ch.is_ascii() => Some(ch),
                _ => {
                    return Err(
                        "bad value for -eofchar: must be non-NUL ASCII character".to_string()
                    )
                }
            };
            with_channel(id, |c| {
                if c.readable() {
                    c.eof_char = eof_char;
                }
                c.device_eof = false;
                c.at_eof_char = false;
                c.blocked = false;
                Ok(())
            })
        }
        "-profile" => {
            let profile = Profile::named(value)?;
            with_channel(id, |c| {
                resync(c);
                c.profile = profile;
                Ok(())
            })
        }
        other => with_channel(id, |c| {
            let own = c.device.options().writable;
            match own.contains(&other) || own.is_empty() {
                true => c.device.set_option(other, value),
                false => None,
            }
            .unwrap_or_else(|| Err(bad_option(other, own)))
        }),
    }
}

/// The `-translation` arm of `Tcl_SetChannelOption`
/// (`generic/tclIO.c:8359-8462`), including `binary`, which is not a
/// translation at all but a translation *and* an encoding
/// (`:8389-8393`, `:8439-8442`).
fn set_translation(id: usize, value: &str) -> Result<(), String> {
    let parts = crate::list::split(value)
        .map_err(|_| "bad value for -translation: must be a one or two element list".to_string())?;
    let (read_mode, write_mode) = match parts.len() {
        1 => (parts[0].as_str(), parts[0].as_str()),
        2 => (parts[0].as_str(), parts[1].as_str()),
        _ => {
            return Err("bad value for -translation: must be a one or two element list".to_string())
        }
    };
    let readable = with_channel(id, |c| Ok(c.readable()))?;
    let writable = with_channel(id, |c| Ok(c.writable()))?;

    if readable {
        let (translation, binary) = parse_translation(read_mode, Translation::Auto)?;
        with_channel(id, |c| {
            resync(c);
            c.saw_cr = false;
            c.input_translation = translation;
            if binary {
                c.encoding = Encoding::Iso8859_1;
                c.eof_char = None;
                c.at_eof_char = false;
            }
            Ok(())
        })?;
    }
    if writable {
        let (translation, binary) = parse_translation(write_mode, Translation::Lf)?;
        with_channel(id, |c| {
            c.output_translation = translation;
            if binary {
                resync(c);
                c.encoding = Encoding::Iso8859_1;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// One half of a `-translation` value. The second element of the pair is
/// whether the word was `binary`, which also changes the encoding.
fn parse_translation(word: &str, auto: Translation) -> Result<(Translation, bool), String> {
    Ok(match word {
        "auto" => (auto, false),
        "binary" => (Translation::Lf, true),
        "lf" => (Translation::Lf, false),
        "cr" => (Translation::Cr, false),
        "crlf" => (Translation::Crlf, false),
        "platform" => (Translation::Lf, false),
        _ => {
            return Err(
                "bad value for -translation: must be one of auto, binary, cr, lf, \
                 crlf, or platform"
                    .to_string(),
            )
        }
    })
}

// ── what the C side reaches this layer through ───────────────────────────
//
// Everything below is the same generic layer the commands above use, addressed
// by channel id instead of by name — which is the shape `generic/tclIO.c`'s own
// public functions have, since a `Tcl_Channel` is a handle and not a name.

/// `Tcl_CreateChannel`'s tail (`generic/tclIO.c:1751-1765`): a channel created
/// while a standard slot is empty *and* has been consulted takes that slot,
/// under that slot's name. Answers whether it did.
pub fn adopt_empty_std_slot(id: usize) -> bool {
    let taken = with_table(|t| {
        for (i, name) in ["stdin", "stdout", "stderr"].iter().enumerate() {
            if t.std[i].is_none() && t.std_initialized[i] {
                if let Some(c) = t.channels.get_mut(&id) {
                    t.names.remove(&c.name);
                    c.name = (*name).to_string();
                    t.names.insert((*name).to_string(), id);
                }
                t.std[i] = Some(id);
                return true;
            }
        }
        false
    });
    if taken {
        register(id);
    }
    taken
}

/// Register a channel a command opened: in the place of a standard channel the
/// script closed, if it closed one, and otherwise under the name it has.
pub(crate) fn open_as(id: usize) {
    if !adopt_empty_std_slot(id) {
        register(id);
    }
}

/// `Tcl_WriteChars` / `Tcl_Write` / `Tcl_WriteObj` for a caller that has bytes
/// rather than a Tcl string, and no interpreter sink to write a standard
/// channel through.
pub fn write_bytes(id: usize, bytes: &[u8]) -> Result<(), String> {
    let text = String::from_utf8_lossy(bytes).into_owned();
    write_id(id, &text, None)
}

/// `Tcl_ReadChars` (`generic/tclIO.c:5877`).
pub fn read_chars(id: usize, count: Option<i64>) -> Result<String, String> {
    read_id(id, count).map_err(|e| e.message)
}

/// `Tcl_GetsObj` (`generic/tclIO.c:4601`).
pub fn gets(id: usize) -> Result<Option<String>, String> {
    gets_id(id)
}

/// `Tcl_Flush` (`generic/tclIO.c:6920`).
pub fn flush(id: usize) -> Result<(), String> {
    flush_id(id, None)
}

/// `Tcl_Close` (`generic/tclIO.c`) by id.
pub fn close(id: usize) -> Result<(), String> {
    close_id(id).map_err(|e| e.msg)
}

/// `Tcl_CloseEx` with `TCL_CLOSE_READ` or `TCL_CLOSE_WRITE`
/// (`generic/tcl.h:1369-1370`): drop one side and keep the channel, or close it
/// outright once no side is left.
pub fn half_close(id: usize, flags: i32) -> Result<(), String> {
    // The two close flags have the same bit values as the two mode flags,
    // which is what lets one mask serve both (`generic/tcl.h:1349-1350`,
    // `:1369-1370`).
    let dropping = flags & (TCL_READABLE | TCL_WRITABLE);
    let left = with_channel(id, |c| {
        c.mode &= !dropping;
        Ok(c.mode & (TCL_READABLE | TCL_WRITABLE))
    })?;
    if left == 0 {
        return close(id);
    }
    Ok(())
}

/// `Tcl_Seek` (`generic/tclIO.c:7161`): the new position.
pub fn seek(id: usize, offset: i64, whence: Whence) -> Result<i64, String> {
    seek_at(id, offset, whence)
}

/// `Tcl_Tell` (`generic/tclIO.c:7330`).
pub fn tell(id: usize) -> Result<i64, String> {
    with_channel(id, position)
}

/// `Tcl_Eof` (`generic/tclIO.c:7604`).
pub fn at_eof(id: usize) -> bool {
    eof_id(id).unwrap_or(false)
}

/// `Tcl_InputBuffered` (`generic/tclIO.c`).
pub fn input_buffered(id: usize) -> usize {
    with_channel(id, |c| Ok(buffered_input(c))).unwrap_or(0)
}

/// `Tcl_ChannelBuffered` (`generic/tclIO.c`): the output side of the same
/// question.
pub fn output_buffered(id: usize) -> usize {
    with_channel(id, |c| Ok(c.out.len())).unwrap_or(0)
}

/// `statePtr->refCount` (`generic/tclIO.c:1687`).
pub fn ref_count(id: usize) -> isize {
    with_table(|t| t.channels.get(&id).map_or(0, |c| c.ref_count))
}

/// `Tcl_GetChannelBufferSize` (`generic/tclIO.c`).
pub fn buffer_size(id: usize) -> i64 {
    with_channel(id, |c| Ok(c.buffer_size)).unwrap_or(DEFAULT_BUFFER_SIZE)
}

/// `Tcl_SetChannelBufferSize` (`generic/tclIO.c`).
pub fn set_buffer_size(id: usize, size: i64) {
    let _ = with_channel(id, |c| {
        c.buffer_size = size.clamp(1, 1 << 20);
        Ok(())
    });
}

/// Every option as a name/value list, which is what
/// `Tcl_GetChannelOption` answers for a NULL option name
/// (`generic/tclIO.c:7990-7995`).
pub fn all_options(id: usize) -> Result<String, String> {
    let own = with_channel(id, |c| Ok(c.device.options().listed))?;
    let mut parts = Vec::new();
    for option in GENERIC_OPTIONS.iter().chain(own) {
        parts.push((*option).to_string());
        parts.push(get_option(id, option)?);
    }
    Ok(crate::list::join(&parts))
}

/// `Tcl_GetChannelType` (`generic/tclIO.c:2315`): the driver table's address.
pub fn driver_table(id: usize) -> Option<usize> {
    with_channel(id, |c| Ok(c.device.driver_table())).unwrap_or(None)
}

/// `Tcl_GetChannelInstanceData` (`generic/tclIO.c:2262`).
pub fn instance_data(id: usize) -> Option<usize> {
    with_channel(id, |c| Ok(c.device.instance_data())).unwrap_or(None)
}

/// A channel over a file this module did not open itself, read-write: the
/// descriptor-named channel `Tcl_MakeFileChannel` makes.
pub(crate) fn adopt_file(file: File) -> String {
    use std::os::fd::AsRawFd;
    let name = format!("file{}", file.as_raw_fd());
    let mode = TCL_READABLE | TCL_WRITABLE;
    register(create(&name, Box::new(FileDevice::new(file)), mode));
    name
}

// ── what the event loop asks ─────────────────────────────────────────────

/// What each channel waits for of its own: a server for connections, and a
/// device that had no room for the rest of the output until it has.
pub(crate) fn waiting() -> Vec<(usize, i32)> {
    with_table(|t| {
        let mut all = Vec::new();
        for (id, c) in &t.channels {
            if c.mode & (TCL_READABLE | TCL_WRITABLE) == 0 && c.device.type_name() == "tcp" {
                all.push((*id, TCL_READABLE));
            }
            if c.flushing {
                all.push((*id, TCL_WRITABLE));
            }
        }
        all
    })
}

/// The descriptors whose readiness is the channel's.
pub(crate) fn handles(id: usize, direction: i32) -> Vec<i32> {
    with_table(|t| {
        let c = t.channels.get(&id);
        c.map_or_else(Vec::new, |c| c.device.handles(direction))
    })
}

/// Whether there is input an event may be raised for without the device
/// having any: what was read ahead, unless the last input command wanted more.
pub(crate) fn has_input(id: usize) -> bool {
    with_channel(id, |c| {
        Ok(!c.blocked && (c.at < c.text.len() || c.decoded < c.raw.len()))
    })
    .unwrap_or(false)
}

pub(crate) fn is_flushing(id: usize) -> bool {
    with_table(|t| t.channels.get(&id).is_some_and(|c| c.flushing))
}

pub(crate) fn accept_on(id: usize) -> Option<(std::os::fd::OwnedFd, String)> {
    with_table(|t| t.channels.get_mut(&id)?.device.accept())
}

/// The processes behind a channel `open |command` made.
pub(crate) fn pids(id: usize) -> Vec<u32> {
    with_table(|t| {
        t.channels
            .get(&id)
            .map_or_else(Vec::new, |c| c.device.pids())
    })
}

// ── what `fcopy` asks ────────────────────────────────────────────────────

/// Put the two ends of a copy in the mode it needs: not blocking for one in
/// the background, blocking for the other kind.
pub(crate) fn begin_copy(input: usize, output: usize, background: bool) -> Result<(), String> {
    for id in [input, output] {
        with_channel(id, |c| {
            c.copying = background;
            c.device.set_blocking(!background)
        })?;
    }
    Ok(())
}

/// Give both ends the mode their `-blocking` says.
pub(crate) fn end_copy(input: usize, output: usize) {
    for id in [input, output] {
        let _ = with_channel(id, |c| {
            c.copying = false;
            c.device.set_blocking(c.blocking)
        });
    }
}

/// Up to `count` characters for a copy, and the error that cut them short.
pub(crate) fn read_for_copy(id: usize, count: i64) -> (String, Option<String>) {
    match read_until(id, Some(count)) {
        Ok((text, stopped)) => (text, stopped.map(|(message, _)| message)),
        Err(message) => (String::new(), Some(message)),
    }
}

/// Write a copied buffer through to the device.
pub(crate) fn write_for_copy(id: usize, text: &str, sink: &Output) -> Result<(), String> {
    write_id(id, text, Some(sink))?;
    flush_id(id, Some(sink))
}

/// `CheckChannelErrors`: a channel a background copy is using is not the
/// script's to use.
fn not_copying(id: usize, mask: i32, name: &str) -> Result<(), String> {
    if !crate::cmd_fileevent::is_copying(id, mask) {
        return Ok(());
    }
    let what = if mask == TCL_READABLE {
        "reading"
    } else {
        "writing"
    };
    let busy = crate::errorcode::errno_text(libc::EBUSY);
    Err(format!("error {what} \"{name}\": {busy}"))
}

/// `Tcl_OpenFileChannel` (`generic/tclIOUtil.c:345`): the channel's name.
pub fn open_file(path: &str, access: &str) -> Result<String, String> {
    open(path, Some(access), None, None)
}

// ── the channel-handler slots ────────────────────────────────────────────

/// `Tcl_CreateChannelHandler` (`generic/tclIO.c:8874-8949`): remember the
/// handler, then tell the driver the union of every handler's interest through
/// its `watchProc`.
pub fn create_channel_handler(id: usize, mask: i32, proc: usize, client_data: usize) {
    let interest = with_table(|t| {
        let Some(c) = t.channels.get_mut(&id) else {
            return 0;
        };
        c.handlers
            .retain(|h| !(h.proc == proc && h.client_data == client_data));
        if mask != 0 {
            c.handlers.push(ChannelHandler {
                mask,
                proc,
                client_data,
            });
        }
        c.handlers.iter().fold(0, |acc, h| acc | h.mask)
    });
    with_device_detached(id, |device| device.watch(interest));
}

/// `Tcl_DeleteChannelHandler` (`generic/tclIO.c:8951-9020`).
pub fn delete_channel_handler(id: usize, proc: usize, client_data: usize) {
    create_channel_handler(id, 0, proc, client_data);
}

/// Every handler registered for `id` whose mask overlaps `mask` — what
/// `Tcl_NotifyChannel` walks (`generic/tclIO.c`).
pub fn handlers_for(id: usize, mask: i32) -> Vec<(usize, usize, i32)> {
    with_table(|t| {
        t.channels
            .get(&id)
            .map(|c| {
                c.handlers
                    .iter()
                    .filter(|h| h.mask & mask != 0)
                    .map(|h| (h.proc, h.client_data, h.mask & mask))
                    .collect()
            })
            .unwrap_or_default()
    })
}

// ── compiling ────────────────────────────────────────────────────────────

/// The names `compile` accepts. `puts` is not here: the compiler owns it, and
/// only its channel forms reach this module.
pub const COMMANDS: &[&str] = &[
    "open",
    "close",
    "gets",
    "read",
    "flush",
    "eof",
    "seek",
    "tell",
    "fconfigure",
    "fblocked",
    "fcopy",
    "fileevent",
    "socket",
    "chan",
];

/// Lower one of the channel commands. Every argument is an ordinary word, so
/// nothing about a channel is resolved while compiling.
pub(crate) fn compile(c: &mut Compiler, name: &str, args: &[Word]) -> Result<(), CompileError> {
    if name == "chan" {
        return compile_chan(c, args);
    }
    let (id, usage, min, max) = match name {
        "open" => (ext::OPEN, "open fileName ?access? ?permissions?", 1, 3),
        "close" => (ext::CLOSE, "close channel ?direction?", 1, 2),
        "read" => (
            ext::READ,
            "read channel ?numChars?\" or \"read ?-nonewline? channel",
            1,
            2,
        ),
        "flush" => (ext::FLUSH, "flush channel", 1, 1),
        "eof" => (ext::EOF, "eof channel", 1, 1),
        "seek" => (ext::SEEK, "seek channel offset ?origin?", 2, 3),
        "tell" => (ext::TELL, "tell channel", 1, 1),
        "fblocked" => (ext::BLOCKED, "fblocked channel", 1, 1),
        "fconfigure" => (
            ext::FCONFIGURE,
            "fconfigure channel ?-option value ...?",
            1,
            usize::MAX,
        ),
        "fcopy" => return compile_fcopy(c, "fcopy", args),
        "fileevent" => (ext::FILEEVENT, "fileevent channel event ?script?", 2, 3),
        "socket" => (ext::SOCKET, "", 0, usize::MAX),
        "gets" => return compile_gets(c, args),
        other => return c.error(format!("invalid command name \"{other}\"")),
    };
    if args.len() < min || args.len() > max {
        return c.error(format!("wrong # args: should be \"{usage}\""));
    }
    for arg in args {
        c.word(arg)?;
    }
    let argc = u8::try_from(args.len()).map_err(|_| c.err("too many arguments for one command"))?;
    c.emit(Op::Extended(id, argc), 1 - args.len() as i32);
    Ok(())
}

/// `fcopy input output ?-size size? ?-command callback?`.
fn compile_fcopy(c: &mut Compiler, name: &str, args: &[Word]) -> Result<(), CompileError> {
    if !matches!(args.len(), 2 | 4 | 6) {
        return c.error(format!(
            "wrong # args: should be \"{name} input output ?-size size? ?-command callback?\""
        ));
    }
    for arg in args {
        c.word(arg)?;
    }
    c.emit(
        Op::Extended(ext::FCOPY, args.len() as u8),
        1 - args.len() as i32,
    );
    Ok(())
}

/// The subcommands of `chan` in the order the interpreter lists them
/// (`generic/tclIO.c`'s `Tcl_ChanObjCmd`).
const CHAN_SUBCOMMANDS: &[&str] = &[
    "blocked",
    "close",
    "configure",
    "copy",
    "create",
    "eof",
    "event",
    "flush",
    "gets",
    "isbinary",
    "names",
    "pending",
    "pipe",
    "pop",
    "postevent",
    "push",
    "puts",
    "read",
    "seek",
    "tell",
    "truncate",
];

/// `chan subcommand ?arg ...?`: the same operations as the standalone commands,
/// refused for the wrong argument count in `chan`'s own usage wording.
fn compile_chan(c: &mut Compiler, args: &[Word]) -> Result<(), CompileError> {
    let Some((first, rest)) = args.split_first() else {
        return c.error("wrong # args: should be \"chan subcommand ?arg ...?\"");
    };
    let given = c.literal_of(first, "chan subcommand")?.to_string();
    let sub = match crate::assoc::resolve(&given, CHAN_SUBCOMMANDS) {
        Ok(sub) => sub,
        Err(message) => return c.error(message),
    };
    let usage = |usage: &str| format!("wrong # args: should be \"chan {usage}\"");
    let (id, usage_text, min, max) = match sub {
        "close" => (ext::CLOSE, "close channel ?direction?", 1, 2),
        "eof" => (ext::EOF, "eof channel", 1, 1),
        "flush" => (ext::FLUSH, "flush channel", 1, 1),
        "read" => (
            ext::READ,
            "read channel ?numChars?\" or \"chan read ?-nonewline? channel",
            1,
            2,
        ),
        "seek" => (ext::SEEK, "seek channel offset ?origin?", 2, 3),
        "tell" => (ext::TELL, "tell channel", 1, 1),
        "configure" => (
            ext::FCONFIGURE,
            "configure channel ?-option value ...?",
            1,
            usize::MAX,
        ),
        "blocked" => (ext::BLOCKED, "blocked channel", 1, 1),
        "isbinary" => (ext::ISBINARY, "isbinary channel", 1, 1),
        "names" => (ext::NAMES, "names ?pattern?", 0, 1),
        "event" => (ext::FILEEVENT, "event channel event ?script?", 2, 3),
        "pending" => (ext::PENDING, "pending mode channel", 2, 2),
        "pipe" => (ext::PIPE, "pipe ", 0, 0),
        "truncate" => (ext::TRUNCATE, "truncate channel ?length?", 1, 2),
        "copy" => return compile_fcopy(c, "chan copy", rest),
        "gets" => {
            if !(1..=2).contains(&rest.len()) {
                return c.error(usage("gets channel ?varName?"));
            }
            return compile_gets(c, rest);
        }
        "puts" => {
            let flagged = rest.first().and_then(Word::as_literal) == Some("-nonewline");
            if rest.is_empty() || rest.len() > 3 || (rest.len() == 3 && !flagged) {
                return c.error(usage("puts ?-nonewline? ?channel? string"));
            }
            return c.cmd_puts(rest);
        }
        other => {
            return c.error(format!(
                "chan {other} is not supported yet: it needs a channel driver written in Tcl"
            ))
        }
    };
    if rest.len() < min || rest.len() > max {
        return c.error(usage(usage_text));
    }
    for arg in rest {
        c.word(arg)?;
    }
    let argc = u8::try_from(rest.len()).map_err(|_| c.err("too many arguments for one command"))?;
    c.emit(Op::Extended(id, argc), 1 - rest.len() as i32);
    Ok(())
}

/// `gets channel ?varName?`. The variable travels as where it lives, the way
/// `regexp`'s match variables do, because the op assigns to it and yields the
/// character count instead of the line.
fn compile_gets(c: &mut Compiler, args: &[Word]) -> Result<(), CompileError> {
    let (channel, var) = match args {
        [channel] => (channel, None),
        [channel, var] => (channel, Some(var)),
        _ => return c.error("wrong # args: should be \"gets channel ?varName?\""),
    };
    c.word(channel)?;
    let operands = match var {
        None => 1,
        Some(word) => {
            // The name too, for the refusal an array earns; an element is
            // the pair `[array, index]` at its array's place.
            let target = c.target_of(word)?;
            c.push_result_var(&target)?;
            3
        }
    };
    c.emit(Op::Extended(ext::GETS, operands), 1 - operands as i32);
    Ok(())
}

/// `puts ?-nonewline? channel string`, lowered by the compiler's own `puts`
/// once it has seen a channel argument.
pub(crate) fn compile_puts(
    c: &mut Compiler,
    channel: &Word,
    value: &Word,
    newline: bool,
) -> Result<(), CompileError> {
    c.word(channel)?;
    c.word(value)?;
    c.emit(Op::Extended(ext::CH_PUTS, u8::from(newline)), -1);
    Ok(())
}

// ── running ──────────────────────────────────────────────────────────────

/// The channel ops. `sink` is the running interpreter's output, which the
/// standard output channel writes through.
pub(crate) fn run(vm: &mut VM, id: u16, arg: u8, sink: &Output) -> Result<(), TclError> {
    // Every op but one takes its stack depth from the inline operand.
    // [`ext::CH_PUTS`] spends that operand on `-nonewline` instead, and always
    // has the channel and the string below it.
    let count = if id == ext::CH_PUTS { 2 } else { arg as usize };
    let mut operands = Vec::with_capacity(count);
    for _ in 0..count {
        operands.push(vm.pop());
    }
    operands.reverse();
    let text = |i: usize| to_tcl_string(operands.get(i).unwrap_or(&Value::Undef));

    let result = match id {
        ext::OPEN => Value::Str(Arc::new(open(
            &text(0),
            operands.get(1).map(|_| text(1)).as_deref(),
            operands.get(2).map(|_| text(2)).as_deref(),
            Some(sink),
        )?)),
        ext::CLOSE => {
            // What a command still has to write comes after the script's own.
            if lookup(&text(0)).is_some_and(|id| !pids(id).is_empty()) {
                sink.flush();
            }
            close_command(&text(0), operands.get(1).map(|_| text(1)).as_deref())?;
            empty()
        }
        ext::GETS => {
            let channel = resolve_readable(&text(0))?;
            not_copying(channel, TCL_READABLE, &text(0))?;
            let line = gets_id(channel)?;
            match operands.get(2) {
                None => Value::Str(Arc::new(line.unwrap_or_default())),
                Some(place) => {
                    let value = line.clone().unwrap_or_default();
                    let place = result_place(place)?;
                    let value = Value::Str(Arc::new(value));
                    crate::runtime::set_named(vm, &operands[1], place, value)?;
                    Value::Int(match line {
                        Some(l) => l.chars().count() as i64,
                        None => -1,
                    })
                }
            }
        }
        ext::READ => read_command(operands.len(), &text)?,
        ext::CH_PUTS => {
            let channel = resolve_writable(&text(0))?;
            not_copying(channel, TCL_WRITABLE, &text(0))?;
            let mut out = text(1);
            if arg == 1 {
                out.push('\n');
            }
            write_id(channel, &out, Some(sink))?;
            empty()
        }
        ext::FLUSH => {
            let channel = resolve_writable(&text(0))?;
            flush_id(channel, Some(sink))
                .map_err(|e| format!("error flushing \"{}\": {e}", text(0)))?;
            empty()
        }
        ext::EOF => Value::Int(i64::from(eof_id(resolve(&text(0))?)?)),
        ext::SEEK => {
            seek_command(&text(0), &text(1), operands.get(2).map(|_| text(2)))?;
            empty()
        }
        ext::TELL => Value::Int(tell(resolve(&text(0))?)?),
        ext::FCONFIGURE => {
            let rest: Vec<String> = (1..operands.len()).map(text).collect();
            Value::Str(Arc::new(fconfigure(&text(0), &rest)?))
        }
        ext::NAMES => Value::Str(Arc::new(channel_names(
            operands.first().map(|_| text(0)).as_deref(),
        ))),
        ext::ISBINARY => {
            let id = resolve(&text(0))?;
            Value::Int(i64::from(with_channel(id, |c| Ok(c.is_binary()))?))
        }
        ext::BLOCKED => {
            let id = resolve_readable(&text(0))?;
            Value::Int(i64::from(with_channel(id, |c| Ok(c.blocked))?))
        }
        ext::FILEEVENT => {
            let words: Vec<String> = (0..operands.len()).map(text).collect();
            Value::Str(Arc::new(crate::cmd_fileevent::fileevent(&words)?))
        }
        ext::FCOPY => {
            let words: Vec<String> = (0..operands.len()).map(text).collect();
            Value::Str(Arc::new(crate::cmd_fileevent::fcopy(&words, sink)?))
        }
        ext::SOCKET => {
            let words: Vec<String> = (0..operands.len()).map(text).collect();
            Value::Str(Arc::new(crate::cmd_socket::socket(&words)?))
        }
        ext::PENDING => Value::Int(pending_command(&text(0), &text(1))?),
        ext::PIPE => Value::Str(Arc::new(pipe_command()?)),
        ext::TRUNCATE => {
            truncate_command(&text(0), operands.get(1).map(|_| text(1)).as_deref())?;
            empty()
        }
        other => return Err(format!("unknown channel op {other}").into()),
    };
    vm.push(result);
    Ok(())
}

/// `puts ?-nonewline? string`, through the standard output channel.
pub(crate) fn puts(vm: &mut VM, newline: u8, sink: &Output) -> Result<(), TclError> {
    let mut text = to_tcl_string(&vm.pop());
    if newline == 1 {
        text.push('\n');
    }
    write_id(resolve_writable("stdout")?, &text, Some(sink))?;
    vm.push(empty());
    Ok(())
}

/// `puts`'s own empty result.
fn empty() -> Value {
    Value::Str(Arc::new(String::new()))
}

/// Store a line in the variable an encoded place operand names, as
/// [`crate::regexp`]'s match variables are stored: an array refuses, in
/// `Tcl_ObjSetVar2`'s words, naming `name`.
pub(crate) fn assign(vm: &mut VM, name: &str, encoded: &Value, value: &str) -> Result<(), String> {
    let place = result_place(encoded)?;
    crate::runtime::set_scalar(vm, place, name, Value::Str(Arc::new(value.to_string())))
}

/// The place a result-variable operand encodes: the index shifted up by one,
/// with the frame-slot bit at the bottom.
fn result_place(encoded: &Value) -> Result<crate::compiler::Place, String> {
    let raw = match encoded {
        Value::Int(v) => *v,
        other => return Err(format!("gets: not a variable place: {other:?}")),
    };
    place_at(&Value::Int(raw >> 1), raw & 1 == 1)
}

/// A channel that must be readable, in `Tcl_ReadChars`'s wording for one that
/// is not (`generic/tclIO.c`'s `CheckChannelErrors`).
pub(crate) fn resolve_readable(name: &str) -> Result<usize, String> {
    let id = resolve(name)?;
    if !with_channel(id, |c| Ok(c.readable()))? {
        return Err(format!("channel \"{name}\" wasn't opened for reading"));
    }
    Ok(id)
}

/// The same for the write side.
pub(crate) fn resolve_writable(name: &str) -> Result<usize, String> {
    let id = resolve(name)?;
    if !with_channel(id, |c| Ok(c.writable()))? {
        return Err(format!("channel \"{name}\" wasn't opened for writing"));
    }
    Ok(id)
}

/// An access word decoded, as `TclGetOpenMode` (`generic/tclIOUtil.c:1445`)
/// leaves it: the `O_*` flags, plus the two `modeFlags` bits that tell the
/// caller to seek to the end (`1`) and to switch to binary
/// (`CHANNEL_RAW_MODE`).
#[derive(Default)]
struct OpenMode {
    read: bool,
    write: bool,
    create: bool,
    trunc: bool,
    append: bool,
    excl: bool,
    noctty: bool,
    nonblock: bool,
    seek_to_end: bool,
    binary: bool,
}

/// `TclGetOpenMode`: the `fopen`-like strings (`r`, `w+`, `ab`, `r+b`), told
/// apart by a lower-case first letter, and otherwise a list of POSIX flag names
/// (`{WRONLY CREAT TRUNC}`), each with tclsh's own wording for what is wrong.
fn get_open_mode(access: &str) -> Result<OpenMode, String> {
    let mut m = OpenMode {
        read: true,
        ..OpenMode::default()
    };
    let bytes = access.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_lowercase) {
        let illegal = || format!("illegal access mode \"{access}\"");
        match bytes[0] {
            b'r' => {}
            b'w' => (m.read, m.write, m.create, m.trunc) = (false, true, true, true),
            // `O_APPEND` for the OS's own seek-to-end on every write
            // ("Bug 680143").
            b'a' => {
                (m.read, m.write, m.create, m.append) = (false, true, true, true);
                m.seek_to_end = true;
            }
            _ => return Err(illegal()),
        }
        // At most two modifier characters, neither repeating the one before it.
        let mut i = 1;
        while i < 3 && i < bytes.len() {
            if bytes[i] == bytes[i - 1] {
                return Err(illegal());
            }
            match bytes[i] {
                // `O_APPEND` is removed so that `seek` works ("Bug 1773127").
                b'+' => (m.read, m.write, m.append) = (true, true, false),
                b'b' => m.binary = true,
                _ => return Err(illegal()),
            }
            i += 1;
        }
        if i != bytes.len() {
            return Err(illegal());
        }
        return Ok(m);
    }
    let mut got_rw = false;
    for flag in crate::list::split(access)? {
        let repeated = |already: bool| {
            if already {
                Err(format!("access mode \"{flag}\" repeated"))
            } else {
                Ok(true)
            }
        };
        match flag.as_str() {
            "RDONLY" | "WRONLY" | "RDWR" => {
                if got_rw {
                    return Err(format!(
                        "invalid access mode \"{flag}\": modes RDONLY, RDWR, and WRONLY \
                         cannot be combined"
                    ));
                }
                (m.read, m.write) = match flag.as_str() {
                    "RDONLY" => (true, false),
                    "WRONLY" => (false, true),
                    _ => (true, true),
                };
                got_rw = true;
            }
            "APPEND" => {
                m.append = repeated(m.append)?;
                m.seek_to_end = true;
            }
            "CREAT" => m.create = repeated(m.create)?,
            "EXCL" => m.excl = repeated(m.excl)?,
            "NOCTTY" => m.noctty = repeated(m.noctty)?,
            "NONBLOCK" => m.nonblock = repeated(m.nonblock)?,
            "TRUNC" => m.trunc = repeated(m.trunc)?,
            "BINARY" => m.binary = repeated(m.binary)?,
            _ => {
                return Err(format!(
                    "invalid access mode \"{flag}\": must be APPEND, BINARY, CREAT, EXCL, \
                     NOCTTY, NONBLOCK, RDONLY, RDWR, TRUNC, or WRONLY"
                ))
            }
        }
    }
    if !got_rw {
        return Err("access mode must include either RDONLY, RDWR, or WRONLY".to_string());
    }
    Ok(m)
}

/// `open`'s `permissions` word (`Tcl_OpenObjCmd`, `generic/tclIOCmd.c:1164-1193`):
/// a legacy octal `0NNN` first, and otherwise any Tcl integer, which
/// `TclGetIntFromObj` accepts within `±UINT_MAX` and truncates to an `int`.
fn open_permissions(word: &str) -> Result<u32, String> {
    let trimmed = word.trim_start_matches(|c: char| crate::list::is_space(c as u8) && c.is_ascii());
    let legacy = trimmed
        .strip_prefix('0')
        .filter(|r| r.starts_with(|c: char| ('0'..='7').contains(&c)));
    if let Some(v) = legacy.and_then(|r| crate::list::parse_int_exact(&format!("0o{r}"))) {
        return Ok(v as u32);
    }
    match crate::list::parse_int_exact(word) {
        Some(v) if (-(u32::MAX as i64)..=u32::MAX as i64).contains(&v) => Ok(v as u32),
        Some(_) => Err("integer value too large to represent".to_string()),
        None if crate::list::parse_int(word).is_some() => {
            Err("integer value too large to represent".to_string())
        }
        None => Err(format!("expected integer but got \"{word}\"")),
    }
}

/// `open fileName ?access? ?permissions?`.
///
/// The channel's name is `file` followed by the descriptor number, which is
/// what `TclpOpenFileChannel` builds it from
/// (`unix/tclUnixChan.c:1845`, `:1859`) — so a script that prints a channel
/// name prints the same name tclsh does.
fn open(
    path: &str,
    access: Option<&str>,
    permissions: Option<&str>,
    sink: Option<&Output>,
) -> Result<String, String> {
    // The permissions are read before the file name is looked at, as
    // `Tcl_OpenObjCmd` does.
    let prot = permissions
        .map(open_permissions)
        .transpose()?
        .unwrap_or(0o666);
    let m = get_open_mode(access.unwrap_or("r"))?;
    let mode = match (m.read, m.write) {
        (true, false) => TCL_READABLE,
        (false, true) => TCL_WRITABLE,
        _ => TCL_READABLE | TCL_WRITABLE,
    };
    if let Some(command) = path.strip_prefix('|') {
        // The commands may write where the script does, after what it wrote.
        if let Some(out) = sink {
            out.flush();
        }
        let (device, fd) = crate::cmd_process::open_pipeline(
            &crate::list::split(command)?,
            mode & TCL_READABLE != 0,
            mode & TCL_WRITABLE != 0,
        )?;
        return add_file(fd, device, mode, m.binary);
    }
    let mut file = open_fd(path, &m, prot)
        .map_err(|e| format!("couldn't open \"{path}\": {}", errno_message(&e)))?;
    // `modeFlags & 1`: the caller seeks to the end once the channel exists
    // (`generic/tclIOUtil.c:2232`). Without it `tell` on a freshly opened `a`
    // channel answers 0 where tclsh answers the file's size.
    if m.seek_to_end {
        file.seek(SeekFrom::End(0)).map_err(|e| {
            format!(
                "could not seek to end of file while opening \"{path}\": {}",
                errno_message(&e)
            )
        })?;
    }
    let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
    add_file(fd, Box::new(FileDevice::new(file)), mode, m.binary)
}

/// Open a channel named after the descriptor `fd`. `binary` is
/// `CHANNEL_RAW_MODE` (`generic/tclIOUtil.c:2242`).
fn add_file(fd: i32, device: Box<dyn Device>, mode: i32, binary: bool) -> Result<String, String> {
    let id = create(&format!("file{fd}"), device, mode);
    open_as(id);
    if binary {
        set_translation(id, "binary")?;
    }
    with_channel(id, |c| Ok(c.name.clone()))
}

/// `chan pipe` (`ChanPipeObjCmd`): the channels of a new pipe's two ends.
fn pipe_command() -> Result<String, String> {
    let (read, write) = crate::cmd_process::pipe().map_err(|e| e.msg)?;
    let mut names = Vec::new();
    for (file, mode) in [(read, TCL_READABLE), (write, TCL_WRITABLE)] {
        let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
        names.push(add_file(fd, Box::new(FileDevice::new(file)), mode, false)?);
    }
    Ok(crate::list::join(&names))
}

/// `chan pending mode channel` (`ChanPendingObjCmd`).
fn pending_command(mode: &str, name: &str) -> Result<i64, String> {
    let input = match crate::cmd_string::resolve(mode, &["input", "output"]) {
        Some(mode) => mode == "input",
        None => return Err(format!("bad mode \"{mode}\": must be input or output")),
    };
    let id = resolve(name)?;
    with_channel(id, |c| {
        Ok(match input {
            true if c.readable() => buffered_input(c) as i64,
            false if c.writable() => c.out.len() as i64,
            _ => -1,
        })
    })
}

/// `chan truncate channel ?length?` (`ChanTruncateObjCmd`): cut the file there,
/// or where the channel stands, which is where it goes on standing.
fn truncate_command(name: &str, length: Option<&str>) -> Result<(), String> {
    let id = resolve(name)?;
    let length = match length {
        Some(word) => crate::list::wide(word)?,
        None => tell(id)?,
    };
    if length < 0 {
        return Err("cannot truncate to negative length of file".to_string());
    }
    let failed = |e: String| format!("error during truncate on \"{name}\": {e}");
    flush_id(id, None).map_err(failed)?;
    with_channel(id, |c| {
        let at = position(c)?;
        c.raw.clear();
        if at >= 0 {
            c.device.seek(at, Whence::Start)?;
        }
        c.device.truncate(length).map_err(failed)
    })
}

/// open(2) with exactly the flags `TclGetOpenMode` decoded. `OpenOptions` is not
/// used because it rewrites them: it refuses `O_CREAT` or `O_TRUNC` without
/// write access and turns `O_APPEND` into a write mode, all of which the
/// syscall — and so tclsh — accepts as written (`{RDONLY CREAT}`).
fn open_fd(path: &str, m: &OpenMode, prot: u32) -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    let mut flags = match (m.read, m.write) {
        (true, false) => libc::O_RDONLY,
        (false, true) => libc::O_WRONLY,
        _ => libc::O_RDWR,
    };
    for (on, flag) in [
        (m.create, libc::O_CREAT),
        (m.trunc, libc::O_TRUNC),
        (m.append, libc::O_APPEND),
        (m.excl, libc::O_EXCL),
        (m.noctty, libc::O_NOCTTY),
        (m.nonblock, libc::O_NONBLOCK),
    ] {
        if on {
            flags |= flag;
        }
    }
    // `TclpOpenFileChannel` marks the descriptor close-on-exec
    // (`unix/tclUnixChan.c`), as `std::fs::File::open` also does.
    flags |= libc::O_CLOEXEC;
    let c_path = std::ffi::CString::new(path)
        .map_err(|_| std::io::Error::from_raw_os_error(libc::ENOENT))?;
    // SAFETY: `c_path` is a valid NUL-terminated string for the duration of the
    // call, and a non-negative return is a descriptor this process now owns.
    let fd = unsafe { libc::open(c_path.as_ptr(), flags, prot as libc::c_uint) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just returned by open(2) and nothing else holds it.
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

/// `close channel ?direction?`.
pub(crate) fn close_command(name: &str, direction: Option<&str>) -> Result<(), TclError> {
    let id = resolve(name)?;
    if let Some(direction) = direction {
        let (want, side) = match direction {
            "r" | "re" | "rea" | "read" => (TCL_READABLE, "read"),
            "w" | "wr" | "wri" | "writ" | "write" => (TCL_WRITABLE, "write"),
            other => return Err(format!("bad direction \"{other}\": must be read or write").into()),
        };
        let mode = mode_of(id);
        if mode & want == 0 {
            return Err(format!(
                "Half-close of {side}-side not possible, side not opened or already closed"
            )
            .into());
        }
        // A channel with only the named side open is closed outright, which is
        // what `Tcl_CloseEx` does once no side is left — `close $f r` on a
        // read-only channel is a plain close in tclsh, measured.
        //
        // A genuine half-close is the driver's to make (`Tcl_CloseEx`,
        // `generic/tclIO.c:3653-3660`).
        if mode & !want & (TCL_READABLE | TCL_WRITABLE) != 0 {
            if want == TCL_WRITABLE {
                drain(id);
                flush_id(id, None)?;
            }
            return with_channel(id, |c| {
                c.device.close_side(want)?;
                c.mode &= !want;
                Ok(())
            })
            .map_err(TclError::plain);
        }
    }
    let last = with_table(|t| {
        t.channels.get_mut(&id).is_some_and(|c| {
            c.ref_count -= 1;
            c.ref_count <= 0
        })
    });
    match last {
        true => close_id(id),
        false => Ok(()),
    }
}

/// `read channel ?numChars?` and `read ?-nonewline? channel`, which are two
/// grammars over the same two words.
fn read_command(argc: usize, text: &impl Fn(usize) -> String) -> Result<Value, TclError> {
    let (name, count_word, nonewline) = match argc {
        1 => (text(0), None, false),
        2 if text(0) == "-nonewline" => (text(1), None, true),
        2 => (text(0), Some(text(1)), false),
        _ => {
            return Err("wrong # args: should be \"read channel ?numChars?\" or \
                 \"read ?-nonewline? channel\""
                .to_string()
                .into())
        }
    };
    // The channel is resolved and checked before `numChars` is read, which is
    // the order `Tcl_ReadObjCmd` uses and is observable: `read $writeonly xyz`
    // reports the channel rather than the count.
    let id = resolve_readable(&name)?;
    // A negative count is not "read everything", it is refused — the same
    // message a non-numeric one gets.
    let count = match count_word {
        None => None,
        Some(n) => Some(
            n.parse::<i64>()
                .ok()
                .filter(|v| *v >= 0)
                .ok_or_else(|| format!("expected non-negative integer but got \"{n}\""))?,
        ),
    };
    not_copying(id, TCL_READABLE, &name)?;
    let mut out = read_id(id, count).map_err(|e| {
        let mut error = TclError::plain(e.message);
        error.opts = e
            .data
            .map(|data| ("-data".to_string(), data))
            .into_iter()
            .collect();
        error
    })?;
    // One newline, not every trailing one: `read -nonewline` on a file ending
    // in two blank lines keeps the first of them. Measured against tclsh.
    if nonewline && out.ends_with('\n') {
        out.pop();
    }
    Ok(Value::Str(Arc::new(out)))
}

/// `seek channel offset ?origin?` (`generic/tclIO.c:7161`).
fn seek_command(name: &str, offset: &str, origin: Option<String>) -> Result<(), String> {
    let id = resolve(name)?;
    let offset: i64 = offset
        .parse()
        .map_err(|_| format!("expected integer but got \"{offset}\""))?;
    let whence = match origin.as_deref().unwrap_or("start") {
        "start" => Whence::Start,
        "current" => Whence::Current,
        "end" => Whence::End,
        other => {
            return Err(format!(
                "bad origin \"{other}\": must be start, current, or end"
            ))
        }
    };
    seek_at(id, offset, whence)
        .map(|_| ())
        .map_err(|e| match e.as_str() {
            "illegal seek" => format!("error during seek on \"{name}\": illegal seek"),
            _ => e,
        })
}

/// The seek itself, by id: `Tcl_Seek` (`generic/tclIO.c:7161`).
///
/// A seek discards what is buffered on both sides and clears the end-of-file
/// condition (`generic/tclIO.c:7230-7250`), which is what makes `seek $f 0`
/// followed by `read $f` answer the whole file again.
fn seek_at(id: usize, offset: i64, whence: Whence) -> Result<i64, String> {
    flush_id(id, None)?;
    with_channel(id, |c| {
        if !c.device.seekable() {
            return Err("illegal seek".to_string());
        }
        // The position the script asked for is a position in the *file*, and
        // what is buffered here was read past it, so it has to go first.
        let buffered = buffered_input(c) as i64;
        let offset = if whence == Whence::Current {
            offset - buffered
        } else {
            offset
        };
        let at = c.device.seek(offset, whence)?;
        c.raw.clear();
        c.device_eof = false;
        c.at_eof_char = false;
        c.blocked = false;
        c.saw_cr = false;
        Ok(at)
    })
}

/// `fconfigure channel ?-option value ...?`.
fn fconfigure(name: &str, rest: &[String]) -> Result<String, String> {
    let id = resolve(name)?;
    match rest.len() {
        0 => all_options(id),
        1 => get_option(id, &rest[0]),
        n if n % 2 == 0 => {
            for pair in rest.chunks(2) {
                set_option(id, &pair[0], &pair[1])?;
            }
            Ok(String::new())
        }
        // An odd number of option words past the first is a shape error rather
        // than a missing value: tclsh reports the usage.
        _ => Err("wrong # args: should be \"fconfigure channel ?-option value ...?\"".to_string()),
    }
}

/// `chan names ?pattern?` (`Tcl_GetChannelNames`, `generic/tclIO.c`): the open
/// channels whose name matches the glob pattern. The standard three come first
/// and the rest in the order they were opened; tclsh's order is that of a hash
/// table and is not something a script can rely on.
pub(crate) fn channel_names(pattern: Option<&str>) -> String {
    for kind in [TCL_STDIN, TCL_STDOUT, TCL_STDERR] {
        std_channel(kind);
    }
    let mut named: Vec<(usize, String)> = with_table(|t| {
        t.names
            .iter()
            .map(|(name, id)| (*id, name.clone()))
            .collect()
    });
    // The standard three in their usual order, then the rest as opened.
    let std_rank = |name: &str| {
        ["stdin", "stdout", "stderr"]
            .iter()
            .position(|s| *s == name)
    };
    named.sort_by_key(|(id, name)| (std_rank(name).unwrap_or(3), *id));
    let kept: Vec<String> = named
        .into_iter()
        .map(|(_, name)| name)
        .filter(|name| pattern.is_none_or(|p| crate::list::glob_match(p, name)))
        .collect();
    crate::list::join(&kept)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A channel's name is the one `open` returned, and it is gone once the
    /// channel is closed — the two halves of the name table.
    #[test]
    fn a_closed_channel_gives_its_name_back() {
        let path = std::env::temp_dir().join(format!("tclrs-chan-name-{}", std::process::id()));
        std::fs::write(&path, b"x").expect("write");
        let name = open(path.to_str().expect("path"), None, None, None).expect("open");
        assert!(lookup(&name).is_some());
        close_command(&name, None).expect("close");
        assert!(lookup(&name).is_none());
        let _ = std::fs::remove_file(&path);
    }

    /// `auto` answers `\n` for all three line endings, and a `\r\n` split
    /// across two fills stays one line ending — the reason `saw_cr` exists.
    #[test]
    fn auto_translation_joins_a_split_carriage_return() {
        let id = create(
            "test",
            Box::new(StdDevice {
                kind: StdKind::In,
                feed: None,
            }),
            TCL_READABLE,
        );
        let (mut out, mut all) = (String::new(), usize::MAX);
        with_channel(id, |c| {
            for piece in ["a\r", "\nb\rc\nd"] {
                c.raw.extend_from_slice(piece.as_bytes());
                decode(c, false)?;
                take(c, &mut out, &mut all, false);
            }
            Ok(())
        })
        .expect("the channel is open");
        assert_eq!(out, "a\nb\nc\nd");
    }
}
