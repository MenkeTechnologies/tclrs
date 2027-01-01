//! `socket` — the TCP channels of `unix/tclUnixSock.c`.
//!
//! A client is a stream device; a server is a device with one listening
//! descriptor per address it is bound to, whose readiness is a connection to
//! [`accept`]. Name resolution is the C library's `getaddrinfo` and
//! `getnameinfo`, as it is there.

use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use crate::cmd_channel::{self as channel, Device, DeviceOptions, TCL_READABLE, TCL_WRITABLE};
use crate::errorcode::errno_text;

const USAGE: &str = "wrong # args: should be \"socket ?-async? ?-myaddr addr? ?-myport myport? \
     host port\" or \"socket -server command ?-backlog count? ?-myaddr addr? \
     ?-reuseaddr boolean? ?-reuseport boolean? port\"";

const OPTIONS: &[&str] = &[
    "-async",
    "-backlog",
    "-myaddr",
    "-myport",
    "-reuseaddr",
    "-reuseport",
    "-server",
];

/// `socket` (`Tcl_SocketObjCmd`, `generic/tclIOCmd.c:1526`).
pub(crate) fn socket(words: &[String]) -> Result<String, String> {
    let (mut server, mut my_addr, mut my_port, mut backlog) = (None, None, 0, None);
    let (mut is_async, mut reuse_addr, mut reuse_port) = (false, None, None);
    let mut at = 0;
    while let Some(option) = words.get(at).filter(|w| w.starts_with('-')) {
        let Some(option) = OPTIONS.iter().find(|o| *o == option) else {
            return Err(format!(
                "bad option \"{option}\": must be -async, -backlog, -myaddr, -myport, \
                 -reuseaddr, -reuseport, or -server"
            ));
        };
        at += 1;
        if *option == "-async" {
            if server.is_some() {
                return Err("cannot set -async option for server sockets".to_string());
            }
            is_async = true;
            continue;
        }
        if *option == "-server" && is_async {
            return Err("cannot set -async option for server sockets".to_string());
        }
        let Some(value) = words.get(at) else {
            return Err(format!("no argument given for {option} option"));
        };
        at += 1;
        match *option {
            "-myaddr" => my_addr = Some(value.as_str()),
            "-myport" => my_port = port_number(value)?,
            "-server" => server = Some(value.as_str()),
            "-reuseaddr" => reuse_addr = Some(channel::boolean(value)?),
            "-reuseport" => reuse_port = Some(channel::boolean(value)?),
            _ => backlog = Some(crate::list::wide(value)? as i32),
        }
    }
    let rest = &words[at..];
    if let Some(script) = server {
        if my_port != 0 {
            return Err("option -myport is not valid for servers".to_string());
        }
        let [port] = rest else {
            return Err(USAGE.to_string());
        };
        let port = port_number(port).map_err(|_| {
            crate::runtime::coded(
                "TCL VALUE NUMBER",
                "couldn't open socket: invalid port number",
            )
        })?;
        return listen(
            script,
            my_addr,
            port,
            backlog.unwrap_or(libc::SOMAXCONN),
            reuse_addr.unwrap_or(true),
            reuse_port.unwrap_or(false),
        );
    }
    if rest.is_empty() {
        return Err(USAGE.to_string());
    }
    if reuse_addr.is_some() || reuse_port.is_some() || backlog.is_some() {
        return Err(
            "options -backlog, -reuseaddr, and -reuseport are only valid for servers".to_string(),
        );
    }
    let [host, port] = rest else {
        return Err(USAGE.to_string());
    };
    connect(host, port_number(port)?, my_addr, my_port, is_async)
}

/// `TclSockGetPort`: a number, or a service's name.
fn port_number(word: &str) -> Result<u16, String> {
    let number = match crate::list::wide(word) {
        Ok(number) => number,
        Err(refusal) => {
            let name = CString::new(word).map_err(|_| refusal.clone())?;
            // SAFETY: both arguments are NUL-terminated strings, and the entry
            // is read before anything else can ask for another.
            unsafe {
                let entry = libc::getservbyname(name.as_ptr(), c"tcp".as_ptr());
                match entry.is_null() {
                    true => return Err(refusal),
                    false => i64::from(u16::from_be((*entry).s_port as u16)),
                }
            }
        }
    };
    u16::try_from(number).map_err(|_| match number < 0 {
        true => format!("expected integer but got \"{word}\""),
        false => "couldn't open socket: port number too high".to_string(),
    })
}

// ── addresses ────────────────────────────────────────────────────────────

/// A socket address as the system calls take one.
#[derive(Clone, Copy)]
struct Address {
    storage: libc::sockaddr_storage,
    len: libc::socklen_t,
}

impl Address {
    /// The address a system call fills in.
    fn from_call(
        call: impl FnOnce(*mut libc::sockaddr, *mut libc::socklen_t) -> i32,
    ) -> Option<Address> {
        // SAFETY: `sockaddr_storage` is plain data, for which zeroes are valid.
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of_val(&storage) as libc::socklen_t;
        let ok = call((&raw mut storage).cast(), &mut len) == 0;
        ok.then_some(Address { storage, len })
    }

    fn as_ptr(&self) -> *const libc::sockaddr {
        (&raw const self.storage).cast()
    }

    fn family(&self) -> i32 {
        i32::from(self.storage.ss_family)
    }

    fn port(&self) -> u16 {
        self.numeric().1.parse().unwrap_or(0)
    }

    /// `getnameinfo`: the host and the port, both as numbers.
    fn numeric(&self) -> (String, String) {
        self.names(libc::NI_NUMERICHOST | libc::NI_NUMERICSERV)
            .unwrap_or_default()
    }

    fn names(&self, flags: i32) -> Option<(String, String)> {
        let mut host = [0 as libc::c_char; 1025];
        let mut port = [0 as libc::c_char; 32];
        // SAFETY: each buffer is passed with its own length, and a successful
        // call leaves a NUL-terminated string in both.
        unsafe {
            let failed = libc::getnameinfo(
                self.as_ptr(),
                self.len,
                host.as_mut_ptr(),
                host.len() as _,
                port.as_mut_ptr(),
                port.len() as _,
                flags,
            );
            (failed == 0).then(|| {
                let text =
                    |p: *const libc::c_char| CStr::from_ptr(p).to_string_lossy().into_owned();
                (text(host.as_ptr()), text(port.as_ptr()))
            })
        }
    }

    /// `TcpHostPortList`: the address, the host's name and the port. A wildcard
    /// address has no name to look up.
    fn describe(&self) -> [String; 3] {
        let (address, port) = self.numeric();
        let name = match address.as_str() {
            "0.0.0.0" | "::" => None,
            _ => self.names(libc::NI_NUMERICSERV).map(|(host, _)| host),
        };
        [address.clone(), name.unwrap_or(address), port]
    }
}

/// `TclCreateSocketAddress`: what `host` and `port` resolve to, IPv4 first for
/// a server on every address.
fn addresses(host: Option<&str>, port: u16, server: bool) -> Result<Vec<Address>, String> {
    let illegal = |_| "couldn't open socket: invalid host name".to_string();
    let host = host.map(CString::new).transpose().map_err(illegal)?;
    let port = CString::new(port.to_string()).expect("digits");
    // SAFETY: `addrinfo` is plain data, for which zeroes mean "no hint".
    let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_socktype = libc::SOCK_STREAM;
    if server {
        hints.ai_flags = libc::AI_PASSIVE;
    }
    let mut found = Vec::new();
    // SAFETY: the strings are NUL-terminated and outlive the call; the list is
    // walked once and freed once; each entry's address is `ai_addrlen` long.
    unsafe {
        let mut list: *mut libc::addrinfo = std::ptr::null_mut();
        let host = host.as_ref().map_or(std::ptr::null(), |h| h.as_ptr());
        let code = libc::getaddrinfo(host, port.as_ptr(), &hints, &mut list);
        if code != 0 {
            let reason = match code {
                libc::EAI_SYSTEM => crate::cmd_file::posix(&std::io::Error::last_os_error()),
                _ => CStr::from_ptr(libc::gai_strerror(code))
                    .to_string_lossy()
                    .into_owned(),
            };
            return Err(format!("couldn't open socket: {reason}"));
        }
        let mut entry = list;
        while let Some(info) = entry.as_ref() {
            found.extend(Address::from_call(|to, len| {
                std::ptr::copy_nonoverlapping(
                    info.ai_addr.cast::<u8>(),
                    to.cast::<u8>(),
                    info.ai_addrlen as usize,
                );
                *len = info.ai_addrlen;
                0
            }));
            entry = info.ai_next;
        }
        libc::freeaddrinfo(list);
    }
    if server {
        found.sort_by_key(|a| a.family() != libc::AF_INET);
    }
    Ok(found)
}

fn last_error() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The answer of a system call that is negative when it fails.
fn checked(result: i32) -> Result<i32, i32> {
    match result < 0 {
        true => Err(last_error()),
        false => Ok(result),
    }
}

/// A new stream socket, closed on `exec`.
fn open_socket(family: i32) -> Result<OwnedFd, i32> {
    // SAFETY: `socket` takes no pointers; the descriptor it answers is owned by
    // nothing else.
    unsafe {
        let fd = checked(libc::socket(family, libc::SOCK_STREAM, 0))?;
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn set_flag(fd: i32, level: i32, option: i32, on: bool) -> Result<(), i32> {
    let value = i32::from(on);
    // SAFETY: the option's value is an `int`, and its size is passed.
    checked(unsafe {
        libc::setsockopt(
            fd,
            level,
            option,
            (&raw const value).cast(),
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    })
    .map(drop)
}

fn int_option(fd: i32, level: i32, option: i32) -> i32 {
    let mut value = 0i32;
    let mut len = std::mem::size_of::<i32>() as libc::socklen_t;
    // SAFETY: the buffer is an `int` and `len` is its size.
    unsafe { libc::getsockopt(fd, level, option, (&raw mut value).cast(), &mut len) };
    value
}

/// `TCP_NODELAY` and `SO_KEEPALIVE`, the two options a script may set.
fn flag_named(name: &str) -> Option<(i32, i32)> {
    match name {
        "-keepalive" => Some((libc::SOL_SOCKET, libc::SO_KEEPALIVE)),
        "-nodelay" => Some((libc::IPPROTO_TCP, libc::TCP_NODELAY)),
        _ => None,
    }
}

fn get_flag(fd: i32, name: &str) -> Option<Result<String, String>> {
    let (level, option) = flag_named(name)?;
    let on = int_option(fd, level, option) != 0;
    Some(Ok(u8::from(on).to_string()))
}

fn set_flag_named(fd: i32, name: &str, value: &str) -> Option<Result<(), String>> {
    let (level, option) = flag_named(name)?;
    Some(channel::boolean(value).and_then(|on| {
        set_flag(fd, level, option, on)
            .map_err(|e| format!("couldn't set socket option: {}", errno_text(e)))
    }))
}

// ── the client ───────────────────────────────────────────────────────────

/// A connection (`TcpState`).
struct Stream {
    stream: TcpStream,
    blocking: bool,
    /// `socket -async`, and the connection is not made yet.
    connecting: bool,
    /// Why it was not made, until `-error` reports it.
    failed: Option<i32>,
    /// It was not made, and nothing can be read or written.
    dead: bool,
}

impl Stream {
    fn fd(&self) -> i32 {
        self.stream.as_raw_fd()
    }

    /// Find out how an asynchronous connection went, waiting for it on a channel
    /// that blocks. Answers whether it is still being made.
    fn is_connecting(&mut self) -> bool {
        if self.connecting {
            let mut one = libc::pollfd {
                fd: self.fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            let wait = if self.blocking { -1 } else { 0 };
            // SAFETY: one initialised `pollfd`, and the count says so.
            if unsafe { libc::poll(&mut one, 1, wait) } == 0 {
                return true;
            }
            self.connecting = false;
            let _ = self.stream.set_nonblocking(!self.blocking);
            self.failed = Some(int_option(self.fd(), libc::SOL_SOCKET, libc::SO_ERROR))
                .filter(|code| *code != 0);
            self.dead = self.failed.is_some();
        }
        false
    }

    /// `WaitForConnect`, for an operation that needs the connection.
    fn settle(&mut self) -> Result<(), String> {
        if self.is_connecting() {
            return Err(errno_text(libc::EAGAIN));
        }
        match self.dead {
            true => Err(errno_text(libc::ENOTCONN)),
            false => Ok(()),
        }
    }

    fn name(&self, peer: bool) -> Option<Address> {
        let fd = self.fd();
        // SAFETY: `from_call` passes a buffer and its length.
        Address::from_call(|to, len| unsafe {
            match peer {
                true => libc::getpeername(fd, to, len),
                false => libc::getsockname(fd, to, len),
            }
        })
    }
}

impl Device for Stream {
    fn type_name(&self) -> &str {
        "tcp"
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.settle()?;
        self.stream
            .read(buf)
            .map_err(|e| crate::cmd_file::posix(&e))
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, String> {
        self.settle()?;
        self.stream
            .write(buf)
            .map_err(|e| crate::cmd_file::posix(&e))
    }

    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn close_side(&mut self, direction: i32) -> Result<(), String> {
        let how = match direction {
            TCL_READABLE => std::net::Shutdown::Read,
            _ => std::net::Shutdown::Write,
        };
        let done = self.stream.shutdown(how);
        done.map_err(|e| crate::cmd_file::posix(&e))
    }

    fn handle(&self, _direction: i32) -> Option<isize> {
        Some(self.fd() as isize)
    }

    fn set_blocking(&mut self, on: bool) -> Result<(), String> {
        self.blocking = on;
        if self.connecting {
            return Ok(());
        }
        let set = self.stream.set_nonblocking(!on);
        set.map_err(|e| crate::cmd_file::posix(&e))
    }

    fn options(&self) -> DeviceOptions {
        DeviceOptions {
            listed: match self.connecting || self.name(true).is_none() {
                true => &["-sockname", "-keepalive", "-nodelay"],
                false => &["-peername", "-sockname", "-keepalive", "-nodelay"],
            },
            readable: &[
                "-connecting",
                "-keepalive",
                "-nodelay",
                "-peername",
                "-sockname",
            ],
            writable: &["-keepalive", "-nodelay"],
        }
    }

    fn get_option(&mut self, name: &str) -> Option<Result<String, String>> {
        let named = |address: Option<Address>, what: &str| match address {
            Some(address) => Ok(crate::list::join(&address.describe())),
            None => Err(format!("can't get {what}: {}", errno_text(last_error()))),
        };
        Some(match name {
            "-error" => {
                self.is_connecting();
                Ok(self.failed.take().map(errno_text).unwrap_or_default())
            }
            "-connecting" => Ok(u8::from(self.is_connecting()).to_string()),
            "-peername" => named(self.name(true), "peername"),
            "-sockname" => named(self.name(false), "sockname"),
            _ => return get_flag(self.fd(), name),
        })
    }

    fn set_option(&mut self, name: &str, value: &str) -> Option<Result<(), String>> {
        set_flag_named(self.fd(), name, value)
    }
}

/// Make a channel of a connection, translating line ends to `\r\n` on the way
/// out as `Tcl_OpenTcpClient` does.
fn stream_channel(fd: OwnedFd, connecting: bool) -> (usize, String) {
    let name = format!("sock{}", fd.as_raw_fd());
    let device = Stream {
        stream: TcpStream::from(fd),
        blocking: true,
        connecting,
        failed: None,
        dead: false,
    };
    let id = channel::create(&name, Box::new(device), TCL_READABLE | TCL_WRITABLE);
    channel::open_as(id);
    let _ = channel::set_option(id, "-translation", "auto crlf");
    (id, channel::name_of(id).unwrap_or(name))
}

/// `Tcl_OpenTcpClient`: the first address that answers.
fn connect(
    host: &str,
    port: u16,
    my_addr: Option<&str>,
    my_port: u16,
    is_async: bool,
) -> Result<String, String> {
    let mine = match my_addr.is_some() || my_port != 0 {
        true => Some(addresses(my_addr, my_port, true)?),
        false => None,
    };
    let mut error = libc::EHOSTUNREACH;
    for to in addresses(Some(host), port, false)? {
        let from = mine
            .as_ref()
            .map(|all| all.iter().find(|a| a.family() == to.family()));
        let attempt = || -> Result<(OwnedFd, bool), i32> {
            let fd = open_socket(to.family())?;
            let raw = fd.as_raw_fd();
            match from {
                Some(Some(from)) => {
                    let _ = set_flag(raw, libc::SOL_SOCKET, libc::SO_REUSEADDR, true);
                    // SAFETY: the address and its length belong together.
                    checked(unsafe { libc::bind(raw, from.as_ptr(), from.len) })?;
                }
                Some(None) => return Err(libc::EADDRNOTAVAIL),
                None => {}
            }
            if is_async {
                channel::set_descriptor_blocking(raw, false).map_err(|_| last_error())?;
            }
            // SAFETY: as above.
            match checked(unsafe { libc::connect(raw, to.as_ptr(), to.len) }) {
                Ok(_) => Ok((fd, is_async)),
                Err(libc::EINPROGRESS) if is_async => Ok((fd, true)),
                Err(e) => Err(e),
            }
        };
        match attempt() {
            Ok((fd, connecting)) => return Ok(stream_channel(fd, connecting).1),
            Err(e) => error = e,
        }
    }
    Err(format!("couldn't open socket: {}", errno_text(error)))
}

// ── the server ───────────────────────────────────────────────────────────

/// The listening descriptors of one `socket -server`, one per address.
struct Listener {
    fds: Vec<OwnedFd>,
    script: String,
}

impl Listener {
    fn names(&self) -> Vec<Address> {
        let name = |fd: &OwnedFd| {
            let fd = fd.as_raw_fd();
            // SAFETY: `from_call` passes a buffer and its length.
            Address::from_call(|to, len| unsafe { libc::getsockname(fd, to, len) })
        };
        self.fds.iter().filter_map(name).collect()
    }
}

impl Device for Listener {
    fn type_name(&self) -> &str {
        "tcp"
    }

    fn read(&mut self, _buf: &mut [u8]) -> Result<usize, String> {
        Err(errno_text(libc::ENOTCONN))
    }

    fn write(&mut self, _buf: &[u8]) -> Result<usize, String> {
        Err(errno_text(libc::ENOTCONN))
    }

    fn close(&mut self) -> Result<(), String> {
        Ok(())
    }

    fn handle(&self, _direction: i32) -> Option<isize> {
        self.fds.first().map(|fd| fd.as_raw_fd() as isize)
    }

    fn handles(&self, _direction: i32) -> Vec<i32> {
        self.fds.iter().map(AsRawFd::as_raw_fd).collect()
    }

    fn accept(&mut self) -> Option<(OwnedFd, String)> {
        self.fds.iter().find_map(|fd| {
            // SAFETY: the address is not asked for, and the descriptor answered
            // is owned by nothing else.
            unsafe {
                let made = libc::accept(fd.as_raw_fd(), std::ptr::null_mut(), std::ptr::null_mut());
                (made >= 0).then(|| {
                    libc::fcntl(made, libc::F_SETFD, libc::FD_CLOEXEC);
                    (OwnedFd::from_raw_fd(made), self.script.clone())
                })
            }
        })
    }

    fn options(&self) -> DeviceOptions {
        DeviceOptions {
            listed: &["-sockname", "-keepalive", "-nodelay"],
            readable: &[
                "-connecting",
                "-keepalive",
                "-nodelay",
                "-peername",
                "-sockname",
            ],
            writable: &["-keepalive", "-nodelay"],
        }
    }

    fn get_option(&mut self, name: &str) -> Option<Result<String, String>> {
        let fd = self.fds.first()?.as_raw_fd();
        Some(match name {
            "-error" => Ok(String::new()),
            "-connecting" => Ok("0".to_string()),
            "-peername" => Err(format!(
                "can't get peername: {}",
                errno_text(libc::ENOTCONN)
            )),
            "-sockname" => {
                let all: Vec<String> = self.names().iter().flat_map(Address::describe).collect();
                Ok(crate::list::join(&all))
            }
            _ => return get_flag(fd, name),
        })
    }

    fn set_option(&mut self, name: &str, value: &str) -> Option<Result<(), String>> {
        set_flag_named(self.fds.first()?.as_raw_fd(), name, value)
    }
}

/// `Tcl_OpenTcpServerEx`: listen on every address `my_addr` names, or on every
/// one the machine has. A port the system chose for the first is asked for on
/// the rest.
fn listen(
    script: &str,
    my_addr: Option<&str>,
    port: u16,
    backlog: i32,
    reuse_addr: bool,
    reuse_port: bool,
) -> Result<String, String> {
    let mut server = Listener {
        fds: Vec::new(),
        script: script.to_string(),
    };
    let mut error = libc::EADDRNOTAVAIL;
    let mut chosen = port;
    for wanted in addresses(my_addr, port, true)? {
        let address = match chosen == port {
            true => wanted,
            false => addresses(my_addr, chosen, true)?
                .into_iter()
                .find(|a| a.family() == wanted.family())
                .unwrap_or(wanted),
        };
        let attempt = || -> Result<OwnedFd, i32> {
            let fd = open_socket(address.family())?;
            let raw = fd.as_raw_fd();
            set_flag(raw, libc::SOL_SOCKET, libc::SO_REUSEADDR, reuse_addr)?;
            if reuse_port {
                set_flag(raw, libc::SOL_SOCKET, libc::SO_REUSEPORT, true)?;
            }
            if address.family() == libc::AF_INET6 {
                set_flag(raw, libc::IPPROTO_IPV6, libc::IPV6_V6ONLY, true)?;
            }
            // SAFETY: the address and its length belong together.
            unsafe {
                checked(libc::bind(raw, address.as_ptr(), address.len))?;
                checked(libc::listen(raw, backlog))?;
            }
            channel::set_descriptor_blocking(raw, false).map_err(|_| last_error())?;
            Ok(fd)
        };
        match attempt() {
            Ok(fd) => {
                server.fds.push(fd);
                if let (0, Some(name)) = (chosen, server.names().last()) {
                    chosen = name.port();
                }
            }
            Err(e) => error = e,
        }
    }
    let Some(first) = server.fds.first() else {
        return Err(format!("couldn't open socket: {}", errno_text(error)));
    };
    let name = format!("sock{}", first.as_raw_fd());
    let id = channel::create(&name, Box::new(server), 0);
    channel::open_as(id);
    Ok(channel::name_of(id).unwrap_or(name))
}

/// Take a connection waiting on the server channel `id`: the script that is to
/// hear of it, and the channel made of it (`TcpAccept`, `AcceptCallbackProc`).
pub(crate) fn accept(id: usize) -> Option<(String, usize)> {
    let (fd, script) = channel::accept_on(id)?;
    let _ = channel::set_descriptor_blocking(fd.as_raw_fd(), true);
    let raw = fd.as_raw_fd();
    // SAFETY: `from_call` passes a buffer and its length.
    let peer = Address::from_call(|to, len| unsafe { libc::getpeername(raw, to, len) });
    let (host, port) = peer.map(|p| p.numeric()).unwrap_or_default();
    let (made, name) = stream_channel(fd, false);
    let call = format!("{script} {}", crate::list::join(&[name, host, port]));
    Some((call, made))
}
