//! Tcl's call levels across runs, and the variables each of them holds.
//!
//! A script that `eval`, `uplevel`, `source` or a computed command hands the
//! interpreter is a chunk of its own on a VM of its own, and so is a call to a
//! procedure another chunk defined. In Tcl all of those stand on one stack of
//! call frames (`Interp.framePtr`, `generic/tclInt.h`): `upvar 1` in a sourced
//! procedure reaches the caller's local although the caller's activation lives
//! in another VM. This module is that stack.
//!
//! Each run in progress has a [`Run`] here, innermost last. A run records the
//! Tcl level of its own top — the activations of its VM count upwards from
//! there — and, while it waits for a nested run, the VM itself. A *view* is a
//! procedure activation's variables laid out as a table, which is what a nested
//! script running in that activation addresses ([`crate::runtime`]'s
//! `in_frame`).
//!
//! ## Reaching a variable of another run
//!
//! A chunk addresses variables through a slot vector that is written back at
//! every point control leaves it and taken again when control returns. A link
//! to a variable of an outer run uses the same exchange: it is a global of the
//! running chunk whose *key* names the outer place ([`Outer`]), so every op that
//! reaches a global reaches it, and the write-back puts the value where it
//! lives.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Mutex;

use fusevm::{Chunk, Value, VM};

use crate::cmd_namespace::{is_namespaced, resolve, store_key};
use crate::cmd_scope::{Home, Link};
use crate::runtime::Shared;

/// Where a script runs: the level, the variables a bare name means, and the
/// namespace names resolve from.
#[derive(Clone, Debug)]
pub(crate) struct Site {
    pub(crate) level: i64,
    /// The view a bare name is looked up in; `None` for a script whose bare
    /// names are its namespace's variables.
    pub(crate) view: Option<u64>,
    pub(crate) ns: String,
    /// Whether the script's top is a call frame holding namespace variables —
    /// the global frame, or the one `namespace eval` pushes — rather than a
    /// script standing in for a procedure activation further out.
    pub(crate) frame: bool,
}

impl Site {
    /// The global level, in the global namespace.
    pub(crate) fn root() -> Site {
        Site {
            level: 0,
            view: None,
            ns: "::".to_string(),
            frame: true,
        }
    }
}

struct Run {
    serial: u64,
    site: Site,
    /// The VM of the run while it waits for a nested one; null while it is the
    /// one running, and for a run that only states where the next one goes.
    vm: *mut VM,
    /// How many method contexts were open when the run began.
    oo_depth: usize,
    /// The words of the command that entered the run, for a procedure call.
    words: Vec<Value>,
}

thread_local! {
    static RUNS: RefCell<Vec<Run>> = const { RefCell::new(Vec::new()) };
    /// The words of the procedure call whose run is about to begin.
    static CALLED_AS: RefCell<Vec<Value>> = const { RefCell::new(Vec::new()) };
    static SERIAL: Cell<u64> = const { Cell::new(0) };
}

/// The runs of one native stack ([`crate::coro`]).
#[derive(Default)]
pub(crate) struct Runs(Vec<Run>);

/// Exchange the runs in progress with `parked`, as the running stack changes.
pub(crate) fn exchange(parked: &mut Runs) {
    RUNS.with(|r| std::mem::swap(&mut *r.borrow_mut(), &mut parked.0));
}

/// A number no other run or view has.
pub(crate) fn serial() -> u64 {
    SERIAL.with(|s| {
        s.set(s.get() + 1);
        s.get()
    })
}

/// Whether the run in progress is the only one: the outermost script's.
pub(crate) fn outermost() -> bool {
    RUNS.with(|r| r.borrow().len() == 1)
}

/// A run in progress; dropping it takes the run off the stack.
pub(crate) struct Entered(Shared);

impl Drop for Entered {
    fn drop(&mut self) {
        let view = RUNS.with(|r| {
            let mut runs = r.borrow_mut();
            runs.pop();
            runs.last().and_then(|run| run.site.view)
        });
        // A panic on its way out may hold the lock; the interpreter is gone then.
        if let Ok(mut state) = self.0.lock() {
            state.view = view;
        }
    }
}

/// Begin a run at `site`.
pub(crate) fn enter(interp: &Shared, site: Site) -> Entered {
    let mut state = interp.lock().expect("interpreter lock");
    state.view = site.view;
    let oo_depth = state.oo.depth();
    drop(state);
    let serial = serial();
    RUNS.with(|r| {
        r.borrow_mut().push(Run {
            serial,
            site,
            vm: std::ptr::null_mut(),
            oo_depth,
            words: CALLED_AS.with(|w| std::mem::take(&mut *w.borrow_mut())),
        })
    });
    Entered(interp.clone())
}

/// State the words of the procedure call the next run is.
pub(crate) fn called_as(words: Vec<Value>) {
    CALLED_AS.with(|w| *w.borrow_mut() = words);
}

/// The words that entered the run of `vm`, when it is a procedure call's.
/// `vm` is the running one unless a waiting run holds it.
pub(crate) fn entry_words(vm: &VM) -> Option<Vec<String>> {
    RUNS.with(|r| {
        let runs = r.borrow();
        let run = runs
            .iter()
            .rev()
            .find(|run| std::ptr::eq(run.vm, vm))
            .or(runs.last())?;
        (!run.words.is_empty()).then(|| {
            run.words
                .iter()
                .map(crate::runtime::to_tcl_string)
                .collect()
        })
    })
}

/// Record that the running VM is about to wait for whatever runs next.
///
/// The pointer is used only until the VM runs again: every op that starts a
/// nested run hands its `&mut VM` here first and does not touch it until the
/// nested run is over.
pub(crate) fn suspend(vm: &mut VM) {
    RUNS.with(|r| {
        if let Some(run) = r.borrow_mut().last_mut() {
            run.vm = vm;
        }
    });
}

/// Forget the VM of the innermost run, which is about to move or go away.
pub(crate) fn resume() {
    RUNS.with(|r| {
        if let Some(run) = r.borrow_mut().last_mut() {
            run.vm = std::ptr::null_mut();
        }
    });
}

/// The level of the innermost run's own top.
pub(crate) fn base() -> i64 {
    RUNS.with(|r| r.borrow().last().map_or(0, |run| run.site.level))
}

/// Where a script started now would run: where the waiting command is.
pub(crate) fn here() -> Site {
    RUNS.with(|r| {
        let runs = r.borrow();
        let Some(run) = runs.last() else {
            return Site::root();
        };
        if run.vm.is_null() {
            return run.site.clone();
        }
        // SAFETY: `suspend` recorded the pointer and the VM has not run since.
        site_of(run, unsafe { &*run.vm })
    })
}

/// The level a procedure called now is called from.
pub(crate) fn caller_level() -> i64 {
    RUNS.with(|r| {
        r.borrow().last().map_or(0, |run| {
            // SAFETY: as in `here`.
            let depth = match run.vm.is_null() {
                true => 0,
                false => activations(unsafe { &*run.vm }),
            };
            run.site.level + depth as i64
        })
    })
}

/// Where the command `vm` is executing stands, for the innermost run.
pub(crate) fn site_in(vm: &VM) -> Site {
    RUNS.with(|r| match r.borrow().last() {
        Some(run) => site_of(run, vm),
        None => Site {
            level: activations(vm) as i64,
            ns: namespace_at(vm, vm.frames.len().saturating_sub(1)),
            ..Site::root()
        },
    })
}

fn site_of(run: &Run, vm: &VM) -> Site {
    let ns = namespace_at(vm, vm.frames.len().saturating_sub(1));
    match activations(vm) {
        0 => Site {
            ns,
            ..run.site.clone()
        },
        n => Site {
            level: run.site.level + n as i64,
            view: None,
            ns,
            frame: false,
        },
    }
}

/// How many procedure activations `vm` has.
fn activations(vm: &VM) -> usize {
    vm.frames.iter().filter(|f| f.entry_ip.is_some()).count()
}

/// The frame index of the `n`th activation of `vm`, counted from 1.
fn activation(vm: &VM, n: i64) -> Option<usize> {
    let n = usize::try_from(n - 1).ok()?;
    vm.frames
        .iter()
        .enumerate()
        .filter(|(_, f)| f.entry_ip.is_some())
        .map(|(i, _)| i)
        .nth(n)
}

/// The frame a run's own top executes in: the last one before its first
/// activation.
fn top_frame(vm: &VM) -> usize {
    activation(vm, 1).unwrap_or(vm.frames.len()).max(1) - 1
}

// ── the namespace a piece of code belongs to ─────────────────────────────

/// A stretch of a chunk's ops and the namespace it was lowered in.
pub(crate) type Region = (usize, usize, String);

/// The regions of every chunk that has any, by the chunk's identity. A chunk
/// without an entry is code of the global namespace throughout.
static REGIONS: Mutex<Option<HashMap<u64, Vec<Region>>>> = Mutex::new(None);

pub(crate) fn note_regions(chunk: &Chunk, regions: &[Region]) {
    if regions.is_empty() {
        return;
    }
    REGIONS
        .lock()
        .expect("region lock")
        .get_or_insert_with(HashMap::new)
        .insert(crate::runtime::chunk_identity(chunk), regions.to_vec());
}

/// The namespace of the code `vm.frames[frame]` is executing.
pub(crate) fn namespace_at(vm: &VM, frame: usize) -> String {
    let ip = match vm.frames.get(frame + 1) {
        Some(inner) => inner.return_ip,
        None => vm.ip,
    }
    .saturating_sub(1);
    let guard = REGIONS.lock().expect("region lock");
    guard
        .as_ref()
        .filter(|table| !table.is_empty())
        .and_then(|table| table.get(&crate::runtime::chunk_identity(&vm.chunk)))
        .and_then(|regions| {
            regions
                .iter()
                .filter(|(start, end, _)| (*start..*end).contains(&ip))
                .min_by_key(|(start, end, _)| end - start)
        })
        .map_or_else(|| "::".to_string(), |(_, _, ns)| ns.clone())
}

// ── names bound to globals ───────────────────────────────────────────────

/// The names a procedure body bound to a variable of the global table —
/// `global`, `variable`, `upvar #0` — each with the variable's name, as the
/// operand every op that runs a script in the body's frame carries.
pub(crate) type Declared = HashMap<String, String>;

pub(crate) fn encode_declared(declared: &[(String, String)]) -> String {
    let words: Vec<&str> = declared
        .iter()
        .flat_map(|(name, key)| [name.as_str(), key.as_str()])
        .collect();
    crate::list::join(&words)
}

pub(crate) fn decode_declared(text: &str) -> Declared {
    let words = crate::list::split(text).unwrap_or_default();
    let mut out = Declared::new();
    let mut words = words.into_iter();
    while let (Some(name), Some(key)) = (words.next(), words.next()) {
        out.insert(name, key);
    }
    out
}

// ── variables of the runs further out ────────────────────────────────────

/// A place in a run that is waiting, as the key of a chunk's global.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outer {
    /// `(run, frame, slot)`: a local of a procedure activation.
    Slot(u64, usize, usize),
    /// `(view, name)`: a variable of a view.
    View(u64, String),
}

const SLOT_TAG: &str = "\u{0}slot:";
const VIEW_TAG: &str = "\u{0}view:";

impl Outer {
    pub(crate) fn key(&self) -> String {
        match self {
            Outer::Slot(run, frame, slot) => format!("{SLOT_TAG}{run}:{frame}:{slot}"),
            Outer::View(view, name) => format!("{VIEW_TAG}{view}:{name}"),
        }
    }

    pub(crate) fn parse(key: &str) -> Option<Outer> {
        if let Some(rest) = key.strip_prefix(SLOT_TAG) {
            let mut parts = rest.split(':');
            return Some(Outer::Slot(
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
            ));
        }
        let (view, name) = key.strip_prefix(VIEW_TAG)?.split_once(':')?;
        Some(Outer::View(view.parse().ok()?, name.to_string()))
    }
}

/// Run `body` on the cell of slot `slot` of frame `frame` in the waiting run
/// `serial`, when it is still there.
pub(crate) fn with_slot<T>(
    serial: u64,
    frame: usize,
    slot: usize,
    body: impl FnOnce(&mut Value) -> T,
) -> Option<T> {
    RUNS.with(|r| {
        let runs = r.borrow();
        let run = runs
            .iter()
            .rev()
            .find(|run| run.serial == serial && !run.vm.is_null())?;
        // SAFETY: as in `here`; no reference into the VM is live.
        let vm = unsafe { &mut *run.vm };
        let slots = &mut vm.frames.get_mut(frame)?.slots;
        if slots.len() <= slot {
            slots.resize(slot + 1, Value::Undef);
        }
        Some(body(&mut slots[slot]))
    })
}

/// What holds the variables of a level that is not one of the running VM's.
pub(crate) enum Holder {
    /// The namespace `0`: the global frame, or one `namespace eval` pushed.
    Namespace(String),
    /// A view, and the namespace its code belongs to.
    View(u64, String),
    /// Frame `frame` of the waiting run `run`.
    Frame { run: usize, frame: usize },
}

/// Find `level`, innermost first, among the runs — starting with the running
/// one's own top. `None` for a level nothing holds.
pub(crate) fn holder(vm: &VM, level: i64) -> Option<Holder> {
    find(vm, level, true)
}

/// The procedure activation of the waiting run that `level` is, past any view
/// of its variables.
pub(crate) fn activation_of(vm: &VM, level: i64) -> Option<(usize, usize)> {
    match find(vm, level, false)? {
        Holder::Frame { run, frame } => Some((run, frame)),
        _ => None,
    }
}

fn find(vm: &VM, level: i64, views: bool) -> Option<Holder> {
    RUNS.with(|r| {
        let runs = r.borrow();
        for (at, run) in runs.iter().enumerate().rev() {
            let current = at + 1 == runs.len();
            let its_vm: Option<&VM> = if current {
                Some(vm)
            } else if run.vm.is_null() {
                None
            } else {
                // SAFETY: as in `here`.
                Some(unsafe { &*run.vm })
            };
            if run.site.level == level {
                let ns = match its_vm {
                    Some(v) => namespace_at(v, top_frame(v)),
                    None => run.site.ns.clone(),
                };
                if let Some(view) = run
                    .site
                    .view
                    .filter(|v| views && *v != crate::runtime::NO_VIEW)
                {
                    return Some(Holder::View(view, ns));
                }
                if run.site.frame {
                    return Some(Holder::Namespace(ns));
                }
            } else if let (false, Some(v)) = (current, its_vm) {
                if let Some(frame) = activation(v, level - run.site.level) {
                    return Some(Holder::Frame { run: at, frame });
                }
            }
        }
        (level == 0).then(|| Holder::Namespace("::".to_string()))
    })
}

/// The VM of the waiting run at index `run`.
///
/// # Safety
///
/// The run must be waiting, and the reference must not outlive the op that
/// asked: nothing else may hold one.
pub(crate) unsafe fn waiting_vm<'a>(run: usize) -> &'a mut VM {
    let vm = RUNS.with(|r| r.borrow()[run].vm);
    assert!(!vm.is_null(), "run {run} is not waiting");
    &mut *vm
}

/// Run `body` as code of the waiting run `run`: with that run's view current,
/// and only the method contexts it had open.
pub(crate) fn as_run<T>(interp: &Shared, run: usize, body: impl FnOnce() -> T) -> T {
    let (view, depth) = RUNS.with(|r| {
        let runs = r.borrow();
        // Contexts opened after the run began belong to the calls it made.
        let depth = runs.get(run + 1).map_or(usize::MAX, |_| runs[run].oo_depth);
        (runs[run].site.view, depth)
    });
    let (outer_view, contexts) = {
        let mut state = interp.lock().expect("interpreter lock");
        (
            std::mem::replace(&mut state.view, view),
            state.oo.set_aside(depth),
        )
    };
    let out = body();
    let mut state = interp.lock().expect("interpreter lock");
    state.view = outer_view;
    state.oo.put_back(depth, contexts);
    out
}

/// The key the variable `name` of `frame` in the waiting run `run` takes in the
/// running chunk, following a link the frame holds under that name. The second
/// half is the array element the link ends at, if it ends at one.
pub(crate) fn frame_key(
    interp: &Shared,
    run: usize,
    frame: usize,
    name: &str,
) -> Option<(String, Option<String>)> {
    let serial = RUNS.with(|r| r.borrow()[run].serial);
    // SAFETY: the run is waiting and the reference ends with this call.
    let vm = unsafe { waiting_vm(run) };
    let body = crate::cmd_scope::frame_slots(vm, frame);
    if let Some(key) = body.as_ref().and_then(|b| b.declared.get(name)) {
        return Some((as_run(interp, run, || absolute_key(interp, key)), None));
    }
    let slot = body
        .and_then(|b| b.names.iter().find(|(n, _)| n == name).map(|(_, s)| *s))
        .or_else(|| crate::cmd_scope::runtime_slot_alloc(vm, frame, name))?;
    let held = vm.frames[frame].slots.get(usize::from(slot));
    let Some(link) = held.and_then(Link::decode) else {
        return Some((Outer::Slot(serial, frame, usize::from(slot)).key(), None));
    };
    let key = match link.home {
        Home::Slot { frame, slot } => {
            Outer::Slot(serial, usize::from(frame), usize::from(slot)).key()
        }
        Home::Global(index) => {
            let spelled = crate::runtime::global_name(vm, usize::from(index))?;
            as_run(interp, run, || spelled_key(interp, &spelled))
        }
    };
    Some((key, link.elem))
}

/// The key, from anywhere, of the global a chunk of the current view spells
/// `name`.
fn spelled_key(interp: &Shared, name: &str) -> String {
    let view = interp.lock().expect("interpreter lock").view;
    match view {
        Some(view) if !name.starts_with('\u{0}') && !is_namespaced(name) => {
            Outer::View(view, name.to_string()).key()
        }
        _ if name.starts_with('\u{0}') => name.to_string(),
        _ => absolute_key(interp, name),
    }
}

/// `::key` for the variable of the global table `name` stands for.
fn absolute_key(interp: &Shared, name: &str) -> String {
    let state = interp.lock().expect("interpreter lock");
    resolve("::", store_key(&state.alias_of(name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outer_place_survives_its_key() {
        for place in [
            Outer::Slot(7, 2, 5),
            Outer::View(3, "a:b c".to_string()),
            Outer::View(3, String::new()),
        ] {
            assert_eq!(Outer::parse(&place.key()), Some(place));
        }
        assert_eq!(Outer::parse("view:3:x"), None);
    }

    #[test]
    fn declarations_survive_their_operand() {
        let pairs = [
            ("v".to_string(), "::n::v".to_string()),
            ("a b".to_string(), "::a b".to_string()),
        ];
        let decoded = decode_declared(&encode_declared(&pairs));
        assert_eq!(decoded, pairs.into_iter().collect());
    }
}
