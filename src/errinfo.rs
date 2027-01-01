//! The record of what was executing when an error was raised: the data behind
//! `-errorinfo`, `-errorstack`, `-errorline`, `$::errorInfo` and
//! `$::errorCode`.
//!
//! tclsh builds `errorInfo` as the error unwinds. Each time the error leaves a
//! command it logs the command's source text, and each time it leaves a
//! container — a procedure body, an `eval`, an `uplevel` script, a `foreach`
//! body — it logs where in the container the command sat:
//!
//! ```text
//! inner
//!     while executing
//! "error inner"
//!     (procedure "p" line 1)
//!     invoked from within
//! "p"
//!     ("uplevel" body line 1)
//!     invoked from within
//! "uplevel #0 $script"
//! ```
//!
//! Everything that needs source text has to be recorded while compiling, because
//! the VM runs ops: [`CmdRec`] is that record, one per command, mapping the op
//! range the command lowered to back to its text, its line and — for a command
//! inside the body of `foreach` and its kin, which tclsh reports as a container
//! of its own — the command that owns the body. The records of a chunk are
//! filed by the chunk's `source` field, which this crate otherwise leaves
//! empty, so the VM running a chunk can find them again.
//!
//! When an error is raised [`chain`] walks the running VM's frames and turns the
//! failing op into the list of [`Entry`]s tclsh would have logged. The list
//! travels with the error ([`ErrInfo`]) across nested evaluations — an `eval`,
//! an `uplevel`, a procedure bodied in another chunk — each machine adding its
//! own frames, until a `catch` region absorbs the error and [`ErrInfo::info`]
//! renders it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use fusevm::{Chunk, VM};

/// What a command's own body is, for the commands tclsh reports as a container
/// between the failing command and the command that owns the body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyKind {
    Foreach,
    Lmap,
    DictFor,
    DictMap,
    DictWith,
    DictUpdate,
    NsEval,
    /// `try`: the command itself has no container body; its handlers and its
    /// `finally` script are, and say which with the three kinds below.
    Try,
    /// The body of a `try` tclsh did not compile — one with handlers outside a
    /// procedure, where `IssueTryClausesInstructions` has no local variable
    /// table for its temporaries — which `TryPostBody` evaluates as a script
    /// of its own and labels (`generic/tclCmdMZ.c:4961-4965`).
    TryBody,
    TryOn,
    TryTrap,
    TryFinally,
    /// An arm of a `switch` tclsh did not compile; the number is its label's in
    /// [`CmdMap::arms`].
    Arm(usize),
    /// A procedure body: a container of its own, whose lines count from it, but
    /// logged through the frame rather than as a body.
    Proc,
}

impl BodyKind {
    /// The kind of body `name` (and, for `dict`, its subcommand) runs.
    pub(crate) fn of(name: &str, sub: Option<&str>) -> Option<BodyKind> {
        match (name, sub) {
            ("foreach", _) => Some(BodyKind::Foreach),
            ("lmap", _) => Some(BodyKind::Lmap),
            ("dict", Some("for")) => Some(BodyKind::DictFor),
            ("dict", Some("map")) => Some(BodyKind::DictMap),
            ("dict", Some("with")) => Some(BodyKind::DictWith),
            ("dict", Some("update")) => Some(BodyKind::DictUpdate),
            ("namespace", Some("eval")) => Some(BodyKind::NsEval),
            ("try", _) => Some(BodyKind::Try),
            ("proc", _) => Some(BodyKind::Proc),
            _ => None,
        }
    }

    /// Whether this is one of the scripts of a `try`, which is not logged: only
    /// what it ran is.
    fn of_try(self) -> bool {
        matches!(
            self,
            BodyKind::TryBody | BodyKind::TryOn | BodyKind::TryTrap | BodyKind::TryFinally
        )
    }

    /// The line `Tcl_AppendObjToErrorInfo` adds when an error leaves the body,
    /// given the line of the failing command within it.
    fn context(self, line: usize, owner: &str) -> String {
        match self {
            BodyKind::Foreach => format!("(\"foreach\" body line {line})"),
            BodyKind::Lmap => format!("(\"lmap\" body line {line})"),
            BodyKind::DictFor => format!("(\"dict for\" body line {line})"),
            BodyKind::DictMap => format!("(\"dict map\" body line {line})"),
            BodyKind::DictWith => "(body of \"dict with\")".to_string(),
            BodyKind::DictUpdate => "(body of \"dict update\")".to_string(),
            BodyKind::NsEval => {
                // `namespace eval NS …`: the namespace is the third word.
                let words = crate::list::split(owner.trim_end()).unwrap_or_default();
                let ns = words.get(2).cloned().unwrap_or_default();
                let ns = if ns.starts_with("::") {
                    ns
                } else {
                    format!("::{ns}")
                };
                format!("(in namespace eval \"{ns}\" script line {line})")
            }
            BodyKind::TryBody => format!("(\"try\" body line {line})"),
            BodyKind::TryOn => format!("(\"try ... on\" handler line {line})"),
            BodyKind::TryTrap => format!("(\"try ... trap\" handler line {line})"),
            BodyKind::TryFinally => format!("(\"try ... finally\" body line {line})"),
            BodyKind::Arm(_) | BodyKind::Try | BodyKind::Proc => String::new(),
        }
    }
}

/// One command of a chunk, as the compiler lowered it.
#[derive(Clone, Debug)]
pub(crate) struct CmdRec {
    /// The ops the command lowered to: `start..end`.
    pub start: usize,
    pub end: usize,
    /// The 1-based line the command began on, within the text it was parsed
    /// from — a procedure's body counts from its own first line.
    pub line: usize,
    /// The same line counted from the outermost script it was written in: the
    /// number `info frame` reports.
    pub abs_line: usize,
    /// Index of the text in [`CmdMap::sources`] and the command's byte range
    /// in it.
    pub src: usize,
    pub span: (usize, usize),
    /// The kind of body this command's own bodies are.
    pub kind: Option<BodyKind>,
    /// The command whose body this one is directly inside, when that command is
    /// a container of its own ([`BodyKind`]).
    pub outer: Option<(usize, BodyKind)>,
    /// The command this one is written in, and where in it.
    pub parent: Option<(usize, Link)>,
    /// The line within the text the command was parsed from, whatever container
    /// that text is in.
    pub local: usize,
}

/// Where in the command it is written in a command sits.
///
/// tclsh evaluates the commands of a script file without compiling them
/// (`TclEvalEx`), and a command substitution in one of their words the same way:
/// each of them is logged. What such a command evaluates — a loop's body, an
/// expression — is compiled, and there only the innermost command is.
#[derive(Clone, Debug)]
pub(crate) enum Link {
    /// A command substitution in one of its words.
    Word,
    /// A command substitution in an expression it evaluates.
    Expression,
    /// A script it runs, with what it calls the script when it logs an error
    /// out of it ([`Builder::label`]).
    Body(Option<String>),
}

/// Every command of one chunk.
#[derive(Debug, Default)]
pub(crate) struct CmdMap {
    pub recs: Vec<CmdRec>,
    pub sources: Vec<Arc<String>>,
    /// What the arms of the `switch` commands tclsh does not compile are called.
    pub arms: Vec<String>,
    /// The op ranges of the operator subexpressions tclsh folds while it
    /// compiles; see [`Builder::folded`].
    pub folded: Vec<(usize, usize)>,
}

impl CmdMap {
    fn text(&self, rec: &CmdRec) -> &str {
        self.sources[rec.src]
            .get(rec.span.0..rec.span.1)
            .unwrap_or("")
    }

    fn entry(&self, rec: &CmdRec, depth: usize, hidden: bool) -> Entry {
        Entry {
            text: self.text(rec).to_string(),
            line: rec.line,
            ctx: Ctx::None,
            depth,
            range: (rec.start, rec.end),
            kind: rec.kind,
            hidden,
            call: None,
        }
    }

    /// What contains a command on `line` of a body of this kind.
    fn body(&self, kind: BodyKind, line: usize) -> Ctx {
        match kind {
            BodyKind::Arm(at) => Ctx::Done {
                line: Some(format!("({} {line})", self.arms[at])),
                stack: "EVAL".to_string(),
            },
            _ => Ctx::Body(kind),
        }
    }

    /// The commands from the one containing `ip` out to the script's own, and
    /// how many of them are inside what a command of a script file compiled: see
    /// [`Link`].
    fn nesting(&self, ip: usize) -> (Vec<usize>, usize) {
        let mut path: Vec<usize> = self.innermost(ip).into_iter().collect();
        while let Some((parent, _)) = path.last().and_then(|&at| self.recs[at].parent.as_ref()) {
            path.push(*parent);
        }
        let compiled = path
            .iter()
            .rposition(|&at| {
                matches!(
                    self.recs[at].parent,
                    Some((_, Link::Expression | Link::Body(_)))
                )
            })
            .map_or(0, |at| at + 1);
        (path, compiled)
    }

    /// The entries of a script file's commands for an error raised at `ip`.
    fn direct(&self, ip: usize, depth: usize, out: &mut Vec<Entry>) {
        let (path, compiled) = self.nesting(ip);
        if compiled > 0 {
            let hung = &self.recs[path[compiled - 1]];
            let owner = &self.recs[path[compiled]];
            // Lines count from the script the owner ran.
            let start = hung.abs_line - hung.local;
            let mut at = path[0];
            let mut hidden = false;
            loop {
                let rec = &self.recs[at];
                let mut entry = self.entry(rec, depth, hidden);
                let inside = rec
                    .outer
                    .filter(|(parent, _)| path[..compiled].contains(parent));
                if let Some((parent, kind)) = inside {
                    entry.ctx = self.body(kind, entry.line);
                    out.push(entry);
                    at = parent;
                    hidden = kind.of_try();
                    continue;
                }
                entry.line = rec.abs_line - start;
                entry.ctx = match (&hung.parent, rec.outer) {
                    (_, Some((_, kind))) if kind != BodyKind::Proc => self.body(kind, entry.line),
                    (Some((_, Link::Body(Some(label)))), _) => Ctx::Done {
                        line: Some(match label.ends_with(" line") {
                            true => format!("({label} {})", entry.line),
                            false => format!("({label})"),
                        }),
                        stack: String::new(),
                    },
                    _ => Ctx::None,
                };
                out.push(entry);
                break;
            }
            let mut entry = self.entry(owner, depth, owner.kind == Some(BodyKind::Try));
            entry.line = owner.abs_line;
            out.push(entry);
        }
        for &at in path.iter().skip(compiled + usize::from(compiled > 0)) {
            let mut entry = self.entry(&self.recs[at], depth, false);
            entry.line = self.recs[at].abs_line;
            out.push(entry);
        }
    }

    /// The innermost command whose ops include `ip`.
    fn innermost(&self, ip: usize) -> Option<usize> {
        self.recs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.start <= ip && ip < r.end)
            .min_by_key(|(_, r)| r.end - r.start)
            .map(|(i, _)| i)
    }
}

/// How many chunks' maps are kept before the table starts over. A script that
/// generates fresh text every pass would otherwise grow it without bound; a map
/// that has gone only costs the trace of an error raised by a chunk compiled
/// that long ago.
const CAPACITY: usize = 4096;

thread_local! {
    /// The lambda terms of the `apply` calls running, innermost last: what
    /// `(lambda term "…")` names. A lambda is run as a procedure of a script this
    /// crate writes, so the term the script wrote is not in it.
    static LAMBDAS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Note that a lambda written `term` is about to run.
pub(crate) fn enter_lambda(term: &str) {
    LAMBDAS.with(|l| l.borrow_mut().push(term.to_string()));
}

/// The lambda that was noted last has ended.
pub(crate) fn leave_lambda() {
    LAMBDAS.with(|l| {
        l.borrow_mut().pop();
    });
}

/// Exchange the lambdas running with `parked`, as the running native stack changes
/// ([`crate::coro`]).
pub(crate) fn exchange_lambdas(parked: &mut Vec<String>) {
    LAMBDAS.with(|l| std::mem::swap(&mut *l.borrow_mut(), parked));
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static MAPS: Mutex<Option<HashMap<String, Arc<CmdMap>>>> = Mutex::new(None);

/// File `map` under a fresh key and stamp the key on the chunk.
pub(crate) fn note(chunk: &mut Chunk, map: CmdMap) {
    if map.recs.is_empty() {
        return;
    }
    let key = format!("tclrs:{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
    let mut guard = MAPS.lock().expect("command map lock");
    let table = guard.get_or_insert_with(HashMap::new);
    if table.len() >= CAPACITY {
        table.clear();
    }
    table.insert(key.clone(), Arc::new(map));
    chunk.source = key;
}

fn lookup(chunk: &Chunk) -> Option<Arc<CmdMap>> {
    let guard = MAPS.lock().expect("command map lock");
    guard.as_ref()?.get(&chunk.source).cloned()
}

// ── what an error carries ────────────────────────────────────────────────

/// What a logged command was a part of, which is the line tclsh adds after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ctx {
    /// Nothing: the command is the outermost one of a chain that stopped
    /// at a `catch`, or whose container was not recorded.
    None,
    /// The body of a `foreach` and its kin; the entry after this one is the
    /// command that owns the body.
    Body(BodyKind),
    /// A procedure body. `name` is what `(procedure "…")` names.
    Proc(String),
    /// A lambda's body, named by the lambda's text.
    Lambda(String),
    /// A TclOO method body, named by its context: `class "::C" method "m"`.
    Method(String),
    /// The outermost command of a script a command ran as a nested evaluation;
    /// which line says so depends on that command, and is filled in by the
    /// machine that runs it ([`ErrInfo::resolve`]).
    Pending,
    /// The same, once resolved: the line to print and the `-errorstack` element
    /// it stands for.
    Done { line: Option<String>, stack: String },
}

/// One command an error left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub text: String,
    pub line: usize,
    pub ctx: Ctx,
    /// How many procedure activations were on the frame stack when the command
    /// ran, and the ops it lowered to: what tells a command inside a `catch`
    /// region from one outside it.
    pub depth: usize,
    pub range: (usize, usize),
    /// What the command's own bodies are, if it has one that is a container.
    pub kind: Option<BodyKind>,
    /// The command is not logged — tclsh does not log `try` — and only what
    /// contained it is.
    pub hidden: bool,
    /// For the outermost command of a procedure body, the words of the call
    /// that ran the procedure, as `info level 0` has them: what `CALL` names
    /// in `-errorstack` (`TclErrorStackResetIf` appends the frame's `objv`).
    pub call: Option<String>,
}

/// The trace an error carries: the commands it left, innermost first, and how it
/// began.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub(crate) struct ErrInfo {
    pub entries: Vec<Entry>,
    /// `error msg info`: the error's `errorInfo` already says something, so the
    /// command that raised it is not logged and what follows is "invoked from
    /// within".
    pub preset: Option<String>,
    /// The `INNER` element of `-errorstack`.
    pub inner: String,
    /// The first entry is the command that stated `preset`, which is not logged
    /// again; only what contained it is.
    pub suppress_first: bool,
    /// The `-errorline` and `-errorstack` of the record this one continues, when
    /// it was rebuilt from an options dictionary (`return -options`, a `finally`
    /// re-raising what its region took).
    pub line_hint: usize,
    pub stack_prefix: String,
    /// Whether the first entry is introduced as "invoked from within" rather
    /// than "while executing": errors raised by an expression's arithmetic are,
    /// because their record was begun by the expression.
    pub invoked: bool,
}

/// The word `text` begins with, for the commands whose behavior is decided by
/// the name.
pub(crate) fn first_word(text: &str) -> &str {
    text.split(|c: char| c.is_whitespace() || c == ';')
        .next()
        .unwrap_or("")
}

/// The single line `Tcl_LogCommandInfo` allows a command's text: the first
/// 150 bytes, then an ellipsis.
fn clipped(text: &str) -> String {
    const LIMIT: usize = 150;
    if text.len() <= LIMIT {
        return text.to_string();
    }
    format!("{}...", &text[..text.floor_char_boundary(LIMIT)])
}

impl ErrInfo {
    /// The frames this error crossed, for the machine that raised it, appended
    /// to what the machines below it already logged.
    ///
    /// `failing` is the op that raised. The chain is every container on the VM's
    /// frame stack from there down, innermost first.
    pub(crate) fn extend(
        &mut self,
        vm: &VM,
        chunk: &Chunk,
        failing: usize,
        started_inside: bool,
        direct: bool,
    ) {
        use crate::compiler::ext;
        let raised_by = |op: u16| matches!(chunk.ops.get(failing), Some(fusevm::Op::Extended(id, _)) if *id == op);
        let reraise = raised_by(ext::RERAISE);
        let before = self.entries.len();
        let mut tail = chain(vm, chunk, failing, started_inside, direct);
        let inline = raised_by(ext::SUBST) && !(direct && logged_by_itself(vm, chunk, failing));
        // A `finally` region took the error and is handing it on: what it took is
        // the preset, and the command that owns the region is the first entry.
        // `subst` is compiled in tclsh, so a command substitution failing inside
        // it is the innermost command and `subst` itself is not logged.
        if inline && before > 0 && !tail.is_empty() {
            let dropped = tail.remove(0);
            let last = &mut self.entries[before - 1];
            last.ctx = dropped.ctx;
            last.line = dropped.line;
            last.depth = dropped.depth;
            last.range = dropped.range;
        }
        if reraise {
            if let (Some(owner), Some(preset)) = (tail.first(), self.preset.as_mut()) {
                match owner.kind {
                    Some(kind)
                        if !matches!(kind, BodyKind::Proc | BodyKind::Try) && owner.depth == 0 =>
                    {
                        preset.push_str(&format!(
                            "\n    {}",
                            kind.context(self.line_hint, &owner.text)
                        ));
                    }
                    // `try`, or a body tclsh compiled in a procedure: the command is
                    // not logged, only what held it.
                    _ => self.suppress_first = true,
                }
            }
        }
        // A record handed on is at the line it says, not at the command that
        // hands it on.
        if before == 0 && self.suppress_first && self.line_hint > 0 {
            if let Some(owner) = tail.first_mut().filter(|e| matches!(e.ctx, Ctx::Proc(_))) {
                owner.line = self.line_hint;
            }
        }
        if tail.is_empty() {
            return;
        }
        // Everything already logged ran *inside* the frame this machine is in, so
        // it is deeper than every container this chain adds.
        let shift = tail[0].depth + 1;
        for e in &mut self.entries[..before] {
            e.depth += shift;
        }
        // The nested script the previous machine ran ended in an entry that does
        // not know what contained it. It is the command this chain opens with.
        if let Some(last) = self.entries[..before].last_mut() {
            if last.ctx == Ctx::Pending {
                last.ctx = unit_context(&tail[0].text, last.line);
            }
        }
        self.entries.extend(tail);
    }

    /// Say what the command that ran the script the error came out of adds: the
    /// whole line, without its indent.
    pub(crate) fn label(&mut self, line: String) {
        if let Some(last) = self
            .entries
            .last_mut()
            .filter(|e| e.ctx == Ctx::Pending || e.ctx == Ctx::None)
        {
            last.ctx = Ctx::Done {
                line: Some(line),
                stack: String::new(),
            };
        }
    }

    /// Settle every entry still waiting for the command that ran its script,
    /// when nothing further out will — the error is being reported.
    pub(crate) fn settle(&mut self) {
        for e in &mut self.entries {
            if e.ctx == Ctx::Pending {
                e.ctx = Ctx::None;
            }
        }
    }

    /// How many entries a `catch` region entered at activation depth `depth`,
    /// whose command lowered to the ops `region`, contains: the leading entries
    /// — innermost first — that ran inside it.
    pub(crate) fn within(&self, depth: usize, region: (usize, usize)) -> usize {
        self.entries
            .iter()
            .take_while(|e| {
                e.depth > depth
                    || (e.depth == depth
                        && e.range.0 >= region.0
                        && e.range.1 <= region.1
                        && e.range != region)
            })
            .count()
    }

    /// `errorInfo` for an error whose message is `msg`, from the first `upto`
    /// entries. The last one's container was not left — a `catch` took the error
    /// inside it — so what contained it is not logged.
    pub(crate) fn info(&self, msg: &str, upto: usize) -> String {
        let upto = upto.min(self.entries.len());
        let mut out = match &self.preset {
            Some(info) => info.clone(),
            None => msg.to_string(),
        };
        let mut first = true;
        for (i, e) in self.entries[..upto].iter().enumerate() {
            if !(i == 0 && self.suppress_first) && !e.hidden {
                let header = if first && !self.invoked && self.preset.is_none() {
                    "while executing"
                } else {
                    "invoked from within"
                };
                first = false;
                out.push_str(&format!("\n    {header}\n\"{}\"", clipped(&e.text)));
            }
            // The last entry's container was not left, unless what it was in is
            // a `try` clause: `try` is not logged, so its clause is the one thing
            // a region cutting here still reports.
            let clause = match &e.ctx {
                Ctx::Body(kind) => kind.of_try(),
                Ctx::Done { line, .. } => line
                    .as_ref()
                    .is_some_and(|line| line.starts_with("(\"try\"")),
                _ => false,
            };
            if i + 1 == upto && !clause {
                break;
            }
            let context = match &e.ctx {
                Ctx::Body(kind) => {
                    let owner = self.entries.get(i + 1).map_or("", |n| n.text.as_str());
                    Some(kind.context(e.line, owner))
                }
                Ctx::Proc(name) => Some(format!("(procedure \"{name}\" line {})", e.line)),
                Ctx::Lambda(text) => Some(format!("(lambda term \"{text}\" line {})", e.line)),
                Ctx::Method(text) => Some(format!("({text} line {})", e.line)),
                Ctx::Done { line, .. } => line.clone(),
                Ctx::None | Ctx::Pending => None,
            };
            if let Some(context) = context {
                out.push_str(&format!("\n    {context}"));
            }
        }
        out
    }

    /// `-errorstack`: the failing site, then one element per time the error
    /// was logged on its way out.
    ///
    /// tclsh logs an error once per script it leaves that was evaluated
    /// rather than compiled inline — the body of a procedure, of an `eval`, of
    /// a `foreach` it did not compile — and every one of those appends what
    /// `TclErrorStackResetIf` (`generic/tclNamesp.c:5139-5160`) appends for
    /// the frame the logging ran in: `UP n` under an `uplevel` that moved the
    /// variable frame `n` levels off the call frame, `CALL` and the call's
    /// words in a procedure (or a `namespace eval`), nothing at the top level.
    pub(crate) fn stack(&self, upto: usize) -> String {
        let mut items: Vec<String> = crate::list::split(&self.stack_prefix).unwrap_or_default();
        if items.is_empty() && !self.inner.is_empty() {
            items.push("INNER".to_string());
            items.push(self.inner.clone());
        }
        let upto = upto.min(self.entries.len());
        for (i, e) in self.entries[..upto].iter().enumerate() {
            let logged = match &e.ctx {
                Ctx::Body(_) | Ctx::Proc(_) | Ctx::Lambda(_) | Ctx::Method(_) => true,
                // A label a caller wrote out whole.
                Ctx::Done { stack, .. } if stack == "UP 1" => {
                    items.extend(["UP".to_string(), "1".to_string()]);
                    false
                }
                Ctx::Done { stack, .. } => matches!(stack.as_str(), "EVAL" | "UPLEVEL" | "CALL"),
                Ctx::None | Ctx::Pending => false,
            };
            // A command that re-raised a record it was handed (`ERR_ALREADY_LOGGED`)
            // is not logged, so its frame adds nothing.
            if !logged || (i == 0 && self.suppress_first) {
                continue;
            }
            let frame = self.frame_of(i);
            if frame.level != frame.var_level {
                items.extend([
                    "UP".to_string(),
                    (frame.level - frame.var_level).to_string(),
                ]);
            } else if let Some(call) = frame.call {
                items.extend(["CALL".to_string(), call]);
            }
        }
        crate::list::join(&items)
    }

    /// The frame the command `entries[i]` ran in: the nearest frame-pushing
    /// container out from it — a procedure, a `namespace eval` — or the
    /// `uplevel` that moved its variable frame.
    ///
    /// A frame's level is its caller's *variable* frame level plus one, as
    /// `TclPushStackFrame` numbers it, and an `uplevel` keeps the call frame
    /// while moving the variable frame to the level its first word names.
    fn frame_of(&self, i: usize) -> Frame {
        for j in i..self.entries.len() {
            let pushes = match &self.entries[j].ctx {
                Ctx::Proc(_) | Ctx::Lambda(_) | Ctx::Method(_) | Ctx::Body(BodyKind::NsEval) => {
                    true
                }
                Ctx::Done { stack, .. } => match stack.as_str() {
                    "CALL" => true,
                    "UPLEVEL" => {
                        let outer = self.frame_of(j + 1);
                        let target = self
                            .entries
                            .get(j + 1)
                            .and_then(|owner| uplevel_target(&owner.text, outer.var_level))
                            .unwrap_or(outer.var_level.saturating_sub(1));
                        return Frame {
                            var_level: target.min(outer.level),
                            ..outer
                        };
                    }
                    _ => false,
                },
                _ => false,
            };
            if pushes {
                let caller = self.frame_of(j + 1);
                let level = caller.var_level + 1;
                let call = self.entries[j]
                    .call
                    .clone()
                    .or_else(|| self.entries.get(j + 1).map(|n| n.text.clone()));
                return Frame {
                    level,
                    var_level: level,
                    call,
                };
            }
        }
        Frame::default()
    }
}

/// A Tcl call frame as the error stack sees it: its level, the level of the
/// variable frame in effect, and the call that pushed it.
#[derive(Default)]
struct Frame {
    level: usize,
    var_level: usize,
    call: Option<String>,
}

/// The absolute level an `uplevel` command written as `text` runs its script
/// at, from variable-frame level `current`: `#n` is level `n`, a bare number
/// counts back from `current`, and anything else is the script with the
/// default of one level up (`TclGetFrame`).
fn uplevel_target(text: &str, current: usize) -> Option<usize> {
    let words = crate::list::split(text.trim_end()).ok()?;
    let level = words.get(1)?;
    if words.len() < 3 {
        return Some(current.saturating_sub(1));
    }
    if let Some(abs) = level.strip_prefix('#') {
        return abs.parse().ok();
    }
    match level.parse::<usize>() {
        Ok(up) => Some(current.saturating_sub(up)),
        Err(_) => Some(current.saturating_sub(1)),
    }
}

/// The record of an error raised by nothing that ran: the command `text`, which
/// begins on `line`, would not parse.
pub(crate) fn unparsed(text: &str, line: usize) -> ErrInfo {
    ErrInfo {
        entries: vec![Entry {
            text: text.to_string(),
            line,
            ctx: Ctx::Pending,
            depth: 0,
            range: (0, 0),
            kind: None,
            hidden: false,
            call: None,
        }],
        ..ErrInfo::default()
    }
}

/// The record of an error raised because of another, whose `errorInfo` goes on
/// from `info` and whose `-errorstack` goes on from `cause`'s.
pub(crate) fn preset(info: String, cause: Option<&ErrInfo>) -> ErrInfo {
    ErrInfo {
        preset: Some(info),
        stack_prefix: cause.map_or(String::new(), |c| c.stack(c.entries.len())),
        ..ErrInfo::default()
    }
}

/// The record of an exception that left a script file's command at `ip` of
/// `chunk` without being an error.
pub(crate) fn outermost(chunk: &Chunk, ip: usize) -> Option<ErrInfo> {
    let mut entries = Vec::new();
    lookup(chunk)?.direct(ip, 0, &mut entries);
    Some(ErrInfo {
        entries: vec![entries.pop()?],
        ..ErrInfo::default()
    })
}

/// Whether the command at `failing` is one of a script file's own, in the base
/// frame of `vm`, rather than one tclsh compiled.
fn logged_by_itself(vm: &VM, chunk: &Chunk, failing: usize) -> bool {
    vm.frames.iter().all(|f| f.entry_ip.is_none())
        && lookup(chunk).is_some_and(|map| map.nesting(failing).1 == 0)
}

/// Whether the command `vm` is running is written as one of the
/// script's own: in no substitution and in no other command's body.
pub(crate) fn is_script_command(vm: &VM) -> bool {
    vm.frames.iter().all(|f| f.entry_ip.is_none())
        && lookup(&vm.chunk).is_some_and(|map| map.nesting(vm.ip.saturating_sub(1)).0.len() == 1)
}

/// What a nested evaluation's outermost command was contained by, from the
/// command that ran it: the line tclsh adds and the `-errorstack` element.
fn unit_context(command: &str, line: usize) -> Ctx {
    let word = first_word(command);
    let (text, stack) = match word {
        "eval" => (Some(format!("(\"eval\" body line {line})")), "EVAL"),
        "uplevel" => (Some(format!("(\"uplevel\" body line {line})")), "UPLEVEL"),
        "namespace" => {
            // `namespace eval NS script`: the namespace is the third word.
            let words = crate::list::split(command.trim_end()).unwrap_or_default();
            match (words.get(1).map(String::as_str), words.get(2)) {
                (Some("eval"), Some(ns)) => {
                    let ns = if ns.starts_with("::") {
                        ns.clone()
                    } else {
                        format!("::{ns}")
                    };
                    (
                        Some(format!("(in namespace eval \"{ns}\" script line {line})")),
                        "CALL",
                    )
                }
                _ => (None, ""),
            }
        }
        "source" => (None, ""),
        "subst" | "time" => (None, ""),
        _ => (None, ""),
    };
    match text {
        Some(line) => Ctx::Done {
            line: Some(line),
            stack: stack.to_string(),
        },
        None => Ctx::None,
    }
}

/// The entries of the VM's frame stack for an error raised by the op at
/// `failing`, innermost first. The last one belongs to the base frame and is
/// [`Ctx::Pending`].
///
/// `direct` says the base frame runs the commands of a script file, which are
/// logged as [`Link`] describes.
pub(crate) fn chain(
    vm: &VM,
    chunk: &Chunk,
    failing: usize,
    started_inside: bool,
    direct: bool,
) -> Vec<Entry> {
    let Some(map) = lookup(chunk) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let proc_name = |entry: usize| -> Option<String> {
        let (name_idx, _) = chunk.sub_entries.iter().find(|(_, at)| *at == entry)?;
        chunk.names.get(*name_idx as usize).cloned()
    };
    // One container's chain: the failing command, then each command whose body
    // it sits in, ending with the outermost command of the container.
    let container = |ip: usize, depth: usize, ending: Ctx, out: &mut Vec<Entry>| {
        let Some(mut at) = map.innermost(ip) else {
            return;
        };
        let mut hidden = false;
        loop {
            let rec = &map.recs[at];
            let mut entry = map.entry(rec, depth, hidden);
            match rec.outer {
                Some((parent, kind)) if parent < map.recs.len() => {
                    entry.ctx = map.body(kind, entry.line);
                    out.push(entry);
                    at = parent;
                    // `try` is not logged; only what its clause was in.
                    hidden = kind.of_try();
                }
                _ => {
                    entry.ctx = ending;
                    out.push(entry);
                    return;
                }
            }
        }
    };
    let mut ip = failing;
    let mut depth = vm.frames.iter().filter(|f| f.entry_ip.is_some()).count();
    for (index, frame) in vm.frames.iter().enumerate().rev() {
        let Some(entry) = frame.entry_ip else {
            continue;
        };
        let mut call = Vec::new();
        let ending = match proc_name(entry) {
            // A TclOO method body: its name carries the context line.
            Some(name) if name.contains(crate::oo::METHOD_PROC_PREFIX) => {
                let at = name.find(crate::oo::METHOD_PROC_PREFIX).expect("checked");
                Ctx::Method(name[at + crate::oo::METHOD_PROC_PREFIX.len()..].to_string())
            }
            Some(name) if name.starts_with('\u{0}') => {
                call = crate::cmd_info::call_words(vm, index);
                LAMBDAS
                    .with(|l| l.borrow().last().cloned())
                    .map_or(Ctx::None, Ctx::Lambda)
            }
            // The procedure is named as the call named it.
            name => {
                call = crate::cmd_info::call_words(vm, index);
                let called = call.first().filter(|word| !word.is_empty()).cloned();
                let called = match &name {
                    // An ensemble calls what a subcommand names by its full name.
                    Some(name) if through_ensemble(&call, name) => Some(format!("::{name}")),
                    _ => called.or(name),
                };
                match called {
                    Some(name) => Ctx::Proc(name),
                    None => Ctx::None,
                }
            }
        };
        let calls = matches!(ending, Ctx::Proc(_) | Ctx::Lambda(_));
        let before = out.len();
        container(ip, depth, ending, &mut out);
        if calls && out.len() > before {
            if let Some(last) = out.last_mut() {
                last.call = Some(crate::list::join(&call));
            }
        }
        // The frame a machine was started inside of returns past the end of the
        // program; what called it is another machine's to log.
        if started_inside && index == 1 {
            return out;
        }
        ip = frame.return_ip.saturating_sub(1);
        depth -= 1;
    }
    if direct {
        map.direct(ip, depth, &mut out);
    } else {
        container(ip, depth, Ctx::Pending, &mut out);
    }
    // `apply` runs a lambda as a procedure it defines and calls by a name of its
    // own; that call is not a command of the script.
    out.retain(|e| !e.text.starts_with("\u{0}apply"));
    out
}

/// Whether the call `words` reached the procedure `name` as a subcommand of an
/// ensemble.
fn through_ensemble(words: &[String], name: &str) -> bool {
    use crate::cmd_namespace::tail;
    let own = tail(name);
    matches!(words, [command, sub, ..]
        if name.contains("::") && tail(command) != own && own.starts_with(sub.as_str()))
}

/// The `INNER` element for an error whose failing command is `text` and whose
/// message is `msg`. `error`, `throw` and `return` are compiled to tclsh's
/// `returnImm`, whose context is the message and the options the command
/// stated (`opts`, as [`crate::runtime::TclError`] keeps them).
pub(crate) fn inner_of(text: &str, msg: &str, opts: &[(String, String)]) -> String {
    match first_word(text) {
        "error" | "throw" | "return" => {
            let opts: Vec<String> = opts
                .iter()
                .flat_map(|(k, v)| [k.clone(), v.clone()])
                .collect();
            crate::list::join(&[
                "returnImm".to_string(),
                msg.to_string(),
                crate::list::join(&opts),
            ])
        }
        "yield" => "yield".to_string(),
        "yieldto" => "yieldToInvoke".to_string(),
        _ => {
            let words = crate::list::split(text.trim_end()).unwrap_or_default();
            let mut all = vec!["invokeStk1".to_string()];
            all.extend(words);
            crate::list::join(&all)
        }
    }
}

// ── the compiler's half ──────────────────────────────────────────────────

/// What the compiler accumulates for one chunk.
#[derive(Debug, Default)]
pub(crate) struct Builder {
    pub recs: Vec<CmdRec>,
    pub sources: Vec<Arc<String>>,
    /// The op ranges of operator subexpressions with no substitution in them.
    /// tclsh evaluates such a subtree while compiling (`CompileExprTree`,
    /// `generic/tclCompExpr.c:2539-2580`), and one that fails is compiled to
    /// `TclCompileSyntaxError`, which raises the failure with its `errorInfo`
    /// already begun — so the first command logged for it is "invoked from
    /// within" where an operator failing on a run-time value is "while
    /// executing".
    pub folded: Vec<(usize, usize)>,
    /// The commands being lowered, innermost last.
    open: Vec<usize>,
    /// The containers whose body is being lowered, innermost last.
    bodies: Vec<(usize, BodyKind)>,
    /// The text of the script being lowered, innermost last.
    texts: Vec<(Option<usize>, usize, usize)>,
    /// Which clause of the `try` being lowered the next body is.
    pub pending_try: Option<BodyKind>,
    /// What the command being lowered calls its next body when an error leaves
    /// it: the text in the parentheses, where one that ends in `line` is
    /// followed by the number of the line that failed.
    pub label: Option<String>,
    /// The same for a `switch` arm that is evaluated rather than compiled.
    pub arm: Option<String>,
    arms: Vec<String>,
    /// The bodies being lowered: the command each is a body of, and its label.
    owners: Vec<(usize, Option<String>)>,
    /// How many expressions enclose what is being lowered, and how many did
    /// where each command in `open` began.
    pub expressions: usize,
    opened_in: Vec<usize>,
}

impl Builder {
    /// A script is about to be lowered.
    pub(crate) fn enter_script(
        &mut self,
        text: Option<&Arc<String>>,
        base: Option<usize>,
        abs: Option<usize>,
    ) {
        let at = text.map(
            |t| match self.sources.iter().position(|s| Arc::ptr_eq(s, t)) {
                Some(i) => i,
                None => {
                    self.sources.push(Arc::clone(t));
                    self.sources.len() - 1
                }
            },
        );
        let base = base.unwrap_or_else(|| self.texts.last().map_or(0, |t| t.1));
        let abs = abs.unwrap_or_else(|| self.texts.last().map_or(0, |t| t.2));
        self.texts.push((at, base, abs));
    }

    pub(crate) fn leave_script(&mut self) {
        self.texts.pop();
    }

    /// A command is about to be lowered, at op `start`.
    pub(crate) fn begin(
        &mut self,
        start: usize,
        line: usize,
        span: (usize, usize),
        kind: Option<BodyKind>,
    ) {
        let parent = self.open.last().filter(|&&at| at != usize::MAX).map(|&at| {
            let link = match self.owners.last() {
                Some((owner, label)) if *owner == at => Link::Body(label.clone()),
                _ if self.opened_in.last().is_some_and(|n| self.expressions > *n) => {
                    Link::Expression
                }
                _ => Link::Word,
            };
            (at, link)
        });
        self.opened_in.push(self.expressions);
        let Some((Some(src), base, abs)) = self.texts.last().copied() else {
            self.open.push(usize::MAX);
            return;
        };
        self.recs.push(CmdRec {
            start,
            end: usize::MAX,
            line: base + line,
            abs_line: abs + line,
            src,
            span,
            kind,
            outer: self.bodies.last().copied(),
            parent,
            local: line,
        });
        self.open.push(self.recs.len() - 1);
    }

    /// The command is lowered; its ops end before `end`.
    pub(crate) fn finish(&mut self, end: usize) {
        self.opened_in.pop();
        if let Some(at) = self.open.pop() {
            if let Some(rec) = self.recs.get_mut(at) {
                rec.end = end;
            }
        }
    }

    /// Whether the commands of a script lowered now are compiled as part of a
    /// procedure: `in_proc`, unless an arm of a `switch` evaluates them from it.
    pub(crate) fn in_proc(&self, in_proc: bool) -> bool {
        in_proc
            && !self
                .bodies
                .iter()
                .rev()
                .take_while(|(_, kind)| *kind != BodyKind::Proc)
                .any(|(_, kind)| matches!(kind, BodyKind::Arm(_)))
    }

    /// The line of the enclosing container a body whose word began on `word_line`
    /// of the script being lowered starts at: the container's own first line when
    /// the command owning the body makes one of it.
    pub(crate) fn body_base(&self, word_line: usize, in_proc: bool) -> (usize, usize) {
        let kind = self
            .open
            .last()
            .and_then(|&at| self.recs.get(at))
            .and_then(|r| r.kind);
        let opens = match kind {
            None | Some(BodyKind::Try) => false,
            Some(BodyKind::Proc | BodyKind::NsEval) => true,
            Some(_) => !self.in_proc(in_proc),
        };
        let (base, abs) = self.texts.last().map_or((0, 0), |t| (t.1, t.2));
        let at = word_line.saturating_sub(1);
        // Absolute lines count straight through every body.
        (if opens { 0 } else { base + at }, abs + at)
    }

    /// An expression whose word begins on `line` of the script being lowered is
    /// about to be: the substitutions in it count their lines from there. Answers
    /// what [`Builder::leave_expression`] must be told.
    pub(crate) fn enter_expression(&mut self, line: usize) -> usize {
        let down = line.saturating_sub(1);
        self.expressions += 1;
        if let Some((_, base, abs)) = self.texts.last_mut() {
            *base += down;
            *abs += down;
        }
        down
    }

    pub(crate) fn leave_expression(&mut self, down: usize) {
        self.expressions -= 1;
        if let Some((_, base, abs)) = self.texts.last_mut() {
            *base -= down;
            *abs -= down;
        }
    }

    /// A body of the command being lowered is about to be. Answers whether it
    /// is a container of its own, which [`Builder::leave_body`] must be told.
    ///
    /// Inside a procedure body tclsh compiles these commands, and a compiled
    /// body is not logged as a container; `in_proc` says so.
    pub(crate) fn enter_body(&mut self, in_proc: bool) -> bool {
        let owner = self.open.last().copied();
        self.owners
            .push((owner.unwrap_or(usize::MAX), self.label.take()));
        let arm = self.arm.take();
        let in_proc = self.in_proc(in_proc);
        let Some(at) = owner else {
            return false;
        };
        match self.recs.get(at).and_then(|r| r.kind) {
            // A procedure body is a container of its own: what encloses the
            // `proc` command is not what encloses its commands.
            Some(BodyKind::Proc) => {
                self.bodies.push((usize::MAX, BodyKind::Proc));
                true
            }
            None => match arm {
                Some(label) => {
                    self.bodies.push((at, BodyKind::Arm(self.arms.len())));
                    self.arms.push(label);
                    true
                }
                None => false,
            },
            Some(BodyKind::NsEval) => {
                self.bodies.push((at, BodyKind::NsEval));
                true
            }
            Some(BodyKind::Try) => match self.pending_try.take() {
                Some(kind) if !in_proc => {
                    self.bodies.push((at, kind));
                    true
                }
                _ => false,
            },
            Some(_) if in_proc => false,
            Some(kind) => {
                self.bodies.push((at, kind));
                true
            }
        }
    }

    pub(crate) fn leave_body(&mut self, pushed: bool) {
        self.owners.pop();
        if pushed {
            self.bodies.pop();
        }
    }

    pub(crate) fn finish_map(self) -> CmdMap {
        let mut recs = self.recs;
        // A record whose command never finished (the lowering failed and the
        // pass is being discarded) has no range.
        for r in &mut recs {
            if r.end == usize::MAX {
                r.end = r.start;
            }
        }
        CmdMap {
            recs,
            sources: self.sources,
            arms: self.arms,
            folded: self.folded,
        }
    }
}

/// The ops of the command containing `ip` — what a `catch` region's handler is
/// part of, and so the extent of the region.
pub(crate) fn region_of(chunk: &Chunk, ip: usize) -> (usize, usize) {
    let Some(map) = lookup(chunk) else {
        return (0, 0);
    };
    map.innermost(ip)
        .map(|at| (map.recs[at].start, map.recs[at].end))
        .unwrap_or((0, 0))
}

/// Whether an error with this message, raised by the op at `ip` in the command
/// `text`, was begun while tclsh compiled rather than by a command that ran,
/// which makes its first log entry "invoked from within" and not "while
/// executing": an expression that would not parse, a subexpression that was
/// folded ([`Builder::folded`]), or a `format` of words written out, which
/// `TclCompileFormatCmd` tries. A command that is logged by itself (`direct`)
/// was not compiled.
pub(crate) fn begun_by_expression(
    vm: &VM,
    chunk: &Chunk,
    ip: usize,
    msg: &str,
    text: &str,
    direct: bool,
) -> bool {
    if parsed_expression(msg).is_some() {
        return true;
    }
    if direct && logged_by_itself(vm, chunk, ip) {
        return false;
    }
    let folded = lookup(chunk).is_some_and(|map| {
        map.folded
            .iter()
            .any(|&(start, end)| (start..end).contains(&ip))
    });
    folded || (first_word(text) == "format" && written_out(text))
}

/// Whether the command `text` has no word to substitute.
fn written_out(text: &str) -> bool {
    crate::parser::parse(text).is_ok_and(|script| {
        script
            .commands
            .iter()
            .flat_map(|command| &command.words)
            .all(|word| word.as_literal().is_some())
    })
}

/// The expression an `expr` parse failure names: the message's second line says
/// `in expression "…"`, with the offset marked `_`, which is not part of the
/// text.
pub(crate) fn parsed_expression(msg: &str) -> Option<String> {
    let (_, rest) = msg.split_once("\nin expression \"")?;
    // `invalid bareword` follows the expression with `";` and a hint; the
    // others end with it.
    let end = rest.find("\";\n").or_else(|| rest.rfind('"'))?;
    Some(rest[..end].replace("_@_", ""))
}

/// The command containing the op at `ip`: its source text, its line in its
/// container, and its line counted from the outermost script.
pub(crate) fn command_at(chunk: &Chunk, ip: usize) -> Option<(String, usize, usize)> {
    let map = lookup(chunk)?;
    let rec = &map.recs[map.innermost(ip)?];
    Some((map.text(rec).to_string(), rec.line, rec.abs_line))
}

/// The lambda term of the `apply` that is running innermost.
pub(crate) fn current_lambda() -> Option<String> {
    LAMBDAS.with(|l| l.borrow().last().cloned())
}
