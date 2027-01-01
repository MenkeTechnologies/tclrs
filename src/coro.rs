//! `coroutine`, `yield`, `yieldto`, `coroinject`, `coroprobe` and `info
//! coroutine`.
//!
//! ## A coroutine is an evaluation with a stack of its own
//!
//! A nested evaluation here — `eval`, `uplevel`, a TclOO method, a procedure of
//! another chunk — is a VM run from inside an op handler of the VM that asked
//! for it, so what a `yield` has to suspend is a stretch of the *host* stack and
//! not one VM. Each coroutine therefore runs on a native stack
//! ([`corosensei`]), as tclsh runs each on an execution environment of its own
//! (`Tcl_ExecEnv`, `generic/tclExecute.c`), and every command behaves inside one
//! exactly as it does outside: suspending is switching stacks, and a switch
//! looks to both sides like a nested evaluation that took a while.
//!
//! * `coroutine name cmd ?arg…?` evaluates `cmd ?arg…?` on a fresh stack at the
//!   global level, and answers with the first value it yields — or its result,
//!   when it ends without yielding.
//! * `yield` switches back to whoever resumed the coroutine. The chunk that is
//!   suspended wrote its variables back first and takes them up again when it is
//!   resumed, which is the exchange every nested evaluation makes, so globals
//!   are one set whichever side runs.
//! * `yieldto cmd ?arg…?` suspends and has the *resumer* run the command, whose
//!   result is then what the resumption answers.
//!
//! What the interpreter keeps about the evaluations in progress — the call
//! levels, the views of procedure frames, the method contexts — is a stack that
//! belongs to one native stack, and is exchanged with it (`Stacks`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, CoroutineResult, Yielder};
use fusevm::{Op, Value, VM};

use crate::cmd_namespace::{parent_of, resolve};
use crate::compiler::{ext, CompileError, Compiler};
use crate::levels::Site;
use crate::parser::Word;
use crate::runtime::{to_tcl_string, Shared, State, TclError, RECOMMENDED_STACK};

/// How a coroutine is suspended, which decides what resuming it may pass in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Park {
    Running,
    /// By `yield`, which takes at most one resumption value.
    AtYield,
    /// By `yieldto`, whose value is the whole resumption argument list.
    AtYieldTo,
}

/// What the interpreter knows of one live coroutine.
struct Coro {
    /// The command's qualified name; `None` once the command was deleted while
    /// the body ran.
    name: Option<String>,
    park: Park,
    /// The commands `coroinject` left to run when the coroutine is resumed.
    injected: Vec<Vec<Value>>,
    /// Whether `coroutine` was a command of the outermost script itself, where
    /// the body's result code has nothing to be handed to ([`unexceptional`]).
    exposed: bool,
}

/// The coroutines of one interpreter.
#[derive(Default)]
pub(crate) struct Coros {
    by_name: HashMap<String, u64>,
    all: HashMap<u64, Coro>,
}

impl Coros {
    /// The command `old` is now `new`.
    pub(crate) fn renamed(&mut self, old: &str, new: &str) {
        if let Some(id) = self.by_name.remove(old) {
            self.by_name.insert(new.to_string(), id);
            if let Some(coro) = self.all.get_mut(&id) {
                coro.name = Some(new.to_string());
            }
        }
    }
}

/// What a resumer hands a suspended coroutine.
enum Input {
    /// The value the suspended command answers with.
    Resume(Value),
    /// `coroprobe`: run a command where the coroutine stands and suspend again.
    Probe(Vec<Value>),
}

/// What a coroutine hands its resumer when it suspends.
enum Output {
    Yield(Value),
    /// `yieldto`: the command the resumer is to run, and the namespace the
    /// `yieldto` was written in.
    YieldTo(Vec<Value>, String),
    Probed(Result<Value, TclError>),
}

type Body = Coroutine<Input, Output, Result<Value, TclError>, DefaultStack>;

/// The interpreter's per-stack state while another stack runs.
#[derive(Default)]
struct Stacks {
    levels: crate::levels::Runs,
    lambdas: Vec<String>,
    methods: crate::oo::MethodCalls,
    state: crate::runtime::StateStacks,
}

impl Stacks {
    fn exchange(&mut self, interp: &Shared) {
        crate::levels::exchange(&mut self.levels);
        crate::errinfo::exchange_lambdas(&mut self.lambdas);
        crate::oo::exchange_method_calls(&mut self.methods);
        // A panic on its way out may have poisoned the lock; the interpreter is
        // gone then.
        if let Ok(mut state) = interp.lock() {
            state.exchange_stacks(&mut self.state);
        }
    }
}

/// A coroutine that is not running.
struct Parked {
    /// Never dropped by the thread ending: unwinding a suspended stack runs
    /// destructors that need thread-locals which may already be gone.
    body: ManuallyDrop<Body>,
    yielder: *const Yielder<Input, Output>,
    stacks: Stacks,
}

/// A coroutine that is running: resumed, and not suspended since.
struct Active {
    id: u64,
    yielder: *const Yielder<Input, Output>,
    /// How many commands that cannot be suspended are waiting on the running
    /// code — see [`unsuspendable`].
    busy: usize,
}

thread_local! {
    static PARKED: RefCell<HashMap<u64, Parked>> = RefCell::new(HashMap::new());
    /// The coroutines resumed from one another, innermost last.
    static ACTIVE: RefCell<Vec<Active>> = const { RefCell::new(Vec::new()) };
    /// The stacks of finished coroutines, for the next ones.
    static STACKS: RefCell<Vec<DefaultStack>> = const { RefCell::new(Vec::new()) };
}

/// How many stacks of finished coroutines are kept.
const SPARE_STACKS: usize = 16;

fn lock(interp: &Shared) -> std::sync::MutexGuard<'_, State> {
    interp.lock().expect("interpreter lock")
}

fn coded(msg: impl Into<String>, code: &str) -> TclError {
    TclError {
        errorcode: Some(code.to_string()),
        ..TclError::plain(msg)
    }
}

fn empty() -> Value {
    Value::Str(Arc::new(String::new()))
}

/// Run `body`, which starts scripts of its own from a command that tclsh
/// evaluates on the C stack — `lsort -command`, a trace, the event loop — where
/// a `yield` is refused.
pub(crate) fn unsuspendable<T>(body: impl FnOnce() -> T) -> T {
    let shift = |by: isize| {
        ACTIVE.with(|a| {
            if let Some(active) = a.borrow_mut().last_mut() {
                active.busy = active.busy.wrapping_add_signed(by);
            }
        })
    };
    shift(1);
    let out = body();
    shift(-1);
    out
}

// ── switching ────────────────────────────────────────────────────────────

/// Puts the resumer's state back when its `resume` ends, by return or by panic.
struct Resumed<'a> {
    interp: &'a Shared,
    parked: &'a mut Parked,
}

impl Drop for Resumed<'_> {
    fn drop(&mut self) {
        if let Some(active) = ACTIVE.with(|a| a.borrow_mut().pop()) {
            self.parked.yielder = active.yielder;
        }
        self.parked.stacks.exchange(self.interp);
    }
}

/// Run `parked`, the coroutine `id`, until it suspends or ends.
fn switch(
    interp: &Shared,
    id: u64,
    parked: &mut Parked,
    input: Input,
) -> CoroutineResult<Output, Result<Value, TclError>> {
    parked.stacks.exchange(interp);
    ACTIVE.with(|a| {
        a.borrow_mut().push(Active {
            id,
            yielder: parked.yielder,
            busy: 0,
        })
    });
    let resumed = Resumed { interp, parked };
    resumed.parked.body.resume(input)
}

/// Resume the coroutine `id`, which is not running, and see to what it answers
/// with. `vm` is the one whose command this is.
fn run(interp: &Shared, vm: &mut VM, id: u64, input: Input) -> Result<Value, TclError> {
    let mut parked = PARKED
        .with(|p| p.borrow_mut().remove(&id))
        .expect("a suspended coroutine has a stack");
    let outcome = crate::runtime::with_written_back(interp, vm, |interp| {
        switch(interp, id, &mut parked, input)
    });
    let output = match outcome {
        CoroutineResult::Return(result) => {
            let exposed = forget(interp, id);
            let stack = ManuallyDrop::into_inner(parked.body).into_stack();
            STACKS.with(|s| {
                let mut spare = s.borrow_mut();
                if spare.len() < SPARE_STACKS {
                    spare.push(stack);
                }
            });
            return match exposed {
                true => unexceptional(result),
                false => result,
            };
        }
        CoroutineResult::Yield(output) => output,
    };
    PARKED.with(|p| p.borrow_mut().insert(id, parked));
    // Its command was deleted while it ran, so nothing can resume it.
    let orphan = lock(interp)
        .coros
        .all
        .get(&id)
        .is_none_or(|coro| coro.name.is_none());
    if orphan {
        delete(interp, id);
    }
    match output {
        Output::Yield(value) => Ok(value),
        Output::Probed(result) => result,
        Output::YieldTo(words, ns) => crate::procs::call_in_place(interp, vm, &words, &ns),
    }
}

/// `TEOV_Exception` (`generic/tclBasic.c`): what a command evaluated at the
/// outermost level, where no loop or procedure is there to take its code, comes to.
/// A `return` is over, and any other code is an error.
fn unexceptional(result: Result<Value, TclError>) -> Result<Value, TclError> {
    let e = match result {
        Err(e) if e.visible_code() != crate::runtime::TCL_ERROR => e.descend(),
        other => return other,
    };
    match e.visible_code() {
        crate::runtime::TCL_OK => Ok(Value::Str(Arc::new(e.msg))),
        crate::runtime::TCL_ERROR => Err(e),
        code => {
            let msg = match code {
                crate::runtime::TCL_BREAK => "invoked \"break\" outside of a loop".to_string(),
                crate::runtime::TCL_CONTINUE => {
                    "invoked \"continue\" outside of a loop".to_string()
                }
                _ => format!("command returned bad code: {code}"),
            };
            Err(coded(msg, &format!("TCL UNEXPECTED_RESULT_CODE {code}")))
        }
    }
}

/// Take the coroutine `id` and its command away from the interpreter; the answer is
/// [`Coro::exposed`].
fn forget(interp: &Shared, id: u64) -> bool {
    let mut state = lock(interp);
    let Some(coro) = state.coros.all.remove(&id) else {
        return false;
    };
    if let Some(name) = coro.name {
        if state.coros.by_name.get(&name) == Some(&id) {
            state.coros.by_name.remove(&name);
            state.ns.forget_command(&name);
        }
    }
    coro.exposed
}

/// Delete the coroutine `id`: its stack unwinds without any handler of the
/// script running, as `RewindCoroutine` has it. A running one goes on to its
/// end, or to the next time it suspends.
fn delete(interp: &Shared, id: u64) {
    let Some(mut parked) = PARKED.with(|p| p.borrow_mut().remove(&id)) else {
        if let Some(coro) = lock(interp).coros.all.get_mut(&id) {
            coro.name = None;
        }
        return;
    };
    lock(interp).coros.all.remove(&id);
    // Unwinding is a panic of its own, and a second one aborts the process.
    if std::thread::panicking() {
        return;
    }
    parked.stacks.exchange(interp);
    // SAFETY: `parked` is dropped right after, and its `body` only here.
    unsafe { ManuallyDrop::drop(&mut parked.body) };
    parked.stacks.exchange(interp);
}

/// Delete the coroutines whose commands are gone: renamed to nothing, or deleted
/// with their namespace.
pub(crate) fn reap(interp: &Shared) {
    let doomed: Vec<u64> = {
        let mut state = lock(interp);
        let State { coros, ns, .. } = &mut *state;
        let gone: Vec<String> = coros
            .by_name
            .keys()
            .filter(|name| ns.command(name).is_none())
            .cloned()
            .collect();
        gone.iter()
            .filter_map(|name| coros.by_name.remove(name))
            .collect()
    };
    for id in doomed {
        delete(interp, id);
    }
}

/// Delete the coroutine or the alias whose command is `fqn`, which something else
/// is about to take the name of.
pub(crate) fn displace(interp: &Shared, fqn: &str) {
    let mut state = lock(interp);
    state.interp_aliases.forget(fqn);
    let id = state.coros.by_name.remove(fqn);
    drop(state);
    if let Some(id) = id {
        delete(interp, id);
    }
}

/// Delete every coroutine of an interpreter that is going away.
pub(crate) fn delete_all(interp: &Shared) {
    let Ok(mut state) = interp.lock() else {
        return;
    };
    let ids: Vec<u64> = state.coros.all.keys().copied().collect();
    state.coros.by_name.clear();
    drop(state);
    for id in ids {
        delete(interp, id);
    }
}

// ── the commands ─────────────────────────────────────────────────────────

/// The coroutine the command `name`, written in namespace `ns`, reaches.
fn find(state: &State, ns: &str, name: &str) -> Option<u64> {
    if state.coros.by_name.is_empty() {
        return None;
    }
    let fqn = crate::cmd_namespace::which_command(&state.ns, ns, name)?;
    let origin = state.ns.command(&fqn).map_or(&fqn, |entry| &entry.origin);
    state.coros.by_name.get(origin).copied()
}

/// Resume the coroutine `name` when it names one; `None` when it does not.
pub(crate) fn try_resume(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    ns: Option<&str>,
    args: &[Value],
) -> Option<Result<Value, TclError>> {
    let (id, park) = {
        let state = lock(interp);
        let id = find(&state, ns.unwrap_or("::"), name)?;
        (id, state.coros.all.get(&id)?.park)
    };
    let value = match (park, args) {
        (Park::Running, _) => {
            return Some(Err(coded(
                format!("coroutine \"{name}\" is already running"),
                "TCL COROUTINE BUSY",
            )))
        }
        (Park::AtYieldTo, args) => {
            let words: Vec<String> = args.iter().map(to_tcl_string).collect();
            Value::Str(Arc::new(crate::list::join(&words)))
        }
        (Park::AtYield, []) => empty(),
        (Park::AtYield, [value]) => value.clone(),
        (Park::AtYield, _) => {
            return Some(Err(coded(
                format!("wrong # args: should be \"{name} ?arg?\""),
                "TCL WRONGARGS",
            )))
        }
    };
    Some(run(interp, vm, id, Input::Resume(value)))
}

/// `coroutine name cmd ?arg …?`.
fn create(interp: &Shared, vm: &mut VM, here: &str, words: Vec<Value>) -> Result<Value, TclError> {
    let name = to_tcl_string(&words[0]);
    let fqn = resolve(here, &name);
    let parent = parent_of(&fqn);
    if !lock(interp).ns.exists(&parent) {
        return Err(coded(
            format!("can't create procedure \"{name}\": unknown namespace"),
            "TCL LOOKUP NAMESPACE",
        ));
    }
    // `Tcl_NRCreateCommand` deletes whatever the name stood for.
    displace(interp, &fqn);
    crate::oo::rename_away(interp, vm, &fqn);

    let stack = match STACKS.with(|s| s.borrow_mut().pop()) {
        Some(stack) => stack,
        None => DefaultStack::new(RECOMMENDED_STACK)
            .map_err(|e| TclError::plain(format!("can't create coroutine stack: {e}")))?,
    };
    let command: Vec<String> = words[1..].iter().map(to_tcl_string).collect();
    let id = crate::levels::serial();
    let ns = {
        let mut state = lock(interp);
        state.commands.remove(crate::cmd_namespace::store_key(&fqn));
        // The command resolves from the namespace `coroutine` was called in, and
        // runs at the global level, where a bare name is a global variable.
        let scoped = crate::cmd_namespace::which_command(&state.ns, here, &command[0])
            .is_some_and(|fqn| parent_of(&fqn) != "::");
        state.ns.define(&fqn);
        if crate::names::is_command(crate::cmd_namespace::store_key(&fqn)) {
            state.ns.replace_builtin(&fqn);
        }
        state.coros.by_name.insert(fqn.clone(), id);
        state.coros.all.insert(
            id,
            Coro {
                name: Some(fqn),
                park: Park::Running,
                injected: Vec::new(),
                exposed: crate::levels::outermost() && crate::errinfo::is_script_command(vm),
            },
        );
        match scoped {
            true => here.to_string(),
            false => "::".to_string(),
        }
    };
    let shared = Arc::clone(interp);
    let body = Coroutine::with_stack(stack, move |yielder: &Yielder<Input, Output>, _| {
        ACTIVE.with(|a| {
            a.borrow_mut()
                .last_mut()
                .expect("the coroutine being started is active")
                .yielder = yielder
        });
        let site = Site { ns, ..Site::root() };
        crate::runtime::run_source_at(&shared, &crate::list::join(&command), site)
    });
    let parked = Parked {
        body: ManuallyDrop::new(body),
        yielder: std::ptr::null(),
        stacks: Stacks::default(),
    };
    PARKED.with(|p| p.borrow_mut().insert(id, parked));
    run(interp, vm, id, Input::Resume(empty()))
}

/// Suspend the running coroutine with `output`; the answer is the value it is
/// resumed with. `command` is `yield` or `yieldto`.
fn suspend(interp: &Shared, vm: &mut VM, command: &str, output: Output) -> Result<Value, TclError> {
    let Some((id, yielder, busy)) = ACTIVE.with(|a| {
        a.borrow()
            .last()
            .map(|active| (active.id, active.yielder, active.busy))
    }) else {
        return Err(coded(
            format!("{command} can only be called in a coroutine"),
            "TCL COROUTINE ILLEGAL_YIELD",
        ));
    };
    if busy > 0 {
        return Err(coded(
            "cannot yield: C stack busy",
            "TCL COROUTINE CANT_YIELD",
        ));
    }
    let park = |to: Park| {
        if let Some(coro) = lock(interp).coros.all.get_mut(&id) {
            coro.park = to;
        }
    };
    let at = match command {
        "yield" => Park::AtYield,
        _ => Park::AtYieldTo,
    };
    let mut output = output;
    let mut value = loop {
        park(at);
        let input = crate::runtime::with_written_back(interp, vm, |_| {
            // SAFETY: the yielder lives as long as the coroutine's stack, which
            // is the one this runs on.
            unsafe { &*yielder }.suspend(output)
        });
        park(Park::Running);
        match input {
            Input::Resume(value) => break value,
            Input::Probe(words) => {
                output = Output::Probed(unsuspendable(|| {
                    crate::procs::call_in_place(interp, vm, &words, "::")
                }))
            }
        }
    };
    // The last command injected runs first, and each one's result is what the
    // next is told the resumption value is.
    loop {
        let injected = lock(interp)
            .coros
            .all
            .get_mut(&id)
            .and_then(|coro| coro.injected.pop());
        let Some(mut words) = injected else {
            return Ok(value);
        };
        words.push(Value::Str(Arc::new(command.to_string())));
        words.push(value);
        value = crate::procs::call_in_place(interp, vm, &words, "::")?;
    }
}

/// The coroutine `coroinject` or `coroprobe` names, which has to be suspended.
/// `verb` is what the command would do to it.
fn suspended(interp: &Shared, here: &str, name: &str, verb: &str) -> Result<u64, TclError> {
    let state = lock(interp);
    let code = format!("TCL LOOKUP COROUTINE {}", crate::list::join(&[name]));
    let id = find(&state, here, name)
        .ok_or_else(|| coded(format!("can only {verb} a coroutine"), &code))?;
    match state.coros.all.get(&id) {
        Some(coro) if coro.park != Park::Running => Ok(id),
        _ => Err(coded(
            format!("can only {verb} a suspended coroutine"),
            "TCL COROUTINE ACTIVE",
        )),
    }
}

/// Whether `id` is one of this module's extension ops.
pub(crate) fn is_op(id: u16) -> bool {
    (ext::CORO_BASE..ext::CORO_END).contains(&id)
}

/// Run a coroutine op: `argc` words, and under them the namespace the command was
/// written in. Every op leaves one value.
pub(crate) fn extension(interp: &Shared, vm: &mut VM, id: u16, argc: u8) -> Result<(), TclError> {
    let mut words: Vec<Value> = (0..argc).map(|_| vm.pop()).collect();
    words.reverse();
    let here = match id {
        ext::CORO_INFO => String::new(),
        _ => crate::oo::current_ns(interp, &to_tcl_string(&vm.pop())),
    };
    let result = match id {
        ext::CORO_CREATE => create(interp, vm, &here, words)?,
        ext::CORO_YIELD => {
            let value = words.pop().unwrap_or_else(empty);
            suspend(interp, vm, "yield", Output::Yield(value))?
        }
        ext::CORO_YIELDTO => suspend(interp, vm, "yieldto", Output::YieldTo(words, here))?,
        ext::CORO_INJECT => {
            let target = suspended(
                interp,
                &here,
                &to_tcl_string(&words[0]),
                "inject a command into",
            )?;
            if let Some(coro) = lock(interp).coros.all.get_mut(&target) {
                coro.injected.push(words.split_off(1));
            }
            empty()
        }
        ext::CORO_PROBE => {
            let target = suspended(
                interp,
                &here,
                &to_tcl_string(&words[0]),
                "inject a probe command into",
            )?;
            run(interp, vm, target, Input::Probe(words.split_off(1)))?
        }
        _ => {
            let running = ACTIVE.with(|a| a.borrow().last().map(|active| active.id));
            let name = running
                .and_then(|id| lock(interp).coros.all.get(&id)?.name.clone())
                .unwrap_or_default();
            Value::Str(Arc::new(name))
        }
    };
    vm.push(result);
    Ok(())
}

impl Compiler {
    /// `coroutine`, `yield`, `yieldto`, `coroinject` and `coroprobe`: the words
    /// as they are, for the op to act on.
    pub(crate) fn cmd_coro(&mut self, name: &str, args: &[Word]) -> Result<(), CompileError> {
        let (op, least, usage) = match name {
            "coroutine" => (ext::CORO_CREATE, 2, "coroutine name cmd ?arg ...?"),
            "yield" => (ext::CORO_YIELD, 0, "yield ?returnValue?"),
            "yieldto" => (ext::CORO_YIELDTO, 1, "yieldto command ?arg ...?"),
            "coroinject" => (
                ext::CORO_INJECT,
                2,
                "coroinject coroName cmd ?arg1 arg2 ...?",
            ),
            _ => (ext::CORO_PROBE, 2, "coroprobe coroName cmd ?arg1 arg2 ...?"),
        };
        if args.len() < least || (op == ext::CORO_YIELD && args.len() > 1) {
            return self.error(format!("wrong # args: should be \"{usage}\""));
        }
        let count = u8::try_from(args.len())
            .map_err(|_| self.err(format!("more than 255 arguments to \"{name}\"")))?;
        // In place of a built-in command: as `proc` has it.
        if let Some(created) = args.first().and_then(Word::as_literal) {
            if op == ext::CORO_CREATE && crate::names::is_command(created) {
                self.note_traced_command(created);
                self.seen_runtime.insert(created.to_string());
            }
        }
        let ns = self.ns.current.clone();
        self.push_str(&ns);
        for w in args {
            self.word(w)?;
        }
        self.emit(Op::Extended(op, count), -i32::from(count));
        Ok(())
    }

    /// `info coroutine`, reached from the `info` ensemble in
    /// [`crate::cmd_info`].
    pub(crate) fn info_coroutine(&mut self, args: &[Word]) -> Result<(), CompileError> {
        if !args.is_empty() {
            return self.error("wrong # args: should be \"info coroutine\"");
        }
        self.emit(Op::Extended(ext::CORO_INFO, 0), 1);
        Ok(())
    }
}

/// Collect the names the script's `coroutine` and `interp alias` commands create, wherever they are
/// written out: a procedure of the same name is replaced when one runs, so calls
/// to it are decided then.
pub(crate) fn prescan(
    names: &mut std::collections::HashSet<String>,
    script: &crate::parser::Script,
) {
    for cmd in &script.commands {
        let created = match cmd.words.first().and_then(Word::as_literal) {
            Some("coroutine") => cmd.words.get(1).and_then(Word::as_literal),
            Some(name) => crate::cmd_interp::alias_named(name, &cmd.words[1..]),
            None => None,
        };
        names.extend(created.map(str::to_string));
        for word in &cmd.words {
            for part in &word.parts {
                if let crate::parser::Part::Script(nested) = part {
                    prescan(names, nested);
                }
            }
        }
    }
}
